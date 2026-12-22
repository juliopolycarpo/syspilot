//! The power options: what the Power page shows and changes, and keeping
//! what the profile's power settings ask for.
//!
//! A [`PowerChange`] is carried out at once and returns the power settings
//! to store. Keeping them is separate from the enforcer: these are the
//! user's own values, which SysPilot applies but never reverts. Turning
//! enforcement off leaves the system as it is.
//!
//! - The plan for the current power source is activated when the source
//!   changes, also while asleep or off, enforced or not: that is what
//!   choosing two plans is for.
//! - Enforced, the plan, the recorded values, hibernation and fast startup
//!   are applied again at service start, on wake and when the power keys
//!   change. Something that keeps changing them back gets them held back
//!   (as the enforcer contests a value) until the next start or wake, or
//!   until the user applies them again.
//!
//! What the keeper does on its own, when a [`PowerTrigger`] makes it act,
//! is told to the user as [`PowerEvent`]s. The keeper only queues them: the
//! core takes them with [`PowerKeeper::take_events`] and has the enforcer,
//! which owns the history, write them. A [`PowerChange`] queues none: the
//! user made it on the Power page, which shows the result.

use std::collections::HashMap;
use std::time::Instant;

use syspilot_engine::ops::WatchSpec;
use syspilot_engine::os::{
    FAST_STARTUP_KEY, HIBERNATION_KEY, Hive, OsError, OsErrorKind, POWER_SCHEMES_KEY, PowerOptions,
};
use syspilot_proto::message::{
    ErrorCode, HistoryCause, HistoryKind, HistoryNote, Refusal, RefusalReason, WindowsAction,
};
use syspilot_proto::power::{
    POWER_SETTINGS, PlanCount, PlanRef, PlanValue, PowerChange, PowerConfig, PowerPart,
    PowerPlanStatus, PowerProblem, PowerSettingSpec, PowerSettingValue, PowerStatus, SwitchState,
    power_setting,
};

use crate::keeper::{Restores, refused};

/// Something that happened that may call for the power settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerTrigger {
    /// The service started.
    Boot,
    /// The PC woke up.
    Resume,
    /// The power status changed: plugged in, unplugged, or the battery
    /// level moved.
    SourceChanged,
    /// A watched power key changed.
    Changed,
    /// The user asked to apply the settings again.
    ApplyAgain,
}

impl PowerTrigger {
    /// Why settings were put back, as the end of the history line, in the
    /// words the tuning's lines use. `None` when the user asked: the Power
    /// page answers them, and the line says what was put back alone.
    fn cause(self) -> Option<HistoryCause> {
        match self {
            Self::Boot => Some(HistoryCause::Restart),
            Self::Resume => Some(HistoryCause::Wake),
            Self::Changed => Some(HistoryCause::ChangedElsewhere),
            Self::SourceChanged | Self::ApplyAgain => None,
        }
    }
}

/// One line for the History page: something the keeper did on its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PowerEvent {
    /// What kind of line it is, which picks its badge.
    pub kind: HistoryKind,
    /// What happened, with plan names where they could be read.
    pub note: HistoryNote,
}

impl PowerEvent {
    /// The line in English, as the history writes it.
    #[cfg(test)]
    fn text(&self) -> String {
        syspilot_proto::message::HistoryEvent {
            unix_secs: 0,
            id: String::new(),
            kind: self.kind,
            detail: String::new(),
            note: Some(self.note.clone()),
        }
        .text()
    }
}

/// The power options and what is kept of them.
pub struct PowerKeeper {
    options: Box<dyn PowerOptions>,
    /// When the settings were put back after a change, within the window.
    restores: Restores,
    held_back: bool,
    /// What the last attempt to keep the settings could not put back.
    problems: Vec<PowerProblem>,
    /// What `problem` names, so that the status doesn't name it again as a
    /// read that failed. Set and cleared with `problem`.
    not_put_back: NotPutBack,
    /// The failure of `problem` last written to the history. Only an
    /// attempt that works clears it, not a change the user made, so that
    /// the attempt the user's write sets off doesn't tell it again.
    told: Vec<PowerProblem>,
    /// Why the plan for the power source was not switched on, kept apart
    /// from `problem` so that a plug or unplug neither wipes out what
    /// putting the settings back left nor leaves its own failure behind
    /// once a switch works, and so that the two, worded differently, don't
    /// take turns being told as new.
    source_problem: Option<PowerProblem>,
    /// The power source last seen, so that a battery level change, which
    /// Windows reports like a source change, costs nothing.
    on_battery: Option<bool>,
    /// What the triggers did since [`PowerKeeper::take_events`], oldest first.
    events: Vec<PowerEvent>,
    /// The plan the last change created and its source, until
    /// [`PowerKeeper::take_created_plan`]: as Windows named it, not found
    /// again by comparing lists that may fail to load.
    created: Option<CreatedPlan>,
}

/// What an attempt to keep the settings could not put back, by what it is
/// rather than by its sentence.
#[derive(Debug, Default, PartialEq, Eq)]
struct NotPutBack {
    hibernation: bool,
    fast_startup: bool,
    /// Plan GUID and setting key of each kept value.
    values: Vec<(String, String)>,
}

/// One machine-wide switch `restore` puts back, and what it needs to.
struct KeptSwitch<'a> {
    /// What the settings keep; `None` when they keep nothing.
    wanted: Option<bool>,
    /// What a failure to read or write it names.
    part: PowerPart,
    read: fn(&dyn PowerOptions) -> Result<bool, OsError>,
    write: fn(&dyn PowerOptions, bool) -> Result<(), OsError>,
    /// Set when it could not be put back.
    not_put_back: &'a mut bool,
}

/// A plan a change copied from another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedPlan {
    /// The plan copied.
    pub source: String,
    /// The copy, as `create_plan` returned it.
    pub copy: String,
}

/// The refusal for Windows not doing `action`: what did not happen, then
/// Windows' own reason.
fn failed(action: WindowsAction, error: &OsError) -> Refusal {
    let code = match error.kind {
        OsErrorKind::NotFound => ErrorCode::NotFound,
        _ => ErrorCode::Failed,
    };
    refused(code, RefusalReason::WindowsDidNot { action, error: error.system_error() })
}

/// Queues `problems` as a line of their own unless they are what was `told`
/// last, or there are none.
fn queue_failure(events: &mut Vec<PowerEvent>, told: &[PowerProblem], problems: &[PowerProblem]) {
    if !problems.is_empty() && told != problems {
        let note = HistoryNote::PowerProblems(problems.to_vec());
        events.push(PowerEvent { kind: HistoryKind::Failed, note });
    }
}

/// `problems` in English, a line each, as the history and the command line
/// write them.
#[cfg(test)]
fn joined(problems: &[PowerProblem]) -> String {
    problems.iter().map(ToString::to_string).collect::<Vec<_>>().join(PROBLEM_SEPARATOR)
}

/// The plan with `guid`, named as Windows lists it in `names`, if it does.
fn plan_ref(guid: &str, names: Option<&PlanNames>) -> PlanRef {
    PlanRef { guid: guid.to_owned(), name: names.and_then(|names| names.get(guid)).cloned() }
}

/// The names of the plans Windows lists, by GUID.
type PlanNames = HashMap<String, String>;

/// How many failures of one kind a problem names before it counts the rest.
///
/// Each sentence ends with Windows' own reason, so one takes a line or two
/// in the banner. A plan Windows won't answer on fails every one of its
/// settings at once; three show what is wrong and where, and the page and
/// `syspilot-svc status` stay short.
const NAMED_FAILURES: usize = 3;

/// The failures of one kind as a problem names them, in order.
///
/// - A failure that is the same as an earlier one is dropped: a plan that
///   is gone fails every setting kept in it the same way, and naming them
///   once says as much as naming them three times.
/// - Past [`NAMED_FAILURES`] the rest are counted, as `more(N)`. One more
///   than the cap is still named: a line that counts one failure takes the
///   room of the one it hides.
fn name_failures(failures: Vec<PowerProblem>, more: fn(u32) -> PowerProblem) -> Vec<PowerProblem> {
    let mut named: Vec<PowerProblem> = Vec::with_capacity(failures.len());
    for failure in failures {
        if !named.contains(&failure) {
            named.push(failure);
        }
    }
    if named.len() > NAMED_FAILURES + 1 {
        let hidden = named.len() - NAMED_FAILURES;
        named.truncate(NAMED_FAILURES);
        named.push(more(u32::try_from(hidden).unwrap_or(u32::MAX)));
    }
    named
}

/// Between the sentences of the power problem: one a line, so a long list
/// of failures reads as a list on the page and in `syspilot-svc status`.
#[cfg(test)]
const PROBLEM_SEPARATOR: &str = "\n";

/// The keys of the machine hive the power settings watch when they are kept,
/// and whether each is watched with its subtree. [`watches`] and [`watched`]
/// both read this, so they can't disagree.
const WATCHED_KEYS: [(&str, bool); 3] =
    [(POWER_SCHEMES_KEY, true), (HIBERNATION_KEY, false), (FAST_STARTUP_KEY, false)];

/// The registry keys whose changes may mean the kept settings drifted.
pub fn watches(config: &PowerConfig) -> Vec<WatchSpec> {
    if !config.enforce {
        return Vec::new();
    }
    WATCHED_KEYS
        .iter()
        .map(|&(key, subtree)| WatchSpec { hive: Hive::Machine, key: key.into(), subtree })
        .collect()
}

/// Whether `spec` is one of [`watches`], without building the list: the
/// event loop asks on every registry notification.
pub fn watched(config: &PowerConfig, spec: &WatchSpec) -> bool {
    config.enforce
        && spec.hive == Hive::Machine
        && WATCHED_KEYS.iter().any(|&(key, subtree)| spec.key == key && spec.subtree == subtree)
}

impl PowerKeeper {
    /// A keeper over `options`. Nothing is read or applied yet.
    pub fn new(options: Box<dyn PowerOptions>) -> Self {
        Self {
            options,
            restores: Restores::default(),
            held_back: false,
            problems: Vec::new(),
            not_put_back: NotPutBack::default(),
            told: Vec::new(),
            source_problem: None,
            on_battery: None,
            events: Vec::new(),
            created: None,
        }
    }

    /// The lines for the History page that triggers queued since the last
    /// call, oldest first. The caller writes them where the history lives.
    pub fn take_events(&mut self) -> Vec<PowerEvent> {
        std::mem::take(&mut self.events)
    }

    /// The plan the last change created, once.
    pub fn take_created_plan(&mut self) -> Option<CreatedPlan> {
        self.created.take()
    }

    /// Everything the Power page shows. Reads the system.
    ///
    /// A read that fails leaves its value out (`None` for hibernation and
    /// fast startup) instead of passing it off as off, and is named in the
    /// problem. Each failed read gets its own sentence, so that no failure
    /// hides behind the first: a switch left unread always finds its reason
    /// there.
    ///
    /// A setting a plan doesn't have is not a failure and says nothing; one
    /// Windows failed to read is named with the plan it is in. Those come
    /// last and are capped (see [`name_failures`]), so that a broken plan
    /// can't push the sentences of the switches off the banner.
    ///
    /// What the keeper could not put back is already named by its problem,
    /// so a failed read of the same thing gets no second sentence here.
    pub fn status(&self) -> PowerStatus {
        // The plan switch's failure, then what the keeper could not put
        // back, then each failed read.
        let mut problems: Vec<PowerProblem> =
            self.source_problem.iter().chain(&self.problems).cloned().collect();
        let mut unreadable_settings: Vec<PowerProblem> = Vec::new();
        let mut unread = |part: PowerPart, error: OsError| {
            problems.push(PowerProblem::Unread { part, error: error.system_error() });
        };
        let plans = self.options.plans().unwrap_or_else(|error| {
            unread(PowerPart::Plans, error);
            Vec::new()
        });
        let plans = plans
            .into_iter()
            .map(|plan| {
                let values = POWER_SETTINGS
                    .iter()
                    .filter_map(|spec| {
                        let read = self.options.read_value(&plan.guid, spec.subgroup, spec.setting);
                        let values = match read {
                            Ok(Some(values)) => values,
                            // The plan doesn't have the setting, as a PC
                            // without the hardware for it doesn't: normal.
                            Ok(None) => return None,
                            Err(error) => {
                                let named = self
                                    .not_put_back
                                    .values
                                    .iter()
                                    .any(|(guid, key)| *guid == plan.guid && key == spec.key);
                                if !named {
                                    unreadable_settings.push(PowerProblem::SettingUnread {
                                        setting: spec.key.to_owned(),
                                        plan: PlanRef {
                                            guid: plan.guid.clone(),
                                            name: Some(plan.name.clone()),
                                        },
                                        error: error.system_error(),
                                    });
                                }
                                return None;
                            }
                        };
                        Some(PowerSettingValue {
                            setting: spec.key.into(),
                            plugged_in: values.ac,
                            battery: values.dc,
                        })
                    })
                    .collect();
                PowerPlanStatus { guid: plan.guid, name: plan.name, values }
            })
            .collect();
        let active_plan = self.options.active_plan().unwrap_or_else(|error| {
            unread(PowerPart::ActivePlan, error);
            String::new()
        });
        let hibernation = match self.options.hibernation() {
            Ok(on) => Some(on),
            Err(error) => {
                if !self.not_put_back.hibernation {
                    unread(PowerPart::Hibernation, error);
                }
                None
            }
        };
        let fast_startup = match self.options.fast_startup() {
            Ok(on) => Some(on),
            Err(error) => {
                if !self.not_put_back.fast_startup {
                    unread(PowerPart::FastStartup, error);
                }
                None
            }
        };
        problems.extend(name_failures(unreadable_settings, PowerProblem::MoreUnread));
        PowerStatus {
            plans,
            active_plan,
            on_battery: self.options.on_battery(),
            hardware: self.options.hardware(),
            hibernation,
            fast_startup,
            held_back: self.held_back,
            problems,
        }
    }

