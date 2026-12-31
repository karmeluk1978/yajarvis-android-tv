//! Runtime matcher for user-defined Android TV commands.
//!
//! Commands are produced from the standard `commands` table settings by
//! [`crate::dsl::rows_to_runtime_commands`]. Each command carries a list of
//! recognition rules (`exact`, `contains`, `words`, `regex`) with optional
//! per-rule reply overrides.

use jarvis_plugin_sdk::Value;
use regex::{Regex, RegexBuilder};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Mutex, OnceLock},
};

#[derive(Clone, Debug, PartialEq)]
pub struct Match {
    pub id: String,
    pub name: String,
    pub action: Value,
    pub success_reply: String,
    pub error_reply: String,
    pub captures: BTreeMap<String, String>,
    pub priority: i64,
    pub specificity: usize,
    /// Необязательный список ID/имён говорящих, которым разрешена команда.
    pub speakers: Vec<String>,
    /// Требовать уверенного распознавания говорящего (dialog.context / speaker).
    pub require_recognized: bool,
}

/// Проверяет необязательные ограничения доступа к команде по говорящему.
/// `speaker` — объект `params.speaker` (id, name, confident), `recognized` —
/// поле `params.recognized` из dialog.context.
pub fn access_allows(matched: &Match, speaker: Option<&Value>, recognized: Option<bool>) -> bool {
    if matched.speakers.is_empty() && !matched.require_recognized {
        return true;
    }
    let speaker = speaker.filter(|value| value.is_object());
    let confident = speaker
        .and_then(|value| value.get("confident"))
        .and_then(Value::as_bool);
    let recognized = recognized.or(confident).unwrap_or(false);
    if matched.require_recognized && (!recognized || speaker.is_none()) {
        return false;
    }
    if matched.speakers.is_empty() {
        return true;
    }
    let Some(speaker) = speaker else {
        return false;
    };
    if recognized == false {
        return false;
    }
    let id = speaker
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let name = speaker
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if id.is_empty() && name.is_empty() {
        return false;
    }
    let match_one = |allowed: &str, actual: &str| {
        !actual.is_empty()
            && (allowed.eq_ignore_ascii_case(actual) || normalize(allowed) == normalize(actual))
    };
    matched
        .speakers
        .iter()
        .any(|allowed| match_one(allowed, id) || match_one(allowed, name))
}

pub(crate) fn normalize(text: &str) -> String {
    let lower = text.to_lowercase().replace('ё', "е");
    let words: Vec<&str> = lower
        .split(|c: char| c.is_whitespace() || ",.!?:;«»\"'".contains(c))
        .filter(|word| !word.is_empty())
        .collect();
    words
        .join(" ")
        .replace("youtube", "ютуб")
        .replace("ю туб", "ютуб")
}

fn word_boundary(text: &str, at: usize) -> bool {
    at == 0
        || text[..at]
            .chars()
            .next_back()
            .is_some_and(char::is_whitespace)
}

fn simple_rule_match(input: &str, mode: &str, pattern: &str) -> Option<usize> {
    let phrase = normalize(pattern);
    if phrase.is_empty() {
        return None;
    }
    match mode {
        "exact" => (input == phrase).then(|| phrase.len() + 4096),
        "contains" => input
            .match_indices(&phrase)
            .any(|(at, _)| {
                word_boundary(input, at)
                    && input[at + phrase.len()..]
                        .chars()
                        .next()
                        .is_none_or(char::is_whitespace)
            })
            .then_some(phrase.len()),
        "words" => {
            let wanted: Vec<&str> = phrase.split(' ').collect();
            let have: Vec<&str> = input.split(' ').collect();
            wanted
                .iter()
                .all(|word| have.contains(word))
                .then_some(phrase.len())
        }
        _ => None,
    }
}

fn cached_regex(pattern: &str) -> Option<Regex> {
    const MAX_CACHED_PATTERNS: usize = 128;
    const MAX_CAPTURE_GROUPS: usize = 10;
    static CACHE: OnceLock<Mutex<HashMap<String, Regex>>> = OnceLock::new();

    if pattern.is_empty() || pattern.len() > 512 {
        return None;
    }
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(regex) = cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(pattern)
        .cloned()
    {
        return Some(regex);
    }

    // Input is normalized, but patterns are authored by users and may contain
    // uppercase characters. Case-insensitive compilation makes the policy explicit.
    let regex = RegexBuilder::new(pattern)
        .case_insensitive(true)
        .size_limit(1 << 20)
        .dfa_size_limit(1 << 20)
        .build()
        .ok()?;
    if regex.captures_len().saturating_sub(1) > MAX_CAPTURE_GROUPS {
        return None;
    }

    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if guard.len() >= MAX_CACHED_PATTERNS {
        guard.clear();
    }
    guard.insert(pattern.to_owned(), regex.clone());
    Some(regex)
}

