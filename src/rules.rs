//! Persistent runtime user-defined voice rules (schema v2).
//!
//! The source of truth for commands is the standard `commands` table setting.
//! Official YaJarvis calls the plugin's `configure(settings)` after settings are
//! saved; the plugin parses the two DSL fields per row and writes the resulting
//! runtime rules to `commands.json` in its data directory.
use serde_json::{Value, json};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

pub const SCHEMA_VERSION: u64 = 2;
pub const PLUGIN_VERSION: &str = "0.10.2";
const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
pub const MAX_COMMANDS: usize = 200;

#[derive(Clone)]
pub struct RuleStore {
    path: PathBuf,
    commands: Arc<Mutex<Vec<Value>>>,
}

impl RuleStore {
    pub fn open(data_dir: impl AsRef<Path>) -> Result<Self, String> {
        fs::create_dir_all(data_dir.as_ref())
            .map_err(|e| format!("Не удалось создать каталог данных: {e}"))?;
        let path = data_dir.as_ref().join("commands.json");
        let commands = load_commands(&path)?;
        Ok(Self {
            path,
            commands: Arc::new(Mutex::new(commands)),
        })
    }

    pub fn list(&self) -> Vec<Value> {
        self.commands
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn replace(&self, commands: Vec<Value>) -> Result<(), String> {
        validate_commands(&commands)?;
        let mut guard = self.commands.lock().unwrap_or_else(|e| e.into_inner());
        write_store(&self.path, &commands)?;
        *guard = commands;
        Ok(())
    }
}

fn atomic_replace(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("data");
    let temp = path.with_file_name(format!(".{file_name}.{stamp}.tmp"));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .map_err(|e| format!("Не удалось создать временный файл: {e}"))?;
    file.write_all(bytes)
        .and_then(|_| file.sync_all())
        .map_err(|e| format!("Не удалось записать временный файл: {e}"))?;

    // POSIX rename atomically replaces an existing file. On Windows, remove
    // the old destination first because std::fs::rename does not replace it.
    #[cfg(windows)]
    if path.exists() {
        fs::remove_file(path).map_err(|e| format!("Не удалось заменить старый файл: {e}"))?;
    }
    fs::rename(&temp, path).map_err(|e| format!("Не удалось атомарно заменить файл: {e}"))?;

    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        fs::File::open(parent)
            .and_then(|directory| directory.sync_all())
            .map_err(|e| format!("Не удалось синхронизировать каталог данных: {e}"))?;
    }
    Ok(())
}

fn decode(bytes: &[u8]) -> Result<Vec<Value>, String> {
    let (commands, skipped) = decode_repairing(bytes)?;
    if skipped > 0 {
        return Err(format!(
            "В базе обнаружено некорректных элементов: {skipped}"
        ));
    }
    Ok(commands)
}

fn decode_repairing(bytes: &[u8]) -> Result<(Vec<Value>, usize), String> {
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err("Файл команд превышает допустимый размер".into());
    }
    let root: Value =
        serde_json::from_slice(bytes).map_err(|e| format!("Некорректный commands.json: {e}"))?;
    let version = root
        .get("schema_version")
        .and_then(Value::as_u64)
        .ok_or("В commands.json отсутствует schema_version")?;
    if version != SCHEMA_VERSION {
        return Err(format!("Неподдерживаемая версия схемы команд: {version}"));
    }
    let source = root
        .get("commands")
        .and_then(Value::as_array)
        .ok_or("В commands.json отсутствует массив commands")?;

    // Validate items independently. One malformed or duplicate entry must not
    // discard otherwise usable commands or stop the plugin from starting.
    let mut commands = Vec::with_capacity(source.len());
    let mut skipped = 0usize;
    for (index, item) in source.iter().enumerate() {
        let mut candidate = commands.clone();
        candidate.push(item.clone());
        if validate_commands(&candidate).is_ok() {
            commands.push(item.clone());
        } else {
            skipped += 1;
            eprintln!(
                "android-tv: пропущен некорректный элемент commands.json #{}",
                index + 1
            );
        }
    }
    Ok((commands, skipped))
}

