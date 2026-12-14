//! Команды телевизору по правилу «фраза содержит текст».
//! У каждой команды независимый список фраз; пустой список отключает только её.

use jarvis_plugin_sdk::Value;

#[derive(Debug, PartialEq)]
pub enum Command {
    PowerOn,
    PowerOff,
    Volume(u64),
    OpenYoutube,
    SearchYoutube(String),
    Home,
    Pause,
    Resume,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    PowerOn,
    PowerOff,
    Volume,
    OpenYoutube,
    SearchYoutube,
    Home,
    Pause,
    Resume,
}

const RULES: [(Kind, &str, &str); 8] = [
    (
        Kind::PowerOn,
        "phrases_tv_on",
        "включи телевизор\nвключить телевизор\nразбуди телевизор\nвключи тв",
    ),
    (
        Kind::PowerOff,
        "phrases_tv_off",
        "выключи телевизор\nвыключить телевизор\nусыпи телевизор\nвыключи тв",
    ),
    (
        Kind::Volume,
        "phrases_volume",
        "установи громкость\nсделай громкость\nгромкость телевизора\nгромкость на телевизоре\nгромкость тв\nзвук телевизора\nзвук на телевизоре",
    ),
    (
        Kind::OpenYoutube,
        "phrases_youtube_open",
        "открой ютуб\nвключи ютуб\nзапусти ютуб",
    ),
    (
        Kind::SearchYoutube,
        "phrases_youtube_search",
        "найди на ютубе\nнайди на ютуб\nнайди в ютубе\nнайди в ютуб\nпоищи на ютубе\nпоищи на ютуб\nвключи на ютубе\nвключи на ютуб\nпокажи на ютубе\nпокажи на ютуб",
    ),
    (
        Kind::Home,
        "phrases_home",
        "телевизор домой\nглавный экран телевизора\nдомой на телевизоре",
    ),
    (
        Kind::Pause,
        "phrases_pause",
        "пауза на телевизоре\nпоставь на паузу на телевизоре\nпоставь паузу на телевизоре\nприостанови на телевизоре",
    ),
    (
        Kind::Resume,
        "phrases_resume",
        "продолжи на телевизоре\nпродолжить на телевизоре\nвозобнови воспроизведение на телевизоре\nпродолжи воспроизведение на телевизоре",
    ),
];

fn normalize(text: &str) -> String {
    let text = text.to_lowercase().replace('ё', "е");
    let words: Vec<&str> = text
        .split(|c: char| c.is_whitespace() || ",.!?:;«»\"'".contains(c))
        .filter(|w| !w.is_empty())
        .collect();
    words
        .join(" ")
        .replace("youtube", "ютуб")
        .replace("ю туб", "ютуб")
}

fn number(words: &str) -> Option<u64> {
    const UNITS: [&str; 20] = [
        "ноль",
        "один",
        "два",
        "три",
        "четыре",
        "пять",
        "шесть",
        "семь",
        "восемь",
        "девять",
        "десять",
        "одиннадцать",
        "двенадцать",
        "тринадцать",
        "четырнадцать",
        "пятнадцать",
        "шестнадцать",
        "семнадцать",
        "восемнадцать",
        "девятнадцать",
    ];
    const TENS: [&str; 8] = [
        "двадцать",
        "тридцать",
        "сорок",
        "пятьдесят",
        "шестьдесят",
        "семьдесят",
        "восемьдесят",
        "девяносто",
    ];
    let words: Vec<&str> = words.split_whitespace().collect();
    for (i, word) in words.iter().enumerate() {
        let value = if let Ok(n) = word.trim_end_matches('%').parse::<u64>() {
            n
        } else if *word == "сто" {
            100
        } else if let Some(t) = TENS.iter().position(|w| w == word) {
            let unit = words
                .get(i + 1)
                .and_then(|next| UNITS[1..10].iter().position(|w| w == next));
            (t as u64 + 2) * 10 + unit.map_or(0, |u| u as u64 + 1)
        } else if let Some(u) = UNITS.iter().position(|w| w == word) {
            u as u64
        } else {
            continue;
        };
        return Some(value).filter(|n| *n <= 100);
    }
    None
}

/// Совпадение начинается на границе слова; окончание последнего слова допускает склонение.
fn after<'a>(phrase: &'a str, trigger: &str) -> Option<&'a str> {
    let at = phrase
        .match_indices(trigger)
        .map(|(at, _)| at)
        .find(|&at| at == 0 || phrase[..at].ends_with(' '))?;
    let tail = &phrase[at + trigger.len()..];
    Some(tail.split_once(' ').map_or("", |(_, rest)| rest))
}

fn command(kind: Kind, phrase: &str, tail: &str) -> Option<Command> {
    match kind {
        Kind::PowerOn => Some(Command::PowerOn),
        Kind::PowerOff => Some(Command::PowerOff),
        Kind::Volume => number(tail).or_else(|| number(phrase)).map(Command::Volume),
        Kind::OpenYoutube => Some(Command::OpenYoutube),
        Kind::Home => Some(Command::Home),
        Kind::Pause => Some(Command::Pause),
        Kind::Resume => Some(Command::Resume),
        Kind::SearchYoutube => {
            let mut query = tail;
            for end in ["на телевизоре", "на телевизор", "на тв"] {
                if query == end {
                    query = "";
                } else if let Some(cut) = query.strip_suffix(end).and_then(|q| q.strip_suffix(' '))
                {
                    query = cut;
                }
            }
            (!query.trim().is_empty()).then(|| Command::SearchYoutube(query.trim().to_owned()))
        }
    }
}

