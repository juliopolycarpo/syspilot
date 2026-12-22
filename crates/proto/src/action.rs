//! The action model: one enforceable unit of system state.
//!
//! These types appear in three places: the tweak catalog (TOML), the
//! profile (TOML) and IPC frames (`postcard`). `postcard` is not
//! self-describing, so the types use only externally tagged enums and no
//! `skip_serializing_if`, `flatten` or `untagged` attributes.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::invalid::{InvalidField, invalid};

/// Shortest allowed interval trigger. Anything faster is a polling loop,
/// which the overhead budget forbids.
pub const MIN_INTERVAL_SECS: u32 = 60;
/// Longest a command action may run before it is terminated.
pub const MAX_COMMAND_TIMEOUT_SECS: u32 = 3600;

/// One enforceable unit: what to detect, apply and revert.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Action {
    /// A registry value.
    Registry(RegistryAction),
    /// The start type of a Windows service.
    Service(ServiceAction),
    /// A power setting, kept in every power plan.
    Power(PowerAction),
    /// A user-defined command.
    Command(CommandAction),
}

/// Whose registry hive a registry action targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Scope {
    /// `HKEY_LOCAL_MACHINE`.
    Machine,
    /// `HKEY_CURRENT_USER` of every interactively logged-on user, written by
    /// the service through `HKEY_USERS\<SID>`.
    User,
}

/// A registry value and the data it must hold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistryAction {
    /// Hive the key lives in.
    pub scope: Scope,
    /// Key path relative to the hive root, without a leading backslash.
    pub key: String,
    /// Value name. Empty means the key's default value.
    pub name: String,
    /// Desired data.
    pub data: RegData,
}

/// Desired content of a registry value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RegData {
    /// `REG_DWORD`.
    Dword(u32),
    /// `REG_QWORD`.
    Qword(u64),
    /// `REG_SZ`.
    Sz(String),
    /// `REG_EXPAND_SZ`.
    ExpandSz(String),
    /// `REG_MULTI_SZ`.
    MultiSz(Vec<String>),
    /// `REG_BINARY`.
    Binary(Vec<u8>),
    /// The value must not exist.
    Absent,
}

/// A service and the start type it must have.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceAction {
    /// Service key name (not the display name).
    pub service: String,
    /// Desired start type.
    pub start: StartType,
}

/// Start types an action may set. Boot and system start are driver-only and
/// deliberately not offered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StartType {
    /// Started at boot.
    Automatic,
    /// Started shortly after boot.
    AutomaticDelayed,
    /// Started on demand.
    Manual,
    /// Cannot be started.
    Disabled,
}

/// A power setting, addressed by its subgroup and setting GUIDs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PowerAction {
    /// Subgroup GUID, in `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx` form.
    pub subgroup: String,
    /// Setting GUID, same form.
    pub setting: String,
    /// Desired value index on AC power, if enforced.
    pub ac: Option<u32>,
    /// Desired value index on battery, if enforced.
    pub dc: Option<u32>,
}

/// Account a command runs under.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RunAs {
    /// LocalSystem, in session 0.
    System,
    /// The interactively logged-on user, in their session.
    User,
}

/// An executable with its arguments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandLine {
    /// Absolute path of the executable. A leading `%Variable%` is expanded
    /// by the service, from the environment the command runs in: the
    /// logged-on user's for [`RunAs::User`] (so `%LOCALAPPDATA%` is theirs,
    /// not the system profile's), the service's own for [`RunAs::System`].
    /// A variable that isn't set stays as written.
    pub program: String,
    /// Arguments, passed without shell interpretation: no `%Variable%` in
    /// them is expanded.
    #[serde(default)]
    pub args: Vec<String>,
}

/// A command that reports whether the desired state already holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct CommandCheck {
    /// Command to run.
    pub command: CommandLine,
    /// Exit code that means "already compliant".
    #[serde(default)]
    pub expect_exit: i32,
}

/// A user-defined command action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct CommandAction {
    /// Command that brings the system into the desired state.
    pub apply: CommandLine,
    /// Account to run every command of this action under.
    pub run_as: RunAs,
    /// Seconds before a running command is terminated.
    pub timeout_secs: u32,
    /// Optional detection command. Without one the action is applied on
    /// every trigger and never reports drift.
    pub check: Option<CommandCheck>,
    /// Optional command that undoes `apply`, run on revert.
    pub undo: Option<CommandLine>,
}

/// When an action is (re-)evaluated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Trigger {
    /// When the service starts, which is at boot.
    Boot,
    /// When a user logs on.
    Logon,
    /// When the machine resumes from sleep or hibernation.
    Resume,
    /// When the underlying state changes (registry notification).
    Change,
    /// Every this many seconds.
    Interval(u32),
}

/// Length as Windows counts it for registry and service names: in UTF-16
/// units, not bytes. `len()` would refuse 100 three-byte characters as 300.
fn windows_length(text: &str) -> usize {
    text.encode_utf16().count()
}

impl Action {
    /// Checks every field against the shape the service accepts.
    pub fn validate(&self) -> Result<(), InvalidField> {
        match self {
            Self::Registry(action) => action.validate(),
            Self::Service(action) => action.validate(),
            Self::Power(action) => action.validate(),
            Self::Command(action) => action.validate(),
        }
    }

    /// Whether the action targets per-user state and therefore needs a
    /// logged-on user to be applied.
    pub fn is_per_user(&self) -> bool {
        match self {
            Self::Registry(action) => action.scope == Scope::User,
            Self::Command(action) => action.run_as == RunAs::User,
            Self::Service(_) | Self::Power(_) => false,
        }
    }

    /// This action writing `value` in place of its number: the data of a
    /// `REG_DWORD`, or the index of a power setting for the sources it
    /// manages. `None` for an action that doesn't hold a number.
    pub fn with_value(&self, value: u32) -> Option<Self> {
        match self {
            Self::Registry(action) if matches!(action.data, RegData::Dword(_)) => {
                Some(Self::Registry(RegistryAction {
                    data: RegData::Dword(value),
                    ..action.clone()
                }))
            }
            Self::Power(action) => Some(Self::Power(PowerAction {
                ac: action.ac.map(|_| value),
                dc: action.dc.map(|_| value),
                ..action.clone()
            })),
            Self::Registry(_) | Self::Service(_) | Self::Command(_) => None,
        }
    }

    /// Whether the original state can be restored exactly on revert.
    pub fn is_reversible(&self) -> bool {
        match self {
            Self::Registry(_) | Self::Service(_) | Self::Power(_) => true,
            Self::Command(action) => action.undo.is_some(),
        }
    }

