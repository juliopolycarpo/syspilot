//! The operating-system surface the engine needs, as traits.
//!
//! Each trait is one narrow capability. The Win32 implementations live in
//! [`crate::win`]; the in-memory ones in [`crate::fake`] let the whole
//! enforcement logic run in tests without touching a real system.

use std::fmt;
use std::time::Duration;

use syspilot_proto::action::{CommandLine, RegData, RunAs};
use syspilot_proto::message::{Failure, SystemError, SystemErrorKind};

/// Why an OS operation failed, reduced to what the engine reacts to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OsErrorKind {
    /// Windows refused the operation. For a setting this means it is
    /// protected and the engine must report it instead of working around it.
    AccessDenied,
    /// The target (key, service, hive, session) does not exist.
    NotFound,
    /// A command ran longer than its timeout and was terminated.
    Timeout,
    /// Anything else.
    Other,
}

/// A failed OS operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OsError {
    /// What the engine should do about it.
    pub kind: OsErrorKind,
    /// The operation and its target, e.g. `write HKLM\SOFTWARE\X\Value`.
    pub context: String,
    /// Win32 error code, or 0 when there is none.
    pub code: u32,
    /// Whether `context` is the whole message, as [`OsError::stated`] builds.
    stated: bool,
}

impl OsError {
    /// Builds an error from its parts.
    pub fn new(kind: OsErrorKind, context: impl Into<String>, code: u32) -> Self {
        Self { kind, context: context.into(), code, stated: false }
    }

    /// Builds an [`OsErrorKind::Other`] error whose `context` already says
    /// what went wrong, as in `run X: expected exit code 0 | received: 1`.
    /// It prints as `context` alone: [`OsError::new`] would add `: failed`
    /// after a sentence that is already the failure.
    pub fn stated(context: impl Into<String>) -> Self {
        Self { kind: OsErrorKind::Other, context: context.into(), code: 0, stated: true }
    }
}

impl OsError {
    /// This error as the protocol sends it, for the app to word.
    pub fn system_error(&self) -> SystemError {
        let kind = match self.kind {
            OsErrorKind::AccessDenied => SystemErrorKind::AccessDenied,
            OsErrorKind::NotFound => SystemErrorKind::NotFound,
            OsErrorKind::Timeout => SystemErrorKind::TimedOut,
            OsErrorKind::Other => SystemErrorKind::Other,
        };
        SystemError { context: self.context.clone(), kind, code: self.code }
    }

    /// This error as an action's failure: a stated one keeps its words.
    pub fn failure(&self) -> Failure {
        if self.stated {
            Failure::Stated(self.context.clone())
        } else {
            Failure::System(self.system_error())
        }
    }
}

impl fmt::Display for OsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.stated {
            return f.write_str(&self.context);
        }
        let kind = match self.kind {
            OsErrorKind::AccessDenied => "access denied",
            OsErrorKind::NotFound => "not found",
            OsErrorKind::Timeout => "timed out",
            OsErrorKind::Other => "failed",
        };
        write!(f, "{}: {kind}", self.context)?;
        if self.code != 0 {
            write!(f, " (error {})", self.code)?;
        }
        Ok(())
    }
}

impl std::error::Error for OsError {}

/// A registry hive the service can reach.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Hive {
    /// `HKEY_LOCAL_MACHINE`.
    Machine,
    /// `HKEY_USERS\<SID>`: the loaded hive of one user.
    User(String),
}

impl fmt::Display for Hive {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Machine => f.write_str("HKLM"),
            Self::User(sid) => write!(f, "HKU\\{sid}"),
        }
    }
}

/// Registry value type codes used by the engine.
pub mod reg_type {
    /// `REG_SZ`.
    pub const SZ: u32 = 1;
    /// `REG_EXPAND_SZ`.
    pub const EXPAND_SZ: u32 = 2;
    /// `REG_BINARY`.
    pub const BINARY: u32 = 3;
    /// `REG_DWORD`.
    pub const DWORD: u32 = 4;
    /// `REG_MULTI_SZ`.
    pub const MULTI_SZ: u32 = 7;
    /// `REG_QWORD`.
    pub const QWORD: u32 = 11;
}

/// A registry value exactly as stored: type code and raw bytes. Keeping the
/// raw form is what makes a revert exact, whatever the original type was.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RegValue {
    /// `REG_*` type code.
    pub kind: u32,
    /// Raw data.
    pub data: Vec<u8>,
}

