//! The worker's fan control.
//!
//! The service sends the profile's curves ([`FanPlan`]) and the worker
//! follows them next to the registers: it reads the sensors itself, so a
//! step needs no round trip, and when the service goes away (its end of the
//! pipe closes) the worker is the one that hands every fan back to the BIOS.
//!
//! Without the `fan-control` cargo feature [`Fans`] does nothing at all: no
//! type here can open a fan bus, so a default build of this program has no
//! path that writes to a fan. With the feature it holds a
//! `syspilot_hw::fan::session::FanSession`, which exists only for a board
//! whose catalog entry a human validated.

use std::time::Instant;

use syspilot_proto::message::FanRuntime;
use syspilot_proto::worker::FanPlan;

#[cfg(feature = "fan-control")]
pub use active::{Access, FanAccess, Fans, OpenError};
#[cfg(not(feature = "fan-control"))]
pub use inert::{Access, Fans};

/// What the sensors read at one moment.
#[cfg_attr(
    not(feature = "fan-control"),
    expect(dead_code, reason = "only a build with fan control reads a sample")
)]
pub struct Sample<'a> {
    /// One value per sensor, in the order of the keys [`Fans::new`] was
    /// given; `None` is a reading that failed.
    pub values: &'a [Option<f64>],
    /// When the sample was taken.
    pub at: Instant,
}

#[cfg(not(feature = "fan-control"))]
mod inert {
    use super::{FanPlan, FanRuntime, Sample};

    /// What would open a fan session. There is none in this build.
    pub enum Access {}

    /// Fan control of a build without the feature: a plan is ignored.
    pub struct Fans;

    impl Fans {
        /// A build without the feature has no access to give.
        pub fn new(access: Option<Access>, _keys: Vec<String>) -> Self {
            // The type has no value, so there is nothing to keep.
            if let Some(never) = access {
                match never {}
            }
            Self
        }

        /// Ignored: this build never writes to a fan.
        pub fn set_plan(&mut self, _plan: FanPlan) {}

        /// Whether the worker should step on its own timer.
        pub fn needs_steps(&self) -> bool {
            false
        }

        /// Nothing to step.
        pub fn tick(&mut self, _sample: &Sample<'_>) {}

        /// Nothing to release.
        pub fn suspend(&mut self) {}

        /// Nothing to retake.
        pub fn resume(&mut self) {}

        /// Nothing to release.
        pub fn stop(&mut self) {}

        /// There is never anything to report.
        pub fn take_changes(&mut self) -> Option<Vec<FanRuntime>> {
            None
        }
    }
}

#[cfg(feature = "fan-control")]
mod active {
    use std::collections::BTreeMap;
    use std::path::Path;

    use syspilot_hw::backoff::Backoff;
    use syspilot_hw::driver::ModuleError;
    use syspilot_hw::fan::curve::Readings;
    use syspilot_hw::fan::failsafe::StoreError;
    use syspilot_hw::fan::session::{FanSession, SessionError};
    use syspilot_proto::message::{FanPhase, FanProblem};
    use syspilot_proto::profile::FanCurve;

    use super::{FanPlan, FanRuntime, Instant, Sample};

    /// The most control steps skipped between two tries to open a session
    /// that failed for a reason that can pass. Every try loads a driver
    /// module.
    const MAXIMUM_OPEN_BACKOFF_STEPS: u32 = 32;

    /// Why a session could not be opened.
    #[derive(Debug)]
    pub struct OpenError {
        /// What failed, for the channels' status.
        pub reason: String,
        /// The channels with a stored original, which wait to be handed back:
        /// every channel of the board when the store could not say which.
        pub recorded_channels: Vec<String>,
        /// The cause can go away by itself: the open is tried again.
        pub retry: bool,
    }

    impl OpenError {
        /// The driver module could not be loaded.
        pub fn from_module(error: &ModuleError, recorded_channels: Vec<String>) -> Self {
            Self { reason: error.plain(), recorded_channels, retry: error.can_pass() }
        }

        /// The store could not be read, so any of the board's channels may
        /// be waiting.
        pub fn from_store(error: &StoreError, board_channels: Vec<String>) -> Self {
            Self { reason: error.to_string(), recorded_channels: board_channels, retry: true }
        }

        /// The session could not start.
        pub fn from_session(error: &SessionError, recorded_channels: Vec<String>) -> Self {
            Self { reason: error.to_string(), recorded_channels, retry: error.can_pass() }
        }
    }

    /// A failure with nothing recorded known and nothing to try again.
    impl From<String> for OpenError {
        fn from(reason: String) -> Self {
            Self { reason, recorded_channels: Vec::new(), retry: false }
        }
    }

    /// How a session is opened. The real one asks the shipped board catalog
    /// for a grant first; tests open one over the replay bus.
    pub trait FanAccess: Send {
        /// Opens a session for the enabled curves of `curves`, keeping the
        /// saved BIOS registers in `store_directory`. The session also hands
        /// back every channel a crashed predecessor left recorded there,
        /// whatever `curves` say. `Ok(None)` when there is nothing to run
        /// and nothing to hand back.
        fn open(
            &mut self,
            curves: &[FanCurve],
            store_directory: &Path,
        ) -> Result<Option<FanSession>, OpenError>;
    }

    /// What opens a session.
    pub type Access = Box<dyn FanAccess>;

