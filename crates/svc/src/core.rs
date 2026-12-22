//! The service's decision logic, free of Win32.
//!
//! [`Core`] owns the catalog, the profile and the enforcer, and turns one
//! request into one response. The host around it (pipe, timers, registry
//! watches, service control) lives in other modules; everything here runs
//! against fakes in tests.

use std::borrow::Cow;
use std::collections::HashSet;
use std::time::{Duration, Instant};

use syspilot_engine::clash::{Claimant, Clash, clashes, refused_by_an_earlier};
use syspilot_engine::enforcer::{
    Enforcer, EnforcerConfig, Entry, Refusal, StateStore, TriggerEvent,
};
use syspilot_engine::ops::WatchSpec;
use syspilot_engine::os::{Hive, Os, PowerOptions};
use syspilot_proto::catalog::{Catalog, Tweak};
use syspilot_proto::message::{
    EntryName, EntryStatus, ErrorCode, Failure, HistoryKind, HistoryNote, Inapplicable, Keep,
    MMAGENT_HISTORY_ID, POWER_HISTORY_ID, REGION_HISTORY_ID, RefusalReason, Request, Response,
    StatusProblem, TweakChange,
};
use syspilot_proto::mmagent::MmAgentStatus;
use syspilot_proto::power::PowerStatus;
use syspilot_proto::profile::{CustomAction, Profile};
use syspilot_proto::region::RegionStatus;

use crate::catalog::{RENAMED, RETIRED_FAST_STARTUP_OFF};
use crate::mmagent::{MmAgentEvent, MmAgentKeeper, MmAgentOutcome, MmAgentTrigger};
use crate::power::{self, CreatedPlan, PowerKeeper, PowerTrigger};
use crate::region::{RegionKeeper, RegionOutcome, RegionTrigger};

/// Name under which the profile is stored.
pub const PROFILE_NAME: &str = "profile.toml";
/// Name under which a profile that failed to load is kept for inspection.
pub const REJECTED_PROFILE_NAME: &str = "profile.rejected.toml";
/// Most history events returned in one response.
const HISTORY_LIMIT: u32 = 500;

/// What a handled request changed, so the host knows whom to tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Effects {
    /// Entry states or the history may have changed.
    pub states: bool,
    /// The stored profile changed.
    pub profile: bool,
    /// The logging settings changed.
    pub logging: bool,
    /// How SysPilot updates itself changed.
    pub updates: bool,
    /// The tuning settings changed.
    pub tuning: bool,
    /// The power options or what is kept of them changed.
    pub power: bool,
    /// The time and language settings, what is kept of them, or a job
    /// setting them changed.
    pub region: bool,
    /// The memory management (`MMAgent`) settings or what is kept of them
    /// changed.
    pub mmagent: bool,
    /// The service should stop.
    pub stop: bool,
}

/// Catalog, profile and enforcer behind one request handler.
pub struct Core<S> {
    catalog: Catalog,
    profile: Profile,
    enforcer: Enforcer,
    power: PowerKeeper,
    region: RegionKeeper,
    mmagent: MmAgentKeeper,
    pub(crate) store: S,
    os_build: u32,
    console: bool,
    fan_control: bool,
    profile_problem: Option<StatusProblem>,
    /// Why the stored profile's content is unknown: the file exists but can't
    /// be read, or is damaged and can't be kept aside. `profile` is the
    /// default then, and nothing is written over the file: a change is
    /// refused, and the enforcer reverts and applies nothing, until a read
    /// works ([`Core::trigger`] tries again).
    profile_unread: Option<String>,
}

/// What reading the stored profile came to.
struct StoredProfile {
    profile: Profile,
    /// What the status says about the file, when it was set aside.
    problem: Option<StatusProblem>,
    /// Why the content of the file is unknown. `profile` is the default then.
    unread: Option<String>,
}

/// Reads the stored profile. A file that parses is the profile. One that is
/// read but doesn't parse is moved aside, bytes and all, and everything is
/// turned off: everything applied earlier is then reverted, which is the one
/// consistent state left, and the file is for the user. One that can't be
/// read, or can't be moved aside, has unknown content: it is `unread`, and
/// nothing may replace it.
fn read_stored_profile(store: &impl StateStore) -> StoredProfile {
    let unread = |reason: String| StoredProfile {
        profile: Profile::default(),
        problem: Some(StatusProblem::ProfileUnread { detail: reason.clone() }),
        unread: Some(reason),
    };
    let known = |profile, problem| StoredProfile { profile, problem, unread: None };
    let text = match store.read(PROFILE_NAME) {
        Ok(None) => return known(Profile::default(), None),
        Ok(Some(text)) => text,
        Err(reason) => return unread(reason),
    };
    match Profile::parse(&text) {
        Ok(profile) => known(profile, None),
        Err(problem) => match store.keep_damaged(PROFILE_NAME, REJECTED_PROFILE_NAME) {
            Ok(kept) => {
                let problem = StatusProblem::ProfileSetAside { kept, detail: problem.to_string() };
                known(Profile::default(), Some(problem))
            }
            Err(saved) => unread(format!(
                "profile.toml is damaged ({problem}) and a copy couldn't be kept: {saved}"
            )),
        },
    }
}

/// Saves a profile carried over to this version, so that the next start reads
/// the carried-over one, unless that start would refuse it, as `commit` does.
/// If it isn't saved, the next start carries it over again. Returns what the
/// status says when it can't be carried over.
fn save_carried_over(store: &impl StateStore, profile: &Profile) -> Option<StatusProblem> {
    match profile.validate() {
        Ok(()) => {
            let _ = store.save(PROFILE_NAME, &profile.to_toml());
            None
        }
        // No migration makes one today; said so if one ever does, as each
        // later change would be refused for it.
        Err(problem) => Some(StatusProblem::ProfileNotCarriedOver { detail: problem.to_string() }),
    }
}

fn error(code: ErrorCode, reason: RefusalReason) -> Response {
    Response::Refused(syspilot_proto::message::Refusal::new(code, reason))
}

/// Whether handling `request` ends in a change of the stored profile, and
/// may do things before that which can't be undone by refusing the profile.
fn writes_profile(request: &Request) -> bool {
    matches!(
        request,
        Request::SetTweak { .. }
            | Request::SetTweaks { .. }
            | Request::ChangeTweaks(_)
            | Request::PutCustom(_)
            | Request::RemoveCustom { .. }
            | Request::SetProfile(_)
            | Request::SetLogging(_)
            | Request::SetFans(_)
            | Request::SetUpdates(_)
            | Request::SetTuning(_)
            | Request::ChangePower(_)
            | Request::ChangeRegion(_)
            | Request::ChangeMmAgent(_)
    )
}

/// The refusal a request that needs an elevated administrator gets from
/// anyone else. One wording, whichever part of the service answers.
pub fn refusal(request: &Request, elevated: bool) -> Option<Response> {
    (request.requires_elevation() && !elevated)
        .then(|| error(ErrorCode::AccessDenied, RefusalReason::NeedsAdmin))
}

