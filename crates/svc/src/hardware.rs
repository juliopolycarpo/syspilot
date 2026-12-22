//! The service's view of the machine's hardware.
//!
//! The event loop talks to hardware only through [`Hardware`], so it can be
//! exercised with `FakeHardware` and never touches a device in tests. The
//! real implementation is [`crate::worker::WorkerHardware`].

use std::sync::Arc;
use std::time::{Duration, Instant};

use syspilot_hw::Provider;
use syspilot_proto::message::{DriverState, FanRuntime, FanStatus, Feature, SystemInfo};
use syspilot_proto::worker::FanPlan;

/// What the hardware calls, from any thread, when a look at the machine that
/// it said was under way has ended, so that the event loop asks again.
pub type LookEnded = Arc<dyn Fn() + Send + Sync>;

/// Where the driver is obtained. SysPilot never ships or installs it.
pub const DRIVER_URL: &str = "https://pawnio.eu/";

/// The driver's state and what it makes available.
#[derive(Debug, Clone, PartialEq)]
pub struct DriverReport {
    /// Whether the driver is usable.
    pub state: DriverState,
    /// Capabilities that depend on the driver, each marked available or not.
    pub features: Vec<Feature>,
}

/// Access to sensors and inventory.
pub trait Hardware {
    /// Detects the driver. Called for every status request, so it must be
    /// cheap, and it must notice a driver installed after the service
    /// started.
    fn driver(&mut self) -> DriverReport;

    /// Whether [`Hardware::driver`]'s features changed since the last call
    /// because sensors stopped or started reading. Asked after every sample.
    fn take_features_changed(&mut self) -> bool {
        false
    }

    /// Opens every sensor provider that works on this machine. Called when
    /// sampling starts; the providers are dropped when it stops.
    fn providers(&mut self) -> Vec<Box<dyn Provider>>;

    /// Collects the hardware and software inventory.
    fn system_info(&mut self) -> SystemInfo;

    /// Whether [`Hardware::driver`] and [`Hardware::system_info`] would have
    /// to wait for a look at the machine. Asking starts that look without
    /// waiting, so the event loop can do other work and ask again.
    fn report_pending(&mut self) -> bool {
        false
    }

    /// The same for [`Hardware::providers`].
    fn providers_pending(&mut self) -> bool {
        false
    }

    /// Hands over what to call when a look that [`Hardware::report_pending`]
    /// or [`Hardware::providers_pending`] reported ends, with its result or
    /// without one. The event loop does not poll for it: it waits for this
    /// call, and for [`Hardware::look_deadline`]. Called once, before
    /// anything is asked.
    fn notify_when_look_ends(&mut self, _notify: LookEnded) {}

    /// How long until a look under way has to be asked about again even if
    /// nothing called the notifier: a worker that never reports. `None`
    /// while no look has such a limit.
    fn look_deadline(&self, _now: Instant) -> Option<Duration> {
        None
    }

    /// Lets go of what a look kept ready for [`Hardware::providers`], when
    /// nobody wanted the providers after all. A look still under way is not
    /// cut short: it is let go of when it ends, which calls the notifier,
    /// and the loop releases again then.
    fn release(&mut self) {}

    /// What the fans of this machine allow, from the look at the machine.
    /// Like [`Hardware::driver`], it may have to wait for that look.
    fn fan_layout(&mut self) -> FanStatus {
        FanStatus::default()
    }

    /// The same without waiting: `None` while no look has been made.
    fn known_fan_layout(&mut self) -> Option<FanStatus> {
        None
    }

    /// Sets the curves the fan controller follows, replacing any earlier
    /// plan. The sensor worker carries them out, so they reach it with the
    /// next sample request, and again with any worker that replaces it.
    fn set_fan_plan(&mut self, _plan: FanPlan) {}

    /// Shows `visit` what the fan controller last reported for each
    /// channel, in place. Empty when no worker is running, which means the
    /// BIOS holds every channel. The event loop looks after every sample and
    /// finds the same report almost every time, so this makes no copy; `visit`
    /// must not call back into the hardware.
    fn with_fan_runtime(&mut self, visit: &mut dyn FnMut(&[FanRuntime])) {
        visit(&[]);
    }

    /// A copy of what [`Hardware::with_fan_runtime`] shows, for a caller
    /// that keeps it.
    fn fan_runtime(&mut self) -> Vec<FanRuntime> {
        let mut copy = Vec::new();
        self.with_fan_runtime(&mut |runtime| copy = runtime.to_vec());
        copy
    }

