//! What the power keeper and the time and language keeper have in common:
//! how they refuse a request, how they list parts in a sentence and when
//! they decide that something keeps changing their settings back.

use std::borrow::Borrow;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

use syspilot_proto::message::{ErrorCode, ServiceError};

/// Restores within [`CONTEST_WINDOW`] after which the settings are held back.
pub const CONTEST_THRESHOLD: usize = 3;
/// Window in which restores are counted.
const CONTEST_WINDOW: Duration = Duration::from_secs(60);

/// A request the service won't carry out, with the words to tell the user.
pub fn refused(code: ErrorCode, message: impl Into<String>) -> ServiceError {
    ServiceError { code, message: message.into() }
}

/// The parts as a list in a sentence: "a", "a and b", "a, b and c".
pub fn join_words<S: Borrow<str>>(parts: &[S]) -> String {
    match parts {
        [] => String::new(),
        [only] => only.borrow().to_owned(),
        [first @ .., last] => format!("{} and {}", first.join(", "), last.borrow()),
    }
}

/// When the settings were put back after something else changed them,
/// within the window.
#[derive(Debug, Default)]
pub struct Restores(VecDeque<Instant>);

impl Restores {
    /// Forgets every restore: a fresh start for keeping the settings.
    pub fn clear(&mut self) {
        self.0.clear();
    }

    /// Counts a restore at `now` that something else made necessary, after
    /// dropping those older than the window. `true` when that makes
    /// [`CONTEST_THRESHOLD`] of them: the settings are being fought over and
    /// are to be held back.
    pub fn count(&mut self, now: Instant) -> bool {
        while self.0.front().is_some_and(|at| now.duration_since(*at) > CONTEST_WINDOW) {
            self.0.pop_front();
        }
        self.0.push_back(now);
        self.0.len() >= CONTEST_THRESHOLD
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_are_joined_as_a_list_in_a_sentence() {
        let none: [&str; 0] = [];
        assert_eq!(join_words(&none), "");
        assert_eq!(join_words(&["a"]), "a");
        assert_eq!(join_words(&["a", "b"]), "a and b");
        assert_eq!(join_words(&["a", "b", "c"]), "a, b and c");
        // Owned parts, as the power keeper builds them.
        let owned = ["a".to_owned(), "b".to_owned(), "c".to_owned()];
        assert_eq!(join_words(&owned), "a, b and c");
    }

    #[test]
    fn a_refusal_carries_its_code_and_message() {
        let error = refused(ErrorCode::Invalid, "no");
        assert_eq!(
            (error.code, error.message.as_str()),
            (ErrorCode::Invalid, "no"),
            "(refusal): expected the code and message given"
        );
    }

    #[test]
    fn restores_make_a_contest_at_the_threshold_within_the_window() {
        let start = Instant::now();
        let mut restores = Restores::default();
        let contested: Vec<bool> = (0..CONTEST_THRESHOLD as u64)
            .map(|second| restores.count(start + Duration::from_secs(second)))
            .collect();
        let expected: Vec<bool> = (1..=CONTEST_THRESHOLD).map(|n| n == CONTEST_THRESHOLD).collect();
        assert_eq!(
            contested, expected,
            "(restores a second apart): expected a contest only at restore {CONTEST_THRESHOLD}"
        );
    }

    #[test]
    fn restores_more_than_a_window_apart_are_not_a_contest() {
        let start = Instant::now();
        let mut restores = Restores::default();
        for minute in 0..2 * CONTEST_THRESHOLD as u64 {
            let at = start + (CONTEST_WINDOW + Duration::from_secs(1)) * minute as u32;
            assert!(
                !restores.count(at),
                "(restore {minute}, a window and a second after the last): expected no contest"
            );
        }
    }

    #[test]
    fn clearing_starts_the_count_again() {
        let start = Instant::now();
        let mut restores = Restores::default();
        for _ in 1..CONTEST_THRESHOLD {
            restores.count(start);
        }
        restores.clear();
        assert!(!restores.count(start), "(first restore after a clear): expected no contest");
    }
}
