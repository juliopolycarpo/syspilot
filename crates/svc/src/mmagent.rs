//! Memory management (`MMAgent`): what the Performance page shows and
//! changes, and keeping what the profile's `mmagent` settings ask for.
//!
//! An [`MmAgentChange`] is carried out at once and returns the settings to
//! store, as a power or time-and-language change does: these are the user's
//! own values, which SysPilot applies but never reverts. Turning keeping off
//! leaves the system as it is.
//!
//! - Settings are read and applied by a background PowerShell job
//!   ([`MmAgentRunner`]); an `Event::MmAgentFinished` reports how it ended.
//! - Kept, the settings are applied again when the service starts, when the
//!   PC wakes and when a value of the watched Superfetch key changes; a key
//!   change while an `Apply` runs is that `Apply`'s own write and is ignored.
//! - Something that keeps changing them back gets them held back: the third
//!   change within a minute is not put back, until the next start or wake, or
//!   until the user applies them again.

use std::time::{Duration, Instant};

use syspilot_engine::ops::WatchSpec;
use syspilot_engine::os::Hive;
use syspilot_proto::message::{ErrorCode, HistoryCause, Refusal, RefusalReason};
use syspilot_proto::mmagent::{
    MmAgentChange, MmAgentConfig, MmAgentFailure, MmAgentPart, MmAgentProblem, MmAgentSettings,
    MmAgentStatus,
};

use crate::keeper::{Restores, refused};

/// Registry key watched while `MMAgent` keeping is on. `Enable-MMAgent` and
/// `Disable-MMAgent` record the switches in its `AdminEnable`,
/// `AdminDisable` and `StartedComponents` values (seen on build 26300);
/// nothing under `PrefetchParameters` changes with them. Only the key's own
/// values are watched: its subkeys (`PfAp`, ...) change with every app
/// launch. Its `PfIuHistory` value changes now and then too; that costs a
/// read that finds nothing to put back. `MaxOperationAPIFiles` changes no value seen here, so a change to
/// it made elsewhere is found at the next start or wake.
pub const SUPERFETCH_KEY: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Superfetch";

/// Something that happened that may call for checking or restoring the
/// `MMAgent` settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MmAgentTrigger {
    /// The service started.
    Boot,
    /// The PC woke up.
    Resume,
    /// The watched registry key changed.
    Changed,
    /// The user asked to apply the settings again.
    ApplyAgain,
}

impl MmAgentTrigger {
    /// Why settings were put back, as the end of the history line. `None`
    /// when the user asked.
    fn cause(self) -> Option<HistoryCause> {
        match self {
            Self::Boot => Some(HistoryCause::Restart),
            Self::Resume => Some(HistoryCause::Wake),
            Self::Changed => Some(HistoryCause::ChangedElsewhere),
            Self::ApplyAgain => None,
        }
    }

    /// Whether the trigger starts keeping afresh: holding back ends.
    fn is_fresh_start(self) -> bool {
        matches!(self, Self::Boot | Self::Resume | Self::ApplyAgain)
    }
}

/// Work done by a background PowerShell process outside the event loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MmAgentJob {
    /// Reads all six `Get-MMAgent` settings.
    Read,
    /// Applies `MmAgentSettings` and reads back the resulting state.
    Apply(MmAgentSettings),
}

/// How an [`MmAgentJob`] ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MmAgentOutcome {
    /// The job that ran.
    pub job: MmAgentJob,
    /// What the job found and did, or why it failed.
    pub result: Result<MmAgentReport, MmAgentFailure>,
}

/// What a job that ran to its end reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MmAgentReport {
    /// The settings as Windows reports them after the job.
    pub settings: MmAgentSettings,
    /// The settings an `Apply` changed, or `None` when not known, as for a
    /// `Read`.
    pub changed: Option<Vec<MmAgentPart>>,
    /// The settings Windows refused to change (error 50).
    pub unsupported: Vec<MmAgentPart>,
}

impl From<MmAgentSettings> for MmAgentReport {
    /// A report of `settings` that says nothing of changes.
    fn from(settings: MmAgentSettings) -> Self {
        Self { settings, changed: None, unsupported: Vec::new() }
    }
}

/// `target` with `part` set as in `observed`.
fn with_observed(
    mut target: MmAgentSettings,
    observed: &MmAgentSettings,
    part: MmAgentPart,
) -> MmAgentSettings {
    match part {
        MmAgentPart::ApplicationLaunchPrefetching => {
            target.application_launch_prefetching = observed.application_launch_prefetching;
        }
        MmAgentPart::ApplicationPreLaunch => {
            target.application_pre_launch = observed.application_pre_launch;
        }
        MmAgentPart::MemoryCompression => target.memory_compression = observed.memory_compression,
        MmAgentPart::OperationApi => target.operation_api = observed.operation_api,
        MmAgentPart::PageCombining => target.page_combining = observed.page_combining,
        MmAgentPart::MaxOperationApiFiles => {
            target.max_operation_api_files = observed.max_operation_api_files;
        }
    }
    target
}

/// Starts `MMAgent` jobs without blocking the event loop.
pub trait MmAgentRunner {
    /// Starts `job` without waiting for it. `false` when the runner starts
    /// no jobs at all, so none is waited for.
    fn start(&mut self, job: MmAgentJob) -> bool;
}

/// A runner that starts no job, used when putting tweaks back on uninstall.
pub struct NoMmAgentRunner;

impl MmAgentRunner for NoMmAgentRunner {
    fn start(&mut self, _job: MmAgentJob) -> bool {
        false
    }
}

