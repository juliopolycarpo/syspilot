//! Shared formatting helpers whose grammar differs between languages:
//! durations, relative times and counts.

use crate::Language;

/// `2 d 4 h`, `2 h 5 min`, `41 s`: the two most significant units.
pub fn duration(seconds: u64) -> String {
    let (days, hours, minutes) = (seconds / 86_400, seconds / 3600 % 24, seconds / 60 % 60);
    match (days, hours, minutes) {
        (0, 0, 0) => format!("{seconds} s"),
        (0, 0, _) => format!("{minutes} min"),
        (0, _, 0) => format!("{hours} h"),
        (0, _, _) => format!("{hours} h {minutes} min"),
        (_, 0, _) => format!("{days} d"),
        _ => format!("{days} d {hours} h"),
    }
}

/// Standalone relative time, capitalized (`Just now`, `41 s ago` / `Agora
/// mesmo`, `Há 41 s`).
pub fn ago(language: Language, now_unix: u64, then_unix: u64) -> String {
    match (language, now_unix.saturating_sub(then_unix)) {
        (Language::English, 0) => "Just now".to_owned(),
        (Language::English, seconds) => format!("{} ago", duration(seconds)),
        (Language::PortugueseBrazil, 0) => "Agora mesmo".to_owned(),
        (Language::PortugueseBrazil, seconds) => format!("Há {}", duration(seconds)),
    }
}

/// Sentence stating SysPilot is up to date and when it last checked.
pub fn up_to_date_checked(language: Language, now_unix: u64, checked_unix: u64) -> String {
    let elapsed = now_unix.saturating_sub(checked_unix);
    match language {
        Language::English => {
            let ago = match elapsed {
                0..60 => "just now".to_owned(),
                seconds => format!("{} ago", duration(seconds)),
            };
            format!("SysPilot is up to date. Last checked {ago}.")
        }
        Language::PortugueseBrazil => {
            let ago = match elapsed {
                0..60 => "agora mesmo".to_owned(),
                seconds => format!("há {}", duration(seconds)),
            };
            format!("O SysPilot está atualizado. Última verificação {ago}.")
        }
    }
}

/// Sentence for a tweak that drifted and was put back `count` times.
pub fn restored_times(language: Language, count: u32) -> String {
    match language {
        Language::English => {
            let times = if count == 1 { "once".to_owned() } else { format!("{count} times") };
            format!("Something changed it and SysPilot put it back {times}.")
        }
        Language::PortugueseBrazil => {
            let times = if count == 1 { "uma vez".to_owned() } else { format!("{count} vezes") };
            format!("Algo mudou essa configuração e o SysPilot restaurou {times}.")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duration_keeps_the_two_most_significant_units() {
        assert_eq!(duration(0), "0 s");
        assert_eq!(duration(41), "41 s");
        assert_eq!(duration(300), "5 min");
        assert_eq!(duration(7200), "2 h");
        assert_eq!(duration(7500), "2 h 5 min");
        assert_eq!(duration(86_400), "1 d");
        assert_eq!(duration(86_400 * 2 + 3600 * 4), "2 d 4 h");
    }

    #[test]
    fn ago_formats_both_languages() {
        assert_eq!(ago(Language::English, 1000, 1000), "Just now");
        assert_eq!(ago(Language::English, 1000, 1003), "Just now");
        assert_eq!(ago(Language::English, 1000, 959), "41 s ago");
        assert_eq!(ago(Language::English, 100_000, 100_000 - 7500), "2 h 5 min ago");

        assert_eq!(ago(Language::PortugueseBrazil, 1000, 1000), "Agora mesmo");
        assert_eq!(ago(Language::PortugueseBrazil, 1000, 959), "Há 41 s");
        assert_eq!(ago(Language::PortugueseBrazil, 100_000, 100_000 - 7500), "Há 2 h 5 min");
    }

    #[test]
    fn up_to_date_checked_handles_recent_and_older_checks() {
        assert_eq!(
            up_to_date_checked(Language::English, 1000, 970),
            "SysPilot is up to date. Last checked just now."
        );
        assert_eq!(
            up_to_date_checked(Language::English, 100_000, 100_000 - 10_800),
            "SysPilot is up to date. Last checked 3 h ago."
        );
        assert_eq!(
            up_to_date_checked(Language::PortugueseBrazil, 1000, 970),
            "O SysPilot está atualizado. Última verificação agora mesmo."
        );
        assert_eq!(
            up_to_date_checked(Language::PortugueseBrazil, 100_000, 100_000 - 10_800),
            "O SysPilot está atualizado. Última verificação há 3 h."
        );
    }

    #[test]
    fn restored_times_uses_singular_and_plural_in_both_languages() {
        assert_eq!(
            restored_times(Language::English, 1),
            "Something changed it and SysPilot put it back once."
        );
        assert_eq!(
            restored_times(Language::English, 4),
            "Something changed it and SysPilot put it back 4 times."
        );
        assert_eq!(
            restored_times(Language::PortugueseBrazil, 1),
            "Algo mudou essa configuração e o SysPilot restaurou uma vez."
        );
        assert_eq!(
            restored_times(Language::PortugueseBrazil, 4),
            "Algo mudou essa configuração e o SysPilot restaurou 4 vezes."
        );
    }
}