    /// Carries out `change` against `config`, the stored power settings.
    /// Returns the settings to store when they changed.
    pub fn change(
        &mut self,
        change: PowerChange,
        config: &PowerConfig,
    ) -> Result<Option<PowerConfig>, Refusal> {
        change.validate().map_err(|problem| {
            refused(ErrorCode::Invalid, RefusalReason::Invalid(problem.to_string()))
        })?;
        let mut next = config.clone();
        match change {
            PowerChange::Enforce(true) => {
                next.enforce = true;
                if next.plugged_in_plan.is_none() {
                    let active = self.options.active_plan();
                    next.plugged_in_plan = Some(
                        active.map_err(|error| failed(WindowsAction::ReadActivePlan, &error))?,
                    );
                }
                next.hibernation = Some(
                    self.options
                        .hibernation()
                        .map_err(|e| failed(WindowsAction::ReadHibernation, &e))?,
                );
                next.fast_startup = Some(
                    self.options
                        .fast_startup()
                        .map_err(|e| failed(WindowsAction::ReadFastStartup, &e))?,
                );
                next.values.clear();
                self.record_plans_in_use(&mut next);
            }
            PowerChange::Enforce(false) => {
                next.enforce = false;
                next.hibernation = None;
                next.fast_startup = None;
                next.values.clear();
            }
            PowerChange::Plans { plugged_in, battery } => {
                for plan in plugged_in.iter().chain(&battery) {
                    self.require_plan(plan)?;
                }
                next.plugged_in_plan = plugged_in;
                next.battery_plan = battery;
                if let Some(plan) = next.plan_for(self.options.on_battery()) {
                    self.activate(plan)
                        .map_err(|error| failed(WindowsAction::SwitchPlan, &error))?;
                }
                if next.enforce {
                    self.record_plans_in_use(&mut next);
                }
            }
            PowerChange::Value { plan, setting, plugged_in, battery } => {
                self.require_plan(&plan)?;
                // Checked by `validate`: the setting is known.
                let Some(spec) = power_setting(&setting) else {
                    let reason = RefusalReason::Invalid(format!("(setting): {setting:?}"));
                    return Err(refused(ErrorCode::Invalid, reason));
                };
                self.options
                    .write_value(&plan, spec.subgroup, spec.setting, plugged_in, battery)
                    .map_err(|error| failed(WindowsAction::ChangeSetting, &error))?;
                if next.enforce {
                    self.record(&mut next, &plan, spec);
                }
            }
            PowerChange::Hibernation(on) => {
                let action = WindowsAction::SetHibernation(on);
                self.options.set_hibernation(on).map_err(|error| failed(action, &error))?;
                if next.enforce {
                    next.hibernation = Some(on);
                }
            }
            PowerChange::FastStartup(on) => {
                // Only turning it on needs hibernation. A failed read is no
                // answer, so it is reported as that and not as "off".
                if on {
                    let hibernation = self
                        .options
                        .hibernation()
                        .map_err(|error| failed(WindowsAction::ReadHibernation, &error))?;
                    if !hibernation {
                        let reason = RefusalReason::FastStartupNeedsHibernation;
                        return Err(refused(ErrorCode::Invalid, reason));
                    }
                }
                let action = WindowsAction::SetFastStartup(on);
                self.options.set_fast_startup(on).map_err(|error| failed(action, &error))?;
                if next.enforce {
                    next.fast_startup = Some(on);
                }
            }
            PowerChange::CreatePlan { from, name } => {
                self.require_plan(&from)?;
                let copy = self
                    .options
                    .create_plan(&from, name.trim())
                    .map_err(|error| failed(WindowsAction::AddPlan, &error))?;
                self.created = Some(CreatedPlan { source: from, copy });
            }
            PowerChange::RenamePlan { plan, name } => {
                self.require_plan(&plan)?;
                self.options
                    .rename_plan(&plan, name.trim())
                    .map_err(|error| failed(WindowsAction::RenamePlan, &error))?;
            }
            PowerChange::DeletePlan { plan } => {
                self.require_plan(&plan)?;
                if self.options.active_plan().is_ok_and(|active| active == plan) {
                    return Err(refused(ErrorCode::Invalid, RefusalReason::PlanInUse));
                }
                // A PC without a battery never uses a battery plan, one
                // brought along in a laptop's profile say, and has no list
                // to change it in: it stops being chosen with the plan.
                if !self.options.hardware().battery && next.battery_plan.as_ref() == Some(&plan) {
                    next.battery_plan = None;
                }
                let used = [&next.plugged_in_plan, &next.battery_plan];
                if used.into_iter().flatten().any(|chosen| *chosen == plan) {
                    return Err(refused(ErrorCode::Invalid, RefusalReason::PlanChosen));
                }
                self.options
                    .delete_plan(&plan)
                    .map_err(|error| failed(WindowsAction::RemovePlan, &error))?;
                next.values.retain(|value| value.plan != plan);
            }
        }
        // A change the user made is a fresh start for keeping it.
        self.held_back = false;
        self.restores.clear();
        // Not `told`: the attempt this write sets off may fail the same way,
        // and that is no news.
        self.problems.clear();
        self.not_put_back = NotPutBack::default();
        self.source_problem = None;
        if next == *config {
            return Ok(None);
        }
        // What is stored must load again: a profile that fails its checks
        // is set aside at the next start, with every tweak in it.
        next.validate().map_err(|problem| {
            let message = format!("The power settings can't be kept: {problem}");
            refused(ErrorCode::Invalid, RefusalReason::Invalid(message))
        })?;
        Ok(Some(next))
    }

    /// Forgets the power source seen last, so that the next `Boot`,
    /// `Resume` or `ApplyAgain` asks whether the plan for the source is on,
    /// as a service start does. For settings that were not known when the
    /// source was last seen: a `Boot` over the default settings records the
    /// source without switching to any plan, and the same source would then
    /// read as no change once the real settings arrive.
    pub fn forget_source(&mut self) {
        self.on_battery = None;
    }

    /// Reacts to `trigger` with the stored settings. Returns whether
    /// anything the status shows changed. What it did on its own is queued
    /// for [`PowerKeeper::take_events`].
    pub fn trigger(&mut self, trigger: PowerTrigger, config: &PowerConfig, now: Instant) -> bool {
        match trigger {
            PowerTrigger::SourceChanged => {
                let on_battery = self.options.on_battery();
                if self.on_battery.replace(on_battery) == Some(on_battery) {
                    return false;
                }
                let failed = self.follow_source(config, on_battery).err();
                self.set_source_problem(failed);
                true
            }
            PowerTrigger::Boot | PowerTrigger::Resume | PowerTrigger::ApplyAgain => {
                let was = (self.held_back, self.problems.clone(), self.source_problem.clone());
                let on_battery = self.options.on_battery();
                let switched = match self.on_battery.replace(on_battery) {
                    // Plugged in or unplugged while asleep: the wake is the
                    // source change, which may not be reported on its own.
                    Some(before) => before != on_battery,
                    // At service start the source before is unknown.
                    None => self.other_source_plan_active(config, on_battery),
                };
                // Each is a fresh start for keeping the settings.
                self.held_back = false;
                self.restores.clear();
                let restored = if config.enforce {
                    // `restore` switches the plan too, and says so in
                    // `problem`, which it sets or clears itself.
                    self.source_problem = None;
                    self.restore(config, switched, trigger.cause()) > 0
                } else {
                    // Nothing is kept, so the only problem is what following
                    // the source says now; one told before is not told twice.
                    self.set_problems(Vec::new());
                    self.not_put_back = NotPutBack::default();
                    // A switch that failed is tried again: clearing its
                    // problem untried would hide a plan that still isn't on
                    // until the next plug or unplug.
                    if switched || self.source_problem.is_some() {
                        let failed = self.follow_source(config, on_battery).err();
                        self.set_source_problem(failed);
                    }
                    false
                };
                switched
                    || restored
                    || was != (self.held_back, self.problems.clone(), self.source_problem.clone())
            }
            PowerTrigger::Changed => {
                if !config.enforce || self.held_back {
                    return false;
                }
                let problems = self.problems.clone();
                if self.restore(config, false, trigger.cause()) == 0 {
                    return self.problems != problems;
                }
                // The status says so through `held_back`, not `problem`.
                self.held_back = self.restores.count(now);
                if self.held_back {
                    // Not through `problem`, so that it is told once, here.
                    let note = HistoryNote::PowerHeldBack;
                    self.events.push(PowerEvent { kind: HistoryKind::Contested, note });
                }
                true
            }
        }
    }

    /// Whether the active plan is the one `config` chooses for the other
    /// power source and not this one: the source changed while the PC was
    /// off, as when it shut down plugged in and started on battery. A plan
    /// the user picked by hand is no such sign and is left alone.
    fn other_source_plan_active(&self, config: &PowerConfig, on_battery: bool) -> bool {
        let (Some(this), Some(other)) = (config.plan_for(on_battery), config.plan_for(!on_battery))
        else {
            return false;
        };
        this != other && self.options.active_plan().is_ok_and(|active| active == other)
    }

    /// Activates the plan `config` chooses for the power source, if any,
    /// and queues a line when that switched plans. On failure returns what
    /// the status should say; the caller decides whether that replaces a
    /// problem already there. What putting the settings back left stays
    /// named either way.
    fn follow_source(
        &mut self,
        config: &PowerConfig,
        on_battery: bool,
    ) -> Result<(), PowerProblem> {
        let Some(plan) = config.plan_for(on_battery) else { return Ok(()) };
        match self.activate(plan) {
            Ok(true) => self.note_switch(plan, on_battery, self.plan_names().as_ref()),
            Ok(false) => {}
            Err(error) => return Err(PowerProblem::SourcePlanNotOn(error.system_error())),
        }
        Ok(())
    }

    /// Makes the system match what `config` keeps. Returns how many things
    /// it changed; what failed is left in `problem`, every failure named,
    /// not only the first.
    ///
    /// The plan, a plan that is gone, hibernation and fast startup are few
    /// and always named; only the plan settings, of which a broken plan can
    /// fail many, come last and are capped (see [`name_failures`]), as in
    /// `status()`.
    ///
    /// `source_changed` says the power source is not the one the system was
    /// last on: then the plan going active is the plan following the source,
    /// not one put back after something else changed it. `cause` ends the
    /// line that says what was put back (see [`PowerTrigger::cause`]).
    fn restore(
        &mut self,
        config: &PowerConfig,
        source_changed: bool,
        cause: Option<HistoryCause>,
    ) -> usize {
        let on_battery = self.options.on_battery();
        // The plans by GUID, so that a failure says which plan it is in as
        // the page names it, and the line of what was put back too.
        let names = self.plan_names();
        let gone = |guid: &str| names.as_ref().is_some_and(|names| !names.contains_key(guid));
        let mut changed = 0;
        // Whether it wrote, or Windows' refusal: a failure counts as
        // nothing put back.
        let mut attempt = |result: Result<bool, OsError>| match result {
            Ok(wrote) => {
                changed += usize::from(wrote);
                Ok(wrote)
            }
            Err(error) => Err(error.system_error()),
        };
        let mut named: Vec<PowerProblem> = Vec::new();
        let mut settings: Vec<PowerProblem> = Vec::new();
        let mut not_put_back = NotPutBack::default();
        let mut plan_switched = None;
        if let Some(plan) = config.plan_for(on_battery) {
            match attempt(self.activate(plan)) {
                Ok(true) => plan_switched = Some(plan),
                Ok(false) => {}
                Err(error) => named
                    .push(PowerProblem::PlanNotOn { plan: plan_ref(plan, names.as_ref()), error }),
            }
        }
        // Settings put back per plan, in the order they were found.
        let mut values: Vec<(&str, usize)> = Vec::new();
        for value in &config.values {
            let Some(spec) = power_setting(&value.setting) else { continue };
            if gone(&value.plan) {
                // One sentence for the plan, not one per setting kept in it.
                let lost = PowerProblem::PlanGone { plan: value.plan.clone() };
                if !named.contains(&lost) {
                    named.push(lost);
                }
                continue;
            }
            match attempt(self.restore_value(value, spec)) {
                Ok(true) => match values.iter_mut().find(|(plan, _)| *plan == value.plan) {
                    Some((_, count)) => *count += 1,
                    None => values.push((&value.plan, 1)),
                },
                Ok(false) => {}
                Err(error) => {
                    settings.push(PowerProblem::SettingNotPutBack {
                        setting: value.setting.clone(),
                        plan: plan_ref(&value.plan, names.as_ref()),
                        error,
                    });
                    not_put_back.values.push((value.plan.clone(), value.setting.clone()));
                }
            }
        }
        let mut switches = Vec::new();
        // The machine-wide switches, in the order of the line that names them.
        let kept_switches = [
            KeptSwitch {
                wanted: config.hibernation,
                part: PowerPart::Hibernation,
                read: |options| options.hibernation(),
                write: |options, on| options.set_hibernation(on),
                not_put_back: &mut not_put_back.hibernation,
            },
            KeptSwitch {
                wanted: config.fast_startup,
                part: PowerPart::FastStartup,
                read: |options| options.fast_startup(),
                write: |options, on| options.set_fast_startup(on),
                not_put_back: &mut not_put_back.fast_startup,
            },
        ];
        for switch in kept_switches {
            let Some(on) = switch.wanted else { continue };
            let options = &*self.options;
            let result = (switch.read)(options).and_then(|now| {
                (now != on).then(|| (switch.write)(options, on)).transpose().map(|w| w.is_some())
            });
            match attempt(result) {
                Ok(true) => switches.push(SwitchState { part: switch.part, on }),
                Ok(false) => {}
                Err(error) => {
                    named.push(PowerProblem::SwitchNotPutBack { part: switch.part, error });
                    *switch.not_put_back = true;
                }
            }
        }
        named.extend(name_failures(settings, PowerProblem::MoreNotPutBack));

        let mut plan_in_use = None;
        if let Some(plan) = plan_switched {
            if source_changed {
                self.note_switch(plan, on_battery, names.as_ref());
            } else {
                plan_in_use = Some(plan_ref(plan, names.as_ref()));
            }
        }
        let settings: Vec<PlanCount> = values
            .into_iter()
            .map(|(plan, count)| PlanCount {
                plan: plan_ref(plan, names.as_ref()),
                count: u32::try_from(count).unwrap_or(u32::MAX),
            })
            .collect();
        if plan_in_use.is_some() || !settings.is_empty() || !switches.is_empty() {
            let note = HistoryNote::PowerPutBack { plan_in_use, settings, switches, cause };
            self.events.push(PowerEvent { kind: HistoryKind::Restored, note });
        }
        self.set_problems(named);
        self.not_put_back = not_put_back;
        changed
    }