pub fn regex_is_valid(pattern: &str) -> bool {
    cached_regex(pattern).is_some()
}

fn regex_rule_match(input: &str, pattern: &str) -> Option<(BTreeMap<String, String>, usize)> {
    let regex = cached_regex(pattern)?;
    let captures = regex.captures(input)?;
    let mut values = BTreeMap::new();
    for index in 0..captures.len() {
        if let Some(value) = captures.get(index) {
            values.insert(
                ["$".to_string(), index.to_string()].concat(),
                value.as_str().to_owned(),
            );
        }
    }
    for name in regex.capture_names().flatten() {
        if let Some(value) = captures.name(name) {
            values.insert(
                ["$".to_string(), name.to_string()].concat(),
                value.as_str().to_owned(),
            );
        }
    }
    let specificity = captures.get(0).map_or(0, |value| value.len());
    Some((values, specificity))
}

type RuleOutcome = (
    BTreeMap<String, String>,
    usize,
    Option<String>,
    Option<String>,
);

fn dsl_match(input: &str, recognition: &Value) -> Option<RuleOutcome> {
    let rules = recognition.get("rules")?.as_array()?;
    let mut best: Option<RuleOutcome> = None;
    for rule in rules {
        let Some(mode) = rule.get("mode").and_then(Value::as_str) else {
            continue;
        };
        let Some(pattern) = rule.get("pattern").and_then(Value::as_str) else {
            continue;
        };
        let (captures, specificity) = match mode {
            "exact" | "contains" | "words" => match simple_rule_match(input, mode, pattern) {
                Some(specificity) => (BTreeMap::new(), specificity),
                None => continue,
            },
            "regex" => match regex_rule_match(input, pattern) {
                Some(found) => found,
                None => continue,
            },
            _ => continue,
        };
        let override_reply = |key: &str| rule.get(key).and_then(Value::as_str).map(str::to_owned);
        let candidate = (
            captures,
            specificity,
            override_reply("success"),
            override_reply("error"),
        );
        if best.as_ref().is_none_or(|current| specificity > current.1) {
            best = Some(candidate);
        }
    }
    best
}

