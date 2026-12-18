//! Runtime matcher for user-defined Android TV commands.
//! Legacy phrases_* settings and built-in command tables are deliberately not read.

use jarvis_plugin_sdk::{Value, json};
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
}

fn normalize(text: &str) -> String {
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

fn simple_match(input: &str, recognition: &Value) -> Option<(BTreeMap<String, String>, usize)> {
    let phrases = recognition.get("phrases")?.as_array()?;
    let mode = recognition
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("contains");
    let mut best_specificity = 0usize;
    for phrase in phrases.iter().filter_map(Value::as_str) {
        let phrase = normalize(phrase);
        if phrase.is_empty() {
            continue;
        }
        let found = match mode {
            "exact" => input == phrase,
            "contains" => input.match_indices(&phrase).any(|(at, _)| {
                word_boundary(input, at)
                    && input[at + phrase.len()..]
                        .chars()
                        .next()
                        .is_none_or(char::is_whitespace)
            }),
            _ => false,
        };
        if found {
            // Exact phrase matches outrank contains matches at the same
            // configured priority; among contains matches, longer phrases win.
            let specificity = phrase.len() + if mode == "exact" { 4096 } else { 0 };
            best_specificity = best_specificity.max(specificity);
        }
    }
    (best_specificity > 0).then(|| (BTreeMap::new(), best_specificity))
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

fn regex_match(input: &str, recognition: &Value) -> Option<(BTreeMap<String, String>, usize)> {
    let pattern = recognition.get("pattern")?.as_str()?;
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
            Some("simple") => simple_match(&input, recognition),
            Some("regex") => regex_match(&input, recognition),
            _ => None,
        };
        if let Some((captures, specificity)) = matched {
            let priority = command.get("priority").and_then(Value::as_i64).unwrap_or(0);
            let Some(name) = command.get("name").and_then(Value::as_str) else {
                continue;
            };
            let Some(id) = command.get("id").and_then(Value::as_str) else {
                continue;
            };
            let Some(action) = command.get("action") else {
                continue;
            };
            let replies = command.get("replies");
            let success_reply = replies
                .and_then(|r| r.get("success"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let error_reply = replies
                .and_then(|r| r.get("error"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            matches.push(Match {
                id: id.to_owned(),
                name: name.to_owned(),
                action: action.clone(),
                success_reply,
                error_reply,
                captures,
                priority,
                specificity,
            });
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

/// Returns all commands tied at the highest matching priority.
/// The panel uses this to explain ambiguity instead of showing a generic miss.
pub fn conflict_details(input: &str, commands: &[Value]) -> Vec<(String, String, i64)> {
    let mut found = commands
        .iter()
        .filter_map(|command| match_command(input, std::slice::from_ref(command)))
        .collect::<Vec<_>>();
    found.sort_by(|a, b| {
        b.priority
            .cmp(&a.priority)
            .then_with(|| b.specificity.cmp(&a.specificity))
            .then_with(|| a.id.cmp(&b.id))
    });
    let Some((highest, specificity)) = found.first().map(|item| (item.priority, item.specificity))
    else {
        return Vec::new();
    };
    let tied = found
        .into_iter()
        .take_while(|item| item.priority == highest && item.specificity == specificity)
        .collect::<Vec<_>>();
    if tied.len() < 2 {
        return Vec::new();
    }
    tied.into_iter()
        .map(|item| (item.id, item.name, item.priority))
        .collect()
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

pub fn substitute_url(value: &str, captures: &BTreeMap<String, String>) -> String {
    let placeholder =
        Regex::new(r"\$(?:[0-9]+|[A-Za-z_][A-Za-z0-9_]*)").expect("static placeholder regex");
    placeholder
        .replace_all(value, |found: &regex::Captures<'_>| {
            let captured = captures.get(&found[0]).map(String::as_str).unwrap_or("");
            urlencoding::encode(captured).into_owned()
        })
        .into_owned()
}

/// Parses the compact sequence syntax used by the panel wizard:
/// home; wait 800; app com.example.tv; key select
pub fn parse_compact_sequence(input: &str) -> Result<Vec<Value>, String> {
    if input.trim().is_empty() || input.len() > 1024 {
        return Err("Последовательность должна занимать 1–1024 байта".into());
    }
    let mut steps: Vec<Value> = Vec::new();
    for (index, raw) in input.split(';').enumerate() {
        let part = raw.trim();
        if part.is_empty() {
            return Err(format!("Пустой шаг №{}", index + 1));
        }
        let (verb, argument) = part
            .split_once(char::is_whitespace)
            .map(|(verb, rest)| (verb.to_ascii_lowercase(), rest.trim()))
            .unwrap_or_else(|| (part.to_ascii_lowercase(), ""));
        if verb == "wait" {
            let delay = argument
                .parse::<u64>()
                .map_err(|_| format!("Шаг {}: wait требует миллисекунды", index + 1))?;
            if delay == 0 || delay > 5000 || steps.is_empty() {
                return Err(format!(
                    "Шаг {}: wait допускает 1–5000 мс после действия",
                    index + 1
                ));
            }
            let previous = steps.last_mut().expect("checked non-empty");
            previous["delay_ms"] = json!(delay);
            continue;
        }

        let step = match verb.as_str() {
            "home" if argument.is_empty() => json!({"type":"home"}),
            "back" if argument.is_empty() => json!({"type":"key_event","key":"BACK"}),
            "key" => {
                let key = match argument.to_ascii_lowercase().as_str() {
                    "home" => "HOME",
                    "back" => "BACK",
                    "up" => "UP",
                    "down" => "DOWN",
                    "left" => "LEFT",
                    "right" => "RIGHT",
                    "enter" | "select" => "SELECT",
                    "play" => "PLAY",
                    "pause" => "PAUSE",
                    "power" => "POWER",
                    "sleep" => "SLEEP",
                    _ => return Err(format!("Шаг {}: неизвестная клавиша", index + 1)),
                };
                json!({"type":"key_event","key":key})
            }
            "app" => json!({"type":"launch_app","package":argument}),
            "stop" => json!({"type":"stop_app","package":argument}),
            "volume" => json!({"type":"set_volume","volume":argument}),
            "youtube" => json!({"type":"youtube_search","query":argument}),
            "url" => json!({"type":"open_url","url":argument}),
            _ => return Err(format!("Шаг {}: неизвестная команда «{}»", index + 1, verb)),
        };
        if matches!(verb.as_str(), "app" | "stop" | "volume" | "youtube" | "url")
            && argument.is_empty()
        {
            return Err(format!("Шаг {}: не задан параметр", index + 1));
        }
        steps.push(step);
        if steps.len() > 10 {
            return Err("Последовательность ограничена 10 действиями".into());
        }
    }
    if steps.is_empty() {
        return Err("В последовательности нет действий".into());
    }
    Ok(steps)
}

#[cfg(test)]
mod tests {
    use super::*;
    use jarvis_plugin_sdk::json;

    fn simple(id: &str, phrase: &str, mode: &str, priority: i64) -> Value {
        json!({
            "id":id, "name":id, "enabled":true, "priority":priority,
            "recognition":{"type":"simple","mode":mode,"phrases":[phrase]},
            "action":{"type":"home"}, "replies":{"success":"","error":""}
        })
    }

    #[test]
    fn simple_exact_and_contains_respect_word_boundaries() {
        let exact = vec![simple("a", "открой ютуб", "exact", 0)];
        assert!(match_command("Открой YouTube!", &exact).is_some());
        assert!(match_command("пожалуйста открой YouTube", &exact).is_none());
        let contains = vec![simple("b", "ютуб", "contains", 0)];
        assert!(match_command("открой YouTube сейчас", &contains).is_some());
        assert!(match_command("люблю ютубчик", &contains).is_none());
    }

    #[test]
    fn normalizes_case_punctuation_and_yo() {
        let commands = vec![simple("a", "включи елку", "contains", 0)];
        assert!(match_command("ВКЛЮЧИ, ЁЛКУ!", &commands).is_some());
    }

    #[test]
    fn regex_supports_numbered_and_named_groups() {
        let mut command = simple("rx", "", "exact", 1);
        command["recognition"] =
            json!({"type":"regex","pattern":r"громкость\s+(?P<level>\d{1,3})"});
        let found = match_command("громкость 42", &[command]).unwrap();
        assert_eq!(found.captures["$1"], "42");
        assert_eq!(found.captures["$level"], "42");

        let mut uppercase = simple("upper", "", "exact", 1);
        uppercase["recognition"] = json!({"type":"regex","pattern":r"ГРОМКОСТЬ\s+(\d+)"});
        let found = match_command("громкость 37", &[uppercase]).unwrap();
        assert_eq!(found.captures["$1"], "37");

        assert!(!regex_is_valid(r"(a)(b)(c)(d)(e)(f)(g)(h)(i)(j)(k)"));
    }

    #[test]
    fn invalid_regex_is_ignored_and_disabled_rules_do_not_match() {
        let mut bad = simple("bad", "", "exact", 100);
        bad["recognition"] = json!({"type":"regex","pattern":"("});
        let mut disabled = simple("off", "включи", "contains", 90);
        disabled["enabled"] = Value::Bool(false);
        assert!(match_command("включи", &[bad, disabled]).is_none());
    }

    #[test]
    fn higher_priority_wins_and_substitution_is_scoped() {
        let low = simple("low", "телевизор", "contains", 1);
        let high = simple("high", "телевизор", "contains", 5);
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
        let mut url_values = BTreeMap::new();
        url_values.insert("$1".to_string(), "cats & dogs/TV".to_string());
        assert_eq!(
            substitute_url("https://example.com/search?q=$1", &url_values),
            "https://example.com/search?q=cats%20%26%20dogs%2FTV"
        );
    }

    #[test]
    fn longer_contains_phrase_wins_at_equal_priority() {
        let broad = simple("broad", "пауза", "contains", 0);
        let specific = simple("specific", "пауза на телевизоре", "contains", 0);
        let found = match_command("пауза на телевизоре", &[broad, specific]).unwrap();
        assert_eq!(found.id, "specific");
    }

    #[test]
    fn exact_match_outranks_contains_at_equal_priority() {
        let contains = simple("contains", "пауза", "contains", 0);
        let exact = simple("exact", "пауза на телевизоре", "exact", 0);
        let found = match_command("пауза на телевизоре", &[contains, exact]).unwrap();
        assert_eq!(found.id, "exact");
    }

    #[test]
    fn configured_priority_outranks_phrase_specificity() {
        let broad_high_priority = simple("broad", "пауза", "contains", 10);
        let specific_low_priority = simple("specific", "пауза на телевизоре", "contains", 0);
        let found = match_command(
            "пауза на телевизоре",
            &[broad_high_priority, specific_low_priority],
        )
        .unwrap();
        assert_eq!(found.id, "broad");
    }

    #[test]
    fn equal_priority_conflict_is_not_executed_and_is_reported() {
        let first = simple("a", "телевизор", "contains", 5);
        let second = simple("b", "телевизор", "contains", 5);
        let commands = vec![first, second];
        assert!(match_command("телевизор", &commands).is_none());
        let conflicts = conflict_details("телевизор", &commands);
        assert_eq!(conflicts.len(), 2);
        assert_eq!(conflicts[0].2, 5);
        assert!(conflicts.iter().any(|item| item.0 == "a"));
        assert!(conflicts.iter().any(|item| item.0 == "b"));
    }

    #[test]
    fn compact_sequence_parser_builds_typed_steps_and_delays() {
        let steps = parse_compact_sequence(
            "home; wait 800; app com.example.tv; key select; volume 42; youtube funny cats",
        )
        .unwrap();
        assert_eq!(steps.len(), 5);
        assert_eq!(steps[0]["type"], "home");
        assert_eq!(steps[0]["delay_ms"], 800);
        assert_eq!(steps[1]["package"], "com.example.tv");
        assert_eq!(steps[2]["key"], "SELECT");
        assert_eq!(steps[3]["volume"], "42");
        assert_eq!(steps[4]["query"], "funny cats");
    }

    #[test]
    fn compact_sequence_parser_rejects_invalid_or_dangerous_input() {
        assert!(parse_compact_sequence("wait 500; home").is_err());
        assert!(parse_compact_sequence("app").is_err());
        assert!(parse_compact_sequence("key run").is_err());
        assert!(parse_compact_sequence("volume 101").is_ok()); // full schema validation rejects it on save
        assert!(parse_compact_sequence("home;;back").is_err());
    }

    #[test]
    fn no_legacy_commands_are_built_in() {
        assert!(match_command("включи телевизор", &[]).is_none());
    }
}
