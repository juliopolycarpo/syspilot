//! What the controls of the Time and language page do.
//!
//! The decisions (which change a pick makes, whether it only echoes what a
//! list shows, what an edit of the languages does) are in
//! [`crate::model::region`]; this sends what they decide.

use std::sync::Arc;

use syspilot_proto::message::Request;
use syspilot_proto::region::{
    RegionChange, RegionChoices, RegionConfig, RegionStatus, UserRegionStatus,
};
use windows_reactor::ComponentContext;

use super::{App, Message};
use crate::backend::Failure;
use crate::model::region::{
    self as region_model, AUTO_TIME_SWITCH, AUTO_TIME_ZONE_SWITCH, KEEP_SWITCH, LanguageEdit,
    SYNC_SWITCH,
};

/// Something the user did on the Time and language page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegionInput {
    /// "Keep these settings" was ticked or unticked.
    Keep(bool),
    /// "Sync the clock after applying" was ticked or unticked.
    SyncAfterApplying(bool),
    /// "Sync now".
    SyncNow,
    /// A time zone was picked, by index.
    TimeZone(Option<usize>),
    /// The automatic time zone switch was flipped.
    AutoTimeZone(bool),
    /// The automatic time switch was flipped.
    AutoTime(bool),
    /// A display language was picked, by index.
    DisplayLanguage(Option<usize>),
    /// A regional format was picked, by index.
    Format(Option<usize>),
    /// A country or region was picked, by index.
    Location(Option<usize>),
    /// The languages or keyboards were edited.
    Languages(LanguageEdit),
    /// A language to add was picked, by index.
    AddLanguage(Option<usize>),
    /// A keyboard to add to the language with this tag was picked, by index.
    AddKeyboard(String, Option<usize>),
    /// A default keyboard was picked, by index.
    DefaultKeyboard(Option<usize>),
    /// "Apply again" after SysPilot stopped putting the settings back.
    ApplyAgain,
}

impl App {
    /// The time and language settings as the service last reported them.
    pub fn region_status(&self) -> Option<&RegionStatus> {
        self.snapshot.status.as_ref().map(|status| &status.region)
    }

    /// The time and language part of the profile, when it can be read.
    pub fn region_config(&self) -> Option<&RegionConfig> {
        self.snapshot.profile.as_ref().map(|profile| &profile.region)
    }

    /// The signed-in user's language settings, as the service last read
    /// them.
    pub fn region_user(&self) -> Option<&UserRegionStatus> {
        self.region_status().and_then(|region| region.user.as_ref())
    }

    /// Reads what there is to pick from, once, off the window's thread: the
    /// lists don't change while the app runs. A failed read is tried again
    /// on the next arrival at the page.
    pub(super) fn load_region_choices(&mut self, context: &ComponentContext<Self>) {
        if self.region_choices.is_some() || self.region_choices_loading {
            return;
        }
        self.region_choices_loading = true;
        let backend = Arc::clone(&self.backend);
        _ = context.spawn_background(move |_| {
            Message::RegionChoicesLoaded(backend.region_choices().map(Box::new))
        });
    }

    /// The lists arrived, or didn't.
    pub(super) fn region_choices_loaded(&mut self, result: Result<Box<RegionChoices>, Failure>) {
        self.region_choices_loading = false;
        match result {
            Ok(choices) => self.region_choices = Some(*choices),
            Err(failure) => {
                self.fail(format!("The lists of time zones and languages didn't load. {failure}"));
            }
        }
    }

    /// Sends a change. A change made under a switch waits on it.
    fn send_region(
        &mut self,
        switch: Option<&str>,
        change: RegionChange,
        context: &ComponentContext<Self>,
    ) {
        self.send(switch.map(str::to_owned), Request::ChangeRegion(change), context);
    }

    /// Flips a switch or a check box of the page, unless the event only
    /// echoes where it stands.
    fn flip_region_switch(
        &mut self,
        key: &str,
        reported: Option<bool>,
        on: bool,
        change: RegionChange,
        context: &ComponentContext<Self>,
    ) {
        let Some(reported) = reported else { return };
        if self.pending.get(key).copied().unwrap_or(reported) == on || !self.can_change() {
            return;
        }
        self.pending.insert(key.to_owned(), on);
        self.send_region(Some(key), change, context);
    }

