//! Replay fakes and recorders for the bus traits.
//!
//! A *recorder* wraps a real bus and stores every value it returns in a
//! [`Fixture`]; a *replay* fake serves those values back. Provider tests run
//! against replays, so the decoders are checked against what real hardware
//! returned, on any machine and without the driver.
//!
//! The replays are strict. They model the protocol the real chips follow
//! and refuse everything outside it, naming the rule that was broken:
//!
//! - [`ReplaySuperIo`]: configuration registers only inside configuration
//!   mode, logical-device and bank writes only in the sequences the real
//!   implementation allows, I/O ranges discovered before the monitor ports
//!   are used, configuration mode left before another slot is selected. With
//!   the `fan-control` feature it also takes the one write that feature adds,
//!   applied to the replayed registers; this is how every fan write path is
//!   tested, never against the driver.
//! - [`ReplaySmbus`]: reads from the recording, one write that must be an
//!   SPD page select, addresses absent from the recording do not
//!   acknowledge.
//! - [`ReplayMsr`], [`ReplaySmn`]: reads only; an unrecorded register is an
//!   error, never a zero.
//! - [`ReplayPchThermal`]: scripted raw readings of the chipset temperature.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use syspilot_pawnio::Error as DriverError;

#[cfg(feature = "spd-paging")]
use super::SPD_PAGE_SELECT_ADDRESSES;
#[cfg(feature = "fan-control")]
use super::is_permitted_fan_register;
use super::{
    BANK_SELECT_INDEX, BusError, Fixture, LogicalCpu, Msr, PchReading, PchRoute, PchThermal, Smbus,
    Smn, SuperIo, SuperIoSlot, Unlock, is_permitted_bank,
};

/// A fixture shared between a recorder and the code that saves it.
pub type SharedFixture = Arc<Mutex<Fixture>>;

fn record(fixture: &SharedFixture, key: String, value: u64) {
    if let Ok(mut fixture) = fixture.lock() {
        fixture.set(key, value);
    }
}

/// A recorded `value` as the narrower `T` the real bus returns, refused when
/// it doesn't fit: the real bus refuses a wide value, and a replay that cut it
/// short would pass a recording the hardware layer rejects.
fn narrow_recorded<T: TryFrom<u64>>(
    operation: &str,
    expected: &str,
    key: &str,
    value: u64,
) -> Result<T, BusError> {
    T::try_from(value).map_err(|_| {
        BusError::rejected(operation, expected, format!("{value:#x} recorded for `{key}`"))
    })
}

fn slot_name(slot: SuperIoSlot) -> &'static str {
    match slot {
        SuperIoSlot::Primary => "primary",
        SuperIoSlot::Secondary => "secondary",
    }
}

// ---------------------------------------------------------------------------
// MSR
// ---------------------------------------------------------------------------

/// Fixture key of one MSR on one logical processor.
pub fn msr_key(cpu: LogicalCpu, register: u32) -> String {
    format!("msr.{}.{}.{register:#x}", cpu.group, cpu.index)
}

/// Serves MSR reads from recorded values or scripted sequences.
///
/// A register with several queued values returns them one per read and then
/// keeps returning the last one, which is how tests step an energy counter
/// through several samples.
#[derive(Debug, Default)]
pub struct ReplayMsr {
    values: BTreeMap<(LogicalCpu, u32), VecDeque<u64>>,
    reads: Arc<Mutex<Vec<(LogicalCpu, u32)>>>,
}

impl ReplayMsr {
    /// An empty replay: every read fails until values are added.
    pub fn new() -> Self {
        Self::default()
    }

    /// A replay of every `msr.*` entry of `fixture`.
    pub fn from_fixture(fixture: &Fixture) -> Self {
        let mut replay = Self::new();
        for (key, value) in fixture.entries() {
            let Some(rest) = key.strip_prefix("msr.") else { continue };
            let mut parts = rest.split('.');
            let (Some(group), Some(index), Some(register)) =
                (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            let (Ok(group), Ok(index)) = (group.parse(), index.parse()) else { continue };
            let Some(register) =
                register.strip_prefix("0x").and_then(|hex| u32::from_str_radix(hex, 16).ok())
            else {
                continue;
            };
            replay.set(LogicalCpu { group, index }, register, value);
        }
        replay
    }

    /// Serves `value` for every read of `register` on `cpu`.
    pub fn set(&mut self, cpu: LogicalCpu, register: u32, value: u64) -> &mut Self {
        self.values.insert((cpu, register), VecDeque::from([value]));
        self
    }

    /// Serves `values` in order, then repeats the last one.
    pub fn set_sequence(&mut self, cpu: LogicalCpu, register: u32, values: &[u64]) -> &mut Self {
        self.values.insert((cpu, register), values.iter().copied().collect());
        self
    }

    /// Makes `register` on `cpu` unreadable again, as if it had not been
    /// recorded.
    pub fn remove(&mut self, cpu: LogicalCpu, register: u32) -> &mut Self {
        self.values.remove(&(cpu, register));
        self
    }

    /// Handle to the log of every `(cpu, register)` read, in order. Stays
    /// valid after the replay moves into a provider.
    pub fn read_log(&self) -> Arc<Mutex<Vec<(LogicalCpu, u32)>>> {
        self.reads.clone()
    }
}

impl Msr for ReplayMsr {
    fn read(&mut self, cpu: LogicalCpu, register: u32) -> Result<u64, BusError> {
        if let Ok(mut reads) = self.reads.lock() {
            reads.push((cpu, register));
        }
        let queue = self.values.get_mut(&(cpu, register)).ok_or_else(|| {
            BusError::rejected(
                "replay msr",
                format!("a recorded value for `{}`", msr_key(cpu, register)),
                "no recording",
            )
        })?;
        let value = if queue.len() > 1 { queue.pop_front() } else { queue.front().copied() };
        value.ok_or_else(|| BusError::rejected("replay msr", "a queued value", "an empty queue"))
    }
}

/// Wraps a real [`Msr`] and records what it returns.
pub struct RecordingMsr<M> {
    inner: M,
    fixture: SharedFixture,
}

impl<M: Msr> RecordingMsr<M> {
    /// Records into `fixture`.
    pub fn new(inner: M, fixture: SharedFixture) -> Self {
        Self { inner, fixture }
    }
}

impl<M: Msr> Msr for RecordingMsr<M> {
    fn read(&mut self, cpu: LogicalCpu, register: u32) -> Result<u64, BusError> {
        let value = self.inner.read(cpu, register)?;
        record(&self.fixture, msr_key(cpu, register), value);
        Ok(value)
    }

