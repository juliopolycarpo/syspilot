//! Windows memory management (`MMAgent`): prefetching, application
//! prelaunch, memory compression, the operation recorder and page combining.
//!
//! These are the user's own values, like the power and time-and-language
//! options: the service reports what `Get-MMAgent` finds in an
//! [`MmAgentStatus`], changes it on an [`MmAgentChange`] and keeps what the
//! profile's [`MmAgentConfig`] asks for.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::invalid::{InvalidField, invalid};
use crate::message::SystemError;

/// Smallest `MaxOperationAPIFiles` value `Set-MMAgent` accepts.
pub const MIN_OPERATION_API_FILES: u32 = 1;
/// Largest `MaxOperationAPIFiles` value `Set-MMAgent` accepts.
pub const MAX_OPERATION_API_FILES: u32 = 8192;
/// What the Performance page and the history say when SysPilot stopped
/// putting the settings back because something kept changing them
/// ([`MmAgentStatus::held_back`]).
pub const HELD_BACK_TEXT: &str = "Something kept changing the memory management settings, so SysPilot stopped putting them back until the PC restarts or wakes up, or you apply them again.";

/// Checks that `count` is within `1..=8192`.
pub fn validate_max_operation_api_files(count: u32) -> Result<(), InvalidField> {
    if (MIN_OPERATION_API_FILES..=MAX_OPERATION_API_FILES).contains(&count) {
        Ok(())
    } else {
        Err(invalid("max-operation-api-files", "1 to 8192", count))
    }
}

/// The six settings `Get-MMAgent` reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct MmAgentSettings {
    /// Application launch prefetching (`-ApplicationLaunchPrefetching`).
    pub application_launch_prefetching: bool,
    /// Application prelaunch (`-ApplicationPreLaunch`).
    pub application_pre_launch: bool,
    /// Memory compression (`-MemoryCompression`).
    pub memory_compression: bool,
    /// Operation Recorder API (`-OperationAPI`).
    pub operation_api: bool,
    /// Page combining (`-PageCombining`).
    pub page_combining: bool,
    /// Maximum `.pf` files stored for Operation Recorder scenarios
    /// (`-MaxOperationAPIFiles`, `1..=8192`).
    pub max_operation_api_files: u32,
}

impl MmAgentSettings {
    /// Checks every field.
    pub fn validate(&self) -> Result<(), InvalidField> {
        validate_max_operation_api_files(self.max_operation_api_files)
    }

    /// Returns a copy of `self` with every field present in `config`
    /// overriding the corresponding field in `self`.
    pub fn with_config(&self, config: &MmAgentConfig) -> Self {
        Self {
            application_launch_prefetching: config
                .application_launch_prefetching
                .unwrap_or(self.application_launch_prefetching),
            application_pre_launch: config
                .application_pre_launch
                .unwrap_or(self.application_pre_launch),
            memory_compression: config.memory_compression.unwrap_or(self.memory_compression),
            operation_api: config.operation_api.unwrap_or(self.operation_api),
            page_combining: config.page_combining.unwrap_or(self.page_combining),
            max_operation_api_files: config
                .max_operation_api_files
                .unwrap_or(self.max_operation_api_files),
        }
    }

    /// Takes in the value `change` sets. Keeping or not isn't a setting.
    pub fn set(&mut self, change: &MmAgentChange) {
        match *change {
            MmAgentChange::ApplicationLaunchPrefetching(value) => {
                self.application_launch_prefetching = value
            }
            MmAgentChange::ApplicationPreLaunch(value) => self.application_pre_launch = value,
            MmAgentChange::MemoryCompression(value) => self.memory_compression = value,
            MmAgentChange::OperationApi(value) => self.operation_api = value,
            MmAgentChange::PageCombining(value) => self.page_combining = value,
            MmAgentChange::MaxOperationApiFiles(value) => self.max_operation_api_files = value,
            MmAgentChange::Keep(_) => {}
        }
    }

