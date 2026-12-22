//! IPC messages.
//!
//! A connection starts with [`Request::Hello`]. After a successful
//! handshake the client sends requests and receives exactly one response
//! each, until it sends [`Request::Subscribe`]: from then on the service
//! pushes [`Response::Event`] frames and the client sends nothing more.
//!
//! Requests come in two privilege levels. Open requests (status, catalog,
//! states, sensors) are available to any local authenticated user.
//! Everything that changes configuration or system state, and everything
//! that reveals the profile (which holds user-defined command lines),
//! requires the client to be an elevated administrator. See
//! [`Request::requires_elevation`].

use serde::{Deserialize, Serialize};

use crate::catalog::Catalog;
use crate::mmagent::{MmAgentChange, MmAgentPart, MmAgentProblem, MmAgentStatus};
use crate::power::{PowerChange, PowerStatus};
use crate::profile::{CustomAction, FanCurve, LoggingConfig, Profile, UpdateMode};
use crate::region::{RegionChange, RegionStatus};
use crate::sensor::SensorList;
use crate::tuning::{TuningSetting, TuningStatus};

/// A request from a client to the service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    /// Handshake; must be the first frame on a connection.
    Hello {
        /// The client's [`crate::PROTOCOL_VERSION`].
        protocol: u16,
    },
    /// Service health and capabilities.
    Status,
    /// The tweak catalog with all texts.
    Catalog,
    /// Current state of every catalog tweak and custom action.
    States,
    /// The stored profile. Requires elevation: the profile is readable by
    /// administrators only, on disk and here.
    Profile,
    /// The most recent enforcement events, newest first. Requires
    /// elevation: details can quote custom command lines.
    History {
        /// Most events to return.
        limit: u32,
    },
    /// Sensor metadata.
    Sensors,
    /// Static system information.
    SystemInfo,
    /// Turns the connection into an event stream. While at least one
    /// subscriber with `sensors` set is connected, the service samples
    /// sensors and publishes them to the shared-memory section.
    Subscribe {
        /// Whether the client reads live sensor values.
        sensors: bool,
    },

    /// Enables (snapshot, apply, enforce) or disables (revert) a catalog
    /// tweak. Mutating.
    SetTweak {
        /// Catalog ID.
        id: String,
        /// Desired enforcement state.
        enabled: bool,
    },
    /// Adds or replaces a custom action. Mutating.
    PutCustom(CustomAction),
    /// Reverts and removes a custom action. Mutating.
    RemoveCustom {
        /// Custom action ID.
        id: String,
    },
    /// Re-evaluates one enforced entry now, clearing a contested state.
    /// Mutating.
    Reapply {
        /// Tweak or custom action ID.
        id: String,
    },
    /// Replaces the whole profile: reverts what is no longer enabled and
    /// applies what is new. Mutating.
    SetProfile(Profile),
    /// Replaces the logging settings. Mutating.
    SetLogging(LoggingConfig),
    /// Replaces the fan curves. Mutating.
    SetFans(Vec<FanCurve>),
    /// Deletes the enforcement history. Mutating.
    ClearHistory,
    /// Stops an instance running in console mode. A Windows service refuses
    /// it: services are stopped through the service control manager.
    /// Mutating.
    Shutdown,
    /// Chooses how SysPilot keeps itself up to date. Mutating.
    SetUpdates(UpdateMode),
    /// Looks for a new version now, whatever the mode. Mutating: it makes the
    /// service reach out to the network.
    CheckForUpdate,
    /// Downloads, verifies and installs the newest version. Mutating.
    InstallUpdate,
    /// Replaces the hardware tuning settings and applies them. Mutating.
    SetTuning(Vec<TuningSetting>),
    /// Applies the tuning settings again now, also after they were held back
    /// or contested. Mutating.
    ApplyTuning,
    /// Has the tunable devices looked at again, unless the last look is only
    /// seconds old. What it finds arrives as `StatusChanged`. For a client
    /// that shows the devices; changes nothing.
    RefreshTuning,
    /// Changes the power plans or settings at once. Mutating.
    ChangePower(PowerChange),
    /// Applies the kept power settings again now, also after they were held
    /// back. Mutating.
    ApplyPower,
    /// Changes the time and language settings at once; a language setting
    /// for the user who asks. Mutating.
    ChangeRegion(RegionChange),
    /// Applies the kept time and language settings again now, also after
    /// they were held back, and syncs the clock if that is asked for.
    /// Mutating.
    ApplyRegion,
    /// Changes the memory management (`MMAgent`) settings or whether they are
    /// kept. Mutating.
    ChangeMmAgent(MmAgentChange),
    /// Applies the kept memory management settings again now, also after they
    /// were held back. Mutating.
    ApplyMmAgent,
    /// Reads the current memory management (`MMAgent`) settings. Changes
    /// nothing.
    RefreshMmAgent,
    /// Enables or disables several catalog tweaks as one change: all of
    /// them, or none when one is refused. An entry and what it requires are
    /// turned on this way, in any order. Mutating.
    SetTweaks {
        /// Catalog IDs.
        ids: Vec<String>,
        /// Desired enforcement state of each.
        enabled: bool,
    },
    /// Reads administrator-only process rules and their history.
    ProcessRules,
    /// Applies process settings or edits a launch rule.
    ChangeProcess(crate::process_policy::Change),
    /// Changes what is kept of several catalog tweaks as one change: all of
    /// them, or none when one is refused. Unlike [`Self::SetTweaks`], each
    /// may go its own way and name one of the tweak's choices. Mutating.
    ChangeTweaks(Vec<TweakChange>),
}

/// What to keep of one catalog tweak, in [`Request::ChangeTweaks`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TweakChange {
    /// Catalog ID.
    pub id: String,
    /// What to keep from now on.
    pub keep: Keep,
}

/// What SysPilot keeps of a catalog tweak.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Keep {
    /// Nothing: the original values are put back.
    LeaveAlone,
    /// The tweak, at its default choice when it offers several.
    Default,
    /// The tweak at the choice with this key.
    Choice(String),
}

impl Request {
    /// Whether the client must be an elevated administrator: true for
    /// every request that changes configuration or system state, and for
    /// those that reveal the profile.
    pub fn requires_elevation(&self) -> bool {
        match self {
            Self::Hello { .. }
            | Self::Status
            | Self::Catalog
            | Self::States
            | Self::Sensors
            | Self::SystemInfo
            | Self::Subscribe { .. }
            | Self::RefreshTuning
            | Self::RefreshMmAgent => false,
            Self::Profile
            | Self::History { .. }
            | Self::SetTweak { .. }
            | Self::PutCustom(_)
            | Self::RemoveCustom { .. }
            | Self::Reapply { .. }
            | Self::SetProfile(_)
            | Self::SetLogging(_)
            | Self::SetFans(_)
            | Self::ClearHistory
            | Self::Shutdown
            | Self::SetUpdates(_)
            | Self::CheckForUpdate
            | Self::InstallUpdate
            | Self::SetTuning(_)
            | Self::ApplyTuning
            | Self::ChangePower(_)
            | Self::ApplyPower
            | Self::ChangeRegion(_)
            | Self::ApplyRegion
            | Self::ChangeMmAgent(_)
            | Self::ApplyMmAgent
            | Self::SetTweaks { .. }
            | Self::ProcessRules
            | Self::ChangeProcess(_)
            | Self::ChangeTweaks(_) => true,
        }
    }
}

/// A response from the service.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Response {
    /// Handshake accepted.
    Hello(Welcome),
    /// The request succeeded and has no payload.
    Ok,
    /// The connection was refused before or at the handshake. Its shape
    /// never changes, so that an app and a service of different releases
    /// still read each other's [`ErrorCode::ProtocolMismatch`].
    Error(ServiceError),
    /// Answer to [`Request::Status`]. Boxed: it is several times the size
    /// of any other response, and the encoding is the same either way.
    Status(Box<ServiceStatus>),
    /// Answer to [`Request::Catalog`].
    Catalog(Catalog),
    /// Answer to [`Request::States`].
    States(Vec<EntryStatus>),
    /// Answer to [`Request::Profile`].
    Profile(Profile),
    /// Answer to [`Request::History`].
    History(Vec<HistoryEvent>),
    /// Answer to [`Request::Sensors`].
    Sensors(SensorList),
    /// Answer to [`Request::SystemInfo`].
    SystemInfo(SystemInfo),
    /// Answer to [`Request::Subscribe`]; events follow.
    Subscribed,
    /// Pushed on a subscribed connection.
    Event(Event),
    /// The request was refused, with why as data.
    Refused(Refusal),
    /// Answer to [`Request::ProcessRules`].
    ProcessRules(crate::process_policy::Report),
}

/// Handshake result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Welcome {
    /// The service's protocol version (equal to the client's).
    pub protocol: u16,
    /// Service version, e.g. `0.1.0`.
    pub version: String,
    /// Whether this client may send mutating requests.
    pub elevated: bool,
}

/// Category of a failed request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ErrorCode {
    /// Client and service speak different protocol versions.
    ProtocolMismatch,
    /// A mutating request from a client that is not an elevated
    /// administrator.
    AccessDenied,
    /// The referenced tweak, action or sensor does not exist.
    NotFound,
    /// The request payload failed validation.
    Invalid,
    /// The request was valid but could not be carried out.
    Failed,
    /// This build or this machine does not support the feature.
    Unsupported,
}

/// A failed request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceError {
    /// Category, for the client to branch on.
    pub code: ErrorCode,
    /// Explanation for the user.
    pub message: String,
}

impl std::fmt::Display for ServiceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}: {}", self.code, self.message)
    }
}

impl std::error::Error for ServiceError {}