    /// The worker's fan control: at most one session, and what it last said.
    pub struct Fans {
        access: Option<Access>,
        /// The hub's sensor keys. They are fixed for the worker's life, so
        /// a plan looks its sources up here once.
        keys: Vec<String>,
        session: Option<FanSession>,
        /// What the session's curves read, refreshed in place at each step.
        sources: Sources,
        reported: Vec<FanRuntime>,
        changed: bool,
        suspended: bool,
        last_step: Option<Instant>,
        /// The newest plan that isn't open yet: it waits for `session` to
        /// hand its channels back or, with no session, for a failed open to
        /// be tried again.
        deferred_plan: Option<FanPlan>,
        /// Spaces the tries to open a session that failed.
        open_backoff: Backoff,
    }

    /// The sensors a session's curves read: the map its controller wants and
    /// where each value sits in a sample.
    #[derive(Default)]
    struct Sources {
        readings: Readings,
        /// The sample index of each entry of `readings`, in the map's order.
        indexes: Vec<usize>,
    }

    impl Sources {
        /// Looks `wanted` up in `keys`. A sensor the hub lacks stays out of
        /// the map, which the controller counts as a failed source (a
        /// different fault from a reading that is `None`).
        fn resolve(wanted: &[String], keys: &[String]) -> Self {
            let found: BTreeMap<&String, usize> = wanted
                .iter()
                .filter_map(|key| Some((key, keys.iter().position(|known| known == key)?)))
                .collect();
            Self {
                readings: found.keys().map(|key| ((*key).clone(), None)).collect(),
                indexes: found.values().copied().collect(),
            }
        }

        /// Overwrites each reading with its value in `values`; a sample that
        /// is too short reads as `None`. Allocates nothing.
        fn refresh(&mut self, values: &[Option<f64>]) {
            for (reading, index) in self.readings.values_mut().zip(&self.indexes) {
                *reading = values.get(*index).copied().flatten();
            }
        }
    }

    impl Fans {
        /// Fan control with `access`, or none for a board that may not be
        /// controlled: a plan then opens nothing. `keys` are the hub's
        /// sensor keys; every [`Sample`] has one value per key, in order.
        pub fn new(access: Option<Access>, keys: Vec<String>) -> Self {
            Self {
                access,
                keys,
                session: None,
                sources: Sources::default(),
                reported: Vec::new(),
                changed: false,
                suspended: false,
                last_step: None,
                deferred_plan: None,
                open_backoff: Backoff::new(MAXIMUM_OPEN_BACKOFF_STEPS),
            }
        }

        fn report(&mut self, runtime: Vec<FanRuntime>) {
            if runtime != self.reported {
                self.reported = runtime;
                self.changed = true;
            }
        }

        /// Replaces the curves being followed. The old session hands the fans
        /// back before the new one takes anything. A board that may be
        /// controlled is opened even for a plan with no curve, so that a
        /// channel a crashed predecessor left in manual mode is handed back
        /// whether or not the plan mentions it.
        ///
        /// When the old session cannot hand a channel back (another tool holds
        /// the bus), the new plan waits: the old session stays (held at full
        /// duty when that write gets through) and is stepped by [`Fans::tick`]
        /// until the channel is back with the BIOS, and only then is the plan
        /// opened. Opening it earlier would fail on the same bus and drop the
        /// one session that can still hand the channel back.
        ///
        /// The old session is stopped without waiting: the service sends the
        /// plan right before a sample request and gives up on the worker if
        /// the sample takes longer than a fraction of a second, so this thread
        /// makes one attempt and leaves the retrying to the steps.
        ///
        /// A plan whose open fails for a reason that can pass (another program
        /// holds the bus, say) waits too, and [`Fans::tick`] opens it later. A
        /// newer plan replaces it.
        pub fn set_plan(&mut self, plan: FanPlan) {
            if let Some(old) = self.session.as_mut() {
                let runtime = old.stop_without_waiting();
                if old.has_work() {
                    self.report(runtime);
                    self.deferred_plan = Some(plan);
                    return;
                }
            }
            self.session = None;
            self.open_backoff = Backoff::new(MAXIMUM_OPEN_BACKOFF_STEPS);
            self.open(plan);
        }

        /// Opens the session of `plan`, or keeps the plan for a later step
        /// when the cause of a failure can pass.
        fn open(&mut self, plan: FanPlan) {
            self.deferred_plan = None;
            self.last_step = None;
            let enabled: Vec<&FanCurve> =
                plan.curves.iter().filter(|curve| curve.enabled).collect();
            let Some(access) = self.access.as_mut() else {
                // The board is read-only: the status already says why, and
                // nothing is opened.
                if enabled.is_empty() {
                    self.report(Vec::new());
                }
                return;
            };
            match access.open(&plan.curves, Path::new(&plan.store_directory)) {
                Ok(None) => self.report(Vec::new()),
                Ok(Some(mut session)) => {
                    if self.suspended {
                        session.suspend();
                    }
                    let runtime = session.runtime();
                    // Only a session with work left is kept: one that just
                    // handed the channels back has nothing more to do.
                    if session.has_work() {
                        // A panic in this process must hand the fans back too.
                        session.install_panic_hook();
                        self.sources = Sources::resolve(session.sensor_keys(), &self.keys);
                        self.session = Some(session);
                    }
                    self.report(runtime);
                }
                Err(OpenError { reason, recorded_channels, retry }) => {
                    // The curves that would run and, with a curve or not, the
                    // channels that wait to be handed back.
                    let mut channels = recorded_channels.clone();
                    channels.extend(
                        enabled
                            .iter()
                            .map(|curve| curve.channel.clone())
                            .filter(|channel| !recorded_channels.contains(channel)),
                    );
                    let runtime = channels
                        .into_iter()
                        .map(|channel| FanRuntime {
                            // A crashed worker may have left a recorded channel
                            // in manual mode, until a retry hands it back.
                            phase: if retry && recorded_channels.contains(&channel) {
                                FanPhase::ReleasePending
                            } else {
                                FanPhase::Bios
                            },
                            channel,
                            target_duty_pct: None,
                            problem: Some(FanProblem::Technical(reason.clone())),
                        })
                        .collect();
                    self.report(runtime);
                    if retry {
                        self.open_backoff.record_failure();
                        self.deferred_plan = Some(plan);
                    }
                }
            }
        }

