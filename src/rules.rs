//! Persistent user-defined voice rules. Legacy manifest settings are intentionally ignored.
use serde_json::{Value, json};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

pub const SCHEMA_VERSION: u64 = 1;
const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_COMMANDS: usize = 500;

#[derive(Clone)]
pub struct RuleStore {
    path: PathBuf,
    commands: Arc<Mutex<Vec<Value>>>,
    draft_path: PathBuf,
    draft: Arc<Mutex<Option<Value>>>,
}

impl RuleStore {
    pub fn open(data_dir: impl AsRef<Path>) -> Result<Self, String> {
        fs::create_dir_all(data_dir.as_ref())
            .map_err(|e| format!("Не удалось создать каталог данных: {e}"))?;
        let path = data_dir.as_ref().join("commands.json");
        let commands = load_commands(&path)?;
        let draft_path = data_dir.as_ref().join("drafts.json");
        let draft = load_draft(&draft_path);
        Ok(Self {
            path,
            commands: Arc::new(Mutex::new(commands)),
            draft_path,
            draft: Arc::new(Mutex::new(draft)),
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

    pub fn draft(&self) -> Option<Value> {
        self.draft.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn save_draft(&self, draft: Value) -> Result<(), String> {
        let saved_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let bytes = serde_json::to_vec_pretty(&json!({
            "schema_version": SCHEMA_VERSION,
            "saved_at": saved_at,
            "draft": draft
        }))
        .map_err(|e| e.to_string())?;
        if bytes.len() > 64 * 1024 {
            return Err("Черновик превышает лимит 64 КБ".into());
        }
        write_atomic(&self.draft_path, &bytes)?;
        *self.draft.lock().unwrap_or_else(|e| e.into_inner()) = Some(draft);
        Ok(())
    }

    pub fn clear_draft(&self) -> Result<(), String> {
        let backup = self.draft_path.with_extension("json.bak");
        for path in [&self.draft_path, &backup] {
            match fs::remove_file(path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(format!("Не удалось удалить черновик: {error}")),
            }
        }
        *self.draft.lock().unwrap_or_else(|e| e.into_inner()) = None;
        Ok(())
    }
}

fn load_draft(path: &Path) -> Option<Value> {
    let read = |candidate: &Path| -> Option<Value> {
        let bytes = fs::read(candidate).ok()?;
        if bytes.len() as u64 > 64 * 1024 {
            return None;
        }
        let root: Value = serde_json::from_slice(&bytes).ok()?;
        if root.get("schema_version").and_then(Value::as_u64) != Some(SCHEMA_VERSION) {
            return None;
        }
        let saved_at = root.get("saved_at").and_then(Value::as_u64)?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        if now.saturating_sub(saved_at) > 7 * 24 * 60 * 60 {
            return None;
        }
        root.get("draft").cloned()
    };
    read(path).or_else(|| read(&path.with_extension("json.bak")))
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

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if path.exists() {
        let old = fs::read(path).map_err(|e| format!("Не удалось прочитать черновик: {e}"))?;
        atomic_replace(&path.with_extension("json.bak"), &old)
            .map_err(|e| format!("Не удалось атомарно сохранить резервную копию черновика: {e}"))?;
    }
    atomic_replace(path, bytes).map_err(|e| format!("Не удалось сохранить черновик: {e}"))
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

fn quarantine_corrupt(path: &Path) -> Result<PathBuf, String> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let name = format!("commands.corrupt-{stamp}.json");
    let destination = path.with_file_name(name);
    let mut source = fs::File::open(path)
        .map_err(|e| format!("Не удалось открыть повреждённую базу для сохранения: {e}"))?;
    let mut target = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&destination)
        .map_err(|e| format!("Не удалось создать отдельную копию повреждённой базы: {e}"))?;
    io::copy(&mut source, &mut target)
        .and_then(|_| target.sync_all())
        .map_err(|e| format!("Не удалось сохранить повреждённую базу: {e}"))?;
    Ok(destination)
}

fn load_commands(path: &Path) -> Result<Vec<Value>, String> {
    match fs::read(path) {
        Ok(bytes) => match decode_repairing(&bytes) {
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
                    root.insert("schema_version".into(), json!(SCHEMA_VERSION));
                    root.insert("commands".into(), json!(commands));
                    let repaired = serde_json::to_vec_pretty(&Value::Object(root)).map_err(|e| {
                        format!("Не удалось сериализовать восстановленный файл команд: {e}")
                    });
                    match repaired.and_then(|bytes| {
                        if bytes.len() as u64 > MAX_FILE_BYTES {
                            return Err(
                                "Восстановленный файл команд превышает допустимый размер".into()
                            );
                        }
                        atomic_replace(path, &bytes)
                    }) {
                        Ok(()) => {
                            eprintln!(
                                "android-tv: Восстановленный файл команд сохранён; пропущено повреждённых записей: {skipped}"
                            )
                        }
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
                // previous .corrupt file. A bad or newer schema must not disable
                // the whole plugin or its unrelated YaJarvis tools.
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
                        write_store(path, &commands)?;
                        eprintln!("android-tv: база команд восстановлена из резервной копии");
                        Ok(commands)
                    }
                    None => {
                        eprintln!(
                            "android-tv: {primary_error}; резервная копия отсутствует или несовместима; запущен пустой список команд"
                        );
                        write_store(path, &[])?;
                        Ok(Vec::new())
                    }
                }
            }
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            write_store(path, &[])?;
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
    match recognition.get("type").and_then(Value::as_str) {
        Some("simple") => {
            if !matches!(
                recognition.get("mode").and_then(Value::as_str),
                Some("exact" | "contains")
            ) {
                return Err(bad("recognition.mode"));
            }
            let phrases = recognition
                .get("phrases")
                .and_then(Value::as_array)
                .ok_or_else(|| bad("recognition.phrases"))?;
            if phrases.is_empty()
                || phrases.len() > 50
                || phrases.iter().any(|p| {
                    p.as_str()
                        .is_none_or(|s| s.trim().is_empty() || s.len() > 160)
                })
            {
                return Err(bad("recognition.phrases"));
            }
        }
        Some("regex") => {
            let pattern = recognition
                .get("pattern")
                .and_then(Value::as_str)
                .ok_or_else(|| bad("recognition.pattern"))?;
            if !crate::commands::regex_is_valid(pattern) {
                return Err(bad("recognition.pattern"));
            }
        }
        _ => return Err(bad("recognition.type")),
    }
    let action = command.get("action").ok_or_else(|| bad("action"))?;
    validate_action(action).map_err(|_| bad("action"))?;
    let replies = command.get("replies").ok_or_else(|| bad("replies"))?;
    for key in ["success", "error"] {
        if replies
            .get(key)
            .and_then(Value::as_str)
            .is_none_or(|s| s.len() > 200)
        {
            return Err(bad(if key == "success" {
                "replies.success"
            } else {
                "replies.error"
            }));
        }
    }
    Ok(())
}

fn is_placeholder(value: &str) -> bool {
    regex::Regex::new(r"^\$(?:[0-9]+|[A-Za-z_][A-Za-z0-9_]*)$").is_ok_and(|re| re.is_match(value))
}

pub fn validate_action(action: &Value) -> Result<(), String> {
    let kind = action
        .get("type")
        .and_then(Value::as_str)
        .ok_or("action.type")?;
    let string = |key: &str| {
        action
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty() && s.len() <= 200)
            .ok_or_else(|| key.to_owned())
    };
    match kind {
        "key_event" => {
            if !matches!(
                string("key")?,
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
                return Err("key".into());
            }
        }
        "set_volume" => {
            let volume = string("volume")?;
            if !is_placeholder(volume) && volume.parse::<u8>().ok().is_none_or(|v| v > 100) {
                return Err("volume".into());
            }
        }
        "launch_app" | "stop_app" => {
            let package = string("package")?;
            // Package IDs are security-sensitive targets. Never derive them
            // from recognized speech; the user must configure a literal package.
            if is_placeholder(package)
                || package.len() > 160
                || !package.split('.').all(|part| {
                    !part.is_empty() && part.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                })
            {
                return Err("package".into());
            }
        }
        "youtube_search" => {
            string("query")?;
        }
        "open_url" => {
            let url = string("url")?;
            let pattern = regex::Regex::new(r"\$(?:[0-9]+|[A-Za-z_][A-Za-z0-9_]*)").unwrap();
            let safe_url = pattern.replace_all(url, "x");
            let parsed = url::Url::parse(&safe_url).map_err(|_| "url")?;
            if !matches!(parsed.scheme(), "http" | "https")
                || parsed.host_str().is_none()
                || !parsed.username().is_empty()
                || parsed.password().is_some()
            {
                return Err("url".into());
            }
            // Dynamic values may appear only after the authority (path/query/fragment).
            // Otherwise spoken text could change the destination host.
            let authority_start = url.find("://").ok_or("url")? + 3;
            let authority_end = url[authority_start..]
                .find(['/', '?', '#'])
                .map(|offset| authority_start + offset)
                .unwrap_or(url.len());
            if pattern.is_match(&url[authority_start..authority_end]) {
                return Err("url".into());
            }
        }
        "home" => {}
        "sequence" => {
            let steps = action
                .get("steps")
                .and_then(Value::as_array)
                .ok_or("steps")?;
            if steps.is_empty() || steps.len() > 10 {
                return Err("steps".into());
            }
            let mut total_delay_ms = 0u64;
            for step in steps {
                let delay = match step.get("delay_ms") {
                    None => 0,
                    Some(value) => value.as_u64().ok_or("delay_ms")?,
                };
                total_delay_ms = total_delay_ms.checked_add(delay).ok_or("delay_ms")?;
                if delay > 5000
                    || total_delay_ms > 15000
                    || step.get("type").and_then(Value::as_str) == Some("sequence")
                {
                    return Err("sequence".into());
                }
                validate_action(step)?;
            }
        }
        _ => return Err("action.type".into()),
    }
    Ok(())
}

fn write_store(path: &Path, commands: &[Value]) -> Result<(), String> {
    // Preserve extension fields written by newer compatible panel versions.
    let mut root = if path.exists() {
        fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default()
    } else {
        serde_json::Map::new()
    };
    write_store_with_root(path, commands, &mut root)
}

fn write_store_with_root(
    path: &Path,
    commands: &[Value],
    root: &mut serde_json::Map<String, Value>,
) -> Result<(), String> {
    root.insert("schema_version".into(), json!(SCHEMA_VERSION));
    root.insert("commands".into(), json!(commands));
    let bytes =
        serde_json::to_vec_pretty(&Value::Object(root.clone())).map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err("Размер базы команд превышает допустимый лимит".into());
    }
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
            "id": id, "name": name, "enabled": true, "priority": 0,
            "recognition": {"type":"simple","mode":"exact","phrases":["test"]},
            "action": {"type":"home"},
            "replies": {"success":"","error":""},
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
    }

