//! Виджет главной, живая страница настроек и действия карточки плагина.

use crate::{
    AndroidTv,
    voice::{now_ms, truncate_chars},
};
use jarvis_plugin_sdk::{Value, json};
use std::{sync::atomic::Ordering, time::Duration};

const STATUS_TIMEOUT: Duration = Duration::from_secs(12);
const ACTION_IDS: &[&str] = &[
    "check",
    "test-voice",
    "ask-voice",
    "announce-status",
    "cancel",
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum StatusKind {
    #[default]
    Unknown,
    Checking,
    Online,
    Offline,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct CachedStatus {
    pub kind: StatusKind,
    pub host: String,
    pub port: u64,
    pub model: String,
    pub manufacturer: String,
    pub android_version: String,
    pub error: String,
    pub checked_at_ms: u64,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct LastResult {
    pub command: String,
    pub ok: bool,
    pub reply: String,
    pub error: String,
}

impl LastResult {
    pub(crate) fn short_status(&self) -> String {
        if self.command.is_empty() {
            return String::new();
        }
        let detail = if self.ok {
            if self.reply.is_empty() {
                "выполнено"
            } else {
                self.reply.as_str()
            }
        } else if self.error.is_empty() {
            if self.reply.is_empty() {
                "ошибка"
            } else {
                self.reply.as_str()
            }
        } else {
            self.error.as_str()
        };
        truncate_chars(&format!("{}: {}", self.command, detail), 160)
    }
}

pub(crate) fn spawn_status_refresh(tv: std::sync::Arc<AndroidTv>) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(900)).await;
        loop {
            if tv.stopped.load(Ordering::SeqCst) {
                break;
            }
            let _ = tv.refresh_status().await;
            for _ in 0..45 {
                if tv.stopped.load(Ordering::SeqCst) {
                    return;
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    });
}

impl AndroidTv {
    pub(crate) fn reset_status_cache(&self) {
        let host = self.setting_string("tv_host", "192.168.100.5");
        let port = self.setting_u64("tv_port", 5555);
        let mut status = self.status.write().unwrap_or_else(|e| e.into_inner());
        *status = CachedStatus {
            host,
            port,
            ..CachedStatus::default()
        };
    }

    pub(crate) fn status_snapshot(&self) -> CachedStatus {
        self.status
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn update_status(
        &self,
        kind: StatusKind,
        props: Option<(String, String, String)>,
        error: String,
    ) {
        let host = self.setting_string("tv_host", "192.168.100.5");
        let port = self.setting_u64("tv_port", 5555);
        let mut status = self.status.write().unwrap_or_else(|e| e.into_inner());
        status.kind = kind;
        status.host = host;
        status.port = port;
        status.error = truncate_chars(error.trim(), 240);
        status.checked_at_ms = now_ms();
        if let Some((model, manufacturer, android_version)) = props {
            status.model = truncate_chars(model.trim(), 80);
            status.manufacturer = truncate_chars(manufacturer.trim(), 80);
            status.android_version = truncate_chars(android_version.trim(), 40);
            status.error.clear();
        }
    }

    async fn query_status_props(&self) -> Result<(String, String, String), String> {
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
        Ok((model, manufacturer, android))
    }

    /// Single-flight проверка доступности Android TV с обновлением кэша.
    pub(crate) async fn refresh_status(&self) -> Result<CachedStatus, String> {
        if self
            .status_checking
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err("Проверка связи с Android TV уже идёт".into());
        }
        self.update_status(StatusKind::Checking, None, String::new());
        let result = match tokio::time::timeout(STATUS_TIMEOUT, self.query_status_props()).await {
            Ok(Ok(props)) => {
                self.update_status(StatusKind::Online, Some(props), String::new());
                Ok(self.status_snapshot())
            }
            Ok(Err(error)) => {
                self.update_status(StatusKind::Offline, None, error.clone());
                Err(error)
            }
            Err(_) => {
                let error = "Android TV не ответил вовремя".to_owned();
                self.update_status(StatusKind::Offline, None, error.clone());
                Err(error)
            }
        };
        self.status_checking.store(false, Ordering::SeqCst);
        result
    }

    pub(crate) fn status_message(&self) -> String {
        let status = self.status_snapshot();
        match status.kind {
            StatusKind::Unknown => "Android TV: состояние ещё не проверено".into(),
            StatusKind::Checking => "Android TV: проверяю подключение".into(),
            StatusKind::Online => {
                let model = if status.model.is_empty() {
                    "модель неизвестна"
                } else {
                    status.model.as_str()
                };
                let android = if status.android_version.is_empty() {
                    String::new()
                } else {
                    format!(", Android {}", status.android_version)
                };
                format!("Android TV на связи: {model}{android}")
            }
            StatusKind::Offline => {
                if status.error.is_empty() {
                    "Android TV недоступен".into()
                } else {
                    format!("Android TV недоступен: {}", status.error)
                }
            }
        }
    }

    pub(crate) fn record_result(&self, command: &str, ok: bool, reply: &str, error: &str) {
        let mut last = self.last_result.lock().unwrap_or_else(|e| e.into_inner());
        *last = Some(LastResult {
            command: truncate_chars(command.trim(), 120),
            ok,
            reply: truncate_chars(reply.trim(), 280),
            error: truncate_chars(error.trim(), 280),
        });
    }

    pub(crate) fn last_result_snapshot(&self) -> LastResult {
        self.last_result
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap_or_default()
    }

    pub(crate) fn widget_render(&self, _params: &Value) -> Value {
        let status = self.status_snapshot();
        let (badge, accent, tone, state_line) = match status.kind {
            StatusKind::Online => (
                "Онлайн",
                "ok",
                "ok",
                if status.android_version.is_empty() {
                    "ADB отвечает".to_owned()
                } else {
                    format!("Android {}", status.android_version)
                },
            ),
            StatusKind::Offline => (
                "Офлайн",
                "bad",
                "bad",
                if status.error.is_empty() {
                    "Нет связи".to_owned()
                } else {
                    truncate_chars(&status.error, 90)
                },
            ),
            StatusKind::Checking => ("Проверяю", "warn", "warn", "Идёт проверка ADB".into()),
            StatusKind::Unknown => (
                "Не проверено",
                "",
                "",
                "Проверка начнётся автоматически".into(),
            ),
        };
        let model = if status.model.is_empty() {
            "—".to_owned()
        } else {
            status.model.clone()
        };
        let host = if status.host.is_empty() {
            self.setting_string("tv_host", "192.168.100.5")
        } else {
            status.host.clone()
        };
        let port = if status.port == 0 {
            self.setting_u64("tv_port", 5555)
        } else {
            status.port
        };

        let last = self.last_result_snapshot();
        let last_value = if last.command.is_empty() {
            "—".to_owned()
        } else {
            last.command.clone()
        };
        let last_hint = if last.command.is_empty() {
            "Команды ещё не запускались".to_owned()
        } else {
            last.short_status()
        };
        let last_tone = if last.command.is_empty() {
            ""
        } else if last.ok {
            "ok"
        } else {
            "bad"
        };

        let pending = self.has_pending_followup();
        let followup_enabled = self.setting_bool("voice_followup", false);
        let voice_value = if pending {
            "Ждёт уточнения"
        } else if followup_enabled {
            "Уточнение включено"
        } else {
            "Уточнение выключено"
        };
        let voice_tone = if pending { "warn" } else { "" };
        let voice_status = self.voice_status_text();
        let voice_hint = if voice_status.is_empty() {
            if followup_enabled {
                "Вопрос будет задан после безопасного завершения разговора".to_owned()
            } else {
                "Включается в настройках плагина".to_owned()
            }
        } else {
            truncate_chars(&voice_status, 120)
        };

        json!({
            "title": "Android TV",
            "subtitle": format!("{host}:{port}"),
            "badge": badge,
            "accent": accent,
            "blocks": [
                {
                    "type": "stat",
                    "value": model,
                    "label": "Телевизор",
                    "hint": state_line,
                    "tone": tone
                },
                {
                    "type": "list",
                    "items": [
                        {
                            "label": "ADB",
                            "value": format!("{host}:{port}"),
                            "hint": state_line,
                            "tone": tone
                        },
                        {
                            "label": "Последняя команда",
                            "value": last_value,
                            "hint": last_hint,
                            "tone": last_tone
                        },
                        {
                            "label": "Голос",
                            "value": voice_value,
                            "hint": voice_hint,
                            "tone": voice_tone
                        }
                    ]
                },
                {
                    "type": "actions",
                    "items": [
                        {"label": "Обновить", "action": "refresh", "primary": true},
                        {"label": "Проверить голосом", "action": "test-voice"},
                        {"label": "Спросить голосом", "action": "ask-voice"},
                        {"label": "Отменить", "action": "cancel"}
                    ]
                }
            ]
        })
    }

    pub(crate) async fn widget_action(&self, params: &Value) -> Result<Value, String> {
        let action = params.get("action").and_then(Value::as_str).unwrap_or("");
        let message = match action {
            "refresh" | "check" => match self.refresh_status().await {
                Ok(_) => self.status_message(),
                Err(error) => format!("Не удалось проверить связь: {error}"),
            },
            "test-voice" => match self.run_test_voice().await {
                Ok(message) => message,
                Err(error) => format!("Не удалось запустить голосовой диалог: {error}"),
            },
            "ask-voice" => match self.run_ask_voice().await {
                Ok(message) => message,
                Err(error) => format!("Не удалось задать голосовой вопрос: {error}"),
            },
            "cancel" => {
                if self.cancel_voice_actions().await {
                    "Голосовое действие отменено.".to_owned()
                } else {
                    "Активных голосовых действий нет.".to_owned()
                }
            }
            _ => return Err(format!("Неизвестное действие виджета: {action}")),
        };
        Ok(json!({"message": truncate_chars(message.trim(), 200)}))
    }

    pub(crate) fn panel_state(&self) -> Value {
        let mut message = self.status_message();
        let voice = self.voice_status_text();
        if self.has_pending_followup() {
            message.push_str(". Отложенный голосовой вопрос ожидает завершения разговора");
        } else if !voice.is_empty() {
            message.push_str(". Голос: ");
            message.push_str(&voice);
        }
        json!({
            "message": truncate_chars(&message, 480),
            "visible": ACTION_IDS,
        })
    }

    pub(crate) async fn panel_action(&self, params: &Value) -> Result<Value, String> {
        let action = params.get("action").and_then(Value::as_str).unwrap_or("");
        let message = match action {
            "check" => match self.refresh_status().await {
                Ok(_) => self.status_message(),
                Err(error) => format!("Не удалось проверить связь: {error}"),
            },
            "test-voice" => match self.run_test_voice().await {
                Ok(message) => message,
                Err(error) => format!("Не удалось запустить голосовой диалог: {error}"),
            },
            "ask-voice" => match self.run_ask_voice().await {
                Ok(message) => message,
                Err(error) => format!("Не удалось задать голосовой вопрос: {error}"),
            },
            "announce-status" => {
                let status = self.status_snapshot();
                let text = match status.kind {
                    StatusKind::Online => {
                        let model = if status.model.is_empty() {
                            "Android TV"
                        } else {
                            status.model.as_str()
                        };
                        format!("Телевизор {model} на связи.")
                    }
                    StatusKind::Checking => "Проверяю подключение к телевизору.".to_owned(),
                    StatusKind::Unknown => "Состояние телевизора ещё не проверено.".to_owned(),
                    StatusKind::Offline => {
                        if status.error.is_empty() {
                            "Телевизор сейчас недоступен.".to_owned()
                        } else {
                            format!(
                                "Телевизор недоступен: {}",
                                truncate_chars(&status.error, 120)
                            )
                        }
                    }
                };
                match self.announce_text_for_action(&text).await {
                    Ok(true) => "Состояние озвучено.".to_owned(),
                    Ok(false) => {
                        "Не удалось озвучить: ночной режим, выключен звук или колонка занята."
                            .to_owned()
                    }
                    Err(error) => format!("Ошибка озвучивания: {error}"),
                }
            }
            "cancel" => {
                if self.cancel_voice_actions().await {
                    "Голосовые действия отменены.".to_owned()
                } else {
                    "Активных голосовых действий нет.".to_owned()
                }
            }
            _ => return Err("Неизвестное действие карточки плагина".into()),
        };
        Ok(json!({
            "message": truncate_chars(message.trim(), 500),
            "visible": ACTION_IDS,
        }))
    }

    /// Живая страница: подсказки и скрытие полей по возможностям ядра.
    pub(crate) fn page_render(&self, params: &Value) -> Value {
        let values = params.get("values").and_then(Value::as_object);
        let stored = self.rules.list();
        let enabled = stored
            .iter()
            .filter(|command| command.get("enabled").and_then(Value::as_bool) != Some(false))
            .count();
        let status = self.status_message();
        let pending = self.has_pending_followup();
        let followup_enabled = values
            .and_then(|v| v.get("voice_followup"))
            .and_then(Value::as_bool)
            .unwrap_or_else(|| self.setting_bool("voice_followup", false));
        let followup_hint = if pending {
            "Отложенный вопрос уже ждёт безопасного завершения текущего разговора. Новая команда или отмена уберут его."
        } else if followup_enabled {
            "После ошибки плагин запомнит один вопрос и задаст его отдельным разговором после dialog.ended (idle или command). Нужно согласие «Начинать голосовой диалог»."
        } else {
            "Выключено. Включите, чтобы после ошибки команды задать один уточняющий вопрос отдельным разговором."
        };
        let prompt_supported = self.info_flag("dialog_prompt");
        let rephrase_supported = self.info_flag("dialog_rephrase");
        let rephrase_enabled = values
            .and_then(|v| v.get("voice_rephrase"))
            .and_then(Value::as_bool)
            .unwrap_or_else(|| self.setting_bool("voice_rephrase", false));
        let mut fields = serde_json::Map::new();
        fields.insert(
            "tv_host".into(),
            json!({"hint": truncate_chars(&format!("{status}. Тайм-аут: {} с.", self.setting_u64("connect_timeout_secs", 8)), 400)}),
        );
        fields.insert(
            "commands".into(),
            json!({"hint": truncate_chars(&format!(
                "Настроено команд: {} (включено {}). Одна запись — одна команда; DSL описан в HELP.md.",
                stored.len(), enabled
            ), 400)}),
        );
        fields.insert("voice_followup".into(), json!({"hint": followup_hint}));
        fields.insert(
            "voice_followup_question".into(),
            json!({"hidden": !followup_enabled, "hint": "До 600 символов. {error} подставит краткое описание ошибки."}),
        );
        let mut prompt_field = json!({
            "hint": if prompt_supported {
                "Используется в «Проверить голосом». Требуется согласие «Задавать стиль разговора»; если его нет, разговор запустится без стиля."
            } else {
                "Ядро не сообщило поддержку dialog.prompt — инструкция не будет отправлена."
            }
        });
        if !prompt_supported {
            prompt_field["hidden"] = json!(true);
        }
        fields.insert("voice_prompt".into(), prompt_field);
        fields.insert(
            "voice_profile".into(),
            json!({"hint": if self.setting_string("voice_profile", "").trim().is_empty() {
                "Пусто — активный ассистент колонки. Выберите профиль, если хотите озвучивать объявления другим голосом."
            } else {
                "Профиль будет передан в dialog.announce. Если он недоступен, объявление не прозвучит."
            }}),
        );
        fields.insert(
            "voice_rephrase".into(),
            json!({"hint": if !rephrase_supported {
                "Ядро не сообщило поддержку dialog.rephrase — будет использоваться исходный текст ответа."
            } else if rephrase_enabled {
                "Включено: ответы команд переформулируются моделью (запрос может быть платным), при сбое остаётся исходный текст."
            } else {
                "Выключено: используется исходный текст ответа. Включите, чтобы переформулировать ответы моделью (запрос может быть платным)."
            }}),
        );
        fields.insert(
            "voice_feedback".into(),
            json!({"hint": "Озвучивать результаты и ошибки голосовых команд через dialog.announce. Не действует во время активного разговора и в ночном режиме."}),
        );
        json!({"fields": fields})
    }
}
