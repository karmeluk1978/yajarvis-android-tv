//! Голосовые сценарии API 2: объявления, вопросы, слушание, переформулировка
//! и opt-in уточнение после ошибки. Все вызовы ядра идут через `HostLink`.

use crate::{AndroidTv, commands};
use jarvis_plugin_sdk::{Value, json};
use std::{
    sync::{Arc, MutexGuard},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub(crate) const PLUGIN_SOURCE: &str = "plugin:android-tv";
const ANNOUNCE_TIMEOUT: Duration = Duration::from_secs(45);
const ANNOUNCE_ACTION_TIMEOUT: Duration = Duration::from_secs(14);
const DIALOG_START_TIMEOUT: Duration = Duration::from_secs(12);
const DIALOG_LISTEN_TIMEOUT: Duration = Duration::from_secs(8);
const DIALOG_CANCEL_TIMEOUT: Duration = Duration::from_secs(5);
const REPHRASE_TIMEOUT: Duration = Duration::from_millis(5_000);
const LISTEN_CONFIRM_WAIT_MS: u64 = 4_000;
const FOLLOWUP_DEFAULT: &str = "Не получилось выполнить команду на телевизоре. Что сделать?";
const REPHRASE_PROMPT: &str = "Переформулируй ответ для голосового ассистента: коротко, естественно, без Markdown, списков и лишних подробностей. Сохрани смысл и факты.";

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

pub(crate) fn truncate_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(limit.saturating_sub(1)).collect();
    out.push('…');
    out
}