    fn read_many(&mut self, requests: &[(LogicalCpu, u32)], out: &mut Vec<Result<u64, BusError>>) {
        // Forward the whole batch so a wrapped `PawnMsr` still hands each
        // processor's thread its registers at once, then record what came back.
        let first = out.len();
        self.inner.read_many(requests, out);
        for (&(cpu, register), result) in requests.iter().zip(&out[first..]) {
            if let Ok(value) = result {
                record(&self.fixture, msr_key(cpu, register), *value);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// SMN
// ---------------------------------------------------------------------------

/// Fixture key of one SMN register.
pub fn smn_key(address: u32) -> String {
    format!("smn.{address:#x}")
}

/// Serves SMN reads from recorded values.
#[derive(Debug, Default)]
pub struct ReplaySmn {
    values: BTreeMap<u32, VecDeque<u32>>,
}

impl ReplaySmn {
    /// An empty replay.
    pub fn new() -> Self {
        Self::default()
    }

    /// Serves `value` for every read of `address`.
    pub fn set(&mut self, address: u32, value: u32) -> &mut Self {
        self.values.insert(address, VecDeque::from([value]));
        self
    }

    /// Serves `values` in order, then repeats the last one.
    pub fn set_sequence(&mut self, address: u32, values: &[u32]) -> &mut Self {
        self.values.insert(address, values.iter().copied().collect());
        self
    }

    /// A replay of every `smn.*` entry of `fixture`.
    pub fn from_fixture(fixture: &Fixture) -> Self {
        let mut replay = Self::new();
        for (key, value) in fixture.entries() {
            let address = key
                .strip_prefix("smn.0x")
                .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                .zip(u32::try_from(value).ok());
            if let Some((address, value)) = address {
                replay.set(address, value);
            }
        }
        replay
    }
}

impl Smn for ReplaySmn {
    fn read(&mut self, address: u32) -> Result<u32, BusError> {
        let queue = self.values.get_mut(&address).ok_or_else(|| {
            BusError::rejected(
                "replay smn",
                format!("a recorded value for `{}`", smn_key(address)),
                "no recording",
            )
        })?;
        let value = if queue.len() > 1 { queue.pop_front() } else { queue.front().copied() };
        value.ok_or_else(|| BusError::rejected("replay smn", "a queued value", "an empty queue"))
    }
}

/// Wraps a real [`Smn`] and records what it returns.
pub struct RecordingSmn<S> {
    inner: S,
    fixture: SharedFixture,
}

impl<S: Smn> RecordingSmn<S> {
    /// Records into `fixture`.
    pub fn new(inner: S, fixture: SharedFixture) -> Self {
        Self { inner, fixture }
    }
}

impl<S: Smn> Smn for RecordingSmn<S> {
    fn read(&mut self, address: u32) -> Result<u32, BusError> {
        let value = self.inner.read(address)?;
        record(&self.fixture, smn_key(address), u64::from(value));
        Ok(value)
    }
}

// ---------------------------------------------------------------------------
// Super I/O
// ---------------------------------------------------------------------------

/// Configuration registers below this are global; the rest belong to the
/// selected logical device.
const FIRST_DEVICE_REGISTER: u8 = 0x30;

/// Fixture key of a configuration register. Global registers (`< 0x30`) do
/// not depend on the logical device.
pub fn superio_config_key(slot: SuperIoSlot, logical_device: u8, register: u8) -> String {
    let scope = if register < FIRST_DEVICE_REGISTER {
        "g".to_owned()
    } else {
        format!("{logical_device:#x}")
    };
    format!("superio.{}.cfg.{scope}.{register:#x}", slot_name(slot))
}

/// Fixture key of a hardware-monitor register in `bank`.
pub fn superio_hwm_key(slot: SuperIoSlot, bank: u8, index: u8) -> String {
    format!("superio.{}.hwm.{bank:#x}.{index:#x}", slot_name(slot))
}

/// Fixture key of the unlock sequence the chip on `slot` answers to. The
/// value is [`unlock_code`] of that sequence, or `0` when nothing answers.
/// A slot without this entry answers to every sequence.
pub fn superio_unlock_key(slot: SuperIoSlot) -> String {
    format!("superio.{}.unlock", slot_name(slot))
}

/// The fixture value of an unlock sequence.
pub fn unlock_code(unlock: Unlock) -> u64 {
    match unlock {
        Unlock::WinbondNuvoton => 1,
        Unlock::Ite => 2,
    }
}

/// A write a [`ReplaySuperIo`] accepted, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuperIoWrite {
    /// The slot was selected.
    SelectSlot(SuperIoSlot),
    /// Configuration mode was entered.
    Enter(Unlock),
    /// Configuration mode was left.
    Exit(Unlock),
    /// The logical device register was written.
    LogicalDevice(u8),
    /// The driver was asked to discover the I/O ranges.
    DiscoverRanges,
    /// The hardware-monitor address port was written.
    HwmIndex {
        /// Base of the port block.
        base: u16,
        /// The index.
        index: u8,
    },
    /// The hardware-monitor bank was selected.
    HwmBank {
        /// Base of the port block.
        base: u16,
        /// The bank.
        bank: u8,
    },
    /// A fan register was written (`fan-control` feature only).
    #[cfg(feature = "fan-control")]
    HwmFanRegister {
        /// Base of the port block.
        base: u16,
        /// The 16-bit register address, `bank << 8 | index`.
        address: u16,
        /// The value written.
        value: u8,
    },
}

/// A hardware-monitor access [`ReplaySuperIo::with_fault`] can disturb.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HwmAccess {
    /// A read of the index port, after `index` was selected.
    ReadIndex {
        /// The selected index.
        index: u8,
    },
    /// A read of the data port.
    ReadData {
        /// The selected bank.
        bank: u8,
        /// The selected index.
        index: u8,
    },
    /// A write of the bank register.
    WriteBank {
        /// The bank asked for.
        bank: u8,
    },
    /// A write of a fan register (`fan-control` feature only).
    #[cfg(feature = "fan-control")]
    WriteFan {
        /// The 16-bit register address.
        address: u16,
        /// The value.
        value: u8,
    },
}

/// What a disturbed [`HwmAccess`] does instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HwmFault {
    /// The call fails. A bank write has landed by then, as when the driver
    /// wrote the value and the call failed on the way back; a fan write has
    /// not.
    Fail(BusError),
    /// A read returns this value.
    Read(u8),
}

type FaultHook = Box<dyn FnMut(HwmAccess) -> Option<HwmFault> + Send>;

/// The hook of [`ReplaySuperIo::with_fault`], if one is set.
#[derive(Default)]
struct Faults(Option<FaultHook>);

impl Faults {
    fn of(&mut self, access: HwmAccess) -> Option<HwmFault> {
        self.0.as_mut().and_then(|hook| hook(access))
    }

    /// What a read of `access` gives, when the chip holds `value`.
    fn read(&mut self, access: HwmAccess, value: u8) -> Result<u8, BusError> {
        match self.of(access) {
            Some(HwmFault::Fail(error)) => Err(error),
            Some(HwmFault::Read(wrong)) => Ok(wrong),
            None => Ok(value),
        }
    }
}

impl std::fmt::Debug for Faults {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_some() { "Faults(set)" } else { "Faults(none)" })
    }
}

/// A Super I/O chip replayed from a recording, enforcing the protocol.
#[derive(Debug)]
pub struct ReplaySuperIo {
    fixture: Fixture,
    slot: Option<SuperIoSlot>,
    config_mode: Option<Unlock>,
    logical_device: u8,
    ranges_discovered: bool,
    hwm_index: u8,
    hwm_bank: u8,
    /// The base the bank-select index was set at, as the real bus keeps it: a
    /// bank write at another base is not the write that index armed.
    bank_select_armed: Option<u16>,
    writes: Arc<Mutex<Vec<SuperIoWrite>>>,
    hwm_accesses: Arc<AtomicUsize>,
    faults: Faults,
}

impl ReplaySuperIo {
    /// Replays `fixture`.
    pub fn new(fixture: Fixture) -> Self {
        Self {
            fixture,
            slot: None,
            config_mode: None,
            logical_device: 0,
            ranges_discovered: false,
            hwm_index: 0,
            hwm_bank: 0,
            bank_select_armed: None,
            writes: Arc::default(),
            hwm_accesses: Arc::default(),
            faults: Faults::default(),
        }
    }

    /// Asks `hook` about every hardware-monitor access that passed the
    /// protocol checks, for a test of a bus or a chip that misbehaves.
    #[must_use]
    pub fn with_fault(
        mut self,
        hook: impl FnMut(HwmAccess) -> Option<HwmFault> + Send + 'static,
    ) -> Self {
        self.faults = Faults(Some(Box::new(hook)));
        self
    }

    /// Handle to the accepted writes. Stays valid after the replay moves
    /// into a provider.
    pub fn write_log(&self) -> Arc<Mutex<Vec<SuperIoWrite>>> {
        self.writes.clone()
    }

    /// Handle to the number of hardware-monitor port accesses so far: every
    /// [`SuperIo::hwm_set_index`], [`SuperIo::hwm_write_bank`],
    /// [`SuperIo::hwm_read_index`] and [`SuperIo::hwm_read_data`] call, which
    /// is one driver call each on the real bus. Stays valid after the replay
    /// moves into a provider, so a test can pin what a sample costs.
    pub fn hwm_access_count(&self) -> Arc<AtomicUsize> {
        self.hwm_accesses.clone()
    }

    fn log(&self, write: SuperIoWrite) {
        if let Ok(mut writes) = self.writes.lock() {
            writes.push(write);
        }
    }

    fn slot(&self, operation: &'static str) -> Result<SuperIoSlot, BusError> {
        self.slot.ok_or_else(|| {
            BusError::rejected(
                format!("replay superio {operation}"),
                "select_slot first",
                "no slot selected",
            )
        })
    }

    /// Whether a chip is in configuration mode: the unlock sequence was
    /// written and it is the one the chip on this slot answers to. A chip
    /// ignores a sequence that is not its own, so writing one changes nothing.
    fn chip_in_config_mode(&self) -> bool {
        let (Some(entered), Some(slot)) = (self.config_mode, self.slot) else { return false };
        match self.fixture.get(&superio_unlock_key(slot)) {
            None => true,
            Some(code) => code == unlock_code(entered),
        }
    }

    fn require_config_mode(&self, operation: &'static str) -> Result<SuperIoSlot, BusError> {
        let slot = self.slot(operation)?;
        if self.config_mode.is_none() {
            return Err(BusError::rejected(
                format!("replay superio {operation}"),
                "configuration mode (the chip ignores configuration registers outside it)",
                "not in configuration mode",
            ));
        }
        Ok(slot)
    }

    /// The driver only allows port access inside ranges it discovered.
    fn require_discovered_ranges(&self, port: u16) -> Result<(), BusError> {
        if self.ranges_discovered {
            return Ok(());
        }
        Err(BusError::Driver(DriverError::ArgumentDenied {
            function: "ioctl_pio_outb".into(),
            argument: Some(u64::from(port)),
        }))
    }

    fn recorded(&self, key: String) -> Result<u8, BusError> {
        let value = self.fixture.get(&key).ok_or_else(|| {
            BusError::rejected(
                "replay superio read",
                format!("a recorded value for `{key}`"),
                "no recording",
            )
        })?;
        narrow_recorded("replay superio read", "a value that fits one byte", &key, value)
    }
}

