//! Text DSL parsers used by the standard `commands` table settings.
//!
//! Each command row has two text fields:
//! - `phrases`: recognition rules, replies and per-rule reply overrides;
//! - `action`: one or more TV actions (single line = single step).
//!
//! Both parsers validate strictly and report errors with a 1-based line number.

use serde_json::{Value, json};

pub const MAX_PHRASES_FIELD_BYTES: usize = 16 * 1024;
pub const MAX_ACTION_FIELD_BYTES: usize = 64 * 1024;
pub const MAX_PHRASE_RULES: usize = 50;
pub const MAX_PHRASE_LINE_CHARS: usize = 512;
pub const MAX_REPLY_CHARS: usize = 200;
pub const MAX_STEPS: usize = 50;
pub const MAX_SCRIPT_BYTES: usize = 32 * 1024;
pub const MAX_ARGS_BYTES: usize = 4096;
pub const MAX_ADB_BYTES: usize = 8192;
pub const MAX_TIMEOUT_SECS: u64 = 300;
pub const DEFAULT_ADB_TIMEOUT_SECS: u64 = 20;
pub const DEFAULT_SCRIPT_TIMEOUT_SECS: u64 = 60;
pub const MAX_PAUSE_MS: u64 = 60_000;
pub const MAX_SEQUENCE_MS: u64 = 3_600_000;
pub const MAX_SEQUENCE_SECS: u64 = 3600;
pub const MAX_SEARCH_APPS: usize = 8;
pub const MAX_SEARCH_URL_BYTES: usize = 2048;
pub const MAX_SEARCH_QUERY_CHARS: usize = 500;
pub const MAX_SEARCH_QUERY_TEMPLATE_BYTES: usize = 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhraseRule {
    pub mode: String,
    pub pattern: String,
    pub success: Option<String>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhrasesDsl {
    pub rules: Vec<PhraseRule>,
    pub default_success: String,
    pub default_error: String,
}

fn validate_reply(text: &str) -> Result<String, String> {
    let text = text.trim();
    if text.chars().count() > MAX_REPLY_CHARS {
        return Err(format!(
            "ответ длиннее {MAX_REPLY_CHARS} символов (сейчас {})",
            text.chars().count()
        ));
    }
    if text.chars().any(char::is_control) {
        return Err("ответ содержит управляющие символы".into());
    }
    Ok(text.to_owned())
}

fn split_rule_prefix<'a>(line: &'a str, default_mode: &'a str) -> (&'a str, &'a str) {
    for mode in ["exact", "contains", "words", "regex"] {
        if let Some(rest) = line
            .strip_prefix(mode)
            .and_then(|rest| rest.strip_prefix(':'))
        {
            return (mode, rest);
        }
    }
    (default_mode, line)
}

