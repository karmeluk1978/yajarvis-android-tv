mod alice;
mod commands;
mod dsl;
mod listener;
mod panel;
mod rules;
mod voice;

use jarvis_plugin_sdk::process::HostLink;
use jarvis_plugin_sdk::{Map, Plugin, Response, Value, json, process};
use rsadb::{Device, Session, auth, transport};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

const TV_WORK_DIR: &str = "/data/local/tmp/yajarvis-android-tv";
const MAX_REPORT_CHARS: usize = 2000;
/// Предел одной операции старого инструмента над уже подключённым ADB-устройством.
const TOOL_DEVICE_TIMEOUT_SECS: u64 = 30;
static CAPTURE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

struct AndroidTv {
    settings: RwLock<Value>,
    key_dir: PathBuf,
    rules: rules::RuleStore,
    host: Mutex<Option<HostLink>>,
    info: RwLock<Value>,
    status: RwLock<panel::CachedStatus>,
    status_checking: AtomicBool,
    voice: Mutex<voice::VoiceState>,
    last_result: Mutex<Option<panel::LastResult>>,
    stopped: AtomicBool,
}

impl AndroidTv {
    fn new(
        settings: Map<String, Value>,
        key_dir: PathBuf,
        rules: rules::RuleStore,
        info: Value,
        host: Option<HostLink>,
    ) -> Self {
        let host_name = settings
            .get("tv_host")
            .and_then(Value::as_str)
            .unwrap_or("192.168.100.5")
            .to_owned();
        let port = settings
            .get("tv_port")
            .and_then(Value::as_u64)
            .unwrap_or(5555);
        Self {
            settings: RwLock::new(Value::Object(settings)),
            key_dir,
            rules,
            host: Mutex::new(host),
            info: RwLock::new(info),
            status: RwLock::new(panel::CachedStatus {
                host: host_name,
                port,
                ..panel::CachedStatus::default()
            }),
            status_checking: AtomicBool::new(false),
            voice: Mutex::new(voice::VoiceState::default()),
            last_result: Mutex::new(None),
            stopped: AtomicBool::new(false),
        }
    }
}

/// Applies the standard `commands` table setting to the runtime store.
///
/// The update is atomic: every row must parse, otherwise the previous runtime
/// rules are kept untouched. An absent or null setting also leaves them as is.
fn apply_commands_setting(
    rules: &rules::RuleStore,
    settings: &serde_json::Map<String, Value>,
) -> Result<(), String> {
    match settings.get("commands") {
        None | Some(Value::Null) => Ok(()),
        Some(Value::Array(rows)) => {
            let runtime = dsl::rows_to_runtime_commands(rows)?;
            if rules.list() != runtime {
                rules.replace(runtime)?;
            }
            Ok(())
        }
        Some(_) => Err("поле commands должно быть массивом записей".into()),
    }
}