impl<S: StateStore + Clone + 'static> Core<S> {
    /// Loads the profile and the enforcer state from `store`. Nothing is
    /// applied until [`Core::boot`].
    ///
    /// `console` allows [`Request::Shutdown`]. `power` is the keeper's own
    /// handle on the machine's power options, which `os` reaches too for the
    /// enforcer's power actions. `region` keeps the time and language
    /// settings.
    pub fn new(
        os: Os,
        power: Box<dyn PowerOptions>,
        region: RegionKeeper,
        store: S,
        catalog: Catalog,
        os_build: u32,
        console: bool,
    ) -> Self {
        let StoredProfile { mut profile, problem, unread } = read_stored_profile(&store);
        let mut profile_problem = problem;
        let mut enforcer = Enforcer::new(os, Box::new(store.clone()), EnforcerConfig::default());
        // Before anything can reconcile: with the profile unknown, nothing
        // is wanted and every applied unit would be reverted.
        enforcer.set_wanted_unread(unread.clone());
        // An unread profile stands in as the default, which carries nothing
        // over, so nothing is saved over the file here.
        if migrate(&mut profile, &mut enforcer) && unread.is_none() {
            profile_problem = save_carried_over(&store, &profile).or(profile_problem);
        }
        Self {
            catalog,
            profile,
            enforcer,
            power: PowerKeeper::new(power),
            region,
            mmagent: MmAgentKeeper::new(Box::new(crate::mmagent::NoMmAgentRunner)),
            store,
            os_build,
            console,
            fan_control: cfg!(feature = "fan-control"),
            profile_problem,
            profile_unread: unread,
        }
    }

    /// Sets the `MMAgent` keeper used by [`Core`].
    pub fn with_mmagent(mut self, mmagent: MmAgentKeeper) -> Self {
        self.mmagent = mmagent;
        self
    }

    /// Runs an enforcement trigger. A profile that couldn't be read is read
    /// again first when `event` is one that retries what couldn't be read:
    /// a start, a sign-in, a wake, "Apply again", and the retry deadline of
    /// [`Enforcer::next_deadline`]. What a read that works changes in the
    /// parts that keep a copy of the profile is in the effects.
    pub fn trigger(&mut self, event: &TriggerEvent) -> Effects {
        let mut effects = Effects::default();
        if self.profile_unread.is_some() && self.enforcer.retries_state_on(event) {
            effects = self.read_profile_again();
        }
        effects.states |= self.enforcer.trigger(event);
        effects
    }

    /// Reads the profile again while it is unread, and when that works does
    /// what a start does with it: makes it current, reconciles the enforcer,
    /// and lets the power and time and language settings react.
    fn read_profile_again(&mut self) -> Effects {
        let stored = read_stored_profile(&self.store);
        // A read that fails the same way again is no news.
        if stored.unread == self.profile_unread {
            return Effects::default();
        }
        self.profile_unread = stored.unread.clone();
        self.profile_problem = stored.problem;
        self.enforcer.set_wanted_unread(stored.unread.clone());
        if stored.unread.is_some() {
            // Unread for another reason: the status says so, nothing else
            // changes.
            return Effects::default();
        }
        let mut profile = stored.profile;
        if migrate(&mut profile, &mut self.enforcer) {
            self.profile_problem =
                save_carried_over(&self.store, &profile).or(self.profile_problem.take());
        }
        let before = std::mem::replace(&mut self.profile, profile);
        self.configure_enforcer();
        let now = Instant::now();
        let states = self.enforcer.reconcile();
        // The start over the default settings saw the power source without
        // a plan to follow: with these settings, it is the first look.
        self.power.forget_source();
        self.keep_new_power_settings();
        let power = self.power_trigger(PowerTrigger::Boot, now);
        let region = self.region_trigger(&RegionTrigger::Boot, now);
        let mmagent = self.mmagent_trigger(MmAgentTrigger::Boot);
        Effects {
            states: states || power.states || region.states || mmagent.states,
            profile: true,
            logging: self.profile.logging != before.logging,
            // The host holds updates as Off while the profile is unread,
            // whatever the default says, so it takes the mode in every time.
            updates: true,
            tuning: self.profile.tuning != before.tuning,
            power: power.power,
            region: region.region,
            mmagent: mmagent.mmagent,
            stop: false,
        }
    }

    /// The refusal a change gets while the profile is unread: nothing it
    /// would change is stored, and what is stored must not be replaced
    /// unseen.
    fn profile_unread_refusal(&self) -> Response {
        let detail = self.profile_unread.clone().unwrap_or_default();
        error(ErrorCode::Failed, RefusalReason::ProfileUnread { detail })
    }

    /// Applies the profile at service start. Returns whether anything
    /// changed on the system.
    pub fn boot(&mut self) -> bool {
        self.configure_enforcer();
        let changed = self.enforcer.trigger(&TriggerEvent::Boot);
        self.keep_new_power_settings();
        let power = self.power_trigger(PowerTrigger::Boot, Instant::now()).power;
        let region = self.region_trigger(&RegionTrigger::Boot, Instant::now()).region;
        let mmagent = self.mmagent_trigger(MmAgentTrigger::Boot).mmagent;
        power || region || mmagent || changed
    }

    /// Lets the `MMAgent` settings react to `trigger`.
    pub fn mmagent_trigger(&mut self, trigger: MmAgentTrigger) -> Effects {
        let before = self.mmagent.status();
        let events = self.mmagent.trigger(&self.profile.mmagent, trigger);
        let states = self.note_mmagent_events(events);
        // A trigger that started nothing (keeping off, held back, the
        // keeper's own write) leaves the status as it was.
        Effects { mmagent: self.mmagent.status() != before, states, ..Effects::default() }
    }

    /// Takes in how an `MMAgent` job ended.
    pub fn mmagent_finished(&mut self, outcome: MmAgentOutcome, now: Instant) -> Effects {
        let mut mmagent = self.profile.mmagent.clone();
        let events = self.mmagent.finished(&mut mmagent, outcome, now);
        let mut effects = Effects { mmagent: true, ..Effects::default() };
        if mmagent != self.profile.mmagent {
            // The values read are captured for keeping. When the save fails,
            // the profile keeps none, and the next read captures them again.
            let mut profile = self.profile.clone();
            profile.mmagent = mmagent;
            let _ = self.commit(profile, &mut effects);
        }
        effects.states |= self.note_mmagent_events(events);
        effects
    }

    /// Ensures an initial `Get-MMAgent` read has started if values are still
    /// unknown.
    pub fn mmagent_ensure_read(&mut self) -> bool {
        let before = self.mmagent.status().busy;
        self.mmagent.ensure_read();
        self.mmagent.status().busy != before
    }

    /// Current `MMAgent` status.
    pub fn mmagent_status(&self) -> MmAgentStatus {
        self.mmagent.status()
    }

    /// Registry keys watched while `MMAgent` keeping is on.
    pub fn mmagent_watches(&self) -> Vec<WatchSpec> {
        self.mmagent.watches(&self.profile.mmagent)
    }

    /// Whether `spec` is one of [`Self::mmagent_watches`].
    pub fn mmagent_watched(&self, spec: &WatchSpec) -> bool {
        self.mmagent.watched(&self.profile.mmagent, spec)
    }

    fn note_mmagent_events(&mut self, events: Vec<MmAgentEvent>) -> bool {
        let any = !events.is_empty();
        for event in events {
            match event {
                MmAgentEvent::PutBack { parts, cause } => {
                    let note = HistoryNote::MmAgentPutBack { parts, cause };
                    self.enforcer.note_as(MMAGENT_HISTORY_ID, HistoryKind::Restored, "", note);
                }
                MmAgentEvent::HeldBack => {
                    self.enforcer.note_as(
                        MMAGENT_HISTORY_ID,
                        HistoryKind::Contested,
                        "",
                        HistoryNote::MmAgentHeldBack,
                    );
                }
                MmAgentEvent::Problems(problems) => {
                    self.enforcer.note_as(
                        MMAGENT_HISTORY_ID,
                        HistoryKind::Failed,
                        "",
                        HistoryNote::MmAgentProblems(problems),
                    );
                }
            }
        }
        any
    }

    /// Lets the time and language settings react to `trigger`, and has
    /// what they did on their own written to the history. Returns what
    /// changed, as [`Core::power_trigger`] does.
    pub fn region_trigger(&mut self, trigger: &RegionTrigger, now: Instant) -> Effects {
        let region = self.region.trigger(trigger, &self.profile.region, now);
        self.region_effects(region)
    }

    /// Takes in how a time and language job ended. A user's job that worked
    /// is followed by a look at that user's settings (decision 55).
    pub fn region_finished(&mut self, outcome: RegionOutcome, now: Instant, unix: u64) -> Effects {
        let region = self.region.finished(outcome, &self.profile.region, now, unix);
        self.region_effects(region)
    }

    /// Does what the time and language settings have due: a sync tried
    /// again.
    pub fn region_run_due(&mut self, now: Instant) -> Effects {
        let region = self.region.run_due(now);
        self.region_effects(region)
    }

    /// How long until the time and language settings have something due.
    pub fn region_next_wake(&self, now: Instant) -> Option<Duration> {
        self.region.next_wake(now)
    }

    /// The time and language settings as the status shows them to the user
    /// with `sid`. Reads the system.
    pub fn region_status(&self, sid: Option<&str>) -> RegionStatus {
        self.region.status(sid)
    }

    /// The registry keys whose changes the time and language settings react
    /// to, except those under the hive of a user whose last session was told
    /// to end: the keeper reads who is signed in when something asks it to,
    /// and until then it still names such a user (see
    /// [`Enforcer::session_ended`]).
    pub fn region_watches(&self) -> Vec<WatchSpec> {
        let mut watches = self.region.watches(&self.profile.region);
        watches.retain(|watch| match &watch.hive {
            Hive::User(sid) => !self.enforcer.has_signed_out(sid),
            Hive::Machine => true,
        });
        watches
    }

    /// Whether `spec` is one of [`Self::region_watches`], without building
    /// the list.
    pub fn region_watched(&self, spec: &WatchSpec) -> bool {
        self.region.watched(&self.profile.region, spec)
            && !matches!(&spec.hive, Hive::User(sid) if self.enforcer.has_signed_out(sid))
    }

    /// What a time and language step changed: `region` as the keeper
    /// reported it, and `states` when it queued history lines, which this
    /// writes.
    fn region_effects(&mut self, region: bool) -> Effects {
        let states = self.note_region_events();
        Effects { region, states, ..Effects::default() }
    }

    /// Writes the lines the time and language keeper queued to the history.
    /// Returns whether there were any.
    fn note_region_events(&mut self) -> bool {
        let events = self.region.take_events();
        let any = !events.is_empty();
        for event in events {
            self.enforcer.note_as(REGION_HISTORY_ID, event.kind, "", event.note);
        }
        any
    }

    /// Writes the lines the power keeper queued to the history. Returns
    /// whether there were any. The keeper doesn't reach the enforcer, which
    /// owns the history.
    fn note_power_events(&mut self) -> bool {
        let events = self.power.take_events();
        let any = !events.is_empty();
        for event in events {
            self.enforcer.note_as(POWER_HISTORY_ID, event.kind, "", event.note);
        }
        any
    }

    /// Brings the time and language settings in line with the stored ones
    /// for something the user did, with no history line.
    fn apply_region_for_the_user(&mut self) {
        self.region.trigger(&RegionTrigger::ApplyAgain, &self.profile.region, Instant::now());
        self.region.take_events();
    }

    /// Records the power settings that a kept profile from an older release
    /// doesn't have. When the save fails, the profile stays as it was and
    /// the next start tries again.
    fn keep_new_power_settings(&mut self) {
        if let Some(power) = self.power.with_new_settings(&self.profile.power) {
            let mut profile = self.profile.clone();
            profile.power = power;
            // A start tells every client about everything already.
            let _ = self.commit(profile, &mut Effects::default());
        }
    }

    /// Lets the power settings react to `trigger`, and has what they did on
    /// their own written to the history. Returns what changed: `power` when
    /// the status shows something else, `states` when the history has a new
    /// line.
    pub fn power_trigger(&mut self, trigger: PowerTrigger, now: Instant) -> Effects {
        let power = self.power.trigger(trigger, &self.profile.power, now);
        let states = self.note_power_events();
        Effects { power, states, ..Effects::default() }
    }

    /// Brings the power options in line with the stored settings for
    /// something the user did, so with no history line: the lines are for
    /// what the keeper does on its own.
    fn apply_power_for_the_user(&mut self) {
        self.power.trigger(PowerTrigger::ApplyAgain, &self.profile.power, Instant::now());
        self.power.take_events();
    }

    /// The power options as the status shows them. Reads the system.
    pub fn power_status(&self) -> PowerStatus {
        self.power.status()
    }

    /// The registry keys whose changes the power settings react to.
    pub fn power_watches(&self) -> Vec<WatchSpec> {
        power::watches(&self.profile.power)
    }

    /// Whether `spec` is one of [`Self::power_watches`], without building
    /// the list.
    pub fn power_watched(&self, spec: &WatchSpec) -> bool {
        power::watched(&self.profile.power, spec)
    }

    /// Lets the power settings and the time and language settings look once
    /// at what they keep, for the `armed` watches the host just opened.
    ///
    /// A watch reports only what changes after it is armed, and the keepers'
    /// watches are armed after the evaluation they guard (a start, a sign-in,
    /// keeping turned on), so a change in between would go unseen until the
    /// next start, sign-in or wake. Each keeper gets the trigger one of its
    /// watches gives it when it fires, at most once per call:
    ///
    /// - the power settings once, however many of their watches are new;
    /// - the time settings once, for the machine's keys;
    /// - each user once, for their language keys. The keeper starts a job as
    ///   a user only for a setting that differs, and none for a user who has
    ///   one running or waiting, the sign-in's own included.
    ///
    /// Nothing here arms a watch or sets a timer. The restore's own change
    /// finds everything in place and does nothing.
    pub fn recheck_keepers(&mut self, armed: &[WatchSpec], now: Instant) -> Effects {
        let mut effects = Effects::default();
        // Nearly every sync arms nothing.
        if armed.is_empty() {
            return effects;
        }
        let mut note = |step: Effects| {
            effects.power |= step.power;
            effects.region |= step.region;
            effects.mmagent |= step.mmagent;
            effects.states |= step.states;
        };
        if armed.iter().any(|spec| self.power_watched(spec)) {
            note(self.power_trigger(PowerTrigger::Changed, now));
        }
        if armed.iter().any(|spec| self.mmagent_watched(spec)) {
            note(self.mmagent_trigger(MmAgentTrigger::Changed));
        }
        let mut triggers: Vec<RegionTrigger> = Vec::new();
        for spec in armed.iter().filter(|spec| self.region_watched(spec)) {
            let trigger = RegionTrigger::changed_in(&spec.hive);
            if !triggers.contains(&trigger) {
                triggers.push(trigger);
            }
        }
        for trigger in triggers {
            note(self.region_trigger(&trigger, now));
        }
        effects
    }

    /// The enforcer, for triggers, watches and deadlines.
    pub fn enforcer(&mut self) -> &mut Enforcer {
        &mut self.enforcer
    }

    /// The current profile. While [`Core::profile_unread`] it is the default,
    /// not what is stored.
    pub fn profile(&self) -> &Profile {
        &self.profile
    }

    /// Whether the stored profile couldn't be read, so that
    /// [`Core::profile`] is the default standing in for it.
    pub fn profile_unread(&self) -> bool {
        self.profile_unread.is_some()
    }

    /// Whether this build accepts fan curves.
    pub fn fan_control(&self) -> bool {
        self.fan_control
    }

    /// Makes a test build accept fan curves whatever the cargo features say,
    /// so the default test run covers the wiring. Nothing writes to a fan
    /// through the core: the hardware it talks to is a fake.
    #[cfg(test)]
    pub fn accept_fan_curves_in_tests(&mut self) {
        self.fan_control = true;
    }

    /// Problems the user should see in the status view.
    pub fn problems(&self) -> Vec<StatusProblem> {
        let store_problem = self
            .enforcer
            .store_error()
            .map(|problem| StatusProblem::NotSaved { detail: problem.to_owned() });
        self.profile_problem.iter().cloned().chain(store_problem).collect()
    }

    /// Handles one request that only needs the core. `elevated` is whether
    /// the client is an elevated administrator.
    ///
    /// `Hello`, `Subscribe`, `Status`, `Sensors`, `SystemInfo`,
    /// `CheckForUpdate`, `InstallUpdate`, `ApplyTuning` and `RefreshTuning`
    /// belong to the host and are answered with an error here. The host also judges the values
    /// of `SetTuning` against the devices before it passes the request on;
    /// here only the shape of the settings is checked.
    pub fn handle(&mut self, request: Request, elevated: bool) -> (Response, Effects) {
        self.handle_as(request, elevated, None)
    }

    /// [`Core::handle`] for the user with `sid`, if the host knows who
    /// asks: a change to the time and language settings is for them.
    pub fn handle_as(
        &mut self,
        request: Request,
        elevated: bool,
        sid: Option<&str>,
    ) -> (Response, Effects) {
        let mut effects = Effects::default();
        if let Some(refused) = refusal(&request, elevated) {
            return (refused, effects);
        }
        // Before anything is done for it: a power or time change reaches
        // Windows before `commit` stores it.
        if self.profile_unread.is_some() && writes_profile(&request) {
            return (self.profile_unread_refusal(), effects);
        }
        let response = match request {
            Request::Catalog => Response::Catalog(self.catalog.clone()),
            Request::States => Response::States(self.states()),
            Request::Profile => Response::Profile(self.profile.clone()),
            Request::History { limit } => {
                Response::History(self.enforcer.history(limit.min(HISTORY_LIMIT) as usize))
            }
            Request::SetTweak { id, enabled } => {
                self.change_tweaks(&turned(vec![id], enabled), &mut effects)
            }
            Request::SetTweaks { ids, enabled } => {
                self.change_tweaks(&turned(ids, enabled), &mut effects)
            }
            Request::ChangeTweaks(changes) => self.change_tweaks(&changes, &mut effects),
            Request::PutCustom(custom) => self.put_custom(custom, &mut effects),
            Request::RemoveCustom { id } => self.remove_custom(&id, &mut effects),
            Request::Reapply { id } => {
                if self.enforcer.has_entry(&id) {
                    effects = self.trigger(&TriggerEvent::Reapply { id });
                    Response::Ok
                } else {
                    error(ErrorCode::NotFound, RefusalReason::NoEntry { id })
                }
            }
            Request::SetProfile(profile) => self.set_profile(profile, &mut effects),
            Request::SetLogging(logging) => match logging.validate() {
                Ok(()) => {
                    let mut profile = self.profile.clone();
                    profile.logging = logging;
                    let response = self.commit(profile, &mut effects);
                    effects.logging = response == Response::Ok;
                    response
                }
                Err(problem) => {
                    error(ErrorCode::Invalid, RefusalReason::Invalid(problem.to_string()))
                }
            },
            Request::SetFans(fans) => {
                if !self.fan_control && !fans.is_empty() {
                    let refused =
                        error(ErrorCode::Unsupported, RefusalReason::FanControlNotInBuild);
                    return (refused, effects);
                }
                let mut profile = self.profile.clone();
                profile.fans = fans;
                match profile.validate() {
                    Ok(()) => self.commit(profile, &mut effects),
                    Err(problem) => {
                        error(ErrorCode::Invalid, RefusalReason::Invalid(problem.to_string()))
                    }
                }
            }
            Request::SetUpdates(mode) => {
                let mut profile = self.profile.clone();
                profile.updates = mode;
                let response = self.commit(profile, &mut effects);
                effects.updates = response == Response::Ok;
                response
            }
            Request::SetTuning(tuning) => {
                let mut profile = self.profile.clone();
                profile.tuning = tuning;
                match profile.validate() {
                    Ok(()) => {
                        // Also when nothing differs: saving the same settings
                        // asks for them again. Never when they weren't saved:
                        // it would end a hold and set the old values.
                        let response = self.commit(profile, &mut effects);
                        effects.tuning = response == Response::Ok;
                        response
                    }
                    Err(problem) => {
                        error(ErrorCode::Invalid, RefusalReason::Invalid(problem.to_string()))
                    }
                }
            }
            Request::ChangePower(change) => match self.power.change(change, &self.profile.power) {
                Ok(stored) => {
                    effects.power = true;
                    if let Some(created) = self.power.take_created_plan() {
                        self.adopt_plan_copy(&created, &mut effects);
                    }
                    match stored {
                        Some(power) => {
                            let mut profile = self.profile.clone();
                            profile.power = power;
                            let response = self.commit(profile, &mut effects);
                            if response != Response::Ok && self.profile.power.enforce {
                                // Windows has the change but the profile
                                // doesn't: undo it now, as the user's, before
                                // the watch does as if something else had.
                                self.apply_power_for_the_user();
                            }
                            response
                        }
                        None => Response::Ok,
                    }
                }
                Err(refusal) => Response::Refused(refusal),
            },
            Request::ApplyPower => {
                let applied = self.power_trigger(PowerTrigger::ApplyAgain, Instant::now());
                effects.power = true;
                effects.states |= applied.states;
                Response::Ok
            }
            Request::ChangeRegion(change) => {
                let per_user = change.is_per_user();
                match self.region.change(change, &self.profile.region, sid) {
                    Ok(stored) => {
                        effects.region = true;
                        match stored {
                            Some(region) => {
                                let mut profile = self.profile.clone();
                                profile.region = region;
                                let response = self.commit(profile, &mut effects);
                                if response != Response::Ok && self.profile.region.enforce {
                                    // Windows has the change but the profile
                                    // does not: undo it now, as the power
                                    // settings do. Putting things back skips
                                    // a user whose job runs or waits, and the
                                    // change just queued one.
                                    if let (true, Some(sid)) = (per_user, sid) {
                                        self.region.undo_user_change(&self.profile.region, sid);
                                    }
                                    self.apply_region_for_the_user();
                                }
                                response
                            }
                            None => Response::Ok,
                        }
                    }
                    Err(refusal) => Response::Refused(refusal),
                }
            }
            Request::ApplyRegion => {
                let applied = self.region_trigger(&RegionTrigger::ApplyAgain, Instant::now());
                effects.region = true;
                effects.states |= applied.states;
                Response::Ok
            }
            Request::ChangeMmAgent(change) => {
                let mut mmagent = self.profile.mmagent.clone();
                match self.mmagent.change(&mut mmagent, change) {
                    // Not kept: the change is made once and the profile
                    // stays as it was.
                    Ok(()) if mmagent == self.profile.mmagent => {
                        effects.mmagent = true;
                        Response::Ok
                    }
                    Ok(()) => {
                        effects.mmagent = true;
                        let mut profile = self.profile.clone();
                        profile.mmagent = mmagent;
                        let response = self.commit(profile, &mut effects);
                        if response != Response::Ok && self.profile.mmagent.enforce {
                            // Windows gets the change but the profile
                            // doesn't: put the kept settings back now, as
                            // the user's, as the power settings do.
                            let events = self.mmagent.apply_again(&self.profile.mmagent);
                            effects.states |= self.note_mmagent_events(events);
                        }
                        response
                    }
                    Err(refusal) => Response::Refused(refusal),
                }
            }
            Request::ApplyMmAgent => {
                let events = self.mmagent.apply_again(&self.profile.mmagent);
                effects.mmagent = true;
                effects.states |= self.note_mmagent_events(events);
                Response::Ok
            }
            Request::RefreshMmAgent => {
                // Told only when a read starts: the app sends this with every
                // load of the Performance page and loads again on a change,
                // so a refresh skipped as too recent must not announce one.
                let before = self.mmagent.status();
                self.mmagent.refresh(Instant::now());
                effects.mmagent = self.mmagent.status() != before;
                Response::Ok
            }
            Request::ClearHistory => match self.enforcer.clear_history() {
                Ok(()) => {
                    effects.states = true;
                    Response::Ok
                }
                Err(detail) => error(ErrorCode::Failed, RefusalReason::HistoryUnread { detail }),
            },
            Request::Shutdown => {
                if self.console {
                    effects.stop = true;
                    Response::Ok
                } else {
                    error(ErrorCode::Unsupported, RefusalReason::ShutdownNotConsole)
                }
            }
            Request::Hello { .. }
            | Request::Subscribe { .. }
            | Request::Status
            | Request::Sensors
            | Request::SystemInfo
            | Request::CheckForUpdate
            | Request::InstallUpdate
            | Request::ApplyTuning
            | Request::ProcessRules
            | Request::ChangeProcess(_)
            | Request::RefreshTuning => {
                let message = "(request): not valid at this point of the connection";
                error(ErrorCode::Invalid, RefusalReason::Invalid(message.into()))
            }
        };
        (response, effects)
    }

    /// The state of every entry, with the choice kept of those that offer
    /// several.
    fn states(&self) -> Vec<EntryStatus> {
        let mut states = self.enforcer.status();
        for status in states.iter_mut().filter(|status| status.enabled) {
            let Some(tweak) = self.catalog.get(&status.id) else { continue };
            let kept = tweak.choice_or_default(self.profile.choice(&status.id));
            status.choice = kept.map(|choice| choice.key.clone());
        }
        states
    }

    /// Changes what is kept of several tweaks as one change: every one is
    /// checked against the profile as it would be with all of them changed,
    /// and one refusal leaves the profile as it was. So an entry and what it
    /// requires go on together, and a required entry goes off with the
    /// entries that need it, in whatever order they are named.
    fn change_tweaks(&mut self, changes: &[TweakChange], effects: &mut Effects) -> Response {
        let mut profile = self.profile.clone();
        for (index, TweakChange { id, keep }) in changes.iter().enumerate() {
            let Some(tweak) = self.catalog.get(id) else {
                return error(ErrorCode::NotFound, RefusalReason::NoTweak { id: id.clone() });
            };
            if changes[..index].iter().any(|earlier| earlier.id == *id && earlier.keep != *keep) {
                let message = format!("(request): expected one change per tweak | received: {id}");
                return error(ErrorCode::Invalid, RefusalReason::Invalid(message));
            }
            profile.enabled.retain(|existing| existing != id);
            profile.choices.remove(id);
            let choice = match keep {
                Keep::LeaveAlone => continue,
                Keep::Default => None,
                Keep::Choice(key) => Some(key.as_str()),
            };
            if tweak.audit {
                let reason = RefusalReason::IsACheck { id: id.clone(), title: tweak.title.clone() };
                return error(ErrorCode::Invalid, reason);
            }
            if let Some(refused) = unknown_choice(tweak, choice) {
                return refused;
            }
            if let Some(reason) = self.inapplicable(tweak) {
                let reason = RefusalReason::TweakInapplicable {
                    id: id.clone(),
                    title: tweak.title.clone(),
                    reason,
                };
                return error(ErrorCode::Unsupported, reason);
            }
            profile.enabled.push(id.clone());
            if let Some(key) = choice {
                profile.choices.insert(id.clone(), key.to_owned());
            }
        }
        for TweakChange { id, .. } in changes {
            let refused = if profile.enabled.contains(id) {
                requirement_refusal(&self.catalog, &profile, id)
                    .or_else(|| self.clash_involving(&profile, id))
            } else {
                None
            };
            let refused = refused.or_else(|| dependents_refusal(&self.catalog, &profile, id));
            if let Some(refused) = refused {
                return refused;
            }
        }
        self.commit(profile, effects)
    }

    fn put_custom(&mut self, custom: CustomAction, effects: &mut Effects) -> Response {
        if let Err(problem) = custom.validate() {
            return error(ErrorCode::Invalid, RefusalReason::Invalid(problem.to_string()));
        }
        let (id, enabled) = (custom.id.clone(), custom.enabled);
        let mut profile = self.profile.clone();
        match profile.custom.iter_mut().find(|existing| existing.id == custom.id) {
            Some(existing) => *existing = custom,
            None => profile.custom.push(custom),
        }
        // A custom action that is off sets nothing, so it clashes with nothing.
        if enabled && let Some(refused) = self.clash_involving(&profile, &id) {
            return refused;
        }
        self.commit(profile, effects)
    }

    /// The refusal for `profile` if the entry `id` in it sets a value that
    /// another entry that is on sets to other data. Only the entries the
    /// change is about count: a pair the stored profile already holds, which
    /// the enforcer sets aside, doesn't stop an unrelated change.
    fn clash_involving(&self, profile: &Profile, id: &str) -> Option<Response> {
        let claimants = claimants_of(&self.catalog, profile, self.os_build);
        clashes(&claimants).into_iter().find_map(|clash| {
            let subject_first = if clash.first_id == id {
                true
            } else if clash.second_id == id {
                false
            } else {
                return None;
            };
            Some(error(ErrorCode::Invalid, clash_reason(clash, subject_first)))
        })
    }

    fn remove_custom(&mut self, id: &str, effects: &mut Effects) -> Response {
        let mut profile = self.profile.clone();
        let before = profile.custom.len();
        profile.custom.retain(|custom| custom.id != id);
        if profile.custom.len() == before {
            return error(ErrorCode::NotFound, RefusalReason::NoCustom { id: id.into() });
        }
        self.commit(profile, effects)
    }

    /// Gives a plan just copied the power tweaks now, rather than at the
    /// next start, with its source's originals.
    fn adopt_plan_copy(&mut self, created: &CreatedPlan, effects: &mut Effects) {
        self.enforcer.adopt_plan_copy(&created.source, &created.copy);
        effects.states |= self.enforcer.reconcile();
    }

    fn set_profile(&mut self, mut profile: Profile, effects: &mut Effects) -> Response {
        // A profile exported before an entry was renamed or retired.
        migrate_profile(&mut profile);
        if let Err(problem) = profile.validate() {
            return error(ErrorCode::Invalid, RefusalReason::Invalid(problem.to_string()));
        }
        for id in &profile.enabled {
            match self.catalog.get(id) {
                None => {
                    let message =
                        format!("(profile.enabled): expected catalog tweak ids | received: {id:?}");
                    return error(ErrorCode::Invalid, RefusalReason::Invalid(message));
                }
                Some(tweak) if tweak.audit => {
                    let message =
                        format!("(profile.enabled): {id} is a check and can't be turned on");
                    return error(ErrorCode::Invalid, RefusalReason::Invalid(message));
                }
                Some(tweak) => {
                    if let Some(refused) = unknown_choice(tweak, profile.choice(id)) {
                        return refused;
                    }
                }
            }
        }
        if !self.fan_control && !profile.fans.is_empty() {
            return error(ErrorCode::Unsupported, RefusalReason::FanControlNotInBuild);
        }
        // An entry without what it requires would be on and do nothing.
        for id in &profile.enabled {
            if let Some(refused) = requirement_refusal(&self.catalog, &profile, id) {
                return refused;
            }
        }
        // The whole profile is new, so any pair in it is: the later entry is
        // the one named as the subject.
        let claimants = claimants_of(&self.catalog, &profile, self.os_build);
        if let Some(clash) = clashes(&claimants).into_iter().next() {
            return error(ErrorCode::Invalid, clash_reason(clash, false));
        }
        let logging_changed = profile.logging != self.profile.logging;
        let updates_changed = profile.updates != self.profile.updates;
        let tuning_changed = profile.tuning != self.profile.tuning;
        let power_changed = profile.power != self.profile.power;
        let region_changed = profile.region != self.profile.region;
        let mmagent_changed = profile.mmagent != self.profile.mmagent;
        let response = self.commit(profile, effects);
        if response != Response::Ok {
            return response;
        }
        effects.logging = logging_changed;
        effects.updates = updates_changed;
        effects.tuning = tuning_changed;
        if mmagent_changed {
            let events = self.mmagent.trigger(&self.profile.mmagent, MmAgentTrigger::ApplyAgain);
            effects.mmagent = true;
            effects.states |= self.note_mmagent_events(events);
        }
        if power_changed {
            // A profile from elsewhere is applied like a fresh start, and as
            // the user's own change.
            self.apply_power_for_the_user();
            effects.power = true;
        }
        if region_changed {
            self.apply_region_for_the_user();
            effects.region = true;
        }
        response
    }

    /// Checks and saves `profile`, makes it current and brings the system
    /// in line. The profile is saved first: if that fails nothing is
    /// changed.
    fn commit(&mut self, profile: Profile, effects: &mut Effects) -> Response {
        // The one place that writes the profile: whatever asked, an unread
        // file is not replaced.
        if self.profile_unread.is_some() {
            return self.profile_unread_refusal();
        }
        // The next start parses the saved profile and refuses all of it on
        // one bad value, so nothing it would refuse is saved.
        if let Err(problem) = profile.validate() {
            let detail = problem.to_string();
            return error(ErrorCode::Failed, RefusalReason::ProfileNotLoadable { detail });
        }
        if let Err(problem) = self.store.save(PROFILE_NAME, &profile.to_toml()) {
            let detail = problem.to_string();
            return error(ErrorCode::Failed, RefusalReason::ProfileNotSaved { detail });
        }
        // `reconcile` reports what it applied, reverted or loaded. It does
        // not report what the states show without that: which entries are
        // on, what a custom action is, or a clash set aside (all from
        // `enabled` and `custom`). The `power` and `region` terms are a
        // conservative broadcast, kept as before: `Enforcer::status` doesn't
        // read what the power and time and language keepers wrote, so
        // nothing proves these changes leave the states alone, and an extra
        // refresh costs less than a missed one. A change to none of these
        // (logging, updates, tuning, fans, or a request that changes
        // nothing) leaves the states as they were.
        let shows_in_states = profile.enabled != self.profile.enabled
            || profile.choices != self.profile.choices
            || profile.custom != self.profile.custom
            || profile.power != self.profile.power
            || profile.region != self.profile.region;
        self.profile = profile;
        self.profile_problem = None;
        self.configure_enforcer();
        let reconciled = self.enforcer.reconcile();
        effects.profile = true;
        effects.states |= reconciled || shows_in_states;
        Response::Ok
    }

    /// Why `tweak` cannot be used on this Windows build, if so.
    fn inapplicable(&self, tweak: &Tweak) -> Option<Inapplicable> {
        tweak
            .min_build
            .filter(|min| self.os_build < *min)
            .map(|min| Inapplicable::NeedsBuild { min, current: self.os_build })
    }

    /// Why `tweak` is not enforced though the profile has it on, if so: this
    /// Windows build, a choice this catalog doesn't have, or an entry it
    /// requires that is off. Requests refuse the last two, so only a profile
    /// saved by another version holds one. Nothing is chosen or turned on for
    /// the user: the entry waits, and says for what.
    fn set_aside(&self, tweak: &Tweak) -> Option<Inapplicable> {
        self.inapplicable(tweak).or_else(|| {
            if !self.profile.enabled.contains(&tweak.id) {
                return None;
            }
            if let Some(choice) = self.profile.choice(&tweak.id)
                && tweak.choice(choice).is_none()
            {
                return Some(Inapplicable::ChoiceMissing { choice: choice.to_owned() });
            }
            let Profile { enabled, choices, .. } = &self.profile;
            let unmet = self.catalog.unmet_requirements(enabled, choices, &tweak.id);
            unmet.first().map(|required| Inapplicable::RequirementOff {
                id: required.id.clone(),
                title: required.title.clone(),
            })
        })
    }

    /// Hands the enforcer the current definitions and what is enabled.
    fn configure_enforcer(&mut self) {
        let tweak_entries = self.catalog.tweaks.iter().map(|tweak| Entry {
            id: tweak.id.clone(),
            triggers: (0..tweak.actions.len()).map(|index| tweak.triggers_for(index)).collect(),
            // Without the choice the entry is set aside, and shows what its
            // default would set.
            actions: tweak
                .actions_for(self.profile.choice(&tweak.id))
                .map_or_else(|| tweak.actions.clone(), Cow::into_owned),
            audit: tweak.audit,
            not_applicable: self.set_aside(tweak),
        });
        let custom_entries = self.profile.custom.iter().map(|custom| Entry {
            id: custom.id.clone(),
            triggers: vec![custom.effective_triggers()],
            actions: vec![custom.action.clone()],
            audit: false,
            not_applicable: None,
        });
        let entries: Vec<Entry> = tweak_entries.chain(custom_entries).collect();
        let enabled: HashSet<String> = self
            .profile
            .enabled
            .iter()
            .cloned()
            .chain(self.profile.custom.iter().filter(|c| c.enabled).map(|c| c.id.clone()))
            .collect();
        self.enforcer.configure(entries, enabled);
        // A profile saved before clashing entries were refused can hold a
        // pair. The one that comes first keeps its value; the later one is
        // shown as Failed and applies nothing, so the two never fight.
        //
        // First is the one applied first, then the profile's order (decision
        // 61). Putting back the later one's change writes the original it
        // saved, which is the value of the one applied before it; the other
        // way round it would write over the kept one's value, and the kept
        // one's own original would be the other's value for good.
        let applied = self.enforcer.applied_order();
        let mut claimants = claimants_of(&self.catalog, &self.profile, self.os_build);
        claimants.sort_by_key(|claimant| {
            applied.iter().position(|id| id == claimant.id).unwrap_or(usize::MAX)
        });
        let refused = refused_by_an_earlier(&claimants)
            .into_iter()
            .map(|clash| {
                let reason =
                    Failure::Clash { first_id: clash.first_id, first_title: clash.first_title };
                (clash.second_id, Refusal { reason, target: clash.target })
            })
            .collect();
        self.enforcer.set_refused(refused);
    }
}

