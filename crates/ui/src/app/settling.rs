//! When a switch the user flipped may go back to what the service reports.
//!
//! A flip stands in [`App::pending`](super::App::pending) from the click to
//! the moment a load shows what the service did. Two things can make that
//! load too early: it was started before the service applied the request (a
//! change made just before kept it running), or another request for the same
//! switch is still out (a switch flipped on and then off). Either way the
//! switch would show its old position for one load, then move again.
//! [`Settling`] holds a flip until a load that began after the last answer
//! for its switch has finished.

use std::collections::HashMap;

/// The requests that switches wait on, and which loads can release them.
#[derive(Debug, Default)]
pub(super) struct Settling {
    /// Requests sent and not answered yet, by the switch's key.
    in_flight: HashMap<String, u32>,
    /// The switches whose last request the service took and no load has
    /// shown yet, each with the number of that answer.
    answered: HashMap<String, u64>,
    /// How many answers have taken the service's yes so far.
    answers: u64,
    /// The value of [`Self::answers`] when the load that is running (or ran
    /// last) started: its result includes the requests answered by then and
    /// may not include any later one.
    seen_by_load: u64,
}

impl Settling {
    /// A request went out for the switch under `key`.
    pub(super) fn sent(&mut self, key: &str) {
        *self.in_flight.entry(key.to_owned()).or_default() += 1;
    }

    /// Whether a request for `key` is out: sent and not answered yet.
    pub(super) fn is_out(&self, key: &str) -> bool {
        self.in_flight.contains_key(key)
    }

    /// Whether `key` has nothing left to wait for: no request for it is out,
    /// and the last one the service took has been shown by a load. What a
    /// request builds on the reported state (an edit of a list, from the list
    /// as last read) must not be sent before then: the report would still
    /// lack the answer's effect.
    pub(super) fn is_settled(&self, key: &str) -> bool {
        !self.in_flight.contains_key(key) && !self.answered.contains_key(key)
    }

    /// The request for `key` was answered, `accepted` or not. A refusal puts
    /// the switch back, unless another request for it is still out: that one
    /// decides where the switch ends up.
    pub(super) fn answered(
        &mut self,
        key: &str,
        accepted: bool,
        pending: &mut HashMap<String, bool>,
    ) {
        // An answer for a request nobody sent counts for nothing: a
        // refusal would clear a flip no request carries, and a yes would
        // have a load release it.
        let Some(count) = self.in_flight.get_mut(key) else { return };
        *count -= 1;
        let left = *count;
        if left == 0 {
            self.in_flight.remove(key);
        }
        if accepted {
            self.answers += 1;
            self.answered.insert(key.to_owned(), self.answers);
        } else if left == 0 {
            self.answered.remove(key);
            pending.remove(key);
        }
    }

    /// A load started: it will show the requests answered so far.
    pub(super) fn load_started(&mut self) {
        self.seen_by_load = self.answers;
    }

