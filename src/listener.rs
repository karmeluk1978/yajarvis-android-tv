//! Background Alice listener: user-defined commands only.
//!
//! The TCP reader never waits for ADB: matched commands are queued into a
//! separate Tokio worker so long actions, sequences and pauses do not stop
//! reading new Alice events.
use crate::{AndroidTv, alice, commands};
use std::{
    io,
    net::{SocketAddr, TcpStream},
    sync::{Arc, Mutex, MutexGuard},
    thread,
    time::{Duration, Instant},
};

const ALICE: &str = "127.0.0.1:9875";
const SNAPSHOT: Duration = Duration::from_millis(1000);
/// Сколько Алиса слушает следующую команду после окончания озвучки ответа.
const FOLLOWUP_LISTEN: Duration = Duration::from_secs(10);
/// Если прошивка не присылает события TTS, начинаем слушать через этот запас.
const TTS_EVENT_FALLBACK: Duration = Duration::from_secs(4);

struct Job {
    command: commands::Match,
    writer: Arc<Mutex<TcpStream>>,
}

/// Состояние цепочки «ответ Алисы → 10 секунд слушания».
#[derive(Debug, Default)]
struct FollowupState {
    next_token: u64,
    awaiting: Option<u64>,
    tts_started: bool,
    listening: Option<u64>,
}

impl FollowupState {
    /// Ответ команды отправлен: ждём TTS_STARTED и TTS_COMPLETED именно этого ответа.
    fn arm_reply(&mut self) -> u64 {
        self.next_token = self.next_token.wrapping_add(1).max(1);
        let token = self.next_token;
        self.awaiting = Some(token);
        self.tts_started = false;
        // Новый ответ отменяет таймер старого окна слушания.
        self.listening = None;
        token
    }

    fn cancel_reply(&mut self, token: u64) {
        if self.awaiting == Some(token) {
            self.awaiting = None;
            self.tts_started = false;
        }
    }

    fn mark_tts_started(&mut self) {
        if self.awaiting.is_some() {
            self.tts_started = true;
        }
    }

    fn take_completed_reply(&mut self) -> Option<u64> {
        let token = self.awaiting?;
        if !self.tts_started {
            return None;
        }
        self.awaiting = None;
        self.tts_started = false;
        self.listening = Some(token);
        Some(token)
    }

    /// Прошивка не прислала TTS_STARTED за отведённый запас — открываем слушание сами.
    fn claim_unstarted_reply(&mut self, token: u64) -> bool {
        if self.awaiting == Some(token) && !self.tts_started {
            self.awaiting = None;
            self.listening = Some(token);
            true
        } else {
            false
        }
    }

    fn clear_listening_if(&mut self, token: u64) -> bool {
        if self.listening == Some(token) {
            self.listening = None;
            true
        } else {
            false
        }
    }

    /// Пришла новая пользовательская речь: таймер не должен оборвать ответ Алисы на неё.
    fn note_user_speech(&mut self) {
        self.listening = None;
    }

    /// Новая команда отменяет и незавершённый ответ, и открытое окно слушания.
    fn cancel_pending(&mut self) {
        self.awaiting = None;
        self.tts_started = false;
        self.listening = None;
    }

    fn take_expired_listening(&mut self, token: u64) -> bool {
        self.clear_listening_if(token)
    }
}

fn lock_followup(state: &Mutex<FollowupState>) -> MutexGuard<'_, FollowupState> {
    state.lock().unwrap_or_else(|error| error.into_inner())
}

fn write_frame(writer: &Arc<Mutex<TcpStream>>, frame: &[u8]) -> io::Result<()> {
    let mut stream = writer.lock().unwrap_or_else(|error| error.into_inner());
    alice::send(&mut *stream, frame)
}

pub fn spawn(tv: Arc<AndroidTv>) {
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel::<Job>();
    let followup = Arc::new(Mutex::new(FollowupState::default()));
    let worker_tv = tv.clone();
    let worker_followup = followup.clone();
    let worker = thread::Builder::new()
        .name("alice-actions".into())
        .spawn(move || run_actions(worker_tv, receiver, worker_followup));
    if let Err(error) = worker {
        eprintln!("android-tv: не запущен обработчик команд Алисы: {error}");
        return;
    }
    let spawned = thread::Builder::new()
        .name("alice".into())
        .spawn(move || run(tv, sender, followup));
    if let Err(e) = spawned {
        eprintln!("android-tv: не запущен поток Алисы: {e}");
    }
}

fn run(
    tv: Arc<AndroidTv>,
    jobs: tokio::sync::mpsc::UnboundedSender<Job>,
    followup: Arc<Mutex<FollowupState>>,
) {
    let address: SocketAddr = ALICE.parse().expect("адрес Алисы");
    let mut last_request = String::new();
    loop {
        if let Err(e) = session(&tv, &jobs, address, &mut last_request, &followup) {
            eprintln!("android-tv: связь с Алисой: {e}");
            lock_followup(&followup).cancel_pending();
        }
        thread::sleep(Duration::from_secs(3));
    }
}