fn unique_copy(path: &Path, bytes: &[u8], stem: &str) -> Result<PathBuf, String> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let destination = path.with_file_name(format!("{stem}-{stamp}.json"));
    atomic_replace(&destination, bytes)
        .map_err(|e| format!("Не удалось сохранить копию {stem}: {e}"))?;
    Ok(destination)
}

fn quarantine_corrupt(path: &Path) -> Result<PathBuf, String> {
    let bytes = fs::read(path)
        .map_err(|e| format!("Не удалось открыть повреждённую базу для сохранения: {e}"))?;
    unique_copy(path, &bytes, "commands.corrupt")
}

fn serialize_store(
    commands: &[Value],
    root: &mut serde_json::Map<String, Value>,
) -> Result<Vec<u8>, String> {
    root.insert("schema_version".into(), json!(SCHEMA_VERSION));
    root.insert("plugin_version".into(), json!(PLUGIN_VERSION));
    root.insert("commands".into(), json!(commands));
    let bytes =
        serde_json::to_vec_pretty(&Value::Object(root.clone())).map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err("Размер базы команд превышает допустимый лимит".into());
    }
    Ok(bytes)
}

fn write_store(path: &Path, commands: &[Value]) -> Result<(), String> {
    // Preserve extension fields written by newer compatible plugin versions.
    let root = if path.exists() {
        fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default()
    } else {
        serde_json::Map::new()
    };
    write_store_with_root(path, commands, root)
}

fn write_store_with_root(
    path: &Path,
    commands: &[Value],
    mut root: serde_json::Map<String, Value>,
) -> Result<(), String> {
    let bytes = serialize_store(commands, &mut root)?;
    let backup = path.with_extension("json.bak");
    if path.exists() {
        let current =
            fs::read(path).map_err(|e| format!("Не удалось прочитать текущую базу: {e}"))?;
        decode(&current)
            .map_err(|e| format!("Текущая база не прошла проверку; запись отменена: {e}"))?;
        atomic_replace(&backup, &current)
            .map_err(|e| format!("Не удалось атомарно создать резервную копию: {e}"))?;
    }
    atomic_replace(path, &bytes)
        .map_err(|e| format!("Не удалось атомарно заменить базу команд: {e}"))
}