impl RegValue {
    /// A `REG_DWORD` value holding `value`.
    pub fn from_dword(value: u32) -> Self {
        Self { kind: reg_type::DWORD, data: value.to_le_bytes().to_vec() }
    }

    /// The stored form of `data`, or `None` for [`RegData::Absent`].
    pub fn from_data(data: &RegData) -> Option<Self> {
        let utf16 = |text: &str| -> Vec<u8> {
            text.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect()
        };
        let (kind, data) = match data {
            RegData::Dword(value) => return Some(Self::from_dword(*value)),
            RegData::Qword(value) => (reg_type::QWORD, value.to_le_bytes().to_vec()),
            RegData::Sz(text) => (reg_type::SZ, utf16(text)),
            RegData::ExpandSz(text) => (reg_type::EXPAND_SZ, utf16(text)),
            RegData::MultiSz(texts) => {
                let mut bytes: Vec<u8> = texts.iter().flat_map(|text| utf16(text)).collect();
                bytes.extend([0, 0]);
                (reg_type::MULTI_SZ, bytes)
            }
            RegData::Binary(bytes) => (reg_type::BINARY, bytes.clone()),
            RegData::Absent => return None,
        };
        Some(Self { kind, data })
    }

    /// Whether this stored value holds `desired`. Strings compare without
    /// their terminators, because writers disagree on whether to store them.
    pub fn matches(&self, desired: &RegData) -> bool {
        let Some(expected) = Self::from_data(desired) else { return false };
        if self.kind != expected.kind {
            return false;
        }
        match self.kind {
            reg_type::SZ | reg_type::EXPAND_SZ | reg_type::MULTI_SZ => {
                self.strings() == expected.strings()
            }
            _ => self.data == expected.data,
        }
    }

    /// The text of a `REG_SZ` or `REG_EXPAND_SZ` value, unexpanded.
    pub fn text(&self) -> Option<String> {
        matches!(self.kind, reg_type::SZ | reg_type::EXPAND_SZ)
            .then(|| self.strings().swap_remove(0))
    }

    /// The texts of a `REG_MULTI_SZ` value.
    pub fn texts(&self) -> Option<Vec<String>> {
        (self.kind == reg_type::MULTI_SZ).then(|| self.strings())
    }

    /// The number of a well-formed `REG_DWORD` value.
    pub fn dword(&self) -> Option<u32> {
        let bytes: [u8; 4] = self.data.as_slice().try_into().ok()?;
        (self.kind == reg_type::DWORD).then(|| u32::from_le_bytes(bytes))
    }

    /// Decodes string data into its elements (one for `REG_SZ`).
    fn strings(&self) -> Vec<String> {
        let units: Vec<u16> =
            self.data.as_chunks::<2>().0.iter().map(|pair| u16::from_le_bytes(*pair)).collect();
        let mut strings: Vec<String> =
            units.split(|unit| *unit == 0).map(String::from_utf16_lossy).collect();
        while strings.last().is_some_and(String::is_empty) {
            strings.pop();
        }
        if self.kind != reg_type::MULTI_SZ {
            // An embedded NUL ends a plain string.
            strings.truncate(1);
            if strings.is_empty() {
                strings.push(String::new());
            }
        }
        strings
    }

    /// Display form matching [`RegData`]'s, e.g. `dword:1`.
    pub fn describe(&self) -> String {
        let number = |width: usize| -> Option<u64> {
            (self.data.len() == width).then(|| {
                let mut bytes = [0u8; 8];
                bytes[..width].copy_from_slice(&self.data);
                u64::from_le_bytes(bytes)
            })
        };
        match self.kind {
            reg_type::DWORD => number(4).map(|value| format!("dword:{value}")),
            reg_type::QWORD => number(8).map(|value| format!("qword:{value}")),
            reg_type::SZ => Some(format!("sz:{:?}", self.strings()[0])),
            reg_type::EXPAND_SZ => Some(format!("expand_sz:{:?}", self.strings()[0])),
            reg_type::MULTI_SZ => Some(format!("multi_sz:{:?}", self.strings())),
            reg_type::BINARY => Some(RegData::Binary(self.data.clone()).to_string()),
            _ => None,
        }
        .unwrap_or_else(|| format!("type {} ({} bytes)", self.kind, self.data.len()))
    }
}

