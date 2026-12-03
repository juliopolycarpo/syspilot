//! Windows performance counters, read through the Performance Counter v2
//! consumer API of `advapi32` (`PerfOpenQueryHandle`, `PerfAddCounters`,
//! `PerfQueryCounterData`) and not through the Performance Data Helper (PDH).
//!
//! PDH takes counters by name. To turn a name into a counter, the first call
//! that does so in a process builds the system's counter name tables, which
//! costs a second of one processor and several megabytes in every fresh
//! process, and the sensor worker is one every time (decision 58). In the v2
//! API a counter set is a GUID and a counter a number, so this module asks
//! for the registration of the few sets it reads (about 30 ms in a fresh
//! process) and takes the data from the same providers PDH reads, with the
//! same counter types, so the values are the ones PDH gave.
//!
//! The paths are PDH's: `\Set(instance)\Counter` in English, so a localised
//! Windows works. The English names come from the sets' registration, and the
//! set GUIDs this build knows are checked against it, so a GUID that stopped
//! meaning the set falls back to a search by name instead of reading another
//! set's counter.
//!
//! Three counter types are understood: raw counts, 100 ns timers shown as a
//! percentage and averages of a count over a base count. A counter of another
//! type is refused when it is added, since a formula guessed for it would show
//! a wrong number, and so is one whose registration names a counter of its own
//! for the time or the frequency, or has a default scale, which this module
//! doesn't apply and PDH does. A rate has no value until its second collection,
//! as in PDH.
//!
//! The API is documented from Windows 10 version 1607 (the pages of
//! `PerfQueryCounterData` and `PerfQueryCounterSetRegistrationInfo` say so).

use std::fmt;
use std::mem::{offset_of, size_of};
use std::ptr;

use windows_sys::Win32::Foundation::{
    ERROR_INVALID_DATA, ERROR_MORE_DATA, ERROR_NOT_ENOUGH_MEMORY, ERROR_SUCCESS, HANDLE,
};
use windows_sys::Win32::System::Performance::{
    PERF_COUNTER_DATA, PERF_COUNTER_FRACTION, PERF_COUNTER_HEADER, PERF_COUNTER_IDENTIFIER,
    PERF_COUNTER_RATE, PERF_COUNTER_REG_INFO, PERF_DATA_HEADER, PERF_DELTA_COUNTER,
    PERF_DISPLAY_NO_SUFFIX, PERF_DISPLAY_NOSHOW, PERF_DISPLAY_PERCENT, PERF_ERROR_RETURN,
    PERF_INSTANCE_HEADER, PERF_MULTI_INSTANCES, PERF_MULTIPLE_INSTANCES, PERF_NUMBER_DECIMAL,
    PERF_REG_COUNTER_ENGLISH_NAMES, PERF_REG_COUNTER_STRUCT, PERF_REG_COUNTERSET_ENGLISH_NAME,
    PERF_SINGLE_COUNTER, PERF_SIZE_DWORD, PERF_SIZE_LARGE, PERF_STRING_BUFFER_HEADER,
    PERF_STRING_COUNTER_HEADER, PERF_TIMER_100NS, PERF_TYPE_COUNTER, PERF_TYPE_NUMBER,
    PerfAddCounters, PerfCloseQueryHandle, PerfEnumerateCounterSet, PerfOpenQueryHandle,
    PerfQueryCounterData, PerfQueryCounterInfo, PerfQueryCounterSetRegistrationInfo,
};
use windows_sys::core::GUID;

/// `PERF_COUNTER_RAWCOUNT`: a 32-bit count, shown as it is.
const RAW_COUNT: u32 =
    PERF_SIZE_DWORD | PERF_TYPE_NUMBER | PERF_NUMBER_DECIMAL | PERF_DISPLAY_NO_SUFFIX;
/// `PERF_COUNTER_LARGE_RAWCOUNT`: a 64-bit count, shown as it is.
const LARGE_RAW_COUNT: u32 =
    PERF_SIZE_LARGE | PERF_TYPE_NUMBER | PERF_NUMBER_DECIMAL | PERF_DISPLAY_NO_SUFFIX;
/// `PERF_100NSEC_TIMER`: time in 100 ns units that the counted thing was busy,
/// shown as the part of the elapsed time, in percent.
const TIMER_100NS: u32 = PERF_SIZE_LARGE
    | PERF_TYPE_COUNTER
    | PERF_COUNTER_RATE
    | PERF_TIMER_100NS
    | PERF_DELTA_COUNTER
    | PERF_DISPLAY_PERCENT;
/// `PERF_AVERAGE_BULK`: a count that grows with another one, its base, shown as
/// the ratio of how much each grew.
const AVERAGE_BULK: u32 =
    PERF_SIZE_LARGE | PERF_TYPE_COUNTER | PERF_COUNTER_FRACTION | PERF_DISPLAY_NOSHOW;

/// What a registration holds in a field that names a counter (`BaseCounterId`,
/// `PerfTimeId`, `PerfFreqId`) when there is none.
const NO_COUNTER: u32 = u32::MAX;
/// Bytes a first read of a query's data is given. A read that needs more says
/// how much, and the buffer grows to that.
const FIRST_READ_BYTES: usize = 4096;
/// Times a call that reports the size it needs is made with a buffer of that
/// size: the answer can grow between the two calls, as processes start.
const SIZE_ATTEMPTS: usize = 4;
/// Counter sets the first call of an enumeration has room for.
const FIRST_SET_ROOM: usize = 256;

/// A counter set's GUID, as the 128-bit number its text form spells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SetId(u128);

impl SetId {
    fn guid(self) -> GUID {
        GUID::from_u128(self.0)
    }

    fn from_guid(guid: &GUID) -> Self {
        let tail = u128::from(u64::from_be_bytes(guid.data4));
        Self(
            (u128::from(guid.data1) << 96)
                | (u128::from(guid.data2) << 80)
                | (u128::from(guid.data3) << 64)
                | tail,
        )
    }
}

/// The sets this build reads, by English name, with the GUIDs they have on the
/// development machine. The registration is asked for the name at the GUID
/// before it is used, and a set that isn't there is searched for by name.
const KNOWN_SETS: [(&str, SetId); 4] = [
    ("Processor Information", SetId(0xb4fc721a_0378_476f_89ba_a5a79f810b36)),
    ("GPU Engine", SetId(0x978c167d_4764_4d9c_9824_14747351dc81)),
    ("GPU Adapter Memory", SetId(0xbe2139c7_ab81_424d_b107_d87f7c9322ac)),
    ("Thermal Zone Information", SetId(0x52bc5412_dac2_449c_8bc2_96443888fe6b)),
];

/// What a counter's registration says about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CounterInfo {
    /// The counter type: how the raw values become a number.
    counter_type: u32,
    /// The counter that the values of this one are divided by, if any.
    base: Option<u32>,
    /// A counter whose value is the time a rate is taken over, in place of the
    /// time of the sample (`PerfTimeId`).
    time_id: Option<u32>,
    /// A counter whose value is the frequency of the time (`PerfFreqId`).
    frequency_id: Option<u32>,
    /// The power of ten that PDH multiplies the value by unless it is asked not
    /// to (`DefaultScale`).
    scale: i32,
}

impl CounterInfo {
    /// How the counter's values become a number as PDH makes it, `None` if this
    /// module doesn't do that: a type it has no formula for, or a registration
    /// with a time counter, a frequency counter or a scale of its own, none of
    /// which this module applies. A counter like that would show a number that
    /// isn't PDH's.
    fn formula(&self) -> Option<Formula> {
        let plain = self.time_id.is_none() && self.frequency_id.is_none() && self.scale == 0;
        plain.then(|| Formula::of(self.counter_type)).flatten()
    }
}

/// The calls of the consumer API that [`Query`] makes. [`Win32Counters`] makes
/// them for real; a test's fake answers from a script.
trait CounterApi: Send {
    /// The English name of a counter set, `None` if no such set is registered.
    fn set_name(&mut self, set: SetId) -> Option<String>;
    /// Every registered counter set.
    fn sets(&mut self) -> Vec<SetId>;
    /// The English names of a set's counters, with their numbers.
    fn counter_names(&mut self, set: SetId) -> Vec<(u32, String)>;
    /// The registration of one counter of a set.
    fn counter_info(&mut self, set: SetId, counter: u32) -> Option<CounterInfo>;
    /// Opens a query of its own for `counters` of `set`, for the instance
    /// called `instance` (`*` for every one).
    fn open(&mut self, set: SetId, counters: &[u32], instance: &str) -> Option<Box<dyn Reader>>;
}

/// One open query.
trait Reader: Send {
    /// The numbers of the counters it reads, in the order their data comes back.
    fn order(&mut self) -> Option<Vec<u32>>;
    /// The data of one collection, `None` when the collection failed.
    fn read(&mut self) -> Option<&[u8]>;
}

// ---- the bytes of the API ------------------------------------------------

fn bytes_at(bytes: &[u8], at: usize, length: usize) -> Option<&[u8]> {
    bytes.get(at..at.checked_add(length)?)
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes_at(bytes, at, 4)?.try_into().ok()?))
}

fn u64_at(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(bytes_at(bytes, at, 8)?.try_into().ok()?))
}

fn i64_at(bytes: &[u8], at: usize) -> Option<i64> {
    Some(i64::from_le_bytes(bytes_at(bytes, at, 8)?.try_into().ok()?))
}

/// A name as the data holds it: UTF-16 units, cut at the first NUL. It borrows
/// the bytes of the answer, so reading one copies nothing; a collection of 500
/// instances would otherwise make a string for each, every time.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Name<'a>(&'a [u8]);

impl<'a> Name<'a> {
    /// The name of no instance: what a counter of a single instance has.
    const EMPTY: Name<'static> = Name(&[]);

    /// The name in `bytes`: the units up to the first NUL, or all of them. A
    /// last odd byte isn't a unit.
    fn new(bytes: &'a [u8]) -> Self {
        let units = bytes.as_chunks::<2>().0.iter().take_while(|pair| **pair != [0, 0]).count();
        Self(bytes.get(..units * 2).unwrap_or_default())
    }

    /// Appends the text of the name to `out`. A unit that isn't valid UTF-16
    /// becomes U+FFFD.
    fn push_text(&self, out: &mut String) {
        let units = self.0.as_chunks::<2>().0.iter().map(|&pair| u16::from_le_bytes(pair));
        out.extend(
            char::decode_utf16(units).map(|unit| unit.unwrap_or(char::REPLACEMENT_CHARACTER)),
        );
    }
}

impl fmt::Debug for Name<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut text = String::new();
        self.push_text(&mut text);
        fmt::Debug::fmt(&text, formatter)
    }
}

/// The text of the UTF-16 units in `bytes`, up to the first NUL or the end.
fn utf16_text(bytes: &[u8]) -> String {
    let mut text = String::new();
    Name::new(bytes).push_text(&mut text);
    text
}

/// The counters of a `PERF_REG_COUNTER_ENGLISH_NAMES` answer: a
/// `PERF_STRING_BUFFER_HEADER`, then one `PERF_STRING_COUNTER_HEADER` for each
/// counter that holds the offset of its name. A counter with no name has an
/// offset outside the answer and is left out.
fn parse_counter_names(bytes: &[u8]) -> Vec<(u32, String)> {
    let Some(count) = u32_at(bytes, offset_of!(PERF_STRING_BUFFER_HEADER, dwCounters)) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for index in 0..count as usize {
        let at = size_of::<PERF_STRING_BUFFER_HEADER>()
            + index * size_of::<PERF_STRING_COUNTER_HEADER>();
        let id = u32_at(bytes, at + offset_of!(PERF_STRING_COUNTER_HEADER, dwCounterId));
        let offset = u32_at(bytes, at + offset_of!(PERF_STRING_COUNTER_HEADER, dwOffset));
        let (Some(id), Some(offset)) = (id, offset) else { break };
        if let Some(text) = bytes.get(offset as usize..) {
            names.push((id, utf16_text(text)));
        }
    }
    names
}

/// What a `PERF_REG_COUNTER_STRUCT` answer says about the counter.
fn parse_counter_info(bytes: &[u8]) -> Option<CounterInfo> {
    let counter = |at: usize| u32_at(bytes, at).map(|id| (id != NO_COUNTER).then_some(id));
    Some(CounterInfo {
        counter_type: u32_at(bytes, offset_of!(PERF_COUNTER_REG_INFO, Type))?,
        base: counter(offset_of!(PERF_COUNTER_REG_INFO, BaseCounterId))?,
        time_id: counter(offset_of!(PERF_COUNTER_REG_INFO, PerfTimeId))?,
        frequency_id: counter(offset_of!(PERF_COUNTER_REG_INFO, PerfFreqId))?,
        scale: u32_at(bytes, offset_of!(PERF_COUNTER_REG_INFO, DefaultScale))? as i32,
    })
}

/// A raw value of a counter: 32 or 64 bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Raw {
    value: u64,
    wide: bool,
}

impl Raw {
    const NONE: Self = Self { value: 0, wide: true };

    /// How much the count grew since `earlier`. A 32-bit count wraps around
    /// (the difference is modulo 2^32); a 64-bit one that went backwards was
    /// reset and has no difference.
    fn since(self, earlier: Self) -> Option<u64> {
        if self.wide && earlier.wide {
            self.value.checked_sub(earlier.value)
        } else {
            Some(u64::from((self.value as u32).wrapping_sub(earlier.value as u32)))
        }
    }
}

/// What the data of one counter holds. The names borrow the answer.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Reading<'a> {
    /// The provider gave no data, with this status.
    Failed(u32),
    /// A counter of a single instance.
    One(Raw),
    /// A counter of every instance, by instance name.
    Instances(Vec<(Name<'a>, Raw)>),
}

/// The answer of one `PerfQueryCounterData`: the time and each counter's
/// reading, in the order of [`Reader::order`].
#[derive(Debug, PartialEq, Eq)]
struct Sample<'a> {
    /// When the data was taken, in 100 ns units.
    time_100ns: i64,
    readings: Vec<Reading<'a>>,
}

/// A `PERF_COUNTER_DATA` block at `at`: the raw value, and the block's size.
fn counter_data_at(bytes: &[u8], at: usize) -> Option<(Raw, usize)> {
    let data_size = u32_at(bytes, at + offset_of!(PERF_COUNTER_DATA, dwDataSize))?;
    let block_size = u32_at(bytes, at + offset_of!(PERF_COUNTER_DATA, dwSize))? as usize;
    let data_at = at + size_of::<PERF_COUNTER_DATA>();
    let raw = match data_size {
        4 => Raw { value: u64::from(u32_at(bytes, data_at)?), wide: false },
        8 => Raw { value: u64_at(bytes, data_at)?, wide: true },
        _ => return None,
    };
    (block_size >= size_of::<PERF_COUNTER_DATA>() + data_size as usize).then_some((raw, block_size))
}

