//! Which start of the BIOS a stored original was saved after. Compiled only
//! with the `fan-control` cargo feature.
//!
//! The BIOS programs the Super I/O chip again on every power-on, and the user
//! can change a header's fan mode in its setup in between, so the registers a
//! crashed predecessor saved say nothing about the chip after one. The store
//! ([`super::store`]) keeps a [`BootId`] with each record and ignores a record
//! saved before a power-on that came after it (decision 48).
//!
//! A [`BootId`] has two parts, because no single reading changes on every
//! power-on that matters:
//!
//! - **The creation time of the System process** (`started`). The kernel makes
//!   that process while it starts and it lives as long as the kernel session,
//!   so every reading in one session is the same value and a cold start gives
//!   another. It is read from the process and never worked out from the clock
//!   (the time now minus the time since the boot), so a clock that is stepped,
//!   by the time service or by the user, doesn't change it.
//! - **The time spent asleep** (`asleep`): the interrupt-time count minus the
//!   unbiased interrupt-time count, both read with [`QueryInterruptTime`] and
//!   [`QueryUnbiasedInterruptTime`]. Microsoft documents the unbiased count as
//!   leaving out "time the system spends in sleep or hibernation", and says
//!   the interrupt-time count isn't adjusted by the user or the time service.
//!   The difference is then the total time the machine has been asleep or
//!   hibernated since the kernel started: it only grows, and it grows by at
//!   least the length of the power-off at a resume from hibernation. Fast
//!   Startup and a resume from hibernation keep the System process, so the
//!   first part alone can't tell them from the boot before (issue 277).
//!
//! A record is from before a power-on when its `started` differs from the
//! current one, or when the machine has slept for more than [`SLEEP_TOLERANCE`]
//! since the record was saved. Ordinary sleep (S3) counts too: the sleep
//! restores every channel and clears its record first, so a record that
//! survives one belongs to a restore that failed, and a firmware that
//! programs the chip again at the resume has the same reason to distrust it.
//!
//! **What is verified and what isn't.** That the unbiased count leaves out
//! sleep and hibernation, that Fast Startup is a hibernation of the kernel
//! session resumed at power-on, and that the interrupt-time count isn't
//! adjusted by the clock, are documented. That the time a Fast Startup
//! shutdown spends powered off lands in the difference is the inference those
//! documents allow, not something any page states or this code has seen: no
//! machine was hibernated. Microsoft's own sources disagree on a neighbour of
//! it: the interrupt-time page says `GetTickCount` accounts for sleep and
//! hibernation, and a Microsoft blog post of 2015 says the tick count counts
//! only the time the computer is on. The tests play the readings from a fake
//! [`BootClocks`].
//!
//! [`QueryInterruptTime`]: https://learn.microsoft.com/windows/win32/api/realtimeapiset/nf-realtimeapiset-queryinterrupttime
//! [`QueryUnbiasedInterruptTime`]: https://learn.microsoft.com/windows/win32/api/realtimeapiset/nf-realtimeapiset-queryunbiasedinterrupttime

use std::fmt::Debug;

use syspilot_proto::win::OwnedHandle;
use windows_sys::Win32::Foundation::FILETIME;
use windows_sys::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::System::WindowsProgramming::{
    QueryInterruptTime, QueryUnbiasedInterruptTime,
};

/// The process id of the System process, which is 4 on every Windows since XP.
const SYSTEM_PROCESS_ID: u32 = 4;

/// How much more sleep a record may have behind it and still count as the
/// current one: 1 s, in 100 ns ticks. The two interrupt-time reads aren't
/// atomic and may differ by a clock tick (at most 15.6 ms), and nothing powers
/// a machine off and on again, with a POST in between, in that time.
pub const SLEEP_TOLERANCE: i64 = 10_000_000;