fn run_actions(
    tv: Arc<AndroidTv>,
    mut receiver: tokio::sync::mpsc::UnboundedReceiver<Job>,
    followup: Arc<Mutex<FollowupState>>,
) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("android-tv: runtime обработчика команд Алисы: {error}");
            return;
        }
    };
    runtime.block_on(async move {
        while let Some(job) = receiver.recv().await {
            let tv = tv.clone();
            let followup = followup.clone();
            tokio::spawn(async move { run_job(&tv, job, followup).await });
        }
    });
}

async fn run_job(tv: &AndroidTv, job: Job, followup: Arc<Mutex<FollowupState>>) {
    let Job { command, writer } = job;
    let result = tv
        .execute_user_action(&command.action, &command.captures)
        .await;
    let (template, error_text) = match result {
        Ok(()) => (
            commands::substitute(&command.success_reply, &command.captures),
            String::new(),
        ),
        Err(error) => {
            eprintln!("android-tv: выполнение {}: {error}", command.id);
            (
                commands::substitute(&command.error_reply, &command.captures),
                error,
            )
        }
    };
    let reply = if template.trim().is_empty() {
        template
    } else {
        tv.rephrase_or_original(&template).await
    };
    tv.record_result(&command.name, error_text.is_empty(), &reply, &error_text);
    if !error_text.is_empty() {
        // Opt-in: запомнить один вопрос; он будет задан только после
        // безопасного dialog.ended (idle или command).
        tv.arm_followup(&error_text, &reply);
    }
    if !reply.trim().is_empty() {
        tokio::time::sleep(Duration::from_millis(200)).await;
        let mut announced = false;
        if tv.setting_bool("voice_feedback", false) {
            match tv.announce_text_for_action(reply.trim()).await {
                Ok(true) => {
                    announced = true;
                    eprintln!(
                        "android-tv: ответ команды {} озвучен через dialog.announce",
                        command.name
                    );
                }
                Ok(false) => {
                    eprintln!("android-tv: dialog.announce не озвучил ответ, используется Алиса")
                }
                Err(error) => eprintln!(
                    "android-tv: dialog.announce недоступен ({error}), используется Алиса"
                ),
            }
        }
        if announced {
            return;
        }
        let token = lock_followup(&followup).arm_reply();
        let frame = alice::vocalize_frame(reply.trim());
        if let Err(error) = write_frame(&writer, &frame) {
            lock_followup(&followup).cancel_reply(token);
            eprintln!(
                "android-tv: не удалось озвучить ответ команды {}: {error}",
                command.name
            );
            return;
        }
        schedule_tts_fallback(token, writer, followup);
    }
}

/// Страховка для прошивок без событий TTS: через несколько секунд после отправки
/// ответа, если TTS_STARTED так и не пришёл, включаем слушание и таймер 10 секунд.
fn schedule_tts_fallback(
    token: u64,
    writer: Arc<Mutex<TcpStream>>,
    followup: Arc<Mutex<FollowupState>>,
) {
    let spawned = thread::Builder::new()
        .name("alice-tts-fallback".into())
        .spawn(move || {
            thread::sleep(TTS_EVENT_FALLBACK);
            let claimed = lock_followup(&followup).claim_unstarted_reply(token);
            if claimed {
                begin_followup_listen(token, &writer, &followup, "события TTS не получены");
            }
        });
    if let Err(error) = spawned {
        eprintln!("android-tv: не запущен таймер слушания после ответа: {error}");
    }
}

fn begin_followup_listen(
    token: u64,
    writer: &Arc<Mutex<TcpStream>>,
    followup: &Arc<Mutex<FollowupState>>,
    reason: &str,
) {
    if let Err(error) = write_frame(writer, &alice::start_conversation_frame()) {
        lock_followup(followup).clear_listening_if(token);
        eprintln!("android-tv: не удалось включить слушание после ответа ({reason}): {error}");
        return;
    }
    eprintln!("android-tv: слушаю следующую команду 10 с ({reason})");
    schedule_listen_stop(token, writer.clone(), followup.clone());
}

/// Через 10 секунд закрывает окно слушания, если его не отменила новая речь или команда.
fn schedule_listen_stop(
    token: u64,
    writer: Arc<Mutex<TcpStream>>,
    followup: Arc<Mutex<FollowupState>>,
) {
    let state = followup.clone();
    let spawned = thread::Builder::new()
        .name("alice-listen-stop".into())
        .spawn(move || {
            thread::sleep(FOLLOWUP_LISTEN);
            let expired = lock_followup(&state).take_expired_listening(token);
            if !expired {
                return;
            }
            if let Err(error) = write_frame(&writer, &alice::stop_conversation_frame()) {
                eprintln!("android-tv: не удалось завершить слушание Алисы: {error}");
            } else {
                eprintln!("android-tv: слушание следующей команды завершено через 10 с");
            }
        });
    if let Err(error) = spawned {
        lock_followup(&followup).clear_listening_if(token);
        eprintln!("android-tv: не запущен таймер завершения слушания: {error}");
    }
}

