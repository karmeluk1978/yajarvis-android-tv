//! Background Alice listener: user-defined commands only.
use crate::{AndroidTv, alice, commands};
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

        let stored = tv.rules.list();
        let Some(command) = commands::match_command(&heard.text, &stored) else {
            continue;
        };
        eprintln!(
            "android-tv: пользовательская команда {} ({})",
            command.name, command.id
        );

        // Cancel Alice's default response for every matched command, including silent replies.
        alice::send(&mut stream, &alice::cancel_frame())?;
        let result = runtime.block_on(tv.execute_user_action(&command.action, &command.captures));
        let reply = match result {
            Ok(()) => commands::substitute(&command.success_reply, &command.captures),
            Err(error) => {
                eprintln!("android-tv: выполнение {}: {error}", command.id);
                commands::substitute(&command.error_reply, &command.captures)
            }
        };
        if !reply.trim().is_empty() {
            thread::sleep(Duration::from_millis(200));
            alice::send(&mut stream, &alice::vocalize_frame(reply.trim()))?;
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::commands;
    use jarvis_plugin_sdk::json;

    #[test]
    fn voice_reply_fields_are_independent_and_empty_means_silence() {
        let command = json!({
            "id":"test", "name":"test", "enabled":true,
            "recognition":{"type":"simple","mode":"exact","phrases":["тест"]},
            "action":{"type":"home"},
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