fn load_commands(path: &Path) -> Result<Vec<Value>, String> {
    match fs::read(path) {
        Ok(bytes) => {
            // A pre-v2 commands.json belongs to the removed custom editor format.
            // Preserve it in a timestamped backup and start with an empty v2 store;
            // the current settings are applied right after startup/configure.
            let schema = serde_json::from_slice::<Value>(&bytes)
                .ok()
                .and_then(|root| {
                    root.get("schema_version")
                        .and_then(Value::as_u64)
                        .map(|version| (version, root))
                });
            if let Some((version, _)) = schema
                && version != SCHEMA_VERSION
            {
                match unique_copy(path, &bytes, &format!("commands.schema-v{version}-backup")) {
                    Ok(backup) => eprintln!(
                        "android-tv: файл команд старой схемы v{version} сохранён в {}",
                        backup.display()
                    ),
                    Err(error) => eprintln!(
                        "android-tv: не удалось сохранить резервную копию файла команд v{version}: {error}"
                    ),
                }
                let mut root = serde_json::Map::new();
                if let Ok(fresh) = serialize_store(&[], &mut root)
                    && let Err(error) = atomic_replace(path, &fresh)
                {
                    eprintln!(
                        "android-tv: не удалось создать новый пустой файл команд v{SCHEMA_VERSION}: {error}"
                    );
                }
                return Ok(Vec::new());
            }

            match decode_repairing(&bytes) {
                Ok((commands, 0)) => Ok(commands),
                Ok((commands, skipped)) => {
                    eprintln!(
                        "android-tv: В файле команд отброшено {} записей; пропущено повреждённых: {skipped}",
                        commands.len()
                    );
                    let mut root = serde_json::from_slice::<Value>(&bytes)
                        .ok()
                        .and_then(|value| value.as_object().cloned())
                        .unwrap_or_default();
                    if quarantine_corrupt(path).is_ok() {
                        match serialize_store(&commands, &mut root)
                            .and_then(|bytes| atomic_replace(path, &bytes))
                        {
                            Ok(()) => eprintln!(
                                "android-tv: Восстановленный файл команд сохранён; пропущено повреждённых записей: {skipped}"
                            ),
                            Err(error) => eprintln!(
                                "android-tv: Не удалось сохранить восстановленный файл команд: {error}; исходный файл сохранён в архиве"
                            ),
                        }
                    } else {
                        eprintln!(
                            "android-tv: Не удалось сохранить повреждённый файл в архив; исходный файл оставлен без изменений"
                        );
                    }
                    Ok(commands)
                }
                Err(primary_error) => {
                    let backup = path.with_extension("json.bak");
                    let recovered = fs::read(&backup).ok().and_then(|bytes| decode(&bytes).ok());

                    // Preserve the bad primary under a unique name; never overwrite a
                    // previous .corrupt file. A bad file must not disable the whole
                    // plugin or its unrelated YaJarvis tools.
                    if let Err(preserve_error) = quarantine_corrupt(path) {
                        eprintln!("android-tv: {preserve_error}");
                        return Ok(Vec::new());
                    }
                    if let Err(remove_error) = fs::remove_file(path) {
                        eprintln!(
                            "android-tv: повреждённая база сохранена, но не удалось освободить основной путь: {remove_error}"
                        );
                        return Ok(Vec::new());
                    }

                    match recovered {
                        Some(commands) => {
                            write_store_with_root(path, &commands, serde_json::Map::new())?;
                            eprintln!("android-tv: база команд восстановлена из резервной копии");
                            Ok(commands)
                        }
                        None => {
                            eprintln!(
                                "android-tv: {primary_error}; резервная копия отсутствует или несовместима; запущен пустой список команд"
                            );
                            write_store_with_root(path, &[], serde_json::Map::new())?;
                            Ok(Vec::new())
                        }
                    }
                }
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            write_store_with_root(path, &[], serde_json::Map::new())?;
            Ok(Vec::new())
        }
        Err(e) => {
            eprintln!(
                "android-tv: не удалось прочитать commands.json: {e}; используется пустой список"
            );
            Ok(Vec::new())
        }
    }
}

fn validate_commands(commands: &[Value]) -> Result<(), String> {
    if commands.len() > MAX_COMMANDS {
        return Err(format!("Допускается не более {MAX_COMMANDS} команд"));
    }
    for (index, command) in commands.iter().enumerate() {
        let obj = command
            .as_object()
            .ok_or_else(|| format!("Команда {} должна быть объектом", index + 1))?;
        let id = obj.get("id").and_then(Value::as_str).unwrap_or_default();
        let name = obj.get("name").and_then(Value::as_str).unwrap_or_default();
        if id.is_empty()
            || id.len() > 64
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(format!("У команды {} некорректный ID", index + 1));
        }
        if name.trim().is_empty() || name.chars().count() > 120 {
            return Err(format!("У команды {} некорректное название", index + 1));
        }
        if commands[..index].iter().any(|other| other["id"] == id) {
            return Err(format!("Повторяющийся ID команды: {id}"));
        }
        validate_rule(command, index + 1)?;
    }
    Ok(())
}

fn validate_reply_field(value: &Value) -> bool {
    value
        .as_str()
        .is_some_and(|text| text.chars().count() <= 200 && !text.chars().any(char::is_control))
}