    /// Triggers used when a definition does not list any: evaluate at boot
    /// (or logon for per-user state) and whenever the state changes.
    pub fn default_triggers(&self) -> Vec<Trigger> {
        match self {
            Self::Command(action) if action.run_as == RunAs::User => vec![Trigger::Logon],
            Self::Command(_) => vec![Trigger::Boot],
            _ if self.is_per_user() => vec![Trigger::Logon, Trigger::Change],
            _ => vec![Trigger::Boot, Trigger::Change],
        }
    }

    /// The one thing both actions set when they set it to different data:
    /// the registry value, the service's start type or the power setting,
    /// described as [`Action::describe`] does but without the data. `None`
    /// when they set different things, or the same thing to the same data, or
    /// when the action has no single target (a command).
    ///
    /// Two actions that clash fight: each restore by one is drift to the
    /// other. Names compare as Windows does for the registry and service
    /// names (ignoring case, Unicode letters included); a power setting is
    /// told by its GUIDs, and its plugged in and on battery values clash
    /// separately. A registry action on a service's own `Start` or
    /// `DelayedAutostart` value (`SYSTEM\CurrentControlSet\Services\<name>`)
    /// and a service action on the same service set one thing, and are
    /// compared as one: the service action writes `DelayedAutostart` too, for
    /// an automatic start. The service action names the target then. A key
    /// under `SYSTEM\ControlSet001` is read as the one under
    /// `CurrentControlSet`: the current control set is 1 on a machine that
    /// started normally, and a refusal that isn't needed is the safer error.
    pub fn conflict_target(&self, other: &Action) -> Option<String> {
        match (self, other) {
            (Self::Registry(a), Self::Registry(b)) => {
                let same_value = a.scope == b.scope
                    && same_key(a.scope, &a.key, &b.key)
                    && same_name(&a.name, &b.name);
                (same_value && a.data != b.data).then(|| a.target_path())
            }
            (Self::Service(a), Self::Service(b)) => (same_name(&a.service, &b.service)
                && a.start != b.start)
                .then(|| format!("Service {} start type", a.service)),
            (Self::Registry(registry), Self::Service(service))
            | (Self::Service(service), Self::Registry(registry)) => {
                registry.start_clashes_with(service)
            }
            (Self::Power(a), Self::Power(b)) => {
                let same_setting = matches!(
                    (parse_guid(&a.subgroup), parse_guid(&a.setting)),
                    (Some(subgroup), Some(setting))
                        if parse_guid(&b.subgroup) == Some(subgroup)
                            && parse_guid(&b.setting) == Some(setting)
                );
                // A source one of them leaves alone is not in dispute.
                let differs =
                    |x: Option<u32>, y: Option<u32>| x.zip(y).is_some_and(|(x, y)| x != y);
                (same_setting && (differs(a.ac, b.ac) || differs(a.dc, b.dc)))
                    .then(|| format!("Power setting {}/{}", a.subgroup, a.setting))
            }
            _ => None,
        }
    }

    /// Whether both actions write the very same state, whatever the data:
    /// one registry value of one hive, one service's start type, or one power
    /// setting with a source (plugged in or on battery) both manage. Where
    /// the same user's hive or the same plan applies is up to the caller,
    /// which knows the targets.
    ///
    /// Narrower than [`Action::conflict_target`] on purpose: a registry
    /// `Start` value and a service action are one thing to Windows but
    /// keep their originals in different shapes, so they don't share. They
    /// [overlap](Action::overlaps_state_with) instead.
    pub fn shares_state_with(&self, other: &Action) -> bool {
        match (self, other) {
            (Self::Registry(a), Self::Registry(b)) => {
                a.scope == b.scope && same_name(&a.key, &b.key) && same_name(&a.name, &b.name)
            }
            (Self::Service(a), Self::Service(b)) => same_name(&a.service, &b.service),
            (Self::Power(a), Self::Power(b)) => {
                let same_setting = matches!(
                    (parse_guid(&a.subgroup), parse_guid(&a.setting)),
                    (Some(subgroup), Some(setting))
                        if parse_guid(&b.subgroup) == Some(subgroup)
                            && parse_guid(&b.setting) == Some(setting)
                );
                same_setting
                    && ((a.ac.is_some() && b.ac.is_some()) || (a.dc.is_some() && b.dc.is_some()))
            }
            _ => false,
        }
    }

    /// Whether both actions write one piece of state without
    /// [sharing](Action::shares_state_with) it as the same kind of value, so
    /// that neither one's saved original can be handed to the other as it is:
    ///
    /// - a registry value of a service's own key (`Start` or
    ///   `DelayedAutostart`) and a service action on that service, whose
    ///   original is a start type. Reverting the service action writes
    ///   `DelayedAutostart` when the original was automatic, whatever the
    ///   action itself wrote, so the delay overlaps with every start type;
    /// - one registry value through `CurrentControlSet` and through
    ///   `ControlSet001`, which is the same value only while the current
    ///   control set is 1, so what one saved may not be the other's.
    ///
    /// Whether the same user's hive or plan applies is up to the caller, as
    /// for [`Action::shares_state_with`].
    pub fn overlaps_state_with(&self, other: &Action) -> bool {
        match (self, other) {
            (Self::Registry(a), Self::Registry(b)) => {
                a.scope == b.scope
                    && same_key(a.scope, &a.key, &b.key)
                    && same_name(&a.name, &b.name)
                    && !self.shares_state_with(other)
            }
            (Self::Registry(registry), Self::Service(service))
            | (Self::Service(service), Self::Registry(registry)) => registry
                .service_start_value()
                .is_some_and(|(name, _)| same_name(name, &service.service)),
            _ => false,
        }
    }

    /// One-line technical description for the Advanced level, e.g.
    /// `HKLM\SOFTWARE\Policies\…\AllowTelemetry = dword:0`.
    pub fn describe(&self) -> String {
        match self {
            Self::Registry(action) => format!("{} = {}", action.target_path(), action.data),
            Self::Service(action) => {
                format!("Service {} start type = {}", action.service, action.start)
            }
            Self::Power(action) => {
                // A source the action leaves alone says so, rather than "-".
                let index = |source: &str, value: Option<u32>| {
                    value.map_or(format!("{source} unchanged"), |v| format!("{source} = {v}"))
                };
                format!(
                    "Power setting {}/{} {}, {}",
                    action.subgroup,
                    action.setting,
                    index("AC", action.ac),
                    index("DC", action.dc)
                )
            }
            Self::Command(action) => {
                let account = match action.run_as {
                    RunAs::System => "SYSTEM",
                    RunAs::User => "user",
                };
                format!("Run as {account}: {}", action.apply)
            }
        }
    }
}

