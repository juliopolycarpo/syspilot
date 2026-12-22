//! The fail-safe fan controller. Compiled only with the `fan-control` cargo
//! feature: it is the code that decides when a fan register is written.
//!
//! The controller drives [`FanChannel`]s, one per fan output, from sensor
//! readings and the curves of [`super::curve`]. It owns these rules, each
//! tested against fakes:
//!
//! 1. **The BIOS mode is saved before the first write.** The registers that
//!    define a channel's original control mode are read, handed to the
//!    [`OriginalStore`] (a file in the service, so it survives a crash) and
//!    only then is the channel written.
//! 2. **BIOS control comes back** on stop, before shutdown, on suspend and
//!    from the panic path ([`PanicRelease`], which does not need the
//!    controller); a restore that fails is retried on every tick (also after a
//!    stop or while suspended) and keeps its record. The last stop or shutdown
//!    of a process retries within a budget taken from the service's grace
//!    (see [`FanController::stop`]), then tries to hold a channel that still
//!    is not back at full duty (the write needs the bus whose contention
//!    failed the restore, so it can fail too), and drop tries once more. A
//!    stop that must answer soon makes one attempt and does not wait
//!    ([`FanController::stop_without_waiting`]). A restore writes the saved duty
//!    before the mode, so one that fails on the mode write leaves a manual
//!    channel at the duty the BIOS's automatic mode had left in that register,
//!    which is never checked against the minimum and can be 0 (decision 47).
//!    So a release that fails in a tick, a recovery or a suspend holds a
//!    channel known to be in manual mode at 100 % (or one whose mode a recovery
//!    could not read while a record says it may be), and so does every retry
//!    that fails again, whether the controller is running, suspended or
//!    stopped.
//! 3. **A sensor that fails drives its fans to 100 %**: a missing, `None`,
//!    non-finite or implausible reading, or a gap between ticks so long that
//!    the machine was probably asleep. Only the channels that use the sensor
//!    are affected; the others keep following their curves.
//! 4. **Control is retaken only after the sensors read correctly again**: after
//!    a fail-safe and after a resume, for a number of consecutive good
//!    readings ([`FailSafePolicy::good_readings_before_control`]).
//! 5. **A restart finds the fans safe.** The stored original of a crashed
//!    predecessor is the real BIOS mode; the channel is raised to at least its
//!    minimum duty if below, then handed back to the BIOS. A channel found in
//!    an automatic mode is with the BIOS already, whether the predecessor
//!    stopped between its two writes or something programmed the chip since:
//!    a restore reads the mode in the transaction that writes
//!    ([`FanChannel::restore`]), writes nothing to such a channel, and only
//!    the record is cleared. A takeover, too, saves a new original when it
//!    reads an automatic mode, and uses a stored one only for a channel still
//!    in manual mode. All of this holds for the boot the original was saved
//!    in: after a reboot the BIOS has programmed the chip again and the user
//!    may have changed its mode in the setup, so the store hands out no record
//!    of an earlier boot (decision 48) and the channel is treated as one with
//!    no record. The same holds after a sleep, a hibernation or a Fast Startup
//!    shutdown, which keep the kernel and so its start: the store compares the
//!    time asleep too (issue 277, and the module docs of `boot` for what is
//!    documented and what isn't). A channel found in manual mode with no
//!    stored original is never recorded as an original (that state is the
//!    crashed program's, or another tool's): it is raised to at least its
//!    minimum duty and left alone, blocked from control. The same holds at
//!    takeover: a channel that is in manual mode when control would be taken
//!    (after a resume, say, with no record) is blocked, not saved. Every
//!    channel in the store is visited, with a curve in the plan or not
//!    ([`ChannelPlan::restore_only`]).
//! 6. **A bus another program won't release does not leave a fan without
//!    control.** The cross-process ISA mutex is open to everyone, so a hung or
//!    hostile program can keep it forever. Only the safety writes get past it,
//!    and only once the channel's bus has seen it held for
//!    [`super::nct677x::MUTEX_BYPASS_AFTER`] across several attempts: handing
//!    a channel back to the BIOS and writing 100 % (the sensor fail-safe and
//!    the hold of rule 2). They are written without the mutex and say so in
//!    the channel's status. A curve's duty, a takeover and every read keep
//!    refusing on contention (decision 36).
//! 7. **A channel the panic path handed back is not taken again.** The hook
//!    runs on the panicking thread while a control thread may be between
//!    saving a channel's original and writing its takeover. A takeover that
//!    lands after the hook's restore leaves the channel in manual mode with
//!    no record to hand it back from: the next start finds manual mode with no
//!    original and blocks the channel for good (`panic = "abort"`), or the
//!    controller sits in the manual phase with no original and a stop writes
//!    nothing (unwinding). Two guards, each enough for one of the two orders
//!    of events: the hook halts the bus ([`FanChannel::halt_bus`]) before it
//!    restores, so the bus refuses every write but a restore and a write of
//!    100 % (until a restore has handed the channel back) from then on; and
//!    a takeover that finds its original gone once the write returned hands
//!    the channel back from its own copy and does not enter the manual phase
//!    (decision 38). A controller that meets the halt's refusal, or that
//!    finds its original gone, never takes the channel again in the session:
//!    it hands the channel back if it still can, says once that fan control
//!    stopped, and reads, saves and writes nothing for it from the next tick.
//!    The hook also marks the process, and a bus opened afterwards starts
//!    halted, so a session opened later (an unwinding build survives a panic
//!    on another thread) takes no channel either.
//!
//! The release profile builds with `panic = "abort"`, so `Drop` does not run
//! on a panic there. The process has to install [`install_panic_release`];
//! this crate does not install a hook by itself.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Once, PoisonError, TryLockError};
use std::time::{Duration, Instant};

use syspilot_proto::message::{FanProblem, FanStep};

use crate::bus::BusError;

use super::board::BoardChannel;
use super::curve::{
    Curve, CurveError, CurveFollower, CurvePoint, FollowerSettings, MAX_DUTY, Readings,
    TemperatureSource,
};

// ---------------------------------------------------------------------------
// What a channel is
// ---------------------------------------------------------------------------

/// The registers that define a channel's control mode, as read before the
/// first write: `(register address, value)` in the order they must be
/// restored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlSnapshot {
    /// Register addresses and the values they held.
    pub registers: Vec<(u16, u8)>,
}

/// What a channel is doing now.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChannelState {
    /// Whether the output follows the manual-duty register (so SysPilot, or
    /// another tool, set it) rather than a BIOS automatic mode.
    pub manual: bool,
    /// The duty now, percent.
    pub duty_percent: f64,
}

/// The I/O of one fan output. Implemented on a real chip by the Super I/O
/// write path and in tests by a fake.
pub trait FanChannel: Send {
    /// Reads the registers that define the channel's original control mode.
    /// Refused unless the channel is in an automatic mode, the only kind that
    /// is ever saved as an original.
    fn read_original(&mut self) -> Result<ControlSnapshot, BusError>;

    /// Reads the channel's mode and duty.
    fn read_state(&mut self) -> Result<ChannelState, BusError>;

    /// Takes manual control at `duty_percent`: the duty is written first and
    /// the mode switched after, so the output never jumps to a stale value.
    fn take_manual(&mut self, duty_percent: f64) -> Result<(), BusError>;

    /// Sets the duty of a channel in manual mode.
    fn set_duty(&mut self, duty_percent: f64) -> Result<(), BusError>;

    /// Writes `original` back, handing the channel to the BIOS again. The
    /// mode is read in the same bus transaction, and a channel that reads the
    /// same automatic mode twice is not written (`Ok`): the BIOS has it, and
    /// may have programmed it again since `original` was saved. Anything else,
    /// a mode that can't be read included, doesn't stop the write.
    fn restore(&mut self, original: &ControlSnapshot) -> Result<(), BusError>;

    /// [`FanChannel::restore`] for a bus that another program has held for so
    /// long that waiting is no use, written without that program's mutex.
    ///
    /// The implementation decides when that is, from its own failed attempts,
    /// and otherwise refuses with [`BusError::Contended`] and writes nothing.
    /// Only the controller calls it, and only straight after
    /// [`FanChannel::restore`] failed with contention (decision 36).
    fn restore_without_bus_mutex(&mut self, original: &ControlSnapshot) -> Result<(), BusError>;

    /// [`FanChannel::set_duty`] of 100 % under the same terms as
    /// [`FanChannel::restore_without_bus_mutex`]. Full duty is the one value
    /// it can write: no other duty is a safety write.
    fn full_duty_without_bus_mutex(&mut self) -> Result<(), BusError>;

    /// Forgets how long the bus mutex has been seen held, so the next attempt
    /// starts the count again. Called around a sleep: time that passed while
    /// the machine slept says nothing about the mutex after it.
    fn forget_bus_contention(&mut self);

    /// How many attempts at the bus mutex have got it, since the bus was
    /// opened and counting every channel on it. The controller compares two
    /// readings to tell that another program let go of the mutex in between.
    fn bus_mutex_acquisitions(&self) -> u64;

    /// A second handle on the same output, for the panic path
    /// ([`PanicRelease`]): it must restore without anything the controller
    /// holds across its own I/O, so it shares the bus and nothing else.
    fn duplicate(&self) -> Box<dyn FanChannel>;

    /// Makes the bus under this output refuse every write except a restore
    /// ([`FanChannel::restore`], [`FanChannel::restore_without_bus_mutex`])
    /// and a write of full duty to a channel that no restore has handed back
    /// ([`FanChannel::set_duty`] of 100 %,
    /// [`FanChannel::full_duty_without_bus_mutex`]: both can only raise a fan
    /// that is still held), for as long as the bus lives, on every handle.
    /// Every refusal is the halted-bus error (`halted_bus_error`), which the
    /// controller recognises. Only the panic path calls this, on its own handle and
    /// before it restores: a controller that is still running on another
    /// thread (a step that was already past its last check) must not take the
    /// channel back after the hook has handed it to the BIOS, with the stored
    /// record gone, and must not write to the registers the BIOS runs again.
    /// It does not read or write the chip. Refusing a write after it must be
    /// atomic with taking the bus lock, so no write of another handle can land
    /// after this returns.
    fn halt_bus(&mut self);
}

/// What a bus the panic path halted refuses with, as the `expected` part of
/// the error ([`halted_bus_error`]).
const HALTED_BUS_EXPECTED: &str = "a fan bus the panic path has not halted";

/// The refusal of a write on a bus the panic path halted ([`FanChannel::halt_bus`]).
/// `operation` names what was refused, `received` what was asked for. The
/// controller tells it from every other failure, and stops controlling the
/// channel for the rest of the session.
pub(super) fn halted_bus_error(
    operation: impl Into<String>,
    received: impl Into<String>,
) -> BusError {
    BusError::rejected(operation, HALTED_BUS_EXPECTED, received)
}

/// Whether `error` is a [`halted_bus_error`].
fn is_halted_bus_error(error: &BusError) -> bool {
    matches!(error, BusError::Rejected { expected, .. } if expected == HALTED_BUS_EXPECTED)
}

/// The store could not read or write a record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreError(pub String);

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "(original store): expected the record to be read or written | received: {}",
            self.0
        )
    }
}

impl std::error::Error for StoreError {}

/// Where the saved originals live. The service keeps them in a file so that
/// a crash does not lose the only copy of the BIOS mode.
pub trait OriginalStore: Send {
    /// The original saved for `channel` and not yet cleared. A store that keeps
    /// records across a reboot hands out none from an earlier boot: the BIOS
    /// has programmed the chip again since (decision 48).
    fn load(&mut self, channel: &str) -> Result<Option<ControlSnapshot>, StoreError>;

    /// Saves the original of `channel`; durable when it returns.
    fn save(&mut self, channel: &str, original: &ControlSnapshot) -> Result<(), StoreError>;

    /// Forgets the original of `channel`, after it was restored.
    fn clear(&mut self, channel: &str) -> Result<(), StoreError>;

    /// Every channel that has a saved original, in no particular order. Crash
    /// recovery visits these whether or not the current plan has a curve for
    /// them: a channel is only safe once its record is gone.
    fn channels(&mut self) -> Result<Vec<String>, StoreError>;
}

// ---------------------------------------------------------------------------
// Plan, policy, errors
// ---------------------------------------------------------------------------

/// A rule of the controller that a configuration breaks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControllerError {
    expected: String,
    received: String,
}

impl fmt::Display for ControllerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "(fan controller): expected {} | received: {}", self.expected, self.received)
    }
}

impl std::error::Error for ControllerError {}

/// How a channel's curve is shaped, beyond the limits the board entry sets.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tuning {
    /// °C a falling temperature must drop before the duty goes down.
    pub hysteresis: f64,
    /// The most the duty may rise per second, percent; `None` for no limit.
    pub max_rise_per_second: Option<f64>,
    /// The most the duty may fall per second, percent; `None` for no limit.
    pub max_fall_per_second: Option<f64>,
}

/// What one channel follows.
pub struct ChannelPlan {
    id: String,
    source: TemperatureSource,
    follower: CurveFollower,
    /// Whether the controller may ever take the channel. `false` for a
    /// channel that is only handed back to the BIOS ([`ChannelPlan::restore_only`]).
    following: bool,
}

impl ChannelPlan {
    /// A plan that never takes control: for a channel a crashed predecessor
    /// recorded in the store and the current profile has no curve for. The
    /// controller restores it, clears its record, retries a failed restore on
    /// every tick, and writes nothing else.
    ///
    /// The curve and source are placeholders the controller never reads (a
    /// plan that does not follow is skipped before them); the placeholder is
    /// full duty, the safe answer should one ever be used.
    pub fn restore_only(channel: &BoardChannel) -> Result<Self, CurveError> {
        let point = |temperature, duty| CurvePoint { temperature, duty };
        let settings = FollowerSettings {
            hysteresis: 0.0,
            min_duty: f64::from(channel.limits.min_duty),
            max_rise_per_second: None,
            max_fall_per_second: None,
        };
        Ok(Self {
            id: format!("pwm{}", channel.pwm),
            source: TemperatureSource::single(""),
            follower: CurveFollower::new(
                Curve::new(vec![point(0.0, MAX_DUTY), point(100.0, MAX_DUTY)])?,
                settings,
            )?,
            following: false,
        })
    }

    /// A plan for a channel of a validated board: the minimum duty comes from
    /// the board entry's limits, so a user's curve cannot go below it.
    pub fn new(
        channel: &BoardChannel,
        curve: Curve,
        source: TemperatureSource,
        tuning: Tuning,
    ) -> Result<Self, CurveError> {
        let settings = FollowerSettings {
            hysteresis: tuning.hysteresis,
            min_duty: f64::from(channel.limits.min_duty),
            max_rise_per_second: tuning.max_rise_per_second,
            max_fall_per_second: tuning.max_fall_per_second,
        };
        Ok(Self {
            id: format!("pwm{}", channel.pwm),
            source,
            follower: CurveFollower::new(curve, settings)?,
            following: true,
        })
    }

    /// The channel's id, `pwm` and its output number.
    pub fn id(&self) -> &str {
        &self.id
    }

    fn minimum_duty(&self) -> f64 {
        self.follower.settings().min_duty
    }
}

/// When to give up on a sensor and when to trust it again.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FailSafePolicy {
    /// Consecutive failed ticks before the fans go to 100 %. 1 reacts to the
    /// first bad reading; more tolerates a flaky bus at the price of staying
    /// on the last duty meanwhile.
    pub faults_before_fail_safe: u32,
    /// Consecutive good ticks before control is taken or retaken.
    pub good_readings_before_control: u32,
    /// A tick later than this many seconds after the previous one counts as a
    /// failure: the machine most likely slept without telling the service.
    pub max_seconds_between_ticks: f64,
}

impl Default for FailSafePolicy {
    fn default() -> Self {
        Self {
            faults_before_fail_safe: 1,
            good_readings_before_control: 3,
            max_seconds_between_ticks: 15.0,
        }
    }
}

impl FailSafePolicy {
    fn validate(&self) -> Result<(), ControllerError> {
        let refuse = |expected: &str, received: String| {
            Err(ControllerError { expected: expected.to_owned(), received })
        };
        if self.faults_before_fail_safe == 0 {
            return refuse("faults-before-fail-safe of 1 or more", "0".into());
        }
        if self.good_readings_before_control == 0 {
            return refuse("good-readings-before-control of 1 or more", "0".into());
        }
        if !self.max_seconds_between_ticks.is_finite() || self.max_seconds_between_ticks <= 0.0 {
            return refuse(
                "max-seconds-between-ticks above 0",
                format!("{}", self.max_seconds_between_ticks),
            );
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------

/// Why control was handed back to the BIOS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseReason {
    /// The service stopped control.
    Stop,
    /// The machine is about to shut down.
    Shutdown,
    /// The machine is about to sleep.
    Suspend,
    /// The controller was dropped.
    Dropped,
    /// A crashed predecessor left a stored original.
    Recovery,
    /// An earlier release failed and is being retried.
    Retry,
    /// A write failed, so the controller let go.
    WriteFailed,
}

/// What the controller did to one channel.
#[derive(Debug, Clone, PartialEq)]
pub enum ChannelEvent {
    /// Manual control taken, at this duty.
    TookControl {
        /// Percent.
        duty: f64,
    },
    /// The duty was set from the curve.
    DutySet {
        /// Percent.
        duty: f64,
    },
    /// The fan went to 100 % because of this.
    FailSafe {
        /// What failed.
        problem: FanProblem,
    },
    /// Control returned to the BIOS.
    Released {
        /// Why.
        reason: ReleaseReason,
    },
    /// A channel found below its minimum duty was raised to it.
    RaisedToMinimum {
        /// Percent.
        duty: f64,
    },
    /// The channel is in manual mode with no stored original, so it is left
    /// alone and never controlled.
    Blocked {
        /// What was found.
        problem: FanProblem,
    },
    /// Something failed and is reported; the controller carried on safely.
    Problem {
        /// What.
        problem: FanProblem,
    },
    /// A [`ChannelEvent::Problem`] that no longer holds: the bus mutex is
    /// being obtained again. Whoever shows problems drops this one, and only
    /// this one.
    ProblemCleared {
        /// The problem, as it was reported.
        problem: FanProblem,
    },
}

/// A [`ChannelEvent`] and the channel it happened to.
#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    /// The channel id, `pwm` and its number.
    pub channel: String,
    /// What happened.
    pub event: ChannelEvent,
}

/// Where a channel stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// The BIOS controls it.
    Bios,
    /// SysPilot holds it in manual mode and follows the curve.
    Manual,
    /// SysPilot holds it at 100 % because a sensor failed.
    FailSafe,
    /// A restore failed; it is retried on every tick, and a channel known to be
    /// in manual mode is held at 100 % meanwhile.
    ReleasePending,
    /// Found in manual mode without a stored original; left alone.
    Blocked,
}

// ---------------------------------------------------------------------------
// What the panic path shares with the controller
// ---------------------------------------------------------------------------

/// Locks `mutex` even if a panic poisoned it: everything behind the locks
/// of this section stays consistent whichever thread panicked, because none
/// of them is held across anything that can panic.
fn locked<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Locks `mutex`, waiting until `deadline`; `None` when it is still taken
/// then. A thread that holds the lock may be the one that panicked and is
/// now running the hook, which would wait for itself forever.
fn locked_before<T: ?Sized>(mutex: &Mutex<T>, deadline: Instant) -> Option<MutexGuard<'_, T>> {
    loop {
        match mutex.try_lock() {
            Ok(guard) => return Some(guard),
            Err(TryLockError::Poisoned(poisoned)) => return Some(poisoned.into_inner()),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(TryLockError::WouldBlock) => return None,
        }
    }
}

/// A channel's saved BIOS registers, shared by the controller and the panic
/// path. The lock is held only to copy or replace the value, never across
/// register I/O, so the panic path can always read it.
#[derive(Clone, Default)]
struct Original {
    registers: Arc<Mutex<Option<ControlSnapshot>>>,
    /// The channel is with the BIOS though its record isn't cleared yet: the
    /// panic path has only the record left to clear.
    back_with_bios: Arc<AtomicBool>,
}

impl Original {
    fn get(&self) -> Option<ControlSnapshot> {
        locked(&self.registers).clone()
    }

    fn set(&self, original: Option<ControlSnapshot>) {
        let mut registers = locked(&self.registers);
        self.back_with_bios.store(false, Ordering::SeqCst);
        *registers = original;
    }

    fn mark_back_with_bios(&self) {
        self.back_with_bios.store(true, Ordering::SeqCst);
    }

    fn is_back_with_bios(&self) -> bool {
        self.back_with_bios.load(Ordering::SeqCst)
    }
}

/// The controller's [`OriginalStore`], shared with the panic path. Each call
/// takes the lock for that call alone, so the controller never holds it
/// across register I/O.
#[derive(Clone)]
struct SharedStore(Arc<Mutex<Box<dyn OriginalStore>>>);

impl SharedStore {
    /// Forgets `channel`'s record, giving up at `deadline`. `false` when it
    /// could not: the record stays, and the next start finds the automatic
    /// mode the restore left and only clears it.
    fn clear_before(&self, channel: &str, deadline: Instant) -> bool {
        locked_before(&self.0, deadline).is_some_and(|mut store| store.clear(channel).is_ok())
    }
}

impl OriginalStore for SharedStore {
    fn load(&mut self, channel: &str) -> Result<Option<ControlSnapshot>, StoreError> {
        locked(&self.0).load(channel)
    }

    fn save(&mut self, channel: &str, original: &ControlSnapshot) -> Result<(), StoreError> {
        locked(&self.0).save(channel, original)
    }

    fn clear(&mut self, channel: &str) -> Result<(), StoreError> {
        locked(&self.0).clear(channel)
    }

    fn channels(&mut self) -> Result<Vec<String>, StoreError> {
        locked(&self.0).channels()
    }
}

// ---------------------------------------------------------------------------
// Safety writes past a bus another program won't release
// ---------------------------------------------------------------------------

/// Hands `original` back. A restore that finds the bus held by another
/// program is repeated without the mutex when the channel says the holder has
/// kept it long enough (rule 6 and decision 36). `Ok(true)` when that
/// happened. The error is the bypass's when one was attempted: contention
/// again means it was not allowed yet.
fn restore_even_if_bus_held(
    io: &mut dyn FanChannel,
    original: &ControlSnapshot,
) -> Result<bool, BusError> {
    match io.restore(original) {
        Ok(()) => Ok(false),
        Err(error) if error.is_contended() => io.restore_without_bus_mutex(original).map(|()| true),
        Err(error) => Err(error),
    }
}

/// Writes 100 % with the same fallback as [`restore_even_if_bus_held`], when
/// `in_manual_mode` says the channel is known to be in manual mode: the
/// write without the mutex does not read the mode first, and the duty
/// register of a channel the BIOS has again must keep the value restored
/// into it.
fn full_duty_even_if_bus_held(
    io: &mut dyn FanChannel,
    in_manual_mode: bool,
) -> Result<bool, BusError> {
    match io.set_duty(MAX_DUTY) {
        Ok(()) => Ok(false),
        Err(error) if error.is_contended() && in_manual_mode => {
            io.full_duty_without_bus_mutex().map(|()| true)
        }
        Err(error) => Err(error),
    }
}

// ---------------------------------------------------------------------------
// One managed channel
// ---------------------------------------------------------------------------

struct ManagedChannel {
    plan: ChannelPlan,
    io: Box<dyn FanChannel>,
    phase: Phase,
    /// The saved BIOS registers while SysPilot holds the channel, or while a
    /// restore is pending. Set before the first write. Shared with the panic
    /// path, which restores from it without the controller.
    original: Original,
    faults: u32,
    good_readings: u32,
    /// Why the last release failed, while it is pending.
    release_error: Option<(FanStep, String)>,
    /// Whether the channel is known to be in manual mode: SysPilot took it
    /// and the write succeeded, or a read found it so. Only then may full
    /// duty be written without the bus mutex, because that write doesn't read
    /// the mode first and would otherwise land on the duty register of a
    /// channel the BIOS runs. A restore that failed, a contended attempt to
    /// take the channel and a failed read prove nothing and leave it as it was.
    known_manual: bool,
    /// Whether the channel may be in manual mode though no read says so: a
    /// recovery found a stored original, which says SysPilot may have taken
    /// the channel, and could not read its mode. A restore that went through
    /// clears it, as it clears `known_manual`. It lets a pending release be
    /// held at full duty ([`Self::hold_if_pending_in_manual_mode`]), whose
    /// write reads the mode first and is refused on a channel the BIOS runs,
    /// but not the write without the bus mutex, which only `known_manual`
    /// allows.
    maybe_manual: bool,
    /// Set when a restore wrote the saved registers back but the record could
    /// not be cleared: `Some(true)` when that restore went without the bus
    /// mutex. While it is set, a retry only clears the record: restoring
    /// again would write the duty and mode saved at takeover over a channel
    /// the BIOS already runs, once a tick for as long as the store keeps
    /// failing. Cleared when the record is gone, and when control is taken.
    registers_restored: Option<bool>,
    /// The problem a restore without the bus mutex reported, until the mutex is
    /// obtained again. The channel is back with the BIOS and may have no curve,
    /// so nothing else would ever replace the text.
    bus_note: Option<BusNote>,
    /// The panic path halted this channel's bus (a write came back as a
    /// [`halted_bus_error`]): the controller never takes the channel again in
    /// this session, and reads, saves and writes nothing for it once it has
    /// handed it back (rule 7). Never cleared. A session opened later in the
    /// same process opens a bus that starts halted ([`panic_path_has_run`]),
    /// so it meets the same refusal.
    halted: bool,
}

/// What [`ManagedChannel::bus_note`] remembers.
struct BusNote {
    /// The problem as it was reported.
    problem: FanProblem,
    /// [`FanChannel::bus_mutex_acquisitions`] when it was reported.
    acquisitions: u64,
}

/// `percent` rounded to a whole percent from 0 to 100.
fn whole_percent(percent: f64) -> u8 {
    // In range after the clamp, so the cast drops only the fraction.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped to 0..=100"
    )]
    let whole = percent.round().clamp(0.0, 100.0) as u8;
    whole
}

impl ManagedChannel {
    fn say(&self, out: &mut Vec<Event>, event: ChannelEvent) {
        out.push(Event { channel: self.plan.id.clone(), event });
    }

    fn problem(&self, out: &mut Vec<Event>, step: FanStep, error: impl fmt::Display) {
        let problem = FanProblem::StepFailed { step, error: error.to_string() };
        self.say(out, ChannelEvent::Problem { problem });
    }

    fn forget_progress(&mut self) {
        self.faults = 0;
        self.good_readings = 0;
        self.plan.follower.reset();
    }

    /// Whether the channel is, or may be, away from BIOS control.
    fn needs_release(&self) -> bool {
        self.original.get().is_some()
            || matches!(self.phase, Phase::Manual | Phase::FailSafe | Phase::ReleasePending)
    }

