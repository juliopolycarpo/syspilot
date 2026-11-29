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
use windows_reactor::ComponentContext;

use super::{App, Dialog, Message};
use crate::backend::Failure;
use crate::model::power::{
    self as power_model, FAST_STARTUP_SWITCH, HIBERNATION_SWITCH, KEEP_SWITCH, PlanDraft,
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
        |key: &str, read: Option<bool>| read.map(|read| pending.get(key).copied().unwrap_or(read));
    (
        standing(HIBERNATION_SWITCH, power.hibernation),
        standing(FAST_STARTUP_SWITCH, power.fast_startup),
    )
}

/// Something the user did on the Power page.
#[derive(Debug, Clone, PartialEq, Eq)]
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

    /// Where a switch of the Power page stands: the user's choice while a
    /// request is under way, otherwise `reported`.
    pub fn power_switch(&self, key: &str, reported: bool) -> bool {
        self.pending.get(key).copied().unwrap_or(reported)
    }

    /// Where the hibernation and fast startup switches stand; see
    /// [`sleep_standing`]. `None` for a switch that could not be read.
    pub fn sleep_standing(&self, power: &PowerStatus) -> (Option<bool>, Option<bool>) {
        sleep_standing(&self.pending, power)
    }

    /// Sends a power change. A change made under a switch waits on it.
    fn send_power(
        &mut self,
        switch: Option<&str>,
        change: PowerChange,
        context: &ComponentContext<Self>,
    ) {
        self.send(switch.map(str::to_owned), Request::ChangePower(change), context);
    }

    /// Sends a plan's add or rename with what the user typed, which a
    /// refusal gives back (see [`Self::plan_sent`]).
    fn send_plan(
        &mut self,
        draft: PlanDraft,
        change: PowerChange,
        context: &ComponentContext<Self>,
    ) {
        let backend = Arc::clone(&self.backend);
        let request = Request::ChangePower(change);
        _ = context.spawn_background(move |_| Message::PlanSent(draft, backend.send(&request)));
    }

    /// A plan's add or rename finished.
    pub(super) fn plan_sent(
        &mut self,
        draft: PlanDraft,
        result: Result<(), Failure>,
        context: &ComponentContext<Self>,
    ) {
        if result.is_err() {
            self.power_form.refused(draft);
        }
        self.request_done(None, result, context);
    }

    /// Flips a switch of the Power page, unless the event only echoes where
    /// it stands.
    fn flip_power_switch(
        &mut self,
        key: &str,
        reported: Option<bool>,
        on: bool,
        change: PowerChange,
        context: &ComponentContext<Self>,
    ) {
        let Some(reported) = reported else { return };
        if self.power_switch(key, reported) == on || !self.can_change() {
            return;
        }
        self.pending.insert(key.to_owned(), on);
        self.send_power(Some(key), change, context);
    }

    pub(super) fn power_input(&mut self, input: PowerInput, context: &ComponentContext<Self>) {
        match input {
            PowerInput::Keep(on) => {
                let reported = self.power_config().map(|config| config.enforce);
                self.flip_power_switch(
                    KEEP_SWITCH,
                    reported,
                    on,
                    PowerChange::Enforce(on),
                    context,
                );
            }
            PowerInput::Hibernation(on) => {
                // A switch that could not be read has no value to flip from:
                // `None` leaves the event unanswered, as it does without a
                // status.
                let reported = self.power_status().and_then(|power| power.hibernation);
                let change = PowerChange::Hibernation(on);
                self.flip_power_switch(HIBERNATION_SWITCH, reported, on, change, context);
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
                let change = PowerChange::FastStartup(on);
                self.flip_power_switch(FAST_STARTUP_SWITCH, reported, on, change, context);
            }
            PowerInput::PluggedInPlan(index) => {
                let change = self
                    .power_status()
                    .zip(self.power_config())
                    .and_then(|(power, config)| power_model::pick_plugged_in(power, config, index));
                if let Some(change) = change.filter(|_| self.can_change()) {
                    self.send_power(None, change, context);
                }
            }
            PowerInput::BatteryPlan(index) => {
                let change = self
                    .power_status()
                    .zip(self.power_config())
                    .and_then(|(power, config)| power_model::pick_battery(power, config, index));
                if let Some(change) = change.filter(|_| self.can_change()) {
                    self.send_power(None, change, context);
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
                    self.send_power(None, change, context);
                }
            }
            PowerInput::ApplyAgain => {
                if self.can_change() {
                    self.send(None, Request::ApplyPower, context);
                }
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
                if !self.can_change() {
                    return;
                }
                let made = self.power_status().map(|power| self.power_form.add_change(power));
                match made {
                    Some(Ok(change)) => {
                        let name = self.power_form.name.trim().to_owned();
                        self.power_form.added = Some(name.clone());
                        self.power_form.name.clear();
                        self.notice = None;
                        self.send_plan(PlanDraft::Add(name), change, context);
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
                if !self.can_change() {
                    return;
                }
                let made = self.power_status().map(|power| self.power_form.rename_change(power));
                match made
                    .unwrap_or_else(|| Err("Wait for the plans to load and try again.".into()))
                {
                    Ok(change) => {
                        let draft =
                            self.power_form.renaming.take().map(|(guid, name)| {
                                PlanDraft::Rename(guid, name.trim().to_owned())
                            });
                        self.notice = None;
                        match draft {
                            Some(draft) => self.send_plan(draft, change, context),
                            None => self.send_power(None, change, context),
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
        let refusal = power_model::removal_refusal(power, self.power_config(), &guid);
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
}