impl fmt::Display for RegData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Dword(value) => write!(f, "dword:{value}"),
            Self::Qword(value) => write!(f, "qword:{value}"),
            Self::Sz(value) => write!(f, "sz:{value:?}"),
            Self::ExpandSz(value) => write!(f, "expand_sz:{value:?}"),
            Self::MultiSz(values) => write!(f, "multi_sz:{values:?}"),
            Self::Binary(bytes) => {
                f.write_str("binary:")?;
                bytes.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
            }
            Self::Absent => f.write_str("(absent)"),
        }
    }
}

impl fmt::Display for StartType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Automatic => "automatic",
            Self::AutomaticDelayed => "automatic (delayed)",
            Self::Manual => "manual",
            Self::Disabled => "disabled",
        })
    }
}

impl fmt::Display for CommandLine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.program)?;
        self.args.iter().try_for_each(|arg| write!(f, " {arg}"))
    }
}

/// Whether two registry or service names are the same to Windows, which
/// compares them one character at a time after mapping each to upper case
/// (`RtlUpcaseUnicodeChar`): a simple mapping to one character, so a
/// character whose upper case is longer (`ß` is `SS`) stays as it is. Final
/// and medial sigma (`ς`, `σ`) are the same name; the Kelvin sign and `k`
/// are not, since the Kelvin sign is already upper case.
fn same_name(a: &str, b: &str) -> bool {
    let fold = |c: char| {
        let mut upper = c.to_uppercase();
        match (upper.next(), upper.next()) {
            (Some(single), None) => single,
            _ => c,
        }
    };
    let mut left = a.chars().map(fold);
    let mut right = b.chars().map(fold);
    loop {
        match (left.next(), right.next()) {
            (None, None) => return true,
            (Some(x), Some(y)) if x == y => {}
            _ => return false,
        }
    }
}

/// Where every service's own key is, under `HKEY_LOCAL_MACHINE`, with the
/// current control set named as `ControlSet001` too.
const SERVICES_KEY_PREFIXES: [&str; 2] =
    [r"SYSTEM\CurrentControlSet\Services\", r"SYSTEM\ControlSet001\Services\"];

const CURRENT_CONTROL_SET: &str = r"SYSTEM\CurrentControlSet\";
const FIRST_CONTROL_SET: &str = r"SYSTEM\ControlSet001\";

/// Whether two registry keys are the same one: `same_name` for each part, and
/// `SYSTEM\ControlSet001` is `SYSTEM\CurrentControlSet`. The current control
/// set is the one `HKLM\SYSTEM\Select\Current` names, 1 on a machine that
/// started normally; one that fell back to the last known good
/// configuration has 2. Reading that number needs the registry, which this
/// crate doesn't touch, so the alias is assumed: it can refuse two entries
/// that don't clash on such a machine, never admit two that do. Only the
/// machine hive has a `SYSTEM` tree: in a user's hive `ControlSet001` is a
/// key like any other.
fn same_key(scope: Scope, a: &str, b: &str) -> bool {
    let current = |key: &str| -> String {
        match key.get(..FIRST_CONTROL_SET.len()) {
            Some(head) if scope == Scope::Machine && same_name(head, FIRST_CONTROL_SET) => {
                format!("{CURRENT_CONTROL_SET}{}", key.get(FIRST_CONTROL_SET.len()..).unwrap_or(""))
            }
            _ => key.to_owned(),
        }
    };
    same_name(&current(a), &current(b))
}

/// Which value of a service's own key a registry action writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServiceValue {
    Start,
    DelayedAutostart,
}

impl StartType {
    /// What the service's `Start` registry value holds for this start type.
    /// A delayed automatic start is `2` too: the delay is a separate value.
    fn registry_start(self) -> u32 {
        match self {
            Self::Automatic | Self::AutomaticDelayed => 2,
            Self::Manual => 3,
            Self::Disabled => 4,
        }
    }
}

impl RegistryAction {
    /// The clash of this action with a service action, when this one writes
    /// the `Start` or `DelayedAutostart` value of that service's key to
    /// something the service action's start type doesn't hold. The service
    /// action writes `DelayedAutostart` too, but only for an automatic start.
    fn start_clashes_with(&self, service: &ServiceAction) -> Option<String> {
        let (name, value) = self.service_start_value()?;
        if !same_name(name, &service.service) {
            return None;
        }
        let agrees = match value {
            ServiceValue::Start => self.data == RegData::Dword(service.start.registry_start()),
            ServiceValue::DelayedAutostart => match service.start {
                StartType::Automatic => self.data == RegData::Dword(0),
                StartType::AutomaticDelayed => self.data == RegData::Dword(1),
                // The service action leaves the value alone for these.
                StartType::Manual | StartType::Disabled => true,
            },
        };
        (!agrees).then(|| format!("Service {} start type", service.service))
    }

    /// The service and the value of its own key this action writes, when it
    /// writes `Start` or `DelayedAutostart` of `Services\<name>`.
    fn service_start_value(&self) -> Option<(&str, ServiceValue)> {
        if self.scope != Scope::Machine {
            return None;
        }
        let name = SERVICES_KEY_PREFIXES.iter().find_map(|prefix| {
            let head = self.key.get(..prefix.len())?;
            same_name(head, prefix).then(|| self.key.get(prefix.len()..)).flatten()
        })?;
        let value = if self.name.eq_ignore_ascii_case("Start") {
            ServiceValue::Start
        } else if self.name.eq_ignore_ascii_case("DelayedAutostart") {
            ServiceValue::DelayedAutostart
        } else {
            return None;
        };
        Some((name, value))
    }

    /// The value without its data, e.g. `HKLM\SOFTWARE\Policies\…\AllowTelemetry`.
    fn target_path(&self) -> String {
        let root = match self.scope {
            Scope::Machine => "HKLM",
            Scope::User => "HKCU",
        };
        let name = if self.name.is_empty() { "(Default)" } else { &self.name };
        format!(r"{root}\{}\{name}", self.key)
    }