impl SuperIo for ReplaySuperIo {
    fn select_slot(&mut self, slot: SuperIoSlot) -> Result<(), BusError> {
        if self.chip_in_config_mode() {
            return Err(BusError::rejected(
                "replay superio select_slot",
                "configuration mode left before another slot is selected",
                "still in configuration mode",
            ));
        }
        // An unlock sequence no chip answered to leaves nothing behind.
        self.config_mode = None;
        self.slot = Some(slot);
        self.ranges_discovered = false;
        self.bank_select_armed = None;
        self.hwm_bank = 0;
        self.log(SuperIoWrite::SelectSlot(slot));
        Ok(())
    }

    fn enter_config_mode(&mut self, unlock: Unlock) -> Result<(), BusError> {
        self.bank_select_armed = None;
        self.slot("enter_config_mode")?;
        if self.chip_in_config_mode() {
            return Err(BusError::rejected(
                "replay superio enter_config_mode",
                "configuration mode not yet entered",
                "already in configuration mode",
            ));
        }
        self.config_mode = Some(unlock);
        self.log(SuperIoWrite::Enter(unlock));
        Ok(())
    }

    fn exit_config_mode(&mut self, unlock: Unlock) -> Result<(), BusError> {
        self.bank_select_armed = None;
        match self.config_mode {
            Some(entered) if entered == unlock => {
                self.config_mode = None;
                self.log(SuperIoWrite::Exit(unlock));
                Ok(())
            }
            Some(entered) => Err(BusError::rejected(
                "replay superio exit_config_mode",
                format!("the exit sequence of {entered:?}"),
                format!("the exit sequence of {unlock:?}"),
            )),
            None => Err(BusError::rejected(
                "replay superio exit_config_mode",
                "configuration mode to be active",
                "not in configuration mode",
            )),
        }
    }

    fn select_logical_device(&mut self, device: u8) -> Result<(), BusError> {
        self.bank_select_armed = None;
        self.require_config_mode("select_logical_device")?;
        self.logical_device = device;
        self.log(SuperIoWrite::LogicalDevice(device));
        Ok(())
    }

    fn config_read(&mut self, register: u8) -> Result<u8, BusError> {
        self.bank_select_armed = None;
        let slot = self.require_config_mode("config_read")?;
        if !self.chip_in_config_mode() {
            // No chip is listening: the data port floats high.
            return Ok(0xFF);
        }
        self.recorded(superio_config_key(slot, self.logical_device, register))
    }

    fn discover_io_ranges(&mut self) -> Result<(), BusError> {
        self.bank_select_armed = None;
        self.require_config_mode("discover_io_ranges")?;
        self.ranges_discovered = true;
        // The real driver selects every logical device while scanning.
        self.logical_device = 0xFF;
        self.log(SuperIoWrite::DiscoverRanges);
        Ok(())
    }

    fn hwm_set_index(&mut self, base: u16, index: u8) -> Result<(), BusError> {
        self.hwm_accesses.fetch_add(1, Ordering::Relaxed);
        self.bank_select_armed = None;
        self.slot("hwm_set_index")?;
        self.require_discovered_ranges(base.wrapping_add(5))?;
        self.hwm_index = index;
        self.bank_select_armed = (index == BANK_SELECT_INDEX).then_some(base);
        self.log(SuperIoWrite::HwmIndex { base, index });
        Ok(())
    }

    fn hwm_write_bank(&mut self, base: u16, bank: u8) -> Result<(), BusError> {
        self.hwm_accesses.fetch_add(1, Ordering::Relaxed);
        let armed = std::mem::take(&mut self.bank_select_armed);
        self.slot("hwm_write_bank")?;
        self.require_discovered_ranges(base.wrapping_add(6))?;
        if armed != Some(base) {
            return Err(BusError::rejected(
                "replay superio hwm_write_bank",
                format!("a write directly after selecting index 0x4e at base {base:#06x}"),
                format!(
                    "the data port written without that bank-select index (armed at {})",
                    armed.map_or_else(|| "no base".to_owned(), |armed| format!("{armed:#06x}"))
                ),
            ));
        }
        if !is_permitted_bank(bank) {
            return Err(BusError::rejected(
                "replay superio hwm_write_bank",
                "a bank number 0..=0x0f, or 0x80 for the high byte of 16-bit registers",
                format!("bank {bank:#x}"),
            ));
        }
        self.hwm_bank = bank;
        self.log(SuperIoWrite::HwmBank { base, bank });
        match self.faults.of(HwmAccess::WriteBank { bank }) {
            Some(HwmFault::Fail(error)) => Err(error),
            _ => Ok(()),
        }
    }

    fn hwm_read_index(&mut self, base: u16) -> Result<u8, BusError> {
        self.hwm_accesses.fetch_add(1, Ordering::Relaxed);
        self.bank_select_armed = None;
        self.slot("hwm_read_index")?;
        self.require_discovered_ranges(base.wrapping_add(5))?;
        let index = self.hwm_index;
        self.faults.read(HwmAccess::ReadIndex { index }, index)
    }

    fn hwm_read_data(&mut self, base: u16) -> Result<u8, BusError> {
        self.hwm_accesses.fetch_add(1, Ordering::Relaxed);
        self.bank_select_armed = None;
        let slot = self.slot("hwm_read_data")?;
        self.require_discovered_ranges(base.wrapping_add(6))?;
        let (bank, index) = (self.hwm_bank, self.hwm_index);
        let value = self.recorded(superio_hwm_key(slot, bank, index))?;
        self.faults.read(HwmAccess::ReadData { bank, index }, value)
    }

    /// Applies the write to the replayed registers, so a later read returns
    /// it, and logs it. Enforces what [`super::pawn::PawnSuperIo`] enforces:
    /// only permitted fan registers, only after the I/O ranges are known.
    /// It also refuses a register the recording does not hold, because a
    /// test that writes where it never read has a fixture that is wrong.
    #[cfg(feature = "fan-control")]
    fn hwm_write_fan_register(
        &mut self,
        base: u16,
        address: u16,
        value: u8,
    ) -> Result<(), BusError> {
        self.bank_select_armed = None;
        let slot = self.slot("hwm_write_fan_register")?;
        self.require_discovered_ranges(base.wrapping_add(6))?;
        if !is_permitted_fan_register(address) {
            return Err(BusError::rejected(
                "replay superio hwm_write_fan_register",
                "a fan-mode or manual-duty register of the NCT6776F or NCT6779D",
                format!("address {address:#06x}"),
            ));
        }
        let [bank, index] = address.to_be_bytes();
        let key = superio_hwm_key(slot, bank, index);
        if self.fixture.get(&key).is_none() {
            return Err(BusError::rejected(
                "replay superio hwm_write_fan_register",
                format!("a recorded value for `{key}` to overwrite"),
                "no recording",
            ));
        }
        let fault = self.faults.of(HwmAccess::WriteFan { address, value });
        if let Some(HwmFault::Fail(error)) = fault {
            return Err(error);
        }
        self.fixture.set(key, u64::from(value));
        // The real write ends by selecting the bank register (index 0x4E) and
        // writing bank 0 to it, so bank 0 is selected and the index port reads
        // back 0x4E.
        self.hwm_bank = 0;
        self.hwm_index = BANK_SELECT_INDEX;
        self.log(SuperIoWrite::HwmFanRegister { base, address, value });
        Ok(())
    }
}

/// Wraps a real [`SuperIo`] and records the registers it returns.
pub struct RecordingSuperIo<S> {
    inner: S,
    fixture: SharedFixture,
    slot: SuperIoSlot,
    /// The unlock sequence last written, to attribute a chip ID to it.
    unlock: Option<Unlock>,
    logical_device: u8,
    hwm_index: u8,
    hwm_bank: u8,
    bank_select_armed: bool,
}

impl<S: SuperIo> RecordingSuperIo<S> {
    /// Records into `fixture`.
    pub fn new(inner: S, fixture: SharedFixture) -> Self {
        Self {
            inner,
            fixture,
            slot: SuperIoSlot::Primary,
            unlock: None,
            logical_device: 0,
            hwm_index: 0,
            hwm_bank: 0,
            bank_select_armed: false,
        }
    }
}

impl<S: SuperIo> SuperIo for RecordingSuperIo<S> {
    fn select_slot(&mut self, slot: SuperIoSlot) -> Result<(), BusError> {
        self.inner.select_slot(slot)?;
        self.slot = slot;
        self.hwm_bank = 0;
        self.bank_select_armed = false;
        // Until a chip ID is read on this slot, nothing is known to answer.
        if let Ok(mut fixture) = self.fixture.lock() {
            let key = superio_unlock_key(slot);
            if fixture.get(&key).is_none() {
                fixture.set(key, 0);
            }
        }
        Ok(())
    }

    fn enter_config_mode(&mut self, unlock: Unlock) -> Result<(), BusError> {
        self.bank_select_armed = false;
        self.unlock = Some(unlock);
        self.inner.enter_config_mode(unlock)
    }

    fn exit_config_mode(&mut self, unlock: Unlock) -> Result<(), BusError> {
        self.bank_select_armed = false;
        self.unlock = None;
        self.inner.exit_config_mode(unlock)
    }