    /// Tells the controller the machine sleeps (`true`) or woke (`false`).
    fn set_fans_suspended(&mut self, _suspended: bool) {}
}

#[cfg(test)]
pub use fake::FakeHardware;

#[cfg(test)]
mod fake {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Arc, Condvar, Mutex, PoisonError};
    use syspilot_hw::{FakeProvider, SensorSpec};
    use syspilot_proto::message::SystemSummary;
    use syspilot_proto::sensor::{DeviceClass, SensorKind};

    /// What the fake fan controller was told and what it answers.
    #[derive(Default)]
    struct FakeFans {
        layout: FanStatus,
        runtime: Vec<FanRuntime>,
        features_changed: bool,
        plans: Vec<FanPlan>,
        suspensions: Vec<bool>,
        /// How many times the service asked for a copy of the report.
        runtime_copies: u32,
    }

    /// Scripted hardware: one CPU temperature sensor, plus a fan sensor
    /// while the driver is "installed".
    #[derive(Clone)]
    pub struct FakeHardware {
        driver: Arc<Mutex<DriverState>>,
        probes: Arc<AtomicU32>,
        /// While set, a look at the machine is "under way".
        looking: Arc<AtomicBool>,
        /// How often the service asked whether a look is under way.
        asked: Arc<AtomicU32>,
        /// What the service handed over to be called when a look ends.
        notify: Arc<Mutex<Option<LookEnded>>>,
        fans: Arc<Mutex<FakeFans>>,
        /// How often the service let go of what a look kept ready.
        releases: Arc<AtomicU32>,
        /// While set, a look under way is past its deadline.
        past_deadline: Arc<AtomicBool>,
        /// Woken whenever a count above changes, for [`FakeHardware::wait_until`].
        counted: Arc<(Mutex<()>, Condvar)>,
    }

    impl Default for FakeHardware {
        fn default() -> Self {
            Self {
                driver: Arc::new(Mutex::new(DriverState::Missing)),
                probes: Arc::new(AtomicU32::new(0)),
                looking: Arc::new(AtomicBool::new(false)),
                asked: Arc::new(AtomicU32::new(0)),
                notify: Arc::default(),
                fans: Arc::default(),
                releases: Arc::new(AtomicU32::new(0)),
                past_deadline: Arc::new(AtomicBool::new(false)),
                counted: Arc::default(),
            }
        }
    }

    impl FakeHardware {
        /// Adds one to `count` and wakes whoever waits for a count to change.
        fn count(&self, count: &AtomicU32) {
            count.fetch_add(1, Ordering::Relaxed);
            // The lock is held while waking, so that a waiter between its
            // look at the counts and its wait can't miss the change.
            let _held = self.counted.0.lock().unwrap_or_else(PoisonError::into_inner);
            self.counted.1.notify_all();
        }

        /// Waits up to `patience` until `reached` holds, asking it again each
        /// time the service asked a question or let go of a look's worker:
        /// `true` when it held, `false` when the time was up. A test names
        /// what it waited for from what the counts say then.
        pub fn wait_until(&self, patience: Duration, reached: impl Fn(&Self) -> bool) -> bool {
            let deadline = Instant::now() + patience;
            let mut held = self.counted.0.lock().unwrap_or_else(PoisonError::into_inner);
            loop {
                if reached(self) {
                    return true;
                }
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return false;
                }
                held = self
                    .counted
                    .1
                    .wait_timeout(held, left)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            }
        }

        /// Whether a look is under way, counted as a question. The answer is
        /// read before the count moves: a test that wakes on the count and
        /// then ends the look must not change the answer of the question it
        /// counted.
        fn answer_and_count_question(&self) -> bool {
            let looking = self.looking.load(Ordering::Relaxed);
            self.count(&self.asked);
            looking
        }

        fn fans(&self) -> std::sync::MutexGuard<'_, FakeFans> {
            self.fans.lock().unwrap_or_else(PoisonError::into_inner)
        }

        /// What the board allows for the fans, from now on.
        pub fn set_fan_layout(&self, layout: FanStatus) {
            self.fans().layout = layout;
        }

        /// What the fake controller reports from now on.
        pub fn set_fan_runtime(&self, runtime: Vec<FanRuntime>) {
            self.fans().runtime = runtime;
        }

        /// Says once that sensors stopped or started reading.
        pub fn change_features(&self) {
            self.fans().features_changed = true;
        }

        /// How many copies of the controller's report the service asked for,
        /// as opposed to looking at it in place.
        pub fn fan_runtime_copies(&self) -> u32 {
            self.fans().runtime_copies
        }

        /// Every plan the service handed over, oldest first.
        pub fn fan_plans(&self) -> Vec<FanPlan> {
            self.fans().plans.clone()
        }

        /// Every sleep (`true`) and wake (`false`) the service announced.
        pub fn fan_suspensions(&self) -> Vec<bool> {
            self.fans().suspensions.clone()
        }

        /// Changes what driver detection reports from now on.
        pub fn set_driver(&self, state: DriverState) {
            *self.driver.lock().unwrap_or_else(PoisonError::into_inner) = state;
        }

        /// Makes every question about the machine answer "later" (`true`)
        /// or lets the look end (`false`), which calls the notifier the
        /// service handed over, as a worker that reports does.
        pub fn set_looking(&self, looking: bool) {
            self.looking.store(looking, Ordering::Relaxed);
            if !looking {
                let notify = self.notify.lock().unwrap_or_else(PoisonError::into_inner).clone();
                if let Some(notify) = notify {
                    notify();
                }
            }
        }

        /// Like [`FakeHardware::set_looking`] with `false`, but the look
        /// ends without anyone being told: what a service that polled for
        /// the end would have found.
        pub fn end_look_silently(&self) {
            self.looking.store(false, Ordering::Relaxed);
        }

        /// How many times the service asked whether a look is under way.
        pub fn questions_asked(&self) -> u32 {
            self.asked.load(Ordering::Relaxed)
        }

        /// How many times the service let go of what a look kept ready.
        pub fn releases(&self) -> u32 {
            self.releases.load(Ordering::Relaxed)
        }

        /// Puts a look under way past its deadline, as a worker that never
        /// reports is after the probe timeout. Cleared by the next
        /// [`Hardware::release`], as giving up on the worker clears it.
        pub fn pass_look_deadline(&self) {
            self.past_deadline.store(true, Ordering::Relaxed);
        }

        /// How many times the providers were opened.
        pub fn probes(&self) -> u32 {
            self.probes.load(Ordering::Relaxed)
        }

        fn state(&self) -> DriverState {
            self.driver.lock().unwrap_or_else(PoisonError::into_inner).clone()
        }
    }

    /// A provider with one sensor that always reads `value`.
    fn single_sensor(
        key: &str,
        label: &str,
        class: DeviceClass,
        kind: SensorKind,
        value: f64,
    ) -> Box<dyn Provider> {
        let spec = SensorSpec {
            device: "Fake machine".into(),
            class,
            key: key.into(),
            label: label.into(),
            kind,
        };
        Box::new(FakeProvider {
            specs: vec![spec],
            values: vec![Some(value)],
            period_secs: 1,
            samples_taken: Default::default(),
        })
    }

    impl Hardware for FakeHardware {
        fn driver(&mut self) -> DriverReport {
            let state = self.state();
            let available = matches!(state, DriverState::Ready { .. });
            let features = vec![Feature {
                key: "fans".into(),
                title: "Fan speeds".into(),
                available,
                detail: String::new(),
                problem: None,
            }];
            DriverReport { state, features }
        }

        fn providers(&mut self) -> Vec<Box<dyn Provider>> {
            self.probes.fetch_add(1, Ordering::Relaxed);
            let mut providers = vec![single_sensor(
                "cpu.temp",
                "CPU",
                DeviceClass::Cpu,
                SensorKind::Temperature,
                42.5,
            )];
            if matches!(self.state(), DriverState::Ready { .. }) {
                providers.push(single_sensor(
                    "board.fan1",
                    "Fan 1",
                    DeviceClass::Board,
                    SensorKind::Fan,
                    900.0,
                ));
            }
            providers
        }

        fn take_features_changed(&mut self) -> bool {
            std::mem::take(&mut self.fans().features_changed)
        }

        fn system_info(&mut self) -> SystemInfo {
            SystemInfo {
                summary: SystemSummary { computer: "FAKE-PC".into(), ..SystemSummary::default() },
                sections: vec![],
            }
        }

        fn report_pending(&mut self) -> bool {
            self.answer_and_count_question()
        }

        fn providers_pending(&mut self) -> bool {
            self.answer_and_count_question()
        }

        fn notify_when_look_ends(&mut self, notify: LookEnded) {
            *self.notify.lock().unwrap_or_else(PoisonError::into_inner) = Some(notify);
        }

        fn look_deadline(&self, _now: Instant) -> Option<Duration> {
            self.past_deadline.load(Ordering::Relaxed).then_some(Duration::ZERO)
        }

        fn release(&mut self) {
            self.past_deadline.store(false, Ordering::Relaxed);
            self.count(&self.releases);
        }

        fn fan_layout(&mut self) -> FanStatus {
            self.fans().layout.clone()
        }

        fn known_fan_layout(&mut self) -> Option<FanStatus> {
            Some(self.fans().layout.clone())
        }

        fn set_fan_plan(&mut self, plan: FanPlan) {
            self.fans().plans.push(plan);
        }

        fn with_fan_runtime(&mut self, visit: &mut dyn FnMut(&[FanRuntime])) {
            visit(&self.fans().runtime);
        }

        fn fan_runtime(&mut self) -> Vec<FanRuntime> {
            let mut fans = self.fans();
            fans.runtime_copies += 1;
            fans.runtime.clone()
        }

        fn set_fans_suspended(&mut self, suspended: bool) {
            self.fans().suspensions.push(suspended);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const PATIENCE: Duration = Duration::from_secs(10);

        #[test]
        fn a_wait_ends_when_the_service_lets_go_or_asks_a_question() {
            for ask in [false, true] {
                let hardware = FakeHardware::default();
                let mut service = hardware.clone();
                let acting = std::thread::spawn(move || {
                    if ask {
                        service.providers_pending();
                    } else {
                        service.release();
                    }
                });
                let reached = hardware.wait_until(PATIENCE, |hardware| {
                    hardware.questions_asked() + hardware.releases() >= 1
                });
                acting.join().unwrap();
                assert!(
                    reached,
                    "(wait after {}): expected the count within {PATIENCE:?} | received: {} questions, {} releases",
                    if ask { "a question" } else { "a release" },
                    hardware.questions_asked(),
                    hardware.releases()
                );
            }
        }

        /// The regression behind a CI failure of the parked-request test: a
        /// question was counted before it was answered, so a test that woke on
        /// the count and ended the look could change the answer of the very
        /// question it had counted.
        #[test]
        fn a_question_is_answered_before_it_is_counted() {
            type Ask = fn(&mut FakeHardware) -> bool;
            let questions: [(&str, Ask); 2] = [
                ("report_pending", |hardware| hardware.report_pending()),
                ("providers_pending", |hardware| hardware.providers_pending()),
            ];
            for (name, ask) in questions {
                let hardware = FakeHardware::default();
                hardware.set_looking(true);
                let mut service = hardware.clone();
                // Holding the lock keeps the service from finishing the count,
                // so that the test can act in the gap after the number moves.
                let held = hardware.counted.0.lock().unwrap_or_else(PoisonError::into_inner);
                let asking = std::thread::spawn(move || ask(&mut service));
                let deadline = Instant::now() + PATIENCE;
                while hardware.questions_asked() == 0 && Instant::now() < deadline {
                    std::thread::yield_now();
                }
                hardware.end_look_silently();
                drop(held);
                let answer = asking.join().unwrap();
                assert!(
                    answer,
                    "({name} counted, then the look ended): expected the answer it had when it was counted, a look under way | received: {answer}"
                );
            }
        }

        #[test]
        fn a_wait_for_what_never_happens_ends_at_its_patience() {
            let hardware = FakeHardware::default();
            let patience = Duration::from_millis(50);
            let started = Instant::now();
            let reached = hardware.wait_until(patience, |hardware| hardware.releases() >= 1);
            let waited = started.elapsed();
            assert!(!reached, "(wait for a release nobody makes): expected it to give up");
            assert!(
                waited >= patience,
                "(wait for a release nobody makes): expected at least {patience:?} | received: {waited:?}"
            );
        }

        #[test]
        fn a_wait_for_what_already_holds_does_not_wait() {
            let hardware = FakeHardware::default();
            hardware.clone().release();
            let started = Instant::now();
            let reached = hardware.wait_until(PATIENCE, |hardware| hardware.releases() == 1);
            assert!(reached, "(wait for a release already made): expected it to hold");
            assert!(
                started.elapsed() < PATIENCE,
                "(wait for a release already made): expected no wait | received: {:?}",
                started.elapsed()
            );
        }
    }
}