fn build_match(
    command: &Value,
    captures: BTreeMap<String, String>,
    specificity: usize,
    rule_success: Option<String>,
    rule_error: Option<String>,
) -> Option<Match> {
    if command.get("enabled").and_then(Value::as_bool) == Some(false) {
        return None;
    }
    let name = command.get("name").and_then(Value::as_str)?;
    let id = command.get("id").and_then(Value::as_str)?;
    let action = command.get("action")?;
    let priority = command.get("priority").and_then(Value::as_i64).unwrap_or(0);
    let replies = command.get("replies");
    let default_success = replies
        .and_then(|r| r.get("success"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let default_error = replies
        .and_then(|r| r.get("error"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let success_reply = rule_success.unwrap_or_else(|| default_success.to_owned());
    let error_reply = rule_error.unwrap_or_else(|| default_error.to_owned());
    let access = command.get("access");
    let speakers = access
        .and_then(|a| a.get("speakers"))
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let require_recognized = access
        .and_then(|a| a.get("require_recognized"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Some(Match {
        id: id.to_owned(),
        name: name.to_owned(),
        action: action.clone(),
        success_reply,
        error_reply,
        captures,
        priority,
        specificity,
        speakers,
        require_recognized,
    })
}

/// Конвертирует объект `captures` из аргументов инструмента в подстановки
/// вида `$1` / `$name`. Ключ можно передавать как с `$`, так и без него;
/// числовые и логические значения приводятся к строке.
pub fn parse_captures(value: Option<&Value>) -> Result<BTreeMap<String, String>, String> {
    let Some(value) = value else {
        return Ok(BTreeMap::new());
    };
    if value.is_null() {
        return Ok(BTreeMap::new());
    }
    let object = value
        .as_object()
        .ok_or_else(|| "Параметр captures должен быть объектом".to_string())?;
    if object.len() > 32 {
        return Err("В captures допустимо не более 32 параметров".into());
    }
    let mut captures = BTreeMap::new();
    for (raw_key, raw_value) in object {
        let key = raw_key.trim();
        if key.is_empty() {
            return Err("Пустой ключ в captures".into());
        }
        let key = if key.starts_with('$') {
            key.to_owned()
        } else {
            format!("${key}")
        };
        let name = &key[1..];
        let valid_name = !name.is_empty()
            && name.len() <= 64
            && (name.chars().all(|c| c.is_ascii_digit()) || {
                let mut chars = name.chars();
                matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
                    && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
            });
        if !valid_name {
            return Err(format!("Некорректный ключ в captures: {raw_key}"));
        }
        let text = match raw_value {
            Value::String(text) => text.clone(),
            Value::Number(number) => number.to_string(),
            Value::Bool(flag) => flag.to_string(),
            _ => {
                return Err(format!(
                    "Значение captures[{raw_key}] должно быть строкой, числом или true/false"
                ));
            }
        };
        if text.len() > 512 {
            return Err(format!("Значение captures[{raw_key}] длиннее 512 байт"));
        }
        if text.chars().any(char::is_control) {
            return Err(format!(
                "Значение captures[{raw_key}] содержит управляющие символы"
            ));
        }
        captures.insert(key, text);
    }
    Ok(captures)
}

/// Находит включённую команду по точному id или названию (без учёта
/// регистра, пунктуации и нормализации YouTube/ё).
pub fn match_by_name(query: &str, commands: &[Value]) -> Result<Match, String> {
    let query = query.trim();
    if query.is_empty() {
        return Err("Название команды не должно быть пустым".into());
    }
    if query.len() > 200 {
        return Err("Название команды длиннее 200 байт".into());
    }
    let normalized = normalize(query);
    let mut disabled = false;
    let mut found = Vec::new();
    for command in commands {
        let id = command.get("id").and_then(Value::as_str).unwrap_or("");
        let name = command.get("name").and_then(Value::as_str).unwrap_or("");
        let is_same = id == query || (!normalized.is_empty() && normalize(name) == normalized);
        if !is_same {
            continue;
        }
        if command.get("enabled").and_then(Value::as_bool) == Some(false) {
            disabled = true;
            continue;
        }
        if let Some(item) = build_match(command, BTreeMap::new(), 0, None, None) {
            found.push(item);
        }
    }
    match found.len() {
        1 => Ok(found.remove(0)),
        0 if disabled => Err(format!("Команда «{query}» выключена")),
        0 => Err(format!(
            "Команда «{query}» не найдена. Вызовите инструмент без параметров, чтобы получить список команд"
        )),
        _ => Err(format!(
            "Название «{query}» совпадает с несколькими включёнными командами; укажите id из списка"
        )),
    }
}

pub fn match_command(input: &str, commands: &[Value]) -> Option<Match> {
    let input = normalize(input);
    if input.is_empty() || input.len() > 2048 {
        return None;
    }
    let mut matches = Vec::new();
    for command in commands {
        if command.get("enabled").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        let Some(recognition) = command.get("recognition") else {
            continue;
        };
        let matched = match recognition.get("type").and_then(Value::as_str) {
            Some("dsl") => dsl_match(&input, recognition),
            _ => None,
        };
        if let Some((captures, specificity, rule_success, rule_error)) = matched
            && let Some(found) =
                build_match(command, captures, specificity, rule_success, rule_error)
        {
            matches.push(found);
        }
    }
    matches.sort_by(|a, b| {
        b.priority
            .cmp(&a.priority)
            .then_with(|| b.specificity.cmp(&a.specificity))
            .then_with(|| a.id.cmp(&b.id))
    });
    if matches.len() > 1
        && matches[0].priority == matches[1].priority
        && matches[0].specificity == matches[1].specificity
    {
        eprintln!(
            "android-tv: неоднозначная команда: {} и {} имеют одинаковые приоритет и специфичность",
            matches[0].id, matches[1].id
        );
        return None;
    }
    matches.into_iter().next()
}

pub fn substitute(value: &str, captures: &BTreeMap<String, String>) -> String {
    let placeholder =
        Regex::new(r"\$(?:[0-9]+|[A-Za-z_][A-Za-z0-9_]*)").expect("static placeholder regex");
    placeholder
        .replace_all(value, |found: &regex::Captures<'_>| {
            // An unmatched optional group must resolve to an empty string,
            // not leak a literal "$N" into a search or spoken reply.
            captures.get(&found[0]).cloned().unwrap_or_default()
        })
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use jarvis_plugin_sdk::json;

    fn command(id: &str, rules: Value, priority: i64) -> Value {
        json!({
            "id": id,
            "name": id,
            "enabled": true,
            "priority": priority,
            "recognition": {"type": "dsl", "rules": rules},
            "action": {"type": "sequence", "steps": [{"type": "set_volume", "volume": "1"}]},
            "replies": {"success": "", "error": ""}
        })
    }

    fn rule(mode: &str, pattern: &str) -> Value {
        json!({"mode": mode, "pattern": pattern, "success": null, "error": null})
    }

    #[test]
    fn simple_modes_respect_normalization_and_word_rules() {
        let exact = vec![command("a", json!([rule("exact", "открой ютуб")]), 0)];
        assert!(match_command("Открой YouTube!", &exact).is_some());
        assert!(match_command("пожалуйста открой YouTube", &exact).is_none());

        let contains = vec![command("b", json!([rule("contains", "ютуб")]), 0)];
        assert!(match_command("открой YouTube сейчас", &contains).is_some());
        assert!(match_command("люблю ютубчик", &contains).is_none());

        let words = vec![command("c", json!([rule("words", "свет включи")]), 0)];
        assert!(match_command("Включи, пожалуйста, свет!", &words).is_some());
        assert!(match_command("включи телевизор", &words).is_none());
    }

    #[test]
    fn normalizes_case_punctuation_and_yo() {
        let commands = vec![command("a", json!([rule("contains", "включи елку")]), 0)];
        assert!(match_command("ВКЛЮЧИ, ЁЛКУ!", &commands).is_some());
    }

    #[test]
    fn regex_supports_numbered_and_named_groups_per_rule() {
        let commands = vec![command(
            "rx",
            json!([{
                "mode": "regex",
                "pattern": r"громкость\s+(?P<level>\d{1,3})",
                "success": "Уровень $level",
                "error": null
            }]),
            1,
        )];
        let found = match_command("громкость 42", &commands).unwrap();
        assert_eq!(found.captures["$1"], "42");
        assert_eq!(found.captures["$level"], "42");
        assert_eq!(found.success_reply, "Уровень $level");
        assert_eq!(
            substitute(&found.success_reply, &found.captures),
            "Уровень 42"
        );
        assert_eq!(found.error_reply, "");

        let uppercase = vec![command(
            "upper",
            json!([rule("regex", r"ГРОМКОСТЬ\s+(\d+)")]),
            1,
        )];
        let found = match_command("громкость 37", &uppercase).unwrap();
        assert_eq!(found.captures["$1"], "37");

        assert!(!regex_is_valid(r"(a)(b)(c)(d)(e)(f)(g)(h)(i)(j)(k)"));
    }

    #[test]
    fn per_rule_reply_override_wins_over_command_default() {
        let mut item = command(
            "reply",
            json!([
                {
                    "mode": "exact",
                    "pattern": "громче",
                    "success": "Делаю громче",
                    "error": ""
                },
                {
                    "mode": "exact",
                    "pattern": "тише",
                    "success": null,
                    "error": null
                }
            ]),
            0,
        );
        item["replies"] = json!({"success": "Готово", "error": "Ошибка"});

        let loud = match_command("громче", std::slice::from_ref(&item)).unwrap();
        assert_eq!(loud.success_reply, "Делаю громче");
        assert_eq!(loud.error_reply, "");

        let quiet = match_command("тише", &[item]).unwrap();
        assert_eq!(quiet.success_reply, "Готово");
        assert_eq!(quiet.error_reply, "Ошибка");
    }

    #[test]
    fn best_rule_inside_command_is_selected_by_specificity() {
        let commands = vec![command(
            "multi",
            json!([
                rule("contains", "пауза"),
                rule("contains", "пауза на телевизоре"),
                rule("words", "на телевизоре пауза")
            ]),
            0,
        )];
        let found = match_command("пауза на телевизоре", &commands).unwrap();
        assert_eq!(found.specificity, "пауза на телевизоре".len());
    }

    #[test]
    fn invalid_regex_is_ignored_and_disabled_rules_do_not_match() {
        let bad = command("bad", json!([rule("regex", "(")]), 100);
        let mut disabled = command("off", json!([rule("contains", "включи")]), 90);
        disabled["enabled"] = Value::Bool(false);
        assert!(match_command("включи", &[bad, disabled]).is_none());
    }

    #[test]
    fn higher_priority_wins_and_substitution_is_scoped() {
        let low = command("low", json!([rule("contains", "телевизор")]), 1);
        let high = command("high", json!([rule("contains", "телевизор")]), 5);
        assert_eq!(match_command("телевизор", &[low, high]).unwrap().id, "high");
        let mut values = BTreeMap::new();
        values.insert("$1".to_string(), "$2".to_string());
        values.insert("$2".to_string(), "recursive".to_string());
        values.insert("$10".to_string(), "ten".to_string());
        assert_eq!(substitute("search:$1 / $10", &values), "search:$2 / ten");
        assert_eq!(
            substitute("search:$2 / say $missing", &BTreeMap::new()),
            "search: / say "
        );
    }

    #[test]
    fn longer_contains_phrase_wins_at_equal_priority() {
        let broad = command("broad", json!([rule("contains", "пауза")]), 0);
        let specific = command(
            "specific",
            json!([rule("contains", "пауза на телевизоре")]),
            0,
        );
        let found = match_command("пауза на телевизоре", &[broad, specific]).unwrap();
        assert_eq!(found.id, "specific");
    }

    #[test]
    fn exact_match_outranks_contains_at_equal_priority() {
        let contains = command("contains", json!([rule("contains", "пауза")]), 0);
        let exact = command("exact", json!([rule("exact", "пауза на телевизоре")]), 0);
        let found = match_command("пауза на телевизоре", &[contains, exact]).unwrap();
        assert_eq!(found.id, "exact");
    }

    #[test]
    fn configured_priority_outranks_phrase_specificity() {
        let broad_high_priority = command("broad", json!([rule("contains", "пауза")]), 10);
        let specific_low_priority = command(
            "specific",
            json!([rule("contains", "пауза на телевизоре")]),
            0,
        );
        let found = match_command(
            "пауза на телевизоре",
            &[broad_high_priority, specific_low_priority],
        )
        .unwrap();
        assert_eq!(found.id, "broad");
    }

    #[test]
    fn equal_priority_conflict_is_not_executed() {
        let first = command("a", json!([rule("contains", "телевизор")]), 5);
        let second = command("b", json!([rule("contains", "телевизор")]), 5);
        let commands = vec![first, second];
        assert!(match_command("телевизор", &commands).is_none());
    }

    #[test]
    fn no_legacy_commands_are_built_in() {
        assert!(match_command("включи телевизор", &[]).is_none());
    }

    #[test]
    fn captures_accept_prefixed_and_bare_keys_and_reject_bad_values() {
        let captures = parse_captures(Some(&json!({
            "$1": "42", "query": "котики", "flag": true, "volume": 10
        })))
        .unwrap();
        assert_eq!(captures["$1"], "42");
        assert_eq!(captures["$query"], "котики");
        assert_eq!(captures["$flag"], "true");
        assert_eq!(captures["$volume"], "10");

        assert!(parse_captures(None).unwrap().is_empty());
        assert!(parse_captures(Some(&Value::Null)).unwrap().is_empty());
        assert!(parse_captures(Some(&json!(["x"]))).is_err());
        assert!(parse_captures(Some(&json!({"$bad-key": "x"}))).is_err());
        assert!(parse_captures(Some(&json!({"$1": "line\nbreak"}))).is_err());
        assert!(parse_captures(Some(&json!({"$1": {"nested": true}}))).is_err());
        let many: serde_json::Map<String, Value> = (0..33)
            .map(|index| (format!("${index}"), Value::String("x".into())))
            .collect();
        assert!(parse_captures(Some(&Value::Object(many))).is_err());
    }

    #[test]
    fn name_lookup_handles_id_normalization_disabled_and_ambiguity() {
        let mut first = command("cmd-0001", json!([rule("contains", "пауза")]), 5);
        first["name"] = json!("Перемотка вперёд");
        first["replies"] = json!({"success": "Готово", "error": "Ошибка"});
        let second = command("cmd-0002", json!([rule("contains", "стоп")]), 5);
        let commands = vec![first, second];

        let by_id = match_by_name("cmd-0002", &commands).unwrap();
        assert_eq!(by_id.name, "cmd-0002");
        let by_name = match_by_name("  перемотка вперед ", &commands).unwrap();
        assert_eq!(by_name.id, "cmd-0001");
        assert_eq!(by_name.success_reply, "Готово");

        let mut commands = commands;
        commands[1]["enabled"] = Value::Bool(false);
        assert!(
            match_by_name("cmd-0002", &commands)
                .unwrap_err()
                .contains("выключена")
        );
        assert!(
            match_by_name("нет такой", &commands)
                .unwrap_err()
                .contains("не найдена")
        );

        let mut duplicate = command("cmd-0003", json!([rule("contains", "стоп")]), 5);
        duplicate["name"] = json!("Перемотка вперёд");
        commands.push(duplicate);
        assert!(
            match_by_name("Перемотка вперёд", &commands)
                .unwrap_err()
                .contains("несколькими")
        );
    }
}