    #[test]
    fn validates_regex_actions_placeholders_and_sequences() {
        let mut item = rule("regex", "Regex");
        item["recognition"] = json!({"type":"regex","pattern":r"volume (\\d+)"});
        item["action"] = json!({"type":"set_volume","volume":"$1"});
        assert!(validate_commands(&[item.clone()]).is_ok());
        item["recognition"]["pattern"] = json!("(");
        assert!(validate_commands(&[item]).is_err());

        let mut sequence = rule("seq", "Sequence");
        sequence["action"] = json!({"type":"sequence","steps":[
            {"type":"key_event","key":"HOME","delay_ms":100},
            {"type":"set_volume","volume":"25"}
        ]});
        assert!(validate_commands(&[sequence.clone()]).is_ok());
        sequence["action"]["steps"][0]["delay_ms"] = json!("5000");
        assert!(validate_commands(&[sequence.clone()]).is_err());
        sequence["action"]["steps"][0]["delay_ms"] = json!(-1);
        assert!(validate_commands(&[sequence.clone()]).is_err());
        sequence["action"]["steps"] = json!([
            {"type":"key_event","key":"HOME","delay_ms":5000},
            {"type":"key_event","key":"BACK","delay_ms":5000},
            {"type":"key_event","key":"UP","delay_ms":5000},
            {"type":"key_event","key":"DOWN","delay_ms":1}
        ]);
        assert!(validate_commands(&[sequence]).is_err());

        let mut dynamic_url = rule("url", "URL");
        dynamic_url["action"] =
            json!({"type":"open_url","url":"https://example.com/search/$query"});
        assert!(validate_commands(&[dynamic_url.clone()]).is_ok());
        dynamic_url["action"]["url"] = json!("https://$host.example/search");
        assert!(validate_commands(&[dynamic_url]).is_err());

        let mut dynamic_package = rule("pkg", "Package");
        dynamic_package["action"] = json!({"type":"launch_app","package":"$1"});
        assert!(validate_commands(&[dynamic_package]).is_err());
    }

    #[test]
    fn draft_survives_reopening_and_can_be_cleared() {
        let dir = temp_dir();
        let store = RuleStore::open(&dir).unwrap();
        let draft = json!({"step":"name","command":{"name":"Черновик"}});
        store.save_draft(draft.clone()).unwrap();
        let reopened = RuleStore::open(&dir).unwrap();
        assert_eq!(reopened.draft(), Some(draft));
        reopened.clear_draft().unwrap();
        assert!(RuleStore::open(&dir).unwrap().draft().is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn expired_draft_is_not_restored() {
        let dir = temp_dir();
        let _store = RuleStore::open(&dir).unwrap();
        fs::write(
            dir.join("drafts.json"),
            json!({
                "schema_version": SCHEMA_VERSION,
                "saved_at": 0,
                "draft": {"step":"name"}
            })
            .to_string(),
        )
        .unwrap();
        let reopened = RuleStore::open(&dir).unwrap();
        assert!(reopened.draft().is_none());
        fs::remove_dir_all(dir).unwrap();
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
        fs::write(
            dir.join("commands.json"),
            br#"{"schema_version":999,"commands":[]}"#,
        )
        .unwrap();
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
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("commands.corrupt-")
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