    /// Sends a change a pick made, if it made one.
    fn send_pick(&mut self, change: Option<RegionChange>, context: &ComponentContext<Self>) {
        if let Some(change) = change.filter(|_| self.can_change()) {
            self.send_region(None, change, context);
        }
    }

    /// Picks need the lists and the user's settings; without them there is
    /// nothing the pick could mean.
    fn with_user<T>(
        &self,
        pick: impl FnOnce(&RegionChoices, &UserRegionStatus) -> Option<T>,
    ) -> Option<T> {
        pick(self.region_choices.as_ref()?, self.region_user()?)
    }

    pub(super) fn region_input(&mut self, input: RegionInput, context: &ComponentContext<Self>) {
        match input {
            RegionInput::Keep(on) => {
                let reported = self.region_config().map(|config| config.enforce);
                let change = RegionChange::Enforce(on);
                self.flip_region_switch(KEEP_SWITCH, reported, on, change, context);
            }
            RegionInput::SyncAfterApplying(on) => {
                let reported = self.region_config().map(|config| config.sync_clock);
                let change = RegionChange::SyncClock(on);
                self.flip_region_switch(SYNC_SWITCH, reported, on, change, context);
            }
            RegionInput::SyncNow => {
                if self.can_change() {
                    self.send_region(None, RegionChange::SyncNow, context);
                }
            }
            RegionInput::TimeZone(index) => {
                let change = self.region_choices.as_ref().zip(self.region_status()).and_then(
                    |(choices, region)| region_model::pick_time_zone(choices, region, index),
                );
                self.send_pick(change, context);
            }
            RegionInput::AutoTimeZone(on) => {
                let reported = self.region_status().and_then(|region| region.auto_time_zone);
                let change = RegionChange::AutoTimeZone(on);
                self.flip_region_switch(AUTO_TIME_ZONE_SWITCH, reported, on, change, context);
            }
            RegionInput::AutoTime(on) => {
                let reported = self.region_status().and_then(|region| region.auto_time);
                let change = RegionChange::AutoTime(on);
                self.flip_region_switch(AUTO_TIME_SWITCH, reported, on, change, context);
            }
            RegionInput::DisplayLanguage(index) => {
                let change = self.with_user(|choices, user| {
                    region_model::pick_display_language(choices, user, index)
                });
                self.send_pick(change, context);
            }
            RegionInput::Format(index) => {
                let change =
                    self.with_user(|choices, user| region_model::pick_format(choices, user, index));
                self.send_pick(change, context);
            }
            RegionInput::Location(index) => {
                let change = self
                    .with_user(|choices, user| region_model::pick_location(choices, user, index));
                self.send_pick(change, context);
            }
            RegionInput::Languages(edit) => self.edit_languages(edit, context),
            RegionInput::AddLanguage(index) => {
                if let Some(index) = index {
                    self.edit_languages(LanguageEdit::Add(index), context);
                }
            }
            RegionInput::AddKeyboard(tag, index) => {
                if let Some(index) = index {
                    self.edit_languages(LanguageEdit::AddKeyboard(tag, index), context);
                }
            }
            RegionInput::DefaultKeyboard(index) => {
                if let Some(index) = index {
                    self.edit_languages(LanguageEdit::Default(index), context);
                }
            }
            RegionInput::ApplyAgain => {
                if self.can_change() {
                    self.send(None, Request::ApplyRegion, context);
                }
            }
        }
    }

    /// Sends what an edit of the languages makes, or says why it can't be
    /// done. Nothing is sent while the last change is still being applied:
    /// it would be made from settings that are about to change.
    fn edit_languages(&mut self, edit: LanguageEdit, context: &ComponentContext<Self>) {
        if !self.can_change() || self.region_user().is_none_or(|user| user.applying) {
            return;
        }
        match self
            .with_user(|choices, user| Some(region_model::edit_languages(choices, user, edit)))
        {
            Some(Ok(change)) => self.send_pick(change, context),
            Some(Err(problem)) => self.fail(problem),
            None => {}
        }
    }
}