        /// One step of a plan that waits to be opened. Nothing is opened while
        /// suspended: opening a session hands recorded channels back.
        fn retry_open(&mut self) {
            if self.suspended || self.open_backoff.skip_this_sample() {
                return;
            }
            if let Some(plan) = self.deferred_plan.take() {
                self.open(plan);
            }
        }

        /// Whether the worker should step on its own timer when the service
        /// is slow: yes while a session holds fans or a plan waits to be opened.
        pub fn needs_steps(&self) -> bool {
            self.session.is_some() || self.deferred_plan.is_some()
        }

        /// One control step from `sample`.
        pub fn tick(&mut self, sample: &Sample<'_>) {
            let Some(session) = self.session.as_mut() else {
                self.retry_open();
                return;
            };
            let elapsed = self.last_step.map_or(0.0, |previous| {
                sample.at.saturating_duration_since(previous).as_secs_f64()
            });
            self.last_step = Some(sample.at);
            // Only the sensors the curves read, found when the plan arrived.
            self.sources.refresh(sample.values);
            let runtime = session.tick(&self.sources.readings, elapsed);
            // A session kept only to retry a restore ends when it succeeds.
            let finished = !session.has_work();
            if finished {
                self.session = None;
            }
            self.report(runtime);
            if finished && let Some(plan) = self.deferred_plan.take() {
                self.set_plan(plan);
            }
        }

        /// The machine is about to sleep: the fans go back to the BIOS.
        pub fn suspend(&mut self) {
            self.suspended = true;
            if let Some(session) = self.session.as_mut() {
                let runtime = session.suspend();
                self.report(runtime);
            }
        }

        /// The machine woke up.
        pub fn resume(&mut self) {
            self.suspended = false;
            self.last_step = None;
            // A plan that waits is tried at the first step.
            self.open_backoff = Backoff::new(MAXIMUM_OPEN_BACKOFF_STEPS);
            if let Some(session) = self.session.as_mut() {
                session.resume();
            }
        }

        /// Hands every fan back to the BIOS and drops the session. A channel
        /// that is still not back is retried one last time by the session's
        /// drop, then by the next start's recovery.
        pub fn stop(&mut self) {
            self.deferred_plan = None;
            if let Some(mut session) = self.session.take() {
                let runtime = session.stop();
                self.report(runtime);
            }
        }

        /// What changed since the last call, for the service.
        pub fn take_changes(&mut self) -> Option<Vec<FanRuntime>> {
            std::mem::take(&mut self.changed).then(|| self.reported.clone())
        }
    }

    #[cfg(test)]
    mod tests {
        use std::time::Duration;

        use super::*;
        use crate::fan_fakes::{
            BIOS_MODE, CPU, ReplayHandles, crashed_replay_access, curve, refusing_access,
            replay_access,
        };
        use syspilot_hw::driver::Module;

        const DIRECTORY: &str = r"C:\data\SysPilot";

        fn fans_on_replay() -> (Fans, ReplayHandles) {
            let (access, handles) = replay_access();
            (Fans::new(Some(access), vec![CPU.to_owned()]), handles)
        }

        fn plan(curves: Vec<FanCurve>) -> FanPlan {
            FanPlan { store_directory: DIRECTORY.into(), curves }
        }

        fn step(fans: &mut Fans, temperature: Option<f64>, count: usize) {
            for _ in 0..count {
                let values = [temperature];
                fans.tick(&Sample { values: &values, at: Instant::now() });
            }
        }

        fn strings(keys: &[&str]) -> Vec<String> {
            keys.iter().map(|key| (*key).to_owned()).collect()
        }

        #[test]
        fn sources_resolve_to_the_samples_positions_in_key_order_and_skip_unknown_keys() {
            let hub = strings(&["cpu.temp", "gpu.temp", "board.temp"]);
            // Out of order, repeated, and one key the hub has never heard of.
            let wanted = strings(&["board.temp", "cpu.temp", "board.temp", "nvme.temp"]);
            let mut sources = Sources::resolve(&wanted, &hub);
            assert_eq!(
                sources.readings.keys().collect::<Vec<_>>(),
                ["board.temp", "cpu.temp"],
                "(resolved keys): expected the known sources once each, sorted"
            );
            assert_eq!(sources.indexes, [2, 0], "(sample positions): expected board, then cpu");
            sources.refresh(&[Some(40.0), Some(70.0), Some(35.0)]);
            let expected: Readings =
                [("board.temp".to_owned(), Some(35.0)), ("cpu.temp".to_owned(), Some(40.0))].into();
            assert_eq!(sources.readings, expected);
        }

        #[test]
        fn a_failed_reading_stays_a_present_none_and_a_short_sample_reads_as_none() {
            let hub = strings(&["cpu.temp", "gpu.temp"]);
            let mut sources = Sources::resolve(&strings(&["cpu.temp", "gpu.temp"]), &hub);
            sources.refresh(&[None, Some(55.0)]);
            assert_eq!(sources.readings["cpu.temp"], None);
            assert_eq!(sources.readings["gpu.temp"], Some(55.0));
            sources.refresh(&[Some(41.0)]);
            assert_eq!(sources.readings["cpu.temp"], Some(41.0));
            assert_eq!(
                sources.readings["gpu.temp"], None,
                "(short sample): expected the missing value to read None | received a stale 55"
            );
            assert_eq!(sources.readings.len(), 2, "a failed reading is still in the map");
        }