/// Parses the `phrases` DSL field into phrase rules plus command-wide replies.
pub fn parse_phrases(input: &str) -> Result<PhrasesDsl, String> {
    if input.len() > MAX_PHRASES_FIELD_BYTES {
        return Err(format!(
            "поле phrases превышает {} КБ",
            MAX_PHRASES_FIELD_BYTES / 1024
        ));
    }
    let mut default_mode = "exact".to_owned();
    let mut default_success = String::new();
    let mut default_error = String::new();
    let mut rules: Vec<PhraseRule> = Vec::new();

    for (index, raw) in input.lines().enumerate() {
        let number = index + 1;
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.chars().count() > MAX_PHRASE_LINE_CHARS {
            return Err(format!(
                "строка {number}: превышена длина строки (максимум {MAX_PHRASE_LINE_CHARS} символов)"
            ));
        }
        if let Some(rest) = line.strip_prefix('>') {
            let rest = rest.trim_start();
            let (target, value) = if let Some(value) = rest.strip_prefix("success:") {
                (true, value)
            } else if let Some(value) = rest.strip_prefix("error:") {
                (false, value)
            } else {
                return Err(format!(
                    "строка {number}: после > ожидается success: или error:"
                ));
            };
            let value =
                validate_reply(value).map_err(|error| format!("строка {number}: {error}"))?;
            let Some(rule) = rules.last_mut() else {
                return Err(format!(
                    "строка {number}: переопределение > без предшествующего правила"
                ));
            };
            if target {
                rule.success = Some(value);
            } else {
                rule.error = Some(value);
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("mode:") {
            let mode = rest.trim();
            if !matches!(mode, "exact" | "contains" | "words" | "regex") {
                return Err(format!(
                    "строка {number}: неизвестный режим mode: «{mode}» (допустимы exact, contains, words, regex)"
                ));
            }
            default_mode = mode.to_owned();
            continue;
        }
        if let Some(rest) = line.strip_prefix("success:") {
            default_success =
                validate_reply(rest).map_err(|error| format!("строка {number}: {error}"))?;
            continue;
        }
        if let Some(rest) = line.strip_prefix("error:") {
            default_error =
                validate_reply(rest).map_err(|error| format!("строка {number}: {error}"))?;
            continue;
        }

        let (mode, pattern) = split_rule_prefix(line, &default_mode);
        let pattern = pattern.trim();
        if pattern.is_empty() {
            return Err(format!("строка {number}: пустая фраза"));
        }
        match mode {
            "regex" => {
                if !crate::commands::regex_is_valid(pattern) {
                    return Err(format!(
                        "строка {number}: некорректное регулярное выражение (до 512 байт и не более 10 групп захвата)"
                    ));
                }
            }
            "exact" | "contains" => {
                if crate::commands::normalize(pattern).is_empty() {
                    return Err(format!("строка {number}: фраза пуста после нормализации"));
                }
            }
            "words" => {
                if crate::commands::normalize(pattern)
                    .split_whitespace()
                    .next()
                    .is_none()
                {
                    return Err(format!("строка {number}: фраза пуста после нормализации"));
                }
            }
            _ => unreachable!("режим проверен выше"),
        }
        if rules.len() >= MAX_PHRASE_RULES {
            return Err(format!(
                "строка {number}: не более {MAX_PHRASE_RULES} правил в одной команде"
            ));
        }
        rules.push(PhraseRule {
            mode: mode.to_owned(),
            pattern: pattern.to_owned(),
            success: None,
            error: None,
        });
    }

    if rules.is_empty() {
        return Err("нет ни одного правила распознавания".into());
    }
    Ok(PhrasesDsl {
        rules,
        default_success,
        default_error,
    })
}

/// Parses a single action DSL field (one step per line, or a whole-field script
/// when the field starts with `#!`).
pub fn parse_action(input: &str) -> Result<Value, String> {
    if input.len() > MAX_ACTION_FIELD_BYTES {
        return Err(format!(
            "поле action превышает {} КБ",
            MAX_ACTION_FIELD_BYTES / 1024
        ));
    }
    if input.trim_start().starts_with("#!") {
        if input.len() > MAX_SCRIPT_BYTES {
            return Err(format!("скрипт превышает {} КБ", MAX_SCRIPT_BYTES / 1024));
        }
        if input.contains('\0') {
            return Err("скрипт содержит NUL-символ".into());
        }
        return Ok(json!({
            "type": "shell_script",
            "script": input,
            "args": "",
            "timeout_secs": DEFAULT_SCRIPT_TIMEOUT_SECS,
            "delay_ms": 0
        }));
    }

    let lines: Vec<&str> = input.lines().collect();
    let mut steps: Vec<Value> = Vec::new();
    let mut on_error = "stop".to_owned();
    let mut default_timeout: Option<u64> = None;
    let mut index = 0usize;

    while index < lines.len() {
        let number = index + 1;
        let raw = lines[index];
        index += 1;
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.len() > MAX_ADB_BYTES {
            return Err(format!(
                "строка {number}: слишком длинная строка (максимум {MAX_ADB_BYTES} байт)"
            ));
        }
        if let Some(rest) = line.strip_prefix("on_error:") {
            let value = rest.trim();
            if !matches!(value, "stop" | "continue") {
                return Err(format!(
                    "строка {number}: on_error должен быть stop или continue"
                ));
            }
            on_error = value.to_owned();
            continue;
        }
        if let Some(rest) = line.strip_prefix("timeout:") {
            let secs = parse_u64_range(rest.trim(), 1, MAX_TIMEOUT_SECS).ok_or_else(|| {
                format!(
                    "строка {number}: timeout должен быть целым числом от 1 до {MAX_TIMEOUT_SECS} секунд"
                )
            })?;
            default_timeout = Some(secs);
            continue;
        }

        let step = if let Some(rest) = line.strip_prefix("adb:") {
            parse_adb(rest, default_timeout, number)?
        } else if let Some(rest) = line.strip_prefix("launch:") {
            parse_launch_or_stop(rest, true, number)?
        } else if let Some(rest) = line.strip_prefix("stop:") {
            parse_launch_or_stop(rest, false, number)?
        } else if let Some(rest) = line.strip_prefix("volume:") {
            parse_volume_line(rest, number)?
        } else if let Some(rest) = line.strip_prefix("search:") {
            parse_search(rest, default_timeout, number)?
        } else if line == "script" || line.starts_with("script ") || line.starts_with("script\t") {
            let rest = line["script".len()..].trim_start();
            let (step, next_index) =
                parse_script_step(rest, &lines, index, default_timeout, number)?;
            index = next_index;
            step
        } else {
            return Err(format!(
                "строка {number}: неизвестное действие (доступны adb, script, launch, stop, volume, search; директивы on_error и timeout)"
            ));
        };
        steps.push(step);
        if steps.len() > MAX_STEPS {
            return Err(format!(
                "строка {number}: не более {MAX_STEPS} действий в одной команде"
            ));
        }
    }

    if steps.is_empty() {
        return Err("нет ни одного действия".into());
    }
    let mut budget_ms: u64 = 0;
    for step in &steps {
        budget_ms = budget_ms
            .checked_add(step_budget_ms(step))
            .ok_or_else(|| "суммарное время действий слишком велико".to_string())?;
    }
    if budget_ms > MAX_SEQUENCE_MS {
        return Err(format!(
            "суммарное время выполнения действий превышает {MAX_SEQUENCE_SECS} секунд"
        ));
    }
    let timeout_secs = budget_ms.div_ceil(1000).max(1);
    Ok(json!({
        "type": "sequence",
        "on_error": on_error,
        "timeout_secs": timeout_secs,
        "steps": steps
    }))
}

pub fn step_budget_ms(step: &Value) -> u64 {
    let pause = step.get("delay_ms").and_then(Value::as_u64).unwrap_or(0);
    let timeout_ms = match step.get("type").and_then(Value::as_str) {
        Some("adb_shell") => step
            .get("timeout_secs")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_ADB_TIMEOUT_SECS)
            .saturating_mul(1000),
        Some("shell_script") => step
            .get("timeout_secs")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_SCRIPT_TIMEOUT_SECS)
            .saturating_mul(1000),
        Some("search") => step
            .get("timeout_secs")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_ADB_TIMEOUT_SECS)
            .saturating_add(8)
            .saturating_mul(1000),
        Some("launch_app") => 20_000,
        Some("stop_app") => 10_000,
        _ => 20_000,
    };
    timeout_ms.saturating_add(pause)
}

fn parse_u64_range(value: &str, min: u64, max: u64) -> Option<u64> {
    if value.starts_with('+') {
        return None;
    }
    value
        .parse::<u64>()
        .ok()
        .filter(|value| (min..=max).contains(value))
}