/// The instances of a `PERF_MULTI_INSTANCES` block at `at`: for each, a
/// `PERF_INSTANCE_HEADER` that ends with the instance's name, then a
/// `PERF_COUNTER_DATA` block.
fn instances_at(bytes: &[u8], at: usize) -> Option<Vec<(Name<'_>, Raw)>> {
    let count = u32_at(bytes, at + offset_of!(PERF_MULTI_INSTANCES, dwInstances))? as usize;
    // The count is the provider's word; a block holds no more than its bytes allow.
    let smallest = size_of::<PERF_INSTANCE_HEADER>() + size_of::<PERF_COUNTER_DATA>() + 4;
    let mut instances = Vec::with_capacity(count.min(bytes.len() / smallest));
    let mut at = at + size_of::<PERF_MULTI_INSTANCES>();
    for _ in 0..count {
        let header_size = u32_at(bytes, at + offset_of!(PERF_INSTANCE_HEADER, Size))? as usize;
        let name_at = at + size_of::<PERF_INSTANCE_HEADER>();
        let name =
            bytes_at(bytes, name_at, header_size.checked_sub(size_of::<PERF_INSTANCE_HEADER>())?)?;
        let data_at = at.checked_add(header_size)?;
        let (raw, data_size) = counter_data_at(bytes, data_at)?;
        instances.push((Name::new(name), raw));
        at = data_at.checked_add(data_size)?;
    }
    Some(instances)
}

/// One counter's `PERF_COUNTER_HEADER` block: a status and a type, then the
/// data that the type says.
fn reading_of(block: &[u8]) -> Option<Reading<'_>> {
    let status = u32_at(block, offset_of!(PERF_COUNTER_HEADER, dwStatus))?;
    let kind = u32_at(block, offset_of!(PERF_COUNTER_HEADER, dwType))? as i32;
    let body = size_of::<PERF_COUNTER_HEADER>();
    Some(match kind {
        PERF_ERROR_RETURN => Reading::Failed(status),
        _ if status != ERROR_SUCCESS => Reading::Failed(status),
        PERF_SINGLE_COUNTER => counter_data_at(block, body)
            .map_or(Reading::Failed(ERROR_INVALID_DATA), |(raw, _)| Reading::One(raw)),
        PERF_MULTIPLE_INSTANCES => Reading::Instances(instances_at(block, body)?),
        // Only single counters and one counter of every instance are asked for.
        _ => Reading::Failed(ERROR_INVALID_DATA),
    })
}

/// A `PERF_DATA_HEADER` and the counter blocks after it. `None` for an answer
/// whose sizes don't fit its bytes.
fn parse_sample(bytes: &[u8]) -> Option<Sample<'_>> {
    let total = u32_at(bytes, offset_of!(PERF_DATA_HEADER, dwTotalSize))? as usize;
    let count = u32_at(bytes, offset_of!(PERF_DATA_HEADER, dwNumCounters))?;
    let time_100ns = i64_at(bytes, offset_of!(PERF_DATA_HEADER, PerfTime100NSec))?;
    // Nothing past the size the header gives is read.
    let bytes = bytes.get(..total)?;
    let mut at = size_of::<PERF_DATA_HEADER>();
    let mut readings = Vec::new();
    for _ in 0..count {
        let size = u32_at(bytes, at + offset_of!(PERF_COUNTER_HEADER, dwSize))? as usize;
        if size < size_of::<PERF_COUNTER_HEADER>() {
            return None;
        }
        readings.push(reading_of(bytes_at(bytes, at, size)?)?);
        at += size;
    }
    Some(Sample { time_100ns, readings })
}

/// The `PERF_COUNTER_IDENTIFIER` blocks that ask for `counters` of `set` for
/// `instance`, one block for each counter: the structure, the instance name
/// with its NUL, and padding to a multiple of 8 bytes.
fn identifier_blocks(set: SetId, counters: &[u32], instance: &str) -> Vec<u8> {
    let name: Vec<u8> = instance.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect();
    let block_size = (size_of::<PERF_COUNTER_IDENTIFIER>() + name.len()).next_multiple_of(8);
    let guid = set.guid();
    let mut guid_bytes = Vec::with_capacity(size_of::<GUID>());
    guid_bytes.extend(guid.data1.to_le_bytes());
    guid_bytes.extend(guid.data2.to_le_bytes());
    guid_bytes.extend(guid.data3.to_le_bytes());
    guid_bytes.extend(guid.data4);
    let mut blocks = vec![0u8; block_size * counters.len()];
    for (block, &counter) in blocks.chunks_exact_mut(block_size).zip(counters) {
        let mut put = |at: usize, bytes: &[u8]| block[at..at + bytes.len()].copy_from_slice(bytes);
        put(offset_of!(PERF_COUNTER_IDENTIFIER, CounterSetGuid), &guid_bytes);
        put(offset_of!(PERF_COUNTER_IDENTIFIER, Size), &(block_size as u32).to_le_bytes());
        put(offset_of!(PERF_COUNTER_IDENTIFIER, CounterId), &counter.to_le_bytes());
        // Every instance id: the name is what picks the instance.
        put(offset_of!(PERF_COUNTER_IDENTIFIER, InstanceId), &u32::MAX.to_le_bytes());
        put(size_of::<PERF_COUNTER_IDENTIFIER>(), &name);
    }
    blocks
}

/// What each block of a sequence of `PERF_COUNTER_IDENTIFIER` blocks holds in
/// the field at `field_at`, in the order of the blocks.
fn block_fields(blocks: &[u8], field_at: usize) -> Option<Vec<u32>> {
    let mut at = 0;
    let mut fields = Vec::new();
    while at < blocks.len() {
        let size = u32_at(blocks, at + offset_of!(PERF_COUNTER_IDENTIFIER, Size))? as usize;
        if size < size_of::<PERF_COUNTER_IDENTIFIER>() {
            return None;
        }
        fields.push(u32_at(blocks, at + field_at)?);
        at += size;
    }
    Some(fields)
}

/// The counter numbers in the order their data comes back, from what
/// `PerfQueryCounterInfo` returns: blocks that each hold the `Index` where the
/// data of that counter is. The order isn't the order they were added in: a
/// query that holds counters of several sets answers set by set.
fn counter_order(blocks: &[u8]) -> Option<Vec<u32>> {
    let indexes = block_fields(blocks, offset_of!(PERF_COUNTER_IDENTIFIER, Index))?;
    let counters = block_fields(blocks, offset_of!(PERF_COUNTER_IDENTIFIER, CounterId))?;
    let mut order: Vec<(u32, u32)> = indexes.into_iter().zip(counters).collect();
    order.sort_unstable_by_key(|&(index, _)| index);
    Some(order.into_iter().map(|(_, counter)| counter).collect())
}

// ---- values ----------------------------------------------------------------

/// How a counter's raw values become a number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Formula {
    /// The raw value.
    Raw,
    /// 100 times the growth of the count over the time that elapsed, in 100 ns
    /// units.
    TimerPercent,
    /// The growth of the count over the growth of its base.
    AverageBulk,
}

impl Formula {
    fn of(counter_type: u32) -> Option<Self> {
        match counter_type {
            RAW_COUNT | LARGE_RAW_COUNT => Some(Self::Raw),
            TIMER_100NS => Some(Self::TimerPercent),
            AVERAGE_BULK => Some(Self::AverageBulk),
            _ => None,
        }
    }

    /// The number for the counts `now` and the counts `before` that were taken
    /// `elapsed_100ns` earlier. `None` while a rate has no earlier counts, or
    /// when they can't make a number: a count that went backwards, a base that
    /// didn't grow, no time between them.
    fn apply(self, now: Counts, before: Option<Counts>, elapsed_100ns: i64) -> Option<f64> {
        let number = match self {
            Self::Raw => now.count.value as f64,
            Self::TimerPercent => {
                let grown = now.count.since(before?.count)?;
                (elapsed_100ns > 0).then(|| 100.0 * grown as f64 / elapsed_100ns as f64)?
            }
            Self::AverageBulk => {
                let before = before?;
                let grown = now.count.since(before.count)?;
                let base = now.base.since(before.base)?;
                (base > 0).then(|| grown as f64 / base as f64)?
            }
        };
        number.is_finite().then_some(number)
    }
}

/// What one instance of a counter held in a collection: its raw value, and the
/// raw value of its base for a counter that has one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Counts {
    count: Raw,
    base: Raw,
}

/// Where the name of an instance is in the names of its [`Snapshot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Span {
    start: usize,
    end: usize,
}

/// One instance of a counter in a collection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Item {
    name: Span,
    counts: Counts,
}

/// The entry of `entries` that `matches`, looking from `*hint` to the end and
/// then from the start, and leaving `*hint` after the entry it found. The
/// instances of a counter come back in the order they came last time, with a
/// few added or gone, so the entry looked for is usually the next one and no
/// index of the entries has to be built; an entry that is somewhere else, or
/// isn't there, takes one pass over them.
fn find_near<T>(entries: &[T], hint: &mut usize, matches: impl Fn(&T) -> bool) -> Option<usize> {
    let start = (*hint).min(entries.len());
    let (head, tail) = entries.split_at(start);
    let found = tail
        .iter()
        .position(&matches)
        .map(|offset| start + offset)
        .or_else(|| head.iter().position(&matches))?;
    *hint = found + 1;
    Some(found)
}

/// A counter's instances as one collection read them. The names of every
/// instance are in one string, and a snapshot is filled in again over the
/// buffers of the one before it, so a steady-state collection makes no
/// allocation per instance.
#[derive(Debug, Default)]
struct Snapshot {
    time_100ns: i64,
    names: String,
    items: Vec<Item>,
}

impl Snapshot {
    fn name(&self, item: &Item) -> &str {
        self.names.get(item.name.start..item.name.end).unwrap_or_default()
    }

    /// The counts of the instance called `name`, looking from `*hint` on, as
    /// [`find_near`] does.
    fn counts_of(&self, name: &str, hint: &mut usize) -> Option<Counts> {
        let found = find_near(&self.items, hint, |item| self.name(item) == name)?;
        self.items.get(found).map(|item| item.counts)
    }

    fn push(&mut self, name: Name<'_>, counts: Counts) {
        let start = self.names.len();
        name.push_text(&mut self.names);
        self.items.push(Item { name: Span { start, end: self.names.len() }, counts });
    }

    /// Replaces what the snapshot holds with the instances of the counter at
    /// `value_at` among the readings of `sample`, each with the value of the
    /// base counter at `base_at` for the same instance. `false`, leaving the
    /// snapshot half filled, if the provider gave no data for either counter,
    /// or no base for an instance (a ratio without its base can't be shown).
    fn fill(&mut self, sample: &Sample<'_>, value_at: usize, base_at: Option<usize>) -> bool {
        self.time_100ns = sample.time_100ns;
        self.names.clear();
        self.items.clear();
        let base_reading = match base_at {
            Some(at) => match sample.readings.get(at) {
                Some(reading) => Some(reading),
                None => return false,
            },
            None => None,
        };
        let mut hint = 0;
        let mut base_of = |name: Name<'_>| match base_reading {
            None => Some(Raw::NONE),
            Some(Reading::One(raw)) => Some(*raw),
            Some(Reading::Instances(list)) => {
                find_near(list, &mut hint, |(known, _)| *known == name)
                    .and_then(|found| list.get(found))
                    .map(|&(_, raw)| raw)
            }
            Some(Reading::Failed(_)) => None,
        };
        match sample.readings.get(value_at) {
            Some(Reading::One(raw)) => {
                let Some(base) = base_of(Name::EMPTY) else { return false };
                self.push(Name::EMPTY, Counts { count: *raw, base });
            }
            Some(Reading::Instances(instances)) => {
                for &(name, raw) in instances {
                    let Some(base) = base_of(name) else { return false };
                    self.push(name, Counts { count: raw, base });
                }
            }
            Some(Reading::Failed(_)) | None => return false,
        }
        true
    }
}

/// A counter added to a [`Query`].
struct Counter {
    reader: Box<dyn Reader>,
    formula: Formula,
    /// Where the counter's data and its base's come back among the readings.
    value_at: usize,
    base_at: Option<usize>,
    /// The last two collections, if both worked.
    previous: Option<Snapshot>,
    current: Option<Snapshot>,
    /// The buffers of a snapshot that isn't either, for the next collection to
    /// fill in.
    spare: Snapshot,
}

impl Counter {
    /// Reads the counter. A failed read leaves no baseline: a rate has no
    /// value until two collections in a row have worked.
    fn collect(&mut self) -> bool {
        let (value_at, base_at) = (self.value_at, self.base_at);
        // The snapshot that is two collections old is written over.
        let mut next = self.previous.take().unwrap_or_else(|| std::mem::take(&mut self.spare));
        let filled = self
            .reader
            .read()
            .and_then(parse_sample)
            .is_some_and(|sample| next.fill(&sample, value_at, base_at));
        if filled {
            self.previous = self.current.take();
            self.current = Some(next);
        } else {
            // No baseline for the next one either.
            self.spare = next;
            self.current = None;
        }
        self.current.is_some()
    }

    /// The number of a counter with one instance. A counter of several has no
    /// single value, as in PDH.
    fn value(&self) -> Option<f64> {
        let now = self.current.as_ref()?;
        let [item] = now.items.as_slice() else { return None };
        let before = self.previous.as_ref();
        self.formula.apply(
            item.counts,
            before.and_then(|snapshot| snapshot.counts_of(now.name(item), &mut 0)),
            before.map_or(0, |snapshot| now.time_100ns.saturating_sub(snapshot.time_100ns)),
        )
    }

    fn for_each_instance(&self, visit: &mut dyn FnMut(&str, f64)) -> bool {
        let Some(now) = &self.current else { return false };
        // A raw count needs no earlier reading, so it isn't matched to one.
        let before = self.previous.as_ref().filter(|_| self.formula != Formula::Raw);
        let elapsed =
            before.map_or(0, |previous| now.time_100ns.saturating_sub(previous.time_100ns));
        let mut hint = 0;
        for item in &now.items {
            let name = now.name(item);
            let earlier = before.and_then(|previous| previous.counts_of(name, &mut hint));
            if let Some(number) = self.formula.apply(item.counts, earlier, elapsed) {
                visit(name, number);
            }
        }
        true
    }
}

/// A counter path: `\Set(instance)\Counter`, with `(instance)` left out for a
/// set of a single instance.
#[derive(Debug, PartialEq, Eq)]
struct CounterPath<'a> {
    set: &'a str,
    instance: Option<&'a str>,
    counter: &'a str,
}

