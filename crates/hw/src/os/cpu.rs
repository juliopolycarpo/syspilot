//! Processor load and effective clock.
//!
//! Load comes from the per-processor kernel time counters
//! (`NtQuerySystemInformation`, class `SystemProcessorPerformanceInformation`),
//! the same source Task Manager uses. The clock is the nominal frequency
//! scaled by the performance counter `% Processor Performance`, which sees
//! turbo and power-saving states.
//!
//! That class answers only for the processor group of the calling thread
//! (Microsoft's white paper "Supporting Systems That Have More Than 64
//! Processors" lists it among the classes that "return the per-processor data
//! for all logical processors in the group to which the calling thread is
//! assigned"). A machine with more than 64 logical processors has several
//! groups, so there the counters are read one group at a time with
//! `NtQuerySystemInformationEx`, which takes the group number as its input.

use std::ffi::c_void;

use syspilot_proto::sensor::{DeviceClass, SensorKind};
use windows_sys::Wdk::System::SystemInformation::{
    NtQuerySystemInformation, SYSTEM_INFORMATION_CLASS, SystemProcessorPerformanceInformation,
};
use windows_sys::Win32::Foundation::{NTSTATUS, STATUS_INFO_LENGTH_MISMATCH};
use windows_sys::Win32::System::Threading::{
    ALL_PROCESSOR_GROUPS, GetActiveProcessorCount, GetActiveProcessorGroupCount,
};
use windows_sys::Win32::System::WindowsProgramming::SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION;

use super::perf::{CounterId, Query};
use super::rate::busy_percent;
use super::registry;
use crate::hub::{Provider, SensorSpec};

/// Registry key of the first logical processor; every processor reports the
/// same brand string and nominal clock.
pub(crate) const PROCESSOR_KEY: &str = r"HARDWARE\DESCRIPTION\System\CentralProcessor\0";
pub(super) const PERFORMANCE_COUNTER: &str =
    r"\Processor Information(_Total)\% Processor Performance";
/// Clocks outside this range come from a broken counter, not a CPU.
const PLAUSIBLE_MHZ: std::ops::RangeInclusive<f64> = 1.0..=20_000.0;

/// Cumulative kernel time of one logical processor, in 100 ns units.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct CpuTimes {
    /// Time spent idle.
    pub idle: u64,
    /// Kernel plus user time. The kernel figure already includes idle time,
    /// so this is the total time, not the busy time.
    pub total: u64,
}

/// Where cumulative per-processor times come from.
pub(crate) trait TimesSource: Send {
    /// Replaces `out` with one entry per logical processor, in processor
    /// order across all groups. `false` if the read failed.
    fn read(&mut self, out: &mut Vec<CpuTimes>) -> bool;
}

/// Where the times of one processor group come from.
trait GroupTimes {
    /// Appends one entry per logical processor of `group`, in processor
    /// order. `false` if the group could not be read; `out` is then
    /// unspecified.
    fn read_group(&mut self, group: u16, out: &mut Vec<CpuTimes>) -> bool;
}

/// Replaces `out` with the times of groups `0..groups`, one after the other,
/// so that processor `n` of group `g` follows every processor of the groups
/// before it. `false`, with `out` empty, when a group fails: a total made of
/// some of the groups would claim to be the machine's.
fn read_groups(source: &mut impl GroupTimes, groups: u16, out: &mut Vec<CpuTimes>) -> bool {
    out.clear();
    for group in 0..groups {
        if !source.read_group(group, out) {
            out.clear();
            return false;
        }
    }
    !out.is_empty()
}

/// How many entries of a buffer of `capacity` entries a call filled, given
/// the byte count it returned. The count is the call's word, the buffer's
/// size is the limit.
fn filled_entries(returned_bytes: u32, capacity: usize) -> usize {
    (returned_bytes as usize / ENTRY_BYTES).min(capacity)
}

/// How many entries a buffer holding `held` should have to take a group that
/// has `active` processors now: the buffer as it is, or the group's count when
/// that is larger. It never shrinks, so a read allocates only when a processor
/// has been added since the last one. The kernel fills a buffer of whole entries
/// that is too small and answers success, so a buffer left at the count of
/// startup would silently drop the processors added since (decision 33).
fn entries_to_hold(active: u32, held: usize) -> usize {
    held.max(active as usize)
}

/// How many entries a buffer holding `held` should have after a call that
/// reported it needs `needed_bytes`: what the call said, and at least double
/// so that a count that keeps rising converges.
fn entries_wanted(needed_bytes: u32, held: usize) -> usize {
    (needed_bytes as usize).div_ceil(ENTRY_BYTES).max(held * 2)
}

/// Where the clock scaling factor comes from.
pub(crate) trait PerformanceSource: Send {
    /// Current frequency as a percentage of nominal, or `None` while the
    /// source has no value yet.
    fn percent(&mut self) -> Option<f64>;
}

#[link(name = "ntdll", kind = "raw-dylib")]
unsafe extern "system" {
    /// `NtQuerySystemInformation` with an input buffer. Undocumented by
    /// Microsoft; the signature is the one in the WDK's `zwapi.h` (as
    /// reproduced by Geoff Chappell's notes) and in `phnt`. For
    /// `SystemProcessorPerformanceInformation` the input is the processor
    /// group as a `u16`, and a group the machine doesn't have fails with
    /// `STATUS_INVALID_PARAMETER`. Exported by name since Windows 7.
    fn NtQuerySystemInformationEx(
        class: SYSTEM_INFORMATION_CLASS,
        input: *const c_void,
        input_length: u32,
        output: *mut c_void,
        output_length: u32,
        returned: *mut u32,
    ) -> NTSTATUS;
}