/// The entries `profile` turns on that SysPilot would enforce, catalog tweaks
/// as they were turned on and then custom actions as they are listed. That is
/// the order of those that have no unit yet: `configure_enforcer`
/// puts the entries that have units first, in the order they got them.
fn claimants_of<'a>(
    catalog: &'a Catalog,
    profile: &'a Profile,
    os_build: u32,
) -> Vec<Claimant<'a>> {
    let tweaks = profile
        .enabled
        .iter()
        .filter_map(|id| catalog.get(id))
        // Checks and tweaks this Windows doesn't have are never enforced,
        // nor is an entry whose requirement is off.
        .filter(|tweak| !tweak.audit && tweak.min_build.is_none_or(|min| os_build >= min))
        .filter(|tweak| {
            catalog.unmet_requirements(&profile.enabled, &profile.choices, &tweak.id).is_empty()
        })
        .filter_map(|tweak| {
            let actions = tweak.actions_for(profile.choice(&tweak.id))?;
            Some(Claimant { id: &tweak.id, title: &tweak.title, actions })
        });
    let customs = profile.custom.iter().filter(|custom| custom.enabled).map(|custom| Claimant {
        id: &custom.id,
        title: &custom.title,
        actions: Cow::Borrowed(std::slice::from_ref(&custom.action)),
    });
    tweaks.chain(customs).collect()
}

fn entry_names(tweaks: &[&Tweak]) -> Vec<EntryName> {
    tweaks
        .iter()
        .map(|tweak| EntryName { id: tweak.id.clone(), title: tweak.title.clone() })
        .collect()
}

/// The changes that turn every tweak of `ids` on, at its default choice, or
/// off.
fn turned(ids: Vec<String>, enabled: bool) -> Vec<TweakChange> {
    let keep = if enabled { Keep::Default } else { Keep::LeaveAlone };
    ids.into_iter().map(|id| TweakChange { id, keep: keep.clone() }).collect()
}

/// The refusal for keeping `tweak` at a `choice` it doesn't offer.
fn unknown_choice(tweak: &Tweak, choice: Option<&str>) -> Option<Response> {
    let key = choice.filter(|key| tweak.choice(key).is_none())?;
    let expected = if tweak.choices.is_empty() {
        "no choice".to_owned()
    } else {
        let keys: Vec<&str> = tweak.choices.iter().map(|choice| choice.key.as_str()).collect();
        keys.join(" | ")
    };
    let message = format!("(choice of {}): expected {expected} | received: {key:?}", tweak.id);
    Some(error(ErrorCode::Invalid, RefusalReason::Invalid(message)))
}

/// The refusal for turning `id` on in `profile`, which it is already in, when
/// an entry it requires is off or kept at another choice than its default.
fn requirement_refusal(catalog: &Catalog, profile: &Profile, id: &str) -> Option<Response> {
    let missing = catalog.unmet_requirements(&profile.enabled, &profile.choices, id);
    let tweak = catalog.get(id).filter(|_| !missing.is_empty())?;
    let reason = RefusalReason::Requires {
        id: id.to_owned(),
        title: tweak.title.clone(),
        missing: entry_names(&missing),
    };
    Some(error(ErrorCode::Invalid, reason))
}

/// The refusal for turning `id` off, or choosing something else than its
/// default, while `profile` still has an entry on that requires it.
fn dependents_refusal(catalog: &Catalog, profile: &Profile, id: &str) -> Option<Response> {
    let mut dependents = catalog.enabled_dependents(&profile.enabled, id);
    dependents.retain(|dependent| {
        let unmet = catalog.unmet_requirements(&profile.enabled, &profile.choices, &dependent.id);
        unmet.iter().any(|required| required.id == id)
    });
    let tweak = catalog.get(id).filter(|_| !dependents.is_empty())?;
    let reason = RefusalReason::RequiredBy {
        id: id.to_owned(),
        title: tweak.title.clone(),
        dependents: entry_names(&dependents),
    };
    Some(error(ErrorCode::Invalid, reason))
}

/// Why the entry of `clash` asked for can't be on beside the other: the
/// first of the pair when `subject_first`, else the second. The value itself
/// is for the history's detail, not for this refusal.
fn clash_reason(clash: Clash, subject_first: bool) -> RefusalReason {
    let Clash { first_id, first_title, second_id, second_title, .. } = clash;
    if subject_first {
        RefusalReason::Clash {
            id: first_id,
            title: first_title,
            other_id: second_id,
            other_title: second_title,
        }
    } else {
        RefusalReason::Clash {
            id: second_id,
            title: second_title,
            other_id: first_id,
            other_title: first_title,
        }
    }
}

/// Carries a profile written for an older catalog over to this one, and the
/// enforcer's record of what it applied with it. Returns whether the profile
/// changed.
fn migrate(profile: &mut Profile, enforcer: &mut Enforcer) -> bool {
    for (old, new) in RENAMED {
        enforcer.rename_entry(old, new);
    }
    // The setting is already off, so the old entry is forgotten rather than
    // reverted. Whatever the profile says: it may be one this very step saved
    // without the ID, while the unit was still unread (a start with
    // `applied.toml` held), and that start's forget is held in memory only.
    enforcer.forget_entry(RETIRED_FAST_STARTUP_OFF);
    migrate_profile(profile)
}