/// A request the service refused, with why as data, so that the app says it
/// in its own language. [`Display`](std::fmt::Display) is the English of the
/// command line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refusal {
    /// Category, for the client to branch on.
    pub code: ErrorCode,
    /// Why.
    pub reason: RefusalReason,
}

impl Refusal {
    /// A refusal of category `code` for `reason`.
    pub fn new(code: ErrorCode, reason: RefusalReason) -> Self {
        Self { code, reason }
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.reason.fmt(f)
    }
}

impl std::error::Error for Refusal {}

/// Something Windows was asked to do for a change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowsAction {
    /// Say which power plan is in use.
    ReadActivePlan,
    /// Say whether hibernation is on.
    ReadHibernation,
    /// Say whether fast startup is on.
    ReadFastStartup,
    /// List the power plans.
    ListPlans,
    /// Switch the power plan.
    SwitchPlan,
    /// Change a setting of a power plan.
    ChangeSetting,
    /// Turn hibernation on (`true`) or off.
    SetHibernation(bool),
    /// Turn fast startup on (`true`) or off.
    SetFastStartup(bool),
    /// Add a power plan.
    AddPlan,
    /// Rename a power plan.
    RenamePlan,
    /// Remove a power plan.
    RemovePlan,
    /// Turn setting the time zone automatically on (`true`) or off.
    SetAutoTimeZone(bool),
    /// Turn setting the time automatically on (`true`) or off.
    SetAutoTime(bool),
    /// Find the asking user's language settings.
    FindLanguageSettings,
}

impl WindowsAction {
    /// What Windows didn't do, in English: "Windows didn't {this}."
    fn english(self) -> &'static str {
        let on_off = |on: bool, on_text, off_text| if on { on_text } else { off_text };
        match self {
            Self::ReadActivePlan => "say which plan is active",
            Self::ReadHibernation => "say whether hibernation is on",
            Self::ReadFastStartup => "say whether fast startup is on",
            Self::ListPlans => "list the plans",
            Self::SwitchPlan => "switch the plan",
            Self::ChangeSetting => "change the setting",
            Self::SetHibernation(on) => on_off(on, "turn hibernation on", "turn hibernation off"),
            Self::SetFastStartup(on) => on_off(on, "turn fast startup on", "turn fast startup off"),
            Self::AddPlan => "add the plan",
            Self::RenamePlan => "rename the plan",
            Self::RemovePlan => "remove the plan",
            Self::SetAutoTimeZone(on) => on_off(
                on,
                "turn on setting the time zone automatically",
                "turn off setting the time zone automatically",
            ),
            Self::SetAutoTime(on) => on_off(
                on,
                "turn on setting the time automatically",
                "turn off setting the time automatically",
            ),
            Self::FindLanguageSettings => "find your language settings",
        }
    }
}

/// A catalog entry as a refusal names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntryName {
    /// The entry's ID.
    pub id: String,
    /// Its English title.
    pub title: String,
}

/// The titles of `entries` as English prose: "A", "A and B", "A, B and C".
fn english_titles(entries: &[EntryName]) -> String {
    match entries {
        [] => String::new(),
        [only] => only.title.clone(),
        [first @ .., last] => {
            let first: Vec<&str> = first.iter().map(|entry| entry.title.as_str()).collect();
            format!("{} and {}", first.join(", "), last.title)
        }
    }
}

/// Why the service refused a request. [`Display`](std::fmt::Display) is the
/// English of the command line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RefusalReason {
    /// The request changes something, and only an elevated administrator
    /// may.
    NeedsAdmin,
    /// The saved profile can't be read, so nothing that would replace it is
    /// done. SysPilot tries again soon.
    ProfileUnread {
        /// Why, in technical words.
        detail: String,
    },
    /// The history can't be read, so it can't be cleared.
    HistoryUnread {
        /// Why, in technical words.
        detail: String,
    },
    /// There is no entry with this ID.
    NoEntry {
        /// The ID asked for.
        id: String,
    },
    /// There is no tweak with this ID.
    NoTweak {
        /// The ID asked for.
        id: String,
    },
    /// There is no custom action with this ID.
    NoCustom {
        /// The ID asked for.
        id: String,
    },
    /// The tweak is a check, which can't be turned on.
    IsACheck {
        /// The tweak's ID.
        id: String,
        /// Its English title.
        title: String,
    },
    /// The tweak has nothing to do on this PC.
    TweakInapplicable {
        /// The tweak's ID.
        id: String,
        /// Its English title.
        title: String,
        /// Why.
        reason: Inapplicable,
    },
    /// The entry sets a value another entry that is on sets to something
    /// else.
    Clash {
        /// The entry asked for.
        id: String,
        /// Its English title, or the name a custom action has.
        title: String,
        /// The entry that is on.
        other_id: String,
        /// Its English title, or the name a custom action has.
        other_title: String,
    },
    /// Fan control isn't in this build.
    FanControlNotInBuild,
    /// A setting the profile would keep isn't one the next start could
    /// load, so nothing was saved.
    ProfileNotLoadable {
        /// Which, in technical words.
        detail: String,
    },
    /// The profile couldn't be saved.
    ProfileNotSaved {
        /// Why, in technical words.
        detail: String,
    },
    /// Only a service run in a console stops on request.
    ShutdownNotConsole,
    /// Windows didn't do something the change needed.
    WindowsDidNot {
        /// What.
        action: WindowsAction,
        /// Windows' refusal.
        error: SystemError,
    },
    /// Windows doesn't list this power plan.
    NoPowerPlan {
        /// The plan's GUID.
        plan: String,
    },
    /// Fast startup needs hibernation, which is off.
    FastStartupNeedsHibernation,
    /// The plan to remove is the one in use.
    PlanInUse,
    /// The plan to remove is one SysPilot chooses for a power source.
    PlanChosen,
    /// The service couldn't tell which user asked for a change of their
    /// own settings.
    UnknownUser,
    /// The profile keeps the language settings of as many accounts as it
    /// may.
    TooManyUsers {
        /// How many it keeps.
        max: u32,
    },
    /// The asking account has no session on this PC.
    NoSession,
    /// The display language isn't installed.
    DisplayLanguageMissing {
        /// Its tag.
        tag: String,
    },
    /// Windows didn't set the time zone.
    TimeZoneNotSet {
        /// Windows' refusal.
        error: SystemError,
        /// Why setting the time zone automatically, turned off for the
        /// pick, couldn't be turned back on, if it couldn't: it is still off.
        still_off: Option<SystemError>,
    },
    /// A request or value the service can't take, in technical words. The
    /// app checks values before it sends them, so only a hand-written
    /// request or a bug gets one.
    Invalid(String),
    /// A refusal in the words of the part that gave it.
    Stated(String),
    /// This copy of SysPilot doesn't update itself: a console run or a test
    /// instance.
    UpdatesUnavailable,
    /// A tuning value the device doesn't accept. The app checks values
    /// before it sends them, so only a hand-written request or a device that
    /// changed gets one.
    TuningValues {
        /// The device's name.
        device: String,
        /// What is wrong with the value.
        error: crate::tuning::TuningValueError,
    },
    /// A memory management setting was changed before the service could
    /// read the current ones; it is reading them now.
    MmAgentUnread,
    /// The entry does nothing without others that are off.
    Requires {
        /// The entry asked for.
        id: String,
        /// Its English title.
        title: String,
        /// What it requires that is off, each after what it requires itself.
        missing: Vec<EntryName>,
    },
    /// Entries that are on do nothing without the one to turn off.
    RequiredBy {
        /// The entry asked for.
        id: String,
        /// Its English title.
        title: String,
        /// The entries that are on and require it.
        dependents: Vec<EntryName>,
    },
}

impl std::fmt::Display for RefusalReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NeedsAdmin => {
                f.write_str("This needs administrator rights. Run the command again from an elevated terminal.")
            }
            Self::ProfileUnread { detail } => write!(
                f,
                "The saved profile can't be read right now, so the change wasn't made. SysPilot tries again soon: {detail}"
            ),
            Self::HistoryUnread { detail } => write!(
                f,
                "The history can't be cleared while it can't be read. Try again in a minute: {detail}"
            ),
            Self::NoEntry { id } => write!(f, "There's nothing with the ID {id}."),
            Self::NoTweak { id } => write!(f, "There is no tweak with the ID {id}."),
            Self::NoCustom { id } => write!(f, "There is no custom action with the ID {id}."),
            Self::IsACheck { title, .. } => {
                write!(f, "{title} is a check and can't be turned on.")
            }
            Self::TweakInapplicable { title, reason, .. } => write!(f, "{title}: {reason}."),
            Self::Clash { title, other_title, .. } => write!(
                f,
                "{title} sets the same setting as {other_title}, but to something else. Turn {other_title} off first."
            ),
            Self::FanControlNotInBuild => f.write_str("Fan control isn't in this build of SysPilot."),
            Self::ProfileNotLoadable { detail } => write!(
                f,
                "SysPilot didn't save the change, because a setting it would keep isn't one it can load again: {detail}"
            ),
            Self::ProfileNotSaved { detail } => {
                write!(f, "The profile couldn't be saved: {detail}")
            }
            Self::ShutdownNotConsole => {
                f.write_str("A Windows service is stopped through the service control manager.")
            }
            Self::WindowsDidNot { action, error } => {
                write!(f, "Windows didn't {}. {error}", action.english())
            }
            Self::NoPowerPlan { plan } => write!(f, "There is no power plan {plan}."),
            Self::FastStartupNeedsHibernation => {
                f.write_str("Fast startup needs hibernation. Turn hibernation on first.")
            }
            Self::PlanInUse => {
                f.write_str("This plan is in use. Switch to another plan before removing it.")
            }
            Self::PlanChosen => f.write_str(
                "SysPilot uses this plan. Choose another plan for when the PC is plugged in or on battery first.",
            ),
            Self::UnknownUser => {
                f.write_str("SysPilot couldn't tell which user asked, so it changed nothing.")
            }
            Self::TooManyUsers { max } => write!(
                f,
                "SysPilot keeps the language settings of up to {max} accounts, and that many are kept already. Unchecking \"Keep these settings\" and checking it again starts over, but it forgets what's kept for every account."
            ),
            Self::NoSession => f.write_str(
                "Languages, keyboards and the regional format can only be changed for an account that's signed in to this PC. If you opened SysPilot as another administrator, sign in with the account whose settings you want to change.",
            ),
            Self::DisplayLanguageMissing { tag } => {
                write!(f, "The display language {tag} isn't installed on this PC.")
            }
            Self::TimeZoneNotSet { error, still_off } => {
                write!(f, "Windows didn't set the time zone. {error}")?;
                if let Some(restore) = still_off {
                    write!(
                        f,
                        " It also couldn't turn setting the time zone automatically back on, so that is still off. {restore}"
                    )?;
                }
                Ok(())
            }
            Self::Invalid(text) | Self::Stated(text) => f.write_str(text),
            Self::UpdatesUnavailable => f.write_str(
                "This copy of SysPilot doesn't update itself. Install a release to get updates.",
            ),
            Self::TuningValues { device, error } => write!(f, "{device}: {error}"),
            Self::MmAgentUnread => f.write_str(
                "The memory management settings haven't been read yet. Try again in a moment.",
            ),
            Self::Requires { title, missing, .. } => {
                let names = english_titles(missing);
                write!(
                    f,
                    "{title} needs {names} to be on. Turn on {names} first, or name every ID in one command."
                )
            }
            Self::RequiredBy { title, dependents, .. } => {
                let names = english_titles(dependents);
                write!(
                    f,
                    "{title} is needed by {names}. Turn off {names} first, or name every ID in one command."
                )
            }
        }
    }
}

