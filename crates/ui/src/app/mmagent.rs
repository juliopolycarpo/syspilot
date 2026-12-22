//! What the Memory management controls on the Performance page do.

use std::sync::Arc;

use syspilot_proto::message::Request;
use syspilot_proto::mmagent::{MmAgentChange, MmAgentConfig, MmAgentStatus};

use super::{Action, App, Background, Message, Work};
use crate::backend::Failure;
use crate::model::mmagent::{
    self as mmagent_model, ALP_SWITCH, APL_SWITCH, KEEP_SWITCH, MAX_FILES_REQUEST, MC_SWITCH,
    OA_SWITCH, PC_SWITCH,
};

/// Draft state for the `MaxOperationAPIFiles` text input.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MmAgentDraft {
    /// Text currently in the box.
    pub text: String,
    /// Whether the user has edited the text since the last reported value.
    pub dirty: bool,
    /// Inline validation error, if any.
    pub error: Option<String>,
}

/// Something the user did in the Memory management section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MmAgentInput {
    /// "Keep these settings" was ticked or unticked.
    Keep(bool),
    /// `ApplicationLaunchPrefetching` switch was flipped.
    ApplicationLaunchPrefetching(bool),
    /// `ApplicationPreLaunch` switch was flipped.
    ApplicationPreLaunch(bool),
    /// `MemoryCompression` switch was flipped.
    MemoryCompression(bool),
    /// `OperationAPI` switch was flipped.
    OperationApi(bool),
    /// `PageCombining` switch was flipped.
    PageCombining(bool),
    /// The `MaxOperationAPIFiles` text box was edited.
    MaxFilesText(String),
    /// Save `MaxOperationAPIFiles` (button click or Enter).
    SaveMaxFiles,
    /// Revert `MaxOperationAPIFiles` draft to the reported value (Escape).
    RevertMaxFiles,
    /// "Apply again" after SysPilot stopped putting the settings back.
    ApplyAgain,
}

impl App {
    /// The `MMAgent` status as the service last reported it.
    pub fn mmagent_status(&self) -> Option<&MmAgentStatus> {
        self.snapshot.status.as_ref().map(|status| &status.mmagent)
    }

    /// The `mmagent` part of the profile, when it can be read.
    pub fn mmagent_config(&self) -> Option<&MmAgentConfig> {
        self.snapshot.profile.as_ref().map(|profile| &profile.mmagent)
    }

    /// Whether `MaxOperationAPIFiles` can be saved now.
    pub fn can_save_mmagent_max_files(&self) -> bool {
        let refused = self
            .mmagent_status()
            .is_some_and(|status| mmagent_model::refused(MAX_FILES_REQUEST, status));
        self.can_change() && !self.settling.is_out(MAX_FILES_REQUEST) && !refused
    }

    /// Syncs the `MaxOperationAPIFiles` draft from the latest reported status
    /// when the user isn't actively editing it.
    pub(super) fn sync_mmagent_draft(&mut self) {
        if self.mmagent_draft.dirty {
            return;
        }
        if let Some(values) = self.mmagent_status().and_then(|status| status.values.as_ref()) {
            self.mmagent_draft.text = values.max_operation_api_files.to_string();
            self.mmagent_draft.error = None;
        }
    }

    /// A save of `MaxOperationAPIFiles` finished. Once taken, the box follows
    /// the service again, unless something else was typed since `entered` was
    /// sent. Refused, it keeps what was typed.
    pub(super) fn max_files_sent(
        &mut self,
        entered: &str,
        result: Result<(), Failure>,
        background: &impl Background,
    ) {
        if result.is_ok() && self.mmagent_draft.text == entered {
            self.mmagent_draft.dirty = false;
        }
        self.request_done(Some(MAX_FILES_REQUEST.to_owned()), result, background);
    }

