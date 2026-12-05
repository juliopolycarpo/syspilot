//! What the Memory management controls on the Performance page do.

use syspilot_proto::message::Request;
use syspilot_proto::mmagent::{MmAgentChange, MmAgentConfig, MmAgentStatus};

use super::{Action, App, Background};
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
        self.can_change() && !self.settling.is_out(MAX_FILES_REQUEST)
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
                        self.mmagent_draft.dirty = false;
                        self.send(
                            Some(MAX_FILES_REQUEST.to_owned()),
                            Request::ChangeMmAgent(MmAgentChange::MaxOperationApiFiles(count)),
                            background,
                        );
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