/// Something about the service as a whole the user should know, as data.
/// [`Display`](std::fmt::Display) is the English of the command line. The
/// `detail` of each is technical, for whoever reports the problem.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StatusProblem {
    /// The saved profile can't be read, so SysPilot changes nothing and
    /// saves no change until it can. It tries again soon.
    ProfileUnread {
        /// Why.
        detail: String,
    },
    /// The saved profile couldn't be read and was set aside; all tweaks
    /// were turned off.
    ProfileSetAside {
        /// The name it was kept under.
        kept: String,
        /// Why it couldn't be read.
        detail: String,
    },
    /// The saved profile couldn't be carried over to this version, so no
    /// change can be saved.
    ProfileNotCarriedOver {
        /// Why.
        detail: String,
    },
    /// What was applied, or the history, couldn't be saved to disk.
    NotSaved {
        /// Why.
        detail: String,
    },
    /// Writing the sensor log failed.
    SensorLogFailed {
        /// Why.
        detail: String,
    },
}

impl std::fmt::Display for StatusProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ProfileUnread { detail } => write!(
                f,
                "The saved profile can't be read right now, so SysPilot changes nothing and saves no change until it can. It tries again soon: {detail}"
            ),
            Self::ProfileSetAside { kept, detail } => write!(
                f,
                "The saved profile couldn't be read and was set aside as {kept}; all tweaks were turned off. {detail}"
            ),
            Self::ProfileNotCarriedOver { detail } => write!(
                f,
                "The saved profile couldn't be carried over to this version, so changes can't be saved. {detail}"
            ),
            Self::NotSaved { detail } => write!(f, "Settings couldn't be saved to disk: {detail}"),
            Self::SensorLogFailed { detail } => write!(f, "Sensor logging failed: {detail}"),
        }
    }
}

/// Something changed in the service; the client should refresh.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Event {
    /// Entry states or the history changed.
    StatesChanged,
    /// The profile changed.
    ProfileChanged,
    /// The set of sensors changed; metadata must be fetched again.
    SensorsChanged,
    /// Something in [`ServiceStatus`] changed: fans, updates, tuning, power,
    /// time and language, or sensor logging.
    StatusChanged,
    /// A new sensor sample is in the shared-memory section. Sent only to
    /// subscribers that asked for sensors.
    Sampled,
    /// The service is stopping.
    Stopping,
}

/// Where an action stands relative to its desired state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActionState {
    /// The system holds the desired state.
    Compliant,
    /// The system holds a different state.
    Different,
    /// Enforced, but another writer keeps changing it back. Enforcement is
    /// paused and retried later.
    Contested {
        /// Seconds until the next attempt.
        retry_in_secs: u32,
    },
    /// Windows refuses the change (protected setting or access denied).
    NotEnforceable {
        /// What refused it.
        reason: SystemError,
    },
    /// The target does not exist on this system, so there is nothing to do.
    NotApplicable {
        /// What is missing.
        reason: Inapplicable,
    },
    /// Per-user state with no user logged on to evaluate it for.
    Unknown,
    /// Detecting or applying failed unexpectedly.
    Failed {
        /// The error.
        error: Failure,
    },
}

/// What kind of refusal a [`SystemError`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SystemErrorKind {
    /// Windows refused access.
    AccessDenied,
    /// What the operation names isn't there.
    NotFound,
    /// The operation didn't finish in time.
    TimedOut,
    /// Anything else: the code says what.
    Other,
}

/// An operation Windows refused, as data: the app writes a sentence in its
/// own language and Windows' own text for `code`, and keeps `context`, which
/// names a registry path or a service, for the Advanced level.
/// [`fmt::Display`](std::fmt::Display) is the English of the command line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemError {
    /// The operation and its target, such as `write HKLM\SOFTWARE\X\Value`.
    pub context: String,
    /// What kind of refusal it is.
    pub kind: SystemErrorKind,
    /// The Win32 error code, or 0 when there is none.
    pub code: u32,
}

impl std::fmt::Display for SystemError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match self.kind {
            SystemErrorKind::AccessDenied => "access denied",
            SystemErrorKind::NotFound => "not found",
            SystemErrorKind::TimedOut => "timed out",
            SystemErrorKind::Other => "failed",
        };
        write!(f, "{}: {kind}", self.context)?;
        if self.code != 0 {
            write!(f, " (error {})", self.code)?;
        }
        Ok(())
    }
}

/// Why an action couldn't be applied ([`ActionState::Failed`]), as data.
/// [`fmt::Display`](std::fmt::Display) is the English of the command line
/// and the history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Failure {
    /// Windows refused an operation.
    System(SystemError),
    /// What a command of a custom action reported, in its own words, such as
    /// `run C:\x.exe: expected exit code 0 | received: 1`.
    Stated(String),
    /// The value that was there couldn't be saved, so nothing was changed.
    OriginalNotSaved {
        /// Why the save failed.
        error: String,
    },
    /// Another entry, applied first, sets the same setting to something else.
    Clash {
        /// That entry's ID, so that the app can name it in its language.
        first_id: String,
        /// That entry's title, for a custom action, which has no other.
        first_title: String,
    },
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::System(error) => error.fmt(f),
            Self::Stated(text) => f.write_str(text),
            Self::OriginalNotSaved { error } => {
                write!(f, "the original value couldn't be saved, so nothing was changed: {error}")
            }
            Self::Clash { first_title, .. } => write!(
                f,
                "it sets the same setting as {first_title}, but to something else. \
                 Turn {first_title} off first."
            ),
        }
    }
}

/// Why an action has nothing to do on this system
/// ([`ActionState::NotApplicable`]). Sent as data, so that the app says it in
/// its own language; [`Display`](std::fmt::Display) is the English of the command line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Inapplicable {
    /// The service the action sets isn't installed.
    ServiceMissing {
        /// The service's key name.
        service: String,
    },
    /// The service is a boot-start or system-start driver, which SysPilot
    /// leaves alone.
    BootDriver {
        /// The service's key name.
        service: String,
    },
    /// No power plan has the setting.
    NoPlanHasSetting,
    /// The entry needs a later Windows build than this one.
    NeedsBuild {
        /// The first build the entry works on.
        min: u32,
        /// This system's build.
        current: u32,
    },
    /// The entry is on, and one it requires is off: it is not applied until
    /// that one is on too. Only a profile saved before the entry had the
    /// requirement holds such a pair.
    RequirementOff {
        /// The required entry's ID.
        id: String,
        /// Its English title.
        title: String,
    },
    /// The profile keeps a choice of the entry that this catalog doesn't
    /// have, as one saved by a later version can. Nothing is applied: any
    /// other choice would be a guess.
    ChoiceMissing {
        /// The choice's key.
        choice: String,
    },
}

impl std::fmt::Display for Inapplicable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ServiceMissing { service } => write!(f, "service {service} isn't installed"),
            Self::BootDriver { service } => {
                write!(f, "{service} is a boot-start driver and isn't managed")
            }
            Self::NoPlanHasSetting => f.write_str("no power plan has this setting"),
            Self::NeedsBuild { min, current } => {
                write!(f, "needs Windows build {min} or later (this is build {current})")
            }
            Self::RequirementOff { title, .. } => write!(f, "needs {title} to be on"),
            Self::ChoiceMissing { choice } => {
                write!(f, "this version doesn't have the choice {choice}")
            }
        }
    }
}

/// State of one action, with the value currently on the system.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionStatus {
    /// Where the action stands.
    pub state: ActionState,
    /// Current value in display form, e.g. `dword:3` or `(absent)`.
    pub current: String,
}