    fn validate(&self) -> Result<(), InvalidField> {
        let key = &self.key;
        let well_formed = !key.is_empty()
            && !key.starts_with('\\')
            && !key.ends_with('\\')
            && !key.contains(r"\\")
            && !key.contains('\0')
            && key.split('\\').all(|part| windows_length(part) <= 255);
        if !well_formed {
            return Err(invalid(
                "registry.key",
                r"a key path relative to the hive, like SOFTWARE\Vendor\Key",
                key,
            ));
        }
        // A hive prefix means the author mixed up `scope` and `key`.
        let first = key.split('\\').next().unwrap_or_default().to_ascii_uppercase();
        if first.starts_with("HKEY_") || matches!(first.as_str(), "HKLM" | "HKCU" | "HKU" | "HKCR")
        {
            return Err(invalid("registry.key", "no hive prefix; the hive comes from scope", key));
        }
        if windows_length(&self.name) > 16383 || self.name.contains('\0') {
            return Err(invalid("registry.name", "a value name without NUL", &self.name));
        }
        let strings: &[String] = match &self.data {
            RegData::Sz(text) | RegData::ExpandSz(text) => std::slice::from_ref(text),
            RegData::MultiSz(texts) => texts,
            _ => &[],
        };
        if let Some(text) = strings.iter().find(|text| text.contains('\0')) {
            return Err(invalid("registry.data", "strings without NUL", text));
        }
        if let RegData::MultiSz(texts) = &self.data
            && let Some(empty) = texts.iter().find(|text| text.is_empty())
        {
            // An empty string terminates a REG_MULTI_SZ, so it cannot be an element.
            return Err(invalid("registry.data", "non-empty multi_sz elements", empty));
        }
        Ok(())
    }
}

impl ServiceAction {
    fn validate(&self) -> Result<(), InvalidField> {
        let name = &self.service;
        let valid = !name.is_empty()
            && windows_length(name) <= 256
            && !name.contains(['\\', '/', '\0'])
            && name.trim() == name;
        if valid {
            Ok(())
        } else {
            Err(invalid("service.service", "a service key name such as DiagTrack", name))
        }
    }
}

impl PowerAction {
    fn validate(&self) -> Result<(), InvalidField> {
        if parse_guid(&self.subgroup).is_none() {
            return Err(invalid("power.subgroup", "a GUID", &self.subgroup));
        }
        if parse_guid(&self.setting).is_none() {
            return Err(invalid("power.setting", "a GUID", &self.setting));
        }
        if self.ac.is_none() && self.dc.is_none() {
            return Err(invalid("power", "at least one of ac and dc", "neither"));
        }
        Ok(())
    }
}

impl CommandLine {
    fn validate(&self, field: &'static str) -> Result<(), InvalidField> {
        let program = &self.program;
        let bytes = program.as_bytes();
        let drive_absolute = bytes.len() > 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && bytes[2] == b'\\';
        let variable_rooted = program.starts_with('%')
            && program[1..].find('%').is_some_and(|end| program[end + 2..].starts_with('\\'));
        // The service runs commands as SYSTEM: a bare name would be resolved
        // through the search path, which other software can influence.
        if !(drive_absolute || variable_rooted) || program.contains(['"', '\0']) {
            return Err(invalid(
                field,
                r"an absolute path such as C:\Tools\x.exe or %SystemRoot%\System32\x.exe",
                program,
            ));
        }
        if let Some(arg) = self.args.iter().find(|arg| arg.contains('\0')) {
            return Err(invalid(field, "arguments without NUL", arg));
        }
        Ok(())
    }
}

impl CommandAction {
    fn validate(&self) -> Result<(), InvalidField> {
        self.apply.validate("command.apply.program")?;
        if let Some(check) = &self.check {
            check.command.validate("command.check.command.program")?;
        }
        if let Some(undo) = &self.undo {
            undo.validate("command.undo.program")?;
        }
        if !(1..=MAX_COMMAND_TIMEOUT_SECS).contains(&self.timeout_secs) {
            return Err(invalid(
                "command.timeout_secs",
                "1..=3600 seconds",
                self.timeout_secs.to_string(),
            ));
        }
        Ok(())
    }
}

/// Checks a trigger list: no duplicates and no sub-minute intervals.
pub fn validate_triggers(triggers: &[Trigger]) -> Result<(), InvalidField> {
    for (index, trigger) in triggers.iter().enumerate() {
        if let Trigger::Interval(secs) = trigger
            && *secs < MIN_INTERVAL_SECS
        {
            return Err(invalid("triggers", "interval >= 60 seconds", secs.to_string()));
        }
        let same_kind =
            |other: &Trigger| std::mem::discriminant(other) == std::mem::discriminant(trigger);
        if triggers[..index].iter().any(same_kind) {
            return Err(invalid(
                "triggers",
                "each trigger kind at most once",
                format!("{trigger:?}"),
            ));
        }
    }
    Ok(())
}

/// The triggers a definition declares, or the defaults of its `action` when
/// it declares none. With neither a declaration nor an action there are
/// none.
pub fn declared_or_default_triggers(declared: &[Trigger], action: Option<&Action>) -> Vec<Trigger> {
    if declared.is_empty() {
        action.map(Action::default_triggers).unwrap_or_default()
    } else {
        declared.to_vec()
    }
}

