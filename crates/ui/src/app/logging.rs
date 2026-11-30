//! What the sensor logging controls on the Settings page decide.
//!
//! The two controls, a switch and an interval, both send the whole
//! [`LoggingConfig`]. Each request therefore has to carry the other control's
//! position as the user left it, not as the service last reported it: a
//! request built from the report would undo a change the service has not
//! answered yet.

use std::collections::HashMap;
use std::time::Instant;

use syspilot_proto::profile::LoggingConfig;

use crate::model;
use crate::pages::settings::{LOGGING_INTERVAL, LOGGING_SWITCH};

/// The logging settings as the user has them on screen: the switch where it
/// stands (see [`model::standing`]) and the interval of the draft while one is
/// being dragged or typed, otherwise `saved`.
pub(super) fn wanted_logging(
    saved: &LoggingConfig,
    pending: &HashMap<String, bool>,
    interval_draft: Option<u32>,
) -> LoggingConfig {
    LoggingConfig {
        enabled: model::standing(pending, LOGGING_SWITCH, saved.enabled),
        interval_secs: interval_draft.unwrap_or(saved.interval_secs),
        ..saved.clone()
    }
}

/// The request a flip of the logging switch to `enabled` makes. `None` when
/// the event only echoes where the switch stands, which includes a flip that
/// is still waiting for the service: a second flip back is a change, and
/// compared with the report it would look like an echo.
pub(super) fn switch_request(
    saved: &LoggingConfig,
    pending: &HashMap<String, bool>,
    interval_draft: Option<u32>,
    enabled: bool,
) -> Option<LoggingConfig> {
    let wanted = wanted_logging(saved, pending, interval_draft);
    (wanted.enabled != enabled).then_some(LoggingConfig { enabled, ..wanted })
}

/// The request a logging interval makes once it has settled on `seconds`.
/// `None` when the service already has that interval and no logging request
/// is out (`request_out`). One that is out may carry another interval and
/// would land after this one is dropped: with 5 s saved, a drag to 30 s sent
/// and a drag back to 5 s before the answer, "the service has 5 s" is no
/// reason to send nothing.
pub(super) fn interval_request(
    saved: &LoggingConfig,
    pending: &HashMap<String, bool>,
    seconds: u32,
    request_out: bool,
) -> Option<LoggingConfig> {
    (saved.interval_secs != seconds || request_out)
        .then(|| wanted_logging(saved, pending, Some(seconds)))
}

/// What ending the wait for a logging interval makes of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Settled {
    /// There was no interval to send.
    Nothing,
    /// Send this.
    Send(LoggingConfig),
    /// The interval is not sent (the service has it, or the user may not
    /// change it): the box stops showing it.
    Discard,
}

/// Ends the wait for the logging interval, whether the timer ran out or
/// couldn't start: `changed` is cleared, since left set it would keep every
/// later change from starting a timer and none would be sent. Says what to
/// do with the `draft` the user settled on; `(request_out, can_change)` are
/// whether a logging request is out and whether the user may change things.
pub(super) fn settle_interval(
    changed: &mut Option<Instant>,
    draft: Option<u32>,
    saved: &LoggingConfig,
    pending: &HashMap<String, bool>,
    (request_out, can_change): (bool, bool),
) -> Settled {
    *changed = None;
    let Some(seconds) = draft else { return Settled::Nothing };
    match interval_request(saved, pending, seconds, request_out) {
        Some(logging) if can_change => Settled::Send(logging),
        _ => Settled::Discard,
    }
}