/// State of a catalog tweak or a custom action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntryStatus {
    /// Tweak or custom action ID.
    pub id: String,
    /// Whether the entry is enforced.
    pub enabled: bool,
    /// Combined state of all actions (the most severe one).
    pub state: ActionState,
    /// State per action, in definition order.
    pub actions: Vec<ActionStatus>,
    /// Times the entry drifted and was restored since it was enabled.
    pub drift_count: u32,
    /// When it last drifted, seconds since the Unix epoch.
    pub last_drift_unix: Option<u64>,
    /// The key of the choice kept, for an enforced tweak that offers several.
    pub choice: Option<String>,
}

/// What happened in an enforcement event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HistoryKind {
    /// Applied for the first time after being enabled.
    Applied,
    /// Found changed by something else and restored.
    Restored,
    /// Reverted to the original state after being disabled.
    Reverted,
    /// Marked contested: another writer keeps changing it.
    Contested,
    /// Windows refused the change.
    Refused,
    /// Detecting or applying failed.
    Failed,
}

/// The [`HistoryEvent::id`] of what the power settings do on their own:
/// switching plans with the power source, putting settings back, holding
/// back. It is no entry, and no catalog or custom action ID can be it:
/// those have a dot (`power.something` is the Power category's tweaks, and
/// `custom.something` a custom action), this one has none.
pub const POWER_HISTORY_ID: &str = "power";

/// The [`HistoryEvent::id`] of what the time and language settings do on
/// their own: putting settings back, holding back, syncing the clock. Like
/// [`POWER_HISTORY_ID`], it has no dot, so no entry can have it.
pub const REGION_HISTORY_ID: &str = "region";

/// The [`HistoryEvent::id`] of what the memory management (`MMAgent`)
/// settings do on their own: putting settings back, holding back, failing.
/// Like [`POWER_HISTORY_ID`], it has no dot, so no entry can have it.
pub const MMAGENT_HISTORY_ID: &str = "mmagent";

/// What the [`HistoryEvent::id`] of a line about the tuning of one device
/// starts with; the device's key follows (see [`tuning_history_id`]). A
/// colon cannot be in a catalog ID, which has only lowercase letters,
/// digits, hyphens and dots, nor in a custom action ID, which starts with
/// `custom.`. A dot would not do: `tuning.something` is a valid catalog ID
/// the day a category is called `tuning`.
pub const TUNING_HISTORY_PREFIX: &str = "tuning:";

/// The [`HistoryEvent::id`] of a line about what the tuning of the device
/// with `device_key` did on its own.
pub fn tuning_history_id(device_key: &str) -> String {
    format!("{TUNING_HISTORY_PREFIX}{device_key}")
}

/// The key of the device a history line is about, when `id` is
/// [`tuning_history_id`] of it.
pub fn tuning_history_device(id: &str) -> Option<&str> {
    id.strip_prefix(TUNING_HISTORY_PREFIX)
}

/// One line of enforcement history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEvent {
    /// When, seconds since the Unix epoch.
    pub unix_secs: u64,
    /// Tweak or custom action ID, [`POWER_HISTORY_ID`] for a line the power
    /// settings wrote, [`REGION_HISTORY_ID`] for one the time and language
    /// settings wrote, [`MMAGENT_HISTORY_ID`] for one the memory management
    /// settings wrote, or [`tuning_history_id`] of a device for a line its
    /// tuning wrote. A line may also name an entry that is gone since, or
    /// none (empty) when it is about the service's own state.
    pub id: String,
    /// What happened.
    pub kind: HistoryKind,
    /// Details, e.g. `HKLM\…\AllowTelemetry: dword:3 → dword:0`. Technical
    /// words only when there is a `note`, which says the rest.
    pub detail: String,
    /// What happened beyond the kind, as data the app words; `None` for a
    /// line the kind and the detail say all of, and for lines saved before
    /// notes existed, whose detail is a whole English sentence.
    ///
    /// Encoded as postcard bytes in a hex string, in the history file and on
    /// the wire alike: a note's types then go through postcard alone, which
    /// the service links anyway, not through TOML's serde too, which cost
    /// the service's size budget some 60 KB (decision 90).
    #[serde(default, with = "note_bytes")]
    pub note: Option<HistoryNote>,
}

/// [`HistoryEvent::note`] as postcard bytes in a hex string.
mod note_bytes {
    use serde::{Deserialize, Deserializer, Serializer};

    use super::HistoryNote;

    pub fn serialize<S: Serializer>(note: &Option<HistoryNote>, to: S) -> Result<S::Ok, S::Error> {
        let Some(note) = note else { return to.serialize_none() };
        let bytes = postcard::to_stdvec(note).map_err(serde::ser::Error::custom)?;
        let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        to.serialize_some(&hex)
    }

    /// A note that doesn't decode, as one a later release wrote may not,
    /// is dropped: the line keeps its kind and detail.
    pub fn deserialize<'de, D: Deserializer<'de>>(
        from: D,
    ) -> Result<Option<HistoryNote>, D::Error> {
        let Some(hex) = Option::<String>::deserialize(from)? else { return Ok(None) };
        if hex.len() % 2 != 0 {
            return Ok(None);
        }
        let bytes: Option<Vec<u8>> = (0..hex.len())
            .step_by(2)
            .map(|at| hex.get(at..at + 2).and_then(|pair| u8::from_str_radix(pair, 16).ok()))
            .collect();
        Ok(bytes.and_then(|bytes| postcard::from_bytes(&bytes).ok()))
    }
}

impl HistoryEvent {
    /// The line in English, as the command line writes it: the note's
    /// sentence around the detail, or the detail alone.
    pub fn text(&self) -> String {
        let detail = &self.detail;
        let Some(note) = &self.note else { return detail.clone() };
        match note {
            HistoryNote::HistorySetAside { kept } => format!(
                "The saved history couldn't be read, so it starts empty. The file was kept as {kept}: {detail}"
            ),
            HistoryNote::HistoryHeld => format!(
                "The saved history couldn't be read, so new lines are kept in memory until it can be. The file is left as it is: {detail}"
            ),
            HistoryNote::OriginalsSetAside { kept } => format!(
                "The saved original settings couldn't be read, so earlier changes can't be put back automatically. The file was kept as {kept}: {detail}"
            ),
            HistoryNote::OriginalsHeld => format!(
                "The saved original settings couldn't be read, so nothing is changed until they can be. The file is left as it is: {detail}"
            ),
            HistoryNote::NotSetAgain { error } => format!("Couldn't set {detail} again: {error}"),
            HistoryNote::LeftForOther { another_way } => {
                let how = if *another_way {
                    "sets the same setting another way"
                } else {
                    "sets the same setting too"
                };
                format!(
                    "Left {detail} as it is for now: another entry that is on {how}. The original is put back when that entry is off."
                )
            }
            HistoryNote::OriginalUnknown => format!(
                "Couldn't put back {detail}: the plan already had this value when SysPilot first saw it, so its own value is unknown. It keeps whatever it holds now."
            ),
            HistoryNote::NotReverted { error } => format!("Couldn't put back {detail}: {error}"),
            HistoryNote::Contested { value, retry_secs } => format!(
                "{detail} keeps being changed to {value} by another program. Next attempt in {retry_secs} s."
            ),
            HistoryNote::Replaced { was } => format!("{detail} (was {was})"),
            HistoryNote::NotEnforceable(error) => format!("{detail}: {error}"),
            HistoryNote::Failed(failure) => format!("{detail}: {failure}"),
            HistoryNote::PowerProblems(problems) => {
                problems.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n")
            }
            HistoryNote::PowerHeldBack => crate::power::HELD_BACK_TEXT.to_owned(),
            HistoryNote::PowerPutBack { plan_in_use, settings, switches, cause } => {
                let mut parts = Vec::new();
                if let Some(plan) = plan_in_use {
                    parts.push(format!("{plan} as the plan in use"));
                }
                for crate::power::PlanCount { plan, count } in settings {
                    let noun = if *count == 1 { "setting" } else { "settings" };
                    parts.push(format!("{count} {noun} of {plan}"));
                }
                parts.extend(switches.iter().map(ToString::to_string));
                let line = format!("Put back {}", english_list(&parts));
                match cause {
                    Some(cause) => format!("{line} {cause}"),
                    None => line,
                }
            }
            HistoryNote::PowerSwitched { plan, on_battery } => {
                let source = if *on_battery { "on battery" } else { "plugged in" };
                format!("Switched to {plan} because the PC is {source}")
            }
            HistoryNote::RegionProblems(problems) => {
                problems.iter().map(ToString::to_string).collect::<Vec<_>>().join(" ")
            }
            HistoryNote::RegionHeldBack => crate::region::HELD_BACK_TEXT.to_owned(),
            HistoryNote::RegionPutBack { time, user, cause } => {
                let parts: Vec<String> = time
                    .iter()
                    .map(|part| part.english().to_owned())
                    .chain(user.iter().map(|part| part.english().to_owned()))
                    .collect();
                let line = format!("Put back {}", english_list(&parts));
                match cause {
                    Some(cause) => format!("{line} {cause}"),
                    None => line,
                }
            }
            HistoryNote::ClockSynced { cause } => {
                format!("Synced the clock with the internet {cause}")
            }
            HistoryNote::ClockNotSynced(problem) => {
                format!("The clock couldn't be synced. {problem}")
            }
            HistoryNote::TuningSetAgain { count, cause } => {
                let noun = if *count == 1 { "value" } else { "values" };
                format!("Set {count} {noun} again {cause}")
            }
            HistoryNote::TuningNotSet => format!("The values couldn't be set: {detail}"),
            HistoryNote::TuningDefaultsNotPutBack => {
                format!("The defaults couldn't be put back: {detail}")
            }
            HistoryNote::TuningContested => crate::tuning::CONTESTED_TEXT.to_owned(),
            HistoryNote::TuningHeld => crate::tuning::HELD_TEXT.to_owned(),
            HistoryNote::TuningHeldMoved => crate::tuning::HELD_MOVED_TEXT.to_owned(),
            HistoryNote::MmAgentProblems(problems) => {
                problems.iter().map(ToString::to_string).collect::<Vec<_>>().join(" ")
            }
            HistoryNote::MmAgentHeldBack => crate::mmagent::HELD_BACK_TEXT.to_owned(),
            HistoryNote::MmAgentPutBack { parts, cause } => {
                let parts: Vec<String> =
                    parts.iter().map(|part| part.english().to_owned()).collect();
                let line = format!("Put back {}", english_list(&parts));
                match cause {
                    Some(cause) => format!("{line} {cause}"),
                    None => line,
                }
            }
        }
    }
}