fn parse_adb(rest: &str, default_timeout: Option<u64>, line: usize) -> Result<Value, String> {
    let mut command = rest.trim().to_owned();
    let mut timeout: Option<u64> = None;
    let mut pause: Option<u64> = None;
    let mut check: Option<String> = None;

    loop {
        let trimmed_end = command.trim_end();
        let Some((head, tail)) = trimmed_end.rsplit_once(',') else {
            break;
        };
        let Some((key, value)) = tail.split_once(':') else {
            break;
        };
        let key = key.trim();
        let value = value.trim();
        match key {
            "timeout" => {
                if timeout.is_some() {
                    return Err(format!("строка {line}: параметр timeout указан дважды"));
                }
                timeout = Some(parse_u64_range(value, 1, MAX_TIMEOUT_SECS).ok_or_else(|| {
                    format!(
                        "строка {line}: timeout должен быть целым числом от 1 до {MAX_TIMEOUT_SECS} секунд"
                    )
                })?);
            }
            "pause" => {
                if pause.is_some() {
                    return Err(format!("строка {line}: параметр pause указан дважды"));
                }
                pause = Some(parse_u64_range(value, 0, MAX_PAUSE_MS).ok_or_else(|| {
                    format!(
                        "строка {line}: pause должен быть целым числом от 0 до {MAX_PAUSE_MS} мс"
                    )
                })?);
            }
            "check" => {
                if check.is_some() {
                    return Err(format!("строка {line}: параметр check указан дважды"));
                }
                if !matches!(value, "output" | "exit") {
                    return Err(format!("строка {line}: check должен быть output или exit"));
                }
                check = Some(value.to_owned());
            }
            _ => break,
        }
        command = head.trim_end().to_owned();
    }

    let command = command.trim();
    if command.is_empty() {
        return Err(format!("строка {line}: пустая ADB-команда"));
    }
    if command.len() > MAX_ADB_BYTES || command.contains('\0') {
        return Err(format!(
            "строка {line}: ADB-команда слишком длинная или содержит NUL-символ"
        ));
    }
    Ok(json!({
        "type": "adb_shell",
        "command": command,
        "timeout_secs": timeout.unwrap_or(default_timeout.unwrap_or(DEFAULT_ADB_TIMEOUT_SECS)),
        "delay_ms": pause.unwrap_or(0),
        "check": check.unwrap_or_else(|| "output".to_owned())
    }))
}

