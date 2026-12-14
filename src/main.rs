mod alice;
mod commands;
mod listener;

use jarvis_plugin_sdk::{Plugin, Response, Value, json, process};
use rsadb::{Device, Session, auth, transport};
use std::{
    path::PathBuf,
    sync::{Arc, RwLock},
    time::Duration,
};

struct AndroidTv {
    settings: RwLock<Value>,
    key_dir: PathBuf,
}

impl AndroidTv {
    /// Копия настроек: панель может менять их во время работы.
    fn settings(&self) -> Value {
        self.settings
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn setting_string(&self, key: &str, fallback: &str) -> String {
        self.settings()
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or(fallback)
            .to_owned()
    }

    fn setting_u64(&self, key: &str, fallback: u64) -> u64 {
        self.settings()
            .get(key)
            .and_then(Value::as_u64)
            .unwrap_or(fallback)
    }

    fn keycode_for_action(name: &str) -> Option<u32> {
        match name {
            "android_tv_power_on" => Some(224),  // KEYCODE_WAKEUP
            "android_tv_power_off" => Some(223), // KEYCODE_SLEEP
            "android_tv_home" => Some(3),        // KEYCODE_HOME
            "android_tv_pause" => Some(127),     // KEYCODE_MEDIA_PAUSE
            "android_tv_resume" => Some(126),    // KEYCODE_MEDIA_PLAY
            "android_tv_play_pause" => Some(85), // legacy KEYCODE_MEDIA_PLAY_PAUSE
            _ => None,
        }
    }

    async fn connect(&self) -> Result<Device<Session>, String> {
        let host = self.setting_string("tv_host", "192.168.100.5");
        let port = self.setting_u64("tv_port", 5555);
        if host.is_empty()
            || host.len() > 253
            || host
                .chars()
                .any(|c| !(c.is_ascii_alphanumeric() || ".-:".contains(c)))
        {
            return Err("Некорректный адрес Android TV".into());
        }
        if !(1..=65535).contains(&port) {
            return Err("ADB-порт должен быть в диапазоне 1–65535".into());
        }

        std::fs::create_dir_all(&self.key_dir)
            .map_err(|e| format!("Не удалось создать каталог ключей: {e}"))?;
        let paths = auth::KeyPaths::in_dir(&self.key_dir);
        let key = auth::load_or_generate(&paths, "yajarvis-android-tv")
            .map_err(|e| format!("Ошибка ADB-ключа: {e}"))?;
        let timeout = Duration::from_secs(self.setting_u64("connect_timeout_secs", 8).clamp(2, 30));
        let endpoint = format!("{host}:{port}");
        let transport = tokio::time::timeout(timeout, transport::tcp::connect(&endpoint))
            .await
            .map_err(|_| "Истёк тайм-аут подключения к Android TV".to_string())?
            .map_err(|e| format!("Не удалось подключиться к {endpoint}: {e}"))?;
        let session = tokio::time::timeout(timeout, Session::connect(transport, &key, timeout))
            .await
            .map_err(|_| "Android TV не ответил на ADB-аутентификацию".to_string())?
            .map_err(|e| format!("ADB-авторизация не выполнена: {e}"))?;
        Ok(Device::new(session))
    }

    fn shell_quote(value: &str) -> Result<String, String> {
        if value.is_empty() || value.len() > 200 || value.chars().any(char::is_control) {
            return Err("Некорректное значение команды".into());
        }
        Ok(format!("'{}'", value.replace('\'', "'\\''")))
    }

    fn parse_volume_range(output: &str) -> Result<(u32, u32), String> {
        let range = output
            .split_once("range [")
            .map(|(_, tail)| tail)
            .ok_or_else(|| format!("Не удалось определить диапазон громкости: {output}"))?;
        let range = range
            .split_once(']')
            .map(|(value, _)| value)
            .ok_or_else(|| format!("Некорректный диапазон громкости: {output}"))?;
        let (min, max) = range
            .split_once("..")
            .ok_or_else(|| format!("Некорректный диапазон громкости: {output}"))?;
        let min = min
            .trim()
            .parse::<u32>()
            .map_err(|_| "Некорректное минимальное значение громкости".to_string())?;
        let max = max
            .trim()
            .parse::<u32>()
            .map_err(|_| "Некорректное максимальное значение громкости".to_string())?;
        if max <= min {
            return Err(format!("Недопустимый диапазон громкости: {min}..{max}"));
        }
        Ok((min, max))
    }

    fn percent_to_volume_index(percent: u64, min: u32, max: u32) -> u32 {
        let span = max - min;
        min + ((span as u64 * percent + 50) / 100) as u32
    }

    async fn execute_tool(&self, name: &str, args: Value) -> Result<Value, String> {
        match name {
            "android_tv_status" => {
                let device = self.connect().await?;
                let model = device.getprop("ro.product.model").await.unwrap_or_default();
                let manufacturer = device
                    .getprop("ro.product.manufacturer")
                    .await
                    .unwrap_or_default();
                let android = device
                    .getprop("ro.build.version.release")
                    .await
                    .unwrap_or_default();
                Ok(
                    json!({"connected":true,"model":model,"manufacturer":manufacturer,"android_version":android}),
                )
            }
            "android_tv_power_on"
            | "android_tv_power_off"
            | "android_tv_home"
            | "android_tv_pause"
            | "android_tv_resume"
            | "android_tv_play_pause" => {
                let device = self.connect().await?;
                let key = Self::keycode_for_action(name)
                    .ok_or_else(|| format!("Неизвестное действие Android TV: {name}"))?;
                let output = device
                    .shell(&format!("input keyevent {key}"))
                    .await
                    .map_err(|e| e.to_string())?;
                if !output.success() {
                    return Err(format!(
                        "Android TV отклонил команду: {}",
                        output.stderr_text()
                    ));
                }
                Ok(json!({"sent":true,"action":name,"output":output.stdout_text()}))
            }
            "android_tv_volume_set" => {
                let volume = args
                    .get("volume")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| "Параметр volume обязателен (0–100)".to_string())?;
                if volume > 100 {
                    return Err("Громкость должна быть от 0 до 100".into());
                }
                let device = self.connect().await?;
                let current = device
                    .shell("cmd media_session volume --get")
                    .await
                    .map_err(|e| e.to_string())?;
                if !current.success() {
                    return Err(format!(
                        "Не удалось прочитать диапазон громкости: {}",
                        current.stderr_text()
                    ));
                }
                let (min, max) = Self::parse_volume_range(&current.stdout_text())?;
                let index = Self::percent_to_volume_index(volume, min, max);
                let output = device
                    .shell(&format!("cmd media_session volume --show --set {index}"))
                    .await
                    .map_err(|e| e.to_string())?;
                if !output.success() {
                    return Err(format!(
                        "Не удалось установить громкость: {}",
                        output.stderr_text()
                    ));
                }
                Ok(
                    json!({"sent":true,"volume_percent":volume,"volume_index":index,"volume_min":min,"volume_max":max,"output":output.stdout_text()}),
                )
            }
            "android_tv_launch_app" => {
                let package = args
                    .get("package")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "Параметр package обязателен".to_string())?
                    .to_owned();
                if package.len() > 160
                    || !package.split('.').all(|p| {
                        !p.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                    })
                {
                    return Err("Некорректный package ID".into());
                }
                let device = self.connect().await?;
                let command = format!("monkey -p {} 1", Self::shell_quote(&package)?);
                let output = device.shell(&command).await.map_err(|e| e.to_string())?;
                if !output.success() {
                    return Err(format!(
                        "Не удалось запустить приложение: {}",
                        output.stderr_text()
                    ));
                }
                Ok(json!({"sent":true,"package":package,"output":output.stdout_text()}))
            }
            "android_tv_youtube_search" => {
                let query = args
                    .get("query")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "Параметр query обязателен".to_string())?
                    .trim()
                    .to_owned();
                if query.is_empty() || query.len() > 160 {
                    return Err("Поисковый запрос должен содержать 1–160 символов".into());
                }
                let encoded = urlencoding::encode(&query).into_owned();
                let url = format!("https://www.youtube.com/results?search_query={encoded}");
                let device = self.connect().await?;
                let command = format!(
                    "am start -a android.intent.action.VIEW -d {}",
                    Self::shell_quote(&url)?
                );
                let output = device.shell(&command).await.map_err(|e| e.to_string())?;
                if !output.success() {
                    return Err(format!(
                        "Не удалось открыть поиск YouTube: {}",
                        output.stderr_text()
                    ));
                }
                Ok(json!({"sent":true,"query":query,"output":output.stdout_text()}))
            }
            _ => Err(format!("Неизвестный инструмент Android TV: {name}")),
        }
    }
}