/// What a [`HistoryEvent`] says beyond its kind, as data, so that the app
/// says it in its language. The event's `detail` holds the technical part:
/// the setting it is about, as `describe` words it, or an error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HistoryNote {
    /// The saved history couldn't be read and was set aside under `kept`;
    /// it starts empty. The detail is the parse error.
    HistorySetAside {
        /// The name the file was kept under.
        kept: String,
    },
    /// The saved history can't be read; new lines are kept in memory until
    /// it can be. The detail is why.
    HistoryHeld,
    /// The saved original settings couldn't be read and were set aside under
    /// `kept`, so earlier changes can't be put back automatically.
    OriginalsSetAside {
        /// The name the file was kept under.
        kept: String,
    },
    /// The saved original settings can't be read; nothing is changed until
    /// they can be. The detail is why.
    OriginalsHeld,
    /// The setting couldn't be set again.
    NotSetAgain {
        /// Why, in technical words.
        error: String,
    },
    /// The setting was left as it is for now: another entry that is on sets
    /// it too. The original is put back when that entry is off.
    LeftForOther {
        /// Whether the other entry sets it to another value.
        another_way: bool,
    },
    /// The setting couldn't be reverted: the plan already had this value
    /// when SysPilot first saw it, so it keeps what it holds now.
    OriginalUnknown,
    /// The setting couldn't be reverted; it is tried again.
    NotReverted {
        /// Why, in technical words.
        error: String,
    },
    /// Another program keeps changing the setting.
    Contested {
        /// The value it keeps setting.
        value: String,
        /// When SysPilot tries again, in seconds.
        retry_secs: u64,
    },
    /// The setting was set over another value.
    Replaced {
        /// The value it had.
        was: String,
    },
    /// Windows doesn't allow the change.
    NotEnforceable(SystemError),
    /// The setting couldn't be applied, or clashes with another entry.
    Failed(Failure),
    /// What went wrong keeping the power options, a line each.
    PowerProblems(Vec<crate::power::PowerProblem>),
    /// Something kept changing the power settings, so SysPilot stopped
    /// putting them back until the PC restarts or wakes up.
    PowerHeldBack,
    /// Power options were put back.
    PowerPutBack {
        /// The plan put back in use, if it was.
        plan_in_use: Option<crate::power::PlanRef>,
        /// How many settings of each plan.
        settings: Vec<crate::power::PlanCount>,
        /// The machine-wide switches.
        switches: Vec<crate::power::SwitchState>,
        /// Why, when it wasn't the user who asked.
        cause: Option<HistoryCause>,
    },
    /// The plan chosen for the power source was switched on.
    PowerSwitched {
        /// The plan.
        plan: crate::power::PlanRef,
        /// Whether the PC went on battery, or else was plugged in.
        on_battery: bool,
    },
    /// What went wrong keeping the time and language settings.
    RegionProblems(Vec<crate::region::RegionProblem>),
    /// Something kept changing the time and language settings, so SysPilot
    /// stopped putting them back until the PC restarts or wakes up.
    RegionHeldBack,
    /// Time and language settings were put back.
    RegionPutBack {
        /// The time settings.
        time: Vec<crate::region::TimePart>,
        /// The settings of the user's account.
        user: Vec<crate::region::UserPart>,
        /// Why, when it wasn't the user who asked.
        cause: Option<HistoryCause>,
    },
    /// The clock was synced with the internet.
    ClockSynced {
        /// Why: SysPilot syncs it on its own only after something happened.
        cause: HistoryCause,
    },
    /// The clock couldn't be synced, and SysPilot gave up for now.
    ClockNotSynced(crate::region::JobFailure),
    /// A device's tuning values were set again.
    TuningSetAgain {
        /// How many values differed.
        count: u32,
        /// Why they were set again.
        cause: HistoryCause,
    },
    /// A device's tuning values couldn't be set; the detail is why, as the
    /// driver or the tuner said it.
    TuningNotSet,
    /// A device's defaults couldn't be put back; the detail is why.
    TuningDefaultsNotPutBack,
    /// Something else keeps changing a device's values, so SysPilot stopped
    /// setting them ([`crate::tuning::CONTESTED_TEXT`]).
    TuningContested,
    /// A device's values weren't set because Windows didn't shut down
    /// normally, or a graphics engine stopped responding, after they were ([`crate::tuning::HELD_TEXT`]).
    TuningHeld,
    /// A device's values weren't set because cards of its kind changed slots
    /// ([`crate::tuning::HELD_MOVED_TEXT`]).
    TuningHeldMoved,
    /// What went wrong keeping the memory management settings.
    MmAgentProblems(Vec<MmAgentProblem>),
    /// Something kept changing the memory management settings, so SysPilot
    /// stopped putting them back until the PC restarts or wakes up.
    MmAgentHeldBack,
    /// Memory management settings were put back.
    MmAgentPutBack {
        /// Which settings were put back.
        parts: Vec<MmAgentPart>,
        /// Why, when it wasn't the user who asked.
        cause: Option<HistoryCause>,
    },
}

/// Why settings were put back or set again on their own, for a history
/// line. [`Display`](std::fmt::Display) is the English end of the line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HistoryCause {
    /// The PC restarted.
    Restart,
    /// The PC woke up.
    Wake,
    /// Someone signed in.
    SignIn,
    /// Something else made a change.
    ChangedElsewhere,
}

impl std::fmt::Display for HistoryCause {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Restart => "after a restart",
            Self::Wake => "after the PC woke up",
            Self::SignIn => "after someone signed in",
            Self::ChangedElsewhere => "after something else made a change",
        })
    }
}

/// `parts` as an English list: "a, b and c".
fn english_list(parts: &[String]) -> String {
    match parts {
        [] => String::new(),
        [only] => only.clone(),
        [first @ .., last] => format!("{} and {last}", first.join(", ")),
    }
}

/// Installation state of the PawnIO driver.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DriverState {
    /// PawnIO is not installed.
    Missing,
    /// Installed and usable.
    Ready {
        /// Driver version, e.g. `2.2.0`.
        version: String,
    },
    /// Installed, but older than the service supports.
    TooOld {
        /// Installed version.
        version: String,
        /// Oldest supported version.
        required: String,
    },
    /// Installed, but it could not be opened.
    Failed {
        /// The error.
        error: String,
    },
}

/// A capability that depends on the driver, the hardware or the build.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Feature {
    /// Stable key, e.g. `cpu-sensors`, `board-sensors`, `memory-sensors`,
    /// `fan-control`.
    pub key: String,
    /// Display name.
    pub title: String,
    /// Whether it works on this machine right now.
    pub available: bool,
    /// What it found, or the error, in technical words: chip names,
    /// counts, a module's file name. Shown as it is.
    pub detail: String,
    /// Why it doesn't work, when it doesn't.
    pub problem: Option<FeatureProblem>,
}

/// Why a [`Feature`] doesn't work, as data the app words. Its
/// [`Display`](std::fmt::Display) is the English of the command line; the
/// feature's `detail` says more.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FeatureProblem {
    /// The driver can't be used; [`DriverState`] says why.
    NeedsDriver,
    /// This build leaves it out.
    NotInBuild,
    /// Only Intel and AMD processors are supported.
    ProcessorUnsupported,
    /// No supported sensor chip was found on the board.
    NoSensorChip,
    /// The driver's module doesn't support this machine.
    MachineUnsupported,
    /// No memory module with a temperature sensor was found.
    NoModuleSensor,
    /// The hardware couldn't be read.
    Unreadable,
    /// The fans are read-only.
    FansReadOnly(FanReadOnly),
}

impl std::fmt::Display for FeatureProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NeedsDriver => f.write_str("needs PawnIO"),
            Self::NotInBuild => f.write_str("not part of this version"),
            Self::ProcessorUnsupported => {
                f.write_str("only Intel and AMD processors are supported")
            }
            Self::NoSensorChip => f.write_str("no supported sensor chip was found"),
            Self::MachineUnsupported => f.write_str("this machine isn't supported"),
            Self::NoModuleSensor => {
                f.write_str("no memory module with a temperature sensor was found")
            }
            Self::Unreadable => f.write_str("it couldn't be read"),
            Self::FansReadOnly(reason) => write!(f, "fans are read-only: {reason}"),
        }
    }
}

/// Why the fans are read-only, as data the app words.
/// [`Display`](std::fmt::Display) is the English of the command line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FanReadOnly {
    /// The driver can't be used; [`DriverState`] says why.
    NeedsDriver,
    /// The board's name couldn't be read.
    NoBoardName,
    /// The board's sensor chip has no fan control.
    ChipWithoutControl {
        /// The chip.
        chip: String,
    },
    /// No supported sensor chip was found on the board.
    NoChip,
    /// The board isn't in the catalog.
    NotInCatalog,
    /// The board's entry hasn't been validated.
    NotValidated,
    /// The entry is for another chip than the board has.
    ChipMismatch {
        /// The chip the entry names.
        catalog: String,
        /// The chip found.
        detected: String,
    },
    /// The board catalog couldn't be read.
    CatalogUnread {
        /// Why, in technical words.
        detail: String,
    },
}