/// What the keeper did on its own that belongs in the history under
/// `"mmagent"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MmAgentEvent {
    /// Settings that differed from the kept config were put back.
    PutBack {
        /// Which settings were put back.
        parts: Vec<MmAgentPart>,
        /// Why, or `None` when the user asked.
        cause: Option<HistoryCause>,
    },
    /// Something kept changing the settings, so keeping stopped until
    /// restart, wake or "apply again".
    HeldBack,
    /// Reading or applying failed.
    Problems(Vec<MmAgentProblem>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingRestore {
    parts: Vec<MmAgentPart>,
    trigger: MmAgentTrigger,
}

/// How long a read stays recent enough that [`MmAgentKeeper::refresh`]
/// doesn't start another: any signed-in user may ask, and each read is a
/// PowerShell process run as `LocalSystem`.
const REFRESH_AFTER: Duration = Duration::from_secs(10);

/// Owns the `MMAgent` state machine and background job coordination.
///
/// One job runs at a time and at most one waits. An `Apply` reads the
/// settings back, so a waiting `Apply` is never replaced by a `Read`.
pub struct MmAgentKeeper {
    runner: Box<dyn MmAgentRunner>,
    /// The settings Windows last reported, and when.
    observed: Option<(MmAgentSettings, Instant)>,
    in_flight: Option<MmAgentJob>,
    queued_job: Option<MmAgentJob>,
    /// A trigger that came since the last read started: a read is due for it.
    pending_trigger: Option<MmAgentTrigger>,
    /// What the read in flight was started for, if a trigger did.
    read_for: Option<MmAgentTrigger>,
    pending_restore: Option<PendingRestore>,
    held_back: bool,
    problems: Vec<MmAgentProblem>,
    restores: Restores,
    /// Settings Windows refused to change since the service started: kept
    /// values of these aren't put back, which could only fail again.
    unsupported: Vec<MmAgentPart>,
}

impl MmAgentKeeper {
    /// A keeper backed by `runner`.
    pub fn new(runner: Box<dyn MmAgentRunner>) -> Self {
        Self {
            runner,
            observed: None,
            in_flight: None,
            queued_job: None,
            pending_trigger: None,
            read_for: None,
            pending_restore: None,
            held_back: false,
            problems: Vec::new(),
            restores: Restores::default(),
            unsupported: Vec::new(),
        }
    }

    /// Current status reported in `ServiceStatus`.
    pub fn status(&self) -> MmAgentStatus {
        MmAgentStatus {
            values: self.intended().cloned(),
            busy: self.in_flight.is_some(),
            held_back: self.held_back,
            problems: self.problems.clone(),
        }
    }

    /// The settings as they will be once the jobs out have run: the newest
    /// `Apply` waiting or running, else what Windows last reported. A failed
    /// `Apply` therefore falls back to what was read.
    fn intended(&self) -> Option<&MmAgentSettings> {
        [&self.queued_job, &self.in_flight]
            .into_iter()
            .find_map(|job| match job {
                Some(MmAgentJob::Apply(target)) => Some(target),
                _ => None,
            })
            .or(self.observed.as_ref().map(|(settings, _)| settings))
    }

    /// Registry watches needed while `config.enforce` is true.
    pub fn watches(&self, config: &MmAgentConfig) -> Vec<WatchSpec> {
        if config.enforce {
            vec![WatchSpec { hive: Hive::Machine, key: SUPERFETCH_KEY.to_owned(), subtree: false }]
        } else {
            Vec::new()
        }
    }

    /// Whether `spec` is the watch [`MmAgentKeeper::watches`] asks for.
    pub fn watched(&self, config: &MmAgentConfig, spec: &WatchSpec) -> bool {
        config.enforce
            && !spec.subtree
            && spec.hive == Hive::Machine
            && spec.key.eq_ignore_ascii_case(SUPERFETCH_KEY)
    }

    /// Starts the first read when nothing is known or out yet. A read that
    /// failed isn't tried again here: a status that reports the failure would
    /// otherwise start the next one, without end. [`Self::refresh`] and the
    /// triggers try again.
    pub fn ensure_read(&mut self) {
        if self.observed.is_none()
            && self.in_flight.is_none()
            && self.queued_job.is_none()
            && self.problems.is_empty()
        {
            self.dispatch(MmAgentJob::Read);
        }
    }

    /// Reads the settings again, unless a job is out (its result is coming)
    /// or the last read is less than [`REFRESH_AFTER`] old.
    pub fn refresh(&mut self, now: Instant) {
        let recent =
            self.observed.as_ref().is_some_and(|(_, at)| now.duration_since(*at) < REFRESH_AFTER);
        if !recent && self.in_flight.is_none() {
            self.dispatch(MmAgentJob::Read);
        }
    }

    /// Handles a user-initiated change from the Performance page or CLI.
    pub fn change(
        &mut self,
        config: &mut MmAgentConfig,
        change: MmAgentChange,
    ) -> Result<(), Refusal> {
        change.validate().map_err(|error| {
            refused(ErrorCode::Invalid, RefusalReason::Invalid(error.to_string()))
        })?;

        match change {
            MmAgentChange::Keep(on) => {
                config.enforce = on;
                self.held_back = false;
                self.restores.clear();
                if on {
                    match self.intended() {
                        Some(values) => config.capture(&values.clone()),
                        None => self.request_read(),
                    }
                } else {
                    config.clear_values();
                    self.pending_trigger = None;
                }
                Ok(())
            }
            setting_change => {
                let Some(mut target) = self.intended().cloned() else {
                    self.request_read();
                    return Err(refused(ErrorCode::Failed, RefusalReason::MmAgentUnread));
                };
                match setting_change {
                    MmAgentChange::ApplicationLaunchPrefetching(on) => {
                        target.application_launch_prefetching = on;
                        if config.enforce {
                            config.application_launch_prefetching = Some(on);
                        }
                    }
                    MmAgentChange::ApplicationPreLaunch(on) => {
                        target.application_pre_launch = on;
                        if config.enforce {
                            config.application_pre_launch = Some(on);
                        }
                    }
                    MmAgentChange::MemoryCompression(on) => {
                        target.memory_compression = on;
                        if config.enforce {
                            config.memory_compression = Some(on);
                        }
                    }
                    MmAgentChange::OperationApi(on) => {
                        target.operation_api = on;
                        if config.enforce {
                            config.operation_api = Some(on);
                        }
                    }
                    MmAgentChange::PageCombining(on) => {
                        target.page_combining = on;
                        if config.enforce {
                            config.page_combining = Some(on);
                        }
                    }
                    MmAgentChange::MaxOperationApiFiles(count) => {
                        target.max_operation_api_files = count;
                        if config.enforce {
                            config.max_operation_api_files = Some(count);
                        }
                    }
                    MmAgentChange::Keep(_) => {}
                }
                self.held_back = false;
                self.restores.clear();
                self.pending_trigger = None;
                self.pending_restore = None;
                self.dispatch(MmAgentJob::Apply(target));
                Ok(())
            }
        }
    }

    /// Handles a lifecycle or registry trigger. A trigger that comes while a
    /// job runs is remembered and read for once that job ends, as a read may
    /// have looked before the change it stands for. The exception is a key
    /// change during an `Apply`, which is that `Apply`'s own write.
    pub fn trigger(&mut self, config: &MmAgentConfig, trigger: MmAgentTrigger) {
        if trigger.is_fresh_start() {
            self.held_back = false;
            self.restores.clear();
        }
        if trigger == MmAgentTrigger::Boot {
            self.unsupported.clear();
        }
        if !config.enforce || self.held_back {
            return;
        }
        if trigger == MmAgentTrigger::Changed
            && matches!(self.in_flight, Some(MmAgentJob::Apply(_)))
        {
            return;
        }
        // One read answers all that wait. A key change doesn't take the
        // place of a fresh start, which isn't another program's doing.
        if trigger.is_fresh_start() || self.pending_trigger.is_none() {
            self.pending_trigger = Some(trigger);
        }
        self.request_read();
    }

    /// Handles completion of the currently running [`MmAgentJob`].
    pub fn finished(
        &mut self,
        config: &mut MmAgentConfig,
        outcome: MmAgentOutcome,
        now: Instant,
    ) -> Vec<MmAgentEvent> {
        self.in_flight = None;
        let read_for = self.read_for.take();
        let mut events = Vec::new();

        match outcome.result {
            Ok(report) => {
                let observed = report.settings;
                self.observed = Some((observed.clone(), now));
                let refused: Vec<MmAgentPart> = report
                    .unsupported
                    .into_iter()
                    .filter(|part| !self.unsupported.contains(part))
                    .collect();
                self.unsupported.extend(refused.iter().copied());
                // What Windows refused stays a problem; the rest is cleared.
                self.problems = if self.unsupported.is_empty() {
                    Vec::new()
                } else {
                    vec![MmAgentProblem::Unsupported(self.unsupported.clone())]
                };
                if !refused.is_empty() {
                    events.push(MmAgentEvent::Problems(vec![MmAgentProblem::Unsupported(refused)]));
                }

                match outcome.job {
                    MmAgentJob::Read => {
                        // An `Apply` that waits sets every value itself. What
                        // it is about to change is the user's own change, not
                        // a drift.
                        let apply_waits = matches!(self.queued_job, Some(MmAgentJob::Apply(_)));
                        if config.enforce && !apply_waits {
                            if !config.has_any_value() {
                                config.capture(&observed);
                            } else {
                                let target = self
                                    .unsupported
                                    .iter()
                                    .fold(observed.with_config(config), |target, part| {
                                        with_observed(target, &observed, *part)
                                    });
                                let parts = observed.differing_parts(&target);
                                if !parts.is_empty() && !self.held_back {
                                    // A fresh start that came while this ran
                                    // is what puts them back. A read nobody
                                    // triggered (a refresh, the first read)
                                    // found a change made elsewhere.
                                    let trigger = self
                                        .pending_trigger
                                        .filter(|trigger| trigger.is_fresh_start())
                                        .or(read_for)
                                        .unwrap_or(MmAgentTrigger::Changed);
                                    let contested = trigger == MmAgentTrigger::Changed
                                        && self.restores.count(now);
                                    if contested {
                                        self.held_back = true;
                                        events.push(MmAgentEvent::HeldBack);
                                    } else {
                                        self.pending_restore =
                                            Some(PendingRestore { parts, trigger });
                                        self.dispatch(MmAgentJob::Apply(target));
                                    }
                                }
                            }
                        }
                    }
                    MmAgentJob::Apply(_) => {
                        if let Some(restore) = self.pending_restore.take() {
                            // What the `Apply` changed, when it says: a read
                            // during a SysMain restart sees every switch off,
                            // and only the ones still off get changed.
                            let parts = match report.changed {
                                Some(changed) => restore
                                    .parts
                                    .into_iter()
                                    .filter(|part| changed.contains(part))
                                    .collect(),
                                None => restore.parts,
                            };
                            if !parts.is_empty() {
                                events.push(MmAgentEvent::PutBack {
                                    parts,
                                    cause: restore.trigger.cause(),
                                });
                            }
                        }
                    }
                }
            }
            Err(failure) => {
                // A key change that waits is about to try again what a fresh
                // start failed to do: it is still that start.
                let served = self.pending_restore.take().map(|restore| restore.trigger);
                if let Some(served) = served.or(read_for)
                    && served.is_fresh_start()
                    && self.pending_trigger == Some(MmAgentTrigger::Changed)
                {
                    self.pending_trigger = Some(served);
                }
                let problem = match outcome.job {
                    MmAgentJob::Read => MmAgentProblem::ReadFailed(failure),
                    MmAgentJob::Apply(_) => MmAgentProblem::ApplyFailed(failure),
                };
                // The failure is new; a refusal already known stays in the
                // status but isn't written to the history again.
                events.push(MmAgentEvent::Problems(vec![problem.clone()]));
                self.problems = vec![problem];
                if !self.unsupported.is_empty() {
                    self.problems.push(MmAgentProblem::Unsupported(self.unsupported.clone()));
                }
            }
        }

        if self.in_flight.is_none() {
            if let Some(next) = self.queued_job.take() {
                self.dispatch(next);
            } else if self.pending_trigger.is_some() {
                // A trigger came while the job ran.
                self.dispatch(MmAgentJob::Read);
            }
        }

        events
    }

    /// Asks for a read unless one is already coming: a job out or waiting
    /// reports the settings when it ends.
    fn request_read(&mut self) {
        if self.in_flight.is_none() {
            self.dispatch(MmAgentJob::Read);
        }
    }

    fn dispatch(&mut self, job: MmAgentJob) {
        if self.in_flight.is_none() {
            // A job nobody runs would leave the keeper busy for good.
            if self.runner.start(job.clone()) {
                if job == MmAgentJob::Read {
                    self.read_for = self.pending_trigger.take();
                }
                self.in_flight = Some(job);
            }
        } else if !(job == MmAgentJob::Read
            && matches!(self.queued_job, Some(MmAgentJob::Apply(_))))
        {
            self.queued_job = Some(job);
        }
    }
}

#[cfg(test)]
pub use fake::FakeMmAgentRunner;

#[cfg(test)]
mod fake {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::{MmAgentJob, MmAgentRunner};

    /// A runner that records the jobs it is given and never ends them: the
    /// test does, through `finished`.
    #[derive(Clone, Default)]
    pub struct FakeMmAgentRunner {
        started: Rc<RefCell<Vec<MmAgentJob>>>,
    }

    impl FakeMmAgentRunner {
        /// Every job started so far, in order.
        pub fn started(&self) -> Vec<MmAgentJob> {
            self.started.borrow().clone()
        }
    }

    impl MmAgentRunner for FakeMmAgentRunner {
        fn start(&mut self, job: MmAgentJob) -> bool {
            self.started.borrow_mut().push(job);
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use crate::keeper::CONTEST_THRESHOLD;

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
    fn keeping_captures_known_values_and_unchecking_clears_them() {
        let runner = FakeMmAgentRunner::default();
        let mut keeper = MmAgentKeeper::new(Box::new(runner.clone()));
        let mut config = MmAgentConfig::default();

        keeper.ensure_read();
        let started = runner.started();
        assert_eq!(
            started,
            vec![MmAgentJob::Read],
            "(first status): expected one read | received: {started:?}"
        );

        let now = Instant::now();
        keeper.finished(
            &mut config,
            MmAgentOutcome { job: MmAgentJob::Read, result: Ok(sample_settings().into()) },
            now,
        );

        keeper.change(&mut config, MmAgentChange::Keep(true)).unwrap();
        assert!(
            config.enforce && config.max_operation_api_files == Some(512),
            "(keep): expected the values read kept | received: {config:?}"
        );
        let watches = keeper.watches(&config);
        assert!(!watches.is_empty(), "(keep): expected the key watched | received: none");

        keeper.change(&mut config, MmAgentChange::Keep(false)).unwrap();
        assert!(
            !config.enforce && !config.has_any_value(),
            "(stop keeping): expected nothing kept | received: {config:?}"
        );
        let watches = keeper.watches(&config);
        assert!(watches.is_empty(), "(stop keeping): expected no watch | received: {watches:?}");
    }

    #[test]
    fn changing_a_setting_applies_immediately_and_updates_kept_config() {
        let runner = FakeMmAgentRunner::default();
        let mut keeper = MmAgentKeeper::new(Box::new(runner.clone()));
        let mut config = MmAgentConfig { enforce: true, ..MmAgentConfig::default() };
        let initial = sample_settings();
        config.capture(&initial);
        keeper.finished(
            &mut config,
            MmAgentOutcome { job: MmAgentJob::Read, result: Ok(initial.clone().into()) },
            Instant::now(),
        );

        keeper.change(&mut config, MmAgentChange::MemoryCompression(false)).unwrap();
        assert_eq!(
            config.memory_compression,
            Some(false),
            "(kept change): expected memory compression off kept | received: {config:?}"
        );

        let mut expected = initial;
        expected.memory_compression = false;
        assert_eq!(
            runner.started().last(),
            Some(&MmAgentJob::Apply(expected)),
            "(change MemoryCompression): expected Apply job with updated value"
        );
    }

    #[test]
    fn external_changes_restore_until_contest_threshold_then_hold_back() {
        let runner = FakeMmAgentRunner::default();
        let mut keeper = MmAgentKeeper::new(Box::new(runner.clone()));
        let mut config = MmAgentConfig { enforce: true, ..MmAgentConfig::default() };
        let kept = sample_settings();
        config.capture(&kept);

        let mut drifted = kept.clone();
        drifted.memory_compression = false;

        let start = Instant::now();
        for step in 0..CONTEST_THRESHOLD {
            let at = start + Duration::from_secs(step as u64);
            keeper.trigger(&config, MmAgentTrigger::Changed);
            let events = keeper.finished(
                &mut config,
                MmAgentOutcome { job: MmAgentJob::Read, result: Ok(drifted.clone().into()) },
                at,
            );
            if step + 1 < CONTEST_THRESHOLD {
                assert!(events.is_empty(), "(restore {step}): expected Apply queued, no HeldBack");
                let applied = keeper.finished(
                    &mut config,
                    MmAgentOutcome {
                        job: MmAgentJob::Apply(kept.clone()),
                        result: Ok(kept.clone().into()),
                    },
                    at,
                );
                assert_eq!(
                    applied,
                    vec![MmAgentEvent::PutBack {
                        parts: vec![MmAgentPart::MemoryCompression],
                        cause: Some(HistoryCause::ChangedElsewhere),
                    }]
                );
            } else {
                assert_eq!(
                    events,
                    vec![MmAgentEvent::HeldBack],
                    "(change {step}): expected held back | received: {events:?}"
                );
                assert!(
                    keeper.status().held_back,
                    "(change {step}): expected the status held back"
                );
            }
        }

        // ApplyAgain clears held_back.
        keeper.trigger(&config, MmAgentTrigger::ApplyAgain);
        assert!(!keeper.status().held_back, "(apply again): expected holding back ended");
    }

    /// A started keeper with `settings` read and kept.
    fn kept_keeper(
        settings: &MmAgentSettings,
        now: Instant,
    ) -> (FakeMmAgentRunner, MmAgentKeeper, MmAgentConfig) {
        let runner = FakeMmAgentRunner::default();
        let mut keeper = MmAgentKeeper::new(Box::new(runner.clone()));
        let mut config = MmAgentConfig { enforce: true, ..MmAgentConfig::default() };
        config.capture(settings);
        keeper.ensure_read();
        keeper.finished(
            &mut config,
            MmAgentOutcome { job: MmAgentJob::Read, result: Ok(settings.clone().into()) },
            now,
        );
        (runner, keeper, config)
    }

    /// Regression: the keeper watched `PrefetchParameters`, which no
    /// `Enable-MMAgent` or `Disable-MMAgent` changes.
    #[test]
    fn keeping_watches_the_values_of_the_superfetch_key_alone() {
        let keeper = MmAgentKeeper::new(Box::new(FakeMmAgentRunner::default()));
        let config = MmAgentConfig { enforce: true, ..MmAgentConfig::default() };
        let watches = keeper.watches(&config);
        let expected = vec![WatchSpec {
            hive: Hive::Machine,
            key: r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Superfetch".to_owned(),
            subtree: false,
        }];
        assert_eq!(
            watches, expected,
            "(kept): expected the Superfetch key, without its subkeys | received: {watches:?}"
        );
    }

    #[test]
    fn changed_trigger_is_ignored_while_an_apply_is_in_flight() {
        let now = Instant::now();
        let (runner, mut keeper, mut config) = kept_keeper(&sample_settings(), now);
        keeper.change(&mut config, MmAgentChange::PageCombining(true)).unwrap();
        let count_before = runner.started().len();

        // The key change is the `Apply`'s own write.
        keeper.trigger(&config, MmAgentTrigger::Changed);
        let mut applied = sample_settings();
        applied.page_combining = true;
        keeper.finished(
            &mut config,
            MmAgentOutcome { job: MmAgentJob::Apply(applied.clone()), result: Ok(applied.into()) },
            now,
        );
        let started = runner.started();
        assert_eq!(
            started.len(),
            count_before,
            "(Changed during an Apply): expected no read after it | received: {started:?}"
        );
    }

    #[test]
    fn a_refresh_never_replaces_a_waiting_change() {
        let now = Instant::now();
        let (runner, mut keeper, mut config) = kept_keeper(&sample_settings(), now);
        keeper.trigger(&config, MmAgentTrigger::Resume);
        keeper.change(&mut config, MmAgentChange::MemoryCompression(false)).unwrap();
        keeper.refresh(now + REFRESH_AFTER);

        keeper.finished(
            &mut config,
            MmAgentOutcome { job: MmAgentJob::Read, result: Ok(sample_settings().into()) },
            now + REFRESH_AFTER,
        );
        let mut expected = sample_settings();
        expected.memory_compression = false;
        let started = runner.started();
        assert_eq!(
            started.last(),
            Some(&MmAgentJob::Apply(expected)),
            "(refresh behind a waiting change): expected the change to run next | received: {started:?}"
        );
    }

    #[test]
    fn a_failed_apply_shows_the_settings_last_read() {
        let now = Instant::now();
        let (_runner, mut keeper, mut config) = kept_keeper(&sample_settings(), now);
        keeper.change(&mut config, MmAgentChange::MemoryCompression(false)).unwrap();
        let mut target = sample_settings();
        target.memory_compression = false;
        let shown = keeper.status().values;
        assert_eq!(
            shown.as_ref(),
            Some(&target),
            "(Apply out): expected the change shown | received: {shown:?}"
        );

        keeper.finished(
            &mut config,
            MmAgentOutcome {
                job: MmAgentJob::Apply(target),
                result: Err(MmAgentFailure::ExitCode(1)),
            },
            now,
        );
        let shown = keeper.status().values;
        assert_eq!(
            shown,
            Some(sample_settings()),
            "(Apply failed): expected the settings last read | received: {shown:?}"
        );
    }

    #[test]
    fn a_trigger_during_an_apply_reads_once_it_ends() {
        let now = Instant::now();
        let (runner, mut keeper, mut config) = kept_keeper(&sample_settings(), now);
        keeper.change(&mut config, MmAgentChange::PageCombining(true)).unwrap();
        keeper.trigger(&config, MmAgentTrigger::Resume);

        let mut applied = sample_settings();
        applied.page_combining = true;
        keeper.finished(
            &mut config,
            MmAgentOutcome { job: MmAgentJob::Apply(applied.clone()), result: Ok(applied.into()) },
            now,
        );
        let started = runner.started();
        assert_eq!(
            started.last(),
            Some(&MmAgentJob::Read),
            "(Resume during an Apply): expected a read after it | received: {started:?}"
        );
    }

    /// `keeper`'s job in flight ends with `settings` read back.
    fn finish(
        keeper: &mut MmAgentKeeper,
        config: &mut MmAgentConfig,
        settings: &MmAgentSettings,
        now: Instant,
    ) -> Vec<MmAgentEvent> {
        let job = keeper.in_flight.clone().unwrap_or_else(|| {
            panic!("(job to finish): expected one in flight | received: none");
        });
        keeper.finished(config, MmAgentOutcome { job, result: Ok(settings.clone().into()) }, now)
    }

    /// Regression: watching the key right after a start reports a change, which
    /// took the place of the start while its read ran, so what the start put
    /// back was blamed on another program and counted towards holding back.
    #[test]
    fn a_key_change_during_the_read_of_a_start_does_not_change_its_cause() {
        let now = Instant::now();
        let (_runner, mut keeper, mut config) = kept_keeper(&sample_settings(), now);
        let mut drifted = sample_settings();
        drifted.memory_compression = false;

        keeper.trigger(&config, MmAgentTrigger::Boot);
        keeper.trigger(&config, MmAgentTrigger::Changed);
        finish(&mut keeper, &mut config, &drifted, now);
        let events = finish(&mut keeper, &mut config, &sample_settings(), now);
        assert_eq!(
            events,
            vec![MmAgentEvent::PutBack {
                parts: vec![MmAgentPart::MemoryCompression],
                cause: Some(HistoryCause::Restart),
            }]
        );
    }

    /// Regression: a read used up a trigger that came while it ran, though it
    /// may have looked before the change.
    #[test]
    fn a_trigger_during_a_read_is_read_for_once_it_ends() {
        let now = Instant::now();
        let (runner, mut keeper, mut config) = kept_keeper(&sample_settings(), now);
        keeper.trigger(&config, MmAgentTrigger::Changed);
        keeper.trigger(&config, MmAgentTrigger::Resume);
        keeper.trigger(&config, MmAgentTrigger::Changed);
        let before = runner.started().len();
        finish(&mut keeper, &mut config, &sample_settings(), now);
        assert_eq!(runner.started().len(), before + 1, "(triggers during a read): expected one");

        // It is for the wake: the key change after it didn't take its place.
        let mut drifted = sample_settings();
        drifted.page_combining = true;
        finish(&mut keeper, &mut config, &drifted, now);
        let events = finish(&mut keeper, &mut config, &sample_settings(), now);
        assert_eq!(
            events,
            vec![MmAgentEvent::PutBack {
                parts: vec![MmAgentPart::PageCombining],
                cause: Some(HistoryCause::Wake),
            }]
        );
        assert!(!keeper.status().busy, "(all triggers read for): expected nothing running");
    }

    /// Regression: a read nobody triggered took "changed elsewhere" as the
    /// cause of what "Apply again", asked for while it ran, puts back.
    #[test]
    fn a_fresh_start_during_a_read_is_the_cause_of_what_it_puts_back() {
        let now = Instant::now();
        let (_runner, mut keeper, mut config) = kept_keeper(&sample_settings(), now);
        let mut drifted = sample_settings();
        drifted.memory_compression = false;
        for (trigger, cause) in
            [(MmAgentTrigger::ApplyAgain, None), (MmAgentTrigger::Resume, Some(HistoryCause::Wake))]
        {
            keeper.refresh(now + REFRESH_AFTER);
            keeper.trigger(&config, trigger);
            finish(&mut keeper, &mut config, &drifted, now);
            let events = finish(&mut keeper, &mut config, &sample_settings(), now);
            let parts = vec![MmAgentPart::MemoryCompression];
            assert_eq!(events, [MmAgentEvent::PutBack { parts, cause }], "({trigger:?})");
            // The read of its own finds nothing left to do.
            assert_eq!(finish(&mut keeper, &mut config, &sample_settings(), now), []);
            assert!(!keeper.status().busy, "({trigger:?}): expected nothing running");
        }
    }

    /// Regression: the key change that waits behind the read of a start tried
    /// again after a failure as another program's change.
    #[test]
    fn what_a_start_failed_to_do_is_tried_again_as_that_start() {
        let now = Instant::now();
        let mut drifted = sample_settings();
        drifted.memory_compression = false;
        for apply_fails in [false, true] {
            let (_runner, mut keeper, mut config) = kept_keeper(&sample_settings(), now);
            keeper.trigger(&config, MmAgentTrigger::Boot);
            keeper.trigger(&config, MmAgentTrigger::Changed);
            if apply_fails {
                finish(&mut keeper, &mut config, &drifted, now);
            }
            let job = keeper.in_flight.clone().unwrap();
            let failed = MmAgentOutcome { job, result: Err(MmAgentFailure::BadOutput) };
            keeper.finished(&mut config, failed, now);

            finish(&mut keeper, &mut config, &drifted, now);
            let events = finish(&mut keeper, &mut config, &sample_settings(), now);
            let parts = vec![MmAgentPart::MemoryCompression];
            let cause = Some(HistoryCause::Restart);
            assert_eq!(
                events,
                [MmAgentEvent::PutBack { parts, cause }],
                "(apply fails: {apply_fails}): expected it put back after the restart"
            );
        }
    }

    #[test]
    fn a_trigger_during_a_read_that_fails_is_read_for_once() {
        let now = Instant::now();
        let (runner, mut keeper, mut config) = kept_keeper(&sample_settings(), now);
        keeper.trigger(&config, MmAgentTrigger::Changed);
        keeper.trigger(&config, MmAgentTrigger::Changed);
        let before = runner.started().len();
        for _ in 0..2 {
            let result = Err(MmAgentFailure::BadOutput);
            keeper.finished(&mut config, MmAgentOutcome { job: MmAgentJob::Read, result }, now);
        }
        assert_eq!(runner.started().len(), before + 1, "(failing reads): expected one more");
        assert!(!keeper.status().busy, "(failing reads): expected nothing running");
    }

    /// Regression: a change made while a read ran differed from what the read
    /// found, so the user's own change was put in the history as another
    /// program's, and counted towards holding back.
    #[test]
    fn a_change_that_waits_for_a_read_is_not_a_drift() {
        let now = Instant::now();
        let (runner, mut keeper, mut config) = kept_keeper(&sample_settings(), now);
        keeper.trigger(&config, MmAgentTrigger::Changed);
        keeper.change(&mut config, MmAgentChange::PageCombining(true)).unwrap();
        let mut changed = sample_settings();
        changed.page_combining = true;

        let events = finish(&mut keeper, &mut config, &sample_settings(), now);
        assert_eq!(events, [], "(read before the change): expected nothing said");
        let events = finish(&mut keeper, &mut config, &changed, now);
        assert_eq!(events, [], "(the change itself): expected nothing said");
        let started = runner.started();
        assert_eq!(started.last(), Some(&MmAgentJob::Apply(changed)));
        assert!(!keeper.status().busy, "(change applied): expected nothing running");
    }

    #[test]
    fn a_failed_first_read_is_not_retried_by_status() {
        let runner = FakeMmAgentRunner::default();
        let mut keeper = MmAgentKeeper::new(Box::new(runner.clone()));
        let mut config = MmAgentConfig::default();
        keeper.ensure_read();
        keeper.finished(
            &mut config,
            MmAgentOutcome { job: MmAgentJob::Read, result: Err(MmAgentFailure::BadOutput) },
            Instant::now(),
        );

        keeper.ensure_read();
        let started = runner.started();
        assert_eq!(
            started,
            vec![MmAgentJob::Read],
            "(status after a failed read): expected no second read | received: {started:?}"
        );
    }

    #[test]
    fn a_refresh_skips_a_recent_read() {
        let now = Instant::now();
        let (runner, mut keeper, _config) = kept_keeper(&sample_settings(), now);
        keeper.refresh(now + Duration::from_secs(1));
        let started = runner.started();
        assert_eq!(
            started.len(),
            1,
            "(refresh 1 s after a read): expected no new read | received: {started:?}"
        );
        keeper.refresh(now + REFRESH_AFTER);
        let started = runner.started();
        assert_eq!(
            started.len(),
            2,
            "(refresh {REFRESH_AFTER:?} after a read): expected a new read | received: {started:?}"
        );
    }

    /// Regression for #534: a read during a SysMain restart saw every switch
    /// off, and the history said all of them were put back.
    #[test]
    fn only_what_the_apply_changed_is_said_to_be_put_back() {
        let now = Instant::now();
        let (_runner, mut keeper, mut config) = kept_keeper(&sample_settings(), now);
        let mut all_off = sample_settings();
        all_off.application_launch_prefetching = false;
        all_off.application_pre_launch = false;
        all_off.memory_compression = false;
        all_off.operation_api = false;
        keeper.refresh(now + REFRESH_AFTER);
        keeper.finished(
            &mut config,
            MmAgentOutcome { job: MmAgentJob::Read, result: Ok(all_off.into()) },
            now + REFRESH_AFTER,
        );
        let report = MmAgentReport {
            settings: sample_settings(),
            changed: Some(vec![MmAgentPart::MemoryCompression]),
            unsupported: Vec::new(),
        };
        let events = keeper.finished(
            &mut config,
            MmAgentOutcome { job: MmAgentJob::Apply(sample_settings()), result: Ok(report) },
            now + REFRESH_AFTER,
        );
        let expected = vec![MmAgentEvent::PutBack {
            parts: vec![MmAgentPart::MemoryCompression],
            cause: Some(HistoryCause::ChangedElsewhere),
        }];
        assert_eq!(
            events, expected,
            "(apply changed one of four): expected only that one put back | received: {events:?}"
        );
    }

    /// Regression for #534: a setting Windows won't change was tried again
    /// on every trigger.
    #[test]
    fn a_setting_windows_refused_is_reported_once_and_not_put_back_again() {
        let now = Instant::now();
        let (runner, mut keeper, mut config) = kept_keeper(&sample_settings(), now);
        keeper.change(&mut config, MmAgentChange::OperationApi(false)).unwrap();
        let report = MmAgentReport {
            settings: sample_settings(),
            changed: Some(Vec::new()),
            unsupported: vec![MmAgentPart::OperationApi],
        };
        let mut target = sample_settings();
        target.operation_api = false;
        let events = keeper.finished(
            &mut config,
            MmAgentOutcome { job: MmAgentJob::Apply(target), result: Ok(report) },
            now,
        );
        let refused = MmAgentProblem::Unsupported(vec![MmAgentPart::OperationApi]);
        assert_eq!(
            events,
            vec![MmAgentEvent::Problems(vec![refused.clone()])],
            "(apply refused): expected the refusal reported | received: {events:?}"
        );

        // The kept value (off) differs from Windows (on), but trying again
        // could only fail: a key change starts a read and nothing more.
        keeper.trigger(&config, MmAgentTrigger::Changed);
        let events = keeper.finished(
            &mut config,
            MmAgentOutcome { job: MmAgentJob::Read, result: Ok(sample_settings().into()) },
            now,
        );
        let started = runner.started();
        assert!(
            events.is_empty() && started.last() == Some(&MmAgentJob::Read),
            "(read after a refusal): expected no Apply and no new line | received: {events:?}, {started:?}"
        );
        let problems = keeper.status().problems;
        assert_eq!(
            problems,
            vec![refused],
            "(status after the read): expected the refusal still shown | received: {problems:?}"
        );
    }

    /// A start of the service tries a refused setting again: a Windows
    /// update may have made it changeable.
    #[test]
    fn a_failure_keeps_the_refusal_and_a_restart_forgets_it() {
        let now = Instant::now();
        let (_runner, mut keeper, mut config) = kept_keeper(&sample_settings(), now);
        keeper.change(&mut config, MmAgentChange::OperationApi(false)).unwrap();
        let mut target = sample_settings();
        target.operation_api = false;
        let report = MmAgentReport {
            settings: sample_settings(),
            changed: Some(Vec::new()),
            unsupported: vec![MmAgentPart::OperationApi],
        };
        keeper.finished(
            &mut config,
            MmAgentOutcome { job: MmAgentJob::Apply(target), result: Ok(report) },
            now,
        );
        keeper.refresh(now + REFRESH_AFTER);
        let events = keeper.finished(
            &mut config,
            MmAgentOutcome { job: MmAgentJob::Read, result: Err(MmAgentFailure::BadOutput) },
            now + REFRESH_AFTER,
        );
        let failed = MmAgentProblem::ReadFailed(MmAgentFailure::BadOutput);
        let refused = MmAgentProblem::Unsupported(vec![MmAgentPart::OperationApi]);
        assert_eq!(
            events,
            vec![MmAgentEvent::Problems(vec![failed.clone()])],
            "(read failed after a refusal): expected only the failure written | received: {events:?}"
        );
        let problems = keeper.status().problems;
        assert_eq!(
            problems,
            vec![failed, refused],
            "(read failed after a refusal): expected both in the status | received: {problems:?}"
        );

        keeper.trigger(&config, MmAgentTrigger::Boot);
        keeper.finished(
            &mut config,
            MmAgentOutcome { job: MmAgentJob::Read, result: Ok(sample_settings().into()) },
            now + REFRESH_AFTER,
        );
        let problems = keeper.status().problems;
        assert!(
            problems.is_empty(),
            "(read after a restart): expected the refusal forgotten | received: {problems:?}"
        );
    }

    #[test]
    fn with_observed_takes_each_setting_from_what_windows_reported() {
        let observed = sample_settings();
        let mut other = sample_settings();
        other.application_launch_prefetching = false;
        other.application_pre_launch = false;
        other.memory_compression = false;
        other.operation_api = false;
        other.page_combining = !observed.page_combining;
        other.max_operation_api_files = 1024;
        for part in [
            MmAgentPart::ApplicationLaunchPrefetching,
            MmAgentPart::ApplicationPreLaunch,
            MmAgentPart::MemoryCompression,
            MmAgentPart::OperationApi,
            MmAgentPart::PageCombining,
            MmAgentPart::MaxOperationApiFiles,
        ] {
            let mixed = with_observed(other.clone(), &observed, part);
            let differing = other.differing_parts(&mixed);
            assert_eq!(
                differing,
                vec![part],
                "({part:?}): expected only that setting taken from Windows | received: {differing:?}"
            );
        }
    }

    #[test]
    fn a_drift_found_by_a_plain_read_counts_as_changed_elsewhere() {
        let now = Instant::now();
        let (_runner, mut keeper, mut config) = kept_keeper(&sample_settings(), now);
        let mut drifted = sample_settings();
        drifted.memory_compression = false;
        keeper.refresh(now + REFRESH_AFTER);
        keeper.finished(
            &mut config,
            MmAgentOutcome { job: MmAgentJob::Read, result: Ok(drifted.into()) },
            now + REFRESH_AFTER,
        );
        let events = keeper.finished(
            &mut config,
            MmAgentOutcome {
                job: MmAgentJob::Apply(sample_settings()),
                result: Ok(sample_settings().into()),
            },
            now + REFRESH_AFTER,
        );
        let expected = vec![MmAgentEvent::PutBack {
            parts: vec![MmAgentPart::MemoryCompression],
            cause: Some(HistoryCause::ChangedElsewhere),
        }];
        assert_eq!(
            events, expected,
            "(refresh found a drift): expected it put back as changed elsewhere | received: {events:?}"
        );
    }

    #[test]
    fn failed_job_records_problem_and_emits_event() {
        let runner = FakeMmAgentRunner::default();
        let mut keeper = MmAgentKeeper::new(Box::new(runner));
        let mut config = MmAgentConfig::default();

        keeper.ensure_read();
        let events = keeper.finished(
            &mut config,
            MmAgentOutcome {
                job: MmAgentJob::Read,
                result: Err(MmAgentFailure::TimedOut { seconds: 60 }),
            },
            Instant::now(),
        );
        let expected = MmAgentProblem::ReadFailed(MmAgentFailure::TimedOut { seconds: 60 });
        assert_eq!(
            events,
            vec![MmAgentEvent::Problems(vec![expected.clone()])],
            "(read timed out): expected the problem reported | received: {events:?}"
        );
        let problems = keeper.status().problems;
        assert_eq!(
            problems,
            vec![expected],
            "(read timed out): expected the problem in the status | received: {problems:?}"
        );
    }

    #[test]
    fn boot_resume_refresh_and_watched_match_expected_behavior() {
        let runner = FakeMmAgentRunner::default();
        let mut keeper = MmAgentKeeper::new(Box::new(runner.clone()));
        let mut config = MmAgentConfig { enforce: true, ..MmAgentConfig::default() };
        config.capture(&sample_settings());

        let spec =
            WatchSpec { hive: Hive::Machine, key: SUPERFETCH_KEY.to_owned(), subtree: false };
        assert!(keeper.watched(&config, &spec), "(kept): expected {spec:?} watched");

        keeper.trigger(&config, MmAgentTrigger::Boot);
        let started = runner.started();
        assert_eq!(
            started,
            vec![MmAgentJob::Read],
            "(Boot): expected one read | received: {started:?}"
        );
        keeper.finished(
            &mut config,
            MmAgentOutcome { job: MmAgentJob::Read, result: Ok(sample_settings().into()) },
            Instant::now(),
        );

        keeper.trigger(&config, MmAgentTrigger::Resume);
        let started = runner.started();
        assert_eq!(started.len(), 2, "(Resume): expected a second read | received: {started:?}");
        keeper.finished(
            &mut config,
            MmAgentOutcome { job: MmAgentJob::Read, result: Ok(sample_settings().into()) },
            Instant::now(),
        );

        keeper.refresh(Instant::now() + REFRESH_AFTER);
        let started = runner.started();
        assert_eq!(
            started.len(),
            3,
            "(Boot, Resume, refresh): expected three reads | received: {started:?}"
        );
    }

    #[test]
    fn a_keeper_without_a_runner_is_never_busy() {
        let mut keeper = MmAgentKeeper::new(Box::new(NoMmAgentRunner));
        let mut config = MmAgentConfig::default();
        keeper.ensure_read();
        keeper.change(&mut config, MmAgentChange::Keep(true)).unwrap();
        let status = keeper.status();
        assert!(
            !status.busy,
            "(no runner, read asked for): expected not busy | received: {status:?}"
        );
    }
}