/// Parses a GUID in `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx` form (braces
/// optional) into the field layout of the Win32 `GUID` structure.
pub fn parse_guid(text: &str) -> Option<(u32, u16, u16, [u8; 8])> {
    let text = text.strip_prefix('{').and_then(|t| t.strip_suffix('}')).unwrap_or(text);
    let parts: Vec<&str> = text.split('-').collect();
    let lengths_match = parts.len() == 5
        && parts.iter().map(|part| part.len()).eq([8, 4, 4, 4, 12])
        && parts.iter().all(|part| part.bytes().all(|b| b.is_ascii_hexdigit()));
    if !lengths_match {
        return None;
    }
    let data1 = u32::from_str_radix(parts[0], 16).ok()?;
    let data2 = u16::from_str_radix(parts[1], 16).ok()?;
    let data3 = u16::from_str_radix(parts[2], 16).ok()?;
    let tail = format!("{}{}", parts[3], parts[4]);
    let mut data4 = [0u8; 8];
    for (index, byte) in data4.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&tail[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some((data1, data2, data3, data4))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn with_value_replaces_the_number_an_action_holds() {
        let dword = |value| {
            Action::Registry(RegistryAction {
                scope: Scope::Machine,
                key: r"SOFTWARE\SysPilot-Test".into(),
                name: "Value".into(),
                data: RegData::Dword(value),
            })
        };
        assert_eq!(dword(1).with_value(7), Some(dword(7)));
        let power = |ac, dc| {
            Action::Power(PowerAction { subgroup: "a".into(), setting: "b".into(), ac, dc })
        };
        assert_eq!(
            power(Some(1), None).with_value(7),
            Some(power(Some(7), None)),
            "(a setting for AC only): expected the battery value left alone"
        );
        assert_eq!(power(Some(1), Some(2)).with_value(7), Some(power(Some(7), Some(7))));
        let text = Action::Registry(RegistryAction {
            scope: Scope::Machine,
            key: r"SOFTWARE\SysPilot-Test".into(),
            name: "Value".into(),
            data: RegData::Sz("text".into()),
        });
        assert_eq!(text.with_value(7), None, "(text): expected no number to replace");
    }

    fn registry(key: &str, data: RegData) -> Action {
        Action::Registry(RegistryAction {
            scope: Scope::Machine,
            key: key.to_owned(),
            name: "Value".to_owned(),
            data,
        })
    }

    fn command(program: &str) -> CommandAction {
        CommandAction {
            apply: CommandLine { program: program.to_owned(), args: vec![] },
            run_as: RunAs::System,
            timeout_secs: 30,
            check: None,
            undo: None,
        }
    }

    #[test]
    fn well_formed_actions_validate() {
        registry(r"SOFTWARE\SysPilot-Test", RegData::Dword(1)).validate().unwrap();
        Action::Service(ServiceAction { service: "DiagTrack".into(), start: StartType::Disabled })
            .validate()
            .unwrap();
        Action::Power(PowerAction {
            subgroup: "54533251-82be-4824-96c1-47b60b740d00".into(),
            setting: "{0cc5b647-c1df-4637-891a-dec35c318583}".into(),
            ac: Some(100),
            dc: None,
        })
        .validate()
        .unwrap();
        Action::Command(command(r"%SystemRoot%\System32\ipconfig.exe")).validate().unwrap();
        Action::Command(command(r"C:\Tools\tool.exe")).validate().unwrap();
    }

    #[test]
    fn registry_key_with_hive_prefix_is_rejected() {
        for key in [r"HKLM\SOFTWARE\X", r"HKEY_CURRENT_USER\Software\X", r"hkcu\Software"] {
            let error = registry(key, RegData::Dword(1)).validate().unwrap_err();
            assert_eq!(error.field, "registry.key", "{key}");
            assert_eq!(error.received, key);
        }
    }

    #[test]
    fn malformed_registry_keys_are_rejected() {
        for key in ["", r"\SOFTWARE", r"SOFTWARE\", r"SOFTWARE\\X"] {
            let error = registry(key, RegData::Dword(1)).validate().unwrap_err();
            assert_eq!(error.field, "registry.key", "{key:?}");
        }
    }

    /// The limits are Windows' own, in UTF-16 units: 255 three-byte
    /// characters (765 bytes) still fit, one more does not.
    #[test]
    fn name_limits_count_utf16_units_not_bytes() {
        let wide = |count: usize| "日".repeat(count);
        let key = format!(r"SOFTWARE\{}", wide(255));
        let result = registry(&key, RegData::Dword(1)).validate();
        assert_eq!(result, Ok(()), "(key part of 255 characters): expected valid");
        let key = format!(r"SOFTWARE\{}", wide(256));
        let field = registry(&key, RegData::Dword(1)).validate().map_err(|error| error.field);
        assert_eq!(field, Err("registry.key".to_owned()), "(key part of 256 characters)");

        let named = |name: String| {
            Action::Registry(RegistryAction {
                scope: Scope::Machine,
                key: "SOFTWARE".into(),
                name,
                data: RegData::Dword(1),
            })
            .validate()
        };
        let result = named(wide(16383));
        assert_eq!(result, Ok(()), "(value name of 16383 characters): expected valid");
        assert_eq!(
            named(wide(16384)).map_err(|error| error.field),
            Err("registry.name".to_owned())
        );

        let service = |service: String| {
            Action::Service(ServiceAction { service, start: StartType::Manual }).validate()
        };
        let result = service(wide(256));
        assert_eq!(result, Ok(()), "(service of 256 characters): expected valid");
        assert_eq!(
            service(wide(257)).map_err(|error| error.field),
            Err("service.service".to_owned())
        );
    }

    #[test]
    fn multi_sz_cannot_hold_an_empty_element() {
        let error = registry(r"SOFTWARE\X", RegData::MultiSz(vec!["a".into(), String::new()]))
            .validate()
            .unwrap_err();
        assert_eq!(error.field, "registry.data");
    }

    #[test]
    fn power_action_needs_valid_guids_and_a_value() {
        let mut action = PowerAction {
            subgroup: "not-a-guid".into(),
            setting: "0cc5b647-c1df-4637-891a-dec35c318583".into(),
            ac: Some(1),
            dc: None,
        };
        assert_eq!(action.validate().unwrap_err().field, "power.subgroup");
        action.subgroup = "54533251-82be-4824-96c1-47b60b740d00".into();
        action.ac = None;
        assert_eq!(action.validate().unwrap_err().field, "power");
    }

    #[test]
    fn command_program_must_be_absolute() {
        for program in ["cmd.exe", r"tools\x.exe", r"\\server\share\x.exe", "%SystemRoot%", ""] {
            let error = Action::Command(command(program)).validate().unwrap_err();
            assert_eq!(error.field, "command.apply.program", "{program:?}");
            assert_eq!(error.received, program);
        }
    }

    #[test]
    fn command_timeout_is_bounded() {
        for timeout_secs in [0, MAX_COMMAND_TIMEOUT_SECS + 1] {
            let action = CommandAction { timeout_secs, ..command(r"C:\x.exe") };
            let error = Action::Command(action).validate().unwrap_err();
            assert_eq!(error.field, "command.timeout_secs");
            assert_eq!(error.received, timeout_secs.to_string());
        }
    }

    #[test]
    fn triggers_reject_fast_intervals_and_duplicates() {
        validate_triggers(&[Trigger::Boot, Trigger::Change, Trigger::Interval(60)]).unwrap();
        let error = validate_triggers(&[Trigger::Interval(59)]).unwrap_err();
        assert_eq!(error.received, "59");
        let error = validate_triggers(&[Trigger::Boot, Trigger::Boot]).unwrap_err();
        assert_eq!(error.expected, "each trigger kind at most once");
    }

    #[test]
    fn default_triggers_follow_the_scope() {
        assert_eq!(
            registry(r"SOFTWARE\X", RegData::Dword(1)).default_triggers(),
            [Trigger::Boot, Trigger::Change]
        );
        let per_user = Action::Registry(RegistryAction {
            scope: Scope::User,
            key: r"Software\X".into(),
            name: String::new(),
            data: RegData::Absent,
        });
        assert!(per_user.is_per_user());
        assert_eq!(per_user.default_triggers(), [Trigger::Logon, Trigger::Change]);
    }

    #[test]
    fn declared_triggers_win_and_an_action_without_any_falls_back_to_its_defaults() {
        let action = registry(r"SOFTWARE\X", RegData::Dword(1));
        let declared = [Trigger::Resume, Trigger::Interval(120)];
        assert_eq!(
            declared_or_default_triggers(&declared, Some(&action)),
            declared,
            "(declared triggers): expected them as declared"
        );
        assert_eq!(
            declared_or_default_triggers(&declared, None),
            declared,
            "(declared triggers, no action): expected them as declared"
        );
        assert_eq!(
            declared_or_default_triggers(&[], Some(&action)),
            [Trigger::Boot, Trigger::Change],
            "(no declaration): expected the action's defaults"
        );
        assert_eq!(
            declared_or_default_triggers(&[], None),
            [],
            "(no declaration, no action): expected no triggers"
        );
    }

    #[test]
    fn command_is_reversible_only_with_an_undo() {
        let mut action = command(r"C:\x.exe");
        assert!(!Action::Command(action.clone()).is_reversible());
        action.undo = Some(CommandLine { program: r"C:\undo.exe".into(), args: vec![] });
        assert!(Action::Command(action).is_reversible());
    }

    #[test]
    fn guid_parses_into_win32_field_layout() {
        let guid = parse_guid("54533251-82be-4824-96c1-47b60b740d00").unwrap();
        assert_eq!(
            guid,
            (0x5453_3251, 0x82be, 0x4824, [0x96, 0xc1, 0x47, 0xb6, 0x0b, 0x74, 0x0d, 0x00])
        );
        assert_eq!(parse_guid("{54533251-82be-4824-96c1-47b60b740d00}"), Some(guid));
        assert_eq!(parse_guid("54533251-82be-4824-96c1-47b60b740d0"), None);
        assert_eq!(parse_guid("5453325g-82be-4824-96c1-47b60b740d00"), None);
    }

    #[test]
    fn describe_shows_the_exact_target() {
        let action = registry(r"SOFTWARE\Policies\X", RegData::Dword(0));
        assert_eq!(action.describe(), r"HKLM\SOFTWARE\Policies\X\Value = dword:0");
    }

    #[test]
    fn a_power_action_says_which_source_it_leaves_alone() {
        let action = Action::Power(PowerAction {
            subgroup: "sub".into(),
            setting: "set".into(),
            ac: Some(100),
            dc: None,
        });
        let received = action.describe();
        assert_eq!(
            received, "Power setting sub/set AC = 100, DC unchanged",
            "(ac only): expected the untouched source named | received: {received:?}"
        );
    }

    fn service(name: &str, start: StartType) -> Action {
        Action::Service(ServiceAction { service: name.into(), start })
    }

    fn power(setting: &str, ac: Option<u32>, dc: Option<u32>) -> Action {
        Action::Power(PowerAction {
            subgroup: "54533251-82be-4824-96c1-47b60b740d00".into(),
            setting: setting.into(),
            ac,
            dc,
        })
    }

    #[test]
    fn registry_value_set_to_other_data_conflicts_and_names_the_value() {
        let target = registry(r"SOFTWARE\X", RegData::Dword(0))
            .conflict_target(&registry(r"software\x", RegData::Dword(1)));
        assert_eq!(
            target.as_deref(),
            Some(r"HKLM\SOFTWARE\X\Value"),
            "(same value, other data, key case differs): expected the value's path"
        );
    }

    #[test]
    fn registry_values_that_are_not_in_dispute_do_not_conflict() {
        let base = registry(r"SOFTWARE\X", RegData::Dword(0));
        let user_hive = Action::Registry(RegistryAction {
            scope: Scope::User,
            key: r"SOFTWARE\X".into(),
            name: "Value".into(),
            data: RegData::Dword(1),
        });
        let other_name = Action::Registry(RegistryAction {
            scope: Scope::Machine,
            key: r"SOFTWARE\X".into(),
            name: "Other".into(),
            data: RegData::Dword(1),
        });
        for (label, other) in [
            ("same data", registry(r"SOFTWARE\X", RegData::Dword(0))),
            ("other key", registry(r"SOFTWARE\Y", RegData::Dword(1))),
            ("other hive", user_hive),
            ("other value name", other_name),
        ] {
            let received = base.conflict_target(&other);
            assert!(received.is_none(), "({label}): expected no conflict | received: {received:?}");
        }
    }

    #[test]
    fn a_value_that_must_be_absent_conflicts_with_one_that_must_exist() {
        let absent = registry(r"SOFTWARE\X", RegData::Absent);
        let present = registry(r"SOFTWARE\X", RegData::Dword(1));
        assert_eq!(
            absent.conflict_target(&present).as_deref(),
            Some(r"HKLM\SOFTWARE\X\Value"),
            "(absent vs dword): expected the value's path"
        );
        assert!(absent.conflict_target(&absent).is_none(), "(absent vs absent): expected none");
    }

    #[test]
    fn a_service_start_type_set_two_ways_conflicts() {
        let disabled = service("DiagTrack", StartType::Disabled);
        assert_eq!(
            disabled.conflict_target(&service("diagtrack", StartType::Manual)).as_deref(),
            Some("Service DiagTrack start type")
        );
        assert!(disabled.conflict_target(&service("DiagTrack", StartType::Disabled)).is_none());
        assert!(disabled.conflict_target(&service("Other", StartType::Manual)).is_none());
    }

    /// Windows folds case beyond ASCII in registry and service names.
    #[test]
    fn names_that_differ_only_in_non_ascii_case_are_the_same_target() {
        let key = registry(r"SOFTWARE\ÜNÏ", RegData::Dword(0));
        let other = registry(r"software\ünï", RegData::Dword(1));
        assert_eq!(
            key.conflict_target(&other).as_deref(),
            Some(r"HKLM\SOFTWARE\ÜNÏ\Value"),
            "(keys ÜNÏ and ünï, other data): expected the first value's path"
        );
        let service_a = service("DÏAG", StartType::Disabled);
        let service_b = service("dïag", StartType::Manual);
        assert_eq!(
            service_a.conflict_target(&service_b).as_deref(),
            Some("Service DÏAG start type"),
            "(services DÏAG and dïag, other start): expected the first service named"
        );
    }

    /// Windows maps each character to upper case alone, so the Greek final
    /// sigma is the same name as the medial one, and the Kelvin sign is not
    /// a `k` (lower-casing both would say it is).
    #[test]
    fn names_are_folded_one_character_at_a_time_as_windows_does() {
        let clash = |a: &str, b: &str| {
            registry(&format!(r"SOFTWARE\{a}"), RegData::Dword(0))
                .conflict_target(&registry(&format!(r"SOFTWARE\{b}"), RegData::Dword(1)))
                .is_some()
        };
        assert!(clash("ΟΔΥΣΣΕΑΣ", "οδυσσεας"), "(final sigma ς against Σ): expected the same name");
        assert!(clash("σ", "ς"), "(sigma σ against final sigma ς): expected the same name");
        assert!(!clash("\u{212A}ey", "key"), "(Kelvin sign against k): expected different names");
        assert!(!clash("Straße", "STRASSE"), "(ß against SS): expected different names");
        assert!(!clash("Key", "Keys"), "(a longer name): expected different names");
    }

    fn start_value(service_name: &str, data: RegData) -> Action {
        Action::Registry(RegistryAction {
            scope: Scope::Machine,
            key: format!(r"system\currentcontrolset\services\{service_name}"),
            name: "START".into(),
            data,
        })
    }

    #[test]
    fn a_services_start_value_and_its_start_type_are_one_target() {
        let disabled = service("DiagTrack", StartType::Disabled);
        for (label, a, b) in [
            ("registry first", start_value("diagtrack", RegData::Dword(3)), disabled.clone()),
            ("service first", disabled.clone(), start_value("DIAGTRACK", RegData::Dword(3))),
        ] {
            assert_eq!(
                a.conflict_target(&b).as_deref(),
                Some("Service DiagTrack start type"),
                "({label}, Start 3 against disabled): expected the service named"
            );
        }
        let agreeing = start_value("DiagTrack", RegData::Dword(4));
        assert!(disabled.conflict_target(&agreeing).is_none(), "(Start 4 and disabled): no clash");
        let delayed = service("DiagTrack", StartType::AutomaticDelayed);
        assert!(
            start_value("DiagTrack", RegData::Dword(2)).conflict_target(&delayed).is_none(),
            "(Start 2 and automatic delayed): no clash"
        );
        assert_eq!(
            start_value("DiagTrack", RegData::Absent).conflict_target(&disabled).as_deref(),
            Some("Service DiagTrack start type"),
            "(Start removed and disabled): expected the service named"
        );
        let elsewhere = [
            start_value("Other", RegData::Dword(3)),
            Action::Registry(RegistryAction {
                scope: Scope::Machine,
                key: r"SYSTEM\CurrentControlSet\Services\DiagTrack\Parameters".into(),
                name: "Start".into(),
                data: RegData::Dword(3),
            }),
            Action::Registry(RegistryAction {
                scope: Scope::User,
                key: r"SYSTEM\CurrentControlSet\Services\DiagTrack".into(),
                name: "Start".into(),
                data: RegData::Dword(3),
            }),
        ];
        for other in elsewhere {
            let received = disabled.conflict_target(&other);
            assert!(received.is_none(), "({other:?}): expected no clash | received: {received:?}");
        }
    }

    /// The service action writes `DelayedAutostart` for an automatic start
    /// (`1` for a delayed one, else `0`), which a registry action can set too.
    #[test]
    fn a_services_delayed_autostart_value_and_its_start_type_are_one_target() {
        let delayed_value = |data: RegData| {
            Action::Registry(RegistryAction {
                scope: Scope::Machine,
                key: r"SYSTEM\CurrentControlSet\Services\DiagTrack".into(),
                name: "delayedautostart".into(),
                data,
            })
        };
        let cases = [
            ("delayed service, value 0", StartType::AutomaticDelayed, RegData::Dword(0), true),
            ("delayed service, value 1", StartType::AutomaticDelayed, RegData::Dword(1), false),
            ("automatic service, value 1", StartType::Automatic, RegData::Dword(1), true),
            ("automatic service, value 0", StartType::Automatic, RegData::Dword(0), false),
            ("automatic service, value removed", StartType::Automatic, RegData::Absent, true),
            // The service action writes no delay for these.
            ("manual service, value 1", StartType::Manual, RegData::Dword(1), false),
            ("disabled service, value 1", StartType::Disabled, RegData::Dword(1), false),
        ];
        for (label, start, data, clashes) in cases {
            let service_action = service("DiagTrack", start);
            let received = delayed_value(data).conflict_target(&service_action).is_some();
            assert_eq!(
                received,
                clashes,
                "({label}): expected {} | received: {}",
                if clashes { "a clash" } else { "no clash" },
                if received { "a clash" } else { "no clash" }
            );
        }
    }

    #[test]
    fn a_power_setting_conflicts_only_on_a_source_both_set() {
        let setting = "0cc5b647-c1df-4637-891a-dec35c318583";
        let both = power(setting, Some(1), Some(1));
        let target =
            both.conflict_target(&power(&format!("{{{}}}", setting.to_uppercase()), Some(2), None));
        assert_eq!(
            target.as_deref(),
            Some(
                "Power setting 54533251-82be-4824-96c1-47b60b740d00/\
                 0cc5b647-c1df-4637-891a-dec35c318583"
            ),
            "(plugged in 1 vs 2, braces and case differ): expected the setting named"
        );
        let ac_only = power(setting, Some(1), None);
        let dc_only = power(setting, None, Some(5));
        assert!(
            ac_only.conflict_target(&dc_only).is_none(),
            "(plugged in vs on battery): expected no conflict"
        );
        assert!(both.conflict_target(&power(setting, Some(1), Some(1))).is_none());
        let elsewhere = power("12bbebe6-58d6-4636-95bb-3217ef867c1a", Some(9), Some(9));
        assert!(both.conflict_target(&elsewhere).is_none(), "(other setting): expected none");
    }

    #[test]
    fn actions_share_state_when_they_write_one_value_whatever_the_data() {
        let key = registry(r"SOFTWARE\X", RegData::Dword(0));
        assert!(key.shares_state_with(&registry(r"software\x", RegData::Dword(1))));
        assert!(key.shares_state_with(&key), "(same action): expected shared");
        assert!(!key.shares_state_with(&registry(r"SOFTWARE\Y", RegData::Dword(0))));
        let user_hive = Action::Registry(RegistryAction {
            scope: Scope::User,
            key: r"SOFTWARE\X".into(),
            name: "Value".into(),
            data: RegData::Dword(0),
        });
        assert!(!key.shares_state_with(&user_hive), "(other hive): expected not shared");

        let disabled = service("DiagTrack", StartType::Disabled);
        assert!(disabled.shares_state_with(&service("diagtrack", StartType::Manual)));
        assert!(!disabled.shares_state_with(&service("Other", StartType::Disabled)));
        assert!(
            !start_value("DiagTrack", RegData::Dword(3)).shares_state_with(&disabled),
            "(Start value and service action): kept in different shapes, not shared"
        );

        let setting = "0cc5b647-c1df-4637-891a-dec35c318583";
        let ac_only = power(setting, Some(1), None);
        assert!(ac_only.shares_state_with(&power(setting, Some(2), Some(2))));
        assert!(!ac_only.shares_state_with(&power(setting, None, Some(2))), "(AC vs DC)");
        assert!(!ac_only.shares_state_with(&power(
            "12bbebe6-58d6-4636-95bb-3217ef867c1a",
            Some(1),
            None
        )));
        let command_action = Action::Command(command(r"C:\x.exe"));
        assert!(!command_action.shares_state_with(&command_action), "(commands): never shared");
    }

    /// A key under `ControlSet001` is the current control set's on a machine
    /// that started normally, so the two paths are one value.
    #[test]
    fn control_set_001_is_the_current_control_set() {
        let through_control_set = |name: &str, data: RegData| {
            Action::Registry(RegistryAction {
                scope: Scope::Machine,
                key: format!(r"system\ControlSet001\Services\{name}"),
                name: "Start".into(),
                data,
            })
        };
        let disabled = service("DiagTrack", StartType::Disabled);
        assert_eq!(
            through_control_set("DiagTrack", RegData::Dword(3)).conflict_target(&disabled),
            Some("Service DiagTrack start type".to_owned()),
            "(ControlSet001 Start 3 against disabled): expected a clash"
        );
        assert!(
            through_control_set("DiagTrack", RegData::Dword(4))
                .conflict_target(&disabled)
                .is_none(),
            "(ControlSet001 Start 4 against disabled): expected no clash"
        );
        let current = start_value("DiagTrack", RegData::Dword(3));
        let first = through_control_set("DiagTrack", RegData::Dword(4));
        assert_eq!(
            current.conflict_target(&first).as_deref(),
            Some(r"HKLM\system\currentcontrolset\services\DiagTrack\START"),
            "(CurrentControlSet 3 against ControlSet001 4, one value): expected the first value's path"
        );
        let other_set = Action::Registry(RegistryAction {
            scope: Scope::Machine,
            key: r"SYSTEM\ControlSet002\Services\DiagTrack".into(),
            name: "Start".into(),
            data: RegData::Dword(4),
        });
        assert!(
            current.conflict_target(&other_set).is_none(),
            "(ControlSet002): expected another path, no clash"
        );
    }

    /// Only the machine hive has a `SYSTEM` tree; `ControlSet001` in a user's
    /// hive is a key like any other.
    #[test]
    fn control_set_001_is_an_alias_in_the_machine_hive_only() {
        let in_hive = |scope: Scope, key: &str, data: u32| {
            Action::Registry(RegistryAction {
                scope,
                key: key.into(),
                name: "Value".into(),
                data: RegData::Dword(data),
            })
        };
        for (scope, aliased) in [(Scope::Machine, true), (Scope::User, false)] {
            let current = in_hive(scope, r"SYSTEM\CurrentControlSet\Control\X", 1);
            let first = in_hive(scope, r"SYSTEM\ControlSet001\Control\X", 2);
            assert_eq!(
                current.conflict_target(&first).is_some(),
                aliased,
                "({scope:?}, conflict): expected the alias: {aliased}"
            );
            assert_eq!(
                current.overlaps_state_with(&first),
                aliased,
                "({scope:?}, overlap): expected the alias: {aliased}"
            );
        }
    }

    #[test]
    fn a_start_value_and_a_service_action_overlap_without_sharing() {
        let disabled = service("DiagTrack", StartType::Disabled);
        let start = start_value("diagtrack", RegData::Dword(4));
        assert!(
            start.overlaps_state_with(&disabled) && disabled.overlaps_state_with(&start),
            "(Start value and service action, either order): expected an overlap"
        );
        assert!(
            !start_value("Other", RegData::Dword(4)).overlaps_state_with(&disabled),
            "(another service): expected no overlap"
        );
        assert!(!disabled.overlaps_state_with(&disabled), "(two service actions): they share");
        assert!(
            !start.overlaps_state_with(&start),
            "(one registry value): it is shared, not overlapped"
        );

        // Reverting a service action writes the delay of an automatic
        // original, whatever the action wrote, so every start type overlaps.
        let delay = Action::Registry(RegistryAction {
            scope: Scope::Machine,
            key: r"SYSTEM\ControlSet001\Services\DiagTrack".into(),
            name: "DelayedAutostart".into(),
            data: RegData::Dword(1),
        });
        for start_type in [
            StartType::Automatic,
            StartType::AutomaticDelayed,
            StartType::Manual,
            StartType::Disabled,
        ] {
            assert!(
                delay.overlaps_state_with(&service("DiagTrack", start_type)),
                "(DelayedAutostart and {start_type}): expected an overlap"
            );
        }
        let parameters = Action::Registry(RegistryAction {
            scope: Scope::Machine,
            key: r"SYSTEM\CurrentControlSet\Services\DiagTrack\Parameters".into(),
            name: "Start".into(),
            data: RegData::Dword(4),
        });
        assert!(!parameters.overlaps_state_with(&disabled), "(a subkey): expected no overlap");

        // The same value by two paths overlaps; by one path it is shared.
        let through_current = registry(r"SYSTEM\CurrentControlSet\Control\X", RegData::Dword(1));
        let through_first = registry(r"SYSTEM\ControlSet001\Control\X", RegData::Dword(2));
        assert!(
            through_current.overlaps_state_with(&through_first)
                && !through_current.shares_state_with(&through_first),
            "(CurrentControlSet and ControlSet001): expected an overlap that isn't shared"
        );
        assert!(!through_current.overlaps_state_with(&through_current.clone()));
    }

    #[test]
    fn actions_of_different_kinds_and_commands_never_conflict() {
        let registry_action = registry(r"SOFTWARE\X", RegData::Dword(0));
        let service_action = service("X", StartType::Manual);
        let command_action = Action::Command(command(r"C:\x.exe"));
        assert!(registry_action.conflict_target(&service_action).is_none());
        assert!(command_action.conflict_target(&command_action).is_none());
    }

    #[test]
    fn actions_survive_both_encodings() {
        let action = Action::Command(CommandAction {
            check: Some(CommandCheck { command: command(r"C:\c.exe").apply, expect_exit: 3 }),
            ..command(r"C:\x.exe")
        });
        let wire = postcard::to_stdvec(&action).unwrap();
        assert_eq!(postcard::from_bytes::<Action>(&wire).unwrap(), action);

        #[derive(Serialize, Deserialize, PartialEq, Debug)]
        struct Document {
            action: Action,
        }
        let document = Document { action };
        let text = toml::to_string(&document).unwrap();
        assert_eq!(toml::from_str::<Document>(&text).unwrap(), document);
    }
}