    /// Hands the channel back to the BIOS. A failure keeps the saved original
    /// and leaves the channel pending, to be retried.
    fn release(
        &mut self,
        store: &mut dyn OriginalStore,
        reason: ReleaseReason,
        out: &mut Vec<Event>,
    ) {
        let Some(original) = self.original.get() else {
            // Nothing was saved, so nothing was taken (a blocked channel was
            // never ours).
            if self.phase != Phase::Blocked {
                self.phase = Phase::Bios;
            }
            self.known_manual = false;
            self.maybe_manual = false;
            // The record is gone (the panic path cleared it): nothing is left
            // to retry.
            self.registers_restored = None;
            self.forget_progress();
            return;
        };
        // A restore that already went through is not repeated: it would write
        // the registers saved at takeover over a channel the BIOS runs now.
        let restore = match self.registers_restored {
            Some(without_bus_mutex) => Ok(without_bus_mutex),
            None => restore_even_if_bus_held(self.io.as_mut(), &original),
        };
        if let Ok(without_bus_mutex) = restore {
            // The registers are back with the BIOS, whatever happens to the
            // record next.
            self.known_manual = false;
            self.maybe_manual = false;
            self.registers_restored = Some(without_bus_mutex);
            self.original.mark_back_with_bios();
        }
        let restored = restore
            .map_err(|error| (FanStep::RestoringBios, error.to_string()))
            .and_then(|without_bus_mutex| {
                store
                    .clear(&self.plan.id)
                    .map(|()| without_bus_mutex)
                    .map_err(|error| (FanStep::ClearingStoredOriginal, error.to_string()))
            });
        match restored {
            Ok(without_bus_mutex) => {
                self.original.set(None);
                self.registers_restored = None;
                self.release_error = None;
                self.phase = Phase::Bios;
                self.say(out, ChannelEvent::Released { reason });
                self.bus_note = None;
                if without_bus_mutex {
                    // After `Released`, which clears a channel's problem.
                    let problem = FanProblem::HandedBackWithoutBus;
                    self.bus_note = Some(BusNote {
                        problem: problem.clone(),
                        acquisitions: self.io.bus_mutex_acquisitions(),
                    });
                    self.say(out, ChannelEvent::Problem { problem });
                }
            }
            Err((what, error)) => {
                self.phase = Phase::ReleasePending;
                self.problem(out, what, &error);
                self.release_error = Some((what, error));
            }
        }
        self.forget_progress();
    }

    /// [`Self::release`] for a channel that may have been halted. `Released`
    /// clears a channel's problem, so a halted channel that comes back with
    /// the BIOS here (a restore that kept failing, then went through on a
    /// retry, a stop or a suspend) says again that fan control stopped.
    fn release_keeping_halt(
        &mut self,
        store: &mut dyn OriginalStore,
        reason: ReleaseReason,
        out: &mut Vec<Event>,
    ) {
        self.release(store, reason, out);
        if self.halted && self.phase == Phase::Bios {
            self.say_halted(out);
        }
    }

    /// Sends the fan to 100 %. When even that write fails the BIOS gets the
    /// channel back, which is the next best thing.
    fn fail_safe(&mut self, store: &mut dyn OriginalStore, reason: String, out: &mut Vec<Event>) {
        match full_duty_even_if_bus_held(self.io.as_mut(), self.known_manual) {
            Ok(without_bus_mutex) => {
                self.phase = Phase::FailSafe;
                self.good_readings = 0;
                let problem = FanProblem::FullSpeed { reason, without_bus: without_bus_mutex };
                self.say(out, ChannelEvent::FailSafe { problem });
            }
            Err(error) if is_halted_bus_error(&error) => self.stop_after_halt(store, out),
            Err(error) => {
                self.problem(out, FanStep::WritingFullSpeed, error);
                self.release_and_hold(store, ReleaseReason::WriteFailed, out);
            }
        }
    }

    /// Holds a channel whose BIOS registers could not be written back at full
    /// duty, so that it is not left at the last duty of a curve nobody follows
    /// any more. The channel stays [`Phase::ReleasePending`] with its record.
    /// A write the channel refuses (it is not in manual mode, so the BIOS has
    /// it, or the bus is still held) says nothing more: the release's own
    /// problem is already reported.
    fn hold_at_full_duty(&mut self, out: &mut Vec<Event>) {
        // A restore that went through and failed to clear its record has
        // handed the channel back, which clears `known_manual`.
        if let Ok(without_bus_mutex) =
            full_duty_even_if_bus_held(self.io.as_mut(), self.known_manual)
        {
            let problem = FanProblem::HeldAtFullSpeed {
                cause: self.release_error.clone(),
                without_bus: without_bus_mutex,
            };
            self.say(out, ChannelEvent::FailSafe { problem });
        }
    }

    /// [`Self::hold_at_full_duty`] for a channel that a release just left
    /// [`Phase::ReleasePending`] while it is, or may be, in manual mode: one
    /// that is known to be (`known_manual`), or whose mode a recovery could not
    /// read while a stored original says SysPilot may have taken it
    /// (`maybe_manual`).
    ///
    /// A restore writes the saved duty first and the mode after, so one that
    /// fails on the mode write leaves the channel in manual mode at the duty
    /// the BIOS's automatic mode had left in that register: a value never
    /// checked against the channel's minimum, and 0 on a board whose fans
    /// stop. The same holds for every retry, which writes that duty again over
    /// the 100 % of the hold before it. So the hold follows every release and
    /// every retry that ends pending; a channel that is neither is left out,
    /// since the write would be refused on one the BIOS runs and would only
    /// wait for the bus.
    ///
    /// The stop paths hold once at the end of their own retry instead
    /// ([`FanController::stop`]): they have a time budget to keep. The drop
    /// that follows a final stop holds after its own restore, with the time
    /// of the stop's hold and that restore that wasn't spent.
    fn hold_if_pending_in_manual_mode(&mut self, out: &mut Vec<Event>) {
        if self.phase == Phase::ReleasePending && (self.known_manual || self.maybe_manual) {
            self.hold_at_full_duty(out);
        }
    }

    /// [`Self::release`] for a release that nothing else follows up: a write
    /// that failed in a tick, and a recovery. The channel is held at full duty
    /// if the release left it pending in manual mode
    /// ([`Self::hold_if_pending_in_manual_mode`]).
    fn release_and_hold(
        &mut self,
        store: &mut dyn OriginalStore,
        reason: ReleaseReason,
        out: &mut Vec<Event>,
    ) {
        self.release(store, reason, out);
        self.hold_if_pending_in_manual_mode(out);
    }

    /// [`Self::release_keeping_halt`], then the hold of
    /// [`Self::hold_if_pending_in_manual_mode`]: for a release of a channel
    /// that is already under way, so that it ends held if it ends pending.
    fn release_keeping_halt_and_hold(
        &mut self,
        store: &mut dyn OriginalStore,
        reason: ReleaseReason,
        out: &mut Vec<Event>,
    ) {
        self.release_keeping_halt(store, reason, out);
        self.hold_if_pending_in_manual_mode(out);
    }

    /// The retry of a pending release that a tick makes, on a running, a
    /// suspended or a stopped controller.
    fn retry_release(&mut self, store: &mut dyn OriginalStore, out: &mut Vec<Event>) {
        self.release_keeping_halt_and_hold(store, ReleaseReason::Retry, out);
    }

    /// A write came back as a [`halted_bus_error`]: the panic path has handed
    /// every channel of this bus to the BIOS. The channel is never taken
    /// again in this session (rule 7), so nothing is read, saved or written
    /// for it from the next tick on.
    ///
    /// What the panic path may not have finished is still done: the channel
    /// is handed back from the saved registers when there are some (a restore
    /// goes through a halted bus), and held at full duty when that fails
    /// (so does a write of full duty). The problem comes after `Released`,
    /// which clears a channel's problem, and is said once.
    fn stop_after_halt(&mut self, store: &mut dyn OriginalStore, out: &mut Vec<Event>) {
        let first = !self.halted;
        self.halted = true;
        self.release(store, ReleaseReason::WriteFailed, out);
        if self.phase == Phase::ReleasePending {
            self.hold_at_full_duty(out);
        }
        if first {
            self.say_halted(out);
        }
    }

    /// Tells that the channel stays with the BIOS until the service restarts.
    fn say_halted(&self, out: &mut Vec<Event>) {
        // Control of it is over until the service restarts. True of every
        // session, not only the one that was running: the hook marks the
        // process (`panic_path_has_run`) and a bus opened after it starts
        // halted.
        self.say(out, ChannelEvent::Problem { problem: FanProblem::Halted });
    }

    /// Saves the original, then takes manual control at the curve's duty.
    fn take_control(
        &mut self,
        store: &mut dyn OriginalStore,
        temperature: f64,
        out: &mut Vec<Event>,
    ) {
        let state = match self.io.read_state() {
            Ok(state) => state,
            Err(error) => return self.problem(out, FanStep::ReadingState, error),
        };
        let original = if state.manual {
            // A stored original is the real BIOS mode: the registers hold a
            // predecessor's manual mode, which must not be saved as one.
            match store.load(&self.plan.id) {
                Ok(Some(stored)) => stored,
                Ok(None) => {
                    // Manual mode that another tool (or a crashed predecessor
                    // whose record was lost) put there is never recorded, or
                    // every later release would "restore" it. Same rule as
                    // `recover`.
                    self.known_manual = true;
                    self.raise_to_minimum(state, out);
                    return self.block(state, out);
                }
                Err(error) => return self.problem(out, FanStep::ReadingStoredOriginal, error),
            }
        } else {
            // In an automatic mode the registers are what the BIOS runs now,
            // and a stored record may be from before a sleep: replace it.
            let read = match self.io.read_original() {
                Ok(read) => read,
                Err(error) => return self.problem(out, FanStep::ReadingOriginal, error),
            };
            if let Err(error) = store.save(&self.plan.id, &read) {
                return self.problem(out, FanStep::SavingOriginal, error);
            }
            read
        };
        let duty = match self.plan.follower.step(temperature, 0.0) {
            Ok(duty) => duty,
            Err(error) => return self.problem(out, FanStep::FollowingCurve, error),
        };
        // Kept before the write, so any path that fails or panics from here
        // can restore it.
        self.original.set(Some(original.clone()));
        // The channel is about to leave the BIOS again, so a restore that
        // went through earlier is no longer what the registers hold.
        self.registers_restored = None;
        match self.io.take_manual(duty) {
            Ok(()) if self.original.get().is_none() => {
                // The panic path restored this channel and cleared the record
                // while the write was under way, so the write landed on
                // registers the BIOS has again, with nothing left to hand them
                // back from: every later release would see no original and
                // write nothing. Hand them back from the copy kept here, and
                // never enter the manual phase, and never take the channel
                // again (rule 7).
                self.known_manual = true;
                self.original.set(Some(original));
                self.stop_after_halt(store, out);
            }
            Ok(()) => {
                self.phase = Phase::Manual;
                self.known_manual = true;
                // Taking control clears the problem on its own.
                self.bus_note = None;
                self.say(out, ChannelEvent::TookControl { duty });
            }
            Err(error) if is_halted_bus_error(&error) => {
                // Refused before any register was written, so the channel is as
                // it was and `known_manual` stays as it is.
                self.stop_after_halt(store, out);
            }
            Err(error) => {
                // A refusal for contention wrote nothing, so the channel is as
                // it was. Any other failure may have got as far as the mode
                // write, so the channel is held as manual from here on.
                if !error.is_contended() {
                    self.known_manual = true;
                }
                self.problem(out, FanStep::TakingControl, error);
                self.release_and_hold(store, ReleaseReason::WriteFailed, out);
            }
        }
    }

    fn follow_curve(
        &mut self,
        store: &mut dyn OriginalStore,
        temperature: f64,
        elapsed_seconds: f64,
        out: &mut Vec<Event>,
    ) {
        match self.plan.follower.step(temperature, elapsed_seconds) {
            Ok(duty) => match self.io.set_duty(duty) {
                Ok(()) => self.say(out, ChannelEvent::DutySet { duty }),
                Err(error) if is_halted_bus_error(&error) => self.stop_after_halt(store, out),
                Err(error) => {
                    self.problem(out, FanStep::SettingDuty, error);
                    self.release_and_hold(store, ReleaseReason::WriteFailed, out);
                }
            },
            // Elapsed time the engine refuses: no way to know what to do, so
            // cool.
            Err(error) => self.fail_safe(store, error.to_string(), out),
        }
    }

    /// Drops the note of a restore without the bus mutex once an attempt on the
    /// bus, this channel's or another's, has got the mutex: the other program
    /// has let go, so the note is out of date. Reads a counter and does no bus
    /// I/O.
    fn clear_bus_note_if_mutex_is_back(&mut self, out: &mut Vec<Event>) {
        let Some(note) = &self.bus_note else {
            return;
        };
        if self.io.bus_mutex_acquisitions() <= note.acquisitions {
            return;
        }
        if let Some(BusNote { problem, .. }) = self.bus_note.take() {
            self.say(out, ChannelEvent::ProblemCleared { problem });
        }
    }

    fn tick(
        &mut self,
        store: &mut dyn OriginalStore,
        policy: &FailSafePolicy,
        readings: &Readings,
        elapsed_seconds: f64,
        out: &mut Vec<Event>,
    ) {
        self.clear_bus_note_if_mutex_is_back(out);
        match self.phase {
            Phase::Blocked => return,
            Phase::ReleasePending => {
                // Nothing else until the BIOS has the channel back, and the
                // fan held at full duty until then.
                self.retry_release(store, out);
                return;
            }
            // The panic path handed it back: no read, no record, no write.
            Phase::Bios if self.halted => return,
            Phase::Bios | Phase::Manual | Phase::FailSafe => {}
        }
        if !self.plan.following {
            return;
        }
        // NaN is not a gap that can be trusted either.
        let reading = if elapsed_seconds.is_nan()
            || elapsed_seconds > policy.max_seconds_between_ticks
        {
            Err(format!(
                "(tick gap): expected at most {} s since the previous tick | received: {elapsed_seconds} s",
                policy.max_seconds_between_ticks
            ))
        } else {
            self.plan.source.resolve(readings).map_err(|fault| fault.to_string())
        };
        let temperature = match reading {
            Ok(temperature) => temperature,
            Err(reason) => {
                self.good_readings = 0;
                self.faults += 1;
                if self.phase == Phase::Manual && self.faults >= policy.faults_before_fail_safe {
                    self.fail_safe(store, reason, out);
                }
                return;
            }
        };
        self.faults = 0;
        self.good_readings = self.good_readings.saturating_add(1);
        match self.phase {
            Phase::Manual => self.follow_curve(store, temperature, elapsed_seconds, out),
            Phase::Bios if self.good_readings >= policy.good_readings_before_control => {
                self.plan.follower.reset();
                self.take_control(store, temperature, out);
            }
            Phase::FailSafe if self.good_readings >= policy.good_readings_before_control => {
                // Ramp down from where the fan is, at the channel's limit.
                self.plan.follower.restart_from(MAX_DUTY);
                self.phase = Phase::Manual;
                self.follow_curve(store, temperature, elapsed_seconds, out);
            }
            _ => {}
        }
    }

    /// Crash recovery of one channel.
    fn recover(&mut self, store: &mut dyn OriginalStore, out: &mut Vec<Event>) {
        let loaded = self.original.get().map(Some);
        let stored = match loaded.map_or_else(|| store.load(&self.plan.id), Ok) {
            Ok(stored) => stored,
            Err(error) => {
                self.problem(out, FanStep::ReadingStoredOriginal, error);
                None
            }
        };
        let state = match self.io.read_state() {
            Ok(state) => Some(state),
            Err(error) => {
                self.problem(out, FanStep::ReadingState, error);
                None
            }
        };
        // Whatever the original, a channel in manual mode never stays below
        // its minimum duty.
        if let Some(state) = state.filter(|state| state.manual) {
            self.known_manual = true;
            self.raise_to_minimum(state, out);
        }
        match (stored, state) {
            (Some(stored), state) => {
                self.original.set(Some(stored));
                // The record says SysPilot may have taken the channel, and a
                // read that failed can't say the BIOS has it, so a restore
                // that half-fails is held like one on a channel found manual.
                self.maybe_manual = state.is_none();
                self.release_and_hold(store, ReleaseReason::Recovery, out);
            }
            (None, Some(state)) if state.manual => self.block(state, out),
            (None, _) => {}
        }
    }

    /// Raises a channel found in manual mode below its minimum duty to it.
    fn raise_to_minimum(&mut self, state: ChannelState, out: &mut Vec<Event>) {
        let minimum = self.plan.minimum_duty();
        if state.duty_percent < minimum {
            match self.io.set_duty(minimum) {
                Ok(()) => {
                    // A duty write succeeds only in manual mode.
                    self.known_manual = true;
                    self.say(out, ChannelEvent::RaisedToMinimum { duty: minimum });
                }
                Err(error) => self.problem(out, FanStep::RaisingToMinimum, error),
            }
        }
    }

    /// Leaves a channel found in manual mode with no stored original alone,
    /// and never controls it: its registers are not the BIOS mode.
    fn block(&mut self, state: ChannelState, out: &mut Vec<Event>) {
        self.phase = Phase::Blocked;
        self.say(
            out,
            ChannelEvent::Blocked {
                problem: FanProblem::ManualWithoutOriginal {
                    duty_pct: whole_percent(state.duty_percent),
                },
            },
        );
    }
}

// ---------------------------------------------------------------------------
// The controller
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Running,
    Suspended,
    Stopped,
}

/// How long the service lets a worker that it asked to leave finish before it
/// kills the process (`EXIT_GRACE` in the service's worker module; the
/// service is a binary, so the number is repeated here). The final stop and the
/// drop that follows it must both end inside it, or a fan is left in manual
/// mode by the kill.
const SERVICE_EXIT_GRACE: Duration = Duration::from_secs(2);

/// What is left of [`SERVICE_EXIT_GRACE`] for the process to start and end.
const RELEASE_MARGIN: Duration = Duration::from_millis(250);

/// The longest one attempt waits for the bus another tool holds, per channel
/// that is still pending: the wait of the shared mutex.
const BUS_WAIT: Duration = crate::bus::locks::DEFAULT_WAIT;

/// The pause between two rounds of [`FanController::stop`]'s retry.
const RELEASE_RETRY_PAUSE: Duration = Duration::from_millis(50);

/// What the bounded release retry reads and waits on, so a test runs it
/// without sleeping. The controller starts no timer of its own: this is only
/// used inside a stop and a drop, which already block while they write.
trait ReleaseClock: Send {
    /// The current time.
    fn now(&self) -> Instant;

    /// Waits for `duration`.
    fn pause(&mut self, duration: Duration);
}

/// The wall clock.
struct SystemReleaseClock;

