//! Shared formatting helpers whose grammar differs between languages:
//! durations, relative times, counts and punctuation.

use std::fmt::Display;

use crate::{Language, Text};

/// A colon as `language` writes it after a word: French puts a no-break
/// space before it. Text shared by every language, such as `{label}: {text}`,
/// goes through this so that French keeps its typography.
pub fn colon(language: Language) -> &'static str {
    language.pick(Text { en: ":", pt_br: ":", es: ":", fr: "\u{a0}:" })
}

/// A semicolon as `language` writes it after a word, like [`colon`].
pub fn semicolon(language: Language) -> &'static str {
    language.pick(Text { en: ";", pt_br: ";", es: ";", fr: "\u{a0};" })
}

/// `value` as a plain percentage, `10%`, as Windows' Settings writes one;
/// French puts a no-break space before the sign.
pub fn percent(language: Language, value: impl Display) -> String {
    match language {
        Language::French => format!("{value}\u{a0}%"),
        Language::English | Language::PortugueseBrazil | Language::Spanish => {
            format!("{value}%")
        }
    }
}

/// `text` as a question: Spanish opens it with `¿`, French puts a no-break
/// space before the `?`.
pub fn question(language: Language, text: &str) -> String {
    match language {
        Language::English | Language::PortugueseBrazil => format!("{text}?"),
        Language::Spanish => format!("¿{text}?"),
        Language::French => format!("{text}\u{a0}?"),
    }
}

/// Whether `count` takes the singular in `language`, by the CLDR cardinal
/// rules: only 1 in English and Spanish, 0 and 1 in French and Brazilian
/// Portuguese.
pub fn is_singular(language: Language, count: u64) -> bool {
    match language {
        Language::English | Language::Spanish => count == 1,
        Language::PortugueseBrazil | Language::French => count <= 1,
    }
}

/// `2 d 4 h`, `2 h 5 min`, `41 s`: the two most significant units. French
/// writes a day `j`, for *jour*.
pub fn duration(language: Language, seconds: u64) -> String {
    let (days, hours, minutes) = (seconds / 86_400, seconds / 3600 % 24, seconds / 60 % 60);
    let day = language.pick(Text { en: "d", pt_br: "d", es: "d", fr: "j" });
    // French keeps a number with its unit: a line can't break inside "2 h".
    let space = if language == Language::French { "\u{a0}" } else { " " };
    match (days, hours, minutes) {
        (0, 0, 0) => format!("{seconds}{space}s"),
        (0, 0, _) => format!("{minutes}{space}min"),
        (0, _, 0) => format!("{hours}{space}h"),
        (0, _, _) => format!("{hours}{space}h {minutes}{space}min"),
        (_, 0, _) => format!("{days}{space}{day}"),
        _ => format!("{days}{space}{day} {hours}{space}h"),
    }
}

/// Standalone relative time, capitalized (`Just now`, `41 s ago` / `Agora
/// mesmo`, `Há 41 s`).
pub fn ago(language: Language, now_unix: u64, then_unix: u64) -> String {
    match (language, now_unix.saturating_sub(then_unix)) {
        (Language::English, 0) => "Just now".to_owned(),
        (Language::English, seconds) => format!("{} ago", duration(language, seconds)),
        (Language::PortugueseBrazil, 0) => "Agora mesmo".to_owned(),
        (Language::PortugueseBrazil, seconds) => format!("Há {}", duration(language, seconds)),
        (Language::Spanish, 0) => "Ahora mismo".to_owned(),
        (Language::Spanish, seconds) => format!("Hace {}", duration(language, seconds)),
        (Language::French, 0) => "À l'instant".to_owned(),
        (Language::French, seconds) => format!("Il y a {}", duration(language, seconds)),
    }
}

