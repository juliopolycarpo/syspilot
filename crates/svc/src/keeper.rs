//! What the keepers of the power, time and language and memory management
//! settings have in common: how they refuse a request, what they say in the
//! history, and when they decide that something keeps changing their settings
//! back.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use syspilot_engine::os::{OsError, OsErrorKind};
use syspilot_proto::message::{
    ErrorCode, HistoryKind, HistoryNote, Refusal, RefusalReason, WindowsAction,
};

/// Restores within [`CONTEST_WINDOW`] after which the settings are held back.
pub const CONTEST_THRESHOLD: usize = 3;
/// Window in which restores are counted.
const CONTEST_WINDOW: Duration = Duration::from_secs(60);

/// A request the service won't carry out, with why.
pub fn refused(code: ErrorCode, reason: RefusalReason) -> Refusal {
    Refusal::new(code, reason)
}

/// The code of a refusal that Windows' `error` is the reason for.
pub fn refusal_code(error: &OsError) -> ErrorCode {
    match error.kind {
        OsErrorKind::NotFound => ErrorCode::NotFound,
        _ => ErrorCode::Failed,
    }
}

/// The refusal for Windows not doing `action`: what did not happen, then
/// Windows' own reason.
pub fn windows_did_not(action: WindowsAction, error: &OsError) -> Refusal {
    let reason = RefusalReason::WindowsDidNot { action, error: error.system_error() };
    refused(refusal_code(error), reason)
}

/// One line for the History page: something a keeper did on its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeeperEvent {
    /// What kind of line it is, which picks its badge.
    pub kind: HistoryKind,
    /// What happened.
    pub note: HistoryNote,
}

impl KeeperEvent {
    /// The line in English, as the history writes it.
    #[cfg(test)]
    pub fn text(&self) -> String {
        syspilot_proto::message::HistoryEvent {
            unix_secs: 0,
            id: String::new(),
            kind: self.kind,
            detail: String::new(),
            note: Some(self.note.clone()),
        }
        .text()
    }
}

/// When the settings were put back after something else made a change,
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
    fn a_refusal_carries_its_code_and_reason() {
        let error = refused(ErrorCode::Invalid, RefusalReason::PlanInUse);
        assert_eq!(
            (error.code, error.reason),
            (ErrorCode::Invalid, RefusalReason::PlanInUse),
            "(refusal): expected the code and reason given"
        );
    }

    #[test]
    fn what_windows_did_not_do_is_refused_with_its_reason() {
        for (kind, code) in [
            (OsErrorKind::NotFound, ErrorCode::NotFound),
            (OsErrorKind::AccessDenied, ErrorCode::Failed),
        ] {
            let error = OsError::new(kind, "set it", 5);
            let refusal = windows_did_not(WindowsAction::SetAutoTimeZone(true), &error);
            let reason = RefusalReason::WindowsDidNot {
                action: WindowsAction::SetAutoTimeZone(true),
                error: error.system_error(),
            };
            assert_eq!(refusal, Refusal::new(code, reason), "({kind:?})");
        }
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
