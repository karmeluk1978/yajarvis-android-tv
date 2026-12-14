//! Команды телевизору по правилу «фраза содержит текст». Фразы задаются в настройках,
//! по одной на строку. Всё, что не совпало, остаётся Алисе.

use jarvis_plugin_sdk::Value;

#[derive(Debug, PartialEq)]
pub enum Command {
    Volume(u64),
    OpenYoutube,
    SearchYoutube(String),
    Home,
    PlayPause,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Volume,
    OpenYoutube,
    SearchYoutube,
    Home,
    PlayPause,
}

/// Ключ настройки и фразы по умолчанию. Те же значения записаны в plugin.json.
const RULES: [(Kind, &str, &str); 5] = [
    (
        Kind::Volume,
        "phrases_volume",
        "громкость телевизора\nгромкость на телевизоре\nгромкость тв\nзвук телевизора\nзвук на телевизоре",
    ),
    (
        Kind::OpenYoutube,
        "phrases_youtube_open",
        "открой ютуб\nвключи ютуб\nзапусти ютуб",
    ),
    (
        Kind::SearchYoutube,
        "phrases_youtube_search",
        "найди на ютубе\nнайди в ютубе\nпоищи на ютубе\nвключи на ютубе\nпокажи на ютубе",
    ),
    (
        Kind::Home,
        "phrases_home",
        "телевизор домой\nглавный экран телевизора\nдомой на телевизоре",
    ),
    (
        Kind::PlayPause,
        "phrases_play_pause",
        "пауза на телевизоре\nпауза телевизора\nпродолжи на телевизоре",
    ),
];

/// Приводит речь и настройки к одному виду: регистр, «ё», знаки, написание ютуба.
fn normalize(text: &str) -> String {
    let text = text.to_lowercase().replace('ё', "е");
    let words: Vec<&str> = text
        .split(|c: char| c.is_whitespace() || ",.!?:;«»\"".contains(c))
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

/// Текст после совпавшей фразы. Фраза должна начинаться с начала слова,
/// окончание последнего слова свободно: «телевизор» совпадает с «телевизора».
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
        Kind::Volume => number(tail).or_else(|| number(phrase)).map(Command::Volume),
        Kind::OpenYoutube => Some(Command::OpenYoutube),
        Kind::Home => Some(Command::Home),
        Kind::PlayPause => Some(Command::PlayPause),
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
            (!query.is_empty()).then(|| Command::SearchYoutube(query.to_owned()))
        }
    }
}

/// Если подходят несколько фраз, побеждает самая длинная.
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
    fn default_phrases() {
        let none = json!({});
        let p = |text| parse(text, &none);
        assert_eq!(p("Громкость телевизора 20"), Some(Volume(20)));
        assert_eq!(p("звук на телевизоре двадцать пять"), Some(Volume(25)));
        assert_eq!(p("Открой YouTube"), Some(OpenYoutube));
        assert_eq!(p("включи ютуб на телевизоре"), Some(OpenYoutube));
        assert_eq!(
            p("найди на ютубе рецепт борща на телевизоре"),
            Some(SearchYoutube("рецепт борща".into()))
        );
        assert_eq!(p("пауза на телевизоре"), Some(PlayPause));
        assert_eq!(p("телевизор домой"), Some(Home));
        for text in [
            "который час",
            "громкость 5",
            "пауза",
            "громкость телевизора 150",
            "найди на ютубе",
            "что такое ютуб",
            "",
        ] {
            assert_eq!(p(text), None, "{text}");
        }
    }

    #[test]
    fn own_phrases_replace_defaults() {
        let own = json!({
            "phrases_volume": "Телик на\n\n  сделай тише до  ",
            "phrases_youtube_search": "хочу посмотреть",
            "phrases_youtube_open": "мультики",
            "phrases_home": "",
        });
        let p = |text| parse(text, &own);
        assert_eq!(p("телик на 30"), Some(Volume(30)));
        assert_eq!(
            p("Алиса, сделай тише до десяти"),
            None,
            "склонения чисел не разбираем"
        );
        assert_eq!(p("сделай тише до 10"), Some(Volume(10)));
        assert_eq!(p("поставь мультики"), Some(OpenYoutube));
        assert_eq!(
            p("хочу посмотреть мультики про котов"),
            Some(SearchYoutube("мультики про котов".into())),
            "длинная фраза важнее короткой"
        );
        assert_eq!(
            p("громкость телевизора 20"),
            None,
            "список по умолчанию заменён"
        );
        assert_eq!(p("телевизор домой"), None, "пустое поле отключает команду");
        assert_eq!(p("супермультики"), None, "только с начала слова");
    }

    #[test]
    fn manifest_has_same_defaults() {
        let manifest: Value = serde_json::from_str(include_str!("../plugin.json")).unwrap();
        let fields = manifest["settings"].as_array().unwrap();
        for (_, key, default) in RULES {
            let field = fields.iter().find(|f| f["key"] == key).expect(key);
            assert_eq!(field["type"], "textarea");
            assert_eq!(field["default"], default, "{key}");
        }
    }
}