impl std::fmt::Display for FanReadOnly {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NeedsDriver => f.write_str("PawnIO can't be used"),
            Self::NoBoardName => f.write_str("the board's name couldn't be read"),
            Self::ChipWithoutControl { chip } => {
                write!(f, "the board's sensor chip is {chip}, which has no fan control")
            }
            Self::NoChip => f.write_str("no supported sensor chip was found on the board"),
            Self::NotInCatalog => f.write_str("the board isn't in the catalog"),
            Self::NotValidated => f.write_str("the board's entry hasn't been validated"),
            Self::ChipMismatch { catalog, detected } => {
                write!(f, "the entry is for {catalog} but the board has {detected}")
            }
            Self::CatalogUnread { detail } => {
                write!(f, "the board catalog couldn't be read: {detail}")
            }
        }
    }
}

/// Whether SysPilot may drive the fans of this machine, and if not, why.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum FanAvailability {
    /// This build has no fan control: the `fan-control` cargo feature is off,
    /// as in every release.
    #[default]
    NotInBuild,
    /// Fan speeds are shown and nothing is written.
    ReadOnly {
        /// Why: PawnIO can't be used, the board is not in the catalog, or
        /// its entry has not been validated.
        reason: FanReadOnly,
    },
    /// The board's entry is validated, the driver works and curves in the
    /// profile are followed.
    Controllable,
}

/// Where a fan channel stands. Mirrors the controller's phases.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum FanPhase {
    /// The BIOS controls the channel.
    #[default]
    Bios,
    /// SysPilot holds the channel in manual mode and follows its curve.
    Manual,
    /// A temperature source failed, so the fan is held at 100 %.
    FailSafe,
    /// Handing the channel back to the BIOS failed and is retried.
    ReleasePending,
    /// Found in manual mode with no saved original; left alone.
    Blocked,
}

/// One fan output of the board: what the catalog says about it, what the
/// profile asks of it and what the controller is doing.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct FanChannelStatus {
    /// The channel key, `board.pwm<N>`: the key of its duty sensor. A profile
    /// curve names the channel by this key.
    pub channel: String,
    /// The header's name on the board, from the catalog entry. The key when
    /// the board has no entry.
    pub label: String,
    /// The key of the tachometer sensor of the fan on this output, when the
    /// catalog entry names its input, e.g. `board.fan2`.
    pub tach_sensor: Option<String>,
    /// The lowest duty the catalog entry allows, percent; 0 when unknown.
    pub min_duty_pct: u8,
    /// The profile's curve for this channel: temperature and duty points.
    /// Empty when the profile has none.
    pub curve: Vec<crate::profile::CurvePoint>,
    /// Sensor keys that drive the curve; the hottest wins.
    pub sources: Vec<String>,
    /// Whether the controller follows the curve: the profile enables it and
    /// the board is [`FanAvailability::Controllable`].
    pub active: bool,
    /// The duty the controller last asked for, percent. `None` while the
    /// BIOS holds the channel.
    pub target_duty_pct: Option<u8>,
    /// Where the channel stands.
    pub phase: FanPhase,
    /// The last thing that went wrong with this channel, if it is still so.
    pub problem: Option<FanProblem>,
}

/// Fan control as the service sees it. Part of [`ServiceStatus`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct FanStatus {
    /// Whether curves are followed, and if not why.
    pub availability: FanAvailability,
    /// The board as the catalog names it, e.g. `MACHINIST E5-MR9A PRO`; empty
    /// when the machine's board is unknown.
    pub board: String,
    /// The board entry's channels and any profile curve on a channel the
    /// entry does not list. Empty for a board that is not in the catalog.
    pub channels: Vec<FanChannelStatus>,
}

/// What the controller does with one channel right now; the part of
/// [`FanChannelStatus`] that changes while the service runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FanRuntime {
    /// The channel key, as in [`FanChannelStatus::channel`].
    pub channel: String,
    /// Where the channel stands.
    pub phase: FanPhase,
    /// The duty last asked for, percent.
    pub target_duty_pct: Option<u8>,
    /// The last problem, if it is still so.
    pub problem: Option<FanProblem>,
}

/// A step of fan control that can fail, as a [`FanProblem`] names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FanStep {
    /// Reading whether the channel is in manual mode, and at what duty.
    ReadingState,
    /// Reading the BIOS registers before taking control.
    ReadingOriginal,
    /// Saving the BIOS registers before taking control.
    SavingOriginal,
    /// Reading the BIOS registers saved by an earlier run.
    ReadingStoredOriginal,
    /// Working out the duty from the curve.
    FollowingCurve,
    /// Taking manual control.
    TakingControl,
    /// Setting the duty.
    SettingDuty,
    /// Raising the duty to the channel's minimum.
    RaisingToMinimum,
    /// Setting full speed for the fail-safe.
    WritingFullSpeed,
    /// Writing the BIOS registers back.
    RestoringBios,
    /// Deleting the saved BIOS registers once they were written back.
    ClearingStoredOriginal,
}

impl FanStep {
    /// The step in English, as the middle of a sentence names it.
    pub fn english(self) -> &'static str {
        match self {
            Self::ReadingState => "reading the channel state",
            Self::ReadingOriginal => "reading the original registers",
            Self::SavingOriginal => "saving the original registers",
            Self::ReadingStoredOriginal => "reading the stored original",
            Self::FollowingCurve => "following the curve",
            Self::TakingControl => "taking manual control",
            Self::SettingDuty => "setting the duty",
            Self::RaisingToMinimum => "raising to the minimum duty",
            Self::WritingFullSpeed => "writing 100 % for the fail-safe",
            Self::RestoringBios => "restoring the BIOS registers",
            Self::ClearingStoredOriginal => "clearing the stored original",
        }
    }
}

/// What went wrong with a fan channel, as data the app words.
/// [`Display`](std::fmt::Display) is the English of the command line and the
/// sensor log. Errors inside are technical words, shown as they are.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FanProblem {
    /// A curve or a saved record the board's entry doesn't explain, or a
    /// session that couldn't start, in technical words.
    Technical(String),
    /// A step failed; the controller carried on safely.
    StepFailed {
        /// The step.
        step: FanStep,
        /// Why, in technical words.
        error: String,
    },
    /// The fan runs at full speed because something failed.
    FullSpeed {
        /// What failed, in technical words.
        reason: String,
        /// Another program held the hardware bus, so the write didn't wait
        /// for it.
        without_bus: bool,
    },
    /// The fan is held at full speed until the BIOS registers can be written
    /// back.
    HeldAtFullSpeed {
        /// Why they couldn't be yet: the step and its error.
        cause: Option<(FanStep, String)>,
        /// Another program held the hardware bus, so the write didn't wait
        /// for it.
        without_bus: bool,
    },
    /// Another program held the hardware bus, so SysPilot handed the fan
    /// back to the BIOS without waiting for it.
    HandedBackWithoutBus,
    /// Fan control stopped after an internal error and stays off until the
    /// service restarts.
    Halted,
    /// The channel was found in manual mode with no saved BIOS registers, so
    /// it is left alone.
    ManualWithoutOriginal {
        /// The duty it was at, percent.
        duty_pct: u8,
    },
}

/// What the status adds when a write didn't wait for the hardware bus.
const FULL_SPEED_WITHOUT_BUS: &str = "another program is holding the hardware bus, so SysPilot set the fan to full speed without waiting for it";

impl std::fmt::Display for FanProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Technical(text) => f.write_str(text),
            Self::StepFailed { step, error } => write!(f, "{}: {error}", step.english()),
            Self::FullSpeed { reason, without_bus } => {
                f.write_str(reason)?;
                if *without_bus {
                    write!(f, "; {FULL_SPEED_WITHOUT_BUS}")?;
                }
                Ok(())
            }
            Self::HeldAtFullSpeed { cause, without_bus } => {
                f.write_str("held at 100 % until the BIOS registers are written back: ")?;
                match cause {
                    Some((step, error)) => write!(f, "{}: {error}", step.english())?,
                    None => f.write_str("unknown")?,
                }
                if *without_bus {
                    write!(f, "; {FULL_SPEED_WITHOUT_BUS}")?;
                }
                Ok(())
            }
            Self::HandedBackWithoutBus => f.write_str(
                "another program is holding the hardware bus, so SysPilot handed the fan back to the BIOS without waiting for it",
            ),
            Self::Halted => f.write_str(
                "fan control stopped after an internal error and stays off until the service restarts",
            ),
            Self::ManualWithoutOriginal { duty_pct } => write!(
                f,
                "manual mode at {duty_pct} % with no stored original; not recorded as the BIOS mode"
            ),
        }
    }
}

/// Where the service stands with updating itself.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum UpdateState {
    /// Nothing is known to be newer and nothing is under way.
    #[default]
    Idle,
    /// Looking for a new version.
    Checking,
    /// A newer version is published and has not been installed.
    Available {
        /// The version, e.g. `0.2.1`.
        version: String,
    },
    /// The new version is being downloaded, verified or installed. The
    /// service stops while its files are replaced.
    Installing,
    /// The last check or installation did not work.
    Failed {
        /// Why.
        reason: crate::update::UpdateFailure,
    },
    /// This copy does not update itself: a console run or a test instance.
    Unavailable,
}

/// Updates as the service sees them. Part of [`ServiceStatus`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct UpdateStatus {
    /// What the profile asks for.
    pub mode: UpdateMode,
    /// Where things stand.
    pub state: UpdateState,
    /// When a check last succeeded, seconds since the Unix epoch. `None`
    /// since the service started.
    pub checked_unix: Option<u64>,
}

