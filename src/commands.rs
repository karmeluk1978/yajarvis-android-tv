//! Какие фразы Алисы относятся к телевизору. Всё остальное остаётся Алисе.

#[derive(Debug, PartialEq)]
pub enum Command {
    Volume(u64),
    OpenYoutube,
    SearchYoutube(String),
    Home,
    PlayPause,
}

fn number(words: &[&str]) -> Option<u64> {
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
    let mut found = None;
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
        found = Some(value);
        break;
    }
    found.filter(|n| *n <= 100)
}

fn is_tv(word: &str) -> bool {
    word == "тв" || word.starts_with("телевизор") || word.starts_with("телик")
}

fn is_youtube(word: &str) -> bool {
    word.starts_with("ютуб") || word.starts_with("youtube")
}

pub fn parse(phrase: &str) -> Option<Command> {
    let phrase = phrase
        .to_lowercase()
        .replace('ё', "е")
        .replace("ю туб", "ютуб");
    let mut words: Vec<&str> = phrase
        .split(|c: char| c.is_whitespace() || ",.!?:;«»\"".contains(c))
        .filter(|w| !w.is_empty())
        .collect();
    if words.first() == Some(&"алиса") {
        words.remove(0);
    }
    let verb = *words.first()?;
    let has_tv = words.iter().any(|w| is_tv(w));

    if let Some(at) = words.iter().position(|w| is_youtube(w)) {
        let search = matches!(verb, "найди" | "найти" | "поищи" | "включи" | "покажи");
        let query: Vec<&str> = words
            .iter()
            .enumerate()
            .skip(1)
            .filter(|(i, w)| {
                *i != at
                    && !is_tv(w)
                    // предлоги перед «ютуб» и «телевизор» в запрос не входят
                    && !(matches!(**w, "на" | "в")
                        && words.get(i + 1).is_some_and(|n| is_tv(n) || is_youtube(n)))
            })
            .map(|(_, w)| *w)
            .collect();
        if query.is_empty() {
            let open = matches!(verb, "открой" | "открыть" | "включи" | "запусти");
            return open.then_some(Command::OpenYoutube);
        }
        return search.then(|| Command::SearchYoutube(query.join(" ")));
    }

    // Без слова «телевизор» громкость и паузу не трогаем: это команды самой колонке.
    if !has_tv {
        return None;
    }
    if words
        .iter()
        .any(|w| w.starts_with("громкост") || w.starts_with("звук"))
    {
        return number(&words).map(Command::Volume);
    }
    if words
        .iter()
        .any(|w| matches!(*w, "пауза" | "паузу" | "продолжи"))
    {
        return Some(Command::PlayPause);
    }
    if words
        .iter()
        .any(|w| *w == "домой" || w.starts_with("главн"))
    {
        return Some(Command::Home);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{Command::*, parse};

    #[test]
    fn tv_commands() {
        assert_eq!(parse("Громкость телевизора 20"), Some(Volume(20)));
        assert_eq!(
            parse("сделай звук на телевизоре двадцать пять"),
            Some(Volume(25))
        );
        assert_eq!(parse("громкость тв сто"), Some(Volume(100)));
        assert_eq!(parse("Открой YouTube"), Some(OpenYoutube));
        assert_eq!(parse("включи ютуб на телевизоре"), Some(OpenYoutube));
        assert_eq!(
            parse("найди на ютубе рецепт борща"),
            Some(SearchYoutube("рецепт борща".into()))
        );
        assert_eq!(
            parse("включи на ютюб лофи на телевизоре"),
            None,
            "неизвестное написание не угадываем"
        );
        assert_eq!(parse("пауза на телевизоре"), Some(PlayPause));
        assert_eq!(parse("телевизор домой"), Some(Home));
    }

    #[test]
    fn leaves_the_rest_to_alice() {
        for phrase in [
            "который час",
            "громкость 5",
            "пауза",
            "громкость телевизора 150",
            "что такое ютуб",
            "включи телевизор",
            "",
        ] {
            assert_eq!(parse(phrase), None, "{phrase}");
        }
    }
}
