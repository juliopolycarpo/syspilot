//! The scripted answers the fakes of the `os` tests replay.

use std::collections::VecDeque;

/// Replays its entries in order, then repeats the last one forever. A fake
/// that must fail on some read holds `Option` entries, with `None` as the
/// failed read.
#[derive(Debug)]
pub(crate) struct Script<T: Clone>(VecDeque<T>);

impl<T: Clone> Script<T> {
    /// A script of `entries`, which must not be empty.
    pub(crate) fn new(entries: impl IntoIterator<Item = T>) -> Self {
        Self(entries.into_iter().collect())
    }

    /// The next entry; the last one again once the script is used up.
    pub(crate) fn next(&mut self) -> T {
        let entry = if self.0.len() > 1 { self.0.pop_front() } else { self.0.front().cloned() };
        entry.expect("(script): expected at least one entry | received: none")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_script_replays_its_entries_then_repeats_the_last() {
        let mut script = Script::new([Some(1), None, Some(3)]);
        let received: Vec<_> = (0..5).map(|_| script.next()).collect();
        assert_eq!(received, [Some(1), None, Some(3), Some(3), Some(3)]);
    }

    #[test]
    fn a_script_of_one_entry_repeats_it() {
        let mut script = Script::new(["only".to_owned()]);
        assert_eq!((script.next(), script.next()), ("only".to_owned(), "only".to_owned()));
    }

    #[test]
    #[should_panic(expected = "(script): expected at least one entry | received: none")]
    fn an_empty_script_names_what_is_missing() {
        Script::<u8>::new([]).next();
    }
}