impl<'a> CounterPath<'a> {
    fn parse(path: &'a str) -> Option<Self> {
        let rest = path.strip_prefix('\\')?;
        // The counter has no backslash; an instance may (`\_TZ.TZ00`).
        let (head, counter) = rest.rsplit_once('\\')?;
        let (set, instance) = match head.split_once('(') {
            Some((set, instance)) => (set, Some(instance.strip_suffix(')')?)),
            None => (head, None),
        };
        let complete = !set.is_empty() && !counter.is_empty() && instance != Some("");
        complete.then_some(Self { set, instance, counter })
    }
}

/// Identifies a counter added to a [`Query`]. Only valid for that query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CounterId(usize);

/// A set of counters read together.
pub(crate) struct Query {
    api: Box<dyn CounterApi>,
    /// The sets looked up so far, by English name: `None` for one this
    /// machine doesn't have.
    sets: Vec<(String, Option<SetId>)>,
    counters: Vec<Counter>,
}

impl Query {
    /// An empty query on the local machine's counters.
    pub(crate) fn new() -> Self {
        Self::over(Box::new(Win32Counters))
    }

    fn over(api: Box<dyn CounterApi>) -> Self {
        Self { api, sets: Vec::new(), counters: Vec::new() }
    }

    /// The set called `name` in English: the GUID this build knows for it when
    /// the registration agrees, else the first registered set of that name.
    fn find_set(&mut self, name: &str) -> Option<SetId> {
        let called = |api: &mut dyn CounterApi, set| {
            api.set_name(set).is_some_and(|actual| actual.eq_ignore_ascii_case(name))
        };
        let known = KNOWN_SETS.iter().find(|(known, _)| known.eq_ignore_ascii_case(name));
        if let Some(&(_, set)) = known
            && called(self.api.as_mut(), set)
        {
            return Some(set);
        }
        let registered = self.api.sets();
        registered.into_iter().find(|&set| called(self.api.as_mut(), set))
    }

    fn set_id(&mut self, name: &str) -> Option<SetId> {
        if let Some((_, found)) =
            self.sets.iter().find(|(known, _)| known.eq_ignore_ascii_case(name))
        {
            return *found;
        }
        let found = self.find_set(name);
        self.sets.push((name.to_owned(), found));
        found
    }

    /// Adds the counter with the English `path`, e.g.
    /// `\GPU Engine(*)\Utilization Percentage`. `None` if the set or counter
    /// does not exist on this machine, has a type or a registration this module
    /// has no formula for ([`CounterInfo::formula`]), or can't be opened.
    ///
    /// Only counter sets registered with the v2 provider API are there to
    /// find (the sets of GPU, thermal zone and processor information are), and
    /// the path names an instance, or `*` for every one: a set of a single
    /// instance has no name to give, and none of the counters read here is in
    /// one, so the identifier that asks for it hasn't been measured.
    pub(crate) fn add_counter(&mut self, path: &str) -> Option<CounterId> {
        let path = CounterPath::parse(path)?;
        let instance = path.instance?;
        let set = self.set_id(path.set)?;
        let number = self
            .api
            .counter_names(set)
            .into_iter()
            .find(|(_, name)| name.eq_ignore_ascii_case(path.counter))?
            .0;
        let info = self.api.counter_info(set, number)?;
        let formula = info.formula()?;
        // A ratio is read together with its base, from the same query.
        let base = match formula {
            Formula::AverageBulk => Some(info.base?),
            Formula::Raw | Formula::TimerPercent => None,
        };
        let wanted: Vec<u32> = std::iter::once(number).chain(base).collect();
        let mut reader = self.api.open(set, &wanted, instance)?;
        let order = reader.order()?;
        let position = |counter: u32| order.iter().position(|&known| known == counter);
        let value_at = position(number)?;
        let base_at = match base {
            Some(base) => Some(position(base)?),
            None => None,
        };
        self.counters.push(Counter {
            reader,
            formula,
            value_at,
            base_at,
            previous: None,
            current: None,
            spare: Snapshot::default(),
        });
        Some(CounterId(self.counters.len() - 1))
    }

    /// Takes one sample of every counter. `false` if no counter could be read.
    pub(crate) fn collect(&mut self) -> bool {
        // Every counter is read, also after one has failed.
        self.counters.iter_mut().fold(false, |any, counter| counter.collect() | any)
    }

    /// The value of a single-instance counter, `None` while the counter has
    /// none (a rate before its second collection).
    pub(crate) fn value(&self, id: CounterId) -> Option<f64> {
        self.counters.get(id.0)?.value()
    }

    /// Calls `visit(instance_name, value)` for every instance of a wildcard
    /// counter that currently has a value. Returns `false` if the counter
    /// could not be read at all (distinct from "no instance has a value").
    pub(crate) fn for_each_instance(
        &self,
        id: CounterId,
        visit: &mut dyn FnMut(&str, f64),
    ) -> bool {
        self.counters.get(id.0).is_some_and(|counter| counter.for_each_instance(visit))
    }
}

// ---- Windows ---------------------------------------------------------------

/// A zeroed buffer of 8-byte words, so that the structures the API writes into
/// it are aligned.
struct Aligned {
    words: Vec<u64>,
}

impl Aligned {
    fn new(bytes: usize) -> Self {
        Self { words: vec![0; bytes.div_ceil(8)] }
    }

    fn holding(bytes: &[u8]) -> Self {
        let mut buffer = Self::new(bytes.len());
        for (word, chunk) in buffer.words.iter_mut().zip(bytes.chunks(8)) {
            let mut padded = [0u8; 8];
            padded[..chunk.len()].copy_from_slice(chunk);
            *word = u64::from_le_bytes(padded);
        }
        buffer
    }

    fn capacity(&self) -> u32 {
        u32::try_from(self.words.len() * 8).unwrap_or(u32::MAX)
    }

    fn as_mut_ptr(&mut self) -> *mut u8 {
        self.words.as_mut_ptr().cast()
    }

    /// The first `length` bytes, or all of them if there are fewer.
    fn bytes(&self, length: u32) -> &[u8] {
        let length = (length as usize).min(self.words.len() * 8);
        // SAFETY: `words` is a live allocation of `words.len() * 8` bytes, a
        // `u8` has no alignment to meet, every byte is initialised (the words
        // are zeroed first), and `length` is within it.
        unsafe { std::slice::from_raw_parts(self.words.as_ptr().cast::<u8>(), length) }
    }
}

/// Calls `read` with `first`, and with `bigger(needed)` each time it answers
/// `ERROR_NOT_ENOUGH_MEMORY`, at most [`SIZE_ATTEMPTS`] times. `read` takes the
/// buffer and the size field, as the `Perf*` calls do, and gives their status;
/// on `ERROR_SUCCESS` the size field holds what was written, on
/// `ERROR_NOT_ENOUGH_MEMORY` what is needed (a size, or a count for a buffer of
/// items). Gives back the last buffer, so a caller that keeps its buffer keeps
/// the grown one, and the size on success; `None` for any other status, for
/// attempts that all found the buffer too small, and for a needed size of
/// zero, which no larger buffer can answer.
fn read_growing<B>(
    first: B,
    mut read: impl FnMut(&mut B, &mut u32) -> u32,
    mut bigger: impl FnMut(u32) -> B,
) -> (B, Option<u32>) {
    let mut buffer = first;
    for _ in 0..SIZE_ATTEMPTS {
        let mut actual = 0u32;
        match read(&mut buffer, &mut actual) {
            ERROR_SUCCESS => return (buffer, Some(actual)),
            ERROR_NOT_ENOUGH_MEMORY if actual != 0 => buffer = bigger(actual),
            _ => return (buffer, None),
        }
    }
    (buffer, None)
}

/// [`read_growing`] over a zeroed [`Aligned`] buffer that grows to the size
/// asked for.
fn read_growing_aligned(
    start: usize,
    read: impl FnMut(&mut Aligned, &mut u32) -> u32,
) -> (Aligned, Option<u32>) {
    read_growing(Aligned::new(start), read, |needed| Aligned::new(needed as usize))
}

/// The calls for real.
struct Win32Counters;

/// What `PerfQueryCounterSetRegistrationInfo` answers for `set`: `code` says
/// what is asked, and `argument` is the counter number for the one request that
/// takes it.
fn registration_info(set: SetId, code: i32, argument: u32) -> Option<Vec<u8>> {
    let guid = set.guid();
    let (buffer, actual) = read_growing_aligned(FIRST_READ_BYTES, |buffer, actual| {
        // SAFETY: a null machine name is this machine; `guid` is a valid GUID;
        // `buffer` is writable for `capacity` bytes and 8-byte aligned;
        // `actual` is a valid out-pointer.
        unsafe {
            PerfQueryCounterSetRegistrationInfo(
                ptr::null(),
                &guid,
                code,
                argument,
                buffer.as_mut_ptr(),
                buffer.capacity(),
                actual,
            )
        }
    });
    Some(buffer.bytes(actual?).to_vec())
}

impl CounterApi for Win32Counters {
    fn set_name(&mut self, set: SetId) -> Option<String> {
        let answer = registration_info(set, PERF_REG_COUNTERSET_ENGLISH_NAME, 0)?;
        Some(utf16_text(&answer))
    }

    fn sets(&mut self) -> Vec<SetId> {
        let (mut guids, actual) = read_growing(
            vec![GUID::default(); FIRST_SET_ROOM],
            |guids, actual| {
                // SAFETY: a null machine name is this machine; `guids` is
                // writable for the `len` GUIDs said; `actual` is a valid
                // out-pointer.
                let status = unsafe {
                    PerfEnumerateCounterSet(
                        ptr::null(),
                        guids.as_mut_ptr(),
                        u32::try_from(guids.len()).unwrap_or(u32::MAX),
                        actual,
                    )
                };
                // Either status says `actual` is the count it needs.
                if status == ERROR_MORE_DATA { ERROR_NOT_ENOUGH_MEMORY } else { status }
            },
            // Sets can appear meanwhile, so ask for some more than needed.
            |needed| vec![GUID::default(); needed as usize + FIRST_SET_ROOM / 8],
        );
        let Some(actual) = actual else { return Vec::new() };
        guids.truncate(actual as usize);
        guids.iter().map(SetId::from_guid).collect()
    }

    fn counter_names(&mut self, set: SetId) -> Vec<(u32, String)> {
        registration_info(set, PERF_REG_COUNTER_ENGLISH_NAMES, 0)
            .map_or_else(Vec::new, |answer| parse_counter_names(&answer))
    }

    fn counter_info(&mut self, set: SetId, counter: u32) -> Option<CounterInfo> {
        parse_counter_info(&registration_info(set, PERF_REG_COUNTER_STRUCT, counter)?)
    }

    fn open(&mut self, set: SetId, counters: &[u32], instance: &str) -> Option<Box<dyn Reader>> {
        let reader = Win32Reader::open(set, counters, instance)?;
        Some(Box::new(reader))
    }
}

/// An open `PerfOpenQueryHandle` query.
struct Win32Reader {
    handle: HANDLE,
    buffer: Aligned,
}

// SAFETY: the handle is a pointer to the query's own state in the process, not
// tied to the thread that opened it, and every call that uses it takes
// `&mut self`, so it is never used from two threads at once. The pages of the
// API say nothing about threads: `counter_opened_on_one_thread_is_read_on_another`
// measures it.
unsafe impl Send for Win32Reader {}

impl Win32Reader {
    fn open(set: SetId, counters: &[u32], instance: &str) -> Option<Self> {
        let mut handle: HANDLE = ptr::null_mut();
        // SAFETY: a null machine name is this machine; `handle` is a valid
        // out-pointer.
        let status = unsafe { PerfOpenQueryHandle(ptr::null(), &mut handle) };
        if status != ERROR_SUCCESS || handle.is_null() {
            return None;
        }
        // From here the handle is closed when `reader` drops.
        let reader = Self { handle, buffer: Aligned::new(FIRST_READ_BYTES) };
        let mut blocks = Aligned::holding(&identifier_blocks(set, counters, instance));
        // SAFETY: `handle` is an open query; `blocks` holds the sequence of
        // identifier blocks its capacity says, aligned, which the call writes
        // the status of each into.
        let status = unsafe {
            PerfAddCounters(reader.handle, blocks.as_mut_ptr().cast(), blocks.capacity())
        };
        // A block that failed has its own status; the call's is about the sequence.
        let statuses = block_fields(
            blocks.bytes(blocks.capacity()),
            offset_of!(PERF_COUNTER_IDENTIFIER, Status),
        );
        let added = status == ERROR_SUCCESS
            && statuses.is_some_and(|all| all.iter().all(|&s| s == ERROR_SUCCESS));
        added.then_some(reader)
    }
}

impl Reader for Win32Reader {
    fn order(&mut self) -> Option<Vec<u32>> {
        let handle = self.handle;
        let (blocks, actual) = read_growing_aligned(FIRST_READ_BYTES, |blocks, actual| {
            // SAFETY: `handle` is an open query; `blocks` is writable for
            // `capacity` bytes and aligned; `actual` is a valid out-pointer.
            unsafe {
                PerfQueryCounterInfo(handle, blocks.as_mut_ptr().cast(), blocks.capacity(), actual)
            }
        });
        counter_order(blocks.bytes(actual?))
    }

    fn read(&mut self) -> Option<&[u8]> {
        let handle = self.handle;
        // The buffer is kept between reads, grown or not.
        let (buffer, actual) = read_growing(
            std::mem::replace(&mut self.buffer, Aligned::new(0)),
            |buffer, actual| {
                // SAFETY: `handle` is an open query; `buffer` is writable for
                // `capacity` bytes and 8-byte aligned, as a `PERF_DATA_HEADER`
                // is; `actual` is a valid out-pointer.
                unsafe {
                    PerfQueryCounterData(
                        handle,
                        buffer.as_mut_ptr().cast(),
                        buffer.capacity(),
                        actual,
                    )
                }
            },
            // A quarter of slack saves growing again when a process starts
            // before the next read.
            |needed| Aligned::new(needed as usize + needed as usize / 4),
        );
        self.buffer = buffer;
        Some(self.buffer.bytes(actual?))
    }
}

impl Drop for Win32Reader {
    fn drop(&mut self) {
        // SAFETY: `handle` is an open query, closed exactly once here.
        unsafe { PerfCloseQueryHandle(self.handle) };
    }
}