/// The readings a [`BootId`] is made from. The real ones are
/// [`SystemBootClocks`]; the tests of this crate play a fake.
pub trait BootClocks: Debug + Send + Sync {
    /// The creation time of the System process as a `FILETIME` value, or
    /// `None` when it can't be read or isn't a time.
    fn system_process_created(&self) -> Option<i64>;

    /// The interrupt-time count in 100 ns ticks, which includes the time the
    /// machine spent asleep or hibernated.
    fn interrupt_time(&self) -> Option<u64>;

    /// The unbiased interrupt-time count in 100 ns ticks, which doesn't.
    fn unbiased_interrupt_time(&self) -> Option<u64>;
}

/// The clocks of this machine.
#[derive(Debug, Clone, Copy)]
pub struct SystemBootClocks;

impl BootClocks for SystemBootClocks {
    fn system_process_created(&self) -> Option<i64> {
        system_process_creation_time()
    }

    fn interrupt_time(&self) -> Option<u64> {
        let mut ticks = 0u64;
        // SAFETY: the out-pointer is valid for a `u64` for the call.
        unsafe { QueryInterruptTime(&mut ticks) };
        Some(ticks).filter(|&ticks| ticks > 0)
    }

    fn unbiased_interrupt_time(&self) -> Option<u64> {
        let mut ticks = 0u64;
        // SAFETY: the out-pointer is valid for a `u64` for the call.
        let read = unsafe { QueryUnbiasedInterruptTime(&mut ticks) };
        if read == 0 { None } else { Some(ticks) }
    }
}

/// One power-on of the machine's firmware, as far as Windows says: the same for
/// every reading until the machine sleeps, and for a cold start another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BootId {
    started: i64,
    asleep: Option<i64>,
}

impl BootId {
    /// A boot that started at `raw`, as [`BootId::raw`] gave it, with no
    /// sleep reading.
    pub const fn from_raw(raw: i64) -> Self {
        Self { started: raw, asleep: None }
    }

    /// This boot with the total time asleep, as [`BootId::asleep`] gave it.
    pub const fn with_asleep(self, asleep: i64) -> Self {
        Self { asleep: Some(asleep), ..self }
    }

    /// The number the store writes for this boot's start: the creation time of
    /// the System process, as a `FILETIME` (100 ns ticks since 1601).
    pub const fn raw(self) -> i64 {
        self.started
    }

    /// The total time the machine had been asleep or hibernated since the
    /// kernel started, in 100 ns ticks, when it could be read.
    pub const fn asleep(self) -> Option<i64> {
        self.asleep
    }

    /// The boot this machine is in, or `None` when Windows doesn't say: the
    /// System process can't be opened or has no creation time.
    pub fn current() -> Option<Self> {
        Self::read(&SystemBootClocks)
    }

    /// The boot `clocks` describe. Without a creation time there is no boot;
    /// without the interrupt-time counts there is a boot with no sleep
    /// reading, which only the creation time then tells apart.
    pub fn read(clocks: &dyn BootClocks) -> Option<Self> {
        let started = clocks.system_process_created()?;
        let asleep = (|| {
            let biased = i64::try_from(clocks.interrupt_time()?).ok()?;
            let unbiased = i64::try_from(clocks.unbiased_interrupt_time()?).ok()?;
            // A tick may pass between the two reads, so the difference can be
            // a little below zero on a machine that never slept.
            Some((biased - unbiased).max(0))
        })();
        Some(Self { started, asleep })
    }

    /// Whether a record saved with `saved_started` and `saved_asleep` is from
    /// before the power-on this boot follows: the kernel started again, or the
    /// machine slept for more than [`SLEEP_TOLERANCE`] since the save. A
    /// missing part can't tell, so it never makes a record old.
    pub fn is_after(self, saved_started: Option<i64>, saved_asleep: Option<i64>) -> bool {
        if saved_started.is_some_and(|saved| saved != self.started) {
            return true;
        }
        match (saved_asleep, self.asleep) {
            (Some(saved), Some(now)) => now.saturating_sub(saved) > SLEEP_TOLERANCE,
            _ => false,
        }
    }
}