/// Registry access.
pub trait Registry {
    /// Reads a value. `Ok(None)` when the value or its key does not exist.
    fn read(&self, hive: &Hive, key: &str, name: &str) -> Result<Option<RegValue>, OsError>;
    /// Writes a value, creating the key and any missing parents.
    fn write(&self, hive: &Hive, key: &str, name: &str, value: &RegValue) -> Result<(), OsError>;
    /// Deletes a value. Succeeds when it is already gone.
    fn delete_value(&self, hive: &Hive, key: &str, name: &str) -> Result<(), OsError>;
    /// Whether a key exists. A hive that is not loaded reports `false`.
    fn key_exists(&self, hive: &Hive, key: &str) -> Result<bool, OsError>;
    /// Deletes a key if it has no values and no subkeys. Returns whether it
    /// was deleted. Succeeds with `false` when the key is gone or not empty.
    fn delete_key_if_empty(&self, hive: &Hive, key: &str) -> Result<bool, OsError>;
}

/// Service start type as Windows stores it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ServiceStart {
    /// Loaded by the boot loader (drivers only).
    Boot,
    /// Loaded during kernel initialisation (drivers only).
    System,
    /// Started at boot.
    Automatic,
    /// Started shortly after boot.
    AutomaticDelayed,
    /// Started on demand.
    Manual,
    /// Cannot be started.
    Disabled,
}

impl fmt::Display for ServiceStart {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Boot => "boot",
            Self::System => "system",
            Self::Automatic => "automatic",
            Self::AutomaticDelayed => "automatic (delayed)",
            Self::Manual => "manual",
            Self::Disabled => "disabled",
        })
    }
}

/// Service configuration access.
pub trait Services {
    /// The start type of `service`, or `Ok(None)` when it does not exist.
    fn start_type(&self, service: &str) -> Result<Option<ServiceStart>, OsError>;
    /// Changes the start type of `service`.
    fn set_start_type(&self, service: &str, start: ServiceStart) -> Result<(), OsError>;
}

/// AC and DC value indexes of one power setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PowerValues {
    /// Value index on AC power.
    pub ac: u32,
    /// Value index on battery.
    pub dc: u32,
}

/// Where Windows keeps the power plans and the active plan's GUID.
pub const POWER_SCHEMES_KEY: &str = r"SYSTEM\CurrentControlSet\Control\Power\User\PowerSchemes";
/// Where Windows notes whether hibernation is on.
pub const HIBERNATION_KEY: &str = r"SYSTEM\CurrentControlSet\Control\Power";
/// Where fast startup is turned on or off (`HiberbootEnabled`).
pub const FAST_STARTUP_KEY: &str = r"SYSTEM\CurrentControlSet\Control\Session Manager\Power";
/// The value under [`FAST_STARTUP_KEY`]: 1 on, 0 off.
pub const FAST_STARTUP_VALUE: &str = "HiberbootEnabled";

/// A power plan as Windows lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PowerPlan {
    /// GUID in lower-case `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx` form.
    pub guid: String,
    /// The name Windows shows.
    pub name: String,
}

/// The machine's power options: its plans, whichever is active, and the
/// machine-wide switches. Every plan can be read and written, not only the
/// active one: power actions work on each plan the machine lists. Plan and
/// setting GUIDs are passed in the textual form already validated by
/// `syspilot_proto::action::parse_guid` (`syspilot_proto::power` for plans).
pub trait PowerOptions {
    /// Every plan, in the order Windows lists them. A plan whose name can't
    /// be read is listed with its GUID as the name; only a failure to list
    /// the plans themselves is an error.
    fn plans(&self) -> Result<Vec<PowerPlan>, OsError>;
    /// The GUIDs of [`PowerOptions::plans`], in the same order, for a caller
    /// that has no use for the names: an implementation can skip reading
    /// them. Fails as `plans` does when the plans can't be listed.
    fn plan_guids(&self) -> Result<Vec<String>, OsError> {
        Ok(self.plans()?.into_iter().map(|plan| plan.guid).collect())
    }
    /// The GUID of the active plan.
    fn active_plan(&self) -> Result<String, OsError>;
    /// Makes `plan` the active plan.
    fn set_active_plan(&self, plan: &str) -> Result<(), OsError>;
    /// A setting's values in `plan`, or `Ok(None)` when the plan has no such
    /// setting.
    fn read_value(
        &self,
        plan: &str,
        subgroup: &str,
        setting: &str,
    ) -> Result<Option<PowerValues>, OsError>;
    /// Writes a setting's values in `plan`; `None` leaves that power source
    /// alone. A change to the active plan takes effect at once.
    fn write_value(
        &self,
        plan: &str,
        subgroup: &str,
        setting: &str,
        ac: Option<u32>,
        dc: Option<u32>,
    ) -> Result<(), OsError>;
    /// Makes a copy of `from` named `name` and returns its GUID.
    fn create_plan(&self, from: &str, name: &str) -> Result<String, OsError>;
    /// Renames `plan`.
    fn rename_plan(&self, plan: &str, name: &str) -> Result<(), OsError>;
    /// Deletes `plan`. Windows refuses the active plan.
    fn delete_plan(&self, plan: &str) -> Result<(), OsError>;
    /// Whether the PC runs on battery now. An unknown source reads as
    /// plugged in.
    fn on_battery(&self) -> bool;
    /// What the machine has that power settings depend on.
    fn hardware(&self) -> syspilot_proto::power::PowerHardware;
    /// Whether hibernation is on.
    fn hibernation(&self) -> Result<bool, OsError>;
    /// Turns hibernation on or off, which creates or removes the
    /// hibernation file.
    fn set_hibernation(&self, on: bool) -> Result<(), OsError>;
    /// Whether fast startup is on.
    fn fast_startup(&self) -> Result<bool, OsError>;
    /// Turns fast startup on or off.
    fn set_fast_startup(&self, on: bool) -> Result<(), OsError>;
}