pub fn validate_package(package: &str) -> Result<(), String> {
    if package.is_empty()
        || package.len() > 160
        || !package.split('.').all(|part| {
            !part.is_empty() && part.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
    {
        return Err("некорректный package ID".into());
    }
    Ok(())
}

fn parse_launch_or_stop(rest: &str, launch: bool, line: usize) -> Result<Value, String> {
    let mut package = rest.trim().to_owned();
    let mut verify = true;
    let mut verify_seen = false;
    loop {
        let trimmed_end = package.trim_end();
        let Some((head, tail)) = trimmed_end.rsplit_once(',') else {
            break;
        };
        let option = tail.trim();
        let Some(value) = option
            .strip_prefix("verify")
            .and_then(|v| v.trim_start().strip_prefix(':'))
        else {
            break;
        };
        if verify_seen {
            return Err(format!("строка {line}: параметр verify указан дважды"));
        }
        verify = match value.trim() {
            "false" => false,
            "true" => true,
            _ => {
                return Err(format!("строка {line}: verify должен быть true или false"));
            }
        };
        verify_seen = true;
        package = head.trim_end().to_owned();
    }
    let package = package.trim();
    validate_package(package).map_err(|error| format!("строка {line}: {error}"))?;
    if launch {
        Ok(json!({
            "type": "launch_app",
            "package": package,
            "verify_app_launch": verify
        }))
    } else {
        Ok(json!({
            "type": "stop_app",
            "package": package,
            "verify_app_stop": verify
        }))
    }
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

fn parse_volume_line(rest: &str, line: usize) -> Result<Value, String> {
    let value = rest.trim();
    if !is_placeholder(value) {
        let valid =
            !value.starts_with('+') && value.parse::<u8>().ok().is_some_and(|volume| volume <= 100);
        if !valid {
            return Err(format!(
                "строка {line}: громкость должна быть числом 0–100 или $1 (относительные + и - не поддерживаются)"
            ));
        }
    }
    Ok(json!({"type": "set_volume", "volume": value}))
}

fn parse_option_token(input: &str) -> Result<(String, String, &str), String> {
    let input = input.trim_start();
    let eq = input
        .find('=')
        .ok_or_else(|| "ожидается параметр вида key=value".to_string())?;
    let key = &input[..eq];
    if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphabetic() || c == '_') {
        return Err(format!("некорректное имя параметра «{key}»"));
    }
    let after = &input[eq + 1..];
    if let Some(quoted) = after.strip_prefix('"') {
        let mut value = String::new();
        let mut chars = quoted.char_indices();
        let mut closed_at = None;
        while let Some((index, ch)) = chars.next() {
            if ch == '\\' {
                let Some((_, next)) = chars.next() else {
                    return Err("незавершённая escape-последовательность".into());
                };
                value.push(next);
            } else if ch == '"' {
                closed_at = Some(index + ch.len_utf8());
                break;
            } else {
                value.push(ch);
            }
        }
        let end = closed_at.ok_or_else(|| "не закрыта кавычка".to_string())?;
        let remaining = &quoted[end..];
        if remaining.chars().next().is_some_and(|c| !c.is_whitespace()) {
            return Err("после закрывающей кавычки ожидается пробел".into());
        }
        Ok((key.to_owned(), value, remaining.trim_start()))
    } else {
        let end = after.find(char::is_whitespace).unwrap_or(after.len());
        let value = &after[..end];
        if value.is_empty() {
            return Err(format!("пустое значение параметра {key}"));
        }
        Ok((key.to_owned(), value.to_owned(), after[end..].trim_start()))
    }
}

fn set_once(
    slot: &mut Option<String>,
    key: &str,
    value: String,
    line: usize,
) -> Result<(), String> {
    if slot.is_some() {
        return Err(format!("строка {line}: параметр {key} указан дважды"));
    }
    *slot = Some(value);
    Ok(())
}

fn parse_script_step(
    header: &str,
    lines: &[&str],
    body_start: usize,
    default_timeout: Option<u64>,
    header_line: usize,
) -> Result<(Value, usize), String> {
    let header = header.trim_end();
    let before = header
        .strip_suffix("<<EOF")
        .ok_or_else(|| format!("строка {header_line}: после script ожидаются параметры и <<EOF"))?;
    if !before.is_empty() && !before.chars().next_back().is_some_and(char::is_whitespace) {
        return Err(format!(
            "строка {header_line}: перед <<EOF требуется пробел"
        ));
    }
    let mut rest = before.trim_start();
    let mut timeout: Option<u64> = None;
    let mut pause: Option<u64> = None;
    let mut args: Option<String> = None;
    while !rest.is_empty() {
        let (key, value, remaining) =
            parse_option_token(rest).map_err(|error| format!("строка {header_line}: {error}"))?;
        rest = remaining;
        match key.as_str() {
            "timeout" => {
                if timeout.is_some() {
                    return Err(format!(
                        "строка {header_line}: параметр timeout указан дважды"
                    ));
                }
                timeout = Some(parse_u64_range(&value, 1, MAX_TIMEOUT_SECS).ok_or_else(|| {
                    format!(
                        "строка {header_line}: timeout должен быть целым числом от 1 до {MAX_TIMEOUT_SECS} секунд"
                    )
                })?);
            }
            "pause" => {
                if pause.is_some() {
                    return Err(format!(
                        "строка {header_line}: параметр pause указан дважды"
                    ));
                }
                pause = Some(parse_u64_range(&value, 0, MAX_PAUSE_MS).ok_or_else(|| {
                    format!(
                        "строка {header_line}: pause должен быть целым числом от 0 до {MAX_PAUSE_MS} мс"
                    )
                })?);
            }
            "args" => {
                if args.is_some() {
                    return Err(format!("строка {header_line}: параметр args указан дважды"));
                }
                if value.len() > MAX_ARGS_BYTES || value.chars().any(char::is_control) {
                    return Err(format!(
                        "строка {header_line}: args слишком длинные или содержат управляющие символы"
                    ));
                }
                args = Some(value);
            }
            other => {
                return Err(format!(
                    "строка {header_line}: неизвестный параметр script «{other}»"
                ));
            }
        }
    }

    let mut body: Vec<&str> = Vec::new();
    let mut cursor = body_start;
    let mut found = false;
    while cursor < lines.len() {
        let line = lines[cursor];
        cursor += 1;
        if line.trim() == "EOF" {
            found = true;
            break;
        }
        body.push(line);
    }
    if !found {
        return Err(format!(
            "строка {header_line}: не найден завершающий EOF для script"
        ));
    }
    let script = body.join("\n");
    if script.trim().is_empty() {
        return Err(format!("строка {header_line}: пустой текст скрипта"));
    }
    if script.len() > MAX_SCRIPT_BYTES {
        return Err(format!(
            "строка {header_line}: скрипт превышает {} КБ",
            MAX_SCRIPT_BYTES / 1024
        ));
    }
    if script.contains('\0') {
        return Err(format!("строка {header_line}: скрипт содержит NUL-символ"));
    }
    Ok((
        json!({
            "type": "shell_script",
            "script": script,
            "args": args.unwrap_or_default(),
            "timeout_secs": timeout.unwrap_or(default_timeout.unwrap_or(DEFAULT_SCRIPT_TIMEOUT_SECS)),
            "delay_ms": pause.unwrap_or(0)
        }),
        cursor,
    ))
}

fn validate_url_scheme(scheme: &str) -> Result<(), String> {
    if scheme.is_empty() || matches!(scheme, "file" | "javascript" | "data") {
        return Err(format!("схема URL «{scheme}» запрещена"));
    }
    Ok(())
}

/// Validates a search URI template that must contain `{q}` after the authority.
pub fn validate_search_template(template: &str) -> Result<(), String> {
    if template.is_empty() || template.len() > MAX_SEARCH_URL_BYTES {
        return Err(format!(
            "URL-шаблон должен занимать от 1 до {MAX_SEARCH_URL_BYTES} байт"
        ));
    }
    if template
        .chars()
        .any(|c| c.is_control() || c.is_whitespace())
    {
        return Err("URL-шаблон не должен содержать пробелы и управляющие символы".into());
    }
    let Some((scheme_part, after_scheme)) = template.split_once("://") else {
        return Err("URL-шаблон должен содержать схему вида scheme://".into());
    };
    if !after_scheme.contains("{q}") {
        return Err("URL-шаблон должен содержать {q}".into());
    }
    if scheme_part.contains('{') || scheme_part.contains('}') {
        return Err("{q} нельзя использовать в схеме URL".into());
    }
    let authority_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    if after_scheme[..authority_end].contains("{q}") {
        return Err("{q} нельзя использовать в адресе хоста URL".into());
    }
    let sample = template.replace("{q}", "x");
    let parsed = url::Url::parse(&sample).map_err(|_| "некорректный URL-шаблон".to_string())?;
    validate_url_scheme(parsed.scheme())?;
    if matches!(parsed.scheme(), "http" | "https") && parsed.host_str().is_none() {
        return Err("в URL-шаблоне отсутствует хост".into());
    }
    Ok(())
}

/// Substitutes `{q}` with the percent-encoded UTF-8 query and validates the result.
pub fn render_search_url(template: &str, query: &str) -> Result<String, String> {
    let query = query.trim();
    if query.is_empty() {
        return Err("поисковый запрос пуст".into());
    }
    if query.chars().count() > MAX_SEARCH_QUERY_CHARS {
        return Err(format!(
            "поисковый запрос длиннее {MAX_SEARCH_QUERY_CHARS} символов"
        ));
    }
    validate_search_template(template)?;
    let encoded = urlencoding::encode(query);
    let url = template.replace("{q}", &encoded);
    if url.len() > 4096 {
        return Err("слишком длинный URL поиска".into());
    }
    if url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("URL поиска содержит недопустимые символы".into());
    }
    let parsed = url::Url::parse(&url).map_err(|_| "некорректный URL поиска".to_string())?;
    validate_url_scheme(parsed.scheme())?;
    if matches!(parsed.scheme(), "http" | "https") && parsed.host_str().is_none() {
        return Err("в URL поиска отсутствует хост".into());
    }
    Ok(url)
}

fn parse_search(rest: &str, default_timeout: Option<u64>, line: usize) -> Result<Value, String> {
    let mut rest = rest.trim();
    if rest.is_empty() {
        return Err(format!("строка {line}: search требует app=, url= и query="));
    }
    let mut app: Option<String> = None;
    let mut url: Option<String> = None;
    let mut query: Option<String> = None;
    let mut pause: Option<String> = None;
    let mut timeout: Option<String> = None;
    while !rest.is_empty() {
        let (key, value, remaining) =
            parse_option_token(rest).map_err(|error| format!("строка {line}: {error}"))?;
        rest = remaining;
        match key.as_str() {
            "app" => set_once(&mut app, "app", value, line)?,
            "url" => set_once(&mut url, "url", value, line)?,
            "query" => set_once(&mut query, "query", value, line)?,
            "pause" => set_once(&mut pause, "pause", value, line)?,
            "timeout" => set_once(&mut timeout, "timeout", value, line)?,
            other => {
                return Err(format!(
                    "строка {line}: неизвестный параметр search «{other}» (доступны app, url, query, pause, timeout)"
                ));
            }
        }
    }

    let app = app.ok_or_else(|| format!("строка {line}: в search не задан app="))?;
    let url = url.ok_or_else(|| format!("строка {line}: в search не задан url="))?;
    let query = query.ok_or_else(|| format!("строка {line}: в search не задан query="))?;
    if app.is_empty() {
        return Err(format!("строка {line}: app= не должен быть пустым"));
    }
    let apps: Vec<&str> = app.split('|').collect();
    if apps.len() > MAX_SEARCH_APPS {
        return Err(format!(
            "строка {line}: в app= допускается не более {MAX_SEARCH_APPS} пакетов"
        ));
    }
    for package in &apps {
        validate_package(package).map_err(|error| format!("строка {line}: app=: {error}"))?;
    }
    validate_search_template(&url).map_err(|error| format!("строка {line}: url=: {error}"))?;
    if query.trim().is_empty() {
        return Err(format!("строка {line}: query= не должен быть пустым"));
    }
    if query.len() > MAX_SEARCH_QUERY_TEMPLATE_BYTES || query.chars().any(char::is_control) {
        return Err(format!(
            "строка {line}: query= слишком длинный или содержит управляющие символы"
        ));
    }
    let pause_ms = match pause {
        Some(value) => parse_u64_range(&value, 0, MAX_PAUSE_MS).ok_or_else(|| {
            format!("строка {line}: pause должен быть целым числом от 0 до {MAX_PAUSE_MS} мс")
        })?,
        None => 0,
    };
    let timeout_secs = match timeout {
        Some(value) => parse_u64_range(&value, 1, MAX_TIMEOUT_SECS).ok_or_else(|| {
            format!(
                "строка {line}: timeout должен быть целым числом от 1 до {MAX_TIMEOUT_SECS} секунд"
            )
        })?,
        None => default_timeout.unwrap_or(DEFAULT_ADB_TIMEOUT_SECS),
    };
    Ok(json!({
        "type": "search",
        "apps": apps,
        "url": url,
        "query": query,
        "timeout_secs": timeout_secs,
        "delay_ms": pause_ms
    }))
}

/// Converts rows of the standard `commands` table into runtime commands.
fn parse_access(object: &serde_json::Map<String, Value>, prefix: &str) -> Result<Value, String> {
    let mut speakers: Vec<String> = Vec::new();
    match object.get("speakers") {
        None | Some(Value::Null) => {}
        Some(Value::String(text)) => {
            for item in text.split([',', ';']) {
                let item = item.trim();
                if item.is_empty() {
                    continue;
                }
                if item.chars().count() > 64 || item.chars().any(char::is_control) {
                    return Err(format!(
                        "{prefix}, поле speakers: имя говорящего должно быть до 64 символов без управляющих символов"
                    ));
                }
                if !speakers
                    .iter()
                    .any(|existing| existing.to_lowercase() == item.to_lowercase())
                {
                    speakers.push(item.to_owned());
                }
            }
        }
        Some(Value::Array(items)) => {
            for item in items {
                let Some(item) = item.as_str() else {
                    return Err(format!(
                        "{prefix}, поле speakers: ожидается список имён или строка через запятую"
                    ));
                };
                let item = item.trim();
                if item.is_empty() {
                    continue;
                }
                if item.chars().count() > 64 || item.chars().any(char::is_control) {
                    return Err(format!(
                        "{prefix}, поле speakers: имя говорящего должно быть до 64 символов без управляющих символов"
                    ));
                }
                if !speakers
                    .iter()
                    .any(|existing| existing.to_lowercase() == item.to_lowercase())
                {
                    speakers.push(item.to_owned());
                }
            }
        }
        Some(_) => {
            return Err(format!(
                "{prefix}, поле speakers: ожидается строка через запятую"
            ));
        }
    }
    if speakers.len() > 16 {
        return Err(format!(
            "{prefix}, поле speakers: не более 16 говорящих на команду"
        ));
    }
    let require_recognized = match object.get("require_recognized") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(_) => {
            return Err(format!(
                "{prefix}, поле require_recognized: ожидается true или false"
            ));
        }
    };
    Ok(json!({
        "speakers": speakers,
        "require_recognized": require_recognized,
    }))
}

