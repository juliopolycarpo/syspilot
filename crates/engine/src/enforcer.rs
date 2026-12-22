//! The enforcement state machine.
//!
//! The enforcer owns the set of *applied units*: one per (entry, action,
//! target) it has changed, each with the action as it was applied and the
//! snapshot of what it replaced. Everything else follows from comparing
//! that set with what the profile wants:
//!
//! - [`Enforcer::reconcile`] reverts units that are no longer wanted and
//!   applies wanted ones that are missing.
//! - [`Enforcer::trigger`] re-evaluates units when something happened
//!   (boot, logon, resume, a registry change, a timer).
//!
//! A unit that keeps drifting is not fought in a loop: after a few restores
//! in a short window it becomes *contested*, and is retried once per
//! exponentially growing back-off period.

use std::cell::OnceCell;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use syspilot_proto::action::{Action, PowerAction, Trigger};
use syspilot_proto::message::{
    ActionState, ActionStatus, EntryStatus, Failure, HistoryEvent, HistoryKind, HistoryNote,
    Inapplicable, SystemError,
};

use crate::ops::{self, Detection, Snapshot, Target, WatchSpec};
use crate::os::{Os, OsError, OsErrorKind, PowerValues};

/// Name under which the applied units are stored.
pub const APPLIED_STATE_NAME: &str = "applied.toml";
/// Name under which a saved state that could not be parsed is kept. A second
/// one is kept as `applied.rejected.2.toml`, and so on up to nine files, so
/// that no earlier one is replaced.
pub const REJECTED_APPLIED_STATE_NAME: &str = "applied.rejected.toml";
/// Name under which a history that could not be parsed is kept, numbered as
/// the saved states are: `history.rejected.2.toml`, and so on.
pub const REJECTED_HISTORY_STATE_NAME: &str = "history.rejected.toml";
/// Most damaged documents of one kind kept aside.
const KEPT_DAMAGED_COPIES: u32 = 9;
/// Wait before the first retry of state that couldn't be read or saved.
const FIRST_STATE_RETRY: Duration = Duration::from_secs(30);
/// The longest wait between two such retries.
const LONGEST_STATE_RETRY: Duration = Duration::from_secs(3600);
/// Name under which the history is stored.
pub const HISTORY_STATE_NAME: &str = "history.toml";

/// Durable storage for the enforcer's state. The service backs this with
/// files only administrators can write.
pub trait StateStore {
    /// The stored document, or `Ok(None)` when nothing was stored yet. A
    /// document that exists but can't be read (another program holds it open,
    /// access is denied) is an error saying why: what it holds is unknown, and
    /// a caller that goes on as if it were empty may replace it.
    fn read(&self, name: &str) -> Result<Option<String>, String>;
    /// [`StateStore::read`] for a caller that treats a document it can't read
    /// as a damaged one: the reason stands in for the text, and no document
    /// parses from it.
    fn load(&self, name: &str) -> Option<String> {
        self.read(name).unwrap_or_else(Some)
    }
    /// Replaces the stored document.
    fn save(&self, name: &str, content: &str) -> Result<(), String>;
    /// Moves the stored document `from` to the name `to`, which must not
    /// exist: what is kept aside is never replaced. The bytes are what was
    /// stored: `read` turns what isn't UTF-8 into lossy text, which is not
    /// what a person recovering from the copy needs.
    fn keep_aside(&self, from: &str, to: &str) -> Result<(), String>;
    /// Keeps the damaged document `name` aside under the first free name of
    /// `kept` (`applied.rejected.toml`), then `applied.rejected.2.toml` and so
    /// on up to nine, and returns that name. A copy kept earlier is never
    /// replaced: the document started after the first damage holds what came
    /// since, and the first still holds what came before.
    fn keep_damaged(&self, name: &str, kept: &str) -> Result<String, String> {
        let stem = kept.strip_suffix(".toml").unwrap_or(kept);
        let names = (1..=KEPT_DAMAGED_COPIES).map(|number| match number {
            1 => kept.to_owned(),
            _ => format!("{stem}.{number}.toml"),
        });
        // A name that can't be read counts as taken: it may hold a copy.
        let free = names.into_iter().find(|candidate| matches!(self.read(candidate), Ok(None)));
        let to = free.ok_or_else(|| format!("{KEPT_DAMAGED_COPIES} copies are kept already"))?;
        self.keep_aside(name, &to)?;
        Ok(to)
    }
}

/// One enforceable entry: a catalog tweak or a custom action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Tweak or custom action ID.
    pub id: String,
    /// The settings that make up the entry.
    pub actions: Vec<Action>,
    /// Triggers per action, same length as `actions`.
    pub triggers: Vec<Vec<Trigger>>,
    /// Detect-only entry that is never applied.
    pub audit: bool,
    /// Why the entry cannot be used on this system, if so.
    pub not_applicable: Option<Inapplicable>,
}

/// Why an enabled entry is not enforced: it sets a value that an earlier
/// entry sets to other data. See [`Enforcer::set_refused`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    /// What the status says: the entry it clashes with.
    pub reason: Failure,
    /// The value both set, for the history line.
    pub target: String,
}

/// Tunables of the contested-value handling.
#[derive(Debug, Clone, Copy)]
pub struct EnforcerConfig {
    /// Restores allowed within `contest_window` before a unit is contested.
    pub contest_threshold: usize,
    /// Window in which restores are counted.
    pub contest_window: Duration,
    /// First back-off period; doubles on every further contest.
    pub backoff_base: Duration,
    /// Longest back-off period.
    pub backoff_max: Duration,
    /// History events kept.
    pub history_cap: usize,
}

impl Default for EnforcerConfig {
    fn default() -> Self {
        Self {
            contest_threshold: 3,
            contest_window: Duration::from_secs(60),
            backoff_base: Duration::from_secs(60),
            backoff_max: Duration::from_secs(3600),
            history_cap: 500,
        }
    }
}

/// Something that happened and may require re-evaluation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TriggerEvent {
    /// The service started.
    Boot,
    /// A user logged on.
    Logon {
        /// SID of the user.
        sid: String,
    },
    /// The machine resumed from sleep.
    Resume,
    /// A watched registry key changed. Carries a watch previously returned
    /// by [`Enforcer::watches`].
    Change(WatchSpec),
    /// The deadline from [`Enforcer::next_deadline`] passed.
    Timer,
    /// The user asked for an immediate retry of one entry.
    Reapply {
        /// Entry ID.
        id: String,
    },
}

/// What `Enforcer::hand_over_to_units_that_stay` did with a unit that isn't
/// wanted.
enum Handover {
    /// No unit that stays writes the same state: revert it as usual.
    None,
    /// Gone from the chain; nothing is left to revert.
    Dropped,
    /// Gone for the power sources a unit that stays sets; the others are
    /// still to revert.
    Trimmed,
    /// A unit that stays writes the same state in another shape, so its
    /// original can't be handed over as it is and nothing is reverted: the
    /// unit waits, with its snapshot, until none stays.
    Held {
        /// Whether a unit that stays sets other data than this one.
        differs: bool,
    },
}

/// One thing the enforcer changed, as persisted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct AppliedUnit {
    entry: String,
    index: u32,
    /// SID for per-user units, `None` otherwise.
    user: Option<String>,
    /// GUID of the power plan for per-plan units, `None` otherwise. Power
    /// units stored before plans were targets have none: they read as
    /// machine units, which [`Enforcer::reconcile`] reverts once.
    #[serde(default)]
    plan: Option<String>,
    /// The action exactly as applied. Revert uses this, not the current
    /// definition, so a catalog update cannot break a revert.
    action: Action,
    snapshot: Snapshot,
    /// The snapshot of a power plan's unit is not the plan's original: the
    /// plan already held the tweaked value when it got its unit, though other
    /// plans had units already, which is what a plan copied from a tweaked one
    /// outside SysPilot looks like. The snapshot then holds the tweaked value,
    /// so that an older service, which doesn't know this field, reverts as it
    /// always did; this one writes nothing back and says so.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    original_unknown: bool,
    /// The unit is no longer wanted but could not be reverted yet (its
    /// user is logged off, or the revert failed).
    #[serde(default)]
    revert_pending: bool,
    /// The unit is held (so `revert_pending` is set too): a unit that stays
    /// writes the same state in another shape, and this one's original waits
    /// for it. Unlike a revert that failed, it has not been tried, so the
    /// first failure after the hold is released is news.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    held: bool,
    #[serde(default)]
    drift_count: u32,
    last_drift_unix: Option<u64>,
}

impl AppliedUnit {
    fn target(&self) -> Target {
        match (&self.user, &self.plan) {
            (Some(sid), _) => Target::User(sid.clone()),
            (None, Some(plan)) => Target::Plan(plan.clone()),
            (None, None) => Target::Machine,
        }
    }

    fn key(&self) -> UnitKey {
        (self.entry.clone(), self.index, self.target())
    }

    /// Whether the engine can reach this unit given who is signed in: it has
    /// no user, or its user is among `users`. A signed-out user has no
    /// session to run a command in and no registry hive loaded.
    fn reachable(&self, users: &[String]) -> bool {
        self.user.as_ref().is_none_or(|sid| users.contains(sid))
    }

    /// Whether both units write the same state of the same user or plan:
    /// the one value, start type or power source.
    fn shares_state(&self, other: &AppliedUnit) -> bool {
        self.target() == other.target() && self.action.shares_state_with(&other.action)
    }

    /// Whether both units write one state of the same user or plan in
    /// different shapes (a registry `Start` value and a service's start type),
    /// so neither one's saved original fits the other.
    fn overlaps_state(&self, other: &AppliedUnit) -> bool {
        self.target() == other.target() && self.action.overlaps_state_with(&other.action)
    }

    /// A power action stored without a plan, as an older version did.
    fn is_legacy_power(&self) -> bool {
        ops::is_per_plan(&self.action) && !matches!(self.target(), Target::Plan(_))
    }

    /// Whether `key` names this unit: `self.key() == *key` without building
    /// a key, for the searches that run once per unit and trigger.
    fn is(&self, key: &UnitKey) -> bool {
        let (entry, index, target) = key;
        let same_target = match (target, &self.user, &self.plan) {
            (Target::User(sid), Some(user), _) => sid == user,
            (Target::Plan(guid), None, Some(plan)) => guid == plan,
            (Target::Machine, None, None) => true,
            _ => false,
        };
        self.index == *index && same_target && self.entry == *entry
    }
}

#[derive(Default, Serialize, Deserialize)]
struct AppliedFile {
    #[serde(default, rename = "unit")]
    units: Vec<AppliedUnit>,
}

#[derive(Default, Serialize, Deserialize)]
struct HistoryFile {
    #[serde(default, rename = "event")]
    events: Vec<HistoryEvent>,
}

type UnitKey = (String, u32, Target);

/// The power plans as targets, listed at most once for a pass over the
/// entries: every power action of the pass has the same ones, and a listing
/// walks the plans twice and reads each name.
type PlanTargets = OnceCell<Result<Vec<Target>, OsError>>;

/// Why a unit is currently not in its desired state through no drift.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Problem {
    NotEnforceable(SystemError),
    Failed(Failure),
}

impl Problem {
    fn from_error(error: &OsError) -> Self {
        match error.kind {
            OsErrorKind::AccessDenied => Self::NotEnforceable(error.system_error()),
            _ => Self::Failed(error.failure()),
        }
    }

    fn state(&self) -> ActionState {
        match self {
            Self::NotEnforceable(reason) => ActionState::NotEnforceable { reason: reason.clone() },
            Self::Failed(error) => ActionState::Failed { error: error.clone() },
        }
    }

    fn history_kind(&self) -> HistoryKind {
        match self {
            Self::NotEnforceable(_) => HistoryKind::Refused,
            Self::Failed(_) => HistoryKind::Failed,
        }
    }
}

/// Volatile per-unit state. Lost on restart, which only resets back-offs.
#[derive(Debug, Default)]
struct Runtime {
    /// Monotonic times of recent restores, oldest first.
    recent_restores: VecDeque<Duration>,
    /// While set and in the future, the unit is contested and left alone.
    contested_until: Option<Duration>,
    /// After a contested retry: a drift before this time contests again.
    probation_until: Option<Duration>,
    /// Number of consecutive contests; selects the back-off period.
    contest_level: u32,
    problem: Option<Problem>,
    /// Next run of an interval trigger.
    next_interval: Option<Duration>,
}

/// The enforcement engine.
pub struct Enforcer {
    os: Os,
    store: Box<dyn StateStore>,
    config: EnforcerConfig,
    entries: Vec<Entry>,
    enabled: BTreeSet<String>,
    /// Enabled entries that aren't enforced, by ID. See [`Enforcer::set_refused`].
    refused: HashMap<String, Refusal>,
    applied: Vec<AppliedUnit>,
    runtime: HashMap<UnitKey, Runtime>,
    history: VecDeque<HistoryEvent>,
    /// Resolved watches and the units each one covers.
    watch_map: HashMap<WatchSpec, Vec<UnitKey>>,
    /// SIDs of users whose last session was told to end and who have not
    /// logged on since. The session list may still name them for a while.
    signed_out: Vec<String>,
    /// Set when applied units or history changed and must be saved.
    applied_dirty: bool,
    history_dirty: bool,
    store_error: Option<String>,
    /// Why the saved originals are unknown: `applied.toml` exists but can't be
    /// read, or is damaged and can't be kept aside. While set, nothing is
    /// applied and `applied.toml` isn't written, so what it holds can't be
    /// replaced unseen. [`Enforcer::reconcile`] reads it again.
    applied_unread: Option<String>,
    /// Why the saved history is unknown: `history.toml` exists but can't be
    /// read, or is damaged and can't be kept aside. While set, the lines
    /// recorded since the start are the whole of `history` and `history.toml`
    /// isn't written, so the lines it holds can't be replaced unseen.
    /// [`Enforcer::reconcile`] reads it again and puts the lines recorded
    /// meanwhile after its own.
    history_unread: Option<String>,
    /// Why what is wanted is unknown, as set by [`Enforcer::set_wanted_unread`]:
    /// the profile that names the enabled entries exists but can't be read.
    /// While set, nothing is reverted and nothing new is applied: with no entry
    /// enabled, every unit would count as unwanted.
    wanted_unread: Option<String>,
    /// What [`Enforcer::rename_entry`], [`Enforcer::forget_entry`] and
    /// [`Enforcer::adopt_plan_copy`] were asked while `applied_unread` was
    /// set, in order, for the units a later read finds.
    pending_changes: Vec<PendingChange>,
    /// Set when a unit was left unapplied because its original couldn't be
    /// saved. [`Enforcer::reconcile`] tries it again and clears the flag.
    snapshot_unsaved: bool,
    /// Monotonic time of the next retry of state that couldn't be read or
    /// saved, while there is any. See [`Enforcer::next_deadline`].
    state_retry_at: Option<Duration>,
    /// The wait before the retry after the one at `state_retry_at`.
    state_retry_wait: Duration,
}

/// A change to the applied units that was asked for before they were read.
#[derive(Debug)]
enum PendingChange {
    /// Rename an entry: the old ID, then the new one.
    Rename(String, String),
    /// Forget an entry.
    Forget(String),
    /// Give a power plan copy the units of its source: the source's ID, then
    /// the copy's.
    AdoptPlanCopy(String, String),
}

impl Enforcer {
    /// Creates an enforcer and loads its persisted state.
    pub fn new(os: Os, store: Box<dyn StateStore>, config: EnforcerConfig) -> Self {
        let mut enforcer = Self {
            os,
            store,
            config,
            entries: Vec::new(),
            enabled: BTreeSet::new(),
            refused: HashMap::new(),
            applied: Vec::new(),
            runtime: HashMap::new(),
            history: VecDeque::new(),
            watch_map: HashMap::new(),
            signed_out: Vec::new(),
            applied_dirty: false,
            history_dirty: false,
            store_error: None,
            applied_unread: None,
            history_unread: None,
            wanted_unread: None,
            pending_changes: Vec::new(),
            snapshot_unsaved: false,
            state_retry_at: None,
            state_retry_wait: FIRST_STATE_RETRY,
        };
        // The history first: what the read of the originals says goes after
        // the lines already there.
        enforcer.load_history();
        enforcer.load_applied();
        enforcer
    }

    /// Reads `history.toml` into `history`, in front of the lines recorded so
    /// far: none at start, those of the time the file was held later. Returns
    /// whether what is known about the file changed.
    ///
    /// As for [`Enforcer::load_applied`], a file that parses is the history.
    /// One that is read but doesn't parse is moved to
    /// [`REJECTED_HISTORY_STATE_NAME`], bytes and all, before anything can
    /// replace it, and the history starts empty. One that can't be read, or
    /// can't be kept, holds lines nobody knows: it is never replaced, and
    /// `history_unread` says why until a later read works.
    fn load_history(&mut self) -> bool {
        let unread = match self.store.read(HISTORY_STATE_NAME) {
            Ok(None) => None,
            Ok(Some(text)) => match toml::from_str::<HistoryFile>(&text) {
                Ok(file) => {
                    self.put_before_history(file.events);
                    None
                }
                Err(error) => {
                    match self.store.keep_damaged(HISTORY_STATE_NAME, REJECTED_HISTORY_STATE_NAME) {
                        Ok(kept) => {
                            self.record_note(
                                "",
                                HistoryKind::Failed,
                                error.to_string(),
                                HistoryNote::HistorySetAside { kept },
                            );
                            None
                        }
                        Err(saved) => Some(format!(
                            "history.toml is damaged ({}) and a copy couldn't be kept: {saved}",
                            error.message()
                        )),
                    }
                }
            },
            Err(reason) => Some(reason),
        };
        // A read that fails the same way again is no news.
        if unread == self.history_unread {
            return false;
        }
        if let Some(reason) = &unread {
            self.record_note("", HistoryKind::Failed, reason.clone(), HistoryNote::HistoryHeld);
        }
        self.history_unread = unread;
        true
    }

    /// Puts `events`, the lines of the stored history, before the ones
    /// recorded since, and keeps the newest of them all up to the cap.
    fn put_before_history(&mut self, events: Vec<HistoryEvent>) {
        let mut merged = VecDeque::from(events);
        merged.append(&mut self.history);
        while merged.len() > self.config.history_cap {
            merged.pop_front();
        }
        self.history = merged;
    }

    /// Reads `applied.toml` into `applied`, which is empty when this runs:
    /// at start, and later only while nothing could be applied. Returns
    /// whether what is known about the file changed.
    ///
    /// A file that parses is the state. One that is read but doesn't parse is
    /// moved to [`REJECTED_APPLIED_STATE_NAME`], bytes and all, before
    /// anything can replace it, and the engine starts with nothing applied.
    /// One that can't be read, or can't be kept, has unknown content: it is
    /// never replaced, and `applied_unread` says why until a later read works.
    fn load_applied(&mut self) -> bool {
        let unread = match self.store.read(APPLIED_STATE_NAME) {
            Ok(None) => None,
            Ok(Some(text)) => match toml::from_str::<AppliedFile>(&text) {
                Ok(file) => {
                    self.applied = file.units;
                    None
                }
                Err(error) => {
                    match self.store.keep_damaged(APPLIED_STATE_NAME, REJECTED_APPLIED_STATE_NAME) {
                        Ok(kept) => {
                            // The snapshots are gone: say so rather than pretend
                            // nothing was ever applied.
                            self.record_note(
                                "",
                                HistoryKind::Failed,
                                error.to_string(),
                                HistoryNote::OriginalsSetAside { kept },
                            );
                            None
                        }
                        Err(saved) => Some(format!(
                            "applied.toml is damaged ({}) and a copy couldn't be kept: {saved}",
                            error.message()
                        )),
                    }
                }
            },
            Err(reason) => Some(reason),
        };
        if unread.is_none() {
            self.replay_pending_changes();
        }
        // A read that fails the same way again is no news.
        if unread == self.applied_unread {
            return false;
        }
        if let Some(reason) = &unread {
            self.record_note("", HistoryKind::Failed, reason.clone(), HistoryNote::OriginalsHeld);
        }
        self.applied_unread = unread;
        true
    }

    /// Replaces the entry definitions and the set of enabled entry IDs.
    /// Changes nothing on the system; call [`Enforcer::reconcile`] next.
    pub fn configure(&mut self, entries: Vec<Entry>, enabled: impl IntoIterator<Item = String>) {
        self.entries = entries;
        self.enabled = enabled.into_iter().collect();
    }

    /// Names the enabled entries that are not enforced because they set a
    /// value that an earlier entry sets to other data, each with why. Such an
    /// entry applies nothing and puts back what it applied, and its status is
    /// Failed with the reason: two entries that restore each other's value
    /// would drift forever, and each would blame the other as "another
    /// program". Replaces what was set before; call it after
    /// [`Enforcer::configure`] and before [`Enforcer::reconcile`]. An entry
    /// refused now and not before is told in the history, unless the history
    /// already holds that very line: the refused set starts empty at every
    /// start, and a stored pair would add a line per start.
    pub fn set_refused(&mut self, refused: HashMap<String, Refusal>) {
        let mut newly: Vec<(&String, &Refusal)> = refused
            .iter()
            .filter(|(id, refusal)| self.refused.get(*id) != Some(*refusal))
            .collect();
        newly.sort_by_key(|(id, _)| *id);
        let lines: Vec<(String, String, HistoryNote)> = newly
            .into_iter()
            .map(|(id, refusal)| {
                (id.clone(), refusal.target.clone(), HistoryNote::Failed(refusal.reason.clone()))
            })
            .filter(|(id, detail, note)| {
                !self.history.iter().any(|event| {
                    event.kind == HistoryKind::Failed
                        && event.id == *id
                        && event.detail == *detail
                        && event.note.as_ref() == Some(note)
                })
            })
            .collect();
        self.refused = refused;
        for (id, detail, note) in lines {
            self.record_note(&id, HistoryKind::Failed, detail, note);
        }
    }

    /// Says whether what is wanted is unknown: `reason` is why the profile
    /// that names the enabled entries can't be read, or `None` once it is
    /// known. While it is unknown nothing is reverted and nothing new is
    /// applied, since with no entry enabled every unit would count as
    /// unwanted and the next reconcile would revert it. Units already applied
    /// stay as they are and are still put back when they drift.
    ///
    /// The profile is the caller's to read. The engine keeps the retry
    /// deadline of [`Enforcer::next_deadline`] while it is unknown, and the
    /// caller reads again when [`Enforcer::retries_state_on`] says so; it then
    /// calls [`Enforcer::configure`], this with `None` and
    /// [`Enforcer::reconcile`].
    pub fn set_wanted_unread(&mut self, reason: Option<String>) {
        self.wanted_unread = reason;
        self.arm_state_retry();
    }

    /// Whether [`Enforcer::trigger`] with `event` tries again what couldn't
    /// be read or saved, and something is owed. A sign-in and a start do at
    /// every event, a wake and "Apply again" too, a timer once the retry
    /// deadline has come, and a change of a registry value never.
    pub fn retries_state_on(&self, event: &TriggerEvent) -> bool {
        let retries = match event {
            TriggerEvent::Boot
            | TriggerEvent::Logon { .. }
            | TriggerEvent::Resume
            | TriggerEvent::Reapply { .. } => true,
            TriggerEvent::Timer => self.state_retry_is_due(),
            TriggerEvent::Change(_) => false,
        };
        retries && self.state_retry_owed()
    }

    /// Makes the applied units match the enabled entries: reverts what is
    /// no longer wanted, applies what is missing. Returns whether anything
    /// changed.
    pub fn reconcile(&mut self) -> bool {
        let (mut changed, late) = self.reconcile_units();
        for key in &late {
            changed |= self.start_unit(key);
        }
        self.flush();
        changed
    }

    /// The passes of [`Enforcer::reconcile`], without the final flush and
    /// without [`Enforcer::start_unit`] for the units a late read found, which
    /// are returned: a caller that evaluates some of them itself has them
    /// skipped, so that a unit isn't evaluated twice (a command with no check
    /// runs at each evaluation).
    fn reconcile_units(&mut self) -> (bool, Vec<UnitKey>) {
        // A history that couldn't be read is tried again first, so that the
        // lines the read of the originals adds go after its own.
        let mut changed = self.history_unread.is_some() && self.load_history();
        // Originals that couldn't be read are tried again next. Until they
        // are known nothing is applied: no unit's original can be saved.
        let retried = self.applied_unread.is_some();
        changed |= retried && self.load_applied();
        // Whatever couldn't be saved is tried again by the passes below.
        self.snapshot_unsaved = false;
        // Units a late read found were not there at the start, so nothing
        // has looked at them yet.
        let late: Vec<UnitKey> = if retried && self.applied_unread.is_none() {
            self.applied.iter().map(AppliedUnit::key).collect()
        } else {
            Vec::new()
        };
        changed |= self.forget_deleted_plans();
        changed |= self.revert_unwanted();
        changed |= self.apply_missing(false);
        self.schedule_missing_intervals();
        (changed, late)
    }

    /// Gives a unit with an interval trigger and no deadline its first one,
    /// `interval` after now, without evaluating it. A restart loses every
    /// deadline and only [`Enforcer::enforce`] and a first apply set one, but
    /// a start evaluates the units with a `boot` or `change` trigger and a
    /// sign-in those with `logon` or `change`: a unit with none of them, an
    /// `interval` alone, would never be looked at again. A unit of a user who
    /// is signed out gets its deadline when they sign in.
    fn schedule_missing_intervals(&mut self) {
        let users = OnceCell::new();
        for position in 0..self.applied.len() {
            let unit = &self.applied[position];
            let key = unit.key();
            let scheduled =
                self.runtime.get(&key).is_some_and(|runtime| runtime.next_interval.is_some());
            if !scheduled && !unit.revert_pending && self.is_reachable(unit, &users) {
                self.schedule_interval(&key);
            }
        }
    }

    /// What a start does for a unit that was applied before it, for one found
    /// after it: the failures recorded while it was unread are dropped, its
    /// interval is scheduled, and a unit that boot or a change evaluates is
    /// evaluated now. Nothing else would: a unit is looked at only when one
    /// of its triggers fires, and the start was a while ago.
    ///
    /// A unit of a user who is signed out, or whose session is ending, is
    /// left as it is: nothing can be read or run for them now, and their next
    /// sign-in evaluates the unit.
    fn start_unit(&mut self, key: &UnitKey) -> bool {
        let Some(unit) = self.applied.iter().find(|unit| unit.is(key)) else { return false };
        if unit.revert_pending || !self.is_reachable(unit, &OnceCell::new()) {
            return false;
        }
        let action = unit.action.clone();
        let at_start = self
            .triggers_of(unit)
            .iter()
            .any(|trigger| matches!(trigger, Trigger::Boot | Trigger::Change));
        let mut changed = self.set_problem(key, &action, None);
        self.schedule_interval(key);
        if at_start {
            changed |= self.enforce(key, false);
        }
        changed
    }

    /// Re-evaluates the units `event` concerns. Returns whether any state
    /// visible to clients changed.
    pub fn trigger(&mut self, event: &TriggerEvent) -> bool {
        if let TriggerEvent::Logon { sid } = event {
            // Before anything reads who is signed in.
            self.signed_out.retain(|gone| !gone.eq_ignore_ascii_case(sid));
        }
        let mut changed = false;
        // The units a read of the saved originals found, when this event's
        // reconcile was the one that read them.
        let mut late: Vec<UnitKey> = Vec::new();
        // State that couldn't be read or saved is tried again at a wake, at
        // "Apply again" and when its own deadline comes. Boot and sign-in
        // reconcile anyway, and a change of a registry value says nothing
        // of the disk. With nothing owed this is no work at all.
        let retry_due = matches!(event, TriggerEvent::Timer) && self.state_retry_is_due();
        if retry_due {
            self.state_retry_at = None;
            self.state_retry_wait = longer_state_retry(self.state_retry_wait);
        }
        let retried_by_event = matches!(event, TriggerEvent::Resume | TriggerEvent::Reapply { .. });
        if (retry_due || retried_by_event) && self.state_retry_owed() {
            let (reconciled, found) = self.reconcile_units();
            changed |= reconciled;
            late = found;
        }
        // A plan made outside SysPilot, in Control Panel or with powercfg,
        // has no unit until one is applied. A change under the plans key,
        // a wake and "Apply again" each give it one, so that it gets the
        // tweaks without waiting for the next restart or sign-in.
        let plans_may_be_new = match event {
            TriggerEvent::Resume | TriggerEvent::Reapply { .. } => true,
            TriggerEvent::Change(watch) => self.watch_map.get(watch).is_some_and(|keys| {
                keys.iter().any(|(_, _, target)| matches!(target, Target::Plan(_)))
            }),
            TriggerEvent::Boot | TriggerEvent::Logon { .. } | TriggerEvent::Timer => false,
        };
        // A power plan can be deleted at any time, and its units would only
        // fail from then on. A change elsewhere doesn't look for that: the
        // deletion is a change under the plans key. Boot and sign-in look
        // when they reconcile.
        if plans_may_be_new || matches!(event, TriggerEvent::Timer) {
            changed |= self.forget_deleted_plans();
        }
        if plans_may_be_new {
            changed |= self.apply_missing(true);
        }
        // "Apply again" enforces even a unit whose value already matches.
        let forced = matches!(event, TriggerEvent::Reapply { .. });
        let keys: Vec<UnitKey> = match event {
            TriggerEvent::Boot => {
                let (reconciled, found) = self.reconcile_units();
                changed |= reconciled;
                late = found;
                self.units_with(|triggers, _| {
                    triggers.iter().any(|t| matches!(t, Trigger::Boot | Trigger::Change))
                })
            }
            TriggerEvent::Logon { sid } => {
                let (reconciled, found) = self.reconcile_units();
                changed |= reconciled;
                late = found;
                self.units_with(|triggers, target| match target {
                    Target::User(user) => {
                        user == sid
                            && triggers
                                .iter()
                                .any(|t| matches!(t, Trigger::Logon | Trigger::Change))
                    }
                    Target::Machine | Target::Plan(_) => triggers.contains(&Trigger::Logon),
                })
            }
            TriggerEvent::Resume => {
                self.units_with(|triggers, _| triggers.contains(&Trigger::Resume))
            }
            TriggerEvent::Change(watch) => self.watch_map.get(watch).cloned().unwrap_or_default(),
            TriggerEvent::Timer => self.due_units(),
            TriggerEvent::Reapply { id } => self
                .applied
                .iter()
                .filter(|unit| unit.entry == *id && !unit.revert_pending)
                .map(AppliedUnit::key)
                .collect(),
        };
        // What a start does for the units that were read late, except for
        // those this event evaluates below: a second evaluation would run a
        // command without a check twice, and "Apply again" would be forced
        // after an unforced one.
        for key in late.iter().filter(|key| !keys.contains(key)) {
            changed |= self.start_unit(key);
        }
        for key in keys {
            changed |= self.enforce(&key, forced);
        }
        self.flush();
        changed
    }

    /// Current state of every entry, in definition order. Reads the system,
    /// but runs no command: a command's state is what its last evaluation
    /// left (see decision 51).
    pub fn status(&self) -> Vec<EntryStatus> {
        let users = self.signed_in_users();
        let plans = PlanTargets::new();
        self.entries.iter().map(|entry| self.entry_status(entry, &users, &plans)).collect()
    }

    /// The registry keys to watch so that drift is noticed without polling.
    /// The result is also remembered for routing [`TriggerEvent::Change`].
    ///
    /// The keys of a user who is signed out are left out, as their units have
    /// no deadline (see [`Enforcer::next_deadline`]): a handle open into
    /// their hive keeps Windows from unloading it at sign-out. The keys are
    /// listed again once they sign in.
    pub fn watches(&mut self) -> Vec<WatchSpec> {
        let mut map: HashMap<WatchSpec, Vec<UnitKey>> = HashMap::new();
        let users = OnceCell::new();
        for unit in self.applied.iter().filter(|unit| !unit.revert_pending) {
            if !self.triggers_of(unit).contains(&Trigger::Change)
                || !self.is_reachable(unit, &users)
            {
                continue;
            }
            let Some(spec) = ops::watch_for(&unit.action, &unit.target()) else { continue };
            // A key that does not exist cannot be watched; its nearest
            // existing ancestor reports when the next level is created.
            let Ok(Some(existing)) = ops::nearest_existing_key(&self.os, &spec.hive, &spec.key)
            else {
                continue;
            };
            let subtree = spec.subtree && existing == spec.key;
            let resolved = WatchSpec { hive: spec.hive, key: existing, subtree };
            map.entry(resolved).or_default().push(unit.key());
        }
        let mut watches: Vec<WatchSpec> = map.keys().cloned().collect();
        watches.sort();
        self.watch_map = map;
        watches
    }

    /// Looks once more at the units under `armed`, watches that were just
    /// armed, as if each had fired. Returns whether any state visible to
    /// clients changed.
    ///
    /// A watch reports only what changes after it is armed, and it is armed
    /// after the read or write that put the unit in its state: the unit's
    /// first apply, or the restore that created the key a watch moves down to
    /// from its ancestor. A program that wrote the value in between would
    /// stay unseen until the next start, sign-in or "Apply again". The caller
    /// arms first and calls this after, the order the loop uses when a watch
    /// fires, so a change after this read is reported by the watch.
    ///
    /// Call it after [`Enforcer::watches`], which says what is under each
    /// watch, with specs that it returned. A restore here queues a
    /// notification like any other; that one finds the value as wanted and
    /// writes nothing.
    pub fn recheck_armed(&mut self, armed: &[WatchSpec]) -> bool {
        let covered: Vec<&WatchSpec> =
            armed.iter().filter(|spec| self.watch_map.contains_key(spec)).collect();
        let mut changed = false;
        for spec in covered {
            changed |= self.trigger(&TriggerEvent::Change(spec.clone()));
        }
        changed
    }

    /// Monotonic time of the next contested retry or interval run, if any.
    /// The caller arms a timer for it and sends [`TriggerEvent::Timer`].
    ///
    /// A unit of a user who is signed out has no deadline: it is not run
    /// until they sign in again, so waking for it would do nothing. The
    /// deadline it kept is then in the past and the unit runs at once.
    ///
    /// Also the retry of state that couldn't be read or saved (see
    /// [`Enforcer::reconcile`]): 30 seconds after the failure, then twice as
    /// long each time up to an hour, and only while something is owed. A
    /// store that works has no such deadline.
    pub fn next_deadline(&self) -> Option<Duration> {
        let users = OnceCell::new();
        let units = self
            .applied
            .iter()
            .filter(|unit| !unit.revert_pending)
            .filter_map(|unit| {
                let runtime = self.runtime.get(&unit.key())?;
                let deadline =
                    [runtime.contested_until, runtime.next_interval].into_iter().flatten().min()?;
                self.is_reachable(unit, &users).then_some(deadline)
            })
            .min();
        [units, self.state_retry_at].into_iter().flatten().min()
    }

    /// Whether the saved originals, the saved history or what is wanted are
    /// unread, or something the engine decided is not saved: the snapshot of a
    /// unit it left unapplied, the units or the history. Nothing else brings
    /// it back to those.
    fn state_retry_owed(&self) -> bool {
        self.applied_unread.is_some()
            || self.history_unread.is_some()
            || self.wanted_unread.is_some()
            || self.snapshot_unsaved
            || self.applied_dirty
            || self.history_dirty
    }

    fn state_retry_is_due(&self) -> bool {
        self.state_retry_at.is_some_and(|at| at <= self.os.clock.monotonic())
    }

    /// Arms the retry when state is owed and none is, and drops it when
    /// nothing is. A retry that is armed keeps its time, so a busy engine
    /// that flushes often doesn't push it back.
    fn arm_state_retry(&mut self) {
        if !self.state_retry_owed() {
            self.state_retry_at = None;
            self.state_retry_wait = FIRST_STATE_RETRY;
        } else if self.state_retry_at.is_none() {
            self.state_retry_at = Some(self.os.clock.monotonic() + self.state_retry_wait);
        }
    }

    /// [`AppliedUnit::reachable`] for the sessions as they are now, read at
    /// most once into `users` and not at all for a unit without a user.
    fn is_reachable(&self, unit: &AppliedUnit, users: &OnceCell<Vec<String>>) -> bool {
        unit.user.is_none() || unit.reachable(users.get_or_init(|| self.signed_in_users()))
    }