/// Runs user-defined commands.
pub trait Launcher {
    /// Runs `command` to completion and returns its exit code. A command
    /// still running after `timeout` is terminated and reported as
    /// [`OsErrorKind::Timeout`]. Every process the command started ends when
    /// it returns, also when it finished in time: a command must not start
    /// something meant to keep running. [`RunAs::User`] without a logged-on
    /// user is [`OsErrorKind::NotFound`].
    fn run(&self, command: &CommandLine, run_as: RunAs, timeout: Duration) -> Result<i32, OsError>;
    /// Runs `command` as the user with `sid`, in a session of theirs (the
    /// active one first), like [`Launcher::run`] otherwise. A user who isn't
    /// signed in is [`OsErrorKind::NotFound`].
    fn run_as_user(
        &self,
        sid: &str,
        command: &CommandLine,
        timeout: Duration,
    ) -> Result<i32, OsError>;
    /// Runs `command` to completion and returns its exit code and up to
    /// `max_bytes` of standard output. Behaves like [`Launcher::run`]
    /// otherwise.
    fn run_output(
        &self,
        command: &CommandLine,
        run_as: RunAs,
        timeout: Duration,
        max_bytes: usize,
    ) -> Result<(i32, Vec<u8>), OsError>;
}

/// Where Windows keeps the time zone.
pub const TIME_ZONE_KEY: &str = r"SYSTEM\CurrentControlSet\Control\TimeZoneInformation";
/// The service that sets the time zone from the PC's location.
pub const AUTO_TIME_ZONE_SERVICE: &str = "tzautoupdate";
/// Where the Windows Time service keeps how it gets the time (`Type`).
pub const TIME_SERVICE_PARAMETERS_KEY: &str =
    r"SYSTEM\CurrentControlSet\Services\W32Time\Parameters";
/// Where a user's languages, keyboards and formats are kept, under their
/// hive.
pub const USER_INTERNATIONAL_KEY: &str = r"Control Panel\International";
/// Where a user's display language is kept, under their hive.
pub const USER_DESKTOP_KEY: &str = r"Control Panel\Desktop";

/// A user's language settings as Windows keeps them.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UserLanguageSettings {
    /// The languages, preferred first, with their keyboards.
    pub languages: Vec<syspilot_proto::region::Language>,
    /// The keyboard the user chose to start with, if any.
    pub default_keyboard: Option<String>,
    /// The display language the user chose, if any.
    pub display_language: Option<String>,
    /// The regional format.
    pub format: Option<String>,
    /// The country or region.
    pub location: Option<u32>,
}