/// При нескольких совпадениях побеждает самый длинный триггер.
pub fn parse(phrase: &str, settings: &Value) -> Option<Command> {
    let phrase = normalize(phrase);
    let mut best: Option<(usize, Command)> = None;
    for (kind, key, default) in RULES {
        let list = settings.get(key).and_then(Value::as_str).unwrap_or(default);
        for trigger in list.lines().map(normalize).filter(|t| !t.is_empty()) {
            let longer = best.as_ref().is_none_or(|(len, _)| trigger.len() > *len);
            if let Some(found) = after(&phrase, &trigger)
                .filter(|_| longer)
                .and_then(|tail| command(kind, &phrase, tail))
            {
                best = Some((trigger.len(), found));
            }
        }
    }
    best.map(|(_, found)| found)
}

#[cfg(test)]
mod tests {
    use super::{Command::*, RULES, parse};
    use jarvis_plugin_sdk::{Value, json};

    #[test]
    fn default_voice_commands() {
        let settings = json!({});
        let p = |text| parse(text, &settings);
        assert_eq!(p("Включи телевизор"), Some(PowerOn));
        assert_eq!(p("Выключи телевизор"), Some(PowerOff));
        assert_eq!(p("Установи громкость 35"), Some(Volume(35)));
        assert_eq!(p("Сделай громкость 50"), Some(Volume(50)));
        assert_eq!(p("Громкость телевизора двадцать пять"), Some(Volume(25)));
        assert_eq!(p("Открой YouTube"), Some(OpenYoutube));
        assert_eq!(
            p("Найди на YouTube мультфильмы"),
            Some(SearchYoutube("мультфильмы".into()))
        );
        assert_eq!(
            p("Найди на YouTube фильм про космос"),
            Some(SearchYoutube("фильм про космос".into()))
        );
        assert_eq!(p("телевизор домой"), Some(Home));
        assert_eq!(p("пауза на телевизоре"), Some(Pause));
        assert_eq!(p("продолжи на телевизоре"), Some(Resume));
    }

    #[test]
    fn unrelated_phrases_stay_with_alice() {
        let settings = json!({});
        for text in [
            "который час",
            "громкость 5",
            "пауза",
            "громкость телевизора 150",
            "найди на YouTube",
            "что такое YouTube",
            "",
        ] {
            assert_eq!(parse(text, &settings), None, "{text}");
        }
    }

    #[test]
    fn each_command_has_an_independent_phrase_list() {
        let settings = json!({
            "phrases_tv_on": "запусти экран",
            "phrases_tv_off": "",
            "phrases_volume": "сделай тише до",
            "phrases_youtube_open": "мультики",
            "phrases_youtube_search": "хочу посмотреть",
            "phrases_home": "",
            "phrases_pause": "останови видео",
            "phrases_resume": "возобнови видео"
        });
        let p = |text| parse(text, &settings);
        assert_eq!(p("запусти экран"), Some(PowerOn));
        assert_eq!(p("выключи телевизор"), None);
        assert_eq!(p("сделай тише до 10"), Some(Volume(10)));
        assert_eq!(p("поставь мультики"), Some(OpenYoutube));
        assert_eq!(
            p("хочу посмотреть мультфильмы про котов"),
            Some(SearchYoutube("мультфильмы про котов".into()))
        );
        assert_eq!(p("телевизор домой"), None);
        assert_eq!(p("останови видео"), Some(Pause));
        assert_eq!(p("возобнови видео"), Some(Resume));
    }

    #[test]
    fn longest_matching_phrase_wins() {
        let settings = json!({
            "phrases_youtube_open": "ютуб",
            "phrases_youtube_search": "найди на ютуб"
        });
        assert_eq!(
            parse("найди на ютуб мультфильмы", &settings),
            Some(SearchYoutube("мультфильмы".into()))
        );
    }

    #[test]
    fn manifest_contains_every_independent_phrase_field() {
        let manifest: Value = serde_json::from_str(include_str!("../plugin.json")).unwrap();
        let fields = manifest["settings"].as_array().unwrap();
        for (_, key, default) in RULES {
            let field = fields.iter().find(|f| f["key"] == key).expect(key);
            assert_eq!(field["type"], "textarea");
            assert_eq!(field["default"], default, "{key}");
        }

        let feedback_fields = [
            "success_tv_on",
            "error_tv_on",
            "success_tv_off",
            "error_tv_off",
            "success_volume",
            "error_volume",
            "success_youtube_open",
            "error_youtube_open",
            "success_youtube_search",
            "error_youtube_search",
            "success_home",
            "error_home",
            "success_pause",
            "error_pause",
            "success_resume",
            "error_resume",
        ];
        for key in feedback_fields {
            let field = fields.iter().find(|f| f["key"] == key).expect(key);
            assert_eq!(field["type"], "text", "{key}");
            assert!(
                field["hint"]
                    .as_str()
                    .is_some_and(|hint| hint.contains("Пустое поле"))
            );
        }
        assert_eq!(
            fields.iter().find(|f| f["key"] == "success_tv_on").unwrap()["default"],
            ""
        );
        assert_eq!(
            fields
                .iter()
                .find(|f| f["key"] == "success_tv_off")
                .unwrap()["default"],
            ""
        );
    }
}