    /// SIDs of the users who are signed in: those of the sessions listed,
    /// except the users whose last session was told to end (see
    /// [`Enforcer::session_ended`]) and who have not logged on since.
    fn signed_in_users(&self) -> Vec<String> {
        let mut users = self.os.sessions.interactive_user_sids();
        users.retain(|sid| !self.has_signed_out(sid));
        users
    }

    /// Whether the user with `sid` is one whose last session was told to end
    /// and who has not logged on since.
    pub fn has_signed_out(&self, sid: &str) -> bool {
        self.signed_out.iter().any(|gone| gone.eq_ignore_ascii_case(sid))
    }

    /// Takes in that `session` is logging off, as the service control says
    /// ahead of the end of the session. Returns the SID of the user who has
    /// no session left because of it, if there is one.
    ///
    /// The session list may still name the session and its user when this
    /// arrives: Windows documents the notification as "a user has logged
    /// off the session" and says nothing of what the list holds then. So the
    /// user is counted as signed out from here on, with no reading of the
    /// system, unless another session names them. The count ends at their
    /// next [`TriggerEvent::Logon`]. A session the list no longer names
    /// changes nothing: the list already leaves its user out.
    pub fn session_ended(&mut self, session: u32) -> Option<String> {
        let sessions = self.os.sessions.interactive_sessions();
        let (_, sid) = sessions.iter().find(|(listed, _)| *listed == session)?;
        let another = sessions
            .iter()
            .any(|(listed, other)| *listed != session && other.eq_ignore_ascii_case(sid));
        if another {
            return None;
        }
        if !self.has_signed_out(sid) {
            self.signed_out.push(sid.clone());
        }
        Some(sid.clone())
    }

    /// How long until [`Enforcer::next_deadline`], zero when it has passed.
    pub fn time_until_deadline(&self) -> Option<Duration> {
        let now = self.os.clock.monotonic();
        self.next_deadline().map(|deadline| deadline.saturating_sub(now))
    }

    /// The newest `limit` history events, newest first.
    pub fn history(&self, limit: usize) -> Vec<HistoryEvent> {
        self.history.iter().rev().take(limit).cloned().collect()
    }

    /// Adds a line about something the enforcer does not do itself, such as
    /// the power settings, under `id`. The enforcer stays the log's one
    /// owner: the line is capped, saved and cleared like the others.
    pub fn note(&mut self, id: &str, kind: HistoryKind, detail: impl Into<String>) {
        self.record(id, kind, detail.into());
        // At once: this is not called from a trigger that flushes after it.
        self.flush();
    }

    /// [`Enforcer::note`] with what happened as data the app words; the
    /// line's `detail` is the technical part, empty when the note says all.
    pub fn note_as(
        &mut self,
        id: &str,
        kind: HistoryKind,
        detail: impl Into<String>,
        note: HistoryNote,
    ) {
        self.record_note(id, kind, detail.into(), note);
        self.flush();
    }

    /// Deletes the history. Refused while the saved history can't be read:
    /// the lines in it are unknown, and the ones in memory are only part of
    /// it, so nothing is deleted.
    pub fn clear_history(&mut self) -> Result<(), String> {
        if let Some(reason) = &self.history_unread {
            return Err(format!(
                "The history can't be cleared while it can't be read. Try again in a minute: {reason}"
            ));
        }
        self.history.clear();
        self.history_dirty = true;
        self.flush();
        Ok(())
    }

    /// The last failure to persist state, if the most recent save failed.
    pub fn store_error(&self) -> Option<&str> {
        self.store_error.as_deref()
    }

    /// Whether `applied.toml` couldn't be read, so that nobody knows which
    /// settings are applied: [`Enforcer::pending_reverts`] counts none then.
    pub fn originals_unread(&self) -> bool {
        self.applied_unread.is_some()
    }

    /// Number of applied settings that are waiting to be restored: per-user
    /// settings of users who are not signed in, and reverts that failed.
    pub fn pending_reverts(&self) -> usize {
        self.applied.iter().filter(|unit| unit.revert_pending).count()
    }

    /// Moves what was applied for the entry `from` to the entry `to`, for an
    /// entry whose ID changed. Nothing on the system changes: the settings
    /// stay applied, with their original values kept for a revert.
    ///
    /// When `to` was applied as well, each setting has two units after the
    /// move. The one applied first holds the original; the other captured
    /// what the first had written, and reverting it would put the tweaked
    /// value back, so it is dropped.
    ///
    /// While the saved originals couldn't be read there is nothing to move:
    /// the change is made to what a later read finds.
    pub fn rename_entry(&mut self, from: &str, to: &str) {
        if self.applied_unread.is_some() {
            self.pending_changes.push(PendingChange::Rename(from.to_owned(), to.to_owned()));
        }
        self.rename_units(from, to);
        self.flush();
    }

    fn rename_units(&mut self, from: &str, to: &str) {
        let mut renamed = false;
        for unit in self.applied.iter_mut().filter(|unit| unit.entry == from) {
            unit.entry = to.to_owned();
            renamed = true;
        }
        if renamed {
            self.applied_dirty = true;
            // Units are stored in the order they were applied.
            let mut seen: HashSet<UnitKey> = HashSet::new();
            self.applied.retain(|unit| unit.entry != to || seen.insert(unit.key()));
        }
    }

    /// Gives the power plan `copy`, just created as a copy of `source`, the
    /// units of `source` with their originals. The copy holds the tweaked
    /// values, so its own reading would record them as the originals and a
    /// revert would leave the copy tweaked. Call [`Enforcer::reconcile`]
    /// next, for whatever `source` had no unit for.
    ///
    /// As for [`Enforcer::rename_entry`], a call while the saved originals
    /// couldn't be read is made to what a later read finds. Until then the
    /// copy gets no unit of its own, so its tweaked value is never read as an
    /// original.
    pub fn adopt_plan_copy(&mut self, source: &str, copy: &str) {
        if self.applied_unread.is_some() {
            self.pending_changes
                .push(PendingChange::AdoptPlanCopy(source.to_owned(), copy.to_owned()));
        }
        self.adopt_plan_copy_units(source, copy);
        self.flush();
    }

    fn adopt_plan_copy_units(&mut self, source: &str, copy: &str) {
        let copied: Vec<AppliedUnit> = self
            .applied
            .iter()
            .filter(|unit| unit.plan.as_deref() == Some(source))
            .map(|unit| AppliedUnit {
                plan: Some(copy.to_owned()),
                drift_count: 0,
                last_drift_unix: None,
                ..unit.clone()
            })
            .collect();
        self.applied_dirty |= !copied.is_empty();
        self.applied.extend(copied);
    }

    /// Forgets what was applied for the entry `id` without reverting it, for
    /// an entry whose setting something else now keeps. The setting stays as
    /// it is; its original value is gone.
    ///
    /// As for [`Enforcer::rename_entry`], a call while the saved originals
    /// couldn't be read is made to what a later read finds.
    pub fn forget_entry(&mut self, id: &str) {
        if self.applied_unread.is_some() {
            self.pending_changes.push(PendingChange::Forget(id.to_owned()));
        }
        self.forget_units(id);
        self.flush();
    }

    fn forget_units(&mut self, id: &str) {
        let before = self.applied.len();
        self.applied.retain(|unit| unit.entry != id);
        self.applied_dirty |= self.applied.len() != before;
    }

    /// Makes the changes asked for while the saved originals couldn't be read
    /// to the units now loaded, or to none when the engine starts empty.
    fn replay_pending_changes(&mut self) {
        for change in std::mem::take(&mut self.pending_changes) {
            match change {
                PendingChange::Rename(from, to) => self.rename_units(&from, &to),
                PendingChange::Forget(id) => self.forget_units(&id),
                PendingChange::AdoptPlanCopy(source, copy) => {
                    self.adopt_plan_copy_units(&source, &copy);
                }
            }
        }
    }

    /// The IDs of the entries that have units that aren't waiting to be put
    /// back, in the order their first unit was applied. It decides which of
    /// two entries that set one value differently keeps it (decision 61): the
    /// one applied first. That only picks the winner: the refused entry's
    /// original is handed over when it is reverted, whatever the order.
    pub fn applied_order(&self) -> Vec<String> {
        let mut order: Vec<String> = Vec::new();
        for unit in self.applied.iter().filter(|unit| !unit.revert_pending) {
            if !order.contains(&unit.entry) {
                order.push(unit.entry.clone());
            }
        }
        order
    }

    /// Whether `id` names a known entry.
    pub fn has_entry(&self, id: &str) -> bool {
        self.entries.iter().any(|entry| entry.id == id)
    }

    fn entry(&self, id: &str) -> Option<&Entry> {
        self.entries.iter().find(|entry| entry.id == id)
    }

    /// Whether the entry should currently be enforced.
    fn is_wanted(&self, entry: &Entry) -> bool {
        self.enabled.contains(&entry.id)
            && !entry.audit
            && entry.not_applicable.is_none()
            && !self.refused.contains_key(&entry.id)
    }

    fn triggers_of(&self, unit: &AppliedUnit) -> &[Trigger] {
        self.entry(&unit.entry)
            .and_then(|entry| entry.triggers.get(unit.index as usize))
            .map_or(&[], Vec::as_slice)
    }

    fn units_with(&self, select: impl Fn(&[Trigger], &Target) -> bool) -> Vec<UnitKey> {
        self.applied
            .iter()
            .filter(|unit| !unit.revert_pending)
            .filter(|unit| select(self.triggers_of(unit), &unit.target()))
            .map(AppliedUnit::key)
            .collect()
    }

    /// Units whose contested back-off or interval has elapsed, except those
    /// of a user who is signed out (see [`Enforcer::next_deadline`]).
    fn due_units(&self) -> Vec<UnitKey> {
        let now = self.os.clock.monotonic();
        let users = OnceCell::new();
        self.applied
            .iter()
            .filter(|unit| !unit.revert_pending)
            .filter(|unit| {
                self.runtime.get(&unit.key()).is_some_and(|runtime| {
                    runtime.contested_until.is_some_and(|until| now >= until)
                        || runtime.next_interval.is_some_and(|at| now >= at)
                })
            })
            .filter(|unit| self.is_reachable(unit, &users))
            .map(AppliedUnit::key)
            .collect()
    }

    /// Whether the unit still belongs to a wanted entry, as it was applied.
    /// A power unit stored without a plan (by an older version) is not wanted
    /// in that shape: it is reverted once, into the plan that is active now,
    /// and units per plan take over.
    fn unit_is_wanted(&self, unit: &AppliedUnit) -> bool {
        !unit.is_legacy_power()
            && self.entry(&unit.entry).is_some_and(|entry| {
                self.is_wanted(entry)
                    && entry.actions.get(unit.index as usize) == Some(&unit.action)
            })
    }

    /// The positions of the units that stay and write the state of the unit at
    /// `position` in the same shape (`.0`), and in another shape (`.1`).
    ///
    /// The cheap comparison of the two actions goes first and the lookup of
    /// the unit's entry only runs for a unit that matches: nearly every unit
    /// of a big profile writes some other state, so asking each of them
    /// whether it is wanted first made one pass cost units times entries,
    /// twice.
    fn units_that_stay_with(&self, position: usize) -> (Vec<usize>, Vec<usize>) {
        let unit = &self.applied[position];
        let mut sharing = Vec::new();
        let mut overlapping = Vec::new();
        for (other, candidate) in self.applied.iter().enumerate() {
            if other == position {
                continue;
            }
            let shares = candidate.shares_state(unit);
            let overlaps = candidate.overlaps_state(unit);
            if !(shares || overlaps) || !self.unit_is_wanted(candidate) {
                continue;
            }
            if shares {
                sharing.push(other);
            }
            if overlaps {
                overlapping.push(other);
            }
        }
        (sharing, overlapping)
    }

    /// Takes a unit that isn't wanted out of the chain of units that wrote
    /// one state, when a unit that stays writes it too.
    ///
    /// A unit's snapshot is the state the unit before it left, so writing it
    /// back puts that earlier unit's value over the one that stays, whatever
    /// the order: the state would hold a value nobody asked for, and the
    /// snapshots after it would restore values that were never the original.
    /// Nothing is written. The unit after this one in the chain takes over
    /// its snapshot, as a link leaves a list, so the first unit's original
    /// stays with the unit that now follows it. The units that stay are
    /// written again if the state isn't theirs any more.
    ///
    /// A power unit is handed over per source. Sources no unit that stays
    /// sets are left in the unit, which the caller reverts as usual.
    ///
    /// A unit that stays and writes the state in another shape (a registry
    /// `Start` value against a service's start type) can't take the snapshot:
    /// the two don't map one to one (`Start` `2` is automatic or delayed
    /// automatic, and a value can be absent), and a guess would lose the
    /// original. The unit is held instead: nothing is written for it, it keeps
    /// its snapshot as a revert that failed does, and it is reverted as usual
    /// once no unit that stays overlaps it. The units that stay are written
    /// again if the state isn't theirs, when the hold starts and not at each
    /// reconcile after it.
    fn hand_over_to_units_that_stay(&mut self, position: usize) -> Handover {
        let unit = self.applied[position].clone();
        let (mut staying, overlapping) = self.units_that_stay_with(position);
        if !overlapping.is_empty() {
            let differs = overlapping
                .iter()
                .any(|&other| self.applied[other].action.conflict_target(&unit.action).is_some());
            // The units that stay are looked at once, when the unit becomes
            // held. After that it writes nothing, so there is nothing for them
            // to find different, and their own triggers watch the state: doing
            // it at every reconcile reads the system for each of them every
            // time, and an `enforce` here would count as a restore.
            if !unit.held {
                staying.extend(overlapping);
                self.write_staying_again(&unit, &unit.action, staying);
            }
            return Handover::Held { differs };
        }
        if staying.is_empty() {
            return Handover::None;
        }
        // What of the unit is left to revert afterwards, and what of it a unit
        // that stays writes too.
        let mut rest = unit.action.clone();
        let mut shared = unit.action.clone();
        match (&unit.action, &unit.snapshot, &mut rest) {
            (Action::Power(mine), Snapshot::Power(saved), Action::Power(rest)) => {
                let stays_set = |pick: fn(&PowerAction) -> Option<u32>| {
                    pick(mine).is_some()
                        && staying.iter().any(|&other| {
                            matches!(&self.applied[other].action, Action::Power(theirs) if pick(theirs).is_some())
                        })
                };
                let (ac_stays, dc_stays) =
                    (stays_set(|power| power.ac), stays_set(|power| power.dc));
                shared = Action::Power(PowerAction {
                    ac: mine.ac.filter(|_| ac_stays),
                    dc: mine.dc.filter(|_| dc_stays),
                    ..mine.clone()
                });
                if ac_stays {
                    rest.ac = None;
                    self.hand_over_source(
                        position,
                        &unit,
                        |power| power.ac,
                        |values| &mut values.ac,
                        saved.ac,
                    );
                }
                if dc_stays {
                    rest.dc = None;
                    self.hand_over_source(
                        position,
                        &unit,
                        |power| power.dc,
                        |values| &mut values.dc,
                        saved.dc,
                    );
                }
            }
            _ => {
                let next = (position + 1..self.applied.len())
                    .find(|&other| self.applied[other].shares_state(&unit));
                if let Some(next) = next {
                    self.applied[next].snapshot = unit.snapshot.clone();
                }
            }
        }
        self.write_staying_again(&unit, &shared, staying);
        let nothing_left = match &rest {
            Action::Power(power) => power.ac.is_none() && power.dc.is_none(),
            _ => true,
        };
        if nothing_left {
            let described = self.describe_unit(&unit.action, &unit.target());
            self.applied.remove(position);
            self.runtime.remove(&unit.key());
            self.record(&unit.entry, HistoryKind::Reverted, described);
            Handover::Dropped
        } else {
            self.applied[position].action = rest;
            Handover::Trimmed
        }
    }

    /// Puts the units at `staying` back in the state after `unit` was left
    /// there without a revert. `shared` is what of `unit`'s action they write
    /// too.
    ///
    /// The unit written last leaves its value in the state, and that is the
    /// expected reason for a unit that stays to find it different. Any other
    /// value is a change from outside, which the unit's own enforcement counts
    /// and tells, as it does for any drift.
    fn write_staying_again(&mut self, unit: &AppliedUnit, shared: &Action, staying: Vec<usize>) {
        let leaves_its_value = matches!(
            ops::detect(&self.os, shared, &unit.target()),
            Ok(Detection::Compliant { .. })
        );
        for other in staying {
            if leaves_its_value {
                self.write_again_if_different(other);
            } else {
                let key = self.applied[other].key();
                self.enforce(&key, false);
            }
        }
    }

    /// Hands the saved value of one power source of the unit at `position`
    /// to the next unit that sets that source.
    fn hand_over_source(
        &mut self,
        position: usize,
        unit: &AppliedUnit,
        pick: fn(&PowerAction) -> Option<u32>,
        slot: fn(&mut PowerValues) -> &mut u32,
        saved: u32,
    ) {
        let next = (position + 1..self.applied.len()).find(|&other| {
            self.applied[other].shares_state(unit)
                && matches!(&self.applied[other].action, Action::Power(power) if pick(power).is_some())
        });
        if let Some(next) = next {
            let later = &mut self.applied[next];
            if let Snapshot::Power(values) = &mut later.snapshot {
                *slot(values) = saved;
            }
            // The flag is about the whole snapshot. A unit that sets only this
            // source holds nothing else in it, so it takes the sender's flag
            // as it is, known or not. One that sets both keeps what it has
            // for the other source, and an unknown original stays unknown.
            let sets_both = matches!(
                &later.action,
                Action::Power(power) if power.ac.is_some() && power.dc.is_some()
            );
            if sets_both {
                later.original_unknown |= unit.original_unknown;
            } else {
                later.original_unknown = unit.original_unknown;
            }
        }
    }

    /// Writes a unit's desired state again when the state isn't it, with no
    /// history line: the unit didn't drift, another unit's revert was
    /// skipped. A unit that is contested is left alone: its own retry writes
    /// at the end of the back-off, and writing now would break it.
    fn write_again_if_different(&mut self, position: usize) {
        let unit = self.applied[position].clone();
        let now = self.os.clock.monotonic();
        let backing_off = self
            .runtime
            .get(&unit.key())
            .and_then(|runtime| runtime.contested_until)
            .is_some_and(|until| now < until);
        if backing_off {
            return;
        }
        let outcome = match ops::detect(&self.os, &unit.action, &unit.target()) {
            Ok(Detection::Different { .. }) => ops::apply(&self.os, &unit.action, &unit.target()),
            Ok(_) => return,
            Err(error) => Err(error),
        };
        if let Err(error) = outcome
            && !self.plan_is_gone(&unit.target())
        {
            let described = self.describe_unit(&unit.action, &unit.target());
            self.record_note(
                &unit.entry,
                HistoryKind::Failed,
                described,
                HistoryNote::NotSetAgain { error: error.to_string() },
            );
        }
    }

    fn revert_unwanted(&mut self) -> bool {
        if self.wanted_unread.is_some() {
            return false;
        }
        let users = self.signed_in_users();
        let mut changed = false;
        // Newest first, so later actions of an entry are undone before
        // earlier ones.
        for position in (0..self.applied.len()).rev() {
            let unit = &self.applied[position];
            if self.unit_is_wanted(unit) {
                if unit.revert_pending {
                    // Enabled again before the revert happened.
                    self.applied[position].revert_pending = false;
                    self.applied[position].held = false;
                    self.applied_dirty = true;
                }
                continue;
            }
            if !unit.reachable(&users) {
                if !unit.revert_pending {
                    self.applied[position].revert_pending = true;
                    self.applied_dirty = true;
                }
                continue;
            }
            // Its saved original goes to the unit that stays, not into the
            // value it now holds (decision 61).
            match self.hand_over_to_units_that_stay(position) {
                Handover::None => {}
                Handover::Dropped => {
                    self.applied_dirty = true;
                    changed = true;
                    continue;
                }
                // A power unit keeps the sources nobody else sets and is
                // reverted for those below.
                Handover::Trimmed => {
                    self.applied_dirty = true;
                    changed = true;
                }
                // Kept as it is, with its snapshot, until the unit that
                // overlaps it is off. Said once. Not a failure: nothing was
                // tried, and it also happens to an entry that agrees with the
                // one that stays, or that was only turned off.
                Handover::Held { differs } => {
                    if !self.applied[position].held {
                        let unit = self.applied[position].clone();
                        let described = self.describe_unit(&unit.action, &unit.target());
                        self.applied[position].revert_pending = true;
                        self.applied[position].held = true;
                        self.record_note(
                            &unit.entry,
                            HistoryKind::Reverted,
                            described,
                            HistoryNote::LeftForOther { another_way: differs },
                        );
                        self.applied_dirty = true;
                        changed = true;
                    }
                    continue;
                }
            }
            // No unit that stays overlaps it any more: a held unit is
            // reverted like any other, and a failure now is news.
            if self.applied[position].held {
                self.applied[position].held = false;
                self.applied[position].revert_pending = false;
                self.applied_dirty = true;
            }
            let unit = self.applied[position].clone();
            let described = self.describe_unit(&unit.action, &unit.target());
            if unit.original_unknown {
                // Nothing is written: the snapshot holds the tweaked value,
                // and putting that back is what this must not do silently.
                // Retrying would fail the same way, so the unit is dropped
                // and the history says what was left.
                self.applied.remove(position);
                self.runtime.remove(&unit.key());
                self.record_note(
                    &unit.entry,
                    HistoryKind::Failed,
                    described,
                    HistoryNote::OriginalUnknown,
                );
                self.applied_dirty = true;
                changed = true;
                continue;
            }
            match ops::revert(&self.os, &unit.action, &unit.target(), &unit.snapshot) {
                Ok(()) => {
                    self.applied.remove(position);
                    self.runtime.remove(&unit.key());
                    // A key this unit created stays while others hold values
                    // in it; they take over removing it.
                    if let Some((hive, root)) =
                        ops::created_key(&unit.action, &unit.target(), &unit.snapshot)
                    {
                        for other in &mut self.applied {
                            let target = other.target();
                            ops::adopt_created_key(
                                &other.action,
                                &target,
                                &mut other.snapshot,
                                &hive,
                                root,
                            );
                        }
                    }
                    self.record(&unit.entry, HistoryKind::Reverted, described);
                }
                // A plan deleted since the pass listed it has nothing left to
                // put back, as in `forget_deleted_plans`.
                Err(_) if self.plan_is_gone(&unit.target()) => {
                    self.applied.remove(position);
                    self.runtime.remove(&unit.key());
                }
                Err(error) => {
                    // Keep the snapshot and try again on the next reconcile.
                    // Failing again is no news: nothing to save or to tell.
                    if unit.revert_pending {
                        continue;
                    }
                    self.applied[position].revert_pending = true;
                    self.record_note(
                        &unit.entry,
                        HistoryKind::Failed,
                        described,
                        HistoryNote::NotReverted { error: error.to_string() },
                    );
                }
            }
            self.applied_dirty = true;
            changed = true;
        }
        changed
    }

    /// Applies the units of wanted entries that have none yet. With
    /// `plans_only`, only the power actions, which gain a unit whenever a
    /// plan is added.
    fn apply_missing(&mut self, plans_only: bool) -> bool {
        if self.wanted_unread.is_some() {
            return false;
        }
        let users = self.signed_in_users();
        let plans = PlanTargets::new();
        // Each target to apply, with whether the plans already held units of
        // the action before this pass: a plan that gets its unit then and
        // holds the tweaked value already may be a copy of a tweaked plan.
        let mut wanted: Vec<(String, u32, Action, Target, bool)> = Vec::new();
        // Actions whose targets couldn't be listed, with why.
        let mut unlisted: Vec<(UnitKey, Action, Option<Problem>)> = Vec::new();
        for entry in self.entries.iter().filter(|entry| self.is_wanted(entry)) {
            for (index, action) in entry.actions.iter().enumerate() {
                let index = index as u32;
                if plans_only && !ops::is_per_plan(action) {
                    continue;
                }
                // A unit an older version stored without a plan still holds
                // the active plan's real original until its revert works;
                // a unit per plan made now would take the tweaked value as
                // its original and keep it for good.
                if self.legacy_power_unit_pending(&entry.id, index) {
                    continue;
                }
                let listing = self.targets_of(action, &users, &plans);
                if ops::is_per_plan(action) {
                    let problem = listing.as_ref().err().map(Problem::from_error);
                    unlisted.push((Self::listing_key(&entry.id, index), action.clone(), problem));
                }
                let plans_hold_units = self.applied.iter().any(|unit| {
                    unit.entry == entry.id && unit.index == index && unit.plan.is_some()
                });
                for target in listing.unwrap_or_default() {
                    wanted.push((
                        entry.id.clone(),
                        index,
                        action.clone(),
                        target,
                        plans_hold_units,
                    ));
                }
            }
        }
        let mut changed = false;
        for (key, action, problem) in unlisted {
            changed |= self.set_problem(&key, &action, problem);
        }
        for (entry, index, action, target, plans_hold_units) in wanted {
            let key = (entry, index, target);
            if self.applied.iter().any(|unit| unit.is(&key)) {
                continue;
            }
            changed |= self.first_apply(key, action, plans_hold_units);
        }
        changed
    }

    /// Snapshots and applies a unit that has never been applied.
    /// `plans_hold_units` says whether other plans had units of the action
    /// before this pass began.
    fn first_apply(&mut self, key: UnitKey, action: Action, plans_hold_units: bool) -> bool {
        let (entry, index, target) = key.clone();
        let detection = match ops::detect(&self.os, &action, &target) {
            Ok(detection) => detection,
            Err(error) => {
                return self.set_problem(&key, &action, Some(Problem::from_error(&error)));
            }
        };
        if matches!(detection, Detection::NotApplicable { .. }) {
            return false;
        }
        let snapshot = match ops::capture(&self.os, &action, &target) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                return self.set_problem(&key, &action, Some(Problem::from_error(&error)));
            }
        };
        let (user, plan) = match &target {
            Target::Machine => (None, None),
            Target::User(sid) => (Some(sid.clone()), None),
            Target::Plan(guid) => (None, Some(guid.clone())),
        };
        // A plan that holds the tweaked value when it gets its unit, while
        // other plans got theirs earlier, was most likely copied from a
        // tweaked plan outside SysPilot: what was read is the tweak, not the
        // plan's own value, and writing it back would leave the plan tweaked
        // with no word. A plan that is the first to get a unit, or one that
        // gets it in the same pass as the others, is read as it is.
        let original_unknown =
            plan.is_some() && plans_hold_units && matches!(detection, Detection::Compliant { .. });
        self.applied.push(AppliedUnit {
            entry: entry.clone(),
            index,
            user,
            plan,
            action: action.clone(),
            snapshot,
            original_unknown,
            revert_pending: false,
            held: false,
            drift_count: 0,
            last_drift_unix: None,
        });
        // The snapshot must be durable before the system is changed: a
        // crash in between would otherwise lose the original state.
        let owed = self.applied_dirty;
        self.applied_dirty = true;
        self.flush();
        if self.applied_dirty {
            // Not saved. Writing now could lose the original for good: a crash
            // before a later save works would leave the next start to record
            // the tweaked value as the original. The unit goes back out, so
            // nothing is tracked that isn't stored, and the next reconcile
            // tries again. A save that was already owed stays owed.
            self.applied.retain(|unit| !unit.is(&key));
            self.applied_dirty = owed;
            self.snapshot_unsaved = true;
            let error = self.store_error.clone().unwrap_or_default();
            let problem = Failure::OriginalNotSaved { error };
            return self.set_problem(&key, &action, Some(Problem::Failed(problem)));
        }

        let was = match &detection {
            Detection::Compliant { .. } => None,
            Detection::Different { current } => Some(current.clone()),
            _ => Some(String::new()),
        };
        if let Some(was) = was {
            if let Err(error) = ops::apply(&self.os, &action, &target) {
                let problem = Some(Problem::from_error(&error));
                // The backends make several writes (a power plan's AC and DC
                // values and then its activation, a service's start type and
                // then its delay), so the apply can fail after one landed.
                // The unit stays, with its snapshot, unless the state still
                // equals it: dropping it then would let the next reconcile
                // take the tweaked value as the original, and turning the
                // entry off would revert nothing. A state that can't be read
                // can't prove that nothing changed, so the unit stays then
                // too. A command holds no state, so its unit goes.
                let saved =
                    self.applied.iter().find(|unit| unit.is(&key)).map(|unit| &unit.snapshot);
                let untouched = saved.is_some_and(|saved| {
                    ops::holds_snapshot(&self.os, &action, &target, saved).unwrap_or(false)
                });
                if !untouched {
                    self.schedule_interval(&key);
                    return self.set_problem(&key, &action, problem);
                }
                // Nothing was changed, so there is nothing to revert later.
                // The saved snapshot goes at the next save.
                self.applied.retain(|unit| !unit.is(&key));
                self.applied_dirty = true;
                return self.set_problem(&key, &action, problem);
            }
            let described = self.describe_unit(&action, &target);
            if was.is_empty() {
                self.record(&entry, HistoryKind::Applied, described);
            } else {
                self.record_note(
                    &entry,
                    HistoryKind::Applied,
                    described,
                    HistoryNote::Replaced { was },
                );
            }
        }
        self.set_problem(&key, &action, None);
        self.schedule_interval(&key);
        true
    }

    /// Re-evaluates one applied unit. `forced` ignores a contested back-off.
    fn enforce(&mut self, key: &UnitKey, forced: bool) -> bool {
        let Some(position) = self.applied.iter().position(|unit| unit.is(key)) else {
            return false;
        };
        // Whatever triggered this, a signed-out user's unit is left alone:
        // there is no session to run a command in and no hive loaded to
        // read, so the attempt would only record a failure. The user's next
        // sign-in evaluates it again.
        if !self.is_reachable(&self.applied[position], &OnceCell::new()) {
            return false;
        }
        let action = self.applied[position].action.clone();
        let target = key.2.clone();
        let now = self.os.clock.monotonic();
        let window = self.config.contest_window;

        let runtime = self.runtime.entry(key.clone()).or_default();
        let was_contested = runtime.contested_until.is_some();
        let backing_off = !forced && runtime.contested_until.is_some_and(|until| now < until);
        // Also while backing off: an interval left in the past would be a
        // deadline that is always due, and the timer would fire in a loop.
        self.schedule_interval(key);
        if backing_off {
            return false;
        }

        let detection = match ops::detect(&self.os, &action, &target) {
            Ok(detection) => detection,
            Err(error) => {
                let ended = self.end_contest(key, now);
                return self.set_problem(key, &action, Some(Problem::from_error(&error))) | ended;
            }
        };
        let current = match detection {
            Detection::NotApplicable { .. } => {
                let ended = self.end_contest(key, now);
                return self.set_problem(key, &action, None) | ended;
            }
            Detection::Compliant { .. } => {
                let runtime = self.runtime.entry(key.clone()).or_default();
                let mut changed = false;
                if runtime.contested_until.take().is_some() {
                    // Someone else put the desired value back. Stay wary
                    // for one window before trusting the unit again.
                    runtime.probation_until = Some(now + window);
                    changed = true;
                } else if runtime.probation_until.is_some_and(|until| now >= until) {
                    // It held for a whole window: the other writer is gone.
                    runtime.probation_until = None;
                    runtime.contest_level = 0;
                }
                changed |= self.set_problem(key, &action, None);
                return changed;
            }
            Detection::Unverifiable => None,
            Detection::Different { current } => Some(current),
        };

        if let Some(current) = &current {
            let runtime = self.runtime.entry(key.clone()).or_default();
            let on_probation = runtime.probation_until.is_some_and(|until| now < until);
            while runtime.recent_restores.front().is_some_and(|at| now.saturating_sub(*at) > window)
            {
                runtime.recent_restores.pop_front();
            }
            let retrying = was_contested || forced;
            let exhausted = runtime.recent_restores.len() >= self.config.contest_threshold;
            if !retrying && (on_probation || exhausted) {
                return self.contest(key, &action, current);
            }
            if retrying {
                // One attempt per back-off period, then watch it closely.
                runtime.contested_until = None;
                runtime.probation_until = Some(now + window);
                runtime.recent_restores.clear();
            } else {
                runtime.recent_restores.push_back(now);
            }
        }

        if let Err(error) = ops::apply(&self.os, &action, &target) {
            return self.set_problem(key, &action, Some(Problem::from_error(&error)));
        }
        self.set_problem(key, &action, None);
        if let Some(current) = current {
            let unix = self.os.clock.unix_secs();
            let unit = &mut self.applied[position];
            unit.drift_count += 1;
            unit.last_drift_unix = Some(unix);
            self.applied_dirty = true;
            let described = self.describe_unit(&action, &target);
            let note = HistoryNote::Replaced { was: current.to_owned() };
            self.record_note(&key.0, HistoryKind::Restored, described, note);
        }
        true
    }

    /// Ends the back-off of a contested unit whose retry could not look at
    /// it, as the retry that finds it different does: the unit is watched
    /// closely for one window. Left standing, the passed deadline would be
    /// due for good and the timer would fire in a loop. Returns whether the
    /// unit was contested.
    fn end_contest(&mut self, key: &UnitKey, now: Duration) -> bool {
        let window = self.config.contest_window;
        let Some(runtime) = self.runtime.get_mut(key) else { return false };
        let contested = runtime.contested_until.take().is_some();
        if contested {
            runtime.probation_until = Some(now + window);
            runtime.recent_restores.clear();
        }
        contested
    }

    /// Marks a unit contested and schedules the next attempt.
    fn contest(&mut self, key: &UnitKey, action: &Action, current: &str) -> bool {
        let now = self.os.clock.monotonic();
        let runtime = self.runtime.entry(key.clone()).or_default();
        runtime.contest_level = runtime.contest_level.saturating_add(1);
        let doublings = (runtime.contest_level - 1).min(16);
        let backoff =
            self.config.backoff_base.saturating_mul(1 << doublings).min(self.config.backoff_max);
        runtime.contested_until = Some(now + backoff);
        runtime.probation_until = None;
        runtime.recent_restores.clear();
        let described = self.describe_unit(action, &key.2);
        let note =
            HistoryNote::Contested { value: current.to_owned(), retry_secs: backoff.as_secs() };
        self.record_note(&key.0, HistoryKind::Contested, described, note);
        true
    }

    /// Updates a unit's problem and logs it when it is new. Returns whether
    /// it changed. A plan deleted since the pass listed it has no problem:
    /// there is nothing left to set, as in [`Enforcer::forget_deleted_plans`].
    fn set_problem(&mut self, key: &UnitKey, action: &Action, problem: Option<Problem>) -> bool {
        let runtime = self.runtime.entry(key.clone()).or_default();
        if runtime.problem == problem {
            return false;
        }
        let had_problem = runtime.problem.is_some();
        if problem.is_some() && self.plan_is_gone(&key.2) {
            self.runtime.remove(key);
            return had_problem;
        }
        let runtime = self.runtime.entry(key.clone()).or_default();
        runtime.problem = problem.clone();
        if let Some(problem) = problem {
            let note = match &problem {
                Problem::NotEnforceable(reason) => HistoryNote::NotEnforceable(reason.clone()),
                Problem::Failed(failure) => HistoryNote::Failed(failure.clone()),
            };
            let described = self.describe_unit(action, &key.2);
            self.record_note(&key.0, problem.history_kind(), described, note);
        }
        true
    }

    /// Whether `target` is a power plan Windows no longer lists. A listing
    /// that fails or is empty says nothing about the plan.
    fn plan_is_gone(&self, target: &Target) -> bool {
        let Target::Plan(guid) = target else { return false };
        self.os.power.plan_guids().is_ok_and(|listed| !listed.is_empty() && !listed.contains(guid))
    }

    /// The targets `action` is evaluated against now: every logged-on user
    /// for a per-user action, every power plan Windows lists for a power
    /// action, the machine otherwise. Fails only when the plans can't be
    /// listed; the next reconcile lists them again. `plans` holds the
    /// listing for the pass this is part of.
    fn targets_of(
        &self,
        action: &Action,
        users: &[String],
        plans: &PlanTargets,
    ) -> Result<Vec<Target>, OsError> {
        if action.is_per_user() {
            Ok(users.iter().cloned().map(Target::User).collect())
        } else if ops::is_per_plan(action) {
            let list = || {
                let plans = self.os.power.plans()?;
                Ok(plans.into_iter().map(|plan| Target::Plan(plan.guid)).collect())
            };
            plans.get_or_init(list).clone()
        } else {
            Ok(vec![Target::Machine])
        }
    }

    /// Where the problem of a power action whose plans couldn't be listed
    /// is kept: no plan stands for the action then, so the machine does.
    fn listing_key(entry: &str, index: u32) -> UnitKey {
        (entry.to_owned(), index, Target::Machine)
    }

    /// Whether a power unit an older version stored without a plan is still
    /// waiting to be reverted for this action.
    fn legacy_power_unit_pending(&self, entry: &str, index: u32) -> bool {
        self.applied
            .iter()
            .any(|unit| unit.entry == entry && unit.index == index && unit.is_legacy_power())
    }

    /// [`Action::describe`], and for a unit of one power plan, which plan:
    /// each plan has its own line of history.
    fn describe_unit(&self, action: &Action, target: &Target) -> String {
        let Target::Plan(guid) = target else { return action.describe() };
        let listed = self.os.power.plans().unwrap_or_default();
        // A plan that is gone is named by its GUID.
        let name = listed
            .into_iter()
            .find(|plan| plan.guid == *guid)
            .map_or_else(|| guid.clone(), |plan| plan.name);
        format!("{} in plan {name}", action.describe())
    }

    /// Forgets the units of power plans Windows no longer lists, without
    /// reverting them: a deleted plan has nothing left to restore, and
    /// writing to it would only fail. It leaves no history line, because
    /// nothing was undone; the plan's deletion is what the user did. A plan
    /// created later gets its units at the next [`Enforcer::reconcile`].
    fn forget_deleted_plans(&mut self) -> bool {
        if !self.applied.iter().any(|unit| matches!(unit.target(), Target::Plan(_))) {
            return false;
        }
        // A listing that fails, or lists nothing though Windows always has a
        // plan, says nothing about the plans: keep the units and their
        // originals.
        // Only the GUIDs matter here, so the names are not read.
        let Ok(listed) = self.os.power.plan_guids() else { return false };
        if listed.is_empty() {
            return false;
        }
        let mut forgotten: Vec<UnitKey> = Vec::new();
        self.applied.retain(|unit| match unit.target() {
            Target::Plan(guid) if !listed.contains(&guid) => {
                forgotten.push(unit.key());
                false
            }
            _ => true,
        });
        for key in &forgotten {
            self.runtime.remove(key);
        }
        self.applied_dirty |= !forgotten.is_empty();
        !forgotten.is_empty()
    }

    fn schedule_interval(&mut self, key: &UnitKey) {
        let interval = self
            .entry(&key.0)
            .and_then(|entry| entry.triggers.get(key.1 as usize))
            .and_then(|triggers| {
                triggers.iter().find_map(|trigger| match trigger {
                    Trigger::Interval(secs) => Some(Duration::from_secs(u64::from(*secs))),
                    _ => None,
                })
            });
        let now = self.os.clock.monotonic();
        let runtime = self.runtime.entry(key.clone()).or_default();
        runtime.next_interval = interval.map(|interval| now + interval);
    }

    fn record(&mut self, entry: &str, kind: HistoryKind, detail: String) {
        self.push_history(entry, kind, detail, None);
    }

    /// [`Enforcer::record`] with what happened beyond the kind as data;
    /// `detail` is then the technical part.
    fn record_note(&mut self, entry: &str, kind: HistoryKind, detail: String, note: HistoryNote) {
        self.push_history(entry, kind, detail, Some(note));
    }

    fn push_history(
        &mut self,
        entry: &str,
        kind: HistoryKind,
        detail: String,
        note: Option<HistoryNote>,
    ) {
        let unix_secs = self.os.clock.unix_secs();
        let event = HistoryEvent { unix_secs, id: entry.to_owned(), kind, detail, note };
        self.history.push_back(event);
        while self.history.len() > self.config.history_cap {
            self.history.pop_front();
        }
        self.history_dirty = true;
    }

    /// Persists whatever changed since the last flush.
    fn flush(&mut self) {
        // A flag is cleared only by a successful save, so a failed one is
        // retried on the next flush.
        let blocked = self.applied_unread.is_some();
        let mut result = match &self.applied_unread {
            // Whatever is in the file was never read, so a save would replace
            // it without knowing what. Reported at every flush, not only one
            // that has something to save.
            Some(reason) => Err(format!(
                "the saved original settings aren't replaced while they can't be read: {reason}"
            )),
            None => Ok(()),
        };
        if self.applied_dirty && !blocked {
            let file = AppliedFile { units: self.applied.clone() };
            result = toml::to_string(&file)
                .map_err(|error| error.to_string())
                .and_then(|text| self.store.save(APPLIED_STATE_NAME, &text));
            self.applied_dirty = result.is_err();
        }
        if let Some(reason) = &self.history_unread {
            // The same for the lines in the file: `history` holds only those
            // recorded since the start, and a save would replace the rest.
            let held =
                Err(format!("the saved history isn't replaced while it can't be read: {reason}"));
            result = result.and(held);
        } else if self.history_dirty && (result.is_ok() || blocked) {
            // Not held back by the unread originals: the line that says why
            // nothing is applied belongs on disk too.
            let file = HistoryFile { events: self.history.iter().cloned().collect() };
            let saved = toml::to_string(&file)
                .map_err(|error| error.to_string())
                .and_then(|text| self.store.save(HISTORY_STATE_NAME, &text));
            self.history_dirty = saved.is_err();
            result = result.and(saved);
        }
        self.store_error = result.err();
        self.arm_state_retry();
    }

    fn entry_status(&self, entry: &Entry, users: &[String], plans: &PlanTargets) -> EntryStatus {
        let enabled = self.enabled.contains(&entry.id);
        let actions: Vec<ActionStatus> = entry
            .actions
            .iter()
            .enumerate()
            .map(|(index, action)| self.action_status(entry, index as u32, action, users, plans))
            .collect();
        let units = || self.applied.iter().filter(|unit| unit.entry == entry.id);
        EntryStatus {
            id: entry.id.clone(),
            enabled,
            state: combine(actions.iter().map(|status| &status.state)),
            actions,
            drift_count: units().map(|unit| unit.drift_count).sum(),
            last_drift_unix: units().filter_map(|unit| unit.last_drift_unix).max(),
            // The enforcer knows what to keep, not that it was chosen.
            choice: None,
        }
    }

    fn action_status(
        &self,
        entry: &Entry,
        index: u32,
        action: &Action,
        users: &[String],
        plans: &PlanTargets,
    ) -> ActionStatus {
        if let Some(reason) = &entry.not_applicable {
            let state = ActionState::NotApplicable { reason: reason.clone() };
            return ActionStatus { state, current: String::new() };
        }
        // Turned on, but not enforced: it would fight an earlier entry.
        if let Some(refusal) = self.refused.get(&entry.id) {
            let state = ActionState::Failed { error: refusal.reason.clone() };
            return ActionStatus { state, current: String::new() };
        }
        let targets = match self.targets_of(action, users, plans) {
            Ok(targets) => targets,
            Err(error) => {
                let state = Problem::from_error(&error).state();
                return ActionStatus { state, current: String::new() };
            }
        };
        let statuses: Vec<ActionStatus> = targets
            .into_iter()
            .map(|target| self.target_status(&(entry.id.clone(), index, target), action))
            .collect();
        let state = combine(statuses.iter().map(|status| &status.state));
        // With several users or plans the first non-compliant value is the
        // informative one; otherwise any.
        let current = statuses
            .iter()
            .find(|status| status.state != ActionState::Compliant)
            .or(statuses.first())
            .map(|status| status.current.clone())
            .unwrap_or_default();
        ActionStatus { state, current }
    }

    fn target_status(&self, key: &UnitKey, action: &Action) -> ActionStatus {
        let runtime = self.runtime.get(key);
        let enforced = self.enabled.contains(&key.0);
        let problem = runtime.and_then(|runtime| runtime.problem.as_ref()).filter(|_| enforced);
        let contested_until =
            runtime.and_then(|runtime| runtime.contested_until).filter(|_| enforced);
        // A command's check starts a program, as SYSTEM or in a signed-in
        // user's session, and anyone signed in may ask for the states: running
        // it here would hold the event loop for up to the command's timeout,
        // as often as it is asked. The check runs at the command's triggers,
        // and a read reports what that left: the check found it different
        // when the command is contested, and the command's problem or its
        // being applied says the rest, as for a command with no check.
        let detected = match action {
            Action::Command(_) if contested_until.is_some() => {
                Ok(Detection::Different { current: String::new() })
            }
            Action::Command(_) => Ok(Detection::Unverifiable),
            _ => ops::detect(&self.os, action, &key.2),
        };
        let (state, current) = match detected {
            Err(error) => (Problem::from_error(&error).state(), String::new()),
            Ok(Detection::NotApplicable { reason }) => {
                (ActionState::NotApplicable { reason }, String::new())
            }
            Ok(Detection::Compliant { current }) => (ActionState::Compliant, current),
            Ok(Detection::Unverifiable) => {
                let applied = self.applied.iter().any(|unit| unit.is(key));
                let state = match problem {
                    Some(problem) => problem.state(),
                    None if applied => ActionState::Compliant,
                    None => ActionState::Different,
                };
                (state, String::new())
            }
            Ok(Detection::Different { current }) => {
                let now = self.os.clock.monotonic();
                let contested =
                    contested_until.map(|until| until.saturating_sub(now).as_secs() as u32);
                let state = match (contested, problem) {
                    (Some(retry_in_secs), _) => ActionState::Contested { retry_in_secs },
                    (None, Some(problem)) => problem.state(),
                    (None, None) => ActionState::Different,
                };
                (state, current)
            }
        };
        ActionStatus { state, current }
    }
}