        #[test]
        fn a_step_reuses_the_key_strings_instead_of_cloning_them() {
            let hub = strings(&["cpu.temp"]);
            let mut sources = Sources::resolve(&hub, &hub);
            let before: Vec<*const u8> = sources.readings.keys().map(|key| key.as_ptr()).collect();
            for temperature in [40.0, 41.0, 42.0] {
                sources.refresh(&[Some(temperature)]);
            }
            let after: Vec<*const u8> = sources.readings.keys().map(|key| key.as_ptr()).collect();
            assert_eq!(
                before, after,
                "(key strings): expected the same allocations after 3 steps | received new ones"
            );
        }

        #[test]
        fn a_plan_opens_a_session_in_the_given_directory_and_reports_its_channels() {
            let (mut fans, handles) = fans_on_replay();
            assert!(fans.take_changes().is_none(), "nothing to say before a plan");
            fans.set_plan(plan(vec![curve(true)]));
            assert_eq!(handles.directories(), [DIRECTORY]);
            assert!(fans.needs_steps());
            let first = fans.take_changes().unwrap();
            assert_eq!(first[0].channel, "board.pwm1");
            assert_eq!(first[0].phase, FanPhase::Bios);
            assert!(fans.take_changes().is_none(), "a report is delivered once");
            assert!(handles.fan_writes().is_empty(), "opening a session writes no register");
        }

        #[test]
        fn steps_take_control_after_good_readings_and_report_only_changes() {
            let (mut fans, handles) = fans_on_replay();
            fans.set_plan(plan(vec![curve(true)]));
            fans.take_changes();
            step(&mut fans, Some(45.0), 2);
            assert!(fans.take_changes().is_none(), "two readings are not enough yet");
            assert!(handles.fan_writes().is_empty());
            step(&mut fans, Some(45.0), 1);
            let runtime = fans.take_changes().unwrap();
            assert_eq!(
                (runtime[0].phase, runtime[0].target_duty_pct),
                (FanPhase::Manual, Some(40))
            );
            step(&mut fans, Some(45.0), 3);
            assert!(fans.take_changes().is_none(), "the same duty is not reported again");
        }

        #[test]
        fn a_sample_that_stops_covering_the_source_sends_the_fan_to_full_speed() {
            let (mut fans, handles) = fans_on_replay();
            fans.set_plan(plan(vec![curve(true)]));
            step(&mut fans, Some(45.0), 3);
            fans.take_changes();
            // The sample is empty: the curve's source has no value in it.
            fans.tick(&Sample { values: &[], at: Instant::now() });
            let runtime = fans.take_changes().unwrap();
            assert_eq!(
                (runtime[0].phase, runtime[0].target_duty_pct),
                (FanPhase::FailSafe, Some(100)),
                "(uncovered source): expected the fail-safe phase at 100 % | received: {runtime:?}"
            );
            assert_eq!(
                handles.fan_writes().last(),
                Some(&(0x109, 0xFF)),
                "(uncovered source): expected full duty written last | received: {:?}",
                handles.fan_writes()
            );
        }

        #[test]
        fn a_source_the_hub_lacks_never_takes_the_fan() {
            let (access, handles) = replay_access();
            let mut fans = Fans::new(Some(access), vec!["gpu0.temp".to_owned()]);
            fans.set_plan(plan(vec![curve(true)]));
            step(&mut fans, Some(45.0), 5);
            let writes = handles.fan_writes();
            // 102 is both BIOS_DUTY and the curve's 40 % at 45 C, so checking
            // for that one write would also pass after a fail-safe (0xFF) or
            // any other write: the whole list has to be empty.
            assert!(
                writes.is_empty(),
                "(missing source): expected no register written for a source the hub lacks | \
                 received: {writes:?}"
            );
            assert!(
                fans.needs_steps(),
                "(missing source): expected the session kept open and waiting for a reading | \
                 received: no session to step"
            );
            let runtime = fans.take_changes();
            assert_eq!(
                runtime,
                Some(pwm1_in(FanPhase::Bios)),
                "(missing source): expected pwm1 reported once, still in the BIOS phase | \
                 received: {runtime:?}"
            );
        }

        #[test]
        fn suspend_and_stop_hand_the_registers_back() {
            let (mut fans, handles) = fans_on_replay();
            fans.set_plan(plan(vec![curve(true)]));
            step(&mut fans, Some(45.0), 3);
            fans.suspend();
            assert_eq!(
                handles.fan_writes().last(),
                Some(&(0x102, BIOS_MODE)),
                "(suspend): expected the BIOS mode written back | received: {:?}",
                handles.fan_writes()
            );

            fans.resume();
            step(&mut fans, Some(45.0), 3);
            let resumed = fans.take_changes();
            assert_eq!(
                resumed.as_ref().map(|runtime| runtime[0].phase),
                Some(FanPhase::Manual),
                "(resume): expected manual control after 3 good readings | received: {resumed:?}"
            );
            fans.stop();
            assert_eq!(
                handles.fan_writes().last(),
                Some(&(0x102, BIOS_MODE)),
                "(stop): expected the BIOS mode written back | received: {:?}",
                handles.fan_writes()
            );
            assert!(
                !fans.needs_steps(),
                "(stop): expected no session left to step | received: one still open"
            );
            let writes = handles.fan_writes().len();
            step(&mut fans, Some(45.0), 3);
            assert_eq!(
                handles.fan_writes().len(),
                writes,
                "(steps after a stop): expected no register written | received: {:?}",
                handles.fan_writes()
            );
        }

