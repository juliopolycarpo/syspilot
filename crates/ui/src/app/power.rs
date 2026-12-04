//! What the controls of the Power page do.
//!
//! The decisions (which request a pick makes, whether it only echoes what a
//! list shows, whether a name is acceptable) are in [`crate::model::power`];
//! this sends what they decide and keeps what the user is entering.

use std::collections::HashMap;
use std::sync::Arc;

use syspilot_proto::message::Request;
use syspilot_proto::power::{
    PowerChange, PowerConfig, PowerStatus, fast_startup_in_effect, power_setting,
};

use super::{Action, App, Background, Dialog, Message, Work};
use crate::backend::Failure;
use crate::model;
use crate::model::power::{
    self as power_model, ADD_PLAN_REQUEST, FAST_STARTUP_SWITCH, HIBERNATION_SWITCH, KEEP_SWITCH,
    PlanDraft, RENAME_PLAN_REQUEST,
};

/// Where the hibernation and fast startup switches stand, in that order: the
/// user's choice while a request for one is under way (`pending`), otherwise
/// what the service read. A switch the service could not read stays `None`,
/// whatever is pending for it: there is no value to put the choice beside.
fn sleep_standing(
    pending: &HashMap<String, bool>,
    power: &PowerStatus,
) -> (Option<bool>, Option<bool>) {
    let standing =
        |key: &str, read: Option<bool>| read.map(|read| model::standing(pending, key, read));
    (
        standing(HIBERNATION_SWITCH, power.hibernation),
        standing(FAST_STARTUP_SWITCH, power.fast_startup),
    )
}

/// Something the user did on the Power page.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PowerInput {
    /// "Keep these settings" was ticked or unticked.
    Keep(bool),
    /// The hibernation switch was flipped.
    Hibernation(bool),
    /// The fast startup switch was flipped.
    FastStartup(bool),
    /// A plan was picked for when the PC is plugged in, by index.
    PluggedInPlan(Option<usize>),
    /// A plan was picked for when the PC runs on battery, by index of the
    /// battery list (0 is "Same as plugged in").
    BatteryPlan(Option<usize>),
    /// A plan was picked to show the settings of, by index.
    SettingsPlan(Option<usize>),
    /// A value was picked for a setting of the shown plan.
    Value {
        /// Setting key.
        setting: &'static str,
        /// Whether the battery value was picked, not the plugged-in one.
        battery: bool,
        /// Index in the setting's list.
        index: Option<usize>,
    },
    /// "Apply again" after SysPilot stopped putting the settings back.
    ApplyAgain,
    /// The name of the plan to add was edited.
    NewName(String),
    /// The plan to copy was picked, by index.
    NewFrom(Option<usize>),
    /// "Add" a plan.
    Add,
    /// "Rename" on the plan with this GUID.
    Rename(String),
    /// The new name was edited.
    RenameText(String),
    /// "Save" the new name.
    SaveRename,
    /// "Cancel" renaming.
    CancelRename,
    /// "Remove" on the plan with this GUID.
    AskRemove(String),
}

impl App {
    /// The power options as the service last reported them.
    pub fn power_status(&self) -> Option<&PowerStatus> {
        self.snapshot.status.as_ref().map(|status| &status.power)
    }

    /// The power part of the profile, when it can be read.
    pub fn power_config(&self) -> Option<&PowerConfig> {
        self.snapshot.profile.as_ref().map(|profile| &profile.power)
    }

    /// Where the hibernation and fast startup switches stand; see
    /// [`sleep_standing`]. `None` for a switch that could not be read.
    pub fn sleep_standing(&self, power: &PowerStatus) -> (Option<bool>, Option<bool>) {
        sleep_standing(&self.pending, power)
    }

    /// Sends a power change that no switch waits on; a switch goes through
    /// [`App::flip_switch`].
    fn send_power(&mut self, change: PowerChange, background: &impl Background) {
        self.send(None, Request::ChangePower(change), background);
    }

    /// Whether a plan request under `key` ([`ADD_PLAN_REQUEST`] or
    /// [`RENAME_PLAN_REQUEST`]) is out. The page disables its button by it,
    /// and the handler checks it again, as a second click can arrive before
    /// the page is drawn again.
    pub fn plan_request_out(&self, key: &str) -> bool {
        self.settling.is_out(key)
    }