fn validate_rule(command: &Value, number: usize) -> Result<(), String> {
    let bad = |field: &str| format!("У команды {number} некорректное поле {field}");
    if command.get("enabled").and_then(Value::as_bool).is_none() {
        return Err(bad("enabled"));
    }
    let priority = command
        .get("priority")
        .and_then(Value::as_i64)
        .ok_or_else(|| bad("priority"))?;
    if !(-1000..=1000).contains(&priority) {
        return Err(bad("priority"));
    }
    let recognition = command
        .get("recognition")
        .ok_or_else(|| bad("recognition"))?;
    if recognition.get("type").and_then(Value::as_str) != Some("dsl") {
        return Err(bad("recognition.type"));
    }
    let rules = recognition
        .get("rules")
        .and_then(Value::as_array)
        .ok_or_else(|| bad("recognition.rules"))?;
    if rules.is_empty() || rules.len() > crate::dsl::MAX_PHRASE_RULES {
        return Err(bad("recognition.rules"));
    }
    for rule in rules {
        let mode = rule
            .get("mode")
            .and_then(Value::as_str)
            .ok_or_else(|| bad("recognition.rules.mode"))?;
        if !matches!(mode, "exact" | "contains" | "words" | "regex") {
            return Err(bad("recognition.rules.mode"));
        }
        let pattern = rule
            .get("pattern")
            .and_then(Value::as_str)
            .ok_or_else(|| bad("recognition.rules.pattern"))?;
        if pattern.trim().is_empty() || pattern.chars().count() > 512 {
            return Err(bad("recognition.rules.pattern"));
        }
        if mode == "regex" {
            if !crate::commands::regex_is_valid(pattern) {
                return Err(bad("recognition.rules.pattern"));
            }
        } else if mode == "words" && pattern.split_whitespace().next().is_none() {
            return Err(bad("recognition.rules.pattern"));
        }
        for key in ["success", "error"] {
            if let Some(value) = rule.get(key)
                && !value.is_null()
                && !validate_reply_field(value)
            {
                return Err(bad(if key == "success" {
                    "recognition.rules.success"
                } else {
                    "recognition.rules.error"
                }));
            }
        }
    }
    let action = command.get("action").ok_or_else(|| bad("action"))?;
    validate_action(action).map_err(|_| bad("action"))?;
    let replies = command.get("replies").ok_or_else(|| bad("replies"))?;
    for key in ["success", "error"] {
        let value = replies.get(key).ok_or_else(|| {
            bad(if key == "success" {
                "replies.success"
            } else {
                "replies.error"
            })
        })?;
        if !validate_reply_field(value) {
            return Err(bad(if key == "success" {
                "replies.success"
            } else {
                "replies.error"
            }));
        }
    }
    if let Some(access) = command.get("access") {
        let speakers = access
            .get("speakers")
            .and_then(Value::as_array)
            .ok_or_else(|| bad("access.speakers"))?;
        if speakers.len() > 16
            || speakers.iter().any(|item| {
                !item.as_str().is_some_and(|name| {
                    !name.trim().is_empty()
                        && name.chars().count() <= 64
                        && !name.chars().any(char::is_control)
                })
            })
        {
            return Err(bad("access.speakers"));
        }
        if !access
            .get("require_recognized")
            .and_then(Value::as_bool)
            .is_some()
        {
            return Err(bad("access.require_recognized"));
        }
    }
    Ok(())
}