/// [`TimesSource`] backed by `NtQuerySystemInformation`, or by its `Ex` form
/// on a machine with several processor groups.
struct KernelTimes {
    /// The buffer of one call: the entries of one group.
    entries: Vec<SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION>,
    /// Active processor groups: how many [`read_groups`] visits.
    groups: u16,
    /// Whether a group is read with the `Ex` call. One group is read with the
    /// plain call, which needs nothing the machine might not answer; more
    /// than one needs the `Ex` call, because the plain one stays in the
    /// caller's group. Always `groups > 1`, except in a test that sends one
    /// group through the `Ex` path.
    extended: bool,
}

const ENTRY_BYTES: usize = size_of::<SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION>();
// The documented x64 layout: five 64-bit times, a 32-bit count and padding.
const _: () = assert!(ENTRY_BYTES == 48);

/// Active processor groups: 1 on a machine of up to 64 logical processors.
fn processor_groups() -> u16 {
    // SAFETY: trivially safe; no pointers involved.
    unsafe { GetActiveProcessorGroupCount() }
}

/// Active logical processors of `group`, or of all groups for
/// `ALL_PROCESSOR_GROUPS`. Zero for a group the machine doesn't have.
fn active_processors(group: u16) -> u32 {
    // SAFETY: trivially safe; no pointers involved.
    unsafe { GetActiveProcessorCount(group) }
}

impl KernelTimes {
    fn new() -> Self {
        let groups = processor_groups().max(1);
        let active = active_processors(ALL_PROCESSOR_GROUPS);
        // Room for one group; a group that turns out larger makes the first
        // call report the size it needs.
        let per_group = (active as usize).div_ceil(usize::from(groups)).max(1);
        let zeroed = SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION::default();
        Self { entries: vec![zeroed; per_group], groups, extended: groups > 1 }
    }

    /// Makes the buffer hold the processors `group` has now, which is more than
    /// at startup after a processor was added. Costs one call that reads a
    /// count, and allocates only when the count has grown.
    fn make_room_for(&mut self, group: u16) {
        let active = active_processors(group);
        let wanted = entries_to_hold(active, self.entries.len());
        if wanted > self.entries.len() {
            self.entries.resize(wanted, SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION::default());
        }
    }

    /// Fills `entries` with the processors of `group` and returns how many
    /// it holds, or `None` if the call failed.
    fn query(&mut self, group: u16) -> Option<usize> {
        // The kernel fills a buffer of whole entries that is too small and
        // answers success, so the size is settled before the call, from the
        // group's current count (decision 33).
        self.make_room_for(group);
        let capacity = u32::try_from(self.entries.len() * ENTRY_BYTES).unwrap_or(u32::MAX);
        let mut returned = 0u32;
        let status = if self.extended {
            // SAFETY: `group` is valid for reads of the two bytes the length
            // says; `entries` is valid for writes of `capacity` bytes;
            // `returned` is a valid out-pointer.
            unsafe {
                NtQuerySystemInformationEx(
                    SystemProcessorPerformanceInformation,
                    (&raw const group).cast(),
                    size_of::<u16>() as u32,
                    self.entries.as_mut_ptr().cast(),
                    capacity,
                    &mut returned,
                )
            }
        } else {
            // SAFETY: `entries` is valid for writes of `capacity` bytes;
            // `returned` is a valid out-pointer.
            unsafe {
                NtQuerySystemInformation(
                    SystemProcessorPerformanceInformation,
                    self.entries.as_mut_ptr().cast(),
                    capacity,
                    &mut returned,
                )
            }
        };
        if status == STATUS_INFO_LENGTH_MISMATCH {
            // Not answered for a length of whole entries, as measured, but a
            // Windows that does says what it needs: this read is lost, the
            // next one has the room.
            let wanted = entries_wanted(returned, self.entries.len());
            self.entries.resize(wanted, SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION::default());
            return None;
        }
        if status < 0 {
            return None;
        }
        Some(filled_entries(returned, self.entries.len()))
    }
}

/// The times of one entry the kernel filled.
fn cpu_times(entry: &SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION) -> CpuTimes {
    CpuTimes {
        idle: u64::try_from(entry.IdleTime).unwrap_or(0),
        total: u64::try_from(entry.KernelTime)
            .unwrap_or(0)
            .saturating_add(u64::try_from(entry.UserTime).unwrap_or(0)),
    }
}

impl GroupTimes for KernelTimes {
    fn read_group(&mut self, group: u16, out: &mut Vec<CpuTimes>) -> bool {
        let Some(count) = self.query(group) else { return false };
        out.extend(self.entries[..count].iter().map(cpu_times));
        true
    }
}

impl TimesSource for KernelTimes {
    fn read(&mut self, out: &mut Vec<CpuTimes>) -> bool {
        let groups = self.groups;
        read_groups(self, groups, out)
    }
}

/// [`PerformanceSource`] backed by a performance counter.
struct CounterPerformance {
    query: Query,
    counter: CounterId,
}

impl CounterPerformance {
    fn open() -> Option<Self> {
        let mut query = Query::new();
        let counter = query.add_counter(PERFORMANCE_COUNTER)?;
        Some(Self { query, counter })
    }
}