    /// Which fields differ between `self` (current) and `target` (desired).
    pub fn differing_parts(&self, target: &Self) -> Vec<MmAgentPart> {
        let mut parts = Vec::new();
        if self.application_launch_prefetching != target.application_launch_prefetching {
            parts.push(MmAgentPart::ApplicationLaunchPrefetching);
        }
        if self.application_pre_launch != target.application_pre_launch {
            parts.push(MmAgentPart::ApplicationPreLaunch);
        }
        if self.memory_compression != target.memory_compression {
            parts.push(MmAgentPart::MemoryCompression);
        }
        if self.operation_api != target.operation_api {
            parts.push(MmAgentPart::OperationApi);
        }
        if self.page_combining != target.page_combining {
            parts.push(MmAgentPart::PageCombining);
        }
        if self.max_operation_api_files != target.max_operation_api_files {
            parts.push(MmAgentPart::MaxOperationApiFiles);
        }
        parts
    }
}

/// What the profile asks of the MMAgent settings.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", default)]
pub struct MmAgentConfig {
    /// Whether SysPilot keeps the settings below: applies them again when
    /// the service starts and when the PC wakes, and puts them back when
    /// something else changes them. Off, a change is made once.
    pub enforce: bool,
    /// Kept value for `-ApplicationLaunchPrefetching`.
    pub application_launch_prefetching: Option<bool>,
    /// Kept value for `-ApplicationPreLaunch`.
    pub application_pre_launch: Option<bool>,
    /// Kept value for `-MemoryCompression`.
    pub memory_compression: Option<bool>,
    /// Kept value for `-OperationAPI`.
    pub operation_api: Option<bool>,
    /// Kept value for `-PageCombining`.
    pub page_combining: Option<bool>,
    /// Kept value for `-MaxOperationAPIFiles`.
    pub max_operation_api_files: Option<u32>,
}

impl MmAgentConfig {
    /// Checks every field.
    pub fn validate(&self) -> Result<(), InvalidField> {
        if let Some(count) = self.max_operation_api_files {
            validate_max_operation_api_files(count)?;
        }
        Ok(())
    }

    /// Keeps the value `change` sets. Leaves `enforce` alone.
    pub fn set(&mut self, change: &MmAgentChange) {
        match *change {
            MmAgentChange::ApplicationLaunchPrefetching(value) => {
                self.application_launch_prefetching = Some(value)
            }
            MmAgentChange::ApplicationPreLaunch(value) => self.application_pre_launch = Some(value),
            MmAgentChange::MemoryCompression(value) => self.memory_compression = Some(value),
            MmAgentChange::OperationApi(value) => self.operation_api = Some(value),
            MmAgentChange::PageCombining(value) => self.page_combining = Some(value),
            MmAgentChange::MaxOperationApiFiles(value) => {
                self.max_operation_api_files = Some(value)
            }
            MmAgentChange::Keep(_) => {}
        }
    }

    /// Stores every field from `settings` into `self`.
    pub fn capture(&mut self, settings: &MmAgentSettings) {
        self.application_launch_prefetching = Some(settings.application_launch_prefetching);
        self.application_pre_launch = Some(settings.application_pre_launch);
        self.memory_compression = Some(settings.memory_compression);
        self.operation_api = Some(settings.operation_api);
        self.page_combining = Some(settings.page_combining);
        self.max_operation_api_files = Some(settings.max_operation_api_files);
    }

    /// Drops every stored setting value while leaving `enforce` untouched.
    pub fn clear_values(&mut self) {
        self.application_launch_prefetching = None;
        self.application_pre_launch = None;
        self.memory_compression = None;
        self.operation_api = None;
        self.page_combining = None;
        self.max_operation_api_files = None;
    }

    /// Whether any setting value is stored.
    pub fn has_any_value(&self) -> bool {
        self.application_launch_prefetching.is_some()
            || self.application_pre_launch.is_some()
            || self.memory_compression.is_some()
            || self.operation_api.is_some()
            || self.page_combining.is_some()
            || self.max_operation_api_files.is_some()
    }
}

/// One of the six MMAgent settings, for history lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MmAgentPart {
    /// Application launch prefetching.
    ApplicationLaunchPrefetching,
    /// Application prelaunch.
    ApplicationPreLaunch,
    /// Memory compression.
    MemoryCompression,
    /// Operation Recorder API.
    OperationApi,
    /// Page combining.
    PageCombining,
    /// Maximum Operation Recorder files.
    MaxOperationApiFiles,
}

impl MmAgentPart {
    /// The English name used in command-line history output.
    pub fn english(self) -> &'static str {
        match self {
            Self::ApplicationLaunchPrefetching => "application launch prefetching",
            Self::ApplicationPreLaunch => "application prelaunch",
            Self::MemoryCompression => "memory compression",
            Self::OperationApi => "operation recorder",
            Self::PageCombining => "page combining",
            Self::MaxOperationApiFiles => "maximum operation recorder files",
        }
    }
}