    /// Makes `problems` the ones the status shows. Problems other than the
    /// ones last told are queued as a line too, once: the registry change
    /// that follows a failed attempt would otherwise repeat them.
    fn set_problems(&mut self, problems: Vec<PowerProblem>) {
        queue_failure(&mut self.events, &self.told, &problems);
        self.told.clone_from(&problems);
        self.problems = problems;
    }

    /// Makes `problem` why the plan for the power source isn't on, queued
    /// as a line when it is new.
    fn set_source_problem(&mut self, problem: Option<PowerProblem>) {
        queue_failure(&mut self.events, self.source_problem.as_slice(), problem.as_slice());
        self.source_problem = problem;
    }

    /// Queues the line for switching to `plan` because the power source
    /// changed.
    fn note_switch(&mut self, plan: &str, on_battery: bool, names: Option<&PlanNames>) {
        let note = HistoryNote::PowerSwitched { plan: plan_ref(plan, names), on_battery };
        self.events.push(PowerEvent { kind: HistoryKind::Applied, note });
    }

    /// The plans by GUID. `None` when the list can't be read: the GUIDs
    /// stand in, and `status()` names that failure.
    fn plan_names(&self) -> Option<PlanNames> {
        let plans = self.options.plans().ok()?;
        Some(plans.into_iter().map(|plan| (plan.guid, plan.name)).collect())
    }

    /// Writes a kept value back if it differs. Returns whether it wrote.
    fn restore_value(&self, value: &PlanValue, spec: &PowerSettingSpec) -> Result<bool, OsError> {
        let current = self.options.read_value(&value.plan, spec.subgroup, spec.setting)?;
        let differs = current
            .is_some_and(|current| (current.ac, current.dc) != (value.plugged_in, value.battery));
        if differs {
            let (ac, dc) = (Some(value.plugged_in), Some(value.battery));
            self.options.write_value(&value.plan, spec.subgroup, spec.setting, ac, dc)?;
        }
        Ok(differs)
    }

    /// Activates `plan` unless it is active. Returns whether it switched.
    fn activate(&self, plan: &str) -> Result<bool, OsError> {
        if self.options.active_plan()? == plan {
            return Ok(false);
        }
        self.options.set_active_plan(plan).map(|()| true)
    }

    /// Refuses a plan Windows does not list.
    fn require_plan(&self, plan: &str) -> Result<(), Refusal> {
        let plans =
            self.options.plans().map_err(|error| failed(WindowsAction::ListPlans, &error))?;
        if plans.iter().any(|listed| listed.guid == plan) {
            Ok(())
        } else {
            Err(refused(ErrorCode::NotFound, RefusalReason::NoPowerPlan { plan: plan.into() }))
        }
    }

    /// `config` with the settings its plans have and it doesn't record yet,
    /// when it keeps settings and there are any. The list of settings grows
    /// with releases, so a profile saved by an older one misses the new
    /// ones, and "Keep these settings" would leave them out unsaid.
    pub fn with_new_settings(&self, config: &PowerConfig) -> Option<PowerConfig> {
        if !config.enforce {
            return None;
        }
        let mut complete = config.clone();
        self.record_plans_in_use(&mut complete);
        (complete != *config).then_some(complete)
    }

    /// Records the values of every setting of the plans `config` uses that
    /// it does not record yet.
    fn record_plans_in_use(&self, config: &mut PowerConfig) {
        let plans: Vec<String> = [&config.plugged_in_plan, &config.battery_plan]
            .into_iter()
            .flatten()
            .cloned()
            .collect();
        for plan in plans {
            for spec in POWER_SETTINGS {
                let known = config.values.iter().any(|v| v.plan == plan && v.setting == spec.key);
                if !known {
                    self.record(config, &plan, spec);
                }
            }
        }
    }