#[cfg(test)]
mod tests {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;
    use std::collections::{BTreeMap, VecDeque};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentThread, GetThreadTimes};

    use super::*;
    use crate::os::cpu::PERFORMANCE_COUNTER;
    use crate::os::gpu::{ENGINE_COUNTER, MEMORY_COUNTER, parse_engine_instance};
    use crate::os::pdh_reference;
    use crate::os::thermal::TEMPERATURE_COUNTER;

    const PROCESSOR_SET: SetId = KNOWN_SETS[0].1;
    const GPU_ENGINE_SET: SetId = KNOWN_SETS[1].1;
    /// The numbers Windows gives the counters used below.
    const PERFORMANCE: u32 = 24;
    const PERFORMANCE_BASE: u32 = 25;
    const FREQUENCY: u32 = 5;
    const UTILIZATION: u32 = 2;
    /// What a path that asks for the processor clock is asked to find.
    const CLOCK_PATH: &str = r"\Processor Information(_Total)\% Processor Performance";

    fn len32(length: usize) -> u32 {
        u32::try_from(length).unwrap()
    }

    fn wide_raw(value: u64) -> Raw {
        Raw { value, wide: true }
    }

    fn narrow_raw(value: u32) -> Raw {
        Raw { value: u64::from(value), wide: false }
    }

    /// What a test says the data of a counter holds: a [`Reading`] with names
    /// of its own, which is what the answer bytes are built from.
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Scripted {
        Failed(u32),
        One(Raw),
        Instances(Vec<(String, Raw)>),
    }

    /// A reading with its names as text, to compare with what was scripted.
    fn scripted(reading: &Reading<'_>) -> Scripted {
        match reading {
            Reading::Failed(status) => Scripted::Failed(*status),
            Reading::One(raw) => Scripted::One(*raw),
            Reading::Instances(list) => Scripted::Instances(
                list.iter().map(|&(name, raw)| (name_text(name), raw)).collect(),
            ),
        }
    }

    fn name_text(name: Name<'_>) -> String {
        let mut text = String::new();
        name.push_text(&mut text);
        text
    }

    // ---- counting allocations ---------------------------------------------------

    thread_local! {
        /// The allocations this thread has made. A thread of its own, so tests
        /// running in parallel don't count each other's.
        static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
    }

    /// The system allocator, counting the allocations of each thread.
    struct CountingAllocator;

    // SAFETY: every method passes its arguments to the system allocator, which
    // has the same contract, and only adds one to a thread-local count that
    // has no destructor and no lazy initialisation, so touching it allocates
    // nothing.
    unsafe impl GlobalAlloc for CountingAllocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            ALLOCATIONS.with(|count| count.set(count.get() + 1));
            // SAFETY: the caller's contract for `alloc` is `System`'s.
            unsafe { System.alloc(layout) }
        }

        unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
            // SAFETY: the caller's contract for `dealloc` is `System`'s.
            unsafe { System.dealloc(pointer, layout) }
        }

        unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            ALLOCATIONS.with(|count| count.set(count.get() + 1));
            // SAFETY: the caller's contract for `realloc` is `System`'s.
            unsafe { System.realloc(pointer, layout, new_size) }
        }
    }

    #[global_allocator]
    static ALLOCATOR: CountingAllocator = CountingAllocator;

    fn allocations_on_this_thread() -> usize {
        ALLOCATIONS.with(Cell::get)
    }

    #[test]
    fn an_allocation_and_a_growth_of_it_are_each_counted() {
        let before = allocations_on_this_thread();
        let boxed = std::hint::black_box(Box::new(7u64));
        assert_eq!(
            allocations_on_this_thread() - before,
            1,
            "(allocations made by one Box::new): expected 1"
        );
        let mut grown: Vec<u8> = Vec::with_capacity(8);
        grown.extend([0u8; 64]);
        assert_eq!(
            allocations_on_this_thread() - before,
            3,
            "(allocations after a Vec of 8 bytes grew to 64): expected 3, the box, the vector and its growth"
        );
        drop((boxed, grown));
    }

    // ---- the bytes of the API, built the way it lays them out ----------------

    fn put_u32(bytes: &mut [u8], at: usize, value: u32) {
        bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }

    /// `text` as UTF-16 with its terminator, padded to a multiple of 8 bytes.
    fn padded_utf16(text: &str) -> Vec<u8> {
        let mut bytes: Vec<u8> =
            text.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect();
        bytes.resize(bytes.len().next_multiple_of(8), 0);
        bytes
    }

    fn data_block(raw: Raw) -> Vec<u8> {
        let data = if raw.wide {
            raw.value.to_le_bytes().to_vec()
        } else {
            u32::try_from(raw.value).unwrap().to_le_bytes().to_vec()
        };
        let mut block =
            vec![0u8; (size_of::<PERF_COUNTER_DATA>() + data.len()).next_multiple_of(8)];
        put_u32(&mut block, offset_of!(PERF_COUNTER_DATA, dwDataSize), len32(data.len()));
        let size = len32(block.len());
        put_u32(&mut block, offset_of!(PERF_COUNTER_DATA, dwSize), size);
        block[size_of::<PERF_COUNTER_DATA>()..][..data.len()].copy_from_slice(&data);
        block
    }

    fn instances_block(instances: &[(String, Raw)]) -> Vec<u8> {
        let mut body = vec![0u8; size_of::<PERF_MULTI_INSTANCES>()];
        put_u32(&mut body, offset_of!(PERF_MULTI_INSTANCES, dwInstances), len32(instances.len()));
        for (name, raw) in instances {
            let name = padded_utf16(name);
            let mut header = vec![0u8; size_of::<PERF_INSTANCE_HEADER>()];
            put_u32(
                &mut header,
                offset_of!(PERF_INSTANCE_HEADER, Size),
                len32(size_of::<PERF_INSTANCE_HEADER>() + name.len()),
            );
            body.extend(header);
            body.extend(name);
            body.extend(data_block(*raw));
        }
        let total = len32(body.len());
        put_u32(&mut body, offset_of!(PERF_MULTI_INSTANCES, dwTotalSize), total);
        body
    }

    fn counter_block(reading: &Scripted) -> Vec<u8> {
        let (status, kind, body) = match reading {
            Scripted::Failed(status) => (*status, PERF_ERROR_RETURN, Vec::new()),
            Scripted::One(raw) => (0, PERF_SINGLE_COUNTER, data_block(*raw)),
            Scripted::Instances(instances) => {
                (0, PERF_MULTIPLE_INSTANCES, instances_block(instances))
            }
        };
        let mut block = vec![0u8; size_of::<PERF_COUNTER_HEADER>()];
        put_u32(&mut block, offset_of!(PERF_COUNTER_HEADER, dwStatus), status);
        put_u32(&mut block, offset_of!(PERF_COUNTER_HEADER, dwType), kind as u32);
        let size = len32(block.len() + body.len());
        put_u32(&mut block, offset_of!(PERF_COUNTER_HEADER, dwSize), size);
        block.extend(body);
        block
    }

    /// What `PerfQueryCounterData` answers for `readings` taken at `time_100ns`.
    fn sample_bytes(time_100ns: i64, readings: &[Scripted]) -> Vec<u8> {
        let mut bytes = vec![0u8; size_of::<PERF_DATA_HEADER>()];
        for reading in readings {
            bytes.extend(counter_block(reading));
        }
        let total = len32(bytes.len());
        put_u32(&mut bytes, offset_of!(PERF_DATA_HEADER, dwTotalSize), total);
        put_u32(&mut bytes, offset_of!(PERF_DATA_HEADER, dwNumCounters), len32(readings.len()));
        let at = offset_of!(PERF_DATA_HEADER, PerfTime100NSec);
        bytes[at..at + 8].copy_from_slice(&time_100ns.to_le_bytes());
        bytes
    }

    fn identifier_block_bytes(counter: u32, index: u32, status: u32) -> Vec<u8> {
        let mut block = vec![0u8; size_of::<PERF_COUNTER_IDENTIFIER>()];
        let size = len32(block.len());
        put_u32(&mut block, offset_of!(PERF_COUNTER_IDENTIFIER, Size), size);
        put_u32(&mut block, offset_of!(PERF_COUNTER_IDENTIFIER, CounterId), counter);
        put_u32(&mut block, offset_of!(PERF_COUNTER_IDENTIFIER, Index), index);
        put_u32(&mut block, offset_of!(PERF_COUNTER_IDENTIFIER, Status), status);
        block
    }

    #[test]
    fn layout_sizes_match_the_documented_ones() {
        // perflib.h documents these sizes; the parsers add them up by hand.
        let sizes = [
            ("PERF_DATA_HEADER", size_of::<PERF_DATA_HEADER>(), 48),
            ("PERF_COUNTER_HEADER", size_of::<PERF_COUNTER_HEADER>(), 16),
            ("PERF_COUNTER_IDENTIFIER", size_of::<PERF_COUNTER_IDENTIFIER>(), 40),
            ("PERF_COUNTER_DATA", size_of::<PERF_COUNTER_DATA>(), 8),
            ("PERF_MULTI_INSTANCES", size_of::<PERF_MULTI_INSTANCES>(), 8),
            ("PERF_INSTANCE_HEADER", size_of::<PERF_INSTANCE_HEADER>(), 8),
        ];
        for (name, actual, documented) in sizes {
            assert_eq!(
                actual, documented,
                "(size of {name}): expected {documented} | received: {actual}"
            );
        }
    }

    #[test]
    fn counter_types_are_the_values_windows_reports() {
        // The values the registration of the sets answers with on Windows 11.
        assert_eq!(RAW_COUNT, 0x0001_0000, "PERF_COUNTER_RAWCOUNT");
        assert_eq!(LARGE_RAW_COUNT, 0x0001_0100, "PERF_COUNTER_LARGE_RAWCOUNT");
        assert_eq!(TIMER_100NS, 0x2051_0500, "PERF_100NSEC_TIMER");
        assert_eq!(AVERAGE_BULK, 0x4002_0500, "PERF_AVERAGE_BULK");
    }

    // ---- set ids and text ----------------------------------------------------

    #[test]
    fn set_id_is_the_guid_of_the_documented_text_form_and_back() {
        // {B4FC721A-0378-476F-89BA-A5A79F810B36}
        let guid = PROCESSOR_SET.guid();
        assert_eq!(
            (guid.data1, guid.data2, guid.data3, guid.data4),
            (0xB4FC_721A, 0x0378, 0x476F, [0x89, 0xBA, 0xA5, 0xA7, 0x9F, 0x81, 0x0B, 0x36]),
            "(GUID of the Processor Information set): expected {{B4FC721A-0378-476F-89BA-A5A79F810B36}}"
        );
        for (name, set) in KNOWN_SETS {
            assert_eq!(SetId::from_guid(&set.guid()), set, "(round trip of the {name} set)");
        }
    }

    #[test]
    fn utf16_text_ends_at_the_terminator_or_the_end() {
        let with_terminator: Vec<u8> = "ab\0cd".encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(utf16_text(&with_terminator), "ab");
        let without: Vec<u8> = "abc".encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(utf16_text(&without), "abc");
        // An odd last byte is not a unit.
        assert_eq!(utf16_text(&[b'a', 0, b'b']), "a");
    }

    // ---- registration answers --------------------------------------------------

    /// A `PERF_REG_COUNTER_ENGLISH_NAMES` answer for `(number, offset)` pairs
    /// and the text at the end that the offsets point into.
    fn names_answer(counters: &[(u32, u32)], text: &[u8]) -> Vec<u8> {
        let header = size_of::<PERF_STRING_BUFFER_HEADER>();
        let entry = size_of::<PERF_STRING_COUNTER_HEADER>();
        let mut bytes = vec![0u8; header + entry * counters.len()];
        put_u32(
            &mut bytes,
            offset_of!(PERF_STRING_BUFFER_HEADER, dwCounters),
            len32(counters.len()),
        );
        for (index, &(number, offset)) in counters.iter().enumerate() {
            let at = header + index * entry;
            put_u32(&mut bytes, at + offset_of!(PERF_STRING_COUNTER_HEADER, dwCounterId), number);
            put_u32(&mut bytes, at + offset_of!(PERF_STRING_COUNTER_HEADER, dwOffset), offset);
        }
        bytes.extend(text);
        bytes
    }

    #[test]
    fn counter_names_are_read_from_the_offsets_and_a_missing_name_is_skipped() {
        let header =
            size_of::<PERF_STRING_BUFFER_HEADER>() + 3 * size_of::<PERF_STRING_COUNTER_HEADER>();
        let first = padded_utf16("% Processor Performance");
        let second = padded_utf16("Processor Frequency");
        let answer = names_answer(
            &[
                (24, len32(header)),
                (7, u32::MAX), // no name: the offset is outside the answer
                (5, len32(header + first.len())),
            ],
            &[first, second].concat(),
        );
        assert_eq!(
            parse_counter_names(&answer),
            [(24, "% Processor Performance".to_owned()), (5, "Processor Frequency".to_owned())],
            "(counter names with one nameless counter)"
        );
    }

    #[test]
    fn counter_names_of_an_answer_cut_short_stop_at_the_cut() {
        let text = padded_utf16("a");
        let header =
            size_of::<PERF_STRING_BUFFER_HEADER>() + 2 * size_of::<PERF_STRING_COUNTER_HEADER>();
        let mut answer = names_answer(&[(1, len32(header)), (2, len32(header))], &text);
        // The second entry is cut in the middle.
        answer.truncate(
            size_of::<PERF_STRING_BUFFER_HEADER>() + size_of::<PERF_STRING_COUNTER_HEADER>() + 4,
        );
        let names = parse_counter_names(&answer);
        assert!(
            names.is_empty(),
            "(names of an answer cut in its second entry): expected none | received: {names:?}"
        );
        let names = parse_counter_names(&[]);
        assert!(
            names.is_empty(),
            "(names of an empty answer): expected none | received: {names:?}"
        );
    }

    /// A `PERF_REG_COUNTER_STRUCT` answer: a registration with the type and the
    /// base given, and no time counter, frequency counter or scale.
    fn registration_bytes(counter_type: u32, base: u32) -> Vec<u8> {
        let mut bytes = vec![0u8; size_of::<PERF_COUNTER_REG_INFO>()];
        put_u32(&mut bytes, offset_of!(PERF_COUNTER_REG_INFO, Type), counter_type);
        put_u32(&mut bytes, offset_of!(PERF_COUNTER_REG_INFO, BaseCounterId), base);
        put_u32(&mut bytes, offset_of!(PERF_COUNTER_REG_INFO, PerfTimeId), NO_COUNTER);
        put_u32(&mut bytes, offset_of!(PERF_COUNTER_REG_INFO, PerfFreqId), NO_COUNTER);
        bytes
    }

    #[test]
    fn counter_info_reads_the_type_and_the_base() {
        let mut bytes = registration_bytes(AVERAGE_BULK, PERFORMANCE_BASE);
        assert_eq!(
            parse_counter_info(&bytes),
            Some(CounterInfo {
                counter_type: AVERAGE_BULK,
                base: Some(PERFORMANCE_BASE),
                time_id: None,
                frequency_id: None,
                scale: 0
            })
        );
        put_u32(&mut bytes, offset_of!(PERF_COUNTER_REG_INFO, BaseCounterId), NO_COUNTER);
        assert_eq!(
            parse_counter_info(&bytes).map(|info| info.base),
            Some(None),
            "(base of a counter that has none): expected None"
        );
        assert_eq!(parse_counter_info(&bytes[..8]), None, "(registration cut short)");
    }

    #[test]
    fn counter_info_reads_the_time_counter_the_frequency_counter_and_the_scale() {
        let mut bytes = registration_bytes(TIMER_100NS, NO_COUNTER);
        put_u32(&mut bytes, offset_of!(PERF_COUNTER_REG_INFO, PerfTimeId), 7);
        put_u32(&mut bytes, offset_of!(PERF_COUNTER_REG_INFO, PerfFreqId), 8);
        // A negative scale is stored as the two's complement of the number.
        put_u32(&mut bytes, offset_of!(PERF_COUNTER_REG_INFO, DefaultScale), (-3i32) as u32);
        let info =
            parse_counter_info(&bytes).expect("(registration with a time counter): expected Some");
        assert_eq!(
            (info.time_id, info.frequency_id, info.scale),
            (Some(7), Some(8), -3),
            "(time counter, frequency counter and scale of the registration)"
        );
    }

    #[test]
    fn counter_is_computed_only_when_its_registration_changes_nothing_about_the_number() {
        let plain = parse_counter_info(&registration_bytes(TIMER_100NS, NO_COUNTER)).unwrap();
        assert_eq!(plain.formula(), Some(Formula::TimerPercent), "(plain timer)");
        let cases = [
            ("a time counter of its own", CounterInfo { time_id: Some(7), ..plain }),
            ("a frequency counter of its own", CounterInfo { frequency_id: Some(8), ..plain }),
            ("a scale of 10^-3", CounterInfo { scale: -3, ..plain }),
            ("a scale of 10^2", CounterInfo { scale: 2, ..plain }),
            ("a type with no formula", CounterInfo { counter_type: 0x1041_0400, ..plain }),
        ];
        for (what, info) in cases {
            assert_eq!(
                info.formula(),
                None,
                "(formula of a counter registered with {what}): expected None, PDH makes another number of it"
            );
        }
    }

    // ---- data answers -----------------------------------------------------------

    #[test]
    fn counter_data_holds_four_or_eight_bytes_and_nothing_else() {
        assert_eq!(counter_data_at(&data_block(narrow_raw(7)), 0), Some((narrow_raw(7), 16)));
        assert_eq!(
            counter_data_at(&data_block(wide_raw(u64::MAX)), 0),
            Some((wide_raw(u64::MAX), 16))
        );
        let mut odd = data_block(wide_raw(1));
        put_u32(&mut odd, offset_of!(PERF_COUNTER_DATA, dwDataSize), 6);
        assert_eq!(counter_data_at(&odd, 0), None, "(a data size of 6 bytes)");
        let mut short = data_block(wide_raw(1));
        put_u32(&mut short, offset_of!(PERF_COUNTER_DATA, dwSize), 10);
        assert_eq!(counter_data_at(&short, 0), None, "(a block of 10 bytes that holds 8 of data)");
        assert_eq!(counter_data_at(&data_block(wide_raw(1))[..12], 0), None, "(data cut short)");
    }

    #[test]
    fn sample_holds_single_multiple_and_failed_readings() {
        let readings = vec![
            Scripted::One(wide_raw(9_000)),
            Scripted::Instances(vec![
                ("_Total".to_owned(), narrow_raw(5)),
                ("0,1".to_owned(), narrow_raw(6)),
                ("pid_4_luid_0x00000000_0x0000d5b5_phys_0".to_owned(), narrow_raw(7)),
            ]),
            Scripted::Failed(232),
            Scripted::Instances(Vec::new()),
        ];
        let bytes = sample_bytes(123_456, &readings);
        let sample = parse_sample(&bytes).expect("(sample of four counters): expected Some");
        assert_eq!(sample.time_100ns, 123_456, "(time of the sample)");
        assert_eq!(
            sample.readings.iter().map(scripted).collect::<Vec<_>>(),
            readings,
            "(readings through their bytes)"
        );
    }

    #[test]
    fn sample_that_does_not_fit_its_bytes_is_refused() {
        let bytes = sample_bytes(1, &[Scripted::One(wide_raw(1)), Scripted::One(wide_raw(2))]);
        assert_eq!(
            parse_sample(&bytes).map(|sample| (sample.time_100ns, sample.readings.len())),
            Some((1, 2)),
            "(whole answer): expected its time and two readings"
        );
        assert_eq!(parse_sample(&bytes[..bytes.len() - 1]), None, "(answer one byte short)");
        assert_eq!(parse_sample(&bytes[..20]), None, "(answer cut in the header)");
        let mut more_counters = bytes.clone();
        put_u32(&mut more_counters, offset_of!(PERF_DATA_HEADER, dwNumCounters), 3);
        assert_eq!(parse_sample(&more_counters), None, "(header that counts a third counter)");
        let mut tiny = bytes;
        put_u32(
            &mut tiny,
            size_of::<PERF_DATA_HEADER>() + offset_of!(PERF_COUNTER_HEADER, dwSize),
            0,
        );
        assert_eq!(parse_sample(&tiny), None, "(a counter block of size 0 would never advance)");
    }

    #[test]
    fn instance_count_beyond_the_bytes_is_refused() {
        // A count the bytes can't hold must fail on the bytes, not by reserving
        // room for four billion instances first.
        let mut bytes =
            sample_bytes(1, &[Scripted::Instances(vec![("a".to_owned(), wide_raw(1))])]);
        let at = size_of::<PERF_DATA_HEADER>()
            + size_of::<PERF_COUNTER_HEADER>()
            + offset_of!(PERF_MULTI_INSTANCES, dwInstances);
        put_u32(&mut bytes, at, u32::MAX);
        assert_eq!(parse_sample(&bytes), None, "(four billion instances in 120 bytes)");
    }

    #[test]
    fn counter_that_failed_reads_as_failed_with_its_status() {
        let mut bytes = sample_bytes(1, &[Scripted::One(wide_raw(1))]);
        let header = size_of::<PERF_DATA_HEADER>();
        put_u32(&mut bytes, header + offset_of!(PERF_COUNTER_HEADER, dwStatus), 232);
        assert_eq!(
            parse_sample(&bytes).map(|sample| sample.readings),
            Some(vec![Reading::Failed(232)]),
            "(a counter with a nonzero status)"
        );
    }

    // ---- what is asked for ------------------------------------------------------

    #[test]
    fn identifier_blocks_ask_for_each_counter_of_the_set_by_instance_name() {
        let blocks = identifier_blocks(PROCESSOR_SET, &[PERFORMANCE, PERFORMANCE_BASE], "_Total");
        // 40 bytes of structure, "_Total" and its terminator as 14 bytes: 54, padded to 56.
        assert_eq!(blocks.len(), 2 * 56, "(two blocks for an instance named _Total)");
        for (block, counter) in
            blocks.chunks_exact(blocks.len() / 2).zip([PERFORMANCE, PERFORMANCE_BASE])
        {
            assert_eq!(u32_at(block, offset_of!(PERF_COUNTER_IDENTIFIER, Size)), Some(56));
            assert_eq!(
                u32_at(block, offset_of!(PERF_COUNTER_IDENTIFIER, CounterId)),
                Some(counter)
            );
            assert_eq!(
                u32_at(block, offset_of!(PERF_COUNTER_IDENTIFIER, InstanceId)),
                Some(u32::MAX)
            );
            assert_eq!(utf16_text(&block[size_of::<PERF_COUNTER_IDENTIFIER>()..]), "_Total");
            let guid = u32_at(block, offset_of!(PERF_COUNTER_IDENTIFIER, CounterSetGuid));
            assert_eq!(guid, Some(PROCESSOR_SET.guid().data1), "(first word of the set's GUID)");
        }
    }

    #[test]
    fn identifier_block_of_every_instance_holds_the_wildcard_name() {
        let blocks = identifier_blocks(GPU_ENGINE_SET, &[UTILIZATION], "*");
        // 40 bytes of structure and "*" with its terminator as 4 bytes: 44, padded to 48.
        assert_eq!(blocks.len(), 48, "(one block for every instance)");
        assert_eq!(utf16_text(&blocks[size_of::<PERF_COUNTER_IDENTIFIER>()..]), "*");
    }

    #[test]
    fn counter_order_follows_the_index_not_the_blocks() {
        // The provider answers base first: the data of counter 25 is at index 0.
        let blocks = [
            identifier_block_bytes(PERFORMANCE, 1, 0),
            identifier_block_bytes(PERFORMANCE_BASE, 0, 0),
        ]
        .concat();
        assert_eq!(counter_order(&blocks), Some(vec![PERFORMANCE_BASE, PERFORMANCE]));
    }

    #[test]
    fn identifier_block_smaller_than_its_structure_is_refused() {
        let mut blocks = identifier_block_bytes(1, 0, 0);
        put_u32(&mut blocks, offset_of!(PERF_COUNTER_IDENTIFIER, Size), 8);
        assert_eq!(counter_order(&blocks), None, "(block of size 8 would never advance)");
        assert_eq!(
            counter_order(&identifier_block_bytes(1, 0, 0)[..30]),
            None,
            "(block cut short)"
        );
    }

    #[test]
    fn counter_paths_split_into_set_instance_and_counter() {
        fn parsed(path: &str) -> Option<CounterPath<'_>> {
            CounterPath::parse(path)
        }
        assert_eq!(
            parsed(CLOCK_PATH),
            Some(CounterPath {
                set: "Processor Information",
                instance: Some("_Total"),
                counter: "% Processor Performance"
            })
        );
        assert_eq!(
            parsed(r"\GPU Engine(*)\Utilization Percentage"),
            Some(CounterPath {
                set: "GPU Engine",
                instance: Some("*"),
                counter: "Utilization Percentage"
            })
        );
        assert_eq!(
            parsed(r"\Memory\Available Bytes"),
            Some(CounterPath { set: "Memory", instance: None, counter: "Available Bytes" })
        );
        // An instance may hold a backslash.
        assert_eq!(
            parsed(r"\Thermal Zone Information(\_TZ.TZ00)\Temperature").map(|path| path.instance),
            Some(Some(r"\_TZ.TZ00"))
        );
        for bad in [
            "",
            "Memory\\Available Bytes",
            r"\Memory",
            r"\(*)\x",
            r"\Memory()\x",
            r"\Memory(*\x",
            r"\Memory\",
        ] {
            assert_eq!(parsed(bad), None, "(counter path {bad:?}): expected None");
        }
    }

    // ---- values ---------------------------------------------------------------

    #[test]
    fn counts_grow_by_difference_wrap_at_32_bits_and_stop_at_64() {
        assert_eq!(wide_raw(300).since(wide_raw(100)), Some(200));
        assert_eq!(wide_raw(100).since(wide_raw(300)), None, "(64-bit count that went backwards)");
        assert_eq!(
            narrow_raw(5).since(narrow_raw(u32::MAX - 4)),
            Some(10),
            "(32-bit count that wrapped)"
        );
        assert_eq!(narrow_raw(5).since(wide_raw(2)), Some(3), "(one reading of each width)");
    }

    #[test]
    fn formulas_exist_for_the_three_types_and_no_other() {
        assert_eq!(Formula::of(RAW_COUNT), Some(Formula::Raw));
        assert_eq!(Formula::of(LARGE_RAW_COUNT), Some(Formula::Raw));
        assert_eq!(Formula::of(TIMER_100NS), Some(Formula::TimerPercent));
        assert_eq!(Formula::of(AVERAGE_BULK), Some(Formula::AverageBulk));
        // PERF_COUNTER_COUNTER (a rate per second), PERF_ELAPSED_TIME and a type of zeros.
        for other in [0x1041_0400u32, 0x3024_0500, 0] {
            assert_eq!(Formula::of(other), None, "(formula of the type {other:#x}): expected None");
        }
    }

    fn counts(count: Raw, base: Raw) -> Counts {
        Counts { count, base }
    }

    #[test]
    fn raw_count_is_its_value_with_no_earlier_reading() {
        let now = counts(wide_raw(2401), Raw::NONE);
        assert_eq!(Formula::Raw.apply(now, None, 0), Some(2401.0));
    }

    #[test]
    fn timer_is_the_growth_over_the_time_in_percent_and_is_not_capped_at_100() {
        let before = counts(wide_raw(1_000), Raw::NONE);
        let quarter = counts(wide_raw(1_000 + 250_000), Raw::NONE);
        let one_and_a_half = counts(wide_raw(1_000 + 1_500_000), Raw::NONE);
        // The reading was taken 1,000,000 units of 100 ns, a tenth of a second, later.
        assert_eq!(Formula::TimerPercent.apply(quarter, Some(before), 1_000_000), Some(25.0));
        assert_eq!(
            Formula::TimerPercent.apply(one_and_a_half, Some(before), 1_000_000),
            Some(150.0),
            "(a busy time over the elapsed one, as PDH_FMT_NOCAP100 gave it)"
        );
        assert_eq!(
            Formula::TimerPercent.apply(quarter, None, 1_000_000),
            None,
            "(no earlier reading)"
        );
        assert_eq!(
            Formula::TimerPercent.apply(quarter, Some(before), 0),
            None,
            "(no time elapsed)"
        );
        assert_eq!(
            Formula::TimerPercent.apply(before, Some(quarter), 1_000_000),
            None,
            "(count that went backwards)"
        );
    }

    #[test]
    fn average_bulk_is_the_growth_of_the_count_over_the_growth_of_its_base() {
        let before = counts(wide_raw(10_000), narrow_raw(1_000));
        let now = counts(wide_raw(10_000 + 241_600), narrow_raw(1_000 + 2_000));
        let number = Formula::AverageBulk.apply(now, Some(before), 5).unwrap();
        assert!(
            (number - 120.8).abs() < 1e-9,
            "(clock over base): expected 120.8 | received: {number}"
        );
        assert_eq!(Formula::AverageBulk.apply(now, None, 5), None, "(no earlier reading)");
        let stalled = counts(wide_raw(20_000), narrow_raw(1_000));
        assert_eq!(
            Formula::AverageBulk.apply(stalled, Some(before), 5),
            None,
            "(a base that did not grow)"
        );
        let wrapped = counts(wide_raw(20_000), narrow_raw(10));
        let across = Formula::AverageBulk.apply(
            wrapped,
            Some(counts(wide_raw(10_000), narrow_raw(u32::MAX - 489))),
            5,
        );
        assert_eq!(across, Some(10_000.0 / 500.0), "(32-bit base that wrapped)");
    }

    // ---- names and the order of instances ---------------------------------------

    #[test]
    fn name_is_cut_at_the_first_terminator_and_decoded_from_the_bytes() {
        let bytes: Vec<u8> = "pid_4\0junk".encode_utf16().flat_map(u16::to_le_bytes).collect();
        let name = Name::new(&bytes);
        assert_eq!(name_text(name), "pid_4", "(text of a name with a terminator)");
        assert_eq!(name, Name::new(&padded_utf16("pid_4")), "(the same name with padding)");
        assert_ne!(name, Name::new(&padded_utf16("pid_5")), "(another name)");
        assert_eq!(Name::new(&[b'a', 0, b'b']), Name::new(&[b'a', 0]), "(an odd last byte)");
        assert_eq!(Name::new(&[0, 0, b'a', 0]), Name::EMPTY, "(a name that starts at its end)");
        // An unpaired high surrogate, 0xD800, becomes U+FFFD and doesn't end the name.
        assert_eq!(name_text(Name::new(&[0x00, 0xD8, b'x', 0])), "\u{FFFD}x");
        let mut text = "kept ".to_owned();
        name.push_text(&mut text);
        assert_eq!(text, "kept pid_4", "(text added to what the string holds)");
        assert_eq!(format!("{name:?}"), "\"pid_4\"", "(name in a failure message)");
    }

    #[test]
    fn find_near_takes_the_next_entry_and_finds_one_anywhere_else() {
        let entries = ["a", "b", "c", "d", "e"];
        let mut hint = 0;
        let look = |hint: &mut usize, wanted: &str| find_near(&entries, hint, |e| *e == wanted);
        assert_eq!(look(&mut hint, "a"), Some(0));
        assert_eq!(look(&mut hint, "b"), Some(1));
        assert_eq!(hint, 2, "(hint after the entry found)");
        // Ahead of the hint, then behind it.
        assert_eq!(look(&mut hint, "e"), Some(4));
        assert_eq!(look(&mut hint, "a"), Some(0), "(an entry behind the hint)");
        assert_eq!(hint, 1);
        let before = hint;
        assert_eq!(look(&mut hint, "z"), None, "(an entry that isn't there)");
        assert_eq!(hint, before, "(hint after a miss)");
        let mut past = 99;
        assert_eq!(look(&mut past, "c"), Some(2), "(a hint past the end)");
        let none: [&str; 0] = [];
        assert_eq!(find_near(&none, &mut 0, |_| true), None, "(no entries)");
    }

    // ---- buffers --------------------------------------------------------------

    #[test]
    fn aligned_buffer_is_8_byte_aligned_holds_its_bytes_and_clamps_a_length() {
        let mut buffer = Aligned::holding(&[1, 2, 3, 4, 5, 6, 7, 8, 9]);
        assert_eq!(buffer.capacity(), 16, "(capacity for 9 bytes): expected 16");
        assert_eq!(buffer.bytes(9), [1, 2, 3, 4, 5, 6, 7, 8, 9]);
        assert_eq!(buffer.bytes(1000).len(), 16, "(a length past the end is cut to the buffer)");
        assert_eq!(buffer.as_mut_ptr() as usize % 8, 0, "(buffer address mod 8): expected 0");
        assert_eq!(Aligned::new(0).capacity(), 0);
        assert_eq!(Aligned::new(4096).bytes(4096), [0u8; 4096], "(a new buffer is zeroed)");
    }

    // ---- a query over scripted counters ---------------------------------------

    /// One counter of a set, with what its registration says.
    struct FakeCounter {
        number: u32,
        name: &'static str,
        info: CounterInfo,
    }

    /// One counter set this machine is made to have.
    struct FakeSet {
        id: SetId,
        name: &'static str,
        counters: Vec<FakeCounter>,
    }

    /// One open query: the order its data comes back in, and the answers of
    /// its reads one after another. `None` is a failed read, and so is a read
    /// past the last answer.
    struct FakeReader {
        order: Option<Vec<u32>>,
        answers: VecDeque<Option<Vec<u8>>>,
        last: Vec<u8>,
    }

    impl FakeReader {
        fn new(order: &[u32], answers: Vec<Option<Vec<u8>>>) -> Self {
            Self { order: Some(order.to_vec()), answers: answers.into(), last: Vec::new() }
        }
    }

    impl Reader for FakeReader {
        fn order(&mut self) -> Option<Vec<u32>> {
            self.order.clone()
        }

        fn read(&mut self) -> Option<&[u8]> {
            self.last = self.answers.pop_front()??;
            Some(&self.last)
        }
    }

    /// The counter API of a made-up machine. Every call is logged, so a test
    /// can say what was asked of the system.
    struct FakeCounters {
        sets: Vec<FakeSet>,
        /// What each `open` gives, in order: `None` is a refused open.
        readers: VecDeque<Option<FakeReader>>,
        log: Arc<Mutex<Vec<String>>>,
    }

    impl FakeCounters {
        fn record(&self, call: String) {
            self.log.lock().unwrap().push(call);
        }

        fn set(&self, id: SetId) -> Option<&FakeSet> {
            self.sets.iter().find(|set| set.id == id)
        }
    }

    impl CounterApi for FakeCounters {
        fn set_name(&mut self, set: SetId) -> Option<String> {
            self.record(format!("set_name({:#034x})", set.0));
            self.set(set).map(|set| set.name.to_owned())
        }

        fn sets(&mut self) -> Vec<SetId> {
            self.record("sets".to_owned());
            self.sets.iter().map(|set| set.id).collect()
        }

        fn counter_names(&mut self, set: SetId) -> Vec<(u32, String)> {
            self.record(format!("counter_names({:#034x})", set.0));
            self.set(set).map_or_else(Vec::new, |set| {
                set.counters
                    .iter()
                    .map(|counter| (counter.number, counter.name.to_owned()))
                    .collect()
            })
        }

        fn counter_info(&mut self, set: SetId, counter: u32) -> Option<CounterInfo> {
            self.record(format!("counter_info({:#034x}, {counter})", set.0));
            self.set(set)?
                .counters
                .iter()
                .find(|known| known.number == counter)
                .map(|known| known.info)
        }

        fn open(
            &mut self,
            set: SetId,
            counters: &[u32],
            instance: &str,
        ) -> Option<Box<dyn Reader>> {
            self.record(format!("open({:#034x}, {counters:?}, {instance:?})", set.0));
            self.readers.pop_front()?.map(|reader| -> Box<dyn Reader> { Box::new(reader) })
        }
    }

    /// The registration of a counter that PDH computes as the formula of its
    /// type does.
    fn info(counter_type: u32, base: Option<u32>) -> CounterInfo {
        CounterInfo { counter_type, base, time_id: None, frequency_id: None, scale: 0 }
    }

    fn processor_set() -> FakeSet {
        FakeSet {
            id: PROCESSOR_SET,
            name: "Processor Information",
            counters: vec![
                FakeCounter {
                    number: FREQUENCY,
                    name: "Processor Frequency",
                    info: info(LARGE_RAW_COUNT, None),
                },
                FakeCounter {
                    number: PERFORMANCE,
                    name: "% Processor Performance",
                    info: info(AVERAGE_BULK, Some(PERFORMANCE_BASE)),
                },
                FakeCounter {
                    number: PERFORMANCE_BASE,
                    name: "% Processor Performance base",
                    info: info(0x4003_0403, None),
                },
            ],
        }
    }

    fn gpu_engine_set() -> FakeSet {
        FakeSet {
            id: GPU_ENGINE_SET,
            name: "GPU Engine",
            counters: vec![FakeCounter {
                number: UTILIZATION,
                name: "Utilization Percentage",
                info: info(TIMER_100NS, None),
            }],
        }
    }

    /// A query over a made-up machine, and the log of what it was asked.
    fn query_over(
        sets: Vec<FakeSet>,
        readers: Vec<Option<FakeReader>>,
    ) -> (Query, Arc<Mutex<Vec<String>>>) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let api = FakeCounters { sets, readers: readers.into(), log: Arc::clone(&log) };
        (Query::over(Box::new(api)), log)
    }

    fn answer(time_100ns: i64, readings: &[Scripted]) -> Option<Vec<u8>> {
        Some(sample_bytes(time_100ns, readings))
    }

    fn engines(list: &[(&str, u64)]) -> Scripted {
        Scripted::Instances(
            list.iter().map(|&(name, busy)| (name.to_owned(), wide_raw(busy))).collect(),
        )
    }

    fn visited(query: &Query, id: CounterId) -> Option<Vec<(String, f64)>> {
        let mut seen = Vec::new();
        let readable =
            query.for_each_instance(id, &mut |name, value| seen.push((name.to_owned(), value)));
        readable.then_some(seen)
    }

    #[test]
    fn clock_reads_the_counter_and_its_base_in_the_order_the_data_comes_back() {
        // The provider answers the base first, whichever was added first: the
        // counter's data is the second reading. Taken in the order they were
        // asked for, the ratio would be 2000 / 241600 and not 120.8.
        let reader = FakeReader::new(
            &[PERFORMANCE_BASE, PERFORMANCE],
            vec![
                answer(
                    1_000,
                    &[
                        Scripted::Instances(vec![("_Total".into(), narrow_raw(1_000))]),
                        Scripted::Instances(vec![("_Total".into(), wide_raw(10_000))]),
                    ],
                ),
                answer(
                    2_000,
                    &[
                        Scripted::Instances(vec![("_Total".into(), narrow_raw(3_000))]),
                        Scripted::Instances(vec![("_Total".into(), wide_raw(251_600))]),
                    ],
                ),
            ],
        );
        let (mut query, log) = query_over(vec![processor_set()], vec![Some(reader)]);
        let clock = query
            .add_counter(CLOCK_PATH)
            .expect("(clock counter on a machine that has it): expected Some");
        assert_eq!(
            log.lock().unwrap().last().map(String::as_str),
            Some(
                format!(
                    "open({:#034x}, [{PERFORMANCE}, {PERFORMANCE_BASE}], \"_Total\")",
                    PROCESSOR_SET.0
                )
                .as_str()
            ),
            "(what the clock asks the system to open): expected the counter, its base and the _Total instance"
        );
        assert!(query.collect());
        assert_eq!(
            query.value(clock),
            None,
            "(clock after one collection): expected None, a ratio needs two"
        );
        assert!(query.collect());
        let value = query.value(clock).expect("(clock after two collections): expected a value");
        assert!((value - 120.8).abs() < 1e-9, "(clock): expected 120.8 | received: {value}");
    }

    #[test]
    fn path_without_an_instance_is_not_added() {
        let set = FakeSet {
            id: SetId(1),
            name: "Memory",
            counters: vec![FakeCounter {
                number: 3,
                name: "Available Bytes",
                info: info(LARGE_RAW_COUNT, None),
            }],
        };
        let reader = FakeReader::new(&[3], Vec::new());
        let (mut query, log) = query_over(vec![set], vec![Some(reader)]);
        assert_eq!(
            query.add_counter(r"\Memory\Available Bytes"),
            None,
            "(a counter of a set of a single instance): expected None, the identifier for it isn't measured"
        );
        assert!(
            log.lock().unwrap().iter().all(|call| !call.starts_with("open")),
            "(calls): expected no query opened for it"
        );
    }

    #[test]
    fn wildcard_timer_counter_lists_each_instance_after_its_second_collection() {
        let reader = FakeReader::new(
            &[UTILIZATION],
            vec![
                answer(1_000_000, &[engines(&[("pid_1_eng_0", 0), ("pid_2_eng_0", 100)])]),
                answer(
                    2_000_000,
                    &[engines(&[
                        ("pid_1_eng_0", 250_000),
                        ("pid_2_eng_0", 1_500_100),
                        ("pid_3_eng_0", 9),
                    ])],
                ),
            ],
        );
        let (mut query, _log) = query_over(vec![gpu_engine_set()], vec![Some(reader)]);
        let engine = query.add_counter(ENGINE_COUNTER).unwrap();
        assert!(query.collect());
        assert_eq!(
            visited(&query, engine),
            Some(Vec::new()),
            "(instances after one collection): expected none, a rate needs two"
        );
        assert!(query.collect());
        assert_eq!(
            visited(&query, engine),
            Some(vec![("pid_1_eng_0".to_owned(), 25.0), ("pid_2_eng_0".to_owned(), 150.0)]),
            "(instances after two collections): expected the two that were in both, and the new one left out"
        );
        assert_eq!(
            query.value(engine),
            None,
            "(single value of a counter of three instances): expected None"
        );
    }

    #[test]
    fn wildcard_raw_counter_lists_each_instance_after_the_first_collection() {
        let set = FakeSet {
            id: SetId(2),
            name: "GPU Adapter Memory",
            counters: vec![FakeCounter {
                number: 2,
                name: "Dedicated Usage",
                info: info(LARGE_RAW_COUNT, None),
            }],
        };
        let reader =
            FakeReader::new(&[2], vec![answer(1, &[engines(&[("luid_0x0_0x1_phys_0", 700)])])]);
        let (mut query, _log) = query_over(vec![set], vec![Some(reader)]);
        // The set is not one this build knows by GUID: it is found by its name.
        let memory = query.add_counter(MEMORY_COUNTER).unwrap();
        assert!(query.collect());
        assert_eq!(visited(&query, memory), Some(vec![("luid_0x0_0x1_phys_0".to_owned(), 700.0)]));
    }

    #[test]
    fn failed_collection_leaves_no_baseline_for_the_next_one() {
        let one = |time, busy| answer(time, &[engines(&[("e", busy)])]);
        let reader = FakeReader::new(
            &[UTILIZATION],
            vec![one(1_000_000, 0), None, one(3_000_000, 500_000), one(4_000_000, 1_500_000)],
        );
        let (mut query, _log) = query_over(vec![gpu_engine_set()], vec![Some(reader)]);
        let engine = query.add_counter(ENGINE_COUNTER).unwrap();
        assert!(query.collect());
        assert!(!query.collect(), "(collection of a failed read): expected false");
        assert_eq!(
            visited(&query, engine),
            None,
            "(instances after a failed read): expected unreadable, not empty"
        );
        assert!(query.collect());
        // The collection before it failed, so 500,000 has nothing to be measured from.
        assert_eq!(
            visited(&query, engine),
            Some(Vec::new()),
            "(instances right after a failed read)"
        );
        assert!(query.collect());
        assert_eq!(visited(&query, engine), Some(vec![("e".to_owned(), 100.0)]));
    }

    #[test]
    fn a_failure_after_two_good_collections_leaves_no_baseline_and_the_buffers_are_reused() {
        let one = |time, busy| answer(time, &[engines(&[("e", busy)])]);
        let reader = FakeReader::new(
            &[UTILIZATION],
            vec![
                one(1_000_000, 0),
                one(2_000_000, 100_000),
                None,
                one(4_000_000, 500_000),
                one(5_000_000, 1_500_000),
                one(6_000_000, 1_600_000),
            ],
        );
        let (mut query, _log) = query_over(vec![gpu_engine_set()], vec![Some(reader)]);
        let engine = query.add_counter(ENGINE_COUNTER).unwrap();
        assert!(query.collect());
        assert!(query.collect());
        assert_eq!(visited(&query, engine), Some(vec![("e".to_owned(), 10.0)]));
        assert!(!query.collect(), "(collection of a failed read): expected false");
        assert_eq!(visited(&query, engine), None, "(instances after a failed read)");
        assert!(query.collect());
        assert_eq!(
            visited(&query, engine),
            Some(Vec::new()),
            "(instances right after a failed read): expected none, there is no baseline"
        );
        assert!(query.collect());
        assert_eq!(visited(&query, engine), Some(vec![("e".to_owned(), 100.0)]));
        assert!(query.collect());
        assert_eq!(
            visited(&query, engine),
            Some(vec![("e".to_owned(), 10.0)]),
            "(instances after the buffers were written over twice)"
        );
    }

    #[test]
    fn instances_are_matched_by_name_when_the_order_changes_and_some_come_and_go() {
        let reader = FakeReader::new(
            &[UTILIZATION],
            vec![
                answer(1_000_000, &[engines(&[("a", 0), ("b", 0), ("c", 0), ("gone", 0)])]),
                // Another order, one instance new and one gone.
                answer(
                    2_000_000,
                    &[engines(&[("c", 500_000), ("a", 250_000), ("new", 9), ("b", 1_000_000)])],
                ),
            ],
        );
        let (mut query, _log) = query_over(vec![gpu_engine_set()], vec![Some(reader)]);
        let engine = query.add_counter(ENGINE_COUNTER).unwrap();
        assert!(query.collect());
        assert!(query.collect());
        assert_eq!(
            visited(&query, engine),
            Some(vec![("c".to_owned(), 50.0), ("a".to_owned(), 25.0), ("b".to_owned(), 100.0)]),
            "(instances in the new order, each over its own earlier count, the new one left out)"
        );
    }

    #[test]
    fn ratio_is_matched_to_its_base_by_instance_name_in_any_order() {
        let reader = FakeReader::new(
            &[PERFORMANCE_BASE, PERFORMANCE],
            vec![
                answer(
                    1,
                    &[
                        Scripted::Instances(vec![
                            ("0,0".into(), narrow_raw(100)),
                            ("0,1".into(), narrow_raw(100)),
                        ]),
                        Scripted::Instances(vec![
                            ("0,0".into(), wide_raw(1_000)),
                            ("0,1".into(), wide_raw(1_000)),
                        ]),
                    ],
                ),
                // The base lists its instances the other way round.
                answer(
                    2,
                    &[
                        Scripted::Instances(vec![
                            ("0,1".into(), narrow_raw(300)),
                            ("0,0".into(), narrow_raw(200)),
                        ]),
                        Scripted::Instances(vec![
                            ("0,0".into(), wide_raw(21_000)),
                            ("0,1".into(), wide_raw(41_000)),
                        ]),
                    ],
                ),
            ],
        );
        let (mut query, _log) = query_over(vec![processor_set()], vec![Some(reader)]);
        let clock =
            query.add_counter(r"\Processor Information(*)\% Processor Performance").unwrap();
        assert!(query.collect());
        assert!(query.collect());
        assert_eq!(
            visited(&query, clock),
            Some(vec![("0,0".to_owned(), 200.0), ("0,1".to_owned(), 200.0)]),
            "(each instance's growth over the growth of its own base)"
        );
    }

    #[test]
    fn a_collection_of_500_instances_allocates_a_few_times_and_not_once_per_instance() {
        const INSTANCES: usize = 500;
        const WARM_UP: usize = 3;
        const MEASURED: usize = 20;
        /// A parsed answer holds its readings and the instances of each in a
        /// vector. The instances' names, their copies and the previous
        /// collection's are not allocated per collection.
        const PER_COLLECTION: usize = 3;
        let names: Vec<String> = (0..INSTANCES)
            .map(|index| {
                format!(
                    "pid_{}_luid_0x00000000_0x0000d5b5_phys_0_eng_{}_engtype_3D",
                    1_000 + index / 3,
                    index % 3
                )
            })
            .collect();
        let answers: Vec<Option<Vec<u8>>> = (0..WARM_UP + MEASURED)
            .map(|round| {
                let busy = round as u64 * 100_000;
                let list: Vec<(&str, u64)> =
                    names.iter().map(|name| (name.as_str(), busy)).collect();
                answer(1_000_000 * (round as i64 + 1), &[engines(&list)])
            })
            .collect();
        let reader = FakeReader::new(&[UTILIZATION], answers);
        let (mut query, _log) = query_over(vec![gpu_engine_set()], vec![Some(reader)]);
        let engine = query.add_counter(ENGINE_COUNTER).unwrap();
        // The buffers grow to the size of the data in the first collections.
        for _ in 0..WARM_UP {
            assert!(query.collect());
        }
        let before = allocations_on_this_thread();
        let mut visits = 0usize;
        for _ in 0..MEASURED {
            assert!(query.collect());
            assert!(query.for_each_instance(engine, &mut |_, _| visits += 1));
        }
        let made = allocations_on_this_thread() - before;
        assert_eq!(
            visits,
            MEASURED * INSTANCES,
            "(instances with a value, over {MEASURED} collections): expected every one"
        );
        let allowed = MEASURED * PER_COLLECTION;
        assert!(
            made <= allowed,
            "(allocations made by {MEASURED} collections and visits of {INSTANCES} instances): expected at most {allowed}, none per instance | received: {made}"
        );
    }

    #[test]
    fn collection_reads_every_counter_also_after_one_failed() {
        let failing = FakeReader::new(&[UTILIZATION], vec![None, None]);
        // A rate needs two samples: 100 000 busy ticks of 1 000 000 is 10 %.
        let reading = FakeReader::new(
            &[UTILIZATION],
            vec![
                answer(1_000_000, &[engines(&[("e", 0)])]),
                answer(2_000_000, &[engines(&[("e", 100_000)])]),
            ],
        );
        let (mut query, _log) =
            query_over(vec![gpu_engine_set()], vec![Some(failing), Some(reading)]);
        let _first = query.add_counter(ENGINE_COUNTER).unwrap();
        let second = query.add_counter(ENGINE_COUNTER).unwrap();
        assert!(query.collect(), "(collection with one counter readable): expected true");
        assert_eq!(
            visited(&query, second),
            Some(Vec::new()),
            "(the counter after the failing one, first collection): expected it read, with no rate yet"
        );
        assert!(query.collect(), "(second collection with one counter readable): expected true");
        assert_eq!(
            visited(&query, second),
            Some(vec![("e".to_owned(), 10.0)]),
            "(the counter after the failing one, second collection): expected its rate"
        );
    }

    #[test]
    fn counter_that_is_not_there_is_not_added_and_the_lookup_is_asked_once() {
        let (mut query, log) = query_over(vec![processor_set()], Vec::new());
        assert_eq!(
            query.add_counter(r"\SysPilot No Such Set(*)\Anything"),
            None,
            "(a set no machine has)"
        );
        let asked = log.lock().unwrap().len();
        assert_eq!(query.add_counter(r"\SysPilot No Such Set(*)\Other"), None);
        assert_eq!(
            log.lock().unwrap().len(),
            asked,
            "(second counter of a set that isn't there): expected no more calls"
        );
        assert_eq!(
            query.add_counter(r"\Processor Information(*)\No Such Counter"),
            None,
            "(a counter the set lacks)"
        );
        assert_eq!(query.add_counter("not a path"), None, "(a path with no backslash)");
        assert_eq!(query.value(CounterId(3)), None, "(value of a counter never added)");
        assert!(
            !query.for_each_instance(CounterId(3), &mut |_, _| {}),
            "(instances of a counter never added): expected false"
        );
    }

    #[test]
    fn set_with_a_known_guid_and_another_name_is_found_by_name() {
        // Another machine's set at the GUID this build knows for the processor.
        let impostor = FakeSet { id: PROCESSOR_SET, name: "Something Else", counters: Vec::new() };
        let real = FakeSet { id: SetId(7), ..processor_set() };
        let reader =
            FakeReader::new(&[FREQUENCY], vec![answer(1, &[engines(&[("_Total", 2_401)])])]);
        let (mut query, log) = query_over(vec![impostor, real], vec![Some(reader)]);
        let frequency =
            query.add_counter(r"\Processor Information(*)\Processor Frequency").unwrap();
        assert!(
            log.lock().unwrap().last().unwrap().starts_with(&format!("open({:#034x}", 7)),
            "(set opened): expected the one named Processor Information, not the one at its known GUID"
        );
        assert!(query.collect());
        assert_eq!(visited(&query, frequency), Some(vec![("_Total".to_owned(), 2_401.0)]));
    }

    #[test]
    fn set_with_its_known_guid_is_not_searched_for() {
        let reader = FakeReader::new(&[FREQUENCY], Vec::new());
        let (mut query, log) = query_over(vec![processor_set()], vec![Some(reader)]);
        query
            .add_counter(r"\processor information(*)\processor frequency")
            .expect("(names in any case): expected Some");
        assert!(
            !log.lock().unwrap().iter().any(|call| call == "sets"),
            "(calls): expected no enumeration of every set"
        );
    }

    #[test]
    fn counter_of_a_type_with_no_formula_is_refused() {
        let set = FakeSet {
            id: SetId(3),
            name: "Odd",
            counters: vec![FakeCounter { number: 1, name: "Rate", info: info(0x1041_0400, None) }],
        };
        let (mut query, log) = query_over(vec![set], vec![Some(FakeReader::new(&[1], Vec::new()))]);
        assert_eq!(
            query.add_counter(r"\Odd(*)\Rate"),
            None,
            "(a per-second rate): expected None, no formula for it"
        );
        assert!(
            !log.lock().unwrap().iter().any(|call| call.starts_with("open")),
            "(calls): expected no query opened for it"
        );
    }

    #[test]
    fn counter_registered_with_its_own_time_frequency_or_scale_is_refused() {
        let plain = info(LARGE_RAW_COUNT, None);
        let cases = [
            ("Timed", CounterInfo { time_id: Some(9), ..plain }),
            ("Frequent", CounterInfo { frequency_id: Some(9), ..plain }),
            ("Scaled", CounterInfo { scale: -2, ..plain }),
        ];
        for (name, deviating) in cases {
            let set = FakeSet {
                id: SetId(5),
                name: "Registered",
                counters: vec![
                    FakeCounter { number: 1, name, info: deviating },
                    FakeCounter { number: 2, name: "Plain", info: plain },
                ],
            };
            let (mut query, log) =
                query_over(vec![set], vec![Some(FakeReader::new(&[2], Vec::new()))]);
            assert_eq!(
                query.add_counter(&format!(r"\Registered(*)\{name}")),
                None,
                "(counter {name}): expected None, PDH computes it with something this module doesn't apply"
            );
            assert!(
                log.lock().unwrap().iter().all(|call| !call.starts_with("open")),
                "(calls after the {name} counter): expected no query opened for it"
            );
            assert!(
                query.add_counter(r"\Registered(*)\Plain").is_some(),
                "(counter Plain of the same set, as the control): expected it added"
            );
        }
    }

    #[test]
    fn ratio_without_a_base_is_refused() {
        let set = FakeSet {
            id: SetId(4),
            name: "Ratio",
            counters: vec![FakeCounter {
                number: 1,
                name: "Average",
                info: info(AVERAGE_BULK, None),
            }],
        };
        let (mut query, _log) = query_over(vec![set], Vec::new());
        assert_eq!(
            query.add_counter(r"\Ratio(*)\Average"),
            None,
            "(an average with no base counter): expected None"
        );
    }

    #[test]
    fn counter_that_cannot_be_opened_or_whose_data_is_not_where_it_is_added_is_refused() {
        let (mut refused, _log) = query_over(vec![gpu_engine_set()], vec![None]);
        assert_eq!(refused.add_counter(ENGINE_COUNTER), None, "(open refused): expected None");
        let (mut without_order, _log) = query_over(
            vec![gpu_engine_set()],
            vec![Some(FakeReader { order: None, answers: VecDeque::new(), last: Vec::new() })],
        );
        assert_eq!(
            without_order.add_counter(ENGINE_COUNTER),
            None,
            "(order unknown): expected None"
        );
        let (mut elsewhere, _log) =
            query_over(vec![gpu_engine_set()], vec![Some(FakeReader::new(&[99], Vec::new()))]);
        assert_eq!(
            elsewhere.add_counter(ENGINE_COUNTER),
            None,
            "(order without the counter): expected None"
        );
    }

    #[test]
    fn ratio_whose_base_has_no_data_for_the_instance_reads_nothing() {
        let reader = FakeReader::new(
            &[PERFORMANCE, PERFORMANCE_BASE],
            vec![answer(
                1,
                &[
                    Scripted::Instances(vec![("_Total".into(), wide_raw(5))]),
                    Scripted::Instances(vec![("0,0".into(), narrow_raw(5))]),
                ],
            )],
        );
        let (mut query, _log) = query_over(vec![processor_set()], vec![Some(reader)]);
        let clock = query.add_counter(CLOCK_PATH).unwrap();
        assert!(
            !query.collect(),
            "(collection with a base missing for the instance): expected false"
        );
        assert_eq!(query.value(clock), None);
    }

    // ---- the machine this runs on, against PDH -----------------------------------

    /// A value is waited for by collecting until `step` has one: a rate needs
    /// two collections, some time apart.
    fn wait_for<T>(what: &str, mut step: impl FnMut() -> Option<T>) -> Option<T> {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Some(found) = step() {
                return Some(found);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        eprintln!("({what}): no value within 10 s, nothing to compare");
        None
    }

    #[test]
    fn the_sets_this_build_knows_are_registered_under_their_names() {
        let mut api = Win32Counters;
        let processor = api.set_name(PROCESSOR_SET);
        assert_eq!(
            processor.as_deref(),
            Some("Processor Information"),
            "(set at the GUID known for Processor Information): expected its English name"
        );
        for (name, set) in KNOWN_SETS {
            // The GPU and thermal sets exist only with the hardware and its driver.
            if let Some(actual) = api.set_name(set) {
                assert_eq!(actual, name, "(English name of the set at the GUID known for {name})");
            }
        }
        assert!(
            api.sets().contains(&PROCESSOR_SET),
            "(registered sets): expected Processor Information among them"
        );
    }

    #[test]
    fn processor_performance_is_registered_as_an_average_over_its_base() {
        let mut api = Win32Counters;
        let (number, _) = api
            .counter_names(PROCESSOR_SET)
            .into_iter()
            .find(|(_, name)| name == "% Processor Performance")
            .expect("(counters of Processor Information): expected % Processor Performance");
        let info = api
            .counter_info(PROCESSOR_SET, number)
            .expect("(registration of the counter): expected Some");
        assert_eq!(info.counter_type, AVERAGE_BULK, "(type of % Processor Performance)");
        assert!(info.base.is_some(), "(base of % Processor Performance): expected a base counter");
    }

    #[test]
    fn a_set_this_machine_lacks_is_not_added() {
        let mut query = Query::new();
        assert_eq!(query.add_counter(r"\SysPilot No Such Set(*)\No Such Counter"), None);
        assert_eq!(query.add_counter(r"\Processor Information(*)\SysPilot No Such Counter"), None);
    }

    #[test]
    fn every_counter_the_providers_add_is_found_exactly_when_pdh_finds_it() {
        let paths = [PERFORMANCE_COUNTER, ENGINE_COUNTER, MEMORY_COUNTER, TEMPERATURE_COUNTER];
        let mut oracle = pdh_reference::Query::open().expect("(PDH query): expected one to open");
        let mut query = Query::new();
        for path in paths {
            assert_eq!(
                query.add_counter(path).is_some(),
                oracle.add_counter(path).is_some(),
                "(counter {path} found by the performance counter API, as by PDH)"
            );
        }
    }

    #[test]
    fn processor_clock_reads_what_pdh_reads() {
        let mut oracle = pdh_reference::Query::open().expect("(PDH query): expected one to open");
        let Some(expected) = oracle.add_counter(CLOCK_PATH) else {
            eprintln!("(processor clock): PDH has no such counter here, nothing to compare");
            return;
        };
        let mut query = Query::new();
        let clock =
            query.add_counter(CLOCK_PATH).expect("(clock counter): expected it where PDH has it");
        let both = wait_for("processor clock", || {
            let (collected_pdh, collected) = (oracle.collect(), query.collect());
            assert!(
                collected_pdh && collected,
                "(collections): expected both | received: pdh {collected_pdh}, counters {collected}"
            );
            Some((oracle.value(expected)?, query.value(clock)?))
        });
        let (pdh, read) = both.expect(
            "(% Processor Performance): expected a value from both within 10 s | received: none",
        );
        // Both read the same provider over the same interval, a few microseconds apart.
        assert!(
            (pdh - read).abs() <= 0.25 * pdh.max(read),
            "(% Processor Performance): expected the same reading within 25% | received: PDH {pdh}, counters {read}"
        );
    }

    #[test]
    fn processor_frequency_lists_the_instances_pdh_lists() {
        const PATH: &str = r"\Processor Information(*)\Processor Frequency";
        let mut oracle = pdh_reference::Query::open().expect("(PDH query): expected one to open");
        let Some(expected) = oracle.add_counter(PATH) else {
            eprintln!("(processor frequency): PDH has no such counter here, nothing to compare");
            return;
        };
        let mut query = Query::new();
        let frequency =
            query.add_counter(PATH).expect("(frequency counter): expected it where PDH has it");
        assert!(oracle.collect() && query.collect(), "(collections): expected both");
        let mut pdh = Vec::new();
        assert!(
            oracle
                .for_each_instance(expected, &mut |name, value| pdh.push((name.to_owned(), value)))
        );
        let mut read =
            visited(&query, frequency).expect("(frequency instances): expected them read");
        pdh.sort_by(|a, b| a.0.cmp(&b.0));
        read.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            read, pdh,
            "(instances of Processor Frequency and their MHz, as read by the counter API and by PDH)"
        );
    }

    /// Every instance of a wildcard counter that has a value, by name.
    fn values_by_instance(
        visit_all: impl FnOnce(&mut dyn FnMut(&str, f64)) -> bool,
    ) -> BTreeMap<String, f64> {
        let mut found = BTreeMap::new();
        let readable = visit_all(&mut |name, value| {
            found.insert(name.to_owned(), value);
        });
        assert!(readable, "(counter instances): expected a counter that can be read");
        found
    }

    #[test]
    fn gpu_engine_utilization_adds_up_per_engine_to_what_pdh_adds_up_to() {
        /// The rate is over this long, so that the few milliseconds between the
        /// two sides collecting are a small part of it.
        const INTERVAL: Duration = Duration::from_millis(500);
        /// In points of utilisation, per engine. The two sides collect a few
        /// milliseconds apart, so an engine that changes load in between can
        /// differ by a point or two; a formula that is off by a factor of two
        /// differs by 10 points for an engine at 20%.
        const TOLERANCE: f64 = 5.0;
        let mut oracle = pdh_reference::Query::open().expect("(PDH query): expected one to open");
        let Some(expected) = oracle.add_counter(ENGINE_COUNTER) else {
            eprintln!("(GPU engine utilization): PDH has no such counter here, nothing to compare");
            return;
        };
        let mut query = Query::new();
        let engines = query
            .add_counter(ENGINE_COUNTER)
            .expect("(GPU engine counter): expected it where PDH has it");
        for round in 0..2 {
            let (collected_pdh, collected) = (oracle.collect(), query.collect());
            assert!(
                collected_pdh && collected,
                "(collections): expected both | received: pdh {collected_pdh}, counters {collected}"
            );
            if round == 0 {
                std::thread::sleep(INTERVAL);
            }
        }
        let pdh = values_by_instance(|visit| oracle.for_each_instance(expected, visit));
        let read = values_by_instance(|visit| query.for_each_instance(engines, visit));
        if pdh.is_empty() {
            eprintln!(
                "(GPU engine utilization): PDH has no instance with a value, nothing to compare"
            );
            return;
        }
        // A process that starts or ends between the two collections is in one
        // side only. A few of them are expected; a side that lists far fewer
        // instances than the other is a defect.
        let common: Vec<&String> = pdh.keys().filter(|name| read.contains_key(*name)).collect();
        let allowed_missing = pdh.len() / 10 + 2;
        assert!(
            !common.is_empty() && common.len() + allowed_missing >= pdh.len(),
            "(GPU engine instances found by both): expected all but {allowed_missing} of PDH's {} | received: {} common, {} from the counters",
            pdh.len(),
            common.len(),
            read.len()
        );
        // The provider sums the instances of an engine across processes.
        let (mut pdh_engines, mut read_engines) = (BTreeMap::new(), BTreeMap::new());
        for name in common {
            let Some(engine) = parse_engine_instance(name) else { continue };
            let key = (engine.luid, engine.physical_adapter, engine.engine);
            *pdh_engines.entry(key).or_insert(0.0) += pdh[name];
            *read_engines.entry(key).or_insert(0.0) += read[name];
        }
        assert!(
            !pdh_engines.is_empty(),
            "(GPU engines of the instances): expected at least one | received: none of {} instances parsed",
            pdh.len()
        );
        for (engine, pdh_sum) in &pdh_engines {
            let read_sum: f64 = read_engines[engine];
            assert!(
                (pdh_sum - read_sum).abs() <= TOLERANCE,
                "(utilization of the GPU engine {engine:?}, in percent): expected the same within {TOLERANCE} points | received: PDH {pdh_sum}, counters {read_sum}"
            );
        }
    }

    #[test]
    fn counter_opened_on_one_thread_is_read_on_another() {
        // The `Send` impl of `Win32Reader` rests on this test, so it must fail
        // when the other thread reads nothing. A machine without the counter,
        // or whose counter gives no value on the thread that opened it, has
        // nothing to measure: the control query says so first.
        let mut control = Query::new();
        let Some(control_clock) = control.add_counter(CLOCK_PATH) else {
            eprintln!("(processor clock): no such counter here, nothing to measure");
            return;
        };
        let read_here = wait_for("processor clock on the opening thread", || {
            control.collect();
            control.value(control_clock)
        });
        read_here.expect(
            "(% Processor Performance on the opening thread): expected a value within 10 s | received: none",
        );

        let mut query = Query::new();
        let clock = query
            .add_counter(CLOCK_PATH)
            .expect("(clock counter): expected it where the first query found it");
        let value = std::thread::spawn(move || {
            wait_for("processor clock on another thread", || {
                query.collect();
                query.value(clock)
            })
        })
        .join()
        .expect("(thread that reads the counter): expected it to finish");
        let value = value.expect(
            "(% Processor Performance on another thread): expected a value within 10 s, as on the opening thread | received: none",
        );
        assert!(
            value.is_finite() && value >= 0.0,
            "(% Processor Performance): expected a finite number >= 0 | received: {value}"
        );
    }

    /// The CPU time the calling thread has used so far, kernel and user.
    fn thread_cpu_time() -> Duration {
        let (mut created, mut exited) = (FILETIME::default(), FILETIME::default());
        let (mut kernel, mut user) = (FILETIME::default(), FILETIME::default());
        // SAFETY: `GetCurrentThread` has no preconditions; it returns a pseudo
        // handle for the calling thread that needs no closing.
        let thread = unsafe { GetCurrentThread() };
        // SAFETY: `thread` is the pseudo handle of this thread, which has the
        // query right, and the four out-pointers are valid for a write.
        let read =
            unsafe { GetThreadTimes(thread, &mut created, &mut exited, &mut kernel, &mut user) };
        assert!(
            read != 0,
            "(thread times): expected the CPU time of this thread | received: failure"
        );
        let hundred_ns =
            |time: FILETIME| (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
        Duration::from_nanos((hundred_ns(kernel) + hundred_ns(user)) * 100)
    }

    #[test]
    fn thread_cpu_time_counts_spinning_and_not_sleeping() {
        let start = thread_cpu_time();
        std::thread::sleep(Duration::from_millis(200));
        let slept = thread_cpu_time() - start;
        assert!(
            slept < Duration::from_millis(100),
            "(CPU time of a thread that slept 200 ms): expected under 100 ms | received: {slept:?}"
        );
        // Spins until the CPU time shows it, however long a loaded machine
        // takes to give the thread that much.
        let give_up = Instant::now() + Duration::from_secs(30);
        while thread_cpu_time() - start < Duration::from_millis(100) && Instant::now() < give_up {
            std::hint::spin_loop();
        }
        let spun = thread_cpu_time() - start;
        assert!(
            spun >= Duration::from_millis(100),
            "(CPU time of a thread that spun): expected at least 100 ms within 30 s | received: {spun:?}"
        );
    }

    #[test]
    fn first_counter_is_added_in_a_fraction_of_the_time_pdh_takes() {
        // PDH spends about a second of one thread's CPU on the first counter of
        // a process, building the counter name tables, and nextest starts each
        // test in a process of its own. The API's first call costs about 30 ms.
        // CPU time and not wall time: a loaded runner stretches a wall clock
        // and leaves the work as it was.
        const BUDGET: Duration = Duration::from_millis(250);
        let mut query = Query::new();
        let before = thread_cpu_time();
        let added = query.add_counter(PERFORMANCE_COUNTER);
        let took = thread_cpu_time() - before;
        added.expect("(first counter): expected % Processor Performance added | received: none");
        assert!(
            took < BUDGET,
            "(CPU time to add the first counter in a fresh process): expected under {BUDGET:?} | received: {took:?}"
        );
    }

    // -- The grow-and-retry loop of the `Perf*` calls ------------------------

    /// A read that needs `needed` bytes and answers success, with `written`
    /// bytes, once the buffer holds that many; keeps the capacity of each call.
    struct ScriptedRead {
        needed: u32,
        written: u32,
        capacities: Vec<u32>,
    }

    impl ScriptedRead {
        fn call(&mut self, buffer: &mut Aligned, actual: &mut u32) -> u32 {
            self.capacities.push(buffer.capacity());
            if buffer.capacity() >= self.needed {
                *actual = self.written;
                ERROR_SUCCESS
            } else {
                *actual = self.needed;
                ERROR_NOT_ENOUGH_MEMORY
            }
        }
    }

    #[test]
    fn a_read_that_needs_more_grows_once_and_succeeds() {
        let needed = len32(FIRST_READ_BYTES) * 2;
        let mut script = ScriptedRead { needed, written: 100, capacities: Vec::new() };
        let (buffer, actual) = read_growing_aligned(FIRST_READ_BYTES, |b, a| script.call(b, a));
        assert_eq!(actual, Some(100), "(size written): expected the success size");
        assert_eq!(
            script.capacities,
            [len32(FIRST_READ_BYTES), needed],
            "(capacity of each call): expected the first size, then the size asked for"
        );
        assert_eq!(buffer.capacity(), needed, "(buffer kept): expected the grown one");
    }

    #[test]
    fn a_read_that_keeps_needing_more_stops_after_size_attempts() {
        let mut calls = 0usize;
        let (buffer, actual) = read_growing_aligned(FIRST_READ_BYTES, |buffer, actual| {
            calls += 1;
            // Always one word more than the buffer has.
            *actual = buffer.capacity() + 8;
            ERROR_NOT_ENOUGH_MEMORY
        });
        assert_eq!(actual, None, "(result): expected none after the attempts ran out");
        assert_eq!(calls, SIZE_ATTEMPTS, "(calls made): expected SIZE_ATTEMPTS");
        // The buffer of the last answer is kept, which is what `read` relies on.
        assert_eq!(
            buffer.capacity(),
            len32(FIRST_READ_BYTES) + 8 * len32(SIZE_ATTEMPTS),
            "(buffer kept): expected the one grown after the last call"
        );
    }

    /// Zero bytes needed is not an answer a larger buffer fixes: the reply
    /// would be the same, so the read gives up at once instead of spending
    /// every attempt on it.
    #[test]
    fn a_needed_size_of_zero_does_not_loop_forever() {
        let mut calls = 0usize;
        let (_, actual) = read_growing_aligned(FIRST_READ_BYTES, |_, actual| {
            calls += 1;
            *actual = 0;
            ERROR_NOT_ENOUGH_MEMORY
        });
        assert_eq!(actual, None, "(result): expected none");
        assert_eq!(calls, 1, "(calls made): expected one, no retry for a size of zero");
    }

    #[test]
    fn a_read_that_fails_otherwise_is_not_retried() {
        let mut calls = 0usize;
        let (_, actual) = read_growing_aligned(FIRST_READ_BYTES, |_, _| {
            calls += 1;
            ERROR_MORE_DATA
        });
        assert_eq!(actual, None, "(result): expected none for a status that isn't a size");
        assert_eq!(calls, 1, "(calls made): expected one");
    }

    #[test]
    fn a_list_of_items_grows_by_count_through_the_same_loop() {
        let mut room = Vec::new();
        let (items, actual) = read_growing(
            vec![0u8; 4],
            |items, actual| {
                room.push(items.len());
                *actual = 10;
                if items.len() >= 10 { ERROR_SUCCESS } else { ERROR_NOT_ENOUGH_MEMORY }
            },
            |needed| vec![0u8; needed as usize],
        );
        assert_eq!(room, [4, 10], "(room of each call): expected 4, then 10");
        assert_eq!((items.len(), actual), (10, Some(10)), "(items, size): expected 10 and 10");
    }
}