impl PerformanceSource for CounterPerformance {
    fn percent(&mut self) -> Option<f64> {
        if !self.query.collect() {
            return None;
        }
        self.query.value(self.counter)
    }
}

/// How `cpu.clock` is produced.
struct ClockModel {
    nominal_mhz: f64,
    /// `None` when the performance counter does not exist: the clock then
    /// stays at nominal. A counter that exists but has no value yet (before
    /// its second collection) reports no reading instead; claiming nominal
    /// would show 2400 MHz for a second on a CPU that is boosting.
    performance: Option<Box<dyn PerformanceSource>>,
}

impl ClockModel {
    fn read(&mut self) -> Option<f64> {
        let Some(source) = self.performance.as_mut() else {
            return Some(self.nominal_mhz);
        };
        let mhz = self.nominal_mhz * source.percent()? / 100.0;
        PLAUSIBLE_MHZ.contains(&mhz).then_some(mhz)
    }
}

/// Load of the whole CPU and of every logical processor, plus the clock.
pub struct CpuProvider {
    device: String,
    times: Box<dyn TimesSource>,
    clock: Option<ClockModel>,
    /// Number of per-thread sensors, fixed at construction.
    threads: usize,
    previous: Vec<CpuTimes>,
    current: Vec<CpuTimes>,
}

impl CpuProvider {
    fn new(
        device: String,
        threads: usize,
        times: Box<dyn TimesSource>,
        clock: Option<ClockModel>,
    ) -> Self {
        Self { device, times, clock, threads, previous: Vec::new(), current: Vec::new() }
    }
}

/// Load over the interval between two reads of every processor, or `None`
/// if the processor sets differ.
///
/// A processor whose counters went backwards contributes nothing to the
/// interval instead of voiding it. This happens on a healthy machine: the
/// kernel accounts a processor's time in clock ticks (15.6 ms) and a read
/// taken mid-tick can come out one or more ticks below the previous one, on
/// idle and total alike (about one sample in thirty on a 28-thread CPU,
/// measured at 60 ms intervals). Dropping the whole sample for that would
/// leave the total load blinking out.
fn total_load(previous: &[CpuTimes], current: &[CpuTimes]) -> Option<f64> {
    if previous.is_empty() || previous.len() != current.len() {
        return None;
    }
    let (mut idle, mut total) = (0u64, 0u64);
    for (before, now) in previous.iter().zip(current) {
        idle = idle.saturating_add(now.idle.saturating_sub(before.idle));
        total = total.saturating_add(now.total.saturating_sub(before.total));
    }
    busy_percent(Some(idle), Some(total))
}

fn thread_load(before: &CpuTimes, now: &CpuTimes) -> Option<f64> {
    busy_percent(now.idle.checked_sub(before.idle), now.total.checked_sub(before.total))
}

impl Provider for CpuProvider {
    fn sensors(&self) -> Vec<SensorSpec> {
        let spec = |key: String, label: String, kind| SensorSpec {
            device: self.device.clone(),
            class: DeviceClass::Cpu,
            key,
            label,
            kind,
        };
        let mut specs = vec![spec("cpu.load".into(), "Total".into(), SensorKind::Load)];
        if self.clock.is_some() {
            specs.push(spec("cpu.clock".into(), "Clock".into(), SensorKind::Frequency));
        }
        for thread in 0..self.threads {
            specs.push(spec(
                format!("cpu.thread{thread}.load"),
                format!("Thread {thread}"),
                SensorKind::Load,
            ));
        }
        specs
    }

    fn sample(&mut self, out: &mut Vec<Option<f64>>) {
        let read_ok = self.times.read(&mut self.current);
        let comparable = read_ok && !self.previous.is_empty();

        out.push(if comparable { total_load(&self.previous, &self.current) } else { None });
        if let Some(clock) = self.clock.as_mut() {
            out.push(clock.read());
        }
        for thread in 0..self.threads {
            let pair = self.previous.get(thread).zip(self.current.get(thread));
            out.push(
                pair.filter(|_| comparable).and_then(|(before, now)| thread_load(before, now)),
            );
        }

        // A failed read leaves `current` empty; keeping the older baseline
        // would span the gap, which is still a valid (longer) interval.
        if read_ok {
            std::mem::swap(&mut self.previous, &mut self.current);
        }
    }
}

