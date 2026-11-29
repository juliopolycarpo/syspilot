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

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use syspilot_engine::ops::WatchSpec;
use syspilot_engine::os::{
    FAST_STARTUP_KEY, HIBERNATION_KEY, Hive, OsError, OsErrorKind, POWER_SCHEMES_KEY, PowerOptions,
};
use syspilot_proto::message::{ErrorCode, ServiceError};
use syspilot_proto::power::{
    POWER_SETTINGS, PlanValue, PowerChange, PowerConfig, PowerPlanStatus, PowerSettingSpec,
    PowerSettingValue, PowerStatus, power_setting,
};

/// Restores within [`CONTEST_WINDOW`] after which the settings are held back.
const CONTEST_THRESHOLD: usize = 3;
/// Window in which restores are counted.
const CONTEST_WINDOW: Duration = Duration::from_secs(60);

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

/// The power options and what is kept of them.
pub struct PowerKeeper {
    options: Box<dyn PowerOptions>,
    /// When the settings were put back after a change, within the window.
    restores: VecDeque<Instant>,
    held_back: bool,
    problem: Option<String>,
    /// The power source last seen, so that a battery level change, which
    /// Windows reports like a source change, costs nothing.
    on_battery: Option<bool>,
}

fn refused(code: ErrorCode, message: impl Into<String>) -> ServiceError {
    ServiceError { code, message: message.into() }
}

/// What a failed call tells the user: what did not happen, then Windows'
/// own reason.
fn failed(what: &str, error: &OsError) -> ServiceError {
    let code = match error.kind {
        OsErrorKind::NotFound => ErrorCode::NotFound,
        _ => ErrorCode::Failed,
    };
    refused(code, format!("Windows did not {what}. {error}"))
}

/// The registry keys whose changes may mean the kept settings drifted.
pub fn watches(config: &PowerConfig) -> Vec<WatchSpec> {
    if !config.enforce {
        return Vec::new();
    }
    let watch = |key: &str, subtree| WatchSpec { hive: Hive::Machine, key: key.into(), subtree };
    vec![
        watch(POWER_SCHEMES_KEY, true),
        watch(HIBERNATION_KEY, false),
        watch(FAST_STARTUP_KEY, false),
    ]
}

impl PowerKeeper {
    /// A keeper over `options`. Nothing is read or applied yet.
    pub fn new(options: Box<dyn PowerOptions>) -> Self {
        Self {
            options,
            restores: VecDeque::new(),
            held_back: false,
            problem: None,
            on_battery: None,
        }
    }