/// The creation time of the System process as a `FILETIME` value, or `None`
/// when it can't be read or isn't a time.
fn system_process_creation_time() -> Option<i64> {
    // SAFETY: no pointers are passed.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, SYSTEM_PROCESS_ID) };
    // SAFETY: `OpenProcess` returned `process` to this caller alone, or null
    // on failure, which `new` refuses.
    let process = unsafe { OwnedHandle::new(process) }.ok()?;
    let unset = || FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut creation, mut exit, mut kernel, mut user) = (unset(), unset(), unset(), unset());
    // SAFETY: `process` was opened with the right the call needs, and the four
    // out-pointers are valid for a `FILETIME` each.
    let read =
        unsafe { GetProcessTimes(process.raw(), &mut creation, &mut exit, &mut kernel, &mut user) };
    if read == 0 {
        return None;
    }
    let ticks = (u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime);
    // A creation time of 0 is the value of a process that has none.
    i64::try_from(ticks).ok().filter(|&ticks| ticks > 0)
}

/// Clocks that play the readings of a machine through its power cycles, for the
/// tests of this module, the store and the controller over it.
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct FakeBootClocks {
    readings: std::sync::Mutex<FakeReadings>,
}

#[cfg(test)]
#[derive(Debug, Clone, Copy)]
struct FakeReadings {
    started: Option<i64>,
    interrupt: Option<u64>,
    unbiased: Option<u64>,
}

#[cfg(test)]
impl FakeBootClocks {
    /// A kernel that started at `started` (a `FILETIME` value) and has run
    /// for 5 minutes without sleeping.
    pub(crate) fn booted_at(started: i64) -> Self {
        let five_minutes = 3_000_000_000;
        Self::with(FakeReadings {
            started: Some(started),
            interrupt: Some(five_minutes),
            unbiased: Some(five_minutes),
        })
    }

    /// A kernel that started at `started` and whose counts can't be read, which
    /// is a boot told apart by its start alone.
    pub(crate) fn started_at(started: i64) -> Self {
        Self::with(FakeReadings { started: Some(started), interrupt: None, unbiased: None })
    }

    /// A machine where nothing can be read.
    pub(crate) fn unreadable() -> Self {
        Self::with(FakeReadings { started: None, interrupt: None, unbiased: None })
    }

    fn with(readings: FakeReadings) -> Self {
        Self { readings: std::sync::Mutex::new(readings) }
    }

    fn change(&self, change: impl FnOnce(&mut FakeReadings)) {
        change(&mut self.readings.lock().expect("a fake that no test panicked in"));
    }

    fn readings(&self) -> FakeReadings {
        *self.readings.lock().expect("a fake that no test panicked in")
    }

    /// The machine ran for `ticks` (100 ns) awake: both counts advance.
    pub(crate) fn run_for(&self, ticks: u64) {
        self.change(|readings| {
            readings.interrupt = readings.interrupt.map(|now| now + ticks);
            readings.unbiased = readings.unbiased.map(|now| now + ticks);
        });
    }

    /// The machine was asleep or hibernated for `ticks` and resumed with the
    /// same kernel: the biased count advances and the unbiased one doesn't. A
    /// Fast Startup boot and a resume from hibernation look like this, since
    /// both keep the System process.
    pub(crate) fn resume_after(&self, ticks: u64) {
        self.change(|readings| readings.interrupt = readings.interrupt.map(|now| now + ticks));
    }

    /// The machine started a new kernel at `started`: both counts begin again.
    pub(crate) fn cold_boot_at(&self, started: i64) {
        self.change(|readings| {
            *readings = FakeReadings {
                started: Some(started),
                interrupt: Some(1_000_000),
                unbiased: Some(1_000_000),
            };
        });
    }
}

#[cfg(test)]
impl BootClocks for FakeBootClocks {
    fn system_process_created(&self) -> Option<i64> {
        self.readings().started
    }