pub(crate) fn truncate_bytes(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingFollowup {
    pub token: u64,
    pub question: String,
}

#[derive(Debug, Default)]
pub(crate) struct VoiceState {
    sequence: u64,
    pending: Option<PendingFollowup>,
    active_announcement: Option<String>,
    awaiting_listening: Option<(u64, u64)>,
    confirmed_listening: Option<u64>,
    last_status: String,
}

impl VoiceState {
    fn next_token(&mut self) -> u64 {
        self.sequence = self.sequence.wrapping_add(1).max(1);
        self.sequence
    }

    /// Запоминает ровно один отложенный вопрос, заменяя предыдущий.
    pub(crate) fn arm_followup(&mut self, question: String) -> Option<u64> {
        let question = question.trim();
        if question.is_empty() {
            return None;
        }
        let token = self.next_token();
        self.pending = Some(PendingFollowup {
            token,
            question: question.to_owned(),
        });
        self.last_status = "Ждёт завершения разговора для уточнения".into();
        Some(token)
    }

    pub(crate) fn cancel_followup(&mut self) -> bool {
        let had = self.pending.take().is_some();
        if had && self.last_status.starts_with("Ждёт завершения") {
            self.last_status.clear();
        }
        had
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn pending_question(&self) -> Option<&str> {
        self.pending.as_ref().map(|p| p.question.as_str())
    }

    pub(crate) fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Безопасное завершение (`idle`/`command`) отдаёт вопрос на запуск.
    /// Любая другая причина отменяет отложенный вопрос.
    pub(crate) fn on_dialog_ended(&mut self, reason: &str) -> Option<String> {
        let pending = self.pending.take();
        self.awaiting_listening = None;
        self.confirmed_listening = None;
        if !matches!(reason, "idle" | "command") {
            if !self.last_status.starts_with("Идёт разговор") {
                self.last_status.clear();
            }
            return None;
        }
        if let Some(pending) = pending {
            self.last_status = "Запускает уточнение".into();
            Some(pending.question)
        } else {
            None
        }
    }

    pub(crate) fn arm_listen(&mut self) -> u64 {
        let token = self.next_token();
        self.awaiting_listening = Some((token, now_ms().saturating_add(LISTEN_CONFIRM_WAIT_MS)));
        self.confirmed_listening = None;
        self.pending = None;
        self.last_status = "Ожидает подтверждения слушания".into();
        token
    }

    pub(crate) fn cancel_listen_wait(&mut self, token: u64) {
        if self
            .awaiting_listening
            .is_some_and(|(current, _)| current == token)
        {
            self.awaiting_listening = None;
        }
        if self.confirmed_listening == Some(token) {
            self.confirmed_listening = None;
        }
    }

    pub(crate) fn listen_confirmed(&self, token: u64) -> bool {
        self.confirmed_listening == Some(token)
    }

    /// Возвращает true, только если подтверждение пришло от нашего `dialog.listen`.
    pub(crate) fn on_dialog_listening(&mut self, source: &str) -> bool {
        if source == PLUGIN_SOURCE {
            let token = self.awaiting_listening.take().map(|(token, _)| token);
            self.confirmed_listening = token;
            self.pending = None;
            self.last_status = "Слушаю команду".into();
            token.is_some()
        } else {
            // Любой другой разговор (слово активации, кнопка, чужой плагин)
            // отменяет отложенный вопрос.
            self.pending = None;
            self.awaiting_listening = None;
            self.confirmed_listening = None;
            self.last_status = "Идёт голосовой разговор".into();
            false
        }
    }

    pub(crate) fn on_speaking(&mut self, speaking: bool) {
        if speaking {
            self.awaiting_listening = None;
            self.last_status = "Озвучивает ответ".into();
        } else if self.last_status == "Озвучивает ответ" {
            self.last_status.clear();
        }
    }

    pub(crate) fn set_active_announcement(&mut self, id: String) {
        self.active_announcement = Some(id);
        self.last_status = "Озвучивает объявление".into();
    }

    pub(crate) fn clear_active_announcement(&mut self, id: &str) {
        if self.active_announcement.as_deref() == Some(id) {
            self.active_announcement = None;
        }
        if self.last_status == "Озвучивает объявление" {
            self.last_status.clear();
        }
    }

    pub(crate) fn active_announcement(&self) -> Option<String> {
        self.active_announcement.clone()
    }

    pub(crate) fn clear_announcement(&mut self) {
        self.active_announcement = None;
        if self.last_status == "Озвучивает объявление" {
            self.last_status.clear();
        }
    }

    pub(crate) fn cancel_all(&mut self) -> bool {
        let had_pending = self.pending.take().is_some();
        self.awaiting_listening = None;
        self.confirmed_listening = None;
        had_pending
    }

    pub(crate) fn status_text(&self) -> String {
        self.last_status.clone()
    }
}

fn voice_lock(tv: &AndroidTv) -> MutexGuard<'_, VoiceState> {
    tv.voice.lock().unwrap_or_else(|error| error.into_inner())
}

fn refusal_text(reason: &str) -> &'static str {
    match reason {
        "permission_denied" => {
            "Нет согласия владельца на голосовой диалог. Включите «Начинать голосовой диалог» в настройках плагина."
        }
        "busy" => "Колонка сейчас занята другим разговором или воспроизведением.",
        "muted" => "Микрофон колонки выключен.",
        "do_not_disturb" => "Включён режим «Не беспокоить».",
        "unavailable" => "Голосовой движок или звук с микрофона сейчас недоступны.",
        "unsupported_profile" => {
            "Выбранный профиль ассистента не поддерживает запуск разговора плагином."
        }
        "invalid_text" => "Текст вопроса пустой или длиннее 600 символов.",
        "invalid_prompt" => "Инструкция для разговора пустая или длиннее 2000 символов.",
        _ => "Не удалось запустить голосовой диалог.",
    }
}

impl AndroidTv {
    pub(crate) fn setting_bool(&self, key: &str, fallback: bool) -> bool {
        self.settings()
            .get(key)
            .and_then(Value::as_bool)
            .unwrap_or(fallback)
    }