/// `elapsed` seconds as a time in the past inside a sentence (`just now`,
/// `2 h ago`), where less than a minute counts as now.
pub fn ago_in_sentence(language: Language, elapsed: u64) -> String {
    let recent = elapsed < 60;
    let duration = duration(language, elapsed);
    match language {
        Language::English if recent => "just now".to_owned(),
        Language::English => format!("{duration} ago"),
        Language::PortugueseBrazil if recent => "agora mesmo".to_owned(),
        Language::PortugueseBrazil => format!("há {duration}"),
        Language::Spanish if recent => "ahora mismo".to_owned(),
        Language::Spanish => format!("hace {duration}"),
        Language::French if recent => "à l'instant".to_owned(),
        Language::French => format!("il y a {duration}"),
    }
}

/// Sentence stating SysPilot is up to date and when it last checked.
pub fn up_to_date_checked(language: Language, now_unix: u64, checked_unix: u64) -> String {
    let ago = ago_in_sentence(language, now_unix.saturating_sub(checked_unix));
    match language {
        Language::English => format!("SysPilot is up to date. Last checked {ago}."),
        Language::PortugueseBrazil => {
            format!("O SysPilot está atualizado. Última verificação: {ago}.")
        }
        Language::Spanish => format!("SysPilot está actualizado. Última comprobación: {ago}."),
        Language::French => format!("SysPilot est à jour. Dernière vérification\u{a0}: {ago}."),
    }
}

/// `text` in the quotation marks of `language`: French uses guillemets
/// with no-break spaces inside.
pub fn quoted(language: Language, text: &str) -> String {
    match language {
        Language::French => format!("«\u{a0}{text}\u{a0}»"),
        Language::English | Language::PortugueseBrazil | Language::Spanish => {
            format!("\"{text}\"")
        }
    }
}

/// `items` joined as `language` writes a list: "a", "a and b", "a, b and
/// c", with no comma before the last.
pub fn list(language: Language, items: &[&str]) -> String {
    match items {
        [] => String::new(),
        [one] => (*one).to_owned(),
        [rest @ .., last] => format!("{} {} {last}", rest.join(", "), and_before(language, last)),
    }
}

/// The word for "and" before `next`. Spanish writes "e" before a word that
/// starts with an "i" sound ("Francia e Italia"), but not before "hie" or
/// "hia", where the sound is a "y" ("agua y hielo").
fn and_before(language: Language, next: &str) -> &'static str {
    if language != Language::Spanish {
        return language.pick(Text { en: "and", pt_br: "e", es: "y", fr: "et" });
    }
    let lower = next.trim_start().to_lowercase();
    let sound = lower.strip_prefix('h').unwrap_or(&lower);
    let i_sound = sound.starts_with(['i', 'í'])
        && !(lower.starts_with('h') && sound.chars().nth(1).is_some_and(|c| "aeoué".contains(c)));
    if i_sound { "e" } else { "y" }
}