        #[test]
        fn each_new_plan_drops_the_previous_sessions_bus_and_a_stop_drops_the_last() {
            let (mut fans, handles) = fans_on_replay();
            for plans in 1..=3 {
                fans.set_plan(plan(vec![curve(true)]));
                assert_eq!(
                    handles.buses_still_open(),
                    1,
                    "(plan {plans}): expected only the live session's bus open | received a bus \
                     kept alive by an earlier session"
                );
            }
            fans.stop();
            assert_eq!(
                handles.buses_still_open(),
                0,
                "(stop): expected every bus closed | received one still held (a panic hook?)"
            );

            // A plan that leaves no session (nothing to follow) closes it too.
            fans.set_plan(plan(vec![curve(true)]));
            fans.set_plan(plan(Vec::new()));
            assert_eq!(
                handles.buses_still_open(),
                0,
                "(plan without curves): expected the session's bus closed | received one still open"
            );
        }

        #[test]
        fn a_new_plan_hands_the_fans_back_before_the_new_session_takes_them() {
            let (mut fans, handles) = fans_on_replay();
            fans.set_plan(plan(vec![curve(true)]));
            step(&mut fans, Some(45.0), 3);
            let before = handles.fan_writes().len();
            fans.set_plan(plan(vec![curve(true)]));
            let released = handles.fan_writes();
            assert!(released.len() > before, "the registers were written back: {released:?}");
            assert_eq!(released.last(), Some(&(0x102, BIOS_MODE)));
            assert!(fans.needs_steps(), "the new session is open and waits for good readings");
        }

        #[test]
        fn a_plan_without_an_enabled_curve_releases_and_reports_nothing_to_follow() {
            let (mut fans, handles) = fans_on_replay();
            fans.set_plan(plan(vec![curve(true)]));
            step(&mut fans, Some(45.0), 3);
            fans.take_changes();
            fans.set_plan(plan(vec![curve(false)]));
            assert_eq!(
                handles.fan_writes().last(),
                Some(&(0x102, BIOS_MODE)),
                "(disabled curve): expected the BIOS mode written back | received: {:?}",
                handles.fan_writes()
            );
            let runtime = fans.take_changes();
            assert_eq!(
                runtime,
                Some(Vec::new()),
                "(disabled curve): expected an empty report, nothing to follow | received: \
                 {runtime:?}"
            );
            assert!(
                !fans.needs_steps(),
                "(disabled curve): expected no session left to step | received: one still open"
            );
        }

        fn crashed_fans() -> (Fans, ReplayHandles) {
            let (access, handles) = crashed_replay_access();
            assert_eq!(handles.stored_channels(), ["pwm1"], "setup: the crash left a record");
            (Fans::new(Some(access), vec![CPU.to_owned()]), handles)
        }

        fn pwm1_in(phase: FanPhase) -> Vec<FanRuntime> {
            vec![FanRuntime {
                channel: "board.pwm1".into(),
                phase,
                target_duty_pct: None,
                problem: None,
            }]
        }

        #[test]
        fn a_plan_without_curves_hands_back_a_channel_a_crashed_worker_left_in_manual_mode() {
            let (mut fans, handles) = crashed_fans();
            fans.set_plan(plan(Vec::new()));
            assert_eq!(
                handles.fan_writes().last(),
                Some(&(0x102, BIOS_MODE)),
                "(recovery): expected pwm1's BIOS mode written back | received: {:?}",
                handles.fan_writes()
            );
            assert_eq!(
                handles.stored_channels(),
                Vec::<String>::new(),
                "(recovery): expected the record cleared | received: {:?}",
                handles.stored_channels()
            );
            let runtime = fans.take_changes();
            assert_eq!(
                runtime,
                Some(pwm1_in(FanPhase::Bios)),
                "(recovery): expected pwm1 reported in the BIOS phase | received: {runtime:?}"
            );
            assert!(
                !fans.needs_steps(),
                "(recovery): expected no session kept, nothing to follow | received: one open"
            );
        }

        #[test]
        fn a_plan_whose_only_curve_is_disabled_still_hands_the_crashed_channel_back() {
            let (mut fans, handles) = crashed_fans();
            fans.set_plan(plan(vec![curve(false)]));
            assert_eq!(
                handles.fan_writes().last(),
                Some(&(0x102, BIOS_MODE)),
                "(recovery, disabled curve): expected the BIOS mode written back | received: {:?}",
                handles.fan_writes()
            );
            assert_eq!(
                handles.stored_channels(),
                Vec::<String>::new(),
                "(recovery, disabled curve): expected the record cleared | received: {:?}",
                handles.stored_channels()
            );
            assert!(
                !fans.needs_steps(),
                "(recovery, disabled curve): expected no session kept | received: one open"
            );
        }

        #[test]
        fn a_plan_with_nothing_to_follow_and_nothing_to_hand_back_writes_nothing() {
            let (mut fans, handles) = fans_on_replay();
            fans.set_plan(plan(Vec::new()));
            assert!(
                handles.fan_writes().is_empty(),
                "(idle plan): expected no register written | received: {:?}",
                handles.fan_writes()
            );
            let runtime = fans.take_changes();
            assert_eq!(
                runtime, None,
                "(idle plan): expected nothing to report from an idle worker | received: \
                 {runtime:?}"
            );
            assert!(
                !fans.needs_steps(),
                "(idle plan): expected no session to step | received: one open"
            );
        }

        #[test]
        fn a_crashed_channel_is_handed_back_before_its_curve_takes_it() {
            let (mut fans, handles) = crashed_fans();
            fans.set_plan(plan(vec![curve(true)]));
            assert_eq!(
                handles.fan_writes().last(),
                Some(&(0x102, BIOS_MODE)),
                "(recovery before the curve): expected the BIOS mode written back first | \
                 received: {:?}",
                handles.fan_writes()
            );
            assert_eq!(
                handles.stored_channels(),
                Vec::<String>::new(),
                "(recovery before the curve): expected the record cleared | received: {:?}",
                handles.stored_channels()
            );
            assert!(
                fans.needs_steps(),
                "(recovery before the curve): expected the curve followed from here | \
                 received: no session to step"
            );
        }

