//! Buttons that send one request and have no switch to show it.
//!
//! A switch the user flipped stands in [`App::pending`](super::App::pending)
//! until the service answers, and shows the new position meanwhile. A button
//! has no position, so it would stay pressable and a second click would send
//! the request again. Each button here has a key instead: the request is
//! counted as out under it from the click to its answer (see
//! [`Settling`](super::settling::Settling)), and the button is disabled while
//! it is. An answer or a refusal ends the wait, so no key stays out for good.

/// A button whose request must not go out twice at once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// "Check now" and "Update now", in Settings and in the banner. One key
    /// for both: the service takes a check while it installs, or an install
    /// while it checks, as one job, so the two buttons wait on each other.
    Update,
    /// "Apply again" on a tweak, by its ID.
    Reapply(String),
    /// "Apply again" on the Tuning page.
    ApplyTuning,
    /// "Apply again" on the Power page.
    ApplyPower,
    /// "Apply again" on the Time and language page.
    ApplyRegion,
    /// "Apply again" on the Performance page.
    ApplyMmAgent,
}

impl Action {
    /// The key the request is counted under. The `action:` prefix keeps it
    /// apart from a switch's key (a tweak ID, `tuning:<device>`, `power:keep`).
    pub fn key(&self) -> String {
        match self {
            Self::Update => "action:update".to_owned(),
            Self::Reapply(id) => format!("action:reapply:{id}"),
            Self::ApplyTuning => "action:apply-tuning".to_owned(),
            Self::ApplyPower => "action:apply-power".to_owned(),
            Self::ApplyRegion => "action:apply-region".to_owned(),
            Self::ApplyMmAgent => "action:apply-mmagent".to_owned(),
        }
    }
}

/// Whether a click on the button of an action sends its request: the user may
/// change things, and no request of the same action is out.
pub fn can_start(can_change: bool, request_out: bool) -> bool {
    can_change && !request_out
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use syspilot_proto::message::Request;

    use super::super::tests::{
        RecordingBackground, RecordingService, answer_sent, app_on, demo_snapshot,
    };
    use super::super::{App, Page};
    use super::*;
    use crate::backend::Failure;

    /// An app on the Home page of a service that answers every request with
    /// `answer`, and the background its work goes to.
    fn clicking(answer: Result<(), Failure>) -> (App, Arc<RecordingService>, RecordingBackground) {
        let service = RecordingService::answering(answer, demo_snapshot());
        (app_on(&service, Page::Home), service, RecordingBackground::default())
    }

    #[test]
    fn keys_tell_the_buttons_apart_from_each_other_and_from_switches() {
        let keys = [
            Action::Update.key(),
            Action::Reapply("privacy.a".to_owned()).key(),
            Action::Reapply("privacy.b".to_owned()).key(),
            Action::ApplyTuning.key(),
            Action::ApplyPower.key(),
            Action::ApplyRegion.key(),
        ];
        for (index, key) in keys.iter().enumerate() {
            assert!(
                key.starts_with("action:"),
                "(key {index}): expected the action: prefix | received: {key}"
            );
            assert_eq!(
                keys.iter().filter(|other| *other == key).count(),
                1,
                "(key {index}): expected a key no other button has | received: {key}"
            );
        }
    }

    #[test]
    fn a_click_needs_the_right_to_change_and_no_request_out() {
        let cases = [
            (true, false, true, "may change, nothing out"),
            (true, true, false, "request out"),
            (false, false, false, "may not change"),
            (false, true, false, "neither"),
        ];
        for (can_change, out, expected, case) in cases {
            let received = can_start(can_change, out);
            assert_eq!(
                received, expected,
                "({case}): expected can_start: {expected} | received: {received}"
            );
        }
    }

    /// These drive `App::send_action` itself: taking the `can_start` check out
    /// of it sends the second request.
    #[test]
    fn a_second_click_while_the_first_is_on_its_way_sends_nothing() {
        for (action, request) in [
            (Action::Update, Request::InstallUpdate),
            (Action::Update, Request::CheckForUpdate),
            (Action::Reapply("a".to_owned()), Request::Reapply { id: "a".to_owned() }),
            (Action::ApplyTuning, Request::ApplyTuning),
            (Action::ApplyPower, Request::ApplyPower),
            (Action::ApplyRegion, Request::ApplyRegion),
        ] {
            let (mut app, service, background) = clicking(Ok(()));
            app.send_action(&action, request.clone(), &background);
            assert!(
                !app.can_start(&action),
                "({action:?}, in flight): expected the button disabled"
            );
            app.send_action(&action, request, &background);
            answer_sent(&mut app, &background);
            let received = service.received();
            assert_eq!(
                received.len(),
                1,
                "({action:?}, two clicks): expected one request to reach the service | received: {received:?}"
            );
        }
    }

    #[test]
    fn a_click_without_the_right_to_change_sends_nothing() {
        let (mut app, service, background) = clicking(Ok(()));
        app.snapshot.elevated = false;
        app.send_action(&Action::ApplyPower, Request::ApplyPower, &background);
        answer_sent(&mut app, &background);
        let received = service.received();
        assert!(
            received.is_empty(),
            "(standard user clicks Apply again): expected nothing sent | received: {received:?}"
        );
    }

    #[test]
    fn the_button_is_enabled_again_after_the_answer_whatever_it_was() {
        let answers = [
            (Ok(()), "taken"),
            (Err(Failure::Other("The service refused that.".to_owned())), "refused"),
            // The offline case: the pipe isn't there, and the answer says so.
            (Err(Failure::NotRunning), "service not running"),
        ];
        for (answer, case) in answers {
            let (mut app, service, background) = clicking(answer);
            app.send_action(&Action::Update, Request::InstallUpdate, &background);
            answer_sent(&mut app, &background);
            assert!(
                app.can_start(&Action::Update),
                "({case}, answered): expected the button enabled again"
            );
            app.send_action(&Action::Update, Request::InstallUpdate, &background);
            answer_sent(&mut app, &background);
            let received = service.received();
            assert_eq!(
                received.len(),
                2,
                "({case}): expected both clicks to reach the service | received: {received:?}"
            );
        }
    }

    #[test]
    fn a_button_waits_only_for_its_own_request() {
        let (mut app, _service, background) = clicking(Ok(()));
        let tweak = Action::Reapply("a".to_owned());
        app.send_action(&tweak, Request::Reapply { id: "a".to_owned() }, &background);
        for other in [
            Action::Reapply("b".to_owned()),
            Action::Update,
            Action::ApplyTuning,
            Action::ApplyPower,
            Action::ApplyRegion,
        ] {
            assert!(
                app.can_start(&other),
                "({other:?} while Apply again on tweak a is out): expected it enabled"
            );
        }
    }
}