    /// Sends a plan's add or rename with what the user typed, which a
    /// refusal gives back (see [`Self::plan_sent`]). The request is out
    /// until its answer.
    fn send_plan(&mut self, draft: PlanDraft, change: PowerChange, background: &impl Background) {
        self.settling.sent(draft.key());
        let backend = Arc::clone(&self.backend);
        let request = Request::ChangePower(change);
        background.run(Work::Send, move || Message::PlanSent(draft, backend.send(&request)));
    }

    /// A plan's add or rename finished.
    pub(super) fn plan_sent(
        &mut self,
        draft: PlanDraft,
        result: Result<(), Failure>,
        background: &impl Background,
    ) {
        let key = draft.key().to_owned();
        if result.is_err() {
            self.power_form.refused(draft);
        }
        self.request_done(Some(key), result, background);
    }

    pub(super) fn power_input(&mut self, input: PowerInput, background: &impl Background) {
        match input {
            PowerInput::Keep(on) => {
                let reported = self.power_config().map(|config| config.enforce);
                let request = Request::ChangePower(PowerChange::Enforce(on));
                self.flip_switch(KEEP_SWITCH, reported, on, request, background);
            }
            PowerInput::Hibernation(on) => {
                // A switch that could not be read has no value to flip from:
                // `None` leaves the event unanswered, as it does without a
                // status.
                let reported = self.power_status().and_then(|power| power.hibernation);
                let request = Request::ChangePower(PowerChange::Hibernation(on));
                self.flip_switch(HIBERNATION_SWITCH, reported, on, request, background);
            }
            PowerInput::FastStartup(on) => {
                // Compared with what the switch shows, not with what Windows
                // reports: with hibernation off the switch shows off while
                // Windows may still say on, and its echo of that must not
                // turn fast startup off. Unread, it shows nothing to flip
                // from either.
                let reported = self.power_status().and_then(|power| {
                    let (hibernation, _) = self.sleep_standing(power);
                    fast_startup_in_effect(power.fast_startup, hibernation)
                });
                let request = Request::ChangePower(PowerChange::FastStartup(on));
                self.flip_switch(FAST_STARTUP_SWITCH, reported, on, request, background);
            }
            PowerInput::PluggedInPlan(index) => {
                let change = self
                    .power_status()
                    .zip(self.power_config())
                    .and_then(|(power, config)| power_model::pick_plugged_in(power, config, index));
                if let Some(change) = change.filter(|_| self.can_change()) {
                    self.send_power(change, background);
                }
            }
            PowerInput::BatteryPlan(index) => {
                let change = self
                    .power_status()
                    .zip(self.power_config())
                    .and_then(|(power, config)| power_model::pick_battery(power, config, index));
                if let Some(change) = change.filter(|_| self.can_change()) {
                    self.send_power(change, background);
                }
            }
            PowerInput::SettingsPlan(index) => {
                let Some(power) = self.power_status() else { return };
                let shown = power_model::settings_index(power, self.power_plan.as_deref());
                if let Some(picked) = power_model::pick_plan(power, shown, index) {
                    self.power_plan = Some(picked);
                }
            }
            PowerInput::Value { setting, battery, index } => {
                let change = self.value_change(setting, battery, index);
                if let Some(change) = change.filter(|_| self.can_change()) {
                    self.send_power(change, background);
                }
            }
            PowerInput::ApplyAgain => {
                self.send_action(&Action::ApplyPower, Request::ApplyPower, background);
            }
            PowerInput::NewName(name) => self.power_form.name = name,
            PowerInput::NewFrom(index) => {
                let Some(power) = self.power_status() else { return };
                let shown = self.power_form.copied_index(power);
                if let Some(picked) = power_model::pick_plan(power, shown, index) {
                    self.power_form.from = Some(picked);
                }
            }
            PowerInput::Add => {
                // A second click while the first request is out: the box was
                // emptied by the first, and saying so would be an error for
                // a plan that is being made.
                if !self.can_change() || self.plan_request_out(ADD_PLAN_REQUEST) {
                    return;
                }
                let made = self
                    .power_status()
                    .map(|power| self.power_form.add_change(power, self.language));
                match made {
                    Some(Ok(change)) => {
                        let name = self.power_form.name.trim().to_owned();
                        self.power_form.added = Some(name.clone());
                        self.power_form.name.clear();
                        self.notice = None;
                        self.send_plan(PlanDraft::Add(name), change, background);
                    }
                    Some(Err(problem)) => self.fail(problem),
                    None => {}
                }
            }
            PowerInput::Rename(guid) => {
                let name = self
                    .power_status()
                    .and_then(|power| power.plan(&guid))
                    .map(|plan| plan.name.clone());
                if let Some(name) = name {
                    self.power_form.renaming = Some((guid, name));
                }
            }
            PowerInput::RenameText(text) => {
                if let Some((_, name)) = &mut self.power_form.renaming {
                    *name = text;
                }
            }
            PowerInput::SaveRename => {
                // As with Add: the first click took the rename out of the form.
                if !self.can_change() || self.plan_request_out(RENAME_PLAN_REQUEST) {
                    return;
                }
                let made = self
                    .power_status()
                    .map(|power| self.power_form.rename_change(power, self.language));
                match made
                    .unwrap_or_else(|| Err(power_model::plans_not_loaded(self.language).into()))
                {
                    Ok(change) => {
                        self.notice = None;
                        // `rename_change` is `Ok` only for a plan being renamed,
                        // so there is always one to take.
                        if let Some((guid, name)) = self.power_form.renaming.take() {
                            let draft = PlanDraft::Rename(guid, name.trim().to_owned());
                            self.send_plan(draft, change, background);
                        }
                    }
                    Err(problem) => self.fail(problem),
                }
            }
            PowerInput::CancelRename => self.power_form.renaming = None,
            PowerInput::AskRemove(guid) => self.ask_remove_plan(guid),
        }
    }