        #[test]
        fn a_session_that_cannot_open_is_reported_per_channel_and_writes_nothing() {
            const REFUSAL: &str = "(fan session): expected the fan bus to open | received: busy";
            let (access, handles) = refusing_access(REFUSAL);
            let mut fans = Fans::new(Some(access), vec![CPU.to_owned()]);
            fans.set_plan(plan(vec![curve(true)]));
            let runtime = fans.take_changes().unwrap();
            assert_eq!(
                (runtime[0].phase, runtime[0].problem.as_ref().map(ToString::to_string).as_deref()),
                (FanPhase::Bios, Some(REFUSAL)),
                "(refused session): expected the BIOS phase with the refusal | received: \
                 {runtime:?}"
            );
            assert!(
                !fans.needs_steps(),
                "(refused session): expected no session to step | received: one open"
            );
            assert!(
                handles.fan_writes().is_empty(),
                "(refused session): expected no register written | received: {:?}",
                handles.fan_writes()
            );
        }

        /// Steps until a `count`th open was tried, and returns how many
        /// steps that took.
        fn steps_until_opens(fans: &mut Fans, handles: &ReplayHandles, count: usize) -> usize {
            for steps in 1..=100 {
                step(fans, Some(45.0), 1);
                if handles.directories().len() == count {
                    return steps;
                }
            }
            panic!("(open {count}): expected a try within 100 steps | received: none");
        }

        #[test]
        fn an_open_on_a_busy_bus_is_tried_again_with_a_growing_delay_until_it_opens() {
            let (mut fans, handles) = fans_on_replay();
            handles.hold_isa_bus_elsewhere(true);
            fans.set_plan(plan(vec![curve(true)]));
            let runtime = fans.take_changes().unwrap();
            assert_eq!(
                (runtime[0].channel.as_str(), runtime[0].phase),
                ("board.pwm1", FanPhase::Bios)
            );
            let problem = runtime[0].problem.as_ref().map(ToString::to_string);
            assert!(
                problem.as_deref().is_some_and(|text| text.contains("held by another program")),
                "(busy open): expected the reason reported | received: {problem:?}"
            );
            assert!(fans.needs_steps(), "(busy open): expected the plan to keep stepping");

            // 1, 2 and 4 steps are skipped between the tries.
            let gaps: Vec<usize> =
                (2..=4).map(|open| steps_until_opens(&mut fans, &handles, open)).collect();
            assert_eq!(gaps, [2, 3, 5], "(retry delay): expected it to double");
            assert!(fans.take_changes().is_none(), "the same failure is not reported again");
            assert!(handles.fan_writes().is_empty(), "nothing is written while the bus is held");

            handles.hold_isa_bus_elsewhere(false);
            steps_until_opens(&mut fans, &handles, 5);
            step(&mut fans, Some(45.0), 3);
            let runtime = fans.take_changes().unwrap();
            assert_eq!(
                (runtime[0].phase, runtime[0].problem.clone()),
                (FanPhase::Manual, None),
                "(bus free again): expected the curve followed | received: {runtime:?}"
            );
        }

        #[test]
        fn a_busy_bus_is_reported_and_retried_with_no_curve_enabled() {
            for curves in [Vec::new(), vec![curve(false)]] {
                let (mut fans, handles) = crashed_fans();
                handles.hold_isa_bus_elsewhere(true);
                fans.set_plan(plan(curves));
                let runtime = fans.take_changes().unwrap_or_default();
                assert!(
                    runtime.len() == 1
                        && runtime[0].channel == "board.pwm1"
                        && runtime[0].problem.is_some(),
                    "(busy open with no curve): expected pwm1 reported with the reason | \
                     received: {runtime:?}"
                );
                assert!(fans.needs_steps());

                handles.hold_isa_bus_elsewhere(false);
                step(&mut fans, None, 2);
                assert_eq!(
                    handles.fan_writes().last(),
                    Some(&(0x102, BIOS_MODE)),
                    "(retry with no curve): expected the channel handed back | received: {:?}",
                    handles.fan_writes()
                );
                assert_eq!(fans.take_changes(), Some(pwm1_in(FanPhase::Bios)));
                assert!(!fans.needs_steps(), "nothing is left to step");
            }
        }

        #[test]
        fn a_module_that_cannot_be_loaded_reports_the_recorded_channel_with_no_curve() {
            let module = Module::LpcIo;
            for (failure, retried) in [
                (ModuleError::Failed { module, reason: "the driver is stopping".into() }, true),
                (ModuleError::FileMissing { module }, false),
            ] {
                for curves in [Vec::new(), vec![curve(true)]] {
                    let (mut fans, handles) = crashed_fans();
                    handles.fail_module_load(Some(failure.clone()));
                    fans.set_plan(plan(curves));
                    let runtime = fans.take_changes().unwrap_or_default();
                    let phase = if retried { FanPhase::ReleasePending } else { FanPhase::Bios };
                    assert_eq!(
                        runtime.first().map(|entry| entry.phase),
                        Some(phase),
                        "({failure:?}): expected the phase of a recorded channel"
                    );
                    assert!(
                        runtime.len() == 1
                            && runtime[0].channel == "board.pwm1"
                            && runtime[0].problem.as_ref().map(ToString::to_string)
                                == Some(failure.plain()),
                        "({failure:?}): expected pwm1 reported once with the reason | received: \
                         {runtime:?}"
                    );
                    assert_eq!(fans.needs_steps(), retried, "({failure:?}): retried?");

                    handles.fail_module_load(None);
                    step(&mut fans, None, 2);
                    assert_eq!(
                        handles.stored_channels().is_empty(),
                        retried,
                        "({failure:?}): expected the channel handed back only after a retry"
                    );
                }
            }
        }