    /// Everything the Power page shows. Reads the system.
    ///
    /// A read that fails leaves its value out (`None` for hibernation and
    /// fast startup) instead of passing it off as off, and is named in the
    /// problem. Each failed read gets its own sentence, so that no failure
    /// hides behind the first: a switch left unread always finds its reason
    /// there.
    pub fn status(&self) -> PowerStatus {
        let mut problems: Vec<String> = self.problem.iter().cloned().collect();
        let mut unread = |what: &str, error: OsError| {
            problems.push(format!("{what} could not be read: {error}"));
        };
        let plans = self.options.plans().unwrap_or_else(|error| {
            unread("The power plans", error);
            Vec::new()
        });
        let plans = plans
            .into_iter()
            .map(|plan| {
                let values = POWER_SETTINGS
                    .iter()
                    .filter_map(|spec| {
                        let read = self.options.read_value(&plan.guid, spec.subgroup, spec.setting);
                        let values = read.ok().flatten()?;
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
            unread("The active power plan", error);
            String::new()
        });
        let hibernation =
            self.options.hibernation().map_err(|error| unread("Hibernation", error)).ok();
        let fast_startup =
            self.options.fast_startup().map_err(|error| unread("Fast startup", error)).ok();
        PowerStatus {
            plans,
            active_plan,
            on_battery: self.options.on_battery(),
            hardware: self.options.hardware(),
            hibernation,
            fast_startup,
            held_back: self.held_back,
            // Each sentence ends with Windows' reason, which has no closing
            // period of its own; the last one stays as the others always were.
            problem: (!problems.is_empty()).then(|| problems.join(". ")),
        }
    }

    /// Carries out `change` against `config`, the stored power settings.
    /// Returns the settings to store when they changed.
    pub fn change(
        &mut self,
        change: PowerChange,
        config: &PowerConfig,
    ) -> Result<Option<PowerConfig>, ServiceError> {
        change.validate().map_err(|problem| refused(ErrorCode::Invalid, problem.to_string()))?;
        let mut next = config.clone();
        match change {
            PowerChange::Enforce(true) => {
                next.enforce = true;
                if next.plugged_in_plan.is_none() {
                    let active = self.options.active_plan();
                    next.plugged_in_plan =
                        Some(active.map_err(|error| failed("say which plan is active", &error))?);
                }
                next.hibernation = Some(
                    self.options
                        .hibernation()
                        .map_err(|e| failed("say whether hibernation is on", &e))?,
                );
                next.fast_startup = Some(
                    self.options
                        .fast_startup()
                        .map_err(|e| failed("say whether fast startup is on", &e))?,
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
                    self.activate(plan).map_err(|error| failed("switch the plan", &error))?;
                }
                if next.enforce {
                    self.record_plans_in_use(&mut next);
                }
            }
            PowerChange::Value { plan, setting, plugged_in, battery } => {
                self.require_plan(&plan)?;
                // Checked by `validate`: the setting is known.
                let Some(spec) = power_setting(&setting) else {
                    return Err(refused(ErrorCode::Invalid, format!("(setting): {setting:?}")));
                };
                self.options
                    .write_value(&plan, spec.subgroup, spec.setting, plugged_in, battery)
                    .map_err(|error| failed("change the setting", &error))?;
                if next.enforce {
                    self.record(&mut next, &plan, spec);
                }
            }
            PowerChange::Hibernation(on) => {
                let what = if on { "turn hibernation on" } else { "turn hibernation off" };
                self.options.set_hibernation(on).map_err(|error| failed(what, &error))?;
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
                        .map_err(|error| failed("say whether hibernation is on", &error))?;
                    if !hibernation {
                        let message = "Fast startup needs hibernation. Turn hibernation on first.";
                        return Err(refused(ErrorCode::Invalid, message));
                    }
                }
                let what = if on { "turn fast startup on" } else { "turn fast startup off" };
                self.options.set_fast_startup(on).map_err(|error| failed(what, &error))?;
                if next.enforce {
                    next.fast_startup = Some(on);
                }
            }
            PowerChange::CreatePlan { from, name } => {
                self.require_plan(&from)?;
                self.options
                    .create_plan(&from, name.trim())
                    .map_err(|error| failed("create the plan", &error))?;
            }
            PowerChange::RenamePlan { plan, name } => {
                self.require_plan(&plan)?;
                self.options
                    .rename_plan(&plan, name.trim())
                    .map_err(|error| failed("rename the plan", &error))?;
            }
            PowerChange::DeletePlan { plan } => {
                self.require_plan(&plan)?;
                if self.options.active_plan().is_ok_and(|active| active == plan) {
                    let message = "This plan is in use. Switch to another plan before removing it.";
                    return Err(refused(ErrorCode::Invalid, message));
                }
                // A PC without a battery never uses a battery plan, one
                // brought along in a laptop's profile say, and has no list
                // to change it in: it stops being chosen with the plan.
                if !self.options.hardware().battery && next.battery_plan.as_ref() == Some(&plan) {
                    next.battery_plan = None;
                }
                let used = [&next.plugged_in_plan, &next.battery_plan];
                if used.into_iter().flatten().any(|chosen| *chosen == plan) {
                    let message = "SysPilot uses this plan. Choose another plan for when the PC is plugged in or on battery first.";
                    return Err(refused(ErrorCode::Invalid, message));
                }
                self.options
                    .delete_plan(&plan)
                    .map_err(|error| failed("delete the plan", &error))?;
                next.values.retain(|value| value.plan != plan);
            }
        }
        // A change the user made is a fresh start for keeping it.
        self.held_back = false;
        self.restores.clear();
        self.problem = None;
        if next == *config {
            return Ok(None);
        }
        // What is stored must load again: a profile that fails its checks
        // is set aside at the next start, with every tweak in it.
        next.validate().map_err(|problem| {
            refused(ErrorCode::Invalid, format!("The power settings can't be kept: {problem}"))
        })?;
        Ok(Some(next))
    }

    /// Reacts to `trigger` with the stored settings. Returns whether
    /// anything the status shows changed.
    pub fn trigger(&mut self, trigger: PowerTrigger, config: &PowerConfig, now: Instant) -> bool {
        match trigger {
            PowerTrigger::SourceChanged => {
                let on_battery = self.options.on_battery();
                if self.on_battery.replace(on_battery) == Some(on_battery) {
                    return false;
                }
                self.follow_source(config, on_battery);
                true
            }
            PowerTrigger::Boot | PowerTrigger::Resume | PowerTrigger::ApplyAgain => {
                let was = (self.held_back, self.problem.clone());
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
                self.problem = None;
                let restored = if config.enforce {
                    self.restore(config) > 0
                } else {
                    if switched {
                        self.follow_source(config, on_battery);
                    }
                    false
                };
                switched || restored || was != (self.held_back, self.problem.clone())
            }
            PowerTrigger::Changed => {
                if !config.enforce || self.held_back {
                    return false;
                }
                let problem = self.problem.clone();
                if self.restore(config) == 0 {
                    return self.problem != problem;
                }
                while self
                    .restores
                    .front()
                    .is_some_and(|at| now.duration_since(*at) > CONTEST_WINDOW)
                {
                    self.restores.pop_front();
                }
                self.restores.push_back(now);
                // The status says so through `held_back`, not `problem`.
                self.held_back = self.restores.len() >= CONTEST_THRESHOLD;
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

    /// Activates the plan `config` chooses for the power source, if any.
    fn follow_source(&mut self, config: &PowerConfig, on_battery: bool) {
        let Some(plan) = config.plan_for(on_battery) else { return };
        if let Err(error) = self.activate(plan) {
            self.problem =
                Some(format!("The plan for this power source was not switched on: {error}"));
        }
    }

    /// Makes the system match what `config` keeps. Returns how many things
    /// it changed; what failed is left in `problem`.
    fn restore(&mut self, config: &PowerConfig) -> usize {
        let mut changed = 0;
        let mut problems = Vec::new();
        let mut attempt = |result: Result<bool, OsError>| match result {
            Ok(wrote) => changed += usize::from(wrote),
            Err(error) => problems.push(error.to_string()),
        };
        if let Some(plan) = config.plan_for(self.options.on_battery()) {
            attempt(self.activate(plan));
        }
        for value in &config.values {
            let Some(spec) = power_setting(&value.setting) else { continue };
            attempt(self.restore_value(value, spec));
        }
        if let Some(on) = config.hibernation {
            attempt(self.options.hibernation().and_then(|now| {
                (now != on)
                    .then(|| self.options.set_hibernation(on))
                    .transpose()
                    .map(|w| w.is_some())
            }));
        }
        if let Some(on) = config.fast_startup {
            attempt(self.options.fast_startup().and_then(|now| {
                (now != on)
                    .then(|| self.options.set_fast_startup(on))
                    .transpose()
                    .map(|w| w.is_some())
            }));
        }
        self.problem = problems
            .first()
            .map(|problem| format!("A kept power setting could not be applied: {problem}"));
        changed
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
    fn require_plan(&self, plan: &str) -> Result<(), ServiceError> {
        let plans = self.options.plans().map_err(|error| failed("list the plans", &error))?;
        if plans.iter().any(|listed| listed.guid == plan) {
            Ok(())
        } else {
            Err(refused(ErrorCode::NotFound, format!("There is no power plan {plan}.")))
        }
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
    use syspilot_engine::fake::{FakePowerOptions, PowerRead};
    use syspilot_engine::os::PowerValues;
    use syspilot_proto::power::{BALANCED_PLAN, MAX_PLAN_VALUES, PowerHardware};

    const SAVER: &str = "a1841308-3541-4fab-bc81-f71556f20b4a";
    const VIDEO: &str = "7516b95f-f776-4464-8c53-06167f40cc99";
    const DISPLAY_OFF: &str = "3c0bc021-c8a8-4e07-a973-6b14cbcb2b7e";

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

    #[test]
    fn the_status_lists_every_plan_with_the_values_it_has() {
        let (_, keeper) = laptop();
        let status = keeper.status();
        let names: Vec<&str> = status.plans.iter().map(|plan| plan.name.as_str()).collect();
        assert_eq!(names, ["Balanced", "Power saver"]);
        assert_eq!(status.active_plan, BALANCED_PLAN);
        let value = status.plan(SAVER).and_then(|plan| plan.value("display-off")).cloned();
        assert_eq!(
            value,
            Some(PowerSettingValue {
                setting: "display-off".into(),
                plugged_in: 600,
                battery: 300
            })
        );
        assert!(status.hardware.battery, "(laptop): expected a battery");
        assert_eq!(
            (status.hibernation, status.fast_startup),
            (Some(true), Some(true)),
            "(switches read as on): expected both Some(true)"
        );
        assert_eq!(status.problem, None);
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
        let problem = status.problem.unwrap_or_default();
        assert!(
            problem.starts_with("Hibernation could not be read: "),
            "(problem after a failed hibernation read): expected it to name hibernation | received: {problem:?}"
        );
        assert!(
            problem.contains("access denied"),
            "(problem after a failed hibernation read): expected Windows' reason | received: {problem:?}"
        );
        assert_eq!(status.plans.len(), 2, "(plans, their read fine): expected them listed");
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
        let problem = status.problem.unwrap_or_default();
        assert!(
            problem.starts_with("Fast startup could not be read: "),
            "(problem after a failed fast startup read): expected it to name fast startup | received: {problem:?}"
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
        let problem = status.problem.unwrap_or_default();
        for named in [
            "The power plans could not be read: ",
            "Hibernation could not be read: ",
            "Fast startup could not be read: ",
        ] {
            assert!(
                problem.contains(named),
                "(problem after three failed reads): expected {named:?} | received: {problem:?}"
            );
        }
        assert!(
            !problem.contains("active power plan"),
            "(problem after three failed reads): expected the active plan, read fine, unnamed | received: {problem:?}"
        );
    }

    #[test]
    fn a_failed_read_is_named_next_to_a_problem_already_kept() {
        let (options, mut keeper) = laptop();
        let gone = "00000000-0000-4000-8000-0000000000ff";
        let config = PowerConfig {
            enforce: true,
            plugged_in_plan: Some(gone.into()),
            ..PowerConfig::default()
        };
        keeper.trigger(PowerTrigger::Boot, &config, Instant::now());
        options.fail_reads(PowerRead::Hibernation);
        let problem = keeper.status().problem.unwrap_or_default();
        for named in [gone, "Hibernation could not be read: "] {
            assert!(
                problem.contains(named),
                "(kept plan missing, hibernation unread): expected {named:?} in the problem | received: {problem:?}"
            );
        }
    }

    #[test]
    fn a_change_that_is_not_kept_stores_nothing() {
        let (options, mut keeper) = laptop();
        let config = PowerConfig::default();
        let stored = keeper.change(screen(SAVER, None, Some(60)), &config).unwrap();
        assert_eq!(stored, None, "(not enforced): expected nothing to store");
        assert_eq!(display_off(&options, SAVER), Some(PowerValues { ac: 600, dc: 60 }));
        assert_eq!(keeper.change(PowerChange::Hibernation(false), &config).unwrap(), None);
        assert_eq!(keeper.status().hibernation, Some(false), "(hibernation turned off)");
    }

    #[test]
    fn keeping_records_what_is_in_effect_for_the_plans_in_use() {
        let (_, mut keeper) = laptop();
        let config = apply(&mut keeper, &PowerConfig::default(), PowerChange::Enforce(true));
        assert!(config.enforce);
        assert_eq!(config.plugged_in_plan.as_deref(), Some(BALANCED_PLAN), "the active plan");
        assert_eq!((config.hibernation, config.fast_startup), (Some(true), Some(true)));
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
            assert!(keeper.trigger(PowerTrigger::Changed, &config, now), "restore {second}");
            assert_eq!(
                display_off(&options, BALANCED_PLAN),
                Some(PowerValues { ac: 600, dc: 300 })
            );
        }
        assert!(keeper.status().held_back, "(third restore in a minute): expected held back");

        options.define(BALANCED_PLAN, VIDEO, DISPLAY_OFF, PowerValues { ac: 60, dc: 60 });
        let later = start + Duration::from_secs(10);
        assert!(!keeper.trigger(PowerTrigger::Changed, &config, later));
        assert_eq!(
            display_off(&options, BALANCED_PLAN),
            Some(PowerValues { ac: 60, dc: 60 }),
            "(held back): expected the other writer's value left alone"
        );

        assert!(keeper.trigger(PowerTrigger::ApplyAgain, &config, later));
        assert_eq!(display_off(&options, BALANCED_PLAN), Some(PowerValues { ac: 600, dc: 300 }));
        let status = keeper.status();
        assert!(!status.held_back && status.problem.is_none(), "{status:?}");
    }

    #[test]
    fn restores_spread_over_more_than_a_minute_are_not_a_contest() {
        let (options, mut keeper) = laptop();
        let config = apply(&mut keeper, &PowerConfig::default(), PowerChange::Enforce(true));
        let start = Instant::now();
        for minute in 0..5 {
            options.activate_externally(SAVER);
            let now = start + Duration::from_secs(61 * minute);
            assert!(keeper.trigger(PowerTrigger::Changed, &config, now));
        }
        assert!(!keeper.status().held_back);
        assert_eq!(keeper.status().active_plan, BALANCED_PLAN);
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
        assert_eq!(keeper.status().active_plan, SAVER);
        assert_eq!(options.writes(), 0);
        assert!(watches(&config).is_empty(), "(not enforced): expected no watched key");
    }

    #[test]
    fn the_plan_follows_the_power_source_whether_or_not_it_is_kept() {
        let (options, mut keeper) = laptop();
        let plans = PowerChange::Plans {
            plugged_in: Some(BALANCED_PLAN.into()),
            battery: Some(SAVER.into()),
        };
        let config = apply(&mut keeper, &PowerConfig::default(), plans);
        assert!(!config.enforce);
        let now = Instant::now();
        keeper.trigger(PowerTrigger::Boot, &config, now);

        options.set_on_battery(true);
        assert!(keeper.trigger(PowerTrigger::SourceChanged, &config, now));
        assert_eq!(keeper.status().active_plan, SAVER);
        // A battery level change is reported the same way and does nothing.
        options.activate_externally(BALANCED_PLAN);
        assert!(!keeper.trigger(PowerTrigger::SourceChanged, &config, now));
        assert_eq!(keeper.status().active_plan, BALANCED_PLAN);

        options.set_on_battery(false);
        options.activate_externally(SAVER);
        assert!(keeper.trigger(PowerTrigger::SourceChanged, &config, now));
        assert_eq!(keeper.status().active_plan, BALANCED_PLAN);
    }

    #[test]
    fn unplugging_while_asleep_switches_the_plan_on_wake() {
        let (options, mut keeper) = laptop();
        let plans = PowerChange::Plans {
            plugged_in: Some(BALANCED_PLAN.into()),
            battery: Some(SAVER.into()),
        };
        let config = apply(&mut keeper, &PowerConfig::default(), plans);
        let now = Instant::now();
        keeper.trigger(PowerTrigger::Boot, &config, now);
        options.set_on_battery(true);
        assert!(keeper.trigger(PowerTrigger::Resume, &config, now));
        assert_eq!(keeper.status().active_plan, SAVER, "(woke on battery): expected its plan");
        // Waking on the same source leaves the user's choice alone.
        options.activate_externally(BALANCED_PLAN);
        keeper.trigger(PowerTrigger::Resume, &config, now);
        assert_eq!(keeper.status().active_plan, BALANCED_PLAN);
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
        assert!(keeper.trigger(PowerTrigger::Boot, &config, Instant::now()));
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
        let mut keeper = PowerKeeper::new(Box::new(options.clone()));
        assert!(keeper.trigger(PowerTrigger::Boot, &config, Instant::now()));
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
        assert!(keeper.status().held_back);
        assert!(keeper.trigger(PowerTrigger::Resume, &config, now));
        let status = keeper.status();
        assert_eq!(status.active_plan, BALANCED_PLAN, "(after a wake): expected the kept plan");
        assert!(!status.held_back, "(after a wake): expected keeping to start over");
    }

    #[test]
    fn choosing_plans_activates_the_one_for_the_current_source() {
        let (options, mut keeper) = laptop();
        options.set_on_battery(true);
        let plans = PowerChange::Plans {
            plugged_in: Some(BALANCED_PLAN.into()),
            battery: Some(SAVER.into()),
        };
        apply(&mut keeper, &PowerConfig::default(), plans);
        assert_eq!(keeper.status().active_plan, SAVER);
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
    fn settings_that_would_not_load_again_are_not_kept() {
        let (_, mut keeper) = laptop();
        let config = apply(&mut keeper, &PowerConfig::default(), PowerChange::Enforce(true));
        // Values of other plans fill the profile up to its limit.
        let mut full = config.clone();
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
        assert_eq!(error.code, ErrorCode::Invalid, "{error:?}");
        assert!(
            error.message.contains("can't be kept"),
            "(one value past the limit): expected a refusal to keep | received: {}",
            error.message
        );
    }

    #[test]
    fn a_kept_change_is_recorded_for_its_plan() {
        let (_, mut keeper) = laptop();
        let config = apply(&mut keeper, &PowerConfig::default(), PowerChange::Enforce(true));
        let config = apply(&mut keeper, &config, screen(BALANCED_PLAN, Some(1200), None));
        let kept = config.values.iter().find(|value| value.setting == "display-off").cloned();
        assert_eq!(kept.map(|value| (value.plugged_in, value.battery)), Some((1200, 300)));
        let config = apply(&mut keeper, &config, PowerChange::FastStartup(false));
        assert_eq!(config.fast_startup, Some(false));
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
            Some("Calm".into())
        );

        // The page's button says "Remove", so the refusal does too.
        let in_use = "in use. Switch to another plan before removing it.";
        for (plan, expected) in [(BALANCED_PLAN, in_use), (SAVER, "SysPilot uses")] {
            let error = keeper.change(PowerChange::DeletePlan { plan: plan.into() }, &config);
            let message = error.expect_err(plan).message;
            assert!(
                message.contains(expected),
                "(delete {plan}): expected {expected:?} | received: {message}"
            );
        }
        keeper.change(PowerChange::DeletePlan { plan: created.guid.clone() }, &config).unwrap();
        assert_eq!(keeper.status().plan(&created.guid), None);
        let missing = keeper.change(PowerChange::DeletePlan { plan: created.guid }, &config);
        assert_eq!(missing.unwrap_err().code, ErrorCode::NotFound);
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
        assert_eq!(error.code, ErrorCode::Invalid);
        assert_eq!(keeper.status().fast_startup, Some(false), "(refused): expected it left off");
        assert_eq!(options.writes(), 0);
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
        assert!(
            error.message.starts_with("Windows did not say whether hibernation is on."),
            "(fast startup on, hibernation unread): expected the unread hibernation named | received: {:?}",
            error.message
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
        let gone = "00000000-0000-4000-8000-0000000000ff";
        let config = PowerConfig {
            enforce: true,
            plugged_in_plan: Some(gone.into()),
            ..PowerConfig::default()
        };
        keeper.trigger(PowerTrigger::Boot, &config, Instant::now());
        let problem = keeper.status().problem.unwrap_or_default();
        assert!(problem.contains(gone), "(missing plan): expected it named | received: {problem}");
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
            ]
        );
    }
}