    fn interrupt_time(&self) -> Option<u64> {
        self.readings().interrupt
    }

    fn unbiased_interrupt_time(&self) -> Option<u64> {
        self.readings().unbiased
    }
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    /// 100 ns ticks between 1601-01-01, where a `FILETIME` starts, and
    /// 1970-01-01.
    const FILETIME_AT_UNIX_EPOCH: i64 = 116_444_736_000_000_000;

    /// One second and one minute, in 100 ns ticks.
    const SECOND: u64 = 10_000_000;
    const MINUTE: u64 = 60 * SECOND;

    /// A boot as the store would stamp a record in it, and the same machine
    /// after `change`, compared the way a restart compares them.
    fn record_is_old_after(change: impl FnOnce(&FakeBootClocks)) -> bool {
        let clocks = FakeBootClocks::booted_at(133_000_000_000_000_000);
        let saved = BootId::read(&clocks).expect("a boot that can be read");
        change(&clocks);
        let now = BootId::read(&clocks).expect("a boot that can be read");
        now.is_after(Some(saved.raw()), saved.asleep())
    }

    #[test]
    fn the_boot_is_read_from_the_system_process_on_this_machine() {
        let boot = BootId::current();
        assert!(
            boot.is_some(),
            "(boot id): expected the creation time of the System process (process 4) to be readable | received: none"
        );
    }

    #[test]
    fn two_readings_in_one_boot_are_the_same_boot() {
        let read = || {
            BootId::current().expect(
                "(boot id): expected the System process's creation time to be readable | received: none",
            )
        };
        assert_eq!(read(), read(), "(boot id of two readings)");
    }

    #[test]
    fn the_boot_is_a_time_in_the_past_and_after_windows_7() {
        let raw = BootId::current()
            .expect("(boot id): expected the System process's creation time to be readable | received: none")
            .raw();
        let now = SystemTime::now().duration_since(UNIX_EPOCH).expect("a clock after 1970");
        let now_as_filetime =
            FILETIME_AT_UNIX_EPOCH + i64::try_from(now.as_nanos() / 100).expect("a time in range");
        // 2009-10-22, when Windows 7 shipped: no machine booted before it runs this.
        let windows_7 = FILETIME_AT_UNIX_EPOCH + 1_256_169_600 * 10_000_000;
        assert!(
            windows_7 < raw && raw <= now_as_filetime,
            "(boot id): expected a FILETIME between {windows_7} and {now_as_filetime} | received: {raw}"
        );
    }

    #[test]
    fn this_machine_reports_a_time_asleep_that_is_not_negative() {
        let asleep = BootId::current()
            .expect("(boot id): expected a readable boot | received: none")
            .asleep()
            .expect("(time asleep): expected QueryInterruptTime and QueryUnbiasedInterruptTime to read | received: none");
        assert!(
            asleep >= 0,
            "(time asleep): expected a count of ticks, 0 or more | received: {asleep}"
        );
    }

    #[test]
    fn a_boot_keeps_the_number_it_was_made_from() {
        assert_eq!(BootId::from_raw(133_000_000_000_000_000).raw(), 133_000_000_000_000_000);
        assert_ne!(BootId::from_raw(1), BootId::from_raw(2));
        assert_eq!(BootId::from_raw(1).asleep(), None);
        assert_eq!(BootId::from_raw(1).with_asleep(5).asleep(), Some(5));
    }

    #[test]
    fn the_time_asleep_is_the_biased_count_minus_the_unbiased_one() {
        let clocks = FakeBootClocks::booted_at(1);
        clocks.resume_after(8 * 60 * MINUTE);
        assert_eq!(
            BootId::read(&clocks).and_then(BootId::asleep),
            Some(i64::try_from(8 * 60 * MINUTE).unwrap()),
            "(time asleep after 8 hours hibernated): expected the biased count minus the unbiased one"
        );
    }