        #[test]
        fn an_unreadable_store_is_reported_with_no_curve_and_tried_again() {
            let (mut fans, handles) = crashed_fans();
            handles.fail_store(true);
            fans.set_plan(plan(Vec::new()));
            let runtime = fans.take_changes().unwrap_or_default();
            assert!(
                runtime.len() == 1
                    && runtime[0].phase == FanPhase::ReleasePending
                    && runtime[0].problem.is_some(),
                "(unreadable store): expected the board's channel reported as waiting | received: \
                 {runtime:?}"
            );
            assert!(fans.needs_steps(), "(unreadable store): expected a retry");

            handles.fail_store(false);
            step(&mut fans, None, 2);
            assert!(
                handles.stored_channels().is_empty(),
                "(store readable again): expected the channel handed back"
            );
        }

        #[test]
        fn a_newer_plan_replaces_the_one_that_waits_and_is_tried_at_once() {
            let (mut fans, handles) = fans_on_replay();
            handles.hold_isa_bus_elsewhere(true);
            fans.set_plan(plan(vec![curve(true)]));
            step(&mut fans, Some(45.0), 6);
            let tries = handles.directories().len();
            fans.set_plan(plan(Vec::new()));
            assert_eq!(handles.directories().len(), tries + 1, "the new plan was tried at once");
            assert!(!fans.needs_steps(), "(plan with nothing to do): expected the old one gone");
            assert_eq!(fans.take_changes(), Some(Vec::new()));
        }

        #[test]
        fn nothing_is_opened_while_suspended_and_a_resume_tries_at_the_first_step() {
            let (mut fans, handles) = crashed_fans();
            handles.hold_isa_bus_elsewhere(true);
            fans.set_plan(plan(vec![curve(true)]));
            step(&mut fans, Some(45.0), 6);
            fans.suspend();
            handles.hold_isa_bus_elsewhere(false);
            let tries = handles.directories().len();
            step(&mut fans, Some(45.0), 40);
            assert_eq!(handles.directories().len(), tries, "(suspended): expected no open");
            assert!(handles.fan_writes().is_empty(), "(suspended): expected nothing written");

            fans.resume();
            step(&mut fans, Some(45.0), 1);
            assert_eq!(handles.directories().len(), tries + 1, "(resume): expected a try at once");
            assert!(fans.needs_steps());
        }

        #[test]
        fn a_stop_drops_a_plan_that_waits_for_the_bus() {
            let (mut fans, handles) = fans_on_replay();
            handles.hold_isa_bus_elsewhere(true);
            fans.set_plan(plan(vec![curve(true)]));
            fans.stop();
            assert!(!fans.needs_steps());
            handles.hold_isa_bus_elsewhere(false);
            step(&mut fans, Some(45.0), 3);
            assert_eq!(handles.directories().len(), 1, "(stopped): expected no further open");
        }

        #[test]
        fn a_board_without_access_opens_nothing_for_any_plan() {
            let mut fans = Fans::new(None, vec![CPU.to_owned()]);
            fans.set_plan(plan(vec![curve(true)]));
            assert!(
                !fans.needs_steps(),
                "(board without access): expected no session to step | received: one open"
            );
            let runtime = fans.take_changes();
            assert!(
                runtime.is_none(),
                "(board without access): expected nothing to report | received: {runtime:?}"
            );
        }

        #[test]
        fn a_new_plan_waits_for_an_old_session_that_could_not_hand_its_fan_back() {
            let (mut fans, handles) = fans_on_replay();
            fans.set_plan(plan(vec![curve(true)]));
            step(&mut fans, Some(45.0), 3);
            fans.take_changes();
            // Another tool holds the ISA bus mutex: the old session's restore
            // fails, and so would opening a session on the same bus.
            handles.hold_isa_bus_elsewhere(true);
            fans.set_plan(plan(vec![curve(true)]));

            assert_eq!(
                handles.directories().len(),
                1,
                "(new plan while the bus is held): expected no session opened on a bus that \
                 cannot be used | received an open"
            );
            assert!(fans.needs_steps(), "the old session stays and is stepped");
            let runtime = fans.take_changes().unwrap();
            assert_eq!(
                (runtime[0].phase, runtime[0].problem.as_ref().map(ToString::to_string).as_deref()),
                (
                    FanPhase::ReleasePending,
                    Some(
                        "restoring the BIOS registers: (isa bus): expected the shared bus \
                         mutex within the wait limit | received: held by another program"
                    )
                ),
                "(reported phase): expected ReleasePending with the reason | received: {runtime:?}"
            );
            assert_eq!(handles.stored_channels(), ["pwm1"], "the saved original is kept");

            // Ticks while the bus is held leave things as they are.
            step(&mut fans, Some(45.0), 2);
            assert_eq!(handles.directories().len(), 1);
            assert!(fans.needs_steps());

            // The other tool lets go: the next step hands the fan back, then
            // the new plan opens.
            handles.hold_isa_bus_elsewhere(false);
            step(&mut fans, Some(45.0), 1);
            assert_eq!(handles.directories().len(), 2, "the deferred plan was opened");
            assert!(
                handles.fan_writes().contains(&(0x102, BIOS_MODE)),
                "(hand back): expected the BIOS mode written back | received: {:?}",
                handles.fan_writes()
            );
            assert!(fans.needs_steps(), "the new session follows its curve");
            assert_eq!(fans.take_changes().unwrap()[0].phase, FanPhase::Bios);
            step(&mut fans, Some(45.0), 3);
            assert_eq!(fans.take_changes().unwrap()[0].phase, FanPhase::Manual);
        }