/// The interval `draft` the box shows once the request under `entry` was
/// refused. A refused logging request (the interval's own or the switch's,
/// which carries the interval) was not saved, so the box drops its draft.
/// Any other request, a tweak or a power setting, says nothing about it: the
/// draft stays for the timer to send.
pub(super) fn draft_after_refusal(draft: Option<u32>, entry: Option<&str>) -> Option<u32> {
    match entry {
        Some(LOGGING_INTERVAL | LOGGING_SWITCH) => None,
        _ => draft,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn saved(enabled: bool, interval_secs: u32) -> LoggingConfig {
        LoggingConfig { enabled, interval_secs, ..LoggingConfig::default() }
    }

    fn flipped(on: bool) -> HashMap<String, bool> {
        HashMap::from([(LOGGING_SWITCH.to_owned(), on)])
    }

    #[test]
    fn a_flip_back_before_the_answer_is_a_change_not_an_echo() {
        // Logging is off, the user turned it on and the service has not
        // answered. Turning it off again must be sent: against the report
        // (off) it looked like an echo and was dropped, and the next draw
        // put the switch back on from the pending flip.
        let received = switch_request(&saved(false, 5), &flipped(true), None, false);
        assert_eq!(
            received,
            Some(saved(false, 5)),
            "(off again while the first flip waits): expected a request to turn logging off | received: {received:?}"
        );
    }

    #[test]
    fn a_flip_to_where_the_switch_stands_is_an_echo() {
        let echoes = [
            (
                switch_request(&saved(false, 5), &HashMap::new(), None, false),
                "off, nothing pending",
            ),
            (switch_request(&saved(true, 5), &HashMap::new(), None, true), "on, nothing pending"),
            (
                switch_request(&saved(false, 5), &flipped(true), None, true),
                "on, flip to on pending",
            ),
        ];
        for (received, case) in echoes {
            assert_eq!(received, None, "({case}): expected no request | received: {received:?}");
        }
    }

    #[test]
    fn a_flip_from_the_report_is_sent_with_the_other_settings_of_the_profile() {
        let profile = LoggingConfig { sensors: vec!["cpu.package".into()], ..saved(false, 5) };
        let received = switch_request(&profile, &HashMap::new(), None, true);
        assert_eq!(
            received,
            Some(LoggingConfig { enabled: true, ..profile }),
            "(first flip): expected the profile's logging with only the switch changed | received: {received:?}"
        );
    }

    #[test]
    fn the_switch_carries_the_interval_the_user_has_entered() {
        // The slider was dragged to 30 s and the switch flipped inside the
        // settle time: the interval has not been sent, and the request that
        // turns logging on must not put the old one back.
        let received = switch_request(&saved(false, 5), &HashMap::new(), Some(30), true);
        assert_eq!(
            received,
            Some(saved(true, 30)),
            "(flip within the settle time): expected the switch on and 30 s | received: {received:?}"
        );
    }

    #[test]
    fn the_interval_carries_the_switch_the_user_has_flipped() {
        // The reverse order: the switch was flipped on and not answered when
        // the interval settled. Built from the report, the request said
        // `enabled: false` and turned logging off again.
        let received = interval_request(&saved(false, 5), &flipped(true), 30, false);
        assert_eq!(
            received,
            Some(saved(true, 30)),
            "(interval settles while the flip waits): expected logging on at 30 s | received: {received:?}"
        );
    }

    #[test]
    fn an_interval_the_service_already_has_sends_nothing() {
        let received = interval_request(&saved(true, 30), &HashMap::new(), 30, false);
        assert_eq!(received, None, "(same interval): expected no request | received: {received:?}");
    }

    #[test]
    fn an_interval_dragged_back_to_the_saved_one_is_sent_while_another_is_out() {
        // The service has 5 s, the user dragged to 30 s and the request is
        // out, then dragged back to 5 s. The report still says 5 s, but the
        // 30 s request lands: without a request of its own, 5 s stayed unsent
        // and the 30 stayed for good.
        let received = interval_request(&saved(false, 5), &HashMap::new(), 5, true);
        assert_eq!(
            received,
            Some(saved(false, 5)),
            "(back to the saved 5 s, 30 s out): expected a request for 5 s | received: {received:?}"
        );
    }

    #[test]
    fn a_refused_timer_sends_the_settled_interval_at_once_and_ends_the_wait() {
        // `Message::LoggingIntervalTimerRefused` runs this: the timer could
        // not start, so there is nothing to wait on. `changed` left set
        // would keep every later change from starting a timer.
        let mut changed = Some(Instant::now());
        let received = settle_interval(
            &mut changed,
            Some(30),
            &saved(true, 5),
            &HashMap::new(),
            (false, true),
        );
        assert_eq!(
            received,
            Settled::Send(saved(true, 30)),
            "(timer refused, 30 s settled, 5 s saved): expected a request for 30 s | received: {received:?}"
        );
        assert_eq!(
            changed, None,
            "(timer refused): expected the wait ended | received: {changed:?}"
        );
    }

    #[test]
    fn ending_the_wait_sends_nothing_that_is_not_wanted() {
        let cases = [
            (None, saved(true, 5), (false, true), Settled::Nothing, "no draft"),
            (Some(5), saved(true, 5), (false, true), Settled::Discard, "the service has it"),
            (Some(30), saved(true, 5), (false, false), Settled::Discard, "the user may not change"),
        ];
        for (draft, config, state, expected, case) in cases {
            let mut changed = Some(Instant::now());
            let received = settle_interval(&mut changed, draft, &config, &HashMap::new(), state);
            assert_eq!(
                received, expected,
                "({case}): expected {expected:?} | received: {received:?}"
            );
            assert_eq!(changed, None, "({case}): expected the wait ended | received: {changed:?}");
        }
    }

    #[test]
    fn a_refused_logging_request_drops_the_draft_it_carried() {
        for entry in [LOGGING_INTERVAL, LOGGING_SWITCH] {
            let received = draft_after_refusal(Some(30), Some(entry));
            assert_eq!(
                received, None,
                "(refused {entry}): expected the draft dropped | received: {received:?}"
            );
        }
    }

    #[test]
    fn an_unrelated_refusal_during_the_settle_time_leaves_the_draft_to_be_sent() {
        // The user sent a tweak, dragged the interval from 5 s to 30 s, and
        // the tweak was refused before the timer ran out. The refusal cleared
        // the draft, the box jumped back to 5 s and the timer found nothing
        // to send.
        for (entry, case) in [
            (None, "a request with no switch"),
            (Some("tweak.example"), "a tweak"),
            (Some("power.plan"), "a power setting"),
        ] {
            let draft = draft_after_refusal(Some(30), entry);
            assert_eq!(
                draft,
                Some(30),
                "({case} refused): expected the draft kept | received: {draft:?}"
            );
            let mut changed = Some(Instant::now());
            let received = settle_interval(
                &mut changed,
                draft,
                &saved(true, 5),
                &HashMap::new(),
                (false, true),
            );
            assert_eq!(
                received,
                Settled::Send(saved(true, 30)),
                "({case} refused, then the timer): expected a request for 30 s | received: {received:?}"
            );
        }
    }

    #[test]
    fn the_wanted_logging_follows_the_switch_and_the_draft_over_the_report() {
        let wanted = wanted_logging(&saved(true, 5), &flipped(false), Some(9));
        assert_eq!(
            wanted,
            saved(false, 9),
            "(both pending): expected the user's positions | received: {wanted:?}"
        );
        let wanted = wanted_logging(&saved(true, 5), &HashMap::new(), None);
        assert_eq!(
            wanted,
            saved(true, 5),
            "(nothing pending): expected the report | received: {wanted:?}"
        );
    }
}