pub fn rows_to_runtime_commands(rows: &[Value]) -> Result<Vec<Value>, String> {
    if rows.len() > crate::rules::MAX_COMMANDS {
        return Err(format!(
            "в таблице команд слишком много записей (максимум {})",
            crate::rules::MAX_COMMANDS
        ));
    }
    let mut runtime = Vec::with_capacity(rows.len());
    for (index, row) in rows.iter().enumerate() {
        let number = index + 1;
        let Some(object) = row.as_object() else {
            return Err(format!("Команда {number}: ожидается объект"));
        };
        let name = object
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if name.is_empty() {
            return Err(format!("Команда {number}: не заполнено название"));
        }
        if name.chars().count() > 120 {
            return Err(format!(
                "Команда {number} («{name}»): название длиннее 120 символов"
            ));
        }
        let prefix = format!("Команда {number} («{name}»)");
        let enabled = match object.get("enabled") {
            None | Some(Value::Null) => true,
            Some(Value::Bool(value)) => *value,
            Some(_) => {
                return Err(format!("{prefix}: поле enabled должно быть true или false"));
            }
        };
        let priority = match object.get("priority") {
            None | Some(Value::Null) => 0,
            Some(value) => value.as_i64().ok_or_else(|| {
                format!("{prefix}: приоритет должен быть целым числом от -1000 до 1000")
            })?,
        };
        if !(-1000..=1000).contains(&priority) {
            return Err(format!("{prefix}: приоритет должен быть от -1000 до 1000"));
        }
        let phrases_text = match object.get("phrases") {
            Some(Value::String(text)) => text.as_str(),
            _ => {
                return Err(format!(
                    "{prefix}: не заполнено поле phrases (старый формат команд не поддерживается — создайте команду заново)"
                ));
            }
        };
        let action_text = match object.get("action") {
            Some(Value::String(text)) => text.as_str(),
            _ => {
                return Err(format!(
                    "{prefix}: не заполнено поле action (старый формат команд не поддерживается — создайте команду заново)"
                ));
            }
        };
        let phrases = parse_phrases(phrases_text)
            .map_err(|error| format!("{prefix}, поле phrases: {error}"))?;
        let action =
            parse_action(action_text).map_err(|error| format!("{prefix}, поле action: {error}"))?;
        let access = parse_access(object, &prefix)?;
        let rules: Vec<Value> = phrases
            .rules
            .iter()
            .map(|rule| {
                json!({
                    "mode": &rule.mode,
                    "pattern": &rule.pattern,
                    "success": &rule.success,
                    "error": &rule.error,
                })
            })
            .collect();
        runtime.push(json!({
            "id": format!("cmd-{:04}", number),
            "name": name,
            "enabled": enabled,
            "priority": priority,
            "recognition": {"type": "dsl", "rules": rules},
            "action": action,
            "replies": {"success": phrases.default_success, "error": phrases.default_error},
            "access": access,
        }));
    }
    Ok(runtime)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::match_command;
    use std::collections::BTreeMap;

    fn action_step(action: &Value) -> &Value {
        if action["type"] == "sequence" {
            &action["steps"][0]
        } else {
            action
        }
    }

    #[test]
    fn phrases_dsl_parses_modes_replies_and_comments() {
        let parsed = parse_phrases(
            "# комментарий\n\
             mode: contains\n\
             success: Готово\n\
             error: Не вышло\n\
             открой ютуб\n\
             exact: стоп телевизор\n\
             > success: Остановила\n\
             > error: Не смогла остановить\n\
             words: включи свет\n\
             regex: громкость\\s+(?P<level>\\d{1,3})\n\
             > success: Уровень $level\n",
        )
        .unwrap();
        assert_eq!(parsed.default_success, "Готово");
        assert_eq!(parsed.default_error, "Не вышло");
        assert_eq!(parsed.rules.len(), 4);
        assert_eq!(parsed.rules[0].mode, "contains");
        assert_eq!(parsed.rules[0].pattern, "открой ютуб");
        assert!(parsed.rules[0].success.is_none());
        assert_eq!(parsed.rules[1].mode, "exact");
        assert_eq!(parsed.rules[1].pattern, "стоп телевизор");
        assert_eq!(parsed.rules[1].success.as_deref(), Some("Остановила"));
        assert_eq!(
            parsed.rules[1].error.as_deref(),
            Some("Не смогла остановить")
        );
        assert_eq!(parsed.rules[2].mode, "words");
        assert_eq!(parsed.rules[3].mode, "regex");
        assert_eq!(parsed.rules[3].success.as_deref(), Some("Уровень $level"));
        assert!(parsed.rules[3].error.is_none());
    }

    #[test]
    fn phrases_dsl_empty_override_silences_default_reply() {
        let parsed = parse_phrases("success: Готово\nтихо\n> success:\n").unwrap();
        assert_eq!(parsed.rules[0].success.as_deref(), Some(""));
        assert_eq!(parsed.default_success, "Готово");
    }

    #[test]
    fn phrases_dsl_reports_line_numbers() {
        assert!(
            parse_phrases("")
                .unwrap_err()
                .contains("нет ни одного правила")
        );
        assert!(parse_phrases("# только комментарий").is_err());
        assert!(parse_phrases("exact:").unwrap_err().contains("строка 1"));
        let error = parse_phrases("ok\nmode: fuzzy\n").unwrap_err();
        assert!(error.contains("строка 2"), "{error}");
        let error = parse_phrases("> success: рано\n").unwrap_err();
        assert!(error.contains("строка 1"), "{error}");
        let error = parse_phrases("ok\n> warning: нет\n").unwrap_err();
        assert!(error.contains("строка 2"), "{error}");
        let error = parse_phrases("regex: (\n").unwrap_err();
        assert!(error.contains("строка 1"), "{error}");
        let long_reply = format!("success: {}\nok\n", "а".repeat(201));
        let error = parse_phrases(&long_reply).unwrap_err();
        assert!(error.contains("строка 1"), "{error}");
        let too_long_reply = format!("success: {}\nреплика\n", "а".repeat(201));
        assert!(parse_phrases(&too_long_reply).is_err());
        assert!(
            parse_phrases(&"a\n".repeat(51))
                .unwrap_err()
                .contains("строка 51")
        );
        let big = format!("#\n{}", "a".repeat(MAX_PHRASES_FIELD_BYTES));
        assert!(parse_phrases(&big).is_err());
    }

    #[test]
    fn action_dsl_parses_adb_options_and_keeps_commas_in_command() {
        let action = parse_action(
            "on_error: continue\n\
             timeout: 45\n\
             adb: input text hello, world, pause: 250, timeout: 12, check: exit\n\
             adb: input keyevent HOME, check: output\n",
        )
        .unwrap();
        assert_eq!(action["type"], "sequence");
        assert_eq!(action["on_error"], "continue");
        let steps = action["steps"].as_array().unwrap();
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0]["command"], "input text hello, world");
        assert_eq!(steps[0]["timeout_secs"], 12);
        assert_eq!(steps[0]["delay_ms"], 250);
        assert_eq!(steps[0]["check"], "exit");
        assert_eq!(steps[1]["command"], "input keyevent HOME");
        assert_eq!(steps[1]["check"], "output");
        assert!(action["timeout_secs"].as_u64().unwrap() >= 57);

        let defaulted =
            parse_action("timeout: 33\nadb: input keyevent 3\nadb: input keyevent 4, timeout: 7\n")
                .unwrap();
        let steps = defaulted["steps"].as_array().unwrap();
        assert_eq!(steps[0]["timeout_secs"], 33);
        assert_eq!(steps[1]["timeout_secs"], 7);
    }

    #[test]
    fn action_dsl_rejects_invalid_adb_options() {
        for bad in [
            "adb:",
            "adb: input keyevent 3, timeout: 0",
            "adb: input keyevent 3, timeout: 301",
            "adb: input keyevent 3, timeout: +5",
            "adb: input keyevent 3, pause: 60001",
            "adb: input keyevent 3, check: maybe",
            "adb: input keyevent 3, timeout: 5, timeout: 6",
            "adb: input keyevent 3, pause: -1",
        ] {
            let error = parse_action(bad).unwrap_err();
            assert!(error.contains("строка 1"), "{bad}: {error}");
        }
        assert!(parse_action("timeout: 0\nadb: input keyevent 3").is_err());
        assert!(parse_action("on_error: maybe\nadb: input keyevent 3").is_err());
        assert!(parse_action("# только комментарий\n").is_err());
        assert!(parse_action("key: HOME\n").is_err());
    }

    #[test]
    fn action_dsl_parses_heredoc_script_with_options_and_args() {
        let action = parse_action(
            "script timeout=25 pause=100 args=\"--title \\\"Мой клип\\\" $1\" <<EOF\n#!/system/bin/sh\necho \"Error: not a failure\"\nexit 3\nEOF\nadb: input keyevent HOME\n",
        )
        .unwrap();
        let steps = action["steps"].as_array().unwrap();
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0]["type"], "shell_script");
        assert_eq!(
            steps[0]["script"],
            "#!/system/bin/sh\necho \"Error: not a failure\"\nexit 3"
        );
        assert_eq!(steps[0]["args"], "--title \"Мой клип\" $1");
        assert_eq!(steps[0]["timeout_secs"], 25);
        assert_eq!(steps[0]["delay_ms"], 100);
        assert_eq!(steps[1]["command"], "input keyevent HOME");

        for bad in [
            "script <<EOF\necho hi\n",
            "script <<EOF\n\nEOF\n",
            "script timeout=0 <<EOF\necho hi\nEOF\n",
            "script pause=60001 <<EOF\necho hi\nEOF\n",
            "script args=\"x\" args=\"y\" <<EOF\necho hi\nEOF\n",
            "script unknown=1 <<EOF\necho hi\nEOF\n",
            "script timeout=10<<EOF\necho hi\nEOF\n",
        ] {
            assert!(parse_action(bad).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn action_dsl_supports_whole_field_shebang_script() {
        let script = "#!/system/bin/sh\necho TV\n# comment\n";
        let action = parse_action(script).unwrap();
        assert_eq!(action["type"], "shell_script");
        assert_eq!(action["script"], script);
        assert_eq!(action["timeout_secs"], 60);
        assert_eq!(action["args"], "");
        assert_eq!(action["delay_ms"], 0);
    }

    #[test]
    fn action_dsl_parses_launch_stop_and_volume() {
        let action = parse_action(
            "launch: com.example.tv\n\
             launch: com.example.tv, verify: false\n\
             stop: com.example.tv, verify: false\n\
             volume: 0\n\
             volume: 100\n\
             volume: $1\n",
        )
        .unwrap();
        let steps = action["steps"].as_array().unwrap();
        assert_eq!(steps[0]["type"], "launch_app");
        assert_eq!(steps[0]["verify_app_launch"], true);
        assert_eq!(steps[1]["verify_app_launch"], false);
        assert_eq!(steps[2]["type"], "stop_app");
        assert_eq!(steps[2]["verify_app_stop"], false);
        assert_eq!(steps[3]["volume"], "0");
        assert_eq!(steps[4]["volume"], "100");
        assert_eq!(steps[5]["volume"], "$1");

        for bad in [
            "launch:",
            "launch: not a package",
            "launch: com.example.tv, verify: maybe",
            "launch: com.example.tv, verify: false, verify: true",
            "stop: com.example.tv, timeout: 5",
            "volume: 101",
            "volume: -1",
            "volume: +5",
            "volume: громко",
        ] {
            assert!(parse_action(bad).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn action_dsl_parses_search_and_validates_template() {
        let action = parse_action(
            "search: app=com.google.android.youtube.tv|com.google.android.youtube url=\"https://www.youtube.com/results?search_query={q}\" query=\"$1\" pause=200 timeout=15\n\
             search: app=com.example.tv url=\"example://search?q={q}\" query=\"новости $1\"\n",
        )
        .unwrap();
        let steps = action["steps"].as_array().unwrap();
        assert_eq!(steps[0]["type"], "search");
        assert_eq!(
            steps[0]["apps"],
            json!([
                "com.google.android.youtube.tv",
                "com.google.android.youtube"
            ])
        );
        assert_eq!(
            steps[0]["url"],
            "https://www.youtube.com/results?search_query={q}"
        );
        assert_eq!(steps[0]["query"], "$1");
        assert_eq!(steps[0]["delay_ms"], 200);
        assert_eq!(steps[0]["timeout_secs"], 15);
        assert_eq!(steps[1]["timeout_secs"], 20);
        assert_eq!(steps[1]["query"], "новости $1");

        for bad in [
            "search: app=com.example.tv url=\"https://example.com/?q={q}\"",
            "search: app= url=\"https://example.com/?q={q}\" query=\"x\"",
            "search: app=com.a||com.b url=\"https://example.com/?q={q}\" query=\"x\"",
            "search: app=com..tv url=\"https://example.com/?q={q}\" query=\"x\"",
            "search: app=com.example.tv url=\"https://example.com/?q=x\" query=\"x\"",
            "search: app=com.example.tv url=\"file:///tmp/{q}\" query=\"x\"",
            "search: app=com.example.tv url=\"https://{q}.example.com/\" query=\"x\"",
            "search: app=com.example.tv url=\"https://example.com/?q={q}\" query=\"\"",
            "search: app=com.example.tv url=\"https://example.com/?q={q}\" query=\"x\" pause=60001",
            "search: app=com.example.tv url=\"https://example.com/?q={q}\" query=\"x\" timeout=0",
            "search: app=com.example.tv url=\"https://example.com/?q={q}\" query=\"x\" bogus=1",
        ] {
            assert!(parse_action(bad).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn search_url_renders_percent_encoded_query() {
        let template = "https://www.youtube.com/results?search_query={q}";
        assert_eq!(
            render_search_url(template, "cats & dogs/ТВ").unwrap(),
            "https://www.youtube.com/results?search_query=cats%20%26%20dogs%2F%D0%A2%D0%92"
        );
        assert_eq!(
            render_search_url("example://search?q={q}&again={q}", "a b").unwrap(),
            "example://search?q=a%20b&again=a%20b"
        );
        assert!(render_search_url(template, "  ").is_err());
        assert!(render_search_url(template, &"я".repeat(501)).is_err());
        assert!(validate_search_template("javascript:alert({q})").is_err());
    }

    #[test]
    fn rows_convert_to_runtime_commands_and_match_with_rule_replies() {
        let rows = vec![
            json!({
                "name": "Громкость",
                "enabled": true,
                "priority": 30,
                "phrases": "success: Готово\nerror: Не вышло\nregex: громкость\\s+(?P<level>\\d{1,3})\n> success: Уровень $level\n",
                "action": "volume: $level\n"
            }),
            json!({
                "name": "Ютуб",
                "priority": 5,
                "phrases": "mode: words\nоткрой ютуб\nsuccess: Открываю\n",
                "action": "search: app=com.google.android.youtube.tv url=\"https://www.youtube.com/results?search_query={q}\" query=\"$1\"\n"
            }),
        ];
        let runtime = rows_to_runtime_commands(&rows).unwrap();
        assert_eq!(runtime[0]["id"], "cmd-0001");
        assert_eq!(runtime[0]["enabled"], true);
        assert_eq!(runtime[1]["priority"], 5);
        assert_eq!(runtime[0]["recognition"]["type"], "dsl");
        assert_eq!(runtime[0]["action"]["type"], "sequence");
        assert_eq!(runtime[1]["action"]["steps"][0]["type"], "search");

        let found = match_command("Громкость 42", &runtime).unwrap();
        assert_eq!(found.name, "Громкость");
        assert_eq!(found.captures["$level"], "42");
        assert_eq!(found.success_reply, "Уровень $level");
        assert_eq!(
            crate::commands::substitute(&found.success_reply, &found.captures),
            "Уровень 42"
        );
        assert_eq!(found.error_reply, "Не вышло");

        let found = match_command("Пожалуйста, ютуб открой!", &runtime).unwrap();
        assert_eq!(found.name, "Ютуб");
        assert_eq!(found.success_reply, "Открываю");
        assert_eq!(found.error_reply, "");
    }

    #[test]
    fn rows_reject_invalid_or_legacy_rows_with_context() {
        let valid_phrases = "привет";
        let valid_action = "adb: input keyevent HOME";
        let invalid_action = parse_action("adb: input keyevent HOME, timeout: 0").unwrap_err();
        assert!(invalid_action.contains("строка 1"));
        let rows = vec![json!({
            "name": "Плохая",
            "phrases": valid_phrases,
            "action": "adb: input keyevent HOME, timeout: 0"
        })];
        let error = rows_to_runtime_commands(&rows).unwrap_err();
        assert!(error.contains("Команда 1"), "{error}");
        assert!(error.contains("Плохая"), "{error}");
        assert!(
            error.contains("действие") || error.contains("timeout"),
            "{error}"
        );

        let legacy = vec![json!({"name": "Старая", "enabled": true, "priority": 0})];
        let error = rows_to_runtime_commands(&legacy).unwrap_err();
        assert!(error.contains("старый формат"), "{error}");

        let rows = vec![
            json!({"name": "Ок", "phrases": valid_phrases, "action": valid_action}),
            json!({"name": "Плохая", "phrases": valid_phrases, "action": "volume: 101"}),
        ];
        assert!(rows_to_runtime_commands(&rows).is_err());
        assert!(
            rows_to_runtime_commands(&[
                json!({"name": " ", "phrases": "x", "action": "volume: 1"})
            ])
            .is_err()
        );
        assert!(
            rows_to_runtime_commands(&[
                json!({"name": "A", "priority": 1001, "phrases": "x", "action": "volume: 1"})
            ])
            .is_err()
        );
        assert!(
            rows_to_runtime_commands(&[
                json!({"name": "A", "enabled": "yes", "phrases": "x", "action": "volume: 1"})
            ])
            .is_err()
        );
        assert!(rows_to_runtime_commands(&[json!([])]).is_err());
        let too_many = vec![json!({"name": "A", "phrases": "x", "action": "volume: 1"}); 201];
        assert!(rows_to_runtime_commands(&too_many).is_err());
    }

    #[test]
    fn search_step_placeholder_is_not_substituted_by_dsl() {
        let action = parse_action(
            "search: app=com.example.tv url=\"example://s?q={q}\" query=\"$name новости\"\n",
        )
        .unwrap();
        let step = action_step(&action);
        assert_eq!(step["query"], "$name новости");
        let mut captures = BTreeMap::new();
        captures.insert("$name".to_string(), "котики".to_string());
        let query = crate::commands::substitute(step["query"].as_str().unwrap(), &captures);
        assert_eq!(
            render_search_url(step["url"].as_str().unwrap(), &query).unwrap(),
            "example://s?q=%D0%BA%D0%BE%D1%82%D0%B8%D0%BA%D0%B8%20%D0%BD%D0%BE%D0%B2%D0%BE%D1%81%D1%82%D0%B8"
        );
    }
}