    /// Records the value of one setting of one plan as it is now, replacing
    /// what was recorded. A plan without the setting records nothing, and
    /// neither does a value the setting's list doesn't hold (one a vendor
    /// plan may carry): the profile would no longer load with it.
    fn record(&self, config: &mut PowerConfig, plan: &str, spec: &PowerSettingSpec) {
        config.values.retain(|value| !(value.plan == plan && value.setting == spec.key));
        let read = self.options.read_value(plan, spec.subgroup, spec.setting);
        if let Ok(Some(values)) = read
            && spec.accepts(values.ac)
            && spec.accepts(values.dc)
        {
            config.values.push(PlanValue {
                plan: plan.into(),
                setting: spec.key.into(),
                plugged_in: values.ac,
                battery: values.dc,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keeper::CONTEST_THRESHOLD;
    use crate::testing::{SAVER_PLAN as SAVER, balanced_when_plugged_in_saver_on_battery};
    use std::time::Duration;
    use syspilot_engine::fake::{FakePowerOptions, PowerRead};
    use syspilot_engine::os::PowerValues;
    use syspilot_proto::power::{BALANCED_PLAN, MAX_PLAN_VALUES, PowerHardware};

    /// A plan GUID no fake has: the plan a test says was deleted.
    const GONE_PLAN: &str = "00000000-0000-4000-8000-0000000000ff";
    const VIDEO: &str = "7516b95f-f776-4464-8c53-06167f40cc99";
    const DISPLAY_OFF: &str = "3c0bc021-c8a8-4e07-a973-6b14cbcb2b7e";
    /// What the status says of a read the fake fails with access denied.
    const PLANS_UNREAD: &str =
        "The power plans couldn't be read: list the power plans: access denied (error 5)";
    const ACTIVE_PLAN_UNREAD: &str = "The active power plan couldn't be read: read the active power plan: access denied (error 5)";
    const HIBERNATION_UNREAD: &str =
        "Hibernation couldn't be read: read the power capabilities: access denied (error 5)";
    const FAST_STARTUP_UNREAD: &str =
        "Fast startup couldn't be read: read the fast startup value: access denied (error 5)";

    /// A laptop with Balanced active and Power saver, both with a screen
    /// timeout of 10 minutes plugged in and 5 on battery.
    fn laptop() -> (FakePowerOptions, PowerKeeper) {
        let options = FakePowerOptions::default();
        for (plan, name) in [(BALANCED_PLAN, "Balanced"), (SAVER, "Power saver")] {
            options.add_plan(plan, name);
            options.define(plan, VIDEO, DISPLAY_OFF, PowerValues { ac: 600, dc: 300 });
        }
        options.set_hardware(PowerHardware {
            battery: true,
            lid: true,
            ..PowerHardware::default()
        });
        options.set_switches_externally(true, true);
        let keeper = PowerKeeper::new(Box::new(options.clone()));
        (options, keeper)
    }

    fn display_off(options: &FakePowerOptions, plan: &str) -> Option<PowerValues> {
        options.value(plan, VIDEO, DISPLAY_OFF)
    }

    fn screen(plan: &str, plugged_in: Option<u32>, battery: Option<u32>) -> PowerChange {
        PowerChange::Value { plan: plan.into(), setting: "display-off".into(), plugged_in, battery }
    }

    /// Applies a change and returns the settings as they would be stored.
    fn apply(keeper: &mut PowerKeeper, config: &PowerConfig, change: PowerChange) -> PowerConfig {
        keeper.change(change, config).unwrap().unwrap_or_else(|| config.clone())
    }

    /// Defines every setting the page knows in `plan`, so that it has many to
    /// fail on.
    fn define_every_setting(options: &FakePowerOptions, plan: &str) {
        for spec in POWER_SETTINGS {
            options.define(plan, spec.subgroup, spec.setting, PowerValues { ac: 600, dc: 300 });
        }
    }

    /// The first `count` settings of the page's list, each made to fail its
    /// read in `plan`.
    fn fail_first_settings(
        options: &FakePowerOptions,
        plan: &str,
        count: usize,
    ) -> &'static [PowerSettingSpec] {
        let failing = &POWER_SETTINGS[..count];
        for spec in failing {
            options.fail_value_reads(plan, spec.subgroup, spec.setting);
        }
        failing
    }

    /// What the status says of `spec` in Balanced when its read fails.
    fn unread_setting_line(spec: &PowerSettingSpec) -> String {
        format!(
            "The \"{}\" setting of \"Balanced\" couldn't be read: read power setting {}/{}: access denied (error 5)",
            spec.title, spec.subgroup, spec.setting
        )
    }

    /// What the status says of the kept value of `spec` in Balanced when the
    /// read that puts it back fails.
    fn not_put_back_line(spec: &PowerSettingSpec) -> String {
        format!(
            "\"{}\" couldn't be put back in plan \"Balanced\": read power setting {}/{}: access denied (error 5)",
            spec.title, spec.subgroup, spec.setting
        )
    }

    /// A kept value of `spec` in `plan`.
    fn kept(plan: &str, spec: &PowerSettingSpec) -> PlanValue {
        PlanValue { plan: plan.into(), setting: spec.key.into(), plugged_in: 600, battery: 300 }
    }

    /// A failure per name, each one different, for the capping tests.
    fn failures(names: &[&str]) -> Vec<PowerProblem> {
        names.iter().map(|name| PowerProblem::PlanGone { plan: (*name).to_owned() }).collect()
    }

    /// The problems as one English text, a line each, as the history and
    /// the command line write them: what most tests compare.
    trait ProblemText {
        fn problem(&self) -> Option<String>;
    }

    impl ProblemText for PowerStatus {
        fn problem(&self) -> Option<String> {
            (!self.problems.is_empty()).then(|| joined(&self.problems))
        }
    }

    /// What the keeper could not put back, as [`ProblemText`] words it.
    fn kept_problem(keeper: &PowerKeeper) -> Option<String> {
        (!keeper.problems.is_empty()).then(|| joined(&keeper.problems))
    }

    #[test]
    fn no_failure_is_no_problem() {
        assert_eq!(
            name_failures(Vec::new(), PowerProblem::MoreUnread),
            [],
            "(no failure): expected no problem"
        );
    }

    #[test]
    fn failures_up_to_one_past_the_cap_are_all_named() {
        let all = ["One", "Two", "Three", "Four"];
        // The cap is 3, but a line counting one failure would take the room
        // of the one it hides, so four are named.
        assert_eq!(NAMED_FAILURES, 3, "(cap): the cases below are written for 3");
        for count in 1..=all.len() {
            let named = name_failures(failures(&all[..count]), PowerProblem::MoreUnread);
            assert_eq!(
                named,
                failures(&all[..count]),
                "({count} failures): expected all named | received: {named:?}"
            );
        }
    }

    #[test]
    fn failures_past_the_cap_name_the_first_few_and_count_the_rest() {
        let all = ["One", "Two", "Three", "Four", "Five"];
        let named = name_failures(failures(&all), PowerProblem::MoreUnread);
        let mut expected = failures(&all[..3]);
        expected.push(PowerProblem::MoreUnread(2));
        assert_eq!(
            named, expected,
            "(five failures): expected the first three and a count of the other two"
        );
        let many: Vec<String> = (1..=12).map(|n| format!("Failure {n}")).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        let named = name_failures(failures(&many), PowerProblem::MoreNotPutBack);
        let mut expected = failures(&many[..3]);
        expected.push(PowerProblem::MoreNotPutBack(9));
        assert_eq!(
            named, expected,
            "(twelve failures): expected the first three and a count of nine"
        );
        assert_eq!(
            PowerProblem::MoreNotPutBack(9).to_string(),
            "And 9 more kept power settings couldn't be put back",
            "(count, history): expected the English sentence"
        );
    }

    #[test]
    fn a_failure_told_twice_is_named_once_and_counted_once() {
        let same = name_failures(failures(&["Gone"; 10]), PowerProblem::MoreUnread);
        assert_eq!(same, failures(&["Gone"]), "(ten equal failures): expected one and no count");
        // Five distinct failures hide behind six: the count is of those.
        let mixed =
            name_failures(failures(&["A", "B", "A", "C", "D", "E"]), PowerProblem::MoreUnread);
        let mut expected = failures(&["A", "B", "C"]);
        expected.push(PowerProblem::MoreUnread(2));
        assert_eq!(mixed, expected, "(six failures, five distinct): expected a count of two");
    }

    #[test]
    fn a_created_plan_is_told_once_as_windows_named_it() {
        let (options, mut keeper) = laptop();
        let config = PowerConfig::default();
        assert_eq!(keeper.take_created_plan(), None, "(no change yet): expected no plan");
        let create = PowerChange::CreatePlan { from: SAVER.into(), name: "Quiet".into() };
        apply(&mut keeper, &config, create);
        let created = keeper.take_created_plan();
        let listed = options.plans().unwrap_or_default();
        let copy = listed.iter().find(|plan| plan.name == "Quiet").map(|plan| plan.guid.clone());
        assert_eq!(
            created.as_ref().map(|created| (created.source.as_str(), Some(created.copy.clone()))),
            Some((SAVER, copy)),
            "(plan copied from saver): expected the source and the new GUID | received: {created:?}"
        );
        assert_eq!(keeper.take_created_plan(), None, "(taken once): expected nothing more");
    }

    #[test]
    fn the_status_lists_every_plan_with_the_values_it_has() {
        let (_, keeper) = laptop();
        let status = keeper.status();
        let names: Vec<&str> = status.plans.iter().map(|plan| plan.name.as_str()).collect();
        assert_eq!(
            names,
            ["Balanced", "Power saver"],
            "(plans in the status): expected both, by name"
        );
        assert_eq!(
            status.active_plan, BALANCED_PLAN,
            "(active plan in the status): expected Balanced"
        );
        let value = status.plan(SAVER).and_then(|plan| plan.value("display-off")).cloned();
        assert_eq!(
            value,
            Some(PowerSettingValue {
                setting: "display-off".into(),
                plugged_in: 600,
                battery: 300
            }),
            "(display-off of Power saver in the status): expected the fixture's timeouts"
        );
        assert!(status.hardware.battery, "(laptop): expected a battery");
        assert_eq!(
            (status.hibernation, status.fast_startup),
            (Some(true), Some(true)),
            "(switches read as on): expected both Some(true)"
        );
        assert_eq!(
            status.problem(),
            None,
            "(problem of a status whose reads all worked): expected none"
        );
    }

    /// The reported bug: a failed read was passed off as off, and the
    /// switch looked as real as one that was read.
    #[test]
    fn a_failed_hibernation_read_is_unknown_and_named() {
        let (options, keeper) = laptop();
        options.fail_reads(PowerRead::Hibernation);
        let status = keeper.status();
        assert_eq!(
            status.hibernation, None,
            "(hibernation after a failed read): expected None | received: {:?}",
            status.hibernation
        );
        assert_eq!(
            status.fast_startup,
            Some(true),
            "(fast startup, its own read fine): expected it read as on"
        );
        assert_eq!(
            status.problem().as_deref(),
            Some(HIBERNATION_UNREAD),
            "(problem after a failed hibernation read): expected hibernation and Windows' reason"
        );
        let names: Vec<&str> = status.plans.iter().map(|plan| plan.name.as_str()).collect();
        assert_eq!(
            names,
            ["Balanced", "Power saver"],
            "(plans, their read fine): expected them listed"
        );
    }

    #[test]
    fn a_failed_fast_startup_read_is_unknown_and_named() {
        let (options, keeper) = laptop();
        options.fail_reads(PowerRead::FastStartup);
        let status = keeper.status();
        assert_eq!(
            (status.hibernation, status.fast_startup),
            (Some(true), None),
            "(fast startup after a failed read): expected hibernation read and fast startup None"
        );
        assert_eq!(
            status.problem().as_deref(),
            Some(FAST_STARTUP_UNREAD),
            "(problem after a failed fast startup read): expected fast startup and Windows' reason"
        );
    }

    /// With the first failure the only one named, a switch whose read
    /// failed second looked off with nothing to say why.
    #[test]
    fn every_failed_read_is_named_not_only_the_first() {
        let (options, keeper) = laptop();
        for read in [PowerRead::Plans, PowerRead::Hibernation, PowerRead::FastStartup] {
            options.fail_reads(read);
        }
        let status = keeper.status();
        assert_eq!(
            (status.hibernation, status.fast_startup),
            (None, None),
            "(both switches after failed reads): expected both None"
        );
        assert!(status.plans.is_empty(), "(plans after a failed read): expected none listed");
        // One sentence a line; the active plan, read fine, has none.
        let expected = [PLANS_UNREAD, HIBERNATION_UNREAD, FAST_STARTUP_UNREAD].join("\n");
        assert_eq!(
            status.problem().as_deref(),
            Some(expected.as_str()),
            "(problem after three failed reads): expected one line for each, the active plan unnamed"
        );
    }

    #[test]
    fn a_failed_read_is_named_next_to_a_problem_already_kept() {
        let (options, mut keeper) = laptop();
        let config = PowerConfig {
            enforce: true,
            plugged_in_plan: Some(GONE_PLAN.into()),
            ..PowerConfig::default()
        };
        keeper.trigger(PowerTrigger::Boot, &config, Instant::now());
        options.fail_reads(PowerRead::Hibernation);
        let expected = format!("{}\n{HIBERNATION_UNREAD}", gone_plan_not_switched_on());
        assert_eq!(
            keeper.status().problem().as_deref(),
            Some(expected.as_str()),
            "(kept plan missing, hibernation unread): expected the kept problem, then the unread switch"
        );
    }

    /// The reported bug: the setting was dropped from its plan and the page
    /// showed it as missing, with no problem saying why.
    #[test]
    fn a_setting_that_could_not_be_read_is_named_with_its_plan() {
        let (options, keeper) = laptop();
        options.fail_value_reads(SAVER, VIDEO, DISPLAY_OFF);
        let status = keeper.status();
        let expected = format!(
            "The \"Turn off the screen after\" setting of \"Power saver\" couldn't be read: \
             read power setting {VIDEO}/{DISPLAY_OFF}: access denied (error 5)"
        );
        assert_eq!(
            status.problem().as_deref(),
            Some(expected.as_str()),
            "(display-off of Power saver unreadable): expected the setting and its plan named"
        );
        assert_eq!(
            status.plan(SAVER).and_then(|plan| plan.value("display-off")),
            None,
            "(unreadable setting): expected it left out of its plan, not shown as a value"
        );
        let balanced = status.plan(BALANCED_PLAN).and_then(|plan| plan.value("display-off"));
        assert_eq!(
            balanced.map(|value| (value.plugged_in, value.battery)),
            Some((600, 300)),
            "(same setting in Balanced, read fine): expected the fixture's timeouts listed"
        );
    }

    /// Windows says a setting is absent with an answer, not an error; a PC
    /// without the hardware for one is no reason for a banner.
    #[test]
    fn a_setting_a_plan_does_not_have_is_not_a_failure() {
        let options = FakePowerOptions::default();
        options.add_plan(BALANCED_PLAN, "Balanced");
        let keeper = PowerKeeper::new(Box::new(options));
        let status = keeper.status();
        assert_eq!(
            status.problem(),
            None,
            "(plan without any setting): expected no problem | received: {:?}",
            status.problem()
        );
        assert_eq!(
            status.plan(BALANCED_PLAN).map(|plan| plan.values.len()),
            Some(0),
            "(plan without any setting): expected it listed with no values"
        );
    }

    #[test]
    fn unreadable_settings_past_the_cap_are_counted_after_the_ones_named() {
        let (options, keeper) = laptop();
        define_every_setting(&options, BALANCED_PLAN);
        let failing = fail_first_settings(&options, BALANCED_PLAN, NAMED_FAILURES + 3);
        let mut lines: Vec<String> =
            failing[..NAMED_FAILURES].iter().map(unread_setting_line).collect();
        lines.push("And 3 more power settings couldn't be read".into());
        assert_eq!(
            keeper.status().problem(),
            Some(lines.join("\n")),
            "(six unreadable settings): expected the first three named, then a count of the other three"
        );
    }

    /// With every setting of a plan failing, the sentence of a switch that
    /// shows "Unknown" must still be the first thing the banner says.
    #[test]
    fn a_broken_plan_does_not_push_a_switchs_sentence_off_the_banner() {
        let (options, keeper) = laptop();
        define_every_setting(&options, BALANCED_PLAN);
        fail_first_settings(&options, BALANCED_PLAN, POWER_SETTINGS.len());
        options.fail_reads(PowerRead::Hibernation);
        let hidden = POWER_SETTINGS.len() - NAMED_FAILURES;
        let mut lines = vec![HIBERNATION_UNREAD.to_owned()];
        lines.extend(POWER_SETTINGS[..NAMED_FAILURES].iter().map(unread_setting_line));
        lines.push(format!("And {hidden} more power settings couldn't be read"));
        assert_eq!(
            keeper.status().problem(),
            Some(lines.join("\n")),
            "(every setting of Balanced and hibernation unreadable): expected hibernation first, then the named settings and the count"
        );
    }

    #[test]
    fn a_change_that_is_not_kept_stores_nothing() {
        let (options, mut keeper) = laptop();
        let config = PowerConfig::default();
        let stored = keeper.change(screen(SAVER, None, Some(60)), &config).unwrap();
        assert_eq!(stored, None, "(not enforced): expected nothing to store");
        assert_eq!(
            display_off(&options, SAVER),
            Some(PowerValues { ac: 600, dc: 60 }),
            "(display-off of Power saver after a change that is not kept): expected 600 plugged in and 60 on battery"
        );
        assert_eq!(
            keeper.change(PowerChange::Hibernation(false), &config).unwrap(),
            None,
            "(hibernation turned off, not kept): expected nothing to store"
        );
        assert_eq!(keeper.status().hibernation, Some(false), "(hibernation turned off)");
    }

    #[test]
    fn keeping_records_what_is_in_effect_for_the_plans_in_use() {
        let (_, mut keeper) = laptop();
        let config = apply(&mut keeper, &PowerConfig::default(), PowerChange::Enforce(true));
        assert!(
            config.enforce,
            "(config after turning keeping on): expected enforce | received: {config:?}"
        );
        assert_eq!(
            config.plugged_in_plan.as_deref(),
            Some(BALANCED_PLAN),
            "(plan kept after turning keeping on): expected the active plan"
        );
        assert_eq!(
            (config.hibernation, config.fast_startup),
            (Some(true), Some(true)),
            "(kept hibernation and fast startup): expected what is in effect"
        );
        assert_eq!(
            config.values,
            [PlanValue {
                plan: BALANCED_PLAN.into(),
                setting: "display-off".into(),
                plugged_in: 600,
                battery: 300
            }],
            "(kept values): expected only the plan in use, and only the settings it has"
        );

        let stopped = apply(&mut keeper, &config, PowerChange::Enforce(false));
        assert_eq!(
            stopped,
            PowerConfig { plugged_in_plan: Some(BALANCED_PLAN.into()), ..PowerConfig::default() },
            "(stopped keeping): expected the chosen plan to stay and the rest to go"
        );
    }

    #[test]
    fn a_kept_value_changed_elsewhere_is_put_back_and_a_writer_that_insists_is_held_back() {
        let (options, mut keeper) = laptop();
        let config = apply(&mut keeper, &PowerConfig::default(), PowerChange::Enforce(true));
        let start = Instant::now();
        for second in 0..CONTEST_THRESHOLD as u64 {
            options.define(BALANCED_PLAN, VIDEO, DISPLAY_OFF, PowerValues { ac: 60, dc: 60 });
            let now = start + Duration::from_secs(second);
            assert!(
                keeper.trigger(PowerTrigger::Changed, &config, now),
                "(restore {second} of a value changed elsewhere): expected it put back | received: not handled"
            );
            assert_eq!(
                display_off(&options, BALANCED_PLAN),
                Some(PowerValues { ac: 600, dc: 300 }),
                "(display-off of Balanced after restore {second}): expected the kept value"
            );
        }
        assert!(keeper.status().held_back, "(third restore in a minute): expected held back");

        options.define(BALANCED_PLAN, VIDEO, DISPLAY_OFF, PowerValues { ac: 60, dc: 60 });
        let later = start + Duration::from_secs(10);
        assert!(
            !keeper.trigger(PowerTrigger::Changed, &config, later),
            "(change while held back): expected nothing put back | received: handled"
        );
        assert_eq!(
            display_off(&options, BALANCED_PLAN),
            Some(PowerValues { ac: 60, dc: 60 }),
            "(held back): expected the other writer's value left alone"
        );

        assert!(
            keeper.trigger(PowerTrigger::ApplyAgain, &config, later),
            "(apply again while held back): expected it handled | received: not handled"
        );
        assert_eq!(
            display_off(&options, BALANCED_PLAN),
            Some(PowerValues { ac: 600, dc: 300 }),
            "(display-off of Balanced after applying again): expected the kept value"
        );
        let status = keeper.status();
        assert_eq!(
            (status.held_back, status.problem()),
            (false, None),
            "(status after applying again): expected not held back and no problem"
        );
    }

    /// Told and judged by the one run: the status and the history agree that
    /// five restores a minute apart are no contest.
    #[test]
    fn restores_spread_over_more_than_a_minute_are_neither_a_contest_nor_told_as_one() {
        let (options, mut keeper) = laptop();
        let config = apply(&mut keeper, &PowerConfig::default(), PowerChange::Enforce(true));
        let start = Instant::now();
        for minute in 0..5 {
            options.activate_externally(SAVER);
            let now = start + Duration::from_secs(61 * minute);
            assert!(
                keeper.trigger(PowerTrigger::Changed, &config, now),
                "(restore at {minute} x 61 s): expected the plan put back | received: not handled"
            );
        }
        let status = keeper.status();
        assert!(
            !status.held_back,
            "(five restores 61 s apart): expected not held back | received: {status:?}"
        );
        assert_eq!(
            status.active_plan, BALANCED_PLAN,
            "(plan after the last restore): expected the kept plan"
        );
        let put_back = line(
            HistoryKind::Restored,
            r#"Put back "Balanced" as the plan in use after something else made a change"#,
        );
        assert_eq!(
            told(&mut keeper),
            vec![put_back; 5],
            "(five restores a minute apart): expected five put-back lines and no hold-back line"
        );
    }

    #[test]
    fn nothing_is_put_back_unless_it_is_kept() {
        let (options, mut keeper) = laptop();
        let config =
            PowerConfig { plugged_in_plan: Some(BALANCED_PLAN.into()), ..PowerConfig::default() };
        options.activate_externally(SAVER);
        let now = Instant::now();
        for trigger in [PowerTrigger::Boot, PowerTrigger::Resume, PowerTrigger::Changed] {
            keeper.trigger(trigger, &config, now);
        }
        assert_eq!(
            keeper.status().active_plan,
            SAVER,
            "(plan picked elsewhere, nothing kept): expected it left alone"
        );
        assert_eq!(options.writes(), 0, "(writes when nothing is kept)");
        assert!(watches(&config).is_empty(), "(not enforced): expected no watched key");
    }

    #[test]
    fn the_plan_follows_the_power_source_whether_or_not_it_is_kept() {
        let (options, mut keeper) = laptop();
        let plans = balanced_when_plugged_in_saver_on_battery();
        let config = apply(&mut keeper, &PowerConfig::default(), plans);
        assert!(
            !config.enforce,
            "(config of plans chosen without keeping): expected enforce off | received: {config:?}"
        );
        let now = Instant::now();
        keeper.trigger(PowerTrigger::Boot, &config, now);

        options.set_on_battery(true);
        assert!(
            keeper.trigger(PowerTrigger::SourceChanged, &config, now),
            "(switch to battery): expected the plan switched | received: not handled"
        );
        assert_eq!(
            keeper.status().active_plan,
            SAVER,
            "(plan after switching to battery): expected the battery plan"
        );
        // A battery level change is reported the same way and does nothing.
        options.activate_externally(BALANCED_PLAN);
        assert!(
            !keeper.trigger(PowerTrigger::SourceChanged, &config, now),
            "(battery level change on battery): expected nothing done | received: handled"
        );
        assert_eq!(
            keeper.status().active_plan,
            BALANCED_PLAN,
            "(plan picked on battery after a level change): expected it left alone"
        );

        options.set_on_battery(false);
        options.activate_externally(SAVER);
        assert!(
            keeper.trigger(PowerTrigger::SourceChanged, &config, now),
            "(switch back to the mains): expected the plan switched | received: not handled"
        );
        assert_eq!(
            keeper.status().active_plan,
            BALANCED_PLAN,
            "(plan after switching to the mains): expected the plugged-in plan"
        );
    }

    #[test]
    fn unplugging_while_asleep_switches_the_plan_on_wake() {
        let (options, mut keeper) = laptop();
        let plans = balanced_when_plugged_in_saver_on_battery();
        let config = apply(&mut keeper, &PowerConfig::default(), plans);
        let now = Instant::now();
        keeper.trigger(PowerTrigger::Boot, &config, now);
        options.set_on_battery(true);
        assert!(
            keeper.trigger(PowerTrigger::Resume, &config, now),
            "(wake after unplugging): expected the plan switched | received: not handled"
        );
        assert_eq!(keeper.status().active_plan, SAVER, "(woke on battery): expected its plan");
        // Waking on the same source leaves the user's choice alone.
        options.activate_externally(BALANCED_PLAN);
        keeper.trigger(PowerTrigger::Resume, &config, now);
        assert_eq!(
            keeper.status().active_plan,
            BALANCED_PLAN,
            "(woke on the same source after a pick): expected the user's choice left alone"
        );
    }

    #[test]
    fn starting_on_the_other_source_switches_to_its_plan() {
        let (options, mut keeper) = laptop();
        let config = PowerConfig {
            plugged_in_plan: Some(BALANCED_PLAN.into()),
            battery_plan: Some(SAVER.into()),
            ..PowerConfig::default()
        };
        // Shut down plugged in, on its plan, then started on battery.
        options.set_on_battery(true);
        assert!(
            keeper.trigger(PowerTrigger::Boot, &config, Instant::now()),
            "(boot on battery): expected the plan switched | received: not handled"
        );
        assert_eq!(
            keeper.status().active_plan,
            SAVER,
            "(started on battery with the plugged-in plan active): expected the battery plan"
        );
    }

    #[test]
    fn a_kept_plan_wins_over_one_picked_elsewhere_at_start() {
        let (options, mut keeper) = laptop();
        let config = apply(&mut keeper, &PowerConfig::default(), PowerChange::Enforce(true));
        // Picked in Windows, then a restart. Not kept, the pick would stay
        // (see `nothing_is_put_back_unless_it_is_kept`).
        options.activate_externally(SAVER);
        let mut keeper = PowerKeeper::new(Box::new(options));
        assert!(
            keeper.trigger(PowerTrigger::Boot, &config, Instant::now()),
            "(boot with another plan picked): expected the kept plan put back | received: not handled"
        );
        assert_eq!(
            keeper.status().active_plan,
            BALANCED_PLAN,
            "(kept, started plugged in with another plan picked): expected the kept plan"
        );
    }

    #[test]
    fn a_wake_puts_held_back_settings_back_again() {
        let (options, mut keeper) = laptop();
        let config = apply(&mut keeper, &PowerConfig::default(), PowerChange::Enforce(true));
        let now = Instant::now();
        for _ in 0..CONTEST_THRESHOLD {
            options.activate_externally(SAVER);
            keeper.trigger(PowerTrigger::Changed, &config, now);
        }
        options.activate_externally(SAVER);
        assert!(
            keeper.status().held_back,
            "(restores up to the threshold): expected held back before the wake"
        );
        assert!(
            keeper.trigger(PowerTrigger::Resume, &config, now),
            "(wake while held back): expected it handled | received: not handled"
        );
        let status = keeper.status();
        assert_eq!(status.active_plan, BALANCED_PLAN, "(after a wake): expected the kept plan");
        assert!(!status.held_back, "(after a wake): expected keeping to start over");
    }

    #[test]
    fn choosing_plans_activates_the_one_for_the_current_source() {
        let (options, mut keeper) = laptop();
        options.set_on_battery(true);
        let plans = balanced_when_plugged_in_saver_on_battery();
        apply(&mut keeper, &PowerConfig::default(), plans);
        assert_eq!(
            keeper.status().active_plan,
            SAVER,
            "(plans chosen while on battery): expected the battery plan activated"
        );
    }

    #[test]
    fn a_value_outside_the_settings_list_is_not_recorded() {
        let (options, mut keeper) = laptop();
        let lid = power_setting("lid-close").unwrap();
        // A vendor plan may hold a value the setting's list doesn't name.
        options.define(BALANCED_PLAN, lid.subgroup, lid.setting, PowerValues { ac: 1, dc: 7 });
        let config = apply(&mut keeper, &PowerConfig::default(), PowerChange::Enforce(true));
        assert!(
            config.values.iter().all(|value| value.setting != "lid-close"),
            "(kept values): expected no lid-close value | received: {:?}",
            config.values
        );
        assert_eq!(config.validate(), Ok(()), "(kept settings): expected them to load again");
    }

    #[test]
    fn a_profile_from_before_a_setting_existed_gets_it_recorded() {
        let (_, mut keeper) = laptop();
        let config = apply(&mut keeper, &PowerConfig::default(), PowerChange::Enforce(true));
        assert_eq!(keeper.with_new_settings(&config), None, "(complete profile)");

        let mut older = config.clone();
        older.values.retain(|value| value.setting != "display-off");
        let mut completed = keeper
            .with_new_settings(&older)
            .expect("(profile without display-off): expected the setting recorded");
        let mut expected = config;
        let by_place =
            |a: &PlanValue, b: &PlanValue| (&a.plan, &a.setting).cmp(&(&b.plan, &b.setting));
        completed.values.sort_by(by_place);
        expected.values.sort_by(by_place);
        assert_eq!(completed, expected, "(profile without display-off)");

        older.enforce = false;
        assert_eq!(keeper.with_new_settings(&older), None, "(nothing kept)");
    }

    #[test]
    fn settings_that_would_not_load_again_are_not_kept() {
        let (_, mut keeper) = laptop();
        let config = apply(&mut keeper, &PowerConfig::default(), PowerChange::Enforce(true));
        // Values of other plans fill the profile up to its limit.
        let mut full = config;
        full.values = (0..MAX_PLAN_VALUES)
            .map(|index| PlanValue {
                plan: format!("00000000-0000-4000-8000-{index:012x}"),
                setting: "display-off".into(),
                plugged_in: 600,
                battery: 300,
            })
            .collect();
        assert_eq!(full.validate(), Ok(()), "(full profile): expected it to load");

        let error = keeper.change(screen(SAVER, Some(1200), None), &full).unwrap_err();
        assert_eq!(error.code, ErrorCode::Invalid, "(one value past the limit): error code");
        assert_eq!(
            error.to_string(),
            format!(
                "The power settings can't be kept: (value): expected at most {MAX_PLAN_VALUES} values | received: \"{}\"",
                MAX_PLAN_VALUES + 1
            ),
            "(one value past the limit): expected a refusal to keep"
        );
    }

    #[test]
    fn a_kept_change_is_recorded_for_its_plan() {
        let (_, mut keeper) = laptop();
        let config = apply(&mut keeper, &PowerConfig::default(), PowerChange::Enforce(true));
        let config = apply(&mut keeper, &config, screen(BALANCED_PLAN, Some(1200), None));
        let kept = config.values.iter().find(|value| value.setting == "display-off").cloned();
        assert_eq!(
            kept.map(|value| (value.plugged_in, value.battery)),
            Some((1200, 300)),
            "(kept display-off of Balanced after a kept change): expected 1200 plugged in and 300 on battery"
        );
        let config = apply(&mut keeper, &config, PowerChange::FastStartup(false));
        assert_eq!(
            config.fast_startup,
            Some(false),
            "(fast startup turned off while kept): expected it stored as off"
        );
    }

    #[test]
    fn plans_are_created_renamed_and_deleted_unless_in_use() {
        let (_, mut keeper) = laptop();
        let config = PowerConfig { plugged_in_plan: Some(SAVER.into()), ..PowerConfig::default() };
        let create = PowerChange::CreatePlan { from: BALANCED_PLAN.into(), name: " Quiet ".into() };
        assert_eq!(keeper.change(create, &config).unwrap(), None, "(new plan): nothing to store");
        let created = keeper.status().plans.into_iter().find(|plan| plan.name == "Quiet");
        let created = created.expect("(new plan): expected it listed, its name trimmed");
        let rename = PowerChange::RenamePlan { plan: created.guid.clone(), name: "Calm".into() };
        keeper.change(rename, &config).unwrap();
        assert_eq!(
            keeper.status().plan(&created.guid).map(|plan| plan.name.clone()),
            Some("Calm".into()),
            "(plan after a rename): expected the new name"
        );

        // The page's button says "Remove", so the refusal does too.
        let in_use = "This plan is in use. Switch to another plan before removing it.";
        let chosen = "SysPilot uses this plan. Choose another plan for when the PC is plugged in or on battery first.";
        for (plan, expected) in [(BALANCED_PLAN, in_use), (SAVER, chosen)] {
            let error = keeper.change(PowerChange::DeletePlan { plan: plan.into() }, &config);
            let message = error.expect_err(plan).to_string();
            assert_eq!(message, expected, "(delete {plan}): refusal");
        }
        keeper.change(PowerChange::DeletePlan { plan: created.guid.clone() }, &config).unwrap();
        assert_eq!(
            keeper.status().plan(&created.guid),
            None,
            "(plan deleted): expected it gone from the status"
        );
        let missing = keeper.change(PowerChange::DeletePlan { plan: created.guid }, &config);
        assert_eq!(
            missing.unwrap_err().code,
            ErrorCode::NotFound,
            "(deleting the plan again): expected NotFound"
        );
    }

    /// The page says "Add", "Rename" and "Remove" for plans (the glossary's
    /// words), so a refusal by Windows says the same.
    #[test]
    fn a_plan_change_windows_refuses_is_worded_as_the_page_words_it() {
        let (options, mut keeper) = laptop();
        let config = PowerConfig::default();
        let added = PowerChange::CreatePlan { from: SAVER.into(), name: "Quiet".into() };
        let renamed = PowerChange::RenamePlan { plan: SAVER.into(), name: "Calm".into() };
        let removed = PowerChange::DeletePlan { plan: SAVER.into() };
        options.fail_plan_changes();
        for (change, expected) in [
            (
                added,
                format!(
                    "Windows didn't add the plan. copy power plan {SAVER}: access denied (error 5)"
                ),
            ),
            (
                renamed,
                format!(
                    "Windows didn't rename the plan. rename power plan {SAVER}: access denied (error 5)"
                ),
            ),
            (
                removed,
                format!(
                    "Windows didn't remove the plan. delete power plan {SAVER}: access denied (error 5)"
                ),
            ),
        ] {
            let error = keeper.change(change, &config).expect_err("(refused plan change)");
            assert_eq!(error.code, ErrorCode::Failed, "(refused plan change): expected Failed");
            assert_eq!(error.to_string(), expected, "(refused plan change): message");
        }
        assert_eq!(options.writes(), 0, "(refused changes): expected nothing written");
    }

    /// Review of #92: a desktop whose profile came from a laptop had no way
    /// to change the plan chosen for on battery, so could never remove it.
    #[test]
    fn a_desktop_removes_the_plan_its_profile_names_for_on_battery() {
        let (options, mut keeper) = laptop();
        options.set_hardware(PowerHardware::default());
        let config = PowerConfig {
            plugged_in_plan: Some(BALANCED_PLAN.into()),
            battery_plan: Some(SAVER.into()),
            ..PowerConfig::default()
        };
        let stored =
            keeper.change(PowerChange::DeletePlan { plan: SAVER.into() }, &config).unwrap_or_else(
                |error| panic!("(desktop, battery plan): expected Ok | received: {error}"),
            );
        assert_eq!(
            stored.map(|next| next.battery_plan),
            Some(None),
            "(desktop, battery plan removed): expected the choice dropped with it"
        );
        assert_eq!(keeper.status().plan(SAVER), None, "(desktop): expected the plan gone");
    }

    #[test]
    fn fast_startup_cannot_be_turned_on_without_hibernation() {
        let (options, mut keeper) = laptop();
        options.set_switches_externally(false, false);
        let error =
            keeper.change(PowerChange::FastStartup(true), &PowerConfig::default()).unwrap_err();
        assert_eq!(
            error.code,
            ErrorCode::Invalid,
            "(fast startup on, hibernation off): expected an Invalid refusal"
        );
        assert_eq!(keeper.status().fast_startup, Some(false), "(refused): expected it left off");
        assert_eq!(options.writes(), 0, "(refused): expected nothing written");
    }

    /// Turning fast startup on took an unread hibernation for off and said
    /// to turn hibernation on, which it may well be.
    #[test]
    fn fast_startup_is_not_refused_for_hibernation_being_off_when_hibernation_is_unread() {
        let (options, mut keeper) = laptop();
        options.set_switches_externally(true, false);
        options.fail_reads(PowerRead::Hibernation);
        let error =
            keeper.change(PowerChange::FastStartup(true), &PowerConfig::default()).unwrap_err();
        assert_eq!(
            error.code,
            ErrorCode::Failed,
            "(fast startup on, hibernation unread): expected a failure, not Invalid | received: {error:?}"
        );
        assert_eq!(
            error.to_string(),
            "Windows didn't say whether hibernation is on. read the power capabilities: access denied (error 5)",
            "(fast startup on, hibernation unread): expected the unread hibernation named"
        );
        assert_eq!(options.writes(), 0, "(refused): expected nothing written");

        // Turning it off needs no answer about hibernation.
        options.set_switches_externally(true, true);
        keeper.change(PowerChange::FastStartup(false), &PowerConfig::default()).unwrap();
        assert_eq!(
            keeper.status().fast_startup,
            Some(false),
            "(fast startup off, hibernation unread): expected it turned off"
        );
    }

    #[test]
    fn a_kept_plan_that_was_deleted_elsewhere_is_reported() {
        let (_, mut keeper) = laptop();
        let config = PowerConfig {
            enforce: true,
            plugged_in_plan: Some(GONE_PLAN.into()),
            ..PowerConfig::default()
        };
        keeper.trigger(PowerTrigger::Boot, &config, Instant::now());
        let expected = format!(
            "The plan {GONE_PLAN} couldn't be switched on: activate power plan {GONE_PLAN}: not found (error 2)"
        );
        assert_eq!(
            keeper.status().problem().as_deref(),
            Some(expected.as_str()),
            "(missing plan): expected it named, with Windows' reason"
        );
    }

    /// What the keeper queued for the History page since the last call, as
    /// kind and detail.
    fn told(keeper: &mut PowerKeeper) -> Vec<(HistoryKind, String)> {
        keeper.take_events().into_iter().map(|event| (event.kind, event.text())).collect()
    }

    fn line(kind: HistoryKind, detail: &str) -> (HistoryKind, String) {
        (kind, detail.to_owned())
    }

    /// What a kept plan that is gone fails with: no name to give, so the GUID.
    fn gone_plan_not_switched_on() -> String {
        format!(
            "The plan {GONE_PLAN} couldn't be switched on: activate power plan {GONE_PLAN}: not found (error 2)"
        )
    }

    /// What a switch to a battery plan that is gone fails with.
    fn gone_plan_not_followed() -> String {
        format!(
            "The plan for this power source wasn't switched on: activate power plan {GONE_PLAN}: not found (error 2)"
        )
    }

    /// Balanced plugged in and Power saver on battery, not kept, with the
    /// keeper started on the power source the laptop has.
    fn following_plans() -> (FakePowerOptions, PowerKeeper, PowerConfig) {
        let (options, mut keeper) = laptop();
        let plans = balanced_when_plugged_in_saver_on_battery();
        let config = apply(&mut keeper, &PowerConfig::default(), plans);
        keeper.trigger(PowerTrigger::Boot, &config, Instant::now());
        assert!(told(&mut keeper).is_empty(), "(fixture): expected a start on the right plan");
        (options, keeper, config)
    }

    #[test]
    fn following_the_power_source_is_told_with_the_plan_and_the_source() {
        let (options, mut keeper, config) = following_plans();
        let now = Instant::now();

        options.set_on_battery(true);
        keeper.trigger(PowerTrigger::SourceChanged, &config, now);
        assert_eq!(
            told(&mut keeper),
            [line(
                HistoryKind::Applied,
                r#"Switched to "Power saver" because the PC is on battery"#
            )],
            "(unplugged): expected one line with the plan's name and the source"
        );

        // A battery level change is reported like a source change and is no news.
        keeper.trigger(PowerTrigger::SourceChanged, &config, now);
        assert!(told(&mut keeper).is_empty(), "(battery level only): expected no line");

        options.set_on_battery(false);
        keeper.trigger(PowerTrigger::SourceChanged, &config, now);
        assert_eq!(
            told(&mut keeper),
            [line(HistoryKind::Applied, r#"Switched to "Balanced" because the PC is plugged in"#)],
            "(plugged in again): expected the plugged-in plan told"
        );
    }

    #[test]
    fn a_plan_already_active_for_the_new_source_is_not_told() {
        let (options, mut keeper, config) = following_plans();
        options.set_on_battery(true);
        options.activate_externally(SAVER);
        keeper.trigger(PowerTrigger::SourceChanged, &config, Instant::now());
        assert!(
            told(&mut keeper).is_empty(),
            "(battery plan already active): expected nothing to tell, as nothing was switched"
        );
    }

    #[test]
    fn waking_or_starting_on_the_other_source_is_told_as_a_switch() {
        let (options, mut keeper, config) = following_plans();
        options.set_on_battery(true);
        keeper.trigger(PowerTrigger::Resume, &config, Instant::now());
        assert_eq!(
            told(&mut keeper),
            [line(
                HistoryKind::Applied,
                r#"Switched to "Power saver" because the PC is on battery"#
            )],
            "(woke on battery after sleeping plugged in): expected the switch told"
        );

        // A new service on the other source, the plugged-in plan still active.
        options.set_on_battery(false);
        let mut restarted = PowerKeeper::new(Box::new(options.clone()));
        options.set_on_battery(true);
        options.activate_externally(BALANCED_PLAN);
        restarted.trigger(PowerTrigger::Boot, &config, Instant::now());
        assert_eq!(
            told(&mut restarted),
            [line(
                HistoryKind::Applied,
                r#"Switched to "Power saver" because the PC is on battery"#
            )],
            "(started on battery with the plugged-in plan active): expected the switch told"
        );
    }

    #[test]
    fn a_forgotten_source_is_looked_at_again_like_the_first_look_of_a_start() {
        let (options, mut keeper, config) = following_plans();
        // Unplugged while the settings were not known: the keeper saw the
        // source and had no plan to follow for it.
        options.set_on_battery(true);
        keeper.trigger(PowerTrigger::SourceChanged, &PowerConfig::default(), Instant::now());
        keeper.trigger(PowerTrigger::Boot, &config, Instant::now());
        assert!(
            told(&mut keeper).is_empty(),
            "(source already seen): expected a start to find no change of source"
        );

        keeper.forget_source();
        keeper.trigger(PowerTrigger::Boot, &config, Instant::now());

        assert_eq!(
            told(&mut keeper),
            [line(
                HistoryKind::Applied,
                r#"Switched to "Power saver" because the PC is on battery"#
            )],
            "(start after the source was forgotten, plugged-in plan on): expected the switch told"
        );
    }

    #[test]
    fn a_kept_plan_following_the_source_is_a_switch_and_not_a_put_back() {
        let (options, mut keeper) = laptop();
        let plans = balanced_when_plugged_in_saver_on_battery();
        let config = apply(&mut keeper, &PowerConfig::default(), plans);
        let config = apply(&mut keeper, &config, PowerChange::Enforce(true));
        keeper.trigger(PowerTrigger::Boot, &config, Instant::now());
        assert!(
            told(&mut keeper).is_empty(),
            "(fixture): expected a start with everything in place"
        );

        options.set_on_battery(true);
        keeper.trigger(PowerTrigger::Resume, &config, Instant::now());
        assert_eq!(
            told(&mut keeper),
            [line(
                HistoryKind::Applied,
                r#"Switched to "Power saver" because the PC is on battery"#
            )],
            "(kept, woke on battery): expected a switch, not Restored"
        );
    }

    #[test]
    fn a_plan_put_back_after_another_program_changed_it_is_told() {
        let (options, mut keeper) = laptop();
        let config = apply(&mut keeper, &PowerConfig::default(), PowerChange::Enforce(true));
        options.activate_externally(SAVER);
        keeper.trigger(PowerTrigger::Changed, &config, Instant::now());
        assert_eq!(
            told(&mut keeper),
            [line(
                HistoryKind::Restored,
                r#"Put back "Balanced" as the plan in use after something else made a change"#
            )],
            "(plan changed in Windows, kept): expected it told as put back"
        );
    }

    #[test]
    fn a_line_of_settings_put_back_says_what_caused_it_unless_the_user_asked() {
        let expected = [
            (PowerTrigger::Boot, Some(HistoryCause::Restart)),
            (PowerTrigger::Resume, Some(HistoryCause::Wake)),
            (PowerTrigger::Changed, Some(HistoryCause::ChangedElsewhere)),
            (PowerTrigger::ApplyAgain, None),
            (PowerTrigger::SourceChanged, None),
        ];
        for (trigger, cause) in expected {
            assert_eq!(
                trigger.cause(),
                cause,
                "({trigger:?}): expected {cause:?} at the end of the line"
            );
        }

        // Apply again is the user's: the line says what, not why.
        let (options, mut keeper) = laptop();
        let config = apply(&mut keeper, &PowerConfig::default(), PowerChange::Enforce(true));
        options.define(BALANCED_PLAN, VIDEO, DISPLAY_OFF, PowerValues { ac: 60, dc: 60 });
        keeper.trigger(PowerTrigger::ApplyAgain, &config, Instant::now());
        let lines = told(&mut keeper);
        assert_eq!(
            lines,
            [line(HistoryKind::Restored, r#"Put back 1 setting of "Balanced""#)],
            "(Apply again): expected the line without a cause | received: {lines:?}"
        );
    }

    #[test]
    fn put_back_settings_are_counted_per_plan() {
        let (options, mut keeper) = laptop();
        let sleep = power_setting("sleep-after").unwrap();
        options.define(
            BALANCED_PLAN,
            sleep.subgroup,
            sleep.setting,
            PowerValues { ac: 1800, dc: 900 },
        );
        let plans = balanced_when_plugged_in_saver_on_battery();
        let config = apply(&mut keeper, &PowerConfig::default(), plans);
        let config = apply(&mut keeper, &config, PowerChange::Enforce(true));
        assert_eq!(config.values.len(), 3, "(fixture): expected three kept values {config:?}");

        // One setting of Power saver, and two of Balanced.
        options.define(SAVER, VIDEO, DISPLAY_OFF, PowerValues { ac: 60, dc: 60 });
        options.define(BALANCED_PLAN, VIDEO, DISPLAY_OFF, PowerValues { ac: 60, dc: 60 });
        options.define(
            BALANCED_PLAN,
            sleep.subgroup,
            sleep.setting,
            PowerValues { ac: 60, dc: 60 },
        );
        keeper.trigger(PowerTrigger::Changed, &config, Instant::now());
        assert_eq!(
            told(&mut keeper),
            [line(
                HistoryKind::Restored,
                r#"Put back 2 settings of "Balanced" and 1 setting of "Power saver" after something else made a change"#
            )],
            "(three values changed in two plans): expected one line counting each plan's"
        );
    }

    #[test]
    fn a_restore_lists_the_plans_once_however_many_lines_it_names() {
        // The plan in use and a setting of it are both named in the line, and
        // a failure would name a plan too: one listing serves them all.
        let (options, mut keeper) = laptop();
        let config = apply(&mut keeper, &PowerConfig::default(), PowerChange::Enforce(true));
        options.activate_externally(SAVER);
        options.define(BALANCED_PLAN, VIDEO, DISPLAY_OFF, PowerValues { ac: 60, dc: 60 });
        let before = options.listings();
        keeper.trigger(PowerTrigger::Resume, &config, Instant::now());
        assert_eq!(
            options.listings() - before,
            1,
            "(listings of the plans by one restore that switched the plan and put a setting back)"
        );
        assert_eq!(
            told(&mut keeper),
            [line(
                HistoryKind::Restored,
                r#"Put back "Balanced" as the plan in use and 1 setting of "Balanced" after the PC woke up"#
            )],
            "(the line of that restore): expected both plans named"
        );
    }

    #[test]
    fn following_the_power_source_lists_the_plans_once() {
        let (options, mut keeper) = laptop();
        let plans = balanced_when_plugged_in_saver_on_battery();
        let config = apply(&mut keeper, &PowerConfig::default(), plans);
        let now = Instant::now();
        keeper.trigger(PowerTrigger::Boot, &config, now);
        options.set_on_battery(true);
        let before = options.listings();
        keeper.trigger(PowerTrigger::SourceChanged, &config, now);
        assert_eq!(
            options.listings() - before,
            1,
            "(listings of the plans by one switch to the plan of the new power source)"
        );
        assert_eq!(
            told(&mut keeper),
            [line(
                HistoryKind::Applied,
                r#"Switched to "Power saver" because the PC is on battery"#
            )],
            "(the line of that switch)"
        );
    }

    #[test]
    fn hibernation_and_fast_startup_are_told_after_the_plan_and_its_settings() {
        let (options, mut keeper) = laptop();
        let config = apply(&mut keeper, &PowerConfig::default(), PowerChange::Enforce(true));
        options.activate_externally(SAVER);
        options.define(BALANCED_PLAN, VIDEO, DISPLAY_OFF, PowerValues { ac: 60, dc: 60 });
        options.set_switches_externally(false, false);
        keeper.trigger(PowerTrigger::Resume, &config, Instant::now());
        assert_eq!(
            told(&mut keeper),
            [line(
                HistoryKind::Restored,
                r#"Put back "Balanced" as the plan in use, 1 setting of "Balanced", hibernation on and fast startup on after the PC woke up"#
            )],
            "(everything changed while asleep): expected one line listing it in the page's order"
        );

        options.set_switches_externally(true, true);
        let off = PowerConfig { hibernation: Some(false), fast_startup: Some(false), ..config };
        keeper.trigger(PowerTrigger::Changed, &off, Instant::now());
        assert_eq!(
            told(&mut keeper),
            [line(
                HistoryKind::Restored,
                "Put back hibernation off and fast startup off after something else made a change"
            )],
            "(kept off, turned on elsewhere): expected the state put back named"
        );
    }

    #[test]
    fn being_held_back_is_told_once_after_the_restore_that_caused_it() {
        let (options, mut keeper) = laptop();
        let config = apply(&mut keeper, &PowerConfig::default(), PowerChange::Enforce(true));
        let start = Instant::now();
        let put_back = line(
            HistoryKind::Restored,
            r#"Put back 1 setting of "Balanced" after something else made a change"#,
        );
        for second in 0..CONTEST_THRESHOLD as u64 {
            options.define(BALANCED_PLAN, VIDEO, DISPLAY_OFF, PowerValues { ac: 60, dc: 60 });
            keeper.trigger(PowerTrigger::Changed, &config, start + Duration::from_secs(second));
            let lines = told(&mut keeper);
            let last = second + 1 == CONTEST_THRESHOLD as u64;
            let expected = if last {
                vec![
                    put_back.clone(),
                    line(HistoryKind::Contested, syspilot_proto::power::HELD_BACK_TEXT),
                ]
            } else {
                vec![put_back.clone()]
            };
            assert_eq!(
                lines,
                expected,
                "(restore {}): expected the hold-back after the third only",
                second + 1
            );
        }

        options.define(BALANCED_PLAN, VIDEO, DISPLAY_OFF, PowerValues { ac: 60, dc: 60 });
        let later = start + Duration::from_secs(10);
        keeper.trigger(PowerTrigger::Changed, &config, later);
        assert!(told(&mut keeper).is_empty(), "(change while held back): expected nothing told");

        keeper.trigger(PowerTrigger::ApplyAgain, &config, later);
        assert_eq!(
            told(&mut keeper),
            [line(HistoryKind::Restored, r#"Put back 1 setting of "Balanced""#)],
            "(apply again): expected the put back told, without a cause, and no new hold-back"
        );
    }

    /// Review of #98: a change on the Power page cleared the problem, so the
    /// attempt its own write set off told the same failure again.
    #[test]
    fn a_change_on_the_page_does_not_tell_a_failure_again() {
        let (options, mut keeper) = laptop();
        let config = PowerConfig {
            enforce: true,
            plugged_in_plan: Some(GONE_PLAN.into()),
            ..PowerConfig::default()
        };
        let now = Instant::now();
        keeper.trigger(PowerTrigger::Boot, &config, now);
        assert_eq!(
            told(&mut keeper),
            [line(HistoryKind::Failed, &gone_plan_not_switched_on())],
            "(kept plan gone): expected one Failed line"
        );

        options.set_switches_externally(true, true);
        let stored = keeper
            .change(PowerChange::Hibernation(false), &config)
            .unwrap_or_else(|error| panic!("(hibernation off): expected Ok | received: {error}"));
        let config = stored.unwrap_or(config);
        keeper.trigger(PowerTrigger::Changed, &config, now);
        let lines = told(&mut keeper);
        assert!(
            lines.is_empty(),
            "(user's change, then the same failure): expected no line | received: {lines:?}"
        );
    }

    /// Review of #98: the failed switch on unplugging and the failed restore
    /// worded the same failure differently, so each told the other as new.
    #[test]
    fn a_wake_or_change_after_a_failed_unplug_tells_nothing_new() {
        let (options, mut keeper) = laptop();
        let config = PowerConfig {
            enforce: true,
            plugged_in_plan: Some(BALANCED_PLAN.into()),
            battery_plan: Some(GONE_PLAN.into()),
            ..PowerConfig::default()
        };
        let now = Instant::now();
        options.set_on_battery(true);
        keeper.trigger(PowerTrigger::Boot, &config, now);
        assert_eq!(
            told(&mut keeper),
            [line(HistoryKind::Failed, &gone_plan_not_switched_on())],
            "(on battery, battery plan gone): expected one line"
        );

        options.set_on_battery(false);
        keeper.trigger(PowerTrigger::SourceChanged, &config, now);
        told(&mut keeper);
        options.set_on_battery(true);
        keeper.trigger(PowerTrigger::SourceChanged, &config, now);
        assert_eq!(
            told(&mut keeper),
            [line(HistoryKind::Failed, &gone_plan_not_followed())],
            "(unplugged, switch failed): expected one line"
        );

        keeper.trigger(PowerTrigger::Resume, &config, now);
        keeper.trigger(PowerTrigger::Changed, &config, now);
        let lines = told(&mut keeper);
        assert!(
            lines.is_empty(),
            "(wake and change, same failures): expected no line | received: {lines:?}"
        );
    }

    #[test]
    fn a_failed_attempt_is_told_once_until_the_problem_changes() {
        let (_, mut keeper) = laptop();
        let config = PowerConfig {
            enforce: true,
            plugged_in_plan: Some(GONE_PLAN.into()),
            ..PowerConfig::default()
        };
        let now = Instant::now();
        keeper.trigger(PowerTrigger::Boot, &config, now);
        // A plan that is gone has no name to give, so the GUID stands in.
        assert_eq!(
            told(&mut keeper),
            [line(HistoryKind::Failed, &gone_plan_not_switched_on())],
            "(kept plan that is gone): expected one Failed line"
        );

        // The same failure at the next registry change and the next wake.
        keeper.trigger(PowerTrigger::Changed, &config, now);
        keeper.trigger(PowerTrigger::Resume, &config, now);
        assert!(told(&mut keeper).is_empty(), "(same problem again): expected it told once");

        // Another plan that is gone is another problem.
        let other = "00000000-0000-4000-8000-0000000000fe";
        let config = PowerConfig { plugged_in_plan: Some(other.into()), ..config };
        keeper.trigger(PowerTrigger::ApplyAgain, &config, now);
        let other_gone = format!(
            "The plan {other} couldn't be switched on: activate power plan {other}: not found (error 2)"
        );
        assert_eq!(
            told(&mut keeper),
            [line(HistoryKind::Failed, &other_gone)],
            "(another plan that is gone): expected a new Failed line naming {other}"
        );

        // Once it works the problem is over, and a failure after that is told again.
        let working = PowerConfig { plugged_in_plan: Some(SAVER.into()), ..config.clone() };
        keeper.trigger(PowerTrigger::ApplyAgain, &working, now);
        told(&mut keeper);
        assert_eq!(
            keeper.status().problem(),
            None,
            "(after a working attempt): expected no problem"
        );
        keeper.trigger(PowerTrigger::ApplyAgain, &config, now);
        assert_eq!(
            told(&mut keeper),
            [line(HistoryKind::Failed, &other_gone)],
            "(the failure again after a working attempt): expected it told again"
        );
    }

    #[test]
    fn a_plan_that_could_not_follow_the_source_is_told_as_failed() {
        let (options, mut keeper) = laptop();
        let config = PowerConfig {
            plugged_in_plan: Some(BALANCED_PLAN.into()),
            battery_plan: Some(GONE_PLAN.into()),
            ..PowerConfig::default()
        };
        keeper.trigger(PowerTrigger::Boot, &config, Instant::now());
        told(&mut keeper);
        options.set_on_battery(true);
        keeper.trigger(PowerTrigger::SourceChanged, &config, Instant::now());
        assert_eq!(
            told(&mut keeper),
            [line(HistoryKind::Failed, &gone_plan_not_followed())],
            "(battery plan that is gone): expected one Failed line"
        );
    }

    /// Review of #92: a plan switch that failed on a source change stayed
    /// the status's problem after a later switch worked, and Home lists
    /// that problem as a failure.
    #[test]
    fn a_switch_that_works_after_one_that_failed_clears_the_problem() {
        let (options, mut keeper) = laptop();
        let config = PowerConfig {
            plugged_in_plan: Some(BALANCED_PLAN.into()),
            battery_plan: Some(GONE_PLAN.into()),
            ..PowerConfig::default()
        };
        keeper.trigger(PowerTrigger::Boot, &config, Instant::now());
        options.set_on_battery(true);
        keeper.trigger(PowerTrigger::SourceChanged, &config, Instant::now());
        assert_eq!(
            keeper.status().problem(),
            Some(gone_plan_not_followed()),
            "(unplugged, battery plan gone): expected the switch named as failed"
        );
        options.set_on_battery(false);
        keeper.trigger(PowerTrigger::SourceChanged, &config, Instant::now());
        let problem = keeper.status().problem();
        assert_eq!(
            problem, None,
            "(plugged in again, plugged-in plan switched on): expected no problem"
        );
    }

    /// #112: with nothing kept, a wake, a start or "Apply again" on the same
    /// source dropped a failed switch from the status without trying it.
    #[test]
    fn a_failed_switch_is_tried_again_and_stays_named_while_it_fails() {
        let (options, mut keeper) = laptop();
        let travel = GONE_PLAN;
        let config = PowerConfig {
            plugged_in_plan: Some(BALANCED_PLAN.into()),
            battery_plan: Some(travel.into()),
            ..PowerConfig::default()
        };
        let now = Instant::now();
        keeper.trigger(PowerTrigger::Boot, &config, now);
        options.set_on_battery(true);
        keeper.trigger(PowerTrigger::SourceChanged, &config, now);
        let failure = keeper.status().problem();
        assert_eq!(
            failure,
            Some(gone_plan_not_followed()),
            "(unplugged, battery plan gone): expected the failed switch"
        );
        told(&mut keeper);

        for trigger in [PowerTrigger::Boot, PowerTrigger::Resume, PowerTrigger::ApplyAgain] {
            keeper.trigger(trigger, &config, now);
            assert_eq!(
                keeper.status().problem(),
                failure,
                "({trigger:?}, plan still gone): expected the failed switch still named"
            );
            let lines = told(&mut keeper);
            assert!(
                lines.is_empty(),
                "({trigger:?}, same failure): expected it told once | received: {lines:?}"
            );
        }

        options.add_plan(travel, "Travel");
        assert!(
            keeper.trigger(PowerTrigger::Resume, &config, now),
            "(plan back, wake): expected the status to change"
        );
        assert_eq!(keeper.status().problem(), None, "(plan back, wake): expected no problem");
        assert_eq!(options.active_plan().as_deref(), Ok(travel), "(plan back, wake): active plan");
        assert_eq!(
            told(&mut keeper),
            [line(HistoryKind::Applied, "Switched to \"Travel\" because the PC is on battery")],
            "(plan back, wake): expected the switch told"
        );
    }

    #[test]
    fn nothing_is_told_when_nothing_changed() {
        let (_, mut keeper) = laptop();
        let config = apply(&mut keeper, &PowerConfig::default(), PowerChange::Enforce(true));
        let now = Instant::now();
        for trigger in [
            PowerTrigger::Boot,
            PowerTrigger::Resume,
            PowerTrigger::Changed,
            PowerTrigger::SourceChanged,
            PowerTrigger::ApplyAgain,
        ] {
            keeper.trigger(trigger, &config, now);
        }
        let lines = told(&mut keeper);
        assert!(lines.is_empty(), "(everything in place): expected no line | received: {lines:?}");
    }

    #[test]
    fn what_the_user_changes_is_not_told() {
        let (_, mut keeper) = laptop();
        let config = apply(&mut keeper, &PowerConfig::default(), PowerChange::Enforce(true));
        let plans = PowerChange::Plans {
            plugged_in: Some(SAVER.into()),
            battery: Some(BALANCED_PLAN.into()),
        };
        let config = apply(&mut keeper, &config, plans);
        let config = apply(&mut keeper, &config, screen(SAVER, Some(1200), None));
        let config = apply(&mut keeper, &config, PowerChange::Hibernation(false));
        apply(&mut keeper, &config, PowerChange::FastStartup(false));
        let lines = told(&mut keeper);
        assert!(
            lines.is_empty(),
            "(changes made on the Power page): expected no line, the page shows them | received: {lines:?}"
        );
    }

    #[test]
    fn each_line_is_handed_over_once() {
        let (options, mut keeper, config) = following_plans();
        options.set_on_battery(true);
        keeper.trigger(PowerTrigger::SourceChanged, &config, Instant::now());
        assert_eq!(
            told(&mut keeper),
            [line(
                HistoryKind::Applied,
                r#"Switched to "Power saver" because the PC is on battery"#
            )],
            "(first call): expected the line"
        );
        assert_eq!(told(&mut keeper), [], "(second call): expected it handed over already");
    }

    #[test]
    fn a_plan_windows_does_not_list_is_named_by_its_guid() {
        let (options, keeper) = laptop();
        let names = keeper.plan_names();
        assert_eq!(
            plan_ref(SAVER, names.as_ref()).to_string(),
            r#""Power saver""#,
            "(label of a plan Windows lists): expected its name, quoted"
        );
        assert_eq!(
            plan_ref(GONE_PLAN, names.as_ref()).to_string(),
            GONE_PLAN,
            "(plan Windows doesn't list): expected the GUID, which still says which"
        );

        options.fail_reads(PowerRead::Plans);
        assert_eq!(keeper.plan_names(), None, "(plans Windows won't list): expected no names");
        assert_eq!(
            plan_ref(SAVER, None).to_string(),
            SAVER,
            "(list Windows won't give): expected the GUID"
        );
    }

    #[test]
    fn a_problem_is_queued_as_a_line_once_and_never_when_there_is_none() {
        let line = |name: &str| PowerEvent {
            kind: HistoryKind::Failed,
            note: HistoryNote::PowerProblems(failures(&[name])),
        };
        let queued = |told: Option<&str>, problem: Option<&str>| {
            let mut events = Vec::new();
            let as_problems = |name: Option<&str>| failures(name.as_slice());
            queue_failure(&mut events, &as_problems(told), &as_problems(problem));
            events
        };
        assert_eq!(queued(None, Some("a")), [line("a")], "(first problem): expected a line");
        assert_eq!(queued(Some("a"), Some("b")), [line("b")], "(another problem): expected a line");
        assert_eq!(queued(Some("a"), Some("a")), [], "(the problem told last): expected no line");
        assert_eq!(queued(Some("a"), None), [], "(no problem now): expected no line");
        assert_eq!(queued(None, None), [], "(no problem at all): expected no line");
    }

    /// The reported bug: only the first failure was kept, so the others went
    /// unsaid until the first was fixed.
    #[test]
    fn every_failure_of_putting_settings_back_is_named_not_only_the_first() {
        let (options, mut keeper) = laptop();
        options.fail_value_reads(SAVER, VIDEO, DISPLAY_OFF);
        options.fail_reads(PowerRead::Hibernation);
        let screen_setting = power_setting("display-off").unwrap();
        let config = PowerConfig {
            enforce: true,
            plugged_in_plan: Some(GONE_PLAN.into()),
            values: vec![kept(SAVER, screen_setting)],
            hibernation: Some(true),
            ..PowerConfig::default()
        };
        keeper.trigger(PowerTrigger::Boot, &config, Instant::now());
        // The plan, the switch and the value, each by what was being put
        // back and where, then what Windows said of it; one a line.
        let saver = power_status_plan_name(&keeper, SAVER);
        let expected = [
            gone_plan_not_switched_on(),
            "Hibernation couldn't be put back: read the power capabilities: access denied (error 5)"
                .to_owned(),
            format!(
                "\"{}\" couldn't be put back in plan \"{saver}\": read power setting {VIDEO}/{DISPLAY_OFF}: access denied (error 5)",
                screen_setting.title
            ),
        ]
        .join("\n");
        assert_eq!(
            keeper.status().problem(),
            Some(expected),
            "(plan gone, value and hibernation unreadable): expected one line for each"
        );
    }

    /// The name Windows lists for `guid`, as the page shows it.
    fn power_status_plan_name(keeper: &PowerKeeper, guid: &str) -> String {
        let status = keeper.status();
        let plan = status.plans.iter().find(|plan| plan.guid == guid);
        plan.unwrap_or_else(|| {
            panic!("(plan {guid}): expected it listed | received: {:?}", status.plans)
        })
        .name
        .clone()
    }

    #[test]
    fn failures_of_putting_settings_back_past_the_cap_are_counted() {
        let (options, mut keeper) = laptop();
        define_every_setting(&options, BALANCED_PLAN);
        let failing = fail_first_settings(&options, BALANCED_PLAN, NAMED_FAILURES + 3);
        let config = PowerConfig {
            enforce: true,
            values: failing.iter().map(|spec| kept(BALANCED_PLAN, spec)).collect(),
            ..PowerConfig::default()
        };
        keeper.trigger(PowerTrigger::Boot, &config, Instant::now());
        let mut lines: Vec<String> =
            failing[..NAMED_FAILURES].iter().map(not_put_back_line).collect();
        lines.push("And 3 more kept power settings couldn't be put back".into());
        assert_eq!(
            keeper.status().problem(),
            Some(lines.join("\n")),
            "(six kept values unreadable): expected the first three named, then a count of the other three"
        );
    }

    /// #113: the status named what could not be put back a second time, as
    /// a read that failed, so six unreadable settings took eight lines.
    #[test]
    fn what_could_not_be_put_back_is_not_named_again_as_unread() {
        let (options, mut keeper) = laptop();
        define_every_setting(&options, BALANCED_PLAN);
        let failing = fail_first_settings(&options, BALANCED_PLAN, NAMED_FAILURES + 3);
        options.fail_reads(PowerRead::Hibernation);
        options.fail_reads(PowerRead::FastStartup);
        let config = PowerConfig {
            enforce: true,
            values: failing.iter().map(|spec| kept(BALANCED_PLAN, spec)).collect(),
            hibernation: Some(true),
            fast_startup: Some(true),
            ..PowerConfig::default()
        };
        keeper.trigger(PowerTrigger::Boot, &config, Instant::now());
        let kept_problem = kept_problem(&keeper);
        let mut lines = vec![
            "Hibernation couldn't be put back: read the power capabilities: access denied (error 5)"
                .to_owned(),
            "Fast startup couldn't be put back: read the fast startup value: access denied (error 5)"
                .to_owned(),
        ];
        lines.extend(failing[..NAMED_FAILURES].iter().map(not_put_back_line));
        lines.push("And 3 more kept power settings couldn't be put back".into());
        assert_eq!(
            kept_problem,
            Some(lines.join("\n")),
            "(two switches, six settings): expected two, three and a count"
        );
        let status = keeper.status();
        assert_eq!(
            status.problem(),
            kept_problem,
            "(everything unread is kept): expected one sentence per failure"
        );
        assert_eq!(
            (status.hibernation, status.fast_startup),
            (None, None),
            "(unread switches): expected them left out, named or not"
        );

        // A setting that isn't kept is no part of that problem.
        let other = &POWER_SETTINGS[NAMED_FAILURES + 3];
        options.fail_value_reads(BALANCED_PLAN, other.subgroup, other.setting);
        let with_unread = format!("{}\n{}", lines.join("\n"), unread_setting_line(other));
        assert_eq!(
            keeper.status().problem(),
            Some(with_unread),
            "(one more setting, not kept): expected it alone as unread, after the kept problem"
        );

        // The user's change starts over: what is unread now is said as that.
        keeper.change(PowerChange::Enforce(false), &config).unwrap();
        let mut unread = vec![HIBERNATION_UNREAD.to_owned(), FAST_STARTUP_UNREAD.to_owned()];
        unread.extend(POWER_SETTINGS[..NAMED_FAILURES].iter().map(unread_setting_line));
        unread.push("And 4 more power settings couldn't be read".into());
        assert_eq!(
            keeper.status().problem(),
            Some(unread.join("\n")),
            "(kept problem cleared): expected the failed reads named, as unread"
        );
    }

    /// Review of #105: a cap over every failure let many failing settings
    /// push the switch and lost-plan sentences into the count, so a failed
    /// hibernation was never named while the page showed it off.
    #[test]
    fn many_failing_settings_never_push_out_the_plan_or_a_switch() {
        let (options, mut keeper) = laptop();
        define_every_setting(&options, BALANCED_PLAN);
        let failing = fail_first_settings(&options, BALANCED_PLAN, NAMED_FAILURES + 3);
        options.fail_reads(PowerRead::Hibernation);
        let mut values: Vec<PlanValue> =
            failing.iter().map(|spec| kept(BALANCED_PLAN, spec)).collect();
        values.push(kept(GONE_PLAN, &failing[0]));
        let config = PowerConfig {
            enforce: true,
            values,
            hibernation: Some(true),
            ..PowerConfig::default()
        };
        keeper.trigger(PowerTrigger::Boot, &config, Instant::now());
        // The plan and the switch come before the settings, which are
        // capped.
        let mut lines = vec![
            format!(
                "The kept plan {GONE_PLAN} is no longer in Windows, so its settings couldn't be put back"
            ),
            "Hibernation couldn't be put back: read the power capabilities: access denied (error 5)"
                .to_owned(),
        ];
        lines.extend(failing[..NAMED_FAILURES].iter().map(not_put_back_line));
        lines.push("And 3 more kept power settings couldn't be put back".into());
        assert_eq!(
            kept_problem(&keeper),
            Some(lines.join("\n")),
            "(six failing settings, a gone plan, hibernation unread): expected the plan, the switch, three settings and a count"
        );
    }

    /// Review of #105: a listed plan read `The "Balanced" could not be…`.
    #[test]
    fn a_plan_that_could_not_be_switched_on_is_called_a_plan() {
        let (options, mut keeper) = laptop();
        options.fail_reads(PowerRead::ActivePlan);
        let config = PowerConfig {
            enforce: true,
            plugged_in_plan: Some(BALANCED_PLAN.into()),
            ..PowerConfig::default()
        };
        keeper.trigger(PowerTrigger::Boot, &config, Instant::now());
        let balanced = power_status_plan_name(&keeper, BALANCED_PLAN);
        let expected = format!(
            "The plan \"{balanced}\" couldn't be switched on: read the active power plan: access denied (error 5)"
        );
        assert_eq!(
            kept_problem(&keeper),
            Some(expected),
            "(active plan unreadable): expected the plan called a plan, by its name"
        );
    }

    /// Review of #105: a failed switch on a plug or unplug replaced what
    /// putting the settings back left, and a later switch that worked left
    /// its own failure behind.
    #[test]
    fn a_power_source_switch_neither_wipes_out_nor_outlives_other_failures() {
        let (options, mut keeper) = laptop();
        options.fail_reads(PowerRead::Hibernation);
        let config = PowerConfig {
            enforce: true,
            plugged_in_plan: Some(BALANCED_PLAN.into()),
            battery_plan: Some(SAVER.into()),
            hibernation: Some(true),
            ..PowerConfig::default()
        };
        keeper.trigger(PowerTrigger::Boot, &config, Instant::now());
        let kept_failure = "Hibernation couldn't be put back: read the power capabilities: access denied (error 5)";

        options.fail_reads(PowerRead::ActivePlan);
        options.set_on_battery(true);
        keeper.trigger(PowerTrigger::SourceChanged, &config, Instant::now());
        let switch_failure = "The plan for this power source wasn't switched on: read the active power plan: access denied (error 5)";
        assert_eq!(
            keeper.status().problem(),
            Some(format!("{switch_failure}\n{kept_failure}\n{ACTIVE_PLAN_UNREAD}")),
            "(unplugged, switch failed): expected the switch's failure, the kept one and the unread plan"
        );

        options.stop_failing_reads(PowerRead::ActivePlan);
        options.set_on_battery(false);
        keeper.trigger(PowerTrigger::SourceChanged, &config, Instant::now());
        assert_eq!(
            keeper.status().problem().as_deref(),
            Some(kept_failure),
            "(plugged in, switch worked): expected the switch's failure gone and the kept one named"
        );
    }

    /// A plan deleted elsewhere fails each setting kept in it with the same
    /// words; saying them once says it all.
    #[test]
    fn a_kept_plan_that_is_gone_is_named_once_not_once_per_setting() {
        let (_, mut keeper) = laptop();
        let config = PowerConfig {
            enforce: true,
            values: POWER_SETTINGS.iter().map(|spec| kept(GONE_PLAN, spec)).collect(),
            ..PowerConfig::default()
        };
        keeper.trigger(PowerTrigger::Boot, &config, Instant::now());
        let problem = keeper.status().problem().unwrap_or_default();
        assert_eq!(
            problem,
            format!(
                "The kept plan {GONE_PLAN} is no longer in Windows, so its settings couldn't be put back"
            ),
            "(every setting of a deleted plan kept): expected one sentence | received: {problem:?}"
        );
    }

    #[test]
    fn a_kept_setting_is_watched_where_windows_keeps_it() {
        let config = PowerConfig { enforce: true, ..PowerConfig::default() };
        let keys: Vec<(String, bool)> =
            watches(&config).into_iter().map(|watch| (watch.key, watch.subtree)).collect();
        assert_eq!(
            keys,
            [
                (POWER_SCHEMES_KEY.to_owned(), true),
                (HIBERNATION_KEY.to_owned(), false),
                (FAST_STARTUP_KEY.to_owned(), false)
            ],
            "(watches of a kept configuration): expected the schemes subtree, hibernation and fast startup"
        );
    }

    #[test]
    fn watched_agrees_with_the_list_of_watches() {
        let spec = |hive, key: &str, subtree| WatchSpec { hive, key: key.into(), subtree };
        let kept = PowerConfig { enforce: true, ..PowerConfig::default() };
        let mut specs = watches(&kept);
        // Near misses: a listed key with the other subtree flag or in
        // another hive, and keys that aren't listed.
        specs.push(spec(Hive::Machine, POWER_SCHEMES_KEY, false));
        specs.push(spec(Hive::Machine, HIBERNATION_KEY, true));
        specs.push(spec(Hive::User("S-1-5-21-1".into()), FAST_STARTUP_KEY, false));
        specs.push(spec(Hive::Machine, r"SOFTWARE\Unrelated", false));
        specs.push(spec(Hive::Machine, "", true));
        for config in [&kept, &PowerConfig::default()] {
            let listed = watches(config);
            for spec in &specs {
                assert_eq!(
                    watched(config, spec),
                    listed.contains(spec),
                    "(watched, enforce {}): expected the answer of watches().contains | spec: {spec:?}",
                    config.enforce
                );
            }
        }
        assert!(watched(&kept, &watches(&kept)[0]), "(kept): expected a listed key to be watched");
    }
}