    /// The change a pick in a setting's list makes for the shown plan.
    fn value_change(
        &self,
        setting: &str,
        battery: bool,
        index: Option<usize>,
    ) -> Option<PowerChange> {
        let spec = power_setting(setting)?;
        let power = self.power_status()?;
        let plan = power_model::settings_plan(power, self.power_plan.as_deref())?;
        let value = plan.value(setting)?;
        let current = if battery { value.battery } else { value.plugged_in };
        let limits = power_model::ChoiceLimits::of(power, plan, setting);
        power_model::pick_value(&plan.guid, spec, battery, current, &limits, index)
    }

    /// Asks before removing a plan, or says why it can't be removed.
    fn ask_remove_plan(&mut self, guid: String) {
        let Some(power) = self.power_status() else { return };
        let refusal =
            power_model::removal_refusal(power, self.power_config(), &guid, self.language);
        let name = power.plan(&guid).map(|plan| plan.name.clone());
        match (refusal, name) {
            (Some(refusal), _) => self.fail(refusal),
            (None, Some(name)) => self.dialog = Some(Dialog::RemovePlan { guid, name }),
            (None, None) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::Page;
    use super::super::tests::{
        RecordingBackground, RecordingService, answer_sent, app_on, demo_snapshot,
    };
    use super::*;

    fn read(hibernation: Option<bool>, fast_startup: Option<bool>) -> PowerStatus {
        PowerStatus { hibernation, fast_startup, ..PowerStatus::default() }
    }

    #[test]
    fn a_switch_stands_where_it_was_read_until_the_user_flips_it() {
        let power = read(Some(true), Some(false));
        let mut pending = HashMap::new();
        assert_eq!(
            sleep_standing(&pending, &power),
            (Some(true), Some(false)),
            "(nothing pending): expected the switches as read"
        );
        pending.insert(HIBERNATION_SWITCH.to_owned(), false);
        assert_eq!(
            sleep_standing(&pending, &power),
            (Some(false), Some(false)),
            "(hibernation flipped off, request under way): expected the user's choice"
        );
    }

    #[test]
    fn an_unread_switch_stays_unread_whatever_is_pending() {
        let pending = HashMap::from([
            (HIBERNATION_SWITCH.to_owned(), true),
            (FAST_STARTUP_SWITCH.to_owned(), true),
        ]);
        let received = sleep_standing(&pending, &read(None, None));
        assert_eq!(
            received,
            (None, None),
            "(both unread, both pending): expected None for both | received: {received:?}"
        );
        let received = sleep_standing(&HashMap::new(), &read(None, Some(true)));
        assert_eq!(
            received,
            (None, Some(true)),
            "(hibernation unread): expected only hibernation None | received: {received:?}"
        );
    }

    /// An app on the Power page of a service that answers every request with
    /// `answer`, with the plans of the demo's laptop.
    fn managing_plans(
        answer: Result<(), Failure>,
    ) -> (App, Arc<RecordingService>, RecordingBackground) {
        let service = RecordingService::answering(answer, demo_snapshot());
        (app_on(&service, Page::Power), service, RecordingBackground::default())
    }

    /// The GUID of the first plan the app lists.
    fn first_plan(app: &App) -> String {
        let plans = app.power_status().map(|power| &power.plans);
        plans
            .and_then(|plans| plans.first())
            .map(|plan| plan.guid.clone())
            .expect("the demo's laptop lists its power plans")
    }

    /// The plan requests that reached the service, as the plans they make.
    fn created(service: &RecordingService) -> Vec<String> {
        service
            .received()
            .into_iter()
            .filter_map(|request| match request {
                Request::ChangePower(PowerChange::CreatePlan { name, .. }) => Some(name),
                _ => None,
            })
            .collect()
    }

    /// The names the service was asked to give a plan.
    fn renamed(service: &RecordingService) -> Vec<String> {
        service
            .received()
            .into_iter()
            .filter_map(|request| match request {
                Request::ChangePower(PowerChange::RenamePlan { name, .. }) => Some(name),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_second_click_on_add_sends_nothing_and_says_nothing() {
        let (mut app, service, background) = managing_plans(Ok(()));
        app.power_form.name = "Quiet work".to_owned();
        app.power_input(PowerInput::Add, &background);
        assert!(
            app.plan_request_out(ADD_PLAN_REQUEST),
            "(Add clicked): expected the request counted as out | received: not out"
        );
        // The first click emptied the box; before the page is drawn again the
        // second would have found no name and shown that as an error.
        app.power_input(PowerInput::Add, &background);
        answer_sent(&mut app, &background);
        assert_eq!(
            created(&service),
            ["Quiet work"],
            "(two clicks on Add): expected one plan made"
        );
        assert_eq!(
            app.notice, None,
            "(two clicks on Add): expected no notice | received: {:?}",
            app.notice
        );
    }

    #[test]
    fn a_second_click_on_save_sends_nothing_and_says_nothing() {
        let (mut app, service, background) = managing_plans(Ok(()));
        let guid = first_plan(&app);
        app.power_form.renaming = Some((guid, "Quiet work".to_owned()));
        app.power_input(PowerInput::SaveRename, &background);
        assert!(
            app.plan_request_out(RENAME_PLAN_REQUEST),
            "(Save clicked): expected the request counted as out | received: not out"
        );
        app.power_input(PowerInput::SaveRename, &background);
        answer_sent(&mut app, &background);
        assert_eq!(
            renamed(&service),
            ["Quiet work"],
            "(two clicks on Save): expected one rename sent"
        );
        assert_eq!(
            app.notice, None,
            "(two clicks on Save): expected no notice | received: {:?}",
            app.notice
        );
    }

    #[test]
    fn add_and_save_can_be_clicked_again_after_their_answer_whatever_it_was() {
        for (answer, case) in
            [(Ok(()), "taken"), (Err(Failure::Other("Refused.".to_owned())), "refused")]
        {
            let (mut app, _service, background) = managing_plans(answer);
            let guid = first_plan(&app);
            app.power_form.name = "Quiet work".to_owned();
            app.power_form.renaming = Some((guid, "Loud work".to_owned()));
            app.power_input(PowerInput::Add, &background);
            app.power_input(PowerInput::SaveRename, &background);
            answer_sent(&mut app, &background);
            for key in [ADD_PLAN_REQUEST, RENAME_PLAN_REQUEST] {
                assert!(
                    !app.plan_request_out(key),
                    "({case}, answered, {key}): expected no request out | received: out"
                );
            }
        }
    }

    #[test]
    fn a_refused_add_gives_the_name_back_only_to_an_empty_box() {
        // Nothing typed since: the refused name is back for the user to fix.
        let (mut app, _service, background) =
            managing_plans(Err(Failure::Other("Refused.".to_owned())));
        app.power_form.name = "Quiet work".to_owned();
        app.power_input(PowerInput::Add, &background);
        answer_sent(&mut app, &background);
        assert_eq!(
            app.power_form.name, "Quiet work",
            "(add refused, box empty): expected the refused name back"
        );

        // Typed since: the newer word stays.
        let (mut app, _service, background) =
            managing_plans(Err(Failure::Other("Refused.".to_owned())));
        app.power_form.name = "Quiet work".to_owned();
        app.power_input(PowerInput::Add, &background);
        app.power_input(PowerInput::NewName("Loud work".to_owned()), &background);
        answer_sent(&mut app, &background);
        assert_eq!(
            app.power_form.name, "Loud work",
            "(add refused after typing): expected the text typed since kept"
        );
    }
}