/// Carries the IDs a profile written for an older catalog enables over to
/// this one: the stored profile at start, and one applied from a file.
/// Returns whether the profile changed.
fn migrate_profile(profile: &mut Profile) -> bool {
    let mut changed = false;
    for (old, new) in RENAMED {
        if !profile.enabled.iter().any(|id| id == old) {
            continue;
        }
        changed = true;
        let choice = profile.choices.remove(*old);
        if profile.enabled.iter().any(|id| id == new) {
            // Both are enabled: the new ID already stands for the old one,
            // and a profile may name an ID only once.
            profile.enabled.retain(|id| id != old);
        } else {
            for id in profile.enabled.iter_mut().filter(|id| id == old) {
                *id = (*new).to_owned();
            }
            if let Some(choice) = choice {
                profile.choices.insert((*new).to_owned(), choice);
            }
        }
    }
    if let Some(at) = profile.enabled.iter().position(|id| id == RETIRED_FAST_STARTUP_OFF) {
        profile.enabled.remove(at);
        // The fast startup switch keeps it off from now on, unless the
        // profile makes its own choice there: that one is newer than the ID.
        if profile.power.fast_startup.is_none() {
            profile.power.enforce = true;
            profile.power.fast_startup = Some(false);
        }
        changed = true;
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mmagent::MmAgentJob;
    use crate::region::{FakeRegionRunner, RegionJob};
    use syspilot_engine::enforcer::{APPLIED_STATE_NAME, HISTORY_STATE_NAME};
    use syspilot_engine::fake::FakeOs;
    use syspilot_engine::fake::{FakePowerOptions, FakeTimeAndLanguage};
    use syspilot_engine::os::{
        Hive, PowerValues, RegValue, USER_INTERNATIONAL_KEY, UserLanguageSettings,
    };
    use syspilot_engine::store::MemoryStateStore;
    use syspilot_proto::action::{Action, RegData, RegistryAction, Scope, Trigger};
    use syspilot_proto::message::{ActionState, EntryStatus, HistoryEvent, HistoryKind, Refusal};
    use syspilot_proto::mmagent::{MmAgentChange, MmAgentFailure};
    use syspilot_proto::power::{BALANCED_PLAN, PowerChange, PowerConfig, power_setting};
    use syspilot_proto::profile::{LoggingConfig, UpdateMode};
    use syspilot_proto::region::RegionChange;

    use crate::testing::{SAVER_PLAN, balanced_when_plugged_in_saver_on_battery};

    const KEY: &str = r"SOFTWARE\SysPilot-Test\Core";
    const CATALOG: &str = r#"
[[tweak]]
id = "other.first"
title = "First scratch value"
summary = "Sets the first scratch value."
level = "simple"
category = "other"
source = "https://learn.microsoft.com/windows/"
[[tweak.action]]
registry = { scope = "machine", key = 'SOFTWARE\SysPilot-Test\Core', name = "First", data = { dword = 1 } }

[[tweak]]
id = "other.clash"
title = "Other first value"
summary = "Sets the first scratch value to something else."
level = "advanced"
category = "other"
source = "https://learn.microsoft.com/windows/"
[[tweak.action]]
registry = { scope = "machine", key = 'SOFTWARE\SysPilot-Test\Core', name = "First", data = { dword = 2 } }

[[tweak]]
id = "other.agree"
title = "Same first value"
summary = "Sets the first scratch value to what the first tweak does."
level = "advanced"
category = "other"
source = "https://learn.microsoft.com/windows/"
[[tweak.action]]
registry = { scope = "machine", key = 'SOFTWARE\SysPilot-Test\Core', name = "First", data = { dword = 1 } }

[[tweak]]
id = "power.scratch-ac"
title = "Scratch power value"
summary = "Sets a scratch power value while plugged in."
level = "advanced"
category = "power"
source = "https://learn.microsoft.com/windows/"
[[tweak.action]]
power = { subgroup = "54533251-82be-4824-96c1-47b60b740d00", setting = "893dee8e-2bef-41e0-89c6-b55d0929964c", ac = 100 }

[[tweak]]
id = "other.future"
title = "Needs a future build"
summary = "Only applies to a later Windows build."
level = "advanced"
category = "other"
min-build = 99999
source = "https://learn.microsoft.com/windows/"
[[tweak.action]]
registry = { scope = "machine", key = 'SOFTWARE\SysPilot-Test\Core', name = "Future", data = { dword = 1 } }

[[tweak]]
id = "security.check"
title = "A posture check"
summary = "Reports whether the check value is set."
level = "advanced"
category = "security"
direction = "hardens"
audit = true
source = "https://learn.microsoft.com/windows/"
[[tweak.action]]
registry = { scope = "machine", key = 'SOFTWARE\SysPilot-Test\Core', name = "Check", data = { dword = 1 } }

[[tweak]]
id = "other.base"
title = "Base"
summary = "Turns a feature on."
level = "simple"
category = "other"
source = "https://learn.microsoft.com/windows/"
[[tweak.action]]
registry = { scope = "machine", key = 'SOFTWARE\SysPilot-Test\Core', name = "Base", data = { dword = 1 } }

[[tweak]]
id = "other.mid"
title = "Mid"
summary = "A setting of the feature."
level = "simple"
category = "other"
requires = ["other.base"]
source = "https://learn.microsoft.com/windows/"
[[tweak.action]]
registry = { scope = "machine", key = 'SOFTWARE\SysPilot-Test\Core', name = "Mid", data = { dword = 1 } }

[[tweak]]
id = "other.top"
title = "Top"
summary = "A setting of the setting."
level = "simple"
category = "other"
requires = ["other.mid"]
source = "https://learn.microsoft.com/windows/"
[[tweak.action]]
registry = { scope = "machine", key = 'SOFTWARE\SysPilot-Test\Core', name = "Top", data = { dword = 1 } }

[[tweak]]
id = "other.pace"
title = "Pace"
summary = "Chooses how often a feature runs."
level = "advanced"
category = "other"
source = "https://learn.microsoft.com/windows/"
[[tweak.action]]
registry = { scope = "machine", key = 'SOFTWARE\SysPilot-Test\Core', name = "Pace", data = { dword = 7 } }
[[tweak.action]]
power = { subgroup = "54533251-82be-4824-96c1-47b60b740d00", setting = "893dee8e-2bef-41e0-89c6-b55d0929964d", ac = 70 }
[[tweak.choice]]
key = "off"
label = "Off"
effect = "The feature never runs."
values = [0, 0]
[[tweak.choice]]
key = "weekly"
label = "Weekly"
effect = "The feature runs once a week."
values = [7, 70]
[[tweak.choice]]
key = "monthly"
label = "Monthly"
effect = "The feature runs once a month."
values = [30, 100]

[[tweak]]
id = "other.paced"
title = "Paced"
summary = "A setting of the feature that has a pace."
level = "advanced"
category = "other"
requires = ["other.pace"]
source = "https://learn.microsoft.com/windows/"
[[tweak.action]]
registry = { scope = "machine", key = 'SOFTWARE\SysPilot-Test\Core', name = "Paced", data = { dword = 1 } }

[[tweak]]
id = "other.pace-clash"
title = "Same pace"
summary = "Sets the pace of the feature to monthly."
level = "advanced"
category = "other"
source = "https://learn.microsoft.com/windows/"
[[tweak.action]]
registry = { scope = "machine", key = 'SOFTWARE\SysPilot-Test\Core', name = "Pace", data = { dword = 30 } }
"#;

    struct Fixture {
        fake: FakeOs,
        power: FakePowerOptions,
        store: MemoryStateStore,
        core: Core<MemoryStateStore>,
    }

    /// A time and language keeper over a fake machine, whose jobs never end.
    fn test_region() -> RegionKeeper {
        let system = syspilot_engine::fake::FakeTimeAndLanguage::default();
        RegionKeeper::new(Box::new(system), Box::new(crate::region::FakeRegionRunner::default()))
    }

    /// Gives `power` the Balanced plan, active, and fast startup on.
    fn balanced_only(power: &FakePowerOptions) {
        power.add_plan(BALANCED_PLAN, "Balanced");
        power.set_switches_externally(true, true);
    }

    /// A core over `fake` and `store` that has run its boot.
    fn booted_core(
        fake: &FakeOs,
        store: &MemoryStateStore,
        console: bool,
    ) -> Core<MemoryStateStore> {
        let catalog = Catalog::parse_all([CATALOG]).unwrap();
        let options = Box::new(fake.power.clone());
        let mut core =
            Core::new(fake.os(), options, test_region(), store.clone(), catalog, 26100, console);
        core.boot();
        core
    }

    impl Fixture {
        fn new() -> Self {
            Self::with_store(MemoryStateStore::default(), FakeOs::default(), true)
        }

        fn with_store(store: MemoryStateStore, fake: FakeOs, console: bool) -> Self {
            // The enforcer's `Os` and the keeper reach the same machine.
            let power = fake.power.clone();
            balanced_only(&power);
            let core = booted_core(&fake, &store, console);
            Self { fake, power, store, core }
        }

        /// A second service run over this machine and state: the same
        /// registry, power options and stored files, nothing else carried
        /// over. The power options stay as they are, so a change made
        /// behind the first run's back is what the new run finds.
        fn restarted_core(&self) -> Core<MemoryStateStore> {
            booted_core(&self.fake, &self.store, true)
        }

        /// [`Fixture::restarted_core`] with the helpers of a fixture.
        fn restarted(&self) -> Self {
            Self {
                fake: self.fake.clone(),
                power: self.power.clone(),
                store: self.store.clone(),
                core: self.restarted_core(),
            }
        }

        fn ok(&mut self, request: Request) -> Effects {
            match self.core.handle(request.clone(), true) {
                (Response::Ok, effects) => effects,
                (other, _) => panic!("expected Ok for {request:?} | received: {other:?}"),
            }
        }

        fn refused(&mut self, request: Request, elevated: bool) -> Refusal {
            match self.core.handle(request.clone(), elevated) {
                (Response::Refused(error), effects) => {
                    assert_eq!(effects, Effects::default(), "a refused request has no effect");
                    error
                }
                (other, _) => panic!("expected an error for {request:?} | received: {other:?}"),
            }
        }

        fn history(&mut self) -> Vec<HistoryEvent> {
            self.history_with_limit(50)
        }

        fn history_with_limit(&mut self, limit: u32) -> Vec<HistoryEvent> {
            match self.core.handle(Request::History { limit }, true) {
                (Response::History(events), _) => events,
                (other, _) => panic!("expected History | received: {other:?}"),
            }
        }

        fn status(&mut self, id: &str) -> EntryStatus {
            let (Response::States(states), _) = self.core.handle(Request::States, false) else {
                panic!("expected States");
            };
            states.into_iter().find(|status| status.id == id).expect("the entry has a status")
        }

        fn value(&self, name: &str) -> Option<RegValue> {
            self.fake.registry.value(&Hive::Machine, KEY, name)
        }
    }

    fn custom(id: &str, enabled: bool) -> CustomAction {
        CustomAction {
            id: id.into(),
            title: "Scratch".into(),
            enabled,
            action: Action::Registry(RegistryAction {
                scope: Scope::Machine,
                key: KEY.into(),
                name: "Custom".into(),
                data: RegData::Dword(5),
            }),
            triggers: vec![],
        }
    }

    fn set_tweak(id: &str, enabled: bool) -> Request {
        Request::SetTweak { id: id.into(), enabled }
    }

    fn set_tweaks(ids: &[&str], enabled: bool) -> Request {
        Request::SetTweaks { ids: ids.iter().map(|id| (*id).to_owned()).collect(), enabled }
    }

    fn choose(id: &str, choice: &str) -> TweakChange {
        TweakChange { id: id.into(), keep: Keep::Choice(choice.into()) }
    }

    /// The value the pace of the test catalog has, and the choice reported.
    fn pace(fixture: &mut Fixture) -> (Option<RegValue>, Option<String>) {
        (fixture.value("Pace"), fixture.status("other.pace").choice)
    }

    fn at_pace(value: u32, choice: &str) -> (Option<RegValue>, Option<String>) {
        (Some(RegValue::from_dword(value)), Some(choice.to_owned()))
    }

    #[test]
    fn a_tweak_turned_on_without_a_choice_keeps_its_default() {
        let mut fixture = Fixture::new();
        assert_eq!(pace(&mut fixture), (None, None), "(off): expected no choice reported");
        fixture.ok(set_tweak("other.pace", true));
        assert_eq!(pace(&mut fixture), at_pace(7, "weekly"));
        assert!(fixture.core.profile().choices.is_empty(), "(default): expected none stored");
        fixture.ok(set_tweak("other.first", true));
        assert_eq!(fixture.status("other.first").choice, None, "(an entry without choices)");
    }

    #[test]
    fn another_choice_replaces_the_value_and_leaving_it_alone_puts_the_first_one_back() {
        let mut fixture = Fixture::new();
        let before = RegValue::from_dword(3);
        fixture.fake.registry.set_external(&Hive::Machine, KEY, "Pace", Some(before.clone()));
        for (choice, value) in [("monthly", 30), ("off", 0), ("weekly", 7)] {
            let effects = fixture.ok(Request::ChangeTweaks(vec![choose("other.pace", choice)]));
            assert!(effects.states && effects.profile, "({choice}): expected both told changed");
            assert_eq!(pace(&mut fixture), at_pace(value, choice), "({choice})");
            assert_eq!(fixture.status("other.pace").state, ActionState::Compliant, "({choice})");
        }
        let leave = TweakChange { id: "other.pace".into(), keep: Keep::LeaveAlone };
        fixture.ok(Request::ChangeTweaks(vec![leave]));
        assert_eq!(
            pace(&mut fixture),
            (Some(before), None),
            "(left alone): expected what was there before the first choice"
        );
        assert!(fixture.core.profile().choices.is_empty(), "(left alone): expected none stored");
    }

    #[test]
    fn a_choice_that_equals_the_original_is_kept_without_a_second_history_line() {
        let mut fixture = Fixture::new();
        let monthly = Some(RegValue::from_dword(30));
        fixture.fake.registry.set_external(&Hive::Machine, KEY, "Pace", monthly);
        fixture.ok(Request::ChangeTweaks(vec![choose("other.pace", "off")]));
        fixture.ok(Request::ChangeTweaks(vec![choose("other.pace", "monthly")]));
        assert_eq!(pace(&mut fixture), at_pace(30, "monthly"));
        let kinds: Vec<_> = fixture.history().into_iter().map(|event| event.kind).collect();
        let changed =
            |kind: &HistoryKind| matches!(kind, HistoryKind::Applied | HistoryKind::Reverted);
        assert_eq!(
            kinds.iter().filter(|kind| changed(kind)).count(),
            2,
            "(history): expected off applied and put back, no more | received: {kinds:?}"
        );
        let other = Some(RegValue::from_dword(1));
        fixture.fake.registry.set_external(&Hive::Machine, KEY, "Pace", other);
        let mut fixture = fixture.restarted();
        assert_eq!(pace(&mut fixture), at_pace(30, "monthly"), "(changed): expected it restored");
    }

    #[test]
    fn turning_a_tweak_on_again_goes_back_to_its_default_choice() {
        let mut fixture = Fixture::new();
        fixture.ok(Request::ChangeTweaks(vec![choose("other.pace", "monthly")]));
        fixture.ok(set_tweak("other.pace", true));
        assert_eq!(pace(&mut fixture), at_pace(7, "weekly"));
    }

    #[test]
    fn a_choice_survives_a_restart_and_is_restored_when_changed_back() {
        let mut fixture = Fixture::new();
        fixture.ok(Request::ChangeTweaks(vec![choose("other.pace", "monthly")]));
        let other = Some(RegValue::from_dword(1));
        fixture.fake.registry.set_external(&Hive::Machine, KEY, "Pace", other);
        let mut fixture = fixture.restarted();
        assert_eq!(pace(&mut fixture), at_pace(30, "monthly"), "(changed while stopped)");
    }

    #[test]
    fn a_choice_the_tweak_does_not_have_is_refused_with_those_it_has() {
        let mut fixture = Fixture::new();
        for (id, expected) in
            [("other.pace", "off | weekly | monthly"), ("other.first", "no choice")]
        {
            let message = format!("(choice of {id}): expected {expected} | received: \"yearly\"");
            let error = fixture.refused(Request::ChangeTweaks(vec![choose(id, "yearly")]), true);
            assert_eq!(error.reason, RefusalReason::Invalid(message.clone()));
            let profile = Profile {
                enabled: vec![id.into()],
                choices: [(id.to_owned(), "yearly".to_owned())].into(),
                ..Profile::default()
            };
            let error = fixture.refused(Request::SetProfile(profile), true);
            assert_eq!(error.reason, RefusalReason::Invalid(message), "(profile with {id})");
        }
    }

    #[test]
    fn two_different_changes_to_one_tweak_are_refused() {
        let mut fixture = Fixture::new();
        let both = vec![choose("other.pace", "off"), choose("other.pace", "monthly")];
        let error = fixture.refused(Request::ChangeTweaks(both), true);
        assert_eq!(
            error.reason,
            RefusalReason::Invalid(
                "(request): expected one change per tweak | received: other.pace".into()
            )
        );
        let twice = vec![choose("other.pace", "off"), choose("other.pace", "off")];
        fixture.ok(Request::ChangeTweaks(twice));
        assert_eq!(fixture.core.profile().enabled, ["other.pace"], "(the same change twice)");
    }

    #[test]
    fn changing_what_is_kept_needs_an_administrator() {
        let mut fixture = Fixture::new();
        let error =
            fixture.refused(Request::ChangeTweaks(vec![choose("other.pace", "off")]), false);
        assert_eq!(error.code, ErrorCode::AccessDenied);
        assert_eq!(fixture.value("Pace"), None);
    }

    /// What builds on an entry builds on its default choice: with any other,
    /// it would be on and do nothing.
    #[test]
    fn a_requirement_is_met_by_the_default_choice_only() {
        let mut fixture = Fixture::new();
        fixture.ok(Request::ChangeTweaks(vec![choose("other.pace", "off")]));
        let error = fixture.refused(set_tweak("other.paced", true), true);
        assert!(
            matches!(&error.reason, RefusalReason::Requires { missing, .. }
                if *missing == [named("other.pace", "Pace")]),
            "(paced with the pace off): expected the pace named | received: {error:?}"
        );
        // Naming the default is the same as naming none.
        let weekly = vec![
            choose("other.pace", "weekly"),
            TweakChange { id: "other.paced".into(), keep: Keep::Default },
        ];
        fixture.ok(Request::ChangeTweaks(weekly));
        assert_eq!(fixture.value("Paced"), Some(RegValue::from_dword(1)));

        let error = fixture.refused(Request::ChangeTweaks(vec![choose("other.pace", "off")]), true);
        assert!(
            matches!(&error.reason, RefusalReason::RequiredBy { dependents, .. }
                if *dependents == [named("other.paced", "Paced")]),
            "(pace off with paced on): expected paced named | received: {error:?}"
        );
        let together = vec![
            choose("other.pace", "off"),
            TweakChange { id: "other.paced".into(), keep: Keep::LeaveAlone },
        ];
        fixture.ok(Request::ChangeTweaks(together));
        assert_eq!((fixture.value("Paced"), pace(&mut fixture)), (None, at_pace(0, "off")));
    }

    #[test]
    fn whether_two_tweaks_clash_depends_on_the_choice() {
        let mut fixture = Fixture::new();
        fixture.ok(Request::ChangeTweaks(vec![choose("other.pace", "monthly")]));
        fixture.ok(set_tweak("other.pace-clash", true));
        let error = fixture.refused(Request::ChangeTweaks(vec![choose("other.pace", "off")]), true);
        assert_refused_as_a_clash(
            error,
            "Pace sets the same setting as Same pace, but to something else. Turn Same pace off \
             first.",
            "another pace than the one both set",
        );
        assert_eq!(pace(&mut fixture), at_pace(30, "monthly"), "(refused): expected no change");
    }

    /// A profile another version saved: nothing is applied in place of a
    /// choice this catalog doesn't have, and the entry says so.
    #[test]
    fn a_stored_choice_this_catalog_does_not_have_waits() {
        let store = MemoryStateStore::default();
        let stored = Profile {
            enabled: vec!["other.pace".into()],
            choices: [("other.pace".to_owned(), "yearly".to_owned())].into(),
            ..Profile::default()
        };
        store.save(PROFILE_NAME, &stored.to_toml()).unwrap();
        let mut fixture = Fixture::with_store(store, FakeOs::default(), true);
        assert_eq!(pace(&mut fixture), (None, None));
        let status = fixture.status("other.pace");
        assert!(status.enabled, "(other.pace): expected it still on in the profile");
        assert_eq!(
            status.state,
            ActionState::NotApplicable {
                reason: Inapplicable::ChoiceMissing { choice: "yearly".into() }
            }
        );
        // The user gets out of it by choosing one that exists.
        fixture.ok(Request::ChangeTweaks(vec![choose("other.pace", "off")]));
        assert_eq!(pace(&mut fixture), at_pace(0, "off"));
    }

    fn named(id: &str, title: &str) -> EntryName {
        EntryName { id: id.into(), title: title.into() }
    }

    #[test]
    fn a_tweak_is_not_turned_on_without_what_it_requires() {
        let mut fixture = Fixture::new();
        let error = fixture.refused(set_tweak("other.top", true), true);
        assert_eq!(
            (error.code, error.reason),
            (
                ErrorCode::Invalid,
                RefusalReason::Requires {
                    id: "other.top".into(),
                    title: "Top".into(),
                    missing: vec![named("other.base", "Base"), named("other.mid", "Mid")],
                }
            ),
            "(top alone): expected the whole chain named, each after its own requirement"
        );
        assert_eq!(fixture.value("Top"), None, "(refused): expected nothing written");
        assert!(!fixture.status("other.top").enabled);

        fixture.ok(set_tweak("other.base", true));
        let error = fixture.refused(set_tweak("other.top", true), true);
        assert_eq!(
            error.reason,
            RefusalReason::Requires {
                id: "other.top".into(),
                title: "Top".into(),
                missing: vec![named("other.mid", "Mid")],
            },
            "(top with base on): expected only what is still off"
        );
    }

    #[test]
    fn a_tweak_and_what_it_requires_go_on_as_one_change_in_any_order() {
        let mut fixture = Fixture::new();
        fixture.ok(set_tweaks(&["other.top", "other.base", "other.mid"], true));
        for name in ["Base", "Mid", "Top"] {
            assert_eq!(fixture.value(name), Some(RegValue::from_dword(1)), "({name})");
        }
        let saved = Profile::parse(&fixture.store.load(PROFILE_NAME).unwrap()).unwrap();
        assert_eq!(saved.enabled, ["other.top", "other.base", "other.mid"]);
    }

    #[test]
    fn several_tweaks_with_one_refused_change_nothing() {
        let mut fixture = Fixture::new();
        let error = fixture.refused(set_tweaks(&["other.first", "other.mid"], true), true);
        assert!(
            matches!(&error.reason, RefusalReason::Requires { id, .. } if id == "other.mid"),
            "(first and mid, base off): expected mid's requirement named | received: {error:?}"
        );
        assert_eq!(fixture.value("First"), None, "(the tweak that was fine): expected it off too");
        assert!(!fixture.status("other.first").enabled);
        let error = fixture.refused(set_tweaks(&["other.first", "other.none"], true), true);
        assert_eq!(error.reason, RefusalReason::NoTweak { id: "other.none".into() });
        assert!(!fixture.status("other.first").enabled);
    }

    #[test]
    fn a_required_tweak_is_not_turned_off_while_another_needs_it() {
        let mut fixture = Fixture::new();
        fixture.ok(set_tweaks(&["other.base", "other.mid", "other.top"], true));
        let error = fixture.refused(set_tweak("other.base", false), true);
        assert_eq!(
            (error.code, error.reason),
            (
                ErrorCode::Invalid,
                RefusalReason::RequiredBy {
                    id: "other.base".into(),
                    title: "Base".into(),
                    dependents: vec![named("other.mid", "Mid"), named("other.top", "Top")],
                }
            ),
            "(base off with mid and top on): expected both named"
        );
        assert_eq!(fixture.value("Base"), Some(RegValue::from_dword(1)), "(refused): still set");

        // The entry at the end of the chain needs nobody's leave.
        fixture.ok(set_tweak("other.top", false));
        fixture.ok(set_tweaks(&["other.base", "other.mid"], false));
        for name in ["Base", "Mid", "Top"] {
            assert_eq!(fixture.value(name), None, "({name}): expected it put back");
        }
    }

    #[test]
    fn a_profile_with_a_tweak_but_not_what_it_requires_is_refused() {
        let mut fixture = Fixture::new();
        let lacking = Profile { enabled: vec!["other.mid".into()], ..Profile::default() };
        let error = fixture.refused(Request::SetProfile(lacking), true);
        assert_eq!(
            error.reason,
            RefusalReason::Requires {
                id: "other.mid".into(),
                title: "Mid".into(),
                missing: vec![named("other.base", "Base")],
            }
        );
        let whole = Profile {
            enabled: vec!["other.mid".into(), "other.base".into()],
            ..Profile::default()
        };
        fixture.ok(Request::SetProfile(whole));
        assert_eq!(fixture.value("Mid"), Some(RegValue::from_dword(1)));
    }

    /// A profile saved before an entry had a requirement: the service turns
    /// nothing on for the user. The entry waits, says for what, and is
    /// applied once the other is on.
    #[test]
    fn a_stored_tweak_whose_requirement_is_off_waits_and_says_for_what() {
        let store = MemoryStateStore::default();
        let stored = Profile { enabled: vec!["other.mid".into()], ..Profile::default() };
        store.save(PROFILE_NAME, &stored.to_toml()).unwrap();
        let mut fixture = Fixture::with_store(store, FakeOs::default(), true);

        assert_eq!(fixture.value("Mid"), None, "(requirement off): expected mid not applied");
        assert_eq!(fixture.value("Base"), None, "(requirement off): expected base left alone");
        let status = fixture.status("other.mid");
        assert!(status.enabled, "(mid): expected it still on in the profile");
        assert_eq!(
            status.state,
            ActionState::NotApplicable {
                reason: Inapplicable::RequirementOff {
                    id: "other.base".into(),
                    title: "Base".into()
                }
            }
        );

        fixture.ok(set_tweak("other.base", true));
        assert_eq!(fixture.value("Mid"), Some(RegValue::from_dword(1)), "(base on): mid applied");
        assert_eq!(fixture.status("other.mid").state, ActionState::Compliant);
    }

    /// The other way out of the same state: the waiting entry is turned off.
    #[test]
    fn a_waiting_tweak_can_be_turned_off() {
        let store = MemoryStateStore::default();
        let stored = Profile { enabled: vec!["other.mid".into()], ..Profile::default() };
        store.save(PROFILE_NAME, &stored.to_toml()).unwrap();
        let mut fixture = Fixture::with_store(store, FakeOs::default(), true);
        fixture.ok(set_tweak("other.mid", false));
        assert!(!fixture.status("other.mid").enabled);
        assert_eq!(fixture.value("Mid"), None);
    }

    #[test]
    fn enabling_a_tweak_applies_it_and_persists_the_profile() {
        let mut fixture = Fixture::new();
        let effects = fixture.ok(set_tweak("other.first", true));
        assert_eq!(
            effects,
            Effects { states: true, profile: true, ..Effects::default() },
            "(enabling other.first): expected the states and the profile told changed"
        );
        assert_eq!(fixture.value("First"), Some(RegValue::from_dword(1)));
        assert!(fixture.status("other.first").enabled);
        let saved = Profile::parse(&fixture.store.load(PROFILE_NAME).unwrap()).unwrap();
        assert_eq!(saved.enabled, ["other.first"]);

        fixture.ok(set_tweak("other.first", false));
        assert_eq!(fixture.value("First"), None, "it did not exist before");
        assert!(!fixture.status("other.first").enabled);
    }

    /// A change that touches nothing the states show must not wake every
    /// client to read them again.
    #[test]
    fn a_change_that_leaves_the_states_as_they_were_does_not_tell_them_changed() {
        let mut fixture = Fixture::new();
        let logging = LoggingConfig { enabled: true, ..LoggingConfig::default() };
        let setting = tuning_setting("gpu.amd-699f.bus-3", -20);
        let unrelated = [
            ("logging", Request::SetLogging(logging)),
            ("updates", Request::SetUpdates(UpdateMode::Automatic)),
            ("tuning", Request::SetTuning(vec![setting])),
            ("fans", Request::SetFans(Vec::new())),
            ("turning off what was never on", set_tweak("other.first", false)),
        ];
        for (name, request) in unrelated {
            let effects = fixture.ok(request);
            assert!(
                effects.profile && !effects.states,
                "({name}): expected the profile saved and the states not told | received: {effects:?}"
            );
        }
    }

    #[test]
    fn a_change_to_what_the_states_show_tells_them_changed_though_nothing_applies() {
        let mut fixture = Fixture::new();
        // Reconcile has nothing to apply for an entry that is off, and the
        // states still list it.
        let effects = fixture.ok(Request::PutCustom(custom("custom.scratch", false)));
        assert!(
            effects.states,
            "(custom action added, off): expected the states told | {effects:?}"
        );

        let effects = fixture.ok(set_tweak("other.first", true));
        assert!(effects.states, "(tweak on): expected the states told | received: {effects:?}");
        let effects = fixture.ok(set_tweak("other.first", false));
        assert!(effects.states, "(tweak off): expected the states told | received: {effects:?}");
    }

    #[test]
    fn enabling_twice_keeps_one_profile_entry() {
        let mut fixture = Fixture::new();
        fixture.ok(set_tweak("other.first", true));
        fixture.ok(set_tweak("other.first", true));
        assert_eq!(fixture.core.profile().enabled, ["other.first"]);
    }

    /// A history another program holds open at start was read as empty, and
    /// the first change replaced it. A clear asked meanwhile is refused too:
    /// the lines in memory are only part of the history.
    #[test]
    fn a_history_held_at_start_is_kept_and_cannot_be_cleared_until_it_is_read() {
        let mut fixture = Fixture::new();
        fixture.core.enforcer().note("test", HistoryKind::Applied, "an old line");
        let stored = fixture.store.bytes(HISTORY_STATE_NAME);
        let saved_text = String::from_utf8_lossy(stored.as_deref().unwrap_or_default());
        assert!(
            saved_text.contains("an old line"),
            "(history.toml after a line): expected it saved with `an old line` | received: {saved_text:?}"
        );
        fixture.store.make_unreadable(HISTORY_STATE_NAME, true);

        let mut held = fixture.restarted();
        held.ok(set_tweak("other.first", true));
        let error = held.refused(Request::ClearHistory, true);

        assert_eq!(error.code, ErrorCode::Failed, "(clear of a history that can't be read)");
        assert!(
            error.to_string().contains("history.toml couldn't be read"),
            "(clear of a history that can't be read): expected the reason | received: {}",
            error
        );
        assert_eq!(
            fixture.store.bytes(HISTORY_STATE_NAME),
            stored,
            "(history.toml after a change while it can't be read): expected it untouched"
        );
        let problems: Vec<String> = held.core.problems().iter().map(ToString::to_string).collect();
        assert!(
            problems.iter().any(|problem| problem.contains("the saved history isn't replaced")),
            "(problems while the history can't be read): expected one saying so | received: {problems:?}"
        );
        let lines = held.history();
        assert!(
            lines.iter().any(|line| line.id == "other.first"),
            "(history shown while the file can't be read): expected the new lines | received: {lines:?}"
        );
    }

    #[test]
    fn every_privileged_request_is_refused_without_elevation() {
        let mut fixture = Fixture::new();
        // The keeper's machine and runner, kept to see that nothing reached them.
        let system = FakeTimeAndLanguage::default();
        let runner = FakeRegionRunner::default();
        fixture.core.region = RegionKeeper::new(Box::new(system.clone()), Box::new(runner.clone()));
        let privileged = [
            Request::Profile,
            Request::History { limit: 10 },
            set_tweak("other.first", true),
            Request::PutCustom(custom("custom.x", true)),
            Request::RemoveCustom { id: "custom.x".into() },
            Request::Reapply { id: "other.first".into() },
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
            Request::ChangePower(PowerChange::Hibernation(false)),
            Request::ApplyPower,
            Request::ChangeRegion(RegionChange::Enforce(true)),
            Request::ApplyRegion,
        ];
        for request in privileged {
            assert!(
                request.requires_elevation(),
                "(request): expected {request:?} to require elevation"
            );
            let asked = format!("{request:?}");
            let error = fixture.refused(request, false);
            assert_eq!(
                error,
                Refusal::new(ErrorCode::AccessDenied, RefusalReason::NeedsAdmin),
                "(without elevation, {asked}): expected the administrator refusal"
            );
        }
        assert_eq!(fixture.fake.registry.engine_writes(), 0);
        assert_eq!(fixture.power.writes(), 0, "(power options): expected nothing written");
        assert_eq!(system.writes(), 0, "(time and language): expected nothing written");
        let started = runner.started();
        assert!(started.is_empty(), "(time and language): expected no job | received: {started:?}");
        assert_eq!(fixture.store.load(PROFILE_NAME), None, "nothing was saved");
    }

    #[test]
    fn open_requests_work_without_elevation() {
        let mut fixture = Fixture::new();
        assert!(matches!(fixture.core.handle(Request::Catalog, false).0, Response::Catalog(_)));
        assert!(matches!(fixture.core.handle(Request::States, false).0, Response::States(_)));
    }

    #[test]
    fn unknown_audit_and_inapplicable_tweaks_cannot_be_enabled() {
        let mut fixture = Fixture::new();
        assert_eq!(fixture.refused(set_tweak("other.nope", true), true).code, ErrorCode::NotFound);
        let audit = fixture.refused(set_tweak("security.check", true), true);
        assert_eq!(audit.code, ErrorCode::Invalid);
        assert_eq!(audit.to_string(), "A posture check is a check and can't be turned on.");
        // A whole profile that turns a check on is refused in the same words.
        let with_check = Profile { enabled: vec!["security.check".into()], ..Profile::default() };
        let audit_profile = fixture.refused(Request::SetProfile(with_check), true);
        assert_eq!(
            audit_profile.to_string(),
            "(profile.enabled): security.check is a check and can't be turned on"
        );
        let future = fixture.refused(set_tweak("other.future", true), true);
        assert_eq!(future.code, ErrorCode::Unsupported);
        assert_eq!(
            future.to_string(),
            "Needs a future build: needs Windows build 99999 or later (this is build 26100)."
        );
        assert!(fixture.core.profile().enabled.is_empty());
        assert!(matches!(fixture.status("other.future").state, ActionState::NotApplicable { .. }));
    }

    #[test]
    fn custom_action_lifecycle() {
        let mut fixture = Fixture::new();
        fixture.ok(Request::PutCustom(custom("custom.scratch", true)));
        assert_eq!(fixture.value("Custom"), Some(RegValue::from_dword(5)));
        assert_eq!(fixture.status("custom.scratch").state, ActionState::Compliant);

        // Replacing with a disabled definition reverts it.
        fixture.ok(Request::PutCustom(custom("custom.scratch", false)));
        assert_eq!(fixture.value("Custom"), None);
        assert_eq!(fixture.core.profile().custom.len(), 1);

        fixture.ok(Request::PutCustom(custom("custom.scratch", true)));
        fixture.ok(Request::RemoveCustom { id: "custom.scratch".into() });
        assert_eq!(fixture.value("Custom"), None);
        assert!(fixture.core.profile().custom.is_empty());
        let error = fixture.refused(Request::RemoveCustom { id: "custom.scratch".into() }, true);
        assert_eq!(error.code, ErrorCode::NotFound);
    }

    /// What the user is told when `subject` can't be on beside `other`.
    /// How the status names the clash of `other.clash` with `other.first`.
    fn clash_with_first() -> Failure {
        Failure::Clash { first_id: "other.first".into(), first_title: "First scratch value".into() }
    }

    const CLASH_WITH_FIRST: &str = "Other first value sets the same setting as First scratch value, \
                                    but to something else. Turn First scratch value off first.";

    /// A custom action that sets the catalog's scratch value `First` to `data`.
    fn custom_on_first(id: &str, enabled: bool, data: u32) -> CustomAction {
        let mut action = custom(id, enabled);
        action.action = Action::Registry(RegistryAction {
            scope: Scope::Machine,
            key: KEY.into(),
            name: "First".into(),
            data: RegData::Dword(data),
        });
        action
    }

    fn assert_refused_as_a_clash(error: Refusal, message: &str, what: &str) {
        assert!(
            matches!(error.reason, RefusalReason::Clash { .. }),
            "({what}): expected a clash | received: {error:?}"
        );
        assert_eq!(
            (error.code, error.to_string()),
            (ErrorCode::Invalid, message.to_owned()),
            "({what}): expected the refusal to name both entries"
        );
    }

    /// Regression test for #283: two tweaks that set one value to different
    /// data fought until one was contested, with the history blaming another
    /// program.
    #[test]
    fn a_tweak_that_sets_a_value_another_one_sets_differently_is_refused() {
        let mut fixture = Fixture::new();
        fixture.ok(set_tweak("other.first", true));

        let error = fixture.refused(set_tweak("other.clash", true), true);
        assert_refused_as_a_clash(error, CLASH_WITH_FIRST, "turning on other.clash");
        assert_eq!(fixture.core.profile().enabled, ["other.first"], "(profile): nothing saved");
        assert_eq!(fixture.value("First"), Some(RegValue::from_dword(1)), "(value) untouched");

        // Off first, then it can be turned on, and the other is the one refused.
        fixture.ok(set_tweak("other.first", false));
        fixture.ok(set_tweak("other.clash", true));
        assert_eq!(fixture.value("First"), Some(RegValue::from_dword(2)));
        let error = fixture.refused(set_tweak("other.first", true), true);
        assert_refused_as_a_clash(
            error,
            "First scratch value sets the same setting as Other first value, but to something else. \
             Turn Other first value off first.",
            "turning on other.first beside other.clash",
        );
    }

    #[test]
    fn a_tweak_that_sets_the_same_data_is_not_a_clash() {
        let mut fixture = Fixture::new();
        fixture.ok(set_tweak("other.first", true));
        fixture.ok(set_tweak("other.agree", true));
        assert_eq!(fixture.core.profile().enabled, ["other.first", "other.agree"]);
        assert_eq!(fixture.status("other.agree").state, ActionState::Compliant);
    }

    #[test]
    fn a_custom_action_that_sets_a_tweaks_value_differently_is_refused() {
        let mut fixture = Fixture::new();
        fixture.ok(set_tweak("other.first", true));

        let error =
            fixture.refused(Request::PutCustom(custom_on_first("custom.first", true, 9)), true);
        assert_refused_as_a_clash(
            error,
            "Scratch sets the same setting as First scratch value, but to something else. \
             Turn First scratch value off first.",
            "a custom action on First set to 9",
        );
        assert!(fixture.core.profile().custom.is_empty(), "(custom actions): nothing saved");

        // The same data, and a custom action that is off, are no clash.
        fixture.ok(Request::PutCustom(custom_on_first("custom.same", true, 1)));
        fixture.ok(Request::PutCustom(custom_on_first("custom.off", false, 9)));
        // Turning the one that is off on is what clashes.
        let error =
            fixture.refused(Request::PutCustom(custom_on_first("custom.off", true, 9)), true);
        assert_eq!(error.code, ErrorCode::Invalid, "(turning custom.off on)");
    }

    #[test]
    fn a_custom_action_already_on_blocks_a_tweak_that_clashes_with_it() {
        let mut fixture = Fixture::new();
        fixture.ok(Request::PutCustom(custom_on_first("custom.first", true, 9)));
        let error = fixture.refused(set_tweak("other.first", true), true);
        assert_refused_as_a_clash(
            error,
            "First scratch value sets the same setting as Scratch, but to something else. \
             Turn Scratch off first.",
            "turning on other.first beside custom.first",
        );
    }

    #[test]
    fn a_profile_that_holds_a_clashing_pair_is_refused_whole() {
        let mut fixture = Fixture::new();
        let clashing = Profile {
            enabled: vec!["other.first".into(), "other.clash".into()],
            ..Profile::default()
        };
        let error = fixture.refused(Request::SetProfile(clashing), true);
        assert_refused_as_a_clash(error, CLASH_WITH_FIRST, "a profile with both tweaks on");
        assert_eq!(fixture.value("First"), None, "(value): nothing of a refused profile applied");

        let mut with_custom = Profile { enabled: vec!["other.first".into()], ..Profile::default() };
        with_custom.custom.push(custom_on_first("custom.first", true, 9));
        let error = fixture.refused(Request::SetProfile(with_custom), true);
        assert_eq!(error.code, ErrorCode::Invalid, "(a profile with a tweak and a custom action)");

        let agreeing = Profile {
            enabled: vec!["other.first".into(), "other.agree".into()],
            ..Profile::default()
        };
        fixture.ok(Request::SetProfile(agreeing));
        assert_eq!(fixture.value("First"), Some(RegValue::from_dword(1)));
    }

    /// A profile saved before clashing entries were refused: the service
    /// starts, the entry turned on first keeps the value, and the other is
    /// Failed with the reason, so the two never fight.
    #[test]
    fn a_stored_profile_with_a_clashing_pair_starts_without_a_fight() {
        let store = MemoryStateStore::default();
        let stored = Profile {
            enabled: vec!["other.first".into(), "other.clash".into()],
            ..Profile::default()
        };
        store.save(PROFILE_NAME, &stored.to_toml()).unwrap();

        let mut fixture = Fixture::with_store(store, FakeOs::default(), true);
        assert_eq!(fixture.value("First"), Some(RegValue::from_dword(1)), "(value at start)");
        let first = fixture.status("other.first");
        assert_eq!(first.state, ActionState::Compliant, "(other.first): expected it applied");
        let refused = fixture.status("other.clash");
        assert!(refused.enabled, "(other.clash): expected it still turned on in the profile");
        assert_eq!(
            refused.state,
            ActionState::Failed { error: clash_with_first() },
            "(other.clash): expected Failed with the reason"
        );

        // Every kind of evaluation leaves the value alone.
        for event in [TriggerEvent::Resume, TriggerEvent::Boot, TriggerEvent::Timer] {
            fixture.core.trigger(&event);
        }
        assert_eq!(fixture.value("First"), Some(RegValue::from_dword(1)), "(value after triggers)");
        let lines: Vec<(HistoryKind, String)> =
            fixture.history().into_iter().rev().map(|event| (event.kind, event.id)).collect();
        assert_eq!(
            lines,
            [
                (HistoryKind::Failed, "other.clash".to_owned()),
                (HistoryKind::Applied, "other.first".to_owned())
            ],
            "(history): expected the refusal and the one apply, no restore or contest"
        );
        let told = fixture.history()[1].text();
        assert_eq!(
            told,
            format!(r"HKLM\{KEY}\First: {}", clash_with_first()),
            "(history detail): expected the value named there"
        );
        assert!(fixture.core.problems().is_empty(), "(problems): the pair is not a store problem");
    }

    /// Review of #333: each start added the refusal to history.toml again.
    #[test]
    fn a_stored_pair_is_told_once_however_many_times_the_service_starts() {
        let store = MemoryStateStore::default();
        let stored = Profile {
            enabled: vec!["other.first".into(), "other.clash".into()],
            ..Profile::default()
        };
        store.save(PROFILE_NAME, &stored.to_toml()).unwrap();
        let mut fixture = Fixture::with_store(store, FakeOs::default(), true);
        let mut second = fixture.restarted();
        let mut third = second.restarted();

        for (label, run) in [("first start", &mut fixture), ("third start", &mut third)] {
            let told = run
                .history_with_limit(100)
                .into_iter()
                .filter(|event| event.kind == HistoryKind::Failed && event.id == "other.clash")
                .count();
            assert_eq!(
                told, 1,
                "({label}): expected the refusal told once in all | received: {told}"
            );
        }
        assert!(
            matches!(second.status("other.clash").state, ActionState::Failed { .. }),
            "(second start): expected other.clash still Failed"
        );
    }

    /// An entry for the enforcer that sets `First` to `data`, as an older
    /// service that didn't refuse a clash would have applied it.
    fn entry_on_first(id: &str, data: u32) -> Entry {
        let action = Action::Registry(RegistryAction {
            scope: Scope::Machine,
            key: KEY.into(),
            name: "First".into(),
            data: RegData::Dword(data),
        });
        let triggers = vec![vec![Trigger::Boot, Trigger::Change]];
        Entry { id: id.into(), actions: vec![action], triggers, audit: false, not_applicable: None }
    }

    /// Regression test for the review of #333: the entry kept is the one
    /// applied first, not the one the profile lists first. A custom action
    /// set `First` to 9 over 7, then a tweak set it to 1 over 9. Keeping the
    /// tweak would write the custom action's saved 7 over it, and the tweak's
    /// saved 9 would then be all that turning it off restores: the 7 is lost.
    #[test]
    fn the_entry_applied_first_is_kept_so_no_original_is_lost() {
        let mut fixture = Fixture::new();
        fixture.fake.registry.set_external(
            &Hive::Machine,
            KEY,
            "First",
            Some(RegValue::from_dword(7)),
        );
        fixture.ok(Request::PutCustom(custom_on_first("custom.first", true, 9)));
        // What an older service did: apply the tweak on top, with no refusal.
        let entries = vec![entry_on_first("custom.first", 9), entry_on_first("other.first", 1)];
        let enabled = ["custom.first".to_owned(), "other.first".to_owned()];
        fixture.core.enforcer().configure(entries, enabled);
        fixture.core.enforcer().reconcile();
        assert_eq!(fixture.value("First"), Some(RegValue::from_dword(1)), "(older service)");
        // Its profile lists the tweak first, which is what picked the kept
        // entry before the applied order did.
        let stored = Profile {
            enabled: vec!["other.first".into()],
            custom: vec![custom_on_first("custom.first", true, 9)],
            ..Profile::default()
        };
        fixture.store.save(PROFILE_NAME, &stored.to_toml()).unwrap();

        let mut restarted = fixture.restarted();
        assert_eq!(
            restarted.value("First"),
            Some(RegValue::from_dword(9)),
            "(value after the start): expected the entry applied first to keep its data, and the \
             refused tweak's put-back to leave the value the custom action set"
        );
        assert_eq!(
            restarted.status("custom.first").state,
            ActionState::Compliant,
            "(custom.first): expected it kept"
        );
        assert!(
            matches!(restarted.status("other.first").state, ActionState::Failed { .. }),
            "(other.first): expected Failed"
        );
        for event in [TriggerEvent::Resume, TriggerEvent::Boot] {
            restarted.core.trigger(&event);
        }
        let kinds: Vec<HistoryKind> =
            restarted.history().into_iter().rev().map(|event| event.kind).collect();
        assert!(
            !kinds.contains(&HistoryKind::Restored) && !kinds.contains(&HistoryKind::Contested),
            "(history): expected no restore and no contest | received: {kinds:?}"
        );

        restarted.ok(set_tweak("other.first", false));
        restarted.ok(Request::PutCustom(custom_on_first("custom.first", false, 9)));
        assert_eq!(
            restarted.value("First"),
            Some(RegValue::from_dword(7)),
            "(value after both are turned off): expected the original 7 back"
        );
    }

    #[test]
    fn turning_off_the_entry_that_came_first_lets_the_refused_one_apply() {
        let store = MemoryStateStore::default();
        let stored = Profile {
            enabled: vec!["other.first".into(), "other.clash".into()],
            ..Profile::default()
        };
        store.save(PROFILE_NAME, &stored.to_toml()).unwrap();
        let mut fixture = Fixture::with_store(store, FakeOs::default(), true);

        fixture.ok(set_tweak("other.first", false));
        assert_eq!(
            fixture.value("First"),
            Some(RegValue::from_dword(2)),
            "(value): the other applies"
        );
        assert_eq!(fixture.status("other.clash").state, ActionState::Compliant);
    }

    #[test]
    fn invalid_custom_action_is_rejected_with_the_field() {
        let mut fixture = Fixture::new();
        let error = fixture.refused(Request::PutCustom(custom("not-custom", true)), true);
        assert_eq!(
            error,
            Refusal::new(
                ErrorCode::Invalid,
                RefusalReason::Invalid(
                    "(profile.custom[not-custom].id): expected custom.<lowercase-slug> \
                          | received: \"not-custom\""
                        .into()
                )
            ),
            "(custom action not-custom): expected the refusal to name the ID field"
        );
    }

    #[test]
    fn replacing_the_profile_reverts_and_applies_the_difference() {
        let mut fixture = Fixture::new();
        fixture.ok(set_tweak("other.first", true));
        let mut profile = Profile::default();
        profile.custom.push(custom("custom.scratch", true));
        fixture.ok(Request::SetProfile(profile));
        assert_eq!(fixture.value("First"), None, "no longer enabled");
        assert_eq!(fixture.value("Custom"), Some(RegValue::from_dword(5)));
    }

    #[test]
    fn profile_with_unknown_or_audit_ids_is_rejected_whole() {
        let mut fixture = Fixture::new();
        let rejected = [
            (
                "other.nope",
                "(profile.enabled): expected catalog tweak ids | received: \"other.nope\"",
            ),
            (
                "security.check",
                "(profile.enabled): security.check is a check and can't be turned on",
            ),
        ];
        for (id, message) in rejected {
            let profile =
                Profile { enabled: vec!["other.first".into(), id.into()], ..Profile::default() };
            let error = fixture.refused(Request::SetProfile(profile), true);
            assert_eq!(
                error,
                Refusal::new(ErrorCode::Invalid, RefusalReason::Invalid(message.into())),
                "(profile enabling {id}): expected the refusal to name it"
            );
        }
        assert_eq!(fixture.value("First"), None, "nothing from a rejected profile is applied");
    }

    #[test]
    fn logging_settings_are_validated_and_flagged() {
        let mut fixture = Fixture::new();
        let logging = LoggingConfig { enabled: true, ..LoggingConfig::default() };
        let effects = fixture.ok(Request::SetLogging(logging.clone()));
        assert!(effects.logging);
        assert_eq!(fixture.core.profile().logging, logging);

        let invalid = LoggingConfig { interval_secs: 0, ..LoggingConfig::default() };
        let error = fixture.refused(Request::SetLogging(invalid), true);
        assert_eq!(
            error,
            Refusal::new(
                ErrorCode::Invalid,
                RefusalReason::Invalid(
                    "(profile.logging.interval-secs): expected 1..=3600 seconds \
                          | received: \"0\""
                        .into()
                )
            ),
            "(logging interval 0): expected the refusal to name the field"
        );
    }

    #[test]
    fn the_update_mode_is_kept_in_the_profile_and_flagged() {
        let mut fixture = Fixture::new();
        assert_eq!(fixture.core.profile().updates, UpdateMode::Notify, "the default");
        let effects = fixture.ok(Request::SetUpdates(UpdateMode::Automatic));
        assert!(effects.updates && effects.profile);
        let saved = Profile::parse(&fixture.store.load(PROFILE_NAME).unwrap()).unwrap();
        assert_eq!(saved.updates, UpdateMode::Automatic);

        // A whole profile flags it only when it differs.
        let same = Profile { updates: UpdateMode::Automatic, ..Profile::default() };
        assert!(!fixture.ok(Request::SetProfile(same)).updates);
        assert!(fixture.ok(Request::SetProfile(Profile::default())).updates);
    }

    fn tuning_setting(device: &str, limit: i32) -> syspilot_proto::tuning::TuningSetting {
        syspilot_proto::tuning::TuningSetting {
            device: device.into(),
            enabled: true,
            values: [("power-limit".to_owned(), limit)].into(),
        }
    }

    #[test]
    fn tuning_settings_are_kept_in_the_profile_and_flagged() {
        let mut fixture = Fixture::new();
        let setting = tuning_setting("gpu.amd-699f.bus-3", -20);
        let effects = fixture.ok(Request::SetTuning(vec![setting.clone()]));
        assert!(effects.tuning && effects.profile);
        let saved = Profile::parse(&fixture.store.load(PROFILE_NAME).unwrap()).unwrap();
        assert_eq!(saved.tuning, std::slice::from_ref(&setting));

        // A whole profile flags them only when they differ.
        let same = Profile { tuning: vec![setting], ..Profile::default() };
        assert!(!fixture.ok(Request::SetProfile(same)).tuning);
        assert!(fixture.ok(Request::SetProfile(Profile::default())).tuning);
    }

    #[test]
    fn tuning_settings_of_the_wrong_shape_are_rejected_with_the_field() {
        let mut fixture = Fixture::new();
        let twice = vec![tuning_setting("gpu.a", 1), tuning_setting("gpu.a", 2)];
        let error = fixture.refused(Request::SetTuning(twice), true);
        assert_eq!(error.code, ErrorCode::Invalid);
        assert_eq!(
            error.to_string(),
            "(profile.tuning): expected one setting per device | received: \"gpu.a\""
        );
        assert!(fixture.core.profile().tuning.is_empty());
    }

    #[test]
    fn fan_curves_are_refused_while_fan_control_is_off() {
        let mut fixture = Fixture::new();
        fixture.core.fan_control = false;
        let curve = syspilot_proto::profile::FanCurve {
            channel: "fan1".into(),
            enabled: true,
            sources: vec!["cpu.package.temp".into()],
            points: vec![
                syspilot_proto::profile::CurvePoint(40, 30),
                syspilot_proto::profile::CurvePoint(80, 100),
            ],
            hysteresis_c: 3,
            min_duty_pct: 20,
            ramp_pct_per_sec: 10,
        };
        let error = fixture.refused(Request::SetFans(vec![curve]), true);
        assert_eq!(error.code, ErrorCode::Unsupported);
        fixture.ok(Request::SetFans(vec![]));
    }

    #[test]
    fn shutdown_is_honoured_only_in_console_mode() {
        let mut console = Fixture::new();
        assert!(console.ok(Request::Shutdown).stop);

        let mut service =
            Fixture::with_store(MemoryStateStore::default(), FakeOs::default(), false);
        let error = service.refused(Request::Shutdown, true);
        assert_eq!(error.code, ErrorCode::Unsupported);
    }

    #[test]
    fn failed_profile_save_changes_nothing() {
        let mut fixture = Fixture::new();
        fixture.store.fail_saves(true);
        let error = fixture.refused(set_tweak("other.first", true), true);
        assert_eq!(error.code, ErrorCode::Failed);
        assert_eq!(fixture.value("First"), None);
        assert!(fixture.core.profile().enabled.is_empty());
    }

    #[test]
    fn a_change_that_cannot_be_saved_has_no_effect() {
        let logging = LoggingConfig { enabled: true, ..LoggingConfig::default() };
        let tuning = vec![tuning_setting("gpu.amd-699f.bus-3", -20)];
        let everything = Profile {
            logging: logging.clone(),
            updates: UpdateMode::Automatic,
            tuning: tuning.clone(),
            ..Profile::default()
        };
        let mut fixture = Fixture::new();
        fixture.store.fail_saves(true);
        for request in [
            Request::SetLogging(logging),
            Request::SetUpdates(UpdateMode::Automatic),
            Request::SetTuning(tuning),
            Request::SetProfile(everything),
        ] {
            // `refused` also asserts that the effects are empty.
            let error = fixture.refused(request, true);
            assert_eq!(error.code, ErrorCode::Failed);
        }
        assert_eq!(*fixture.core.profile(), Profile::default());
    }

    #[test]
    fn profile_survives_a_restart() {
        let mut fixture = Fixture::new();
        fixture.ok(set_tweak("other.first", true));
        // Something changes the value while the service is down.
        fixture.fake.registry.set_external(
            &Hive::Machine,
            KEY,
            "First",
            Some(RegValue::from_dword(0)),
        );

        let mut restarted = fixture.restarted();
        assert_eq!(restarted.value("First"), Some(RegValue::from_dword(1)), "restored at boot");
        assert!(restarted.status("other.first").enabled);
        assert!(restarted.core.problems().is_empty());
    }

    #[test]
    fn unreadable_profile_is_set_aside_and_everything_is_reverted() {
        let mut fixture = Fixture::new();
        fixture.ok(set_tweak("other.first", true));
        fixture.store.save(PROFILE_NAME, "schema = 1\nenabled = 7").unwrap();

        let restarted = fixture.restarted();
        assert_eq!(restarted.value("First"), None, "nothing is enabled, so it is reverted");
        let problems: Vec<String> =
            restarted.core.problems().iter().map(ToString::to_string).collect();
        assert_eq!(
            problems,
            ["The saved profile couldn't be read and was set aside as profile.rejected.toml; \
              all tweaks were turned off. \
              (profile): TOML parse error at line 2, column 11\n  |\n2 | enabled = 7\n  \
              |           ^\ninvalid type: integer `7`, expected a sequence\n"],
            "(unreadable profile): expected one problem naming the TOML error"
        );
        assert_eq!(
            restarted.store.load(REJECTED_PROFILE_NAME).as_deref(),
            Some("schema = 1\nenabled = 7")
        );
    }

    /// The profile was copied as text over any earlier copy, and the damaged
    /// file stayed where it was for the next change to replace.
    #[test]
    fn a_damaged_profile_is_kept_byte_for_byte_and_an_earlier_copy_is_not_replaced() {
        let mut utf16 = vec![0xFF, 0xFE];
        utf16.extend("schema = 1\n".encode_utf16().flat_map(u16::to_le_bytes));
        let store = MemoryStateStore::default();
        store.save_bytes(PROFILE_NAME, &utf16);

        let mut first = Fixture::with_store(store.clone(), FakeOs::default(), true);
        assert_eq!(
            store.bytes(REJECTED_PROFILE_NAME),
            Some(utf16.clone()),
            "(damaged UTF-16 profile): expected the copy to hold the file's bytes"
        );
        assert_eq!(store.bytes(PROFILE_NAME), None, "(damaged profile): expected it moved");

        // The profile the service saved since is damaged in its turn.
        first.ok(set_tweak("other.first", true));
        store.save_bytes(PROFILE_NAME, b"schema = 1\nenabled = 7");
        let _second = first.restarted();

        assert_eq!(
            store.bytes(REJECTED_PROFILE_NAME),
            Some(utf16),
            "(first copy after a second damaged start): expected it kept"
        );
        assert_eq!(
            store.bytes("profile.rejected.2.toml"),
            Some(b"schema = 1\nenabled = 7".to_vec()),
            "(second copy): expected the second damaged profile under its own name"
        );
    }

    /// A profile that couldn't be read counted as damaged: nothing was
    /// enabled, so the boot reverted every applied tweak, and the next change
    /// saved a new profile over the one that was only held.
    #[test]
    fn a_profile_held_at_start_is_not_replaced_and_nothing_is_reverted_until_it_is_read() {
        let mut first = Fixture::new();
        first.ok(set_tweak("other.first", true));
        let saved = first.store.bytes(PROFILE_NAME);
        let saved_text = String::from_utf8_lossy(saved.as_deref().unwrap_or_default());
        assert!(
            saved_text.contains("other.first"),
            "(profile.toml after a change): expected it saved with other.first enabled | received: {saved_text:?}"
        );
        first.store.make_unreadable(PROFILE_NAME, true);

        let mut held = first.restarted();

        assert!(held.core.profile_unread(), "(profile while it can't be read): expected unread");
        assert_eq!(
            held.value("First"),
            Some(RegValue::from_dword(1)),
            "(value while the profile can't be read): expected the applied tweak left"
        );
        assert_eq!(
            first.store.bytes(PROFILE_NAME),
            saved,
            "(profile.toml while it can't be read): expected it untouched"
        );
        assert_eq!(first.store.bytes(REJECTED_PROFILE_NAME), None, "(copy of an unread profile)");
        let problems: Vec<String> = held.core.problems().iter().map(ToString::to_string).collect();
        assert!(
            problems.len() == 1
                && problems[0].contains("The saved profile can't be read right now"),
            "(problems while the profile can't be read): expected one saying so | received: {problems:?}"
        );
        assert_eq!(
            held.core.enforcer().next_deadline(),
            Some(syspilot_engine::os::Clock::monotonic(&held.fake.clock) + Duration::from_secs(30)),
            "(retry deadline while the profile can't be read): expected one 30 s out"
        );

        // A change is refused before anything is done for it.
        let requests = [
            set_tweak("other.first", false),
            Request::PutCustom(custom("custom.x", true)),
            Request::SetProfile(Profile::default()),
            Request::SetLogging(LoggingConfig::default()),
            Request::SetUpdates(UpdateMode::Automatic),
            Request::ChangePower(PowerChange::Hibernation(false)),
            Request::ChangeRegion(RegionChange::Enforce(true)),
        ];
        for request in requests {
            let asked = format!("{request:?}");
            let error = held.refused(request, true);
            assert!(
                error.code == ErrorCode::Failed
                    && error.to_string().contains("The saved profile can't be read right now"),
                "(change {asked} while the profile can't be read): expected the refusal | received: {error:?}"
            );
        }
        assert_eq!(first.store.bytes(PROFILE_NAME), saved, "(profile.toml after refused changes)");
        assert_eq!(held.power.writes(), 0, "(power options): expected nothing written");

        // Released: the retry deadline reads it, and the tweak is still enabled.
        first.store.make_unreadable(PROFILE_NAME, false);
        first.fake.clock.advance(Duration::from_secs(30));
        let effects = held.core.trigger(&TriggerEvent::Timer);

        assert!(effects.profile, "(effects of the read): expected the profile told changed");
        assert!(
            effects.updates,
            "(effects of the read): expected the update mode handed over, as the host held it off"
        );
        assert!(!held.core.profile_unread(), "(profile once read): expected it read");
        assert_eq!(held.core.profile().enabled, ["other.first"], "(profile once read)");
        assert_eq!(held.value("First"), Some(RegValue::from_dword(1)), "(value once read)");
        assert_eq!(first.store.bytes(PROFILE_NAME), saved, "(profile.toml once read)");
        assert!(held.core.problems().is_empty(), "(problems once read)");
        assert_eq!(held.core.enforcer().next_deadline(), None, "(deadline once read)");
        held.ok(set_tweak("other.first", false));
        assert_eq!(held.value("First"), None, "(value after the change that was refused before)");
    }

    /// Every event that retries unread state reads the profile, not only the
    /// deadline.
    #[test]
    fn a_start_a_sign_in_a_wake_and_apply_again_read_an_unread_profile() {
        let events = [
            ("sign-in", TriggerEvent::Logon { sid: "S-1-5-21-1001".into() }),
            ("wake", TriggerEvent::Resume),
            ("apply again", TriggerEvent::Reapply { id: "other.first".into() }),
        ];
        for (name, event) in events {
            let mut first = Fixture::new();
            first.ok(set_tweak("other.first", true));
            first.store.make_unreadable(PROFILE_NAME, true);
            let mut held = first.restarted();
            first.store.make_unreadable(PROFILE_NAME, false);

            held.core.trigger(&event);

            assert_eq!(
                held.core.profile().enabled,
                ["other.first"],
                "(profile after a {name}): expected it read"
            );
        }
    }

    /// The start over the default settings saw the power source and had no
    /// plan to follow, so the same source read as no change once the real
    /// settings came: the wrong plan stayed on until the next plug or unplug.
    #[test]
    fn a_profile_read_late_switches_to_the_plan_for_the_power_source() {
        let mut first = Fixture::new();
        first.power.add_plan(SAVER_PLAN, "Power saver");
        first.ok(Request::ChangePower(balanced_when_plugged_in_saver_on_battery()));
        assert_eq!(
            first.power.active_plan().ok().as_deref(),
            Some(BALANCED_PLAN),
            "(fixture, plugged in): expected the plugged-in plan on"
        );
        first.store.make_unreadable(PROFILE_NAME, true);
        // Unplugged while the service was off, so it starts on battery with
        // the plugged-in plan on.
        first.power.set_on_battery(true);

        let mut held = first.restarted();
        assert_eq!(
            held.power.active_plan().ok().as_deref(),
            Some(BALANCED_PLAN),
            "(plan while the profile can't be read): expected no plan to follow"
        );
        first.store.make_unreadable(PROFILE_NAME, false);
        first.fake.clock.advance(Duration::from_secs(30));
        let effects = held.core.trigger(&TriggerEvent::Timer);

        assert_eq!(
            held.power.active_plan().ok().as_deref(),
            Some(SAVER_PLAN),
            "(plan once the profile is read, on battery): expected the battery plan on"
        );
        assert!(effects.power, "(effects of the read): expected the power status told changed");
        let lines = held.history();
        assert!(
            lines.iter().any(|line| line.text().contains("because the PC is on battery")),
            "(history once the profile is read): expected the switch told | received: {lines:?}"
        );
    }

    /// A damaged profile that can't be kept aside is as unknown as one that
    /// can't be read: the file stays, and nothing is changed until it can be
    /// kept.
    #[test]
    fn a_damaged_profile_that_cannot_be_kept_is_not_replaced_until_it_can_be() {
        let store = MemoryStateStore::default();
        store.save_bytes(PROFILE_NAME, b"schema = 1\nenabled = 7");
        store.fail_keep_aside(true);

        let mut held = Fixture::with_store(store.clone(), FakeOs::default(), true);
        let error = held.refused(set_tweak("other.first", true), true);

        assert_eq!(error.code, ErrorCode::Failed, "(change while the profile can't be kept)");
        assert_eq!(
            store.bytes(PROFILE_NAME),
            Some(b"schema = 1\nenabled = 7".to_vec()),
            "(damaged profile.toml with no copy kept): expected it untouched"
        );
        assert_eq!(store.bytes(REJECTED_PROFILE_NAME), None, "(copy while it can't be kept)");
        assert!(
            error.to_string().contains("a copy couldn't be kept"),
            "(refusal): expected the reason | received: {}",
            error
        );

        // The store keeps copies again: the profile is set aside, and the
        // start the damaged file would have had follows.
        store.fail_keep_aside(false);
        held.fake.clock.advance(Duration::from_secs(30));
        held.core.trigger(&TriggerEvent::Timer);
        assert_eq!(
            store.bytes(REJECTED_PROFILE_NAME),
            Some(b"schema = 1\nenabled = 7".to_vec()),
            "(damaged profile.toml, store working): expected the copy kept"
        );
        let problems: Vec<String> = held.core.problems().iter().map(ToString::to_string).collect();
        assert!(
            problems.len() == 1
                && problems[0].starts_with("The saved profile couldn't be read and was set aside"),
            "(problems after the copy is kept): expected the set-aside report | received: {problems:?}"
        );
        held.ok(set_tweak("other.first", true));
    }

    #[test]
    fn history_limit_is_capped_and_clearable() {
        let mut fixture = Fixture::new();
        // One line more than the cap. The enforcer keeps at most as many
        // lines as one response may hold, so this checks the size of what a
        // client can get back, not which of the two limits dropped a line.
        let cap = HISTORY_LIMIT as usize;
        for count in 0..=cap {
            fixture.core.enforcer().note("test.cap", HistoryKind::Applied, format!("line {count}"));
        }

        let everything = fixture.history_with_limit(u32::MAX);
        assert_eq!(
            everything.len(),
            cap,
            "(history after {} lines, limit u32::MAX): expected the cap of {cap} lines",
            cap + 1
        );
        assert_eq!(everything[0].detail, format!("line {cap}"), "(newest line): expected it first");
        assert_eq!(
            everything[cap - 1].detail,
            "line 1",
            "(oldest line kept): expected line 0 dropped"
        );

        let newest: Vec<String> =
            fixture.history_with_limit(2).into_iter().map(|event| event.detail).collect();
        assert_eq!(
            newest,
            [format!("line {cap}"), format!("line {}", cap - 1)],
            "(history, limit 2): expected the newest two, newest first"
        );

        fixture.ok(Request::ClearHistory);
        let cleared = fixture.history_with_limit(10);
        assert!(cleared.is_empty(), "(cleared history): expected no lines | received: {cleared:?}");
    }

    #[test]
    fn reapply_needs_a_known_entry() {
        let mut fixture = Fixture::new();
        let error = fixture.refused(Request::Reapply { id: "other.nope".into() }, true);
        assert_eq!(error.code, ErrorCode::NotFound);
        fixture.ok(Request::Reapply { id: "other.first".into() });
    }

    #[test]
    fn host_requests_are_not_answered_by_the_core() {
        let mut fixture = Fixture::new();
        let host_requests = [
            Request::Status,
            Request::Sensors,
            Request::Hello { protocol: 1 },
            Request::CheckForUpdate,
            Request::InstallUpdate,
            Request::ApplyTuning,
            Request::RefreshTuning,
        ];
        for request in host_requests {
            let asked = format!("{request:?}");
            let error = fixture.refused(request, true);
            assert_eq!(
                error,
                Refusal::new(
                    ErrorCode::Invalid,
                    RefusalReason::Invalid(
                        "(request): not valid at this point of the connection".into()
                    )
                ),
                "(host request {asked}): expected the core to refuse it"
            );
        }
    }

    #[test]
    fn keeping_the_power_settings_is_stored_and_a_plain_change_is_not() {
        let mut fixture = Fixture::new();
        let effects = fixture.ok(Request::ChangePower(PowerChange::Hibernation(false)));
        assert!(effects.power && !effects.profile, "(plain change): {effects:?}");
        assert_eq!(fixture.core.power_status().hibernation, Some(false), "(turned off)");
        assert!(fixture.core.power_watches().is_empty());
        let unwatched = WatchSpec {
            hive: Hive::Machine,
            key: syspilot_engine::os::HIBERNATION_KEY.into(),
            subtree: false,
        };
        assert!(
            !fixture.core.power_watched(&unwatched),
            "(not kept): expected {unwatched:?} not watched"
        );

        let effects = fixture.ok(Request::ChangePower(PowerChange::Enforce(true)));
        assert!(effects.power && effects.profile, "(keeping): {effects:?}");
        let saved = Profile::parse(&fixture.store.load(PROFILE_NAME).unwrap()).unwrap();
        assert!(saved.power.enforce);
        assert_eq!(saved.power.hibernation, Some(false));
        assert_eq!(fixture.core.power_watches().len(), 3);
        assert!(fixture.core.power_watched(&unwatched), "(kept): expected {unwatched:?} watched");

        // Something turns fast startup off; the service starts again.
        fixture.power.set_switches_externally(false, false);
        let core = fixture.restarted_core();
        assert_eq!(
            core.power_status().fast_startup,
            Some(true),
            "(kept fast startup after a restart): expected it put back on"
        );
    }

    /// A plan added on the Power page copies the tweaked values; it holds the
    /// power tweaks at once and gets its source's originals back on revert.
    #[test]
    fn a_plan_added_on_the_power_page_takes_the_power_tweaks_with_their_originals() {
        const SUBGROUP: &str = "54533251-82be-4824-96c1-47b60b740d00";
        const SETTING: &str = "893dee8e-2bef-41e0-89c6-b55d0929964c";
        let mut fixture = Fixture::new();
        let original = PowerValues { ac: 5, dc: 5 };
        fixture.power.define(BALANCED_PLAN, SUBGROUP, SETTING, original);
        fixture.ok(set_tweak("power.scratch-ac", true));

        let create = PowerChange::CreatePlan { from: BALANCED_PLAN.into(), name: "Quiet".into() };
        fixture.ok(Request::ChangePower(create));
        let listed = fixture.power.plans().unwrap_or_default();
        let copy = &listed
            .iter()
            .find(|plan| plan.name == "Quiet")
            .unwrap_or_else(|| panic!("(plan Quiet): expected it listed | received: {listed:?}"))
            .guid;
        let held = fixture.power.value(copy, SUBGROUP, SETTING).map(|values| values.ac);
        assert_eq!(held, Some(100), "(copy {copy} ac): expected the tweak | received: {held:?}");

        fixture.ok(set_tweak("power.scratch-ac", false));
        let received = fixture.power.value(copy, SUBGROUP, SETTING);
        assert_eq!(
            received,
            Some(original),
            "(copy {copy}): expected Balanced's original {original:?} | received: {received:?}"
        );
    }

    #[test]
    fn a_start_keeps_the_power_settings_an_older_profile_does_not_have() {
        let mut fixture = Fixture::new();
        let screen_off = power_setting("display-off").expect("(display-off): expected a setting");
        fixture.power.define(
            BALANCED_PLAN,
            screen_off.subgroup,
            screen_off.setting,
            PowerValues { ac: 600, dc: 300 },
        );
        fixture.ok(Request::ChangePower(PowerChange::Enforce(true)));
        let complete = fixture.core.profile.clone();
        let value = complete.power.values.first().cloned().unwrap_or_else(|| {
            panic!("(kept values): expected some | received: {:?}", complete.power)
        });
        let mut older = complete.clone();
        older.power.values.remove(0);
        fixture.store.save(PROFILE_NAME, &older.to_toml()).unwrap();

        let started = fixture.restarted_core();

        assert!(
            started.profile.power.values.contains(&value),
            "(profile without {}): expected it recorded | received: {:?}",
            value.setting,
            started.profile.power.values
        );
        let stored = fixture.store.load(PROFILE_NAME).unwrap();
        assert_eq!(
            Profile::parse(&stored).map(|profile| profile.power),
            Ok(started.profile.power.clone()),
            "(stored profile): expected what the service keeps"
        );
    }

    #[test]
    fn what_the_power_settings_do_on_their_own_is_written_to_the_history() {
        let mut fixture = Fixture::new();
        fixture.ok(Request::ChangePower(PowerChange::Enforce(true)));

        let quiet = fixture.core.power_trigger(PowerTrigger::Changed, Instant::now());
        assert_eq!(quiet, Effects::default(), "(nothing changed): expected no effect");
        assert!(fixture.history().is_empty(), "(nothing changed): expected no line");

        fixture.power.set_switches_externally(false, false);
        let effects = fixture.core.power_trigger(PowerTrigger::Changed, Instant::now());
        assert!(
            effects.power && effects.states,
            "(settings put back): expected the status and the history told changed | received: {effects:?}"
        );
        let history = fixture.history();
        let texts: Vec<String> = history.iter().map(HistoryEvent::text).collect();
        let lines: Vec<(&str, HistoryKind, &str)> = history
            .iter()
            .zip(&texts)
            .map(|(event, text)| (event.id.as_str(), event.kind, text.as_str()))
            .collect();
        assert_eq!(
            lines,
            [(
                POWER_HISTORY_ID,
                HistoryKind::Restored,
                "Put back hibernation on and fast startup on after something else made a change"
            )],
            "(settings put back): expected one line under the power ID"
        );

        // The enforcer saved it: the next start of the service lists it too.
        let mut restarted = fixture.restarted_core();
        let (Response::History(after), _) = restarted.handle(Request::History { limit: 10 }, true)
        else {
            panic!("expected History");
        };
        assert_eq!(after, history, "(history after a restart): expected the power line kept");
    }

    /// #293: the keeper evaluates at a start and its watches are armed after
    /// it, so a setting another program changed in between was never seen. A
    /// look at the watches just armed puts it back.
    #[test]
    fn a_power_setting_changed_before_its_watches_were_armed_is_put_back() {
        let mut fixture = Fixture::new();
        fixture.ok(Request::ChangePower(PowerChange::Enforce(true)));
        fixture.core = fixture.restarted_core();
        assert!(fixture.history().is_empty(), "(start, all in place): expected no line");
        // Another program writes before the host arms the watches.
        fixture.power.set_switches_externally(false, false);

        let armed = fixture.core.power_watches();
        let effects = fixture.core.recheck_keepers(&armed, Instant::now());

        assert!(
            effects.power && effects.states,
            "(watches just armed): expected the status and the history told changed | received: {effects:?}"
        );
        let status = fixture.core.power_status();
        assert_eq!(
            (status.hibernation, status.fast_startup),
            (Some(true), Some(true)),
            "(hibernation and fast startup after the watches were armed): expected both put back"
        );
        let history = fixture.history();
        let texts: Vec<String> = history.iter().map(HistoryEvent::text).collect();
        let lines: Vec<(&str, HistoryKind, &str)> = history
            .iter()
            .zip(&texts)
            .map(|(event, text)| (event.id.as_str(), event.kind, text.as_str()))
            .collect();
        assert_eq!(
            lines,
            [(
                POWER_HISTORY_ID,
                HistoryKind::Restored,
                "Put back hibernation on and fast startup on after something else made a change"
            )],
            "(settings put back): expected one line under the power ID"
        );
    }

    #[test]
    fn a_watch_that_is_not_a_power_watch_or_not_new_leaves_the_power_settings_alone() {
        let mut fixture = Fixture::new();
        fixture.ok(Request::ChangePower(PowerChange::Enforce(true)));
        fixture.power.set_switches_externally(false, false);

        let unrelated = WatchSpec { hive: Hive::Machine, key: KEY.into(), subtree: false };
        for armed in [Vec::new(), vec![unrelated]] {
            let effects = fixture.core.recheck_keepers(&armed, Instant::now());
            assert_eq!(
                effects,
                Effects::default(),
                "(armed {armed:?}): expected no look at the power settings"
            );
        }
        let status = fixture.core.power_status();
        assert_eq!(
            (status.hibernation, status.fast_startup),
            (Some(false), Some(false)),
            "(settings changed, no power watch armed): expected them left as they are"
        );
    }

    #[test]
    fn applying_the_power_settings_again_tells_the_history_changed() {
        let mut fixture = Fixture::new();
        fixture.ok(Request::ChangePower(PowerChange::Enforce(true)));

        let effects = fixture.ok(Request::ApplyPower);
        assert!(
            effects.power && !effects.states,
            "(apply again, all in place): expected no new history line | received: {effects:?}"
        );

        fixture.power.set_switches_externally(true, false);
        let effects = fixture.ok(Request::ApplyPower);
        assert!(
            effects.power && effects.states,
            "(apply again, fast startup off): expected the history told | received: {effects:?}"
        );
        assert_eq!(fixture.history()[0].text(), "Put back fast startup on");
    }

    /// Review of #98: importing a profile wrote "Put back …" for settings
    /// the user had just chosen.
    #[test]
    fn a_profile_the_user_imports_is_applied_without_a_history_line() {
        let mut fixture = Fixture::new();
        fixture.ok(Request::ChangePower(PowerChange::Enforce(true)));
        fixture.power.set_switches_externally(true, false);
        let mut profile = fixture.core.profile().clone();
        profile.power.hibernation = Some(false);
        fixture.ok(Request::SetProfile(profile));
        assert_eq!(
            fixture.power.hibernation().ok(),
            Some(false),
            "(profile imported with hibernation off): expected it applied"
        );
        let history = fixture.history();
        assert!(
            history.is_empty(),
            "(profile imported by the user): expected no line | received: {history:?}"
        );
    }

    /// Review of #98: a change whose profile couldn't be saved was undone
    /// by the watch, with a line blaming "something else".
    #[test]
    fn a_power_change_that_could_not_be_saved_is_undone_without_a_history_line() {
        let mut fixture = Fixture::new();
        fixture.ok(Request::ChangePower(PowerChange::Enforce(true)));
        fixture.store.fail_saves(true);
        let (response, effects) =
            fixture.core.handle(Request::ChangePower(PowerChange::Hibernation(false)), true);
        assert!(
            matches!(&response, Response::Refused(error) if error.code == ErrorCode::Failed),
            "(profile not saved): expected a Failed error | received: {response:?}"
        );
        // Windows was written and written back: the page reads it again.
        assert!(effects.power, "(change undone): expected the status told | received: {effects:?}");
        assert_eq!(
            fixture.power.hibernation().ok(),
            Some(true),
            "(change not saved): expected Windows back to the kept value"
        );
        // The registry change the write set off finds everything in place.
        fixture.core.power_trigger(PowerTrigger::Changed, Instant::now());
        let history = fixture.history();
        assert!(
            history.is_empty(),
            "(change not saved, then the watch): expected no line | received: {history:?}"
        );
    }

    /// Review of #122: a language change whose profile couldn't be saved
    /// went on to Windows, as putting things back skipped the user whose
    /// job the change had just started.
    #[test]
    fn a_language_change_that_could_not_be_saved_is_undone() {
        const SID: &str = "S-1-5-21-1-2-3-1001";
        let mut fixture = Fixture::new();
        let system = FakeTimeAndLanguage::default();
        system.set_user_externally(
            SID,
            UserLanguageSettings {
                format: Some("pt-BR".into()),
                ..UserLanguageSettings::default()
            },
        );
        let runner = FakeRegionRunner::default();
        fixture.core.region = RegionKeeper::new(Box::new(system), Box::new(runner.clone()));
        let keep = Request::ChangeRegion(RegionChange::Enforce(true));
        let (response, _) = fixture.core.handle_as(keep, true, Some(SID));
        assert_eq!(response, Response::Ok, "(keep): expected Ok | received: {response:?}");
        fixture.store.fail_saves(true);
        let change = Request::ChangeRegion(RegionChange::Format("en-US".into()));
        let (response, _) = fixture.core.handle_as(change, true, Some(SID));
        assert!(
            matches!(&response, Response::Refused(error) if error.code == ErrorCode::Failed),
            "(profile not saved): expected a Failed error | received: {response:?}"
        );
        let started = runner.started();
        let Some(RegionJob::User { settings, .. }) = started.first().cloned() else {
            panic!("(change): expected its job started | received: {started:?}");
        };
        let outcome = RegionOutcome { job: started[0].clone(), result: Ok(()) };
        fixture.core.region_finished(outcome, Instant::now(), 0);
        let started = runner.started();
        let set_back = started.get(1).and_then(|job| match job {
            RegionJob::User { settings, .. } => settings.format.clone(),
            RegionJob::SyncClock => None,
        });
        assert_eq!(settings.format.as_deref(), Some("en-US"), "(change): expected en-US set");
        assert_eq!(
            set_back.as_deref(),
            Some("pt-BR"),
            "(change not saved): expected the kept format set after it | received: {started:?}"
        );
    }

    /// Regression: the keeper kept naming a user until something asked it to
    /// read them again, so a session logging off, still listed, left the
    /// watch on their language keys open.
    #[test]
    fn a_user_whose_session_ends_has_their_language_keys_unwatched_until_they_sign_in() {
        const SID: &str = "S-1-5-21-1-2-3-1001";
        let mut fixture = Fixture::new();
        fixture.fake.sessions.open(4, SID);
        let system = FakeTimeAndLanguage::default();
        system.set_user_externally(
            SID,
            UserLanguageSettings {
                format: Some("pt-BR".into()),
                ..UserLanguageSettings::default()
            },
        );
        let runner = FakeRegionRunner::default();
        fixture.core.region = RegionKeeper::new(Box::new(system), Box::new(runner));
        let keep = Request::ChangeRegion(RegionChange::Enforce(true));
        let (response, _) = fixture.core.handle_as(keep, true, Some(SID));
        assert_eq!(response, Response::Ok, "(keep): expected Ok | received: {response:?}");
        let user_hive = Hive::User(SID.into());
        let in_user_hive = |watches: Vec<WatchSpec>| watches.iter().any(|w| w.hive == user_hive);
        let language_key = WatchSpec {
            hive: user_hive.clone(),
            key: USER_INTERNATIONAL_KEY.into(),
            subtree: true,
        };
        let watched = |core: &Core<MemoryStateStore>| {
            let listed = in_user_hive(core.region_watches());
            // The event loop asks `region_watched` instead of the list.
            assert_eq!(
                core.region_watched(&language_key),
                listed,
                "(region_watched): expected the answer of region_watches() for {language_key:?}"
            );
            listed
        };
        assert!(watched(&fixture.core), "(signed in): expected the user's language key watched");

        // The session logs off and is still listed, and the keeper still
        // reads the user as signed in.
        assert_eq!(fixture.core.enforcer().session_ended(4), Some(SID.to_owned()));
        assert!(
            in_user_hive(fixture.core.region.watches(&fixture.core.profile.region)),
            "(test setup): expected the keeper still to name the user"
        );
        assert!(
            !watched(&fixture.core),
            "(session logging off): expected no watch under their hive"
        );

        let logon = TriggerEvent::Logon { sid: SID.into() };
        fixture.core.enforcer().trigger(&logon);
        assert!(watched(&fixture.core), "(signed in again): expected their language key watched");
    }

    /// The user whose language settings the tests of the time and language
    /// keeper keep.
    const KEPT_USER: &str = "S-1-5-21-1-2-3-1001";

    /// The language settings of a user who has only a regional format.
    fn format_only(tag: &str) -> UserLanguageSettings {
        UserLanguageSettings { format: Some(tag.into()), ..UserLanguageSettings::default() }
    }

    /// Has `fixture` keep the time settings and the language settings of
    /// [`KEPT_USER`], who is signed in with `settings`. The runner records the
    /// jobs, writes what each sets as it starts and never ends one.
    fn keep_region_of_a_signed_in_user(
        fixture: &mut Fixture,
        settings: UserLanguageSettings,
    ) -> (FakeTimeAndLanguage, FakeRegionRunner) {
        let system = FakeTimeAndLanguage::default();
        system.set_user_externally(KEPT_USER, settings);
        let runner = FakeRegionRunner::writing_to(system.clone());
        fixture.core.region = RegionKeeper::new(Box::new(system.clone()), Box::new(runner.clone()));
        let keep = Request::ChangeRegion(RegionChange::Enforce(true));
        let (response, _) = fixture.core.handle_as(keep, true, Some(KEPT_USER));
        assert_eq!(response, Response::Ok, "(keep): expected Ok | received: {response:?}");
        (system, runner)
    }

    /// The regional format each language job the runner started sets.
    fn formats_set(runner: &FakeRegionRunner) -> Vec<Option<String>> {
        runner
            .started()
            .into_iter()
            .filter_map(|job| match job {
                RegionJob::User { settings, .. } => Some(settings.format),
                RegionJob::SyncClock => None,
            })
            .collect()
    }

    /// Ends the job the runner runs, and each job that starts when one ends,
    /// and returns the format each language job set. The keeper starts one
    /// job at a time and a job queued behind another only starts when that
    /// one ends, so this counts the jobs that would run, not only the one
    /// that runs now.
    fn run_the_jobs_to_their_end(
        fixture: &mut Fixture,
        runner: &FakeRegionRunner,
    ) -> Vec<Option<String>> {
        let mut ended = 0;
        while let Some(job) = runner.started().get(ended).cloned() {
            fixture.core.region_finished(RegionOutcome { job, result: Ok(()) }, Instant::now(), 0);
            ended += 1;
        }
        formats_set(runner)
    }

    /// #293: the keeper evaluates when the user signs in and their watches
    /// are armed after it, so a setting another program changed in between
    /// was never seen. A look at the watches just armed starts the job that
    /// puts it back.
    #[test]
    fn a_language_setting_changed_before_the_users_watches_were_armed_starts_one_job() {
        let mut fixture = Fixture::new();
        let (system, runner) = keep_region_of_a_signed_in_user(&mut fixture, format_only("pt-BR"));
        // The sign-in evaluates and finds everything in place.
        fixture.core.region_trigger(&RegionTrigger::Logon(KEPT_USER.into()), Instant::now());
        assert!(
            runner.started().is_empty(),
            "(jobs at the sign-in, all in place): expected none | received: {:?}",
            runner.started()
        );
        // Another program writes before the host arms the watches.
        system.set_user_externally(KEPT_USER, format_only("en-US"));

        let armed = fixture.core.region_watches();
        let effects = fixture.core.recheck_keepers(&armed, Instant::now());

        assert_eq!(
            run_the_jobs_to_their_end(&mut fixture, &runner),
            [Some("pt-BR".to_owned())],
            "(jobs after the watches were armed): expected one that sets the kept format"
        );
        assert!(effects.region, "(status): expected it told changed | received: {effects:?}");
    }

    /// #297: a user whose job runs is left to it, so a setting another
    /// program writes meanwhile is looked at when the job ends, with the
    /// profile's settings (the keeper keeps no copy). The job's own writes
    /// are in place at its end and start nothing.
    #[test]
    fn a_language_setting_changed_while_the_users_job_runs_is_put_back_when_it_ends() {
        let mut fixture = Fixture::new();
        let (system, runner) = keep_region_of_a_signed_in_user(&mut fixture, format_only("pt-BR"));
        system.set_user_externally(KEPT_USER, format_only("en-US"));
        let changed = RegionTrigger::Changed(Some(KEPT_USER.into()));
        fixture.core.region_trigger(&changed, Instant::now());
        let first = runner.started().first().cloned().expect("(jobs): expected one started");
        // The job set the kept format as it started. While it runs, another
        // program writes its own again.
        system.set_user_externally(KEPT_USER, format_only("en-US"));

        let effects = fixture.core.region_finished(
            RegionOutcome { job: first.clone(), result: Ok(()) },
            Instant::now(),
            0,
        );
        assert_eq!(
            formats_set(&runner),
            [Some("pt-BR".to_owned()), Some("pt-BR".to_owned())],
            "(jobs after the first ended): expected one more that sets the kept format"
        );
        assert!(effects.states, "(history): expected the first job's line | received: {effects:?}");

        let second = runner.started()[1].clone();
        fixture.core.region_finished(
            RegionOutcome { job: second, result: Ok(()) },
            Instant::now(),
            0,
        );
        assert_eq!(
            formats_set(&runner).len(),
            2,
            "(jobs after the second ended with its own writes in place): expected no third"
        );
        let history = fixture.history();
        let texts: Vec<String> = history.iter().map(HistoryEvent::text).collect();
        let lines: Vec<(&str, HistoryKind, &str)> = history
            .iter()
            .zip(&texts)
            .map(|(event, text)| (event.id.as_str(), event.kind, text.as_str()))
            .collect();
        let put_back = (
            REGION_HISTORY_ID,
            HistoryKind::Restored,
            "Put back the regional format after something else made a change",
        );
        assert_eq!(lines, [put_back, put_back], "(history): expected one line for each job");
    }

    /// The sign-in's own run already sets what differs, and a second job for
    /// the same user would run PowerShell as them again for the same thing.
    #[test]
    fn a_watch_armed_while_the_sign_ins_own_job_runs_starts_no_second_job() {
        let mut fixture = Fixture::new();
        let (system, runner) = keep_region_of_a_signed_in_user(&mut fixture, format_only("pt-BR"));
        system.set_user_externally(KEPT_USER, format_only("en-US"));
        fixture.core.region_trigger(&RegionTrigger::Logon(KEPT_USER.into()), Instant::now());
        assert_eq!(formats_set(&runner).len(), 1, "(jobs at the sign-in): expected its own");

        let armed = fixture.core.region_watches();
        for _ in 0..2 {
            fixture.core.recheck_keepers(&armed, Instant::now());
        }

        assert_eq!(
            run_the_jobs_to_their_end(&mut fixture, &runner),
            [Some("pt-BR".to_owned())],
            "(jobs after two looks at the armed watches): expected only the sign-in's"
        );
    }

    #[test]
    fn a_watch_armed_with_every_language_setting_in_place_starts_no_job() {
        let mut fixture = Fixture::new();
        let (_, runner) = keep_region_of_a_signed_in_user(&mut fixture, format_only("pt-BR"));

        let armed = fixture.core.region_watches();
        let effects = fixture.core.recheck_keepers(&armed, Instant::now());

        assert_eq!(effects, Effects::default(), "(nothing to put back): expected no effect");
        assert!(
            runner.started().is_empty(),
            "(jobs): expected none | received: {:?}",
            runner.started()
        );
        assert!(fixture.history().is_empty(), "(history): expected no line");
    }

    /// A user's language key and the key of their display language are two
    /// watches armed together; they are one look, and at most one job.
    #[test]
    fn two_watches_of_one_user_armed_together_start_one_job() {
        let mut fixture = Fixture::new();
        let kept =
            UserLanguageSettings { display_language: Some("en-US".into()), ..format_only("pt-BR") };
        let (system, runner) = keep_region_of_a_signed_in_user(&mut fixture, kept);
        let changed =
            UserLanguageSettings { display_language: Some("pt-BR".into()), ..format_only("en-US") };
        system.set_user_externally(KEPT_USER, changed);

        let user_hive = Hive::User(KEPT_USER.into());
        let armed: Vec<WatchSpec> = fixture
            .core
            .region_watches()
            .into_iter()
            .filter(|watch| watch.hive == user_hive)
            .collect();
        assert_eq!(
            armed.len(),
            2,
            "(test setup): expected the user's two keys | received: {armed:?}"
        );
        fixture.core.recheck_keepers(&armed, Instant::now());

        assert_eq!(
            run_the_jobs_to_their_end(&mut fixture, &runner),
            [Some("pt-BR".to_owned())],
            "(jobs after both watches were armed): expected one"
        );
    }

    #[test]
    fn a_user_who_signed_out_before_their_watches_were_armed_starts_no_job() {
        let mut fixture = Fixture::new();
        let (system, runner) = keep_region_of_a_signed_in_user(&mut fixture, format_only("pt-BR"));
        let armed = fixture.core.region_watches();
        system.sign_out(KEPT_USER);

        fixture.core.recheck_keepers(&armed, Instant::now());

        assert!(
            runner.started().is_empty(),
            "(jobs for a user whose hive is gone): expected none | received: {:?}",
            runner.started()
        );
    }

    /// The time settings are the machine's: their three keys are armed
    /// together, and the look is one, whichever of them are new.
    #[test]
    fn a_time_setting_changed_before_the_machine_watches_were_armed_is_put_back() {
        let mut fixture = Fixture::new();
        let (system, _) = keep_region_of_a_signed_in_user(&mut fixture, format_only("pt-BR"));
        system.set_time_externally("W. Europe Standard Time", false, true);

        let armed: Vec<WatchSpec> = fixture
            .core
            .region_watches()
            .into_iter()
            .filter(|watch| watch.hive == Hive::Machine)
            .collect();
        assert_eq!(
            armed.len(),
            3,
            "(test setup): expected the three time keys | received: {armed:?}"
        );
        let effects = fixture.core.recheck_keepers(&armed, Instant::now());

        // The keeper reports a time zone put back as a line in the history,
        // not as a change of its status.
        assert!(
            effects.states,
            "(watches just armed): expected the history told changed | received: {effects:?}"
        );
        assert_eq!(system.current_time_zone(), "UTC", "(time zone): expected it put back");
        let history = fixture.history();
        let texts: Vec<String> = history.iter().map(HistoryEvent::text).collect();
        let lines: Vec<(&str, HistoryKind, &str)> = history
            .iter()
            .zip(&texts)
            .map(|(event, text)| (event.id.as_str(), event.kind, text.as_str()))
            .collect();
        assert_eq!(
            lines,
            [(
                REGION_HISTORY_ID,
                HistoryKind::Restored,
                "Put back the time zone after something else made a change"
            )],
            "(time zone put back): expected one line under the time and language ID"
        );
    }

    /// #125: a value the next start refuses must never reach the disk, as
    /// that start would refuse the whole profile.
    #[test]
    fn a_profile_the_next_start_would_refuse_is_not_saved() {
        let mut fixture = Fixture::new();
        let before = fixture.store.load(PROFILE_NAME);
        let mut profile = fixture.core.profile.clone();
        profile.region.user_mut("S-1-5-21-1-2-3-1001").format = Some("es-ES_tradnl".into());
        let response = fixture.core.commit(profile, &mut Effects::default());
        assert!(
            matches!(&response, Response::Refused(error) if error.code == ErrorCode::Failed),
            "(format es-ES_tradnl): expected a Failed error | received: {response:?}"
        );
        assert_eq!(
            fixture.store.load(PROFILE_NAME),
            before,
            "(refused profile): expected the saved profile unchanged"
        );
    }

    #[test]
    fn a_change_made_on_the_power_page_is_not_written_to_the_history() {
        let mut fixture = Fixture::new();
        fixture.ok(Request::ChangePower(PowerChange::Enforce(true)));
        fixture.ok(Request::ChangePower(PowerChange::Hibernation(false)));
        fixture.ok(Request::ChangePower(PowerChange::FastStartup(false)));
        let history = fixture.history();
        assert!(
            history.is_empty(),
            "(changes made by the user): expected no line | received: {history:?}"
        );
    }

    #[test]
    fn a_refused_power_change_stores_nothing() {
        let mut fixture = Fixture::new();
        let missing = "00000000-0000-4000-8000-0000000000ff";
        let error = fixture
            .refused(Request::ChangePower(PowerChange::DeletePlan { plan: missing.into() }), true);
        assert_eq!(error.code, ErrorCode::NotFound, "{error}");
        let bad = Request::ChangePower(PowerChange::RenamePlan {
            plan: BALANCED_PLAN.into(),
            name: String::new(),
        });
        assert_eq!(fixture.refused(bad, true).code, ErrorCode::Invalid);
        assert_eq!(fixture.store.load(PROFILE_NAME), None);
    }

    #[test]
    fn a_profile_from_an_older_catalog_keeps_what_it_enabled() {
        let store = MemoryStateStore::default();
        let old = Profile {
            enabled: vec!["performance.power-throttling".into(), RETIRED_FAST_STARTUP_OFF.into()],
            ..Profile::default()
        };
        store.save(PROFILE_NAME, &old.to_toml()).unwrap();
        let fixture = Fixture::with_store(store, FakeOs::default(), true);
        let profile = fixture.core.profile();
        assert_eq!(profile.enabled, ["power.power-throttling"]);
        assert_eq!(
            profile.power,
            PowerConfig { enforce: true, fast_startup: Some(false), ..PowerConfig::default() },
            "(retired fast startup tweak): expected fast startup kept off by the power settings"
        );
        let saved = Profile::parse(&fixture.store.load(PROFILE_NAME).unwrap()).unwrap();
        assert_eq!(saved, *profile, "(carried-over profile): expected it saved");
        assert_eq!(
            fixture.core.power_status().fast_startup,
            Some(false),
            "(fast startup after the carry-over): expected it turned off at boot"
        );
    }

    /// A machine the service before an upgrade left with the retired fast
    /// startup tweak applied (value `Retired` 1, originally 7) and enabled in
    /// the stored profile, and the store that holds both.
    fn the_retired_tweak_applied_before_an_upgrade() -> (FakeOs, MemoryStateStore) {
        let fake = FakeOs::default();
        let store = MemoryStateStore::default();
        fake.registry.set_external(&Hive::Machine, KEY, "Retired", Some(RegValue::from_dword(7)));
        let action = Action::Registry(RegistryAction {
            scope: Scope::Machine,
            key: KEY.into(),
            name: "Retired".into(),
            data: RegData::Dword(1),
        });
        let retired = Entry {
            id: RETIRED_FAST_STARTUP_OFF.into(),
            triggers: vec![action.default_triggers()],
            actions: vec![action],
            audit: false,
            not_applicable: None,
        };
        let mut before =
            Enforcer::new(fake.os(), Box::new(store.clone()), EnforcerConfig::default());
        before.configure(vec![retired], [RETIRED_FAST_STARTUP_OFF.to_owned()]);
        before.reconcile();
        assert_eq!(
            fake.registry.value(&Hive::Machine, KEY, "Retired"),
            Some(RegValue::from_dword(1)),
            "(before the upgrade): expected the retired tweak applied"
        );
        let old = Profile { enabled: vec![RETIRED_FAST_STARTUP_OFF.into()], ..Profile::default() };
        store.save(PROFILE_NAME, &old.to_toml()).unwrap();
        (fake, store)
    }

    /// Asserts that the retired tweak is still applied and nothing reverted it.
    fn assert_the_retired_tweak_is_left_applied(fixture: &mut Fixture, when: &str) {
        assert_eq!(
            fixture.value("Retired"),
            Some(RegValue::from_dword(1)),
            "(retired tweak {when}): expected it forgotten, not reverted"
        );
        let reverted: Vec<_> = fixture
            .history()
            .into_iter()
            .filter(|event| event.kind == HistoryKind::Reverted)
            .collect();
        assert!(
            reverted.is_empty(),
            "(history {when}): expected nothing reverted | received: {reverted:?}"
        );
    }

    /// An upgrade whose start finds `applied.toml` held forgot the retired
    /// tweak against nothing. The unit read later was reverted, which turned
    /// fast startup back on against the power settings that keep it off.
    #[test]
    fn the_retired_fast_startup_unit_is_forgotten_when_the_originals_are_read_late() {
        let (fake, store) = the_retired_tweak_applied_before_an_upgrade();

        // The upgraded service starts while another program holds the file.
        store.make_unreadable(APPLIED_STATE_NAME, true);
        let mut fixture = Fixture::with_store(store.clone(), fake, true);
        store.make_unreadable(APPLIED_STATE_NAME, false);
        fixture.core.enforcer().reconcile();

        assert_the_retired_tweak_is_left_applied(&mut fixture, "after the late read");
    }

    /// The held start saved the migrated profile, which no longer names the
    /// retired tweak. A restart before any late read had nothing to tell it to
    /// forget the unit, so it reverted it.
    #[test]
    fn the_retired_fast_startup_unit_is_forgotten_at_a_restart_after_a_held_start() {
        let (fake, store) = the_retired_tweak_applied_before_an_upgrade();
        store.make_unreadable(APPLIED_STATE_NAME, true);
        let held = Fixture::with_store(store.clone(), fake, true);
        let saved = Profile::parse(&store.load(PROFILE_NAME).unwrap_or_default())
            .map(|profile| profile.enabled)
            .unwrap_or_default();
        assert!(
            !saved.iter().any(|id| id == RETIRED_FAST_STARTUP_OFF),
            "(profile saved by the held start): expected the retired ID gone | received: {saved:?}"
        );

        store.make_unreadable(APPLIED_STATE_NAME, false);
        let mut restarted = held.restarted();

        assert_the_retired_tweak_is_left_applied(&mut restarted, "after a restart");
    }

    #[test]
    fn a_profile_applied_from_an_older_export_is_carried_over() {
        let mut fixture = Fixture::new();
        let old = Profile { enabled: vec![RETIRED_FAST_STARTUP_OFF.into()], ..Profile::default() };
        fixture.ok(Request::SetProfile(old));
        let profile = fixture.core.profile();
        assert!(
            profile.enabled.is_empty(),
            "(retired id): expected it dropped | received: {:?}",
            profile.enabled
        );
        assert_eq!(
            profile.power,
            PowerConfig { enforce: true, fast_startup: Some(false), ..PowerConfig::default() },
            "(retired fast startup tweak): expected fast startup kept off by the power settings"
        );
    }

    /// #133: the retired ID forced fast startup off over the profile's own
    /// `[power] fast-startup`.
    #[test]
    fn the_retired_fast_startup_id_yields_to_the_profiles_own_choice() {
        for chosen in [true, false] {
            let power = PowerConfig { fast_startup: Some(chosen), ..PowerConfig::default() };
            let mut profile = Profile {
                enabled: vec![RETIRED_FAST_STARTUP_OFF.into()],
                power: power.clone(),
                ..Profile::default()
            };
            assert!(migrate_profile(&mut profile), "(retired id): expected a change");
            assert_eq!(
                profile.enabled,
                Vec::<String>::new(),
                "(retired id): expected it dropped | received: {:?}",
                profile.enabled
            );
            assert_eq!(
                profile.power, power,
                "(fast startup chosen as {chosen}): expected the power settings as written \
                 | received: {:?}",
                profile.power
            );
        }
    }

    #[test]
    fn renamed_ids_are_carried_over_in_a_profile() {
        let mut profile = Profile {
            enabled: vec!["performance.power-throttling".into(), "other.kept".into()],
            ..Profile::default()
        };
        assert!(migrate_profile(&mut profile));
        assert_eq!(profile.enabled, ["power.power-throttling", "other.kept"]);
        assert!(!migrate_profile(&mut profile), "(carried-over profile): expected no change");
    }

    #[test]
    fn a_choice_follows_its_tweak_to_a_new_id() {
        let old = "performance.power-throttling".to_owned();
        let mut profile = Profile {
            enabled: vec![old.clone()],
            choices: [(old.clone(), "off".to_owned())].into(),
            ..Profile::default()
        };
        assert!(migrate_profile(&mut profile));
        assert_eq!(profile.choice("power.power-throttling"), Some("off"));
        assert_eq!(profile.choice(&old), None, "(old id): expected its choice gone");
        assert_eq!(profile.validate(), Ok(()));

        // Beside its new name, the old ID and what was chosen for it go.
        let mut both = Profile {
            enabled: vec![old.clone(), "power.power-throttling".into()],
            choices: [(old, "off".to_owned())].into(),
            ..Profile::default()
        };
        assert!(migrate_profile(&mut both));
        assert_eq!((both.choices.len(), both.validate()), (0, Ok(())));
    }

    /// #128: a profile enabling an old ID and its new name came out of the
    /// migration with the new ID twice, which the next start refused.
    #[test]
    fn an_old_id_enabled_beside_its_new_name_is_dropped() {
        let mut profile = Profile {
            enabled: vec!["performance.power-throttling".into(), "power.power-throttling".into()],
            ..Profile::default()
        };
        let changed = migrate_profile(&mut profile);
        assert!(changed, "(old and new ID): expected a change | received: {:?}", profile.enabled);
        assert_eq!(
            profile.enabled,
            ["power.power-throttling"],
            "(old and new ID): expected the new ID once | received: {:?}",
            profile.enabled
        );
        let checked = profile.validate();
        assert_eq!(
            checked,
            Ok(()),
            "(migrated profile): expected it to pass the checks | received: {checked:?}"
        );
    }

    #[test]
    fn a_profile_with_an_old_id_beside_its_new_name_is_saved_once_carried_over() {
        let store = MemoryStateStore::default();
        let text = "schema = 1
enabled = [\"performance.power-throttling\", \"power.power-throttling\"]
";
        store.save(PROFILE_NAME, text).unwrap();
        let fixture = Fixture::with_store(store.clone(), FakeOs::default(), true);
        let saved = store.load(PROFILE_NAME).unwrap_or_default();
        let enabled = Profile::parse(&saved).map(|profile| profile.enabled);
        assert_eq!(
            enabled,
            Ok(vec!["power.power-throttling".to_owned()]),
            "(profile saved at start): expected the carried-over profile, readable by the next start | received: {enabled:?}"
        );
        assert_eq!(
            fixture.core.profile.enabled,
            ["power.power-throttling"],
            "(profile in use): expected the new ID once | received: {:?}",
            fixture.core.profile.enabled
        );
    }

    fn mmagent_settings() -> syspilot_proto::mmagent::MmAgentSettings {
        syspilot_proto::mmagent::MmAgentSettings {
            application_launch_prefetching: true,
            application_pre_launch: true,
            memory_compression: true,
            operation_api: true,
            page_combining: false,
            max_operation_api_files: 512,
        }
    }

    /// A fixture whose `MMAgent` jobs go to the returned runner, with
    /// [`mmagent_settings`] read.
    fn mmagent_fixture() -> (Fixture, crate::mmagent::FakeMmAgentRunner) {
        let mut fixture = Fixture::new();
        let runner = crate::mmagent::FakeMmAgentRunner::default();
        fixture.core = booted_core(&fixture.fake, &fixture.store, true)
            .with_mmagent(MmAgentKeeper::new(Box::new(runner.clone())));
        assert!(fixture.core.mmagent_ensure_read(), "(first status): expected a read to start");
        fixture.core.mmagent_finished(
            MmAgentOutcome { job: MmAgentJob::Read, result: Ok(mmagent_settings().into()) },
            Instant::now(),
        );
        (fixture, runner)
    }

    #[test]
    fn mmagent_requests_update_profile_and_history() {
        let (mut fixture, _runner) = mmagent_fixture();
        let effects = fixture.ok(Request::ChangeMmAgent(MmAgentChange::Keep(true)));
        assert!(
            effects.mmagent && effects.profile,
            "(keep): expected the status and profile changed | received: {effects:?}"
        );
        let kept = &fixture.core.profile().mmagent;
        assert!(
            kept.enforce && kept.max_operation_api_files == Some(512),
            "(keep): expected the values read kept | received: {kept:?}"
        );

        let effects = fixture.ok(Request::ChangeMmAgent(MmAgentChange::MaxOperationApiFiles(1024)));
        let kept = fixture.core.profile().mmagent.max_operation_api_files;
        assert!(
            effects.profile && kept == Some(1024),
            "(kept change): expected 1024 saved | received: {kept:?}, {effects:?}"
        );
        let mut applied = mmagent_settings();
        applied.max_operation_api_files = 1024;
        fixture.core.mmagent_finished(
            MmAgentOutcome { job: MmAgentJob::Apply(applied.clone()), result: Ok(applied.into()) },
            Instant::now(),
        );

        // Something else turns memory compression off: it is put back, and
        // a failed read after that is written down too.
        fixture.core.mmagent_trigger(MmAgentTrigger::Changed);
        let mut drifted = mmagent_settings();
        drifted.max_operation_api_files = 1024;
        drifted.memory_compression = false;
        fixture.core.mmagent_finished(
            MmAgentOutcome { job: MmAgentJob::Read, result: Ok(drifted.into()) },
            Instant::now(),
        );
        let mut restored = mmagent_settings();
        restored.max_operation_api_files = 1024;
        fixture.core.mmagent_finished(
            MmAgentOutcome {
                job: MmAgentJob::Apply(restored.clone()),
                result: Ok(restored.into()),
            },
            Instant::now(),
        );
        fixture.core.mmagent_trigger(MmAgentTrigger::Resume);
        fixture.core.mmagent_finished(
            MmAgentOutcome { job: MmAgentJob::Read, result: Err(MmAgentFailure::BadOutput) },
            Instant::now(),
        );

        let lines: Vec<(HistoryKind, Option<HistoryNote>)> = fixture
            .history()
            .into_iter()
            .filter(|event| event.id == MMAGENT_HISTORY_ID)
            .map(|event| (event.kind, event.note))
            .collect();
        let expected = vec![
            (
                HistoryKind::Failed,
                Some(HistoryNote::MmAgentProblems(vec![
                    syspilot_proto::mmagent::MmAgentProblem::ReadFailed(MmAgentFailure::BadOutput),
                ])),
            ),
            (
                HistoryKind::Restored,
                Some(HistoryNote::MmAgentPutBack {
                    parts: vec![syspilot_proto::mmagent::MmAgentPart::MemoryCompression],
                    cause: Some(syspilot_proto::message::HistoryCause::ChangedElsewhere),
                }),
            ),
        ];
        assert_eq!(
            lines, expected,
            "(put back, then a failed read): expected both mmagent lines, newest first | received: {lines:?}"
        );
    }

    #[test]
    fn an_mmagent_change_not_kept_leaves_the_profile_alone() {
        let (mut fixture, runner) = mmagent_fixture();
        let before = fixture.core.profile().clone();
        let effects = fixture.ok(Request::ChangeMmAgent(MmAgentChange::MemoryCompression(false)));
        assert!(
            !effects.profile && *fixture.core.profile() == before,
            "(change, not kept): expected the profile unchanged | received: {effects:?}"
        );
        let mut applied = mmagent_settings();
        applied.memory_compression = false;
        let started = runner.started();
        assert_eq!(
            started.last(),
            Some(&MmAgentJob::Apply(applied)),
            "(change, not kept): expected it applied | received: {started:?}"
        );
    }

    #[test]
    fn a_kept_mmagent_change_that_isnt_saved_is_put_back() {
        let (mut fixture, runner) = mmagent_fixture();
        fixture.ok(Request::ChangeMmAgent(MmAgentChange::Keep(true)));
        fixture.store.fail_saves(true);
        let (response, _) = fixture
            .core
            .handle(Request::ChangeMmAgent(MmAgentChange::MemoryCompression(false)), true);
        assert!(
            matches!(
                &response,
                Response::Refused(Refusal { reason: RefusalReason::ProfileNotSaved { .. }, .. })
            ),
            "(change while saves fail): expected ProfileNotSaved | received: {response:?}"
        );
        let mut changed = mmagent_settings();
        changed.memory_compression = false;
        fixture.core.mmagent_finished(
            MmAgentOutcome {
                job: MmAgentJob::Apply(changed.clone()),
                result: Ok(changed.clone().into()),
            },
            Instant::now(),
        );
        fixture.core.mmagent_finished(
            MmAgentOutcome { job: MmAgentJob::Read, result: Ok(changed.into()) },
            Instant::now(),
        );
        let started = runner.started();
        assert_eq!(
            started.last(),
            Some(&MmAgentJob::Apply(mmagent_settings())),
            "(change not saved): expected the kept settings put back | received: {started:?}"
        );
    }

    #[test]
    fn a_refresh_announces_a_change_only_when_it_starts_a_read() {
        let mut fixture = Fixture::new();
        let runner = crate::mmagent::FakeMmAgentRunner::default();
        fixture.core = booted_core(&fixture.fake, &fixture.store, true)
            .with_mmagent(MmAgentKeeper::new(Box::new(runner.clone())));
        let effects = fixture.ok(Request::RefreshMmAgent);
        assert!(
            effects.mmagent,
            "(nothing read yet): expected the read announced | received: {effects:?}"
        );
        // The app loads again on that change and sends another refresh.
        let effects = fixture.ok(Request::RefreshMmAgent);
        assert!(
            !effects.mmagent,
            "(read under way): expected no change announced | received: {effects:?}"
        );
        fixture.core.mmagent_finished(
            MmAgentOutcome { job: MmAgentJob::Read, result: Ok(mmagent_settings().into()) },
            Instant::now(),
        );
        let effects = fixture.ok(Request::RefreshMmAgent);
        assert!(
            !effects.mmagent,
            "(read moments ago): expected no change announced | received: {effects:?}"
        );
        let started = runner.started();
        assert_eq!(
            started,
            vec![MmAgentJob::Read],
            "(three refreshes): expected one read | received: {started:?}"
        );
    }

    #[test]
    fn a_failing_mmagent_read_isnt_started_again_by_status() {
        let mut fixture = Fixture::new();
        let runner = crate::mmagent::FakeMmAgentRunner::default();
        fixture.core = booted_core(&fixture.fake, &fixture.store, true)
            .with_mmagent(MmAgentKeeper::new(Box::new(runner.clone())));
        fixture.core.mmagent_ensure_read();
        let effects = fixture.core.mmagent_finished(
            MmAgentOutcome { job: MmAgentJob::Read, result: Err(MmAgentFailure::BadOutput) },
            Instant::now(),
        );
        assert!(effects.mmagent, "(failed read): expected the status to change");
        // The client reloads on that change and asks for the status again.
        fixture.core.mmagent_ensure_read();
        let started = runner.started();
        assert_eq!(
            started,
            vec![MmAgentJob::Read],
            "(status after a failed read): expected no second read | received: {started:?}"
        );
    }
}