fn substitute_shell_command(
    template: &str,
    captures: &BTreeMap<String, String>,
) -> Result<String, String> {
    let placeholder =
        regex::Regex::new(r"\$(?:[0-9]+|[A-Za-z_][A-Za-z0-9_]*)").map_err(|e| e.to_string())?;
    let mut result = String::with_capacity(template.len());
    let mut last = 0;
    for found in placeholder.find_iter(template) {
        result.push_str(&template[last..found.start()]);
        let value = captures
            .get(found.as_str())
            .map(String::as_str)
            .unwrap_or("");
        if value.chars().any(char::is_control) {
            return Err("Распознанный параметр содержит управляющие символы".into());
        }
        result.push('\'');
        result.push_str(&value.replace('\'', "'\\''"));
        result.push('\'');
        last = found.end();
    }
    result.push_str(&template[last..]);
    if result.trim().is_empty() || result.len() > 16384 || result.contains('\0') {
        return Err("Некорректная ADB-команда после подстановки параметров".into());
    }
    Ok(result)
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let a = chunk[0] as u32;
        let b = chunk.get(1).copied().unwrap_or(0) as u32;
        let c = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (a << 16) | (b << 8) | c;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn quote_posix(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Builds the one-shot TV command that uploads, runs and removes an inline script.
fn inline_script_command(encoded: &str, quoted_path: &str, args: &str) -> String {
    format!(
        "mkdir -p {} && printf '%s' '{}' | base64 -d > {} && chmod 700 {} && sh {}{}; __yj_ec=$?; rm -f {}; exit $__yj_ec",
        quote_posix(TV_WORK_DIR),
        encoded,
        quoted_path,
        quoted_path,
        quoted_path,
        args,
        quoted_path
    )
}

#[derive(Debug, PartialEq, Eq)]
struct ShellCapture {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    exit_code: i32,
}

impl ShellCapture {
    fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
}

struct LegacyCaptureMarkers {
    stdout: String,
    stderr: String,
    exit: String,
}

fn capture_nonce() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let sequence = CAPTURE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    format!("{:x}_{nanos:x}_{sequence:x}", std::process::id())
}

fn legacy_capture_markers(nonce: &str) -> LegacyCaptureMarkers {
    LegacyCaptureMarkers {
        stdout: format!("__YJARVIS_STDOUT_{nonce}__"),
        stderr: format!("__YJARVIS_STDERR_{nonce}__"),
        exit: format!("__YJARVIS_EXIT_{nonce}__"),
    }
}

/// Legacy `shell:` devices have no exit-code/stdout/stderr framing. Run the
/// command through a fresh `sh -c`, capture both streams into temporary files
/// on the TV, and emit explicit delimiters around the captured data.
fn legacy_capture_command(command: &str, nonce: &str) -> String {
    let markers = legacy_capture_markers(nonce);
    let output_path = format!("{TV_WORK_DIR}/.capture-{nonce}.out");
    let error_path = format!("{TV_WORK_DIR}/.capture-{nonce}.err");
    format!(
        "mkdir -p {} || exit 125; sh -c {} > {} 2> {}; __yj_ec=$?; printf '%s' '{}'; cat {}; printf '%s' '{}'; cat {}; printf '%s%s\\n' '{}' \"$__yj_ec\"; rm -f {} {}",
        quote_posix(TV_WORK_DIR),
        quote_posix(command),
        quote_posix(&output_path),
        quote_posix(&error_path),
        markers.stdout,
        quote_posix(&output_path),
        markers.stderr,
        quote_posix(&error_path),
        markers.exit,
        quote_posix(&output_path),
        quote_posix(&error_path)
    )
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn parse_legacy_capture(bytes: &[u8], nonce: &str) -> Result<ShellCapture, String> {
    let markers = legacy_capture_markers(nonce);
    let stdout_marker = markers.stdout.as_bytes();
    let stderr_marker = markers.stderr.as_bytes();
    let exit_marker = markers.exit.as_bytes();

    let stdout_at =
        find_bytes(bytes, stdout_marker).ok_or("TV не вернул stdout (нет маркера захвата)")?;
    let stdout_start = stdout_at + stdout_marker.len();
    let stderr_at = stdout_start
        + find_bytes(&bytes[stdout_start..], stderr_marker)
            .ok_or("TV не вернул stderr (нет маркера захвата)")?;
    let stderr_start = stderr_at + stderr_marker.len();
    let exit_at = stderr_start
        + find_bytes(&bytes[stderr_start..], exit_marker)
            .ok_or("TV не вернул код завершения (нет маркера захвата)")?;
    let exit_start = exit_at + exit_marker.len();
    let exit_end = bytes[exit_start..]
        .iter()
        .position(|&byte| byte == b'\n')
        .map(|offset| exit_start + offset)
        .unwrap_or(bytes.len());
    let exit_code = std::str::from_utf8(&bytes[exit_start..exit_end])
        .ok()
        .and_then(|text| text.trim().parse::<i32>().ok())
        .ok_or("TV вернул некорректный код завершения")?;

    Ok(ShellCapture {
        stdout: bytes[stdout_start..stderr_at].to_vec(),
        stderr: bytes[stderr_start..exit_at].to_vec(),
        exit_code,
    })
}

async fn run_shell_capture(
    device: &Device<Session>,
    command: &str,
) -> Result<ShellCapture, String> {
    let shell_v2 = device
        .has_feature("shell_v2")
        .await
        .map_err(|error| format!("Не удалось определить возможности ADB: {error}"))?;
    if shell_v2 {
        let output = device
            .shell(command)
            .await
            .map_err(|error| format!("Ошибка ADB: {error}"))?;
        let exit_code = output
            .exit_code
            .map(i32::from)
            .ok_or("ADB shell_v2 не передал код завершения команды")?;
        Ok(ShellCapture {
            stdout: output.stdout,
            stderr: output.stderr,
            exit_code,
        })
    } else {
        let nonce = capture_nonce();
        let wrapped = legacy_capture_command(command, &nonce);
        let bytes = device
            .shell_v1(&wrapped)
            .await
            .map_err(|error| format!("Ошибка ADB: {error}"))?;
        parse_legacy_capture(&bytes, &nonce)
    }
}

fn stream_preview(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let text = text.trim_end_matches(['\r', '\n']);
    if text.is_empty() {
        return "(пусто)".into();
    }
    let total = text.chars().count();
    if total > MAX_REPORT_CHARS {
        let preview: String = text.chars().take(MAX_REPORT_CHARS).collect();
        format!("{preview}… (обрезано, всего {total} симв.)")
    } else {
        text.to_owned()
    }
}

fn capture_failure_details(capture: &ShellCapture) -> String {
    format!(
        "stdout: {}; stderr: {}",
        stream_preview(&capture.stdout),
        stream_preview(&capture.stderr)
    )
}

/// Applies the sequence `on_error` policy to one failed step. `continue`
/// records the first error and lets later steps run; anything else stops.
fn record_sequence_step_error(
    on_error: Option<&str>,
    error: String,
    first_error: &mut Option<String>,
) -> Result<(), String> {
    if on_error != Some("continue") {
        return Err(error);
    }
    if first_error.is_none() {
        *first_error = Some(error);
    }
    Ok(())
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

    async fn execute_user_action(
        &self,
        action: &Value,
        captures: &BTreeMap<String, String>,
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
                    let mut total_delay_ms = 0u64;
                    let mut first_error: Option<String> = None;
                    for step in steps {
                        let delay = step.get("delay_ms").and_then(Value::as_u64).unwrap_or(0);
                        total_delay_ms = total_delay_ms.checked_add(delay).ok_or_else(|| {
                            "Суммарная пауза в цепочке превышает допустимый лимит".to_string()
                        })?;
                        if delay > dsl::MAX_PAUSE_MS || total_delay_ms > dsl::MAX_SEQUENCE_MS {
                            return Err(format!(
                                "Пауза шага не должна превышать {} мс, суммарная пауза — {} мс",
                                dsl::MAX_PAUSE_MS,
                                dsl::MAX_SEQUENCE_MS
                            ));
                        }
                        if let Err(error) =
                            self.execute_user_action_step(step, captures, &device).await
                        {
                            record_sequence_step_error(
                                action.get("on_error").and_then(Value::as_str),
                                error,
                                &mut first_error,
                            )?;
                        }
                        if delay > 0 {
                            tokio::time::sleep(Duration::from_millis(delay)).await;
                        }
                    }
                    if let Some(error) = first_error {
                        return Err(format!(
                            "Последовательность продолжена после ошибки шага: {error}"
                        ));
                    }
                    Ok(())
                }
                _ => {
                    self.execute_user_action_step(action, captures, &device)
                        .await
                }
            }
        };

        let kind = action
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let declared = action.get("timeout_secs").and_then(Value::as_u64);
        let (base_timeout, needs_connect_grace) = match kind {
            "sequence" => (
                declared.unwrap_or(60).clamp(1, dsl::MAX_SEQUENCE_SECS),
                true,
            ),
            "search" => (
                declared
                    .unwrap_or(dsl::DEFAULT_ADB_TIMEOUT_SECS)
                    .clamp(1, dsl::MAX_TIMEOUT_SECS)
                    .saturating_add(8),
                true,
            ),
            "adb_shell" => (
                declared
                    .unwrap_or(dsl::DEFAULT_ADB_TIMEOUT_SECS)
                    .clamp(1, dsl::MAX_TIMEOUT_SECS),
                true,
            ),
            "shell_script" => (
                declared
                    .unwrap_or(dsl::DEFAULT_SCRIPT_TIMEOUT_SECS)
                    .clamp(1, dsl::MAX_TIMEOUT_SECS),
                true,
            ),
            _ => (
                declared.unwrap_or(20).clamp(1, dsl::MAX_SEQUENCE_SECS),
                false,
            ),
        };
        // Single shell/script/search actions enforce their own precise timeout;
        // allow the connection phase on top of it.
        let grace_secs = if needs_connect_grace {
            self.setting_u64("connect_timeout_secs", 8).clamp(1, 60)
        } else {
            0
        };
        tokio::time::timeout(
            Duration::from_secs(base_timeout.saturating_add(grace_secs)),
            execution,
        )
        .await
        .map_err(|_| format!("Превышено общее время выполнения действия ({base_timeout} секунд)"))?
    }

    async fn execute_user_action_step(
        &self,
        action: &Value,
        captures: &BTreeMap<String, String>,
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
            "adb_shell" => {
                let raw = action
                    .get("command")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "Не задана ADB-команда".to_string())?;
                let command = substitute_shell_command(raw, captures)?;
                let timeout_secs = action
                    .get("timeout_secs")
                    .and_then(Value::as_u64)
                    .filter(|value| (1..=dsl::MAX_TIMEOUT_SECS).contains(value))
                    .unwrap_or(dsl::DEFAULT_ADB_TIMEOUT_SECS);
                let check = action
                    .get("check")
                    .and_then(Value::as_str)
                    .unwrap_or("output");
                let capture = tokio::time::timeout(
                    Duration::from_secs(timeout_secs),
                    run_shell_capture(device, &command),
                )
                .await
                .map_err(|_| format!("ADB-команда не завершилась за {timeout_secs} сек."))?
                .map_err(|error| format!("ADB shell: {error}"))?;
                if capture.exit_code != 0 {
                    return Err(format!(
                        "ADB shell завершился с ошибкой (код {}). {}",
                        capture.exit_code,
                        capture_failure_details(&capture)
                    ));
                }
                if check == "output" {
                    let stdout = capture.stdout_text();
                    let stderr = String::from_utf8_lossy(&capture.stderr);
                    if let Some(line) = Self::failure_diagnostic_line(&stdout)
                        .or_else(|| Self::failure_diagnostic_line(&stderr))
                    {
                        return Err(format!(
                            "ADB shell вернул код 0, но сообщил об ошибке: {line}"
                        ));
                    }
                }
                Ok(())
            }
            "shell_script" => {
                let script = action
                    .get("script")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "Не задан текст shell-скрипта".to_string())?;
                let encoded = base64_encode(script.as_bytes());
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                use std::hash::{Hash, Hasher};
                script.hash(&mut hasher);
                let path = format!("{TV_WORK_DIR}/script-{:016x}.sh", hasher.finish());
                let quoted_path = Self::shell_quote(&path)?;
                let raw_args = action.get("args").and_then(Value::as_str).unwrap_or("");
                let args = if raw_args.trim().is_empty() {
                    String::new()
                } else {
                    format!(" {}", substitute_shell_command(raw_args, captures)?)
                };
                let timeout_secs = action
                    .get("timeout_secs")
                    .and_then(Value::as_u64)
                    .filter(|value| (1..=dsl::MAX_TIMEOUT_SECS).contains(value))
                    .unwrap_or(dsl::DEFAULT_SCRIPT_TIMEOUT_SECS);
                let command = inline_script_command(&encoded, &quoted_path, &args);
                let capture = tokio::time::timeout(
                    Duration::from_secs(timeout_secs),
                    run_shell_capture(device, &command),
                )
                .await
                .map_err(|_| format!("Shell-скрипт не завершился за {timeout_secs} сек."))?
                .map_err(|error| format!("Shell-скрипт: {error}"))?;
                if capture.exit_code != 0 {
                    return Err(format!(
                        "TV shell script завершился с ошибкой (код {}). {}",
                        capture.exit_code,
                        capture_failure_details(&capture)
                    ));
                }
                Ok(())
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
                let verify = action
                    .get("verify_app_launch")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                self.execute_tool_on_device(
                    "android_tv_launch_app",
                    json!({"package":package,"verify":verify}),
                    device,
                )
                .await
                .map(|_| ())
            }
            "stop_app" => {
                let package = field("package")?;
                dsl::validate_package(&package)?;
                if Self::is_protected_system_package(&package) {
                    return Err(format!("Остановка системного пакета {package} запрещена"));
                }
                let output = device
                    .shell(&format!("am force-stop {}", Self::shell_quote(&package)?))
                    .await
                    .map_err(|e| e.to_string())?;
                if !output.success()
                    || Self::shell_output_indicates_failure(&output.stdout_text())
                    || Self::shell_output_indicates_failure(&output.stderr_text())
                {
                    return Err(format!(
                        "Не удалось остановить приложение: {} {}",
                        output.stdout_text().trim(),
                        output.stderr_text().trim()
                    ));
                }
                let verify = action
                    .get("verify_app_stop")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                if verify {
                    Self::verify_app_stopped(device, &package).await?;
                }
                Ok(())
            }
            "search" => {
                let apps = action
                    .get("apps")
                    .and_then(Value::as_array)
                    .ok_or_else(|| "Не задан список приложений поиска".to_string())?;
                let packages: Vec<String> = apps
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
                if packages.is_empty() {
                    return Err("Не задан список приложений поиска".into());
                }
                let template = action
                    .get("url")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "Не задан URL поиска".to_string())?;
                let query = field("query")?;
                let url = dsl::render_search_url(template, &query)?;
                let command = format!(
                    "am start -a android.intent.action.VIEW -d {}",
                    Self::shell_quote(&url)?
                );
                let timeout_secs = action
                    .get("timeout_secs")
                    .and_then(Value::as_u64)
                    .filter(|value| (1..=dsl::MAX_TIMEOUT_SECS).contains(value))
                    .unwrap_or(dsl::DEFAULT_ADB_TIMEOUT_SECS);
                let output =
                    tokio::time::timeout(Duration::from_secs(timeout_secs), device.shell(&command))
                        .await
                        .map_err(|_| format!("Поиск не запустился за {timeout_secs} сек."))?
                        .map_err(|error| format!("ADB shell: {error}"))?;
                let stdout = output.stdout_text();
                let stderr = output.stderr_text();
                let diagnostic = Self::failure_diagnostic_line(&stdout)
                    .or_else(|| Self::failure_diagnostic_line(&stderr));
                if !output.success() || diagnostic.is_some() {
                    let details = diagnostic.map(str::to_owned).unwrap_or_else(|| {
                        let text = format!("{} {}", stdout.trim(), stderr.trim());
                        text.trim().to_owned()
                    });
                    return Err(if details.is_empty() {
                        "Не удалось выполнить поиск".into()
                    } else {
                        format!("Не удалось выполнить поиск: {details}")
                    });
                }
                let package_refs: Vec<&str> = packages.iter().map(String::as_str).collect();
                Self::verify_foreground_package(device, &package_refs).await?;
                Ok(())
            }
            _ => Err(format!("Тип действия {kind} не поддерживается")),
        }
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

    /// Returns the first line that looks like an Android/Java diagnostic.
    /// Leading `*` and whitespace are ignored so monkey's
    /// `** No activities found to run, monkey aborted.` is caught.
    fn failure_diagnostic_line(output: &str) -> Option<&str> {
        output.lines().find_map(|line| {
            let cleaned = line.trim_start_matches(|c: char| c == '*' || c.is_whitespace());
            let lower = cleaned.to_ascii_lowercase();
            let matches = lower.starts_with("error:")
                || lower.starts_with("exception:")
                || lower.starts_with("permission denial:")
                || lower.starts_with("java.")
                || lower.starts_with("android.")
                || lower.starts_with("exception occurred while")
                || lower.starts_with("error type ")
                || lower.starts_with("unable to resolve")
                || lower.starts_with("no activities found")
                || lower.starts_with("monkey aborted")
                || lower.contains("monkey aborted");
            matches.then_some(cleaned)
        })
    }

    fn shell_output_indicates_failure(output: &str) -> bool {
        Self::failure_diagnostic_line(output).is_some()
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
        if value.is_empty() || value.len() > 8192 || value.chars().any(char::is_control) {
            return Err("Некорректное значение команды".into());
        }
        Ok(format!("'{}'", value.replace('\'', "'\\''")))
    }

    fn volume_command(volume: u64) -> Result<String, String> {
        if volume > 100 {
            return Err("Громкость должна быть от 0 до 100".into());
        }
        Ok(format!("media volume --stream 3 --set {volume}"))
    }

    fn configured_commands_list(&self) -> Value {
        let stored = self.rules.list();
        let mut listed = Vec::with_capacity(stored.len());
        let mut enabled_count = 0usize;
        for command in &stored {
            let Some(id) = command.get("id").and_then(Value::as_str) else {
                continue;
            };
            let Some(name) = command.get("name").and_then(Value::as_str) else {
                continue;
            };
            let enabled = command
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            if enabled {
                enabled_count += 1;
            }
            let priority = command.get("priority").and_then(Value::as_i64).unwrap_or(0);
            listed.push(json!({
                "id": id,
                "name": name,
                "enabled": enabled,
                "priority": priority
            }));
        }
        let count = listed.len();
        json!({
            "ok": true,
            "count": count,
            "enabled_count": enabled_count,
            "commands": listed,
            "hint": "Передайте phrase с исходной фразой пользователя или name с id/названием команды; captures — объект подстановок ($1, $name)."
        })
    }

    async fn execute_configured_command(
        &self,
        args: Value,
        context: &Value,
    ) -> Result<Value, String> {
        let object = args
            .as_object()
            .ok_or_else(|| "Аргументы android_tv_run_command должны быть объектом".to_string())?;
        let name = object
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        // dialog.context: если модель не передала phrase, используем текущую
        // реплику пользователя только для сопоставления и не сохраняем её.
        let context_phrase = context
            .get("user_text")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let phrase = object
            .get("phrase")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .or_else(|| if name.is_none() { context_phrase } else { None });
        let explicit_captures = commands::parse_captures(object.get("captures"))?;
        let has_user_turn = context.get("user_turn_id").is_some();

        if name.is_none() && phrase.is_none() {
            if !explicit_captures.is_empty() {
                return Err("Параметр captures требует name или phrase".into());
            }
            return Ok(self.configured_commands_list());
        }
        if name.is_some() && phrase.is_some() {
            return Err("Укажите только один параметр: name или phrase".into());
        }
        // Любая новая команда (в том числе через инструмент) отменяет
        // ранее отложенный вопрос голосового уточнения.
        self.on_new_command("новая команда через инструмент");

        let stored = self.rules.list();
        let mut matched = if let Some(phrase) = phrase {
            commands::match_command(phrase, &stored).ok_or_else(|| {
                "Фраза не совпала ни с одной включённой командой. Вызовите инструмент без параметров, чтобы получить список команд".to_string()
            })?
        } else {
            commands::match_by_name(name.unwrap_or_default(), &stored)?
        };
        let speaker = context.get("speaker");
        let recognized = context.get("recognized").and_then(Value::as_bool);
        if !commands::access_allows(&matched, speaker, recognized) {
            return Err("Команда недоступна для этого говорящего".into());
        }
        matched.captures.extend(explicit_captures);

        match self
            .execute_user_action(&matched.action, &matched.captures)
            .await
        {
            Ok(()) => {
                let reply = commands::substitute(&matched.success_reply, &matched.captures);
                self.record_result(&matched.name, true, &reply, "");
                Ok(json!({
                    "ok": true,
                    "id": matched.id,
                    "command": matched.name,
                    "reply": reply
                }))
            }
            Err(error) => {
                eprintln!("android-tv: выполнение {}: {error}", matched.id);
                let reply = commands::substitute(&matched.error_reply, &matched.captures);
                self.record_result(&matched.name, false, &reply, &error);
                if has_user_turn {
                    self.arm_followup(&error, &reply);
                }
                Ok(json!({
                    "ok": false,
                    "id": matched.id,
                    "command": matched.name,
                    "reply": reply,
                    "error": error
                }))
            }
        }
    }

    /// Отложенный результат инструмента через `dialog.complete`.
    /// Билет хранится только в памяти фоновой задачи и не попадает в логи.
    async fn defer_configured_command(
        self: &Arc<Self>,
        args: Value,
        context: &Value,
        continuation: &Value,
    ) -> Result<Value, String> {
        let ticket = continuation
            .get("ticket")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "Ядро передало некорректный continuation".to_string())?;
        let max_bytes = continuation
            .get("max_bytes")
            .and_then(Value::as_u64)
            .unwrap_or(16 * 1024)
            .clamp(1, 16 * 1024) as usize;
        let has_request = args
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|v| !v.trim().is_empty())
            || args
                .get("phrase")
                .and_then(Value::as_str)
                .is_some_and(|v| !v.trim().is_empty())
            || context
                .get("user_text")
                .and_then(Value::as_str)
                .is_some_and(|v| !v.trim().is_empty());
        if !has_request {
            let mut clean = context.clone();
            if let Some(obj) = clean.as_object_mut() {
                obj.remove("continuation");
            }
            return self.execute_configured_command(args, &clean).await;
        }
        let Some(host) = self.host_link() else {
            return Err("Нет связи с ядром для отложенного результата".into());
        };
        let mut clean_context = context.clone();
        if let Some(obj) = clean_context.as_object_mut() {
            obj.remove("continuation");
        }
        // В фоновую задачу не передаётся объект continuation целиком:
        // только непрозрачный ticket в локальной переменной.
        let tv = self.clone();
        tokio::spawn(async move {
            let result = tv.execute_configured_command(args, &clean_context).await;
            let text = match result {
                Ok(value) => {
                    let reply = value
                        .get("reply")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim();
                    if value.get("ok").and_then(Value::as_bool) == Some(true) {
                        if reply.is_empty() {
                            format!(
                                "Команда «{}» выполнена.",
                                value
                                    .get("command")
                                    .and_then(Value::as_str)
                                    .unwrap_or("Android TV")
                            )
                        } else {
                            reply.to_owned()
                        }
                    } else if !reply.is_empty() {
                        reply.to_owned()
                    } else if let Some(error) = value.get("error").and_then(Value::as_str) {
                        format!("Не удалось выполнить команду: {error}")
                    } else {
                        "Команда не выполнена.".to_owned()
                    }
                }
                Err(error) => format!("Не удалось выполнить команду: {error}"),
            };
            let mut clipped = voice::truncate_bytes(text.trim(), max_bytes);
            if clipped.is_empty() {
                clipped = "Готово.".to_owned();
            }
            if let Err(error) = host.complete_dialog(&ticket, &clipped).await {
                eprintln!("android-tv: dialog.complete не принят: {error}");
            }
        });
        Ok(json!({
            "deferred": true,
            "message": "Выполняю команду на телевизоре."
        }))
    }

    async fn execute_tool(
        self: &Arc<Self>,
        name: &str,
        args: Value,
        context: &Value,
    ) -> Result<Value, String> {
        if name == "android_tv_run_command" {
            if let Some(continuation) = context
                .get("continuation")
                .filter(|value| value.is_object())
            {
                return self
                    .defer_configured_command(args, context, continuation)
                    .await;
            }
            return self.execute_configured_command(args, context).await;
        }
        if !matches!(
            name,
            "android_tv_status"
                | "android_tv_power_on"
                | "android_tv_power_off"
                | "android_tv_home"
                | "android_tv_pause"
                | "android_tv_resume"
                | "android_tv_play_pause"
                | "android_tv_volume_set"
                | "android_tv_launch_app"
                | "android_tv_youtube_search"
        ) {
            return Err(format!("Неизвестный инструмент Android TV: {name}"));
        }
        self.on_new_command("новая команда через инструмент");
        let has_user_turn = context.get("user_turn_id").is_some();
        let device = match self.connect().await {
            Ok(device) => device,
            Err(error) => {
                self.record_result(name, false, "", &error);
                if has_user_turn {
                    self.arm_followup(&error, "");
                }
                return Err(error);
            }
        };
        match self.execute_tool_on_device(name, args, &device).await {
            Ok(value) => {
                let summary = value
                    .get("model")
                    .and_then(Value::as_str)
                    .unwrap_or("выполнено");
                self.record_result(name, true, summary, "");
                Ok(value)
            }
            Err(error) => {
                self.record_result(name, false, "", &error);
                if has_user_turn {
                    self.arm_followup(&error, "");
                }
                Err(error)
            }
        }
    }

    async fn execute_tool_on_device(
        &self,
        name: &str,
        args: Value,
        device: &Device<Session>,
    ) -> Result<Value, String> {
        tokio::time::timeout(
            Duration::from_secs(TOOL_DEVICE_TIMEOUT_SECS),
            self.execute_tool_on_device_inner(name, args, device),
        )
        .await
        .map_err(|_| {
            format!("Инструмент Android TV не ответил за {TOOL_DEVICE_TIMEOUT_SECS} секунд")
        })?
    }

    async fn execute_tool_on_device_inner(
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
            | "android_tv_pause"
            | "android_tv_resume"
            | "android_tv_play_pause" => {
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
                let command = Self::volume_command(volume)?;
                let output = device
                    .shell(&command)
                    .await
                    .map_err(|e| format!("Не удалось выполнить установку громкости: {e}"))?;
                if !output.success() {
                    return Err(format!(
                        "Не удалось установить громкость: {} {}",
                        output.stdout_text(),
                        output.stderr_text()
                    ));
                }
                Ok(json!({
                    "sent": true,
                    "verified": false,
                    "volume_percent": volume,
                    "command": command,
                    "output": output.stdout_text()
                }))
            }
            "android_tv_launch_app" => {
                let package = args
                    .get("package")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "Параметр package обязателен".to_string())?
                    .to_owned();
                dsl::validate_package(&package)?;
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
                let verify = args.get("verify").and_then(Value::as_bool).unwrap_or(true);
                let verified = if verify {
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
                if query.is_empty() || query.chars().count() > 160 {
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
                let verified = Some(
                    Self::verify_foreground_package(
                        device,
                        &[
                            "com.google.android.youtube.tv",
                            "com.google.android.youtube",
                        ],
                    )
                    .await?,
                );
                Ok(
                    json!({"sent":true,"verified":verified.is_some(),"query":query,"foreground":verified,"output":output.stdout_text()}),
                )
            }
            _ => Err(format!("Неизвестный инструмент Android TV: {name}")),
        }
    }
}