    /// Handles a user action in the Memory management section.
    pub(super) fn mmagent_input(&mut self, input: MmAgentInput, background: &impl Background) {
        let reported = self.mmagent_status().and_then(|status| status.values.as_ref()).cloned();
        match input {
            MmAgentInput::Keep(on) => {
                let kept = self.mmagent_config().map(|config| config.enforce);
                self.flip_switch(
                    KEEP_SWITCH,
                    kept,
                    on,
                    Request::ChangeMmAgent(MmAgentChange::Keep(on)),
                    background,
                );
            }
            MmAgentInput::ApplicationLaunchPrefetching(on) => {
                self.flip_switch(
                    ALP_SWITCH,
                    reported.as_ref().map(|v| v.application_launch_prefetching),
                    on,
                    Request::ChangeMmAgent(MmAgentChange::ApplicationLaunchPrefetching(on)),
                    background,
                );
            }
            MmAgentInput::ApplicationPreLaunch(on) => {
                self.flip_switch(
                    APL_SWITCH,
                    reported.as_ref().map(|v| v.application_pre_launch),
                    on,
                    Request::ChangeMmAgent(MmAgentChange::ApplicationPreLaunch(on)),
                    background,
                );
            }
            MmAgentInput::MemoryCompression(on) => {
                self.flip_switch(
                    MC_SWITCH,
                    reported.as_ref().map(|v| v.memory_compression),
                    on,
                    Request::ChangeMmAgent(MmAgentChange::MemoryCompression(on)),
                    background,
                );
            }
            MmAgentInput::OperationApi(on) => {
                self.flip_switch(
                    OA_SWITCH,
                    reported.as_ref().map(|v| v.operation_api),
                    on,
                    Request::ChangeMmAgent(MmAgentChange::OperationApi(on)),
                    background,
                );
            }
            MmAgentInput::PageCombining(on) => {
                self.flip_switch(
                    PC_SWITCH,
                    reported.as_ref().map(|v| v.page_combining),
                    on,
                    Request::ChangeMmAgent(MmAgentChange::PageCombining(on)),
                    background,
                );
            }
            MmAgentInput::MaxFilesText(text) => {
                self.mmagent_draft.text = text;
                self.mmagent_draft.dirty = true;
                self.mmagent_draft.error = None;
            }
            MmAgentInput::RevertMaxFiles => {
                self.mmagent_draft.dirty = false;
                self.mmagent_draft.error = None;
                self.sync_mmagent_draft();
            }
            MmAgentInput::SaveMaxFiles => {
                if !self.can_change() || self.settling.is_out(MAX_FILES_REQUEST) {
                    return;
                }
                match mmagent_model::parse_max_files(&self.mmagent_draft.text, self.language) {
                    Ok(count) => {
                        self.mmagent_draft.error = None;
                        // The box stays the user's until the service takes
                        // the number (see `max_files_sent`).
                        self.settling.sent(MAX_FILES_REQUEST);
                        let entered = self.mmagent_draft.text.clone();
                        let backend = Arc::clone(&self.backend);
                        let request =
                            Request::ChangeMmAgent(MmAgentChange::MaxOperationApiFiles(count));
                        background.run(Work::Send, move || {
                            Message::MaxFilesSent(entered, backend.send(&request))
                        });
                    }
                    Err(message) => {
                        self.mmagent_draft.error = Some(message);
                    }
                }
            }
            MmAgentInput::ApplyAgain => {
                self.send_action(&Action::ApplyMmAgent, Request::ApplyMmAgent, background);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::Page;
    use super::super::tests::{
        RecordingBackground, RecordingService, answer_sent, app_on, deliver, demo_snapshot,
    };
    use super::*;

    /// An app on the Performance page of the healthy demo, on a service that
    /// answers every request with `answer`.
    fn on_performance(
        answer: Result<(), Failure>,
    ) -> (App, Arc<RecordingService>, RecordingBackground) {
        let service = RecordingService::answering(answer, demo_snapshot());
        (app_on(&service, Page::Performance), service, RecordingBackground::default())
    }

    /// The `MaxOperationAPIFiles` the demo reports.
    fn reported_files(app: &App) -> u32 {
        app.mmagent_status()
            .and_then(|status| status.values.as_ref())
            .map(|values| values.max_operation_api_files)
            .expect("the demo reports the memory management settings")
    }

    #[test]
    fn status_and_config_are_the_mmagent_parts_of_the_snapshot() {
        let (mut app, _service, _background) = on_performance(Ok(()));
        let status = app.snapshot.status.as_ref().map(|status| status.mmagent.clone());
        let config = app.snapshot.profile.as_ref().map(|profile| profile.mmagent.clone());
        assert!(status.is_some() && config.is_some(), "(demo): expected a status and a profile");
        assert_eq!(
            app.mmagent_status().cloned(),
            status,
            "(status): expected the snapshot's memory management status"
        );
        assert_eq!(
            app.mmagent_config().cloned(),
            config,
            "(config): expected the profile's memory management part"
        );
        app.snapshot.status = None;
        app.snapshot.profile = None;
        assert!(
            app.mmagent_status().is_none() && app.mmagent_config().is_none(),
            "(nothing loaded): expected no status and no config"
        );
    }

    #[test]
    fn a_switch_flip_sends_its_change_and_a_flip_to_where_it_stands_sends_nothing() {
        let (mut app, service, background) = on_performance(Ok(()));
        let reported = app
            .mmagent_status()
            .and_then(|status| status.values.as_ref())
            .map(|values| values.memory_compression)
            .expect("the demo reports memory compression");
        app.mmagent_input(MmAgentInput::MemoryCompression(reported), &background);
        app.mmagent_input(MmAgentInput::MemoryCompression(!reported), &background);
        app.mmagent_input(MmAgentInput::Keep(true), &background);
        answer_sent(&mut app, &background);
        let received = service.received();
        assert_eq!(
            received,
            [
                Request::ChangeMmAgent(MmAgentChange::MemoryCompression(!reported)),
                Request::ChangeMmAgent(MmAgentChange::Keep(true)),
            ],
            "(flip to the reported value, flip away, tick Keep): expected the last two sent | received: {received:?}"
        );
        let standing = app.standing(MC_SWITCH, reported);
        assert_eq!(
            standing, !reported,
            "(flip accepted): expected the switch where the user put it | received: {standing}"
        );
    }

    #[test]
    fn a_standard_user_flips_and_saves_nothing() {
        let (mut app, service, background) = on_performance(Ok(()));
        app.snapshot.elevated = false;
        app.mmagent_input(MmAgentInput::PageCombining(true), &background);
        app.mmagent_input(MmAgentInput::MaxFilesText("1024".to_owned()), &background);
        app.mmagent_input(MmAgentInput::SaveMaxFiles, &background);
        app.mmagent_input(MmAgentInput::ApplyAgain, &background);
        answer_sent(&mut app, &background);
        let received = service.received();
        assert!(
            received.is_empty(),
            "(standard user): expected nothing sent | received: {received:?}"
        );
        assert!(
            !app.can_save_mmagent_max_files(),
            "(standard user): expected Save disabled | received: enabled"
        );
    }

    #[test]
    fn save_sends_nothing_while_the_number_is_out_of_range() {
        let (mut app, service, background) = on_performance(Ok(()));
        app.mmagent_input(MmAgentInput::MaxFilesText("9000".to_owned()), &background);
        app.mmagent_input(MmAgentInput::SaveMaxFiles, &background);
        answer_sent(&mut app, &background);
        let received = service.received();
        assert!(
            received.is_empty(),
            "(9000 saved): expected nothing sent | received: {received:?}"
        );
        assert_eq!(
            app.mmagent_draft.error.as_deref(),
            Some("Enter a whole number from 1 to 8192."),
            "(9000 saved): expected the range error under the box | received: {:?}",
            app.mmagent_draft.error
        );
        app.mmagent_input(MmAgentInput::MaxFilesText("90".to_owned()), &background);
        assert_eq!(
            app.mmagent_draft.error, None,
            "(typed again): expected the error gone | received: {:?}",
            app.mmagent_draft.error
        );
    }

    #[test]
    fn save_sends_once_while_a_save_is_out_then_again_after_its_answer() {
        let (mut app, service, background) = on_performance(Ok(()));
        assert!(app.can_save_mmagent_max_files(), "(nothing out): expected Save enabled");
        app.mmagent_input(MmAgentInput::MaxFilesText(" 1024 ".to_owned()), &background);
        app.mmagent_input(MmAgentInput::SaveMaxFiles, &background);
        assert!(
            !app.can_save_mmagent_max_files(),
            "(save out): expected Save disabled | received: enabled"
        );
        app.mmagent_input(MmAgentInput::SaveMaxFiles, &background);
        answer_sent(&mut app, &background);
        let sent = Request::ChangeMmAgent(MmAgentChange::MaxOperationApiFiles(1024));
        let received = service.received();
        assert_eq!(
            received,
            std::slice::from_ref(&sent),
            "(two saves before the answer): expected one sent | received: {received:?}"
        );
        assert!(
            app.can_save_mmagent_max_files(),
            "(answered): expected Save enabled again | received: disabled"
        );
        app.mmagent_input(MmAgentInput::SaveMaxFiles, &background);
        answer_sent(&mut app, &background);
        let received = service.received();
        assert_eq!(
            received,
            [sent.clone(), sent],
            "(save after the answer): expected a second request | received: {received:?}"
        );
    }

    #[test]
    fn escape_puts_the_reported_number_back() {
        let (mut app, _service, background) = on_performance(Ok(()));
        app.sync_mmagent_draft();
        let reported = reported_files(&app).to_string();
        app.mmagent_input(MmAgentInput::MaxFilesText("abc".to_owned()), &background);
        app.mmagent_input(MmAgentInput::SaveMaxFiles, &background);
        app.mmagent_input(MmAgentInput::RevertMaxFiles, &background);
        assert_eq!(
            app.mmagent_draft,
            MmAgentDraft { text: reported.clone(), dirty: false, error: None },
            "(Escape after a refused edit): expected the reported {reported} and no error | received: {:?}",
            app.mmagent_draft
        );
    }

    #[test]
    fn a_load_updates_the_box_unless_the_user_is_editing_it() {
        let (mut app, _service, background) = on_performance(Ok(()));
        app.sync_mmagent_draft();
        let reported = reported_files(&app).to_string();
        assert_eq!(
            app.mmagent_draft.text, reported,
            "(not edited): expected the reported number | received: {:?}",
            app.mmagent_draft.text
        );
        app.mmagent_input(MmAgentInput::MaxFilesText("77".to_owned()), &background);
        app.sync_mmagent_draft();
        assert_eq!(
            app.mmagent_draft.text, "77",
            "(edited): expected the typed text kept | received: {:?}",
            app.mmagent_draft.text
        );
    }

    /// Issue #622: the box forgot it was edited when the number was sent, so
    /// the load after a refusal wrote the old number over it.
    #[test]
    fn a_number_the_service_refuses_stays_in_the_box() {
        let refusal = Failure::Other("refused".to_owned());
        let (mut app, _service, background) = on_performance(Err(refusal));
        app.mmagent_input(MmAgentInput::MaxFilesText("77".to_owned()), &background);
        app.mmagent_input(MmAgentInput::SaveMaxFiles, &background);
        answer_sent(&mut app, &background);
        app.sync_mmagent_draft();
        assert_eq!(
            app.mmagent_draft.text, "77",
            "(refused save, then a load): expected the typed 77 | received: {:?}",
            app.mmagent_draft.text
        );
    }

    #[test]
    fn a_number_the_service_takes_hands_the_box_back_unless_it_changed_since() {
        for (typed_since, expected_dirty) in [(None, false), (Some("78"), true)] {
            let (mut app, _service, background) = on_performance(Ok(()));
            app.mmagent_input(MmAgentInput::MaxFilesText("77".to_owned()), &background);
            app.mmagent_input(MmAgentInput::SaveMaxFiles, &background);
            if let Some(text) = typed_since {
                app.mmagent_input(MmAgentInput::MaxFilesText(text.to_owned()), &background);
            }
            answer_sent(&mut app, &background);
            assert_eq!(
                app.mmagent_draft.dirty, expected_dirty,
                "(77 taken, typed since: {typed_since:?}): expected dirty {expected_dirty} | received: {}",
                app.mmagent_draft.dirty
            );
        }
    }

    /// The box stayed empty when the status came in after the rest of the
    /// first load.
    #[test]
    fn the_box_is_filled_by_a_status_that_arrives_after_the_rest() {
        let (mut app, _service, background) = on_performance(Ok(()));
        app.snapshot = std::mem::take(&mut app.snapshot).without_hardware();
        app.load(&background);
        for name in ["load", "hardware"] {
            for message in background.run_named(name) {
                deliver(&mut app, message, &background);
            }
        }
        let reported = reported_files(&app).to_string();
        assert_eq!(
            app.mmagent_draft.text, reported,
            "(status in last): expected {reported} in the box | received: {:?}",
            app.mmagent_draft.text
        );
    }

    #[test]
    fn apply_again_sends_once_until_answered() {
        let (mut app, service, background) = on_performance(Ok(()));
        app.mmagent_input(MmAgentInput::ApplyAgain, &background);
        app.mmagent_input(MmAgentInput::ApplyAgain, &background);
        answer_sent(&mut app, &background);
        let received = service.received();
        assert_eq!(
            received,
            [Request::ApplyMmAgent],
            "(two clicks on Apply again): expected one request | received: {received:?}"
        );
    }
}