/// One change asked from the Performance page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MmAgentChange {
    /// Turn keeping these settings on or off.
    Keep(bool),
    /// Turn `-ApplicationLaunchPrefetching` on or off.
    ApplicationLaunchPrefetching(bool),
    /// Turn `-ApplicationPreLaunch` on or off.
    ApplicationPreLaunch(bool),
    /// Turn `-MemoryCompression` on or off.
    MemoryCompression(bool),
    /// Turn `-OperationAPI` on or off.
    OperationApi(bool),
    /// Turn `-PageCombining` on or off.
    PageCombining(bool),
    /// Set `-MaxOperationAPIFiles` (`1..=8192`).
    MaxOperationApiFiles(u32),
}

impl MmAgentChange {
    /// Checks the change's value.
    pub fn validate(&self) -> Result<(), InvalidField> {
        if let Self::MaxOperationApiFiles(count) = self {
            validate_max_operation_api_files(*count)?;
        }
        Ok(())
    }
}

/// Why reading or setting MMAgent values failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MmAgentFailure {
    /// PowerShell didn't finish within `seconds`.
    TimedOut {
        /// Time limit in seconds.
        seconds: u64,
    },
    /// PowerShell couldn't be started.
    NotStarted(SystemError),
    /// PowerShell exited with a non-zero status code.
    ExitCode(i64),
    /// `Get-MMAgent` output couldn't be parsed or was out of range.
    BadOutput,
}

impl fmt::Display for MmAgentFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TimedOut { seconds } => {
                write!(f, "timed out after {seconds} s")
            }
            Self::NotStarted(error) => write!(f, "couldn't start PowerShell ({error})"),
            Self::ExitCode(code) => write!(f, "PowerShell exited with {code}"),
            Self::BadOutput => f.write_str("couldn't read Get-MMAgent output"),
        }
    }
}

/// Something that went wrong reading or keeping MMAgent settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MmAgentProblem {
    /// Reading current values failed.
    ReadFailed(MmAgentFailure),
    /// Applying or putting back settings failed.
    ApplyFailed(MmAgentFailure),
    /// Windows refused to change these settings on this PC ("The request
    /// is not supported", error 50), as build 26300 does for the operation
    /// recorder and application launch prefetching. The others were applied.
    Unsupported(Vec<MmAgentPart>),
}

impl fmt::Display for MmAgentProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReadFailed(failure) => {
                write!(f, "Couldn't read memory management settings: {failure}.")
            }
            Self::ApplyFailed(failure) => {
                write!(f, "Couldn't apply memory management settings: {failure}.")
            }
            Self::Unsupported(parts) => {
                let names: Vec<&str> = parts.iter().map(|part| part.english()).collect();
                let list = match names.as_slice() {
                    [] => String::new(),
                    [only] => (*only).to_owned(),
                    [first @ .., last] => format!("{} and {last}", first.join(", ")),
                };
                write!(f, "Windows doesn't let SysPilot change the {list} on this PC.")
            }
        }
    }
}