fn session(
    tv: &AndroidTv,
    jobs: &tokio::sync::mpsc::UnboundedSender<Job>,
    address: SocketAddr,
    last_request: &mut String,
    followup: &Arc<Mutex<FollowupState>>,
) -> io::Result<()> {
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(2))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    let writer = Arc::new(Mutex::new(stream.try_clone()?));
    write_frame(&writer, &alice::subscribe_frame())?;
    let connected = Instant::now();
    loop {
        let frame = alice::read_frame(&mut stream)?;
        match alice::parse_tts_event(&frame) {
            Some(alice::TtsEvent::Started) => lock_followup(followup).mark_tts_started(),
            Some(alice::TtsEvent::Completed) => {
                let token = lock_followup(followup).take_completed_reply();
                if let Some(token) = token {
                    begin_followup_listen(token, &writer, followup, "TTS завершён");
                }
            }
            None => {}
        }
        let Some(heard) = alice::parse_heard(&frame) else {
            continue;
        };
        let id = if heard.request_id.is_empty() {
            heard.text.clone()
        } else {
            heard.request_id
        };
        if id == *last_request {
            continue;
        }
        *last_request = id;
        if connected.elapsed() < SNAPSHOT {
            continue;
        }

        let stored = tv.rules.list();
        let Some(command) = commands::match_command(&heard.text, &stored) else {
            // Во время 10-секундного окна Алиса сама отвечает на незнакомую фразу:
            // не шлём STOP_CONVERSATION поверх её ответа.
            lock_followup(followup).note_user_speech();
            continue;
        };
        eprintln!(
            "android-tv: пользовательская команда {} ({})",
            command.name, command.id
        );
        lock_followup(followup).cancel_pending();
        // Новая команда отменяет отложенный вопрос голосового уточнения.
        tv.on_new_command("новая команда Алисы");

        // Cancel Alice's default response for every matched command, including silent replies.
        write_frame(&writer, &alice::cancel_frame())?;
        if jobs
            .send(Job {
                command,
                writer: writer.clone(),
            })
            .is_err()
        {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "обработчик команд Алисы остановлен",
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::FollowupState;
    use crate::commands;
    use jarvis_plugin_sdk::json;

    #[test]
    fn followup_window_opens_only_after_started_and_completed_tts() {
        let mut state = FollowupState::default();
        let token = state.arm_reply();
        // Один TTS_COMPLETED без TTS_STARTED — устаревшее событие, игнорируем.
        assert_eq!(state.take_completed_reply(), None);
        state.mark_tts_started();
        assert_eq!(state.take_completed_reply(), Some(token));
        assert!(state.take_expired_listening(token));
        assert!(!state.take_expired_listening(token));
    }

    #[test]
    fn new_tts_reply_or_command_cancels_previous_timer() {
        let mut state = FollowupState::default();
        let first = state.arm_reply();
        state.mark_tts_started();
        assert_eq!(state.take_completed_reply(), Some(first));
        // Новая команда или новый ответ отменяет таймер старого окна.
        let second = state.arm_reply();
        assert!(!state.take_expired_listening(first));
        assert_eq!(state.take_completed_reply(), None);
        state.mark_tts_started();
        assert_eq!(state.take_completed_reply(), Some(second));
        state.note_user_speech();
        assert!(!state.take_expired_listening(second));

        let third = state.arm_reply();
        state.mark_tts_started();
        assert_eq!(state.take_completed_reply(), Some(third));
        state.cancel_pending();
        assert!(!state.take_expired_listening(third));
        assert!(!state.claim_unstarted_reply(third));
    }

    #[test]
    fn fallback_claims_only_reply_without_tts_started() {
        let mut state = FollowupState::default();
        let token = state.arm_reply();
        assert!(state.claim_unstarted_reply(token));
        assert!(state.take_expired_listening(token));

        let token = state.arm_reply();
        state.mark_tts_started();
        assert!(!state.claim_unstarted_reply(token));
        assert_eq!(state.take_completed_reply(), Some(token));
    }

    #[test]
    fn voice_reply_fields_are_independent_and_empty_means_silence() {
        let command = json!({
            "id":"test", "name":"test", "enabled":true,
            "recognition":{"type":"dsl","rules":[
                {"mode":"exact","pattern":"тест","success":null,"error":null}
            ]},
            "action":{"type":"sequence","steps":[{"type":"set_volume","volume":"1"}]},
            "replies":{"success":"Готово","error":""}
        });
        let matched = commands::match_command("тест", &[command]).unwrap();
        assert_eq!(matched.success_reply, "Готово");
        assert!(matched.error_reply.is_empty());
    }

    #[test]
    fn matching_does_not_import_old_manifest_settings() {
        let empty: Vec<jarvis_plugin_sdk::Value> = Vec::new();
        assert!(commands::match_command("включи телевизор", &empty).is_none());
    }
}
