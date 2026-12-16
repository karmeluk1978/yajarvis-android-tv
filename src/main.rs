mod alice;
mod commands;
mod listener;
mod rules;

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
    rules: rules::RuleStore,
}

fn parse_volume(value: &str) -> Result<u8, String> {
    value
        .parse::<u8>()
        .ok()
        .filter(|volume| *volume <= 100)
        .ok_or_else(|| "Громкость должна быть числом 0–100".to_string())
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

    fn setting_bool(&self, key: &str, fallback: bool) -> bool {
        self.settings()
            .get(key)
            .and_then(Value::as_bool)
            .unwrap_or(fallback)
    }

    async fn execute_user_action(
        &self,
        action: &Value,
        captures: &std::collections::BTreeMap<String, String>,
    ) -> Result<(), String> {
        // Validate the complete action tree before connecting or performing any
        // step, so malformed later steps cannot cause partial execution.
        rules::validate_action(action)?;
        let execution = async {
            let device = self.connect().await?;
            let kind = action
                .get("type")
                .and_then(Value::as_str)
                .ok_or_else(|| "Не указан тип действия".to_string())?;
            match kind {
                "sequence" => {
                    let steps = action
                        .get("steps")
                        .and_then(Value::as_array)
                        .ok_or_else(|| "В последовательности отсутствуют шаги".to_string())?;
                    if steps.is_empty() || steps.len() > 10 {
                        return Err("Последовательность должна содержать от 1 до 10 шагов".into());
                    }
                    let mut total_delay_ms = 0u64;
                    for step in steps {
                        let delay = match step.get("delay_ms") {
                            None => 0,
                            Some(value) => value.as_u64().ok_or_else(|| {
                                "Пауза шага должна быть целым неотрицательным числом".to_string()
                            })?,
                        };
                        total_delay_ms = total_delay_ms.checked_add(delay).ok_or_else(|| {
                            "Суммарная пауза в цепочке превышает допустимый лимит".to_string()
                        })?;
                        if delay > 5000 || total_delay_ms > 15000 {
                            return Err(
                                "Пауза шага не должна превышать 5000 мс, суммарная пауза — 15000 мс"
                                    .into(),
                            );
                        }
                        self.execute_user_action_step(step, captures, &device)
                            .await?;
                        if delay > 0 {
                            tokio::time::sleep(Duration::from_millis(delay)).await;
                        }
                    }
                    Ok(())
                }
                _ => {
                    self.execute_user_action_step(action, captures, &device)
                        .await
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(20), execution)
            .await
            .map_err(|_| "Превышено общее время выполнения действия (20 секунд)".to_string())?
    }

    async fn execute_user_action_step(
        &self,
        action: &Value,
        captures: &std::collections::BTreeMap<String, String>,
        device: &Device<Session>,
    ) -> Result<(), String> {
        let kind = action
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| "Не указан тип действия".to_string())?;
        let field = |key: &str| -> Result<String, String> {
            let raw = action
                .get(key)
                .and_then(Value::as_str)
                .ok_or_else(|| format!("Не задан параметр {key}"))?;
            Ok(commands::substitute(raw, captures))
        };
        match kind {
            "key_event" => {
                let key = field("key")?;
                let tool = match key.as_str() {
                    "HOME" => "android_tv_home",
                    "BACK" => "android_tv_back",
                    "UP" => "android_tv_up",
                    "DOWN" => "android_tv_down",
                    "LEFT" => "android_tv_left",
                    "RIGHT" => "android_tv_right",
                    "ENTER" | "SELECT" => "android_tv_select",
                    "PLAY" => "android_tv_resume",
                    "PAUSE" => "android_tv_pause",
                    "POWER" => "android_tv_power_on",
                    "SLEEP" => "android_tv_power_off",
                    _ => return Err(format!("Клавиша {key} не входит в разрешённый список")),
                };
                self.execute_tool_on_device(tool, json!({}), device)
                    .await
                    .map(|_| ())
            }
            "set_volume" => {
                let value = parse_volume(&field("volume")?)?;
                self.execute_tool_on_device(
                    "android_tv_volume_set",
                    json!({"volume":value}),
                    device,
                )
                .await
                .map(|_| ())
            }
            "launch_app" => {
                let package = field("package")?;
                self.execute_tool_on_device(
                    "android_tv_launch_app",
                    json!({"package":package}),
                    device,
                )
                .await
                .map(|_| ())
            }
            "youtube_search" => {
                let query = field("query")?;
                self.execute_tool_on_device(
                    "android_tv_youtube_search",
                    json!({"query":query}),
                    device,
                )
                .await
                .map(|_| ())
            }
            "open_url" => {
                let raw_url = action
                    .get("url")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "Не задан параметр url".to_string())?;
                let url = commands::substitute_url(raw_url, captures);
                let parsed = url::Url::parse(&url).map_err(|_| "Некорректный URL".to_string())?;
                if !matches!(parsed.scheme(), "http" | "https") {
                    return Err("Разрешены только URL HTTP и HTTPS".into());
                }
                let output = device
                    .shell(&format!(
                        "am start -a android.intent.action.VIEW -d {}",
                        Self::shell_quote(parsed.as_str())?
                    ))
                    .await
                    .map_err(|e| e.to_string())?;
                if !output.success()
                    || Self::shell_output_indicates_failure(&output.stdout_text())
                    || Self::shell_output_indicates_failure(&output.stderr_text())
                {
                    return Err(format!(
                        "Не удалось открыть URL: {} {}",
                        output.stdout_text(),
                        output.stderr_text()
                    ));
                }
                Ok(())
            }
            "stop_app" => {
                let package = field("package")?;
                if package.len() > 160
                    || !package.split('.').all(|part| {
                        !part.is_empty()
                            && part.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                    })
                {
                    return Err("Некорректный package ID".into());
                }
                if Self::is_protected_system_package(&package) {
                    return Err(format!("Остановка системного пакета {package} запрещена"));
                }
                let output = device
                    .shell(&format!("am force-stop {}", Self::shell_quote(&package)?))
                    .await
                    .map_err(|e| e.to_string())?;
                if !output.success() {
                    return Err(format!(
                        "Не удалось остановить приложение: {}",
                        output.stderr_text()
                    ));
                }
                if self.setting_bool("verify_app_stop", true) {
                    Self::verify_app_stopped(device, &package).await?;
                }
                Ok(())
            }
            "home" => self
                .execute_tool_on_device("android_tv_home", json!({}), device)
                .await
                .map(|_| ()),
            _ => Err(format!("Тип действия {kind} не поддерживается")),
        }
    }

    fn panel_action(&self, params: Value) -> Result<Value, String> {
        if params.get("action").and_then(Value::as_str) != Some("manage-commands") {
            return Err("Неизвестное действие карточки".into());
        }
        let step = params
            .get("step")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let value = params
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let commands = self.rules.list();

        if step.is_empty() {
            return Ok(commands_menu_prompt(self.rules.draft().is_some()));
        }
        if step == "draft" {
            if value == "cancel" {
                self.rules.clear_draft()?;
                return Ok(json!({"message":"Черновик отменён."}));
            }
            if value != "resume" {
                return Err("Неизвестный выбор".into());
            }
            let draft = self.rules.draft().ok_or("Черновик не найден")?;
            return Ok(draft_prompt(
                &draft,
                draft["step"].as_str().ok_or("Нет шага черновика")?,
            ));
        }
        if step == "menu" {
            if self.rules.draft().is_some() && matches!(value, "add" | "edit" | "delete") {
                return Ok(panel_prompt(
                    "Сначала продолжите или удалите текущий черновик. Второй черновик не создаётся.",
                    "menu",
                    "Выберите действие",
                    "select",
                    commands_menu_prompt(true)["prompt"]["options"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default(),
                ));
            }
            match value {
                "resume-draft" => {
                    let draft = self.rules.draft().ok_or("Черновик не найден")?;
                    return Ok(draft_prompt(
                        &draft,
                        draft["step"].as_str().ok_or("Нет шага черновика")?,
                    ));
                }
                "cancel-draft" => {
                    self.rules.clear_draft()?;
                    return Ok(commands_menu_prompt(false));
                }
                "add" => {
                    let id = format!(
                        "cmd-{}",
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_nanos()
                    );
                    let draft = json!({"mode":"add","step":"name","command":{
                        "id":id,"name":"","enabled":true,"priority":0,
                        "recognition":{"type":"simple","mode":"contains","phrases":[]},
                        "action":{"type":"home"},"replies":{"success":"","error":""}
                    }});
                    self.rules.save_draft(draft.clone())?;
                    return Ok(draft_prompt(&draft, "name"));
                }
                "list" => return Ok(page_prompt(&commands, "list", 0)),
                "edit" | "delete" => {
                    if commands.is_empty() {
                        return Ok(json!({"message":"Список команд пуст."}));
                    }
                    return Ok(page_prompt(&commands, value, 0));
                }
                "test" => {
                    return Ok(panel_prompt(
                        "Проверка не запускает действие на телевизоре.",
                        "test-phrase",
                        "Проверочная фраза",
                        "text",
                        vec![],
                    ));
                }
                _ => return Err("Неизвестный пункт меню".into()),
            }
        }
        if step == "test-phrase" {
            let found = crate::commands::match_command(value, &commands);
            let message: String = match found {
                Some(found) => {
                    let captures = found
                        .captures
                        .iter()
                        .map(|(key, value)| format!("{key}={value}"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let detail = if captures.is_empty() {
                        String::new()
                    } else {
                        format!(" Параметры: {captures}.")
                    };
                    let message = format!(
                        "Совпадение: {} [{}]. Действие не запускалось.{}",
                        found.name, found.id, detail
                    );
                    message.chars().take(470).collect()
                }
                None => {
                    let conflicts = crate::commands::conflict_details(value, &commands);
                    if conflicts.is_empty() {
                        "Совпадений нет. Действие не запускалось.".into()
                    } else {
                        let details = conflicts
                            .iter()
                            .map(|(id, name, priority)| {
                                format!("{name} [{id}], приоритет {priority}")
                            })
                            .collect::<Vec<_>>()
                            .join("; ");
                        format!(
                            "Конфликт равных приоритетов: {details}. Повысите приоритет нужной команды или измените фразы. Действие не запускалось."
                        )
                    }
                }
            };
            return Ok(panel_prompt(
                &message,
                "menu",
                "Выберите действие",
                "select",
                vec![
                    choice("add", "Добавить"),
                    choice("list", "Список"),
                    choice("test", "Проверить ещё раз"),
                ],
            ));
        }
        if let Some((kind, page_text)) = step.split_once("-page-") {
            if !matches!(kind, "list" | "edit" | "delete") {
                return Err("Неизвестная страница списка".into());
            }
            if self.rules.draft().is_some() && matches!(kind, "edit" | "delete") {
                return Ok(commands_menu_prompt(true));
            }
            let start = page_text
                .parse::<usize>()
                .map_err(|_| "Некорректный номер страницы".to_string())?;
            if value == "back" {
                return Ok(commands_menu_prompt(self.rules.draft().is_some()));
            }
            if value == "next" {
                return Ok(page_prompt(
                    &commands,
                    kind,
                    start
                        .saturating_add(8)
                        .min(commands.len().saturating_sub(1)),
                ));
            }
            if value == "prev" {
                return Ok(page_prompt(&commands, kind, start.saturating_sub(8)));
            }
            let selected = commands
                .iter()
                .find(|c| c["id"].as_str() == Some(value))
                .cloned()
                .ok_or("Команда не найдена")?;
            match kind {
                "list" => {
                    let mut response = page_prompt(&commands, "list", start);
                    response["message"] = json!(command_detail(&selected));
                    return Ok(response);
                }
                "edit" => {
                    let draft = json!({"mode":"edit","step":"edit-section","command":selected});
                    self.rules.save_draft(draft.clone())?;
                    return Ok(draft_prompt(&draft, "edit-section"));
                }
                "delete" => {
                    self.rules.save_draft(
                        json!({"mode":"delete","step":"delete-confirm","selected_id":value}),
                    )?;
                    return Ok(panel_prompt(
                        "Удалить выбранную команду?",
                        "delete-confirm",
                        "Подтвердите",
                        "select",
                        vec![choice("yes", "Удалить"), choice("no", "Отмена")],
                    ));
                }
                _ => unreachable!(),
            }
        }
        if step == "edit-id" {
            if self.rules.draft().is_some() {
                return Ok(commands_menu_prompt(true));
            }
            let selected = commands
                .iter()
                .find(|c| c["id"].as_str() == Some(value))
                .cloned()
                .ok_or("Команда не найдена")?;
            let draft = json!({"mode":"edit","step":"edit-section","command":selected});
            self.rules.save_draft(draft.clone())?;
            return Ok(draft_prompt(&draft, "edit-section"));
        }
        if step == "delete-id" {
            if self.rules.draft().is_some() {
                return Ok(commands_menu_prompt(true));
            }
            if !commands.iter().any(|c| c["id"].as_str() == Some(value)) {
                return Err("Команда не найдена".into());
            }
            self.rules
                .save_draft(json!({"mode":"delete","step":"delete-confirm","selected_id":value}))?;
            return Ok(panel_prompt(
                "Удалить выбранную команду?",
                "delete-confirm",
                "Подтвердите",
                "select",
                vec![choice("yes", "Удалить"), choice("no", "Отмена")],
            ));
        }
        if step == "edit-section" {
            let mut draft = self
                .rules
                .draft()
                .ok_or("Черновик редактирования не найден")?;
            let next = match value {
                "name" => "name",
                "recognition" => "match-type",
                "action" => "action-type",
                "replies" => "success-reply",
                "availability" => "enabled",
                "priority" => "priority",
                _ => return Err("Выберите раздел команды".into()),
            };
            draft["section"] = json!(value);
            draft["step"] = json!(next);
            self.rules.save_draft(draft.clone())?;
            return Ok(draft_prompt(&draft, next));
        }
        if step == "section-confirm" {
            let draft = self
                .rules
                .draft()
                .ok_or("Черновик редактирования не найден")?;
            if value == "cancel" {
                self.rules.clear_draft()?;
                return Ok(json!({"message":"Изменения отменены."}));
            }
            if value != "save" {
                return Err("Выберите сохранить или отменить".into());
            }
            let command = draft
                .get("command")
                .cloned()
                .ok_or("В черновике нет команды")?;
            let id = command["id"].as_str().ok_or("Нет ID команды")?;
            let mut updated = self.rules.list();
            let pos = updated
                .iter()
                .position(|c| c["id"].as_str() == Some(id))
                .ok_or("Команда не найдена")?;
            updated[pos] = command;
            self.rules.replace(updated)?;
            self.rules.clear_draft()?;
            return Ok(json!({"message":"Раздел команды обновлён."}));
        }
        if step == "delete-confirm" {
            let draft = self.rules.draft().ok_or("Черновик удаления не найден")?;
            if value == "yes" {
                let id = draft["selected_id"].as_str().ok_or("Нет ID")?;
                let mut updated = self.rules.list();
                updated.retain(|c| c["id"].as_str() != Some(id));
                self.rules.replace(updated)?;
                self.rules.clear_draft()?;
                return Ok(json!({"message":"Команда удалена."}));
            }
            self.rules.clear_draft()?;
            return Ok(json!({"message":"Удаление отменено."}));
        }

        let mut draft = self
            .rules
            .draft()
            .ok_or("Черновик не найден. Начните заново.")?;
        let mut command = draft
            .get("command")
            .cloned()
            .ok_or("В черновике нет команды")?;
        let next = match step {
            "name" => {
                if value.trim().is_empty() || value.chars().count() > 120 {
                    return Err("Название: 1–120 символов".into());
                }
                command["name"] = json!(value.trim());
                "enabled"
            }
            "enabled" => {
                if !matches!(value, "yes" | "no") {
                    return Err("Выберите да или нет".into());
                }
                command["enabled"] = json!(value == "yes");
                "priority"
            }
            "priority" => {
                let priority = value
                    .parse::<i64>()
                    .map_err(|_| "Приоритет должен быть числом от -1000 до 1000".to_string())?;
                if !(-1000..=1000).contains(&priority) {
                    return Err("Приоритет должен быть от -1000 до 1000".into());
                }
                command["priority"] = json!(priority);
                "match-type"
            }
            "match-type" => match value {
                "simple" => {
                    command["recognition"] =
                        json!({"type":"simple","mode":"contains","phrases":[]});
                    "match-mode"
                }
                "regex" => {
                    command["recognition"] = json!({"type":"regex","pattern":""});
                    "regex-pattern"
                }
                _ => return Err("Неизвестный тип распознавания".into()),
            },
            "match-mode" => {
                if !matches!(value, "exact" | "contains") {
                    return Err("Неизвестный режим".into());
                }
                command["recognition"]["mode"] = json!(value);
                "phrases"
            }
            "phrases" => {
                let phrases = value
                    .lines()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(Value::from)
                    .collect::<Vec<_>>();
                if phrases.is_empty()
                    || phrases.len() > 50
                    || phrases.iter().any(|s| s.as_str().unwrap().len() > 160)
                {
                    return Err("Укажите 1–50 фраз, каждая до 160 символов".into());
                }
                command["recognition"]["phrases"] = json!(phrases);
                "action-type"
            }
            "regex-pattern" => {
                if !crate::commands::regex_is_valid(value) {
                    return Err("Некорректный RegEx: проверьте шаблон, длину (до 512 байт) и лимит в 10 групп".into());
                }
                command["recognition"]["pattern"] = json!(value);
                "action-type"
            }
            "action-type" => {
                let action = match value {
                    "key_event" => json!({"type":"key_event","key":"HOME"}),
                    "set_volume" => json!({"type":"set_volume","volume":"50"}),
                    "launch_app" => {
                        json!({"type":"launch_app","package":"com.google.android.youtube.tv"})
                    }
                    "youtube_search" => json!({"type":"youtube_search","query":"$1"}),
                    "open_url" => json!({"type":"open_url","url":"https://"}),
                    "stop_app" => {
                        json!({"type":"stop_app","package":"com.google.android.youtube.tv"})
                    }
                    "sequence" => json!({"type":"sequence","steps":[]}),
                    "home" => json!({"type":"home"}),
                    _ => return Err("Неизвестный тип действия".into()),
                };
                command["action"] = action;
                if value == "home" {
                    "success-reply"
                } else if value == "key_event" {
                    "action-key"
                } else {
                    "action-value"
                }
            }
            "action-key" => {
                if !matches!(
                    value,
                    "HOME"
                        | "BACK"
                        | "UP"
                        | "DOWN"
                        | "LEFT"
                        | "RIGHT"
                        | "ENTER"
                        | "SELECT"
                        | "PLAY"
                        | "PAUSE"
                        | "POWER"
                        | "SLEEP"
                ) {
                    return Err("Недопустимая клавиша".into());
                }
                command["action"]["key"] = json!(value);
                "success-reply"
            }
            "action-value" => {
                let field = match command["action"]["type"].as_str().unwrap_or("") {
                    "set_volume" => "volume",
                    "launch_app" | "stop_app" => "package",
                    "youtube_search" => "query",
                    "open_url" => "url",
                    "sequence" => "steps_compact",
                    _ => return Err("Неизвестное действие".into()),
                };
                if field == "steps_compact" {
                    let steps = commands::parse_compact_sequence(value)?;
                    command["action"]["steps"] = json!(steps);
                } else {
                    command["action"][field] = json!(value);
                }
                "success-reply"
            }
            "success-reply" => {
                command["replies"]["success"] = json!(value);
                "error-reply"
            }
            "error-reply" => {
                command["replies"]["error"] = json!(value);
                "confirm"
            }
            "confirm" => {
                if value == "cancel" {
                    self.rules.clear_draft()?;
                    return Ok(json!({"message":"Операция отменена."}));
                }
                if value != "save" {
                    return Err("Выберите сохранить или отменить".into());
                }
                let mode = draft["mode"].as_str().unwrap_or("add");
                let mut updated = self.rules.list();
                if mode == "edit" {
                    let id = command["id"].as_str().unwrap_or("");
                    let pos = updated
                        .iter()
                        .position(|c| c["id"].as_str() == Some(id))
                        .ok_or("Команда не найдена")?;
                    updated[pos] = command;
                } else {
                    updated.push(command);
                }
                self.rules.replace(updated)?;
                self.rules.clear_draft()?;
                return Ok(json!({"message":"Команда сохранена и сразу активирована."}));
            }
            _ => return Err(format!("Неизвестный шаг: {step}")),
        };
        let section = draft["section"].as_str().unwrap_or("");
        let section_finished = match section {
            "name" | "availability" | "priority" => true,
            "recognition" => next == "action-type",
            "action" => next == "success-reply",
            "replies" => next == "confirm",
            _ => false,
        };
        let next = if draft["mode"] == "edit" && section_finished {
            "section-confirm"
        } else {
            next
        };
        draft["command"] = command;
        draft["step"] = json!(next);
        self.rules.save_draft(draft.clone())?;
        Ok(draft_prompt(&draft, next))
    }
    fn keycode_for_action(name: &str) -> Option<u32> {
        match name {
            "android_tv_power_on" => Some(224),  // KEYCODE_WAKEUP
            "android_tv_power_off" => Some(223), // KEYCODE_SLEEP
            "android_tv_home" => Some(3),        // KEYCODE_HOME
            "android_tv_back" => Some(4),        // KEYCODE_BACK
            "android_tv_pause" => Some(127),     // KEYCODE_MEDIA_PAUSE
            "android_tv_resume" => Some(126),    // KEYCODE_MEDIA_PLAY
            "android_tv_play_pause" => Some(85), // legacy KEYCODE_MEDIA_PLAY_PAUSE
            "android_tv_up" => Some(19),         // KEYCODE_DPAD_UP
            "android_tv_down" => Some(20),       // KEYCODE_DPAD_DOWN
            "android_tv_left" => Some(21),       // KEYCODE_DPAD_LEFT
            "android_tv_right" => Some(22),      // KEYCODE_DPAD_RIGHT
            "android_tv_select" => Some(23),     // KEYCODE_DPAD_CENTER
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

    fn is_protected_system_package(package: &str) -> bool {
        matches!(
            package,
            "android"
                | "com.android.systemui"
                | "com.android.phone"
                | "com.android.settings"
                | "com.google.android.gms"
                | "com.google.android.gsf"
                | "com.google.android.permissioncontroller"
                | "com.google.android.packageinstaller"
        )
    }

    fn shell_output_indicates_failure(output: &str) -> bool {
        // Ignore arbitrary echoed request text, but catch common Android/Java
        // diagnostics even when they do not begin with "Error:".
        output.lines().any(|line| {
            let line = line.trim().to_ascii_lowercase();
            line.starts_with("error:")
                || line.starts_with("exception:")
                || line.starts_with("permission denial:")
                || line.starts_with("java.")
                || line.starts_with("android.")
                || line.starts_with("exception occurred while")
                || line.starts_with("error type ")
                || line.starts_with("unable to resolve")
                || line.starts_with("no activities found")
                || line.starts_with("monkey aborted")
        })
    }

    async fn verify_foreground_package(
        device: &Device<Session>,
        packages: &[&str],
    ) -> Result<String, String> {
        // Cold starts on Android TV (especially YouTube TV) can take several
        // seconds. Poll instead of treating the first delayed read as failure.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        loop {
            let last_error = match device.shell("dumpsys activity activities").await {
                Ok(output) if output.success() => {
                    let details = output.stdout_text();
                    if let Some(line) = details.lines().find(|line| {
                        let lower = line.to_ascii_lowercase();
                        let is_foreground_record = [
                            "topresumedactivity",
                            "mresumedactivity",
                            "resumedactivity",
                            "mcurrentfocus",
                            "mfocusedapp",
                        ]
                        .iter()
                        .any(|marker| lower.contains(marker));
                        is_foreground_record
                            && packages.iter().any(|package| line.contains(package))
                    }) {
                        return Ok(line.trim().to_owned());
                    }
                    "Приложение ещё не отображается на переднем плане".to_owned()
                }
                Ok(output) => output.stderr_text(),
                Err(error) => error.to_string(),
            };
            if tokio::time::Instant::now() >= deadline {
                return Err(format!(
                    "Команда запуска отправлена, но Android TV не подтвердил запуск приложения {} за 8 секунд. {}",
                    packages.join(" / "),
                    last_error
                ));
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
    }

    async fn verify_app_stopped(device: &Device<Session>, package: &str) -> Result<(), String> {
        tokio::time::sleep(Duration::from_millis(400)).await;
        let output = device
            .shell("ps -A")
            .await
            .map_err(|e| format!("Не удалось проверить остановку приложения: {e}"))?;
        if !output.success() {
            return Err(format!(
                "Не удалось проверить остановку приложения: {}",
                output.stderr_text()
            ));
        }
        let prefix = format!("{package}:");
        let still_running = output.stdout_text().lines().any(|line| {
            line.split_whitespace()
                .last()
                .is_some_and(|name| name == package || name.starts_with(&prefix))
        });
        if still_running {
            return Err(format!(
                "Команда остановки отправлена, но процесс {package} ещё работает"
            ));
        }
        Ok(())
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

    fn parse_volume_value(output: &str) -> Result<u32, String> {
        let tail = output
            .split_once("volume is ")
            .map(|(_, tail)| tail)
            .ok_or_else(|| format!("Не удалось прочитать текущее значение громкости: {output}"))?;
        tail.split_whitespace()
            .next()
            .unwrap_or_default()
            .parse::<u32>()
            .map_err(|_| format!("Некорректное значение громкости: {output}"))
    }

    fn percent_to_volume_index(percent: u64, min: u32, max: u32) -> u32 {
        let span = max - min;
        min + ((span as u64 * percent + 50) / 100) as u32
    }

    async fn execute_tool(&self, name: &str, args: Value) -> Result<Value, String> {
        let device = self.connect().await?;
        self.execute_tool_on_device(name, args, &device).await
    }

    async fn execute_tool_on_device(
        &self,
        name: &str,
        args: Value,
        device: &Device<Session>,
    ) -> Result<Value, String> {
        match name {
            "android_tv_status" => {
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
            | "android_tv_back"
            | "android_tv_pause"
            | "android_tv_resume"
            | "android_tv_play_pause"
            | "android_tv_up"
            | "android_tv_down"
            | "android_tv_left"
            | "android_tv_right"
            | "android_tv_select" => {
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
                let verify = device
                    .shell("cmd media_session volume --get")
                    .await
                    .map_err(|e| format!("Не удалось проверить громкость: {e}"))?;
                if !verify.success() {
                    return Err(format!(
                        "Не удалось прочитать установленную громкость: {}",
                        verify.stderr_text()
                    ));
                }
                let actual = Self::parse_volume_value(&verify.stdout_text())?;
                if actual != index {
                    return Err(format!(
                        "Телевизор сообщил громкость {actual}, ожидалось {index}"
                    ));
                }
                Ok(
                    json!({"sent":true,"verified":true,"volume_percent":volume,"volume_index":index,"volume_actual":actual,"volume_min":min,"volume_max":max,"output":output.stdout_text()}),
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
                let command = format!("monkey -p {} 1", Self::shell_quote(&package)?);
                let output = device.shell(&command).await.map_err(|e| e.to_string())?;
                if !output.success()
                    || Self::shell_output_indicates_failure(&output.stdout_text())
                    || Self::shell_output_indicates_failure(&output.stderr_text())
                {
                    return Err(format!(
                        "Не удалось запустить приложение: {} {}",
                        output.stdout_text(),
                        output.stderr_text()
                    ));
                }
                let verified = if self.setting_bool("verify_app_launch", true) {
                    Some(Self::verify_foreground_package(device, &[&package]).await?)
                } else {
                    None
                };
                Ok(
                    json!({"sent":true,"verified":verified.is_some(),"package":package,"foreground":verified,"output":output.stdout_text()}),
                )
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
                let command = format!(
                    "am start -a android.intent.action.VIEW -d {}",
                    Self::shell_quote(&url)?
                );
                let output = device.shell(&command).await.map_err(|e| e.to_string())?;
                if !output.success()
                    || Self::shell_output_indicates_failure(&output.stdout_text())
                    || Self::shell_output_indicates_failure(&output.stderr_text())
                {
                    return Err(format!(
                        "Не удалось открыть поиск YouTube: {} {}",
                        output.stdout_text(),
                        output.stderr_text()
                    ));
                }
                let verified = if self.setting_bool("verify_app_launch", true) {
                    Some(
                        Self::verify_foreground_package(
                            device,
                            &[
                                "com.google.android.youtube.tv",
                                "com.google.android.youtube",
                            ],
                        )
                        .await?,
                    )
                } else {
                    None
                };
                Ok(
                    json!({"sent":true,"verified":verified.is_some(),"query":query,"foreground":verified,"output":output.stdout_text()}),
                )
            }
            _ => Err(format!("Неизвестный инструмент Android TV: {name}")),
        }
    }
}

fn choice(value: &str, label: &str) -> Value {
    json!({"value":value,"label":label})
}

fn commands_menu_prompt(has_draft: bool) -> Value {
    let mut options = vec![
        choice("add", "Добавить команду"),
        choice("list", "Список команд"),
        choice("edit", "Редактировать"),
        choice("delete", "Удалить"),
        choice("test", "Проверить фразу"),
    ];
    if has_draft {
        options.push(choice("resume-draft", "Продолжить черновик"));
        options.push(choice("cancel-draft", "Удалить черновик"));
    }
    panel_prompt(
        if has_draft {
            "Настройка пользовательских команд. Есть незавершённый черновик."
        } else {
            "Настройка пользовательских команд."
        },
        "menu",
        "Выберите действие",
        "select",
        options,
    )
}

fn panel_prompt(message: &str, step: &str, label: &str, kind: &str, options: Vec<Value>) -> Value {
    let mut prompt = json!({"step":step,"label":label,"type":kind});
    if !options.is_empty() {
        prompt["options"] = json!(options);
    }
    json!({"message":message,"prompt":prompt})
}

fn page_prompt(commands: &[Value], kind: &str, start: usize) -> Value {
    const PAGE: usize = 8;
    let end = start.saturating_add(PAGE).min(commands.len());
    let mut options = Vec::new();
    let mut lines = Vec::new();
    for (index, command) in commands.iter().enumerate().take(end).skip(start) {
        let id = command["id"].as_str().unwrap_or("");
        let name = command["name"].as_str().unwrap_or("Без названия");
        let short_name: String = name.chars().take(28).collect();
        let short_id: String = id.chars().take(10).collect();
        lines.push(format!(
            "{}. {} [{}]{}",
            index + 1,
            short_name,
            short_id,
            if command["enabled"].as_bool() == Some(false) {
                " выкл."
            } else {
                ""
            }
        ));
        options.push(choice(id, &short_name));
    }
    if start > 0 {
        options.push(choice("prev", "← Назад"));
    }
    if end < commands.len() {
        options.push(choice("next", "Далее →"));
    }
    options.push(choice("back", "В меню"));
    let title = match kind {
        "edit" => "Выберите команду для редактирования",
        "delete" => "Выберите команду для удаления",
        _ => "Список пользовательских команд",
    };
    panel_prompt(
        &format!(
            "{title} ({}/{})\n{}",
            if commands.is_empty() {
                0
            } else {
                start.saturating_add(1)
            },
            commands.len(),
            lines.join("\n")
        ),
        &format!("{kind}-page-{start}"),
        "Команды",
        "select",
        options,
    )
}

fn command_detail(command: &Value) -> String {
    let recognition = &command["recognition"];
    let match_text = match recognition["type"].as_str().unwrap_or("") {
        "simple" => recognition["phrases"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default(),
        "regex" => recognition["pattern"].as_str().unwrap_or("").to_owned(),
        _ => String::new(),
    };
    let mut text = format!(
        "{} [{}]\nАктивна: {} · приоритет: {}\nРаспознавание: {}\nДействие: {}\nУспех: {}\nОшибка: {}",
        command["name"].as_str().unwrap_or("Без названия"),
        command["id"].as_str().unwrap_or("?"),
        command["enabled"].as_bool().unwrap_or(false),
        command["priority"].as_i64().unwrap_or(0),
        match_text,
        command["action"]["type"].as_str().unwrap_or("?"),
        command["replies"]["success"].as_str().unwrap_or(""),
        command["replies"]["error"].as_str().unwrap_or("")
    );
    if text.chars().count() > 470 {
        text = text.chars().take(467).collect::<String>() + "...";
    }
    text
}

fn draft_prompt(draft: &Value, step: &str) -> Value {
    let action_type = draft["command"]["action"]["type"].as_str().unwrap_or("");
    match step {
        "edit-section" => panel_prompt(
            "Выберите только тот раздел, который требуется изменить. Остальные параметры сохранятся без изменений.",
            step,
            "Раздел команды",
            "select",
            vec![
                choice("name", "Название"),
                choice("recognition", "Распознавание и фразы"),
                choice("action", "Действие телевизора"),
                choice("replies", "Голосовые ответы"),
                choice("availability", "Активность команды"),
                choice("priority", "Приоритет"),
            ],
        ),
        "section-confirm" => panel_prompt(
            "Сохранить изменения только выбранного раздела? Остальные настройки команды не изменяются.",
            step,
            "Подтверждение",
            "select",
            vec![choice("save", "Сохранить"), choice("cancel", "Отмена")],
        ),
        "delete-confirm" => panel_prompt(
            "Удалить выбранную команду?",
            step,
            "Подтверждение",
            "select",
            vec![choice("yes", "Удалить"), choice("no", "Отмена")],
        ),
        "name" => panel_prompt(
            "Введите название команды.",
            step,
            "Название",
            "text",
            vec![],
        ),
        "enabled" => panel_prompt(
            "Включить эту команду?",
            step,
            "Активна",
            "select",
            vec![choice("yes", "Да"), choice("no", "Нет")],
        ),
        "priority" => panel_prompt(
            "Приоритет от -1000 до 1000. Чем выше число, тем выше приоритет.",
            step,
            "Приоритет",
            "text",
            vec![],
        ),
        "match-type" => panel_prompt(
            "Выберите способ распознавания.",
            step,
            "Распознавание",
            "select",
            vec![choice("simple", "Простые фразы"), choice("regex", "RegEx")],
        ),
        "match-mode" => panel_prompt(
            "Выберите режим совпадения.",
            step,
            "Режим",
            "select",
            vec![
                choice("exact", "Полное совпадение"),
                choice("contains", "Фраза содержится в тексте"),
            ],
        ),
        "phrases" => panel_prompt(
            "Введите фразы и синонимы, по одной на строку.",
            step,
            "Фразы",
            "text",
            vec![],
        ),
        "regex-pattern" => panel_prompt(
            "Введите регулярное выражение Rust regex. Группы доступны как $1 и $имя.",
            step,
            "RegEx",
            "text",
            vec![],
        ),
        "action-type" => panel_prompt(
            "Выберите действие телевизора.",
            step,
            "Действие",
            "select",
            vec![
                choice("key_event", "Нажать клавишу"),
                choice("set_volume", "Установить громкость"),
                choice("launch_app", "Запустить приложение"),
                choice("youtube_search", "Поиск YouTube"),
                choice("open_url", "Открыть URL"),
                choice("stop_app", "Остановить приложение"),
                choice("home", "Главный экран"),
                choice("sequence", "Последовательность действий"),
            ],
        ),
        "action-key" => panel_prompt(
            "Выберите разрешённую клавишу.",
            step,
            "Клавиша",
            "select",
            [
                "HOME", "BACK", "UP", "DOWN", "LEFT", "RIGHT", "ENTER", "SELECT", "PLAY", "PAUSE",
                "POWER", "SLEEP",
            ]
            .iter()
            .map(|k| choice(k, k))
            .collect(),
        ),
        "action-value" => {
            let (label, message) = match action_type {
                "set_volume" => (
                    "Громкость 0–100 или $1",
                    "Можно указать число или группу RegEx.",
                ),
                "launch_app" | "stop_app" => {
                    ("Package ID", "Например com.google.android.youtube.tv.")
                }
                "youtube_search" => ("Поисковый запрос", "Можно использовать $1 или $имя."),
                "open_url" => ("URL HTTP/HTTPS", "Можно использовать группы RegEx в URL."),
                "sequence" => (
                    "Последовательность команд",
                    "Пример: home; wait 800; app com.example.tv; key select. Доступно: home, back, key <клавиша>, wait <мс>, app <package>, stop <package>, volume <0–100>, youtube <запрос>, url <ссылка>. До 10 действий.",
                ),
                _ => ("Параметр", "Введите значение."),
            };
            panel_prompt(message, step, label, "text", vec![])
        }
        "success-reply" => panel_prompt(
            "Ответ произносится только после успешного выполнения. Пустое значение — молчание.",
            step,
            "Ответ при успехе",
            "text",
            vec![],
        ),
        "error-reply" => panel_prompt(
            "Ответ произносится только при ошибке. Пустое значение — молчание.",
            step,
            "Ответ при ошибке",
            "text",
            vec![],
        ),
        "confirm" => {
            let command = &draft["command"];
            let name = command["name"].as_str().unwrap_or("Новая команда");
            let recognition = command["recognition"]["type"].as_str().unwrap_or("?");
            let action = command["action"]["type"].as_str().unwrap_or("?");
            let enabled = command["enabled"].as_bool().unwrap_or(false);
            let priority = command["priority"].as_i64().unwrap_or(0);
            let summary = format!(
                "Сохранить «{name}»?\nАктивна: {enabled}; приоритет: {priority}.\nРаспознавание: {recognition}; действие: {action}.\nПустые ответы означают молчание."
            );
            panel_prompt(
                &summary,
                step,
                "Подтверждение",
                "select",
                vec![choice("save", "Сохранить"), choice("cancel", "Отмена")],
            )
        }
        _ => json!({"message":"Неизвестный шаг черновика."}),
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
                "panel.action" => self.0.panel_action(params),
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
        // process::serve documents that the plugin process CWD is its persistent
        // <data_dir>/plugins/<id>/data directory; use it for plugin-owned files.
        let data_dir = std::env::current_dir().map_err(|e| e.to_string())?;
        let key_dir = data_dir.join("keys");
        let rules = rules::RuleStore::open(&data_dir)?;
        let tv = Arc::new(AndroidTv {
            settings: RwLock::new(Value::Object(init.settings)),
            key_dir,
            rules,
        });
        listener::spawn(tv.clone());
        Ok(Box::new(TvPlugin(tv)))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::{AndroidTv, page_prompt, parse_volume};
    use jarvis_plugin_sdk::{Value, json};

    #[test]
    fn volume_parser_enforces_android_tv_percentage_range() {
        assert_eq!(parse_volume("0").unwrap(), 0);
        assert_eq!(parse_volume("50").unwrap(), 50);
        assert_eq!(parse_volume("100").unwrap(), 100);
        for invalid in ["-1", "101", "255", "256", "999", "1.5", "abc", ""] {
            assert!(parse_volume(invalid).is_err(), "accepted {invalid:?}");
        }
    }
    use std::{
        fs,
        path::PathBuf,
        sync::RwLock,
        time::{SystemTime, UNIX_EPOCH},
    };

    fn test_dir() -> PathBuf {
        let id = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("android-tv-panel-{id}"));
        fs::create_dir_all(&path).unwrap();
        path
    }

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
    fn parses_volume_readback_value() {
        assert_eq!(
            AndroidTv::parse_volume_value("[V] volume is 12 in range [0..25]").unwrap(),
            12
        );
        assert!(AndroidTv::parse_volume_value("volume unknown").is_err());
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
        assert_eq!(AndroidTv::keycode_for_action("android_tv_up"), Some(19));
        assert_eq!(AndroidTv::keycode_for_action("android_tv_down"), Some(20));
        assert_eq!(AndroidTv::keycode_for_action("android_tv_left"), Some(21));
        assert_eq!(AndroidTv::keycode_for_action("android_tv_right"), Some(22));
        assert_eq!(AndroidTv::keycode_for_action("android_tv_select"), Some(23));
        assert_eq!(AndroidTv::keycode_for_action("unknown"), None);
    }

    #[test]
    fn card_action_and_pagination_ids_follow_yajarvis_constraints() {
        let manifest: Value = serde_json::from_str(include_str!("../plugin.json")).unwrap();
        let valid = |id: &str| {
            let bytes = id.as_bytes();
            (2..=32).contains(&bytes.len())
                && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
                && bytes
                    .iter()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
        };
        assert_eq!(manifest["actions"][0]["id"], "manage-commands");
        assert!(valid(manifest["actions"][0]["id"].as_str().unwrap()));

        let commands = (0..17)
            .map(|i| {
                json!({
                    "id":format!("cmd-{i}"),"name":format!("Команда {i}"),"enabled":true
                })
            })
            .collect::<Vec<_>>();
        let first = page_prompt(&commands, "list", 0);
        let second = page_prompt(&commands, "list", 8);
        assert_eq!(first["prompt"]["step"], "list-page-0");
        assert_eq!(second["prompt"]["step"], "list-page-8");
        assert!(valid(first["prompt"]["step"].as_str().unwrap()));
        assert!(valid(second["prompt"]["step"].as_str().unwrap()));
        assert!(
            first["prompt"]["options"]
                .as_array()
                .unwrap()
                .iter()
                .any(|o| o["value"] == "next")
        );
        assert!(
            second["prompt"]["options"]
                .as_array()
                .unwrap()
                .iter()
                .any(|o| o["value"] == "prev")
        );
        assert!(first["message"].as_str().unwrap().chars().count() <= 500);
    }

    #[test]
    fn shell_output_failures_are_not_reported_as_success() {
        assert!(AndroidTv::shell_output_indicates_failure(
            "No activities found to run, monkey aborted."
        ));
        assert!(AndroidTv::shell_output_indicates_failure(
            "Error: unable to resolve Intent"
        ));
        assert!(!AndroidTv::shell_output_indicates_failure(
            "Starting: Intent { act=android.intent.action.VIEW }"
        ));
        assert!(!AndroidTv::shell_output_indicates_failure(
            "Starting: Intent { act=android.intent.action.VIEW dat= https://example.test/error:exception }"
        ));
        assert!(!AndroidTv::shell_output_indicates_failure(
            "Starting: Intent { act=android.intent.action.VIEW dat= https://example.test/exception }"
        ));
        assert!(AndroidTv::shell_output_indicates_failure(
            "java.lang.SecurityException: Permission denied"
        ));
        assert!(AndroidTv::shell_output_indicates_failure(
            "Exception occurred while executing"
        ));
        assert!(AndroidTv::shell_output_indicates_failure("Error type 3"));
        assert!(AndroidTv::shell_output_indicates_failure(
            "Permission Denial: starting Intent { act=android.intent.action.MAIN }"
        ));
        assert!(!AndroidTv::is_protected_system_package(
            "com.android.tv.settings"
        ));
        assert!(!AndroidTv::is_protected_system_package(
            "com.android.providers.media"
        ));
        assert!(AndroidTv::is_protected_system_package(
            "com.android.systemui"
        ));
        assert!(AndroidTv::is_protected_system_package(
            "com.google.android.gms"
        ));
        assert!(!AndroidTv::is_protected_system_package(
            "com.google.android.youtube.tv"
        ));
        assert!(!AndroidTv::is_protected_system_package("com.example.tv"));
        assert!(!AndroidTv::shell_output_indicates_failure(
            "Starting: Intent { act=android.intent.action.VIEW dat= https://example.test/java.lang.SecurityException }"
        ));
    }

    #[test]
    fn panel_menu_remains_available_while_single_draft_exists() {
        let dir = test_dir();
        let rules = crate::rules::RuleStore::open(&dir).unwrap();
        let draft = json!({
            "mode":"add",
            "step":"name",
            "command":{"id":"cmd-draft","name":"","enabled":true,"priority":0}
        });
        rules.save_draft(draft.clone()).unwrap();
        let tv = AndroidTv {
            settings: RwLock::new(json!({})),
            key_dir: dir.join("keys"),
            rules,
        };
        let call = |step: &str, value: &str| {
            tv.panel_action(json!({"action":"manage-commands","step":step,"value":value}))
                .unwrap()
        };

        let menu = call("", "");
        assert_eq!(menu["prompt"]["step"], "menu");
        let options = menu["prompt"]["options"].as_array().unwrap();
        assert!(options.iter().any(|o| o["value"] == "list"));
        assert!(options.iter().any(|o| o["value"] == "test"));
        assert!(options.iter().any(|o| o["value"] == "resume-draft"));
        assert!(options.iter().any(|o| o["value"] == "cancel-draft"));

        assert_eq!(call("menu", "list")["prompt"]["step"], "list-page-0");
        assert_eq!(
            call("edit-page-0", "cmd-existing")["prompt"]["step"],
            "menu"
        );
        assert_eq!(call("delete-id", "cmd-existing")["prompt"]["step"], "menu");
        assert!(
            call("menu", "add")["message"]
                .as_str()
                .unwrap()
                .contains("Второй черновик не создаётся")
        );
        assert_eq!(tv.rules.draft().unwrap(), draft);
        assert_eq!(call("menu", "resume-draft")["prompt"]["step"], "name");
        assert_eq!(call("menu", "cancel-draft")["prompt"]["step"], "menu");
        assert!(tv.rules.draft().is_none());

        tv.rules
            .save_draft(json!({
                "mode":"delete",
                "step":"delete-confirm",
                "selected_id":"cmd-existing"
            }))
            .unwrap();
        assert_eq!(
            call("menu", "resume-draft")["prompt"]["step"],
            "delete-confirm"
        );
        assert_eq!(call("menu", "cancel-draft")["prompt"]["step"], "menu");

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn panel_wizard_creates_and_deletes_a_user_command() {
        let dir = test_dir();
        let rules = crate::rules::RuleStore::open(&dir).unwrap();
        let tv = AndroidTv {
            settings: RwLock::new(json!({})),
            key_dir: dir.join("keys"),
            rules,
        };
        let call = |step: &str, value: &str| {
            tv.panel_action(json!({"action":"manage-commands","step":step,"value":value}))
                .unwrap()
        };
        assert_eq!(call("", "")["prompt"]["step"], "menu");
        assert_eq!(call("menu", "add")["prompt"]["step"], "name");
        assert_eq!(call("name", "Моя команда")["prompt"]["step"], "enabled");
        assert_eq!(call("enabled", "yes")["prompt"]["step"], "priority");
        assert_eq!(call("priority", "10")["prompt"]["step"], "match-type");
        assert_eq!(call("match-type", "simple")["prompt"]["step"], "match-mode");
        assert_eq!(call("match-mode", "exact")["prompt"]["step"], "phrases");
        assert_eq!(
            call("phrases", "тестовая фраза")["prompt"]["step"],
            "action-type"
        );
        assert_eq!(
            call("action-type", "home")["prompt"]["step"],
            "success-reply"
        );
        assert_eq!(call("success-reply", "")["prompt"]["step"], "error-reply");
        assert_eq!(call("error-reply", "")["prompt"]["step"], "confirm");
        assert_eq!(
            call("confirm", "save")["message"],
            "Команда сохранена и сразу активирована."
        );
        let saved = tv.rules.list();
        assert_eq!(saved.len(), 1);
        let id = saved[0]["id"].as_str().unwrap().to_owned();
        assert_eq!(
            crate::commands::match_command("тестовая фраза", &saved)
                .unwrap()
                .id,
            id
        );

        assert_eq!(call("", "")["prompt"]["step"], "menu");
        assert_eq!(call("menu", "edit")["prompt"]["step"], "edit-page-0");
        assert_eq!(call("edit-page-0", &id)["prompt"]["step"], "edit-section");
        assert_eq!(call("edit-section", "name")["prompt"]["step"], "name");
        assert_eq!(
            call("name", "Обновлённая команда")["prompt"]["step"],
            "section-confirm"
        );
        assert_eq!(
            call("section-confirm", "save")["message"],
            "Раздел команды обновлён."
        );
        let edited_commands = tv.rules.list();
        let edited = &edited_commands[0];
        assert_eq!(edited["name"], "Обновлённая команда");
        assert_eq!(edited["enabled"], true);
        assert_eq!(edited["priority"], 10);
        assert_eq!(edited["recognition"]["mode"], "exact");
        assert_eq!(edited["recognition"]["phrases"], json!(["тестовая фраза"]));
        assert_eq!(edited["action"]["type"], "home");
        assert_eq!(edited["replies"]["success"], "");

        assert_eq!(call("", "")["prompt"]["step"], "menu");
        assert_eq!(call("menu", "edit")["prompt"]["step"], "edit-page-0");
        assert_eq!(call("edit-page-0", &id)["prompt"]["step"], "edit-section");
        assert_eq!(
            call("edit-section", "replies")["prompt"]["step"],
            "success-reply"
        );
        assert_eq!(
            call("success-reply", "Готово")["prompt"]["step"],
            "error-reply"
        );
        assert_eq!(
            call("error-reply", "Не удалось")["prompt"]["step"],
            "section-confirm"
        );
        assert_eq!(
            call("section-confirm", "save")["message"],
            "Раздел команды обновлён."
        );
        let edited_replies = tv.rules.list();
        assert_eq!(edited_replies[0]["replies"]["success"], "Готово");
        assert_eq!(edited_replies[0]["replies"]["error"], "Не удалось");
        assert_eq!(edited_replies[0]["recognition"]["mode"], "exact");
        assert_eq!(edited_replies[0]["action"]["type"], "home");

        assert_eq!(call("", "")["prompt"]["step"], "menu");
        assert_eq!(call("menu", "edit")["prompt"]["step"], "edit-page-0");
        assert_eq!(call("edit-page-0", &id)["prompt"]["step"], "edit-section");
        assert_eq!(
            call("edit-section", "recognition")["prompt"]["step"],
            "match-type"
        );
        assert_eq!(call("match-type", "simple")["prompt"]["step"], "match-mode");
        assert_eq!(call("match-mode", "contains")["prompt"]["step"], "phrases");
        assert_eq!(
            call("phrases", "новая фраза")["prompt"]["step"],
            "section-confirm"
        );
        assert_eq!(
            call("section-confirm", "save")["message"],
            "Раздел команды обновлён."
        );
        let edited_recognition = tv.rules.list();
        assert_eq!(edited_recognition[0]["recognition"]["mode"], "contains");
        assert_eq!(
            edited_recognition[0]["recognition"]["phrases"],
            json!(["новая фраза"])
        );
        assert_eq!(edited_recognition[0]["action"]["type"], "home");
        assert_eq!(edited_recognition[0]["replies"]["success"], "Готово");

        assert_eq!(call("", "")["prompt"]["step"], "menu");
        assert_eq!(call("menu", "edit")["prompt"]["step"], "edit-page-0");
        assert_eq!(call("edit-page-0", &id)["prompt"]["step"], "edit-section");
        assert_eq!(
            call("edit-section", "action")["prompt"]["step"],
            "action-type"
        );
        assert_eq!(
            call("action-type", "home")["prompt"]["step"],
            "section-confirm"
        );
        assert_eq!(
            call("section-confirm", "save")["message"],
            "Раздел команды обновлён."
        );
        let edited_action = tv.rules.list();
        assert_eq!(edited_action[0]["action"]["type"], "home");
        assert_eq!(
            edited_action[0]["recognition"]["phrases"],
            json!(["новая фраза"])
        );
        assert_eq!(edited_action[0]["replies"]["success"], "Готово");

        assert_eq!(call("", "")["prompt"]["step"], "menu");
        assert_eq!(call("menu", "list")["prompt"]["step"], "list-page-0");
        assert!(
            call("list-page-0", &id)["message"]
                .as_str()
                .unwrap()
                .contains("Обновлённая команда")
        );

        assert_eq!(call("", "")["prompt"]["step"], "menu");
        assert_eq!(call("menu", "add")["prompt"]["step"], "name");
        assert_eq!(
            call("name", "Громкость по фразе")["prompt"]["step"],
            "enabled"
        );
        assert_eq!(call("enabled", "yes")["prompt"]["step"], "priority");
        assert_eq!(call("priority", "30")["prompt"]["step"], "match-type");
        assert_eq!(
            call("match-type", "regex")["prompt"]["step"],
            "regex-pattern"
        );
        assert_eq!(
            call("regex-pattern", r"громкость\s+(?P<level>\d{1,3})")["prompt"]["step"],
            "action-type"
        );
        assert_eq!(
            call("action-type", "set_volume")["prompt"]["step"],
            "action-value"
        );
        assert_eq!(
            call("action-value", "$level")["prompt"]["step"],
            "success-reply"
        );
        assert_eq!(
            call("success-reply", "Установлено")["prompt"]["step"],
            "error-reply"
        );
        assert_eq!(call("error-reply", "")["prompt"]["step"], "confirm");
        assert_eq!(
            call("confirm", "save")["message"],
            "Команда сохранена и сразу активирована."
        );
        let test_result = call("test-phrase", "громкость 42");
        assert!(
            test_result["message"]
                .as_str()
                .unwrap()
                .contains("$level=42")
        );
        let regex_id = tv
            .rules
            .list()
            .iter()
            .find(|c| c["name"] == "Громкость по фразе")
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();

        assert_eq!(call("", "")["prompt"]["step"], "menu");
        assert_eq!(call("menu", "delete")["prompt"]["step"], "delete-page-0");
        assert_eq!(
            call("delete-page-0", &id)["prompt"]["step"],
            "delete-confirm"
        );
        assert_eq!(call("delete-confirm", "yes")["message"], "Команда удалена.");
        assert_eq!(tv.rules.list().len(), 1);
        assert_eq!(call("", "")["prompt"]["step"], "menu");
        assert_eq!(call("menu", "delete")["prompt"]["step"], "delete-page-0");
        assert_eq!(
            call("delete-page-0", &regex_id)["prompt"]["step"],
            "delete-confirm"
        );
        assert_eq!(call("delete-confirm", "yes")["message"], "Команда удалена.");
        assert!(tv.rules.list().is_empty());
        fs::remove_dir_all(dir).unwrap();
    }
}