    #[test]
    fn a_tick_between_the_two_reads_does_not_make_the_time_asleep_negative() {
        let clocks = FakeBootClocks::booted_at(1);
        // The unbiased read came a tick after the biased one.
        clocks.change(|readings| readings.unbiased = readings.unbiased.map(|now| now + 156_250));
        assert_eq!(BootId::read(&clocks).and_then(BootId::asleep), Some(0));
    }

    // -- The four things that can happen between a save and a restart ---------

    #[test]
    fn a_record_is_current_after_the_same_boot_ran_on() {
        assert!(
            !record_is_old_after(|clocks| clocks.run_for(30 * MINUTE)),
            "(record saved before 30 minutes awake): expected it still current"
        );
    }

    #[test]
    fn a_record_is_old_after_a_cold_boot() {
        assert!(
            record_is_old_after(|clocks| clocks.cold_boot_at(133_000_000_999_000_000)),
            "(record saved before a cold boot): expected it old, the BIOS programs the chip again"
        );
    }

    #[test]
    fn a_record_is_old_after_a_fast_startup_boot_that_kept_the_system_process() {
        // The kernel session resumes: same System process, same unbiased
        // count, a night of power-off in the biased one.
        assert!(
            record_is_old_after(|clocks| clocks.resume_after(9 * 60 * MINUTE)),
            "(record saved before a Fast Startup shutdown): expected it old, the firmware ran at power-on"
        );
    }

    #[test]
    fn a_record_is_old_after_a_resume_from_hibernation() {
        // Awake for a while after the save, then a short hibernation.
        assert!(
            record_is_old_after(|clocks| {
                clocks.run_for(2 * MINUTE);
                clocks.resume_after(40 * SECOND);
                clocks.run_for(MINUTE);
            }),
            "(record saved before a hibernation of 40 s): expected it old"
        );
    }

    #[test]
    fn a_record_saved_after_the_last_resume_is_current_at_the_next_restart() {
        let clocks = FakeBootClocks::booted_at(133_000_000_000_000_000);
        clocks.resume_after(9 * 60 * MINUTE);
        let saved = BootId::read(&clocks).unwrap();
        clocks.run_for(10 * MINUTE);
        let restarted = BootId::read(&clocks).unwrap();
        assert!(
            !restarted.is_after(Some(saved.raw()), saved.asleep()),
            "(record saved after the resume): expected it current: the machine hasn't slept since"
        );
    }

    #[test]
    fn a_sleep_inside_the_tolerance_does_not_make_a_record_old() {
        assert!(
            !record_is_old_after(|clocks| clocks.resume_after(SECOND / 2)),
            "(record saved before half a second asleep): expected it current, as tick jitter"
        );
        assert!(
            record_is_old_after(|clocks| clocks.resume_after(SECOND + 1)),
            "(record saved before just over a second asleep): expected it old"
        );
    }

    // -- A failure to read keeps the behaviour of decision 48 -----------------

    #[test]
    fn nothing_readable_is_no_boot() {
        assert_eq!(BootId::read(&FakeBootClocks::unreadable()), None);
    }

    #[test]
    fn counts_that_cannot_be_read_leave_the_start_to_tell_boots_apart() {
        let clocks = FakeBootClocks::started_at(7);
        let boot = BootId::read(&clocks).expect("a boot told by its start");
        assert_eq!((boot.raw(), boot.asleep()), (7, None));
        // No sleep reading on either side: only a different start is another boot.
        assert!(!boot.is_after(Some(7), Some(5)), "(saved with a reading, read without)");
        assert!(boot.is_after(Some(6), None), "(another start)");
    }

    #[test]
    fn a_record_with_no_stamp_is_never_old() {
        let boot = BootId::from_raw(7).with_asleep(i64::MAX / 2);
        assert!(!boot.is_after(None, None), "(record with no boot and no sleep)");
        assert!(!boot.is_after(Some(7), None), "(record of this start with no sleep reading)");
    }
}
