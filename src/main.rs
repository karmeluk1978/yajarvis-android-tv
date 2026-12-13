use jarvis_plugin_sdk::{Plugin, Response, Value, json, process};
use rsadb::{Device, Session, auth, transport};
use std::{path::PathBuf, time::Duration};

struct AndroidTv {
    settings: Value,
    key_dir: PathBuf,
}

impl AndroidTv {
    fn setting_string(&self, key: &str, fallback: &str) -> String {
        self.settings.get(key).and_then(Value::as_str).unwrap_or(fallback).to_owned()
    }

    fn setting_u64(&self, key: &str, fallback: u64) -> u64 {
        self.settings.get(key).and_then(Value::as_u64).unwrap_or(fallback)
    }

    async fn with_device<T, F>(&self, operation: F) -> Result<T, String>
    where
        F: for<'a> FnOnce(&'a Device<Session>) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<T, String>> + Send + 'a>>,
    {
        let host = self.setting_string("tv_host", "192.168.100.5");
        let port = self.setting_u64("tv_port", 5555);
        if host.is_empty() || host.len() > 253 || host.chars().any(|c| !(c.is_ascii_alphanumeric() || ".-:".contains(c))) {
            return Err("Некорректный адрес Android TV".into());
        }
        if !(1..=65535).contains(&port) {
            return Err("ADB-порт должен быть в диапазоне 1–65535".into());
        }

        std::fs::create_dir_all(&self.key_dir).map_err(|e| format!("Не удалось создать каталог ключей: {e}"))?;
        let paths = auth::KeyPaths::in_dir(&self.key_dir);
        let key = auth::load_or_generate(&paths, "yajarvis-android-tv").map_err(|e| format!("Ошибка ADB-ключа: {e}"))?;
        let timeout = Duration::from_secs(self.setting_u64("connect_timeout_secs", 8).clamp(2, 30));
        let endpoint = format!("{host}:{port}");
        let transport = tokio::time::timeout(timeout, transport::tcp::connect(&endpoint))
            .await.map_err(|_| "Истёк тайм-аут подключения к Android TV".to_string())?
            .map_err(|e| format!("Не удалось подключиться к {endpoint}: {e}"))?;
        let session = tokio::time::timeout(timeout, Session::connect(transport, &key, timeout))
            .await.map_err(|_| "Android TV не ответил на ADB-аутентификацию".to_string())?
            .map_err(|e| format!("ADB-авторизация не выполнена: {e}"))?;
        let device = Device::new(session);
        operation(&device).await
    }

    fn shell_quote(value: &str) -> Result<String, String> {
        if value.is_empty() || value.len() > 160 || value.chars().any(char::is_control) {
            return Err("Некорректное значение команды".into());
        }
        Ok(format!("'{}'", value.replace(''', "'\\''")))
    }
}

impl Plugin for AndroidTv {
    fn request(&self, method: &str, params: Value) -> Response<'_> {
        Box::pin(async move {
            match method {
                "command" => Ok(json!("Плагин Android TV загружен. Для управления используйте инструменты Android TV.")),
                "tool.android_tv_status" => {
                    self.with_device(|device| Box::pin(async move {
                        let model = device.getprop("ro.product.model").await.unwrap_or_default();
                        let manufacturer = device.getprop("ro.product.manufacturer").await.unwrap_or_default();
                        Ok(json!({"connected":true,"model":model,"manufacturer":manufacturer}))
                    })).await
                }
                "tool.android_tv_home" => {
                    self.with_device(|device| Box::pin(async move {
                        let output = device.shell("input keyevent 3").await.map_err(|e| e.to_string())?;
                        Ok(json!({"sent":true,"output":output.stdout_lossy()}))
                    })).await
                }
                "tool.android_tv_play_pause" => {
                    self.with_device(|device| Box::pin(async move {
                        let output = device.shell("input keyevent 85").await.map_err(|e| e.to_string())?;
                        Ok(json!({"sent":true,"output":output.stdout_lossy()}))
                    })).await
                }
                "tool.android_tv_volume_set" => {
                    let volume = params.get("volume").and_then(Value::as_u64).ok_or_else(|| "Параметр volume обязателен (0–100)".to_string())?;
                    if volume > 100 { return Err("Громкость должна быть от 0 до 100".into()); }
                    self.with_device(|device| Box::pin(async move {
                        let command = format!("cmd media_session volume --set {volume}");
                        let output = device.shell(&command).await.map_err(|e| e.to_string())?;
                        Ok(json!({"sent":true,"volume":volume,"output":output.stdout_lossy()}))
                    })).await
                }
                "tool.android_tv_launch_app" => {
                    let package = params.get("package").and_then(Value::as_str).ok_or_else(|| "Параметр package обязателен".to_string())?.to_owned();
                    if package.len() > 160 || !package.split('.').all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')) {
                        return Err("Некорректный package ID".into());
                    }
                    self.with_device(|device| Box::pin(async move {
                        let command = format!("monkey -p {} 1", Self::shell_quote(&package)?);
                        let output = device.shell(&command).await.map_err(|e| e.to_string())?;
                        Ok(json!({"sent":true,"package":package,"output":output.stdout_lossy()}))
                    })).await
                }
                "tool.android_tv_youtube_search" => {
                    let query = params.get("query").and_then(Value::as_str).ok_or_else(|| "Параметр query обязателен".to_string())?.to_owned();
                    let encoded = urlencoding::encode(&query).into_owned();
                    self.with_device(|device| Box::pin(async move {
                        let command = format!("am start -a android.intent.action.VIEW -d {}", Self::shell_quote(&format!("https://www.youtube.com/results?search_query={encoded}"))?);
                        let output = device.shell(&command).await.map_err(|e| e.to_string())?;
                        Ok(json!({"sent":true,"query":query,"output":output.stdout_lossy()}))
                    })).await
                }
                _ => Err(format!("Неизвестный метод плагина: {method}")),
            }
        })
    }

    fn tools(&self) -> Vec<Value> {
        vec![
            json!({"name":"android_tv_status","description":"Проверить подключение к Android TV и получить модель телевизора.","parameters":{"type":"object","properties":{},"additionalProperties":false}}),
            json!({"name":"android_tv_home","description":"Перейти на главный экран Android TV.","parameters":{"type":"object","properties":{},"additionalProperties":false}}),
            json!({"name":"android_tv_play_pause","description":"Переключить воспроизведение или паузу на Android TV.","parameters":{"type":"object","properties":{},"additionalProperties":false}}),
            json!({"name":"android_tv_volume_set","description":"Установить громкость Android TV от 0 до 100.","parameters":{"type":"object","properties":{"volume":{"type":"integer","minimum":0,"maximum":100}},"required":["volume"],"additionalProperties":false}}),
            json!({"name":"android_tv_launch_app","description":"Запустить приложение Android TV по package ID.","parameters":{"type":"object","properties":{"package":{"type":"string","minLength":3,"maxLength":160}},"required":["package"],"additionalProperties":false}}),
            json!({"name":"android_tv_youtube_search","description":"Открыть поиск YouTube на Android TV по запросу пользователя.","parameters":{"type":"object","properties":{"query":{"type":"string","minLength":1,"maxLength":160}},"required":["query"],"additionalProperties":false}})
        ]
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::io::Result<()> {
    process::serve(|init| {
        let key_dir = std::env::current_dir().map_err(|e| e.to_string())?.join("keys");
        Ok(Box::new(AndroidTv { settings: Value::Object(init.settings), key_dir }))
    }).await
}