/// The machine's time settings, a user's language settings and the lists to
/// pick them from. Setting a user's languages takes a process of theirs,
/// which is not here: see [`Launcher::run_as_user`].
pub trait TimeAndLanguage {
    /// The time zone's ID, as Windows names its key.
    fn time_zone(&self) -> Result<String, OsError>;
    /// Sets the time zone by its ID.
    fn set_time_zone(&self, id: &str) -> Result<(), OsError>;
    /// Whether Windows sets the time zone from the PC's location.
    fn auto_time_zone(&self) -> Result<bool, OsError>;
    /// Turns setting the time zone automatically on or off.
    fn set_auto_time_zone(&self, on: bool) -> Result<(), OsError>;
    /// Whether Windows sets the clock from the internet.
    fn auto_time(&self) -> Result<bool, OsError>;
    /// Turns setting the clock automatically on or off.
    fn set_auto_time(&self, on: bool) -> Result<(), OsError>;
    /// The language settings of the user with `sid`. A user whose hive is
    /// not loaded, because they aren't signed in, is
    /// [`OsErrorKind::NotFound`].
    fn user_settings(&self, sid: &str) -> Result<UserLanguageSettings, OsError>;
    /// The tags of the display languages installed. Empty when they can't
    /// be listed.
    fn display_languages(&self) -> Vec<String>;
    /// Whether the clock is still off by more than the Windows Time service
    /// may correct (`MaxPosPhaseCorrection`, `MaxNegPhaseCorrection`), as it
    /// logged when it refused. `w32tm /resync` ends with 0 all the same.
    fn correction_refused(&self) -> Result<bool, OsError>;
}

/// Logged-on users.
pub trait Sessions {
    /// The sessions with a user logged on interactively, each with its ID and
    /// the SID of that user.
    fn interactive_sessions(&self) -> Vec<(u32, String)>;

    /// SIDs of the users whose registry hives are loaded because they are
    /// logged on interactively, sorted, each once.
    fn interactive_user_sids(&self) -> Vec<String> {
        let mut sids: Vec<String> =
            self.interactive_sessions().into_iter().map(|(_, sid)| sid).collect();
        sids.sort();
        sids.dedup();
        sids
    }
}

/// Time source.
pub trait Clock {
    /// Monotonic time since an arbitrary fixed point.
    fn monotonic(&self) -> Duration;
    /// Wall-clock seconds since the Unix epoch.
    fn unix_secs(&self) -> u64;
}

/// Everything the engine needs from the operating system.
pub struct Os {
    /// Registry access.
    pub registry: Box<dyn Registry>,
    /// Service configuration.
    pub services: Box<dyn Services>,
    /// Power plans and settings.
    pub power: Box<dyn PowerOptions>,
    /// Command execution.
    pub launcher: Box<dyn Launcher>,
    /// Logged-on users.
    pub sessions: Box<dyn Sessions>,
    /// Time.
    pub clock: Box<dyn Clock>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_converts_to_the_stored_form() {
        let dword = RegValue::from_data(&RegData::Dword(0x0102_0304)).unwrap();
        assert_eq!(dword, RegValue { kind: reg_type::DWORD, data: vec![4, 3, 2, 1] });

        let text = RegValue::from_data(&RegData::Sz("ab".into())).unwrap();
        assert_eq!(text.data, [0x61, 0, 0x62, 0, 0, 0]);

        let multi = RegValue::from_data(&RegData::MultiSz(vec!["a".into(), "b".into()])).unwrap();
        assert_eq!(multi.data, [0x61, 0, 0, 0, 0x62, 0, 0, 0, 0, 0]);

        assert_eq!(RegValue::from_data(&RegData::Absent), None);
    }

    #[test]
    fn matching_requires_the_same_type() {
        let stored = RegValue { kind: reg_type::QWORD, data: 1u64.to_le_bytes().to_vec() };
        assert!(stored.matches(&RegData::Qword(1)));
        assert!(!stored.matches(&RegData::Dword(1)));
        assert!(!stored.matches(&RegData::Absent));
    }

    #[test]
    fn strings_match_with_or_without_a_terminator() {
        let unterminated = RegValue { kind: reg_type::SZ, data: vec![0x61, 0] };
        let terminated = RegValue { kind: reg_type::SZ, data: vec![0x61, 0, 0, 0] };
        assert!(unterminated.matches(&RegData::Sz("a".into())));
        assert!(terminated.matches(&RegData::Sz("a".into())));
        assert!(!terminated.matches(&RegData::Sz("b".into())));
        assert!(!terminated.matches(&RegData::ExpandSz("a".into())));
    }

    #[test]
    fn empty_string_matches_empty_data() {
        let empty = RegValue { kind: reg_type::SZ, data: vec![] };
        assert!(empty.matches(&RegData::Sz(String::new())));
    }

    #[test]
    fn multi_strings_compare_element_wise() {
        let stored = RegValue::from_data(&RegData::MultiSz(vec!["a".into(), "b".into()])).unwrap();
        assert!(stored.matches(&RegData::MultiSz(vec!["a".into(), "b".into()])));
        assert!(!stored.matches(&RegData::MultiSz(vec!["a".into()])));
    }