fn is_placeholder(value: &str) -> bool {
    let Some(rest) = value.strip_prefix('$') else {
        return false;
    };
    if rest.is_empty() {
        return false;
    }
    if rest.bytes().all(|byte| byte.is_ascii_digit()) {
        return true;
    }
    let mut chars = rest.chars();
    let first = chars.next().expect("непустой остаток");
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn validate_optional_u64(action: &Value, key: &str, min: u64, max: u64) -> Result<(), String> {
    if let Some(value) = action.get(key)
        && value
            .as_u64()
            .is_none_or(|number| !(min..=max).contains(&number))
    {
        return Err(key.to_owned());
    }
    Ok(())
}

pub fn validate_action(action: &Value) -> Result<(), String> {
    let kind = action
        .get("type")
        .and_then(Value::as_str)
        .ok_or("action.type")?;
    if kind != "sequence" {
        validate_optional_u64(action, "delay_ms", 0, crate::dsl::MAX_PAUSE_MS)?;
    }
    match kind {
        "adb_shell" => {
            let command = action
                .get("command")
                .and_then(Value::as_str)
                .ok_or("command")?;
            if command.trim().is_empty()
                || command.len() > crate::dsl::MAX_ADB_BYTES
                || command.contains('\0')
            {
                return Err("command".into());
            }
            validate_optional_u64(action, "timeout_secs", 1, crate::dsl::MAX_TIMEOUT_SECS)?;
            if let Some(check) = action.get("check")
                && !matches!(check.as_str(), Some("output" | "exit"))
            {
                return Err("check".into());
            }
        }
        "shell_script" => {
            let script = action
                .get("script")
                .and_then(Value::as_str)
                .ok_or("script")?;
            if script.trim().is_empty()
                || script.len() > crate::dsl::MAX_SCRIPT_BYTES
                || script.contains('\0')
            {
                return Err("script".into());
            }
            if let Some(args) = action.get("args")
                && (args.as_str().is_none_or(|value| {
                    value.len() > crate::dsl::MAX_ARGS_BYTES || value.chars().any(char::is_control)
                }))
            {
                return Err("args".into());
            }
            validate_optional_u64(action, "timeout_secs", 1, crate::dsl::MAX_TIMEOUT_SECS)?;
        }
        "set_volume" => {
            let volume = action
                .get("volume")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty() && s.len() <= 200)
                .ok_or("volume")?;
            if !is_placeholder(volume)
                && (volume.starts_with(['+', '-'])
                    || volume.parse::<u8>().ok().is_none_or(|value| value > 100))
            {
                return Err("volume".into());
            }
        }
        "launch_app" | "stop_app" => {
            let package = action
                .get("package")
                .and_then(Value::as_str)
                .ok_or("package")?;
            crate::dsl::validate_package(package)?;
            if is_placeholder(package) {
                return Err("package".into());
            }
            let verify_key = if kind == "launch_app" {
                "verify_app_launch"
            } else {
                "verify_app_stop"
            };
            if let Some(value) = action.get(verify_key)
                && !value.is_boolean()
            {
                return Err(verify_key.into());
            }
        }
        "search" => {
            let apps = action.get("apps").and_then(Value::as_array).ok_or("apps")?;
            if apps.is_empty() || apps.len() > crate::dsl::MAX_SEARCH_APPS {
                return Err("apps".into());
            }
            for app in apps {
                let package = app.as_str().ok_or("apps")?;
                crate::dsl::validate_package(package)?;
                if is_placeholder(package) {
                    return Err("apps".into());
                }
            }
            let url = action.get("url").and_then(Value::as_str).ok_or("url")?;
            crate::dsl::validate_search_template(url)?;
            let query = action.get("query").and_then(Value::as_str).ok_or("query")?;
            if query.trim().is_empty()
                || query.len() > crate::dsl::MAX_SEARCH_QUERY_TEMPLATE_BYTES
                || query.chars().any(char::is_control)
            {
                return Err("query".into());
            }
            validate_optional_u64(action, "timeout_secs", 1, crate::dsl::MAX_TIMEOUT_SECS)?;
        }
        "sequence" => {
            validate_optional_u64(action, "timeout_secs", 1, crate::dsl::MAX_SEQUENCE_SECS)?;
            if let Some(policy) = action.get("on_error").and_then(Value::as_str)
                && !matches!(policy, "stop" | "continue")
            {
                return Err("on_error".into());
            }
            let steps = action
                .get("steps")
                .and_then(Value::as_array)
                .ok_or("steps")?;
            if steps.is_empty() || steps.len() > crate::dsl::MAX_STEPS {
                return Err("steps".into());
            }
            let mut budget_ms = 0u64;
            for step in steps {
                if step.get("type").and_then(Value::as_str) == Some("sequence") {
                    return Err("sequence".into());
                }
                validate_action(step)?;
                budget_ms = budget_ms
                    .checked_add(crate::dsl::step_budget_ms(step))
                    .filter(|total| *total <= crate::dsl::MAX_SEQUENCE_MS)
                    .ok_or("sequence")?;
            }
        }
        _ => return Err("action.type".into()),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir() -> PathBuf {
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("android-tv-rules-{n}"));
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn rule(id: &str, name: &str) -> Value {
        json!({
            "id": id,
            "name": name,
            "enabled": true,
            "priority": 0,
            "recognition": {
                "type": "dsl",
                "rules": [{"mode": "exact", "pattern": "тест", "success": null, "error": null}]
            },
            "action": {"type": "sequence", "on_error": "stop", "timeout_secs": 20, "steps": [
                {"type": "adb_shell", "command": "input keyevent 3", "timeout_secs": 20, "delay_ms": 0, "check": "output"}
            ]},
            "replies": {"success": "", "error": ""},
            "custom_extension": {"keep": true}
        })
    }

    #[test]
    fn first_run_creates_empty_store_and_does_not_import_legacy_settings() {
        let dir = temp_dir();
        let store = RuleStore::open(&dir).unwrap();
        assert!(store.list().is_empty());
        let saved: Value =
            serde_json::from_slice(&fs::read(dir.join("commands.json")).unwrap()).unwrap();
        assert_eq!(saved["schema_version"], SCHEMA_VERSION);
        assert_eq!(saved["plugin_version"], PLUGIN_VERSION);
        assert_eq!(saved["commands"], json!([]));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn saves_and_reloads_user_rules_preserving_unknown_fields() {
        let dir = temp_dir();
        let store = RuleStore::open(&dir).unwrap();
        store
            .replace(vec![rule("custom-1", "Моя команда")])
            .unwrap();
        let reopened = RuleStore::open(&dir).unwrap();
        assert_eq!(reopened.list()[0]["custom_extension"]["keep"], true);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rejects_duplicate_ids_and_invalid_names() {
        assert!(validate_commands(&[rule("same", "A"), rule("same", "B")]).is_err());
        assert!(validate_commands(&[rule("ok", " ")]).is_err());
        let mut too_many = Vec::new();
        for index in 0..=MAX_COMMANDS {
            too_many.push(rule(&format!("id-{index}"), "Команда"));
        }
        assert!(validate_commands(&too_many).is_err());
    }

    #[test]
    fn legacy_v1_store_is_backed_up_and_replaced_with_empty_v2() {
        let dir = temp_dir();
        let old = json!({
            "schema_version": 1,
            "plugin_version": "0.6.0",
            "execution": {"timeout_secs": 45},
            "commands": [{
                "id": "legacy",
                "name": "Старая",
                "enabled": true,
                "priority": 0,
                "recognition": {"type": "simple", "mode": "exact", "phrases": ["старая"]},
                "action": {"type": "key_event", "key": "HOME"},
                "replies": {"success": "", "error": ""}
            }]
        });
        fs::write(dir.join("commands.json"), serde_json::to_vec(&old).unwrap()).unwrap();
        let store = RuleStore::open(&dir).unwrap();
        assert!(store.list().is_empty());

        let backups: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("commands.schema-v1-backup-"))
            .collect();
        assert_eq!(backups.len(), 1, "{backups:?}");
        let backup: Value =
            serde_json::from_slice(&fs::read(dir.join(&backups[0])).unwrap()).unwrap();
        assert_eq!(backup["commands"][0]["id"], "legacy");

        let saved: Value =
            serde_json::from_slice(&fs::read(dir.join("commands.json")).unwrap()).unwrap();
        assert_eq!(saved["schema_version"], SCHEMA_VERSION);
        assert_eq!(saved["plugin_version"], PLUGIN_VERSION);
        assert_eq!(saved["commands"], json!([]));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn validates_recognition_rules_and_replies() {
        let valid = rule("dsl", "DSL");
        assert!(validate_commands(std::slice::from_ref(&valid)).is_ok());

        let mut item = valid.clone();
        item["recognition"]["rules"][0]["mode"] = json!("fuzzy");
        assert!(validate_commands(&[item]).is_err());

        let mut item = valid.clone();
        item["recognition"]["rules"][0]["mode"] = json!("regex");
        item["recognition"]["rules"][0]["pattern"] = json!("(");
        assert!(validate_commands(&[item]).is_err());

        let mut item = valid.clone();
        item["recognition"]["rules"][0]["mode"] = json!("regex");
        item["recognition"]["rules"][0]["pattern"] = json!(r"громкость\s+(\d+)");
        assert!(validate_commands(&[item]).is_ok());

        let mut item = valid.clone();
        item["recognition"]["rules"] = json!([]);
        assert!(validate_commands(&[item]).is_err());

        let mut item = valid.clone();
        item["replies"]["success"] = json!("а".repeat(201));
        assert!(validate_commands(&[item]).is_err());

        let mut item = valid.clone();
        item["recognition"]["rules"][0]["error"] = json!("ошибка\nвторая строка");
        assert!(validate_commands(&[item]).is_err());

        let mut legacy = valid;
        legacy["recognition"] = json!({"type": "simple", "mode": "exact", "phrases": ["тест"]});
        assert!(validate_commands(&[legacy]).is_err());
    }

    #[test]
    fn validates_new_action_kinds_and_limits() {
        let mut base = rule("act", "Action");

        for check in ["output", "exit"] {
            base["action"]["steps"][0]["check"] = json!(check);
            assert!(validate_commands(&[base.clone()]).is_ok());
        }
        base["action"]["steps"][0]["check"] = json!("maybe");
        assert!(validate_commands(&[base.clone()]).is_err());
        base["action"]["steps"][0]["check"] = json!("output");

        base["action"]["steps"][0]["timeout_secs"] = json!(301);
        assert!(validate_commands(&[base.clone()]).is_err());
        base["action"]["steps"][0]["timeout_secs"] = json!(20);

        let mut script = rule("script", "Script");
        script["action"] = json!({
            "type": "shell_script",
            "script": "#!/system/bin/sh\necho TV",
            "args": "--title $1",
            "timeout_secs": 30,
            "delay_ms": 100
        });
        assert!(validate_commands(&[script.clone()]).is_ok());
        script["action"]["script"] = json!("  ");
        assert!(validate_commands(&[script]).is_err());

        let mut launch = rule("launch", "Launch");
        launch["action"] = json!({
            "type": "launch_app",
            "package": "com.example.tv",
            "verify_app_launch": false
        });
        assert!(validate_commands(&[launch.clone()]).is_ok());
        launch["action"]["package"] = json!("$1");
        assert!(validate_commands(&[launch]).is_err());

        let mut stop = rule("stop", "Stop");
        stop["action"] = json!({
            "type": "stop_app",
            "package": "com.example.tv",
            "verify_app_stop": false
        });
        assert!(validate_commands(&[stop.clone()]).is_ok());
        stop["action"]["verify_app_stop"] = json!("false");
        assert!(validate_commands(&[stop]).is_err());

        let mut volume = rule("volume", "Volume");
        volume["action"] = json!({"type": "set_volume", "volume": "$1"});
        assert!(validate_commands(&[volume.clone()]).is_ok());
        for bad in ["+5", "-1", "101", "громко", ""] {
            volume["action"]["volume"] = json!(bad);
            assert!(validate_commands(&[volume.clone()]).is_err(), "{bad}");
        }

        let mut search = rule("search", "Search");
        search["action"] = json!({
            "type": "search",
            "apps": ["com.google.android.youtube.tv"],
            "url": "https://www.youtube.com/results?search_query={q}",
            "query": "$1",
            "timeout_secs": 15,
            "delay_ms": 0
        });
        assert!(validate_commands(&[search.clone()]).is_ok());
        search["action"]["url"] = json!("file:///tmp/{q}");
        assert!(validate_commands(&[search.clone()]).is_err());
        search["action"]["url"] = json!("https://example.com/?q=x");
        assert!(validate_commands(&[search]).is_err());
    }

    #[test]
    fn validates_sequences_and_rejects_removed_action_kinds() {
        let mut sequence = rule("seq", "Sequence");
        sequence["action"] = json!({
            "type": "sequence",
            "on_error": "continue",
            "timeout_secs": 120,
            "steps": [
                {"type": "set_volume", "volume": "25", "delay_ms": 60000},
                {"type": "adb_shell", "command": "input keyevent 3", "timeout_secs": 10, "delay_ms": 500, "check": "output"}
            ]
        });
        assert!(validate_commands(&[sequence.clone()]).is_ok());

        sequence["action"]["steps"][0]["delay_ms"] = json!(60001);
        assert!(validate_commands(&[sequence.clone()]).is_err());
        sequence["action"]["steps"][0]["delay_ms"] = json!(0);

        let mut many = Vec::new();
        for index in 0..=crate::dsl::MAX_STEPS {
            many.push(json!({"type": "set_volume", "volume": "1", "delay_ms": 0}));
            let _ = index;
        }
        sequence["action"]["steps"] = json!(many);
        assert!(validate_commands(&[sequence.clone()]).is_err());

        let mut nested = rule("nested", "Nested");
        nested["action"]["steps"][0] = json!({"type": "sequence", "steps": []});
        assert!(validate_commands(&[nested]).is_err());

        for removed in [
            json!({"type": "key_event", "key": "HOME"}),
            json!({"type": "home"}),
            json!({"type": "delay", "delay_ms": 100}),
            json!({"type": "open_url", "url": "https://example.com"}),
            json!({"type": "youtube_search", "query": "коты"}),
            json!({"type": "library_script", "script_id": "demo"}),
        ] {
            let mut item = rule("removed", "Removed");
            item["action"] = removed;
            assert!(validate_commands(&[item]).is_err());
        }
    }

    #[test]
    fn restores_last_valid_backup_after_corruption() {
        let dir = temp_dir();
        let store = RuleStore::open(&dir).unwrap();
        store.replace(vec![rule("one", "Первая")]).unwrap();
        store.replace(vec![rule("two", "Вторая")]).unwrap();
        fs::write(dir.join("commands.json"), b"{broken").unwrap();
        let recovered = RuleStore::open(&dir).unwrap();
        assert_eq!(recovered.list()[0]["id"], "one");
        assert!(fs::read_dir(&dir).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("commands.corrupt-")
        }));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn invalid_command_entry_is_skipped_without_losing_valid_entries() {
        let dir = temp_dir();
        let document = json!({
            "schema_version": SCHEMA_VERSION,
            "panel_extension": {"keep": true, "revision": 7},
            "commands": [
                rule("valid", "Рабочая команда"),
                {"id":"broken","name":"","enabled":true}
            ]
        });
        fs::write(
            dir.join("commands.json"),
            serde_json::to_vec(&document).unwrap(),
        )
        .unwrap();

        let store = RuleStore::open(&dir).unwrap();
        assert_eq!(store.list().len(), 1);
        assert_eq!(store.list()[0]["id"], "valid");
        let saved: Value =
            serde_json::from_slice(&fs::read(dir.join("commands.json")).unwrap()).unwrap();
        assert_eq!(saved["commands"].as_array().unwrap().len(), 1);
        assert_eq!(saved["panel_extension"]["keep"], true);
        assert_eq!(saved["panel_extension"]["revision"], 7);
        assert!(fs::read_dir(&dir).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("commands.corrupt-")
        }));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn invalid_primary_and_invalid_backup_do_not_prevent_plugin_startup() {
        let dir = temp_dir();
        let bad = br#"{"schema_version":999,"commands":[]}"#;
        fs::write(dir.join("commands.json"), bad).unwrap();
        fs::write(dir.join("commands.json.bak"), b"{also broken").unwrap();

        let store = RuleStore::open(&dir).unwrap();
        assert!(store.list().is_empty());
        let root: Value =
            serde_json::from_slice(&fs::read(dir.join("commands.json")).unwrap()).unwrap();
        assert_eq!(root["schema_version"], SCHEMA_VERSION);
        assert_eq!(root["commands"], json!([]));
        assert_eq!(
            fs::read(dir.join("commands.json.bak")).unwrap(),
            b"{also broken"
        );
        assert!(fs::read_dir(&dir).unwrap().any(|entry| {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            name.starts_with("commands.schema-v999-backup-")
        }));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rust_sources_do_not_contain_replacement_question_mark_sequences() {
        let escaped_pair = format!("{}u{{3f}}{}u{{3f}}", '\\', '\\');
        let question_run: String = std::iter::repeat_n(char::from(0x3f), 4).collect();
        let sources = [
            include_str!("main.rs"),
            include_str!("rules.rs"),
            include_str!("commands.rs"),
            include_str!("listener.rs"),
            include_str!("alice.rs"),
            include_str!("dsl.rs"),
            include_str!("voice.rs"),
            include_str!("panel.rs"),
        ];
        for (index, source) in sources.iter().enumerate() {
            assert!(
                !source.contains(&escaped_pair),
                "source {index} contains escaped question marks"
            );
            assert!(
                !source.contains(&question_run),
                "source {index} contains repeated question marks"
            );
        }
    }
}