/// What the service reports about the machine's MMAgent settings.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MmAgentStatus {
    /// Current values reported by `Get-MMAgent`, or `None` when not read yet
    /// or when reading failed.
    pub values: Option<MmAgentSettings>,
    /// Whether an MMAgent PowerShell job is currently running.
    pub busy: bool,
    /// `true` when something kept changing the settings back and SysPilot
    /// stopped restoring them until restart, wake or "apply again".
    pub held_back: bool,
    /// Problems from the latest read or apply attempt.
    pub problems: Vec<MmAgentProblem>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_settings() -> MmAgentSettings {
        MmAgentSettings {
            application_launch_prefetching: true,
            application_pre_launch: true,
            memory_compression: true,
            operation_api: true,
            page_combining: false,
            max_operation_api_files: 512,
        }
    }

    #[test]
    fn a_change_sets_its_own_field_and_no_other() {
        use MmAgentChange as Change;
        for (change, part) in [
            (
                Change::ApplicationLaunchPrefetching(false),
                MmAgentPart::ApplicationLaunchPrefetching,
            ),
            (Change::ApplicationPreLaunch(false), MmAgentPart::ApplicationPreLaunch),
            (Change::MemoryCompression(false), MmAgentPart::MemoryCompression),
            (Change::OperationApi(false), MmAgentPart::OperationApi),
            (Change::PageCombining(true), MmAgentPart::PageCombining),
            (Change::MaxOperationApiFiles(7), MmAgentPart::MaxOperationApiFiles),
        ] {
            let before = sample_settings();
            let mut settings = before.clone();
            settings.set(&change);
            assert_eq!(before.differing_parts(&settings), [part], "(settings, {change:?})");

            // The config keeps that value and nothing else.
            let mut config = MmAgentConfig::default();
            config.set(&change);
            assert_eq!(before.with_config(&config), settings, "(config, {change:?})");
        }
        let (mut settings, mut config) = (sample_settings(), MmAgentConfig::default());
        settings.set(&Change::Keep(true));
        config.set(&Change::Keep(true));
        assert_eq!((settings, config), (sample_settings(), MmAgentConfig::default()));
    }

    #[test]
    fn max_operation_api_files_range_is_1_to_8192() {
        assert!(
            validate_max_operation_api_files(0).is_err(),
            "(max-operation-api-files = 0): expected error"
        );
        assert!(
            validate_max_operation_api_files(1).is_ok(),
            "(max-operation-api-files = 1): expected ok"
        );
        assert!(
            validate_max_operation_api_files(8192).is_ok(),
            "(max-operation-api-files = 8192): expected ok"
        );
        assert!(
            validate_max_operation_api_files(8193).is_err(),
            "(max-operation-api-files = 8193): expected error"
        );
    }

    #[test]
    fn change_validation_checks_max_operation_api_files() {
        assert!(MmAgentChange::MaxOperationApiFiles(0).validate().is_err());
        assert!(MmAgentChange::MaxOperationApiFiles(8193).validate().is_err());
        assert!(MmAgentChange::MaxOperationApiFiles(256).validate().is_ok());
        assert!(MmAgentChange::MemoryCompression(false).validate().is_ok());
    }

    #[test]
    fn config_round_trips_through_toml() {
        let mut config = MmAgentConfig { enforce: true, ..MmAgentConfig::default() };
        config.capture(&sample_settings());
        let toml_text = toml::to_string(&config).unwrap();
        let decoded: MmAgentConfig = toml::from_str(&toml_text).unwrap();
        assert_eq!(decoded, config, "(mmagent config toml): expected round-trip equality");
    }

    #[test]
    fn status_round_trips_through_postcard() {
        let status = MmAgentStatus {
            values: Some(sample_settings()),
            busy: false,
            held_back: true,
            problems: vec![MmAgentProblem::ApplyFailed(MmAgentFailure::TimedOut { seconds: 60 })],
        };
        let bytes = postcard::to_stdvec(&status).unwrap();
        let decoded: MmAgentStatus = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(decoded, status, "(mmagent status postcard): expected round-trip equality");
    }

    #[test]
    fn differing_parts_lists_only_changed_fields() {
        let current = sample_settings();
        let mut target = current.clone();
        target.memory_compression = false;
        target.max_operation_api_files = 1024;
        assert_eq!(
            current.differing_parts(&target),
            vec![MmAgentPart::MemoryCompression, MmAgentPart::MaxOperationApiFiles],
            "(differing parts): expected only MemoryCompression and MaxOperationApiFiles"
        );
    }

    /// History lines put the names mid-sentence, in the glossary's words.
    #[test]
    fn part_names_are_lower_case_and_distinct() {
        let parts = [
            MmAgentPart::ApplicationLaunchPrefetching,
            MmAgentPart::ApplicationPreLaunch,
            MmAgentPart::MemoryCompression,
            MmAgentPart::OperationApi,
            MmAgentPart::PageCombining,
            MmAgentPart::MaxOperationApiFiles,
        ];
        let names: Vec<&str> = parts.iter().map(|part| part.english()).collect();
        for name in &names {
            assert_eq!(
                *name,
                name.to_lowercase(),
                "(part name): expected lower case | received: {name:?}"
            );
        }
        let distinct: std::collections::HashSet<_> = names.iter().collect();
        assert_eq!(
            distinct.len(),
            names.len(),
            "(part names): expected six distinct names | received: {names:?}"
        );
    }
}