    #[test]
    fn describe_matches_the_desired_data_notation() {
        for data in [
            RegData::Dword(3),
            RegData::Qword(9),
            RegData::Sz("x y".into()),
            RegData::ExpandSz("%TEMP%".into()),
            RegData::MultiSz(vec!["a".into(), "b".into()]),
            RegData::Binary(vec![0xde, 0xad]),
        ] {
            let stored = RegValue::from_data(&data).unwrap();
            assert_eq!(stored.describe(), data.to_string());
        }
    }

    #[test]
    fn a_dword_built_from_a_number_is_the_stored_form_of_that_data() {
        assert_eq!(
            Some(RegValue::from_dword(0x0102_0304)),
            RegValue::from_data(&RegData::Dword(0x0102_0304)),
            "(from_dword vs from_data): expected the same stored form"
        );
        assert_eq!(
            RegValue::from_dword(1),
            RegValue { kind: reg_type::DWORD, data: vec![1, 0, 0, 0] },
            "(from_dword): expected a little-endian REG_DWORD"
        );
    }

    #[test]
    fn values_are_read_back_only_as_the_type_they_are() {
        let text = RegValue::from_data(&RegData::Sz("pt-BR".into())).unwrap();
        assert_eq!(text.text().as_deref(), Some("pt-BR"), "(sz): expected its text");
        assert_eq!(text.texts(), None, "(sz): expected no list from a plain string");
        let list = RegValue::from_data(&RegData::MultiSz(vec!["pt-BR".into(), "en-US".into()]));
        let list = list.unwrap();
        assert_eq!(
            list.texts(),
            Some(vec!["pt-BR".to_owned(), "en-US".to_owned()]),
            "(multi_sz): expected its strings in order"
        );
        assert_eq!(list.text(), None, "(multi_sz): expected no plain string");
        let number = RegValue::from_data(&RegData::Dword(2)).unwrap();
        assert_eq!(number.dword(), Some(2), "(dword): expected its number");
        assert_eq!(text.dword(), None, "(sz): expected no number");
        let short = RegValue { kind: reg_type::DWORD, data: vec![1, 2] };
        assert_eq!(short.dword(), None, "(dword of 2 bytes): expected no number");
        let empty = RegValue { kind: reg_type::SZ, data: vec![] };
        assert_eq!(empty.text().as_deref(), Some(""), "(empty sz): expected an empty string");
    }

    #[test]
    fn malformed_or_unknown_values_are_described_by_type_and_size() {
        let short_dword = RegValue { kind: reg_type::DWORD, data: vec![1, 2] };
        assert_eq!(short_dword.describe(), "type 4 (2 bytes)");
        let link = RegValue { kind: 6, data: vec![0; 10] };
        assert_eq!(link.describe(), "type 6 (10 bytes)");
    }

    #[test]
    fn error_display_names_the_operation_and_code() {
        let error = OsError::new(OsErrorKind::AccessDenied, r"write HKLM\SOFTWARE\X\Value", 5);
        assert_eq!(error.to_string(), r"write HKLM\SOFTWARE\X\Value: access denied (error 5)");
    }

    #[test]
    fn other_errors_that_name_an_operation_keep_the_failed_suffix() {
        let with_code = OsError::new(OsErrorKind::Other, r"open key HKLM\SOFTWARE\X", 87);
        assert_eq!(
            with_code.to_string(),
            r"open key HKLM\SOFTWARE\X: failed (error 87)",
            "(operation with a Win32 code): expected the suffix and the code"
        );
        let without_code = OsError::new(OsErrorKind::Other, r"open key HKLM\SOFTWARE\X", 0);
        assert_eq!(
            without_code.to_string(),
            r"open key HKLM\SOFTWARE\X: failed",
            "(operation without a code): expected the suffix alone"
        );
    }

    #[test]
    fn a_stated_error_prints_its_context_alone() {
        let error = OsError::stated("run C:\\apply.exe: expected exit code 0 | received: 1");
        assert_eq!(
            error.to_string(),
            r"run C:\apply.exe: expected exit code 0 | received: 1",
            "(stated error): expected no suffix after a sentence that is the failure"
        );
        assert_eq!(error.kind, OsErrorKind::Other, "(stated error): expected the Other kind");
        assert_eq!(error.code, 0, "(stated error): expected no code");
    }
}