struct TvPlugin(Arc<AndroidTv>);

impl Plugin for TvPlugin {
    fn configure(&self, settings: jarvis_plugin_sdk::Map<String, Value>) {
        *self.0.settings.write().unwrap_or_else(|e| e.into_inner()) = Value::Object(settings);
    }

    fn request(&self, method: &str, params: Value) -> Response<'_> {
        let method = method.to_owned();
        Box::pin(async move {
            match method.as_str() {
                // null — «не моё»: фраза Джарвиса идёт дальше к модели.
                "command" => Ok(Value::Null),
                "tool" => {
                    let name = params
                        .get("name")
                        .and_then(Value::as_str)
                        .ok_or_else(|| "Вызов инструмента без имени".to_string())?;
                    let args = params
                        .get("arguments")
                        .cloned()
                        .unwrap_or_else(|| json!({}));
                    self.0.execute_tool(name, args).await
                }
                _ => Err(format!("Неизвестный метод плагина: {method}")),
            }
        })
    }

    fn tools(&self) -> Vec<Value> {
        vec![
            json!({"type":"function","name":"android_tv_status","description":"Проверить подключение к Android TV и получить модель телевизора.","parameters":{"type":"object","properties":{},"additionalProperties":false}}),
            json!({"type":"function","name":"android_tv_power_on","description":"Включить или разбудить Android TV.","parameters":{"type":"object","properties":{},"additionalProperties":false}}),
            json!({"type":"function","name":"android_tv_power_off","description":"Выключить или перевести Android TV в сон.","parameters":{"type":"object","properties":{},"additionalProperties":false}}),
            json!({"type":"function","name":"android_tv_home","description":"Перейти на главный экран Android TV.","parameters":{"type":"object","properties":{},"additionalProperties":false}}),
            json!({"type":"function","name":"android_tv_pause","description":"Поставить воспроизведение на паузу на Android TV.","parameters":{"type":"object","properties":{},"additionalProperties":false}}),
            json!({"type":"function","name":"android_tv_resume","description":"Продолжить воспроизведение на Android TV.","parameters":{"type":"object","properties":{},"additionalProperties":false}}),
            json!({"type":"function","name":"android_tv_play_pause","description":"Переключить воспроизведение или паузу на Android TV (совместимость).","parameters":{"type":"object","properties":{},"additionalProperties":false}}),
            json!({"type":"function","name":"android_tv_volume_set","description":"Установить громкость Android TV от 0 до 100.","parameters":{"type":"object","properties":{"volume":{"type":"integer","minimum":0,"maximum":100}},"required":["volume"],"additionalProperties":false}}),
            json!({"type":"function","name":"android_tv_launch_app","description":"Запустить приложение Android TV по package ID.","parameters":{"type":"object","properties":{"package":{"type":"string","minLength":3,"maxLength":160}},"required":["package"],"additionalProperties":false}}),
            json!({"type":"function","name":"android_tv_youtube_search","description":"Открыть поиск YouTube на Android TV по запросу пользователя.","parameters":{"type":"object","properties":{"query":{"type":"string","minLength":1,"maxLength":160}},"required":["query"],"additionalProperties":false}}),
        ]
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::io::Result<()> {
    process::serve(|init| {
        let key_dir = std::env::current_dir()
            .map_err(|e| e.to_string())?
            .join("keys");
        let tv = Arc::new(AndroidTv {
            settings: RwLock::new(Value::Object(init.settings)),
            key_dir,
        });
        listener::spawn(tv.clone());
        Ok(Box::new(TvPlugin(tv)))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::AndroidTv;

    #[test]
    fn parses_android_volume_range() {
        assert_eq!(
            AndroidTv::parse_volume_range("[V] volume is 7 in range [0..25]").unwrap(),
            (0, 25)
        );
        assert_eq!(
            AndroidTv::parse_volume_range("volume is 3 in range [1..15]").unwrap(),
            (1, 15)
        );
    }

    #[test]
    fn maps_percentage_to_native_volume_index() {
        assert_eq!(AndroidTv::percent_to_volume_index(0, 0, 25), 0);
        assert_eq!(AndroidTv::percent_to_volume_index(50, 0, 25), 13);
        assert_eq!(AndroidTv::percent_to_volume_index(100, 0, 25), 25);
        assert_eq!(AndroidTv::percent_to_volume_index(50, 1, 15), 8);
    }

    #[test]
    fn rejects_invalid_volume_ranges() {
        assert!(AndroidTv::parse_volume_range("volume unknown").is_err());
        assert!(AndroidTv::parse_volume_range("volume is 3 in range [5..5]").is_err());
    }

    #[test]
    fn power_and_media_actions_use_distinct_keycodes() {
        assert_eq!(
            AndroidTv::keycode_for_action("android_tv_power_on"),
            Some(224)
        );
        assert_eq!(
            AndroidTv::keycode_for_action("android_tv_power_off"),
            Some(223)
        );
        assert_eq!(AndroidTv::keycode_for_action("android_tv_pause"), Some(127));
        assert_eq!(
            AndroidTv::keycode_for_action("android_tv_resume"),
            Some(126)
        );
        assert_ne!(
            AndroidTv::keycode_for_action("android_tv_pause"),
            AndroidTv::keycode_for_action("android_tv_resume")
        );
        assert_eq!(AndroidTv::keycode_for_action("unknown"), None);
    }
}