impl ReleaseClock for SystemReleaseClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn pause(&mut self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

/// Drives a set of fan channels and keeps them safe.
pub struct FanController {
    channels: Vec<ManagedChannel>,
    store: SharedStore,
    policy: FailSafePolicy,
    mode: Mode,
    panic: Arc<PanicRelease>,
    clock: Box<dyn ReleaseClock>,
    /// The time by which the tail of a final stop (its hold at full duty and
    /// the drop's restore) ends at worst, a bus wait per pending channel for
    /// each, as [`FanController::release_all_with_retry`] worked it out when
    /// its loop ended. The drop holds a channel only with the time of these two
    /// attempts that they didn't use, so the stop and the drop never end later
    /// than that worst case (decision 47). A tick clears it: the stop is over
    /// by then, and the drop works out a deadline of its own.
    drop_deadline: Option<Instant>,
}

impl FanController {
    /// A controller of `channels`. Every channel starts under BIOS control;
    /// call [`FanController::recover`] once before the first tick.
    pub fn new(
        policy: FailSafePolicy,
        store: Box<dyn OriginalStore>,
        channels: Vec<(ChannelPlan, Box<dyn FanChannel>)>,
    ) -> Result<Self, ControllerError> {
        policy.validate()?;
        let mut seen = BTreeSet::new();
        for (plan, _) in &channels {
            if !seen.insert(plan.id.clone()) {
                return Err(ControllerError {
                    expected: "each channel listed once".into(),
                    received: format!("`{}` twice", plan.id),
                });
            }
        }
        let store = SharedStore(Arc::new(Mutex::new(store)));
        let mut for_panic = Vec::new();
        let channels = channels
            .into_iter()
            .map(|(plan, io)| {
                let original = Original::default();
                for_panic.push(PanicChannel {
                    id: plan.id.clone(),
                    io: Mutex::new(io.duplicate()),
                    original: original.clone(),
                });
                ManagedChannel {
                    plan,
                    io,
                    phase: Phase::Bios,
                    original,
                    faults: 0,
                    good_readings: 0,
                    release_error: None,
                    known_manual: false,
                    maybe_manual: false,
                    registers_restored: None,
                    bus_note: None,
                    halted: false,
                }
            })
            .collect();
        let panic = Arc::new(PanicRelease { channels: for_panic, store: store.clone() });
        Ok(Self {
            channels,
            store,
            policy,
            mode: Mode::Running,
            panic,
            clock: Box::new(SystemReleaseClock),
            drop_deadline: None,
        })
    }

    /// Replaces the clock the bounded release retry uses, so a test does not
    /// sleep.
    #[cfg(test)]
    #[must_use]
    fn with_release_clock(mut self, clock: Box<dyn ReleaseClock>) -> Self {
        self.clock = clock;
        self
    }

    /// Hands [`FanController::recover`] the records already loaded from the
    /// store, by channel id, so that it doesn't depend on loading them again.
    #[must_use]
    pub(super) fn with_loaded_originals(
        self,
        mut originals: BTreeMap<String, ControlSnapshot>,
    ) -> Self {
        for channel in &self.channels {
            channel.original.set(originals.remove(&channel.plan.id));
        }
        self
    }

    /// The way back for a panic hook: restores every channel the controller
    /// holds without taking the controller's lock. See [`PanicRelease`].
    pub fn panic_release(&self) -> Arc<PanicRelease> {
        self.panic.clone()
    }

    /// Where a channel stands; `None` for an id the controller does not manage.
    pub fn phase(&self, channel: &str) -> Option<Phase> {
        self.channels.iter().find(|managed| managed.plan.id == channel).map(|managed| managed.phase)
    }

    /// Finds the channels the way a crashed predecessor may have left them and
    /// makes them safe: see rule 5 in the module documentation.
    pub fn recover(&mut self) -> Vec<Event> {
        let mut events = Vec::new();
        for channel in &mut self.channels {
            channel.recover(&mut self.store, &mut events);
        }
        events
    }

    /// One control step: `readings` is the sensor sample and `elapsed_seconds`
    /// the time since the previous tick. While suspended or after a stop it
    /// only retries a release that failed (see [`Phase::ReleasePending`]):
    /// a controller that let go of a channel half way must still hand it back.
    /// A retry that fails again is followed by a hold at full duty of a
    /// channel known to be, or that may be, in manual mode (one whose mode a
    /// recovery could not read), since a restore writes the saved duty before
    /// it writes the mode.
    pub fn tick(&mut self, readings: &Readings, elapsed_seconds: f64) -> Vec<Event> {
        let mut events = Vec::new();
        // A tick means the final stop ended some time ago: the drop that
        // comes after it has no stop's time to spend.
        self.drop_deadline = None;
        if self.mode != Mode::Running {
            for channel in &mut self.channels {
                if channel.phase == Phase::ReleasePending {
                    channel.retry_release(&mut self.store, &mut events);
                }
            }
            return events;
        }
        for channel in &mut self.channels {
            channel.tick(&mut self.store, &self.policy, readings, elapsed_seconds, &mut events);
        }
        events
    }

    fn release_all(&mut self, reason: ReleaseReason) -> Vec<Event> {
        let mut events = Vec::new();
        for channel in &mut self.channels {
            if channel.needs_release() {
                channel.release_keeping_halt(&mut self.store, reason, &mut events);
            }
        }
        events
    }

    /// [`FanController::release_all`] for a release that no retry loop follows
    /// and that no hold of its own comes after: a channel it leaves pending in
    /// manual mode is held at full duty at once, so a sleep doesn't start with
    /// the fan at the duty a half-failed restore left.
    fn release_all_and_hold(&mut self, reason: ReleaseReason) -> Vec<Event> {
        let mut events = Vec::new();
        for channel in &mut self.channels {
            if channel.needs_release() {
                channel.release_keeping_halt_and_hold(&mut self.store, reason, &mut events);
            }
        }
        events
    }

    /// One round of [`FanController::release_all_with_retry`]. It does not hold
    /// the channels that stay pending: the round that follows may still hand
    /// them back, and the loop holds once at its end, inside its time budget.
    fn retry_pending_releases(&mut self, events: &mut Vec<Event>) {
        for channel in &mut self.channels {
            if channel.phase == Phase::ReleasePending {
                channel.release_keeping_halt(&mut self.store, ReleaseReason::Retry, events);
            }
        }
    }

    fn pending_releases(&self) -> usize {
        self.channels.iter().filter(|channel| channel.phase == Phase::ReleasePending).count()
    }

    /// The most the stop's hold at full duty and the drop's restore can take
    /// together for the channels that are pending: one bus wait per channel
    /// for each of the two.
    fn tail_of_a_final_stop(&self) -> Duration {
        let pending = u32::try_from(self.pending_releases()).unwrap_or(u32::MAX);
        BUS_WAIT.saturating_mul(pending).saturating_mul(2)
    }

    /// Tries to hold each channel that is still pending at full duty, so it
    /// isn't left at the last duty of a curve nobody follows. One write per
    /// channel; each can wait out [`BUS_WAIT`].
    fn hold_pending_at_full_duty(&mut self, events: &mut Vec<Event>) {
        for channel in &mut self.channels {
            if channel.phase == Phase::ReleasePending {
                channel.hold_at_full_duty(events);
            }
        }
    }

    /// [`FanController::release_all`] with one attempt per channel and no
    /// waiting, then a try at full duty for a channel that did not come back.
    /// Both are bounded by the bus wait of each channel, so it is safe on a
    /// thread that has an answer to give within the next moments.
    fn release_all_once(&mut self, reason: ReleaseReason) -> Vec<Event> {
        let mut events = self.release_all(reason);
        self.hold_pending_at_full_duty(&mut events);
        events
    }

    /// [`FanController::release_all`] for the last release of a process: a
    /// channel whose release failed is retried, and one that is still not back
    /// with the BIOS is held at full duty. Both are best effort; a channel
    /// still [`Phase::ReleasePending`] afterwards keeps its record and is
    /// retried by every later [`FanController::tick`], by the next start's
    /// recovery and by drop.
    ///
    /// The retry has a budget, because the service kills the process
    /// [`SERVICE_EXIT_GRACE`] after it asks it to leave, and this runs before
    /// the drop, which tries once more. Every attempt can wait [`BUS_WAIT`] for
    /// each channel still pending, so a round starts only when its own worst
    /// case, the hold at full duty and the drop's attempt all still end before
    /// the grace less [`RELEASE_MARGIN`].
    ///
    /// The drop also holds a channel it leaves pending in manual mode, but not
    /// out of that budget: it may use only the time that the hold at full duty
    /// below and the drop's restore leave unspent of their worst case
    /// ([`FanController::drop_deadline`], set here), so the stop and the drop
    /// never end later than the worst case they had without that hold.
    fn release_all_with_retry(&mut self, reason: ReleaseReason) -> Vec<Event> {
        let start = self.clock.now();
        let mut events = self.release_all(reason);
        let end = start + SERVICE_EXIT_GRACE.saturating_sub(RELEASE_MARGIN);
        loop {
            let pending = u32::try_from(self.pending_releases()).unwrap_or(u32::MAX);
            if pending == 0 {
                break;
            }
            let attempt = BUS_WAIT.saturating_mul(pending);
            // This round, then the hold at full duty and the drop's attempt.
            let worst_end = self.clock.now() + RELEASE_RETRY_PAUSE + attempt.saturating_mul(3);
            if worst_end > end {
                break;
            }
            self.clock.pause(RELEASE_RETRY_PAUSE);
            self.retry_pending_releases(&mut events);
        }
        self.drop_deadline = Some(self.clock.now() + self.tail_of_a_final_stop());
        self.hold_pending_at_full_duty(&mut events);
        events
    }

    /// Holds each channel that is still pending in manual mode at full duty
    /// ([`ManagedChannel::hold_if_pending_in_manual_mode`]), one only if its
    /// write, which can wait [`BUS_WAIT`], still ends by `deadline`. No
    /// deadline holds them all.
    fn hold_pending_in_manual_mode_by(&mut self, deadline: Option<Instant>) -> Vec<Event> {
        let mut events = Vec::new();
        for channel in &mut self.channels {
            if deadline.is_none_or(|deadline| self.clock.now() + BUS_WAIT <= deadline) {
                channel.hold_if_pending_in_manual_mode(&mut events);
            }
        }
        events
    }

    /// Hands every channel back to the BIOS and stops controlling. A release
    /// that fails is retried within a budget taken from the service's two
    /// seconds, a round starting only if the hold at full duty and the drop's
    /// attempt still end before them, then the fan is held at full
    /// duty: the caller must check [`FanController::phase`] for
    /// [`Phase::ReleasePending`] and keep calling [`FanController::tick`] while
    /// it lasts. This is the last release of a process: it can take most of
    /// the time the service gives it to leave, so a caller with an answer to
    /// give uses [`FanController::stop_without_waiting`]. The drop that ends
    /// the process restores once more and holds a channel it can't hand back,
    /// if the time of the hold and that restore allows (decision 47).
    pub fn stop(&mut self) -> Vec<Event> {
        self.mode = Mode::Stopped;
        self.release_all_with_retry(ReleaseReason::Stop)
    }

    /// [`FanController::stop`] for a caller that must answer soon (a plan
    /// change is followed by a sample the service waits for): one attempt per
    /// channel, then a try to hold a channel that did not come back at full
    /// duty, and no waiting in between. A channel still
    /// [`Phase::ReleasePending`] is retried by every later
    /// [`FanController::tick`].
    pub fn stop_without_waiting(&mut self) -> Vec<Event> {
        self.mode = Mode::Stopped;
        self.release_all_once(ReleaseReason::Stop)
    }

    /// [`FanController::stop`] for a machine that is about to shut down.
    pub fn prepare_shutdown(&mut self) -> Vec<Event> {
        self.mode = Mode::Stopped;
        self.release_all_with_retry(ReleaseReason::Shutdown)
    }

    /// Hands every channel back to the BIOS for a sleep. A channel whose
    /// restore fails while it is in manual mode is held at full duty, and each
    /// tick retries the restore. Apart from that, ticks do nothing until
    /// [`FanController::resume`].
    pub fn suspend(&mut self) -> Vec<Event> {
        if self.mode == Mode::Running {
            self.mode = Mode::Suspended;
        }
        let events = self.release_all_and_hold(ReleaseReason::Suspend);
        // After the release, which may itself go around a held mutex: the
        // time until the resume says nothing about the mutex after it.
        for channel in &mut self.channels {
            channel.io.forget_bus_contention();
        }
        events
    }

    /// Ends a suspend. Control is retaken tick by tick, only once the
    /// sensors have read correctly for
    /// [`FailSafePolicy::good_readings_before_control`] ticks in a row.
    pub fn resume(&mut self) {
        if self.mode == Mode::Suspended {
            self.mode = Mode::Running;
            for channel in &mut self.channels {
                channel.forget_progress();
                channel.io.forget_bus_contention();
            }
        }
    }
}

impl Drop for FanController {
    fn drop(&mut self) {
        // After a stop that left a channel pending this is one more attempt;
        // after a clean stop no channel `needs_release`, so it writes nothing.
        let deadline = self.drop_deadline.take();
        self.release_all(ReleaseReason::Dropped);
        // It ends the process, so nothing retries after it: a channel it
        // leaves pending in manual mode is held at full duty, because its
        // restore writes the saved duty over the hold the stop made. After a
        // final stop that wait is not in the stop's budget, so the hold only
        // goes ahead with the time the stop's hold and this restore left
        // unspent; with no stop before it (a controller dropped while it ran),
        // nothing else spends the time and it holds without a limit.
        self.hold_pending_in_manual_mode_by(deadline);
    }
}

// ---------------------------------------------------------------------------
// Panic path
// ---------------------------------------------------------------------------

/// How long the panic path waits for any lock or bus another thread is
/// using. Short: the process is going down.
const PANIC_LOCK_WAIT: Duration = Duration::from_millis(250);

/// One channel as the panic path sees it: its own handle on the output and
/// the saved registers it shares with the controller.
struct PanicChannel {
    id: String,
    /// Locked only by the panic path, which can run on two threads at once
    /// when two threads panic.
    io: Mutex<Box<dyn FanChannel>>,
    original: Original,
}

/// Hands every channel of one controller back to the BIOS from a panic hook,
/// **without going through the controller**.
///
/// A panic during `tick`, `suspend` or `stop` runs the hook on the same
/// thread, in the middle of the step: the controller is borrowed and a
/// register may be half written (with `panic = "abort"` the hook is all that
/// runs). A hook that reached the controller through a lock would wait on
/// the very lock the step holds across its register I/O, give up and leave
/// the channel in manual mode. So the hook gets what it needs from
/// the controller beforehand, in three pieces that each sit behind their own
/// lock, held only for an instant and never across register I/O: the
/// channel's saved registers (`Original`, copied or replaced), the
/// channel's own duplicate handle on the bus ([`FanChannel::duplicate`]) and
/// the store (`SharedStore`, locked per call). The controller writes the
/// saved registers before its first write to a channel, so whatever step
/// panicked, a channel that may be away from the BIOS has its registers
/// here.
///
/// Every wait is bounded by `PANIC_LOCK_WAIT`: a hook that blocks forever
/// would keep the process alive with the fans in manual mode, which is worse
/// than giving up. The one thing it cannot do is restore while the panicking
/// thread itself is inside a bus transaction (the bus lock is held by the
/// thread that is now running the hook); the saved registers stay in the
/// store then and the next start restores them.
///
/// The hook also halts the bus of each channel it restores
/// ([`FanChannel::halt_bus`]) before it writes, so a controller thread that
/// was about to take the channel cannot write after the restore (rule 7).
pub struct PanicRelease {
    channels: Vec<PanicChannel>,
    store: SharedStore,
}

impl PanicRelease {
    /// Restores every channel that has saved registers and clears its
    /// record. Returns whether every such channel was restored. Never
    /// panics: a failure leaves the record for the next start.
    pub fn release(&self) -> bool {
        self.release_within(PANIC_LOCK_WAIT)
    }

    fn release_within(&self, wait: Duration) -> bool {
        let deadline = Instant::now() + wait;
        let mut every_channel_restored = true;
        for channel in &self.channels {
            let original = channel.original.get();
            // Every channel's bus is halted, also one with nothing saved: a
            // controller that has not taken it yet must not do so after this
            // (rule 7). Before the restore, so no write of a controller thread
            // can follow it. The restore itself is still allowed.
            let halted = locked_before(&channel.io, deadline).map(|mut io| {
                io.halt_bus();
                io
            });
            // Nothing saved means nothing taken, or already handed back.
            let Some(original) = original else { continue };
            let restored = channel.original.is_back_with_bios()
                || halted
                    .is_some_and(|mut io| restore_even_if_bus_held(io.as_mut(), &original).is_ok());
            if restored {
                channel.original.set(None);
                // Best effort: the next start clears a record left behind
                // without writing it, since the mode reads automatic.
                self.store.clear_before(&channel.id, deadline);
            } else {
                every_channel_restored = false;
            }
        }
        every_channel_restored
    }
}

/// The release the process-wide panic hook runs: that of the session that is
/// live now, or none. The slot is the only thing that holds a session's
/// [`PanicRelease`] (and so its bus handle) besides the session itself, so
/// replacing or clearing it is what lets a finished session's PawnIO handle
/// go.
static PANIC_SLOT: Mutex<Option<Arc<PanicRelease>>> = Mutex::new(None);

/// Makes `release` the one the panic hook runs, replacing (and dropping)
/// the previous one, and installs the hook the first time. There is one
/// hook per process however many sessions come and go: the hook reads the
/// slot when a panic happens, so it never holds a session itself.
/// In release builds (`panic = "abort"`) the hook is the only thing that
/// runs on a panic.
pub fn install_panic_release(release: Arc<PanicRelease>) {
    set_panic_slot(Some(release));
    static HOOK: Once = Once::new();
    HOOK.call_once(install_panic_hook);
}

/// Empties the slot if it still holds `release`: the session it belongs to
/// ended. A newer session's release stays.
pub fn remove_panic_release(release: &Arc<PanicRelease>) {
    let mut slot = locked(&PANIC_SLOT);
    if slot.as_ref().is_some_and(|installed| Arc::ptr_eq(installed, release)) {
        let removed = slot.take();
        // Dropped after the lock is free: dropping a release closes a bus.
        drop(slot);
        drop(removed);
    }
}

fn set_panic_slot(release: Option<Arc<PanicRelease>>) {
    let replaced = std::mem::replace(&mut *locked(&PANIC_SLOT), release);
    drop(replaced);
}

/// Set by the panic hook once it has run a session's release, and never
/// cleared: the process takes no fan again after that (decision 38). A session
/// opened later builds its bus already halted ([`panic_path_has_run`]), so a
/// plan change in a worker that survived the panic cannot take a channel back
/// from the BIOS. Only an unwinding build reaches that; with
/// `panic = "abort"` (the release profile) the process ends right after the
/// hook.
static PANIC_PATH_RAN: AtomicBool = AtomicBool::new(false);

/// Whether the panic hook has handed this process's fans back. Read when a
/// fan bus is opened.
pub(crate) fn panic_path_has_run() -> bool {
    // In a test build the flag is one test's own: a thread that does not hold
    // the serial guard sees it clear, so a test running beside the one that
    // set it opens its buses as in production before any panic.
    #[cfg(test)]
    if !HOLDS_PANIC_HOOK_SERIAL.get() {
        return false;
    }
    PANIC_PATH_RAN.load(Ordering::SeqCst)
}

#[cfg(test)]
thread_local! {
    /// Whether this thread holds [`PanicHookTestGuard`], and so may see the
    /// process-wide flag.
    static HOLDS_PANIC_HOOK_SERIAL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Whether a panic on this thread is one a test means the hook to handle.
    static PANIC_HOOK_APPLIES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// What a test that runs the hook holds: the lock that keeps one test's hook
/// from restoring another test's fans, and, when it ends, the clearing of the
/// process-wide flag the hook sets, which no code outside a test clears.
#[cfg(test)]
pub(crate) struct PanicHookTestGuard {
    _serial: MutexGuard<'static, ()>,
}

#[cfg(test)]
impl Drop for PanicHookTestGuard {
    fn drop(&mut self) {
        PANIC_PATH_RAN.store(false, Ordering::SeqCst);
        HOLDS_PANIC_HOOK_SERIAL.set(false);
    }
}

/// Tests that touch the process-wide slot or deliberately panic on a thread
/// (which runs the process-wide hook) hold this, so that one test's hook
/// never restores another test's fans.
#[cfg(test)]
pub(crate) fn serialize_panic_hook_tests() -> PanicHookTestGuard {
    static SERIAL: Mutex<()> = Mutex::new(());
    let guard = locked(&SERIAL);
    PANIC_PATH_RAN.store(false, Ordering::SeqCst);
    HOLDS_PANIC_HOOK_SERIAL.set(true);
    PanicHookTestGuard { _serial: guard }
}

/// Spawns a thread whose panic the process-wide hook handles. In a test build
/// the hook ignores a panic on any other thread (a `should_panic` test or a
/// failed assertion elsewhere), so it cannot restore the fans of the test that
/// holds the slot. The caller holds [`serialize_panic_hook_tests`].
#[cfg(test)]
pub(crate) fn spawn_with_panic_hook<T: Send + 'static>(
    body: impl FnOnce() -> T + Send + 'static,
) -> std::thread::JoinHandle<T> {
    std::thread::spawn(move || {
        PANIC_HOOK_APPLIES.set(true);
        body()
    })
}

/// Wraps the current panic hook with one that runs the slot's release first.
fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        #[cfg(test)]
        if !PANIC_HOOK_APPLIES.get() {
            previous(info);
            return;
        }
        // Bounded like everything else on this path: the slot lock is only
        // held for a swap, but a hook must never be the thing that hangs.
        let installed = locked_before(&PANIC_SLOT, Instant::now() + PANIC_LOCK_WAIT)
            .and_then(|slot| slot.clone());
        if let Some(release) = installed {
            // Before the release, so a session opened from now on is halted
            // however the release goes.
            PANIC_PATH_RAN.store(true, Ordering::SeqCst);
            release.release();
        }
        previous(info);
    }));
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::mem::ManuallyDrop;

    use super::*;
    use crate::bus::BusKind;
    use crate::chips::nct67xx::Chip;
    use crate::fan::board::BoardCatalog;
    use crate::fan::curve::{CurvePoint, SourceFault};
    use crate::fan::store::Scratch;

    // -- Fakes ----------------------------------------------------------

    /// Everything the fakes do, in order, so a test can assert what happened
    /// before what.
    #[derive(Clone, Default)]
    struct EventLog(Arc<Mutex<Vec<String>>>);

    impl EventLog {
        fn push(&self, entry: impl Into<String>) {
            self.0.lock().unwrap().push(entry.into());
        }

        fn entries(&self) -> Vec<String> {
            self.0.lock().unwrap().clone()
        }

        fn clear(&self) {
            self.0.lock().unwrap().clear();
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    enum FanOperation {
        ReadOriginal,
        ReadState,
        TakeManual,
        SetDuty,
        Restore,
        /// A restore whose last write, the mode, fails after the duty before
        /// it went through: the channel stays in manual mode at the saved
        /// duty, as on the chip.
        RestoreModeWrite,
        RestoreWithoutBusMutex,
        FullDutyWithoutBusMutex,
    }

    impl FanOperation {
        /// The two writes that may go without the bus mutex.
        fn is_without_bus_mutex(self) -> bool {
            matches!(self, Self::RestoreWithoutBusMutex | Self::FullDutyWithoutBusMutex)
        }
    }

    /// The mode and duty registers of one fake output.
    struct FakeRegisters {
        mode: u8,
        duty: u8,
        /// Another program holds the bus mutex: every operation reports
        /// contention, except a write without the mutex while
        /// `bypass_allowed`, which stands for the real bus having seen the
        /// mutex held long enough (that rule is tested on the real bus, in
        /// `nct677x.rs`).
        bus_held: bool,
        bypass_allowed: bool,
        /// Operations that report contention while the rest of the bus works,
        /// as a program that holds the mutex only now and then.
        contended: BTreeSet<FanOperation>,
        failing: BTreeSet<FanOperation>,
        /// Operations that fail this many more times, then work.
        failures_left: BTreeMap<FanOperation, u32>,
        /// The duty (percent) after every change while in manual mode.
        manual_duties: Vec<f64>,
        /// How often the controller asked the channel to forget how long the
        /// bus mutex has been held.
        contention_forgotten: u32,
        /// Operations that got the bus mutex, which is the count the real
        /// bus keeps for all its channels.
        acquisitions: u64,
        /// The panic path halted the bus: every write but a restore is
        /// refused from then on, as on the real bus. (Per output here; the
        /// real bus halts all its outputs.)
        halted: bool,
        /// A restore went through since the bus was halted: a write of full
        /// duty is refused too then, as on the real bus.
        handed_back: bool,
        /// A test that checks the controller without this guard.
        halt_ignored: bool,
    }

    /// What a test runs at a chosen point of a channel's takeover, once.
    type Interleaving = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;

    const MODE_REGISTER: u16 = 0x102;
    const DUTY_REGISTER: u16 = 0x109;
    /// What the BIOS left: SmartFan IV with a tolerance of 5, duty 0x66.
    const BIOS_MODE: u8 = 0x45;
    const BIOS_DUTY: u8 = 0x66;

    /// A named fake of one fan output: a mode register and a duty register
    /// that behave like the NCT6775 family's (high nibble 0 is manual).
    #[derive(Clone)]
    struct FakeFanChannel {
        id: String,
        registers: Arc<Mutex<FakeRegisters>>,
        log: EventLog,
        /// When set, an operation that fails spends this long on the clock,
        /// as an attempt that waited for a bus another tool holds. Shared by
        /// the duplicates the controller keeps.
        bus_wait: Arc<Mutex<Option<(ManualReleaseClock, Duration)>>>,
        /// How long a mode read waits for the bus before it succeeds.
        slow_read: Arc<Mutex<Option<(ManualReleaseClock, Duration)>>>,
        /// Runs once, when a takeover asks for the bus and has not written
        /// yet: the moment another thread's panic hook can run to its end
        /// before the control thread gets the bus lock. Shared by the
        /// duplicates.
        before_takeover_write: Interleaving,
    }

    impl FakeFanChannel {
        fn new(id: &str, log: &EventLog) -> Self {
            Self {
                id: id.to_owned(),
                registers: Arc::new(Mutex::new(FakeRegisters {
                    mode: BIOS_MODE,
                    duty: BIOS_DUTY,
                    bus_held: false,
                    bypass_allowed: false,
                    contended: BTreeSet::new(),
                    failing: BTreeSet::new(),
                    failures_left: BTreeMap::new(),
                    manual_duties: Vec::new(),
                    contention_forgotten: 0,
                    acquisitions: 0,
                    halted: false,
                    handed_back: false,
                    halt_ignored: false,
                })),
                log: log.clone(),
                bus_wait: Arc::default(),
                slow_read: Arc::default(),
                before_takeover_write: Arc::default(),
            }
        }

        /// Runs `interleaved` once, in the next takeover, when it asks for the
        /// bus and before it writes.
        fn interleave_before_the_takeover_write(
            &self,
            interleaved: impl FnOnce() + Send + 'static,
        ) {
            *locked(&self.before_takeover_write) = Some(Box::new(interleaved));
        }

        /// A bus that lets a write through after the panic path halted it, as
        /// a channel implementation without that guard would: what is left to
        /// stop the takeover is the controller's own check.
        fn let_writes_through_a_halted_bus(&self) {
            locked(&self.registers).halt_ignored = true;
        }

        /// A failing operation takes `wait` of `clock`, as the real bus wait.
        fn wait_on_the_bus_when_failing(&self, clock: &ManualReleaseClock, wait: Duration) {
            *locked(&self.bus_wait) = Some((clock.clone(), wait));
        }

        fn registers(&self) -> (u8, u8) {
            let registers = self.registers.lock().unwrap();
            (registers.mode, registers.duty)
        }

        /// The duty in percent as the chip would report it.
        fn duty_percent(&self) -> f64 {
            f64::from(self.registers().1) / 2.55
        }

        fn is_manual(&self) -> bool {
            self.registers().0 & 0xF0 == 0
        }

        fn make_fail(&self, operation: FanOperation) {
            self.registers.lock().unwrap().failing.insert(operation);
        }

        fn make_work(&self, operation: FanOperation) {
            self.registers.lock().unwrap().failing.remove(&operation);
        }

        /// What a BIOS that programs the chip again at the start of a boot
        /// leaves in the two registers.
        fn bios_programs(&self, mode: u8, duty: u8) {
            let mut registers = self.registers.lock().unwrap();
            registers.mode = mode;
            registers.duty = duty;
        }

        /// A crashed predecessor's state: manual mode at `percent`.
        fn leave_manual_at(&self, percent: f64) {
            let mut registers = self.registers.lock().unwrap();
            registers.mode &= 0x0F;
            registers.duty = (percent * 2.55).round() as u8;
        }

        fn manual_duties(&self) -> Vec<f64> {
            self.registers.lock().unwrap().manual_duties.clone()
        }

        /// Makes the next `times` calls of `operation` fail, then work.
        fn make_fail_times(&self, operation: FanOperation, times: u32) {
            self.registers.lock().unwrap().failures_left.insert(operation, times);
        }

        /// Another program holds the bus mutex from now on. `bypass_allowed`
        /// says whether it has held it long enough for the two writes
        /// without the mutex.
        fn hold_the_bus(&self, bypass_allowed: bool) {
            let mut registers = locked(&self.registers);
            registers.bus_held = true;
            registers.bypass_allowed = bypass_allowed;
        }

        fn release_the_bus(&self) {
            locked(&self.registers).bus_held = false;
        }

        /// `operation` reports contention from now on; the others work.
        fn make_contended(&self, operation: FanOperation) {
            locked(&self.registers).contended.insert(operation);
        }

        /// The bus has seen the mutex held long enough for the two writes
        /// without it.
        fn allow_the_bypass(&self) {
            locked(&self.registers).bypass_allowed = true;
        }

        /// Another channel on the same bus gets the mutex, as the real bus
        /// shares it between channels.
        fn another_channel_gets_the_mutex(&self) {
            locked(&self.registers).acquisitions += 1;
        }

        fn contention_forgotten(&self) -> u32 {
            locked(&self.registers).contention_forgotten
        }

        fn check(&self, operation: FanOperation) -> Result<(), BusError> {
            let contended = {
                let registers = locked(&self.registers);
                (registers.bus_held || registers.contended.contains(&operation))
                    && !(operation.is_without_bus_mutex() && registers.bypass_allowed)
            };
            if contended {
                if let Some((clock, wait)) = locked(&self.bus_wait).as_ref() {
                    clock.spend(*wait);
                }
                return Err(BusError::Contended(BusKind::Isa));
            }
            let fails = {
                let mut registers = locked(&self.registers);
                if !operation.is_without_bus_mutex() {
                    registers.acquisitions += 1;
                }
                let counted = registers.failures_left.get_mut(&operation).is_some_and(|left| {
                    let failing = *left > 0;
                    *left = left.saturating_sub(1);
                    failing
                });
                counted || registers.failing.contains(&operation)
            };
            if fails {
                if let Some((clock, wait)) = locked(&self.bus_wait).as_ref() {
                    clock.spend(*wait);
                }
                return Err(BusError::rejected(
                    format!("fake channel {}", self.id),
                    "the operation to work",
                    format!("an injected {operation:?} failure"),
                ));
            }
            Ok(())
        }

        /// What a halted bus does to a write: refuses it, except a write of
        /// full duty to a channel no restore has handed back.
        fn check_halt(&self, operation: FanOperation, full_duty: bool) -> Result<(), BusError> {
            let registers = locked(&self.registers);
            let refused = registers.halted
                && !registers.halt_ignored
                && !(full_duty && !registers.handed_back);
            if refused {
                return Err(halted_bus_error(
                    format!("fake channel {}", self.id),
                    format!("{operation:?} after the panic path handed the fans back"),
                ));
            }
            Ok(())
        }

        /// Writes the registers of `original` in the order it lists them, as a
        /// restore does. A record that does not end with the mode register is
        /// refused before any write: the mode is what hands the output back, so
        /// it must come last (the duty goes while the channel is still manual).
        fn write_record(&self, original: &ControlSnapshot) -> Result<(), BusError> {
            if original.registers.last().map(|&(address, _)| address) != Some(MODE_REGISTER) {
                return Err(BusError::rejected(
                    format!("fake channel {}", self.id),
                    format!("a record that ends with the mode register {MODE_REGISTER:#06x}"),
                    format!("{:?}", original.registers),
                ));
            }
            let mut registers = locked(&self.registers);
            for &(address, value) in &original.registers {
                match address {
                    MODE_REGISTER => registers.mode = value,
                    DUTY_REGISTER => registers.duty = value,
                    other => {
                        panic!("(fake channel): expected a known register | received: {other:#x}")
                    }
                }
            }
            if registers.halted {
                registers.handed_back = true;
            }
            Ok(())
        }

        /// The writes of a restore that come before the mode register's: what
        /// a restore leaves behind when the mode write fails.
        fn write_all_but_the_mode(&self, original: &ControlSnapshot) {
            let mut registers = locked(&self.registers);
            for &(address, value) in &original.registers {
                if address == DUTY_REGISTER {
                    registers.duty = value;
                }
            }
        }

        fn write_duty(&self, percent: f64) {
            let mut registers = self.registers.lock().unwrap();
            registers.duty = (percent * 2.55).round() as u8;
            let manual = registers.mode & 0xF0 == 0;
            let duty = f64::from(registers.duty) / 2.55;
            if manual {
                registers.manual_duties.push(duty);
            }
        }
    }

    impl FanChannel for FakeFanChannel {
        fn read_original(&mut self) -> Result<ControlSnapshot, BusError> {
            self.log.push(format!("{}: read_original", self.id));
            self.check(FanOperation::ReadOriginal)?;
            let (mode, duty) = self.registers();
            // In restore order, as the real chip reads it: the duty, then the
            // mode that hands the output back.
            Ok(ControlSnapshot { registers: vec![(DUTY_REGISTER, duty), (MODE_REGISTER, mode)] })
        }

        fn read_state(&mut self) -> Result<ChannelState, BusError> {
            self.check(FanOperation::ReadState)?;
            if let Some((clock, wait)) = locked(&self.slow_read).as_ref() {
                clock.spend(*wait);
            }
            Ok(ChannelState { manual: self.is_manual(), duty_percent: self.duty_percent() })
        }

        fn take_manual(&mut self, duty_percent: f64) -> Result<(), BusError> {
            self.log.push(format!("{}: take_manual({duty_percent:.0})", self.id));
            // The control thread has asked for the bus and not got it yet:
            // another thread's panic hook can run to its end right here.
            let interleaved = locked(&self.before_takeover_write).take();
            if let Some(interleaved) = interleaved {
                interleaved();
            }
            self.check(FanOperation::TakeManual)?;
            self.check_halt(FanOperation::TakeManual, false)?;
            // The duty first, then the mode: as the real write path does.
            let mut registers = locked(&self.registers);
            registers.duty = (duty_percent * 2.55).round() as u8;
            registers.mode &= 0x0F;
            let duty = f64::from(registers.duty) / 2.55;
            registers.manual_duties.push(duty);
            Ok(())
        }

        fn set_duty(&mut self, duty_percent: f64) -> Result<(), BusError> {
            self.log.push(format!("{}: set_duty({duty_percent:.0})", self.id));
            self.check(FanOperation::SetDuty)?;
            // Before the mode, as on the real bus.
            self.check_halt(FanOperation::SetDuty, (duty_percent * 2.55).round() as u8 == 255)?;
            if !self.is_manual() {
                return Err(BusError::rejected(
                    format!("fake channel {}", self.id),
                    "manual mode before a duty write",
                    format!("mode {:#04x}", self.registers().0),
                ));
            }
            self.write_duty(duty_percent);
            Ok(())
        }

        fn restore(&mut self, original: &ControlSnapshot) -> Result<(), BusError> {
            self.log.push(format!("{}: restore", self.id));
            self.check(FanOperation::Restore)?;
            let readable = !locked(&self.registers).failing.contains(&FanOperation::ReadState);
            if readable && !self.is_manual() {
                return Ok(());
            }
            if locked(&self.registers).failing.contains(&FanOperation::RestoreModeWrite) {
                self.write_all_but_the_mode(original);
                return Err(BusError::rejected(
                    format!("fake channel {}", self.id),
                    "the mode register to be written",
                    format!("an injected {:?} failure", FanOperation::RestoreModeWrite),
                ));
            }
            self.write_record(original)
        }

        fn restore_without_bus_mutex(
            &mut self,
            original: &ControlSnapshot,
        ) -> Result<(), BusError> {
            self.log.push(format!("{}: restore_without_bus_mutex", self.id));
            self.check(FanOperation::RestoreWithoutBusMutex)?;
            self.write_record(original)
        }

        fn full_duty_without_bus_mutex(&mut self) -> Result<(), BusError> {
            self.log.push(format!("{}: full_duty_without_bus_mutex", self.id));
            self.check(FanOperation::FullDutyWithoutBusMutex)?;
            self.check_halt(FanOperation::FullDutyWithoutBusMutex, true)?;
            // As the real write: no look at the mode first.
            self.write_duty(100.0);
            Ok(())
        }

        fn forget_bus_contention(&mut self) {
            let mut registers = locked(&self.registers);
            registers.contention_forgotten += 1;
            // As on the real bus: with the time the mutex has been held
            // forgotten, a write around it is not allowed until it has been
            // held long enough again.
            registers.bypass_allowed = false;
        }

        fn bus_mutex_acquisitions(&self) -> u64 {
            locked(&self.registers).acquisitions
        }

        fn duplicate(&self) -> Box<dyn FanChannel> {
            Box::new(self.clone())
        }

        fn halt_bus(&mut self) {
            self.log.push(format!("{}: halt_bus", self.id));
            locked(&self.registers).halted = true;
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    enum StoreOperation {
        Load,
        Save,
        Clear,
    }

    #[derive(Default)]
    struct StoreRecords {
        records: BTreeMap<String, ControlSnapshot>,
        failing: BTreeSet<StoreOperation>,
    }

    /// A named fake of the original store; clones share the records, which is
    /// how a "restarted" controller finds what its predecessor saved.
    #[derive(Clone)]
    struct FakeOriginalStore {
        state: Arc<Mutex<StoreRecords>>,
        log: EventLog,
    }

    impl FakeOriginalStore {
        fn new(log: &EventLog) -> Self {
            Self { state: Arc::default(), log: log.clone() }
        }

        fn record(&self, channel: &str) -> Option<ControlSnapshot> {
            self.state.lock().unwrap().records.get(channel).cloned()
        }

        fn make_fail(&self, operation: StoreOperation) {
            self.state.lock().unwrap().failing.insert(operation);
        }

        fn make_work(&self, operation: StoreOperation) {
            self.state.lock().unwrap().failing.remove(&operation);
        }

        fn check(&self, operation: StoreOperation) -> Result<(), StoreError> {
            if locked(&self.state).failing.contains(&operation) {
                return Err(StoreError(format!("an injected {operation:?} failure")));
            }
            Ok(())
        }
    }

    impl OriginalStore for FakeOriginalStore {
        fn load(&mut self, channel: &str) -> Result<Option<ControlSnapshot>, StoreError> {
            self.check(StoreOperation::Load)?;
            Ok(self.record(channel))
        }

        fn save(&mut self, channel: &str, original: &ControlSnapshot) -> Result<(), StoreError> {
            self.log.push(format!("store.save {channel}"));
            self.check(StoreOperation::Save)?;
            locked(&self.state).records.insert(channel.to_owned(), original.clone());
            Ok(())
        }

        fn clear(&mut self, channel: &str) -> Result<(), StoreError> {
            self.log.push(format!("store.clear {channel}"));
            self.check(StoreOperation::Clear)?;
            locked(&self.state).records.remove(channel);
            Ok(())
        }

        fn channels(&mut self) -> Result<Vec<String>, StoreError> {
            self.check(StoreOperation::Load)?;
            Ok(locked(&self.state).records.keys().cloned().collect())
        }
    }

    // -- Rig ------------------------------------------------------------

    /// A validated board with three outputs: pwm1 and pwm2 with minimum duty
    /// 20 and 30, pwm3 that may stop.
    const BOARD: &str = r#"
[[board]]
manufacturer = "ACME"
product = "TEST BOARD"
chip = "NCT6779D"
validated = true
validated-by = "A. Tester"
validated-on = "2026-12-01"

[[board.channel]]
pwm = 1
label = "CPU fan"
min-duty = 20
may-stop = false

[[board.channel]]
pwm = 2
label = "Case fan"
min-duty = 30
may-stop = false

[[board.channel]]
pwm = 3
label = "Rear fan"
min-duty = 0
may-stop = true
"#;

    /// Duty follows the temperature from 30 to 60 °C, 100 % at 80 °C.
    fn curve() -> Curve {
        let point = |temperature, duty| CurvePoint { temperature, duty };
        Curve::new(vec![point(20.0, 0.0), point(30.0, 30.0), point(60.0, 60.0), point(80.0, 100.0)])
            .unwrap()
    }

    const NO_RAMP: Tuning =
        Tuning { hysteresis: 0.0, max_rise_per_second: None, max_fall_per_second: None };

    /// A named fake of [`ReleaseClock`]: time moves only when the controller
    /// pauses or a channel spends time waiting for the bus, so a retry window
    /// of more than a second costs a test nothing. Clones share the time.
    #[derive(Clone)]
    struct ManualReleaseClock {
        start: Instant,
        pauses: Arc<Mutex<Vec<Duration>>>,
        /// Time spent in attempts that waited for a bus another tool holds.
        spent: Arc<Mutex<Duration>>,
    }

    impl Default for ManualReleaseClock {
        fn default() -> Self {
            Self { start: Instant::now(), pauses: Arc::default(), spent: Arc::default() }
        }
    }

    impl ManualReleaseClock {
        /// How long the controller waited in all.
        fn waited(&self) -> Duration {
            locked(&self.pauses).iter().sum()
        }

        fn pause_count(&self) -> usize {
            locked(&self.pauses).len()
        }

        /// A bus attempt that waited `duration` for another tool.
        fn spend(&self, duration: Duration) {
            *locked(&self.spent) += duration;
        }

        /// Time passed since the clock started: pauses and bus waits.
        fn elapsed(&self) -> Duration {
            self.waited() + *locked(&self.spent)
        }
    }

    impl ReleaseClock for ManualReleaseClock {
        fn now(&self) -> Instant {
            self.start + self.elapsed()
        }

        fn pause(&mut self, duration: Duration) {
            locked(&self.pauses).push(duration);
        }
    }

    struct Rig {
        controller: FanController,
        log: EventLog,
        store: FakeOriginalStore,
        channels: Vec<FakeFanChannel>,
        clock: ManualReleaseClock,
    }

    /// pwm1 follows `cpu`, pwm2 follows `gpu`, pwm3 follows the maximum of
    /// both.
    fn rig_with(policy: FailSafePolicy, tuning: Tuning) -> Rig {
        let log = EventLog::default();
        let store = FakeOriginalStore::new(&log);
        let channels: Vec<FakeFanChannel> =
            (1..=3).map(|number| FakeFanChannel::new(&format!("pwm{number}"), &log)).collect();
        let clock = ManualReleaseClock::default();
        let controller = controller_over(&store, &channels, policy, tuning, &clock);
        Rig { controller, log, store, channels, clock }
    }

    /// A controller of `channels` that reads and spends time on `clock`.
    fn controller_over(
        store: &FakeOriginalStore,
        channels: &[FakeFanChannel],
        policy: FailSafePolicy,
        tuning: Tuning,
        clock: &ManualReleaseClock,
    ) -> FanController {
        controller_over_store(Box::new(store.clone()), channels, policy, tuning, clock)
    }

    /// Runs `use_channel` on the test board's output `pwm` (1 to 5). The
    /// catalog and its grant live only for the call, which is why the plan is
    /// built inside it.
    fn on_test_board_channel<R>(pwm: u8, use_channel: impl FnOnce(&BoardChannel) -> R) -> R {
        let catalog = BoardCatalog::parse("test", BOARD).unwrap();
        let grant = catalog.offer("ACME", "TEST BOARD", Chip::Nct6779D).unwrap();
        use_channel(grant.channel(pwm).unwrap())
    }

    /// The plan of the test board's output `pwm` with the test curve on
    /// `source` and `tuning`. The result is [`ChannelPlan::new`]'s, for a test
    /// that checks what it refuses.
    fn plan_with_tuning(
        pwm: u8,
        source: TemperatureSource,
        tuning: Tuning,
    ) -> Result<ChannelPlan, CurveError> {
        on_test_board_channel(pwm, |channel| ChannelPlan::new(channel, curve(), source, tuning))
    }

    /// [`plan_with_tuning`] without a rise or fall limit and no hysteresis.
    fn plan_for(pwm: u8, source: TemperatureSource) -> ChannelPlan {
        plan_with_tuning(pwm, source, NO_RAMP).unwrap()
    }

    /// [`controller_over`] for any store: the file one, say.
    fn controller_over_store(
        store: Box<dyn OriginalStore>,
        channels: &[FakeFanChannel],
        policy: FailSafePolicy,
        tuning: Tuning,
        clock: &ManualReleaseClock,
    ) -> FanController {
        let sources = [
            TemperatureSource::single("cpu"),
            TemperatureSource::single("gpu"),
            TemperatureSource::maximum_of(vec!["cpu".into(), "gpu".into()]).unwrap(),
        ];
        let planned = channels
            .iter()
            .zip(sources)
            .enumerate()
            .map(|(index, (channel, source))| {
                let plan = plan_with_tuning(index as u8 + 1, source, tuning).unwrap();
                (plan, channel.duplicate())
            })
            .collect();
        FanController::new(policy, store, planned)
            .unwrap()
            .with_release_clock(Box::new(clock.clone()))
    }

    /// The controller a restart builds over the same store and outputs, with
    /// the default policy and a clock of its own.
    fn restarted_controller(
        store: &FakeOriginalStore,
        channels: &[FakeFanChannel],
    ) -> FanController {
        controller_over(
            store,
            channels,
            FailSafePolicy::default(),
            NO_RAMP,
            &ManualReleaseClock::default(),
        )
    }

    fn rig() -> Rig {
        rig_with(FailSafePolicy::default(), NO_RAMP)
    }

    fn readings(cpu: Option<f64>, gpu: Option<f64>) -> Readings {
        [("cpu".to_owned(), cpu), ("gpu".to_owned(), gpu)].into_iter().collect()
    }

    fn good() -> Readings {
        readings(Some(40.0), Some(50.0))
    }

    /// Ticks `count` times, one second apart.
    fn tick(rig: &mut Rig, readings: &Readings, count: usize) -> Vec<Event> {
        (0..count).flat_map(|_| rig.controller.tick(readings, 1.0)).collect()
    }

    /// A rig whose three channels are under manual control.
    fn controlled() -> Rig {
        let mut rig = rig();
        tick(&mut rig, &good(), 3);
        assert!(rig.channels.iter().all(FakeFanChannel::is_manual), "setup: control taken");
        rig
    }

    fn all_bios(rig: &Rig) -> bool {
        rig.channels.iter().all(|channel| channel.registers() == (BIOS_MODE, BIOS_DUTY))
    }

    fn event(channel: &str, event: ChannelEvent) -> Event {
        Event { channel: channel.to_owned(), event }
    }

    /// The problems of the events in English, each after its channel, as
    /// the sensor log writes them.
    fn problems(events: &[Event]) -> Vec<String> {
        events
            .iter()
            .filter_map(|event| match &event.event {
                ChannelEvent::Problem { problem } => Some(format!("{}: {problem}", event.channel)),
                _ => None,
            })
            .collect()
    }

    /// What the status says of `channel` once the panic path has handed it back.
    fn halted_problem_text(channel: &str) -> String {
        format!(
            "{channel}: fan control stopped after an internal error and stays off until the service restarts"
        )
    }

    /// The event that says it.
    fn halted_problem(channel: &str) -> Event {
        event(channel, ChannelEvent::Problem { problem: FanProblem::Halted })
    }

    /// What the fake says when it fails the restore of `channel`.
    fn restore_failure_error(channel: &str) -> String {
        format!(
            "(fake channel {channel}): expected the operation to work | received: an injected Restore failure"
        )
    }

    /// The problem of a restore that the fake failed on `channel`.
    fn restore_failure_problem(channel: &str) -> FanProblem {
        FanProblem::StepFailed {
            step: FanStep::RestoringBios,
            error: restore_failure_error(channel),
        }
    }

    /// The problem text of a restore that the fake failed on `channel`.
    fn restore_failure(channel: &str) -> String {
        format!("{channel}: {}", restore_failure_problem(channel))
    }

    /// The report that `channel`, whose restore the fake failed, was held at
    /// full duty meanwhile.
    fn held_at_full_duty(channel: &str) -> Event {
        let cause = Some((FanStep::RestoringBios, restore_failure_error(channel)));
        event(
            channel,
            ChannelEvent::FailSafe {
                problem: FanProblem::HeldAtFullSpeed { cause, without_bus: false },
            },
        )
    }

    /// What a channel found in manual mode at `percent` with no stored
    /// original is reported as: the percent as the chip reads it back.
    fn blocked_reason(percent: u8) -> FanProblem {
        FanProblem::ManualWithoutOriginal { duty_pct: percent }
    }

    /// What the status adds when full speed was written without the mutex.
    const FULL_DUTY_WITHOUT_BUS_NOTE: &str = "another program is holding the hardware bus, so SysPilot set the fan to full speed without waiting for it";

    /// The duty register value the chip holds for `percent`.
    fn raw_duty(percent: f64) -> u8 {
        (percent * 2.55).round() as u8
    }

    // -- Rule 1: the original is saved before the first write -------------

    #[test]
    fn nothing_is_read_or_written_until_the_sensors_have_read_well_enough_times() {
        let mut rig = rig();
        assert!(tick(&mut rig, &good(), 2).is_empty());
        assert!(rig.log.entries().is_empty(), "{:?}", rig.log.entries());
        assert!(all_bios(&rig));
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::Bios));
    }

    #[test]
    fn the_original_registers_are_saved_before_the_first_write() {
        let mut rig = rig();
        let events = tick(&mut rig, &good(), 3);
        let entries = rig.log.entries();
        // pwm1 follows cpu = 40 °C: 40 %.
        assert_eq!(
            entries[..3],
            ["pwm1: read_original", "store.save pwm1", "pwm1: take_manual(40)"]
        );
        assert_eq!(
            rig.store.record("pwm1"),
            Some(ControlSnapshot {
                registers: vec![(DUTY_REGISTER, BIOS_DUTY), (MODE_REGISTER, BIOS_MODE)]
            })
        );
        assert_eq!(events[0], event("pwm1", ChannelEvent::TookControl { duty: 40.0 }));
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::Manual));
        // The mode register is manual now, with its tolerance bits, and the
        // duty is 40 %.
        assert_eq!(
            rig.channels[0].registers(),
            (BIOS_MODE & 0x0F, raw_duty(40.0)),
            "(pwm1 after the takeover): expected manual mode with the low bits kept and 40 % in the duty register"
        );
    }

    #[test]
    fn the_fake_reads_the_original_in_restore_order_and_refuses_a_record_that_is_not() {
        // The real chip restores the duty, then the mode, and reads its
        // original in that order: a fake that took either order would let a
        // controller that breaks it pass every other test.
        let mut channel = FakeFanChannel::new("pwm1", &EventLog::default());
        let original = channel.read_original().unwrap();
        assert_eq!(
            original.registers,
            [(DUTY_REGISTER, BIOS_DUTY), (MODE_REGISTER, BIOS_MODE)],
            "(fake read_original): expected the duty, then the mode"
        );
        channel.take_manual(50.0).unwrap();
        let manual = channel.registers();
        let mode_first =
            ControlSnapshot { registers: original.registers.iter().rev().copied().collect() };

        let refused = [
            ("restore", channel.restore(&mode_first)),
            ("restore_without_bus_mutex", channel.restore_without_bus_mutex(&mode_first)),
        ];
        for (operation, result) in refused {
            let error = result.expect_err("a record that ends with the duty is refused");
            let message = error.to_string();
            assert!(
                message.contains("a record that ends with the mode register 0x0102")
                    && message.contains("received: [(258, 69), (265, 102)]"),
                "({operation} of a mode-first record): expected the record named in the refusal | \
                 received: {message}"
            );
        }
        assert_eq!(channel.registers(), manual, "a refused record writes nothing");
        channel.restore(&original).unwrap();
        assert_eq!(channel.registers(), (BIOS_MODE, BIOS_DUTY));
    }

    #[test]
    fn a_channel_follows_its_curve_after_taking_control() {
        let mut rig = controlled();
        rig.controller.tick(&readings(Some(50.0), Some(30.0)), 1.0);
        assert_eq!(
            rig.channels[0].registers().1,
            raw_duty(50.0),
            "(pwm1 at cpu 50 °C): expected the duty register at 50 %"
        );
        assert_eq!(
            rig.channels[1].registers().1,
            raw_duty(30.0),
            "(pwm2 at gpu 30 °C): expected the duty register at 30 % (the channel minimum is 30)"
        );
    }

    #[test]
    fn a_curve_cannot_take_a_channel_below_its_board_minimum() {
        let mut rig = controlled();
        // 20 °C is 0 % on the curve; pwm1 needs 20, pwm2 30, pwm3 may stop.
        let cold = readings(Some(20.0), Some(20.0));
        rig.controller.tick(&cold, 1.0);
        let duties: Vec<u8> = rig.channels.iter().map(|channel| channel.registers().1).collect();
        assert_eq!(
            duties,
            [raw_duty(20.0), raw_duty(30.0), 0],
            "(duty registers at 20 °C): expected pwm1 at its 20 % minimum, pwm2 at its 30 % and pwm3 stopped"
        );
    }

    // -- Rule 2: BIOS control comes back ---------------------------------

    #[test]
    fn stop_restores_the_bios_registers_and_clears_the_stored_original() {
        let mut rig = controlled();
        let events = rig.controller.stop();
        assert!(all_bios(&rig));
        assert_eq!(rig.store.record("pwm1"), None);
        assert_eq!(
            events,
            ["pwm1", "pwm2", "pwm3"].map(|channel| event(
                channel,
                ChannelEvent::Released { reason: ReleaseReason::Stop }
            )),
            "(stop of three held channels): expected one release each, in order"
        );
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::Bios));
    }

    #[test]
    fn nothing_is_written_after_a_stop() {
        let mut rig = controlled();
        rig.controller.stop();
        rig.log.clear();
        assert!(tick(&mut rig, &good(), 5).is_empty());
        assert!(rig.log.entries().is_empty());
        assert!(all_bios(&rig));
    }

    #[test]
    fn shutdown_and_suspend_restore_the_bios_registers() {
        type Release = fn(&mut FanController) -> Vec<Event>;
        let cases: [(Release, ReleaseReason); 2] = [
            (FanController::prepare_shutdown, ReleaseReason::Shutdown),
            (FanController::suspend, ReleaseReason::Suspend),
        ];
        for (release, reason) in cases {
            let mut rig = controlled();
            let events = release(&mut rig.controller);
            assert!(all_bios(&rig), "{reason:?}");
            assert_eq!(rig.store.record("pwm1"), None, "{reason:?}");
            assert_eq!(
                events,
                ["pwm1", "pwm2", "pwm3"]
                    .map(|channel| event(channel, ChannelEvent::Released { reason })),
                "({reason:?} of three held channels): expected one release each, in order"
            );
        }
    }

    #[test]
    fn dropping_the_controller_restores_the_bios_registers() {
        let rig = controlled();
        let Rig { controller, store, channels, .. } = rig;
        drop(controller);
        assert!(channels.iter().all(|channel| channel.registers() == (BIOS_MODE, BIOS_DUTY)));
        assert_eq!(store.record("pwm2"), None);
    }

    #[test]
    fn a_release_with_nothing_taken_writes_nothing() {
        let mut rig = rig();
        assert!(rig.controller.stop().is_empty());
        assert!(rig.log.entries().is_empty());
    }

    #[test]
    fn a_failed_restore_keeps_its_record_and_is_retried_before_anything_else() {
        let mut rig = controlled();
        rig.channels[0].make_fail(FanOperation::Restore);
        let events = rig.controller.suspend();
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::ReleasePending));
        assert_eq!(
            problems(&events),
            [restore_failure("pwm1")],
            "(suspend with a failing restore): expected the one problem of pwm1"
        );
        assert_eq!(
            rig.store.record("pwm1"),
            Some(bios_original()),
            "(pwm1 record after a failed restore): expected the original kept for the retry"
        );
        assert!(rig.channels[0].is_manual());
        assert_eq!(rig.controller.phase("pwm2"), Some(Phase::Bios), "other channels are released");

        // The retry happens on the next tick, once the fault is gone, and
        // that tick does not take control again.
        rig.channels[0].make_work(FanOperation::Restore);
        rig.controller.resume();
        let events = rig.controller.tick(&good(), 1.0);
        assert_eq!(
            events,
            [event("pwm1", ChannelEvent::Released { reason: ReleaseReason::Retry })],
            "(first tick after the resume): expected only the retried release"
        );
        assert_eq!(rig.channels[0].registers(), (BIOS_MODE, BIOS_DUTY));
        assert_eq!(rig.store.record("pwm1"), None);
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::Bios));
    }

    #[test]
    fn a_failed_store_clear_after_a_restore_is_retried_too() {
        let mut rig = controlled();
        rig.store.make_fail(StoreOperation::Clear);
        rig.log.clear();
        let events = rig.controller.stop();
        // Every channel fails to clear its record, in every round of the
        // stop's retry.
        let clear_failure = |channel: &str| {
            format!(
                "{channel}: clearing the stored original: (original store): expected the record to be read or written | received: an injected Clear failure"
            )
        };
        let expected_round = ["pwm1", "pwm2", "pwm3"].map(clear_failure);
        let reported = problems(&events);
        assert!(
            !reported.is_empty()
                && reported.len().is_multiple_of(3)
                && reported.chunks(3).all(|round| round == expected_round),
            "(stop with a failing store clear): expected rounds of the three clear failures | \
             received: {reported:?}"
        );
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::ReleasePending));
        assert!(all_bios(&rig), "the registers are the BIOS ones already");

        // The registers went back once. Every retry after that, a later
        // tick's too, tries only the record: a restore would write the duty
        // and mode saved at takeover over a channel the BIOS already runs.
        rig.controller.tick(&good(), 1.0);
        rig.controller.tick(&good(), 1.0);
        let restores = rig.log.entries().iter().filter(|entry| *entry == "pwm1: restore").count();
        assert_eq!(
            restores, 1,
            "(pwm1 restores across a stop and two ticks while its record can't be cleared): \
             expected 1 | received: {restores}"
        );
        assert!(all_bios(&rig), "(after the ticks): expected the BIOS registers still");

        // Once the record can be cleared the channel is handed back, still
        // with that one restore.
        rig.store.make_work(StoreOperation::Clear);
        let events = rig.controller.tick(&good(), 1.0);
        assert!(
            events
                .contains(&event("pwm1", ChannelEvent::Released { reason: ReleaseReason::Retry })),
            "(tick once the clear works): expected pwm1 released | received: {events:?}"
        );
        assert_eq!(rig.store.record("pwm1"), None);
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::Bios));
        let restores = rig.log.entries().iter().filter(|entry| *entry == "pwm1: restore").count();
        assert_eq!(
            restores, 1,
            "(pwm1 restores after the clear worked): expected 1 | received: {restores}"
        );
    }

    #[test]
    fn a_retry_that_only_clears_the_record_still_says_the_restore_went_without_the_mutex() {
        let mut rig = controlled();
        rig.channels[0].hold_the_bus(true);
        rig.store.make_fail(StoreOperation::Clear);
        rig.controller.suspend();
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::ReleasePending));

        rig.store.make_work(StoreOperation::Clear);
        rig.log.clear();
        let events: Vec<Event> = rig
            .controller
            .tick(&good(), 1.0)
            .into_iter()
            .filter(|event| event.channel == "pwm1")
            .collect();
        assert_eq!(
            events,
            [
                event("pwm1", ChannelEvent::Released { reason: ReleaseReason::Retry }),
                event("pwm1", ChannelEvent::Problem { problem: FanProblem::HandedBackWithoutBus }),
            ],
            "(pwm1 retry that clears the record): expected the release and the bus note"
        );
        assert!(
            !rig.log.entries().iter().any(|entry| entry.starts_with("pwm1: restore")),
            "(pwm1 retry that clears the record): expected no restore | received: {:?}",
            rig.log.entries()
        );
    }

    #[test]
    fn a_stop_whose_first_restore_fails_retries_and_hands_the_channel_back() {
        type Release = fn(&mut FanController) -> Vec<Event>;
        let cases: [(Release, ReleaseReason); 2] = [
            (FanController::stop, ReleaseReason::Stop),
            (FanController::prepare_shutdown, ReleaseReason::Shutdown),
        ];
        for (release, reason) in cases {
            let mut rig = controlled();
            // Another tool holds the bus for the first attempt only.
            rig.channels[0].make_fail_times(FanOperation::Restore, 1);
            let events = release(&mut rig.controller);

            assert_eq!(
                rig.controller.phase("pwm1"),
                Some(Phase::Bios),
                "({reason:?} with one failed restore): expected the channel handed back | \
                 received: {:?}",
                rig.controller.phase("pwm1")
            );
            assert_eq!(rig.channels[0].registers(), (BIOS_MODE, BIOS_DUTY), "{reason:?}");
            assert_eq!(rig.store.record("pwm1"), None, "{reason:?}");
            // The failed attempt, the other two channels, then the retry.
            let released = |channel, reason| event(channel, ChannelEvent::Released { reason });
            assert_eq!(
                events,
                [
                    event(
                        "pwm1",
                        ChannelEvent::Problem { problem: restore_failure_problem("pwm1") }
                    ),
                    released("pwm2", reason),
                    released("pwm3", reason),
                    released("pwm1", ReleaseReason::Retry),
                ],
                "({reason:?} with one failed restore): expected the failure, the other releases, then the retry"
            );
            assert_eq!(rig.clock.pause_count(), 1, "{reason:?}: one pause, then it worked");
            assert!(
                !rig.log.entries().iter().any(|entry| entry == "pwm1: set_duty(100)"),
                "{reason:?}: a channel that came back is not held at full duty"
            );
        }
    }

    #[test]
    fn a_stop_whose_restore_never_works_holds_full_duty_and_keeps_retrying_on_ticks() {
        let mut rig = controlled();
        rig.channels[0].make_fail(FanOperation::Restore);
        let events = rig.controller.stop();

        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::ReleasePending));
        assert_eq!(rig.controller.phase("pwm2"), Some(Phase::Bios), "other channels are released");
        // One channel pending: the retry uses what is left of the grace after
        // the hold at full duty and the drop's attempt (each one bus wait).
        let budget = SERVICE_EXIT_GRACE - RELEASE_MARGIN - BUS_WAIT * 3;
        let waited = rig.clock.waited();
        assert!(
            waited <= budget && waited + RELEASE_RETRY_PAUSE > budget,
            "(release retry): expected it to use the budget of {budget:?} and no more | \
             received: {waited:?}"
        );
        assert_eq!(rig.store.record("pwm1"), Some(bios_original()), "the original is kept");
        assert_eq!(rig.channels[0].registers().1, 255, "held at 100 % while it is not handed back");
        assert!(rig.channels[0].is_manual());
        assert!(
            events.contains(&held_at_full_duty("pwm1")),
            "(stop whose restore never works): expected the hold at 100 % reported | received: {events:?}"
        );

        // A stopped controller still retries on every tick, and nothing else.
        rig.channels[0].make_work(FanOperation::Restore);
        let events = rig.controller.tick(&good(), 1.0);
        assert_eq!(
            events,
            [event("pwm1", ChannelEvent::Released { reason: ReleaseReason::Retry })]
        );
        assert_eq!(rig.channels[0].registers(), (BIOS_MODE, BIOS_DUTY));
        assert_eq!(rig.store.record("pwm1"), None);
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::Bios));
        rig.log.clear();
        assert!(tick(&mut rig, &good(), 3).is_empty(), "nothing is taken again after a stop");
        assert!(rig.log.entries().is_empty());
    }

    #[test]
    fn dropping_a_stopped_controller_tries_a_pending_release_once_more() {
        let mut rig = controlled();
        rig.channels[0].make_fail(FanOperation::Restore);
        rig.controller.stop();
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::ReleasePending));
        rig.channels[0].make_work(FanOperation::Restore);

        let Rig { controller, store, channels, .. } = rig;
        drop(controller);
        assert_eq!(
            channels[0].registers(),
            (BIOS_MODE, BIOS_DUTY),
            "(drop after a failed stop): expected the BIOS registers written back"
        );
        assert_eq!(store.record("pwm1"), None);
    }

    /// A rig under manual control whose restore of pwm1 writes the saved duty
    /// and fails on the mode write, as the chip's does.
    fn controlled_rig_whose_pwm1_restore_half_fails() -> Rig {
        let rig = controlled();
        rig.channels[0].make_fail(FanOperation::RestoreModeWrite);
        rig
    }

    /// Drops the controller of `rig`, whose pwm1 is manual and whose restore
    /// of it half-fails, and checks that the process ends with pwm1 held at
    /// full duty: the drop's restore writes the saved duty over any hold
    /// before it, so only a hold after it keeps the fan from ending the
    /// process manual at that duty.
    fn assert_the_drop_leaves_pwm1_held_at_full_duty(rig: Rig, way: &str) {
        rig.log.clear();
        let Rig { controller, log, store, channels, .. } = rig;
        drop(controller);

        let pwm1_io: Vec<String> =
            log.entries().into_iter().filter(|entry| entry.starts_with("pwm1:")).collect();
        assert_eq!(
            pwm1_io,
            ["pwm1: restore", "pwm1: set_duty(100)"],
            "({way}, drop with a restore that fails on the mode write): expected the restore, then the hold at full duty"
        );
        assert_eq!(
            channels[0].registers().1,
            255,
            "({way}, pwm1 duty after the drop): expected 100 %, not the saved {BIOS_DUTY:#04x}"
        );
        assert!(
            channels[0].is_manual(),
            "({way}, pwm1 after the drop): expected manual mode, as the half-failed restore left it"
        );
        assert_eq!(
            store.record("pwm1"),
            Some(bios_original()),
            "({way}): expected the original kept for the next start"
        );
        for channel in &channels[1..] {
            assert_eq!(
                channel.registers(),
                (BIOS_MODE, BIOS_DUTY),
                "({way}, {} after the drop): expected the BIOS's registers",
                channel.id
            );
        }
        assert!(
            !log.entries().iter().any(|entry| entry == "pwm2: set_duty(100)"),
            "({way}): expected no hold for a channel whose restore went through"
        );
    }

    #[test]
    fn a_drop_whose_restore_half_fails_holds_the_fan_at_full_duty() {
        let rig = controlled_rig_whose_pwm1_restore_half_fails();
        assert_the_drop_leaves_pwm1_held_at_full_duty(rig, "a running controller");
    }

    #[test]
    fn the_drop_after_a_final_stop_holds_a_fan_whose_restore_half_fails() {
        let mut rig = controlled_rig_whose_pwm1_restore_half_fails();
        rig.controller.stop();
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::ReleasePending), "setup");
        assert_eq!(rig.channels[0].registers().1, 255, "setup: the stop holds the fan");
        assert_the_drop_leaves_pwm1_held_at_full_duty(rig, "after stop");
    }

    #[test]
    fn the_drop_after_prepare_shutdown_holds_a_fan_whose_restore_half_fails() {
        let mut rig = controlled_rig_whose_pwm1_restore_half_fails();
        rig.controller.prepare_shutdown();
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::ReleasePending), "setup");
        assert_eq!(rig.channels[0].registers().1, 255, "setup: the shutdown holds the fan");
        assert_the_drop_leaves_pwm1_held_at_full_duty(rig, "after prepare_shutdown");
    }

    #[test]
    fn a_drop_holds_a_channel_that_may_be_in_manual_mode_after_a_half_failed_restore() {
        // A recovery that couldn't read the mode of a channel with a stored
        // original holds it as possibly manual; the drop does the same.
        let (restarted, channels, _) = recovery_that_cannot_read_pwm1_and_half_fails_its_restore();
        assert_eq!(restarted.phase("pwm1"), Some(Phase::ReleasePending), "setup");

        drop(restarted);
        assert_eq!(
            channels[0].registers().1,
            255,
            "(pwm1 duty after the drop of a controller that couldn't read the mode): expected 100 %, not the saved {BIOS_DUTY:#04x}"
        );
    }

    #[test]
    fn a_drop_does_not_hold_a_pending_channel_the_bios_runs() {
        // A takeover refused for contention wrote nothing, so the BIOS runs the
        // channel: a write of 100 % would only meet the mode check and wait for
        // a bus that is busy, with the process about to end.
        let mut rig = rig();
        rig.channels[0].make_contended(FanOperation::TakeManual);
        rig.channels[0].make_fail(FanOperation::Restore);
        tick(&mut rig, &good(), 3);
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::ReleasePending), "setup");
        rig.log.clear();

        let Rig { controller, log, .. } = rig;
        drop(controller);
        assert!(
            log.entries().iter().any(|entry| entry == "pwm1: restore"),
            "(drop of a pending channel): expected one more restore | received: {:?}",
            log.entries()
        );
        assert!(
            !log.entries().iter().any(|entry| entry == "pwm1: set_duty(100)"),
            "(drop of a channel the BIOS runs): expected no write of 100 % | received: {:?}",
            log.entries()
        );
    }

    #[test]
    fn stopping_without_waiting_makes_one_attempt_holds_full_duty_and_leaves_the_retry_to_ticks() {
        let mut rig = controlled();
        rig.channels[0].make_fail(FanOperation::Restore);
        rig.log.clear();
        let events = rig.controller.stop_without_waiting();

        assert_eq!(rig.clock.pause_count(), 0, "(stop without waiting): expected no pause");
        let restores =
            rig.log.entries().iter().filter(|entry| entry.as_str() == "pwm1: restore").count();
        assert_eq!(
            restores, 1,
            "(stop without waiting): expected one restore attempt | received: {restores}"
        );
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::ReleasePending));
        assert_eq!(rig.controller.phase("pwm2"), Some(Phase::Bios), "other channels are released");
        assert_eq!(rig.store.record("pwm1"), Some(bios_original()), "the original is kept");
        assert_eq!(rig.channels[0].registers().1, 255, "held at 100 % while it is not handed back");
        assert!(
            events.contains(&held_at_full_duty("pwm1")),
            "(stop without waiting): expected the hold at 100 % reported | received: {events:?}"
        );

        // The next tick is the retry, as after a stop that waited.
        rig.channels[0].make_work(FanOperation::Restore);
        let events = rig.controller.tick(&good(), 1.0);
        assert_eq!(
            events,
            [event("pwm1", ChannelEvent::Released { reason: ReleaseReason::Retry })]
        );
        assert_eq!(rig.channels[0].registers(), (BIOS_MODE, BIOS_DUTY));
    }

    #[test]
    fn a_restore_and_a_full_duty_write_that_both_fail_keep_the_record_and_say_nothing_more() {
        type Release = fn(&mut FanController) -> Vec<Event>;
        let releases: [(&str, Release); 2] = [
            ("stop", FanController::stop),
            ("stop without waiting", FanController::stop_without_waiting),
        ];
        for (name, release) in releases {
            let mut rig = controlled();
            // The bus is held for the restore and for the write to 100 %.
            rig.channels[0].make_fail(FanOperation::Restore);
            rig.channels[0].make_fail(FanOperation::SetDuty);
            let events = release(&mut rig.controller);

            assert_eq!(
                rig.controller.phase("pwm1"),
                Some(Phase::ReleasePending),
                "({name}): expected the channel to stay pending | received: {:?}",
                rig.controller.phase("pwm1")
            );
            assert!(
                !events.iter().any(
                    |e| e.channel == "pwm1" && matches!(e.event, ChannelEvent::FailSafe { .. })
                ),
                "({name}): expected no fail-safe event for a channel that was not held | \
                 received: {events:?}"
            );
            assert_eq!(
                rig.store.record("pwm1"),
                Some(bios_original()),
                "({name}): expected the record kept"
            );
            assert!(rig.channels[0].is_manual(), "({name}): nothing reached the registers");
        }
    }

    /// A board of `count` outputs that may stop, to see what a stop costs
    /// with more channels than the usual rig has.
    fn board_with_outputs(count: u8) -> String {
        let mut board = String::from(
            "[[board]]\nmanufacturer = \"ACME\"\nproduct = \"TEST BOARD\"\nchip = \"NCT6779D\"\n\
             validated = true\nvalidated-by = \"A. Tester\"\nvalidated-on = \"2026-12-01\"\n",
        );
        for number in 1..=count {
            board.push_str(&format!(
                "\n[[board.channel]]\npwm = {number}\nlabel = \"Fan {number}\"\nmin-duty = 0\n\
                 may-stop = true\n"
            ));
        }
        board
    }

    /// A rig of `count` outputs that all follow `cpu`, under manual control.
    /// A chip with a validated write path has 5 outputs at most (NCT6779D);
    /// the 6th and 7th of the larger chips reuse the limits of the first five
    /// under the ids `pwm6` and `pwm7`, which is all a test of time needs.
    fn controlled_outputs(count: u8) -> Rig {
        let log = EventLog::default();
        let store = FakeOriginalStore::new(&log);
        let channels: Vec<FakeFanChannel> =
            (1..=count).map(|number| FakeFanChannel::new(&format!("pwm{number}"), &log)).collect();
        let clock = ManualReleaseClock::default();
        let catalog = BoardCatalog::parse("test", &board_with_outputs(count.min(5))).unwrap();
        let grant = catalog.offer("ACME", "TEST BOARD", Chip::Nct6779D).unwrap();
        let planned = channels
            .iter()
            .zip(1..)
            .map(|(channel, number)| {
                let board_channel = grant.channel((number - 1) % 5 + 1).unwrap();
                let source = TemperatureSource::single("cpu");
                let mut plan = ChannelPlan::new(board_channel, curve(), source, NO_RAMP).unwrap();
                plan.id = format!("pwm{number}");
                (plan, channel.duplicate())
            })
            .collect();
        let controller =
            FanController::new(FailSafePolicy::default(), Box::new(store.clone()), planned)
                .unwrap()
                .with_release_clock(Box::new(clock.clone()));
        let mut rig = Rig { controller, log, store, channels, clock };
        tick(&mut rig, &good(), 3);
        assert!(rig.channels.iter().all(FakeFanChannel::is_manual), "setup: control taken");
        rig
    }

    /// A final release of `count` channels and the drop after it on a bus
    /// another tool holds: every attempt on any channel waits the whole bus
    /// wait and fails, the write to 100 % included, so every channel stays
    /// pending through both. Returns how long both took and what the drop
    /// wrote.
    fn a_final_release_and_its_drop_on_a_held_bus(
        count: u8,
        release: fn(&mut FanController) -> Vec<Event>,
    ) -> (Duration, Vec<String>) {
        let mut rig = controlled_outputs(count);
        for channel in &rig.channels {
            channel.make_fail(FanOperation::Restore);
            channel.make_fail(FanOperation::SetDuty);
            channel.wait_on_the_bus_when_failing(&rig.clock, BUS_WAIT);
        }
        release(&mut rig.controller);
        assert_eq!(
            rig.controller.pending_releases(),
            usize::from(count),
            "({count} channels on a held bus): expected every record kept for the next start"
        );
        rig.log.clear();
        let Rig { controller, log, clock, .. } = rig;
        drop(controller);
        (clock.elapsed(), log.entries())
    }

    /// When a final stop and its drop ended with every attempt waiting, for
    /// 1 to 7 channels, at the commit before the drop held anything
    /// (`138ed4e`): the time of the retry loop plus the stop's hold and the
    /// drop's restore, a bus wait per channel each. Seven channels are the
    /// most a chip has.
    const ENDS_OF_A_FINAL_STOP_AND_ITS_DROP_ON_A_HELD_BUS_BEFORE_THE_DROP_HELD: [Duration; 7] = [
        Duration::from_millis(1650),
        Duration::from_millis(1600),
        Duration::from_millis(1600),
        Duration::from_millis(1650),
        Duration::from_millis(1500),
        Duration::from_millis(1800),
        Duration::from_millis(2100),
    ];

    #[test]
    fn a_final_stop_and_the_drop_after_it_never_end_later_than_before_the_drop_held() {
        type Release = fn(&mut FanController) -> Vec<Event>;
        let releases: [(&str, Release); 2] =
            [("stop", FanController::stop), ("prepare_shutdown", FanController::prepare_shutdown)];
        let before = ENDS_OF_A_FINAL_STOP_AND_ITS_DROP_ON_A_HELD_BUS_BEFORE_THE_DROP_HELD;
        for (name, release) in releases {
            for (count, before) in (1..=7u8).zip(before) {
                let (total, drop_writes) =
                    a_final_release_and_its_drop_on_a_held_bus(count, release);
                assert!(
                    total <= before,
                    "({name} and its drop, {count} channels on a held bus): expected both to end by \
                     {before:?}, as they did before the drop held | received: {total:?}"
                );
                // Every attempt waited, so the restores used the whole time
                // the stop set aside and the drop had none left to hold.
                assert!(
                    !drop_writes.iter().any(|entry| entry.ends_with("set_duty(100)")),
                    "({name} and its drop, {count} channels on a held bus): expected no hold at the \
                     end of the time | received: {drop_writes:?}"
                );
            }
        }
    }

    #[test]
    fn a_drop_with_time_left_holds_each_channel_that_half_fails_its_restore() {
        // The restore of every channel writes the saved duty and fails on the
        // mode write, which takes no bus wait: the stop leaves most of its
        // time unspent, for any number of channels a chip has.
        type Release = fn(&mut FanController) -> Vec<Event>;
        let releases: [(&str, Release); 2] =
            [("stop", FanController::stop), ("prepare_shutdown", FanController::prepare_shutdown)];
        for (name, release) in releases {
            for count in 1..=7u8 {
                let mut rig = controlled_outputs(count);
                for channel in &rig.channels {
                    channel.make_fail(FanOperation::RestoreModeWrite);
                }
                release(&mut rig.controller);
                let Rig { controller, channels, .. } = rig;
                drop(controller);
                let duties: Vec<u8> =
                    channels.iter().map(|channel| channel.registers().1).collect();
                assert_eq!(
                    duties,
                    vec![255; usize::from(count)],
                    "({name} and its drop, {count} channels whose restore half-fails): expected every channel held at 100 %, not at the saved {BIOS_DUTY:#04x}"
                );
            }
        }
    }

    #[test]
    fn a_drop_with_no_time_left_restores_and_leaves_the_hold() {
        // Two channels on a held bus: the stop's hold and the drop's restore
        // spend what the stop set aside for them (4 × 100 ms), so a hold of
        // the drop would end later than they were allowed to.
        let (total, drop_writes) =
            a_final_release_and_its_drop_on_a_held_bus(2, FanController::stop);
        assert_eq!(
            drop_writes,
            ["pwm1: restore", "pwm2: restore"],
            "(drop of two pending channels on a held bus): expected the restores and no hold"
        );
        assert_eq!(total, Duration::from_millis(1600), "(stop and drop of two channels)");
    }

    #[test]
    fn a_drop_after_a_tick_works_out_a_deadline_of_its_own() {
        // The stop's time is long gone once a tick ran: a drop that kept its
        // deadline would find no time to hold.
        let mut rig = controlled_rig_whose_pwm1_restore_half_fails();
        rig.controller.stop();
        rig.controller.tick(&good(), 1.0);
        rig.clock.spend(Duration::from_secs(10));
        assert_the_drop_leaves_pwm1_held_at_full_duty(rig, "after stop and a late tick");
    }

    #[test]
    fn a_stop_that_waits_for_a_bus_still_retries_while_the_budget_allows() {
        let mut rig = controlled_outputs(1);
        let channel = &rig.channels[0];
        channel.make_fail_times(FanOperation::Restore, 3);
        channel.wait_on_the_bus_when_failing(&rig.clock, BUS_WAIT);
        rig.controller.stop();
        assert_eq!(
            rig.controller.phase("pwm1"),
            Some(Phase::Bios),
            "(stop whose restore fails three times on a held bus): expected the channel handed back"
        );
        assert_eq!(rig.store.record("pwm1"), None);
    }

    #[test]
    fn a_suspend_whose_restore_fails_is_retried_by_ticks_even_before_the_resume() {
        let mut rig = controlled();
        rig.channels[0].make_fail(FanOperation::Restore);
        rig.controller.suspend();
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::ReleasePending));
        assert_eq!(
            rig.clock.pause_count(),
            0,
            "a suspend does not wait: the machine is going to sleep"
        );

        rig.channels[0].make_work(FanOperation::Restore);
        let events = rig.controller.tick(&good(), 1.0);
        assert_eq!(
            events,
            [event("pwm1", ChannelEvent::Released { reason: ReleaseReason::Retry })],
            "(tick while suspended): expected only the pending release retried"
        );
        assert!(all_bios(&rig), "(suspended controller): expected every channel with the BIOS");
    }

    #[test]
    fn a_failed_curve_write_whose_restore_fails_too_holds_the_fan_at_full_duty_in_the_same_tick() {
        let mut rig = controlled();
        // The curve's write fails once, then the restore that follows it fails
        // for good: the fan is manual at its curve duty and nobody follows it.
        rig.channels[0].make_fail_times(FanOperation::SetDuty, 1);
        rig.channels[0].make_fail(FanOperation::Restore);
        let events = rig.controller.tick(&readings(Some(70.0), Some(50.0)), 1.0);

        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::ReleasePending));
        assert_eq!(
            rig.channels[0].registers().1,
            255,
            "(pwm1 after a failed curve write and a failed restore): expected the fan held at 100 %"
        );
        assert!(
            events.contains(&held_at_full_duty("pwm1")),
            "(pwm1): expected the hold at full duty reported | received: {events:?}"
        );
    }

    #[test]
    fn a_failed_sensor_fail_safe_write_whose_restore_fails_too_holds_the_fan_at_full_duty() {
        let mut rig = controlled();
        rig.channels[0].make_fail_times(FanOperation::SetDuty, 1);
        rig.channels[0].make_fail(FanOperation::Restore);
        let events = rig.controller.tick(&readings(None, Some(50.0)), 1.0);

        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::ReleasePending));
        assert_eq!(rig.channels[0].registers().1, 255, "(pwm1): expected the fan held at 100 %");
        assert!(
            events.contains(&held_at_full_duty("pwm1")),
            "(pwm1): expected the hold at full duty reported | received: {events:?}"
        );
    }

    #[test]
    fn a_recovery_whose_restore_fails_holds_a_manual_fan_at_full_duty_in_the_same_step() {
        let (store, channels, _log) = crashed_while_controlling();
        channels[0].make_fail(FanOperation::Restore);
        let mut restarted = restarted_controller(&store, &channels);
        let events = restarted.recover();

        assert_eq!(restarted.phase("pwm1"), Some(Phase::ReleasePending));
        assert_eq!(
            channels[0].registers().1,
            255,
            "(pwm1 after a recovery whose restore fails): expected the manual fan held at 100 %"
        );
        assert!(
            events.contains(&held_at_full_duty("pwm1")),
            "(pwm1): expected the hold at full duty reported | received: {events:?}"
        );
    }

    /// Whether `events` report `channel` held at full duty, whatever the cause.
    fn reports_a_hold(events: &[Event], channel: &str) -> bool {
        events.iter().any(|event| {
            event.channel == channel
                && matches!(
                    &event.event,
                    ChannelEvent::FailSafe { problem: FanProblem::HeldAtFullSpeed { .. } }
                )
        })
    }

    /// A crash that left every channel in manual mode, then a restart whose
    /// read of pwm1's mode fails and whose restore of pwm1 writes the saved
    /// duty and fails on the mode: the chip's half-failed restore, with
    /// nothing read to say the channel is manual.
    fn recovery_that_cannot_read_pwm1_and_half_fails_its_restore()
    -> (FanController, Vec<FakeFanChannel>, Vec<Event>) {
        let (store, channels, _log) = crashed_while_controlling();
        channels[0].make_fail(FanOperation::ReadState);
        channels[0].make_fail(FanOperation::RestoreModeWrite);
        let mut restarted = restarted_controller(&store, &channels);
        let events = restarted.recover();
        (restarted, channels, events)
    }

    #[test]
    fn a_recovery_that_cannot_read_the_mode_holds_a_fan_whose_restore_half_fails() {
        let (restarted, channels, events) =
            recovery_that_cannot_read_pwm1_and_half_fails_its_restore();

        assert_eq!(restarted.phase("pwm1"), Some(Phase::ReleasePending), "setup: restore pending");
        assert!(channels[0].is_manual(), "setup: the half-failed restore left manual mode");
        assert_eq!(
            channels[0].registers().1,
            255,
            "(pwm1 duty after a recovery that couldn't read the mode and half-failed its restore): expected 100 %, not the saved {BIOS_DUTY:#04x}"
        );
        assert!(
            reports_a_hold(&events, "pwm1"),
            "(pwm1): expected the hold at full duty reported | received: {events:?}"
        );
    }

    #[test]
    fn a_recovery_whose_mode_was_unreadable_keeps_holding_until_a_restore_goes_through() {
        let (mut restarted, channels, _) =
            recovery_that_cannot_read_pwm1_and_half_fails_its_restore();

        for round in 1..=2 {
            let events = restarted.tick(&good(), 1.0);
            assert_eq!(
                channels[0].registers().1,
                255,
                "(pwm1 duty after retry {round} that half-failed again): expected 100 %"
            );
            assert!(
                reports_a_hold(&events, "pwm1"),
                "(pwm1, retry {round}): expected the hold at full duty reported | received: {events:?}"
            );
        }

        // The restore goes through: the BIOS has the channel and it is no
        // longer held as one that may be manual.
        channels[0].make_work(FanOperation::RestoreModeWrite);
        let events = restarted.tick(&good(), 1.0);
        assert_eq!(restarted.phase("pwm1"), Some(Phase::Bios));
        assert_eq!(channels[0].registers(), (BIOS_MODE, BIOS_DUTY));
        assert!(
            !reports_a_hold(&events, "pwm1"),
            "(pwm1 restored): expected no hold | received: {events:?}"
        );
        assert!(
            !restarted.channels[0].maybe_manual,
            "(pwm1 after a restore that went through): expected it no longer held as possibly manual"
        );
    }

    #[test]
    fn a_suspend_whose_restore_half_fails_holds_the_fan_at_full_duty() {
        // The restore writes the saved duty and fails on the mode: without a
        // hold the fan would go to sleep, and stay until the first tick after
        // the wake, at the duty the BIOS's automatic mode left.
        let mut rig = controlled();
        rig.channels[0].make_fail(FanOperation::RestoreModeWrite);
        let events = rig.controller.suspend();

        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::ReleasePending), "setup");
        assert!(rig.channels[0].is_manual(), "setup: the half-failed restore left manual mode");
        assert_eq!(
            rig.channels[0].registers().1,
            255,
            "(pwm1 duty after a suspend whose restore half-failed): expected 100 %, not the saved {BIOS_DUTY:#04x}"
        );
        assert!(
            reports_a_hold(&events, "pwm1"),
            "(pwm1): expected the hold at full duty reported | received: {events:?}"
        );
        for channel in &rig.channels[1..] {
            assert_eq!(
                channel.registers(),
                (BIOS_MODE, BIOS_DUTY),
                "({} after a suspend whose restore went through): expected the BIOS's registers",
                channel.id
            );
            assert!(
                !reports_a_hold(&events, &channel.id),
                "({}): expected no hold after a restore that went through | received: {events:?}",
                channel.id
            );
        }
    }

    #[test]
    fn a_recovery_that_reads_the_bios_mode_writes_nothing_and_clears_the_record() {
        // The crash came between the two writes of a takeover (the duty, not
        // yet the mode), or the chip was programmed again since: the BIOS runs
        // the channel either way, maybe in another mode than the saved one.
        for (mode, duty) in [(BIOS_MODE, raw_duty(40.0)), (0x25, 0x80)] {
            let (store, channels, log) = crashed_while_controlling();
            channels[0].bios_programs(mode, duty);
            let mut restarted = restarted_controller(&store, &channels);
            log.clear();
            let events = restarted.recover();

            assert_eq!(
                channels[0].registers(),
                (mode, duty),
                "(pwm1 read in an automatic mode): expected nothing written | received: {:?}",
                log.entries()
            );
            assert_eq!(restarted.phase("pwm1"), Some(Phase::Bios));
            assert_eq!(store.record("pwm1"), None, "(pwm1 record): expected it cleared");
            assert!(
                !log.entries().iter().any(|entry| entry.starts_with("pwm1: set_duty")),
                "(pwm1): expected no duty | received: {:?}",
                log.entries()
            );
            assert!(!reports_a_hold(&events, "pwm1"), "{events:?}");
        }
    }

    #[test]
    fn a_record_that_could_not_be_cleared_on_a_bios_channel_is_never_written_by_anyone() {
        let (store, channels, _log) = crashed_while_controlling();
        channels[0].bios_programs(0x25, 0x80);
        store.make_fail(StoreOperation::Clear);
        let mut restarted = restarted_controller(&store, &channels);
        restarted.recover();
        assert_eq!(restarted.phase("pwm1"), Some(Phase::ReleasePending), "setup: clear failed");
        restarted.tick(&good(), 1.0);
        restarted.panic_release().release();
        restarted.stop();
        drop(restarted);
        assert_eq!(
            channels[0].registers(),
            (0x25, 0x80),
            "(pwm1 with only its record left): expected no write by a tick, the panic path, a stop \
             or the drop"
        );
    }

    /// A rig whose pwm1 restore failed at a suspend, so its release is
    /// pending, and whose store and channels then work again.
    fn suspended_with_pwm1_pending() -> Rig {
        let mut rig = controlled();
        rig.channels[0].make_fail(FanOperation::Restore);
        rig.controller.suspend();
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::ReleasePending), "setup");
        rig.channels[0].make_work(FanOperation::Restore);
        rig.log.clear();
        rig
    }

    #[test]
    fn a_takeover_in_an_automatic_mode_saves_what_the_bios_runs_now_over_an_old_record() {
        // The recovery could not load the record, the machine slept and the
        // BIOS programmed the chip again.
        let (store, channels, _log) = crashed_while_controlling();
        channels[0].bios_programs(0x41, 90);
        store.make_fail(StoreOperation::Load);
        let mut restarted = restarted_controller(&store, &channels);
        restarted.recover();
        store.make_work(StoreOperation::Load);
        assert_eq!(restarted.phase("pwm1"), Some(Phase::Bios), "setup");
        for _ in 0..3 {
            restarted.tick(&good(), 1.0);
        }
        assert!(channels[0].is_manual(), "setup: control taken");

        restarted.stop();

        assert_eq!(
            channels[0].registers(),
            (0x41, 90),
            "(takeover over an old record): expected what the BIOS ran before it restored"
        );
    }

    #[test]
    fn a_stop_on_a_slow_held_bus_waits_once_per_channel() {
        let mut rig = controlled_outputs(3);
        for channel in &rig.channels {
            channel.make_contended(FanOperation::Restore);
            channel.wait_on_the_bus_when_failing(&rig.clock, BUS_WAIT);
            // A mode read of its own would get the bus only after a wait.
            *locked(&channel.slow_read) = Some((rig.clock.clone(), BUS_WAIT));
        }
        let start = rig.clock.elapsed();
        rig.controller.stop_without_waiting();
        let took = rig.clock.elapsed() - start;
        assert!(
            took <= BUS_WAIT * 3,
            "(stop on a slow held bus): expected {:?} at most | received: {took:?}",
            BUS_WAIT * 3
        );
    }

    #[test]
    fn a_pending_release_writes_nothing_over_what_the_bios_programmed_during_a_sleep() {
        type Next = fn(&mut Rig);
        let nexts: [(&str, Next); 3] = [
            ("the first tick after the resume", |rig| {
                rig.controller.resume();
                rig.controller.tick(&good(), 1.0);
            }),
            ("a tick before the resume", |rig| {
                rig.controller.tick(&good(), 1.0);
            }),
            ("a stop", |rig| {
                rig.controller.stop();
            }),
        ];
        for (name, next) in nexts {
            let mut rig = suspended_with_pwm1_pending();
            rig.channels[0].bios_programs(0x25, 0x80);
            next(&mut rig);
            assert_eq!(
                rig.channels[0].registers(),
                (0x25, 0x80),
                "({name}): expected the BIOS's registers kept | received: {:?}",
                rig.log.entries()
            );
            assert_eq!(rig.controller.phase("pwm1"), Some(Phase::Bios), "({name})");
            assert_eq!(rig.store.record("pwm1"), None, "({name}): expected the record cleared");
        }
    }

    #[test]
    fn a_pending_release_after_a_sleep_restores_a_channel_still_manual_or_unreadable() {
        for unreadable in [false, true] {
            let mut rig = suspended_with_pwm1_pending();
            if unreadable {
                rig.channels[0].make_fail(FanOperation::ReadState);
            }
            rig.controller.resume();
            rig.controller.tick(&good(), 1.0);
            assert_eq!(
                rig.channels[0].registers(),
                (BIOS_MODE, BIOS_DUTY),
                "(unreadable: {unreadable}): expected the saved registers written"
            );
            assert_eq!(rig.controller.phase("pwm1"), Some(Phase::Bios));
        }
    }

    #[test]
    fn every_tick_that_retries_a_pending_release_holds_the_fan_at_full_duty_again() {
        // A restore writes the saved duty before the mode, so each retry that
        // fails on the mode lowers a fan the hold before it raised. The
        // channel is pending in each way a controller can leave it.
        type Pend = fn(&mut Rig);
        let ways: [(&str, Pend); 3] = [
            ("running", |rig| {
                rig.channels[0].make_fail_times(FanOperation::SetDuty, 1);
                rig.controller.tick(&readings(Some(70.0), Some(50.0)), 1.0);
            }),
            ("suspended", |rig| {
                rig.controller.suspend();
            }),
            ("stopped", |rig| {
                rig.controller.stop_without_waiting();
            }),
        ];
        for (way, make_pending) in ways {
            let mut rig = controlled();
            rig.channels[0].make_fail(FanOperation::Restore);
            make_pending(&mut rig);
            assert_eq!(rig.controller.phase("pwm1"), Some(Phase::ReleasePending), "{way}: setup");

            for round in 1..=2 {
                rig.log.clear();
                let events = rig.controller.tick(&good(), 1.0);
                let pwm1_io: Vec<String> = rig
                    .log
                    .entries()
                    .into_iter()
                    .filter(|entry| entry.starts_with("pwm1:"))
                    .collect();
                assert_eq!(
                    pwm1_io,
                    ["pwm1: restore", "pwm1: set_duty(100)"],
                    "({way}, tick {round} with the restore failing): expected the retry, then the hold at full duty"
                );
                assert!(
                    events.contains(&held_at_full_duty("pwm1")),
                    "({way}, tick {round}): expected the hold reported | received: {events:?}"
                );
                assert_eq!(rig.channels[0].registers().1, 255, "({way}, tick {round})");
            }

            // Once the restore works the channel is the BIOS's and nothing
            // holds it any more.
            rig.channels[0].make_work(FanOperation::Restore);
            rig.log.clear();
            let events = rig.controller.tick(&good(), 1.0);
            let pwm1: Vec<_> = events.iter().filter(|e| e.channel == "pwm1").cloned().collect();
            assert_eq!(
                pwm1,
                [event("pwm1", ChannelEvent::Released { reason: ReleaseReason::Retry })],
                "({way}, tick after the restore works): expected the release and no hold"
            );
            assert!(
                !log_has(&rig, "pwm1: set_duty(100)"),
                "({way}): expected no write of 100 % to a channel the BIOS has again | {:?}",
                rig.log.entries()
            );
            assert_eq!(rig.channels[0].registers(), (BIOS_MODE, BIOS_DUTY), "{way}");
        }
    }

    #[test]
    fn a_pending_channel_not_known_to_be_manual_is_not_held_at_full_duty() {
        // A takeover refused for contention wrote nothing, so the BIOS runs
        // the channel; with the restore failing too it stays pending. A write
        // of 100 % would be refused by the mode check and only wait for a bus
        // that is busy.
        let mut rig = rig();
        rig.channels[0].make_contended(FanOperation::TakeManual);
        rig.channels[0].make_fail(FanOperation::Restore);
        tick(&mut rig, &good(), 3);
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::ReleasePending), "setup");

        rig.log.clear();
        let events = tick(&mut rig, &good(), 3);
        assert!(
            !log_has(&rig, "pwm1: set_duty(100)"),
            "(pwm1 pending on a channel the BIOS runs): expected no write of 100 % | received: {:?}",
            rig.log.entries()
        );
        assert!(
            !events.iter().any(|event| matches!(event.event, ChannelEvent::FailSafe { .. })),
            "(pwm1): expected no hold reported | received: {events:?}"
        );
        assert_eq!(rig.channels[0].registers(), (BIOS_MODE, BIOS_DUTY));
    }

    // -- Rule 3: a failing sensor drives its fans to 100 % ---------------

    #[test]
    fn every_kind_of_bad_reading_sends_the_channel_to_full_duty() {
        let cpu = || "cpu".to_owned();
        let bad: [(&str, Readings, SourceFault); 6] = [
            ("none", readings(None, Some(50.0)), SourceFault::NoReading { sensor: cpu() }),
            (
                "missing",
                [("gpu".to_owned(), Some(50.0))].into_iter().collect(),
                SourceFault::Missing { sensor: cpu() },
            ),
            (
                "NaN",
                readings(Some(f64::NAN), Some(50.0)),
                SourceFault::Implausible { sensor: cpu(), value: f64::NAN },
            ),
            (
                "infinite",
                readings(Some(f64::INFINITY), Some(50.0)),
                SourceFault::Implausible { sensor: cpu(), value: f64::INFINITY },
            ),
            (
                "below the plausible range",
                readings(Some(-21.0), Some(50.0)),
                SourceFault::Implausible { sensor: cpu(), value: -21.0 },
            ),
            (
                "above the plausible range",
                readings(Some(126.0), Some(50.0)),
                SourceFault::Implausible { sensor: cpu(), value: 126.0 },
            ),
        ];
        for (name, sample, fault) in bad {
            let mut rig = controlled();
            let events = rig.controller.tick(&sample, 1.0);
            assert_eq!(rig.channels[0].registers().1, 255, "{name}: pwm1 at 100 %");
            assert_eq!(rig.controller.phase("pwm1"), Some(Phase::FailSafe), "{name}");
            assert!(
                events.contains(&event(
                    "pwm1",
                    ChannelEvent::FailSafe {
                        problem: FanProblem::FullSpeed {
                            reason: fault.to_string(),
                            without_bus: false
                        },
                    }
                )),
                "({name} reading): expected pwm1's fail-safe to name the fault `{fault}` | received: {events:?}"
            );
        }
    }

    #[test]
    fn the_plausible_range_edges_are_not_a_failure() {
        let mut rig = controlled();
        rig.controller.tick(&readings(Some(-20.0), Some(125.0)), 1.0);
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::Manual));
        assert_eq!(rig.controller.phase("pwm2"), Some(Phase::Manual));
        // Following the curve: the floor at the cold edge, 100 % at the hot one.
        assert_eq!(
            [rig.channels[0].registers().1, rig.channels[1].registers().1],
            [raw_duty(20.0), 255],
            "(duty registers at -20 and 125 °C): expected pwm1 at its 20 % minimum and pwm2 at 100 %"
        );
    }

    #[test]
    fn only_the_channels_that_use_the_failing_sensor_go_to_full_duty() {
        let mut rig = controlled();
        rig.controller.tick(&readings(None, Some(50.0)), 1.0);
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::FailSafe), "cpu only");
        assert_eq!(rig.controller.phase("pwm3"), Some(Phase::FailSafe), "the maximum includes cpu");
        assert_eq!(rig.controller.phase("pwm2"), Some(Phase::Manual), "gpu only: unaffected");
        assert_eq!(
            rig.channels[1].registers().1,
            raw_duty(50.0),
            "(pwm2 with cpu failing): expected it to keep following gpu at 50 %"
        );
        assert_eq!(rig.channels[2].registers().1, 255);
    }

    #[test]
    fn a_failing_sensor_inside_a_maximum_is_not_ignored() {
        let mut rig = controlled();
        // gpu fails, cpu is cool: a maximum that skipped gpu would say 40 °C.
        rig.controller.tick(&readings(Some(40.0), None), 1.0);
        assert_eq!(rig.controller.phase("pwm3"), Some(Phase::FailSafe));
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::Manual));
        assert_eq!(
            rig.channels[0].registers().1,
            raw_duty(40.0),
            "(pwm1 with gpu failing): expected it to keep following cpu at 40 %"
        );
    }

    #[test]
    fn the_fail_safe_threshold_is_counted_in_consecutive_failed_ticks() {
        let policy = FailSafePolicy { faults_before_fail_safe: 2, ..FailSafePolicy::default() };
        let mut rig = rig_with(policy, NO_RAMP);
        tick(&mut rig, &good(), 3);
        let before = rig.channels[0].registers();

        rig.controller.tick(&readings(None, Some(50.0)), 1.0);
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::Manual), "one failure holds");
        assert_eq!(rig.channels[0].registers(), before, "the duty is held, not changed");

        rig.controller.tick(&good(), 1.0);
        rig.controller.tick(&readings(None, Some(50.0)), 1.0);
        assert_eq!(
            rig.controller.phase("pwm1"),
            Some(Phase::Manual),
            "a good tick in between restarts the count"
        );

        rig.controller.tick(&readings(None, Some(50.0)), 1.0);
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::FailSafe), "two in a row trip it");
        assert_eq!(rig.channels[0].registers().1, 255);
    }

    #[test]
    fn a_long_gap_between_ticks_counts_as_a_failure() {
        let mut rig = controlled();
        let events = rig.controller.tick(&good(), 30.0);
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::FailSafe));
        let reason = "(tick gap): expected at most 15 s since the previous tick | received: 30 s";
        assert!(
            events.contains(&event(
                "pwm1",
                ChannelEvent::FailSafe {
                    problem: FanProblem::FullSpeed {
                        reason: reason.to_owned(),
                        without_bus: false
                    },
                }
            )),
            "(tick after 30 s): expected pwm1's fail-safe to name the gap | received: {events:?}"
        );
    }

    #[test]
    fn a_nonsense_elapsed_time_counts_as_a_failure_too() {
        let mut rig = controlled();
        let events = rig.controller.tick(&good(), f64::NAN);
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::FailSafe));
        let reason = "(tick gap): expected at most 15 s since the previous tick | received: NaN s";
        assert!(
            events.contains(&event(
                "pwm1",
                ChannelEvent::FailSafe {
                    problem: FanProblem::FullSpeed {
                        reason: reason.to_owned(),
                        without_bus: false
                    },
                }
            )),
            "(tick after NaN s): expected pwm1's fail-safe to name the gap | received: {events:?}"
        );
    }

    #[test]
    fn full_duty_ignores_the_rise_limit() {
        let tuning = Tuning { max_rise_per_second: Some(2.0), ..NO_RAMP };
        let mut rig = rig_with(FailSafePolicy::default(), tuning);
        tick(&mut rig, &good(), 3);
        rig.controller.tick(&readings(None, Some(50.0)), 1.0);
        assert_eq!(rig.channels[0].registers().1, 255, "straight to 100 %, not 2 %/s");
    }

    #[test]
    fn a_channel_in_fail_safe_stays_at_full_duty_while_the_sensor_stays_bad() {
        let mut rig = controlled();
        tick(&mut rig, &readings(None, Some(50.0)), 5);
        assert_eq!(rig.channels[0].registers().1, 255);
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::FailSafe));
    }

    #[test]
    fn a_bad_sensor_before_control_is_taken_leaves_the_bios_in_charge() {
        let mut rig = rig();
        let events = tick(&mut rig, &readings(None, None), 10);
        assert!(events.is_empty());
        assert!(all_bios(&rig));
        assert!(rig.log.entries().is_empty());
    }

    #[test]
    fn a_failed_full_duty_write_hands_the_channel_back_to_the_bios() {
        let mut rig = controlled();
        rig.channels[0].make_fail(FanOperation::SetDuty);
        let events = rig.controller.tick(&readings(None, Some(50.0)), 1.0);
        assert_eq!(
            problems(&events),
            [
                "pwm1: writing 100 % for the fail-safe: (fake channel pwm1): expected the operation to work | received: an injected SetDuty failure"
            ],
            "(failed full duty write): expected the one problem of pwm1"
        );
        assert!(
            events.contains(&event(
                "pwm1",
                ChannelEvent::Released { reason: ReleaseReason::WriteFailed }
            )),
            "(failed full duty write): expected pwm1 handed back | received: {events:?}"
        );
        assert_eq!(rig.channels[0].registers(), (BIOS_MODE, BIOS_DUTY));
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::Bios));
    }

    // -- Rule 4: control is retaken only after good readings -------------

    #[test]
    fn control_resumes_the_curve_only_after_enough_good_readings() {
        let tuning = Tuning { max_fall_per_second: Some(10.0), ..NO_RAMP };
        let mut rig = rig_with(FailSafePolicy::default(), tuning);
        tick(&mut rig, &good(), 3);
        rig.controller.tick(&readings(None, Some(50.0)), 1.0);
        assert_eq!(rig.channels[0].registers().1, 255);

        // Two good ticks are not enough: the fan stays at 100 %.
        tick(&mut rig, &good(), 2);
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::FailSafe));
        assert_eq!(rig.channels[0].registers().1, 255);

        // A bad tick in between restarts the count.
        rig.controller.tick(&readings(None, Some(50.0)), 1.0);
        tick(&mut rig, &good(), 2);
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::FailSafe));

        // The third good tick resumes, ramping down from 100 % at 10 %/s
        // towards the curve's 40 %.
        let events = rig.controller.tick(&good(), 1.0);
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::Manual));
        assert!(
            events.contains(&event("pwm1", ChannelEvent::DutySet { duty: 90.0 })),
            "{events:?}"
        );
    }

    #[test]
    fn after_a_resume_control_is_not_retaken_while_sensors_still_fail() {
        let mut rig = controlled();
        rig.controller.suspend();
        assert!(all_bios(&rig));
        assert!(tick(&mut rig, &good(), 5).is_empty(), "suspended: ticks do nothing");

        rig.controller.resume();
        rig.log.clear();
        tick(&mut rig, &readings(None, None), 10);
        assert!(rig.log.entries().is_empty(), "no write while the sensors fail");
        assert!(all_bios(&rig));

        // Two good ticks, then a failure: still not enough.
        tick(&mut rig, &good(), 2);
        tick(&mut rig, &readings(None, None), 1);
        tick(&mut rig, &good(), 2);
        assert!(all_bios(&rig));

        let events = tick(&mut rig, &good(), 1);
        assert!(events.contains(&event("pwm1", ChannelEvent::TookControl { duty: 40.0 })));
        assert!(rig.channels[0].is_manual());
    }

    #[test]
    fn a_resume_without_a_suspend_changes_nothing() {
        let mut rig = controlled();
        rig.controller.resume();
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::Manual));
    }

    #[test]
    fn a_stop_is_final_and_a_resume_does_not_undo_it() {
        let mut rig = controlled();
        rig.controller.stop();
        rig.controller.resume();
        assert!(tick(&mut rig, &good(), 5).is_empty());
        assert!(all_bios(&rig));
    }

    // -- Rule 5: a restart finds the fans safe ---------------------------

    /// A controller that took control and then vanished without releasing:
    /// the fake chip stays in manual mode and the store keeps the record.
    fn crashed_while_controlling() -> (FakeOriginalStore, Vec<FakeFanChannel>, EventLog) {
        let rig = controlled();
        let Rig { controller, store, channels, log, .. } = rig;
        // Its `Drop` would hand the fans back; a crash does not get to run it.
        let _crashed = ManuallyDrop::new(controller);
        (store, channels, log)
    }

    #[test]
    fn a_restart_hands_a_crashed_predecessors_channels_back_to_the_bios() {
        let (store, channels, log) = crashed_while_controlling();
        assert!(channels.iter().all(FakeFanChannel::is_manual), "the crash left manual mode");

        let mut restarted = restarted_controller(&store, &channels);
        log.clear();
        let events = restarted.recover();
        assert!(channels.iter().all(|c| c.registers() == (BIOS_MODE, BIOS_DUTY)));
        assert_eq!(store.record("pwm1"), None);
        assert_eq!(
            events,
            ["pwm1", "pwm2", "pwm3"].map(|channel| event(
                channel,
                ChannelEvent::Released { reason: ReleaseReason::Recovery }
            )),
            "(recovery of three crashed channels): expected one release each, in order"
        );
        // The registers that came back are the real BIOS ones, saved by the
        // predecessor, not the manual state the chip was in.
        assert_eq!(restarted.phase("pwm1"), Some(Phase::Bios));
    }

    /// Three channels taken over by a controller whose records go to a file
    /// store that is in boot `boot`, then left as a crash leaves them: manual,
    /// with the records on disk.
    fn crashed_in_boot(scratch: &Scratch, boot: i64) -> Vec<FakeFanChannel> {
        let log = EventLog::default();
        let channels: Vec<FakeFanChannel> =
            (1..=3).map(|number| FakeFanChannel::new(&format!("pwm{number}"), &log)).collect();
        let mut controller = controller_over_store(
            Box::new(scratch.store_at_boot(boot)),
            &channels,
            FailSafePolicy::default(),
            NO_RAMP,
            &ManualReleaseClock::default(),
        );
        for _ in 0..3 {
            controller.tick(&good(), 1.0);
        }
        assert!(channels.iter().all(FakeFanChannel::is_manual), "setup: control taken");
        // Its `Drop` would hand the fans back; a crash does not get to run it.
        let _crashed = ManuallyDrop::new(controller);
        channels
    }

    /// The controller a restart in boot `boot` builds over the file store.
    fn restarted_in_boot(
        scratch: &Scratch,
        boot: i64,
        channels: &[FakeFanChannel],
    ) -> FanController {
        controller_over_store(
            Box::new(scratch.store_at_boot(boot)),
            channels,
            FailSafePolicy::default(),
            NO_RAMP,
            &ManualReleaseClock::default(),
        )
    }

    #[test]
    fn a_restart_in_the_same_boot_hands_the_records_in_the_file_back() {
        let scratch = Scratch::new("recover-same-boot");
        let channels = crashed_in_boot(&scratch, 1);

        let mut restarted = restarted_in_boot(&scratch, 1, &channels);
        let events = restarted.recover();

        assert_eq!(
            events,
            ["pwm1", "pwm2", "pwm3"].map(|channel| event(
                channel,
                ChannelEvent::Released { reason: ReleaseReason::Recovery }
            )),
            "(recovery in the boot the records were saved in): expected one release each"
        );
        assert!(channels.iter().all(|c| c.registers() == (BIOS_MODE, BIOS_DUTY)));
        assert!(!scratch.file().exists(), "the records are cleared once restored");
    }

    #[test]
    fn a_restart_after_a_reboot_drops_the_records_and_leaves_what_the_bios_set_up_alone() {
        // The crash was in boot 1. The reboot made the BIOS program the chip
        // again, and the user picked another automatic mode in its setup: the
        // saved registers say nothing about the chip now.
        let scratch = Scratch::new("recover-reboot");
        let channels = crashed_in_boot(&scratch, 1);
        const NEW_MODE: u8 = 0x55;
        const NEW_DUTY: u8 = 0x80;
        for channel in &channels {
            channel.bios_programs(NEW_MODE, NEW_DUTY);
        }

        let mut restarted = restarted_in_boot(&scratch, 2, &channels);
        let events = restarted.recover();

        assert_eq!(
            events,
            [],
            "(recovery in boot 2 of records saved in boot 1): expected nothing restored or reported"
        );
        for (index, channel) in channels.iter().enumerate() {
            assert_eq!(
                channel.registers(),
                (NEW_MODE, NEW_DUTY),
                "(pwm{} after the recovery): expected the BIOS's registers of boot 2, not the saved ones",
                index + 1
            );
        }
        assert_eq!(restarted.phase("pwm1"), Some(Phase::Bios));
        assert_eq!(
            scratch.store_at_boot(2).channels().unwrap(),
            Vec::<String>::new(),
            "(records in boot 2): expected none of boot 1's"
        );
    }

    #[test]
    fn a_channel_the_bios_started_in_manual_mode_is_blocked_not_restored_from_an_earlier_boot() {
        // The same reboot, but the BIOS (or the user's setup) put the header in
        // manual mode at 10 %: that is the state to leave alone, and the stale
        // automatic mode must not replace it.
        let scratch = Scratch::new("recover-reboot-manual");
        let channels = crashed_in_boot(&scratch, 1);
        channels[0].leave_manual_at(10.0);
        let before = channels[0].registers();

        let mut restarted = restarted_in_boot(&scratch, 2, &channels);
        let events = restarted.recover();

        assert_eq!(restarted.phase("pwm1"), Some(Phase::Blocked));
        assert!(
            events.contains(&event("pwm1", ChannelEvent::RaisedToMinimum { duty: 20.0 })),
            "(pwm1 found manual below its minimum): expected the raise | received: {events:?}"
        );
        assert!(
            !events.iter().any(|e| matches!(e.event, ChannelEvent::Released { .. })),
            "(recovery in boot 2): expected no release from boot 1's records | received: {events:?}"
        );
        assert!(channels[0].is_manual(), "(pwm1 mode): expected the mode left as found");
        assert_ne!(channels[0].registers(), (BIOS_MODE, BIOS_DUTY));
        assert_eq!(channels[0].registers().0, before.0);
    }

    #[test]
    fn a_restart_never_leaves_a_fan_below_its_minimum_duty_on_the_way() {
        let (store, channels, log) = crashed_while_controlling();
        // The crash left pwm1 at 5 %, below its minimum of 20.
        channels[0].leave_manual_at(5.0);
        let mut restarted = restarted_controller(&store, &channels);
        log.clear();
        let events = restarted.recover();

        assert!(events.contains(&event("pwm1", ChannelEvent::RaisedToMinimum { duty: 20.0 })));
        let entries = log.entries();
        let raise = entries.iter().position(|entry| entry == "pwm1: set_duty(20)").unwrap();
        let restore = entries.iter().position(|entry| entry == "pwm1: restore").unwrap();
        assert!(raise < restore, "raised first, then handed back: {entries:?}");
        // The one duty written in manual mode after the crash is the minimum:
        // never anything lower on the way to the BIOS.
        let after_crash: Vec<f64> = channels[0].manual_duties().into_iter().skip(1).collect();
        assert_eq!(
            after_crash,
            [f64::from(raw_duty(20.0)) / 2.55],
            "(pwm1 duties in manual mode after the crash): expected only the 20 % minimum"
        );
    }

    #[test]
    fn a_restart_without_a_stored_original_never_records_manual_mode_as_the_original() {
        let log = EventLog::default();
        let store = FakeOriginalStore::new(&log);
        let channels = vec![
            FakeFanChannel::new("pwm1", &log),
            FakeFanChannel::new("pwm2", &log),
            FakeFanChannel::new("pwm3", &log),
        ];
        // Manual mode at 10 % with no record: the crashed program's, or another
        // tool's. pwm1's minimum is 20.
        channels[0].leave_manual_at(10.0);
        let mut restarted = restarted_controller(&store, &channels);
        let events = restarted.recover();

        assert_eq!(
            events,
            [
                event("pwm1", ChannelEvent::RaisedToMinimum { duty: 20.0 }),
                event("pwm1", ChannelEvent::Blocked { problem: blocked_reason(10) }),
            ],
            "(recovery of a manual channel with no record): expected it raised, then blocked"
        );
        assert_eq!(restarted.phase("pwm1"), Some(Phase::Blocked));
        assert_eq!(
            channels[0].registers().1,
            raw_duty(20.0),
            "(pwm1 after recovery): expected the duty held at the 20 % minimum"
        );
        assert_eq!(channels[1].registers(), (BIOS_MODE, BIOS_DUTY), "BIOS channels are untouched");

        // Good sensors for a long time: still never controlled, never saved.
        for _ in 0..20 {
            restarted.tick(&good(), 1.0);
        }
        assert_eq!(restarted.phase("pwm1"), Some(Phase::Blocked));
        assert_eq!(store.record("pwm1"), None, "manual mode was never saved as an original");
        assert!(!log.entries().iter().any(|entry| entry == "pwm1: read_original"));
        // A stop leaves the blocked channel as found.
        restarted.stop();
        assert!(channels[0].is_manual());
    }

    #[test]
    fn a_channel_found_in_manual_mode_at_takeover_is_blocked_and_never_saved() {
        // No `recover` here: the channel was under the BIOS when the
        // controller started (after a resume, say) and another tool set
        // manual mode before the third good reading.
        let mut rig = rig();
        rig.channels[0].leave_manual_at(30.0);
        let events = tick(&mut rig, &good(), 3);

        assert_eq!(
            rig.controller.phase("pwm1"),
            Some(Phase::Blocked),
            "(takeover of a manual channel): expected Blocked | received: {:?}",
            rig.controller.phase("pwm1")
        );
        assert!(
            events.contains(&event("pwm1", ChannelEvent::Blocked { problem: blocked_reason(30) })),
            "(takeover of a manual channel): expected pwm1 reported blocked at 30 % | received: {events:?}"
        );
        assert_eq!(
            rig.store.record("pwm1"),
            None,
            "(takeover of a manual channel): expected no saved original | received a record"
        );
        let entries = rig.log.entries();
        assert!(
            !entries.iter().any(|entry| entry.starts_with("pwm1: take_manual")),
            "pwm1 was taken: {entries:?}"
        );
        assert_eq!(rig.controller.phase("pwm2"), Some(Phase::Manual), "other channels run");

        // Ticks keep leaving it alone, and a stop writes none of its registers.
        let before = rig.channels[0].registers();
        tick(&mut rig, &good(), 5);
        rig.controller.stop();
        assert_eq!(rig.channels[0].registers(), before, "a blocked channel is left as found");
        assert_eq!(rig.store.record("pwm1"), None);
    }

    #[test]
    fn a_manual_channel_found_at_takeover_below_its_minimum_is_raised_then_blocked() {
        let mut rig = rig();
        rig.channels[0].leave_manual_at(10.0);
        let events = tick(&mut rig, &good(), 3);
        assert!(events.contains(&event("pwm1", ChannelEvent::RaisedToMinimum { duty: 20.0 })));
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::Blocked));
        assert_eq!(
            rig.channels[0].registers().1,
            raw_duty(20.0),
            "(pwm1 found at 10 %): expected the duty raised to the 20 % minimum"
        );
        assert_eq!(rig.store.record("pwm1"), None);
    }

    #[test]
    fn a_channel_whose_state_cannot_be_read_at_takeover_is_not_saved_or_taken() {
        let mut rig = rig();
        rig.channels[0].make_fail(FanOperation::ReadState);
        let events = tick(&mut rig, &good(), 3);
        assert_eq!(
            problems(&events),
            [
                "pwm1: reading the channel state: (fake channel pwm1): expected the operation to work | received: an injected ReadState failure"
            ],
            "(takeover with an unreadable state): expected the one problem of pwm1"
        );
        assert_eq!(rig.store.record("pwm1"), None, "nothing is saved without knowing the mode");
        assert_eq!(rig.channels[0].registers(), (BIOS_MODE, BIOS_DUTY));
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::Bios), "retried on the next tick");

        rig.channels[0].make_work(FanOperation::ReadState);
        tick(&mut rig, &good(), 1);
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::Manual));
    }

    #[test]
    fn a_manual_channel_at_or_above_its_minimum_is_left_at_its_duty() {
        let log = EventLog::default();
        let store = FakeOriginalStore::new(&log);
        let channels = [FakeFanChannel::new("pwm1", &log)];
        channels[0].leave_manual_at(60.0);
        let plan = plan_for(1, TemperatureSource::single("cpu"));
        let mut restarted = FanController::new(
            FailSafePolicy::default(),
            Box::new(store),
            vec![(plan, channels[0].duplicate())],
        )
        .unwrap();
        let events = restarted.recover();
        assert!(!events.iter().any(|e| matches!(e.event, ChannelEvent::RaisedToMinimum { .. })));
        assert_eq!(
            channels[0].registers().1,
            raw_duty(60.0),
            "(pwm1 found at 60 %, above its minimum): expected the duty left as found"
        );
        assert_eq!(restarted.phase("pwm1"), Some(Phase::Blocked));
    }

    #[test]
    fn a_controller_that_skips_recovery_still_uses_the_stored_original() {
        let (store, channels, log) = crashed_while_controlling();
        let mut restarted = restarted_controller(&store, &channels);
        log.clear();
        for _ in 0..3 {
            restarted.tick(&good(), 1.0);
        }
        let entries = log.entries();
        assert!(!entries.contains(&"pwm1: read_original".to_owned()), "{entries:?}");
        assert!(!entries.contains(&"store.save pwm1".to_owned()), "{entries:?}");
        restarted.stop();
        assert!(
            channels.iter().all(|c| c.registers() == (BIOS_MODE, BIOS_DUTY)),
            "the BIOS registers come back, not the crashed manual state"
        );
    }

    #[test]
    fn a_channel_that_was_never_taken_over_is_untouched_by_recovery() {
        let mut rig = rig();
        assert!(rig.controller.recover().is_empty());
        assert!(rig.log.entries().is_empty());
        assert!(all_bios(&rig));
    }

    /// A controller whose only channel is `pwm` of the board, restore-only:
    /// the shape of a channel the plan has no curve for.
    fn restore_only_controller(
        store: &FakeOriginalStore,
        channel: &FakeFanChannel,
        pwm: u8,
    ) -> FanController {
        let plan =
            on_test_board_channel(pwm, |channel| ChannelPlan::restore_only(channel).unwrap());
        FanController::new(
            FailSafePolicy::default(),
            Box::new(store.clone()),
            vec![(plan, channel.duplicate())],
        )
        .unwrap()
    }

    #[test]
    fn a_restore_only_channel_is_handed_back_by_recovery_and_never_taken_over() {
        let (store, channels, log) = crashed_while_controlling();
        let mut restarted = restore_only_controller(&store, &channels[1], 2);
        log.clear();
        let events = restarted.recover();

        assert_eq!(
            channels[1].registers(),
            (BIOS_MODE, BIOS_DUTY),
            "(recovery): expected pwm2 back with the BIOS | received a channel still in manual mode"
        );
        assert_eq!(store.record("pwm2"), None, "the record is cleared once restored");
        assert_eq!(
            store.record("pwm1"),
            Some(bios_original()),
            "(pwm1 record): expected a channel nobody visits to keep its record"
        );
        assert_eq!(
            events,
            [event("pwm2", ChannelEvent::Released { reason: ReleaseReason::Recovery })],
            "(recovery of a restore-only channel): expected one release and nothing else"
        );
        assert_eq!(restarted.phase("pwm2"), Some(Phase::Bios));

        // Good sensors for a long time: the channel is never read for an
        // original, never written and never taken.
        log.clear();
        for _ in 0..10 {
            restarted.tick(&good(), 1.0);
        }
        assert!(
            log.entries().is_empty(),
            "(restore-only channel): expected no I/O | {:?}",
            log.entries()
        );
        assert_eq!(restarted.phase("pwm2"), Some(Phase::Bios));
    }

    #[test]
    fn a_restore_only_channel_that_cannot_be_restored_stays_pending_and_is_retried_every_tick() {
        let (store, channels, _log) = crashed_while_controlling();
        channels[0].make_fail(FanOperation::Restore);
        let mut restarted = restore_only_controller(&store, &channels[0], 1);
        let events = restarted.recover();
        assert_eq!(
            problems(&events),
            [restore_failure("pwm1")],
            "(recovery with a failing restore): expected the one problem of pwm1"
        );
        assert_eq!(
            restarted.phase("pwm1"),
            Some(Phase::ReleasePending),
            "a channel still in manual mode is not reported as the BIOS's"
        );
        assert_eq!(
            store.record("pwm1"),
            Some(bios_original()),
            "(pwm1 record): expected the record kept for the retry"
        );
        assert!(channels[0].is_manual());

        channels[0].make_work(FanOperation::Restore);
        let events = restarted.tick(&good(), 1.0);
        assert_eq!(
            events,
            [event("pwm1", ChannelEvent::Released { reason: ReleaseReason::Retry })],
            "(tick after the fault is gone): expected only the retried release"
        );
        assert_eq!(channels[0].registers(), (BIOS_MODE, BIOS_DUTY));
        assert_eq!(store.record("pwm1"), None);
    }

    const HANDED_BACK_WITHOUT_WAITING: &str = "pwm2: another program is holding the hardware bus, so SysPilot handed the fan back to the BIOS without waiting for it";

    #[test]
    fn the_note_of_a_restore_without_the_mutex_clears_when_the_bus_gets_the_mutex_again() {
        // A channel with no curve is never attempted again, so no event of its
        // own would replace the note: the bus getting the mutex for any
        // channel does.
        let (store, channels, log) = crashed_while_controlling();
        channels[1].hold_the_bus(true);
        let mut restarted = restore_only_controller(&store, &channels[1], 2);
        let events = restarted.recover();
        assert_eq!(
            status_texts(&events, "pwm2").last().map(String::as_str),
            Some(HANDED_BACK_WITHOUT_WAITING)
        );
        assert_eq!(restarted.phase("pwm2"), Some(Phase::Bios), "setup");

        log.clear();
        for _ in 0..3 {
            let events = restarted.tick(&good(), 1.0);
            assert!(events.is_empty(), "(no attempt got the mutex): expected no news | {events:?}");
        }
        channels[1].release_the_bus();
        let events = restarted.tick(&good(), 1.0);
        assert!(
            events.is_empty(),
            "(released but not yet attempted): expected no news | {events:?}"
        );

        channels[1].another_channel_gets_the_mutex();
        let events = restarted.tick(&good(), 1.0);
        assert_eq!(
            events,
            [event(
                "pwm2",
                ChannelEvent::ProblemCleared { problem: FanProblem::HandedBackWithoutBus }
            )],
            "(an attempt got the mutex): expected the note withdrawn"
        );
        assert!(restarted.tick(&good(), 1.0).is_empty(), "(a later tick): expected it said once");
        assert!(
            log.entries().is_empty(),
            "(restore-only channel): expected no I/O | {:?}",
            log.entries()
        );
    }

    #[test]
    fn a_restore_through_the_mutex_leaves_no_note_to_clear() {
        let (store, channels, _log) = crashed_while_controlling();
        let mut restarted = restore_only_controller(&store, &channels[1], 2);
        restarted.recover();
        channels[1].another_channel_gets_the_mutex();
        let events = restarted.tick(&good(), 1.0);
        assert!(events.is_empty(), "(a restore through the mutex): expected no news | {events:?}");
    }

    #[test]
    fn taking_control_drops_the_note_without_a_second_clearing() {
        let mut rig = controlled();
        rig.channels[0].hold_the_bus(true);
        rig.controller.suspend();
        rig.channels[0].release_the_bus();
        rig.controller.resume();
        // The resume needs three good readings before control, and the one
        // that takes it is itself an attempt at the mutex, after the check.
        let events = tick(&mut rig, &good(), 3);

        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::Manual), "setup");
        assert!(
            events.iter().all(|event| !matches!(event.event, ChannelEvent::ProblemCleared { .. })),
            "(note when control is retaken): expected the takeover to clear it, not a withdrawal | {events:?}"
        );
    }

    // -- Failures while taking control -----------------------------------

    #[test]
    fn a_store_that_cannot_save_prevents_any_write() {
        let mut rig = rig();
        rig.store.make_fail(StoreOperation::Save);
        let events = tick(&mut rig, &good(), 3);
        assert_eq!(
            problems(&events),
            ["pwm1", "pwm2", "pwm3"].map(|channel| format!(
                "{channel}: saving the original registers: (original store): expected the record to be read or written | received: an injected Save failure"
            )),
            "(takeover with a store that can't save): expected one problem per channel"
        );
        assert!(!rig.log.entries().iter().any(|entry| entry.contains("take_manual")));
        assert!(all_bios(&rig));
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::Bios));
    }

    #[test]
    fn a_store_that_cannot_load_prevents_any_write() {
        // Only a channel in manual mode needs its stored original.
        let mut rig = rig();
        for channel in &rig.channels {
            channel.leave_manual_at(60.0);
        }
        rig.store.make_fail(StoreOperation::Load);
        let events = tick(&mut rig, &good(), 3);
        assert_eq!(
            problems(&events),
            ["pwm1", "pwm2", "pwm3"].map(|channel| format!(
                "{channel}: reading the stored original: (original store): expected the record to be read or written | received: an injected Load failure"
            )),
            "(takeover with a store that can't load): expected one problem per channel"
        );
        assert!(rig.log.entries().is_empty());
    }

    #[test]
    fn an_unreadable_channel_prevents_any_write() {
        let mut rig = rig();
        rig.channels[0].make_fail(FanOperation::ReadOriginal);
        let events = tick(&mut rig, &good(), 3);
        assert_eq!(
            problems(&events),
            [
                "pwm1: reading the original registers: (fake channel pwm1): expected the operation to work | received: an injected ReadOriginal failure"
            ],
            "(takeover with an unreadable channel): expected the one problem of pwm1"
        );
        assert_eq!(rig.store.record("pwm1"), None);
        assert_eq!(rig.channels[0].registers(), (BIOS_MODE, BIOS_DUTY));
        assert_eq!(rig.controller.phase("pwm2"), Some(Phase::Manual), "other channels carry on");
    }

    #[test]
    fn a_failed_takeover_restores_what_may_have_been_written() {
        let mut rig = rig();
        rig.channels[0].make_fail(FanOperation::TakeManual);
        let events = tick(&mut rig, &good(), 3);
        assert_eq!(
            problems(&events),
            [
                "pwm1: taking manual control: (fake channel pwm1): expected the operation to work | received: an injected TakeManual failure"
            ],
            "(failed takeover): expected the one problem of pwm1"
        );
        let entries = rig.log.entries();
        let take = entries.iter().position(|entry| entry.starts_with("pwm1: take_manual")).unwrap();
        let restore = entries.iter().position(|entry| entry == "pwm1: restore").unwrap();
        assert!(take < restore, "{entries:?}");
        assert_eq!(rig.store.record("pwm1"), None);
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::Bios));
    }

    #[test]
    fn a_failed_duty_write_hands_the_channel_back_to_the_bios() {
        let mut rig = controlled();
        rig.channels[0].make_fail(FanOperation::SetDuty);
        let events = rig.controller.tick(&good(), 1.0);
        assert_eq!(
            problems(&events),
            [
                "pwm1: setting the duty: (fake channel pwm1): expected the operation to work | received: an injected SetDuty failure"
            ],
            "(failed duty write): expected the one problem of pwm1"
        );
        assert_eq!(rig.channels[0].registers(), (BIOS_MODE, BIOS_DUTY));
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::Bios));
        assert_eq!(rig.controller.phase("pwm2"), Some(Phase::Manual), "others carry on");
    }

    // -- Construction ----------------------------------------------------

    #[test]
    fn the_policy_refuses_values_that_would_disable_the_fail_safe() {
        let cases = [
            (
                FailSafePolicy { faults_before_fail_safe: 0, ..FailSafePolicy::default() },
                "faults-before-fail-safe of 1 or more | received: 0",
            ),
            (
                FailSafePolicy { good_readings_before_control: 0, ..FailSafePolicy::default() },
                "good-readings-before-control of 1 or more | received: 0",
            ),
            (
                FailSafePolicy { max_seconds_between_ticks: 0.0, ..FailSafePolicy::default() },
                "max-seconds-between-ticks above 0 | received: 0",
            ),
            (
                FailSafePolicy { max_seconds_between_ticks: f64::NAN, ..FailSafePolicy::default() },
                "max-seconds-between-ticks above 0 | received: NaN",
            ),
        ];
        for (policy, detail) in cases {
            let log = EventLog::default();
            let error = FanController::new(policy, Box::new(FakeOriginalStore::new(&log)), vec![])
                .err()
                .expect("the policy should be refused");
            assert_eq!(error.to_string(), format!("(fan controller): expected {detail}"));
        }
    }

    #[test]
    fn the_default_policy_reacts_to_the_first_failure_and_waits_for_three_good_readings() {
        let policy = FailSafePolicy::default();
        assert_eq!(policy.faults_before_fail_safe, 1);
        assert_eq!(policy.good_readings_before_control, 3);
        assert_eq!(policy.max_seconds_between_ticks, 15.0);
    }

    #[test]
    fn a_channel_listed_twice_is_refused() {
        let log = EventLog::default();
        let store = FakeOriginalStore::new(&log);
        let channel = FakeFanChannel::new("pwm1", &log);
        let plans = (0..2)
            .map(|_| (plan_for(1, TemperatureSource::single("cpu")), channel.duplicate()))
            .collect();
        let error = FanController::new(FailSafePolicy::default(), Box::new(store), plans)
            .err()
            .expect("a repeated channel should be refused");
        assert_eq!(
            error.to_string(),
            "(fan controller): expected each channel listed once | received: `pwm1` twice"
        );
    }

    #[test]
    fn a_plan_takes_its_minimum_duty_and_id_from_the_board_channel() {
        let plan = plan_for(2, TemperatureSource::single("gpu"));
        assert_eq!(plan.id(), "pwm2");
        assert_eq!(plan.minimum_duty(), 30.0);
        let refused = plan_with_tuning(
            2,
            TemperatureSource::single("gpu"),
            Tuning { hysteresis: -1.0, ..NO_RAMP },
        );
        assert_eq!(
            refused.err().expect("a negative hysteresis should be refused").to_string(),
            "(fan curve settings): expected a hysteresis of 0 °C or more | received: -1"
        );
    }

    #[test]
    fn an_unknown_channel_has_no_phase() {
        assert_eq!(rig().controller.phase("pwm9"), None);
    }

    #[test]
    fn the_store_error_names_what_failed() {
        assert_eq!(
            StoreError("disk full".into()).to_string(),
            "(original store): expected the record to be read or written | received: disk full"
        );
    }

    // -- Rule 6: a bus another program won't release ----------------------

    /// The channel's problem text of the events, or the reason of a
    /// fail-safe event, which the status shows the same way.
    fn status_texts(events: &[Event], channel: &str) -> Vec<String> {
        events
            .iter()
            .filter(|event| event.channel == channel)
            .filter_map(|event| match &event.event {
                ChannelEvent::Problem { problem } | ChannelEvent::FailSafe { problem } => {
                    Some(format!("{channel}: {problem}"))
                }
                _ => None,
            })
            .collect()
    }

    fn log_has(rig: &Rig, entry: &str) -> bool {
        rig.log.entries().iter().any(|logged| logged == entry)
    }

    #[test]
    fn a_restore_past_a_bus_held_for_long_goes_without_the_mutex_and_says_so() {
        let mut rig = controlled();
        rig.channels[0].hold_the_bus(true);
        let events = rig.controller.stop();

        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::Bios), "{events:?}");
        assert_eq!(rig.channels[0].registers(), (BIOS_MODE, BIOS_DUTY));
        assert_eq!(rig.store.record("pwm1"), None, "the record is cleared once it is back");
        let attempts: Vec<String> = rig
            .log
            .entries()
            .into_iter()
            .filter(|entry| entry.starts_with("pwm1: restore"))
            .collect();
        assert_eq!(
            attempts,
            ["pwm1: restore", "pwm1: restore_without_bus_mutex"],
            "(restore): expected the mutex tried first, then the write without it"
        );
        let texts = status_texts(&events, "pwm1");
        assert_eq!(
            texts,
            [
                "pwm1: another program is holding the hardware bus, so SysPilot handed the fan back to the BIOS without waiting for it"
            ],
            "(status text): expected one sentence naming the other program and the hand-back"
        );
        // The problem comes after `Released`, which clears a channel's problem.
        let released = events
            .iter()
            .position(|e| e.channel == "pwm1" && matches!(e.event, ChannelEvent::Released { .. }));
        let problem = events
            .iter()
            .position(|e| e.channel == "pwm1" && matches!(e.event, ChannelEvent::Problem { .. }));
        assert!(released < problem, "(event order): expected Released before Problem | {events:?}");
    }

    #[test]
    fn a_restore_before_the_bus_has_been_held_long_enough_stays_pending() {
        let mut rig = controlled();
        rig.channels[0].hold_the_bus(false);
        let events = rig.controller.stop();

        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::ReleasePending));
        assert!(rig.channels[0].is_manual(), "nothing was written to the channel");
        assert_eq!(
            rig.store.record("pwm1"),
            Some(bios_original()),
            "(pwm1 record): expected the record kept"
        );
        assert!(
            status_texts(&events, "pwm1").iter().all(|text| !text.contains("without waiting")),
            "(status text): expected no claim of a write without the mutex | {events:?}"
        );
    }

    #[test]
    fn a_restore_that_fails_for_another_reason_is_not_repeated_without_the_mutex() {
        let mut rig = controlled();
        rig.channels[0].make_fail(FanOperation::Restore);
        rig.controller.stop();

        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::ReleasePending));
        assert!(
            !log_has(&rig, "pwm1: restore_without_bus_mutex"),
            "(restore): expected the mutex to be bypassed for contention only | {:?}",
            rig.log.entries()
        );
    }

    #[test]
    fn a_restore_that_fails_even_without_the_mutex_still_holds_full_duty_without_it() {
        let mut rig = controlled();
        rig.channels[0].hold_the_bus(true);
        rig.channels[0].make_fail(FanOperation::RestoreWithoutBusMutex);
        let events = rig.controller.stop();

        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::ReleasePending));
        assert_eq!(
            rig.store.record("pwm1"),
            Some(bios_original()),
            "(pwm1 record): expected the record kept"
        );
        assert!(rig.channels[0].is_manual());
        assert_eq!(rig.channels[0].registers().1, 255, "held at full duty");
        let texts = status_texts(&events, "pwm1");
        let expected = format!(
            "pwm1: held at 100 % until the BIOS registers are written back: restoring the BIOS registers: (fake channel pwm1): expected the operation to work | received: an injected RestoreWithoutBusMutex failure; {FULL_DUTY_WITHOUT_BUS_NOTE}"
        );
        assert!(
            texts.contains(&expected),
            "(status text): expected the full-speed hold to say it went without the mutex | received: {texts:?}"
        );
    }

    #[test]
    fn a_sensor_fail_safe_writes_full_duty_without_the_mutex_when_the_bus_is_held_for_long() {
        let mut rig = controlled();
        rig.channels[0].hold_the_bus(true);
        let events = rig.controller.tick(&readings(None, Some(50.0)), 1.0);

        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::FailSafe));
        assert_eq!(rig.channels[0].registers().1, 255);
        let texts = status_texts(&events, "pwm1");
        let fault = SourceFault::NoReading { sensor: "cpu".to_owned() };
        assert_eq!(
            texts,
            [format!("pwm1: {fault}; {FULL_DUTY_WITHOUT_BUS_NOTE}")],
            "(status text): expected the fail-safe to say it went without the mutex"
        );
    }

    #[test]
    fn a_sensor_fail_safe_before_the_bus_has_been_held_long_enough_is_not_written_around_it() {
        let mut rig = controlled();
        let curve_duty = rig.channels[0].registers().1;
        rig.channels[0].hold_the_bus(false);
        rig.controller.tick(&readings(None, Some(50.0)), 1.0);

        assert_eq!(rig.channels[0].registers().1, curve_duty, "nothing reached the chip");
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::ReleasePending));
    }

    #[test]
    fn a_suspend_and_a_resume_each_make_every_channel_forget_the_bus_contention() {
        let mut rig = controlled();
        assert!(
            rig.channels.iter().all(|channel| channel.contention_forgotten() == 0),
            "setup: nothing forgotten yet"
        );
        rig.controller.suspend();
        assert!(
            rig.channels.iter().all(|channel| channel.contention_forgotten() == 1),
            "(suspend): expected each channel to forget the contention once"
        );
        rig.controller.resume();
        assert!(
            rig.channels.iter().all(|channel| channel.contention_forgotten() == 2),
            "(resume): expected each channel to forget the contention again"
        );
    }

    #[test]
    fn a_suspend_forgets_the_contention_after_its_own_release_has_used_it() {
        let mut rig = controlled();
        rig.channels[0].hold_the_bus(true);
        rig.controller.suspend();

        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::Bios));
        assert_eq!(rig.channels[0].registers(), (BIOS_MODE, BIOS_DUTY));
        assert_eq!(
            rig.channels[0].contention_forgotten(),
            1,
            "(suspend): expected the release to run before the contention is forgotten"
        );
    }

    #[test]
    fn a_curve_write_is_refused_on_a_held_bus_even_when_the_bypass_is_allowed() {
        let mut rig = controlled();
        let duties_before = rig.channels[0].manual_duties();
        rig.log.clear();
        rig.channels[0].hold_the_bus(true);
        let events = rig.controller.tick(&readings(Some(70.0), Some(50.0)), 1.0);

        assert_eq!(
            rig.channels[0].manual_duties(),
            duties_before,
            "(curve write): expected no duty written around the mutex"
        );
        assert!(
            problems(&events).iter().any(|text| text.starts_with("pwm1: setting the duty")),
            "(curve write): expected the refused write reported | {events:?}"
        );
        assert!(
            !log_has(&rig, "pwm1: full_duty_without_bus_mutex"),
            "(curve write): expected the only bypass to be the hand-back | {:?}",
            rig.log.entries()
        );
    }

    #[test]
    fn taking_control_and_reading_stay_refused_on_a_held_bus_even_when_the_bypass_is_allowed() {
        let mut rig = rig();
        rig.channels[0].hold_the_bus(true);
        let events = tick(&mut rig, &good(), 3);

        assert!(rig.channels[0].registers() == (BIOS_MODE, BIOS_DUTY), "nothing was written");
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::Bios));
        assert!(
            problems(&events)
                .iter()
                .any(|text| text.starts_with("pwm1: reading the channel state")),
            "(takeover): expected the refused read reported | {events:?}"
        );
        assert!(
            !rig.log.entries().iter().any(|entry| entry.contains("without_bus_mutex")),
            "(takeover): expected no write around the mutex | {:?}",
            rig.log.entries()
        );
    }

    #[test]
    fn a_full_duty_hold_is_not_written_around_the_mutex_for_a_channel_the_bios_has_again() {
        // The restore got through, only clearing the record failed: the
        // channel is back with the BIOS, and the duty register holds the
        // value restored into it, which a write without a look at the mode
        // would overwrite.
        let mut rig = controlled();
        rig.channels[0].hold_the_bus(true);
        rig.store.make_fail(StoreOperation::Clear);
        rig.controller.stop();

        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::ReleasePending));
        assert_eq!(rig.channels[0].registers(), (BIOS_MODE, BIOS_DUTY));
        assert!(
            !log_has(&rig, "pwm1: full_duty_without_bus_mutex"),
            "(full duty hold): expected no write around the mutex | {:?}",
            rig.log.entries()
        );
    }

    /// What a restore would write back for a BIOS channel.
    fn bios_original() -> ControlSnapshot {
        ControlSnapshot { registers: vec![(DUTY_REGISTER, BIOS_DUTY), (MODE_REGISTER, BIOS_MODE)] }
    }

    /// A channel that nothing can be written to except around the mutex, and
    /// not even that for the restore: the full-duty hold is the only write
    /// the controller can still try.
    fn leave_only_the_full_duty_write_to_try(channel: &FakeFanChannel) {
        channel.make_contended(FanOperation::Restore);
        channel.make_contended(FanOperation::SetDuty);
        channel.make_fail(FanOperation::RestoreWithoutBusMutex);
        channel.allow_the_bypass();
    }

    #[test]
    fn a_takeover_refused_for_contention_never_leads_to_a_full_duty_write_around_the_mutex() {
        // The takeover's write found the mutex held, so nothing was written and
        // the BIOS still has the channel; the restore then failed too. A write
        // of full duty that doesn't read the mode would land on the duty
        // register the BIOS runs.
        let mut rig = rig();
        rig.channels[0].make_contended(FanOperation::TakeManual);
        leave_only_the_full_duty_write_to_try(&rig.channels[0]);
        tick(&mut rig, &good(), 3);
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::ReleasePending), "setup");
        rig.controller.stop();

        assert_eq!(
            rig.channels[0].registers(),
            (BIOS_MODE, BIOS_DUTY),
            "(channel the BIOS runs): expected nothing written"
        );
        assert!(
            !log_has(&rig, "pwm1: full_duty_without_bus_mutex"),
            "(full duty hold): expected no write around the mutex | {:?}",
            rig.log.entries()
        );
    }

    #[test]
    fn a_stored_record_the_restore_refuses_on_a_channel_the_bios_runs_gets_no_full_duty_write_around_the_mutex()
     {
        // A restore that fails before writing anything (a record that holds
        // another channel's registers, say) says nothing about the mode.
        let mut rig = rig();
        rig.store.clone().save("pwm1", &bios_original()).unwrap();
        // An unreadable mode: a read that says the BIOS has it restores nothing.
        rig.channels[0].make_fail(FanOperation::ReadState);
        rig.channels[0].make_fail(FanOperation::Restore);
        leave_only_the_full_duty_write_to_try(&rig.channels[0]);
        rig.controller.recover();
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::ReleasePending), "setup");
        rig.controller.stop();

        assert_eq!(rig.channels[0].registers(), (BIOS_MODE, BIOS_DUTY));
        assert!(
            !log_has(&rig, "pwm1: full_duty_without_bus_mutex"),
            "(full duty hold): expected no write around the mutex | {:?}",
            rig.log.entries()
        );
    }

    #[test]
    fn a_channel_found_in_manual_mode_by_recovery_is_held_at_full_duty_around_the_mutex() {
        let mut rig = rig();
        rig.store.clone().save("pwm1", &bios_original()).unwrap();
        rig.channels[0].leave_manual_at(30.0);
        leave_only_the_full_duty_write_to_try(&rig.channels[0]);
        rig.controller.recover();
        rig.controller.stop();

        assert!(rig.channels[0].is_manual());
        assert_eq!(rig.channels[0].registers().1, 255, "held at full duty");
        assert!(
            log_has(&rig, "pwm1: full_duty_without_bus_mutex"),
            "(channel found in manual mode): expected the full duty hold around the mutex | received: {:?}",
            rig.log.entries()
        );
    }

    #[test]
    fn a_takeover_that_fails_for_another_reason_may_have_reached_the_mode_and_is_held_as_manual() {
        let mut rig = rig();
        rig.channels[0].make_fail(FanOperation::TakeManual);
        leave_only_the_full_duty_write_to_try(&rig.channels[0]);
        tick(&mut rig, &good(), 3);
        rig.controller.stop();

        assert!(
            log_has(&rig, "pwm1: full_duty_without_bus_mutex"),
            "(takeover failed mid-way): expected the channel held at full duty | {:?}",
            rig.log.entries()
        );
    }

    #[test]
    fn the_panic_path_also_restores_past_a_bus_held_for_long() {
        let rig = controlled();
        rig.channels[0].hold_the_bus(true);
        let release = rig.controller.panic_release();

        assert!(release.release(), "(panic path): expected every channel restored");
        assert_eq!(
            rig.channels[0].registers(),
            (BIOS_MODE, BIOS_DUTY),
            "(pwm1 after the panic path on a held bus): expected the BIOS registers"
        );
        assert_eq!(rig.store.record("pwm1"), None, "the record is cleared");
    }

    #[test]
    fn a_bus_that_is_free_again_restores_normally() {
        let mut rig = controlled();
        rig.channels[0].hold_the_bus(true);
        rig.channels[0].release_the_bus();
        rig.controller.stop();

        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::Bios));
        assert!(
            !log_has(&rig, "pwm1: restore_without_bus_mutex"),
            "(restore on a free bus): expected the mutex used | received: {:?}",
            rig.log.entries()
        );
    }

    // -- Panic path ------------------------------------------------------

    #[test]
    fn the_panic_path_restores_while_the_controller_lock_is_held() {
        // A process that shares the controller behind a lock holds it across
        // a control step's register I/O, and a panic inside the step runs the
        // hook on that thread, lock still held. (The old hook gave up after
        // 250 ms here and left the fans in manual mode.)
        let rig = controlled();
        let Rig { controller, channels, store, .. } = rig;
        let release = controller.panic_release();
        let shared = Arc::new(Mutex::new(controller));
        let step_in_progress = shared.lock().unwrap();

        let started = Instant::now();
        assert!(
            release.release(),
            "(panic path): expected every channel restored with the controller locked"
        );
        assert!(
            started.elapsed() < PANIC_LOCK_WAIT,
            "(panic path): expected no wait for the controller lock | received: {:?}",
            started.elapsed()
        );
        let registers: Vec<_> = channels.iter().map(FakeFanChannel::registers).collect();
        assert_eq!(
            registers,
            vec![(BIOS_MODE, BIOS_DUTY); 3],
            "(panic path): expected every channel back with the BIOS"
        );
        assert_eq!(store.record("pwm1"), None, "the record is cleared");
        drop(step_in_progress);
    }

    #[test]
    fn the_panic_path_restores_even_when_the_controller_lock_is_poisoned() {
        // Panics on a thread, which runs the process-wide hook.
        let _serial = serialize_panic_hook_tests();
        let rig = controlled();
        let Rig { controller, channels, store, .. } = rig;
        let release = controller.panic_release();
        let shared = Arc::new(Mutex::new(controller));
        let poisoner = shared.clone();
        let result = std::thread::spawn(move || {
            let _held = poisoner.lock().unwrap();
            panic!("injected panic while the controller is locked");
        })
        .join();
        assert!(result.is_err() && shared.is_poisoned(), "setup: the mutex is poisoned");

        assert!(
            release.release(),
            "(panic path): expected every channel restored past a poisoned controller lock"
        );
        let registers: Vec<_> = channels.iter().map(FakeFanChannel::registers).collect();
        assert_eq!(
            registers,
            vec![(BIOS_MODE, BIOS_DUTY); 3],
            "(panic path with a poisoned lock): expected every channel back with the BIOS"
        );
        assert_eq!(store.record("pwm1"), None, "the record is cleared");
    }

    #[test]
    fn the_panic_path_with_nothing_taken_writes_nothing_and_only_halts_the_buses() {
        let rig = rig();
        assert!(
            rig.controller.panic_release().release(),
            "(panic path): expected a release with nothing to restore to report success"
        );
        assert_eq!(
            rig.log.entries(),
            ["pwm1: halt_bus", "pwm2: halt_bus", "pwm3: halt_bus"],
            "(panic path with no channel taken): expected the halts and no register or store I/O"
        );
    }

    #[test]
    fn a_channel_nothing_was_taken_on_when_the_panic_path_ran_is_never_taken_after_it() {
        // The controller has not taken anything yet, so the hook has nothing
        // to restore, but a takeover that comes after it is as unwelcome as
        // one that races it: the process is going down, or is no longer to
        // be trusted with a fan.
        let mut rig = rig();
        assert!(rig.controller.panic_release().release());
        rig.log.clear();

        let events = tick(&mut rig, &good(), 3);

        assert_eq!(
            problems(&events),
            ["pwm1", "pwm2", "pwm3"].map(halted_problem_text),
            "(takeover after the panic path): expected the stop of control as the one problem of each channel"
        );
        assert!(
            !events.iter().any(|e| matches!(e.event, ChannelEvent::TookControl { .. })),
            "(takeover after the panic path): expected no report of control taken | received: {events:?}"
        );
        assert!(all_bios(&rig), "the BIOS registers are never overwritten with manual ones");
        assert_eq!(rig.store.record("pwm1"), None, "the record is gone once handed back");
    }

    #[test]
    fn a_restore_retried_by_a_stop_says_again_that_control_stopped() {
        // `Released` clears the channel's problem in the status, and the retry
        // that a stopped controller makes on each tick is no tick of a running
        // one: it has to say it too.
        let mut rig = controlled();
        rig.channels[0].make_fail(FanOperation::Restore);
        assert!(!rig.controller.panic_release().release(), "setup: pwm1's restore fails");
        rig.controller.tick(&good(), 1.0);
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::ReleasePending), "setup: latched");
        rig.controller.stop_without_waiting();
        assert_eq!(
            rig.controller.phase("pwm1"),
            Some(Phase::ReleasePending),
            "setup: the stop's attempt failed too"
        );

        rig.channels[0].make_work(FanOperation::Restore);
        let events = rig.controller.tick(&good(), 1.0);

        let pwm1: Vec<_> = events.iter().filter(|e| e.channel == "pwm1").cloned().collect();
        assert_eq!(
            pwm1,
            [
                event("pwm1", ChannelEvent::Released { reason: ReleaseReason::Retry }),
                halted_problem("pwm1")
            ],
            "(retry after a stop): expected the release, then the stop of control said again"
        );
        assert_eq!(rig.channels[0].registers(), (BIOS_MODE, BIOS_DUTY));
    }

    #[test]
    fn a_suspend_that_hands_a_halted_channel_back_says_again_that_control_stopped() {
        let mut rig = controlled();
        rig.channels[0].make_fail(FanOperation::Restore);
        assert!(!rig.controller.panic_release().release(), "setup: pwm1's restore fails");
        rig.controller.tick(&good(), 1.0);
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::ReleasePending), "setup: latched");

        rig.channels[0].make_work(FanOperation::Restore);
        let events = rig.controller.suspend();

        let pwm1: Vec<_> = events.iter().filter(|e| e.channel == "pwm1").cloned().collect();
        assert_eq!(
            pwm1,
            [
                event("pwm1", ChannelEvent::Released { reason: ReleaseReason::Suspend }),
                halted_problem("pwm1")
            ],
            "(suspend after the restore works): expected the release, then the stop of control said again"
        );
        assert_eq!(rig.channels[0].registers(), (BIOS_MODE, BIOS_DUTY));
    }

    #[test]
    fn a_controller_still_alive_after_a_panic_release_does_not_fight_the_bios() {
        // Unwinding builds (and tests) survive a panic on another thread; the
        // controller then still believes it holds the channels.
        let mut rig = controlled();
        assert!(rig.controller.panic_release().release());
        rig.log.clear();
        let events = rig.controller.tick(&good(), 1.0);
        assert_eq!(
            events,
            ["pwm1", "pwm2", "pwm3"].map(halted_problem),
            "(controller after a panic release): expected the refused duty write of each channel to stop its control, said once"
        );
        assert!(all_bios(&rig), "the BIOS registers are never overwritten with manual ones");
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::Bios));

        // From here on the controller leaves the channels alone: no read, no
        // record, no write, no news (rule 7).
        rig.log.clear();
        let later = tick(&mut rig, &good(), 10);
        assert_eq!(later, [], "(ten ticks after the halt): expected no events");
        assert_eq!(
            rig.log.entries(),
            Vec::<String>::new(),
            "(ten ticks after the halt): expected no register or store I/O"
        );
        // Nothing is left to restore, so a stop writes nothing more.
        rig.controller.stop();
        assert_eq!(
            rig.log.entries(),
            Vec::<String>::new(),
            "(stop after a panic release): expected no register I/O"
        );
    }

    #[test]
    fn the_panic_path_halts_the_bus_before_it_restores_each_channel_it_restores() {
        let rig = controlled();
        rig.log.clear();
        assert!(rig.controller.panic_release().release());

        let entries = rig.log.entries();
        for channel in ["pwm1", "pwm2", "pwm3"] {
            let position = |what: &str| {
                entries.iter().position(|entry| *entry == format!("{channel}: {what}"))
            };
            let (halted, restored) = (position("halt_bus"), position("restore"));
            assert!(
                halted.is_some() && restored.is_some() && halted < restored,
                "({channel}, panic path): expected halt_bus before restore | received: {entries:?}"
            );
        }
    }

    #[test]
    fn a_takeover_the_panic_path_got_ahead_of_is_handed_back_and_never_held_as_manual() {
        // The interleaving: the control thread has saved pwm1's original and
        // is about to write the takeover; a panic on another thread runs its
        // hook to the end first (restore, clear the record); then the write
        // lands. This channel lets it land, as one without the halt would, so
        // the controller's own check after the write is what is left.
        let mut rig = rig();
        rig.channels[0].let_writes_through_a_halted_bus();
        let release = rig.controller.panic_release();
        rig.channels[0].interleave_before_the_takeover_write(move || {
            assert!(release.release(), "(panic path): expected every channel restored");
        });

        let events = tick(&mut rig, &good(), 3);

        assert_eq!(
            rig.channels[0].registers(),
            (BIOS_MODE, BIOS_DUTY),
            "(pwm1 after a takeover that landed behind the panic release): expected the BIOS registers"
        );
        assert_eq!(
            rig.controller.phase("pwm1"),
            Some(Phase::Bios),
            "(pwm1 after a takeover that landed behind the panic release): expected the BIOS phase"
        );
        assert_eq!(rig.store.record("pwm1"), None, "the record is gone once handed back");
        assert!(
            events.contains(&event(
                "pwm1",
                ChannelEvent::Released { reason: ReleaseReason::WriteFailed }
            )),
            "(pwm1): expected the hand-back reported | received: {events:?}"
        );
        assert!(
            !events.iter().any(|e| e.channel == "pwm1" && matches!(e.event, ChannelEvent::TookControl { .. })),
            "(pwm1): expected no report of control taken | received: {events:?}"
        );
        // The others are taken right after pwm1 in the same tick, behind the
        // hook that halted their buses too.
        assert_eq!(
            problems(&events),
            ["pwm1", "pwm2", "pwm3"].map(halted_problem_text),
            "(takeover the panic path got ahead of): expected the stop of control as the one problem of each channel"
        );

        // The channel stays with the BIOS for the session, and a stop after it
        // has nothing to hand back: no pwm1 I/O follows.
        rig.log.clear();
        tick(&mut rig, &good(), 6);
        rig.controller.stop();
        assert!(
            !rig.log.entries().iter().any(|entry| entry.starts_with("pwm1:")),
            "(ticks and a stop after the hand-back): expected no pwm1 I/O | received: {:?}",
            rig.log.entries()
        );
    }

    #[test]
    fn a_takeover_on_a_bus_the_panic_path_halted_is_refused_and_the_channel_stays_with_the_bios() {
        // The same interleaving on a bus that honours the halt.
        let mut rig = rig();
        let release = rig.controller.panic_release();
        rig.channels[0].interleave_before_the_takeover_write(move || {
            assert!(release.release(), "(panic path): expected every channel restored");
        });

        let events = tick(&mut rig, &good(), 3);

        assert_eq!(
            rig.channels[0].registers(),
            (BIOS_MODE, BIOS_DUTY),
            "(pwm1 after a refused takeover): expected the BIOS registers"
        );
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::Bios));
        assert_eq!(rig.store.record("pwm1"), None);
        // pwm2 and pwm3 are taken right after pwm1 in the same tick, behind
        // the hook that halted their buses too.
        assert_eq!(
            problems(&events),
            ["pwm1", "pwm2", "pwm3"].map(halted_problem_text),
            "(refused takeover): expected the stop of control as the one problem of each channel"
        );
        assert!(
            !rig.controller.channels[0].known_manual,
            "(pwm1 after a refusal that wrote nothing): expected the channel not held as manual"
        );
        // And the controller does not try the channel again: no read, no
        // record, no write, no event, however many ticks follow.
        rig.log.clear();
        let later: Vec<_> =
            tick(&mut rig, &good(), 20).into_iter().filter(|e| e.channel == "pwm1").collect();
        assert_eq!(later, [], "(twenty ticks after the refusal): expected no pwm1 events");
        let pwm1_io: Vec<_> =
            rig.log.entries().into_iter().filter(|entry| entry.contains("pwm1")).collect();
        assert_eq!(
            pwm1_io,
            Vec::<String>::new(),
            "(twenty ticks after the refusal): expected no pwm1 register or store I/O"
        );
        assert_eq!(
            rig.channels[0].registers(),
            (BIOS_MODE, BIOS_DUTY),
            "(pwm1 after later ticks): expected the BIOS registers"
        );
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::Bios));
    }

    #[test]
    fn a_fan_the_panic_paths_restore_could_not_hand_back_is_held_at_full_duty_by_a_stop() {
        // The hook halts the bus, then its restore fails: the record is kept
        // and the fan is still in manual mode at the last curve duty. The halt
        // must not stop the one write that makes that safe.
        let mut rig = controlled();
        rig.channels[0].make_fail(FanOperation::Restore);
        assert!(!rig.controller.panic_release().release(), "setup: pwm1's restore fails");
        assert!(rig.channels[0].is_manual(), "setup: pwm1 is still held in manual mode");
        let before = rig.channels[0].registers().1;
        assert_ne!(before, 255, "setup: pwm1 follows its curve below full duty");

        let events = rig.controller.stop_without_waiting();

        assert_eq!(
            rig.channels[0].registers().1,
            255,
            "(pwm1 after a stop on a halted bus whose restore fails): expected 100 %"
        );
        assert!(
            events.contains(&held_at_full_duty("pwm1")),
            "(pwm1): expected the hold at full duty reported | received: {events:?}"
        );
        assert_eq!(rig.controller.phase("pwm1"), Some(Phase::ReleasePending));
        assert_eq!(
            rig.store.record("pwm1"),
            Some(bios_original()),
            "(pwm1 record): expected it kept for the restore that is still due"
        );
    }

    #[test]
    fn a_curve_duty_stays_refused_on_a_halted_bus_and_stops_control_with_a_restore_still_due() {
        // The same state, found by a tick: the curve's duty is refused by the
        // halt, so the controller hands the channel back (it can't yet), holds
        // it at full duty meanwhile, says once that control is over, and tries
        // the restore again on each tick until it goes through.
        let mut rig = controlled();
        rig.channels[0].make_fail(FanOperation::Restore);
        assert!(!rig.controller.panic_release().release(), "setup: pwm1's restore fails");

        let events = rig.controller.tick(&good(), 1.0);
        let pwm1: Vec<_> = events.iter().filter(|e| e.channel == "pwm1").cloned().collect();
        assert_eq!(
            pwm1,
            [
                event("pwm1", ChannelEvent::Problem { problem: restore_failure_problem("pwm1") }),
                held_at_full_duty("pwm1"),
                halted_problem("pwm1"),
            ],
            "(first tick after the halt): expected the failed restore, the hold at full duty and the stop of control"
        );
        assert_eq!(rig.channels[0].registers().1, 255, "held at full duty meanwhile");

        // Still pending: each tick retries the restore and holds the fan at
        // full duty again, since a restore writes the saved duty before it
        // fails on the mode.
        let again = rig.controller.tick(&good(), 1.0);
        let pwm1: Vec<_> = again.iter().filter(|e| e.channel == "pwm1").cloned().collect();
        assert_eq!(
            pwm1,
            [
                event("pwm1", ChannelEvent::Problem { problem: restore_failure_problem("pwm1") }),
                held_at_full_duty("pwm1"),
            ],
            "(second tick, restore still failing): expected the failure again and the hold at full duty"
        );

        rig.channels[0].make_work(FanOperation::Restore);
        let done = rig.controller.tick(&good(), 1.0);
        let pwm1: Vec<_> = done.iter().filter(|e| e.channel == "pwm1").cloned().collect();
        assert_eq!(
            pwm1,
            [
                event("pwm1", ChannelEvent::Released { reason: ReleaseReason::Retry }),
                // After `Released`, which clears a channel's problem.
                halted_problem("pwm1"),
            ],
            "(tick after the restore works): expected the release, then the stop of control said again"
        );
        assert_eq!(rig.channels[0].registers(), (BIOS_MODE, BIOS_DUTY));
        assert_eq!(rig.store.record("pwm1"), None);

        rig.log.clear();
        let later: Vec<_> =
            tick(&mut rig, &good(), 10).into_iter().filter(|e| e.channel == "pwm1").collect();
        assert_eq!(later, [], "(ticks after the hand-back): expected no pwm1 events");
        assert_eq!(
            rig.log.entries().into_iter().filter(|entry| entry.contains("pwm1")).count(),
            0,
            "(ticks after the hand-back): expected no pwm1 I/O | received: {:?}",
            rig.log.entries()
        );
    }

    #[test]
    fn full_duty_is_refused_once_the_panic_paths_restore_went_through_so_the_bios_is_not_fought() {
        // After the hook handed the channels back, a fail-safe of the
        // controller must not write 100 % to the duty registers the BIOS runs.
        // Through the mutex the channel's mode would stop it; the bus stops it
        // too, whatever the mode.
        let mut rig = controlled();
        assert!(rig.controller.panic_release().release());
        rig.log.clear();

        let events = rig.controller.tick(&readings(None, Some(50.0)), 1.0);

        assert_eq!(
            events,
            ["pwm1", "pwm2", "pwm3"].map(halted_problem),
            "(sensor failure after the panic path's restore): expected the stop of control, not a fail-safe"
        );
        assert!(all_bios(&rig), "the BIOS registers are never overwritten");
        assert!(
            !log_has(&rig, "pwm1: full_duty_without_bus_mutex"),
            "(sensor failure after the panic path's restore): expected no write around the mutex | received: {:?}",
            rig.log.entries()
        );
    }

    #[test]
    fn full_duty_around_the_mutex_is_refused_after_a_restore_around_it_though_the_controller_still_thinks_it_holds_the_channel()
     {
        // The controller's own `known_manual` is stale after the hook's
        // restore, and the mutex is still held by another program: the write
        // that doesn't read the mode is what could land on the BIOS registers.
        // The bus knows the restore went through, under its own lock.
        let mut rig = controlled();
        rig.channels[0].hold_the_bus(true);
        assert!(
            rig.controller.panic_release().release(),
            "setup: the restore goes around the mutex"
        );
        assert!(rig.controller.channels[0].known_manual, "setup: the controller doesn't know yet");
        rig.log.clear();

        let events = rig.controller.tick(&readings(None, Some(50.0)), 1.0);

        assert_eq!(
            events,
            ["pwm1", "pwm2", "pwm3"].map(halted_problem),
            "(sensor failure after the panic path's restore around the mutex): expected the stop of control"
        );
        assert!(
            log_has(&rig, "pwm1: full_duty_without_bus_mutex"),
            "(sensor failure): expected the controller to try the write the bus must refuse | received: {:?}",
            rig.log.entries()
        );
        assert_eq!(
            rig.channels[0].registers(),
            (BIOS_MODE, BIOS_DUTY),
            "(pwm1 after the refused write around the mutex): expected the BIOS registers untouched"
        );
    }

    #[test]
    fn the_panic_path_releases_a_channel_that_panicked_halfway_through_taking_control() {
        // The original is kept before the write, so a release restores a
        // channel whose phase never got to Manual.
        let log = EventLog::default();
        let store = FakeOriginalStore::new(&log);
        let channels = [FakeFanChannel::new("pwm1", &log)];
        let plan = plan_for(1, TemperatureSource::single("cpu"));
        let controller = FanController::new(
            FailSafePolicy::default(),
            Box::new(store.clone()),
            vec![(plan, channels[0].duplicate())],
        )
        .unwrap();
        // The state a panic inside take_manual leaves: original saved and held,
        // registers already manual, phase still Bios.
        let original = channels[0].clone().read_original().unwrap();
        controller.channels[0].original.set(Some(original));
        channels[0].leave_manual_at(10.0);
        assert!(
            controller.panic_release().release(),
            "(panic path): expected the half-taken channel restored"
        );
        assert_eq!(
            channels[0].registers(),
            (BIOS_MODE, BIOS_DUTY),
            "(pwm1 after a panic halfway through the takeover): expected the BIOS registers"
        );
        assert_eq!(store.record("pwm1"), None, "the record is cleared");
    }

    #[test]
    fn the_panic_path_gives_up_instead_of_waiting_forever_on_a_channel_it_cannot_reach() {
        let rig = controlled();
        let release = rig.controller.panic_release();
        // Another panic's hook (or a stuck one) is using the channel's handle.
        let busy = release.channels[0].io.lock().unwrap();
        let started = Instant::now();
        assert!(
            !release.release_within(Duration::from_millis(30)),
            "(panic path): expected a refusal to wait forever on a held handle"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "(panic path): expected the give-up within 5 s | received: {:?}",
            started.elapsed()
        );
        assert!(rig.channels[0].is_manual(), "the unreachable channel is untouched");
        assert_eq!(
            rig.store.record("pwm1"),
            Some(bios_original()),
            "(pwm1 record): expected it to stay for the next start"
        );
        assert_eq!(rig.channels[1].registers(), (BIOS_MODE, BIOS_DUTY), "the others are restored");
        drop(busy);

        assert!(release.release(), "a later attempt restores it");
        assert!(all_bios(&rig));
    }

    #[test]
    fn a_failed_panic_restore_keeps_the_record_and_never_panics() {
        let rig = controlled();
        rig.channels[0].make_fail(FanOperation::Restore);
        assert!(
            !rig.controller.panic_release().release(),
            "(panic path): expected a failed restore reported as incomplete"
        );
        assert!(rig.channels[0].is_manual());
        assert_eq!(
            rig.store.record("pwm1"),
            Some(bios_original()),
            "(pwm1 record): expected it kept for the next start to restore"
        );
        assert_eq!(rig.channels[1].registers(), (BIOS_MODE, BIOS_DUTY), "the others are restored");
    }

    #[test]
    fn an_installed_panic_hook_restores_the_fans_during_a_control_step_and_chains_on() {
        let _serial = serialize_panic_hook_tests();
        let rig = controlled();
        let Rig { controller, channels, store, .. } = rig;
        let release = controller.panic_release();
        let shared = Arc::new(Mutex::new(controller));

        // The hook is put on top of a witness directly, not through the
        // once-only installer, so this test does not depend on whether
        // another test installed the process's hook first.
        let chained = Arc::new(Mutex::new(false));
        let witness = chained.clone();
        let original_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |_| *witness.lock().unwrap() = true));
        install_panic_hook();
        set_panic_slot(Some(release));
        // The panic of issue 10: inside a step, with the controller locked.
        let step = shared.clone();
        let result = spawn_with_panic_hook(move || {
            let _controller_locked = step.lock().unwrap();
            panic!("injected panic during a control step");
        })
        .join();
        std::panic::set_hook(original_hook);
        set_panic_slot(None);

        let payload = result.expect_err("(control step thread): expected the injected panic");
        assert_eq!(
            payload.downcast_ref::<&str>(),
            Some(&"injected panic during a control step"),
            "(control step thread): expected the injected panic's payload"
        );
        let registers: Vec<_> = channels.iter().map(FakeFanChannel::registers).collect();
        assert_eq!(
            registers,
            vec![(BIOS_MODE, BIOS_DUTY); 3],
            "(panic hook): expected the fans restored although the step held the controller"
        );
        assert_eq!(store.record("pwm1"), None, "the record is cleared");
        assert!(*chained.lock().unwrap(), "the previous hook still ran");
        assert!(
            panic_path_has_run(),
            "(process flag): expected the hook that ran a release to mark the process, so a later session opens halted"
        );
    }

    #[test]
    fn installing_a_release_drops_the_previous_one_and_removing_it_empties_the_slot() {
        let _serial = serialize_panic_hook_tests();
        // A session's release outlives its controller only through the slot.
        let first = {
            let Rig { controller, .. } = controlled();
            let release = controller.panic_release();
            let weak = Arc::downgrade(&release);
            install_panic_release(release);
            weak
        };
        assert_eq!(
            first.strong_count(),
            1,
            "(panic slot): expected only the slot to hold the live session's release"
        );

        let second = {
            let Rig { controller, .. } = controlled();
            let release = controller.panic_release();
            let weak = Arc::downgrade(&release);
            install_panic_release(release);
            weak
        };
        assert!(
            first.upgrade().is_none(),
            "(panic slot): expected the replaced session's release (and its bus handle) dropped"
        );

        // The end of an older session, whose entry was replaced, must not
        // empty the newer session's slot.
        let older = controlled().controller.panic_release();
        remove_panic_release(&older);
        assert_eq!(
            second.strong_count(),
            1,
            "(panic slot): expected another session's removal to leave this one installed"
        );

        // The controller of `second` is gone; only the slot holds its release,
        // and removing it by identity empties the slot.
        let held = locked(&PANIC_SLOT).clone().expect("the second release is installed");
        remove_panic_release(&held);
        drop(held);
        drop(older);
        assert!(
            second.upgrade().is_none(),
            "(panic slot): expected the removed session's release dropped"
        );
        assert!(locked(&PANIC_SLOT).is_none());
    }

    #[test]
    fn a_panic_with_an_empty_slot_only_chains_to_the_previous_hook() {
        let _serial = serialize_panic_hook_tests();
        set_panic_slot(None);
        let chained = Arc::new(Mutex::new(false));
        let witness = chained.clone();
        let original_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |_| *witness.lock().unwrap() = true));
        install_panic_hook();
        let result = spawn_with_panic_hook(|| panic!("injected panic with no session")).join();
        std::panic::set_hook(original_hook);
        let payload = result.expect_err("(session-less thread): expected the injected panic");
        assert_eq!(
            payload.downcast_ref::<&str>(),
            Some(&"injected panic with no session"),
            "(session-less thread): expected the injected panic's payload"
        );
        assert!(*chained.lock().unwrap(), "the previous hook ran");
        assert!(
            !panic_path_has_run(),
            "(process flag): expected a panic with no session to leave the process free to open one"
        );
    }

    #[test]
    fn a_thread_without_the_serial_guard_does_not_see_the_flag_another_test_set() {
        let _serial = serialize_panic_hook_tests();
        PANIC_PATH_RAN.store(true, Ordering::SeqCst);
        assert!(panic_path_has_run(), "setup: the holder of the guard sees the flag");
        // The guard is still held while this thread reads, as it is while a
        // neighbouring test builds a bus.
        let seen_elsewhere = std::thread::spawn(panic_path_has_run).join().unwrap();
        assert!(
            !seen_elsewhere,
            "(process flag on a thread outside the guard): expected clear | received: set"
        );
    }

    #[test]
    fn a_panic_on_a_thread_that_did_not_opt_in_leaves_the_slot_and_the_flag_alone() {
        let _serial = serialize_panic_hook_tests();
        let Rig { controller, channels, .. } = controlled();
        let release = controller.panic_release();
        let original_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        install_panic_hook();
        set_panic_slot(Some(release));
        // A failing assertion or `should_panic` test elsewhere in the crate.
        let result = std::thread::spawn(|| panic!("injected panic from an unrelated test")).join();
        set_panic_slot(None);
        std::panic::set_hook(original_hook);

        let payload = result.expect_err("setup: the thread panicked");
        assert_eq!(
            payload.downcast_ref::<&str>(),
            Some(&"injected panic from an unrelated test"),
            "setup: expected the injected panic's payload"
        );
        assert!(
            !PANIC_PATH_RAN.load(Ordering::SeqCst),
            "(process flag): expected an unrelated panic not to mark the process"
        );
        assert!(
            channels.iter().all(FakeFanChannel::is_manual),
            "(slot holder's channels): expected an unrelated panic not to restore them"
        );
    }
}