    fn select_logical_device(&mut self, device: u8) -> Result<(), BusError> {
        self.bank_select_armed = false;
        self.inner.select_logical_device(device)?;
        self.logical_device = device;
        Ok(())
    }

    fn config_read(&mut self, register: u8) -> Result<u8, BusError> {
        self.bank_select_armed = false;
        let value = self.inner.config_read(register)?;
        record(
            &self.fixture,
            superio_config_key(self.slot, self.logical_device, register),
            u64::from(value),
        );
        // A chip ID (register 0x20) other than "nothing there" tells which
        // unlock sequence the chip on this slot answers to.
        if let (0x20, Some(unlock), 0x01..=0xFE) = (register, self.unlock, value) {
            record(&self.fixture, superio_unlock_key(self.slot), unlock_code(unlock));
        }
        Ok(value)
    }

    fn discover_io_ranges(&mut self) -> Result<(), BusError> {
        self.bank_select_armed = false;
        self.inner.discover_io_ranges()?;
        // The driver selects every logical device while scanning.
        self.logical_device = 0xFF;
        Ok(())
    }

    fn hwm_set_index(&mut self, base: u16, index: u8) -> Result<(), BusError> {
        self.inner.hwm_set_index(base, index)?;
        self.hwm_index = index;
        self.bank_select_armed = index == BANK_SELECT_INDEX;
        Ok(())
    }

    fn hwm_write_bank(&mut self, base: u16, bank: u8) -> Result<(), BusError> {
        let armed = std::mem::take(&mut self.bank_select_armed);
        self.inner.hwm_write_bank(base, bank)?;
        if armed {
            self.hwm_bank = bank;
        }
        Ok(())
    }

    fn hwm_read_index(&mut self, base: u16) -> Result<u8, BusError> {
        self.bank_select_armed = false;
        self.inner.hwm_read_index(base)
    }

    fn hwm_read_data(&mut self, base: u16) -> Result<u8, BusError> {
        self.bank_select_armed = false;
        let value = self.inner.hwm_read_data(base)?;
        record(
            &self.fixture,
            superio_hwm_key(self.slot, self.hwm_bank, self.hwm_index),
            u64::from(value),
        );
        Ok(value)
    }
}

// ---------------------------------------------------------------------------
// SMBus
// ---------------------------------------------------------------------------

/// Whether `address` is an SPD EEPROM address, whose contents depend on the
/// selected page.
fn is_spd_address(address: u8) -> bool {
    (0x50..=0x57).contains(&address)
}

/// Fixture key of a byte read. `page` matters only for SPD addresses.
pub fn smbus_byte_key(address: u8, page: u8, command: u8) -> String {
    let page = if is_spd_address(address) { page } else { 0 };
    format!("smbus.byte.{address:#x}.{page}.{command:#x}")
}

/// Fixture key of a word read.
pub fn smbus_word_key(address: u8, command: u8) -> String {
    format!("smbus.word.{address:#x}.{command:#x}")
}

/// An SMBus replayed from a recording.
///
/// Addresses with no entry do not acknowledge, exactly like empty DIMM
/// slots. With the `spd-paging` feature the only write is the SPD page
/// select; without it there is no write.
#[derive(Debug)]
pub struct ReplaySmbus {
    fixture: Fixture,
    present: BTreeSet<u8>,
    page: u8,
    #[cfg(feature = "spd-paging")]
    page_select_acknowledged: bool,
    #[cfg(feature = "spd-paging")]
    page_selects: Arc<Mutex<Vec<u8>>>,
}

impl ReplaySmbus {
    /// Replays `fixture`.
    pub fn new(fixture: Fixture) -> Self {
        let present = fixture
            .entries()
            .filter_map(|(key, _)| {
                let rest =
                    key.strip_prefix("smbus.byte.").or_else(|| key.strip_prefix("smbus.word."))?;
                let address = rest.split('.').next()?.strip_prefix("0x")?;
                u8::from_str_radix(address, 16).ok()
            })
            .collect();
        Self {
            fixture,
            present,
            page: 0,
            #[cfg(feature = "spd-paging")]
            page_select_acknowledged: true,
            #[cfg(feature = "spd-paging")]
            page_selects: Arc::default(),
        }
    }

    /// Makes the page-select addresses not acknowledge, as some controllers
    /// and modules behave. The page still changes.
    #[cfg(feature = "spd-paging")]
    pub fn without_page_select_acknowledge(mut self) -> Self {
        self.page_select_acknowledged = false;
        self
    }

    /// Handle to the page numbers selected so far, in order.
    #[cfg(feature = "spd-paging")]
    pub fn page_select_log(&self) -> Arc<Mutex<Vec<u8>>> {
        self.page_selects.clone()
    }

    fn no_device(address: u8) -> BusError {
        BusError::Driver(DriverError::NoSuchDevice {
            function: format!("replay smbus {address:#04x}"),
        })
    }

    fn recorded(&self, address: u8, key: String) -> Result<u64, BusError> {
        if !self.present.contains(&address) {
            return Err(Self::no_device(address));
        }
        self.fixture.get(&key).ok_or_else(|| {
            BusError::rejected(
                "replay smbus read",
                format!("a recorded value for `{key}`"),
                "no recording",
            )
        })
    }
}

impl Smbus for ReplaySmbus {
    fn read_byte_data(&mut self, address: u8, command: u8) -> Result<u8, BusError> {
        let key = smbus_byte_key(address, self.page, command);
        let value = self.recorded(address, key.clone())?;
        narrow_recorded("replay smbus read", "a value that fits one byte", &key, value)
    }

    fn read_word_data(&mut self, address: u8, command: u8) -> Result<u16, BusError> {
        let key = smbus_word_key(address, command);
        let value = self.recorded(address, key.clone())?;
        narrow_recorded("replay smbus read", "a value that fits one word", &key, value)
    }

    #[cfg(feature = "spd-paging")]
    fn select_spd_page(&mut self, page: u8) -> Result<(), BusError> {
        let target =
            SPD_PAGE_SELECT_ADDRESSES.get(usize::from(page)).copied().ok_or_else(|| {
                BusError::rejected(
                    "replay smbus write",
                    "an SPD page select (page 0 or 1, target 0x36 or 0x37)",
                    format!("page {page}"),
                )
            })?;
        if let Ok(mut selects) = self.page_selects.lock() {
            selects.push(page);
        }
        self.page = page;
        if self.page_select_acknowledged { Ok(()) } else { Err(Self::no_device(target)) }
    }
}

/// Wraps a real [`Smbus`] and records the values it returns. Addresses that
/// do not acknowledge are not recorded, so a replay reproduces them as empty.
pub struct RecordingSmbus<B> {
    inner: B,
    fixture: SharedFixture,
    page: u8,
}

impl<B: Smbus> RecordingSmbus<B> {
    /// Records into `fixture`.
    pub fn new(inner: B, fixture: SharedFixture) -> Self {
        Self { inner, fixture, page: 0 }
    }
}

impl<B: Smbus> Smbus for RecordingSmbus<B> {
    fn read_byte_data(&mut self, address: u8, command: u8) -> Result<u8, BusError> {
        let value = self.inner.read_byte_data(address, command)?;
        record(&self.fixture, smbus_byte_key(address, self.page, command), u64::from(value));
        Ok(value)
    }

    fn read_word_data(&mut self, address: u8, command: u8) -> Result<u16, BusError> {
        let value = self.inner.read_word_data(address, command)?;
        record(&self.fixture, smbus_word_key(address, command), u64::from(value));
        Ok(value)
    }

    #[cfg(feature = "spd-paging")]
    fn select_spd_page(&mut self, page: u8) -> Result<(), BusError> {
        let outcome = self.inner.select_spd_page(page);
        // A page select that was not acknowledged may still have switched the
        // page; the recording follows what was asked for, as the reads after
        // it do.
        if outcome.is_ok() || outcome.as_ref().is_err_and(BusError::is_no_device) {
            self.page = page;
        }
        outcome
    }
}

// ---------------------------------------------------------------------------
// PCH thermal
// ---------------------------------------------------------------------------

/// Serves scripted raw readings of the chipset temperature register, in
/// order; the last reply repeats. Read only, like the real module: there is
/// nothing to write.
pub struct ReplayPchThermal {
    route: PchRoute,
    replies: VecDeque<Result<u32, BusError>>,
}

impl ReplayPchThermal {
    /// A register that reads each of `raws` in turn, then the last one forever.
    pub fn new(route: PchRoute, raws: &[u32]) -> Self {
        Self::from_replies(route, raws.iter().map(|&raw| Ok(raw)).collect())
    }

    /// A register whose reads give `replies` in turn, the last one forever.
    pub fn from_replies(route: PchRoute, replies: Vec<Result<u32, BusError>>) -> Self {
        Self { route, replies: replies.into() }
    }
}