        /// What the service waits for a sample after it sends a plan
        /// (`SAMPLE_TIMEOUT` in the service's worker module): past it the
        /// service drops the worker, and a fan left in manual mode with it.
        const SERVICE_SAMPLE_TIMEOUT: Duration = Duration::from_millis(750);

        #[test]
        fn a_plan_change_on_a_bus_another_tool_holds_does_not_keep_the_sample_waiting() {
            let (mut fans, handles) = fans_on_replay();
            fans.set_plan(plan(vec![curve(true)]));
            step(&mut fans, Some(45.0), 3);
            // The other tool holds the bus, and each attempt waits the whole
            // bus wait (100 ms) before it fails, as the real mutex does.
            handles.hold_isa_bus_elsewhere(true);
            handles.make_a_held_bus_take(Duration::from_millis(100));

            let before = Instant::now();
            fans.set_plan(plan(vec![curve(true)]));
            let took = before.elapsed();
            // A restore, then one try at full duty: about 200 ms. Waiting out
            // a retry window as well would be about 800 ms.
            assert!(
                took < SERVICE_SAMPLE_TIMEOUT * 2 / 3,
                "(plan change on a held bus): expected to return well within the sample \
                 timeout of {SERVICE_SAMPLE_TIMEOUT:?} | received: {took:?}"
            );
            assert_eq!(handles.directories().len(), 1, "the new plan waits for the bus");
            assert_eq!(fans.take_changes().unwrap()[0].phase, FanPhase::ReleasePending);

            // The other tool lets go: the next step hands the fan back and
            // opens the new plan, with the old session's own write.
            handles.hold_isa_bus_elsewhere(false);
            step(&mut fans, Some(45.0), 1);
            assert_eq!(
                handles.fan_writes_of_session(0).last(),
                Some(&(0x102, BIOS_MODE)),
                "(hand back by a step): expected the old session to write the BIOS mode back | \
                 received: {:?}",
                handles.fan_writes_of_session(0)
            );
            assert_eq!(handles.directories().len(), 2, "the new plan opened");
        }

        #[test]
        fn the_last_stop_reports_a_fan_it_could_not_hand_back_as_pending_not_bios() {
            let (mut fans, handles) = fans_on_replay();
            fans.set_plan(plan(vec![curve(true)]));
            step(&mut fans, Some(45.0), 3);
            fans.take_changes();
            handles.hold_isa_bus_elsewhere(true);
            fans.stop();

            let runtime = fans.take_changes().unwrap();
            assert_eq!(
                runtime[0].phase,
                FanPhase::ReleasePending,
                "(last stop on a held bus): expected ReleasePending, not Bios | received: \
                 {runtime:?}"
            );
            assert_eq!(
                handles.stored_channels(),
                ["pwm1"],
                "(last stop on a held bus): expected the record kept for the next start | \
                 received: {:?}",
                handles.stored_channels()
            );
        }

        #[test]
        fn the_last_stop_on_a_held_bus_ends_with_time_left_for_the_drop_and_keeps_the_record() {
            let (mut fans, handles) = fans_on_replay();
            fans.set_plan(plan(vec![curve(true)]));
            step(&mut fans, Some(45.0), 3);
            handles.hold_isa_bus_elsewhere(true);
            handles.make_a_held_bus_take(Duration::from_millis(100));

            let before = Instant::now();
            fans.stop();
            let took = before.elapsed();
            // The service kills a worker two seconds after it asks it to
            // leave; the drop that follows the stop tries once more (100 ms
            // here) and the process still has to end.
            assert!(
                took + Duration::from_millis(100) < Duration::from_secs(2),
                "(last stop on a held bus): expected the stop and the drop to end within the \
                 service's 2 s grace | received: {took:?} for the stop alone"
            );
            assert_eq!(
                handles.stored_channels(),
                ["pwm1"],
                "the record survives for the next start"
            );
            assert!(!fans.needs_steps(), "the session is gone after the last stop");
        }

        #[test]
        fn dropping_fans_that_hold_a_session_hands_back_when_it_can_and_keeps_the_record_when_not()
        {
            // The bus is free: the drop is the hand back.
            let (mut fans, handles) = fans_on_replay();
            fans.set_plan(plan(vec![curve(true)]));
            step(&mut fans, Some(45.0), 3);
            drop(fans);
            assert_eq!(
                handles.fan_writes_of_session(0).last(),
                Some(&(0x102, BIOS_MODE)),
                "(drop on a free bus): expected the BIOS mode written back | received: {:?}",
                handles.fan_writes_of_session(0)
            );
            assert!(handles.stored_channels().is_empty(), "the record is cleared");

            // The bus is held: the write cannot happen, so the record stays
            // for the next start's recovery.
            let (mut fans, handles) = fans_on_replay();
            fans.set_plan(plan(vec![curve(true)]));
            step(&mut fans, Some(45.0), 3);
            handles.hold_isa_bus_elsewhere(true);
            drop(fans);
            assert_eq!(
                handles.stored_channels(),
                ["pwm1"],
                "(drop on a held bus): expected the record kept"
            );
        }

        #[test]
        fn a_plan_that_arrives_while_suspended_starts_released() {
            let (mut fans, handles) = fans_on_replay();
            fans.suspend();
            fans.set_plan(plan(vec![curve(true)]));
            step(&mut fans, Some(45.0), 5);
            assert!(handles.fan_writes().is_empty(), "nothing is written while suspended");
        }
    }
}