/// The CPU provider, if the kernel reports processor times.
pub fn probe() -> Vec<Box<dyn Provider>> {
    let mut times = KernelTimes::new();
    let mut first = Vec::new();
    if !times.read(&mut first) {
        return Vec::new();
    }
    let device = registry::read_string(PROCESSOR_KEY, "ProcessorNameString")
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "CPU".to_owned());
    let clock =
        registry::read_u32(PROCESSOR_KEY, "~MHz").filter(|mhz| *mhz > 0).map(|mhz| ClockModel {
            nominal_mhz: f64::from(mhz),
            performance: CounterPerformance::open()
                .map(|source| -> Box<dyn PerformanceSource> { Box::new(source) }),
        });
    vec![Box::new(CpuProvider::new(device, first.len(), Box::new(times), clock))]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashSet, VecDeque};
    use windows_sys::Win32::Foundation::STATUS_INVALID_PARAMETER;

    /// Replays scripted reads; `None` is a failed read.
    struct ScriptedTimes {
        reads: VecDeque<Option<Vec<CpuTimes>>>,
    }

    impl ScriptedTimes {
        fn new(reads: Vec<Option<Vec<CpuTimes>>>) -> Box<Self> {
            Box::new(Self { reads: reads.into() })
        }
    }

    impl TimesSource for ScriptedTimes {
        fn read(&mut self, out: &mut Vec<CpuTimes>) -> bool {
            out.clear();
            match self.reads.pop_front().flatten() {
                Some(frame) => {
                    out.extend(frame);
                    true
                }
                None => false,
            }
        }
    }

    /// Replays scripted `% Processor Performance` values.
    struct ScriptedPerformance {
        values: VecDeque<Option<f64>>,
    }

    impl PerformanceSource for ScriptedPerformance {
        fn percent(&mut self) -> Option<f64> {
            self.values.pop_front().flatten()
        }
    }

    fn times(idle: u64, total: u64) -> CpuTimes {
        CpuTimes { idle, total }
    }

    /// A machine with processor groups of the given sizes. Processor `n` of
    /// group `g` has `idle == g` and `total == n`, so an entry says where it
    /// came from. A group listed as `None` cannot be read.
    struct FakeGroups {
        groups: Vec<Option<usize>>,
        asked: Vec<u16>,
    }

    impl GroupTimes for FakeGroups {
        fn read_group(&mut self, group: u16, out: &mut Vec<CpuTimes>) -> bool {
            self.asked.push(group);
            match self.groups.get(usize::from(group)).copied().flatten() {
                Some(size) => {
                    out.extend((0..size as u64).map(|n| times(u64::from(group), n)));
                    true
                }
                None => false,
            }
        }
    }

    fn fake_groups(groups: &[Option<usize>]) -> FakeGroups {
        FakeGroups { groups: groups.to_vec(), asked: Vec::new() }
    }

    #[test]
    fn groups_are_read_in_order_and_concatenated() {
        let mut source = fake_groups(&[Some(64), Some(8)]);
        let mut out = vec![times(9, 9)];
        assert!(
            read_groups(&mut source, 2, &mut out),
            "(two groups): expected the read to succeed"
        );
        assert_eq!(
            out.len(),
            72,
            "(entries of 64 + 8 processors): expected 72 | received: {}",
            out.len()
        );
        assert_eq!(out[0], times(0, 0), "(first entry): expected group 0, processor 0");
        assert_eq!(out[63], times(0, 63), "(entry 63): expected the last of group 0");
        assert_eq!(out[64], times(1, 0), "(entry 64): expected the first of group 1");
        assert_eq!(out[71], times(1, 7), "(entry 71): expected the last of group 1");
        assert_eq!(source.asked, [0, 1], "(groups asked): expected each once, in order");
    }

    #[test]
    fn one_group_is_the_machine() {
        let mut source = fake_groups(&[Some(12)]);
        let mut out = Vec::new();
        assert!(read_groups(&mut source, 1, &mut out));
        assert_eq!(out.len(), 12);
        assert_eq!(source.asked, [0]);
    }

    #[test]
    fn a_group_that_cannot_be_read_fails_the_whole_read_and_leaves_nothing() {
        let mut source = fake_groups(&[Some(64), None, Some(8)]);
        let mut out = Vec::new();
        assert!(
            !read_groups(&mut source, 3, &mut out),
            "(read with group 1 failing): expected failure | received: success"
        );
        assert!(
            out.is_empty(),
            "(entries after a failed group): expected none | received: {}",
            out.len()
        );
        assert_eq!(source.asked, [0, 1], "(groups asked): expected to stop at the failure");
    }

    #[test]
    fn a_read_that_finds_no_processor_fails() {
        let mut out = vec![times(1, 1)];
        assert!(!read_groups(&mut fake_groups(&[Some(0)]), 1, &mut out), "(empty group)");
        assert!(out.is_empty());
        assert!(!read_groups(&mut fake_groups(&[]), 0, &mut out), "(no groups)");
    }

    #[test]
    fn filled_entries_counts_whole_entries_the_call_returned_up_to_the_buffer() {
        let bytes = |entries: usize| u32::try_from(entries * ENTRY_BYTES).unwrap_or(u32::MAX);
        assert_eq!(filled_entries(bytes(5), 8), 5, "(5 of 8 filled)");
        assert_eq!(filled_entries(bytes(8), 8), 8, "(buffer full)");
        assert_eq!(filled_entries(bytes(9), 8), 8, "(call claims more than the buffer holds)");
        assert_eq!(filled_entries(bytes(2) + 47, 8), 2, "(a partial trailing entry doesn't count)");
        assert_eq!(filled_entries(0, 8), 0, "(nothing returned)");
    }

    /// The real calls, which only read counters: each group, then all of
    /// them, return as many entries as the machine has active processors.
    #[test]
    fn the_kernel_answers_one_group_at_a_time() {
        let mut kernel = KernelTimes::new();
        for group in 0..kernel.groups {
            let active = active_processors(group) as usize;
            let mut one = Vec::new();
            assert!(kernel.read_group(group, &mut one), "(group {group}): expected a read");
            assert_eq!(
                one.len(),
                active,
                "(entries of group {group}): expected the active processor count"
            );
        }
        let mut all = Vec::new();
        assert!(kernel.read(&mut all), "(all groups): expected a read");
        let active = active_processors(ALL_PROCESSOR_GROUPS) as usize;
        assert_eq!(all.len(), active, "(entries of all groups): expected the active count");
    }

    // -- The `Ex` call against the plain one, on the real kernel -----------
    //
    // These read counters only. They compare the two calls on a machine with
    // one processor group, where both answer for the same processors; on a
    // machine with several the plain call answers for the calling thread's
    // group alone (decision 33), so they return early there.

    type Entry = SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION;

    /// What one raw call to the kernel answered.
    struct RawAnswer {
        status: NTSTATUS,
        /// The byte count the call reported: what it wrote, or, for
        /// `STATUS_INFO_LENGTH_MISMATCH`, what it needs.
        returned: u32,
        /// The entries it filled; empty unless the call succeeded.
        entries: Vec<Entry>,
    }

    /// Calls the `Ex` form for `group`, or the plain form for `None`, with
    /// room for `capacity` entries.
    fn call_kernel(group: Option<u16>, capacity: usize) -> RawAnswer {
        call_kernel_declaring(group, capacity, 0)
    }

    /// [`call_kernel`] that tells the kernel its buffer is `short_by` bytes
    /// shorter than the `capacity` entries it really has.
    fn call_kernel_declaring(group: Option<u16>, capacity: usize, short_by: usize) -> RawAnswer {
        let mut entries = vec![Entry::default(); capacity];
        let bytes = u32::try_from(capacity * ENTRY_BYTES - short_by).unwrap_or(u32::MAX);
        let mut returned = 0u32;
        let status = match group {
            // SAFETY: `group` is valid for reads of the two bytes the length
            // says; `entries` is valid for writes of `bytes` bytes;
            // `returned` is a valid out-pointer.
            Some(group) => unsafe {
                NtQuerySystemInformationEx(
                    SystemProcessorPerformanceInformation,
                    (&raw const group).cast(),
                    size_of::<u16>() as u32,
                    entries.as_mut_ptr().cast(),
                    bytes,
                    &mut returned,
                )
            },
            // SAFETY: `entries` is valid for writes of `bytes` bytes;
            // `returned` is a valid out-pointer.
            None => unsafe {
                NtQuerySystemInformation(
                    SystemProcessorPerformanceInformation,
                    entries.as_mut_ptr().cast(),
                    bytes,
                    &mut returned,
                )
            },
        };
        entries.truncate(if status >= 0 { filled_entries(returned, capacity) } else { 0 });
        RawAnswer { status, returned, entries }
    }

    fn one_group_machine() -> bool {
        processor_groups() == 1
    }

    /// The calls that answer for group 0: the `Ex` call, and the plain one
    /// where it does.
    fn calls_for_group_zero() -> Vec<Option<u16>> {
        let mut calls = vec![Some(0)];
        if one_group_machine() {
            calls.push(None);
        }
        calls
    }

    fn active_processors_of_group_zero() -> usize {
        active_processors(0) as usize
    }

    #[test]
    fn the_groups_hold_the_processors_the_standard_library_counts() {
        let per_group: u32 = (0..processor_groups()).map(active_processors).sum();
        assert!(processor_groups() >= 1, "(processor groups): expected at least 1");
        assert_eq!(
            per_group,
            active_processors(ALL_PROCESSOR_GROUPS),
            "(sum over groups): expected the all-groups count"
        );
        // `available_parallelism` honours the process's affinity and job
        // limits, so it can be lower but never higher than the machine's count.
        let parallelism = std::thread::available_parallelism().map_or(1, |n| n.get());
        assert!(
            parallelism <= per_group as usize,
            "(available_parallelism): expected at most {per_group} | received: {parallelism}"
        );
        assert!(parallelism >= 1);
    }

    #[test]
    fn a_group_the_machine_does_not_have_has_no_processors() {
        let groups = processor_groups();
        assert_eq!(
            active_processors(groups),
            0,
            "(active processors of group {groups}): expected 0"
        );
    }

    /// How far a counter may seem to step back between two reads of it: the
    /// kernel adds the time of a tick to a processor late now and then (see
    /// `one_processor_stepping_back_a_tick_does_not_blank_the_total`). 100 ms
    /// in the counters' 100 ns units, several ticks, and far below what
    /// separates the idle times of two processors on a machine that has run
    /// for a while.
    const COUNTER_SLACK: u64 = 1_000_000;

    /// Asserts that, processor by processor, `during` lies between `before`
    /// and `after` for both counters (within [`COUNTER_SLACK`]). Counters only
    /// grow, so this holds only if the three readings list the same
    /// processors in the same order with the same layout.
    fn assert_between(what: &str, before: &[CpuTimes], during: &[CpuTimes], after: &[CpuTimes]) {
        assert_eq!(
            (before.len(), after.len()),
            (during.len(), during.len()),
            "({what}): expected the same number of entries in all three readings"
        );
        for (processor, ((early, middle), late)) in before.iter().zip(during).zip(after).enumerate()
        {
            for (counter, early, middle, late) in [
                ("idle", early.idle, middle.idle, late.idle),
                ("total", early.total, middle.total, late.total),
            ] {
                assert!(
                    middle + COUNTER_SLACK >= early && middle <= late + COUNTER_SLACK,
                    "({what}, processor {processor}, {counter}): expected a value between \
                     {early} and {late} | received: {middle}"
                );
            }
        }
    }

    fn times_of(entries: &[Entry]) -> Vec<CpuTimes> {
        entries.iter().map(cpu_times).collect()
    }

    #[test]
    fn the_ex_call_for_group_zero_answers_with_as_many_entries_as_the_plain_call() {
        if !one_group_machine() {
            return;
        }
        let active = active_processors_of_group_zero();
        let capacity = active + 16;
        let plain = call_kernel(None, capacity);
        let ex = call_kernel(Some(0), capacity);
        assert!(plain.status >= 0 && ex.status >= 0, "{:#x} {:#x}", plain.status, ex.status);
        assert_eq!(
            (plain.entries.len(), ex.entries.len()),
            (active, active),
            "(entries of the plain and the Ex call): expected GetActiveProcessorCount(0)"
        );
        assert_eq!(
            plain.returned, ex.returned,
            "(bytes of the plain and the Ex call): expected the same count"
        );
        assert_eq!(
            plain.returned as usize,
            active * ENTRY_BYTES,
            "(bytes written): expected one {ENTRY_BYTES}-byte entry per processor"
        );
    }

    #[test]
    fn the_ex_call_lists_the_same_processors_in_the_same_layout_as_the_plain_call() {
        if !one_group_machine() {
            return;
        }
        let capacity = active_processors_of_group_zero() + 16;
        let before = times_of(&call_kernel(None, capacity).entries);
        let ex = call_kernel(Some(0), capacity);
        let after = times_of(&call_kernel(None, capacity).entries);
        assert_between("Ex between two plain calls", &before, &times_of(&ex.entries), &after);
        // The whole entry, not only the two counters the provider keeps: the
        // kernel time includes the idle time, and a layout that shifted would
        // break that for some processor.
        for (processor, entry) in ex.entries.iter().enumerate() {
            assert!(
                entry.KernelTime >= entry.IdleTime && entry.IdleTime >= 0 && entry.UserTime >= 0,
                "(Ex entry {processor}): expected non-negative times with kernel >= idle | \
                 received: idle {}, kernel {}, user {}",
                entry.IdleTime,
                entry.KernelTime,
                entry.UserTime
            );
        }
    }

    #[test]
    fn the_ex_call_refuses_a_group_the_machine_does_not_have() {
        let groups = processor_groups();
        for group in [groups, groups + 1, u16::MAX] {
            let answer = call_kernel(Some(group), active_processors_of_group_zero() + 16);
            assert_eq!(
                answer.status, STATUS_INVALID_PARAMETER,
                "(Ex call for group {group} of {groups}): expected STATUS_INVALID_PARAMETER | \
                 received: {:#x}",
                answer.status
            );
            assert!(answer.entries.is_empty());
        }
    }

    /// Measured on this class: a length that is not a whole number of entries
    /// and too short gets `STATUS_INFO_LENGTH_MISMATCH` and the size of the
    /// whole group. `KernelTimes::query` never sends such a length, but if a
    /// Windows answered a mismatch for its own it would grow the buffer from
    /// this size.
    #[test]
    fn a_length_short_of_the_group_by_a_part_of_an_entry_reports_the_size_it_needs() {
        let active = active_processors_of_group_zero();
        for group in calls_for_group_zero() {
            let answer = call_kernel_declaring(group, active, 1);
            assert_eq!(
                answer.status, STATUS_INFO_LENGTH_MISMATCH,
                "(call for group {group:?}, length one byte short of {active} entries): expected \
                 STATUS_INFO_LENGTH_MISMATCH | received: {:#x}",
                answer.status
            );
            assert_eq!(
                answer.returned as usize,
                active * ENTRY_BYTES,
                "(length reported for group {group:?}): expected the size of {active} entries"
            );
            assert!(answer.entries.is_empty());
        }
    }

    /// Measured on this class, and why `KernelTimes::query` checks the
    /// group's count before each call: a length of whole entries that holds
    /// fewer than the group is filled and answered as a success, with the
    /// bytes it wrote, so a buffer that is too small is never reported
    /// (decision 33).
    #[test]
    fn a_length_of_fewer_whole_entries_than_the_group_is_filled_and_succeeds() {
        let active = active_processors_of_group_zero();
        if active < 2 {
            return;
        }
        for group in calls_for_group_zero() {
            let answer = call_kernel(group, active - 1);
            assert!(
                answer.status >= 0,
                "(call for group {group:?}, room for {} of {active} entries): expected a success \
                 | received: {:#x}",
                active - 1,
                answer.status
            );
            assert_eq!(
                (answer.entries.len(), answer.returned as usize),
                (active - 1, (active - 1) * ENTRY_BYTES),
                "(entries and bytes filled for group {group:?}): expected what the buffer holds"
            );
        }
    }

    #[test]
    fn the_buffer_holds_the_groups_current_count_and_never_shrinks() {
        assert_eq!(entries_to_hold(28, 20), 28, "(a group grew from 20 to 28)");
        assert_eq!(entries_to_hold(28, 28), 28, "(unchanged)");
        assert_eq!(entries_to_hold(20, 28), 28, "(a smaller count leaves the buffer)");
        assert_eq!(entries_to_hold(0, 28), 28, "(a count that failed to read, 0, leaves it)");
        assert_eq!(entries_to_hold(1, 0), 1, "(an empty buffer)");
        assert_eq!(entries_to_hold(u32::MAX, 1), u32::MAX as usize, "(the largest count)");
    }

    /// A buffer sized at startup, then a processor added: simulated by a
    /// buffer one entry short of the real group. Without the check before the
    /// call, the kernel fills it and answers success (the test above), so the
    /// last processor would be left out.
    #[test]
    fn a_buffer_one_entry_short_of_the_group_is_made_room_for_and_the_last_processor_is_read() {
        let active = active_processors_of_group_zero();
        for extended in [false, true] {
            if !extended && !one_group_machine() {
                continue;
            }
            let short = vec![Entry::default(); active - 1];
            let mut kernel = KernelTimes { entries: short, groups: 1, extended };
            let mut out = Vec::new();
            assert!(
                kernel.read_group(0, &mut out),
                "(read, extended: {extended}): expected success"
            );
            assert_eq!(
                out.len(),
                active,
                "(entries read from a buffer one short, extended: {extended}): expected \
                 GetActiveProcessorCount(0)"
            );
            assert_eq!(
                kernel.entries.len(),
                active,
                "(buffer after the read, extended: {extended}): expected room for the group"
            );
        }
    }

    #[test]
    fn a_read_allocates_nothing_while_the_count_is_unchanged() {
        let active = active_processors_of_group_zero();
        let mut kernel =
            KernelTimes { entries: vec![Entry::default(); active + 16], groups: 1, extended: true };
        let before = (kernel.entries.as_ptr(), kernel.entries.len(), kernel.entries.capacity());
        let mut out = Vec::new();
        for _ in 0..3 {
            assert!(kernel.read_group(0, &mut out), "(read): expected success");
        }
        assert_eq!(
            (kernel.entries.as_ptr(), kernel.entries.len(), kernel.entries.capacity()),
            before,
            "(buffer after three reads at an unchanged count): expected the same allocation"
        );
        assert_eq!(out.len(), 3 * active, "(entries appended by three reads)");
    }

    #[test]
    fn the_buffer_grows_to_the_size_the_kernel_reports_and_at_least_doubles() {
        let wanted = |bytes: usize, held: usize| entries_wanted(bytes as u32, held);
        assert_eq!(wanted(28 * ENTRY_BYTES, 1), 28, "(28 entries reported, 1 held)");
        assert_eq!(wanted(28 * ENTRY_BYTES, 20), 40, "(28 reported, 20 held: at least double)");
        assert_eq!(wanted(28 * ENTRY_BYTES - 1, 1), 28, "(a partial trailing entry counts)");
        assert_eq!(wanted(0, 5), 10, "(nothing reported: double)");
    }

    #[test]
    fn a_read_forced_through_the_group_call_matches_the_plain_read() {
        if !one_group_machine() {
            return;
        }
        let capacity = active_processors_of_group_zero();
        let mut plain = KernelTimes::new();
        assert!(!plain.extended, "(one group): expected the plain call");
        // One group, sent through the path a machine with several takes.
        let mut forced =
            KernelTimes { entries: vec![Entry::default(); capacity], groups: 1, extended: true };
        let (mut before, mut during, mut after) = (Vec::new(), Vec::new(), Vec::new());
        assert!(plain.read(&mut before), "(plain read): expected success");
        assert!(forced.read(&mut during), "(read through the Ex call): expected success");
        assert!(plain.read(&mut after), "(plain read): expected success");
        assert_between("forced Ex read between two plain reads", &before, &during, &after);
    }

    #[test]
    fn a_machine_with_one_group_reads_with_the_plain_call_and_one_with_more_with_the_ex_call() {
        let kernel = KernelTimes::new();
        assert_eq!(
            kernel.extended,
            kernel.groups > 1,
            "(call used for {} group(s)): expected the Ex call exactly when there are several",
            kernel.groups
        );
    }

    fn provider(
        reads: Vec<Option<Vec<CpuTimes>>>,
        threads: usize,
        clock: Option<ClockModel>,
    ) -> CpuProvider {
        CpuProvider::new("Test CPU".into(), threads, ScriptedTimes::new(reads), clock)
    }

    fn sample(provider: &mut CpuProvider) -> Vec<Option<f64>> {
        let mut out = Vec::new();
        provider.sample(&mut out);
        out
    }

    #[test]
    fn sensors_cover_total_clock_and_every_thread_with_unique_keys() {
        let clock = ClockModel { nominal_mhz: 2400.0, performance: None };
        let specs = provider(vec![], 3, Some(clock)).sensors();
        let keys: Vec<_> = specs.iter().map(|spec| spec.key.as_str()).collect();
        assert_eq!(
            keys,
            ["cpu.load", "cpu.clock", "cpu.thread0.load", "cpu.thread1.load", "cpu.thread2.load"]
        );
        assert_eq!(keys.iter().collect::<HashSet<_>>().len(), keys.len());
        assert!(
            specs.iter().all(|spec| spec.device == "Test CPU" && spec.class == DeviceClass::Cpu)
        );
    }

    #[test]
    fn clock_sensor_is_omitted_without_a_nominal_frequency() {
        let keys: Vec<_> = provider(vec![], 1, None).sensors().into_iter().map(|s| s.key).collect();
        assert_eq!(keys, ["cpu.load", "cpu.thread0.load"]);
    }

    #[test]
    fn first_sample_has_no_load() {
        let mut cpu = provider(vec![Some(vec![times(0, 100), times(0, 100)])], 2, None);
        assert_eq!(sample(&mut cpu), [None, None, None]);
    }

    #[test]
    fn load_is_the_busy_share_of_the_interval() {
        let reads = vec![
            Some(vec![times(0, 0), times(0, 0)]),
            // Thread 0: 25 of 100 ticks idle; thread 1: all idle.
            Some(vec![times(25, 100), times(100, 100)]),
        ];
        let mut cpu = provider(reads, 2, None);
        sample(&mut cpu);
        // Total: 125 idle of 200 ticks.
        assert_eq!(sample(&mut cpu), [Some(37.5), Some(75.0), Some(0.0)]);
    }

    #[test]
    fn load_uses_only_the_latest_interval() {
        let reads =
            vec![Some(vec![times(0, 0)]), Some(vec![times(0, 100)]), Some(vec![times(100, 200)])];
        let mut cpu = provider(reads, 1, None);
        sample(&mut cpu);
        assert_eq!(sample(&mut cpu), [Some(100.0), Some(100.0)]);
        assert_eq!(sample(&mut cpu), [Some(0.0), Some(0.0)]);
    }

    #[test]
    fn thread_whose_counter_went_backwards_has_no_load_but_others_and_the_total_do() {
        let reads = vec![
            Some(vec![times(50, 100), times(50, 100)]),
            Some(vec![times(10, 50), times(60, 200)]),
        ];
        let mut cpu = provider(reads, 2, None);
        sample(&mut cpu);
        // The total ignores the processor that stepped back: 10 idle of 100.
        assert_eq!(sample(&mut cpu), [Some(90.0), None, Some(90.0)]);
    }

    #[test]
    fn one_processor_stepping_back_a_tick_does_not_blank_the_total() {
        // Measured on a real machine: processor 17 read 156 250 units (one
        // 15.6 ms tick) lower on both idle and total, 27 others advanced.
        const TICK: u64 = 156_250;
        let before: Vec<CpuTimes> = (0..28).map(|_| times(1_000_000, 1_100_000)).collect();
        let mut after: Vec<CpuTimes> = (0..28).map(|_| times(1_900_000, 2_000_000)).collect();
        after[17] = times(1_000_000 - TICK, 1_100_000 - TICK);
        // 27 processors: 900 000 idle of 900 000 total.
        assert_eq!(total_load(&before, &after), Some(0.0));
        // Without the saturation the whole sample would have been None.
        assert_eq!(thread_load(&before[17], &after[17]), None);
        assert_eq!(thread_load(&before[0], &after[0]), Some(0.0));
    }

    #[test]
    fn total_load_of_an_interval_where_every_counter_stepped_back_is_unknown() {
        let before = [times(100, 200), times(100, 200)];
        let after = [times(50, 150), times(50, 150)];
        assert_eq!(total_load(&before, &after), None, "no elapsed ticks at all");
    }

    #[test]
    fn failed_read_gives_no_values_and_keeps_the_baseline() {
        let reads = vec![Some(vec![times(0, 0)]), None, Some(vec![times(50, 100)])];
        let mut cpu = provider(reads, 1, None);
        sample(&mut cpu);
        assert_eq!(sample(&mut cpu), [None, None]);
        assert_eq!(
            sample(&mut cpu),
            [Some(50.0), Some(50.0)],
            "the interval spans the failed read"
        );
    }

    #[test]
    fn processor_that_appears_later_has_no_baseline_and_drops_the_total() {
        let reads = vec![Some(vec![times(0, 0)]), Some(vec![times(0, 100), times(0, 100)])];
        let mut cpu = provider(reads, 2, None);
        sample(&mut cpu);
        assert_eq!(sample(&mut cpu), [None, Some(100.0), None]);
    }

    #[test]
    fn sample_always_returns_one_value_per_sensor() {
        let clock = ClockModel { nominal_mhz: 2400.0, performance: None };
        let mut cpu = provider(vec![None, Some(vec![times(0, 1)])], 4, Some(clock));
        let expected = cpu.sensors().len();
        assert_eq!(sample(&mut cpu).len(), expected, "failed read");
        assert_eq!(sample(&mut cpu).len(), expected, "one processor reported, four declared");
    }

    #[test]
    fn clock_scales_nominal_by_processor_performance() {
        let performance =
            ScriptedPerformance { values: [None, Some(100.0), Some(137.5), Some(40.0)].into() };
        let clock = ClockModel { nominal_mhz: 2400.0, performance: Some(Box::new(performance)) };
        let mut cpu = provider(vec![], 0, Some(clock));
        let clocks: Vec<_> = (0..4).map(|_| sample(&mut cpu)[1]).collect();
        assert_eq!(clocks, [None, Some(2400.0), Some(3300.0), Some(960.0)]);
    }

    #[test]
    fn clock_without_a_performance_counter_stays_at_nominal() {
        let clock = ClockModel { nominal_mhz: 2400.0, performance: None };
        let mut cpu = provider(vec![], 0, Some(clock));
        assert_eq!(sample(&mut cpu)[1], Some(2400.0));
    }

    #[test]
    fn implausible_performance_is_not_a_clock() {
        let performance = ScriptedPerformance { values: [Some(0.0), Some(-5.0), Some(1e9)].into() };
        let clock = ClockModel { nominal_mhz: 2400.0, performance: Some(Box::new(performance)) };
        let mut cpu = provider(vec![], 0, Some(clock));
        let clocks: Vec<_> = (0..3).map(|_| sample(&mut cpu)[1]).collect();
        assert_eq!(clocks, [None, None, None]);
    }

    #[test]
    fn total_load_sums_idle_and_total_across_processors_before_dividing() {
        // Averaging the per-processor percentages (100 and 0) would give 50.
        // Weighted by elapsed ticks it is 10 busy ticks out of 110.
        let previous = [times(0, 0), times(0, 0)];
        let current = [times(0, 10), times(100, 100)];
        let load = total_load(&previous, &current).unwrap();
        assert!(
            (load - 100.0 * 10.0 / 110.0).abs() < 1e-9,
            "total load: expected 9.0909 | received: {load}"
        );
    }
}