/// Answer to [`Request::Status`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceStatus {
    /// Service version.
    pub version: String,
    /// Instance name the service runs under.
    pub instance: String,
    /// Seconds since the service started.
    pub uptime_secs: u64,
    /// Whether it runs as a console process instead of a Windows service.
    pub console: bool,
    /// PawnIO driver state.
    pub driver: DriverState,
    /// Where the user can get PawnIO.
    pub driver_url: String,
    /// Driver- and hardware-dependent capabilities.
    pub features: Vec<Feature>,
    /// Connected event subscribers.
    pub subscribers: u32,
    /// Whether sensors are being sampled right now.
    pub sampling: bool,
    /// Windows build number, for filtering catalog entries.
    pub os_build: u32,
    /// Directory sensor logs are written to.
    pub log_dir: String,
    /// Whether this build can drive fans. Off until fan control has been
    /// validated on real hardware.
    pub fan_control: bool,
    /// What fan control does on this machine: channels, curves and phases.
    pub fans: FanStatus,
    /// Whether a new version is available and what is done about it.
    pub update: UpdateStatus,
    /// The devices that can be tuned and where each stands.
    pub tuning: TuningStatus,
    /// The power plans, their settings, hibernation and fast startup.
    pub power: PowerStatus,
    /// The time zone, the clock, and the asking user's languages,
    /// keyboards and formats.
    pub region: RegionStatus,
    /// The memory management (`MMAgent`) settings.
    pub mmagent: MmAgentStatus,
    /// Things the user should know about, e.g. a profile that could not be
    /// read. Empty when all is well.
    pub problems: Vec<StatusProblem>,
}

/// Answer to [`Request::SystemInfo`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SystemInfo {
    /// Headline facts for the summary view.
    pub summary: SystemSummary,
    /// Everything else, grouped for display.
    pub sections: Vec<InfoSection>,
}

/// Headline facts about the machine. Empty strings mean "unknown".
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SystemSummary {
    /// Computer name.
    pub computer: String,
    /// System or motherboard model.
    pub model: String,
    /// Processor name.
    pub cpu: String,
    /// Graphics adapter names.
    pub gpus: Vec<String>,
    /// Installed memory in bytes.
    pub memory_bytes: u64,
    /// Windows edition, version and build.
    pub os: String,
    /// BIOS vendor, version and date.
    pub bios: String,
}