    pub(crate) fn info_flag(&self, key: &str) -> bool {
        self.info
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    pub(crate) fn host_link(&self) -> Option<jarvis_plugin_sdk::process::HostLink> {
        self.host.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub(crate) fn voice_status_text(&self) -> String {
        self.voice
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .status_text()
    }

    pub(crate) fn has_pending_followup(&self) -> bool {
        self.voice
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .has_pending()
    }

    /// Новая команда отменяет отложенный вопрос и ожидание слушания.
    pub(crate) fn on_new_command(&self, reason: &str) {
        let mut state = self.voice.lock().unwrap_or_else(|e| e.into_inner());
        if state.cancel_all() {
            eprintln!("android-tv: отложенный голосовой вопрос отменён ({reason})");
        }
    }

    pub(crate) fn begin_shutdown(&self) {
        self.stopped
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let mut state = self.voice.lock().unwrap_or_else(|e| e.into_inner());
        let _ = state.cancel_all();
        state.clear_announcement();
    }

    /// Запоминает один вопрос после ошибки, если режим включён.
    /// Сам вопрос будет задан только после безопасного `dialog.ended`.
    pub(crate) fn arm_followup(&self, error: &str, reply: &str) {
        if self.stopped.load(std::sync::atomic::Ordering::SeqCst)
            || !self.setting_bool("voice_followup", false)
        {
            return;
        }
        let template = self.setting_string("voice_followup_question", FOLLOWUP_DEFAULT);
        let short_error = truncate_chars(error.trim(), 180);
        let short_reply = truncate_chars(reply.trim(), 180);
        let detail = if !short_error.is_empty() {
            short_error
        } else {
            short_reply
        };
        let mut question = if template.trim().is_empty() {
            FOLLOWUP_DEFAULT.to_owned()
        } else if template.contains("{error}") {
            if detail.is_empty() {
                template.replace("{error}", "причина неизвестна")
            } else {
                template.replace("{error}", &detail)
            }
        } else if detail.is_empty() {
            template.trim().to_owned()
        } else {
            // Если в шаблоне нет {error}, оставляем ровно заданный пользователем вопрос.
            template.trim().to_owned()
        };
        question = truncate_chars(question.trim(), 600);
        if question.is_empty() {
            return;
        }
        let token = voice_lock(self).arm_followup(question);
        if let Some(token) = token {
            eprintln!(
                "android-tv: отложенный голосовой вопрос #{token} ожидает завершения разговора"
            );
        }
    }

    pub(crate) fn clear_pending_followup(&self, reason: &str) {
        if voice_lock(self).cancel_followup() {
            eprintln!("android-tv: отложенный голосовой вопрос отменён ({reason})");
        }
    }

    pub(crate) async fn handle_event(self: &Arc<Self>, event: Value) -> Result<(), String> {
        let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
        if kind.is_empty() {
            return Ok(());
        }
        match kind {
            "dialog.ended" => {
                let reason = event
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("error");
                let question = voice_lock(self).on_dialog_ended(reason);
                if let Some(question) = question {
                    if !self.stopped.load(std::sync::atomic::Ordering::SeqCst) {
                        let tv = self.clone();
                        tokio::spawn(async move {
                            tv.start_followup_dialog(question).await;
                        });
                    }
                }
            }
            "dialog.listening" => {
                let source = event.get("source").and_then(Value::as_str).unwrap_or("");
                let ours = voice_lock(self).on_dialog_listening(source);
                if ours {
                    eprintln!("android-tv: ядро подтвердило слушание после dialog.listen");
                }
            }
            "dialog.speaking_start" => voice_lock(self).on_speaking(true),
            "dialog.speaking_end" => voice_lock(self).on_speaking(false),
            "dialog.speech_started" => {
                // Начало новой реплики пользователя не отменяет ожидание
                // безопасного завершения, но сбрасывает незавершённое слушание.
                let mut state = voice_lock(self);
                if state.awaiting_listening.is_some() {
                    state.awaiting_listening = None;
                }
            }
            _ => {}
        }
        Ok(())
    }

    async fn start_followup_dialog(&self, question: String) {
        if self.stopped.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let Some(host) = self.host_link() else {
            eprintln!("android-tv: отложенный вопрос не задан: нет связи с ядром");
            return;
        };
        match host
            .call(
                "dialog.start",
                json!({"text": question}),
                DIALOG_START_TIMEOUT,
            )
            .await
        {
            Ok(reply) if reply.get("ok").and_then(Value::as_bool) == Some(true) => {
                eprintln!("android-tv: отложенный уточняющий вопрос задан отдельным разговором");
            }
            Ok(reply) => {
                let reason = reply
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                eprintln!("android-tv: отложенный вопрос отклонён ядром: {reason}");
                if reason == "permission_denied" {
                    voice_lock(self).cancel_followup();
                }
            }
            Err(error) => eprintln!("android-tv: ошибка запуска отложенного вопроса: {error}"),
        }
    }

    /// Запускает разговор с вопросом и, если разрешено, стилем.
    /// Если согласие на стиль не дано, повторяет запуск без prompt.
    pub(crate) async fn start_dialog(
        &self,
        text: &str,
        prompt: Option<&str>,
    ) -> Result<Value, String> {
        let Some(host) = self.host_link() else {
            return Err("Нет связи с ядром для голосового диалога".into());
        };
        let text = text.trim();
        if text.is_empty() || text.chars().count() > 600 {
            return Ok(json!({"ok": false, "reason": "invalid_text"}));
        }
        let prompt = prompt
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| truncate_chars(value, 2000));
        let use_prompt = prompt.is_some() && self.info_flag("dialog_prompt");
        let send = |with_prompt: bool| {
            let host = host.clone();
            let text = text.to_owned();
            let prompt = prompt.clone();
            async move {
                let params = if with_prompt {
                    json!({"text": text, "prompt": prompt.unwrap_or_default()})
                } else {
                    json!({"text": text})
                };
                host.call("dialog.start", params, DIALOG_START_TIMEOUT)
                    .await
            }
        };
        let mut reply = send(use_prompt).await?;
        if use_prompt
            && reply.get("ok").and_then(Value::as_bool) != Some(true)
            && reply.get("reason").and_then(Value::as_str) == Some("permission_denied")
        {
            // Согласие на стиль могли не дать, но согласие на запуск есть.
            reply = send(false).await?;
        }
        Ok(reply)
    }

    pub(crate) fn voice_prompt_text(&self) -> String {
        truncate_chars(self.setting_string("voice_prompt", "").trim(), 2000)
    }

    async fn cancel_announcement_id(&self, id: &str) -> Result<bool, String> {
        if !self.info_flag("dialog_cancel_announcement") {
            return Ok(false);
        }
        let Some(host) = self.host_link() else {
            return Ok(false);
        };
        let reply = host
            .call(
                "dialog.cancel_announcement",
                json!({"id": id}),
                DIALOG_CANCEL_TIMEOUT,
            )
            .await?;
        voice_lock(self).clear_active_announcement(id);
        Ok(reply.as_bool().unwrap_or(false))
    }

    /// Озвучивает текст через `dialog.announce` с уникальным id для отмены.
    pub(crate) async fn announce_text(
        &self,
        text: &str,
        timeout: Duration,
    ) -> Result<bool, String> {
        let Some(host) = self.host_link() else {
            return Err("Нет связи с ядром для голосового объявления".into());
        };
        let text = text.trim();
        if text.is_empty() || text.chars().count() > 600 {
            return Err("Текст объявления должен содержать от 1 до 600 символов".into());
        }
        let previous = { voice_lock(self).active_announcement() };
        if let Some(previous) = previous {
            let _ = self.cancel_announcement_id(&previous).await;
        }
        let sequence = {
            let mut state = voice_lock(self);
            state.sequence = state.sequence.wrapping_add(1).max(1);
            state.sequence
        };
        let id = format!("android-tv-{}-{sequence}", std::process::id());
        let cancellable = self.info_flag("dialog_cancel_announcement");
        let mut params = json!({
            "text": text,
            "respect_night": true,
        });
        if cancellable {
            params["id"] = json!(id);
        }
        let profile = self.setting_string("voice_profile", "");
        if !profile.trim().is_empty() {
            params["profile"] = json!(profile.trim());
        }
        let volume = self.setting_u64("voice_volume", 0);
        if (1..=10).contains(&volume) {
            params["volume"] = json!(volume);
        }
        if cancellable {
            voice_lock(self).set_active_announcement(id.clone());
        }
        let reply = host.call("dialog.announce", params, timeout).await;
        if cancellable {
            voice_lock(self).clear_active_announcement(&id);
        }
        match reply {
            Ok(value) => {
                let spoken = value.as_bool().unwrap_or(false);
                if spoken {
                    eprintln!("android-tv: объявление озвучено");
                } else {
                    eprintln!(
                        "android-tv: объявление не озвучено (ночной режим, тишина или занято)"
                    );
                }
                Ok(spoken)
            }
            Err(error) => {
                eprintln!("android-tv: dialog.announce: {error}");
                Err(error)
            }
        }
    }

    pub(crate) async fn announce_text_for_action(&self, text: &str) -> Result<bool, String> {
        self.announce_text(text, ANNOUNCE_ACTION_TIMEOUT).await
    }

    pub(crate) async fn announce_text_background(&self, text: &str) -> Result<bool, String> {
        self.announce_text(text, ANNOUNCE_TIMEOUT).await
    }

    /// Прерывает только текущее объявление этого плагина.
    pub(crate) async fn cancel_announcement(&self) -> Result<bool, String> {
        if !self.info_flag("dialog_cancel_announcement") {
            return Ok(false);
        }
        let Some(id) = voice_lock(self).active_announcement() else {
            return Ok(false);
        };
        self.cancel_announcement_id(&id).await
    }

    /// Отменяет отложенное уточнение, ожидание слушания и текущее объявление.
    pub(crate) async fn cancel_voice_actions(&self) -> bool {
        let had_pending = voice_lock(self).cancel_all();
        let cancelled = self.cancel_announcement().await.unwrap_or(false);
        had_pending || cancelled
    }

    /// Сценарий «Проверить голосом»: `dialog.start` + `dialog.prompt`.
    pub(crate) async fn run_test_voice(&self) -> Result<String, String> {
        let text = "Проверка голосовой связи. Скажите: проверка прошла.";
        let prompt = self.voice_prompt_text();
        let prompt = (!prompt.is_empty()).then_some(prompt.as_str());
        let reply = self.start_dialog(text, prompt).await?;
        if reply.get("ok").and_then(Value::as_bool) == Some(true) {
            return Ok("Голосовой диалог запущен. Ответьте на вопрос колонке.".into());
        }
        let reason = reply
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        Ok(refusal_text(reason).to_owned())
    }

    /// Сценарий «Спросить голосом»: сначала `dialog.announce`, затем
    /// `dialog.listen` только при успешном объявлении, затем ожидание
    /// события `dialog.listening` с source = plugin:android-tv.
    pub(crate) async fn run_ask_voice(&self) -> Result<String, String> {
        let announced = self
            .announce_text_for_action("Что сделать с телевизором?")
            .await?;
        if !announced {
            return Ok(
                "Вопрос не озвучен: сейчас тихий режим, выключен звук или колонка занята.".into(),
            );
        }
        let Some(host) = self.host_link() else {
            return Err("Нет связи с ядром для голосового слушания".into());
        };
        let token = voice_lock(self).arm_listen();
        let reply = host
            .call("dialog.listen", json!({}), DIALOG_LISTEN_TIMEOUT)
            .await;
        let accepted = match reply {
            Ok(value) => value.as_bool().unwrap_or(false),
            Err(error) => {
                voice_lock(self).cancel_listen_wait(token);
                return Err(error);
            }
        };
        if !accepted {
            voice_lock(self).cancel_listen_wait(token);
            return Ok(
                "Не удалось начать слушание: микрофон выключен, идёт звонок или включён режим «Не беспокоить»."
                    .into(),
            );
        }
        let deadline = now_ms().saturating_add(LISTEN_CONFIRM_WAIT_MS);
        loop {
            if voice_lock(self).listen_confirmed(token) {
                return Ok("Слушаю. Скажите команду для телевизора.".into());
            }
            if now_ms() >= deadline {
                voice_lock(self).cancel_listen_wait(token);
                return Ok(
                    "Запрос на слушание принят, но подтверждение от колонки не пришло.".into(),
                );
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Переформулировка ответа моделью с откатом к исходному шаблону.
    pub(crate) async fn rephrase_or_original(&self, text: &str) -> String {
        let original = text.trim();
        if original.is_empty()
            || !self.setting_bool("voice_rephrase", false)
            || !self.info_flag("dialog_rephrase")
            || original.len() > 8192
        {
            return original.to_owned();
        }
        let Some(host) = self.host_link() else {
            return original.to_owned();
        };
        match host
            .call(
                "dialog.rephrase",
                json!({"prompt": REPHRASE_PROMPT, "text": original}),
                REPHRASE_TIMEOUT,
            )
            .await
        {
            Ok(Value::String(value)) => {
                let value = value.trim();
                if value.is_empty() {
                    original.to_owned()
                } else {
                    truncate_chars(value, 600)
                }
            }
            Ok(_) => original.to_owned(),
            Err(error) => {
                eprintln!("android-tv: dialog.rephrase недоступен, оставлен шаблон: {error}");
                original.to_owned()
            }
        }
    }

    /// Голосовая команда из wake-сценария API 2. Обычные команды Алисы
    /// по-прежнему обслуживает локальный слушатель, поэтому здесь только
    /// явно переданный `voice.command` с фильтром доступа.
    pub(crate) async fn handle_voice_command(
        self: &Arc<Self>,
        params: Value,
    ) -> Result<Value, String> {
        self.on_new_command("новая голосовая команда");
        let text = params
            .get("text")
            .or_else(|| params.get("phrase"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if text.is_empty() {
            return Ok(json!({"status": "declined"}));
        }
        let stored = self.rules.list();
        let Some(matched) = commands::match_command(text, &stored) else {
            return Ok(json!({"status": "declined"}));
        };
        let speaker = params.get("speaker");
        let recognized = params.get("recognized").and_then(Value::as_bool);
        if !commands::access_allows(&matched, speaker, recognized) {
            eprintln!(
                "android-tv: команда {} недоступна этому говорящему",
                matched.id
            );
            return Ok(json!({
                "status": "declined",
                "answer": "Эта команда недоступна для этого говорящего."
            }));
        }
        match self
            .execute_user_action(&matched.action, &matched.captures)
            .await
        {
            Ok(()) => {
                let template = commands::substitute(&matched.success_reply, &matched.captures);
                let reply = self.rephrase_or_original(&template).await;
                self.record_result(&matched.name, true, &reply, "");
                let source = params.get("source").and_then(Value::as_str).unwrap_or("");
                let mut answer = reply.clone();
                if self.setting_bool("voice_feedback", false)
                    && !reply.is_empty()
                    && source != "assistant"
                {
                    if self.announce_text_background(&reply).await.unwrap_or(false) {
                        answer.clear();
                    }
                }
                Ok(json!({"status": "handled", "answer": answer}))
            }
            Err(error) => {
                eprintln!("android-tv: выполнение {}: {error}", matched.id);
                let template = commands::substitute(&matched.error_reply, &matched.captures);
                let reply = self.rephrase_or_original(&template).await;
                self.record_result(&matched.name, false, &reply, &error);
                self.arm_followup(&error, &reply);
                let source = params.get("source").and_then(Value::as_str).unwrap_or("");
                let mut answer = reply.clone();
                if self.setting_bool("voice_feedback", false)
                    && !reply.is_empty()
                    && source != "assistant"
                {
                    if self.announce_text_background(&reply).await.unwrap_or(false) {
                        answer.clear();
                    }
                }
                Ok(json!({"status": "failed", "answer": answer}))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_followup_waits_only_for_safe_end_reasons() {
        let mut state = VoiceState::default();
        assert!(state.arm_followup("Что сделать?".into()).is_some());
        assert!(state.has_pending());
        // Новая команда заменяет прежний вопрос, а не копит очередь.
        assert!(state.arm_followup("Повторить?".into()).is_some());
        assert_eq!(state.pending_question(), Some("Повторить?"));
        assert_eq!(state.on_dialog_ended("error"), None);
        assert!(!state.has_pending());

        assert!(state.arm_followup("Вопрос".into()).is_some());
        assert_eq!(state.on_dialog_ended("idle").as_deref(), Some("Вопрос"));
        assert!(!state.has_pending());

        assert!(state.arm_followup("Вопрос 2".into()).is_some());
        assert_eq!(
            state.on_dialog_ended("command").as_deref(),
            Some("Вопрос 2")
        );

        for reason in ["stop", "alice", "false_wake", "error", "unknown"] {
            assert!(state.arm_followup("Не должен".into()).is_some());
            assert_eq!(state.on_dialog_ended(reason), None);
        }
    }

    #[test]
    fn new_command_or_cancel_clears_pending_question() {
        let mut state = VoiceState::default();
        state.arm_followup("Один".into());
        assert!(state.cancel_all());
        assert!(!state.has_pending());
        assert_eq!(state.on_dialog_ended("idle"), None);

        state.arm_followup("Два".into());
        assert!(state.cancel_followup());
        assert!(!state.cancel_followup());
    }

    #[test]
    fn listening_confirmation_requires_plugin_source_and_timeout() {
        let mut state = VoiceState::default();
        let token = state.arm_listen();
        assert!(!state.on_dialog_listening("слово"));
        assert!(!state.listen_confirmed(token));
        let token = state.arm_listen();
        assert!(state.on_dialog_listening(PLUGIN_SOURCE));
        assert!(state.listen_confirmed(token));
        state.cancel_listen_wait(token);
        assert!(!state.listen_confirmed(token));
    }

    #[test]
    fn another_listening_source_cancels_pending_followup() {
        let mut state = VoiceState::default();
        state.arm_followup("Отложенный".into());
        let token = state.arm_listen();
        assert!(!state.on_dialog_listening("кнопка в настройках"));
        assert!(!state.has_pending());
        assert!(!state.listen_confirmed(token));
    }
}
