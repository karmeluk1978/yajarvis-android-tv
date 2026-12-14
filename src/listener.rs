//! Фоновый поток: слушает Алису, перехватывает команды телевизору и отвечает её голосом.

use crate::{AndroidTv, alice, commands, commands::Command};
use jarvis_plugin_sdk::json;
use std::{
    net::{SocketAddr, TcpStream},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

const ALICE: &str = "127.0.0.1:9875";
/// Всё, что пришло сразу после подключения, считаем прошлым состоянием.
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
        // Без ID повтор того же события отличаем по тексту.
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
        let Some(command) = commands::parse(&heard.text, &tv.settings()) else {
            continue;
        };
        eprintln!("android-tv: команда {command:?}");
        alice::send(&mut stream, &alice::cancel_frame())?;
        let reply = runtime.block_on(execute(tv, command));
        thread::sleep(Duration::from_millis(200));
        alice::send(&mut stream, &alice::vocalize_frame(&reply))?;
    }
}

async fn execute(tv: &AndroidTv, command: Command) -> String {
    let (tool, args, done) = match command {
        Command::Volume(v) => (
            "android_tv_volume_set",
            json!({ "volume": v }),
            format!("Громкость телевизора {v}."),
        ),
        Command::OpenYoutube => (
            "android_tv_launch_app",
            json!({ "package": "com.google.android.youtube.tv" }),
            "Открываю ютуб.".into(),
        ),
        Command::SearchYoutube(query) => {
            let done = format!("Ищу на ютубе: {query}.");
            ("android_tv_youtube_search", json!({ "query": query }), done)
        }
        Command::Home => ("android_tv_home", json!({}), "Главный экран.".into()),
        Command::PlayPause => ("android_tv_play_pause", json!({}), "Готово.".into()),
    };
    match tv.execute_tool(tool, args).await {
        Ok(_) => done,
        Err(e) => {
            eprintln!("android-tv: {tool}: {e}");
            "Телевизор не ответил.".into()
        }
    }
}
