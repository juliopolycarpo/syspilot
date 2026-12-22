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
use syspilot_text::Text;

use super::{Action, App, Background, Message, Work};
use crate::backend::Failure;
use crate::model::region::{
    self as region_model, AUTO_TIME_SWITCH, AUTO_TIME_ZONE_SWITCH, KEEP_SWITCH, LANGUAGES_EDIT,
    LanguageEdit, SYNC_SWITCH,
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
    pub(super) fn load_region_choices(&mut self, background: &impl Background) {
        if self.region_choices.is_some() || self.region_choices_loading {
            return;
        }
        self.region_choices_loading = true;
        let backend = Arc::clone(&self.backend);
        background.run(Work::RegionChoices, move || {
            Message::RegionChoicesLoaded(backend.region_choices().map(Box::new))
        });
    }

    /// The lists arrived, or didn't.
    pub(super) fn region_choices_loaded(&mut self, result: Result<Box<RegionChoices>, Failure>) {
        self.region_choices_loading = false;
        match result {
            Ok(choices) => self.region_choices = Some((*choices).into()),
            Err(failure) => {
                let lead = self.language.pick(Text {
                    en: "The lists of time zones and languages didn't load.",
                    pt_br: "As listas de fusos horários e idiomas não foram carregadas.",
                    es: "No se cargaron las listas de zonas horarias e idiomas.",
                    fr: "Les listes de fuseaux horaires et de langues n'ont pas été chargées.",
                });
                let why = crate::model::refusal::request_failure_text(&failure, self.language);
                self.fail(format!("{lead} {why}"));
            }
        }
    }

    /// Sends a change that no switch waits on; a switch goes through
    /// [`App::flip_switch`].
    fn send_region(&mut self, change: RegionChange, background: &impl Background) {
        self.send(None, Request::ChangeRegion(change), background);
    }

    /// Sends a change a pick made, if it made one.
    fn send_pick(&mut self, change: Option<RegionChange>, background: &impl Background) {
        if let Some(change) = change.filter(|_| self.can_change()) {
            self.send_region(change, background);
        }
    }

    /// Picks need the lists and the user's settings; without them there is
    /// nothing the pick could mean.
    fn with_user<T>(
        &self,
        pick: impl FnOnce(&RegionChoices, &UserRegionStatus) -> Option<T>,
    ) -> Option<T> {
        pick(self.region_choices.as_deref()?, self.region_user()?)
    }

    pub(super) fn region_input(&mut self, input: RegionInput, background: &impl Background) {
        match input {
            RegionInput::Keep(on) => {
                let reported = self.region_config().map(|config| config.enforce);
                let request = Request::ChangeRegion(RegionChange::Enforce(on));
                self.flip_switch(KEEP_SWITCH, reported, on, request, background);
            }
            RegionInput::SyncAfterApplying(on) => {
                let reported = self.region_config().map(|config| config.sync_clock);
                let request = Request::ChangeRegion(RegionChange::SyncClock(on));
                self.flip_switch(SYNC_SWITCH, reported, on, request, background);
            }
            RegionInput::SyncNow => {
                if self.can_change() {
                    self.send_region(RegionChange::SyncNow, background);
                }
            }
            RegionInput::TimeZone(index) => {
                let change = self.region_choices.as_ref().zip(self.region_status()).and_then(
                    |(choices, region)| region_model::pick_time_zone(choices, region, index),
                );
                self.send_pick(change, background);
            }
            RegionInput::AutoTimeZone(on) => {
                let reported = self.region_status().and_then(|region| region.auto_time_zone);
                let request = Request::ChangeRegion(RegionChange::AutoTimeZone(on));
                self.flip_switch(AUTO_TIME_ZONE_SWITCH, reported, on, request, background);
            }
            RegionInput::AutoTime(on) => {
                let reported = self.region_status().and_then(|region| region.auto_time);
                let request = Request::ChangeRegion(RegionChange::AutoTime(on));
                self.flip_switch(AUTO_TIME_SWITCH, reported, on, request, background);
            }
            RegionInput::DisplayLanguage(index) => {
                let change = self.with_user(|choices, user| {
                    region_model::pick_display_language(choices, user, index)
                });
                self.send_pick(change, background);
            }
            RegionInput::Format(index) => {
                let change =
                    self.with_user(|choices, user| region_model::pick_format(choices, user, index));
                self.send_pick(change, background);
            }
            RegionInput::Location(index) => {
                let change = self
                    .with_user(|choices, user| region_model::pick_location(choices, user, index));
                self.send_pick(change, background);
            }
            RegionInput::Languages(edit) => self.edit_languages(edit, background),
            RegionInput::AddLanguage(index) => {
                if let Some(index) = index {
                    self.edit_languages(LanguageEdit::Add(index), background);
                }
            }
            RegionInput::AddKeyboard(tag, index) => {
                if let Some(index) = index {
                    self.edit_languages(LanguageEdit::AddKeyboard(tag, index), background);
                }
            }
            RegionInput::DefaultKeyboard(index) => {
                if let Some(index) = index {
                    self.edit_languages(LanguageEdit::Default(index), background);
                }
            }
            RegionInput::ApplyAgain => {
                self.send_action(&Action::ApplyRegion, Request::ApplyRegion, background);
            }
        }
    }

    /// Whether the languages and keyboards may be edited now: the user may
    /// change things, and the last edit is done. It is done when the service
    /// isn't writing it (`applying`) and a load has shown it: an edit is the
    /// whole new list, so one built from the list before the last edit would
    /// bring back what that edit removed. The page disables its controls by
    /// this, and [`Self::edit_languages`] checks it again, as a second click
    /// can arrive before the page is drawn again.
    pub fn can_edit_languages(&self) -> bool {
        self.can_change()
            && self.region_user().is_some_and(|user| !user.applying)
            && self.settling.is_settled(LANGUAGES_EDIT)
    }

    /// Sends what an edit of the languages makes, or says why it can't be
    /// done. Nothing is sent while the last edit isn't done (see
    /// [`Self::can_edit_languages`]).
    fn edit_languages(&mut self, edit: LanguageEdit, background: &impl Background) {
        if !self.can_edit_languages() {
            return;
        }
        match self.with_user(|choices, user| {
            Some(region_model::edit_languages(choices, user, edit, self.language))
        }) {
            Some(Ok(Some(change))) => {
                self.send(
                    Some(LANGUAGES_EDIT.to_owned()),
                    Request::ChangeRegion(change),
                    background,
                );
            }
            Some(Ok(None)) | None => {}
            Some(Err(problem)) => self.fail(problem),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use syspilot_proto::region::Language;

    use super::super::tests::{
        RecordingBackground, RecordingService, answer_sent, app_on, demo_snapshot, finish_loads,
    };
    use super::super::{Link, Page};
    use super::*;
    use crate::model::Snapshot;

    /// The languages of a user with one US keyboard each, in the order given.
    fn user_with(tags: &[&str]) -> UserRegionStatus {
        let language = |tag: &&str| Language {
            tag: (*tag).to_owned(),
            keyboards: vec!["0409:00000409".to_owned()],
        };
        UserRegionStatus { languages: tags.iter().map(language).collect(), ..Default::default() }
    }

    /// What the service reports for a user with `tags` as languages.
    fn reporting(tags: &[&str]) -> Snapshot {
        let mut snapshot = demo_snapshot();
        let status = snapshot.status.as_mut().expect("the demo's snapshot has a status");
        status.region.user = Some(user_with(tags));
        snapshot
    }

    /// The change that leaves the user with `tags`, as the service gets it.
    fn languages_request(tags: &[&str]) -> Request {
        Request::ChangeRegion(RegionChange::Languages {
            languages: user_with(tags).languages,
            default_keyboard: None,
        })
    }

    fn remove(tag: &str) -> RegionInput {
        RegionInput::Languages(LanguageEdit::Remove(tag.to_owned()))
    }

    /// An app whose user has English, Portuguese and German, on a service
    /// that answers every request with `answer`.
    fn editing(answer: Result<(), Failure>) -> (App, Arc<RecordingService>, RecordingBackground) {
        let service = RecordingService::answering(answer, reporting(&["en-US", "pt-BR", "de-DE"]));
        let mut app = app_on(&service, Page::Region);
        app.region_choices = Some(RegionChoices::default().into());
        (app, service, RecordingBackground::default())
    }

    #[test]
    fn the_lists_are_read_once_on_a_background_job() {
        let (mut app, _service, background) = editing(Ok(()));
        app.region_choices = None;
        app.load_region_choices(&background);
        app.load_region_choices(&background);
        for message in background.run_named("region choices") {
            let Message::RegionChoicesLoaded(result) = message else {
                panic!("(region choices job): expected RegionChoicesLoaded | received: another");
            };
            app.region_choices_loaded(result);
        }
        assert!(app.region_choices.is_some(), "(lists answered): expected them kept");
        app.load_region_choices(&background);
        let again = background.run_named("region choices").len();
        assert_eq!(again, 0, "(lists in hand): expected no other read | received: {again}");
    }

    #[test]
    fn a_second_edit_before_the_first_is_shown_is_refused_so_the_first_is_not_undone() {
        let (mut app, service, background) = editing(Ok(()));
        app.region_input(remove("pt-BR"), &background);
        assert!(
            !app.can_edit_languages(),
            "(Remove pt-BR sent): expected the language controls disabled | received: enabled"
        );
        // Still the list with pt-BR in it: a second edit would send it back.
        app.region_input(remove("de-DE"), &background);
        answer_sent(&mut app, &background);
        assert_eq!(
            service.received(),
            vec![languages_request(&["en-US", "de-DE"])],
            "(Remove pt-BR then Remove de-DE before the report changed): expected only the first sent"
        );
    }

    #[test]
    fn edits_wait_for_the_load_that_shows_the_last_one_then_build_on_it() {
        let (mut app, service, background) = editing(Ok(()));
        app.region_input(remove("pt-BR"), &background);
        answer_sent(&mut app, &background);
        assert!(
            !app.can_edit_languages(),
            "(answered, no load yet): expected the language controls disabled | received: enabled"
        );

        service.report(reporting(&["en-US", "de-DE"]));
        finish_loads(&mut app, &background);
        assert!(
            app.can_edit_languages(),
            "(a load after the answer finished): expected the language controls enabled | received: disabled"
        );
        app.region_input(remove("de-DE"), &background);
        answer_sent(&mut app, &background);
        assert_eq!(
            service.received(),
            vec![languages_request(&["en-US", "de-DE"]), languages_request(&["en-US"])],
            "(Remove pt-BR, load, Remove de-DE): expected the second built on the shown list"
        );
    }

    #[test]
    fn a_refused_edit_lets_the_next_one_go_at_once() {
        let (mut app, service, background) = editing(Err(Failure::Other("Refused.".to_owned())));
        app.region_input(remove("pt-BR"), &background);
        answer_sent(&mut app, &background);
        assert!(
            app.can_edit_languages(),
            "(refused): expected the language controls enabled, nothing changed | received: disabled"
        );
        app.region_input(remove("de-DE"), &background);
        answer_sent(&mut app, &background);
        assert_eq!(
            service.received(),
            vec![languages_request(&["en-US", "de-DE"]), languages_request(&["en-US", "pt-BR"])],
            "(first refused): expected the second sent from the unchanged list"
        );
    }

    #[test]
    fn edits_need_the_right_to_change_and_a_service_that_is_not_applying() {
        let (mut app, _service, _background) = editing(Ok(()));
        assert!(app.can_edit_languages(), "(nothing out): expected enabled | received: disabled");

        if let Some(user) =
            app.snapshot.status.as_mut().and_then(|status| status.region.user.as_mut())
        {
            user.applying = true;
        }
        assert!(
            !app.can_edit_languages(),
            "(service applying a change): expected disabled | received: enabled"
        );

        if let Some(user) =
            app.snapshot.status.as_mut().and_then(|status| status.region.user.as_mut())
        {
            user.applying = false;
        }
        app.snapshot.elevated = false;
        assert!(
            !app.can_edit_languages(),
            "(standard user): expected disabled | received: enabled"
        );
        app.snapshot.elevated = true;
        app.link = Link::NotRunning;
        assert!(
            !app.can_edit_languages(),
            "(service not running): expected disabled | received: enabled"
        );
    }
}