impl PchThermal for ReplayPchThermal {
    fn read_raw(&mut self) -> Result<PchReading, BusError> {
        let reply = if self.replies.len() > 1 {
            self.replies.pop_front()
        } else {
            self.replies.front().cloned()
        };
        let raw = reply.ok_or_else(|| {
            BusError::rejected("replay pch thermal", "a scripted reading", "an empty script")
        })??;
        Ok(PchReading { raw, route: self.route })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CPU0: LogicalCpu = LogicalCpu { group: 0, index: 0 };
    const CPU1: LogicalCpu = LogicalCpu { group: 0, index: 2 };

    /// What a replayed MSR read returns for a register nothing recorded.
    fn unrecorded_msr(cpu: LogicalCpu, register: u32) -> BusError {
        BusError::rejected(
            "replay msr",
            format!("a recorded value for `{}`", msr_key(cpu, register)),
            "no recording",
        )
    }

    /// What a replayed Super I/O call returns when the chip is in the wrong
    /// configuration-mode state.
    fn superio_rejection(operation: &str, expected: &str, received: &str) -> BusError {
        BusError::rejected(format!("replay superio {operation}"), expected, received)
    }

    // -- MSR ---------------------------------------------------------------

    #[test]
    fn a_fault_hook_replaces_a_read_and_fails_a_bank_write_that_has_landed() {
        let mut fixture = Fixture::new();
        fixture.set(superio_hwm_key(SuperIoSlot::Primary, 1, 2), 0x45);
        let refused = BusError::rejected("test", "a bank write", "an injected failure");
        let error = refused.clone();
        let mut wrong = Some(HwmFault::Read(0xFF));
        let mut io = ReplaySuperIo::new(fixture).with_fault(move |access| match access {
            HwmAccess::WriteBank { .. } => Some(HwmFault::Fail(error.clone())),
            HwmAccess::ReadData { .. } => wrong.take(),
            _ => None,
        });
        let log = io.write_log();
        io.select_slot(SuperIoSlot::Primary).unwrap();
        io.enter_config_mode(Unlock::WinbondNuvoton).unwrap();
        io.discover_io_ranges().unwrap();
        io.exit_config_mode(Unlock::WinbondNuvoton).unwrap();
        io.hwm_set_index(0x290, BANK_SELECT_INDEX).unwrap();
        assert_eq!(io.hwm_write_bank(0x290, 1), Err(refused));
        assert!(log.lock().unwrap().contains(&SuperIoWrite::HwmBank { base: 0x290, bank: 1 }));
        io.hwm_set_index(0x290, 2).unwrap();
        assert_eq!(io.hwm_read_data(0x290), Ok(0xFF), "the hook's value");
        assert_eq!(io.hwm_read_data(0x290), Ok(0x45), "the recorded value");
        assert_eq!(io.hwm_read_index(0x290), Ok(2));
    }

    #[test]
    fn msr_replay_serves_the_recorded_value_per_processor() {
        let mut replay = ReplayMsr::new();
        replay.set(CPU0, 0x19C, 0x8830_0000).set(CPU1, 0x19C, 0x8828_0000);
        assert_eq!(replay.read(CPU0, 0x19C), Ok(0x8830_0000));
        assert_eq!(replay.read(CPU1, 0x19C), Ok(0x8828_0000));
        assert_eq!(replay.read(CPU0, 0x19C), Ok(0x8830_0000), "a single value is sticky");
    }

    #[test]
    fn an_unrecorded_msr_is_an_error_naming_the_key() {
        let mut replay = ReplayMsr::new();
        let error = replay.read(CPU1, 0x611).unwrap_err();
        assert_eq!(
            error.to_string(),
            "(replay msr): expected a recorded value for `msr.0.2.0x611` | received: no recording"
        );
    }

    #[test]
    fn a_msr_sequence_steps_then_repeats_the_last_value() {
        let mut replay = ReplayMsr::new();
        replay.set_sequence(CPU0, 0x611, &[10, 20, 30]);
        let seen: Vec<_> = (0..5).map(|_| replay.read(CPU0, 0x611).unwrap()).collect();
        assert_eq!(seen, [10, 20, 30, 30, 30]);
    }

    #[test]
    fn a_removed_msr_is_unreadable_again() {
        let mut replay = ReplayMsr::new();
        replay.set(CPU0, 0x19C, 1).set(CPU1, 0x19C, 2);
        replay.remove(CPU0, 0x19C);
        assert_eq!(replay.read(CPU0, 0x19C), Err(unrecorded_msr(CPU0, 0x19C)));
        assert_eq!(replay.read(CPU1, 0x19C), Ok(2));
    }

    #[test]
    fn the_msr_read_log_survives_moving_the_replay() {
        let mut replay = ReplayMsr::new();
        replay.set(CPU0, 0x606, 0xE0E);
        let log = replay.read_log();
        let mut boxed: Box<dyn Msr> = Box::new(replay);
        boxed.read(CPU0, 0x606).unwrap();
        assert_eq!(*log.lock().unwrap(), [(CPU0, 0x606)]);
    }

    #[test]
    fn msr_recording_replays_identically() {
        let mut source = ReplayMsr::new();
        source.set(CPU0, 0x1A2, 0x0064_0000).set(CPU1, 0x1A2, 0x0064_0000);
        let fixture: SharedFixture = Arc::default();
        let mut recorder = RecordingMsr::new(source, fixture.clone());
        recorder.read(CPU0, 0x1A2).unwrap();
        recorder.read(CPU1, 0x1A2).unwrap();
        // A failed read records nothing.
        assert_eq!(recorder.read(CPU0, 0x10), Err(unrecorded_msr(CPU0, 0x10)));

        let recorded = fixture.lock().unwrap().clone();
        assert_eq!(recorded.len(), 2);
        let mut replay = ReplayMsr::from_fixture(&recorded);
        assert_eq!(replay.read(CPU1, 0x1A2), Ok(0x0064_0000));
        assert_eq!(replay.read(CPU0, 0x10), Err(unrecorded_msr(CPU0, 0x10)));
    }

    #[test]
    fn a_recorded_batch_stores_each_value_it_read_and_nothing_it_did_not() {
        let mut source = ReplayMsr::new();
        source.set(CPU0, 0x1B1, 5).set(CPU1, 0x19C, 6);
        let fixture: SharedFixture = Arc::default();
        let mut recorder = RecordingMsr::new(source, fixture.clone());
        let mut out = vec![Ok(99)];
        recorder.read_many(&[(CPU0, 0x1B1), (CPU0, 0x10), (CPU1, 0x19C)], &mut out);
        assert_eq!(out.len(), 4, "(batch results): expected the old entry and three more");
        assert_eq!(out[0], Ok(99));
        assert_eq!(out[1], Ok(5));
        assert_eq!(
            out[2],
            Err(unrecorded_msr(CPU0, 0x10)),
            "(result 2): expected the unrecorded register to fail"
        );
        assert_eq!(out[3], Ok(6));
        let recorded = fixture.lock().unwrap().clone();
        assert_eq!(
            recorded.len(),
            2,
            "(recorded entries): expected only the two reads that worked"
        );
        let mut replay = ReplayMsr::from_fixture(&recorded);
        assert_eq!(replay.read(CPU0, 0x1B1), Ok(5));
        assert_eq!(replay.read(CPU1, 0x19C), Ok(6));
    }

    // -- SMN ---------------------------------------------------------------

    #[test]
    fn smn_replay_round_trips_through_a_fixture() {
        let mut source = ReplaySmn::new();
        source.set(0x0005_9800, 0x1234_5678);
        let fixture: SharedFixture = Arc::default();
        let mut recorder = RecordingSmn::new(source, fixture.clone());
        assert_eq!(recorder.read(0x0005_9800), Ok(0x1234_5678));
        let mut replay = ReplaySmn::from_fixture(&fixture.lock().unwrap());
        assert_eq!(replay.read(0x0005_9800), Ok(0x1234_5678));
        let error = replay.read(0x0005_9804).unwrap_err();
        assert!(error.to_string().contains("smn.0x59804"), "{error}");
    }

    #[test]
    fn smn_sequence_steps_then_repeats() {
        let mut replay = ReplaySmn::new();
        replay.set_sequence(0x10, &[1, 2]);
        let seen: Vec<_> = (0..3).map(|_| replay.read(0x10).unwrap()).collect();
        assert_eq!(seen, [1, 2, 2]);
    }

    // -- Super I/O ---------------------------------------------------------

    /// A tiny chip: ID in the global registers, a hardware monitor in
    /// logical device 0x0B with base 0x0290, two banks of monitor registers.
    fn chip_fixture() -> Fixture {
        let mut fixture = Fixture::new();
        let primary = SuperIoSlot::Primary;
        fixture.set(superio_unlock_key(primary), unlock_code(Unlock::WinbondNuvoton));
        fixture.set(superio_config_key(primary, 0, 0x20), 0xC5);
        fixture.set(superio_config_key(primary, 0, 0x21), 0x60);
        fixture.set(superio_config_key(primary, 0x0B, 0x60), 0x02);
        fixture.set(superio_config_key(primary, 0x0B, 0x61), 0x90);
        fixture.set(superio_hwm_key(primary, 0, 0x73), 0x2B);
        fixture.set(superio_hwm_key(primary, 1, 0x73), 0x37);
        fixture
    }

    fn unlocked_replay() -> ReplaySuperIo {
        let mut chip = ReplaySuperIo::new(chip_fixture());
        chip.select_slot(SuperIoSlot::Primary).unwrap();
        chip.enter_config_mode(Unlock::WinbondNuvoton).unwrap();
        chip
    }

    #[test]
    fn config_registers_are_readable_only_in_config_mode() {
        let mut chip = ReplaySuperIo::new(chip_fixture());
        chip.select_slot(SuperIoSlot::Primary).unwrap();
        let error = chip.config_read(0x20).unwrap_err();
        assert!(error.to_string().contains("not in configuration mode"), "{error}");
        chip.enter_config_mode(Unlock::WinbondNuvoton).unwrap();
        assert_eq!(chip.config_read(0x20), Ok(0xC5));
        assert_eq!(chip.config_read_word(0x20), Ok(0xC560));
    }

    #[test]
    fn logical_device_registers_follow_the_selected_device() {
        let mut chip = unlocked_replay();
        chip.select_logical_device(0x0B).unwrap();
        assert_eq!(chip.config_read_word(0x60), Ok(0x0290));
        chip.select_logical_device(0x04).unwrap();
        assert_eq!(
            chip.config_read(0x60),
            Err(BusError::rejected(
                "replay superio read",
                format!(
                    "a recorded value for `{}`",
                    superio_config_key(SuperIoSlot::Primary, 0x04, 0x60)
                ),
                "no recording"
            )),
            "(config register of device 4): expected no recording"
        );
    }

    #[test]
    fn discovery_and_monitor_reads_follow_the_protocol() {
        let mut chip = unlocked_replay();
        // The driver refuses the monitor ports before it discovered them.
        let denied = chip.hwm_set_index(0x0290, 0x73).unwrap_err();
        assert!(matches!(denied, BusError::Driver(DriverError::ArgumentDenied { .. })), "{denied}");

        chip.discover_io_ranges().unwrap();
        chip.exit_config_mode(Unlock::WinbondNuvoton).unwrap();
        chip.hwm_set_index(0x0290, 0x73).unwrap();
        assert_eq!(chip.hwm_read_index(0x0290), Ok(0x73));
        assert_eq!(chip.hwm_read_data(0x0290), Ok(0x2B));
    }

    #[test]
    fn the_bank_write_selects_the_bank_for_following_reads() {
        let mut chip = unlocked_replay();
        chip.discover_io_ranges().unwrap();
        chip.exit_config_mode(Unlock::WinbondNuvoton).unwrap();
        chip.hwm_set_index(0x0290, 0x4E).unwrap();
        chip.hwm_write_bank(0x0290, 1).unwrap();
        chip.hwm_set_index(0x0290, 0x73).unwrap();
        assert_eq!(chip.hwm_read_data(0x0290), Ok(0x37));
        chip.hwm_set_index(0x0290, 0x4E).unwrap();
        chip.hwm_write_bank(0x0290, 0).unwrap();
        chip.hwm_set_index(0x0290, 0x73).unwrap();
        assert_eq!(chip.hwm_read_data(0x0290), Ok(0x2B));
    }

    #[test]
    fn the_replay_accepts_the_high_byte_bank_and_refuses_other_values() {
        let mut chip = unlocked_replay();
        chip.discover_io_ranges().unwrap();
        for refused in [0x10, 0x81, 0xFF] {
            chip.hwm_set_index(0x0290, 0x4E).unwrap();
            let error = chip.hwm_write_bank(0x0290, refused).unwrap_err();
            assert!(error.to_string().contains(&format!("bank {refused:#x}")), "{error}");
        }
        chip.hwm_set_index(0x0290, 0x4E).unwrap();
        chip.hwm_write_bank(0x0290, 0x80).unwrap();
        assert_eq!(
            chip.write_log().lock().unwrap().last(),
            Some(&SuperIoWrite::HwmBank { base: 0x0290, bank: 0x80 })
        );
    }

    #[test]
    fn a_data_port_write_without_the_bank_index_is_rejected() {
        let mut chip = unlocked_replay();
        chip.discover_io_ranges().unwrap();
        chip.hwm_set_index(0x0290, 0x73).unwrap();
        let error = chip.hwm_write_bank(0x0290, 1).unwrap_err();
        assert!(matches!(error, BusError::Rejected { .. }), "{error}");
        // The rejected write changed nothing.
        assert_eq!(chip.hwm_read_data(0x0290), Ok(0x2B));
    }

    #[test]
    fn a_bank_write_at_another_base_than_the_bank_index_is_rejected() {
        let mut chip = unlocked_replay();
        chip.discover_io_ranges().unwrap();
        chip.hwm_set_index(0x0290, 0x4E).unwrap();
        let error = chip.hwm_write_bank(0x0A20, 1).unwrap_err();
        assert!(
            matches!(error, BusError::Rejected { .. })
                && error.to_string().contains("at base 0x0a20")
                && error.to_string().contains("armed at 0x0290"),
            "(replay bank write at another base): expected a rejection naming both bases | \
             received: {error}"
        );
        // The rejected write disarms the index, as on the real bus: the
        // matching write right after it is refused too.
        assert_eq!(
            chip.hwm_write_bank(0x0290, 1),
            Err(superio_rejection(
                "hwm_write_bank",
                "a write directly after selecting index 0x4e at base 0x0290",
                "the data port written without that bank-select index (armed at no base)"
            )),
            "(bank write after the rejected one): expected the index to be consumed"
        );
        assert!(
            chip.write_log()
                .lock()
                .unwrap()
                .iter()
                .all(|write| !matches!(write, SuperIoWrite::HwmBank { .. })),
            "a rejected bank write is never logged"
        );
    }

    #[test]
    fn config_mode_must_be_left_before_another_slot_and_with_the_matching_sequence() {
        let mut chip = unlocked_replay();
        assert_eq!(
            chip.select_slot(SuperIoSlot::Secondary),
            Err(superio_rejection(
                "select_slot",
                "configuration mode left before another slot is selected",
                "still in configuration mode"
            )),
            "(slot change inside configuration mode)"
        );
        assert_eq!(
            chip.enter_config_mode(Unlock::WinbondNuvoton),
            Err(superio_rejection(
                "enter_config_mode",
                "configuration mode not yet entered",
                "already in configuration mode"
            )),
            "(double enter)"
        );
        assert_eq!(
            chip.exit_config_mode(Unlock::Ite),
            Err(superio_rejection(
                "exit_config_mode",
                "the exit sequence of WinbondNuvoton",
                "the exit sequence of Ite"
            )),
            "(wrong exit sequence)"
        );
        chip.exit_config_mode(Unlock::WinbondNuvoton).unwrap();
        assert_eq!(
            chip.exit_config_mode(Unlock::WinbondNuvoton),
            Err(superio_rejection(
                "exit_config_mode",
                "configuration mode to be active",
                "not in configuration mode"
            )),
            "(double exit)"
        );
        chip.select_slot(SuperIoSlot::Secondary).unwrap();
    }

    #[test]
    fn selecting_a_slot_forgets_the_discovered_ranges() {
        let mut chip = unlocked_replay();
        chip.discover_io_ranges().unwrap();
        chip.exit_config_mode(Unlock::WinbondNuvoton).unwrap();
        chip.select_slot(SuperIoSlot::Secondary).unwrap();
        assert_eq!(
            chip.hwm_read_data(0x0290),
            Err(BusError::Driver(DriverError::ArgumentDenied {
                function: "ioctl_pio_outb".into(),
                argument: Some(0x0296),
            })),
            "(monitor read after selecting another slot): expected the ranges to be forgotten"
        );
    }

    #[test]
    fn every_accepted_write_is_logged_in_order() {
        let mut chip = ReplaySuperIo::new(chip_fixture());
        let log = chip.write_log();
        chip.select_slot(SuperIoSlot::Primary).unwrap();
        chip.enter_config_mode(Unlock::WinbondNuvoton).unwrap();
        chip.select_logical_device(0x0B).unwrap();
        chip.discover_io_ranges().unwrap();
        chip.exit_config_mode(Unlock::WinbondNuvoton).unwrap();
        chip.hwm_set_index(0x0290, 0x4E).unwrap();
        chip.hwm_write_bank(0x0290, 0).unwrap();
        assert_eq!(
            *log.lock().unwrap(),
            [
                SuperIoWrite::SelectSlot(SuperIoSlot::Primary),
                SuperIoWrite::Enter(Unlock::WinbondNuvoton),
                SuperIoWrite::LogicalDevice(0x0B),
                SuperIoWrite::DiscoverRanges,
                SuperIoWrite::Exit(Unlock::WinbondNuvoton),
                SuperIoWrite::HwmIndex { base: 0x0290, index: 0x4E },
                SuperIoWrite::HwmBank { base: 0x0290, bank: 0 },
            ]
        );
    }

    #[test]
    fn global_registers_ignore_the_logical_device_in_the_key() {
        let primary = SuperIoSlot::Primary;
        assert_eq!(superio_config_key(primary, 0x0B, 0x20), superio_config_key(primary, 0, 0x20));
        assert_ne!(superio_config_key(primary, 0x0B, 0x60), superio_config_key(primary, 4, 0x60));
    }

    #[test]
    fn super_io_recording_replays_identically() {
        let fixture: SharedFixture = Arc::default();
        let mut recorder =
            RecordingSuperIo::new(ReplaySuperIo::new(chip_fixture()), fixture.clone());
        recorder.select_slot(SuperIoSlot::Primary).unwrap();
        recorder.enter_config_mode(Unlock::WinbondNuvoton).unwrap();
        recorder.config_read_word(0x20).unwrap();
        recorder.select_logical_device(0x0B).unwrap();
        recorder.config_read_word(0x60).unwrap();
        recorder.discover_io_ranges().unwrap();
        recorder.exit_config_mode(Unlock::WinbondNuvoton).unwrap();
        recorder.hwm_set_index(0x0290, 0x73).unwrap();
        recorder.hwm_read_data(0x0290).unwrap();
        recorder.hwm_set_index(0x0290, 0x4E).unwrap();
        recorder.hwm_write_bank(0x0290, 1).unwrap();
        recorder.hwm_set_index(0x0290, 0x73).unwrap();
        recorder.hwm_read_data(0x0290).unwrap();

        assert_eq!(*fixture.lock().unwrap(), chip_fixture());
    }

    #[test]
    fn a_chip_ignores_an_unlock_sequence_that_is_not_its_own() {
        let mut chip = ReplaySuperIo::new(chip_fixture());
        chip.select_slot(SuperIoSlot::Primary).unwrap();
        // The chip on this slot answers to the Winbond sequence only.
        chip.enter_config_mode(Unlock::Ite).unwrap();
        assert_eq!(chip.config_read(0x20), Ok(0xFF), "nothing listens: the data port floats high");
        // It never entered configuration mode, so another slot can be selected
        // without a leave sequence.
        chip.select_slot(SuperIoSlot::Secondary).unwrap();
    }

    #[test]
    fn recording_attributes_the_chip_id_to_the_sequence_that_got_an_answer() {
        let mut upstream = chip_fixture();
        upstream.set(superio_unlock_key(SuperIoSlot::Secondary), 0);
        upstream.set(superio_config_key(SuperIoSlot::Secondary, 0, 0x20), 0xFF);
        let recorded: SharedFixture = Arc::default();
        let mut recorder = RecordingSuperIo::new(ReplaySuperIo::new(upstream), recorded.clone());

        recorder.select_slot(SuperIoSlot::Secondary).unwrap();
        recorder.enter_config_mode(Unlock::WinbondNuvoton).unwrap();
        assert_eq!(recorder.config_read(0x20), Ok(0xFF));
        recorder.exit_config_mode(Unlock::WinbondNuvoton).unwrap();

        recorder.select_slot(SuperIoSlot::Primary).unwrap();
        recorder.enter_config_mode(Unlock::WinbondNuvoton).unwrap();
        assert_eq!(recorder.config_read(0x20), Ok(0xC5));
        recorder.exit_config_mode(Unlock::WinbondNuvoton).unwrap();

        let recorded = recorded.lock().unwrap();
        assert_eq!(
            recorded.get(&superio_unlock_key(SuperIoSlot::Secondary)),
            Some(0),
            "an empty slot is recorded as unanswered"
        );
        assert_eq!(
            recorded.get(&superio_unlock_key(SuperIoSlot::Primary)),
            Some(unlock_code(Unlock::WinbondNuvoton))
        );
    }

    #[test]
    fn recording_an_ite_chip_attributes_it_to_the_ite_sequence() {
        let mut upstream = Fixture::new();
        upstream.set(superio_unlock_key(SuperIoSlot::Primary), unlock_code(Unlock::Ite));
        upstream.set(superio_config_key(SuperIoSlot::Primary, 0, 0x20), 0x86);
        let recorded: SharedFixture = Arc::default();
        let mut recorder = RecordingSuperIo::new(ReplaySuperIo::new(upstream), recorded.clone());
        recorder.select_slot(SuperIoSlot::Primary).unwrap();
        recorder.enter_config_mode(Unlock::Ite).unwrap();
        assert_eq!(recorder.config_read(0x20), Ok(0x86));
        recorder.exit_config_mode(Unlock::Ite).unwrap();
        assert_eq!(
            recorded.lock().unwrap().get(&superio_unlock_key(SuperIoSlot::Primary)),
            Some(unlock_code(Unlock::Ite))
        );
    }

    // -- Fan register writes -----------------------------------------------

    #[cfg(feature = "fan-control")]
    mod fan_writes {
        use super::*;

        const BASE: u16 = 0x0A20;

        /// A replay with the I/O range discovered and the fan-mode and
        /// manual-duty registers of output 1 and the output-type register
        /// recorded.
        fn monitor() -> ReplaySuperIo {
            let mut fixture = Fixture::new();
            for (bank, index, value) in [(1, 0x02, 0x50), (1, 0x09, 0x33), (0, 0x04, 0x01)] {
                fixture.set(superio_hwm_key(SuperIoSlot::Primary, bank, index), value);
            }
            let mut io = ReplaySuperIo::new(fixture);
            io.select_slot(SuperIoSlot::Primary).unwrap();
            io.enter_config_mode(Unlock::WinbondNuvoton).unwrap();
            io.discover_io_ranges().unwrap();
            io.exit_config_mode(Unlock::WinbondNuvoton).unwrap();
            io
        }

        fn read(io: &mut ReplaySuperIo, bank: u8, index: u8) -> u8 {
            io.hwm_set_index(BASE, 0x4E).unwrap();
            io.hwm_write_bank(BASE, bank).unwrap();
            io.hwm_set_index(BASE, index).unwrap();
            io.hwm_read_data(BASE).unwrap()
        }

        #[test]
        fn a_permitted_write_changes_what_a_later_read_returns_and_is_logged() {
            let mut io = monitor();
            let log = io.write_log();
            let before = log.lock().unwrap().len();
            io.hwm_write_fan_register(BASE, 0x0109, 0x80).unwrap();
            assert_eq!(read(&mut io, 1, 0x09), 0x80);
            assert_eq!(read(&mut io, 1, 0x02), 0x50, "other registers are untouched");
            assert_eq!(
                log.lock().unwrap()[before],
                SuperIoWrite::HwmFanRegister { base: BASE, address: 0x0109, value: 0x80 }
            );
        }

        /// The real write ends with the bank register selected on the index
        /// port and bank 0 written, so the port reads back 0x4E. The replay
        /// kept whatever index came before.
        #[test]
        fn a_write_leaves_the_bank_register_on_the_index_port() {
            let mut io = monitor();
            io.hwm_set_index(BASE, 0x20).unwrap();
            io.hwm_write_fan_register(BASE, 0x0109, 0x80).unwrap();
            assert_eq!(
                io.hwm_read_index(BASE),
                Ok(0x4E),
                "(index port after a fan register write): expected the bank-select index"
            );
        }

        #[test]
        fn a_write_to_a_register_outside_the_allow_list_is_refused_and_changes_nothing() {
            let mut io = monitor();
            let error = io.hwm_write_fan_register(BASE, 0x0004, 0x00).unwrap_err();
            assert_eq!(
                error.to_string(),
                "(replay superio hwm_write_fan_register): expected a fan-mode or manual-duty register of the NCT6776F or NCT6779D | received: address 0x0004"
            );
            assert_eq!(read(&mut io, 0, 0x04), 0x01);
        }

        #[test]
        fn a_write_to_a_register_the_recording_lacks_is_refused() {
            let mut io = monitor();
            let error = io.hwm_write_fan_register(BASE, 0x0209, 0x10).unwrap_err();
            assert!(error.to_string().contains("superio.primary.hwm.0x2.0x9"), "{error}");
        }

        #[test]
        fn a_write_before_the_io_range_is_discovered_is_denied_like_the_driver_does() {
            let mut fixture = Fixture::new();
            fixture.set(superio_hwm_key(SuperIoSlot::Primary, 1, 0x09), 0x33);
            let mut io = ReplaySuperIo::new(fixture);
            io.select_slot(SuperIoSlot::Primary).unwrap();
            let error = io.hwm_write_fan_register(BASE, 0x0109, 0x80).unwrap_err();
            assert!(
                matches!(error, BusError::Driver(DriverError::ArgumentDenied { .. })),
                "{error}"
            );
        }

        #[test]
        fn a_write_leaves_bank_zero_selected() {
            let mut io = monitor();
            io.hwm_write_fan_register(BASE, 0x0109, 0x80).unwrap();
            io.hwm_set_index(BASE, 0x04).unwrap();
            assert_eq!(io.hwm_read_data(BASE), Ok(0x01), "bank 0 register 0x04, not bank 1");
        }

        #[test]
        fn a_recorder_refuses_to_forward_a_write() {
            let recorded: SharedFixture = Arc::default();
            let mut recorder = RecordingSuperIo::new(monitor(), recorded);
            let error = recorder.hwm_write_fan_register(BASE, 0x0109, 0x80).unwrap_err();
            assert_eq!(
                error.to_string(),
                "(hwm_write_fan_register): expected a bus implementation that supports fan control | received: a write to 0x0109 on a bus that does not"
            );
        }
    }

    // -- SMBus -------------------------------------------------------------

    fn dimm_fixture() -> Fixture {
        let mut fixture = Fixture::new();
        fixture.set(smbus_byte_key(0x50, 0, 2), 0x0C);
        fixture.set(smbus_byte_key(0x50, 0, 0), 0x23);
        fixture.set(smbus_byte_key(0x50, 1, 0), 0x99);
        fixture.set(smbus_word_key(0x18, 5), 0x0161);
        fixture
    }

    /// Regression: the replay cut a recorded value to the width of the read
    /// (`as u8`, `as u16`) where the real bus refuses it.
    #[test]
    fn a_recorded_smbus_value_wider_than_its_read_is_rejected() {
        let mut fixture = Fixture::new();
        fixture.set(smbus_byte_key(0x50, 0, 1), 0x1FF);
        fixture.set(smbus_byte_key(0x50, 0, 2), 0xFF);
        fixture.set(smbus_word_key(0x18, 5), 0x1_0161);
        fixture.set(smbus_word_key(0x18, 6), 0xFFFF);
        let mut bus = ReplaySmbus::new(fixture);
        assert_eq!(
            bus.read_byte_data(0x50, 1).unwrap_err().to_string(),
            "(replay smbus read): expected a value that fits one byte | received: 0x1ff \
             recorded for `smbus.byte.0x50.0.0x1`"
        );
        assert_eq!(bus.read_byte_data(0x50, 2), Ok(0xFF));
        assert_eq!(
            bus.read_word_data(0x18, 5).unwrap_err().to_string(),
            "(replay smbus read): expected a value that fits one word | received: 0x10161 \
             recorded for `smbus.word.0x18.0x5`"
        );
        assert_eq!(bus.read_word_data(0x18, 6), Ok(0xFFFF));
    }

    /// Regression: `ReplaySuperIo::recorded` cut a recorded value to a byte.
    #[test]
    fn a_recorded_super_io_value_wider_than_a_byte_is_rejected() {
        let slot = SuperIoSlot::Primary;
        let mut fixture = Fixture::new();
        fixture.set(superio_config_key(slot, 0, 0x20), 0x186);
        fixture.set(superio_config_key(slot, 0, 0x21), 0xFF);
        fixture.set(superio_hwm_key(slot, 0, 0x29), 0x100);
        let mut io = ReplaySuperIo::new(fixture);
        io.select_slot(slot).unwrap();
        io.enter_config_mode(Unlock::Ite).unwrap();
        assert_eq!(
            io.config_read(0x20).unwrap_err().to_string(),
            "(replay superio read): expected a value that fits one byte | received: 0x186 \
             recorded for `superio.primary.cfg.g.0x20`"
        );
        assert_eq!(io.config_read(0x21), Ok(0xFF));
        io.discover_io_ranges().unwrap();
        io.exit_config_mode(Unlock::Ite).unwrap();
        io.hwm_set_index(0x0290, 0x29).unwrap();
        let error = io.hwm_read_data(0x0290).unwrap_err();
        assert!(
            error.to_string().contains("received: 0x100 recorded for"),
            "(hwm read of 0x100): expected the wide value refused | received: {error}"
        );
    }

    #[test]
    fn absent_smbus_addresses_do_not_acknowledge() {
        let mut bus = ReplaySmbus::new(dimm_fixture());
        assert!(bus.read_byte_data(0x51, 0).unwrap_err().is_no_device());
        assert_eq!(bus.read_byte_data(0x50, 2), Ok(0x0C));
        assert_eq!(bus.read_word_data(0x18, 5), Ok(0x0161));
    }

    #[test]
    fn a_missing_command_on_a_present_device_is_a_rejection_not_a_nak() {
        let mut bus = ReplaySmbus::new(dimm_fixture());
        let error = bus.read_byte_data(0x50, 0x77).unwrap_err();
        assert!(matches!(error, BusError::Rejected { .. }), "{error}");
        assert!(error.to_string().contains("smbus.byte.0x50.0.0x77"), "{error}");
    }

    #[cfg(feature = "spd-paging")]
    #[test]
    fn the_spd_page_changes_what_an_eeprom_returns() {
        let mut bus = ReplaySmbus::new(dimm_fixture());
        let log = bus.page_select_log();
        assert_eq!(bus.read_byte_data(0x50, 0), Ok(0x23));
        bus.select_spd_page(1).unwrap();
        assert_eq!(bus.read_byte_data(0x50, 0), Ok(0x99));
        bus.select_spd_page(0).unwrap();
        assert_eq!(bus.read_byte_data(0x50, 0), Ok(0x23));
        assert_eq!(*log.lock().unwrap(), [1, 0]);
    }

    #[cfg(feature = "spd-paging")]
    #[test]
    fn a_write_to_any_page_but_zero_or_one_is_rejected() {
        let mut bus = ReplaySmbus::new(dimm_fixture());
        for page in [2, 0x36, 0x50, 0xFF] {
            assert!(matches!(bus.select_spd_page(page), Err(BusError::Rejected { .. })), "{page}");
        }
        assert!(bus.page_select_log().lock().unwrap().is_empty());
    }

    #[cfg(feature = "spd-paging")]
    #[test]
    fn an_unacknowledged_page_select_reports_no_device_but_still_switches() {
        let mut bus = ReplaySmbus::new(dimm_fixture()).without_page_select_acknowledge();
        assert!(bus.select_spd_page(1).unwrap_err().is_no_device());
        assert_eq!(bus.read_byte_data(0x50, 0), Ok(0x99));
    }

    #[test]
    fn smbus_recording_replays_identically_and_leaves_absent_addresses_empty() {
        let fixture: SharedFixture = Arc::default();
        let mut recorder = RecordingSmbus::new(ReplaySmbus::new(dimm_fixture()), fixture.clone());
        recorder.read_byte_data(0x50, 2).unwrap();
        recorder.read_byte_data(0x50, 0).unwrap();
        // Page 1 is part of the recording only where the page select exists.
        #[cfg(feature = "spd-paging")]
        {
            recorder.select_spd_page(1).unwrap();
            recorder.read_byte_data(0x50, 0).unwrap();
            recorder.select_spd_page(0).unwrap();
        }
        recorder.read_word_data(0x18, 5).unwrap();
        assert_eq!(
            recorder.read_byte_data(0x52, 0),
            Err(ReplaySmbus::no_device(0x52)),
            "(read of an empty slot through the recorder): expected the replay's no-device error"
        );

        let mut expected = Fixture::new();
        for (key, value) in dimm_fixture().entries() {
            if cfg!(feature = "spd-paging") || key != smbus_byte_key(0x50, 1, 0) {
                expected.set(key, value);
            }
        }
        assert_eq!(*fixture.lock().unwrap(), expected);
    }

    #[test]
    fn the_key_helpers_are_stable_text() {
        assert_eq!(msr_key(CPU1, 0x1B1), "msr.0.2.0x1b1");
        assert_eq!(smn_key(0x59800), "smn.0x59800");
        assert_eq!(
            superio_config_key(SuperIoSlot::Secondary, 4, 0x61),
            "superio.secondary.cfg.0x4.0x61"
        );
        assert_eq!(superio_hwm_key(SuperIoSlot::Primary, 1, 0x20), "superio.primary.hwm.0x1.0x20");
        assert_eq!(superio_unlock_key(SuperIoSlot::Secondary), "superio.secondary.unlock");
        assert_eq!(unlock_code(Unlock::WinbondNuvoton), 1);
        assert_eq!(unlock_code(Unlock::Ite), 2);
        assert_eq!(
            smbus_byte_key(0x18, 1, 5),
            "smbus.byte.0x18.0.0x5",
            "page only matters for SPD"
        );
        assert_eq!(smbus_byte_key(0x50, 1, 5), "smbus.byte.0x50.1.0x5");
        assert_eq!(smbus_word_key(0x18, 5), "smbus.word.0x18.0x5");
    }

    #[test]
    fn the_pch_replay_serves_each_reading_once_then_repeats_the_last() {
        let mut replay = ReplayPchThermal::new(PchRoute::PciBar0, &[0xC8, 0xCA]);
        let raws: Vec<u32> = (0..3).map(|_| replay.read_raw().unwrap().raw).collect();
        assert_eq!(raws, [0xC8, 0xCA, 0xCA]);
        assert_eq!(replay.read_raw().unwrap().route, PchRoute::PciBar0);
    }

    #[test]
    fn an_empty_pch_replay_is_an_error_not_a_zero() {
        let mut replay = ReplayPchThermal::new(PchRoute::FixedPwrm, &[]);
        assert_eq!(
            replay.read_raw().unwrap_err().to_string(),
            "(replay pch thermal): expected a scripted reading | received: an empty script"
        );
    }
}