/// Sentence for a tweak that drifted and was put back `count` times.
pub fn restored_times(language: Language, count: u32) -> String {
    let once = is_singular(language, u64::from(count));
    match language {
        Language::English => {
            let times = if once { "once".to_owned() } else { format!("{count} times") };
            format!("Something changed it and SysPilot put it back {times}.")
        }
        Language::PortugueseBrazil => {
            let times = if once { "uma vez".to_owned() } else { format!("{count} vezes") };
            format!("Algo mudou essa configuração e o SysPilot a restaurou {times}.")
        }
        Language::Spanish => {
            let times = if once { "una vez".to_owned() } else { format!("{count} veces") };
            format!("Algo cambió esta configuración y SysPilot la restauró {times}.")
        }
        Language::French => {
            let times = if once { "une fois".to_owned() } else { format!("{count}\u{a0}fois") };
            format!("Quelque chose a modifié ce paramètre et SysPilot l'a rétabli {times}.")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotation_marks_are_the_language_s_own() {
        assert_eq!(quoted(Language::English, "Balanced"), "\"Balanced\"");
        assert_eq!(quoted(Language::Spanish, "Equilibrado"), "\"Equilibrado\"");
        assert_eq!(
            quoted(Language::French, "Utilisation normale"),
            "«\u{a0}Utilisation normale\u{a0}»"
        );
    }

    #[test]
    fn a_list_joins_its_last_item_with_the_language_s_and() {
        assert_eq!(list(Language::English, &[]), "");
        assert_eq!(list(Language::French, &["a"]), "a");
        assert_eq!(list(Language::PortugueseBrazil, &["a", "b"]), "a e b");
        assert_eq!(list(Language::Spanish, &["a", "b", "c"]), "a, b y c");
        // Spanish says "e" before an "i" sound, but not before "hie".
        assert_eq!(list(Language::Spanish, &["Francia", "Italia"]), "Francia e Italia");
        assert_eq!(list(Language::Spanish, &["el tiempo", "idiomas"]), "el tiempo e idiomas");
        assert_eq!(list(Language::Spanish, &["agua", "hijos"]), "agua e hijos");
        assert_eq!(list(Language::Spanish, &["agua", "hielo"]), "agua y hielo");
        assert_eq!(list(Language::PortugueseBrazil, &["França", "Itália"]), "França e Itália");
        assert_eq!(list(Language::French, &["a", "b", "c"]), "a, b et c");
        assert_eq!(list(Language::English, &["a", "b", "c"]), "a, b and c");
    }

    #[test]
    fn duration_keeps_the_two_most_significant_units() {
        let en = Language::English;
        assert_eq!(duration(en, 0), "0 s");
        assert_eq!(duration(en, 41), "41 s");
        assert_eq!(duration(en, 300), "5 min");
        assert_eq!(duration(en, 7200), "2 h");
        assert_eq!(duration(en, 7500), "2 h 5 min");
        // French keeps each number with its unit.
        assert_eq!(duration(Language::French, 7500), "2\u{a0}h 5\u{a0}min");
        assert_eq!(duration(Language::French, 90_000), "1\u{a0}j 1\u{a0}h");
        assert_eq!(duration(en, 86_400), "1 d");
        assert_eq!(duration(en, 86_400 * 2 + 3600 * 4), "2 d 4 h");
        assert_eq!(duration(Language::French, 86_400 * 2 + 3600 * 4), "2\u{a0}j 4\u{a0}h");
        assert_eq!(duration(Language::Spanish, 86_400), "1 d");
    }

    #[test]
    fn singular_follows_each_language_rule() {
        for (language, singular) in [
            (Language::English, [false, true, false]),
            (Language::Spanish, [false, true, false]),
            (Language::PortugueseBrazil, [true, true, false]),
            (Language::French, [true, true, false]),
        ] {
            for (count, expected) in [0, 1, 2].into_iter().zip(singular) {
                assert_eq!(
                    is_singular(language, count),
                    expected,
                    "({language:?} {count}): expected singular {expected}"
                );
            }
        }
    }

    #[test]
    fn a_past_time_inside_a_sentence_is_now_for_under_a_minute() {
        for (language, now, earlier) in [
            (Language::English, "just now", "1 min ago"),
            (Language::PortugueseBrazil, "agora mesmo", "há 1 min"),
            (Language::Spanish, "ahora mismo", "hace 1 min"),
            (Language::French, "à l'instant", "il y a 1\u{a0}min"),
        ] {
            let received = [ago_in_sentence(language, 59), ago_in_sentence(language, 60)];
            assert_eq!(
                received,
                [now.to_owned(), earlier.to_owned()],
                "({language:?} 59 s and 60 s): expected now, then a minute | received: {received:?}"
            );
        }
    }

    #[test]
    fn ago_formats_every_language() {
        assert_eq!(ago(Language::English, 1000, 1000), "Just now");
        assert_eq!(ago(Language::English, 1000, 1003), "Just now");
        assert_eq!(ago(Language::English, 1000, 959), "41 s ago");
        assert_eq!(ago(Language::English, 100_000, 100_000 - 7500), "2 h 5 min ago");

        assert_eq!(ago(Language::PortugueseBrazil, 1000, 1000), "Agora mesmo");
        assert_eq!(ago(Language::PortugueseBrazil, 1000, 959), "Há 41 s");
        assert_eq!(ago(Language::PortugueseBrazil, 100_000, 100_000 - 7500), "Há 2 h 5 min");

        assert_eq!(ago(Language::Spanish, 1000, 1000), "Ahora mismo");
        assert_eq!(ago(Language::Spanish, 1000, 959), "Hace 41 s");
        assert_eq!(ago(Language::French, 1000, 1000), "À l'instant");
        assert_eq!(ago(Language::French, 200_000, 200_000 - 90_000), "Il y a 1\u{a0}j 1\u{a0}h");
    }

    #[test]
    fn up_to_date_checked_handles_recent_and_older_checks() {
        for (language, recent, older) in [
            (
                Language::English,
                "SysPilot is up to date. Last checked just now.",
                "SysPilot is up to date. Last checked 3 h ago.",
            ),
            (
                Language::PortugueseBrazil,
                "O SysPilot está atualizado. Última verificação: agora mesmo.",
                "O SysPilot está atualizado. Última verificação: há 3 h.",
            ),
            (
                Language::Spanish,
                "SysPilot está actualizado. Última comprobación: ahora mismo.",
                "SysPilot está actualizado. Última comprobación: hace 3 h.",
            ),
            (
                Language::French,
                "SysPilot est à jour. Dernière vérification\u{a0}: à l'instant.",
                "SysPilot est à jour. Dernière vérification\u{a0}: il y a 3\u{a0}h.",
            ),
        ] {
            assert_eq!(up_to_date_checked(language, 1000, 970), recent, "({language:?} recent)");
            assert_eq!(
                up_to_date_checked(language, 100_000, 100_000 - 10_800),
                older,
                "({language:?} 3 h)"
            );
        }
    }

    #[test]
    fn restored_times_uses_singular_and_plural_in_every_language() {
        for (language, once, four) in [
            (
                Language::English,
                "Something changed it and SysPilot put it back once.",
                "Something changed it and SysPilot put it back 4 times.",
            ),
            (
                Language::PortugueseBrazil,
                "Algo mudou essa configuração e o SysPilot a restaurou uma vez.",
                "Algo mudou essa configuração e o SysPilot a restaurou 4 vezes.",
            ),
            (
                Language::Spanish,
                "Algo cambió esta configuración y SysPilot la restauró una vez.",
                "Algo cambió esta configuración y SysPilot la restauró 4 veces.",
            ),
            (
                Language::French,
                "Quelque chose a modifié ce paramètre et SysPilot l'a rétabli une fois.",
                "Quelque chose a modifié ce paramètre et SysPilot l'a rétabli 4\u{a0}fois.",
            ),
        ] {
            assert_eq!(restored_times(language, 1), once, "({language:?} once)");
            assert_eq!(restored_times(language, 4), four, "({language:?} 4)");
        }
    }

    #[test]
    fn french_punctuation_takes_a_no_break_space_and_spanish_questions_open() {
        for (language, colon_mark, semicolon_mark, asked) in [
            (Language::English, ":", ";", "Show advanced settings?"),
            (Language::PortugueseBrazil, ":", ";", "Show advanced settings?"),
            (Language::Spanish, ":", ";", "¿Show advanced settings?"),
            (Language::French, "\u{a0}:", "\u{a0};", "Show advanced settings\u{a0}?"),
        ] {
            assert_eq!(colon(language), colon_mark, "({language:?} colon)");
            let expected_percent = if language == Language::French { "10\u{a0}%" } else { "10%" };
            assert_eq!(percent(language, 10), expected_percent, "({language:?} percent)");
            assert_eq!(semicolon(language), semicolon_mark, "({language:?} semicolon)");
            assert_eq!(
                question(language, "Show advanced settings"),
                asked,
                "({language:?} question)"
            );
        }
    }
}