    /// The load finished and showed what the service has: the switches
    /// whose requests were all answered before it started go back to what
    /// it reports. The rest wait for the next load.
    ///
    /// `held` is the switch whose flip a confirmation dialog has open: its
    /// choice is in `pending` but no request carries it yet, so no answer
    /// covers it. An older answer for it is dropped, not shown: the load
    /// would clear the flip and leave the switch off under a dialog that
    /// asks to turn it on.
    pub(super) fn load_finished(
        &mut self,
        pending: &mut HashMap<String, bool>,
        held: Option<&str>,
    ) {
        let seen = self.seen_by_load;
        let in_flight = &self.in_flight;
        self.answered.retain(|key, answer| {
            if held == Some(key.as_str()) {
                return false;
            }
            let shown = *answer <= seen && !in_flight.contains_key(key);
            if shown {
                pending.remove(key);
            }
            !shown
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A switch flipped to `on`, request sent: the click, as the app does it.
    fn flip(settling: &mut Settling, pending: &mut HashMap<String, bool>, key: &str, on: bool) {
        pending.insert(key.to_owned(), on);
        settling.sent(key);
    }

    #[test]
    fn a_switch_goes_back_to_the_report_once_a_load_after_its_answer_has_finished() {
        let (mut settling, mut pending) = (Settling::default(), HashMap::new());
        flip(&mut settling, &mut pending, "a", true);
        settling.answered("a", true, &mut pending);
        settling.load_started();
        assert_eq!(
            pending.get("a"),
            Some(&true),
            "(load running): expected the flip to stand | received: {pending:?}"
        );
        settling.load_finished(&mut pending, None);
        assert!(
            pending.is_empty(),
            "(load done): expected the flip released | received: {pending:?}"
        );
    }

    #[test]
    fn a_load_that_started_before_an_answer_does_not_release_that_switch() {
        // Flip A, then B. A's answer starts load 1, which reads the states
        // before B is applied. B's answer comes while load 1 runs.
        let (mut settling, mut pending) = (Settling::default(), HashMap::new());
        flip(&mut settling, &mut pending, "a", true);
        flip(&mut settling, &mut pending, "b", true);
        settling.answered("a", true, &mut pending);
        settling.load_started();
        settling.answered("b", true, &mut pending);

        settling.load_finished(&mut pending, None);
        assert_eq!(
            pending,
            HashMap::from([("b".to_owned(), true)]),
            "(load 1 done, B answered while it ran): expected only A released | received: {pending:?}"
        );

        settling.load_started();
        settling.load_finished(&mut pending, None);
        assert!(pending.is_empty(), "(load 2 done): expected B released | received: {pending:?}");
    }

    #[test]
    fn a_switch_flipped_on_and_off_waits_for_both_answers() {
        let (mut settling, mut pending) = (Settling::default(), HashMap::new());
        flip(&mut settling, &mut pending, "a", true);
        flip(&mut settling, &mut pending, "a", false);
        settling.answered("a", true, &mut pending);
        settling.load_started();
        settling.load_finished(&mut pending, None);
        assert_eq!(
            pending,
            HashMap::from([("a".to_owned(), false)]),
            "(on answered, off still out): expected the switch to stay off | received: {pending:?}"
        );

        settling.answered("a", true, &mut pending);
        settling.load_started();
        settling.load_finished(&mut pending, None);
        assert!(
            pending.is_empty(),
            "(both answered, loaded): expected released | received: {pending:?}"
        );
    }

    #[test]
    fn a_second_answer_that_arrives_during_a_load_is_not_covered_by_it() {
        // The same switch, one request answered before the load started and
        // a second answered while it runs: the load may show the first only.
        let (mut settling, mut pending) = (Settling::default(), HashMap::new());
        flip(&mut settling, &mut pending, "a", true);
        flip(&mut settling, &mut pending, "a", false);
        settling.answered("a", true, &mut pending);
        settling.load_started();
        settling.answered("a", true, &mut pending);
        settling.load_finished(&mut pending, None);
        assert_eq!(
            pending,
            HashMap::from([("a".to_owned(), false)]),
            "(second answer during the load): expected the switch held for the next load | received: {pending:?}"
        );
    }

    #[test]
    fn a_refusal_puts_the_switch_back_unless_another_request_for_it_is_out() {
        let (mut settling, mut pending) = (Settling::default(), HashMap::new());
        flip(&mut settling, &mut pending, "a", true);
        settling.answered("a", false, &mut pending);
        assert!(
            pending.is_empty(),
            "(only request refused): expected the flip undone | received: {pending:?}"
        );

        flip(&mut settling, &mut pending, "a", true);
        flip(&mut settling, &mut pending, "a", false);
        settling.answered("a", false, &mut pending);
        assert_eq!(
            pending,
            HashMap::from([("a".to_owned(), false)]),
            "(first refused, second out): expected the second's choice to stand | received: {pending:?}"
        );
        settling.answered("a", false, &mut pending);
        assert!(
            pending.is_empty(),
            "(both refused): expected the flip undone | received: {pending:?}"
        );
    }

    #[test]
    fn a_refused_request_leaves_nothing_to_release_later() {
        // Without this, a stale entry would release a later flip of the same
        // switch while its dialog was still open.
        let (mut settling, mut pending) = (Settling::default(), HashMap::new());
        flip(&mut settling, &mut pending, "a", true);
        settling.answered("a", true, &mut pending);
        flip(&mut settling, &mut pending, "a", false);
        settling.answered("a", false, &mut pending);
        pending.insert("a".to_owned(), true);
        settling.load_started();
        settling.load_finished(&mut pending, None);
        assert_eq!(
            pending,
            HashMap::from([("a".to_owned(), true)]),
            "(flip made after a refusal, no request out): expected it to stand | received: {pending:?}"
        );
    }

    #[test]
    fn a_load_does_not_release_a_flip_a_dialog_holds() {
        // Tweak `a` was turned off and answered, and a load started. During
        // it `a` was flipped on: that weakens security, so a dialog asks and
        // nothing is sent. The load must leave the flip standing.
        let (mut settling, mut pending) = (Settling::default(), HashMap::new());
        flip(&mut settling, &mut pending, "a", false);
        settling.answered("a", true, &mut pending);
        settling.load_started();
        pending.insert("a".to_owned(), true);

        settling.load_finished(&mut pending, Some("a"));
        assert_eq!(
            pending,
            HashMap::from([("a".to_owned(), true)]),
            "(load done while a dialog holds the flip): expected the flip to stand | received: {pending:?}"
        );
    }

    #[test]
    fn an_answer_that_comes_while_a_dialog_holds_the_flip_does_not_release_it_either() {
        // The off request is still out when the flip on opens the dialog; it
        // is answered, and the next load finishes with the dialog still open.
        let (mut settling, mut pending) = (Settling::default(), HashMap::new());
        flip(&mut settling, &mut pending, "a", false);
        pending.insert("a".to_owned(), true);
        settling.answered("a", true, &mut pending);
        settling.load_started();
        settling.load_finished(&mut pending, Some("a"));
        assert_eq!(
            pending,
            HashMap::from([("a".to_owned(), true)]),
            "(off answered under the dialog): expected the flip to stand | received: {pending:?}"
        );

        // The user agrees: the request goes out and its answer releases the
        // switch once a load has shown it.
        settling.sent("a");
        settling.answered("a", true, &mut pending);
        settling.load_started();
        settling.load_finished(&mut pending, None);
        assert!(
            pending.is_empty(),
            "(agreed, answered, loaded): expected released | received: {pending:?}"
        );
    }

    #[test]
    fn a_dialog_holds_only_its_own_switch() {
        let (mut settling, mut pending) = (Settling::default(), HashMap::new());
        flip(&mut settling, &mut pending, "a", true);
        flip(&mut settling, &mut pending, "b", true);
        settling.answered("a", true, &mut pending);
        settling.answered("b", true, &mut pending);
        settling.load_started();
        settling.load_finished(&mut pending, Some("b"));
        assert_eq!(
            pending,
            HashMap::from([("b".to_owned(), true)]),
            "(dialog holds b): expected a released and b held | received: {pending:?}"
        );
    }

    #[test]
    fn a_request_is_out_from_its_sending_until_its_answer() {
        let (mut settling, mut pending) = (Settling::default(), HashMap::new());
        let out = |settling: &Settling| settling.is_out("interval");
        assert!(!out(&settling), "(nothing sent): expected no request out | received: out");
        settling.sent("interval");
        assert!(out(&settling), "(sent): expected a request out | received: none out");
        settling.answered("interval", true, &mut pending);
        assert!(!out(&settling), "(answered): expected no request out | received: out");
    }

    #[test]
    fn a_key_is_settled_once_its_answer_has_been_shown_by_a_load() {
        let (mut settling, mut pending) = (Settling::default(), HashMap::new());
        let settled = |settling: &Settling| settling.is_settled("languages");
        assert!(settled(&settling), "(nothing sent): expected settled | received: waiting");

        settling.sent("languages");
        assert!(!settled(&settling), "(sent): expected waiting | received: settled");

        // A load that began before the answer may not show it.
        settling.load_started();
        settling.answered("languages", true, &mut pending);
        assert!(
            !settled(&settling),
            "(answered, no load yet): expected waiting | received: settled"
        );
        settling.load_finished(&mut pending, None);
        assert!(
            !settled(&settling),
            "(load that started before the answer finished): expected waiting | received: settled"
        );

        settling.load_started();
        settling.load_finished(&mut pending, None);
        assert!(
            settled(&settling),
            "(load after the answer finished): expected settled | received: waiting"
        );
    }

    #[test]
    fn a_refused_key_is_settled_at_once() {
        let (mut settling, mut pending) = (Settling::default(), HashMap::new());
        settling.sent("languages");
        settling.answered("languages", false, &mut pending);
        assert!(
            settling.is_settled("languages"),
            "(refused): expected settled, nothing changed to wait for | received: waiting"
        );
    }

    #[test]
    fn a_refusal_under_a_key_no_switch_shows_changes_nothing_else() {
        // The logging interval is counted under a key of its own: refused,
        // it must not touch the logging switch's pending flip.
        let (mut settling, mut pending) = (Settling::default(), HashMap::new());
        pending.insert("switch".to_owned(), true);
        settling.sent("interval");
        settling.answered("interval", false, &mut pending);
        assert_eq!(
            pending,
            HashMap::from([("switch".to_owned(), true)]),
            "(interval refused): expected the switch's flip to stand | received: {pending:?}"
        );
        assert!(
            !settling.is_out("interval"),
            "(interval refused): expected no request out | received: out"
        );
    }

    #[test]
    fn an_answer_nobody_sent_is_ignored() {
        // A flip no request carries yet (a dialog is open, say) must survive
        // an answer for a request nobody sent, and the load that follows it.
        let (mut settling, mut pending) = (Settling::default(), HashMap::new());
        pending.insert("a".to_owned(), true);
        settling.answered("a", false, &mut pending);
        assert_eq!(
            pending,
            HashMap::from([("a".to_owned(), true)]),
            "(stray refusal): expected the flip to stand | received: {pending:?}"
        );
        settling.answered("a", true, &mut pending);
        settling.load_started();
        settling.load_finished(&mut pending, None);
        assert_eq!(
            pending,
            HashMap::from([("a".to_owned(), true)]),
            "(stray yes, then a load): expected the flip to stand | received: {pending:?}"
        );
    }
}
