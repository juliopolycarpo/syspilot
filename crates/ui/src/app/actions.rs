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
    use std::collections::HashMap;
    use std::sync::Mutex;

    use syspilot_proto::message::Request;
    use syspilot_proto::region::RegionChoices;

    use super::super::settling::Settling;
    use super::*;
    use crate::backend::{Backend, Failure, Listener};
    use crate::model::{Hardware, Snapshot};

    /// A service that takes its time: it records every request that reaches
    /// it and hands out the answer the test chose, when the test says so.
    struct SlowBackend {
        received: Mutex<Vec<Request>>,
        answer: Result<(), Failure>,
    }

    impl SlowBackend {
        fn answering(answer: Result<(), Failure>) -> Self {
            Self { received: Mutex::new(Vec::new()), answer }
        }

        fn received(&self) -> usize {
            self.received.lock().map_or(0, |received| received.len())
        }
    }

    impl Backend for SlowBackend {
        fn load(&self) -> Result<Snapshot, Failure> {
            Ok(Snapshot::default())
        }

        fn load_without_hardware(&self) -> Result<Snapshot, Failure> {
            Ok(Snapshot::default())
        }

        fn load_hardware(&self) -> Result<Hardware, Failure> {
            Err(Failure::NotRunning)
        }

        fn send(&self, request: &Request) -> Result<(), Failure> {
            if let Ok(mut received) = self.received.lock() {
                received.push(request.clone());
            }
            self.answer.clone()
        }

        fn listen(&self) -> Result<Box<dyn Listener>, Failure> {
            Err(Failure::NotRunning)
        }

        fn region_choices(&self) -> Result<RegionChoices, Failure> {
            Ok(RegionChoices::default())
        }
    }

    /// The app's side of a button, as `App::send_action` does it: a click
    /// goes out only when [`can_start`] allows, and is counted until answered.
    struct Button<'a> {
        action: Action,
        request: Request,
        settling: &'a mut Settling,
        backend: &'a SlowBackend,
    }

    impl Button<'_> {
        fn enabled(&self) -> bool {
            can_start(true, self.settling.is_out(&self.action.key()))
        }

        /// A click: sends when enabled. Returns whether it did.
        fn click(&mut self) -> bool {
            if !self.enabled() {
                return false;
            }
            self.settling.sent(&self.action.key());
            // The answer is not delivered yet: `answer` does that.
            _ = self.backend.send(&self.request);
            true
        }

        /// The service's answer reaches the app.
        fn answer(&mut self, result: Result<(), Failure>) {
            let mut pending = HashMap::new();
            self.settling.answered(&self.action.key(), result.is_ok(), &mut pending);
        }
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
            let backend = SlowBackend::answering(Ok(()));
            let mut settling = Settling::default();
            let mut button = Button {
                action: action.clone(),
                request,
                settling: &mut settling,
                backend: &backend,
            };
            assert!(button.click(), "({action:?}, first click): expected it to send");
            assert!(!button.enabled(), "({action:?}, in flight): expected the button disabled");
            assert!(!button.click(), "({action:?}, second click): expected nothing sent");
            assert_eq!(
                backend.received(),
                1,
                "({action:?}, two clicks): expected one request to reach the service | received: {}",
                backend.received()
            );
        }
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
            let backend = SlowBackend::answering(answer.clone());
            let mut settling = Settling::default();
            let mut button = Button {
                action: Action::Update,
                request: Request::InstallUpdate,
                settling: &mut settling,
                backend: &backend,
            };
            assert!(button.click(), "({case}, first click): expected it to send");
            button.answer(answer);
            assert!(button.enabled(), "({case}, answered): expected the button enabled again");
            assert!(button.click(), "({case}, click after the answer): expected it to send");
            assert_eq!(
                backend.received(),
                2,
                "({case}): expected both clicks to reach the service"
            );
        }
    }

    #[test]
    fn a_button_waits_only_for_its_own_request() {
        let backend = SlowBackend::answering(Ok(()));
        let mut settling = Settling::default();
        settling.sent(&Action::Reapply("a".to_owned()).key());
        for other in [
            Action::Reapply("b".to_owned()),
            Action::Update,
            Action::ApplyTuning,
            Action::ApplyPower,
            Action::ApplyRegion,
        ] {
            let button = Button {
                action: other.clone(),
                request: Request::ApplyPower,
                settling: &mut settling,
                backend: &backend,
            };
            assert!(
                button.enabled(),
                "({other:?} while Apply again on tweak a is out): expected it enabled"
            );
        }
    }
}