/// A titled group of label/value rows.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct InfoSection {
    /// Group title, e.g. `Motherboard` or `Memory module 1`.
    pub title: String,
    /// Rows as (label, value).
    pub rows: Vec<(String, String)>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The history file keeps notes, so every note must survive it, the
    /// nested power problems too.
    #[test]
    fn every_kind_of_history_note_survives_the_history_file() {
        use crate::power::{PlanCount, PlanRef, PowerPart, PowerProblem, SwitchState};
        #[derive(Debug, PartialEq, Serialize, Deserialize)]
        struct File {
            event: Vec<HistoryEvent>,
        }
        let denied =
            SystemError { context: "write".into(), kind: SystemErrorKind::AccessDenied, code: 5 };
        let plan = PlanRef { guid: "{b}".into(), name: None };
        let notes = [
            HistoryNote::Replaced { was: "dword:7".into() },
            HistoryNote::NotEnforceable(denied.clone()),
            HistoryNote::PowerProblems(vec![PowerProblem::PlanNotOn {
                plan: plan.clone(),
                error: denied,
            }]),
            HistoryNote::PowerHeldBack,
            HistoryNote::PowerPutBack {
                plan_in_use: None,
                settings: vec![PlanCount { plan: plan.clone(), count: 2 }],
                switches: vec![SwitchState { part: PowerPart::FastStartup, on: false }],
                cause: Some(HistoryCause::ChangedElsewhere),
            },
            HistoryNote::PowerSwitched { plan, on_battery: true },
            HistoryNote::RegionPutBack {
                time: vec![crate::region::TimePart::AutoTime],
                user: vec![crate::region::UserPart::Languages],
                cause: None,
            },
            HistoryNote::ClockSynced { cause: HistoryCause::Wake },
            HistoryNote::ClockNotSynced(crate::region::JobFailure::NoTimeServer),
            HistoryNote::RegionHeldBack,
            HistoryNote::TuningSetAgain { count: 2, cause: HistoryCause::SignIn },
            HistoryNote::TuningNotSet,
            HistoryNote::TuningHeldMoved,
            HistoryNote::MmAgentProblems(vec![
                crate::mmagent::MmAgentProblem::ReadFailed(
                    crate::mmagent::MmAgentFailure::TimedOut { seconds: 30 },
                ),
                crate::mmagent::MmAgentProblem::ApplyFailed(
                    crate::mmagent::MmAgentFailure::ExitCode(-1),
                ),
                crate::mmagent::MmAgentProblem::ReadFailed(
                    crate::mmagent::MmAgentFailure::NotStarted(SystemError {
                        context: "start powershell.exe".into(),
                        kind: SystemErrorKind::NotFound,
                        code: 2,
                    }),
                ),
                crate::mmagent::MmAgentProblem::ReadFailed(
                    crate::mmagent::MmAgentFailure::BadOutput,
                ),
                crate::mmagent::MmAgentProblem::Unsupported(vec![
                    crate::mmagent::MmAgentPart::OperationApi,
                    crate::mmagent::MmAgentPart::ApplicationLaunchPrefetching,
                ]),
            ]),
            HistoryNote::MmAgentHeldBack,
            HistoryNote::MmAgentPutBack {
                parts: vec![crate::mmagent::MmAgentPart::MemoryCompression],
                cause: Some(HistoryCause::Wake),
            },
        ];
        let file = File {
            event: notes
                .into_iter()
                .map(|note| HistoryEvent {
                    unix_secs: 1,
                    id: "power".into(),
                    kind: HistoryKind::Restored,
                    detail: String::new(),
                    note: Some(note),
                })
                .collect(),
        };
        let text = toml::to_string(&file).unwrap();
        let read: File = toml::from_str(&text).unwrap();
        assert_eq!(read, file, "(history file read back): expected every note as written");
    }
    use crate::action::{Action, RegData, RegistryAction, Scope};
    use crate::frame::{read_frame, write_frame};
    use std::io::Cursor;

    fn round_trip<T>(message: &T) -> T
    where
        T: Serialize + serde::de::DeserializeOwned,
    {
        let mut wire = Vec::new();
        write_frame(&mut wire, message).unwrap();
        read_frame(&mut Cursor::new(wire)).unwrap()
    }

    fn custom_action() -> CustomAction {
        CustomAction {
            id: "custom.scratch".into(),
            title: "Scratch".into(),
            enabled: true,
            action: Action::Registry(RegistryAction {
                scope: Scope::Machine,
                key: r"SOFTWARE\SysPilot-Test".into(),
                name: "Value".into(),
                data: RegData::Dword(1),
            }),
            triggers: vec![],
        }
    }

    #[test]
    fn every_request_round_trips() {
        let requests = [
            Request::Hello { protocol: 1 },
            Request::Status,
            Request::Catalog,
            Request::States,
            Request::Profile,
            Request::History { limit: 50 },
            Request::Sensors,
            Request::SystemInfo,
            Request::Subscribe { sensors: true },
            Request::SetTweak { id: "privacy.x".into(), enabled: true },
            Request::PutCustom(custom_action()),
            Request::RemoveCustom { id: "custom.scratch".into() },
            Request::Reapply { id: "privacy.x".into() },
            Request::SetProfile(Profile::default()),
            Request::SetLogging(LoggingConfig::default()),
            Request::SetFans(vec![]),
            Request::ClearHistory,
            Request::Shutdown,
            Request::SetUpdates(UpdateMode::Automatic),
            Request::CheckForUpdate,
            Request::InstallUpdate,
            Request::SetTuning(vec![]),
            Request::ApplyTuning,
            Request::RefreshTuning,
            Request::ChangePower(PowerChange::CreatePlan {
                from: crate::power::BALANCED_PLAN.into(),
                name: "Quiet".into(),
            }),
            Request::ChangePower(PowerChange::Value {
                plan: crate::power::BALANCED_PLAN.into(),
                setting: "display-off".into(),
                plugged_in: Some(600),
                battery: None,
            }),
            Request::ApplyPower,
            Request::ChangeRegion(RegionChange::Languages {
                languages: vec![crate::region::Language {
                    tag: "pt-BR".into(),
                    keyboards: vec!["0416:00020409".into()],
                }],
                default_keyboard: Some("0416:00020409".into()),
            }),
            Request::ChangeRegion(RegionChange::Location(32)),
            Request::ApplyRegion,
            Request::ChangeMmAgent(crate::mmagent::MmAgentChange::MaxOperationApiFiles(512)),
            Request::ChangeMmAgent(crate::mmagent::MmAgentChange::Keep(true)),
            Request::ApplyMmAgent,
            Request::RefreshMmAgent,
            Request::SetTweaks { ids: vec!["privacy.x".into(), "privacy.y".into()], enabled: true },
            Request::ChangeTweaks(vec![
                TweakChange { id: "privacy.x".into(), keep: Keep::LeaveAlone },
                TweakChange { id: "privacy.y".into(), keep: Keep::Default },
                TweakChange { id: "privacy.z".into(), keep: Keep::Choice("weekly".into()) },
            ]),
        ];
        for request in requests {
            assert_eq!(round_trip(&request), request);
        }
    }

    #[test]
    fn a_requirement_refusal_names_every_entry_in_english() {
        let name = |title: &str| EntryName { id: format!("x.{title}"), title: title.into() };
        let requires = RefusalReason::Requires {
            id: "x.top".into(),
            title: "Top".into(),
            missing: vec![name("Base"), name("Mid"), name("Side")],
        };
        assert_eq!(
            requires.to_string(),
            "Top needs Base, Mid and Side to be on. Turn on Base, Mid and Side first, or name every ID in one command."
        );
        let required_by = RefusalReason::RequiredBy {
            id: "x.base".into(),
            title: "Base".into(),
            dependents: vec![name("Top"), name("Mid")],
        };
        assert_eq!(
            required_by.to_string(),
            "Base is needed by Top and Mid. Turn off Top and Mid first, or name every ID in one command."
        );
        let one = RefusalReason::RequiredBy {
            id: "x.base".into(),
            title: "Base".into(),
            dependents: vec![name("Top")],
        };
        assert_eq!(
            one.to_string(),
            "Base is needed by Top. Turn off Top first, or name every ID in one command."
        );
        for reason in [requires, required_by] {
            assert_eq!(round_trip(&reason), reason);
        }
        let waiting = Inapplicable::RequirementOff { id: "x.base".into(), title: "Base".into() };
        assert_eq!(waiting.to_string(), "needs Base to be on");
        assert_eq!(round_trip(&waiting), waiting);
        assert_eq!(english_titles(&[]), "", "(no entries)");
    }

    #[test]
    fn only_requests_that_neither_change_nor_reveal_configuration_are_open() {
        let open = [
            Request::Hello { protocol: 1 },
            Request::Status,
            Request::Catalog,
            Request::States,
            Request::Sensors,
            Request::SystemInfo,
            Request::Subscribe { sensors: false },
            Request::RefreshTuning,
            Request::RefreshMmAgent,
        ];
        for request in &open {
            assert!(
                !request.requires_elevation(),
                "({request:?}): expected it open to every signed-in user"
            );
        }

        let privileged = [
            Request::SetTweaks { ids: Vec::new(), enabled: false },
            Request::ChangeTweaks(Vec::new()),
            Request::Profile,
            Request::History { limit: 1 },
            Request::SetTweak { id: String::new(), enabled: false },
            Request::PutCustom(custom_action()),
            Request::RemoveCustom { id: String::new() },
            Request::Reapply { id: String::new() },
            Request::SetProfile(Profile::default()),
            Request::SetLogging(LoggingConfig::default()),
            Request::SetFans(vec![]),
            Request::ClearHistory,
            Request::Shutdown,
            Request::SetUpdates(UpdateMode::Off),
            Request::CheckForUpdate,
            Request::InstallUpdate,
            Request::SetTuning(vec![]),
            Request::ApplyTuning,
            Request::ChangePower(PowerChange::Enforce(true)),
            Request::ApplyPower,
            Request::ChangeRegion(RegionChange::SyncNow),
            Request::ChangeRegion(RegionChange::Format("pt-BR".into())),
            Request::ApplyRegion,
            Request::ChangeMmAgent(crate::mmagent::MmAgentChange::MemoryCompression(false)),
            Request::ApplyMmAgent,
        ];
        for request in &privileged {
            assert!(
                request.requires_elevation(),
                "({request:?}): expected it to need an elevated administrator"
            );
        }
    }

    fn fan_status_with_every_availability() -> [FanStatus; 3] {
        let channel = FanChannelStatus {
            channel: "board.pwm2".into(),
            label: "Fan 2".into(),
            tach_sensor: Some("board.fan2".into()),
            min_duty_pct: 30,
            curve: vec![crate::profile::CurvePoint(40, 30), crate::profile::CurvePoint(80, 100)],
            sources: vec!["cpu.package.temp".into()],
            active: true,
            target_duty_pct: Some(45),
            phase: FanPhase::FailSafe,
            problem: Some(FanProblem::FullSpeed {
                reason: "(pwm2): expected a reading | received: none".into(),
                without_bus: false,
            }),
        };
        let board = "MACHINIST E5-MR9A PRO".to_owned();
        [
            FanStatus {
                availability: FanAvailability::Controllable,
                board: board.clone(),
                channels: vec![channel],
            },
            FanStatus {
                availability: FanAvailability::ReadOnly { reason: FanReadOnly::NotValidated },
                board,
                channels: vec![],
            },
            FanStatus::default(),
        ]
    }

    /// Every fan problem survives the wire, and its English is what the
    /// command line and the sensor log wrote before the problems were data.
    #[test]
    fn every_fan_problem_survives_the_wire_and_keeps_its_english() {
        let cases = [
            (FanProblem::Technical("(fan curve): x".into()), "(fan curve): x"),
            (
                FanProblem::StepFailed { step: FanStep::SettingDuty, error: "(bus): x".into() },
                "setting the duty: (bus): x",
            ),
            (
                FanProblem::FullSpeed { reason: "(tick gap): x".into(), without_bus: true },
                "(tick gap): x; another program is holding the hardware bus, so SysPilot set the fan to full speed without waiting for it",
            ),
            (
                FanProblem::HeldAtFullSpeed {
                    cause: Some((FanStep::RestoringBios, "(bus): x".into())),
                    without_bus: false,
                },
                "held at 100 % until the BIOS registers are written back: restoring the BIOS registers: (bus): x",
            ),
            (
                FanProblem::HandedBackWithoutBus,
                "another program is holding the hardware bus, so SysPilot handed the fan back to the BIOS without waiting for it",
            ),
            (
                FanProblem::Halted,
                "fan control stopped after an internal error and stays off until the service restarts",
            ),
            (
                FanProblem::ManualWithoutOriginal { duty_pct: 30 },
                "manual mode at 30 % with no stored original; not recorded as the BIOS mode",
            ),
        ];
        for (problem, english) in cases {
            assert_eq!(round_trip(&problem), problem, "(fan problem on the wire)");
            assert_eq!(problem.to_string(), english, "(fan problem in English)");
        }
    }

    #[test]
    fn the_fan_status_survives_the_wire_in_every_availability() {
        for fans in fan_status_with_every_availability() {
            assert_eq!(round_trip(&fans), fans);
        }
        assert_eq!(
            FanStatus::default().availability,
            FanAvailability::NotInBuild,
            "(fan status): expected a build without the feature to be the default"
        );
    }

    #[test]
    fn the_update_status_survives_the_wire_in_every_state() {
        let states = [
            UpdateState::Idle,
            UpdateState::Checking,
            UpdateState::Available { version: "0.2.1".into() },
            UpdateState::Installing,
            UpdateState::Failed {
                reason: crate::update::UpdateFailure::Unreachable(
                    crate::update::NetworkProblem::TimedOut,
                ),
            },
            UpdateState::Unavailable,
        ];
        for state in states {
            let status = UpdateStatus {
                mode: UpdateMode::Automatic,
                state,
                checked_unix: Some(1_800_000_000),
            };
            assert_eq!(round_trip(&status), status);
        }
        let fresh = UpdateStatus::default();
        assert_eq!(
            (fresh.mode, fresh.state),
            (UpdateMode::Notify, UpdateState::Idle),
            "(update status): expected a fresh install to look and tell, nothing more"
        );
    }

    #[test]
    fn a_tuned_devices_history_id_gives_back_its_key_and_no_other_id_does() {
        for key in ["gpu.amd-699f.bus-3", "gpu", "a-b.c-1"] {
            let id = tuning_history_id(key);
            assert_eq!(
                tuning_history_device(&id),
                Some(key),
                "(history id {id:?}): expected the device key {key:?} back"
            );
        }
        // Tweaks, custom actions, the power settings and a `tuning.` ID
        // (a catalog entry, were there a category of that name) are no device's.
        for id in [
            POWER_HISTORY_ID,
            REGION_HISTORY_ID,
            MMAGENT_HISTORY_ID,
            "privacy.advertising-id",
            "custom.mine",
            "tuning.gpu",
            "",
        ] {
            assert_eq!(
                tuning_history_device(id),
                None,
                "(history id {id:?}): expected no tuned device | received: one"
            );
        }
    }

    #[test]
    fn responses_round_trip() {
        let status = EntryStatus {
            id: "privacy.x".into(),
            enabled: true,
            state: ActionState::Contested { retry_in_secs: 120 },
            actions: vec![ActionStatus {
                state: ActionState::NotEnforceable {
                    reason: SystemError {
                        context: r"write HKLM\SOFTWARE\X\Value".into(),
                        kind: SystemErrorKind::AccessDenied,
                        code: 5,
                    },
                },
                current: "dword:3".into(),
            }],
            drift_count: 4,
            last_drift_unix: Some(1_700_000_000),
            choice: Some("weekly".into()),
        };
        let responses = [
            Response::Hello(Welcome { protocol: 1, version: "0.1.0".into(), elevated: false }),
            Response::Ok,
            Response::Error(ServiceError { code: ErrorCode::AccessDenied, message: "no".into() }),
            Response::States(vec![status]),
            Response::History(vec![HistoryEvent {
                unix_secs: 1,
                id: "privacy.x".into(),
                kind: HistoryKind::Restored,
                detail: r"HKLM\X\Y".into(),
                note: Some(HistoryNote::Contested { value: "dword:3".into(), retry_secs: 60 }),
            }]),
            Response::SystemInfo(SystemInfo {
                summary: SystemSummary { memory_bytes: 64 << 30, ..SystemSummary::default() },
                sections: vec![InfoSection {
                    title: "Motherboard".into(),
                    rows: vec![("Product".into(), "E5-MR9A PRO".into())],
                }],
            }),
            Response::Subscribed,
            Response::Event(Event::StatesChanged),
        ];
        for response in responses {
            assert_eq!(round_trip(&response), response);
        }
    }
}