struct TvPlugin(Arc<AndroidTv>);

impl Plugin for TvPlugin {
    fn configure(&self, settings: Map<String, Value>) {
        *self.0.settings.write().unwrap_or_else(|e| e.into_inner()) =
            Value::Object(settings.clone());
        if let Err(error) = apply_commands_setting(&self.0.rules, &settings) {
            eprintln!(
                "android-tv: настройки команд не применены, оставлены прежние правила: {error}"
            );
        }
        self.0.reset_status_cache();
        if !settings
            .get("voice_followup")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            self.0.clear_pending_followup("режим выключен в настройках");
        }
        if !self.0.stopped.load(Ordering::SeqCst)
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            let tv = self.0.clone();
            handle.spawn(async move {
                let _ = tv.refresh_status().await;
            });
        }
    }

    fn stop(&self) {
        self.0.begin_shutdown();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let tv = self.0.clone();
            handle.spawn(async move {
                let _ = tv.cancel_announcement().await;
            });
        }
    }

    fn request(&self, method: &str, params: Value) -> Response<'_> {
        let method = method.to_owned();
        let tv = self.0.clone();
        Box::pin(async move {
            match method.as_str() {
                // null — «не моё»: фраза Джарвиса идёт дальше к модели.
                // При этом новая команда отменяет отложенный вопрос.
                "command" => {
                    tv.on_new_command("новая команда");
                    Ok(Value::Null)
                }
                "event" => {
                    tv.handle_event(params).await?;
                    Ok(Value::Null)
                }
                "tool" => {
                    let name = params
                        .get("name")
                        .and_then(Value::as_str)
                        .ok_or_else(|| "Вызов инструмента без имени".to_string())?;
                    let args = params
                        .get("arguments")
                        .cloned()
                        .unwrap_or_else(|| json!({}));
                    tv.execute_tool(name, args, &params).await
                }
                "voice.command" => tv.handle_voice_command(params).await,
                "panel.state" => Ok(tv.panel_state()),
                "panel.action" => tv.panel_action(&params).await,
                "panel.widget.render" => Ok(tv.widget_render(&params)),
                "panel.widget.action" => tv.widget_action(&params).await,
                "panel.page.render" => Ok(tv.page_render(&params)),
                "uninstall" => {
                    tv.begin_shutdown();
                    Ok(Value::Null)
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
            json!({"type":"function","name":"android_tv_run_command","description":"Выполнить любую настроенную голосовую команду Android TV из таблицы «Команды»: стандартную или добавленную пользователем. Передай исходную фразу пользователя в phrase либо id/название в name. Без параметров возвращает список доступных команд. Возвращает ok, готовый reply для пользователя и error при сбое действия.","parameters":{"type":"object","properties":{"name":{"type":"string","minLength":1,"maxLength":200,"description":"id или название команды из списка, полученного вызовом без параметров"},"phrase":{"type":"string","minLength":1,"maxLength":2048,"description":"Исходная фраза пользователя для сопоставления по тем же DSL-правилам, что у Алисы"},"captures":{"type":"object","additionalProperties":{"type":"string","maxLength":512},"description":"Подстановки для команды, выбранной по name: ключи вида $1 или $query (допускается без $)"}},"additionalProperties":false}}),
        ]
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::io::Result<()> {
    process::serve_rpc(|init, host| {
        // process::serve_rpc preserves the persistent data directory as CWD.
        let data_dir = std::env::current_dir().map_err(|e| e.to_string())?;
        let key_dir = data_dir.join("keys");
        let rules = rules::RuleStore::open(&data_dir)?;
        let tv = Arc::new(AndroidTv::new(
            init.settings.clone(),
            key_dir,
            rules,
            init.info.clone(),
            Some(host),
        ));
        if let Err(error) = apply_commands_setting(&tv.rules, &init.settings) {
            eprintln!(
                "android-tv: начальные настройки команд не применены, оставлены прежние правила: {error}"
            );
        }
        listener::spawn(tv.clone());
        panel::spawn_status_refresh(tv.clone());
        Ok(Box::new(TvPlugin(tv)))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use jarvis_plugin_sdk::json;
    use std::path::PathBuf;

    fn test_dir() -> PathBuf {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("android-tv-main-{n}"));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn rows() -> Value {
        json!([
            {
                "name": "Громкость",
                "enabled": true,
                "priority": 30,
                "phrases": "success: Готово\nerror: Не вышло\nregex: громкость\\s+(?P<level>\\d{1,3})\n> success: Уровень $level\n",
                "action": "volume: $level\n"
            },
            {
                "name": "Ютуб",
                "priority": 5,
                "phrases": "mode: words\nоткрой ютуб\nsuccess: Открываю\n",
                "action": "search: app=com.google.android.youtube.tv url=\"https://www.youtube.com/results?search_query={q}\" query=\"$1\"\n"
            }
        ])
    }

    fn settings(commands: Value) -> serde_json::Map<String, Value> {
        json!({"tv_host":"192.168.100.5","commands":commands})
            .as_object()
            .unwrap()
            .clone()
    }

    #[test]
    fn commands_setting_is_parsed_and_applied_atomically() {
        let dir = test_dir();
        let store = rules::RuleStore::open(&dir).unwrap();
        assert!(store.list().is_empty());

        let mut map = settings(rows());
        map.insert("scripts".into(), json!([{"id":"legacy"}]));
        map.insert("verify_app_launch".into(), json!(false));
        apply_commands_setting(&store, &map).unwrap();
        let applied = store.list();
        assert_eq!(applied.len(), 2);
        assert_eq!(applied[0]["id"], "cmd-0001");
        assert_eq!(applied[0]["recognition"]["type"], "dsl");
        assert_eq!(applied[1]["action"]["type"], "sequence");
        assert_eq!(applied[1]["action"]["steps"][0]["type"], "search");

        let before = store.list();
        let invalid = settings(json!([
            {"name":"Плохая","phrases":"привет","action":"volume: 101"}
        ]));
        assert!(apply_commands_setting(&store, &invalid).is_err());
        assert_eq!(store.list(), before);

        let mut absent = serde_json::Map::new();
        absent.insert("tv_host".into(), json!("192.168.100.5"));
        apply_commands_setting(&store, &absent).unwrap();
        assert_eq!(store.list(), before);

        apply_commands_setting(&store, &settings(json!([]))).unwrap();
        assert!(store.list().is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn legacy_editor_rows_keep_previous_runtime_rules() {
        let dir = test_dir();
        let store = rules::RuleStore::open(&dir).unwrap();
        apply_commands_setting(&store, &settings(rows())).unwrap();
        let before = store.list();
        let legacy = settings(json!([{
            "id": "old", "name": "Старая", "enabled": true, "priority": 0,
            "recognition": {"type": "simple", "mode": "exact", "phrases": ["старая"]},
            "action": {"type": "key_event", "key": "HOME"},
            "replies": {"success": "", "error": ""}
        }]));
        let error = apply_commands_setting(&store, &legacy).unwrap_err();
        assert!(
            error.contains("phrases") || error.contains("action"),
            "{error}"
        );
        assert_eq!(store.list(), before);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn volume_parser_enforces_android_tv_percentage_range() {
        assert_eq!(parse_volume("0").unwrap(), 0);
        assert_eq!(parse_volume("100").unwrap(), 100);
        assert!(parse_volume("101").is_err());
        assert!(parse_volume("-1").is_err());
        assert!(parse_volume("громко").is_err());
    }

    #[test]
    fn builds_classar_bridge_compatible_absolute_volume_command() {
        assert_eq!(
            AndroidTv::volume_command(42).unwrap(),
            "media volume --stream 3 --set 42"
        );
        assert!(AndroidTv::volume_command(101).is_err());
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
        assert_eq!(
            AndroidTv::keycode_for_action("android_tv_play_pause"),
            Some(85)
        );
        assert_eq!(AndroidTv::keycode_for_action("android_tv_pause"), Some(127));
        assert_eq!(
            AndroidTv::keycode_for_action("android_tv_resume"),
            Some(126)
        );
        assert_eq!(AndroidTv::keycode_for_action("unknown"), None);
    }

    #[test]
    fn shell_output_failures_are_not_reported_as_success() {
        for output in [
            "Error: Activity not started",
            "Exception: boom",
            "java.lang.IllegalArgumentException",
            "android.content.ActivityNotFoundException",
            "Error type 3",
            "** No activities found to run, monkey aborted.",
            "Permission denial: starting Intent",
        ] {
            assert!(
                AndroidTv::shell_output_indicates_failure(output),
                "{output}"
            );
        }
        for output in [
            "",
            "Events injected: 1",
            "http://example.com/Error: not a diagnostic",
            "stdout: Error: echoed data",
        ] {
            // The last line is a diagnostic because the marker is at line start
            // after the "stdout: " prefix? No: it starts with "stdout:", so it
            // must stay unflagged.
            assert!(
                !AndroidTv::shell_output_indicates_failure(output),
                "{output}"
            );
        }
        assert_eq!(
            AndroidTv::failure_diagnostic_line("** No activities found to run, monkey aborted."),
            Some("No activities found to run, monkey aborted.")
        );
    }

    #[test]
    fn shell_quoting_and_substitution_are_single_arguments() {
        assert_eq!(AndroidTv::shell_quote("a b").unwrap(), "'a b'");
        assert_eq!(AndroidTv::shell_quote("it's").unwrap(), "'it'\\''s'");
        assert!(AndroidTv::shell_quote("").is_err());
        assert!(AndroidTv::shell_quote("a\nb").is_err());
        assert!(AndroidTv::shell_quote(&"a".repeat(8193)).is_err());

        let mut captures = BTreeMap::new();
        captures.insert("$1".into(), "cats & dogs".into());
        assert_eq!(
            substitute_shell_command("input text $1", &captures).unwrap(),
            "input text 'cats & dogs'"
        );
        assert_eq!(
            substitute_shell_command("input text $1", &BTreeMap::new()).unwrap(),
            "input text ''"
        );
        captures.insert("$2".into(), "line\nbreak".into());
        assert!(substitute_shell_command("input text $2", &captures).is_err());
    }

    #[test]
    fn base64_encoder_handles_padding_and_empty_input() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn inline_script_wrapper_removes_the_temp_file() {
        let command = inline_script_command(
            "ZWNobyBU",
            "'/data/local/tmp/yajarvis-android-tv/script-1.sh'",
            " 'x'",
        );
        assert!(command.contains("base64 -d > '/data/local/tmp/yajarvis-android-tv/script-1.sh'"));
        assert!(command.contains("chmod 700 '/data/local/tmp/yajarvis-android-tv/script-1.sh'"));
        assert!(command.contains("sh '/data/local/tmp/yajarvis-android-tv/script-1.sh' 'x'"));
        assert!(command.contains("rm -f '/data/local/tmp/yajarvis-android-tv/script-1.sh'"));
        assert!(command.contains("exit $__yj_ec"));
    }

    #[test]
    fn legacy_capture_parses_stdout_stderr_and_exit_code() {
        let nonce = "testnonce";
        let markers = legacy_capture_markers(nonce);
        let bytes = format!(
            "noise{}stdout data{}stderr data{}7\n",
            markers.stdout, markers.stderr, markers.exit
        );
        let capture = parse_legacy_capture(bytes.as_bytes(), nonce).unwrap();
        assert_eq!(capture.stdout, b"stdout data");
        assert_eq!(capture.stderr, b"stderr data");
        assert_eq!(capture.exit_code, 7);
    }

    #[test]
    fn capture_failure_details_report_streams_and_truncate() {
        let long = "я".repeat(MAX_REPORT_CHARS + 5);
        let capture = ShellCapture {
            stdout: long.into_bytes(),
            stderr: b"boom".to_vec(),
            exit_code: 3,
        };
        let details = capture_failure_details(&capture);
        assert!(details.contains("stdout:"));
        assert!(details.contains("stderr: boom"));
        assert!(details.contains("обрезано"));
    }

    #[test]
    fn sequence_error_policy_stops_or_continues_after_failed_step() {
        let mut first = None;
        assert!(record_sequence_step_error(None, "stop".into(), &mut first).is_err());
        assert!(first.is_none());

        let mut first = None;
        assert!(record_sequence_step_error(Some("continue"), "one".into(), &mut first).is_ok());
        assert_eq!(first.as_deref(), Some("one"));
        assert!(record_sequence_step_error(Some("continue"), "two".into(), &mut first).is_ok());
        assert_eq!(first.as_deref(), Some("one"));
    }

    #[test]
    fn prepared_plugins_json_has_18_valid_commands() {
        let document: Value = serde_json::from_str(include_str!("../plugins.json")).unwrap();
        let plugin = &document["android-tv"];
        assert_eq!(plugin["enabled"], true);
        assert_eq!(plugin["settings"]["tv_host"], "192.168.100.5");
        assert_eq!(plugin["settings"]["tv_port"], 5555);
        let settings = plugin["settings"].as_object().unwrap();
        let rows = settings["commands"].as_array().unwrap();
        assert_eq!(rows.len(), 18);
        let runtime = dsl::rows_to_runtime_commands(rows).unwrap();
        assert_eq!(runtime.len(), 18);
        assert!(runtime.iter().all(|command| command["enabled"] == true));

        let found = commands::match_command("Громкость 42", &runtime).unwrap();
        assert_eq!(found.name, "Установить громкость");
        assert_eq!(found.captures["$1"], "42");
        assert_eq!(found.success_reply, "Готово");
        assert_eq!(found.error_reply, "Ошибка");
        assert_eq!(found.action["steps"][0]["type"], "set_volume");

        let found = commands::match_command("открой ютуб", &runtime).unwrap();
        assert_eq!(found.name, "Открыть YouTube");
        assert_eq!(
            found.action["steps"][0]["package"],
            "com.google.android.youtube.tv"
        );

        let found = commands::match_command("открой YouTube", &runtime).unwrap();
        assert_eq!(found.name, "Открыть YouTube");

        let found = commands::match_command("найди на ютубе котики", &runtime).unwrap();
        assert_eq!(found.name, "Найти на YouTube");
        assert_eq!(found.captures["$1"], "котики");
        assert_eq!(found.action["steps"][0]["type"], "search");

        let found = commands::match_command("найди на youtube котики", &runtime).unwrap();
        assert_eq!(found.name, "Найти на YouTube");
        assert_eq!(found.captures["$1"], "котики");

        let found = commands::match_command("включи звук", &runtime).unwrap();
        assert_eq!(found.name, "Переключить звук (Mute)");
        assert_eq!(found.action["steps"][0]["command"], "input keyevent 164");

        let found = commands::match_command("перемотай вперед", &runtime).unwrap();
        assert_eq!(found.name, "Перемотка вперёд");
        assert_eq!(found.action["steps"][0]["command"], "input keyevent 90");

        let found = commands::match_command("перемотай вперёд", &runtime).unwrap();
        assert_eq!(found.name, "Перемотка вперёд");
    }

    #[test]
    fn configured_command_list_and_universal_tool_are_exposed() {
        let dir = test_dir();
        let store = rules::RuleStore::open(&dir).unwrap();
        apply_commands_setting(&store, &settings(rows())).unwrap();
        let tv = TvPlugin(Arc::new(AndroidTv::new(
            json!({"tv_host":"192.168.100.5"})
                .as_object()
                .unwrap()
                .clone(),
            dir.join("keys"),
            store,
            json!({}),
            None,
        )));

        let tools = tv.tools();
        let names: Vec<&str> = tools
            .iter()
            .filter_map(|tool| tool.get("name").and_then(Value::as_str))
            .collect();
        assert_eq!(names.len(), 11);
        assert!(names.contains(&"android_tv_run_command"));
        assert!(!names.contains(&"android_tv_back"));
        assert!(!names.contains(&"android_tv_up"));

        let listed = tv.0.configured_commands_list();
        assert_eq!(listed["count"], 2);
        assert_eq!(listed["enabled_count"], 2);
        assert_eq!(listed["commands"][0]["name"], "Громкость");
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn test_tv(dir: &PathBuf, settings: Value, info: Value) -> Arc<AndroidTv> {
        let store = rules::RuleStore::open(dir).unwrap();
        Arc::new(AndroidTv::new(
            settings.as_object().unwrap().clone(),
            dir.join("keys"),
            store,
            info,
            None,
        ))
    }

    #[test]
    fn manifest_declares_api2_voice_widget_and_live_page() {
        let manifest: Value = serde_json::from_str(include_str!("../plugin.json")).unwrap();
        assert_eq!(manifest["version"], rules::PLUGIN_VERSION);
        assert_eq!(manifest["version"], "0.10.2");
        assert_eq!(manifest["kind"], "rust");
        assert_eq!(manifest["arch"], "arm64");
        assert_eq!(manifest["api"], 2);
        assert_eq!(manifest["min_core"], "0.11.9");
        assert_eq!(manifest["live_page"], true);
        assert!(manifest.get("restart_on_settings").is_none());
        assert_eq!(manifest["icon"], "speaker");

        let provides = manifest["provides"].as_array().unwrap();
        for required in ["tools", "events", "panel_state"] {
            assert!(provides.iter().any(|value| value == required), "{required}");
        }
        let permissions = manifest["permissions"].as_array().unwrap();
        for required in [
            "say",
            "dialog",
            "dialog.start",
            "dialog.prompt",
            "dialog.listen",
            "dialog.rephrase",
            "dialog.context",
            "dialog.complete",
        ] {
            assert!(
                permissions.iter().any(|value| value == required),
                "нет права {required}"
            );
        }
        let types = manifest["types"].as_array().unwrap();
        assert!((1..=3).contains(&types.len()));
        assert!(types.iter().all(|value| matches!(
            value.as_str(),
            Some(
                "voice"
                    | "llm"
                    | "tts"
                    | "stt"
                    | "music"
                    | "home"
                    | "tools"
                    | "widget"
                    | "network"
                    | "wake"
                    | "other"
            )
        )));

        let actions = manifest["actions"].as_array().unwrap();
        assert!(!actions.is_empty() && actions.len() <= 16);
        for action in actions {
            let id = action["id"].as_str().unwrap();
            assert!((2..=32).contains(&id.len()), "{id}");
            assert!(
                id.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            );
            assert!(!action["label"].as_str().unwrap().trim().is_empty());
        }
        let widgets = manifest["widgets"].as_array().unwrap();
        assert_eq!(widgets.len(), 1);
        assert_eq!(widgets[0]["id"], "tv-status");
        assert_eq!(widgets[0]["default_size"], "md");
        assert!((5..=3600).contains(&widgets[0]["refresh_s"].as_u64().unwrap()));

        let settings = manifest["settings"].as_array().unwrap();
        let keys: Vec<&str> = settings
            .iter()
            .map(|setting| setting["key"].as_str().unwrap())
            .collect();
        for required in [
            "tv_host",
            "tv_port",
            "connect_timeout_secs",
            "voice_feedback",
            "voice_rephrase",
            "voice_prompt",
            "voice_followup",
            "voice_followup_question",
            "voice_profile",
            "voice_volume",
            "commands",
        ] {
            assert!(keys.contains(&required), "нет настройки {required}");
        }
        assert!(!keys.contains(&"scripts"));
        let followup = settings
            .iter()
            .find(|setting| setting["key"] == "voice_followup")
            .unwrap();
        assert_eq!(followup["default"], false, "режим уточнения opt-in");
        let feedback = settings
            .iter()
            .find(|setting| setting["key"] == "voice_feedback")
            .unwrap();
        assert_eq!(feedback["default"], false);
        let rephrase = settings
            .iter()
            .find(|setting| setting["key"] == "voice_rephrase")
            .unwrap();
        assert_eq!(rephrase["default"], false);

        let commands = settings
            .iter()
            .find(|setting| setting["key"] == "commands")
            .unwrap();
        assert_eq!(commands["type"], "table");
        assert_eq!(commands["max_items"], 200);
        assert_eq!(commands["group_by"], "group");
        assert_eq!(commands["group_none_label"], "Без группы");
        assert_eq!(commands["add_group_label"], "Создать группу");
        assert_eq!(commands["inline_editor"], false);
        assert_eq!(commands["row_toggle"], true);
        assert_eq!(commands["scroll"], true);
        assert!(commands.get("schema").is_none());
        let fields = commands["fields"].as_array().unwrap();
        let field_keys: Vec<&str> = fields
            .iter()
            .map(|field| field["key"].as_str().unwrap())
            .collect();
        assert_eq!(
            field_keys,
            [
                "name",
                "group",
                "enabled",
                "priority",
                "speakers",
                "require_recognized",
                "phrases",
                "action"
            ]
        );
        let group_field = fields.iter().find(|field| field["key"] == "group").unwrap();
        assert_eq!(group_field["hidden"], true);
        let sections: Vec<&str> = fields
            .iter()
            .map(|field| field["section"].as_str().unwrap())
            .collect();
        assert_eq!(
            sections,
            [
                "Основное",
                "Основное",
                "Основное",
                "Основное",
                "Доступ",
                "Доступ",
                "Распознавание",
                "Действия"
            ]
        );
    }

    #[test]
    fn dsl_parses_access_filters_and_commands_apply_them() {
        let rows = json!([{
            "name": "Только для Анны",
            "speakers": "Анна, anna-id",
            "require_recognized": true,
            "phrases": "громкость 10",
            "action": "volume: 10"
        }]);
        let runtime = dsl::rows_to_runtime_commands(rows.as_array().unwrap()).unwrap();
        assert_eq!(runtime[0]["access"]["speakers"], json!(["Анна", "anna-id"]));
        assert_eq!(runtime[0]["access"]["require_recognized"], true);
        let matched = commands::match_command("громкость 10", &runtime).unwrap();
        assert!(commands::access_allows(
            &matched,
            Some(&json!({"id":"user-1","name":"Анна","confident":true})),
            Some(true)
        ));
        assert!(!commands::access_allows(
            &matched,
            Some(&json!({"id":"user-2","name":"Борис","confident":true})),
            Some(true)
        ));
        assert!(!commands::access_allows(
            &matched,
            Some(&json!({"id":"user-1","name":"Анна","confident":true})),
            Some(false)
        ));
        assert!(!commands::access_allows(&matched, None, None));

        let bad = json!([{
            "name": "Плохой доступ",
            "speakers": 42,
            "phrases": "тест",
            "action": "volume: 1"
        }]);
        assert!(dsl::rows_to_runtime_commands(bad.as_array().unwrap()).is_err());
    }

    #[tokio::test]
    async fn configured_command_uses_dialog_context_and_speaker_filter() {
        let dir = test_dir();
        let tv = test_tv(
            &dir,
            json!({
                "tv_host": "192.168.100.5",
                "commands": [{
                    "name": "Громкость для Анны",
                    "speakers": "Анна",
                    "require_recognized": true,
                    "phrases": "громкость 10",
                    "action": "volume: 10"
                }]
            }),
            json!({}),
        );
        apply_commands_setting(
            &tv.rules,
            json!({
                "commands": [{
                    "name": "Громкость для Анны",
                    "speakers": "Анна",
                    "require_recognized": true,
                    "phrases": "громкость 10",
                    "action": "volume: 10"
                }]
            })
            .as_object()
            .unwrap(),
        )
        .unwrap();

        // user_text из dialog.context используется как phrase без сохранения.
        let denied_speaker = tv
            .execute_configured_command(
                json!({}),
                &json!({
                    "user_text": "громкость 10",
                    "speaker": {"id":"user-2","name":"Борис","confident":true},
                    "recognized": true
                }),
            )
            .await
            .unwrap_err();
        assert!(denied_speaker.contains("недоступна"), "{denied_speaker}");

        let not_recognized = tv
            .execute_configured_command(
                json!({}),
                &json!({
                    "user_text": "громкость 10",
                    "speaker": {"id":"user-1","name":"Анна","confident":true},
                    "recognized": false
                }),
            )
            .await
            .unwrap_err();
        assert!(not_recognized.contains("недоступна"), "{not_recognized}");

        let listed = tv
            .execute_configured_command(json!({}), &json!({}))
            .await
            .unwrap();
        assert_eq!(listed["count"], 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn followup_is_opt_in_remembers_one_question_and_new_command_cancels_it() {
        let dir = test_dir();
        let tv = test_tv(
            &dir,
            json!({
                "tv_host": "192.168.100.5",
                "voice_followup": true,
                "voice_followup_question": "Не вышло: {error}. Что сделать?"
            }),
            json!({}),
        );
        tv.arm_followup("телевизор недоступен", "");
        assert!(tv.has_pending_followup());
        assert_eq!(
            tv.voice.lock().unwrap().pending_question(),
            Some("Не вышло: телевизор недоступен. Что сделать?")
        );
        // Второй вопрос заменяет первый, а не создаёт очередь.
        tv.arm_followup("вторая ошибка", "Не получилось");
        assert_eq!(
            tv.voice.lock().unwrap().pending_question(),
            Some("Не вышло: вторая ошибка. Что сделать?")
        );
        tv.on_new_command("тест");
        assert!(!tv.has_pending_followup());

        let default_tv = test_tv(&dir, json!({"tv_host": "192.168.100.5"}), json!({}));
        default_tv.arm_followup("ошибка", "");
        assert!(!default_tv.has_pending_followup(), "по умолчанию выключено");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn rephrase_falls_back_to_template_without_core_or_permission() {
        let dir = test_dir();
        let tv = test_tv(
            &dir,
            json!({"tv_host": "192.168.100.5", "voice_rephrase": true}),
            json!({"dialog_rephrase": false}),
        );
        assert_eq!(tv.rephrase_or_original("Готово").await, "Готово");
        let no_host = test_tv(
            &dir,
            json!({"tv_host": "192.168.100.5", "voice_rephrase": true}),
            json!({"dialog_rephrase": true}),
        );
        assert_eq!(no_host.rephrase_or_original("Готово").await, "Готово");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn panel_page_widget_and_card_state_follow_core_flags() {
        let dir = test_dir();
        let tv = test_tv(
            &dir,
            json!({
                "tv_host": "192.168.100.5",
                "voice_followup": true,
                "voice_rephrase": true
            }),
            json!({"dialog_prompt": true, "dialog_rephrase": false}),
        );
        let page = tv.page_render(&json!({"values": {"voice_followup": true}}));
        assert!(page["fields"].get("tv_host").is_some());
        assert!(page["fields"]["voice_prompt"].get("hidden").is_none());
        assert!(page["fields"]["voice_followup_question"]["hidden"] == false);
        assert!(
            page["fields"]["voice_rephrase"]["hint"]
                .as_str()
                .unwrap()
                .contains("не сообщило")
        );
        assert!(page["fields"].get("unknown").is_none());

        let tv_no_prompt = test_tv(
            &dir,
            json!({"tv_host": "192.168.100.5"}),
            json!({"dialog_prompt": false}),
        );
        let page = tv_no_prompt.page_render(&json!({"values": {}}));
        assert_eq!(page["fields"]["voice_prompt"]["hidden"], true);
        assert_eq!(page["fields"]["voice_followup_question"]["hidden"], true);

        let widget = tv.widget_render(&json!({"id": "tv-status"}));
        assert_eq!(widget["title"], "Android TV");
        assert!(widget["blocks"].is_array());
        let actions = widget["blocks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|block| block["type"] == "actions")
            .unwrap();
        for item in actions["items"].as_array().unwrap() {
            let action = item["action"].as_str().unwrap();
            assert!((2..=32).contains(&action.len()), "{action}");
            assert!(
                action
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            );
        }

        let state = tv.panel_state();
        assert!(state["message"].as_str().unwrap().contains("Android TV"));
        let manifest: Value = serde_json::from_str(include_str!("../plugin.json")).unwrap();
        let declared: Vec<&str> = manifest["actions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|action| action["id"].as_str().unwrap())
            .collect();
        for visible in state["visible"].as_array().unwrap() {
            assert!(declared.contains(&visible.as_str().unwrap()));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