/// The wait after `wait` before the next retry of state that couldn't be read
/// or saved: twice as long, up to [`LONGEST_STATE_RETRY`].
fn longer_state_retry(wait: Duration) -> Duration {
    wait.saturating_mul(2).min(LONGEST_STATE_RETRY)
}

/// Combines the states of an entry's parts into one: the most severe
/// problem wins; parts with nothing to do do not hide compliant ones.
fn combine<'a>(states: impl Iterator<Item = &'a ActionState>) -> ActionState {
    fn rank(state: &ActionState) -> u8 {
        match state {
            ActionState::Failed { .. } => 6,
            ActionState::NotEnforceable { .. } => 5,
            ActionState::Contested { .. } => 4,
            ActionState::Different => 3,
            ActionState::Compliant => 2,
            ActionState::NotApplicable { .. } => 1,
            ActionState::Unknown => 0,
        }
    }
    states.max_by_key(|state| rank(state)).cloned().unwrap_or(ActionState::Unknown)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::FakeOs;
    use syspilot_proto::message::SystemErrorKind;

    /// What an access denied by Windows on `context` is sent as.
    fn denied(context: &str) -> SystemError {
        SystemError { context: context.into(), kind: SystemErrorKind::AccessDenied, code: 5 }
    }

    /// A refusal for clashing with the entry `first`, as the service sends it.
    fn clash_with(first: &str) -> Failure {
        Failure::Clash { first_id: first.into(), first_title: first.into() }
    }
    use crate::os::{
        Clock, Hive, POWER_SCHEMES_KEY, PowerOptions, PowerValues, RegValue, Sessions,
    };
    use crate::store::MemoryStateStore;
    use syspilot_proto::action::{
        CommandAction, CommandCheck, CommandLine, PowerAction, RegData, RegistryAction, RunAs,
        Scope,
    };

    const KEY: &str = r"SOFTWARE\SysPilot-Test\Enforcer";
    const ALICE: &str = "S-1-5-21-1001";
    const BOB: &str = "S-1-5-21-1002";

    /// An entry `id` wanting `name = value` under `key`.
    fn registry_entry_in(id: &str, scope: Scope, key: &str, name: &str, value: u32) -> Entry {
        let action = Action::Registry(RegistryAction {
            scope,
            key: key.into(),
            name: name.into(),
            data: RegData::Dword(value),
        });
        let triggers = vec![action.default_triggers()];
        Entry { id: id.into(), actions: vec![action], triggers, audit: false, not_applicable: None }
    }

    /// An entry `id` wanting `name = value` under [`KEY`].
    fn registry_entry(id: &str, scope: Scope, name: &str, value: u32) -> Entry {
        registry_entry_in(id, scope, KEY, name, value)
    }

    /// An enforcer on `fake` that loads what `store` holds: the service
    /// after a restart, or a first start when the store is empty.
    fn enforcer_over(fake: &FakeOs, store: &MemoryStateStore) -> Enforcer {
        Enforcer::new(fake.os(), Box::new(store.clone()), EnforcerConfig::default())
    }

    /// An enforcer on `fake` with nothing stored.
    fn fresh_enforcer(fake: &FakeOs) -> Enforcer {
        enforcer_over(fake, &MemoryStateStore::default())
    }

    /// The kinds of the history lines of `enforcer`, oldest first.
    fn kinds_of(enforcer: &Enforcer) -> Vec<HistoryKind> {
        enforcer.history(100).iter().rev().map(|event| event.kind).collect()
    }

    /// The entry of each stored unit, in storage order.
    fn unit_entries_of(enforcer: &Enforcer) -> Vec<String> {
        enforcer.applied.iter().map(|unit| unit.entry.clone()).collect()
    }

    /// The power plan of each stored unit, in storage order.
    fn unit_plans_of(enforcer: &Enforcer) -> Vec<Option<String>> {
        enforcer.applied.iter().map(|unit| unit.plan.clone()).collect()
    }

    /// A machine-wide fixture: one entry `test.value` wanting `Value = 1`
    /// where the system currently holds 7.
    struct Fixture {
        fake: FakeOs,
        store: MemoryStateStore,
        enforcer: Enforcer,
    }

    impl Fixture {
        fn new() -> Self {
            let fake = FakeOs::default();
            fake.registry.set_external(&Hive::Machine, KEY, "Value", Some(RegValue::from_dword(7)));
            fake.registry.clear_notifications();
            let store = MemoryStateStore::default();
            let enforcer = enforcer_over(&fake, &store);
            let mut fixture = Self { fake, store, enforcer };
            fixture.configure(&["test.value"]);
            fixture
        }

        /// The service after a restart: a new enforcer over the same store.
        fn restarted(&self) -> Enforcer {
            enforcer_over(&self.fake, &self.store)
        }

        /// Another program sets the value to `value`.
        fn set_external_value(&self, value: u32) {
            self.fake.registry.set_external(
                &Hive::Machine,
                KEY,
                "Value",
                Some(RegValue::from_dword(value)),
            );
        }

        /// Another program starts forcing 9 back after every write of the
        /// engine, and has just written it once.
        fn contest_with_nine(&mut self) {
            self.fake.registry.contest(&Hive::Machine, KEY, "Value", Some(RegValue::from_dword(9)));
            self.set_external_value(9);
            self.pump_changes();
        }

        fn entries() -> Vec<Entry> {
            vec![registry_entry("test.value", Scope::Machine, "Value", 1)]
        }

        fn configure(&mut self, enabled: &[&str]) {
            self.enforcer.configure(Self::entries(), enabled.iter().map(|id| (*id).to_owned()));
        }

        fn value(&self) -> Option<RegValue> {
            self.fake.registry.value(&Hive::Machine, KEY, "Value")
        }

        fn state(&self) -> ActionState {
            self.enforcer.status()[0].state.clone()
        }

        fn kinds(&self) -> Vec<HistoryKind> {
            kinds_of(&self.enforcer)
        }

        /// Delivers pending registry notifications the way the service
        /// does, until the system is quiet. Returns how many were delivered.
        fn pump_changes(&mut self) -> usize {
            let mut delivered = 0;
            while let Some((hive, key)) = self.fake.registry.take_notification() {
                delivered += 1;
                assert!(delivered < 1000, "enforcement never settled: this is a busy loop");
                let watch = self
                    .enforcer
                    .watches()
                    .into_iter()
                    .find(|watch| watch.hive == hive && watch.key.eq_ignore_ascii_case(&key));
                if let Some(watch) = watch {
                    self.enforcer.trigger(&TriggerEvent::Change(watch));
                }
            }
            delivered
        }
    }

    #[test]
    fn only_a_power_unit_without_a_plan_is_legacy() {
        let unit = |action: Action, plan: Option<&str>| AppliedUnit {
            entry: "test.value".into(),
            index: 0,
            user: None,
            plan: plan.map(str::to_owned),
            action,
            snapshot: Snapshot::Command,
            original_unknown: false,
            revert_pending: false,
            held: false,
            drift_count: 0,
            last_drift_unix: None,
        };
        let power = power_entry().actions.remove(0);
        let registry = registry_entry("test.value", Scope::Machine, "Value", 1).actions.remove(0);
        for (name, unit, expected) in [
            ("power without a plan", unit(power.clone(), None), true),
            ("power in a plan", unit(power, Some(BALANCED)), false),
            ("registry without a plan", unit(registry, None), false),
        ] {
            let received = unit.is_legacy_power();
            assert_eq!(
                received, expected,
                "({name}): expected is_legacy_power to be {expected} | received: {received}"
            );
        }
    }

    #[test]
    fn a_unit_is_the_one_its_key_names_and_no_other() {
        let unit = |user: Option<&str>, plan: Option<&str>| AppliedUnit {
            entry: "test.value".into(),
            index: 1,
            user: user.map(str::to_owned),
            plan: plan.map(str::to_owned),
            action: registry_entry("test.value", Scope::Machine, "Value", 1).actions.remove(0),
            snapshot: Snapshot::Command,
            original_unknown: false,
            revert_pending: false,
            held: false,
            drift_count: 0,
            last_drift_unix: None,
        };
        // A unit stored with a user and a plan reads as the user's.
        let units = [
            unit(None, None),
            unit(Some(ALICE), None),
            unit(None, Some("p")),
            unit(Some(BOB), Some("p")),
        ];
        let mut keys: Vec<UnitKey> = units.iter().map(AppliedUnit::key).collect();
        keys.push(("test.other".into(), 1, Target::Machine));
        keys.push(("test.value".into(), 2, Target::Machine));
        keys.push(("test.value".into(), 1, Target::User("p".into())));
        keys.push(("test.value".into(), 1, Target::Plan(ALICE.into())));
        for unit in &units {
            for key in &keys {
                let expected = unit.key() == *key;
                let received = unit.is(key);
                assert_eq!(
                    received,
                    expected,
                    "(unit {:?}, key {key:?}): expected is() to be {expected}, the answer of comparing keys | received: {received}",
                    unit.key()
                );
            }
        }
    }

    #[test]
    fn enabling_applies_and_records_the_original() {
        let mut fixture = Fixture::new();
        assert_eq!(fixture.state(), ActionState::Different);

        assert!(fixture.enforcer.reconcile());
        assert_eq!(fixture.value(), Some(RegValue::from_dword(1)));
        let status = &fixture.enforcer.status()[0];
        assert!(status.enabled);
        assert_eq!(status.state, ActionState::Compliant);
        assert_eq!(status.actions[0].current, "dword:1");

        assert_eq!(fixture.kinds(), [HistoryKind::Applied]);
        assert_eq!(
            fixture.enforcer.history(10)[0].text(),
            r"HKLM\SOFTWARE\SysPilot-Test\Enforcer\Value = dword:1 (was dword:7)"
        );
        assert!(!fixture.enforcer.reconcile(), "(second reconcile): expected nothing to do");
    }

    #[test]
    fn disabling_restores_the_original_exactly() {
        let mut fixture = Fixture::new();
        fixture.enforcer.reconcile();
        fixture.configure(&[]);
        assert!(fixture.enforcer.reconcile());
        assert_eq!(fixture.value(), Some(RegValue::from_dword(7)));
        assert_eq!(fixture.kinds(), [HistoryKind::Applied, HistoryKind::Reverted]);
        let status = &fixture.enforcer.status()[0];
        assert!(!status.enabled);
        assert_eq!(status.state, ActionState::Different);
    }

    #[test]
    fn a_renamed_entry_keeps_its_setting_and_its_original_for_a_revert() {
        let mut fixture = Fixture::new();
        fixture.enforcer.reconcile();
        // Reloaded from the store, as the service does at its next start.
        let mut enforcer = fixture.restarted();
        enforcer.rename_entry("test.value", "test.renamed");
        let renamed = vec![registry_entry("test.renamed", Scope::Machine, "Value", 1)];
        enforcer.configure(renamed.clone(), ["test.renamed".to_owned()]);
        assert!(!enforcer.reconcile(), "(renamed entry): expected nothing reverted or applied");
        assert_eq!(fixture.value(), Some(RegValue::from_dword(1)));

        enforcer.configure(renamed, []);
        enforcer.reconcile();
        assert_eq!(
            fixture.value(),
            Some(RegValue::from_dword(7)),
            "(renamed entry turned off): expected the original from before the rename"
        );
    }

    /// #132: with the old and the new ID both applied, the rename left two
    /// units for one setting, and the later one's original was the value
    /// the first had written.
    #[test]
    fn renaming_onto_an_entry_already_applied_keeps_the_first_original() {
        for (first, second) in [("test.value", "test.renamed"), ("test.renamed", "test.value")] {
            let mut fixture = Fixture::new();
            let both = |enabled: &[&str]| {
                let entries = vec![
                    registry_entry("test.value", Scope::Machine, "Value", 1),
                    registry_entry("test.renamed", Scope::Machine, "Value", 1),
                ];
                (entries, enabled.iter().map(|id| (*id).to_owned()).collect::<Vec<_>>())
            };
            // Applied one after the other: the second finds the value at 1.
            for enabled in [&[first][..], &[first, second]] {
                let (entries, enabled) = both(enabled);
                fixture.enforcer.configure(entries, enabled);
                fixture.enforcer.reconcile();
            }
            let applied: Vec<&str> =
                fixture.enforcer.applied.iter().map(|unit| unit.entry.as_str()).collect();
            assert_eq!(
                applied,
                [first, second],
                "(both IDs applied): expected one unit each, in the order applied"
            );

            fixture.enforcer.rename_entry("test.value", "test.renamed");
            let units: Vec<(&str, &Snapshot)> = fixture
                .enforcer
                .applied
                .iter()
                .map(|unit| (unit.entry.as_str(), &unit.snapshot))
                .collect();
            let original = Snapshot::Registry {
                value: Some(RegValue::from_dword(7)),
                first_missing_key: None,
            };
            assert_eq!(
                units,
                [("test.renamed", &original)],
                "({first} applied first): expected one unit with the original from before both"
            );

            let renamed = vec![registry_entry("test.renamed", Scope::Machine, "Value", 1)];
            fixture.enforcer.configure(renamed, []);
            fixture.enforcer.reconcile();
            assert_eq!(
                fixture.value(),
                Some(RegValue::from_dword(7)),
                "({first} applied first, renamed entry turned off): expected the original"
            );
        }
    }

    /// #119: only the entry applied first recorded the key as created, so
    /// turning it off before the others left the key behind, empty.
    #[test]
    fn a_key_created_for_several_entries_is_removed_with_the_last_of_them() {
        let created = format!(r"{KEY}\Created");
        let deeper = format!(r"{created}\Deeper");
        let ids = ["test.first", "test.second", "test.deeper"];
        // Every order of turning the three off.
        let orders = [[0, 1, 2], [0, 2, 1], [1, 0, 2], [1, 2, 0], [2, 0, 1], [2, 1, 0]];
        for order in orders {
            let mut fixture = Fixture::new();
            let entries = || {
                vec![
                    registry_entry_in(ids[0], Scope::Machine, &created, "Value", 1),
                    registry_entry_in(ids[1], Scope::Machine, &created, "Other", 1),
                    registry_entry_in(ids[2], Scope::Machine, &deeper, "Value", 1),
                ]
            };
            let mut enabled: Vec<String> = Vec::new();
            for id in ids {
                enabled.push(id.to_owned());
                fixture.enforcer.configure(entries(), enabled.clone());
                fixture.enforcer.reconcile();
            }
            assert!(
                fixture.fake.registry.has_key(&Hive::Machine, &deeper),
                "(all three applied): expected the key {deeper} created | received: no such key"
            );
            for (turned_off, index) in order.into_iter().enumerate() {
                enabled.retain(|id| id != ids[index]);
                fixture.enforcer.configure(entries(), enabled.clone());
                fixture.enforcer.reconcile();
                let left = fixture.fake.registry.has_key(&Hive::Machine, &created);
                assert_eq!(
                    left,
                    turned_off < 2,
                    "(order {order:?}, {} turned off): expected the created key {}",
                    turned_off + 1,
                    if turned_off < 2 { "kept for the values in it" } else { "removed" }
                );
            }
            assert!(
                fixture.fake.registry.has_key(&Hive::Machine, KEY),
                "(order {order:?}): expected the key that was there before left alone"
            );
            assert!(
                fixture.enforcer.applied.is_empty(),
                "(order {order:?}): expected no unit left | received: {:?}",
                fixture.enforcer.applied
            );
        }
    }

    #[test]
    fn a_forgotten_entry_is_left_as_it_is() {
        let mut fixture = Fixture::new();
        fixture.enforcer.reconcile();
        fixture.enforcer.forget_entry("test.value");
        fixture.configure(&[]);
        assert!(!fixture.enforcer.reconcile(), "(forgotten entry): expected no revert");
        assert_eq!(fixture.value(), Some(RegValue::from_dword(1)));
        let reloaded = fixture.restarted();
        assert_eq!(reloaded.pending_reverts(), 0);
        assert_eq!(
            fixture.store.load(APPLIED_STATE_NAME).unwrap_or_default(),
            "unit = []\n",
            "(stored units after forgetting the entry): expected none"
        );
    }

    #[test]
    fn enabling_an_already_compliant_entry_writes_nothing() {
        let mut fixture = Fixture::new();
        fixture.set_external_value(1);
        fixture.enforcer.reconcile();
        assert_eq!(fixture.fake.registry.engine_writes(), 0);
        assert_eq!(fixture.kinds(), Vec::<HistoryKind>::new(), "(history): expected no line");

        // It is still tracked: a later drift is restored.
        fixture.set_external_value(5);
        fixture.pump_changes();
        assert_eq!(fixture.value(), Some(RegValue::from_dword(1)));
    }

    #[test]
    fn drift_is_restored_and_counted() {
        let mut fixture = Fixture::new();
        fixture.enforcer.reconcile();
        fixture.fake.registry.clear_notifications();
        fixture.fake.clock.advance(Duration::from_secs(10));

        fixture.set_external_value(3);
        fixture.pump_changes();

        assert_eq!(fixture.value(), Some(RegValue::from_dword(1)));
        let status = &fixture.enforcer.status()[0];
        assert_eq!(status.state, ActionState::Compliant);
        assert_eq!(status.drift_count, 1);
        assert_eq!(status.last_drift_unix, Some(FakeClockEpoch::at(10)));
        assert_eq!(fixture.kinds(), [HistoryKind::Applied, HistoryKind::Restored]);
        assert_eq!(
            fixture.enforcer.history(1)[0].text(),
            r"HKLM\SOFTWARE\SysPilot-Test\Enforcer\Value = dword:1 (was dword:3)"
        );
    }

    /// Wall-clock helper for assertions against the fake clock.
    struct FakeClockEpoch;

    impl FakeClockEpoch {
        fn at(secs: u64) -> u64 {
            crate::fake::FakeClock::EPOCH_UNIX_SECS + secs
        }
    }

    #[test]
    fn a_writer_that_keeps_rewriting_ends_contested_without_a_busy_loop() {
        let mut fixture = Fixture::new();
        fixture.enforcer.reconcile();
        fixture.fake.registry.clear_notifications();
        let writes_before = fixture.fake.registry.engine_writes();

        // From now on another program forces 9 back after every write.
        fixture.contest_with_nine();

        let restores = fixture.fake.registry.engine_writes() - writes_before;
        assert_eq!(restores, 3, "(contested writer): expected exactly the threshold of restores");
        assert_eq!(fixture.state(), ActionState::Contested { retry_in_secs: 60 });
        assert_eq!(fixture.enforcer.next_deadline(), Some(Duration::from_secs(60)));
        fixture.fake.clock.advance(Duration::from_secs(45));
        assert_eq!(fixture.enforcer.time_until_deadline(), Some(Duration::from_secs(15)));
        fixture.fake.clock.advance(Duration::from_secs(45));
        assert_eq!(
            fixture.enforcer.time_until_deadline(),
            Some(Duration::ZERO),
            "(deadline 90 s after a 60 s back-off): expected zero when overdue"
        );
        assert_eq!(
            fixture.kinds(),
            [
                HistoryKind::Applied,
                HistoryKind::Restored,
                HistoryKind::Restored,
                HistoryKind::Restored,
                HistoryKind::Contested
            ]
        );
    }

    /// A deadline left in the past is always due: the service's loop would
    /// send `Timer` without waiting, for as long as the back-off lasts.
    #[test]
    fn an_interval_that_comes_due_during_a_back_off_is_scheduled_again() {
        let mut fixture = Fixture::new();
        let mut entry = registry_entry("test.value", Scope::Machine, "Value", 1);
        entry.triggers = vec![vec![Trigger::Change, Trigger::Interval(30)]];
        fixture.enforcer.configure(vec![entry], ["test.value".to_owned()]);
        fixture.enforcer.reconcile();
        fixture.contest_with_nine();
        assert_eq!(fixture.state(), ActionState::Contested { retry_in_secs: 60 });
        let writes_when_contested = fixture.fake.registry.engine_writes();

        fixture.fake.clock.advance(Duration::from_secs(30));
        fixture.enforcer.trigger(&TriggerEvent::Timer);
        assert_eq!(
            fixture.enforcer.time_until_deadline(),
            Some(Duration::from_secs(30)),
            "(interval due during the back-off): expected the next deadline ahead"
        );
        assert_eq!(
            fixture.fake.registry.engine_writes(),
            writes_when_contested,
            "(interval due during the back-off): expected nothing written"
        );
    }

    /// The retry of a contested unit that could not be looked at left its
    /// deadline in the past for good.
    #[test]
    fn a_contested_retry_that_cannot_look_at_the_unit_ends_the_back_off() {
        let fake = FakeOs::default();
        let entry = command_entry_with_check(vec![Trigger::Resume]);
        // The check never finds the command's effect in place.
        for _ in 0..5 {
            fake.launcher.script(CHECK_PROGRAM, Ok(1));
        }
        let mut enforcer = fresh_enforcer(&fake);
        enforcer.configure(vec![entry], ["custom.command".to_owned()]);
        enforcer.reconcile();
        for _ in 0..4 {
            enforcer.trigger(&TriggerEvent::Resume);
        }
        assert_eq!(
            enforcer.history(1)[0].kind,
            HistoryKind::Contested,
            "(three restores): expected the last line to be Contested"
        );
        assert_eq!(enforcer.time_until_deadline(), Some(Duration::from_secs(60)));

        fake.clock.advance(Duration::from_secs(60));
        let refused = OsError::new(OsErrorKind::Other, "run the check", 1460);
        fake.launcher.script(CHECK_PROGRAM, Err(refused));
        assert!(
            enforcer.trigger(&TriggerEvent::Timer),
            "(retry that could not run the check): expected a change of state"
        );
        assert_eq!(
            enforcer.time_until_deadline(),
            None,
            "(retry that could not run the check): expected no deadline left in the past"
        );
        let last = &enforcer.history(1)[0];
        assert_eq!(
            (last.kind, last.text().as_str()),
            (
                HistoryKind::Failed,
                r"Run as SYSTEM: C:\apply.exe: run the check: failed (error 1460)"
            ),
            "(retry that could not run the check): expected the failure told"
        );
    }

    #[test]
    fn contested_unit_is_retried_once_per_doubling_back_off() {
        let mut fixture = Fixture::new();
        fixture.enforcer.reconcile();
        fixture.contest_with_nine();
        let writes_when_contested = fixture.fake.registry.engine_writes();

        // Before the deadline nothing happens, whatever arrives.
        fixture.fake.clock.advance(Duration::from_secs(59));
        fixture.enforcer.trigger(&TriggerEvent::Timer);
        fixture.set_external_value(9);
        fixture.pump_changes();
        assert_eq!(fixture.fake.registry.engine_writes(), writes_when_contested);

        // At the deadline: one attempt; it is undone again; back off 120 s.
        fixture.fake.clock.advance(Duration::from_secs(1));
        fixture.enforcer.trigger(&TriggerEvent::Timer);
        fixture.pump_changes();
        assert_eq!(fixture.fake.registry.engine_writes(), writes_when_contested + 1);
        assert_eq!(fixture.state(), ActionState::Contested { retry_in_secs: 120 });

        fixture.fake.clock.advance(Duration::from_secs(120));
        fixture.enforcer.trigger(&TriggerEvent::Timer);
        fixture.pump_changes();
        assert_eq!(fixture.fake.registry.engine_writes(), writes_when_contested + 2);
        assert_eq!(fixture.state(), ActionState::Contested { retry_in_secs: 240 });
    }

    #[test]
    fn back_off_is_capped() {
        let mut fixture = Fixture::new();
        fixture.enforcer.reconcile();
        fixture.contest_with_nine();
        for _ in 0..12 {
            fixture.fake.clock.advance(Duration::from_secs(3600));
            fixture.enforcer.trigger(&TriggerEvent::Timer);
            fixture.pump_changes();
        }
        assert_eq!(fixture.state(), ActionState::Contested { retry_in_secs: 3600 });
    }

    #[test]
    fn contest_ends_when_the_other_writer_stops() {
        let mut fixture = Fixture::new();
        fixture.enforcer.reconcile();
        fixture.contest_with_nine();

        fixture.fake.registry.stop_contesting(&Hive::Machine, KEY, "Value");
        fixture.fake.clock.advance(Duration::from_secs(60));
        fixture.enforcer.trigger(&TriggerEvent::Timer);
        fixture.pump_changes();
        assert_eq!(fixture.value(), Some(RegValue::from_dword(1)));
        assert_eq!(fixture.state(), ActionState::Compliant);
        assert_eq!(
            fixture.enforcer.next_deadline(),
            None,
            "(contest over): expected no timer left armed"
        );

        // After a quiet window the unit is trusted again: a new drift gets
        // the normal treatment, not an immediate contest.
        fixture.fake.clock.advance(Duration::from_secs(61));
        fixture.set_external_value(4);
        fixture.pump_changes();
        assert_eq!(fixture.state(), ActionState::Compliant);
    }

    /// The service's loop waits for `next_deadline` and sleeps for good when
    /// it is `None`. A contested entry that is turned off has no retry left:
    /// its unit is reverted and forgotten, so the loop must idle, with the
    /// other writer still at it.
    #[test]
    fn turning_off_a_contested_entry_leaves_no_deadline() {
        let mut fixture = Fixture::new();
        fixture.enforcer.reconcile();
        fixture.contest_with_nine();
        assert_eq!(
            fixture.enforcer.next_deadline(),
            Some(Duration::from_secs(60)),
            "(test setup): expected a pending contested retry"
        );

        fixture.configure(&[]);
        assert!(fixture.enforcer.reconcile());

        assert_eq!(
            fixture.enforcer.next_deadline(),
            None,
            "(contested entry turned off): expected no deadline, so that the loop idles"
        );
        assert_eq!(fixture.enforcer.time_until_deadline(), None);
        assert_eq!(fixture.kinds().last(), Some(&HistoryKind::Reverted));
    }

    #[test]
    fn reapply_retries_a_contested_entry_immediately() {
        let mut fixture = Fixture::new();
        fixture.enforcer.reconcile();
        fixture.contest_with_nine();
        fixture.fake.registry.stop_contesting(&Hive::Machine, KEY, "Value");

        fixture.enforcer.trigger(&TriggerEvent::Reapply { id: "test.value".into() });
        assert_eq!(fixture.value(), Some(RegValue::from_dword(1)));
        assert_eq!(fixture.state(), ActionState::Compliant);
    }

    #[test]
    fn slow_drift_is_never_contested() {
        let mut fixture = Fixture::new();
        fixture.enforcer.reconcile();
        for round in 0..10 {
            fixture.fake.clock.advance(Duration::from_secs(30));
            fixture.set_external_value(5);
            fixture.pump_changes();
            assert_eq!(
                fixture.state(),
                ActionState::Compliant,
                "(round {round} of slow drift): expected Compliant, never Contested"
            );
        }
        assert_eq!(fixture.enforcer.status()[0].drift_count, 10);
    }

    #[test]
    fn protected_setting_is_reported_once_and_left_alone() {
        let mut fixture = Fixture::new();
        fixture.fake.registry.protect(&Hive::Machine, KEY);
        fixture.enforcer.reconcile();
        assert_eq!(
            fixture.value(),
            Some(RegValue::from_dword(7)),
            "(protected key): expected the protection not worked around"
        );
        assert_eq!(
            fixture.state(),
            ActionState::NotEnforceable {
                reason: denied(r"write HKLM\SOFTWARE\SysPilot-Test\Enforcer\Value")
            },
            "(protected key): expected the refusal as the state"
        );
        fixture.enforcer.trigger(&TriggerEvent::Boot);
        fixture.enforcer.trigger(&TriggerEvent::Boot);
        assert_eq!(
            fixture.kinds(),
            [HistoryKind::Refused],
            "(protected key, three attempts): expected the refusal logged once"
        );
    }

    /// A write refused before anything changed leaves no unit: the state
    /// still equals the snapshot, so there is nothing to revert, and the next
    /// reconcile captures the original again.
    #[test]
    fn an_apply_that_changed_nothing_keeps_no_unit() {
        let mut fixture = Fixture::new();
        fixture.fake.registry.protect(&Hive::Machine, KEY);
        fixture.enforcer.reconcile();
        assert!(
            fixture.enforcer.applied.is_empty(),
            "(write refused, value untouched): expected no unit | received: {:?}",
            unit_entries_of(&fixture.enforcer)
        );
    }

    /// A revert that kept failing rewrote the stored state and reported a
    /// change at every reconcile.
    #[test]
    fn a_revert_that_fails_again_is_neither_saved_nor_reported_again() {
        let mut fixture = Fixture::new();
        fixture.enforcer.reconcile();
        fixture.fake.registry.protect(&Hive::Machine, KEY);
        fixture.configure(&[]);
        assert!(fixture.enforcer.reconcile(), "(first failed revert): expected a change");
        assert_eq!(fixture.enforcer.pending_reverts(), 1);
        assert_eq!(fixture.kinds(), [HistoryKind::Applied, HistoryKind::Failed]);

        // A save now would fail and leave its error behind.
        fixture.store.fail_saves(true);
        assert!(
            !fixture.enforcer.reconcile(),
            "(revert failing again): expected no change reported"
        );
        assert_eq!(
            fixture.enforcer.store_error(),
            None,
            "(revert failing again): expected nothing saved"
        );
        assert_eq!(
            fixture.kinds(),
            [HistoryKind::Applied, HistoryKind::Failed],
            "(revert failing again): expected the failure told once"
        );
        assert_eq!(fixture.enforcer.pending_reverts(), 1, "(revert failing again): still owed");
    }

    /// A unit kept after an apply that created its key and was refused the
    /// value (decision 77) has an original that is absent, and the value is
    /// absent still. Asking Windows to delete it fails when the key can't be
    /// opened for writing, so the revert stayed pending at every reconcile.
    #[test]
    fn a_revert_of_a_value_that_is_absent_already_is_done_though_deletes_are_refused() {
        let fake = FakeOs::default();
        let mut enforcer = fresh_enforcer(&fake);
        let entries = vec![registry_entry("test.value", Scope::Machine, "Value", 1)];
        enforcer.configure(entries.clone(), ["test.value".to_owned()]);
        enforcer.reconcile();
        // The state that apply leaves when the key was made and the value
        // refused: the key is there, empty, and nothing can be deleted in it.
        fake.registry.set_external(&Hive::Machine, KEY, "Value", None);
        fake.registry.refuse_deletes(&Hive::Machine, KEY);

        enforcer.configure(entries, Vec::<String>::new());
        assert!(enforcer.reconcile(), "(entry turned off): expected a change");
        assert_eq!(
            enforcer.pending_reverts(),
            0,
            "(value absent already): expected no revert owed"
        );
        assert!(enforcer.applied.is_empty(), "(units): expected none left");
        assert!(
            !fake.registry.has_key(&Hive::Machine, KEY),
            "(created key): expected it removed | received: {KEY} left"
        );
    }

    #[test]
    fn state_survives_a_restart_and_still_reverts_exactly() {
        let mut fixture = Fixture::new();
        fixture.enforcer.reconcile();
        fixture.set_external_value(3);
        fixture.pump_changes();

        let mut restarted = fixture.restarted();
        restarted.configure(Fixture::entries(), ["test.value".to_owned()]);
        assert!(
            !restarted.trigger(&TriggerEvent::Boot),
            "(boot after a restart): expected no change, as nothing drifted while it was down"
        );
        assert_eq!(
            restarted.status()[0].drift_count,
            1,
            "(drift count after a restart): expected the counter persisted"
        );
        assert_eq!(
            kinds_of(&restarted),
            [HistoryKind::Applied, HistoryKind::Restored],
            "(history after a restart): expected it persisted"
        );

        restarted.configure(Fixture::entries(), []);
        restarted.reconcile();
        assert_eq!(fixture.value(), Some(RegValue::from_dword(7)));
    }

    #[test]
    fn drift_while_the_service_was_down_is_restored_at_boot() {
        let mut fixture = Fixture::new();
        fixture.enforcer.reconcile();
        fixture.set_external_value(2);

        let mut restarted = fixture.restarted();
        restarted.configure(Fixture::entries(), ["test.value".to_owned()]);
        assert!(restarted.trigger(&TriggerEvent::Boot));
        assert_eq!(fixture.value(), Some(RegValue::from_dword(1)));
    }

    #[test]
    fn unreadable_saved_state_is_reported_not_ignored() {
        let fake = FakeOs::default();
        let store = MemoryStateStore::default();
        store.save(APPLIED_STATE_NAME, "this is [not toml").unwrap();
        let enforcer = enforcer_over(&fake, &store);
        assert_eq!(
            kinds_of(&enforcer),
            [HistoryKind::Failed],
            "(unreadable saved state): expected one Failed line telling it"
        );
        // What follows the prefix is the TOML parser's own message, which a
        // dependency update may reword.
        let prefix = "The saved original settings couldn't be read, so earlier changes can't be \
                      put back automatically. The file was kept as applied.rejected.toml: ";
        let detail = &enforcer.history(1)[0].text();
        assert!(
            detail.starts_with(prefix),
            "(unreadable saved state): expected the detail to start with {prefix:?} | received: {detail}"
        );
    }

    #[test]
    fn a_changed_definition_reverts_the_old_action_and_applies_the_new_one() {
        let mut fixture = Fixture::new();
        fixture.enforcer.reconcile();

        // A catalog update now wants another value name.
        let updated = vec![registry_entry("test.value", Scope::Machine, "Renamed", 1)];
        fixture.enforcer.configure(updated, ["test.value".to_owned()]);
        fixture.enforcer.reconcile();

        assert_eq!(
            fixture.value(),
            Some(RegValue::from_dword(7)),
            "(changed definition, old value name): expected the original back"
        );
        assert_eq!(
            fixture.fake.registry.value(&Hive::Machine, KEY, "Renamed"),
            Some(RegValue::from_dword(1))
        );
    }

    #[test]
    fn audit_and_inapplicable_entries_are_never_applied() {
        let mut fixture = Fixture::new();
        let mut audit = registry_entry("test.audit", Scope::Machine, "Value", 1);
        audit.audit = true;
        let mut old_build = registry_entry("test.new", Scope::Machine, "Value", 1);
        old_build.not_applicable = Some(Inapplicable::NeedsBuild { min: 26100, current: 22631 });
        fixture
            .enforcer
            .configure(vec![audit, old_build], ["test.audit".to_owned(), "test.new".to_owned()]);

        assert!(
            !fixture.enforcer.reconcile(),
            "(audit and inapplicable entries): expected nothing applied"
        );
        assert_eq!(fixture.value(), Some(RegValue::from_dword(7)));
        let status = fixture.enforcer.status();
        assert_eq!(
            status[0].state,
            ActionState::Different,
            "(audit entry): expected it to still report its state"
        );
        assert_eq!(
            status[1].state,
            ActionState::NotApplicable {
                reason: Inapplicable::NeedsBuild { min: 26100, current: 22631 }
            }
        );
    }

    #[test]
    fn per_user_entry_follows_logons() {
        let fake = FakeOs::default();
        let store = MemoryStateStore::default();
        let mut enforcer = enforcer_over(&fake, &store);
        let entries = || vec![registry_entry("test.user", Scope::User, "Value", 0)];
        enforcer.configure(entries(), ["test.user".to_owned()]);

        enforcer.trigger(&TriggerEvent::Boot);
        assert_eq!(
            enforcer.status()[0].state,
            ActionState::Unknown,
            "(boot, nobody signed in): expected the state unknown"
        );

        let alice = Hive::User(ALICE.into());
        let bob = Hive::User(BOB.into());
        fake.registry.set_external(&alice, KEY, "Value", Some(RegValue::from_dword(1)));
        fake.sessions.set(&[ALICE]);
        enforcer.trigger(&TriggerEvent::Logon { sid: ALICE.into() });
        assert_eq!(fake.registry.value(&alice, KEY, "Value"), Some(RegValue::from_dword(0)));
        assert_eq!(enforcer.status()[0].state, ActionState::Compliant);

        fake.sessions.set(&[ALICE, BOB]);
        enforcer.trigger(&TriggerEvent::Logon { sid: BOB.into() });
        assert_eq!(fake.registry.value(&bob, KEY, "Value"), Some(RegValue::from_dword(0)));

        // Bob logs off; the entry is disabled. Alice is reverted now, Bob
        // when he next logs on.
        fake.sessions.set(&[ALICE]);
        enforcer.configure(entries(), []);
        enforcer.reconcile();
        assert_eq!(fake.registry.value(&alice, KEY, "Value"), Some(RegValue::from_dword(1)));
        assert_eq!(
            fake.registry.value(&bob, KEY, "Value"),
            Some(RegValue::from_dword(0)),
            "(Bob signed out): expected his hive left alone, as it is not loaded"
        );
        assert_eq!(
            enforcer.pending_reverts(),
            1,
            "(Bob signed out): expected his setting still to be restored"
        );

        fake.sessions.set(&[ALICE, BOB]);
        enforcer.trigger(&TriggerEvent::Logon { sid: BOB.into() });
        assert_eq!(enforcer.pending_reverts(), 0);
        assert_eq!(
            fake.registry.value(&bob, KEY, "Value"),
            None,
            "(Bob signed back in): expected the value gone, as it did not exist before"
        );
        assert!(
            !fake.registry.has_key(&bob, KEY),
            "(Bob signed back in): expected the key created for him removed | received: {KEY} left"
        );
    }

    const SUBGROUP: &str = "54533251-82be-4824-96c1-47b60b740d00";
    const SETTING: &str = "893dee8e-2bef-41e0-89c6-b55d0929964c";
    const BALANCED: &str = "381b4222-f694-41f0-9685-ff5bb260df2e";
    const SAVER: &str = "a1841308-3541-4fab-bc81-f71556f20b4a";
    const POWER_ENTRY: &str = "test.power";

    /// A power tweak wanting AC 100 in every plan.
    fn power_entry() -> Entry {
        let action = Action::Power(PowerAction {
            subgroup: SUBGROUP.into(),
            setting: SETTING.into(),
            ac: Some(100),
            dc: None,
        });
        let triggers = vec![action.default_triggers()];
        Entry {
            id: POWER_ENTRY.into(),
            actions: vec![action],
            triggers,
            audit: false,
            not_applicable: None,
        }
    }

    #[test]
    fn the_plans_are_listed_once_for_all_the_power_actions_of_a_pass() {
        let mut fixture = PowerFixture::new();
        let mut second = power_entry();
        second.id = "test.power-too".into();
        let entries = vec![power_entry(), second];
        let enabled = entries.iter().map(|entry| entry.id.clone()).collect::<Vec<_>>();
        fixture.enforcer.configure(entries, enabled);

        let before = fixture.fake.power.listings();
        let states: Vec<ActionState> =
            fixture.enforcer.status().into_iter().map(|status| status.state).collect();
        assert_eq!(states, [ActionState::Different, ActionState::Different]);
        let listed = fixture.fake.power.listings() - before;
        assert_eq!(listed, 1, "(status of two power entries): expected one listing of the plans");

        // Later passes list again: plans come and go between them.
        fixture.fake.power.add_plan("00000000-0000-4000-8000-0000000000aa", "Added");
        let before = fixture.fake.power.listings();
        fixture.enforcer.status();
        assert_eq!(fixture.fake.power.listings() - before, 1, "(next status): listings");
    }

    /// A PC with two plans holding the setting: Balanced (active, AC 5, DC 5)
    /// and Power saver (AC 30, DC 20), and the power tweak enabled but not yet
    /// reconciled.
    struct PowerFixture {
        fake: FakeOs,
        store: MemoryStateStore,
        enforcer: Enforcer,
    }

    impl PowerFixture {
        fn new() -> Self {
            let fake = FakeOs::default();
            fake.power.add_plan(BALANCED, "Balanced");
            fake.power.add_plan(SAVER, "Power saver");
            fake.power.define(BALANCED, SUBGROUP, SETTING, PowerValues { ac: 5, dc: 5 });
            fake.power.define(SAVER, SUBGROUP, SETTING, PowerValues { ac: 30, dc: 20 });
            // Windows keeps the plans under this key, so it can be watched;
            // the fake keeps them elsewhere.
            fake.registry.create_key(&Hive::Machine, POWER_SCHEMES_KEY);
            let store = MemoryStateStore::default();
            let mut enforcer = enforcer_over(&fake, &store);
            enforcer.configure(vec![power_entry()], [POWER_ENTRY.to_owned()]);
            Self { fake, store, enforcer }
        }

        /// The service after a restart: a new enforcer over the same store.
        fn restarted(&self) -> Enforcer {
            enforcer_over(&self.fake, &self.store)
        }

        /// Asserts the AC value of `plan`, named `name` in the message.
        fn assert_ac(&self, plan: &str, name: &str, expected: u32) {
            let received = self.fake.power.value(plan, SUBGROUP, SETTING).map(|values| values.ac);
            assert_eq!(
                received,
                Some(expected),
                "(plan {name} ac): expected {expected} | received: {received:?}"
            );
        }

        /// The plan of each stored unit, in storage order.
        fn unit_plans(&self) -> Vec<Option<String>> {
            unit_plans_of(&self.enforcer)
        }

        /// The watch that covers the power plans, as the service gets it.
        fn plans_watch(&mut self) -> WatchSpec {
            let key = POWER_SCHEMES_KEY;
            let watches = self.enforcer.watches();
            let found = watches.iter().find(|watch| watch.key == key && watch.subtree);
            found.cloned().unwrap_or_else(|| {
                panic!("(power watches): expected the plans key {key} as a subtree | received: {watches:?}")
            })
        }
    }

    #[test]
    fn a_power_tweak_applies_to_every_plan_and_each_keeps_its_own_original() {
        let mut fixture = PowerFixture::new();
        assert!(fixture.enforcer.reconcile());
        fixture.assert_ac(BALANCED, "balanced", 100);
        fixture.assert_ac(SAVER, "saver", 100);
        assert_eq!(
            fixture.unit_plans(),
            [Some(BALANCED.to_owned()), Some(SAVER.to_owned())],
            "(units): expected one per plan, in the order Windows lists them"
        );
        assert_eq!(fixture.enforcer.status()[0].state, ActionState::Compliant);

        fixture.enforcer.configure(vec![power_entry()], []);
        assert!(fixture.enforcer.reconcile());
        fixture.assert_ac(BALANCED, "balanced", 5);
        fixture.assert_ac(SAVER, "saver", 30);
        assert!(fixture.enforcer.applied.is_empty(), "(units): expected none left");
    }

    /// Windows writes the AC value of the active plan and then activates the
    /// plan, so a refused activation fails an apply that changed the value.
    /// The unit was dropped as if nothing was written: the next reconcile took
    /// the tweaked value as the original, and turning the entry off put
    /// nothing back.
    #[test]
    fn an_apply_refused_at_the_activation_still_reverts_to_the_original() {
        let mut fixture = PowerFixture::new();
        fixture.fake.power.fail_activation();
        fixture.enforcer.reconcile();
        fixture.assert_ac(BALANCED, "balanced (active, activation refused)", 100);
        fixture.assert_ac(SAVER, "saver (not active, no activation)", 100);
        assert_eq!(
            kinds_of(&fixture.enforcer),
            [HistoryKind::Refused, HistoryKind::Applied],
            "(activation refused): expected the refusal of Balanced told once, then Saver applied"
        );
        assert_eq!(
            fixture.unit_plans(),
            [Some(BALANCED.to_owned()), Some(SAVER.to_owned())],
            "(units): expected the unit of the plan that was written kept"
        );

        // The next reconcile must not record the tweak as the original.
        fixture.enforcer.reconcile();
        let originals: Vec<Snapshot> =
            fixture.enforcer.applied.iter().map(|unit| unit.snapshot.clone()).collect();
        assert_eq!(
            originals,
            [
                Snapshot::Power(PowerValues { ac: 5, dc: 5 }),
                Snapshot::Power(PowerValues { ac: 30, dc: 20 })
            ],
            "(second reconcile): expected the saved originals kept"
        );

        fixture.fake.power.stop_failing_activation();
        fixture.enforcer.configure(vec![power_entry()], []);
        fixture.enforcer.reconcile();
        fixture.assert_ac(BALANCED, "balanced (turned off)", 5);
        fixture.assert_ac(SAVER, "saver (turned off)", 30);
        assert!(fixture.enforcer.applied.is_empty(), "(units): expected none left");
    }

    /// Windows reads the active plan after it wrote the values, to decide on
    /// activation. A plan unit names its plan, so nothing else needs the
    /// active one: an unreadable active plan must not stop the values from
    /// being written, or a revert from writing the originals back.
    #[test]
    fn an_unreadable_active_plan_does_not_stop_plan_values_from_being_written_and_reverted() {
        let mut fixture = PowerFixture::new();
        fixture.fake.power.fail_reads(crate::fake::PowerRead::ActivePlan);
        fixture.enforcer.reconcile();
        fixture.assert_ac(BALANCED, "balanced (active plan unreadable)", 100);
        fixture.assert_ac(SAVER, "saver (active plan unreadable)", 100);
        assert_eq!(
            kinds_of(&fixture.enforcer),
            [HistoryKind::Refused, HistoryKind::Refused],
            "(write reported after the values): expected the read failure told for each plan"
        );

        fixture.enforcer.configure(vec![power_entry()], []);
        fixture.enforcer.reconcile();
        fixture.assert_ac(BALANCED, "balanced (turned off)", 5);
        fixture.assert_ac(SAVER, "saver (turned off)", 30);
    }

    /// The reported bug: a tweak captured on the active plan was applied again
    /// to whichever plan became active, and reverted into it with the first
    /// plan's original.
    #[test]
    fn switching_plans_between_apply_and_revert_leaves_each_plan_its_original() {
        let mut fixture = PowerFixture::new();
        fixture.enforcer.reconcile();

        // The service plugs in or unplugs: Power saver becomes the active
        // plan, and another program rewrites its value.
        fixture.fake.power.activate_externally(SAVER);
        fixture.fake.power.define(SAVER, SUBGROUP, SETTING, PowerValues { ac: 50, dc: 20 });
        let watch = fixture.plans_watch();
        assert!(fixture.enforcer.trigger(&TriggerEvent::Change(watch)));
        fixture.assert_ac(SAVER, "saver", 100);

        fixture.enforcer.configure(vec![power_entry()], []);
        fixture.enforcer.reconcile();
        fixture.assert_ac(BALANCED, "balanced", 5);
        fixture.assert_ac(SAVER, "saver", 30);
    }

    #[test]
    fn drift_in_a_plan_that_is_not_active_is_restored() {
        let mut fixture = PowerFixture::new();
        fixture.enforcer.reconcile();
        let watch = fixture.plans_watch();

        fixture.fake.power.define(SAVER, SUBGROUP, SETTING, PowerValues { ac: 50, dc: 20 });
        assert_eq!(
            fixture.enforcer.status()[0].state,
            ActionState::Different,
            "(entry state): expected the drift of one plan to show"
        );
        fixture.enforcer.trigger(&TriggerEvent::Change(watch));

        fixture.assert_ac(SAVER, "saver", 100);
        fixture.assert_ac(BALANCED, "balanced", 100);
        assert_eq!(fixture.enforcer.status()[0].state, ActionState::Compliant);
        assert_eq!(fixture.enforcer.status()[0].drift_count, 1);
        let restored = fixture.enforcer.history(1);
        assert_eq!(restored[0].kind, HistoryKind::Restored);
        assert_eq!(
            restored[0].text(),
            format!(
                "Power setting {SUBGROUP}/{SETTING} AC = 100, DC unchanged in plan Power saver \
                 (was AC 50, DC 20)"
            ),
            "(history): expected the plan named"
        );
    }

    #[test]
    fn history_tells_which_plan_each_line_is_about() {
        let mut fixture = PowerFixture::new();
        fixture.enforcer.reconcile();
        fixture.enforcer.configure(vec![power_entry()], []);
        fixture.enforcer.reconcile();

        let lines: Vec<(HistoryKind, String)> = fixture
            .enforcer
            .history(10)
            .into_iter()
            .rev()
            .map(|event| (event.kind, event.text()))
            .collect();
        let setting = format!("Power setting {SUBGROUP}/{SETTING} AC = 100, DC unchanged");
        let expected = [
            (HistoryKind::Applied, format!("{setting} in plan Balanced (was AC 5, DC 5)")),
            (HistoryKind::Applied, format!("{setting} in plan Power saver (was AC 30, DC 20)")),
            (HistoryKind::Reverted, format!("{setting} in plan Power saver")),
            (HistoryKind::Reverted, format!("{setting} in plan Balanced")),
        ];
        assert_eq!(lines, expected, "(history): expected each line to name its plan");
    }

    #[test]
    fn a_plan_without_the_setting_gets_no_unit() {
        let mut fixture = PowerFixture::new();
        let custom = "00000000-0000-4000-8000-000000000001";
        fixture.fake.power.add_plan(custom, "Imported");
        fixture.enforcer.reconcile();
        assert_eq!(
            fixture.unit_plans(),
            [Some(BALANCED.to_owned()), Some(SAVER.to_owned())],
            "(units): expected none for the bare plan {custom}"
        );
        assert_eq!(fixture.enforcer.status()[0].state, ActionState::Compliant);
    }

    #[test]
    fn a_plan_created_later_gets_its_unit_at_the_next_reconcile() {
        let mut fixture = PowerFixture::new();
        fixture.enforcer.reconcile();

        let created = fixture.fake.power.create_plan(SAVER, "Quiet").unwrap();
        // A plan with a value of its own, as one imported or made before
        // the tweak was on holds; that value is its original.
        fixture.fake.power.define(&created, SUBGROUP, SETTING, PowerValues { ac: 40, dc: 40 });
        assert!(fixture.enforcer.reconcile());
        fixture.assert_ac(&created, "quiet", 100);
        assert_eq!(
            fixture.unit_plans(),
            [Some(BALANCED.to_owned()), Some(SAVER.to_owned()), Some(created.clone())],
            "(units): expected the new plan's unit after the others"
        );

        fixture.enforcer.configure(vec![power_entry()], []);
        fixture.enforcer.reconcile();
        fixture.assert_ac(&created, "quiet", 40);
        fixture.assert_ac(BALANCED, "balanced", 5);
    }

    /// Review of #95: a plan made outside SysPilot waited for the next
    /// restart or sign-in, as no trigger but a reconcile adds units.
    #[test]
    fn a_plan_made_outside_syspilot_gets_the_tweak_without_a_reconcile() {
        let events = [
            ("plans key change", None),
            ("wake", Some(TriggerEvent::Resume)),
            ("apply again", Some(TriggerEvent::Reapply { id: POWER_ENTRY.into() })),
        ];
        for (name, event) in events {
            let mut fixture = PowerFixture::new();
            fixture.enforcer.reconcile();
            let watch = fixture.plans_watch();
            let event = event.unwrap_or(TriggerEvent::Change(watch));

            let made = fixture.fake.power.create_plan(BALANCED, "Made in powercfg").unwrap();
            fixture.fake.power.define(&made, SUBGROUP, SETTING, PowerValues { ac: 40, dc: 40 });
            assert!(fixture.enforcer.trigger(&event), "({name}): expected a change reported");
            fixture.assert_ac(&made, name, 100);
            assert_eq!(
                fixture.unit_plans(),
                [Some(BALANCED.to_owned()), Some(SAVER.to_owned()), Some(made.clone())],
                "({name}): expected a unit for the new plan after the others"
            );
        }
    }

    #[test]
    fn a_timer_adds_no_unit_for_a_new_plan() {
        let mut fixture = PowerFixture::new();
        fixture.enforcer.reconcile();
        let made = fixture.fake.power.create_plan(BALANCED, "Made in powercfg").unwrap();
        fixture.fake.power.define(&made, SUBGROUP, SETTING, PowerValues { ac: 40, dc: 40 });
        fixture.enforcer.trigger(&TriggerEvent::Timer);
        fixture.assert_ac(&made, "made", 40);
    }

    /// A copy made through SysPilot holds the tweaked value. Its unit takes
    /// the source's original, so turning the tweak off restores the copy too.
    #[test]
    fn a_copy_of_a_tweaked_plan_is_reverted_to_the_original_of_its_source() {
        let mut fixture = PowerFixture::new();
        fixture.enforcer.reconcile();

        let copy = fixture.fake.power.create_plan(SAVER, "Quiet").unwrap();
        fixture.assert_ac(&copy, "quiet", 100);
        fixture.enforcer.adopt_plan_copy(SAVER, &copy);
        assert!(!fixture.enforcer.reconcile(), "(reconcile): expected the copy already compliant");
        let with_copy = [Some(BALANCED.to_owned()), Some(SAVER.to_owned()), Some(copy.clone())];
        assert_eq!(fixture.unit_plans(), with_copy, "(units): expected one for the copy");
        assert_eq!(
            unit_plans_of(&fixture.restarted()),
            with_copy,
            "(stored units): expected the copy's unit saved"
        );

        fixture.enforcer.configure(vec![power_entry()], []);
        fixture.enforcer.reconcile();
        fixture.assert_ac(&copy, "quiet", 30);
        fixture.assert_ac(SAVER, "saver", 30);
        fixture.assert_ac(BALANCED, "balanced", 5);
    }

    /// A copy made through SysPilot while `applied.toml` was held had no
    /// source units to take from, and the copy's own reading would have
    /// recorded the tweaked value as its original.
    #[test]
    fn a_copy_made_while_the_originals_are_unread_gets_the_original_of_its_source_later() {
        let mut fixture = PowerFixture::new();
        fixture.enforcer.reconcile();
        fixture.store.make_unreadable(APPLIED_STATE_NAME, true);
        let mut restarted = fixture.restarted();
        restarted.configure(vec![power_entry()], [POWER_ENTRY.to_owned()]);

        let copy = fixture.fake.power.create_plan(SAVER, "Quiet").unwrap();
        fixture.assert_ac(&copy, "quiet", 100);
        restarted.adopt_plan_copy(SAVER, &copy);
        restarted.reconcile();
        assert!(
            unit_plans_of(&restarted).is_empty(),
            "(units while the originals are unread): expected none, so no tweaked value is \
             taken for an original | received: {:?}",
            unit_plans_of(&restarted)
        );

        fixture.store.make_unreadable(APPLIED_STATE_NAME, false);
        restarted.reconcile();
        assert_eq!(
            unit_plans_of(&restarted),
            [Some(BALANCED.to_owned()), Some(SAVER.to_owned()), Some(copy.clone())],
            "(units after the late read): expected the copy's unit after its source's"
        );

        restarted.configure(vec![power_entry()], []);
        restarted.reconcile();
        fixture.assert_ac(&copy, "quiet", 30);
        fixture.assert_ac(SAVER, "saver", 30);
        fixture.assert_ac(BALANCED, "balanced", 5);
    }

    /// The Failed line of reverting the power tweak in `plan_name`, a plan
    /// whose original value was unknown.
    fn unknown_original_failure(plan_name: &str) -> String {
        format!(
            "Couldn't put back Power setting {SUBGROUP}/{SETTING} AC = 100, DC unchanged in plan \
             {plan_name}: the plan already had this value when SysPilot first saw it, so its \
             own value is unknown. It keeps whatever it holds now."
        )
    }

    /// #114: a plan duplicated outside SysPilot from a tweaked plan holds the
    /// tweaked value. Taken as its original, turning the tweak off would
    /// leave the copy tweaked for good with no word.
    #[test]
    fn a_plan_copied_from_a_tweaked_plan_outside_syspilot_is_not_reverted_silently() {
        let mut fixture = PowerFixture::new();
        fixture.enforcer.reconcile();

        // powercfg /duplicatescheme: no call of SysPilot's, no adopt_plan_copy.
        let copy = fixture.fake.power.create_plan(SAVER, "Copied in powercfg").unwrap();
        fixture.assert_ac(&copy, "copied", 100);
        fixture.enforcer.trigger(&TriggerEvent::Resume);
        assert_eq!(
            fixture.unit_plans(),
            [Some(BALANCED.to_owned()), Some(SAVER.to_owned()), Some(copy.clone())],
            "(units): expected one for the copy"
        );
        assert_eq!(fixture.enforcer.status()[0].state, ActionState::Compliant);

        fixture.enforcer.configure(vec![power_entry()], []);
        fixture.enforcer.reconcile();
        fixture.assert_ac(BALANCED, "balanced", 5);
        fixture.assert_ac(SAVER, "saver", 30);
        fixture.assert_ac(&copy, "copied", 100);
        assert_eq!(
            failed_lines(&fixture.enforcer),
            [unknown_original_failure("Copied in powercfg")],
            "(history): expected one failure naming the copy"
        );
        assert!(fixture.enforcer.applied.is_empty(), "(units): expected none left to retry");
        assert_eq!(fixture.enforcer.pending_reverts(), 0);
    }

    /// The same read for a plan that is the first to get a unit, or gets it
    /// with the others, is the plan's own value: nothing is unknown.
    #[test]
    fn a_plan_already_at_the_tweaked_value_that_gets_its_unit_first_keeps_it_on_revert() {
        // Balanced holds the value before the tweak is on; Saver gets its
        // unit in the same pass, so does a single plan.
        for with_saver in [true, false] {
            let mut fixture = PowerFixture::new();
            fixture.fake.power.define(BALANCED, SUBGROUP, SETTING, PowerValues { ac: 100, dc: 5 });
            if !with_saver {
                fixture.fake.power.delete_plan(SAVER).unwrap();
            }
            fixture.enforcer.reconcile();
            assert!(
                fixture.enforcer.applied.iter().all(|unit| !unit.original_unknown),
                "(with saver: {with_saver}): expected every original known"
            );

            fixture.enforcer.configure(vec![power_entry()], []);
            fixture.enforcer.reconcile();
            fixture.assert_ac(BALANCED, "balanced", 100);
            assert_eq!(
                failed_lines(&fixture.enforcer),
                Vec::<String>::new(),
                "(with saver: {with_saver}): expected a plain revert"
            );
            if with_saver {
                fixture.assert_ac(SAVER, "saver", 30);
            }
        }
    }

    /// A plan made outside SysPilot with a value of its own keeps the
    /// original it had, as before.
    #[test]
    fn a_plan_made_outside_syspilot_with_its_own_value_is_reverted_to_it() {
        let mut fixture = PowerFixture::new();
        fixture.enforcer.reconcile();
        let made = fixture.fake.power.create_plan(BALANCED, "Made").unwrap();
        fixture.fake.power.define(&made, SUBGROUP, SETTING, PowerValues { ac: 40, dc: 40 });
        fixture.enforcer.trigger(&TriggerEvent::Resume);

        fixture.enforcer.configure(vec![power_entry()], []);
        fixture.enforcer.reconcile();
        fixture.assert_ac(&made, "made", 40);
        assert_eq!(
            failed_lines(&fixture.enforcer),
            Vec::<String>::new(),
            "(history): expected no failure"
        );
    }

    /// The flag is stored only when set, so the file stays what an older
    /// service reads, and a file without it loads as "known".
    #[test]
    fn an_unknown_original_is_stored_and_a_file_without_the_field_loads_as_known() {
        let mut fixture = PowerFixture::new();
        fixture.enforcer.reconcile();
        let stored = fixture.store.load(APPLIED_STATE_NAME).unwrap_or_default();
        assert_eq!(
            stored.matches("original-unknown").count(),
            0,
            "(stored units): expected no field while every original is known | received: {stored}"
        );
        let copy = fixture.fake.power.create_plan(SAVER, "Copied").unwrap();
        fixture.enforcer.trigger(&TriggerEvent::Resume);
        let stored = fixture.store.load(APPLIED_STATE_NAME).unwrap_or_default();
        assert_eq!(
            stored.matches("original-unknown = true").count(),
            1,
            "(stored units): expected the field on the copy's unit only | received: {stored}"
        );

        // A restart keeps the doubt: the revert still says what it left.
        let mut restarted = fixture.restarted();
        restarted.configure(vec![power_entry()], []);
        restarted.reconcile();
        fixture.assert_ac(&copy, "copied", 100);
        assert_eq!(
            failed_lines(&restarted),
            [unknown_original_failure("Copied")],
            "(history after a restart): expected the revert to say what it left"
        );

        // What an older version stored has no field.
        let loaded: AppliedFile = toml::from_str(&stored_power_unit(Some(BALANCED))).unwrap();
        assert!(!loaded.units[0].original_unknown, "(unit without the field): expected known");
    }

    #[test]
    fn copying_a_plan_without_units_adds_none() {
        let mut fixture = PowerFixture::new();
        fixture.enforcer.adopt_plan_copy(SAVER, "00000000-0000-4000-8000-000000000009");
        assert!(fixture.enforcer.applied.is_empty(), "(units): expected none before a reconcile");
    }

    #[test]
    fn a_deleted_plan_loses_its_unit_and_nothing_fails() {
        let mut fixture = PowerFixture::new();
        fixture.enforcer.reconcile();
        let watch = fixture.plans_watch();

        fixture.fake.power.delete_plan(SAVER).unwrap();
        fixture.enforcer.trigger(&TriggerEvent::Change(watch));
        assert_eq!(fixture.unit_plans(), [Some(BALANCED.to_owned())]);
        assert_eq!(fixture.enforcer.status()[0].state, ActionState::Compliant);

        fixture.enforcer.configure(vec![power_entry()], []);
        fixture.enforcer.reconcile();
        fixture.assert_ac(BALANCED, "balanced", 5);
        assert_eq!(fixture.enforcer.pending_reverts(), 0);
        assert_eq!(
            failed_lines(&fixture.enforcer),
            Vec::<String>::new(),
            "(history): expected no failure for a deleted plan"
        );
    }

    #[test]
    fn a_change_that_is_not_about_the_plans_does_not_list_them() {
        let mut fixture = PowerFixture::new();
        fixture.enforcer.reconcile();
        let plans = fixture.plans_watch();
        let elsewhere = WatchSpec { key: r"SOFTWARE\SysPilot-Test".into(), ..plans.clone() };
        let mut listings = |event: TriggerEvent| {
            let before = fixture.fake.power.listings();
            fixture.enforcer.trigger(&event);
            fixture.fake.power.listings() - before
        };
        assert_eq!(listings(TriggerEvent::Change(elsewhere)), 0, "(change elsewhere): listings");
        assert!(
            listings(TriggerEvent::Change(plans)) > 0,
            "(change under the plans key): expected the plans listed"
        );
    }

    /// Regression test for #606: a plan that went away between the listing and
    /// the read left a Failed line for every power tweak.
    #[test]
    fn a_plan_deleted_after_it_was_listed_leaves_no_failure() {
        let mut fixture = PowerFixture::new();
        fixture.fake.power.delete_after_next_listing(SAVER);
        fixture.enforcer.reconcile();

        assert_eq!(
            failed_lines(&fixture.enforcer),
            Vec::<String>::new(),
            "(history): expected no failure for a plan deleted during the pass"
        );
        assert_eq!(fixture.unit_plans(), [Some(BALANCED.to_owned())]);
        assert_eq!(fixture.enforcer.status()[0].state, ActionState::Compliant);
        fixture.assert_ac(BALANCED, "balanced", 100);
    }

    /// As above for a plan that had its unit already: a pass that looks at it
    /// says nothing, and the next one forgets it.
    #[test]
    fn an_applied_plan_deleted_after_it_was_listed_is_forgotten_without_a_failure() {
        let mut fixture = PowerFixture::new();
        fixture.enforcer.reconcile();
        fixture.fake.power.delete_after_next_listing(SAVER);
        fixture.enforcer.trigger(&TriggerEvent::Boot);
        fixture.enforcer.trigger(&TriggerEvent::Boot);

        assert_eq!(failed_lines(&fixture.enforcer), Vec::<String>::new(), "(history)");
        assert_eq!(fixture.unit_plans(), [Some(BALANCED.to_owned())]);
    }

    /// Turning the tweak off as its plan goes away has nothing to put back.
    #[test]
    fn a_plan_deleted_as_the_tweak_is_put_back_leaves_no_failure() {
        let mut fixture = PowerFixture::new();
        fixture.enforcer.reconcile();
        fixture.enforcer.configure(vec![power_entry()], []);
        fixture.fake.power.delete_after_next_listing(SAVER);
        fixture.enforcer.reconcile();

        assert_eq!(failed_lines(&fixture.enforcer), Vec::<String>::new(), "(history)");
        assert!(fixture.enforcer.applied.is_empty(), "(units): expected none left");
        assert_eq!(fixture.enforcer.pending_reverts(), 0);
        fixture.assert_ac(BALANCED, "balanced", 5);
    }

    /// The window is between two reads of one pass, so the write is called here
    /// with the plan already gone.
    #[test]
    fn a_plan_deleted_before_its_value_is_written_again_leaves_no_failure() {
        let mut fixture = PowerFixture::new();
        fixture.enforcer.reconcile();
        let position = fixture
            .enforcer
            .applied
            .iter()
            .position(|unit| unit.plan.as_deref() == Some(SAVER))
            .expect("(units): expected one for the plan saver");
        fixture.fake.power.delete_plan(SAVER).unwrap();
        fixture.enforcer.write_again_if_different(position);

        assert_eq!(failed_lines(&fixture.enforcer), Vec::<String>::new(), "(history)");
    }

    /// A plan that is still there keeps its problem.
    #[test]
    fn a_plan_that_cannot_be_read_but_is_listed_still_says_so() {
        let mut fixture = PowerFixture::new();
        fixture.fake.power.add_plan("00000000-0000-4000-8000-0000000000aa", "Bare");
        fixture.fake.power.fail_value_reads(
            "00000000-0000-4000-8000-0000000000aa",
            SUBGROUP,
            SETTING,
        );
        fixture.enforcer.reconcile();
        assert!(
            matches!(fixture.enforcer.status()[0].state, ActionState::NotEnforceable { .. }),
            "(unreadable plan): expected the problem kept | received: {:?}",
            fixture.enforcer.status()[0].state
        );
    }

    #[test]
    fn a_plan_deleted_while_the_tweak_is_turned_off_is_not_reverted_into() {
        let mut fixture = PowerFixture::new();
        fixture.enforcer.reconcile();

        fixture.fake.power.delete_plan(SAVER).unwrap();
        fixture.enforcer.configure(vec![power_entry()], []);
        fixture.enforcer.reconcile();

        assert!(fixture.enforcer.applied.is_empty(), "(units): expected none left");
        assert_eq!(fixture.enforcer.pending_reverts(), 0);
        assert_eq!(fixture.fake.power.value(SAVER, SUBGROUP, SETTING), None, "(plan saver)");
        fixture.assert_ac(BALANCED, "balanced", 5);
    }

    #[test]
    fn power_units_survive_a_restart_and_still_revert_per_plan() {
        let mut fixture = PowerFixture::new();
        fixture.enforcer.reconcile();

        let mut restarted = fixture.restarted();
        restarted.configure(vec![power_entry()], [POWER_ENTRY.to_owned()]);
        assert!(
            !restarted.trigger(&TriggerEvent::Boot),
            "(boot after a restart): expected no change, as nothing drifted while it was down"
        );
        assert_eq!(
            unit_plans_of(&restarted),
            [Some(BALANCED.to_owned()), Some(SAVER.to_owned())],
            "(units after a restart): expected one per plan loaded"
        );

        restarted.configure(vec![power_entry()], []);
        restarted.reconcile();
        fixture.assert_ac(BALANCED, "balanced", 5);
        fixture.assert_ac(SAVER, "saver", 30);
    }

    /// The applied state of the power tweak with one unit, as stored. Without
    /// a plan it is what an older version stored, applied to the active plan
    /// only.
    fn stored_power_unit(plan: Option<&str>) -> String {
        let plan = plan.map(|guid| format!("plan = \"{guid}\"\n")).unwrap_or_default();
        format!(
            r#"[[unit]]
entry = "{POWER_ENTRY}"
index = 0
{plan}revert-pending = false
drift-count = 0

[unit.action.power]
subgroup = "{SUBGROUP}"
setting = "{SETTING}"
ac = 100

[unit.snapshot.power]
ac = 5
dc = 5
"#
        )
    }

    /// A fixture whose store holds the unit an older version stored, and
    /// whose active plan, Balanced, still holds the value that version set.
    fn upgraded_power_fixture() -> PowerFixture {
        let mut fixture = PowerFixture::new();
        fixture.fake.power.define(BALANCED, SUBGROUP, SETTING, PowerValues { ac: 100, dc: 5 });
        fixture.store.save(APPLIED_STATE_NAME, &stored_power_unit(None)).unwrap();
        fixture.enforcer = fixture.restarted();
        assert_eq!(
            fixture.unit_plans(),
            [None],
            "(state stored by an older version): expected its one unit to load without a plan"
        );
        fixture.enforcer.configure(vec![power_entry()], [POWER_ENTRY.to_owned()]);
        fixture
    }

    #[test]
    fn a_power_unit_stored_without_a_plan_is_reverted_once_and_replaced_by_units_per_plan() {
        let mut fixture = upgraded_power_fixture();
        assert!(fixture.enforcer.reconcile());

        assert_eq!(
            fixture.unit_plans(),
            [Some(BALANCED.to_owned()), Some(SAVER.to_owned())],
            "(units): expected the unit without a plan replaced by one per plan"
        );
        let original_of = |plan: &str| {
            let unit =
                fixture.enforcer.applied.iter().find(|unit| unit.plan.as_deref() == Some(plan));
            unit.map(|unit| unit.snapshot.clone())
        };
        assert_eq!(
            original_of(BALANCED),
            Some(Snapshot::Power(PowerValues { ac: 5, dc: 5 })),
            "(plan balanced): expected the old unit reverted before the new one took its original"
        );
        fixture.assert_ac(BALANCED, "balanced", 100);
        fixture.assert_ac(SAVER, "saver", 100);
        assert_eq!(
            kinds_of(&fixture.enforcer),
            [HistoryKind::Reverted, HistoryKind::Applied, HistoryKind::Applied]
        );
        let history = fixture.enforcer.history(10);
        assert_eq!(
            history[2].text(),
            format!("Power setting {SUBGROUP}/{SETTING} AC = 100, DC unchanged"),
            "(history): expected the old unit's line to name no plan"
        );

        fixture.enforcer.configure(vec![power_entry()], []);
        fixture.enforcer.reconcile();
        fixture.assert_ac(BALANCED, "balanced", 5);
        fixture.assert_ac(SAVER, "saver", 30);
    }

    #[test]
    fn a_listing_without_any_plan_does_not_drop_the_units() {
        let fake = FakeOs::default();
        let store = MemoryStateStore::default();
        store.save(APPLIED_STATE_NAME, &stored_power_unit(Some(BALANCED))).unwrap();
        let mut enforcer = enforcer_over(&fake, &store);
        enforcer.configure(vec![power_entry()], [POWER_ENTRY.to_owned()]);

        assert!(!enforcer.trigger(&TriggerEvent::Resume));
        assert_eq!(
            unit_plans_of(&enforcer),
            [Some(BALANCED.to_owned())],
            "(unit of plan balanced): expected it kept while Windows lists no plan"
        );
    }

    /// Review of #95: a failed plan listing left the power tweaks undone
    /// with no word of it, where a failed read used to say Failed.
    #[test]
    fn plans_that_cannot_be_listed_are_told_once_not_skipped_in_silence() {
        let mut fixture = PowerFixture::new();
        fixture.fake.power.fail_reads(crate::fake::PowerRead::Plans);
        fixture.enforcer.reconcile();
        fixture.enforcer.reconcile();

        assert_eq!(
            fixture.enforcer.status()[0].state,
            ActionState::NotEnforceable { reason: denied("list the power plans") },
            "(plans unlisted): expected the action refused, naming the listing"
        );
        let history: Vec<(HistoryKind, String)> = fixture
            .enforcer
            .history(10)
            .into_iter()
            .map(|event| (event.kind, event.text()))
            .collect();
        assert_eq!(
            history,
            [(
                HistoryKind::Refused,
                format!(
                    "Power setting {SUBGROUP}/{SETTING} AC = 100, DC unchanged: list the power \
                     plans: access denied (error 5)"
                )
            )],
            "(plans unlisted, two reconciles): expected one Refused line"
        );
    }

    /// Review of #95: while the old unit's revert failed, units per plan
    /// took the tweaked value as the active plan's original and kept it.
    #[test]
    fn units_per_plan_wait_for_the_old_unit_to_be_reverted() {
        let mut fixture = upgraded_power_fixture();
        fixture.fake.power.fail_reads(crate::fake::PowerRead::ActivePlan);
        fixture.enforcer.reconcile();
        assert_eq!(
            fixture.unit_plans(),
            [None],
            "(old unit's revert failed): expected no unit per plan yet"
        );
        // Once the revert works, the units per plan follow with the real
        // originals: see the test above.
    }

    #[test]
    fn a_power_unit_stored_without_a_plan_is_reverted_when_the_tweak_is_off() {
        let mut fixture = upgraded_power_fixture();
        fixture.enforcer.configure(vec![power_entry()], []);
        fixture.enforcer.reconcile();

        fixture.assert_ac(BALANCED, "balanced", 5);
        fixture.assert_ac(SAVER, "saver", 30);
        assert!(fixture.enforcer.applied.is_empty(), "(units): expected none left");
        assert_eq!(fixture.enforcer.pending_reverts(), 0);
    }

    /// An enforcer on `fake`, which has `SOFTWARE` and not [`KEY`], keeping
    /// the value at [`KEY`] absent. Its watch is on `SOFTWARE`, the nearest
    /// key that exists.
    fn enforcer_keeping_a_value_absent_under_a_missing_key(fake: &FakeOs) -> Enforcer {
        fake.registry.create_key(&Hive::Machine, "SOFTWARE");
        let mut enforcer = fresh_enforcer(fake);
        let action = Action::Registry(RegistryAction {
            scope: Scope::Machine,
            key: KEY.into(),
            name: "Value".into(),
            data: RegData::Absent,
        });
        let entry = Entry {
            id: "test.absent".into(),
            triggers: vec![action.default_triggers()],
            actions: vec![action],
            audit: false,
            not_applicable: None,
        };
        enforcer.configure(vec![entry], ["test.absent".to_owned()]);
        enforcer.reconcile();
        enforcer
    }

    #[test]
    fn watch_moves_from_an_ancestor_to_the_key_once_it_exists() {
        let fake = FakeOs::default();
        let mut enforcer = enforcer_keeping_a_value_absent_under_a_missing_key(&fake);

        let ancestor = WatchSpec { hive: Hive::Machine, key: "SOFTWARE".into(), subtree: false };
        assert_eq!(enforcer.watches(), std::slice::from_ref(&ancestor));

        // Another program creates the key and the value.
        fake.registry.set_external(&Hive::Machine, KEY, "Value", Some(RegValue::from_dword(1)));
        enforcer.trigger(&TriggerEvent::Change(ancestor));
        assert_eq!(fake.registry.value(&Hive::Machine, KEY, "Value"), None);
        let exact = WatchSpec { hive: Hive::Machine, key: KEY.into(), subtree: false };
        assert_eq!(enforcer.watches(), [exact]);
    }

    /// #284, the case of the issue: an installer creates the key, the watch
    /// on the ancestor fires and the value is restored, and the installer
    /// writes its own value before the watch on the new key is armed.
    #[test]
    fn a_value_written_while_the_watch_moved_down_to_a_new_key_is_restored() {
        let fake = FakeOs::default();
        let mut enforcer = enforcer_keeping_a_value_absent_under_a_missing_key(&fake);
        let ancestor = WatchSpec { hive: Hive::Machine, key: "SOFTWARE".into(), subtree: false };
        assert_eq!(enforcer.watches(), std::slice::from_ref(&ancestor));
        fake.registry.set_external(&Hive::Machine, KEY, "Value", Some(RegValue::from_dword(1)));
        enforcer.trigger(&TriggerEvent::Change(ancestor));
        assert_eq!(fake.registry.value(&Hive::Machine, KEY, "Value"), None);

        // The write that no watch was armed to see.
        fake.registry.set_external(&Hive::Machine, KEY, "Value", Some(RegValue::from_dword(2)));
        let exact = WatchSpec { hive: Hive::Machine, key: KEY.into(), subtree: false };
        let armed = enforcer.watches();
        assert_eq!(armed, [exact], "(watch after the key exists)");

        assert!(
            enforcer.recheck_armed(&armed),
            "(recheck of the watch on the new key): expected a restore | received: nothing changed"
        );
        assert_eq!(
            fake.registry.value(&Hive::Machine, KEY, "Value"),
            None,
            "(value the installer wrote before the watch was armed): expected it deleted"
        );
    }

    /// #284: a watch reports what changes after it is armed, and it is armed
    /// after the unit's first apply. A write in between stayed until the next
    /// start, sign-in or "Apply again".
    #[test]
    fn a_value_changed_before_its_watch_was_armed_is_restored_and_counted_once() {
        let mut fixture = Fixture::new();
        fixture.enforcer.reconcile();
        // Another program writes after the apply. No watch is armed to
        // queue a notification for it.
        fixture.set_external_value(3);
        fixture.fake.registry.clear_notifications();
        let armed = fixture.enforcer.watches();
        assert_eq!(armed, [watch_on_key_in(Hive::Machine)], "(watches after the first apply)");

        assert!(
            fixture.enforcer.recheck_armed(&armed),
            "(recheck of the new watch): expected a restore | received: nothing changed"
        );
        assert_eq!(
            fixture.value(),
            Some(RegValue::from_dword(1)),
            "(value changed before the watch was armed): expected it restored"
        );
        assert_eq!(fixture.enforcer.status()[0].drift_count, 1, "(drift of the other program)");
        assert_eq!(fixture.kinds(), [HistoryKind::Applied, HistoryKind::Restored]);

        // The restore queued a notification of its own. Delivered, it finds
        // the value as wanted: no second write, no second drift.
        let writes = fixture.fake.registry.engine_writes();
        assert_eq!(fixture.pump_changes(), 1, "(notifications of the restore)");
        assert_eq!(
            fixture.fake.registry.engine_writes(),
            writes,
            "(writes after the restore's notification): expected none"
        );
        assert_eq!(
            fixture.enforcer.status()[0].drift_count,
            1,
            "(drift after the restore's notification): the service's own write isn't another program's"
        );
    }

    #[test]
    fn rechecking_a_value_that_still_matches_writes_and_counts_nothing() {
        let mut fixture = Fixture::new();
        fixture.enforcer.reconcile();
        let writes = fixture.fake.registry.engine_writes();
        let armed = fixture.enforcer.watches();

        assert!(
            !fixture.enforcer.recheck_armed(&armed),
            "(recheck of a unit that matches): expected nothing to change"
        );
        assert_eq!(fixture.fake.registry.engine_writes(), writes, "(writes by the recheck)");
        assert_eq!(fixture.enforcer.status()[0].drift_count, 0, "(drift counted by the recheck)");
        assert_eq!(fixture.kinds(), [HistoryKind::Applied]);
    }

    #[test]
    fn a_recheck_looks_only_at_the_units_under_the_watches_that_were_armed() {
        let mut fixture = Fixture::new();
        let other_key = format!(r"{KEY}\Other");
        let entries = vec![
            registry_entry("test.value", Scope::Machine, "Value", 1),
            registry_entry_in("test.other", Scope::Machine, &other_key, "Value", 1),
        ];
        let ids = ["test.value".to_owned(), "test.other".to_owned()];
        fixture.enforcer.configure(entries, ids);
        fixture.enforcer.reconcile();
        let registry = &fixture.fake.registry;
        for key in [KEY, other_key.as_str()] {
            registry.set_external(&Hive::Machine, key, "Value", Some(RegValue::from_dword(3)));
        }
        let all = fixture.enforcer.watches();
        assert_eq!(all.len(), 2, "(watches of two keys): expected one each | received: {all:?}");

        let unrelated = WatchSpec {
            hive: Hive::Machine,
            key: r"SOFTWARE\SysPilot-Test\Unrelated".into(),
            subtree: false,
        };
        let writes = fixture.fake.registry.engine_writes();
        assert!(
            !fixture.enforcer.recheck_armed(&[unrelated]),
            "(recheck of a watch with no unit under it): expected nothing to change"
        );
        assert_eq!(
            fixture.fake.registry.engine_writes(),
            writes,
            "(writes for an unrelated watch)"
        );

        assert!(fixture.enforcer.recheck_armed(&[watch_on_key_in(Hive::Machine)]));
        let read = |key: &str| fixture.fake.registry.value(&Hive::Machine, key, "Value");
        assert_eq!(read(KEY), Some(RegValue::from_dword(1)), "(key of the armed watch)");
        assert_eq!(
            read(&other_key),
            Some(RegValue::from_dword(3)),
            "(key of a watch that wasn't armed): expected it left as it is"
        );
    }

    /// A unit that is backing off is not looked at before its retry, so a
    /// recheck cannot undo the pause that ends a fight with another program.
    #[test]
    fn a_recheck_leaves_a_contested_unit_to_its_back_off() {
        let mut fixture = Fixture::new();
        fixture.enforcer.reconcile();
        fixture.fake.registry.clear_notifications();
        fixture.contest_with_nine();
        assert_eq!(fixture.state(), ActionState::Contested { retry_in_secs: 60 });
        let writes = fixture.fake.registry.engine_writes();
        let armed = fixture.enforcer.watches();

        assert!(
            !fixture.enforcer.recheck_armed(&armed),
            "(recheck of a contested unit): expected nothing to change"
        );
        assert_eq!(fixture.fake.registry.engine_writes(), writes, "(writes during the back-off)");
        assert_eq!(fixture.state(), ActionState::Contested { retry_in_secs: 60 });
    }

    #[test]
    fn units_without_a_change_trigger_are_not_watched() {
        let mut fixture = Fixture::new();
        let mut entry = registry_entry("test.value", Scope::Machine, "Value", 1);
        entry.triggers = vec![vec![Trigger::Boot]];
        fixture.enforcer.configure(vec![entry], ["test.value".to_owned()]);
        fixture.enforcer.reconcile();
        assert_eq!(
            fixture.enforcer.watches(),
            Vec::<WatchSpec>::new(),
            "(units without a Change trigger): expected no watch"
        );
    }

    /// An entry wanting the service `SysPilotTestSvc` disabled.
    fn service_entry() -> Entry {
        service_entry_wanting(syspilot_proto::action::StartType::Disabled)
    }

    /// An entry wanting the service `SysPilotTestSvc` to start as `start`.
    fn service_entry_wanting(start: syspilot_proto::action::StartType) -> Entry {
        let action = Action::Service(syspilot_proto::action::ServiceAction {
            service: "SysPilotTestSvc".into(),
            start,
        });
        let triggers = vec![action.default_triggers()];
        Entry {
            id: "test.service".into(),
            actions: vec![action],
            triggers,
            audit: false,
            not_applicable: None,
        }
    }

    fn service_enforcer(fake: &FakeOs) -> Enforcer {
        let mut enforcer = fresh_enforcer(fake);
        enforcer.configure(vec![service_entry()], ["test.service".to_owned()]);
        enforcer
    }

    #[test]
    fn a_service_start_type_is_applied_once_and_put_back() {
        use crate::os::{ServiceStart, Services};
        let fake = FakeOs::default();
        fake.services.install("SysPilotTestSvc", ServiceStart::Manual);
        let mut enforcer = service_enforcer(&fake);
        assert!(enforcer.reconcile());
        let start = |fake: &FakeOs| fake.services.start_type("SysPilotTestSvc");
        assert_eq!(start(&fake), Ok(Some(ServiceStart::Disabled)));
        assert_eq!(enforcer.status()[0].state, ActionState::Compliant);
        enforcer.trigger(&TriggerEvent::Boot);
        assert_eq!(fake.services.engine_changes(), 1, "(already disabled): expected no write");

        enforcer.configure(vec![service_entry()], []);
        enforcer.reconcile();
        assert_eq!(start(&fake), Ok(Some(ServiceStart::Manual)), "(turned off): the original");
        assert_eq!(fake.services.engine_changes(), 2);
    }

    #[test]
    fn a_protected_service_is_not_enforceable_and_left_alone() {
        use crate::os::{ServiceStart, Services};
        let fake = FakeOs::default();
        fake.services.install("SysPilotTestSvc", ServiceStart::Automatic);
        fake.services.protect("SysPilotTestSvc");
        let mut enforcer = service_enforcer(&fake);
        enforcer.reconcile();
        let state = enforcer.status()[0].state.clone();
        assert_eq!(
            state,
            ActionState::NotEnforceable { reason: denied("configure service SysPilotTestSvc") },
            "(protected service): expected the refusal as the state"
        );
        assert_eq!(fake.services.start_type("SysPilotTestSvc"), Ok(Some(ServiceStart::Automatic)));
        assert_eq!(fake.services.engine_changes(), 0, "(protected service): expected no change");
        assert_eq!(enforcer.pending_reverts(), 0, "(nothing applied): expected nothing to revert");
        enforcer.trigger(&TriggerEvent::Boot);
        assert_eq!(
            kinds_of(&enforcer),
            [HistoryKind::Refused],
            "(protected service): expected one line"
        );
    }

    /// The service control manager changes the start type and then the
    /// delayed-start flag, so a refused flag fails an apply that changed the
    /// start type. The unit was dropped, and turning the entry off left the
    /// service on its tweaked start type.
    #[test]
    fn a_service_apply_refused_after_the_start_type_changed_still_reverts() {
        use crate::os::{ServiceStart, Services};
        let fake = FakeOs::default();
        fake.services.install("SysPilotTestSvc", ServiceStart::Disabled);
        fake.services.refuse_delayed_start("SysPilotTestSvc");
        let entry = service_entry_wanting(syspilot_proto::action::StartType::Automatic);
        let mut enforcer = fresh_enforcer(&fake);
        enforcer.configure(vec![entry.clone()], ["test.service".to_owned()]);
        enforcer.reconcile();
        let start = |fake: &FakeOs| fake.services.start_type("SysPilotTestSvc");
        assert_eq!(
            start(&fake),
            Ok(Some(ServiceStart::Automatic)),
            "(delayed-start flag refused): expected the start type already changed"
        );

        // The next reconcile must not record the tweak as the original.
        enforcer.reconcile();
        assert_eq!(
            enforcer.applied.iter().map(|unit| unit.snapshot.clone()).collect::<Vec<_>>(),
            [Snapshot::Service { start: ServiceStart::Disabled }],
            "(second reconcile): expected the saved original kept"
        );

        enforcer.configure(vec![entry], []);
        enforcer.reconcile();
        assert_eq!(
            start(&fake),
            Ok(Some(ServiceStart::Disabled)),
            "(turned off): expected the original start type"
        );
        assert!(enforcer.applied.is_empty(), "(units): expected none left");
    }

    /// Windows writes an automatic start for a delayed one too, and then the
    /// refused flag keeps its old value: the service reads automatic, not the
    /// delayed automatic the entry wants. The unit is kept, reads as
    /// different, and the original comes back when the entry is turned off.
    #[test]
    fn a_refused_delayed_start_leaves_a_service_that_reads_different_and_still_reverts() {
        use crate::os::{ServiceStart, Services};
        let fake = FakeOs::default();
        fake.services.install("SysPilotTestSvc", ServiceStart::Manual);
        fake.services.refuse_delayed_start("SysPilotTestSvc");
        let entry = service_entry_wanting(syspilot_proto::action::StartType::AutomaticDelayed);
        let mut enforcer = fresh_enforcer(&fake);
        enforcer.configure(vec![entry.clone()], ["test.service".to_owned()]);
        enforcer.reconcile();
        let start = |fake: &FakeOs| fake.services.start_type("SysPilotTestSvc");
        assert_eq!(
            start(&fake),
            Ok(Some(ServiceStart::Automatic)),
            "(delayed flag refused): expected an automatic start, as Windows leaves it"
        );
        // The service doesn't match, so the unit's problem is what shows;
        // the fake of the first reconcile would have read it as compliant if
        // it stored the type that was asked for.
        assert_eq!(
            enforcer.status()[0].state,
            ActionState::NotEnforceable { reason: denied("configure service SysPilotTestSvc") },
            "(delayed flag refused): expected the entry not in place, with the refusal"
        );
        assert_eq!(enforcer.applied.len(), 1, "(units): expected the unit kept");

        enforcer.configure(vec![entry], []);
        enforcer.reconcile();
        assert_eq!(
            start(&fake),
            Ok(Some(ServiceStart::Manual)),
            "(turned off): expected the original start type"
        );
        assert!(enforcer.applied.is_empty(), "(units): expected none left");
    }

    /// The program the apply command of [`command_entry`] runs.
    const APPLY_PROGRAM: &str = r"C:\apply.exe";

    /// A command that failed ran something no snapshot describes, and its
    /// `undo` is for a command that worked: it runs neither at once nor when
    /// the entry is turned off.
    #[test]
    fn a_command_whose_apply_failed_keeps_no_unit_and_never_runs_its_undo() {
        let fake = FakeOs::default();
        fake.launcher.script(APPLY_PROGRAM, Ok(5));
        let mut entry = command_entry(vec![Trigger::Boot]);
        if let Action::Command(action) = &mut entry.actions[0] {
            action.undo = Some(CommandLine { program: r"C:\undo.exe".into(), args: vec![] });
        }
        let mut enforcer = fresh_enforcer(&fake);
        enforcer.configure(vec![entry.clone()], ["custom.command".to_owned()]);
        enforcer.reconcile();
        assert!(enforcer.applied.is_empty(), "(apply exited 5): expected no unit");

        enforcer.configure(vec![entry], Vec::<String>::new());
        enforcer.reconcile();
        assert_eq!(
            launched_programs(&fake),
            [APPLY_PROGRAM],
            "(entry turned off): expected the undo not run"
        );
    }

    fn command_entry(triggers: Vec<Trigger>) -> Entry {
        let action = Action::Command(CommandAction {
            apply: CommandLine { program: APPLY_PROGRAM.into(), args: vec![] },
            run_as: RunAs::System,
            timeout_secs: 30,
            check: None,
            undo: None,
        });
        Entry {
            id: "custom.command".into(),
            actions: vec![action],
            triggers: vec![triggers],
            audit: false,
            not_applicable: None,
        }
    }

    /// The program the check of [`command_entry_with_check`] runs.
    const CHECK_PROGRAM: &str = r"C:\check.exe";

    /// [`command_entry`] with a check that expects exit code 0.
    fn command_entry_with_check(triggers: Vec<Trigger>) -> Entry {
        let mut entry = command_entry(triggers);
        if let Action::Command(action) = &mut entry.actions[0] {
            let command = CommandLine { program: CHECK_PROGRAM.into(), args: vec![] };
            action.check = Some(CommandCheck { command, expect_exit: 0 });
        }
        entry
    }

    /// Anyone signed in may ask for the states, and each one that ran a
    /// check made the service start the program, in session 0 or in the
    /// session of every signed-in user, on the thread of the event loop.
    #[test]
    fn reading_the_states_does_not_run_the_check_of_a_command() {
        for (name, entry) in [
            ("as the system", command_entry_with_check(vec![Trigger::Boot])),
            ("as the user", {
                let mut entry = command_entry_with_check(vec![Trigger::Boot]);
                if let Action::Command(action) = &mut entry.actions[0] {
                    action.run_as = RunAs::User;
                }
                entry
            }),
        ] {
            let fake = FakeOs::default();
            fake.sessions.open(1, ALICE);
            // The check finds nothing in place once, so the first apply runs
            // the command, and a later check would find it.
            fake.launcher.script(CHECK_PROGRAM, Ok(1));
            let mut enforcer = fresh_enforcer(&fake);
            enforcer.configure(vec![entry], ["custom.command".to_owned()]);
            enforcer.reconcile();
            let started = launched_programs(&fake);
            assert_eq!(
                started,
                [CHECK_PROGRAM, APPLY_PROGRAM],
                "(first apply, command {name}): expected the check, then the command"
            );

            let states: Vec<ActionState> =
                (0..3).map(|_| enforcer.status()[0].state.clone()).collect();

            assert_eq!(
                launched_programs(&fake),
                started,
                "(three reads of the states, command {name}): expected no program started"
            );
            assert_eq!(
                states,
                vec![ActionState::Compliant; 3],
                "(states after the command was applied, command {name}): expected Compliant"
            );
        }
    }

    /// The state of a contested command comes from the contest, as the state
    /// of a value does, and not from a run of its check.
    #[test]
    fn a_contested_command_reports_the_contest_without_running_its_check() {
        let fake = FakeOs::default();
        for _ in 0..5 {
            fake.launcher.script(CHECK_PROGRAM, Ok(1));
        }
        let mut enforcer = fresh_enforcer(&fake);
        enforcer.configure(
            vec![command_entry_with_check(vec![Trigger::Resume])],
            ["custom.command".to_owned()],
        );
        enforcer.reconcile();
        for _ in 0..4 {
            enforcer.trigger(&TriggerEvent::Resume);
        }
        let started = launched_programs(&fake).len();

        assert_eq!(
            enforcer.status()[0].state,
            ActionState::Contested { retry_in_secs: 60 },
            "(command restored three times in a minute): expected Contested"
        );
        assert_eq!(
            launched_programs(&fake).len(),
            started,
            "(read of a contested command): expected no program started"
        );
    }

    /// A failure of the command is the state until an evaluation finds it
    /// gone, whatever a check would say now.
    #[test]
    fn a_command_that_failed_reports_the_failure_without_running_its_check() {
        let fake = FakeOs::default();
        fake.launcher.script(CHECK_PROGRAM, Ok(1));
        fake.launcher.script(APPLY_PROGRAM, Ok(5));
        let mut enforcer = fresh_enforcer(&fake);
        enforcer.configure(
            vec![command_entry_with_check(vec![Trigger::Boot])],
            ["custom.command".to_owned()],
        );
        enforcer.reconcile();
        let started = launched_programs(&fake);

        let state = enforcer.status()[0].state.clone();

        assert!(
            matches!(&state, ActionState::Failed { error } if error.to_string().contains("received: 5")),
            "(command that exited 5): expected Failed naming the exit code | received: {state:?}"
        );
        assert_eq!(
            launched_programs(&fake),
            started,
            "(read of a failed command): expected no program started"
        );
    }

    /// Nothing has evaluated a command that isn't enabled, so the read has
    /// no result to report and doesn't make one by running the check: it says
    /// the command isn't in place, as for a command with no check.
    #[test]
    fn a_command_never_evaluated_reports_different_without_running_its_check() {
        let fake = FakeOs::default();
        let mut enforcer = fresh_enforcer(&fake);
        enforcer
            .configure(vec![command_entry_with_check(vec![Trigger::Boot])], Vec::<String>::new());
        enforcer.reconcile();

        assert_eq!(
            enforcer.status()[0].state,
            ActionState::Different,
            "(command that isn't enabled): expected Different"
        );
        assert_eq!(
            launched_programs(&fake),
            Vec::<String>::new(),
            "(read of a command that isn't enabled): expected no program started"
        );
    }

    #[test]
    fn interval_trigger_runs_on_the_timer_and_reschedules() {
        let fake = FakeOs::default();
        let mut enforcer = fresh_enforcer(&fake);
        enforcer.configure(
            vec![command_entry(vec![Trigger::Interval(600)])],
            ["custom.command".to_owned()],
        );
        enforcer.reconcile();
        assert_eq!(
            launched_programs(&fake),
            [APPLY_PROGRAM],
            "(enabled): expected the command applied once"
        );
        assert_eq!(enforcer.next_deadline(), Some(Duration::from_secs(600)));

        fake.clock.advance(Duration::from_secs(599));
        enforcer.trigger(&TriggerEvent::Timer);
        assert_eq!(
            launched_programs(&fake),
            [APPLY_PROGRAM],
            "(timer at 599 s of 600): expected no run, as it is not due yet"
        );

        fake.clock.advance(Duration::from_secs(1));
        enforcer.trigger(&TriggerEvent::Timer);
        assert_eq!(
            launched_programs(&fake),
            [APPLY_PROGRAM, APPLY_PROGRAM],
            "(timer at 600 s): expected the command to run again"
        );
        assert_eq!(enforcer.next_deadline(), Some(Duration::from_secs(1200)));
        assert_eq!(enforcer.status()[0].state, ActionState::Compliant);
    }

    /// A command run as the signed-in user, so each signed-in user has a unit.
    fn user_command_entry(triggers: Vec<Trigger>) -> Entry {
        let mut entry = command_entry(triggers);
        if let Action::Command(action) = &mut entry.actions[0] {
            action.run_as = RunAs::User;
        }
        entry
    }

    /// Alice and Bob are signed in and each has a unit of an interval
    /// command that runs as the user; their first runs are launched and
    /// recorded.
    fn two_users_with_an_interval_command() -> (FakeOs, Enforcer) {
        let fake = FakeOs::default();
        fake.sessions.set(&[ALICE, BOB]);
        let mut enforcer = fresh_enforcer(&fake);
        enforcer.configure(
            vec![user_command_entry(vec![Trigger::Interval(600)])],
            ["custom.command".to_owned()],
        );
        enforcer.reconcile();
        assert_eq!(launched_users(&fake), [ALICE, BOB], "(first runs): expected one per user");
        (fake, enforcer)
    }

    /// The users the launched commands ran as, in order.
    fn launched_users(fake: &FakeOs) -> Vec<String> {
        fake.launcher.launched().into_iter().filter_map(|launched| launched.user).collect()
    }

    /// The details of the Failed lines of the history, newest first.
    /// The programs the engine launched, in order.
    fn launched_programs(fake: &FakeOs) -> Vec<String> {
        fake.launcher.launched().into_iter().map(|launched| launched.command.program).collect()
    }

    fn failed_lines(enforcer: &Enforcer) -> Vec<String> {
        enforcer
            .history(100)
            .into_iter()
            .filter(|event| event.kind == HistoryKind::Failed)
            .map(|event| event.text())
            .collect()
    }

    #[test]
    fn a_due_interval_skips_the_unit_of_a_user_who_signed_out() {
        let (fake, mut enforcer) = two_users_with_an_interval_command();
        fake.sessions.set(&[ALICE]);
        fake.clock.advance(Duration::from_secs(600));
        enforcer.trigger(&TriggerEvent::Timer);

        assert_eq!(
            launched_users(&fake),
            [ALICE, BOB, ALICE],
            "(interval after Bob signed out): expected only Alice's unit to run"
        );
        assert_eq!(
            failed_lines(&enforcer),
            Vec::<String>::new(),
            "(interval after Bob signed out): expected no failure line"
        );
    }

    #[test]
    fn a_unit_of_a_user_who_signed_out_does_not_wake_the_service() {
        let (fake, enforcer) = two_users_with_an_interval_command();
        fake.sessions.set(&[ALICE]);
        assert_eq!(
            enforcer.next_deadline(),
            Some(Duration::from_secs(600)),
            "(Alice signed in): expected her interval"
        );
        fake.sessions.set(&[]);
        assert_eq!(
            enforcer.next_deadline(),
            None,
            "(nobody signed in): expected no deadline for units that can't run"
        );
    }

    #[test]
    fn apply_again_skips_the_unit_of_a_user_who_signed_out() {
        let (fake, mut enforcer) = two_users_with_an_interval_command();
        fake.sessions.set(&[ALICE]);
        enforcer.trigger(&TriggerEvent::Reapply { id: "custom.command".into() });

        assert_eq!(
            launched_users(&fake),
            [ALICE, BOB, ALICE],
            "(apply again after Bob signed out): expected only Alice's unit to run"
        );
        assert_eq!(
            failed_lines(&enforcer),
            Vec::<String>::new(),
            "(apply again after Bob signed out): expected no failure line"
        );
    }

    #[test]
    fn a_user_who_signs_back_in_has_the_unit_run_again() {
        let (fake, mut enforcer) = two_users_with_an_interval_command();
        fake.sessions.set(&[ALICE]);
        fake.clock.advance(Duration::from_secs(600));
        enforcer.trigger(&TriggerEvent::Timer);
        assert_eq!(launched_users(&fake), [ALICE, BOB, ALICE], "(while Bob is signed out)");

        fake.sessions.set(&[ALICE, BOB]);
        assert_eq!(
            enforcer.time_until_deadline(),
            Some(Duration::ZERO),
            "(Bob signed back in): expected his missed interval due at once"
        );
        enforcer.trigger(&TriggerEvent::Timer);
        assert_eq!(
            launched_users(&fake),
            [ALICE, BOB, ALICE, BOB],
            "(Bob signed back in): expected his unit to run"
        );
        assert_eq!(failed_lines(&enforcer), Vec::<String>::new(), "(after sign-in): failures");
    }

    #[test]
    fn a_registry_unit_of_a_user_who_signed_out_is_not_restored_until_sign_in() {
        let fake = FakeOs::default();
        fake.sessions.set(&[ALICE]);
        let mut enforcer = fresh_enforcer(&fake);
        enforcer.configure(
            vec![registry_entry("test.user", Scope::User, "Value", 0)],
            ["test.user".to_owned()],
        );
        enforcer.reconcile();
        let alice = Hive::User(ALICE.into());
        fake.registry.set_external(&alice, KEY, "Value", Some(RegValue::from_dword(9)));

        fake.sessions.set(&[]);
        enforcer.trigger(&TriggerEvent::Reapply { id: "test.user".into() });
        assert_eq!(
            fake.registry.value(&alice, KEY, "Value"),
            Some(RegValue::from_dword(9)),
            "(apply again, Alice signed out): expected her hive left as it is"
        );

        fake.sessions.set(&[ALICE]);
        enforcer.trigger(&TriggerEvent::Reapply { id: "test.user".into() });
        assert_eq!(
            fake.registry.value(&alice, KEY, "Value"),
            Some(RegValue::from_dword(0)),
            "(apply again, Alice signed in): expected the value restored"
        );
    }

    /// An enforcer on `fake` with a per-user entry and a machine-wide one
    /// applied, for the users `fake` lists.
    fn enforcer_with_a_user_key_and_a_machine_key(fake: &FakeOs) -> Enforcer {
        let mut enforcer = fresh_enforcer(fake);
        enforcer.configure(
            vec![
                registry_entry("test.user", Scope::User, "Value", 0),
                registry_entry("test.machine", Scope::Machine, "Value", 1),
            ],
            ["test.user".to_owned(), "test.machine".to_owned()],
        );
        enforcer.reconcile();
        enforcer
    }

    /// The watch on [`KEY`] in `hive`.
    fn watch_on_key_in(hive: Hive) -> WatchSpec {
        WatchSpec { hive, key: KEY.into(), subtree: false }
    }

    /// `specs` in the order [`Enforcer::watches`] lists them.
    fn sorted(mut specs: Vec<WatchSpec>) -> Vec<WatchSpec> {
        specs.sort();
        specs
    }

    /// Regression: the keys of every applied unit were listed whoever was
    /// signed in, so the watch on a signed-out user's key stayed open and
    /// Windows could not unload their hive.
    #[test]
    fn the_keys_of_a_user_who_signed_out_are_not_watched_until_they_sign_in_again() {
        let fake = FakeOs::default();
        fake.sessions.set(&[ALICE, BOB]);
        let mut enforcer = enforcer_with_a_user_key_and_a_machine_key(&fake);
        let alice = watch_on_key_in(Hive::User(ALICE.into()));
        let machine = watch_on_key_in(Hive::Machine);
        let everyone =
            sorted(vec![alice.clone(), watch_on_key_in(Hive::User(BOB.into())), machine.clone()]);
        assert_eq!(
            enforcer.watches(),
            everyone,
            "(Alice and Bob signed in): expected every key watched"
        );

        fake.sessions.set(&[ALICE]);
        assert_eq!(
            enforcer.watches(),
            sorted(vec![alice, machine.clone()]),
            "(Bob signed out): expected his key dropped and the others kept"
        );

        fake.sessions.set(&[]);
        assert_eq!(
            enforcer.watches(),
            [machine],
            "(nobody signed in): expected only the machine-wide key"
        );

        fake.sessions.set(&[ALICE, BOB]);
        assert_eq!(
            enforcer.watches(),
            everyone,
            "(Alice and Bob signed back in): expected every key watched again"
        );
    }

    /// Regression: only the session list said who was signed in, and
    /// Windows doesn't say the list has dropped a session by the time it
    /// tells a service that the session logs off. A user in a session still
    /// listed kept their watch, and so their hive loaded.
    #[test]
    fn a_session_still_listed_when_it_ends_drops_the_users_watches_until_they_sign_in_again() {
        let fake = FakeOs::default();
        fake.sessions.open(1, ALICE);
        fake.sessions.open(2, BOB);
        let mut enforcer = enforcer_with_a_user_key_and_a_machine_key(&fake);
        let alice = watch_on_key_in(Hive::User(ALICE.into()));
        let machine = watch_on_key_in(Hive::Machine);
        let everyone =
            sorted(vec![alice.clone(), watch_on_key_in(Hive::User(BOB.into())), machine.clone()]);
        assert_eq!(enforcer.watches(), everyone, "(both signed in): expected every key watched");

        assert_eq!(
            enforcer.session_ended(2),
            Some(BOB.to_owned()),
            "(Bob's session logs off): expected Bob named as signed out"
        );
        assert!(
            fake.sessions.interactive_sessions().contains(&(2, BOB.to_owned())),
            "(test setup): expected the list to still name Bob's session"
        );
        let after = sorted(vec![alice, machine]);
        assert_eq!(
            enforcer.watches(),
            after,
            "(Bob's session logs off, still listed): expected his key dropped"
        );

        fake.sessions.close(2);
        assert_eq!(enforcer.watches(), after, "(Bob's session left the list): expected no change");

        fake.sessions.open(3, BOB);
        enforcer.trigger(&TriggerEvent::Logon { sid: BOB.into() });
        assert_eq!(
            enforcer.watches(),
            everyone,
            "(Bob signed in on a new session): expected his key watched again"
        );
    }

    #[test]
    fn a_user_with_another_session_keeps_the_watches_until_the_last_one_ends() {
        let fake = FakeOs::default();
        fake.sessions.open(1, BOB);
        fake.sessions.open(2, BOB);
        let mut enforcer = enforcer_with_a_user_key_and_a_machine_key(&fake);
        let bob = watch_on_key_in(Hive::User(BOB.into()));
        let machine = watch_on_key_in(Hive::Machine);
        let both = sorted(vec![bob, machine.clone()]);
        assert_eq!(enforcer.watches(), both, "(two sessions): expected Bob's key watched once");

        assert_eq!(
            enforcer.session_ended(2),
            None,
            "(one of two sessions logs off, still listed): expected nobody signed out"
        );
        assert_eq!(enforcer.watches(), both, "(one of two sessions logs off): expected no change");

        fake.sessions.close(2);
        assert_eq!(
            enforcer.session_ended(1),
            Some(BOB.to_owned()),
            "(the last session logs off): expected Bob named as signed out"
        );
        assert_eq!(
            enforcer.watches(),
            [machine],
            "(the last session logs off): expected his key dropped"
        );
    }

    #[test]
    fn a_session_the_list_no_longer_names_signs_nobody_out_by_itself() {
        let fake = FakeOs::default();
        fake.sessions.open(1, ALICE);
        let mut enforcer = enforcer_with_a_user_key_and_a_machine_key(&fake);
        assert_eq!(
            enforcer.session_ended(9),
            None,
            "(a session that isn't listed logs off): expected nobody named"
        );
        assert!(!enforcer.has_signed_out(ALICE), "(unrelated session): expected Alice signed in");

        fake.sessions.close(1);
        assert_eq!(
            enforcer.watches(),
            [watch_on_key_in(Hive::Machine)],
            "(Alice's session is gone from the list): expected the list alone to drop her key"
        );
    }

    #[test]
    fn a_user_whose_session_is_ending_has_no_deadline_and_no_interval_run() {
        let (fake, mut enforcer) = two_users_with_an_interval_command();
        assert_eq!(
            enforcer.next_deadline(),
            Some(Duration::from_secs(600)),
            "(both signed in): expected their interval"
        );
        // Sessions 1 and 2 are Alice's and Bob's, and stay listed.
        enforcer.session_ended(1);
        enforcer.session_ended(2);
        assert_eq!(
            enforcer.next_deadline(),
            None,
            "(both sessions logging off, still listed): expected no deadline"
        );

        fake.clock.advance(Duration::from_secs(600));
        enforcer.trigger(&TriggerEvent::Timer);
        assert_eq!(
            launched_users(&fake),
            [ALICE, BOB],
            "(interval, both sessions logging off): expected no new run"
        );
    }

    #[test]
    fn failing_command_is_reported_as_failed() {
        let fake = FakeOs::default();
        fake.launcher.script(r"C:\apply.exe", Ok(1));
        let mut enforcer = fresh_enforcer(&fake);
        enforcer.configure(vec![command_entry(vec![Trigger::Boot])], ["custom.command".to_owned()]);
        enforcer.reconcile();
        assert_eq!(
            enforcer.status()[0].state,
            ActionState::Failed {
                error: Failure::Stated(
                    r"run C:\apply.exe: expected exit code 0 | received: 1".into()
                )
            },
            "(command exiting 1): expected the failure as the state"
        );
        assert_eq!(
            kinds_of(&enforcer),
            [HistoryKind::Failed],
            "(command exiting 1): expected one Failed line"
        );
    }

    #[test]
    fn resume_trigger_reaches_only_units_that_ask_for_it() {
        let fake = FakeOs::default();
        let mut enforcer = fresh_enforcer(&fake);
        enforcer.configure(
            vec![command_entry(vec![Trigger::Boot, Trigger::Resume])],
            ["custom.command".to_owned()],
        );
        enforcer.reconcile();
        enforcer.trigger(&TriggerEvent::Resume);
        assert_eq!(
            launched_programs(&fake),
            [APPLY_PROGRAM, APPLY_PROGRAM],
            "(resume): expected the command to run again"
        );
        enforcer.trigger(&TriggerEvent::Logon { sid: ALICE.into() });
        assert_eq!(
            launched_programs(&fake),
            [APPLY_PROGRAM, APPLY_PROGRAM],
            "(logon): expected no run, as the entry declares no logon trigger"
        );
    }

    #[test]
    fn history_is_capped_and_clearable() {
        let mut fixture = Fixture::new();
        fixture.enforcer.config.history_cap = 3;
        fixture.enforcer.reconcile();
        for _ in 0..5 {
            fixture.fake.clock.advance(Duration::from_secs(120));
            fixture.set_external_value(5);
            fixture.pump_changes();
        }
        assert_eq!(
            fixture.kinds(),
            [HistoryKind::Restored, HistoryKind::Restored, HistoryKind::Restored],
            "(history capped at 3 after 6 lines): expected the newest three"
        );
        assert_eq!(fixture.enforcer.clear_history(), Ok(()), "(clear of a readable history)");
        assert_eq!(
            fixture.kinds(),
            Vec::<HistoryKind>::new(),
            "(cleared history): expected no lines"
        );
    }

    #[test]
    fn a_line_with_a_note_is_saved_and_one_saved_before_notes_still_loads() {
        let mut fixture = Fixture::new();
        fixture.enforcer.reconcile();
        let before = fixture.enforcer.history(10);
        let stored = fixture.store.load(HISTORY_STATE_NAME).unwrap_or_default();
        assert!(
            stored.contains("note = \""),
            "(stored history): expected the applied line's note | received: {stored}"
        );
        assert_eq!(
            fixture.restarted().history(10),
            before,
            "(history after a restart): expected the note read back"
        );

        // A line from before notes: the whole sentence is its detail.
        let earlier = "[[event]]
unix_secs = 5
id = \"test.value\"
kind = \"Applied\"
                       detail = \"Value = dword:1 (was dword:7)\"
";
        fixture.store.save(HISTORY_STATE_NAME, earlier).unwrap();
        let restarted = fixture.restarted();
        let history = restarted.history(10);
        assert_eq!(
            history.iter().map(|event| (event.text(), event.note.clone())).collect::<Vec<_>>(),
            [("Value = dword:1 (was dword:7)".to_owned(), None)],
            "(history saved before notes): expected its line as it was, with no note"
        );
    }

    #[test]
    fn a_noted_line_is_kept_in_order_and_saved_at_once() {
        let mut fixture = Fixture::new();
        fixture.enforcer.reconcile();
        fixture.fake.clock.advance(Duration::from_secs(30));
        fixture.enforcer.note("power", HistoryKind::Restored, "Put back 2 settings");

        let history = fixture.enforcer.history(10);
        let texts: Vec<String> = history.iter().map(HistoryEvent::text).collect();
        let lines: Vec<(&str, HistoryKind, &str)> = history
            .iter()
            .zip(&texts)
            .map(|(event, text)| (event.id.as_str(), event.kind, text.as_str()))
            .collect();
        assert_eq!(
            lines,
            [
                ("power", HistoryKind::Restored, "Put back 2 settings"),
                (
                    "test.value",
                    HistoryKind::Applied,
                    r"HKLM\SOFTWARE\SysPilot-Test\Enforcer\Value = dword:1 (was dword:7)"
                )
            ],
            "(history after a note): expected it newest, with the ID, kind and detail given, \
             and the applied line kept before it"
        );
        assert_eq!(
            history[0].unix_secs,
            FakeClockEpoch::at(30),
            "(noted line): expected the clock's time"
        );

        // No other call flushed after the note: a restart still finds it.
        let restarted = fixture.restarted();
        assert_eq!(
            restarted.history(10),
            history,
            "(history after a restart): expected the noted line saved with the rest"
        );
    }

    #[test]
    fn noted_lines_are_capped_and_cleared_with_the_history() {
        let mut fixture = Fixture::new();
        fixture.enforcer.config.history_cap = 3;
        for count in 0..5 {
            fixture.enforcer.note("power", HistoryKind::Applied, format!("line {count}"));
        }
        let details: Vec<String> =
            fixture.enforcer.history(10).into_iter().map(|event| event.text()).collect();
        assert_eq!(
            details,
            ["line 4", "line 3", "line 2"],
            "(history of 3 after 5 notes): expected the newest three, newest first"
        );
        assert_eq!(fixture.enforcer.clear_history(), Ok(()), "(clear of a readable history)");
        assert_eq!(
            fixture.kinds(),
            Vec::<HistoryKind>::new(),
            "(cleared history): expected no lines"
        );
    }

    #[test]
    fn a_noted_line_that_could_not_be_saved_is_saved_when_the_store_works_again() {
        let mut fixture = Fixture::new();
        fixture.store.fail_saves(true);
        fixture.enforcer.note("power", HistoryKind::Failed, "first");
        assert_eq!(
            fixture.enforcer.store_error(),
            Some("the fake store refuses to save"),
            "(note while the store fails): expected the failure surfaced"
        );
        fixture.store.fail_saves(false);
        fixture.enforcer.note("power", HistoryKind::Failed, "second");
        assert_eq!(
            fixture.enforcer.store_error(),
            None,
            "(note after the store works again): expected no error"
        );
        let restarted = fixture.restarted();
        let details: Vec<String> =
            restarted.history(10).into_iter().map(|event| event.text()).collect();
        assert_eq!(
            details,
            ["second", "first"],
            "(history after a restart): expected both lines, the first one retried"
        );
    }

    #[test]
    fn failed_save_is_surfaced() {
        let mut fixture = Fixture::new();
        fixture.store.fail_saves(true);
        fixture.enforcer.reconcile();
        assert_eq!(fixture.enforcer.store_error(), Some("the fake store refuses to save"));
        // The original couldn't be saved, so the value must not be written:
        // a crash before a later save works would lose it.
        assert_eq!(
            fixture.value(),
            Some(RegValue::from_dword(7)),
            "(value after its original failed to save): expected it left as it was"
        );
        assert_eq!(
            fixture.fake.registry.engine_writes(),
            0,
            "(registry writes after its original failed to save): expected none"
        );
        assert!(
            fixture.enforcer.applied.is_empty(),
            "(units after a failed save): expected none tracked | received: {:?}",
            fixture.enforcer.applied
        );
        assert_eq!(
            fixture.state(),
            ActionState::Failed {
                error: Failure::OriginalNotSaved { error: "the fake store refuses to save".into() }
            },
            "(entry state after a failed save): expected Failed with the store's reason"
        );
        assert_eq!(fixture.kinds(), [HistoryKind::Failed], "(history): expected the failure once");
        fixture.store.fail_saves(false);
        assert_eq!(fixture.enforcer.clear_history(), Ok(()), "(clear of a readable history)");
        assert_eq!(fixture.enforcer.store_error(), None);
    }

    /// The failed save is not final: the next reconcile saves the original
    /// first and then writes, and the revert puts the original back.
    #[test]
    fn a_value_is_written_once_its_original_can_be_saved() {
        let mut fixture = Fixture::new();
        fixture.store.fail_saves(true);
        fixture.enforcer.reconcile();
        fixture.store.fail_saves(false);

        assert!(
            fixture.enforcer.reconcile(),
            "(reconcile after the store works): expected a change"
        );
        assert_eq!(fixture.value(), Some(RegValue::from_dword(1)));
        assert_eq!(fixture.kinds(), [HistoryKind::Failed, HistoryKind::Applied]);
        assert_eq!(fixture.enforcer.store_error(), None);

        // The saved original is the 7 that was there, not the tweaked value.
        let mut restarted = fixture.restarted();
        restarted.configure(Fixture::entries(), []);
        restarted.reconcile();
        assert_eq!(
            fixture.value(),
            Some(RegValue::from_dword(7)),
            "(value after a revert from a restart): expected the original"
        );
    }

    /// A revert that was waiting to be saved stays owed when the next unit's
    /// save fails: it is not the failed unit's to forget.
    #[test]
    fn a_save_owed_before_a_failed_one_is_still_owed() {
        let mut fixture = Fixture::new();
        let entries = vec![
            registry_entry("test.value", Scope::Machine, "Value", 1),
            registry_entry("test.other", Scope::Machine, "Other", 2),
        ];
        fixture.enforcer.configure(entries.clone(), ["test.value".to_owned()]);
        fixture.enforcer.reconcile();

        // The first entry goes off and the second comes on in one pass, and
        // the store fails after the revert was made.
        fixture.store.fail_saves(true);
        fixture.enforcer.configure(entries, ["test.other".to_owned()]);
        fixture.enforcer.reconcile();
        assert_eq!(
            fixture.value(),
            Some(RegValue::from_dword(7)),
            "(first entry): expected reverted"
        );
        assert_eq!(
            fixture.fake.registry.value(&Hive::Machine, KEY, "Other"),
            None,
            "(second entry): expected nothing written without its original saved"
        );

        // Something that saves with nothing new to apply.
        fixture.store.fail_saves(false);
        fixture.enforcer.note("test", HistoryKind::Applied, "a line");
        assert_eq!(
            fixture.store.load(APPLIED_STATE_NAME).as_deref(),
            Some("unit = []\n"),
            "(stored units after the revert): expected the revert saved though a later unit failed"
        );
    }

    /// The history lines of `enforcer` that are kind `kind`, newest first.
    fn details_of_kind(enforcer: &Enforcer, kind: HistoryKind) -> Vec<String> {
        let events = enforcer.history(100);
        events.into_iter().filter(|event| event.kind == kind).map(|event| event.text()).collect()
    }

    /// A start while another program held `applied.toml` open found nothing
    /// there, applied the entries again with the tweaked value as their
    /// original, and replaced the file: every saved original was lost.
    #[test]
    fn saved_originals_that_cannot_be_read_are_not_replaced_and_are_used_once_they_can() {
        let mut fixture = Fixture::new();
        fixture.enforcer.reconcile();
        let stored = fixture.store.load(APPLIED_STATE_NAME).unwrap_or_default();
        assert!(!stored.is_empty(), "(applied.toml after the first apply): expected the unit");
        // Something else changes the value while the service is down, and the
        // file is held when it starts again.
        fixture.set_external_value(3);
        fixture.store.make_unreadable(APPLIED_STATE_NAME, true);

        let mut restarted = fixture.restarted();
        restarted.configure(Fixture::entries(), ["test.value".to_owned()]);
        restarted.trigger(&TriggerEvent::Boot);
        assert_eq!(
            fixture.value(),
            Some(RegValue::from_dword(3)),
            "(value while the originals can't be read): expected nothing written"
        );
        let state = restarted.status()[0].state.clone();
        assert!(
            matches!(&state, ActionState::Failed { error } if error.to_string().contains("applied.toml couldn't be read")),
            "(entry state while the originals can't be read): expected Failed with the reason | received: {state:?}"
        );
        let said = details_of_kind(&restarted, HistoryKind::Failed);
        assert!(
            said.iter().any(|line| line.starts_with(
                "The saved original settings couldn't be read, so nothing is changed"
            ) && line.contains("applied.toml couldn't be read")),
            "(history while the originals can't be read): expected a line with the reason | received: {said:?}"
        );
        assert!(restarted.originals_unread(), "(held file): expected the originals unread");
        assert!(
            restarted
                .store_error()
                .is_some_and(|error| error.contains("applied.toml couldn't be read")),
            "(store error while the originals can't be read): expected the reason | received: {:?}",
            restarted.store_error()
        );
        // The same failure again is no new line.
        restarted.reconcile();
        assert_eq!(
            details_of_kind(&restarted, HistoryKind::Failed).len(),
            said.len(),
            "(history after a second failed read): expected no new line"
        );

        fixture.store.make_unreadable(APPLIED_STATE_NAME, false);
        assert_eq!(
            fixture.store.load(APPLIED_STATE_NAME),
            Some(stored),
            "(applied.toml after a start that couldn't read it): expected it untouched"
        );

        // Released: the next sign-in (the service sends no second boot) reads
        // it, adopts the unit and restores the drift.
        restarted.trigger(&TriggerEvent::Logon { sid: ALICE.into() });
        assert!(!restarted.originals_unread(), "(once read): expected the originals known");
        assert_eq!(restarted.store_error(), None);
        assert_eq!(
            fixture.value(),
            Some(RegValue::from_dword(1)),
            "(value after the originals can be read): expected the drift restored"
        );
        assert_eq!(
            restarted.status()[0].state,
            ActionState::Compliant,
            "(entry state after the originals can be read): expected the old failure gone"
        );
        // The original in the file is the 7 from before the first apply.
        restarted.configure(Fixture::entries(), []);
        restarted.reconcile();
        assert_eq!(
            fixture.value(),
            Some(RegValue::from_dword(7)),
            "(value after a revert): expected the original saved before the restart"
        );
    }

    /// A service that started while `applied.toml` was held, and still is:
    /// the unit was applied and tweaked, then `Value` drifted to 3 while it
    /// was down.
    fn restarted_with_the_originals_held(fixture: &mut Fixture, entries: Vec<Entry>) -> Enforcer {
        fixture.enforcer.configure(entries.clone(), ["test.value".to_owned()]);
        fixture.enforcer.reconcile();
        fixture.set_external_value(3);
        fixture.store.make_unreadable(APPLIED_STATE_NAME, true);
        let mut restarted = fixture.restarted();
        restarted.configure(entries, ["test.value".to_owned()]);
        restarted.trigger(&TriggerEvent::Boot);
        assert_eq!(
            fixture.value(),
            Some(RegValue::from_dword(3)),
            "(value while the originals are held): expected nothing written"
        );
        restarted
    }

    /// The seconds from `from` to the deadline `enforcer` keeps, if it keeps one.
    fn deadline_in_secs(enforcer: &Enforcer, from: Duration) -> Option<u64> {
        enforcer.next_deadline().map(|deadline| deadline.saturating_sub(from).as_secs())
    }

    /// Units a late read found got no pass of the start, so a drift stayed,
    /// and the failure recorded while the file was held kept the entry Failed.
    #[test]
    fn units_read_late_at_a_reconcile_are_put_back_and_their_failures_dropped() {
        let mut fixture = Fixture::new();
        let mut restarted = restarted_with_the_originals_held(&mut fixture, Fixture::entries());
        assert!(
            matches!(restarted.status()[0].state, ActionState::Failed { .. }),
            "(entry state while the originals are held): expected Failed"
        );
        fixture.store.make_unreadable(APPLIED_STATE_NAME, false);

        // A change of the profile, as `Core` commits it.
        restarted.configure(Fixture::entries(), ["test.value".to_owned()]);
        assert!(restarted.reconcile(), "(reconcile after the release): expected a change");

        assert_eq!(
            fixture.value(),
            Some(RegValue::from_dword(1)),
            "(value after a reconcile that read the originals): expected the drift put back"
        );
        assert_eq!(
            restarted.status()[0].state,
            ActionState::Compliant,
            "(entry state after the originals were read): expected the old failure gone"
        );
        assert_eq!(restarted.store_error(), None);
    }

    #[test]
    fn units_read_late_get_their_interval() {
        let mut fixture = Fixture::new();
        let action = registry_entry("test.value", Scope::Machine, "Value", 1).actions;
        let timed = Entry {
            id: "test.value".into(),
            triggers: vec![vec![Trigger::Boot, Trigger::Interval(60)]],
            actions: action,
            audit: false,
            not_applicable: None,
        };
        let mut restarted = restarted_with_the_originals_held(&mut fixture, vec![timed]);
        fixture.store.make_unreadable(APPLIED_STATE_NAME, false);

        restarted.reconcile();
        let now = fixture.fake.clock.monotonic();
        assert_eq!(
            restarted.next_deadline(),
            Some(now + Duration::from_secs(60)),
            "(deadline after the originals were read): expected the interval scheduled"
        );
    }

    /// A unit read late is given its interval whatever its triggers are.
    #[test]
    fn a_unit_read_late_with_only_an_interval_gets_its_deadline() {
        let mut fixture = Fixture::new();
        let action = registry_entry("test.value", Scope::Machine, "Value", 1).actions;
        let timed = Entry {
            id: "test.value".into(),
            triggers: vec![vec![Trigger::Interval(60)]],
            actions: action,
            audit: false,
            not_applicable: None,
        };
        let mut restarted = restarted_with_the_originals_held(&mut fixture, vec![timed]);
        fixture.store.make_unreadable(APPLIED_STATE_NAME, false);

        restarted.reconcile();
        let now = fixture.fake.clock.monotonic();
        assert_eq!(
            restarted.next_deadline(),
            Some(now + Duration::from_secs(60)),
            "(deadline after the originals were read, interval only): expected the interval scheduled"
        );
    }

    /// The restart loses every deadline, and a start evaluates only the units
    /// with a `boot` or `change` trigger, so a unit with an `interval` alone
    /// had none until something else touched it.
    #[test]
    fn a_unit_with_only_an_interval_keeps_its_deadline_over_a_restart() {
        let fake = FakeOs::default();
        let store = MemoryStateStore::default();
        let entries = vec![command_entry(vec![Trigger::Interval(600)])];
        let enabled = ["custom.command".to_owned()];
        let mut first = enforcer_over(&fake, &store);
        first.configure(entries.clone(), enabled.clone());
        first.reconcile();
        let start = fake.clock.monotonic();
        let due = start + Duration::from_secs(600);
        assert_eq!(first.next_deadline(), Some(due), "(before the restart): expected the interval");

        let mut restarted = enforcer_over(&fake, &store);
        restarted.configure(entries, enabled);
        restarted.trigger(&TriggerEvent::Boot);

        assert_eq!(
            restarted.next_deadline(),
            Some(due),
            "(after the restart): expected the interval scheduled by the start"
        );
        assert_eq!(
            launched_programs(&fake),
            [APPLY_PROGRAM],
            "(start): expected the command not run before its interval is due"
        );
        fake.clock.advance(Duration::from_secs(600));
        restarted.trigger(&TriggerEvent::Timer);
        assert_eq!(
            launched_programs(&fake),
            [APPLY_PROGRAM, APPLY_PROGRAM],
            "(interval due after the restart): expected the command to run"
        );
        assert_eq!(restarted.next_deadline(), Some(due + Duration::from_secs(600)));
    }

    /// A user who isn't signed in when the service starts has no deadline for
    /// their unit then; the sign-in gives it, though it evaluates nothing of
    /// a unit with an `interval` alone.
    #[test]
    fn a_user_unit_with_only_an_interval_is_scheduled_at_sign_in() {
        let fake = FakeOs::default();
        fake.sessions.open(1, ALICE);
        let store = MemoryStateStore::default();
        let entries = vec![user_command_entry(vec![Trigger::Interval(600)])];
        let enabled = ["custom.command".to_owned()];
        let mut first = enforcer_over(&fake, &store);
        first.configure(entries.clone(), enabled.clone());
        first.reconcile();
        assert_eq!(launched_users(&fake), [ALICE], "(setup): expected the first run");
        fake.sessions.close(1);

        let mut restarted = enforcer_over(&fake, &store);
        restarted.configure(entries, enabled);
        restarted.trigger(&TriggerEvent::Boot);
        assert_eq!(
            restarted.next_deadline(),
            None,
            "(start, Alice signed out): expected no deadline for a unit that can't run"
        );

        fake.sessions.open(2, ALICE);
        restarted.trigger(&TriggerEvent::Logon { sid: ALICE.into() });
        let now = fake.clock.monotonic();
        assert_eq!(
            restarted.next_deadline(),
            Some(now + Duration::from_secs(600)),
            "(Alice signed in): expected her interval scheduled"
        );
        assert_eq!(
            launched_users(&fake),
            [ALICE],
            "(sign-in): expected the command not run before its interval is due"
        );
    }

    #[test]
    fn the_state_retry_wait_doubles_up_to_an_hour_and_stays_there() {
        let mut wait = FIRST_STATE_RETRY;
        let mut waits = vec![wait.as_secs()];
        for _ in 0..9 {
            wait = longer_state_retry(wait);
            waits.push(wait.as_secs());
        }
        assert_eq!(
            waits,
            [30, 60, 120, 240, 480, 960, 1920, 3600, 3600, 3600],
            "(seconds between retries): expected 30 doubling to 3600"
        );
    }

    #[test]
    fn a_store_that_works_leaves_no_retry_deadline() {
        let mut fixture = Fixture::new();
        fixture.enforcer.reconcile();
        fixture.enforcer.note("test.value", HistoryKind::Applied, "a line that is saved");
        fixture.enforcer.trigger(&TriggerEvent::Resume);
        fixture.enforcer.trigger(&TriggerEvent::Timer);
        assert_eq!(
            fixture.enforcer.next_deadline(),
            None,
            "(deadline with nothing unread or unsaved): expected none"
        );
        assert_eq!(fixture.enforcer.store_error(), None);
    }

    /// Nothing sent a trigger that reads the file: the service was idle, as
    /// `applied` had no units and so no watch and no deadline.
    #[test]
    fn originals_held_at_start_are_read_again_at_the_retry_deadline_with_no_trigger() {
        let mut fixture = Fixture::new();
        let mut restarted = restarted_with_the_originals_held(&mut fixture, Fixture::entries());
        let start = fixture.fake.clock.monotonic();
        assert_eq!(
            deadline_in_secs(&restarted, start),
            Some(30),
            "(retry deadline while the originals are held): expected 30 seconds out"
        );
        fixture.store.make_unreadable(APPLIED_STATE_NAME, false);

        fixture.fake.clock.advance(Duration::from_secs(29));
        assert_eq!(
            restarted.time_until_deadline(),
            Some(Duration::from_secs(1)),
            "(time to the retry, 29 seconds in): expected one second left"
        );
        restarted.trigger(&TriggerEvent::Timer);
        assert_eq!(
            fixture.value(),
            Some(RegValue::from_dword(3)),
            "(value at a timer before the retry is due): expected no read yet"
        );

        fixture.fake.clock.advance(Duration::from_secs(1));
        assert_eq!(
            restarted.time_until_deadline(),
            Some(Duration::ZERO),
            "(time to the retry, 30 seconds in): expected it due"
        );
        restarted.trigger(&TriggerEvent::Timer);
        assert_eq!(
            fixture.value(),
            Some(RegValue::from_dword(1)),
            "(value after the retry read the originals): expected enforcement to resume"
        );
        assert_eq!(
            restarted.status()[0].state,
            ActionState::Compliant,
            "(entry state after the retry read the originals): expected the old failure gone"
        );
        assert_eq!(
            restarted.next_deadline(),
            None,
            "(deadline once the originals are read): expected none"
        );
        assert_eq!(restarted.store_error(), None);
    }

    #[test]
    fn a_retry_that_finds_the_originals_still_held_waits_twice_as_long_and_says_nothing_new() {
        let mut fixture = Fixture::new();
        let mut restarted = restarted_with_the_originals_held(&mut fixture, Fixture::entries());
        let lines = restarted.history(100).len();
        let mut waits = Vec::new();
        for _ in 0..9 {
            let now = fixture.fake.clock.monotonic();
            let wait = deadline_in_secs(&restarted, now).expect("a retry deadline while held");
            waits.push(wait);
            fixture.fake.clock.advance(Duration::from_secs(wait));
            restarted.trigger(&TriggerEvent::Timer);
        }
        assert_eq!(
            waits,
            [30, 60, 120, 240, 480, 960, 1920, 3600, 3600],
            "(seconds to each retry while held): expected 30 doubling to 3600"
        );
        assert_eq!(
            restarted.history(100).len(),
            lines,
            "(history lines after nine failed retries): expected no new line"
        );

        fixture.store.make_unreadable(APPLIED_STATE_NAME, false);
        fixture.fake.clock.advance(Duration::from_secs(3600));
        restarted.trigger(&TriggerEvent::Timer);
        assert_eq!(
            fixture.value(),
            Some(RegValue::from_dword(1)),
            "(value after the hour's retry read the originals): expected enforcement to resume"
        );
        assert_eq!(restarted.next_deadline(), None, "(deadline once read): expected none");
    }

    /// A save that fails leaves the unit unapplied; nothing else brings it back.
    #[test]
    fn a_unit_left_unapplied_for_want_of_a_save_is_tried_again_at_the_retry_deadline() {
        let mut fixture = Fixture::new();
        fixture.store.fail_saves(true);
        fixture.enforcer.reconcile();
        let start = fixture.fake.clock.monotonic();
        assert_eq!(
            deadline_in_secs(&fixture.enforcer, start),
            Some(30),
            "(retry deadline after a failed save): expected 30 seconds out"
        );

        fixture.store.fail_saves(false);
        fixture.fake.clock.advance(Duration::from_secs(30));
        fixture.enforcer.trigger(&TriggerEvent::Timer);

        assert_eq!(
            fixture.value(),
            Some(RegValue::from_dword(1)),
            "(value after the retry saved the original): expected it written"
        );
        assert_eq!(fixture.state(), ActionState::Compliant);
        assert_eq!(fixture.enforcer.next_deadline(), None, "(deadline once saved): expected none");
        assert_eq!(fixture.enforcer.store_error(), None);
    }

    #[test]
    fn a_history_that_could_not_be_saved_is_saved_at_the_retry_deadline() {
        let mut fixture = Fixture::new();
        fixture.enforcer.reconcile();
        fixture.store.fail_saves(true);
        fixture.enforcer.note("test.value", HistoryKind::Applied, "a line saved late");
        let start = fixture.fake.clock.monotonic();
        assert_eq!(
            deadline_in_secs(&fixture.enforcer, start),
            Some(30),
            "(retry deadline after a failed history save): expected 30 seconds out"
        );

        fixture.store.fail_saves(false);
        fixture.fake.clock.advance(Duration::from_secs(30));
        fixture.enforcer.trigger(&TriggerEvent::Timer);

        let stored = fixture.store.load(HISTORY_STATE_NAME).unwrap_or_default();
        assert!(
            stored.contains("a line saved late"),
            "(stored history after the retry): expected the line | received: {stored}"
        );
        assert_eq!(fixture.enforcer.next_deadline(), None, "(deadline once saved): expected none");
    }

    /// A wake and "Apply again" read the file again, as the sign-in does:
    /// the user has no reason to wait for the next deadline after either.
    #[test]
    fn a_wake_reads_the_originals_again() {
        let mut fixture = Fixture::new();
        let mut restarted = restarted_with_the_originals_held(&mut fixture, Fixture::entries());
        fixture.store.make_unreadable(APPLIED_STATE_NAME, false);

        restarted.trigger(&TriggerEvent::Resume);

        assert_eq!(
            fixture.value(),
            Some(RegValue::from_dword(1)),
            "(value after a wake): expected the originals read and the drift put back"
        );
        assert_eq!(restarted.next_deadline(), None, "(deadline once read): expected none");
    }

    #[test]
    fn apply_again_reads_the_originals_again() {
        let mut fixture = Fixture::new();
        let mut restarted = restarted_with_the_originals_held(&mut fixture, Fixture::entries());
        fixture.store.make_unreadable(APPLIED_STATE_NAME, false);

        restarted.trigger(&TriggerEvent::Reapply { id: "test.value".into() });

        assert_eq!(
            fixture.value(),
            Some(RegValue::from_dword(1)),
            "(value after Apply again): expected the originals read and the drift put back"
        );
        assert_eq!(restarted.next_deadline(), None, "(deadline once read): expected none");
    }

    /// A command with no check runs at every evaluation. The start's pass over
    /// the units a late read found and the event's own pass evaluated the
    /// same unit, so the command ran twice.
    #[test]
    fn a_unit_read_late_is_evaluated_once_by_the_event_that_read_it() {
        let events = [
            ("boot", TriggerEvent::Boot),
            ("sign-in", TriggerEvent::Logon { sid: ALICE.into() }),
            ("wake", TriggerEvent::Resume),
            ("apply again", TriggerEvent::Reapply { id: "custom.command".into() }),
        ];
        for (name, event) in events {
            let fake = FakeOs::default();
            let store = MemoryStateStore::default();
            let entries = vec![command_entry(vec![Trigger::Boot, Trigger::Logon, Trigger::Resume])];
            let enabled = ["custom.command".to_owned()];
            let mut first = enforcer_over(&fake, &store);
            first.configure(entries.clone(), enabled.clone());
            first.reconcile();
            store.make_unreadable(APPLIED_STATE_NAME, true);
            let mut restarted = enforcer_over(&fake, &store);
            restarted.configure(entries, enabled);
            store.make_unreadable(APPLIED_STATE_NAME, false);

            restarted.trigger(&event);

            assert_eq!(
                launched_programs(&fake),
                [APPLY_PROGRAM, APPLY_PROGRAM],
                "({name} that reads the originals): expected the command run once for the \
                 first apply and once for the event"
            );
        }
    }

    /// The service control said Alice's session ends while `applied.toml` was
    /// held; the session list still names her. The pass over what a late
    /// read found leaves her unit alone, as every other trigger does.
    #[test]
    fn units_read_late_of_a_user_who_is_signing_out_wait_for_their_next_sign_in() {
        let fake = FakeOs::default();
        fake.sessions.open(1, ALICE);
        let store = MemoryStateStore::default();
        let alice = Hive::User(ALICE.into());
        let mut entry = registry_entry("test.user", Scope::User, "Value", 1);
        entry.triggers = vec![vec![Trigger::Logon, Trigger::Change, Trigger::Interval(60)]];
        let entries = vec![entry];
        let mut first = enforcer_over(&fake, &store);
        first.configure(entries.clone(), ["test.user".to_owned()]);
        first.reconcile();
        let value = || fake.registry.value(&alice, KEY, "Value");
        assert_eq!(value(), Some(RegValue::from_dword(1)), "(setup): expected the unit applied");
        fake.registry.set_external(&alice, KEY, "Value", Some(RegValue::from_dword(3)));
        store.make_unreadable(APPLIED_STATE_NAME, true);
        let mut restarted = enforcer_over(&fake, &store);
        restarted.configure(entries, ["test.user".to_owned()]);
        restarted.trigger(&TriggerEvent::Boot);
        assert_eq!(restarted.session_ended(1), Some(ALICE.to_owned()));
        store.make_unreadable(APPLIED_STATE_NAME, false);

        restarted.reconcile();

        assert_eq!(
            value(),
            Some(RegValue::from_dword(3)),
            "(Alice's value after a late read, her session ending): expected it left alone"
        );
        assert_eq!(
            restarted.next_deadline(),
            None,
            "(deadline after a late read, her session ending): expected none"
        );
        // The unit keeps no interval of its own either: it is scheduled when
        // she signs in, like a unit whose user was out at the start.
        let key: UnitKey = ("test.user".into(), 0, Target::User(ALICE.into()));
        let scheduled = restarted.runtime.get(&key).and_then(|runtime| runtime.next_interval);
        assert_eq!(
            scheduled, None,
            "(Alice's interval after a late read, her session ending): expected none scheduled"
        );

        fake.sessions.close(1);
        fake.sessions.open(2, ALICE);
        restarted.trigger(&TriggerEvent::Logon { sid: ALICE.into() });
        assert_eq!(
            value(),
            Some(RegValue::from_dword(1)),
            "(Alice's value after she signs in again): expected it put back"
        );
        assert_eq!(
            restarted.next_deadline(),
            Some(fake.clock.monotonic() + Duration::from_secs(60)),
            "(deadline after she signs in again): expected her 60 s interval scheduled from now"
        );
    }

    /// The service replaced a damaged `applied.toml` at the first change and
    /// kept nothing of it, where a damaged profile is kept for the user.
    #[test]
    fn saved_originals_that_do_not_parse_are_kept_aside_before_they_are_replaced() {
        let fixture = Fixture::new();
        fixture.store.save(APPLIED_STATE_NAME, "unit = 7").unwrap();

        let mut restarted = fixture.restarted();
        restarted.configure(Fixture::entries(), ["test.value".to_owned()]);
        restarted.reconcile();

        assert_eq!(
            fixture.store.load(REJECTED_APPLIED_STATE_NAME).as_deref(),
            Some("unit = 7"),
            "(damaged applied.toml): expected a copy kept as {REJECTED_APPLIED_STATE_NAME}"
        );
        let said = details_of_kind(&restarted, HistoryKind::Failed);
        assert!(
            said.iter()
                .any(|line| line.starts_with("The saved original settings couldn't be read")
                    && line.contains(REJECTED_APPLIED_STATE_NAME)),
            "(history after a damaged applied.toml): expected a line naming the copy | received: {said:?}"
        );
        // With the file kept, the engine starts from nothing and goes on.
        assert_eq!(fixture.value(), Some(RegValue::from_dword(1)), "(entry): expected it applied");
        assert_eq!(restarted.store_error(), None);
        let mut again = fixture.restarted();
        again.configure(Fixture::entries(), []);
        again.reconcile();
        assert_eq!(
            fixture.value(),
            Some(RegValue::from_dword(7)),
            "(revert from the file written after the damaged one): expected the new original"
        );
    }

    /// A service started while `applied.toml` was held made its renames and
    /// forgets against nothing; the units read later kept the old IDs, which
    /// no longer name an entry, and were reverted.
    #[test]
    fn a_rename_asked_while_the_originals_were_unread_is_made_to_what_is_read_later() {
        let mut fixture = Fixture::new();
        fixture.enforcer.reconcile();
        fixture.store.make_unreadable(APPLIED_STATE_NAME, true);

        let mut restarted = fixture.restarted();
        restarted.rename_entry("test.value", "test.renamed");
        let renamed = vec![registry_entry("test.renamed", Scope::Machine, "Value", 1)];
        restarted.configure(renamed, ["test.renamed".to_owned()]);
        restarted.reconcile();
        fixture.store.make_unreadable(APPLIED_STATE_NAME, false);
        restarted.reconcile();

        assert_eq!(
            fixture.value(),
            Some(RegValue::from_dword(1)),
            "(value after the renamed unit is read): expected it left applied"
        );
        assert_eq!(
            unit_entries_of(&restarted),
            ["test.renamed"],
            "(units after the late read): expected the unit under its new ID"
        );
        assert!(
            !kinds_of(&restarted).contains(&HistoryKind::Reverted),
            "(history after the late read): expected nothing reverted | received: {:?}",
            kinds_of(&restarted)
        );
    }

    #[test]
    fn a_forget_asked_while_the_originals_were_unread_is_made_to_what_is_read_later() {
        let mut fixture = Fixture::new();
        fixture.enforcer.reconcile();
        fixture.store.make_unreadable(APPLIED_STATE_NAME, true);

        let mut restarted = fixture.restarted();
        restarted.forget_entry("test.value");
        restarted.configure(Vec::new(), Vec::new());
        restarted.reconcile();
        fixture.store.make_unreadable(APPLIED_STATE_NAME, false);
        restarted.reconcile();

        assert_eq!(
            fixture.value(),
            Some(RegValue::from_dword(1)),
            "(value after the forgotten unit is read): expected it left as it is"
        );
        assert!(
            restarted.applied.is_empty(),
            "(units after the late read): expected the forgotten one gone | received: {:?}",
            restarted.applied
        );
        assert_eq!(
            restarted.store_error(),
            None,
            "(store after the late read): expected the forget saved"
        );
        assert_eq!(
            fixture.store.load(APPLIED_STATE_NAME).as_deref(),
            Some("unit = []\n"),
            "(stored units after the late read): expected none"
        );
    }

    /// The copy was made from the lossy text of the file, so what isn't UTF-8
    /// (the file Windows PowerShell 5.1 writes with `>` is UTF-16) lost its
    /// bytes in it.
    #[test]
    fn a_damaged_file_that_is_not_utf8_is_kept_byte_for_byte() {
        let fixture = Fixture::new();
        let mut utf16 = vec![0xFF, 0xFE];
        utf16.extend("unit = []\n".encode_utf16().flat_map(u16::to_le_bytes));
        fixture.store.save_bytes(APPLIED_STATE_NAME, &utf16);

        let _restarted = fixture.restarted();
        assert_eq!(
            fixture.store.bytes(REJECTED_APPLIED_STATE_NAME),
            Some(utf16),
            "(damaged UTF-16 applied.toml): expected the copy to hold the file's bytes"
        );
    }

    /// A second damaged file replaced the copy of the first, which held the
    /// originals of settings that are still tweaked.
    #[test]
    fn a_second_damaged_file_is_kept_beside_the_first_not_over_it() {
        let fixture = Fixture::new();
        fixture.store.save(APPLIED_STATE_NAME, "unit = 7").unwrap();
        let mut first = fixture.restarted();
        first.configure(Fixture::entries(), ["test.value".to_owned()]);
        first.reconcile();

        // The file the engine wrote since is damaged in its turn.
        fixture.store.save(APPLIED_STATE_NAME, "unit = 8").unwrap();
        let second = fixture.restarted();

        assert_eq!(
            fixture.store.load(REJECTED_APPLIED_STATE_NAME).as_deref(),
            Some("unit = 7"),
            "(first copy after a second damaged start): expected it kept"
        );
        assert_eq!(
            fixture.store.load("applied.rejected.2.toml").as_deref(),
            Some("unit = 8"),
            "(second copy): expected the second damaged file under its own name"
        );
        let said = details_of_kind(&second, HistoryKind::Failed);
        assert!(
            said.iter().any(|line| line.contains("kept as applied.rejected.2.toml")),
            "(history after a second damaged start): expected the line to name the copy | received: {said:?}"
        );

        // The moved file isn't met again: another start makes no third copy.
        let _third = fixture.restarted();
        assert_eq!(fixture.store.load("applied.rejected.3.toml"), None, "(third copy)");
    }

    #[test]
    fn a_damaged_file_is_left_alone_when_every_name_for_a_copy_is_taken() {
        let fixture = Fixture::new();
        fixture.store.save(REJECTED_APPLIED_STATE_NAME, "kept 1").unwrap();
        for number in 2..=KEPT_DAMAGED_COPIES {
            fixture.store.save(&format!("applied.rejected.{number}.toml"), "kept").unwrap();
        }
        fixture.store.save(APPLIED_STATE_NAME, "unit = 7").unwrap();

        let mut restarted = fixture.restarted();
        restarted.configure(Fixture::entries(), ["test.value".to_owned()]);
        restarted.reconcile();

        assert_eq!(
            fixture.store.load(APPLIED_STATE_NAME).as_deref(),
            Some("unit = 7"),
            "(damaged applied.toml with every copy name taken): expected it untouched"
        );
        assert_eq!(
            fixture.value(),
            Some(RegValue::from_dword(7)),
            "(value): expected nothing written"
        );
        let said = details_of_kind(&restarted, HistoryKind::Failed);
        assert!(
            said.iter().any(|line| line.contains("9 copies are kept already")),
            "(history): expected the reason | received: {said:?}"
        );
    }

    #[test]
    fn saved_originals_that_do_not_parse_and_cannot_be_kept_are_not_replaced() {
        let fixture = Fixture::new();
        fixture.store.save(APPLIED_STATE_NAME, "unit = 7").unwrap();

        // The file can't be kept aside, though the store saves: it stays where
        // it is, and nothing is applied, as when it can't be read. Only the
        // refusal to write over it stops the unit's save from replacing it.
        fixture.store.fail_keep_aside(true);
        let mut restarted = fixture.restarted();
        restarted.configure(Fixture::entries(), ["test.value".to_owned()]);
        restarted.reconcile();
        assert_eq!(
            fixture.value(),
            Some(RegValue::from_dword(7)),
            "(value): expected nothing written"
        );
        fixture.store.fail_keep_aside(false);
        assert_eq!(
            fixture.store.load(APPLIED_STATE_NAME).as_deref(),
            Some("unit = 7"),
            "(damaged applied.toml with no copy kept): expected it untouched"
        );
        assert_eq!(fixture.store.load(REJECTED_APPLIED_STATE_NAME), None);
        let said = details_of_kind(&restarted, HistoryKind::Failed);
        assert!(
            said.iter().any(|line| line.contains("a copy couldn't be kept")),
            "(history): expected a line saying no copy could be kept | received: {said:?}"
        );

        // The store works again: the copy is kept and the entry applied.
        assert!(restarted.reconcile(), "(reconcile once a copy can be kept): expected a change");
        assert_eq!(
            fixture.store.load(REJECTED_APPLIED_STATE_NAME).as_deref(),
            Some("unit = 7"),
            "(damaged applied.toml, store working): expected the copy kept"
        );
        assert_eq!(fixture.value(), Some(RegValue::from_dword(1)), "(entry): expected it applied");
    }

    /// The detail of each line of the stored history, oldest first.
    fn stored_history_details(store: &MemoryStateStore) -> Vec<String> {
        let text = store.load(HISTORY_STATE_NAME).unwrap_or_default();
        let file: HistoryFile = toml::from_str(&text).unwrap_or_else(|error| {
            panic!("(history.toml): expected a stored history | received: {error}: {text}")
        });
        file.events.into_iter().map(|event| event.text()).collect()
    }

    /// The detail of each line `enforcer` shows, oldest first.
    fn shown_history_details(enforcer: &Enforcer) -> Vec<String> {
        enforcer.history(100).into_iter().rev().map(|event| event.text()).collect()
    }

    /// A start while another program held `history.toml` open read it as
    /// empty, and the first line recorded replaced the file: every older line
    /// was gone.
    #[test]
    fn a_history_that_cannot_be_read_is_not_replaced_and_gets_the_new_lines_after_its_own() {
        let mut fixture = Fixture::new();
        fixture.enforcer.note("test.old", HistoryKind::Applied, "an old line");
        assert_eq!(
            stored_history_details(&fixture.store),
            ["an old line"],
            "(history.toml after a line): expected it saved with that line"
        );
        let stored = fixture.store.bytes(HISTORY_STATE_NAME);
        fixture.store.make_unreadable(HISTORY_STATE_NAME, true);

        let mut restarted = fixture.restarted();
        restarted.note("test.new", HistoryKind::Applied, "a new line");
        let start = fixture.fake.clock.monotonic();

        assert_eq!(
            fixture.store.bytes(HISTORY_STATE_NAME),
            stored,
            "(history.toml while it can't be read): expected it untouched"
        );
        assert!(
            restarted
                .store_error()
                .is_some_and(|error| error.contains("history.toml couldn't be read")),
            "(store error while the history can't be read): expected the reason | received: {:?}",
            restarted.store_error()
        );
        assert_eq!(
            deadline_in_secs(&restarted, start),
            Some(30),
            "(retry deadline while the history can't be read): expected 30 seconds out"
        );
        let shown = shown_history_details(&restarted);
        assert!(
            shown.len() == 2
                && shown[0].starts_with("The saved history couldn't be read")
                && shown[1] == "a new line",
            "(history shown while the file can't be read): expected why, then the new line | received: {shown:?}"
        );

        fixture.store.make_unreadable(HISTORY_STATE_NAME, false);
        fixture.fake.clock.advance(Duration::from_secs(30));
        restarted.trigger(&TriggerEvent::Timer);

        let saved = stored_history_details(&fixture.store);
        assert!(
            saved.len() == 3
                && saved[0] == "an old line"
                && saved[1].starts_with("The saved history couldn't be read")
                && saved[2] == "a new line",
            "(history.toml once it can be read): expected the old line, then the new ones | received: {saved:?}"
        );
        assert_eq!(restarted.store_error(), None, "(store error once the history is read)");
        assert_eq!(restarted.next_deadline(), None, "(deadline once saved): expected none");
    }

    /// The lines the file held and the ones recorded meanwhile share one cap.
    #[test]
    fn the_lines_of_a_history_read_late_and_the_new_ones_are_capped_together() {
        let fake = FakeOs::default();
        let store = MemoryStateStore::default();
        let capped = || {
            let config = EnforcerConfig { history_cap: 3, ..EnforcerConfig::default() };
            Enforcer::new(fake.os(), Box::new(store.clone()), config)
        };
        let mut first = capped();
        for line in ["old 1", "old 2", "old 3"] {
            first.note("test", HistoryKind::Applied, line);
        }
        store.make_unreadable(HISTORY_STATE_NAME, true);
        let mut restarted = capped();
        restarted.note("test", HistoryKind::Applied, "new 1");
        store.make_unreadable(HISTORY_STATE_NAME, false);

        restarted.reconcile();

        let saved = stored_history_details(&store);
        assert!(
            saved.len() == 3
                && saved[0] == "old 3"
                && saved[1].starts_with("The saved history couldn't be read")
                && saved[2] == "new 1",
            "(history.toml after a late read, cap 3): expected the newest three of the old and the new lines | received: {saved:?}"
        );
    }

    /// The service replaced a damaged `history.toml` at the first line and
    /// kept nothing of it, where a damaged profile is kept for the user.
    #[test]
    fn a_damaged_history_is_kept_byte_for_byte_and_an_earlier_copy_is_not_replaced() {
        let fixture = Fixture::new();
        let mut utf16 = vec![0xFF, 0xFE];
        utf16.extend("event = []\n".encode_utf16().flat_map(u16::to_le_bytes));
        fixture.store.save_bytes(HISTORY_STATE_NAME, &utf16);

        let mut first = fixture.restarted();
        first.note("test.first", HistoryKind::Applied, "after the first damage");
        assert_eq!(
            fixture.store.bytes(REJECTED_HISTORY_STATE_NAME),
            Some(utf16.clone()),
            "(damaged UTF-16 history.toml): expected the copy to hold the file's bytes"
        );
        let said = details_of_kind(&first, HistoryKind::Failed);
        assert!(
            said.iter().any(|line| line.starts_with("The saved history couldn't be read")
                && line.contains("kept as history.rejected.toml")),
            "(history after a damaged history.toml): expected a line naming the copy | received: {said:?}"
        );
        assert_eq!(
            stored_history_details(&fixture.store).last().map(String::as_str),
            Some("after the first damage"),
            "(history.toml after the damaged one): expected the new file to carry on"
        );

        // The file the service wrote since is damaged in its turn.
        fixture.store.save_bytes(HISTORY_STATE_NAME, b"event = 7");
        let _second = fixture.restarted();
        assert_eq!(
            fixture.store.bytes(REJECTED_HISTORY_STATE_NAME),
            Some(utf16),
            "(first copy after a second damaged start): expected it kept"
        );
        assert_eq!(
            fixture.store.bytes("history.rejected.2.toml"),
            Some(b"event = 7".to_vec()),
            "(second copy): expected the second damaged file under its own name"
        );
    }

    #[test]
    fn a_damaged_history_that_cannot_be_kept_is_not_replaced_until_it_can_be() {
        let fixture = Fixture::new();
        fixture.store.save_bytes(HISTORY_STATE_NAME, b"event = 7");
        fixture.store.fail_keep_aside(true);

        let mut restarted = fixture.restarted();
        restarted.note("test.new", HistoryKind::Applied, "a new line");

        assert_eq!(
            fixture.store.bytes(HISTORY_STATE_NAME),
            Some(b"event = 7".to_vec()),
            "(damaged history.toml with no copy kept): expected it untouched"
        );
        assert_eq!(fixture.store.bytes(REJECTED_HISTORY_STATE_NAME), None);
        let said = details_of_kind(&restarted, HistoryKind::Failed);
        assert!(
            said.iter().any(|line| line.contains("a copy couldn't be kept")),
            "(history): expected a line saying no copy could be kept | received: {said:?}"
        );

        // The store works again: the copy is kept and the lines are saved.
        fixture.store.fail_keep_aside(false);
        fixture.fake.clock.advance(Duration::from_secs(30));
        restarted.trigger(&TriggerEvent::Timer);
        assert_eq!(
            fixture.store.bytes(REJECTED_HISTORY_STATE_NAME),
            Some(b"event = 7".to_vec()),
            "(damaged history.toml, store working): expected the copy kept"
        );
        let saved = stored_history_details(&fixture.store);
        assert!(
            saved.iter().any(|line| line == "a new line"),
            "(history.toml once the copy is kept): expected the new line | received: {saved:?}"
        );
    }

    /// The lines in memory are only part of the history, so a clear would
    /// leave the rest to come back with the next read.
    #[test]
    fn a_history_that_cannot_be_read_is_not_cleared() {
        let mut fixture = Fixture::new();
        fixture.enforcer.note("test.old", HistoryKind::Applied, "an old line");
        fixture.store.make_unreadable(HISTORY_STATE_NAME, true);
        let mut restarted = fixture.restarted();

        let refused = restarted.clear_history();
        assert!(
            refused
                .as_ref()
                .is_err_and(|message| message.contains("history.toml couldn't be read")),
            "(clear while the history can't be read): expected a refusal with the reason | received: {refused:?}"
        );
        assert!(
            !shown_history_details(&restarted).is_empty(),
            "(history after a refused clear): expected the lines kept"
        );

        fixture.store.make_unreadable(HISTORY_STATE_NAME, false);
        restarted.reconcile();
        assert_eq!(restarted.clear_history(), Ok(()), "(clear once the history is read)");
        assert_eq!(
            shown_history_details(&restarted),
            Vec::<String>::new(),
            "(history after a clear once it is read): expected no lines"
        );
    }

    /// A profile that couldn't be read stood in as one with nothing enabled,
    /// and the start reverted every applied unit.
    #[test]
    fn nothing_is_reverted_while_what_is_wanted_is_unread_and_drift_is_still_put_back() {
        let mut fixture = Fixture::new();
        fixture.enforcer.reconcile();
        fixture.set_external_value(3);

        let mut restarted = fixture.restarted();
        restarted.set_wanted_unread(Some("profile.toml couldn't be read".into()));
        restarted.configure(Fixture::entries(), []);
        restarted.trigger(&TriggerEvent::Boot);
        restarted.reconcile();

        assert_eq!(
            fixture.value(),
            Some(RegValue::from_dword(1)),
            "(value while what is wanted is unread): expected the drift put back, not the original"
        );
        assert_eq!(
            unit_entries_of(&restarted),
            ["test.value"],
            "(units while what is wanted is unread): expected the unit kept"
        );
        assert!(
            !kinds_of(&restarted).contains(&HistoryKind::Reverted),
            "(history while what is wanted is unread): expected nothing reverted | received: {:?}",
            kinds_of(&restarted)
        );

        // Known to be nothing: the same configuration now reverts.
        restarted.set_wanted_unread(None);
        restarted.reconcile();
        assert_eq!(
            fixture.value(),
            Some(RegValue::from_dword(7)),
            "(value once what is wanted is known to be nothing): expected the original back"
        );
    }

    #[test]
    fn nothing_new_is_applied_while_what_is_wanted_is_unread() {
        let mut fixture = Fixture::new();
        fixture.enforcer.set_wanted_unread(Some("profile.toml couldn't be read".into()));

        assert!(!fixture.enforcer.reconcile(), "(reconcile while what is wanted is unread)");
        assert_eq!(
            fixture.value(),
            Some(RegValue::from_dword(7)),
            "(value): expected nothing written"
        );
        assert!(unit_entries_of(&fixture.enforcer).is_empty(), "(units): expected none");

        fixture.enforcer.set_wanted_unread(None);
        fixture.enforcer.reconcile();
        assert_eq!(fixture.value(), Some(RegValue::from_dword(1)), "(value once it is known)");
    }

    #[test]
    fn unread_wanted_keeps_the_retry_deadline_and_the_events_that_retry() {
        let mut fixture = Fixture::new();
        let start = fixture.fake.clock.monotonic();
        let change = TriggerEvent::Change(WatchSpec {
            hive: Hive::Machine,
            key: KEY.into(),
            subtree: false,
        });
        let events = [
            ("start", TriggerEvent::Boot),
            ("sign-in", TriggerEvent::Logon { sid: ALICE.into() }),
            ("wake", TriggerEvent::Resume),
            ("apply again", TriggerEvent::Reapply { id: "test.value".into() }),
        ];
        assert!(
            !fixture.enforcer.retries_state_on(&TriggerEvent::Boot),
            "(start with nothing owed): expected no retry"
        );
        assert_eq!(fixture.enforcer.next_deadline(), None, "(deadline with nothing owed)");

        fixture.enforcer.set_wanted_unread(Some("profile.toml couldn't be read".into()));

        assert_eq!(
            deadline_in_secs(&fixture.enforcer, start),
            Some(30),
            "(retry deadline once what is wanted is unread): expected 30 seconds out"
        );
        for (name, event) in &events {
            assert!(
                fixture.enforcer.retries_state_on(event),
                "(a {name} while what is wanted is unread): expected a retry"
            );
        }
        assert!(
            !fixture.enforcer.retries_state_on(&change),
            "(a registry change while what is wanted is unread): expected no retry"
        );
        assert!(
            !fixture.enforcer.retries_state_on(&TriggerEvent::Timer),
            "(a timer before the deadline): expected no retry"
        );
        fixture.fake.clock.advance(Duration::from_secs(30));
        assert!(
            fixture.enforcer.retries_state_on(&TriggerEvent::Timer),
            "(a timer at the deadline): expected a retry"
        );

        fixture.enforcer.set_wanted_unread(None);
        assert_eq!(fixture.enforcer.next_deadline(), None, "(deadline once it is known)");
        assert!(!fixture.enforcer.retries_state_on(&TriggerEvent::Resume), "(wake once known)");
    }

    #[test]
    fn combined_state_is_the_most_severe_part() {
        let failed = ActionState::Failed { error: Failure::Stated("x".into()) };
        let not_applicable = ActionState::NotApplicable { reason: Inapplicable::NoPlanHasSetting };
        assert_eq!(combine([].iter()), ActionState::Unknown);
        assert_eq!(
            combine([ActionState::Compliant, not_applicable.clone()].iter()),
            ActionState::Compliant,
            "a part with nothing to do does not hide a compliant one"
        );
        assert_eq!(
            combine([ActionState::Compliant, ActionState::Different].iter()),
            ActionState::Different
        );
        assert_eq!(
            combine([ActionState::Different, failed.clone(), ActionState::Compliant].iter()),
            failed
        );
        assert_eq!(combine([not_applicable.clone()].iter()), not_applicable);
    }

    /// The fixture's key with two entries on `Value`: `first` wants 1 and
    /// `second` wants 2, both turned on, where the system holds 7.
    fn fixture_with_two_entries_on_one_value() -> Fixture {
        let mut fixture = Fixture::new();
        let entries = vec![
            registry_entry("first", Scope::Machine, "Value", 1),
            registry_entry("second", Scope::Machine, "Value", 2),
        ];
        fixture.enforcer.configure(entries, ["first".to_owned(), "second".to_owned()]);
        fixture
    }

    /// `second` refused for clashing with `first`, as the service says it.
    fn second_is_refused() -> HashMap<String, Refusal> {
        let refusal = Refusal { reason: clash_with("first"), target: format!(r"HKLM\{KEY}\Value") };
        HashMap::from([("second".to_owned(), refusal)])
    }

    /// Regression test for #283: with the later entry refused, the first one
    /// is applied and kept, and the two never trade the value.
    #[test]
    fn a_refused_entry_does_not_fight_the_one_it_clashes_with() {
        let mut fixture = fixture_with_two_entries_on_one_value();
        fixture.enforcer.set_refused(second_is_refused());
        fixture.enforcer.reconcile();
        let delivered = fixture.pump_changes();

        assert_eq!(
            fixture.value(),
            Some(RegValue::from_dword(1)),
            "(value after both are turned on): expected the first entry's data"
        );
        assert_eq!(
            fixture.kinds(),
            [HistoryKind::Failed, HistoryKind::Applied],
            "(history, {delivered} notifications delivered): expected the refusal told once and the first applied, with no restore or contest"
        );
        let states: Vec<ActionState> =
            fixture.enforcer.status().into_iter().map(|status| status.state).collect();
        let reason = clash_with("first");
        assert_eq!(
            states,
            [ActionState::Compliant, ActionState::Failed { error: reason }],
            "(entry states): expected the first Compliant and the second Failed with the reason"
        );
        assert!(fixture.enforcer.status()[1].enabled, "(second): expected it still turned on");
    }

    #[test]
    fn a_refusal_names_the_value_in_the_history_and_is_told_once() {
        let mut fixture = fixture_with_two_entries_on_one_value();
        fixture.enforcer.set_refused(second_is_refused());
        fixture.enforcer.set_refused(second_is_refused());
        let lines = details_of_kind(&fixture.enforcer, HistoryKind::Failed);
        assert_eq!(
            lines,
            [format!(r"HKLM\{KEY}\Value: {}", clash_with("first"))],
            "(Failed lines after the same refusal twice): expected one, naming the value"
        );
    }

    /// Review of #333: a stored pair is refused again at every start, which
    /// started with nothing refused and added a line to history.toml each time.
    #[test]
    fn a_refusal_already_in_the_history_is_not_told_again_after_a_restart() {
        let mut fixture = fixture_with_two_entries_on_one_value();
        fixture.enforcer.set_refused(second_is_refused());
        fixture.enforcer.reconcile();

        let mut restarted = fixture.restarted();
        restarted.set_refused(second_is_refused());
        assert_eq!(
            details_of_kind(&restarted, HistoryKind::Failed).len(),
            1,
            "(Failed lines after a start with the same refusal): expected the one from before"
        );

        let mut other_reason = second_is_refused();
        if let Some(refusal) = other_reason.get_mut("second") {
            refusal.reason = clash_with("third");
        }
        restarted.set_refused(other_reason);
        assert_eq!(
            details_of_kind(&restarted, HistoryKind::Failed).len(),
            2,
            "(Failed lines after the refusal names another entry): expected a new line"
        );
    }

    #[test]
    fn entries_are_listed_in_the_order_their_first_unit_was_applied() {
        let mut fixture = fixture_with_two_entries_on_one_value();
        assert_eq!(fixture.enforcer.applied_order(), Vec::<String>::new(), "(nothing applied)");
        // `second` alone first, then `first` on top of it.
        let entries = vec![
            registry_entry("first", Scope::Machine, "Value", 1),
            registry_entry("second", Scope::Machine, "Value", 2),
        ];
        fixture.enforcer.configure(entries.clone(), ["second".to_owned()]);
        fixture.enforcer.reconcile();
        fixture.enforcer.configure(entries, ["second".to_owned(), "first".to_owned()]);
        fixture.enforcer.reconcile();
        assert_eq!(
            fixture.enforcer.applied_order(),
            ["second", "first"],
            "(second applied before first, configured in the other order)"
        );
    }

    /// An entry applied before the clash was known is put back, with the
    /// first entry's value in place.
    #[test]
    fn refusing_an_applied_entry_puts_its_change_back() {
        let mut fixture = fixture_with_two_entries_on_one_value();
        fixture.enforcer.reconcile();
        assert_eq!(
            fixture.value(),
            Some(RegValue::from_dword(2)),
            "(both applied, no refusal): expected the later write to hold"
        );

        fixture.enforcer.set_refused(second_is_refused());
        fixture.enforcer.reconcile();
        fixture.pump_changes();

        assert_eq!(
            fixture.value(),
            Some(RegValue::from_dword(1)),
            "(second refused after it was applied): expected the first entry's data back"
        );
        assert_eq!(
            fixture.kinds(),
            [
                HistoryKind::Applied,
                HistoryKind::Applied,
                HistoryKind::Failed,
                HistoryKind::Reverted
            ],
            "(history): expected the second reverted once, with no restore after"
        );
        assert_eq!(unit_entries_of(&fixture.enforcer), ["first"], "(applied units)");
    }

    #[test]
    fn lifting_the_refusal_lets_the_entry_apply() {
        let mut fixture = fixture_with_two_entries_on_one_value();
        fixture.enforcer.set_refused(second_is_refused());
        fixture.enforcer.reconcile();
        fixture.enforcer.set_refused(HashMap::new());
        fixture.enforcer.reconcile();
        assert_eq!(unit_entries_of(&fixture.enforcer), ["first", "second"]);
    }

    /// `id` refused for clashing with another entry, as the service says it.
    fn refusing(id: &str) -> HashMap<String, Refusal> {
        let refusal = Refusal {
            reason: clash_with(&format!("{id}-other")),
            target: format!(r"HKLM\{KEY}\Value"),
        };
        HashMap::from([(id.to_owned(), refusal)])
    }

    /// The history says nothing of a fight: no restore, no contest.
    fn assert_no_fight(enforcer: &Enforcer, label: &str) {
        let kinds = kinds_of(enforcer);
        assert!(
            !kinds
                .iter()
                .any(|kind| matches!(kind, HistoryKind::Restored | HistoryKind::Contested)),
            "({label}): expected no Restored or Contested line | received: {kinds:?}"
        );
    }

    /// An entry `id` with one action per `(name, value)`, in this order.
    fn entry_setting(id: &str, values: &[(&str, u32)]) -> Entry {
        let actions: Vec<Action> = values
            .iter()
            .flat_map(|(name, value)| registry_entry(id, Scope::Machine, name, *value).actions)
            .collect();
        let triggers = actions.iter().map(Action::default_triggers).collect();
        Entry { id: id.into(), actions, triggers, audit: false, not_applicable: None }
    }

    /// Review of #333: the service started while `applied.toml` was held, so
    /// the refusal was ranked by the profile's order, and the late read
    /// reverted the entry applied first with the original saved in it.
    /// Writing that 7 over the tweak's 1, with the tweak's own snapshot at 9,
    /// lost the original for good.
    #[test]
    fn a_refused_entry_found_by_a_late_read_hands_its_original_to_the_one_that_stays() {
        let mut fixture = Fixture::new();
        let custom = registry_entry("custom", Scope::Machine, "Value", 9);
        let tweak = registry_entry("tweak", Scope::Machine, "Value", 1);
        // Before the clash was refused: the custom action first, then the tweak.
        let before = vec![custom.clone(), tweak.clone()];
        fixture.enforcer.configure(before, ["custom".to_owned(), "tweak".to_owned()]);
        fixture.enforcer.reconcile();
        assert_eq!(fixture.value(), Some(RegValue::from_dword(1)), "(both applied, tweak last)");

        fixture.store.make_unreadable(APPLIED_STATE_NAME, true);
        let mut restarted = fixture.restarted();
        // The profile lists the tweak first, so it is the one kept.
        let profile_order = vec![tweak, custom];
        let enabled = ["custom".to_owned(), "tweak".to_owned()];
        restarted.configure(profile_order.clone(), enabled);
        restarted.set_refused(refusing("custom"));
        restarted.trigger(&TriggerEvent::Boot);
        fixture.store.make_unreadable(APPLIED_STATE_NAME, false);
        let writes = fixture.fake.registry.engine_writes();
        restarted.reconcile();

        assert_eq!(
            fixture.value(),
            Some(RegValue::from_dword(1)),
            "(value after the late read): expected the tweak's data, not the custom action's saved 7"
        );
        assert_eq!(
            fixture.fake.registry.engine_writes(),
            writes,
            "(writes at the late read): expected none, the tweak already holds its data"
        );
        assert_no_fight(&restarted, "history after the late read");
        assert_eq!(unit_entries_of(&restarted), ["tweak"], "(units after the late read)");

        restarted.configure(profile_order, []);
        restarted.reconcile();
        assert_eq!(
            fixture.value(),
            Some(RegValue::from_dword(7)),
            "(value with everything off): expected the original from before either entry"
        );
    }

    /// Review of #333: an entry with two actions ranks by its first unit, so
    /// the entry that was refused could be the one applied between its
    /// units.
    #[test]
    fn a_refused_entry_applied_between_the_units_of_the_one_that_stays_loses_no_original() {
        let fixture = Fixture::new();
        fixture.fake.registry.set_external(&Hive::Machine, KEY, "X", Some(RegValue::from_dword(7)));
        fixture.fake.registry.set_external(&Hive::Machine, KEY, "Y", Some(RegValue::from_dword(7)));
        let mut enforcer = fixture.restarted();
        let only_x = entry_setting("a", &[("X", 1)]);
        let b = entry_setting("b", &[("Y", 2)]);
        // A on X, then B on Y, then A grows an action on Y.
        enforcer.configure(vec![only_x, b.clone()], ["a".to_owned(), "b".to_owned()]);
        enforcer.reconcile();
        let a = entry_setting("a", &[("X", 1), ("Y", 1)]);
        enforcer.configure(vec![a.clone(), b.clone()], ["a".to_owned(), "b".to_owned()]);
        enforcer.reconcile();
        let read = |name: &str| fixture.fake.registry.value(&Hive::Machine, KEY, name);
        assert_eq!(read("Y"), Some(RegValue::from_dword(1)), "(Y with A's second action applied)");

        let refused = HashMap::from([(
            "b".to_owned(),
            Refusal { reason: clash_with("a"), target: format!(r"HKLM\{KEY}\Y") },
        )]);
        enforcer.set_refused(refused);
        enforcer.reconcile();
        assert_eq!(
            read("Y"),
            Some(RegValue::from_dword(1)),
            "(Y after B was refused): expected A's data, not B's saved 7"
        );
        assert_no_fight(&enforcer, "history after B was refused");

        enforcer.configure(vec![a, b], []);
        enforcer.reconcile();
        assert_eq!(read("X"), Some(RegValue::from_dword(7)), "(X with everything off)");
        assert_eq!(
            read("Y"),
            Some(RegValue::from_dword(7)),
            "(Y with everything off): expected the original from before B, not B's value"
        );
    }

    /// Review of #333: per-user units are ranked per user, so one entry can be
    /// first for Alice and second for Bob, and no single ranking suits both.
    #[test]
    fn a_refused_entry_that_came_first_for_one_user_and_second_for_another_loses_no_original() {
        let fake = FakeOs::default();
        let alice = Hive::User(ALICE.into());
        let bob = Hive::User(BOB.into());
        for hive in [&alice, &bob] {
            fake.registry.set_external(hive, KEY, "Value", Some(RegValue::from_dword(7)));
        }
        let mut enforcer = fresh_enforcer(&fake);
        let entries = vec![
            registry_entry("a", Scope::User, "Value", 1),
            registry_entry("b", Scope::User, "Value", 2),
        ];
        let both = ["a".to_owned(), "b".to_owned()];
        // Alice meets A first. Bob signs in with only B on, so he meets B
        // first, and A reaches his hive after it.
        fake.sessions.set(&[ALICE]);
        enforcer.configure(entries.clone(), ["a".to_owned()]);
        enforcer.reconcile();
        fake.sessions.set(&[BOB]);
        enforcer.configure(entries.clone(), ["b".to_owned()]);
        enforcer.reconcile();
        fake.sessions.set(&[ALICE, BOB]);
        enforcer.configure(entries.clone(), both);
        enforcer.reconcile();
        let read = |hive: &Hive| fake.registry.value(hive, KEY, "Value");
        assert_eq!(read(&alice), Some(RegValue::from_dword(2)), "(Alice with both applied)");
        assert_eq!(read(&bob), Some(RegValue::from_dword(1)), "(Bob with both applied)");

        let refused = HashMap::from([(
            "b".to_owned(),
            Refusal { reason: clash_with("a"), target: format!(r"HKCU\{KEY}\Value") },
        )]);
        enforcer.set_refused(refused);
        enforcer.reconcile();
        for (who, hive) in [("Alice", &alice), ("Bob", &bob)] {
            assert_eq!(
                read(hive),
                Some(RegValue::from_dword(1)),
                "({who} after B was refused): expected A's data, not B's saved value"
            );
        }
        assert_no_fight(&enforcer, "history after B was refused");

        enforcer.configure(entries, []);
        enforcer.reconcile();
        for (who, hive) in [("Alice", &alice), ("Bob", &bob)] {
            assert_eq!(
                read(hive),
                Some(RegValue::from_dword(7)),
                "({who} with everything off): expected the original from before either entry"
            );
        }
    }

    /// Review of #333: three entries applied in a chain, the one in the middle
    /// refused: its revert wrote the first one's value over the last one's.
    #[test]
    fn a_refused_entry_in_the_middle_of_a_chain_leaves_the_last_with_the_first_ones_value_to_restore()
     {
        let mut fixture = Fixture::new();
        let entries = vec![
            registry_entry("a", Scope::Machine, "Value", 1),
            registry_entry("b", Scope::Machine, "Value", 2),
            registry_entry("c", Scope::Machine, "Value", 1),
        ];
        let all = ["a".to_owned(), "b".to_owned(), "c".to_owned()];
        fixture.enforcer.configure(entries.clone(), all);
        fixture.enforcer.reconcile();
        assert_eq!(fixture.value(), Some(RegValue::from_dword(1)), "(chain applied, C last)");

        fixture.enforcer.set_refused(refusing("b"));
        fixture.enforcer.reconcile();
        fixture.pump_changes();
        assert_eq!(
            fixture.value(),
            Some(RegValue::from_dword(1)),
            "(value after B was refused): expected the data A and C agree on"
        );
        assert_no_fight(&fixture.enforcer, "history after B was refused");
        assert_eq!(unit_entries_of(&fixture.enforcer), ["a", "c"], "(units after B was refused)");

        // C off alone gives A's data back, not B's.
        fixture.enforcer.configure(entries.clone(), ["a".to_owned(), "b".to_owned()]);
        fixture.enforcer.reconcile();
        assert_eq!(
            fixture.value(),
            Some(RegValue::from_dword(1)),
            "(value with only C off): expected A's data, which is still wanted"
        );
        fixture.enforcer.configure(entries, []);
        fixture.enforcer.reconcile();
        assert_eq!(
            fixture.value(),
            Some(RegValue::from_dword(7)),
            "(value with everything off): expected the original from before A"
        );
    }

    /// A power entry `id` setting the fixture's setting to `ac` and `dc`, in
    /// every plan.
    fn power_entry_setting(id: &str, ac: Option<u32>, dc: Option<u32>) -> Entry {
        let action = Action::Power(PowerAction {
            subgroup: SUBGROUP.into(),
            setting: SETTING.into(),
            ac,
            dc,
        });
        let triggers = vec![action.default_triggers()];
        Entry { id: id.into(), actions: vec![action], triggers, audit: false, not_applicable: None }
    }

    /// Asserts the plugged in and on battery values of `plan`, named `name`.
    fn assert_power_values(fixture: &PowerFixture, plan: &str, name: &str, ac: u32, dc: u32) {
        let received =
            fixture.fake.power.value(plan, SUBGROUP, SETTING).map(|values| (values.ac, values.dc));
        assert_eq!(
            received,
            Some((ac, dc)),
            "(plan {name}, ac and dc): expected {:?} | received: {received:?}",
            Some((ac, dc))
        );
    }

    /// Review of #333: `p` sets plugged in and on battery to 10 over 5 and 5,
    /// and `s`, applied later, sets only plugged in to 20 over 10. Refusing
    /// `p` hands its 5 to `s` for the source they share, and puts back the
    /// battery value, which only `p` set.
    #[test]
    fn a_refused_power_unit_hands_over_the_source_they_share_and_reverts_the_other() {
        let mut fixture = PowerFixture::new();
        let entries = vec![
            power_entry_setting("p", Some(10), Some(10)),
            power_entry_setting("s", Some(20), None),
        ];
        let both = ["p".to_owned(), "s".to_owned()];
        fixture.enforcer.configure(entries.clone(), both);
        fixture.enforcer.reconcile();
        assert_power_values(&fixture, BALANCED, "balanced with both applied", 20, 10);

        fixture.enforcer.set_refused(refusing("p"));
        fixture.enforcer.reconcile();

        assert_power_values(&fixture, BALANCED, "balanced after p was refused", 20, 5);
        assert_power_values(&fixture, SAVER, "saver after p was refused", 20, 20);
        assert_eq!(unit_entries_of(&fixture.enforcer), ["s", "s"], "(units after p was refused)");
        assert_no_fight(&fixture.enforcer, "history after p was refused");

        fixture.enforcer.configure(entries, []);
        fixture.enforcer.reconcile();
        assert_power_values(&fixture, BALANCED, "balanced with everything off", 5, 5);
        assert_power_values(&fixture, SAVER, "saver with everything off", 30, 20);
    }

    /// The kept unit is the earlier one: `p`'s plugged in value is dropped
    /// with no write of its snapshot, and `s` sets its own again over it.
    #[test]
    fn a_refused_power_unit_applied_after_the_one_that_stays_only_drops_the_shared_source() {
        let mut fixture = PowerFixture::new();
        let entries = vec![
            power_entry_setting("s", Some(20), None),
            power_entry_setting("p", Some(10), Some(10)),
        ];
        let both = ["s".to_owned(), "p".to_owned()];
        fixture.enforcer.configure(entries.clone(), both);
        fixture.enforcer.reconcile();
        assert_power_values(&fixture, BALANCED, "balanced with both applied", 10, 10);

        fixture.enforcer.set_refused(refusing("p"));
        fixture.enforcer.reconcile();

        assert_power_values(&fixture, BALANCED, "balanced after p was refused", 20, 5);
        assert_power_values(&fixture, SAVER, "saver after p was refused", 20, 20);
        assert_eq!(unit_entries_of(&fixture.enforcer), ["s", "s"], "(units after p was refused)");
        assert_no_fight(&fixture.enforcer, "history after p was refused");

        fixture.enforcer.configure(entries, []);
        fixture.enforcer.reconcile();
        assert_power_values(&fixture, BALANCED, "balanced with everything off", 5, 5);
        assert_power_values(&fixture, SAVER, "saver with everything off", 30, 20);
    }

    /// Review of #333: the unit that stays was written again at once, also
    /// while it was contested and backing off, which is the one thing a
    /// contested unit must not get.
    #[test]
    fn a_contested_unit_that_stays_is_not_written_during_its_back_off_on_a_handover() {
        let mut fixture = fixture_with_two_entries_on_one_value();
        fixture.enforcer.reconcile();
        let now = fixture.fake.clock.monotonic();
        let back_off = Duration::from_secs(60);
        let first = fixture.enforcer.applied[0].key();
        fixture.enforcer.runtime.entry(first).or_default().contested_until = Some(now + back_off);
        let writes = fixture.fake.registry.engine_writes();

        fixture.enforcer.set_refused(second_is_refused());
        fixture.enforcer.reconcile();

        assert_eq!(
            fixture.value(),
            Some(RegValue::from_dword(2)),
            "(value during the back-off after the handover): expected it left for the retry"
        );
        assert_eq!(
            fixture.fake.registry.engine_writes(),
            writes,
            "(writes during the back-off): expected none"
        );
        fixture.fake.clock.advance(back_off);
        fixture.enforcer.trigger(&TriggerEvent::Timer);
        assert_eq!(
            fixture.value(),
            Some(RegValue::from_dword(1)),
            "(value after the back-off): expected the retry to write the unit's data"
        );
    }

    /// Review of #333: when the state held neither value of the pair, the
    /// handover wrote the unit's data quietly and hid the outside change.
    #[test]
    fn an_outside_change_found_on_a_handover_is_counted_as_drift() {
        let mut fixture = fixture_with_two_entries_on_one_value();
        fixture.enforcer.reconcile();
        fixture.set_external_value(9);

        fixture.enforcer.set_refused(second_is_refused());
        fixture.enforcer.reconcile();

        assert_eq!(
            fixture.value(),
            Some(RegValue::from_dword(1)),
            "(value after the handover): expected the kept entry's data"
        );
        assert_eq!(
            fixture.enforcer.status()[0].drift_count,
            1,
            "(drift of the kept entry): expected the outside change counted"
        );
        assert!(
            kinds_of(&fixture.enforcer).contains(&HistoryKind::Restored),
            "(history): expected a Restored line for the outside change"
        );
    }

    /// The service of the pair tests, in the registry under `set`.
    const PAIRED_SERVICE: &str = "SysPilotTestSvc";

    /// The key of [`PAIRED_SERVICE`] through the control set named `set`.
    fn paired_service_key(set: &str) -> String {
        format!(r"SYSTEM\{set}\Services\{PAIRED_SERVICE}")
    }

    /// An entry `id` that sets the service's `Start` value to `data`.
    fn start_value_entry(id: &str, set: &str, data: u32) -> Entry {
        registry_entry_in(id, Scope::Machine, &paired_service_key(set), "Start", data)
    }

    /// An entry `id` that sets the service's start type to `start`.
    fn start_type_entry(id: &str, start: syspilot_proto::action::StartType) -> Entry {
        let action = Action::Service(syspilot_proto::action::ServiceAction {
            service: PAIRED_SERVICE.into(),
            start,
        });
        let triggers = vec![action.default_triggers()];
        Entry { id: id.into(), actions: vec![action], triggers, audit: false, not_applicable: None }
    }

    /// A machine where the service is automatic with a delay, whose start
    /// type and registry values are one state, as on Windows.
    fn linked_service_machine() -> FakeOs {
        use crate::os::ServiceStart;
        let fake = FakeOs::default();
        fake.services.link_to(&fake.registry);
        fake.services.install(PAIRED_SERVICE, ServiceStart::AutomaticDelayed);
        fake.registry.clear_notifications();
        fake
    }

    /// The service's `Start` value and its `DelayedAutostart` one.
    fn paired_service_values(fake: &FakeOs) -> (Option<RegValue>, Option<RegValue>) {
        let key = paired_service_key("CurrentControlSet");
        let read = |name: &str| fake.registry.value(&Hive::Machine, &key, name);
        (read("Start"), read("DelayedAutostart"))
    }

    /// Review of #335: a registry `Start` value and a service's start type clash
    /// but keep their originals in different shapes. Reverting the refused
    /// one with its own original wrote it over the kept one's value, and
    /// handing it over by guessing (`Start` `2` is automatic with or without a
    /// delay) could lose the delay. The refused one is held with its
    /// original instead, and put back after the one that stays.
    ///
    /// `registry_first` says which entry was applied first, and `refused` which
    /// one is refused. The service starts automatic and delayed (`Start` `2`,
    /// `DelayedAutostart` `1`): the registry entry sets `Start` to 4, the
    /// service entry sets manual.
    fn check_start_value_against_start_type(registry_first: bool, refused: &str) {
        use syspilot_proto::action::StartType;
        let label = format!("registry first: {registry_first}, {refused} refused");
        let fake = linked_service_machine();
        let mut enforcer = fresh_enforcer(&fake);
        let registry = start_value_entry("registry", "CurrentControlSet", 4);
        let service = start_type_entry("service", StartType::Manual);
        let entries =
            if registry_first { vec![registry, service] } else { vec![service, registry] };
        let both = ["registry".to_owned(), "service".to_owned()];
        enforcer.configure(entries.clone(), both);
        enforcer.reconcile();

        enforcer.set_refused(refusing(refused));
        enforcer.reconcile();
        let kept_start = if refused == "registry" { 3 } else { 4 };
        let (start, delay) = paired_service_values(&fake);
        assert_eq!(
            start,
            Some(RegValue::from_dword(kept_start)),
            "({label}, Start after the refusal): expected the data of the entry that stays"
        );
        assert_eq!(
            delay,
            Some(RegValue::from_dword(1)),
            "({label}, DelayedAutostart after the refusal): expected the original delay"
        );
        assert_eq!(
            enforcer.pending_reverts(),
            1,
            "({label}, pending reverts): expected the refused unit held with its original"
        );
        assert_no_fight(&enforcer, &format!("{label}, history after the refusal"));

        // Said once, however often the units are looked at again.
        enforcer.reconcile();
        let held_lines: Vec<String> = details_of_kind(&enforcer, HistoryKind::Reverted)
            .into_iter()
            .filter(|line| line.contains("for now"))
            .collect();
        assert_eq!(
            held_lines.len(),
            1,
            "({label}, lines that say a unit is held): expected one | received: {held_lines:?}"
        );
        assert!(
            held_lines[0].contains("another way"),
            "({label}, the held line, the data differs): expected 'another way' | received: {:?}",
            held_lines[0]
        );
        assert!(
            details_of_kind(&enforcer, HistoryKind::Failed)
                .iter()
                .all(|line| !line.contains("for now")),
            "({label}, Failed lines): expected none that is about the hold"
        );

        enforcer.configure(entries, []);
        enforcer.reconcile();
        let (start, delay) = paired_service_values(&fake);
        assert_eq!(
            (start, delay),
            (Some(RegValue::from_dword(2)), Some(RegValue::from_dword(1))),
            "({label}, Start and DelayedAutostart with everything off): expected the original, automatic and delayed"
        );
        assert_eq!(unit_entries_of(&enforcer), Vec::<String>::new(), "({label}, units left)");
        assert_eq!(enforcer.pending_reverts(), 0, "({label}, pending reverts with everything off)");
        assert_no_fight(&enforcer, &format!("{label}, history with everything off"));
    }

    #[test]
    fn a_refused_start_value_is_held_and_the_service_entry_that_stays_loses_no_original() {
        check_start_value_against_start_type(true, "registry");
    }

    #[test]
    fn a_refused_start_type_is_held_and_the_start_value_that_stays_loses_no_original() {
        check_start_value_against_start_type(false, "service");
    }

    #[test]
    fn a_start_value_applied_after_the_start_type_that_stays_is_held_and_loses_no_original() {
        check_start_value_against_start_type(false, "registry");
    }

    #[test]
    fn a_start_type_applied_after_the_start_value_that_stays_is_held_and_loses_no_original() {
        check_start_value_against_start_type(true, "service");
    }

    /// The service entry's original is an automatic start, so reverting it
    /// writes the delay, whatever start type the entry itself set: the refused
    /// `DelayedAutostart` unit can't be put back before it.
    #[test]
    fn a_refused_delay_value_is_held_against_any_start_type() {
        use syspilot_proto::action::StartType;
        for start in [StartType::Automatic, StartType::Manual] {
            let fake = linked_service_machine();
            let mut enforcer = fresh_enforcer(&fake);
            let delay = registry_entry_in(
                "delay",
                Scope::Machine,
                &paired_service_key("CurrentControlSet"),
                "DelayedAutostart",
                0,
            );
            let entries = vec![delay, start_type_entry("service", start)];
            let both = ["delay".to_owned(), "service".to_owned()];
            enforcer.configure(entries.clone(), both);
            enforcer.reconcile();
            enforcer.set_refused(refusing("delay"));
            enforcer.reconcile();
            assert_eq!(
                enforcer.pending_reverts(),
                1,
                "(delay value against {start:?}, pending reverts): expected the unit held"
            );
            enforcer.configure(entries, []);
            enforcer.reconcile();
            assert_eq!(
                paired_service_values(&fake),
                (Some(RegValue::from_dword(2)), Some(RegValue::from_dword(1))),
                "(delay value against {start:?}, everything off): expected the original"
            );
        }
    }

    /// `ControlSet001` is the current control set, so a value written through
    /// it is held like one through `CurrentControlSet`. The fake keeps the two
    /// paths apart, so this checks that the refused unit is held, not
    /// reverted, and that it is put back when the other goes.
    #[test]
    fn a_value_written_through_control_set_001_is_held_against_the_same_one_through_the_current_set()
     {
        let fake = FakeOs::default();
        let current = r"SYSTEM\CurrentControlSet\Control\SysPilotTest";
        let first = r"SYSTEM\ControlSet001\Control\SysPilotTest";
        for key in [current, first] {
            fake.registry.set_external(&Hive::Machine, key, "Value", Some(RegValue::from_dword(7)));
        }
        let mut enforcer = fresh_enforcer(&fake);
        let entries = vec![
            registry_entry_in("early", Scope::Machine, first, "Value", 1),
            registry_entry_in("late", Scope::Machine, current, "Value", 2),
        ];
        let both = ["early".to_owned(), "late".to_owned()];
        enforcer.configure(entries.clone(), both);
        enforcer.reconcile();

        enforcer.set_refused(refusing("early"));
        enforcer.reconcile();
        let read = |key: &str| fake.registry.value(&Hive::Machine, key, "Value");
        assert_eq!(
            read(first),
            Some(RegValue::from_dword(1)),
            "(ControlSet001 value after the refusal): expected it held, not reverted to 7"
        );
        assert_eq!(enforcer.pending_reverts(), 1, "(pending reverts): expected the held unit");

        enforcer.configure(entries, []);
        enforcer.reconcile();
        for key in [first, current] {
            assert_eq!(
                read(key),
                Some(RegValue::from_dword(7)),
                "({key} with everything off): expected the original"
            );
        }
        assert_no_fight(&enforcer, "history with everything off");
    }

    /// A unit that stays was looked at again at every reconcile for as long as
    /// a held unit waited: a read for the held unit, a read or an `enforce`
    /// for each unit that stays, and a restore counted against its contest
    /// threshold. The units that stay are looked at once, when the hold
    /// starts, and their own triggers watch the state after that.
    #[test]
    fn a_held_unit_reads_nothing_and_records_no_restore_on_a_later_reconcile() {
        let fake = FakeOs::default();
        let current = r"SYSTEM\CurrentControlSet\Control\SysPilotTest";
        let first = r"SYSTEM\ControlSet001\Control\SysPilotTest";
        for key in [current, first] {
            fake.registry.set_external(&Hive::Machine, key, "Value", Some(RegValue::from_dword(7)));
        }
        let mut enforcer = fresh_enforcer(&fake);
        let entries = vec![
            registry_entry_in("early", Scope::Machine, first, "Value", 1),
            registry_entry_in("late", Scope::Machine, current, "Value", 2),
        ];
        let both = ["early".to_owned(), "late".to_owned()];
        enforcer.configure(entries, both);
        enforcer.reconcile();
        enforcer.set_refused(refusing("early"));
        enforcer.reconcile();
        assert_eq!(enforcer.pending_reverts(), 1, "(pending reverts): expected the held unit");

        // Something else changes the held unit's value. The first look is
        // over; the held unit writes nothing, so the kept unit isn't asked.
        fake.registry.set_external(&Hive::Machine, first, "Value", Some(RegValue::from_dword(9)));
        let (reads, writes) = (fake.registry.engine_reads(), fake.registry.engine_writes());
        enforcer.reconcile();

        assert_eq!(
            fake.registry.engine_reads(),
            reads,
            "(system reads of a second reconcile with a held unit): expected none"
        );
        assert_eq!(
            fake.registry.engine_writes(),
            writes,
            "(writes of a second reconcile with a held unit): expected none"
        );
        let restores: Vec<usize> =
            enforcer.runtime.values().map(|runtime| runtime.recent_restores.len()).collect();
        assert!(
            restores.iter().all(|&count| count == 0),
            "(restores recorded against the units): expected none | received: {restores:?}"
        );
        assert_eq!(
            enforcer.pending_reverts(),
            1,
            "(pending reverts): expected the unit still held"
        );
    }

    /// The units that stay are the wanted ones, split by the shape they write
    /// the state in: the unit itself, units of other state, and units that
    /// are turned off are in neither list.
    #[test]
    fn units_that_stay_are_split_by_shape_and_leave_out_the_unwanted_the_unit_itself_and_other_state()
     {
        use syspilot_proto::action::StartType;
        let fake = linked_service_machine();
        let mut enforcer = fresh_enforcer(&fake);
        let current = "CurrentControlSet";
        let entries = vec![
            start_value_entry("off", current, 4),
            start_value_entry("same-shape", current, 3),
            start_value_entry("also-off", current, 2),
            start_type_entry("other-shape", StartType::Manual),
            registry_entry_in(
                "other-state",
                Scope::Machine,
                &paired_service_key(current),
                "ErrorControl",
                1,
            ),
        ];
        let all: Vec<String> = entries.iter().map(|entry| entry.id.clone()).collect();
        enforcer.configure(entries.clone(), all);
        enforcer.reconcile();
        assert_eq!(
            unit_entries_of(&enforcer),
            ["off", "same-shape", "also-off", "other-shape", "other-state"],
            "(units applied)"
        );
        let wanted = ["same-shape", "other-shape", "other-state"].map(str::to_owned);
        enforcer.configure(entries, wanted);

        let (sharing, overlapping) = enforcer.units_that_stay_with(0);
        assert_eq!(
            (sharing, overlapping),
            (vec![1], vec![3]),
            "(positions that stay with the unit of `off`): expected the same-shape unit sharing and the start type overlapping, and nothing else"
        );
    }

    /// Review of #336: the hold reused `revert_pending`, which also means "a
    /// revert failed and was told", so the first real failure once the hold
    /// was released went unreported and the last line still promised the
    /// original would be put back.
    #[test]
    fn a_revert_that_fails_after_a_hold_is_released_is_told_once() {
        use syspilot_proto::action::StartType;
        let fake = linked_service_machine();
        let mut enforcer = fresh_enforcer(&fake);
        // The service entry is applied first, so it is the held one.
        let entries = vec![
            start_type_entry("service", StartType::Manual),
            start_value_entry("registry", "CurrentControlSet", 4),
        ];
        let both = ["service".to_owned(), "registry".to_owned()];
        enforcer.configure(entries.clone(), both);
        enforcer.reconcile();
        enforcer.set_refused(refusing("service"));
        enforcer.reconcile();
        assert_eq!(enforcer.pending_reverts(), 1, "(held while the registry entry is on)");

        fake.services.protect(PAIRED_SERVICE);
        enforcer.configure(entries, []);
        enforcer.reconcile();
        enforcer.reconcile();

        let failed: Vec<String> = details_of_kind(&enforcer, HistoryKind::Failed)
            .into_iter()
            .filter(|line| line.starts_with("Couldn't put back"))
            .collect();
        assert_eq!(
            failed.len(),
            1,
            "(Failed lines about the revert, after the hold was released): expected one | received: {failed:?}"
        );
        assert!(
            failed[0].contains("configure service"),
            "(the Failed line): expected the error of the write | received: {:?}",
            failed[0]
        );
        assert_eq!(
            enforcer.pending_reverts(),
            1,
            "(the unit whose revert failed is retried later)"
        );
    }

    /// Review of #336: the hold also applies to an entry that agrees with the
    /// one that stays, or that was only turned off, and says so as news, not
    /// as a failure.
    #[test]
    fn a_held_unit_that_agrees_or_was_turned_off_is_told_as_information() {
        use syspilot_proto::action::StartType;
        let fake = linked_service_machine();
        let mut enforcer = fresh_enforcer(&fake);
        // Start 4 and disabled are one setting with the same data.
        let entries = vec![
            start_value_entry("registry", "CurrentControlSet", 4),
            start_type_entry("service", StartType::Disabled),
        ];
        let both = ["registry".to_owned(), "service".to_owned()];
        enforcer.configure(entries.clone(), both);
        enforcer.reconcile();
        enforcer.configure(entries, ["service".to_owned()]);
        enforcer.reconcile();

        assert_eq!(enforcer.pending_reverts(), 1, "(turned off, held for the service entry)");
        let lines: Vec<String> = details_of_kind(&enforcer, HistoryKind::Reverted)
            .into_iter()
            .filter(|line| line.contains("for now"))
            .collect();
        assert_eq!(lines.len(), 1, "(held lines): expected one | received: {lines:?}");
        assert!(
            lines[0].contains("sets the same setting too") && !lines[0].contains("another way"),
            "(the data agrees): expected 'too' and no 'another way' | received: {:?}",
            lines[0]
        );
        assert!(
            details_of_kind(&enforcer, HistoryKind::Failed).is_empty(),
            "(Failed lines): expected none, a hold is not a failure"
        );
    }

    /// A held unit whose entry is no longer refused is enforced again.
    #[test]
    fn a_held_unit_is_wanted_again_when_its_refusal_is_lifted() {
        use syspilot_proto::action::StartType;
        let fake = linked_service_machine();
        let mut enforcer = fresh_enforcer(&fake);
        let entries = vec![
            start_value_entry("registry", "CurrentControlSet", 4),
            start_type_entry("service", StartType::Manual),
        ];
        let both = ["registry".to_owned(), "service".to_owned()];
        enforcer.configure(entries, both);
        enforcer.reconcile();
        enforcer.set_refused(refusing("registry"));
        enforcer.reconcile();
        assert_eq!(enforcer.pending_reverts(), 1, "(held while refused)");

        enforcer.set_refused(HashMap::new());
        enforcer.reconcile();
        assert_eq!(enforcer.pending_reverts(), 0, "(pending reverts once it isn't refused)");
        assert_eq!(
            unit_entries_of(&enforcer),
            ["registry", "service"],
            "(units once it isn't refused): expected both enforced"
        );
    }

    /// Marks every stored unit of `id` as one whose saved original is not the
    /// plan's own, as a plan copied from a tweaked one has.
    fn mark_original_unknown(enforcer: &mut Enforcer, id: &str, unknown: bool) {
        for unit in enforcer.applied.iter_mut().filter(|unit| unit.entry == id) {
            unit.original_unknown = unknown;
        }
    }

    /// Three entries on one power source with two turned off in the same
    /// pass, whichever of the three stays. The pass goes from the newest unit
    /// to the oldest, so a unit that is also leaving is gone before an older
    /// one looks for the next unit in the chain: the original reaches the one
    /// that stays, and with everything off the plans are as they were.
    #[test]
    fn two_of_three_power_entries_turned_off_together_hand_the_original_to_the_one_that_stays() {
        for staying in 0..3 {
            let mut fixture = PowerFixture::new();
            let ids = ["a", "b", "c"];
            let values = [10, 20, 30];
            let entries: Vec<Entry> = ids
                .iter()
                .zip(values)
                .map(|(id, value)| power_entry_setting(id, Some(value), None))
                .collect();
            let all = ids.map(str::to_owned);
            fixture.enforcer.configure(entries.clone(), all);
            fixture.enforcer.reconcile();

            let label = format!("{} stays", ids[staying]);
            fixture.enforcer.configure(entries.clone(), [ids[staying].to_owned()]);
            fixture.enforcer.reconcile();
            assert_power_values(
                &fixture,
                BALANCED,
                &format!("balanced, {label}"),
                values[staying],
                5,
            );
            assert_power_values(&fixture, SAVER, &format!("saver, {label}"), values[staying], 20);
            assert_eq!(
                unit_entries_of(&fixture.enforcer),
                [ids[staying], ids[staying]],
                "({label}, units left): expected one per plan"
            );
            assert_no_fight(&fixture.enforcer, &format!("history, {label}"));

            fixture.enforcer.configure(entries, []);
            fixture.enforcer.reconcile();
            assert_power_values(&fixture, BALANCED, &format!("balanced, {label}, all off"), 5, 5);
            assert_power_values(&fixture, SAVER, &format!("saver, {label}, all off"), 30, 20);
        }
    }

    /// The unit in the middle sets both sources, the first only plugged in and
    /// the last only on battery. Turning off the first two hands the battery
    /// original to the last one, and the plugged in original, which no unit
    /// that stays sets, is put back.
    #[test]
    fn two_power_entries_turned_off_together_hand_over_only_the_source_that_stays_set() {
        let mut fixture = PowerFixture::new();
        let entries = vec![
            power_entry_setting("a", Some(10), None),
            power_entry_setting("b", Some(20), Some(20)),
            power_entry_setting("c", None, Some(30)),
        ];
        let all = ["a", "b", "c"].map(str::to_owned);
        fixture.enforcer.configure(entries.clone(), all);
        fixture.enforcer.reconcile();
        assert_power_values(&fixture, BALANCED, "balanced with all three applied", 20, 30);

        fixture.enforcer.configure(entries.clone(), ["c".to_owned()]);
        fixture.enforcer.reconcile();
        assert_power_values(&fixture, BALANCED, "balanced with only c on", 5, 30);
        assert_power_values(&fixture, SAVER, "saver with only c on", 30, 30);
        assert_no_fight(&fixture.enforcer, "history with only c on");

        fixture.enforcer.configure(entries, []);
        fixture.enforcer.reconcile();
        assert_power_values(&fixture, BALANCED, "balanced with everything off", 5, 5);
        assert_power_values(&fixture, SAVER, "saver with everything off", 30, 20);
    }

    /// Review of #333: the flag of the unit whose original is handed over was
    /// OR-ed into the receiver, so a receiver that held an unknown original
    /// and was given a known one still wrote nothing when turned off.
    #[test]
    fn a_receiver_of_a_known_original_restores_it_when_turned_off() {
        let mut fixture = PowerFixture::new();
        let entries = vec![
            power_entry_setting("p", Some(10), Some(10)),
            power_entry_setting("s", Some(20), None),
        ];
        let both = ["p".to_owned(), "s".to_owned()];
        fixture.enforcer.configure(entries.clone(), both);
        fixture.enforcer.reconcile();
        mark_original_unknown(&mut fixture.enforcer, "s", true);

        fixture.enforcer.set_refused(refusing("p"));
        fixture.enforcer.reconcile();
        fixture.enforcer.configure(entries, []);
        fixture.enforcer.reconcile();

        assert_power_values(&fixture, BALANCED, "balanced with everything off", 5, 5);
        assert_power_values(&fixture, SAVER, "saver with everything off", 30, 20);
        assert!(
            details_of_kind(&fixture.enforcer, HistoryKind::Failed)
                .iter()
                .all(|line| !line.contains("Couldn't put back")),
            "(history): expected no revert left undone"
        );
    }

    /// The other way: the sender's original is unknown, so is the receiver's
    /// now, and turning it off says so instead of writing the tweaked value.
    #[test]
    fn a_receiver_of_an_unknown_original_writes_nothing_when_turned_off() {
        let mut fixture = PowerFixture::new();
        let entries = vec![
            power_entry_setting("p", Some(10), Some(10)),
            power_entry_setting("s", Some(20), None),
        ];
        let both = ["p".to_owned(), "s".to_owned()];
        fixture.enforcer.configure(entries.clone(), both);
        fixture.enforcer.reconcile();
        mark_original_unknown(&mut fixture.enforcer, "p", true);

        fixture.enforcer.set_refused(refusing("p"));
        fixture.enforcer.reconcile();
        fixture.enforcer.configure(entries, []);
        fixture.enforcer.reconcile();

        // The battery value is left too: the flag is about the whole of `p`'s
        // snapshot, which holds the tweaked values.
        assert_power_values(&fixture, BALANCED, "balanced with everything off", 20, 10);
        let failed = details_of_kind(&fixture.enforcer, HistoryKind::Failed);
        assert!(
            failed.iter().any(|line| line.contains("Couldn't put back")),
            "(history): expected the unknown original told | received: {failed:?}"
        );
    }

    #[test]
    fn engine_never_writes_while_contested_even_under_notification_storms() {
        let mut fixture = Fixture::new();
        fixture.enforcer.reconcile();
        fixture.contest_with_nine();
        let writes = fixture.fake.registry.engine_writes();
        for _ in 0..200 {
            fixture.set_external_value(9);
        }
        assert_eq!(
            fixture.pump_changes(),
            200,
            "(storm of 200 writes): expected every notification delivered"
        );
        assert_eq!(
            fixture.fake.registry.engine_writes(),
            writes,
            "(storm while contested): expected the engine to write nothing"
        );
    }
}
