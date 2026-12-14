//! Фоновый поток: слушает Алису, перехватывает команды телевизору и отвечает её голосом.

use crate::{AndroidTv, alice, commands, commands::Command};
use jarvis_plugin_sdk::{Value, json};
use std::{
    net::{SocketAddr, TcpStream},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

const ALICE: &str = "127.0.0.1:9875";
const SNAPSHOT: Duration = Duration::from_millis(1000);

pub fn spawn(tv: Arc<AndroidTv>) {
    let spawned = thread::Builder::new()
        .name("alice".into())
        .spawn(move || run(tv));
    if let Err(e) = spawned {
        eprintln!("android-tv: не запущен поток Алисы: {e}");
    }
}

fn run(tv: Arc<AndroidTv>) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => return eprintln!("android-tv: runtime: {e}"),
    };
    let address: SocketAddr = ALICE.parse().expect("адрес Алисы");
    let mut last_request = String::new();
    loop {
        if let Err(e) = session(&tv, &runtime, address, &mut last_request) {
            eprintln!("android-tv: связь с Алисой: {e}");
        }
        thread::sleep(Duration::from_secs(3));
    }
}

fn session(
    tv: &AndroidTv,
    runtime: &tokio::runtime::Runtime,
    address: SocketAddr,
    last_request: &mut String,
) -> std::io::Result<()> {
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(2))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    alice::send(&mut stream, &alice::subscribe_frame())?;
    let connected = Instant::now();
    loop {
        let frame = alice::read_frame(&mut stream)?;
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

        // Один снимок настроек используется и для распознавания, и для ответа.
        let settings = tv.settings();
        let Some(command) = commands::parse(&heard.text, &settings) else {
            continue;
        };
        eprintln!("android-tv: команда {command:?}");
        alice::send(&mut stream, &alice::cancel_frame())?;

        if let Some(reply) = runtime.block_on(execute(tv, command, &settings))
            && !reply.is_empty()
        {
            thread::sleep(Duration::from_millis(200));
            alice::send(&mut stream, &alice::vocalize_frame(&reply))?;
        }
    }
}

fn message(settings: &Value, key: &str, default: &str) -> Option<String> {
    let text = settings
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or(default)
        .trim();
    (!text.is_empty()).then(|| text.to_owned())
}

async fn execute(tv: &AndroidTv, command: Command, settings: &Value) -> Option<String> {
    let (tool, args, success_key, success_default, error_key, error_default) = match command {
        Command::PowerOn => (
            "android_tv_power_on",
            json!({}),
            "success_tv_on",
            "",
            "error_tv_on",
            "Не удалось включить телевизор",
        ),
        Command::PowerOff => (
            "android_tv_power_off",
            json!({}),
            "success_tv_off",
            "",
            "error_tv_off",
            "Не удалось выключить телевизор",
        ),
        Command::Volume(volume) => (
            "android_tv_volume_set",
            json!({ "volume": volume }),
            "success_volume",
            "Готово",
            "error_volume",
            "Не удалось установить громкость",
        ),
        Command::OpenYoutube => (
            "android_tv_launch_app",
            json!({ "package": "com.google.android.youtube.tv" }),
            "success_youtube_open",
            "Готово",
            "error_youtube_open",
            "Не удалось открыть YouTube",
        ),
        Command::SearchYoutube(query) => (
            "android_tv_youtube_search",
            json!({ "query": query }),
            "success_youtube_search",
            "Готово",
            "error_youtube_search",
            "Не удалось выполнить поиск",
        ),
        Command::Home => (
            "android_tv_home",
            json!({}),
            "success_home",
            "Готово",
            "error_home",
            "Не удалось открыть главный экран",
        ),
        Command::Pause => (
            "android_tv_pause",
            json!({}),
            "success_pause",
            "Готово",
            "error_pause",
            "Не удалось поставить на паузу",
        ),
        Command::Resume => (
            "android_tv_resume",
            json!({}),
            "success_resume",
            "Готово",
            "error_resume",
            "Не удалось продолжить воспроизведение",
        ),
    };

    match tv.execute_tool(tool, args).await {
        Ok(_) => message(settings, success_key, success_default),
        Err(error) => {
            eprintln!("android-tv: {tool}: {error}");
            message(settings, error_key, error_default)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::message;
    use jarvis_plugin_sdk::json;

    #[test]
    fn empty_feedback_means_silence() {
        let settings = json!({ "success_volume": "", "error_volume": "   " });
        assert_eq!(message(&settings, "success_volume", "Готово"), None);
        assert_eq!(message(&settings, "error_volume", "Ошибка"), None);
    }

    #[test]
    fn feedback_is_independent_and_uses_defaults_only_when_missing() {
        let settings = json!({
            "success_volume": "Громкость установлена",
            "error_volume": "",
            "success_home": "Домой"
        });
        assert_eq!(
            message(&settings, "success_volume", "Готово"),
            Some("Громкость установлена".into())
        );
        assert_eq!(message(&settings, "error_volume", "Ошибка"), None);
        assert_eq!(
            message(&settings, "success_home", "Готово"),
            Some("Домой".into())
        );
        assert_eq!(
            message(&settings, "success_pause", "Готово"),
            Some("Готово".into())
        );
    }
}
