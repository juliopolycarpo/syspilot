//! The fan write path of the Nuvoton NCT6776F and NCT6779D. Compiled only
//! with the `fan-control` cargo feature, and tested only against the replay
//! bus: no test of it opens the driver.
//!
//! Register semantics are those of the Linux `drivers/hwmon/nct6775-core.c`
//! (commit 39cd14ca605d, read on 2026-11-23), `NCT6775_REG_FAN_MODE`,
//! `NCT6775_REG_PWM` and `NCT6775_REG_PWM_READ`, used for the `nct6776` and
//! `nct6779` cases of `nct6775_probe`. See `docs/research/fan-control.md` for
//! what that source says, what was checked and what a human must still
//! validate. For duty output `i` (bank `b` = 1, 2, 3, 8, 9 for outputs 1 to
//! 5):
//!
//! - `FAN_MODE` at `b << 8 | 0x02`: bits 6:4 are the control mode, 0 being
//!   manual (`reg_to_pwm_enable`); bits 3:0 hold tolerances. Switching to
//!   manual clears bits 7:4 and keeps bits 3:0 (`store_pwm_enable`).
//! - manual duty at `b << 8 | 0x09`: `0..=255` for `0..=100 %`, the output
//!   while in manual mode (`store_pwm`).
//! - the duty read back at `0x001, 0x003, 0x011, 0x013, 0x015`
//!   (`REG_PWM_READ`).
//!
//! Nothing else is written: not the DC/PWM output type, not the temperature
//! source, not the SmartFan curves, so restoring the two registers resumes
//! the BIOS's own curve.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, TryLockError};
use std::time::{Duration, Instant};

use crate::bus::{
    BANK_SELECT_INDEX, BusError, BusKind, BusLocks, NCT677X_FAN_MODE_REGISTERS,
    NCT677X_MANUAL_DUTY_REGISTERS, SuperIo, Unlock,
};
use crate::chips::Detected;
use crate::chips::detect::ConfigMode;
use crate::chips::nct67xx::Chip;
use crate::cpu::{Clock, SystemClock};

use super::board::{BoardChannel, ControlGrant, FAN_CONTROL_CHIPS};
use super::failsafe::{
    ChannelState, ControlSnapshot, FanChannel, halted_bus_error, panic_path_has_run,
};

/// Raw duty counts per percent: `0..=255` is `0..=100 %`.
const COUNTS_PER_PERCENT: f64 = 2.55;
/// The duty register value of 100 %: the one write a halted bus still takes
/// besides a restore, since it can only raise the fan.
const FULL_DUTY_RAW: u8 = 255;
/// Bits 6:4 of the fan-mode register: the control mode. 0 is manual.
const MODE_FIELD: u8 = 0x70;
/// Bits 3:0 of the fan-mode register, kept when switching to manual. (Bit 7
/// is cleared with the mode, as `store_pwm_enable` does.)
const MODE_LOW_NIBBLE: u8 = 0x0F;

fn refuse(operation: &str, expected: impl Into<String>, received: impl Into<String>) -> BusError {
    BusError::rejected(format!("nct677x {operation}"), expected, received)
}

/// The raw duty register value for `percent`, 0 to 255, or an error naming
/// the value.
pub fn duty_to_raw(percent: f64) -> Result<u8, BusError> {
    if !percent.is_finite() || !(0.0..=100.0).contains(&percent) {
        return Err(refuse("duty", "a duty within 0..=100 %", format!("{percent}")));
    }
    Ok((percent * COUNTS_PER_PERCENT).round().clamp(0.0, 255.0) as u8)
}

/// How long the ISA mutex must have been unobtainable, as seen by this bus's
/// own attempts, before a safety write may go without it (decision 36).
///
/// A tool that follows the convention holds the mutex for milliseconds per
/// transaction, and an attempt waits 100 ms, so a run of failed attempts this
/// long is a holder that is stuck or has no intention of letting go. It is
/// longer than one two-second step of the worker plus a bus wait, so the
/// steps must find the mutex held on at least three of them, and longer than
/// the last stop's whole retry window (1.75 s), so a stop on its own never
/// goes around a mutex a program took a moment before.
pub const MUTEX_BYPASS_AFTER: Duration = Duration::from_secs(3);

/// The fewest failed attempts, each one a full bus wait, that
/// [`MUTEX_BYPASS_AFTER`] must span. Two attempts far apart could each have
/// met a different short hold; three in a row on a bus the worker also reads
/// every step is not that.
pub const MUTEX_BYPASS_MIN_ATTEMPTS: u32 = 3;

/// The worker's own step: it looks at the fans this often when the service
/// doesn't ask (`docs/research/fan-control.md`), so a bus that is attempted at
/// all is attempted about this often.
const WORKER_STEP: Duration = Duration::from_secs(2);

/// The longest gap between two failed attempts that still makes them one run:
/// a worker step and the bus wait of the attempt (decision 36). A longer gap
/// means the bus wasn't touched for a while, as across a sleep, and what was
/// seen before says nothing about the mutex now.
pub const MUTEX_RUN_MAX_GAP: Duration = WORKER_STEP.saturating_add(crate::bus::locks::DEFAULT_WAIT);

/// A run of attempts at the ISA mutex that all found another program holding
/// it, no two more than [`MUTEX_RUN_MAX_GAP`] apart. Any attempt that gets the
/// mutex ends the run, and so does a longer gap, a suspend and a resume.
#[derive(Debug, Clone, Copy)]
struct Contention {
    /// When the first attempt of the run failed.
    since: Instant,
    /// When the latest one did.
    last: Instant,
    /// Attempts of the run so far.
    attempts: u32,
}

/// The Super I/O handle and bus lock of one NCT677x, shared by its channels.
pub struct Nct677xFanBus {
    io: Box<dyn SuperIo>,
    locks: Arc<dyn BusLocks>,
    base: u16,
    chip: Chip,
    /// Time source of the contention run, so a test needs no sleep.
    clock: Box<dyn Clock>,
    contention: Option<Contention>,
    /// Attempts at the ISA mutex that got it, whichever channel made them.
    acquisitions: u64,
    /// Set by the panic path, under this bus's lock, once it hands a channel
    /// back (decision 38): from then on every write but a restore and a write
    /// of full duty is refused, on every handle, so a control thread that was
    /// about to take the channel cannot write after the restore. Per bus, and
    /// a bus is made per session ([`Self::open`]): a session opened after the
    /// panic hook ran starts halted too, from the process-wide flag the hook
    /// sets.
    halted: bool,
    /// The duty registers of the channels a restore has completed on this
    /// bus since it was halted. A write of full duty to one of them is
    /// refused: the BIOS runs the channel again, and the duty register holds
    /// the value the restore put back, which the write would overwrite.
    handed_back: BTreeSet<u16>,
}

/// What the bus is doing for one operation: holds the ISA mutex, so the
/// bank-select register the reader's handle also uses cannot be changed under
/// it.
struct Transaction<'a> {
    io: &'a mut dyn SuperIo,
    base: u16,
    /// The bus is halted: [`Self::write`] refuses, [`Self::restore_write`]
    /// does not, and [`Self::full_duty_write`] only for a channel no restore
    /// has handed back.
    halted: bool,
    /// [`Nct677xFanBus::handed_back`], which a restore adds to.
    handed_back: &'a mut BTreeSet<u16>,
}

impl Transaction<'_> {
    /// Reads the register at the 16-bit `address`, leaving bank 0 selected.
    fn read(&mut self, address: u16) -> Result<u8, BusError> {
        let [bank, index] = address.to_be_bytes();
        let selected = (|| {
            self.io.hwm_set_index(self.base, BANK_SELECT_INDEX)?;
            self.io.hwm_write_bank(self.base, bank)?;
            self.io.hwm_set_index(self.base, index)?;
            self.io.hwm_read_data(self.base)
        })();
        let restored = self
            .io
            .hwm_set_index(self.base, BANK_SELECT_INDEX)
            .and_then(|()| self.io.hwm_write_bank(self.base, 0));
        let value = selected?;
        restored?;
        Ok(value)
    }

    /// Refuses on a halted bus, naming `what` was asked for.
    fn refuse_if_halted(&self, what: impl FnOnce() -> String) -> Result<(), BusError> {
        if self.halted {
            return Err(halted_bus_error(
                "nct677x write",
                format!("{} after the panic path handed the fans back", what()),
            ));
        }
        Ok(())
    }

    /// Refuses a write of full duty to `duty_register` on a halted bus once a
    /// restore has handed that channel back.
    fn refuse_full_duty_if_handed_back(&self, duty_register: u16) -> Result<(), BusError> {
        if self.halted && self.handed_back.contains(&duty_register) {
            return Err(halted_bus_error(
                "nct677x write",
                format!(
                    "a write of full duty to register {duty_register:#06x} after a restore handed the channel back to the BIOS"
                ),
            ));
        }
        Ok(())
    }

    /// Writes the register at `address`, refusing on a halted bus.
    fn write(&mut self, address: u16, value: u8) -> Result<(), BusError> {
        self.refuse_if_halted(|| format!("a write of {value:#04x} to register {address:#06x}"))?;
        self.restore_write(address, value)
    }

    /// Writes full duty to `duty_register`. A halted bus takes it, because it
    /// can only raise a fan that is still held, unless a restore has handed
    /// the channel back since.
    fn full_duty_write(&mut self, duty_register: u16) -> Result<(), BusError> {
        self.refuse_full_duty_if_handed_back(duty_register)?;
        self.restore_write(duty_register, FULL_DUTY_RAW)
    }

    /// Writes one register of a restore, which a halted bus still takes: the
    /// panic path itself restores through it.
    fn restore_write(&mut self, address: u16, value: u8) -> Result<(), BusError> {
        self.io.hwm_write_fan_register(self.base, address, value)
    }
}

impl Nct677xFanBus {
    /// Opens the write path for a chip the driver detected, on a board whose
    /// entry a human validated.
    ///
    /// `io` must be a fresh handle on the LpcIO module: the driver remembers
    /// the selected slot and the I/O ranges per handle, so this learns them
    /// once, as the read provider does. Takes the ISA mutex itself.
    pub fn open(
        detected: &Detected,
        grant: &ControlGrant<'_>,
        mut io: Box<dyn SuperIo>,
        locks: Arc<dyn BusLocks>,
    ) -> Result<Arc<Mutex<Self>>, BusError> {
        let Detected::Nuvoton { slot, chip, base, .. } = detected else {
            return Err(refuse(
                "open",
                "a detected Nuvoton chip",
                detected.name().unwrap_or_else(|| "a chip that is not a Nuvoton NCT67xx".into()),
            ));
        };
        if *chip != grant.chip() {
            return Err(refuse(
                "open",
                format!("the detected chip to be the board entry's {}", grant.chip().name()),
                chip.name(),
            ));
        }
        if !FAN_CONTROL_CHIPS.contains(chip) {
            return Err(refuse("open", "a chip with a fan-control write path", chip.name()));
        }
        {
            let _bus = locks.acquire(BusKind::Isa)?;
            io.select_slot(*slot)?;
            let mut mode = ConfigMode::enter(io.as_mut(), Unlock::WinbondNuvoton)?;
            let ranges = mode.discover_io_ranges();
            let left = mode.leave();
            ranges?;
            left?;
        }
        Ok(Arc::new(Mutex::new(Self {
            io,
            locks,
            base: *base,
            chip: *chip,
            clock: Box::new(SystemClock),
            contention: None,
            acquisitions: 0,
            // A process whose panic hook has handed the fans back takes none
            // again, so a session opened after it starts halted too.
            halted: panic_path_has_run(),
            handed_back: BTreeSet::new(),
        })))
    }

    /// The operation handle on the chip, for a caller that holds the ISA
    /// mutex or has been allowed to go without it.
    fn transaction(&mut self) -> Transaction<'_> {
        Transaction {
            io: self.io.as_mut(),
            base: self.base,
            halted: self.halted,
            handed_back: &mut self.handed_back,
        }
    }

    /// Runs `operation` while holding the ISA mutex. Every attempt feeds the
    /// contention run: one that gets the mutex ends it, one that finds it
    /// held extends it.
    fn transact<R>(
        &mut self,
        operation: impl FnOnce(&mut Transaction<'_>) -> Result<R, BusError>,
    ) -> Result<R, BusError> {
        // A handle of its own, so the guard does not borrow `self`, which the
        // contention run below updates.
        let locks = Arc::clone(&self.locks);
        let _bus = match locks.acquire(BusKind::Isa) {
            Ok(guard) => {
                self.contention = None;
                self.acquisitions = self.acquisitions.saturating_add(1);
                guard
            }
            Err(error) => {
                if error.is_contended() {
                    self.note_contended();
                }
                return Err(error);
            }
        };
        operation(&mut self.transaction())
    }

    fn note_contended(&mut self) {
        let now = self.clock.now();
        match &mut self.contention {
            Some(run) if now.saturating_duration_since(run.last) <= MUTEX_RUN_MAX_GAP => {
                run.last = now;
                run.attempts = run.attempts.saturating_add(1);
            }
            // No run, or the previous one is too old to say anything.
            _ => self.contention = Some(Contention { since: now, last: now, attempts: 1 }),
        }
    }

    /// Forgets what the bus has seen of the mutex, around a suspend, so the
    /// next attempt begins a run of its own. A session's bus starts with no
    /// run, since [`Self::open`] makes a new one for every session.
    fn end_contention_run(&mut self) {
        self.contention = None;
    }

    /// Whether the ISA mutex has been held by another program for long
    /// enough that a safety write may go without it: a run that is still
    /// going, of enough attempts, over enough time.
    fn mutex_bypass_allowed(&self) -> bool {
        let now = self.clock.now();
        self.contention.is_some_and(|run| {
            run.attempts >= MUTEX_BYPASS_MIN_ATTEMPTS
                && now.saturating_duration_since(run.last) <= MUTEX_RUN_MAX_GAP
                && now.saturating_duration_since(run.since) >= MUTEX_BYPASS_AFTER
        })
    }

    /// Runs `operation` without the ISA mutex, for a safety write only.
    /// Refuses with [`BusError::Contended`], writing nothing, unless
    /// [`Self::mutex_bypass_allowed`]. The caller holds this bus's in-process
    /// lock, so no other thread of this process is on the chip meanwhile; the
    /// holder of the mutex may be, which is the point.
    fn transact_without_mutex<R>(
        &mut self,
        operation: impl FnOnce(&mut Transaction<'_>) -> Result<R, BusError>,
    ) -> Result<R, BusError> {
        if !self.mutex_bypass_allowed() {
            return Err(BusError::Contended(BusKind::Isa));
        }
        operation(&mut self.transaction())
    }
}

/// One duty output of an NCT677x as a [`FanChannel`].
#[derive(Clone)]
pub struct Nct677xChannel {
    bus: Arc<Mutex<Nct677xFanBus>>,
    mode_register: u16,
    duty_register: u16,
    read_back_register: u16,
}

impl Nct677xChannel {
    /// The channel for `channel` of the validated board `bus` was opened for.
    pub fn new(bus: Arc<Mutex<Nct677xFanBus>>, channel: &BoardChannel) -> Result<Self, BusError> {
        let chip = lock(&bus)?.chip;
        let outputs = chip.pwm_channels();
        if channel.pwm == 0 || usize::from(channel.pwm) > outputs {
            return Err(refuse(
                "channel",
                format!("a pwm output within 1..={outputs} on the {}", chip.name()),
                format!("pwm {}", channel.pwm),
            ));
        }
        let index = usize::from(channel.pwm) - 1;
        Ok(Self {
            bus,
            mode_register: NCT677X_FAN_MODE_REGISTERS[index],
            duty_register: NCT677X_MANUAL_DUTY_REGISTERS[index],
            read_back_register: chip.duty_read_registers()[index],
        })
    }

    fn transact<R>(
        &self,
        operation: impl FnOnce(&mut Transaction<'_>, &Self) -> Result<R, BusError>,
    ) -> Result<R, BusError> {
        lock(&self.bus)?.transact(|transaction| operation(transaction, self))
    }

    /// [`Self::transact`] for a safety write, without the ISA mutex once
    /// another program has held it for [`MUTEX_BYPASS_AFTER`].
    fn transact_without_mutex<R>(
        &self,
        operation: impl FnOnce(&mut Transaction<'_>, &Self) -> Result<R, BusError>,
    ) -> Result<R, BusError> {
        lock(&self.bus)?.transact_without_mutex(|transaction| operation(transaction, self))
    }

    /// The `(duty, mode)` values of `original` for this channel's two
    /// registers, whatever order a stored record has. Refuses a record that
    /// holds any other register or lacks one of these, before any write.
    fn registers_to_restore(&self, original: &ControlSnapshot) -> Result<(u8, u8), BusError> {
        let find = |register: u16| {
            original
                .registers
                .iter()
                .find(|(address, _)| *address == register)
                .map(|&(_, value)| value)
        };
        // Both of this channel's registers, and nothing else, whatever order
        // or content a stored record has.
        let foreign = original
            .registers
            .iter()
            .find(|(address, _)| *address != self.duty_register && *address != self.mode_register);
        if let Some((address, value)) = foreign {
            return Err(refuse(
                "restore",
                format!(
                    "only registers {:#06x} and {:#06x} of this channel",
                    self.duty_register, self.mode_register
                ),
                format!("{value:#04x} for register {address:#06x}"),
            ));
        }
        let (Some(duty), Some(mode)) = (find(self.duty_register), find(self.mode_register)) else {
            return Err(refuse(
                "restore",
                format!(
                    "both registers {:#06x} and {:#06x}",
                    self.duty_register, self.mode_register
                ),
                format!("{:?}", original.registers),
            ));
        };
        Ok((duty, mode))
    }

    /// The two writes of a restore: the duty while still in manual mode, then
    /// the mode that hands the output back to the BIOS.
    fn write_restore(
        transaction: &mut Transaction<'_>,
        this: &Self,
        duty: u8,
        mode: u8,
    ) -> Result<(), BusError> {
        transaction.restore_write(this.duty_register, duty)?;
        transaction.restore_write(this.mode_register, mode)?;
        Self::mark_handed_back(transaction, this);
        Ok(())
    }

    /// Whether `mode`, as just read, is an automatic mode and reads the same
    /// again. One read alone may be disturbed by a program that ignores the
    /// bus mutex, and both answers that rest on this one give something up: a
    /// restore skips its writes, a takeover replaces the stored original.
    fn confirms_automatic(
        transaction: &mut Transaction<'_>,
        this: &Self,
        mode: u8,
    ) -> Result<bool, BusError> {
        Ok(is_automatic(mode) && transaction.read(this.mode_register)? == mode)
    }

    /// Records that the BIOS has the channel of a halted bus again. Under the
    /// bus lock, so no write of full duty can follow.
    fn mark_handed_back(transaction: &mut Transaction<'_>, this: &Self) {
        if transaction.halted {
            transaction.handed_back.insert(this.duty_register);
        }
    }
}

/// How long an operation waits for the bus lock. One operation holds it for
/// a few register accesses, so waiting this long means the holder is stuck,
/// or is this very thread: the panic path restores from a panic hook that may
/// run on the thread that panicked inside an operation, and a lock that
/// waits forever would keep the process alive with the fan in manual mode.
const BUS_LOCK_WAIT: Duration = Duration::from_millis(250);

fn lock(bus: &Mutex<Nct677xFanBus>) -> Result<std::sync::MutexGuard<'_, Nct677xFanBus>, BusError> {
    let deadline = Instant::now() + BUS_LOCK_WAIT;
    loop {
        match bus.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(TryLockError::Poisoned(_)) => {
                return Err(refuse(
                    "bus",
                    "an unpoisoned fan bus",
                    "a lock poisoned by a panic in another operation",
                ));
            }
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(TryLockError::WouldBlock) => {
                return Err(refuse(
                    "bus",
                    format!("the fan bus free within {} ms", BUS_LOCK_WAIT.as_millis()),
                    "a lock still held by another operation",
                ));
            }
        }
    }
}

fn is_manual(mode: u8) -> bool {
    mode & MODE_FIELD == 0
}

/// Whether the mode field names one of the chip's automatic modes, 1 to 4. Not
/// the same as "not manual": `0xFF`, what a disturbed read returns, and the
/// undefined values 5 to 7 are neither.
fn is_automatic(mode: u8) -> bool {
    matches!((mode & MODE_FIELD) >> 4, 1..=4)
}

impl FanChannel for Nct677xChannel {
    fn read_original(&mut self) -> Result<ControlSnapshot, BusError> {
        self.transact(|bus, this| {
            let duty = bus.read(this.duty_register)?;
            let mode = bus.read(this.mode_register)?;
            // Only an automatic mode is ever saved: another program may have
            // switched the channel to manual since its state was read.
            if !Self::confirms_automatic(bus, this, mode)? {
                return Err(refuse(
                    "read_original",
                    "an automatic mode that reads the same twice",
                    format!("fan-mode register {:#06x} = {mode:#04x}", this.mode_register),
                ));
            }
            // In restore order: the duty first, then the mode.
            Ok(ControlSnapshot {
                registers: vec![(this.duty_register, duty), (this.mode_register, mode)],
            })
        })
    }

    fn read_state(&mut self) -> Result<ChannelState, BusError> {
        self.transact(|bus, this| {
            let mode = bus.read(this.mode_register)?;
            let duty = bus.read(this.read_back_register)?;
            Ok(ChannelState {
                manual: is_manual(mode),
                duty_percent: f64::from(duty) / COUNTS_PER_PERCENT,
            })
        })
    }

    fn take_manual(&mut self, duty_percent: f64) -> Result<(), BusError> {
        let raw = duty_to_raw(duty_percent)?;
        self.transact(|bus, this| {
            // The duty goes first: in the BIOS's automatic mode this register
            // is not the output, and switching the mode before it is set would
            // make the fan jump to whatever it holds.
            bus.write(this.duty_register, raw)?;
            let mode = bus.read(this.mode_register)?;
            bus.write(this.mode_register, mode & MODE_LOW_NIBBLE)
        })
    }

    fn set_duty(&mut self, duty_percent: f64) -> Result<(), BusError> {
        let raw = duty_to_raw(duty_percent)?;
        let full_duty = raw == FULL_DUTY_RAW;
        self.transact(|bus, this| {
            // Before the mode is read, so that on a halted bus the answer is
            // the halt, which the controller acts on, and not a channel that
            // is no longer in manual mode.
            if full_duty {
                bus.refuse_full_duty_if_handed_back(this.duty_register)?;
            } else {
                bus.refuse_if_halted(|| {
                    format!("a write of {raw:#04x} to register {:#06x}", this.duty_register)
                })?;
            }
            // Only in manual mode: if the BIOS or another tool took the
            // channel back, this must not write a duty nobody follows, and the
            // controller should hear about it.
            let mode = bus.read(this.mode_register)?;
            if !is_manual(mode) {
                return Err(refuse(
                    "set_duty",
                    "the channel in manual mode",
                    format!("fan-mode register {:#06x} = {mode:#04x}", this.mode_register),
                ));
            }
            if full_duty {
                bus.full_duty_write(this.duty_register)
            } else {
                bus.write(this.duty_register, raw)
            }
        })
    }

    fn restore(&mut self, original: &ControlSnapshot) -> Result<(), BusError> {
        let (duty, mode) = self.registers_to_restore(original)?;
        self.transact(|bus, this| {
            // In the transaction that writes, so an attempt waits for the
            // mutex once.
            let automatic = bus
                .read(this.mode_register)
                .and_then(|mode| Self::confirms_automatic(bus, this, mode));
            if automatic.unwrap_or(false) {
                Self::mark_handed_back(bus, this);
                return Ok(());
            }
            Self::write_restore(bus, this, duty, mode)
        })
    }

    fn restore_without_bus_mutex(&mut self, original: &ControlSnapshot) -> Result<(), BusError> {
        let (duty, mode) = self.registers_to_restore(original)?;
        // Two writes, each the whole select-bank, write, select-bank-0
        // sequence of `hwm_write_fan_register`: another program that is in
        // the middle of a transaction sees the chip's index and bank change
        // at most once per write.
        self.transact_without_mutex(|bus, this| Self::write_restore(bus, this, duty, mode))
    }

    fn bus_mutex_acquisitions(&self) -> u64 {
        // A bus that can't be locked now counts as no news: the answer is
        // only used to see a count go up.
        lock(&self.bus).map_or(0, |bus| bus.acquisitions)
    }

    fn forget_bus_contention(&mut self) {
        // A bus that can't be locked now has nothing to forget yet; the run
        // is only ever extended through that same lock.
        if let Ok(mut bus) = lock(&self.bus) {
            bus.end_contention_run();
        }
    }

    fn full_duty_without_bus_mutex(&mut self) -> Result<(), BusError> {
        // No read of the mode first, unlike `set_duty`: that is another
        // sequence on the chip while another program may be using it. The
        // controller only asks for this on a channel it holds, and the duty
        // register is not the output in a BIOS mode (see `take_manual`). On a
        // halted bus a restore that has gone through since is what stops it
        // landing on the registers the BIOS runs again, since the bus is the
        // only place that knows, and knows it under the bus lock.
        self.transact_without_mutex(|bus, this| bus.full_duty_write(this.duty_register))
    }

    fn duplicate(&self) -> Box<dyn FanChannel> {
        // The same bus (and so the same ISA mutex handling and the same
        // allow-listed writes), the same registers.
        Box::new(self.clone())
    }

    fn halt_bus(&mut self) {
        // Set while holding the bus lock, so a write that takes the lock
        // after this sees it and one that already holds it has finished. A
        // bus that can't be locked in time is held by a transaction this very
        // thread is in, which a restore could not get past either: nothing to
        // halt or restore then, and the record stays for the next start.
        if let Ok(mut bus) = lock(&self.bus) {
            bus.halted = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::mem::ManuallyDrop;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{MutexGuard, PoisonError};

    use super::*;
    use crate::bus::FakeBusLocks;
    use crate::bus::replay::{ReplaySuperIo, SuperIoWrite, superio_hwm_key};
    use crate::bus::{Fixture, SuperIoSlot, is_permitted_fan_register};
    use crate::cpu::ManualClock;
    use crate::fan::board::BoardCatalog;
    use crate::fan::curve::{Curve, CurvePoint, Readings, TemperatureSource};
    use crate::fan::failsafe::{
        ChannelEvent, ChannelPlan, FailSafePolicy, FanController, OriginalStore, PanicRelease,
        Phase, StoreError, Tuning, install_panic_release, remove_panic_release,
        serialize_panic_hook_tests, spawn_with_panic_hook,
    };
    use syspilot_proto::message::FanProblem;

    const BASE: u16 = 0x0A20;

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
pwm = 3
label = "Case fan"
min-duty = 25
may-stop = false
"#;

    /// What the BIOS left: SmartFan IV with tolerance bits set, duty 0x66.
    const BIOS_MODE: u8 = 0x45;
    const BIOS_DUTY: u8 = 0x66;

    fn detected(chip: Chip) -> Detected {
        Detected::Nuvoton {
            slot: SuperIoSlot::Primary,
            chip,
            id_and_revision: 0xC562,
            base: BASE,
            lock_register: 0,
        }
    }

    /// The registers of outputs 1 and 3 of an NCT6779D under BIOS control,
    /// plus registers a fan write must never touch.
    fn chip_fixture() -> Fixture {
        let mut fixture = Fixture::new();
        let mut set = |address: u16, value: u8| {
            fixture.set(
                superio_hwm_key(SuperIoSlot::Primary, (address >> 8) as u8, address as u8),
                u64::from(value),
            );
        };
        for (mode, duty, read_back) in
            [(0x102, 0x109, 0x001), (0x302, 0x309, 0x011), (0x202, 0x209, 0x003)]
        {
            set(mode, BIOS_MODE);
            set(duty, BIOS_DUTY);
            set(read_back, BIOS_DUTY);
        }
        // Output type, temperature source select, a SmartFan target.
        set(0x004, 0x01);
        set(0x621, 0x07);
        set(0x101, 0x37);
        fixture
    }

    struct Rig {
        bus: Arc<Mutex<Nct677xFanBus>>,
        locks: Arc<FakeBusLocks>,
        writes: Arc<Mutex<Vec<SuperIoWrite>>>,
        grant_board: BoardCatalog,
        /// The time the bus reads its contention run on; moves when told to.
        clock: ManualClock,
    }

    fn rig() -> Rig {
        let io = ReplaySuperIo::new(chip_fixture());
        let writes = io.write_log();
        rig_over(Box::new(io), writes)
    }

    /// A rig on `io`, whose fan writes `writes` logs.
    fn rig_over(io: Box<dyn SuperIo>, writes: Arc<Mutex<Vec<SuperIoWrite>>>) -> Rig {
        let catalog = BoardCatalog::parse("test", BOARD).unwrap();
        let locks = Arc::new(FakeBusLocks::free());
        let grant = catalog.offer("ACME", "TEST BOARD", Chip::Nct6779D).unwrap();
        let bus =
            Nct677xFanBus::open(&detected(Chip::Nct6779D), &grant, io, locks.clone()).unwrap();
        let clock = ManualClock::new();
        bus.lock().unwrap().clock = Box::new(clock.clone());
        Rig { bus, locks, writes, grant_board: catalog, clock }
    }

    impl Rig {
        fn channel(&self, pwm: u8) -> Nct677xChannel {
            let grant = self.grant_board.offer("ACME", "TEST BOARD", Chip::Nct6779D).unwrap();
            Nct677xChannel::new(self.bus.clone(), grant.channel(pwm).unwrap()).unwrap()
        }

        /// Every fan-register write so far as `(address, value)`.
        fn fan_writes(&self) -> Vec<(u16, u8)> {
            self.writes
                .lock()
                .unwrap()
                .iter()
                .filter_map(|write| match write {
                    SuperIoWrite::HwmFanRegister { address, value, .. } => Some((*address, *value)),
                    _ => None,
                })
                .collect()
        }

        /// The value of a register in the replayed chip, read through the bus.
        fn register(&self, address: u16) -> u8 {
            let mut bus = self.bus.lock().unwrap();
            bus.transact(|transaction| transaction.read(address)).unwrap()
        }
    }

    #[test]
    fn a_restore_takes_the_mutex_once_and_writes_only_a_channel_in_manual_mode() {
        let rig = rig();
        let mut channel = rig.channel(1);
        let original = channel.read_original().unwrap();
        let before = rig.fan_writes().len();
        channel.restore(&original).unwrap();
        assert_eq!(
            rig.fan_writes().len(),
            before,
            "(restore of a channel in an automatic mode): expected nothing written"
        );

        channel.take_manual(40.0).unwrap();
        let (before, locked) = (rig.fan_writes().len(), rig.locks.acquired().len());
        channel.restore(&original).unwrap();
        assert_eq!(rig.fan_writes()[before..], original.registers, "the duty, then the mode");
        assert_eq!(rig.locks.acquired().len(), locked + 1, "one wait for the mutex");
    }

    #[test]
    fn open_learns_the_io_range_and_writes_no_fan_register() {
        let rig = rig();
        let log = rig.writes.lock().unwrap().clone();
        assert_eq!(
            log,
            [
                SuperIoWrite::SelectSlot(SuperIoSlot::Primary),
                SuperIoWrite::Enter(Unlock::WinbondNuvoton),
                SuperIoWrite::DiscoverRanges,
                SuperIoWrite::Exit(Unlock::WinbondNuvoton),
            ]
        );
        assert_eq!(rig.locks.live_guards(), 0);
        assert_eq!(rig.locks.acquired(), [BusKind::Isa]);
    }

    #[test]
    fn open_refuses_a_chip_other_than_the_one_the_board_entry_names() {
        let catalog = BoardCatalog::parse("test", BOARD).unwrap();
        let grant = catalog.offer("ACME", "TEST BOARD", Chip::Nct6779D).unwrap();
        let io = Box::new(ReplaySuperIo::new(chip_fixture()));
        let error = Nct677xFanBus::open(
            &detected(Chip::Nct6776F),
            &grant,
            io,
            Arc::new(FakeBusLocks::free()),
        )
        .err()
        .expect("a different chip should be refused");
        assert_eq!(
            error.to_string(),
            "(nct677x open): expected the detected chip to be the board entry's NCT6779D | received: NCT6776F"
        );
    }

    #[test]
    fn open_refuses_a_chip_that_is_not_a_nuvoton() {
        let catalog = BoardCatalog::parse("test", BOARD).unwrap();
        let grant = catalog.offer("ACME", "TEST BOARD", Chip::Nct6779D).unwrap();
        let unsupported = Detected::Unsupported {
            slot: SuperIoSlot::Primary,
            raw_id: 0x1234,
            name: None,
            reason: "unknown".into(),
        };
        let error = Nct677xFanBus::open(
            &unsupported,
            &grant,
            Box::new(ReplaySuperIo::new(chip_fixture())),
            Arc::new(FakeBusLocks::free()),
        )
        .err()
        .expect("a non-Nuvoton chip should be refused");
        assert!(error.to_string().starts_with("(nct677x open): expected a detected Nuvoton chip"));
    }

    #[test]
    fn open_stops_when_the_isa_bus_is_held_by_another_program() {
        let catalog = BoardCatalog::parse("test", BOARD).unwrap();
        let grant = catalog.offer("ACME", "TEST BOARD", Chip::Nct6779D).unwrap();
        let io = ReplaySuperIo::new(chip_fixture());
        let writes = io.write_log();
        let locks = Arc::new(FakeBusLocks::held_by_another_program(&[BusKind::Isa]));
        let error = Nct677xFanBus::open(&detected(Chip::Nct6779D), &grant, Box::new(io), locks)
            .err()
            .expect("a held bus should be reported");
        assert!(error.is_contended());
        assert!(writes.lock().unwrap().is_empty(), "nothing touched the chip");
    }

    #[test]
    fn a_channel_must_be_one_the_chip_has() {
        let rig = rig();
        let catalog = BoardCatalog::parse("test", BOARD).unwrap();
        let grant = catalog.offer("ACME", "TEST BOARD", Chip::Nct6779D).unwrap();
        let mut beyond = grant.channel(3).unwrap().clone();
        beyond.pwm = 6;
        let error = Nct677xChannel::new(rig.bus.clone(), &beyond).err().unwrap();
        assert_eq!(
            error.to_string(),
            "(nct677x channel): expected a pwm output within 1..=5 on the NCT6779D | received: pwm 6"
        );
        beyond.pwm = 0;
        let error = Nct677xChannel::new(rig.bus.clone(), &beyond).err().unwrap();
        assert_eq!(
            error.to_string(),
            "(nct677x channel): expected a pwm output within 1..=5 on the NCT6779D | received: pwm 0"
        );
    }

    #[test]
    fn the_channel_registers_follow_the_linux_driver_layout() {
        let rig = rig();
        for (pwm, mode, duty, read_back) in [(1, 0x102, 0x109, 0x001), (3, 0x302, 0x309, 0x011)] {
            let channel = rig.channel(pwm);
            assert_eq!(
                (channel.mode_register, channel.duty_register, channel.read_back_register),
                (mode, duty, read_back),
                "pwm {pwm}"
            );
        }
    }

    #[test]
    fn the_chips_with_a_write_path_fit_the_allow_list() {
        for chip in FAN_CONTROL_CHIPS {
            assert!(chip.pwm_channels() <= NCT677X_FAN_MODE_REGISTERS.len(), "{}", chip.name());
            for index in 0..chip.pwm_channels() {
                assert!(is_permitted_fan_register(NCT677X_FAN_MODE_REGISTERS[index]));
                assert!(is_permitted_fan_register(NCT677X_MANUAL_DUTY_REGISTERS[index]));
            }
        }
    }

    #[test]
    fn reading_the_original_returns_the_duty_then_the_mode_and_writes_nothing() {
        let rig = rig();
        let mut channel = rig.channel(1);
        let original = channel.read_original().unwrap();
        assert_eq!(original.registers, [(0x109, BIOS_DUTY), (0x102, BIOS_MODE)]);
        let third = rig.channel(3).read_original().unwrap();
        assert_eq!(third.registers, [(0x309, BIOS_DUTY), (0x302, BIOS_MODE)]);
        assert!(rig.fan_writes().is_empty());
        assert_eq!(rig.locks.live_guards(), 0);
    }

    #[test]
    fn the_state_reports_the_mode_and_the_duty_read_back() {
        let rig = rig();
        let mut channel = rig.channel(1);
        let state = channel.read_state().unwrap();
        assert!(!state.manual, "SmartFan IV is not manual");
        assert!((state.duty_percent - 40.0).abs() < 0.2, "{}", state.duty_percent);
        assert!(rig.fan_writes().is_empty());
    }

    #[test]
    fn taking_manual_control_writes_the_duty_first_and_keeps_the_low_mode_bits() {
        let rig = rig();
        let mut channel = rig.channel(1);
        channel.take_manual(100.0).unwrap();
        assert_eq!(rig.fan_writes(), [(0x109, 0xFF), (0x102, 0x05)]);
        assert_eq!(rig.register(0x102), 0x05, "bits 7:4 cleared, tolerance bits 3:0 kept");
        assert!(channel.read_state().unwrap().manual);
        assert_eq!(rig.locks.live_guards(), 0);
    }

    #[test]
    fn a_duty_write_changes_only_the_manual_duty_register() {
        let rig = rig();
        let mut channel = rig.channel(1);
        channel.take_manual(40.0).unwrap();
        let before = rig.fan_writes().len();
        channel.set_duty(60.0).unwrap();
        assert_eq!(rig.fan_writes()[before..], [(0x109, 153)]);
        assert_eq!(rig.register(0x109), 153);
    }

    #[test]
    fn the_duty_conversion_covers_the_whole_range() {
        for (percent, raw) in [(0.0, 0), (20.0, 51), (40.0, 102), (60.0, 153), (100.0, 255)] {
            assert_eq!(duty_to_raw(percent).unwrap(), raw, "{percent} %");
        }
        assert_eq!(duty_to_raw(0.1).unwrap(), 0);
        assert_eq!(duty_to_raw(99.9).unwrap(), 255);
    }

    #[test]
    fn a_duty_outside_zero_to_one_hundred_is_refused_before_any_write() {
        let rig = rig();
        let mut channel = rig.channel(1);
        for bad in [-0.1, 100.1, 255.0, f64::NAN, f64::INFINITY] {
            let error = channel.take_manual(bad).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("(nct677x duty): expected a duty within 0..=100 % | received: {bad}")
            );
            assert_eq!(
                channel.set_duty(bad).unwrap_err().to_string(),
                error.to_string(),
                "(set_duty of {bad}): expected the same refusal as take_manual"
            );
        }
        assert!(rig.fan_writes().is_empty());
    }

    #[test]
    fn a_duty_write_is_refused_when_the_channel_is_not_in_manual_mode() {
        let rig = rig();
        let mut channel = rig.channel(1);
        let error = channel.set_duty(50.0).unwrap_err();
        assert_eq!(
            error.to_string(),
            "(nct677x set_duty): expected the channel in manual mode | received: fan-mode register 0x0102 = 0x45"
        );
        assert!(rig.fan_writes().is_empty());
    }

    #[test]
    fn restoring_writes_the_duty_then_the_mode_in_that_order_whatever_the_record_order() {
        let rig = rig();
        let mut channel = rig.channel(1);
        let original = channel.read_original().unwrap();
        channel.take_manual(100.0).unwrap();
        let before = rig.fan_writes().len();

        let reversed =
            ControlSnapshot { registers: original.registers.iter().rev().copied().collect() };
        channel.restore(&reversed).unwrap();
        assert_eq!(rig.fan_writes()[before..], [(0x109, BIOS_DUTY), (0x102, BIOS_MODE)]);
        assert_eq!(rig.register(0x102), BIOS_MODE);
        assert_eq!(rig.register(0x109), BIOS_DUTY);
    }

    #[test]
    fn a_record_with_any_other_register_is_refused_without_a_write() {
        let rig = rig();
        let mut channel = rig.channel(1);
        let foreign = ControlSnapshot {
            registers: vec![(0x109, BIOS_DUTY), (0x102, BIOS_MODE), (0x004, 0x00)],
        };
        let error = channel.restore(&foreign).unwrap_err();
        assert_eq!(
            error.to_string(),
            "(nct677x restore): expected only registers 0x0109 and 0x0102 of this channel | received: 0x00 for register 0x0004"
        );
        // Another channel's registers are as foreign as the output type.
        let other = ControlSnapshot { registers: vec![(0x309, 1), (0x302, 1)] };
        assert_eq!(
            channel.restore(&other).unwrap_err().to_string(),
            "(nct677x restore): expected only registers 0x0109 and 0x0102 of this channel | received: 0x01 for register 0x0309"
        );
        assert!(rig.fan_writes().is_empty());
    }

    #[test]
    fn a_record_missing_a_register_is_refused_without_a_write() {
        let rig = rig();
        let mut channel = rig.channel(1);
        let partial = ControlSnapshot { registers: vec![(0x109, BIOS_DUTY)] };
        let error = channel.restore(&partial).unwrap_err();
        assert_eq!(
            error.to_string(),
            "(nct677x restore): expected both registers 0x0109 and 0x0102 | received: [(265, 102)]"
        );
        assert!(rig.fan_writes().is_empty());
    }

    #[test]
    fn a_full_session_only_ever_writes_this_channels_two_registers() {
        let rig = rig();
        let mut channel = rig.channel(3);
        let original = channel.read_original().unwrap();
        channel.take_manual(35.0).unwrap();
        channel.set_duty(80.0).unwrap();
        channel.set_duty(100.0).unwrap();
        channel.restore(&original).unwrap();
        let writes = rig.fan_writes();
        assert!(!writes.is_empty());
        for (address, _) in &writes {
            assert!(is_permitted_fan_register(*address), "{address:#06x}");
            assert!([0x309, 0x302].contains(address), "{address:#06x} is not pwm 3's");
        }
        // The registers the fan write must never reach are as recorded.
        assert_eq!(rig.register(0x004), 0x01);
        assert_eq!(rig.register(0x621), 0x07);
        assert_eq!(rig.register(0x101), 0x37);
        // The other channels are untouched.
        assert_eq!(rig.register(0x102), BIOS_MODE);
        assert_eq!(rig.register(0x109), BIOS_DUTY);
    }

    #[test]
    fn every_operation_holds_the_isa_mutex_and_releases_it() {
        let rig = rig();
        let mut channel = rig.channel(1);
        let original = channel.read_original().unwrap();
        channel.read_state().unwrap();
        channel.take_manual(50.0).unwrap();
        channel.set_duty(60.0).unwrap();
        channel.restore(&original).unwrap();
        // Open plus five operations; a failing one releases too.
        assert_eq!(
            channel.set_duty(60.0).unwrap_err().to_string(),
            format!(
                "(nct677x set_duty): expected the channel in manual mode | received: fan-mode register 0x0102 = {BIOS_MODE:#04x}"
            )
        );
        assert_eq!(rig.locks.acquired(), vec![BusKind::Isa; 7]);
        assert_eq!(rig.locks.live_guards(), 0);
    }

    #[test]
    fn a_duplicate_handle_drives_the_same_registers_over_the_same_bus() {
        let rig = rig();
        let mut channel = rig.channel(3);
        let original = channel.read_original().unwrap();
        channel.take_manual(35.0).unwrap();
        let mut duplicate = channel.duplicate();
        duplicate.restore(&original).unwrap();
        assert_eq!(rig.register(0x302), BIOS_MODE, "the duplicate restored pwm 3's mode");
        assert_eq!(rig.register(0x309), BIOS_DUTY);
        assert_eq!(rig.locks.live_guards(), 0);
    }

    /// What a halted bus says to a write that is neither a restore nor 100 %.
    const HALTED_REFUSAL: &str =
        "(nct677x write): expected a fan bus the panic path has not halted | received: a write of ";

    #[test]
    fn a_halted_bus_refuses_a_takeover_and_any_duty_below_100_percent_on_every_handle_and_still_reads()
     {
        let rig = rig();
        let mut channel = rig.channel(1);
        let original = channel.read_original().unwrap();
        channel.take_manual(50.0).unwrap();
        let mut panic_handle = channel.duplicate();
        panic_handle.halt_bus();
        let before = rig.fan_writes().len();

        let refused = [
            ("take_manual", channel.take_manual(80.0)),
            ("set_duty", channel.set_duty(80.0)),
            ("take_manual on the duplicate", panic_handle.take_manual(80.0)),
            ("set_duty on the duplicate", panic_handle.set_duty(80.0)),
        ];
        for (what, result) in refused {
            let message = result.expect_err("a halted bus refuses the write").to_string();
            assert!(
                message.starts_with(HALTED_REFUSAL),
                "({what} on a halted bus): expected the halt named | received: {message}"
            );
        }
        assert_eq!(rig.fan_writes().len(), before, "no refused write reached the chip");
        assert!(channel.read_state().unwrap().manual, "a halted bus still reads");
        assert_eq!(rig.locks.live_guards(), 0);

        // Besides 100 % (the tests below), the restore is the write a halted
        // bus still takes: the panic path makes it on its own handle.
        panic_handle.restore(&original).unwrap();
        assert_eq!(rig.register(0x102), BIOS_MODE);
        assert_eq!(rig.register(0x109), BIOS_DUTY);
    }

    /// What a halted bus says to a write of full duty once a restore has
    /// handed the channel with duty register `register` back.
    fn handed_back_refusal(register: &str) -> String {
        format!(
            "(nct677x write): expected a fan bus the panic path has not halted | received: a write of full duty to register {register} after a restore handed the channel back to the BIOS"
        )
    }

    #[test]
    fn a_halted_bus_takes_full_duty_around_the_mutex_until_a_restore_handed_that_channel_back() {
        let rig = rig();
        let mut pwm1 = rig.channel(1);
        let mut pwm3 = rig.channel(3);
        pwm1.take_manual(40.0).unwrap();
        pwm3.take_manual(40.0).unwrap();
        rig.hold_for(&mut pwm1, 3, Duration::from_secs(2));
        pwm1.halt_bus();

        // The hook's restore failed, say: the fan is held in manual mode, and
        // raising it is what keeps it cool.
        let before = rig.fan_writes().len();
        pwm1.full_duty_without_bus_mutex().unwrap();
        assert_eq!(
            rig.fan_writes()[before..],
            [(0x109, 255)],
            "(full duty around the mutex on a halted bus): expected the one write of 100 %"
        );

        // The restore goes through, around the mutex too: pwm1 is the BIOS's.
        pwm1.restore_without_bus_mutex(&original()).unwrap();
        let after_restore = rig.fan_writes().len();
        let error = pwm1.full_duty_without_bus_mutex().unwrap_err();
        assert!(
            !error.is_contended(),
            "(full duty after the restore): expected the halt | received: {error}"
        );
        assert_eq!(
            error.to_string(),
            handed_back_refusal("0x0109"),
            "(full duty around the mutex after a restore on a halted bus)"
        );
        // The last two writes are the restore's, whose duty the BIOS keeps.
        assert_eq!(
            rig.fan_writes()[after_restore - 2..],
            [(0x109, BIOS_DUTY), (0x102, BIOS_MODE)],
            "(writes after the restore): expected none"
        );

        // Another channel of the bus that no restore has reached is still held.
        let before = rig.fan_writes().len();
        pwm3.full_duty_without_bus_mutex().unwrap();
        assert_eq!(rig.fan_writes()[before..], [(0x309, 255)]);
    }

    #[test]
    fn a_halted_bus_takes_100_percent_through_the_mutex_but_no_other_duty() {
        let rig = rig();
        let mut channel = rig.channel(1);
        channel.take_manual(40.0).unwrap();
        channel.halt_bus();

        let before = rig.fan_writes().len();
        let error = channel.set_duty(80.0).unwrap_err().to_string();
        assert_eq!(
            error,
            "(nct677x write): expected a fan bus the panic path has not halted | received: a write of 0xcc to register 0x0109 after the panic path handed the fans back",
            "(80 % on a halted bus)"
        );
        assert_eq!(rig.fan_writes().len(), before, "the refused duty wasn't written");
        channel.set_duty(100.0).unwrap();
        assert_eq!(rig.fan_writes()[before..], [(0x109, 255)], "(100 % on a halted bus)");

        // Once a restore has handed the channel back, the bus refuses it by
        // itself, before the mode would (the mode is the BIOS's again).
        channel.restore(&original()).unwrap();
        let after_restore = rig.fan_writes().len();
        assert_eq!(
            channel.set_duty(100.0).unwrap_err().to_string(),
            handed_back_refusal("0x0109"),
            "(100 % after a restore on a halted bus)"
        );
        assert_eq!(rig.fan_writes().len(), after_restore, "nothing was written");
    }

    #[test]
    fn a_bus_that_was_never_halted_keeps_its_old_answer_to_a_duty_on_a_channel_the_bios_has() {
        // Not the halt: the mode check, which is what the controller has always
        // met and reports as a problem of its own.
        let rig = rig();
        let mut channel = rig.channel(1);
        channel.take_manual(40.0).unwrap();
        channel.restore(&original()).unwrap();
        let error = channel.set_duty(100.0).unwrap_err().to_string();
        assert_eq!(
            error,
            "(nct677x set_duty): expected the channel in manual mode | received: fan-mode register 0x0102 = 0x45"
        );
    }

    #[test]
    fn halting_one_bus_leaves_another_bus_alone_while_the_panic_hook_has_not_run() {
        // The halt is per bus: only the hook's run makes the process take no
        // fan again, which the next test covers.
        let _serial = serialize_panic_hook_tests();
        let first = rig();
        first.channel(1).halt_bus();
        let second = rig();
        let mut channel = second.channel(1);
        channel.take_manual(50.0).unwrap();
        channel.set_duty(60.0).unwrap();
        assert_eq!(second.register(0x109), 153);
    }

    #[test]
    fn a_session_opened_after_the_panic_hook_ran_takes_no_channel_and_says_why() {
        let _serial = serialize_panic_hook_tests();
        let first = rig();
        let first_store = MemoryOriginalStore::default();
        let mut first_controller = controller_over(&first, &first_store);
        for _ in 0..3 {
            first_controller.tick(&readings(Some(45.0)), 1.0);
        }
        assert_eq!(first.register(0x102), 0x05, "setup: the first session holds pwm1");

        // A panic on another thread, which the process survives (an unwinding
        // build): the hook hands the first session's fans back.
        let release = first_controller.panic_release();
        install_panic_release(release.clone());
        let panicked =
            spawn_with_panic_hook(|| panic!("injected panic on a thread of the worker")).join();
        remove_panic_release(&release);
        let payload = panicked.expect_err("setup: expected the injected panic to end the thread");
        assert_eq!(
            payload.downcast_ref::<&str>(),
            Some(&"injected panic on a thread of the worker"),
            "setup: expected the thread to end on the injected panic"
        );
        assert_eq!(first.register(0x102), BIOS_MODE, "setup: the hook handed pwm1 back");

        // A plan change then opens a new session on a new bus.
        let second = rig();
        assert!(
            second.bus.lock().unwrap().halted,
            "(bus opened after the panic hook ran): expected it halted from the start"
        );
        let second_store = MemoryOriginalStore::default();
        let mut second_controller = controller_over(&second, &second_store);
        let mut events = Vec::new();
        for _ in 0..3 {
            events.extend(second_controller.tick(&readings(Some(45.0)), 1.0));
        }
        assert!(
            events.iter().any(|event| matches!(
                &event.event,
                ChannelEvent::Problem { problem: FanProblem::Halted }
            )),
            "(status of the new session): expected the stop of control reported | received: {events:?}"
        );
        assert!(
            !events.iter().any(|event| matches!(event.event, ChannelEvent::TookControl { .. })),
            "(new session): expected no takeover | received: {events:?}"
        );
        assert_eq!(second_controller.phase("pwm1"), Some(Phase::Bios));
        assert!(
            second.fan_writes().is_empty(),
            "(writes of the new session): expected none | received: {:?}",
            second.fan_writes()
        );
        assert_eq!(second.register(0x102), BIOS_MODE);
        assert!(second_store.records().is_empty(), "the record is cleared");

        let writes = second.fan_writes().len();
        let mut later = Vec::new();
        for _ in 0..20 {
            later.extend(second_controller.tick(&readings(Some(45.0)), 1.0));
        }
        assert_eq!(later, [], "(twenty ticks later): expected no events");
        assert_eq!(second.fan_writes().len(), writes, "(twenty ticks later): expected no write");
    }

    /// A replayed chip whose write of the fan-mode register of pwm 1 fails
    /// while `failing` is set, as a bus error part way through a restore.
    struct FailingModeWriteSuperIo {
        inner: ReplaySuperIo,
        failing: Arc<AtomicBool>,
    }

    impl SuperIo for FailingModeWriteSuperIo {
        fn select_slot(&mut self, slot: SuperIoSlot) -> Result<(), BusError> {
            self.inner.select_slot(slot)
        }

        fn enter_config_mode(&mut self, unlock: Unlock) -> Result<(), BusError> {
            self.inner.enter_config_mode(unlock)
        }

        fn exit_config_mode(&mut self, unlock: Unlock) -> Result<(), BusError> {
            self.inner.exit_config_mode(unlock)
        }

        fn select_logical_device(&mut self, device: u8) -> Result<(), BusError> {
            self.inner.select_logical_device(device)
        }

        fn config_read(&mut self, register: u8) -> Result<u8, BusError> {
            self.inner.config_read(register)
        }

        fn discover_io_ranges(&mut self) -> Result<(), BusError> {
            self.inner.discover_io_ranges()
        }

        fn hwm_set_index(&mut self, base: u16, index: u8) -> Result<(), BusError> {
            self.inner.hwm_set_index(base, index)
        }

        fn hwm_write_bank(&mut self, base: u16, bank: u8) -> Result<(), BusError> {
            self.inner.hwm_write_bank(base, bank)
        }

        fn hwm_read_index(&mut self, base: u16) -> Result<u8, BusError> {
            self.inner.hwm_read_index(base)
        }

        fn hwm_read_data(&mut self, base: u16) -> Result<u8, BusError> {
            self.inner.hwm_read_data(base)
        }

        fn hwm_write_fan_register(
            &mut self,
            base: u16,
            address: u16,
            value: u8,
        ) -> Result<(), BusError> {
            if address == 0x102 && self.failing.load(Ordering::SeqCst) {
                return Err(BusError::rejected(
                    "failing mode write",
                    "the fan-mode register to take the write",
                    format!("a bus error writing {value:#04x} to register {address:#06x}"),
                ));
            }
            self.inner.hwm_write_fan_register(base, address, value)
        }
    }

    /// A replayed chip whose next read of pwm 1's fan-mode register returns
    /// `wrong`, once, as a read another program disturbed does.
    struct MisreadModeSuperIo {
        inner: ReplaySuperIo,
        wrong: Arc<Mutex<Option<u8>>>,
        bank: u8,
        index: u8,
    }

    impl SuperIo for MisreadModeSuperIo {
        fn select_slot(&mut self, slot: SuperIoSlot) -> Result<(), BusError> {
            self.inner.select_slot(slot)
        }
        fn enter_config_mode(&mut self, unlock: Unlock) -> Result<(), BusError> {
            self.inner.enter_config_mode(unlock)
        }
        fn exit_config_mode(&mut self, unlock: Unlock) -> Result<(), BusError> {
            self.inner.exit_config_mode(unlock)
        }
        fn select_logical_device(&mut self, device: u8) -> Result<(), BusError> {
            self.inner.select_logical_device(device)
        }
        fn config_read(&mut self, register: u8) -> Result<u8, BusError> {
            self.inner.config_read(register)
        }
        fn discover_io_ranges(&mut self) -> Result<(), BusError> {
            self.inner.discover_io_ranges()
        }
        fn hwm_set_index(&mut self, base: u16, index: u8) -> Result<(), BusError> {
            self.index = index;
            self.inner.hwm_set_index(base, index)
        }
        fn hwm_write_bank(&mut self, base: u16, bank: u8) -> Result<(), BusError> {
            self.bank = bank;
            self.inner.hwm_write_bank(base, bank)
        }
        fn hwm_read_index(&mut self, base: u16) -> Result<u8, BusError> {
            self.inner.hwm_read_index(base)
        }
        fn hwm_read_data(&mut self, base: u16) -> Result<u8, BusError> {
            let value = self.inner.hwm_read_data(base)?;
            let mode_register = self.bank == 0x01 && self.index == 0x02;
            let mut pending = self.wrong.lock().unwrap_or_else(PoisonError::into_inner);
            let wrong = pending.take_if(|_| mode_register);
            Ok(wrong.unwrap_or(value))
        }
        fn hwm_write_fan_register(
            &mut self,
            base: u16,
            address: u16,
            value: u8,
        ) -> Result<(), BusError> {
            self.inner.hwm_write_fan_register(base, address, value)
        }
    }

    /// A rig on `fixture` and the value its next read of pwm 1's mode returns.
    fn rig_with_a_misread_mode(fixture: Fixture) -> (Rig, Arc<Mutex<Option<u8>>>) {
        let inner = ReplaySuperIo::new(fixture);
        let writes = inner.write_log();
        let wrong = Arc::default();
        let io = MisreadModeSuperIo { inner, wrong: Arc::clone(&wrong), bank: 0, index: 0 };
        (rig_over(Box::new(io), writes), wrong)
    }

    #[test]
    fn one_wrong_mode_read_during_a_stop_does_not_leave_a_manual_fan_behind() {
        for value in [0xFF, BIOS_MODE] {
            let (rig, wrong) = rig_with_a_misread_mode(chip_fixture());
            let store = MemoryOriginalStore::default();
            let mut controller = controller_over(&rig, &store);
            for _ in 0..3 {
                controller.tick(&readings(Some(45.0)), 1.0);
            }
            assert_eq!(rig.register(0x102), 0x05, "setup: pwm1 is in manual mode");

            *wrong.lock().unwrap() = Some(value);
            controller.stop();

            assert_eq!(
                rig.register(0x102),
                BIOS_MODE,
                "(stop with one mode read of {value:#04x}): expected the BIOS mode restored"
            );
            assert!(store.records().is_empty());
        }
    }

    #[test]
    fn a_manual_mode_behind_one_wrong_automatic_read_is_not_saved_as_the_original() {
        let mut fixture = chip_fixture();
        fixture.set(superio_hwm_key(SuperIoSlot::Primary, 0x01, 0x02), 0x05);
        let (rig, wrong) = rig_with_a_misread_mode(fixture);
        let mut store = MemoryOriginalStore::default();
        let saved = ControlSnapshot { registers: vec![(0x109, BIOS_DUTY), (0x102, BIOS_MODE)] };
        store.save("pwm1", &saved).unwrap();
        let mut controller = controller_over(&rig, &store);

        // The takeover's first look reads an automatic mode; the chip is in
        // manual mode by the time the original is read.
        *wrong.lock().unwrap() = Some(BIOS_MODE);
        let mut events = Vec::new();
        for _ in 0..3 {
            events.extend(controller.tick(&readings(Some(45.0)), 1.0));
        }

        assert_eq!(store.load("pwm1").unwrap(), Some(saved), "the record is kept");
        assert!(rig.fan_writes().is_empty(), "no takeover: {events:?}");
    }

    /// A rig whose write of pwm 1's fan-mode register fails while the returned
    /// flag is set.
    fn rig_with_a_failing_mode_write() -> (Rig, Arc<AtomicBool>) {
        rig_with_a_failing_mode_write_over_bios_duty(BIOS_DUTY)
    }

    /// [`rig_with_a_failing_mode_write`] on a chip whose BIOS left `bios_duty`
    /// in pwm 1's duty register. A BIOS automatic mode does not use that
    /// register as the output, so it can hold anything, 0 on a board whose fans
    /// stop.
    fn rig_with_a_failing_mode_write_over_bios_duty(bios_duty: u8) -> (Rig, Arc<AtomicBool>) {
        let mut fixture = chip_fixture();
        // The duty register and the register the duty is read back from.
        for address in [0x109u16, 0x001] {
            let key = superio_hwm_key(SuperIoSlot::Primary, (address >> 8) as u8, address as u8);
            fixture.set(key, u64::from(bios_duty));
        }
        let inner = ReplaySuperIo::new(fixture);
        let writes = inner.write_log();
        let failing = Arc::new(AtomicBool::new(false));
        let io = FailingModeWriteSuperIo { inner, failing: failing.clone() };
        (rig_over(Box::new(io), writes), failing)
    }

    /// The rig of a fan that stops under the BIOS's automatic mode (its duty
    /// register holds 0), with pwm 1 under manual control at 40 %, then another
    /// program holding the ISA mutex long enough for the two safety writes to
    /// go around it and the chip refusing every write of the fan-mode
    /// register. What a half-failed restore leaves behind is then the saved 0
    /// in the duty register of a channel still in manual mode.
    fn controlled_fan_whose_restore_fails_on_the_mode_write()
    -> (Rig, MemoryOriginalStore, FanController, Arc<AtomicBool>) {
        let (rig, failing) = rig_with_a_failing_mode_write_over_bios_duty(0);
        let store = MemoryOriginalStore::default();
        let mut controller = controller_over(&rig, &store);
        for _ in 0..3 {
            controller.tick(&readings(Some(45.0)), 1.0);
        }
        assert_eq!(rig.register(0x102), 0x05, "setup: pwm1 is in manual mode");
        assert_eq!(rig.register(0x109), 102, "setup: pwm1 follows the curve at 40 %");
        let mut other_program = rig.channel(1);
        rig.hold_for(&mut other_program, 3, Duration::from_secs(2));
        failing.store(true, Ordering::SeqCst);
        (rig, store, controller, failing)
    }

    /// pwm 1's mode and duty registers, read without the mutex that a test
    /// has another program hold.
    fn pwm1_registers_without_the_mutex(rig: &Rig) -> (u8, u8) {
        (rig.register_without_the_mutex(0x102), rig.register_without_the_mutex(0x109))
    }

    #[test]
    fn a_restore_that_fails_on_the_mode_write_is_not_recorded_as_handed_back() {
        let (rig, failing) = rig_with_a_failing_mode_write();
        let mut channel = rig.channel(1);
        let original = channel.read_original().unwrap();
        channel.take_manual(40.0).unwrap();
        channel.halt_bus();
        let before = rig.fan_writes().len();

        // The duty goes back, the mode write fails: the channel is still in
        // manual mode and the BIOS does not have it.
        failing.store(true, Ordering::SeqCst);
        let error = channel.restore(&original).unwrap_err().to_string();
        assert!(
            error.contains("a bus error writing 0x45 to register 0x0102"),
            "(restore with a failing mode write): expected the bus error | received: {error}"
        );
        failing.store(false, Ordering::SeqCst);
        assert_eq!(rig.fan_writes()[before..], [(0x109, BIOS_DUTY)], "(writes of the restore)");
        assert!(rig.register(0x102) & MODE_FIELD == 0, "setup: the channel is still manual");

        // So the fan can still be held at 100 %, which is what the controller
        // does when a restore fails (`a_restore_that_half_fails_in_a_tick...`,
        // below, drives it through `FanController::tick`).
        channel.set_duty(100.0).unwrap();
        assert_eq!(
            rig.fan_writes()[before..],
            [(0x109, BIOS_DUTY), (0x109, 255)],
            "(100 % after the failed restore): expected the one write"
        );

        // A restore that goes through is the one that hands the channel back.
        channel.restore(&original).unwrap();
        assert_eq!(
            channel.set_duty(100.0).unwrap_err().to_string(),
            handed_back_refusal("0x0109"),
            "(100 % after the restore that went through)"
        );
    }

    #[test]
    fn a_restore_that_half_fails_in_a_tick_leaves_the_fan_at_full_duty_not_at_the_saved_duty() {
        let (rig, store, mut controller, _failing) =
            controlled_fan_whose_restore_fails_on_the_mode_write();

        // A hotter reading asks for 80 %, which the held mutex refuses, so
        // the controller lets go. Its restore goes around the mutex, writes
        // the saved duty (0, which stops this fan) and fails on the mode.
        let events = controller.tick(&readings(Some(70.0)), 1.0);

        assert_eq!(
            controller.phase("pwm1"),
            Some(Phase::ReleasePending),
            "(pwm1 after a restore that failed on the mode write): expected the restore pending"
        );
        let (mode, duty) = pwm1_registers_without_the_mutex(&rig);
        assert_eq!(mode & MODE_FIELD, 0, "(pwm1 mode): expected the channel still manual");
        assert_eq!(
            duty, 255,
            "(pwm1 duty after a restore that wrote the saved 0 and failed on the mode): expected the fan held at 100 % | received: {duty:#04x}"
        );
        let writes = rig.fan_writes();
        assert_eq!(
            writes[writes.len() - 2..],
            [(0x109, 0), (0x109, 255)],
            "(last two writes): expected the restore's saved duty, then the hold at full duty"
        );
        assert!(
            events.iter().any(|event| matches!(
                &event.event,
                ChannelEvent::FailSafe { problem: FanProblem::HeldAtFullSpeed { .. } }
            )),
            "(events): expected the hold at full duty reported | received: {events:?}"
        );
        assert_eq!(store.records().len(), 1, "(store): expected the record kept for the restore");
    }

    #[test]
    fn every_retry_that_half_fails_holds_the_fan_at_full_duty_until_one_goes_through() {
        let (rig, store, mut controller, failing) =
            controlled_fan_whose_restore_fails_on_the_mode_write();
        controller.tick(&readings(Some(70.0)), 1.0);

        // The next ticks retry the restore, which writes the saved 0 again
        // over the hold and fails on the mode again.
        for round in 1..=2 {
            let before = rig.fan_writes().len();
            controller.tick(&readings(Some(70.0)), 1.0);
            let (mode, duty) = pwm1_registers_without_the_mutex(&rig);
            assert_eq!(mode & MODE_FIELD, 0, "(retry {round}, pwm1 mode): expected still manual");
            assert_eq!(
                duty, 255,
                "(retry {round}, pwm1 duty): expected the fan held at 100 % after the retry | received: {duty:#04x}"
            );
            assert_eq!(
                rig.fan_writes()[before..],
                [(0x109, 0), (0x109, 255)],
                "(retry {round}): expected the restore's saved duty, then the hold at full duty"
            );
        }

        // The chip takes the mode write and the other program lets go: the
        // restore goes through, and nothing holds the channel after it.
        failing.store(false, Ordering::SeqCst);
        rig.free_the_bus();
        let before = rig.fan_writes().len();
        let events = controller.tick(&readings(Some(70.0)), 1.0);
        assert_eq!(controller.phase("pwm1"), Some(Phase::Bios));
        assert!(
            events.iter().any(|event| matches!(event.event, ChannelEvent::Released { .. })),
            "(tick after the chip works): expected the release | received: {events:?}"
        );
        assert_eq!(rig.fan_writes()[before..], [(0x109, 0), (0x102, BIOS_MODE)]);
        assert_eq!(rig.register(0x102), BIOS_MODE);
        assert_eq!(rig.register(0x109), 0, "(pwm1 duty): expected the BIOS's own saved duty");
        assert!(store.records().is_empty(), "(store): expected the record cleared");
    }

    #[test]
    fn a_stopped_controllers_retry_that_half_fails_holds_the_fan_at_full_duty_too() {
        let (rig, _store, mut controller, _failing) =
            controlled_fan_whose_restore_fails_on_the_mode_write();

        // One attempt and the hold, as a plan change makes them.
        controller.stop_without_waiting();
        assert_eq!(controller.phase("pwm1"), Some(Phase::ReleasePending), "setup");
        assert_eq!(pwm1_registers_without_the_mutex(&rig).1, 255, "setup: held after the stop");

        controller.tick(&readings(Some(45.0)), 1.0);
        assert_eq!(
            pwm1_registers_without_the_mutex(&rig).1,
            255,
            "(pwm1 duty after the retry of a stopped controller): expected the fan held at 100 %"
        );
    }

    #[test]
    fn a_recovery_whose_restore_half_fails_leaves_the_fan_at_full_duty() {
        let (rig, failing) = rig_with_a_failing_mode_write_over_bios_duty(0);
        let store = MemoryOriginalStore::default();
        let mut crashed = controller_over(&rig, &store);
        for _ in 0..3 {
            crashed.tick(&readings(Some(45.0)), 1.0);
        }
        // Its `Drop` would hand the fan back; a crash does not get to run it.
        let _crashed = ManuallyDrop::new(crashed);
        assert_eq!(rig.register(0x102), 0x05, "setup: the crash left manual mode");

        failing.store(true, Ordering::SeqCst);
        let mut restarted = controller_over(&rig, &store);
        restarted.recover();

        assert_eq!(restarted.phase("pwm1"), Some(Phase::ReleasePending));
        assert_eq!(rig.register(0x102) & MODE_FIELD, 0, "(pwm1 mode): expected still manual");
        assert_eq!(
            rig.register(0x109),
            255,
            "(pwm1 duty after a recovery whose restore wrote the saved 0 and failed on the mode): expected the fan held at 100 %"
        );
    }

    #[test]
    fn a_channel_restored_before_the_halt_takes_no_100_percent_when_another_channel_halts_the_bus()
    {
        let rig = rig();
        let mut pwm1 = rig.channel(1);
        let mut pwm3 = rig.channel(3);
        let original = pwm1.read_original().unwrap();
        pwm1.take_manual(40.0).unwrap();
        pwm1.restore(&original).unwrap();
        // The panic path halts the bus for pwm3, which it holds.
        pwm3.take_manual(40.0).unwrap();
        pwm3.halt_bus();
        let before = rig.fan_writes().len();

        // pwm1 is the BIOS's and no restore handed it back since the halt, so
        // only the mode read stops the write: it must, since the duty register
        // is not the output in a BIOS mode.
        assert_eq!(
            pwm1.set_duty(100.0).unwrap_err().to_string(),
            "(nct677x set_duty): expected the channel in manual mode | received: fan-mode register 0x0102 = 0x45",
            "(100 % on a channel restored before the halt)"
        );

        // With the bus held long enough to go around the mutex, the normal
        // path still reports contention and writes nothing: the write without
        // the mutex is the controller's to ask for, and it asks only for a
        // channel it knows to be manual.
        rig.hold_for(&mut pwm1, 3, Duration::from_secs(2));
        let error = pwm1.set_duty(100.0).unwrap_err();
        assert!(error.is_contended(), "(100 % with the bus held): expected contention | {error}");
        assert_eq!(rig.fan_writes().len(), before, "(writes since the halt): expected none");
    }

    #[test]
    fn a_refused_takeover_writes_nothing_and_holds_no_channel_at_100_percent() {
        let rig = rig();
        let store = MemoryOriginalStore::default();
        let mut controller = controller_over(&rig, &store);
        // The panic path halted the bus before the controller took pwm1.
        rig.channel(1).halt_bus();

        let mut events = Vec::new();
        for _ in 0..3 {
            events.extend(controller.tick(&readings(Some(45.0)), 1.0));
        }

        assert_eq!(controller.phase("pwm1"), Some(Phase::Bios));
        assert!(
            rig.fan_writes().is_empty(),
            "(writes): expected none for a channel still with the BIOS | received: {:?}",
            rig.fan_writes()
        );
        assert_eq!(rig.register(0x102), BIOS_MODE, "(pwm1 mode): expected the BIOS's");
        assert!(
            !events.iter().any(|event| matches!(event.event, ChannelEvent::FailSafe { .. })),
            "(events): expected no hold at 100 % for a channel the controller never held | received: {events:?}"
        );
        assert!(
            !events.iter().any(|event| matches!(event.event, ChannelEvent::TookControl { .. })),
            "(events): expected no takeover | received: {events:?}"
        );
        assert!(store.records().is_empty(), "(store): expected the record cleared");
    }

    /// A channel that, when the controller asks for manual control, first lets
    /// the panic release run to its end: what a panic on another thread does
    /// while the controller waits for the bus lock. Its duplicates, which the
    /// panic release holds, are plain channels.
    struct PanicReleaseFirst {
        inner: Nct677xChannel,
        release: Arc<Mutex<Option<Arc<PanicRelease>>>>,
    }

    impl FanChannel for PanicReleaseFirst {
        fn read_original(&mut self) -> Result<ControlSnapshot, BusError> {
            self.inner.read_original()
        }

        fn read_state(&mut self) -> Result<ChannelState, BusError> {
            self.inner.read_state()
        }

        fn take_manual(&mut self, duty_percent: f64) -> Result<(), BusError> {
            let release = self.release.lock().unwrap_or_else(PoisonError::into_inner).take();
            if let Some(release) = release {
                assert!(release.release(), "(panic release): expected every channel restored");
            }
            self.inner.take_manual(duty_percent)
        }

        fn set_duty(&mut self, duty_percent: f64) -> Result<(), BusError> {
            self.inner.set_duty(duty_percent)
        }

        fn restore(&mut self, original: &ControlSnapshot) -> Result<(), BusError> {
            self.inner.restore(original)
        }

        fn restore_without_bus_mutex(
            &mut self,
            original: &ControlSnapshot,
        ) -> Result<(), BusError> {
            self.inner.restore_without_bus_mutex(original)
        }

        fn full_duty_without_bus_mutex(&mut self) -> Result<(), BusError> {
            self.inner.full_duty_without_bus_mutex()
        }

        fn forget_bus_contention(&mut self) {
            self.inner.forget_bus_contention();
        }

        fn bus_mutex_acquisitions(&self) -> u64 {
            self.inner.bus_mutex_acquisitions()
        }

        fn duplicate(&self) -> Box<dyn FanChannel> {
            self.inner.duplicate()
        }

        fn halt_bus(&mut self) {
            self.inner.halt_bus();
        }
    }

    #[test]
    fn a_panic_release_that_runs_before_the_takeover_leaves_the_chip_with_the_bios() {
        // The controller has saved pwm1's original and passed its last check;
        // a panic elsewhere runs its hook to the end (the chip back to the
        // BIOS registers, the record cleared); then the takeover asks for the
        // bus. It must not write: the process may abort at once, and a
        // takeover behind the restore would leave manual mode with no record.
        let rig = rig();
        let store = MemoryOriginalStore::default();
        let grant = rig.grant_board.offer("ACME", "TEST BOARD", Chip::Nct6779D).unwrap();
        let point = |temperature, duty| CurvePoint { temperature, duty };
        let curve =
            Curve::new(vec![point(30.0, 20.0), point(60.0, 60.0), point(80.0, 100.0)]).unwrap();
        let plan = ChannelPlan::new(
            grant.channel(1).unwrap(),
            curve,
            TemperatureSource::single("cpu"),
            Tuning { hysteresis: 0.0, max_rise_per_second: None, max_fall_per_second: None },
        )
        .unwrap();
        let release_slot = Arc::new(Mutex::new(None));
        let channel = PanicReleaseFirst { inner: rig.channel(1), release: release_slot.clone() };
        let mut controller = FanController::new(
            FailSafePolicy::default(),
            Box::new(store.clone()),
            vec![(plan, Box::new(channel))],
        )
        .unwrap();
        *release_slot.lock().unwrap() = Some(controller.panic_release());

        let mut events = Vec::new();
        for _ in 0..3 {
            events.extend(controller.tick(&readings(Some(45.0)), 1.0));
        }

        assert!(
            rig.fan_writes().is_empty(),
            "(writes since the controller started): expected none | received: {:?}",
            rig.fan_writes()
        );
        assert_eq!(rig.register(0x102), BIOS_MODE);
        assert_eq!(rig.register(0x109), BIOS_DUTY);
        assert!(store.records().is_empty(), "the record is cleared");
        assert_eq!(controller.phase("pwm1"), Some(Phase::Bios));
        assert!(
            events.iter().any(|event| matches!(
                &event.event,
                ChannelEvent::Problem { problem: FanProblem::Halted }
            )),
            "(status): expected the stop of control reported | received: {events:?}"
        );
        assert_eq!(rig.locks.live_guards(), 0);

        // And the controller leaves the chip alone from then on: no write
        // however many ticks follow.
        let writes = rig.fan_writes().len();
        let mut later = Vec::new();
        for _ in 0..20 {
            later.extend(controller.tick(&readings(Some(45.0)), 1.0));
        }
        assert_eq!(later, [], "(twenty ticks after the refusal): expected no events");
        assert_eq!(
            rig.fan_writes().len(),
            writes,
            "(twenty ticks after the refusal): expected no register write"
        );
        assert!(store.records().is_empty(), "(store): expected no record written again");
    }

    #[test]
    fn a_panic_on_the_fan_thread_inside_a_bus_operation_gives_up_in_time_and_hands_back_later() {
        // The hook runs on the thread that panicked inside a transaction, so
        // it holds the bus lock itself: neither the halt nor the restore can
        // get it. Both must give up within their bounds (nothing waits for a
        // lock its own thread holds), write nothing and leave the record, which
        // the next start restores.
        let rig = rig();
        let store = MemoryOriginalStore::default();
        let mut controller = controller_over(&rig, &store);
        for _ in 0..3 {
            controller.tick(&readings(Some(45.0)), 1.0);
        }
        assert_eq!(rig.register(0x102), 0x05, "setup: pwm1 is in manual mode");
        let release = controller.panic_release();
        let writes = rig.fan_writes().len();

        let in_the_transaction = rig.bus.lock().unwrap();
        let started = Instant::now();
        assert!(
            !release.release(),
            "(panic path with the bus lock held by its own thread): expected the hand-back to be reported as not done"
        );
        let waited = started.elapsed();
        assert!(
            waited < Duration::from_secs(2),
            "(panic path with the bus lock held by its own thread): expected the halt and the restore to give up within 2 s | received: {waited:?}"
        );
        assert!(
            !in_the_transaction.halted,
            "(bus): expected no halt without the lock, which a halt takes"
        );
        drop(in_the_transaction);
        assert_eq!(rig.fan_writes().len(), writes, "nothing was written");
        assert_eq!(store.records().len(), 1, "the record stays for the next start");

        // The lock is free again: the same release now halts and restores.
        assert!(release.release(), "(panic path, bus lock free): expected every channel restored");
        assert!(rig.bus.lock().unwrap().halted, "(bus): expected the halt after the second try");
        assert_eq!(rig.register(0x102), BIOS_MODE);
        assert_eq!(rig.register(0x109), BIOS_DUTY);
        assert!(store.records().is_empty(), "the record is cleared");
        assert_eq!(rig.locks.live_guards(), 0);
    }

    #[test]
    fn an_operation_gives_up_on_a_bus_its_own_thread_holds_instead_of_waiting_forever() {
        // The panic hook runs on the thread that panicked inside an operation,
        // so the bus lock it needs may be held by the hook's own thread.
        let rig = rig();
        let mut channel = rig.channel(1);
        let original = channel.read_original().unwrap();
        let held_by_this_thread = rig.bus.lock().unwrap();

        let started = Instant::now();
        let error = channel.restore(&original).unwrap_err().to_string();
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
        assert!(
            error.contains("the fan bus free within 250 ms")
                && error.contains("a lock still held by another operation"),
            "{error}"
        );
        drop(held_by_this_thread);
        assert!(rig.fan_writes().is_empty(), "nothing was written while the bus was held");
        channel.restore(&original).unwrap();
    }

    #[test]
    fn a_bus_held_by_another_program_stops_the_operation_before_any_write() {
        // A bus opened, then held elsewhere: the channel reports contention
        // and writes nothing, so the controller retries on the next tick.
        let catalog = BoardCatalog::parse("test", BOARD).unwrap();
        let grant = catalog.offer("ACME", "TEST BOARD", Chip::Nct6779D).unwrap();
        let io = ReplaySuperIo::new(chip_fixture());
        let writes = io.write_log();
        let bus = {
            // Open with a free lock, then swap nothing: contention is modelled
            // by a second bus whose lock is held from the start.
            let locks = Arc::new(FakeBusLocks::free());
            Nct677xFanBus::open(&detected(Chip::Nct6779D), &grant, Box::new(io), locks).unwrap()
        };
        let held = Arc::new(Mutex::new(Nct677xFanBus {
            io: Box::new(ReplaySuperIo::new(chip_fixture())),
            locks: Arc::new(FakeBusLocks::held_by_another_program(&[BusKind::Isa])),
            base: BASE,
            chip: Chip::Nct6779D,
            clock: Box::new(SystemClock),
            contention: None,
            acquisitions: 0,
            halted: false,
            handed_back: BTreeSet::new(),
        }));
        let mut channel = Nct677xChannel::new(held, grant.channel(1).unwrap()).unwrap();
        let before = writes.lock().unwrap().len();
        for result in [
            channel.take_manual(50.0),
            channel.set_duty(50.0),
            channel.restore(&ControlSnapshot { registers: vec![(0x109, 1), (0x102, 1)] }),
        ] {
            assert!(result.unwrap_err().is_contended());
        }
        assert!(channel.read_original().unwrap_err().is_contended());
        assert!(channel.read_state().unwrap_err().is_contended());
        assert_eq!(writes.lock().unwrap().len(), before, "no write reached the chip");
        drop(bus);
    }

    // -- With the controller, on the replay bus ----------------------------

    /// An in-memory original store, shared by clones.
    #[derive(Clone, Default)]
    struct MemoryOriginalStore(Arc<Mutex<Vec<(String, ControlSnapshot)>>>);

    impl MemoryOriginalStore {
        /// The records, also after a test thread panicked while holding them,
        /// so that a store method never panics inside its `Result`.
        fn records(&self) -> MutexGuard<'_, Vec<(String, ControlSnapshot)>> {
            self.0.lock().unwrap_or_else(PoisonError::into_inner)
        }
    }

    impl OriginalStore for MemoryOriginalStore {
        fn load(&mut self, channel: &str) -> Result<Option<ControlSnapshot>, StoreError> {
            let records = self.records();
            Ok(records.iter().find(|(id, _)| id == channel).map(|(_, record)| record.clone()))
        }

        fn save(&mut self, channel: &str, original: &ControlSnapshot) -> Result<(), StoreError> {
            self.records().push((channel.to_owned(), original.clone()));
            Ok(())
        }

        fn clear(&mut self, channel: &str) -> Result<(), StoreError> {
            self.records().retain(|(id, _)| id != channel);
            Ok(())
        }

        fn channels(&mut self) -> Result<Vec<String>, StoreError> {
            Ok(self.records().iter().map(|(id, _)| id.clone()).collect())
        }
    }

    fn readings(cpu: Option<f64>) -> Readings {
        [("cpu".to_owned(), cpu)].into_iter().collect()
    }

    fn controller_over(rig: &Rig, store: &MemoryOriginalStore) -> FanController {
        let grant = rig.grant_board.offer("ACME", "TEST BOARD", Chip::Nct6779D).unwrap();
        let point = |temperature, duty| CurvePoint { temperature, duty };
        let curve =
            Curve::new(vec![point(30.0, 20.0), point(60.0, 60.0), point(80.0, 100.0)]).unwrap();
        let plan = ChannelPlan::new(
            grant.channel(1).unwrap(),
            curve,
            TemperatureSource::single("cpu"),
            Tuning { hysteresis: 0.0, max_rise_per_second: None, max_fall_per_second: None },
        )
        .unwrap();
        FanController::new(
            FailSafePolicy::default(),
            Box::new(store.clone()),
            vec![(plan, Box::new(rig.channel(1)))],
        )
        .unwrap()
    }

    #[test]
    fn the_controller_takes_a_replayed_chip_over_fails_safe_and_hands_it_back() {
        let rig = rig();
        let store = MemoryOriginalStore::default();
        let mut controller = controller_over(&rig, &store);

        // Three good ticks take control at the curve's duty for 45 °C: 40 %.
        let mut events = Vec::new();
        for _ in 0..3 {
            events.extend(controller.tick(&readings(Some(45.0)), 1.0));
        }
        assert!(
            matches!(events[0].event, ChannelEvent::TookControl { duty } if (duty - 40.0).abs() < 1e-9)
        );
        assert_eq!(rig.register(0x102), 0x05);
        assert_eq!(rig.register(0x109), 102);
        assert_eq!(store.0.lock().unwrap().len(), 1, "the original is stored");

        // The sensor fails: 100 %.
        controller.tick(&readings(None), 1.0);
        assert_eq!(rig.register(0x109), 0xFF);

        // Stop: the BIOS registers are back and the record is gone.
        controller.stop();
        assert_eq!(rig.register(0x102), BIOS_MODE);
        assert_eq!(rig.register(0x109), BIOS_DUTY);
        assert!(store.0.lock().unwrap().is_empty());
        assert_eq!(rig.locks.live_guards(), 0);
    }

    #[test]
    fn dropping_the_controller_returns_a_replayed_chip_to_the_bios() {
        let rig = rig();
        let store = MemoryOriginalStore::default();
        let mut controller = controller_over(&rig, &store);
        for _ in 0..3 {
            controller.tick(&readings(Some(45.0)), 1.0);
        }
        assert_eq!(rig.register(0x102), 0x05);
        drop(controller);
        assert_eq!(rig.register(0x102), BIOS_MODE);
        assert_eq!(rig.register(0x109), BIOS_DUTY);
    }

    #[test]
    fn a_restart_on_a_replayed_chip_restores_the_stored_bios_mode() {
        let rig = rig();
        let store = MemoryOriginalStore::default();
        let mut crashed = controller_over(&rig, &store);
        for _ in 0..3 {
            crashed.tick(&readings(Some(45.0)), 1.0);
        }
        // Its `Drop` would hand the fans back; a crash does not get to run it.
        let _crashed = ManuallyDrop::new(crashed);
        assert_eq!(rig.register(0x102), 0x05, "the crash left manual mode");

        let mut restarted = controller_over(&rig, &store);
        restarted.recover();
        assert_eq!(rig.register(0x102), BIOS_MODE);
        assert_eq!(rig.register(0x109), BIOS_DUTY);
    }

    // -- A bus another program won't release (decision 36) ------------------

    impl Rig {
        /// The value of a register in the replayed chip, read without the
        /// mutex so it works while a test holds the bus.
        fn register_without_the_mutex(&self, address: u16) -> u8 {
            self.bus.lock().unwrap().transaction().read(address).unwrap()
        }

        fn hold_the_bus(&self) {
            self.locks.set_held_by_another_program(&[BusKind::Isa]);
        }

        fn free_the_bus(&self) {
            self.locks.set_held_by_another_program(&[]);
        }

        /// One attempt at the mutex that finds it held, `after` the last.
        fn failed_attempt(&self, channel: &mut Nct677xChannel, after: Duration) {
            self.clock.advance(after);
            let error = channel.read_state().expect_err("the bus is held, so the read is refused");
            assert!(error.is_contended(), "(held bus): expected contention | received: {error}");
        }

        /// Holds the bus and makes `attempts` failed attempts, the first at
        /// time zero and the others `gap` apart.
        fn hold_for(&self, channel: &mut Nct677xChannel, attempts: u32, gap: Duration) {
            self.hold_the_bus();
            for index in 0..attempts {
                self.failed_attempt(channel, if index == 0 { Duration::ZERO } else { gap });
            }
        }
    }

    const ORIGINAL: [(u16, u8); 2] = [(0x109, BIOS_DUTY), (0x102, BIOS_MODE)];

    fn original() -> ControlSnapshot {
        ControlSnapshot { registers: ORIGINAL.to_vec() }
    }

    #[test]
    fn a_restore_without_the_mutex_is_refused_while_no_contention_has_been_seen() {
        let rig = rig();
        let mut channel = rig.channel(1);
        channel.take_manual(50.0).unwrap();
        let before = rig.fan_writes().len();
        rig.hold_the_bus();
        // The bus is held, but this handle has not tried it: nothing says
        // for how long.
        rig.clock.advance(Duration::from_secs(60));
        let error = channel.restore_without_bus_mutex(&original()).unwrap_err();
        assert!(error.is_contended(), "{error}");
        assert_eq!(rig.fan_writes().len(), before, "nothing was written");
    }

    #[test]
    fn a_restore_without_the_mutex_is_refused_before_the_limit_and_allowed_at_it() {
        let rig = rig();
        let mut channel = rig.channel(1);
        channel.take_manual(50.0).unwrap();
        let before = rig.fan_writes().len();
        // Attempts at 0 s, 1 s and 2.9 s: three of them, but 100 ms short.
        rig.hold_the_bus();
        rig.failed_attempt(&mut channel, Duration::ZERO);
        rig.failed_attempt(&mut channel, Duration::from_secs(1));
        rig.failed_attempt(&mut channel, Duration::from_millis(1900));
        let error = channel.restore_without_bus_mutex(&original()).unwrap_err();
        assert!(error.is_contended(), "(bypass at 2.9 s): expected contention | received: {error}");
        assert_eq!(rig.fan_writes().len(), before, "nothing was written before the limit");

        rig.failed_attempt(&mut channel, Duration::from_millis(100));
        channel.restore_without_bus_mutex(&original()).unwrap();
        assert_eq!(rig.fan_writes()[before..], [(0x109, BIOS_DUTY), (0x102, BIOS_MODE)]);
        assert_eq!(rig.register_without_the_mutex(0x102), BIOS_MODE);
    }

    #[test]
    fn a_long_gap_between_two_attempts_is_not_a_run_of_contention() {
        let rig = rig();
        let mut channel = rig.channel(1);
        rig.hold_for(&mut channel, 2, Duration::from_secs(600));
        let error = channel.restore_without_bus_mutex(&original()).unwrap_err();
        assert!(
            error.is_contended(),
            "(two attempts ten minutes apart): expected contention | received: {error}"
        );
        assert!(rig.fan_writes().is_empty());
    }

    #[test]
    fn the_longest_gap_inside_a_run_is_a_worker_step_and_a_bus_wait() {
        assert_eq!(MUTEX_RUN_MAX_GAP, Duration::from_millis(2100));
    }

    #[test]
    fn a_run_with_a_gap_over_the_limit_starts_again_after_it() {
        let rig = rig();
        let mut channel = rig.channel(1);
        // Four attempts spanning 4.2 s, so the old rule (count and span only)
        // would allow the write; but the 2.2 s between the second and the
        // third is longer than a worker step plus a bus wait: the bus was
        // not looked at in between.
        rig.hold_the_bus();
        rig.failed_attempt(&mut channel, Duration::ZERO);
        rig.failed_attempt(&mut channel, Duration::from_secs(1));
        rig.failed_attempt(&mut channel, Duration::from_millis(2200));
        rig.failed_attempt(&mut channel, Duration::from_secs(1));
        let error = channel.restore_without_bus_mutex(&original()).unwrap_err();
        assert!(
            error.is_contended(),
            "(3 attempts, one 2.2 s gap): expected contention | received: {error}"
        );
        assert!(rig.fan_writes().is_empty(), "nothing was written");

        // The run that began after the gap goes on to count: attempts at
        // 3.2 s, 4.2 s, 5.2 s and 6.3 s span 3.1 s.
        rig.failed_attempt(&mut channel, Duration::from_secs(1));
        let error = channel.restore_without_bus_mutex(&original()).unwrap_err();
        assert!(
            error.is_contended(),
            "(new run at 2.0 s): expected contention | received: {error}"
        );
        rig.failed_attempt(&mut channel, Duration::from_millis(1100));
        channel.restore_without_bus_mutex(&original()).unwrap();
    }

    #[test]
    fn a_run_whose_gaps_are_all_at_the_limit_still_allows_the_write() {
        let rig = rig();
        let mut channel = rig.channel(1);
        rig.hold_for(&mut channel, 3, MUTEX_RUN_MAX_GAP);
        channel.restore_without_bus_mutex(&original()).unwrap();
        assert_eq!(rig.register_without_the_mutex(0x102), BIOS_MODE);
    }

    #[test]
    fn a_run_that_nothing_has_extended_for_longer_than_the_limit_no_longer_allows_the_write() {
        let rig = rig();
        let mut channel = rig.channel(1);
        rig.hold_for(&mut channel, 4, Duration::from_secs(1));
        // The machine slept, or the worker stood still: no attempt since.
        rig.clock.advance(MUTEX_RUN_MAX_GAP + Duration::from_millis(1));
        let error = channel.restore_without_bus_mutex(&original()).unwrap_err();
        assert!(
            error.is_contended(),
            "(a run last extended 2.101 s ago): expected contention | received: {error}"
        );
        assert!(rig.fan_writes().is_empty());
    }

    #[test]
    fn forgetting_the_contention_ends_the_run() {
        let rig = rig();
        let mut channel = rig.channel(1);
        rig.hold_for(&mut channel, 4, Duration::from_secs(1));
        channel.forget_bus_contention();
        let error = channel.restore_without_bus_mutex(&original()).unwrap_err();
        assert!(
            error.is_contended(),
            "(a run forgotten at its end): expected contention | received: {error}"
        );
        assert!(rig.fan_writes().is_empty());
    }

    #[test]
    fn the_bus_counts_the_attempts_that_get_the_mutex_and_no_other() {
        let rig = rig();
        let mut channel = rig.channel(1);
        let opened = channel.bus_mutex_acquisitions();
        let mut other_channel = rig.channel(3);
        channel.read_state().unwrap();
        other_channel.read_state().unwrap();
        assert_eq!(
            channel.bus_mutex_acquisitions(),
            opened + 2,
            "(two reads on two channels): expected both counted on the shared bus"
        );

        rig.hold_for(&mut channel, 3, Duration::from_secs(2));
        assert_eq!(
            channel.bus_mutex_acquisitions(),
            opened + 2,
            "(three refused attempts): expected none counted"
        );
        channel.restore_without_bus_mutex(&original()).unwrap();
        assert_eq!(
            channel.bus_mutex_acquisitions(),
            opened + 2,
            "(a write without the mutex): expected none counted"
        );

        rig.free_the_bus();
        channel.read_state().unwrap();
        assert_eq!(channel.bus_mutex_acquisitions(), opened + 3);
    }

    #[test]
    fn an_attempt_that_gets_the_mutex_ends_the_run_of_contention() {
        let rig = rig();
        let mut channel = rig.channel(1);
        // Four attempts over six seconds: enough, had the bus stayed held.
        rig.hold_for(&mut channel, 4, Duration::from_secs(2));
        rig.free_the_bus();
        channel.read_state().unwrap();
        rig.hold_the_bus();
        rig.failed_attempt(&mut channel, Duration::from_millis(100));
        rig.failed_attempt(&mut channel, Duration::from_millis(100));
        rig.failed_attempt(&mut channel, Duration::from_millis(100));
        let error = channel.restore_without_bus_mutex(&original()).unwrap_err();
        assert!(
            error.is_contended(),
            "(a new run after the bus was free): expected contention | received: {error}"
        );
        assert!(rig.fan_writes().is_empty());
    }

    #[test]
    fn full_duty_without_the_mutex_writes_only_the_duty_register() {
        let rig = rig();
        let mut channel = rig.channel(3);
        channel.take_manual(40.0).unwrap();
        let before = rig.fan_writes().len();
        rig.hold_for(&mut channel, 3, Duration::from_secs(2));
        channel.full_duty_without_bus_mutex().unwrap();
        assert_eq!(rig.fan_writes()[before..], [(0x309, 0xFF)]);
        assert_eq!(rig.locks.live_guards(), 0);
        assert_eq!(
            rig.locks.acquired(),
            vec![BusKind::Isa; 2],
            "(mutex acquisitions): expected open and take_manual, and none for the write without the mutex"
        );
    }

    #[test]
    fn full_duty_without_the_mutex_is_refused_before_the_limit() {
        let rig = rig();
        let mut channel = rig.channel(3);
        rig.hold_for(&mut channel, 3, Duration::from_millis(500));
        let error = channel.full_duty_without_bus_mutex().unwrap_err();
        assert!(error.is_contended(), "{error}");
        assert!(rig.fan_writes().is_empty());
    }

    #[test]
    fn a_curve_duty_a_takeover_and_the_reads_stay_refused_after_the_limit() {
        let rig = rig();
        let mut channel = rig.channel(1);
        channel.take_manual(40.0).unwrap();
        rig.hold_for(&mut channel, 3, Duration::from_secs(2));
        let before = rig.fan_writes().len();
        for (what, result) in [
            ("set_duty", channel.set_duty(80.0)),
            ("take_manual", channel.take_manual(80.0)),
            ("restore", channel.restore(&original())),
            ("read_state", channel.read_state().map(|_| ())),
            ("read_original", channel.read_original().map(|_| ())),
        ] {
            let error = result.expect_err("a held bus refuses the normal path");
            assert!(
                error.is_contended(),
                "({what} after the limit): expected contention | received: {error}"
            );
        }
        assert_eq!(rig.fan_writes().len(), before, "no normal operation went around the mutex");
    }

    #[test]
    fn a_restore_without_the_mutex_still_refuses_a_record_that_is_not_the_channels() {
        let rig = rig();
        let mut channel = rig.channel(1);
        rig.hold_for(&mut channel, 3, Duration::from_secs(2));
        let foreign = ControlSnapshot { registers: vec![(0x109, 1), (0x102, 1), (0x004, 0)] };
        let error = channel.restore_without_bus_mutex(&foreign).unwrap_err();
        assert!(!error.is_contended(), "(foreign record): expected a rejection | {error}");
        assert!(rig.fan_writes().is_empty());
    }

    #[test]
    fn the_controller_hands_a_fan_back_through_a_bus_held_for_four_seconds() {
        let rig = rig();
        let store = MemoryOriginalStore::default();
        let mut controller = controller_over(&rig, &store);
        for _ in 0..3 {
            controller.tick(&readings(Some(45.0)), 1.0);
        }
        assert_eq!(rig.register(0x102), 0x05, "setup: the controller holds the fan");

        // A program takes the mutex and never lets go. The next curve write
        // fails and so does the restore that follows it (two attempts at 0 s).
        rig.hold_the_bus();
        controller.tick(&readings(Some(70.0)), 1.0);
        assert_eq!(controller.phase("pwm1"), Some(Phase::ReleasePending));

        // Two seconds on, the retry is the third attempt: not long enough.
        rig.clock.advance(Duration::from_secs(2));
        controller.tick(&readings(Some(70.0)), 2.0);
        assert_eq!(controller.phase("pwm1"), Some(Phase::ReleasePending));
        assert_eq!(rig.register_without_the_mutex(0x102), 0x05, "still in manual mode");

        // Four seconds on: handed back without the mutex, and it says so.
        rig.clock.advance(Duration::from_secs(2));
        let events = controller.tick(&readings(Some(70.0)), 2.0);
        assert_eq!(controller.phase("pwm1"), Some(Phase::Bios), "{events:?}");
        assert_eq!(rig.register_without_the_mutex(0x102), BIOS_MODE);
        assert_eq!(rig.register_without_the_mutex(0x109), BIOS_DUTY);
        assert!(store.records().is_empty(), "the record is cleared");
        assert!(
            events.iter().any(|event| matches!(
                &event.event,
                ChannelEvent::Problem { problem: FanProblem::HandedBackWithoutBus }
            )),
            "(status): expected the hand-back to name the other program | {events:?}"
        );
        assert_eq!(rig.locks.live_guards(), 0);
    }

    #[test]
    fn the_controller_leaves_a_fan_alone_when_the_bus_comes_back_before_the_limit() {
        let rig = rig();
        let store = MemoryOriginalStore::default();
        let mut controller = controller_over(&rig, &store);
        for _ in 0..3 {
            controller.tick(&readings(Some(45.0)), 1.0);
        }
        rig.hold_the_bus();
        controller.tick(&readings(Some(70.0)), 1.0);
        rig.clock.advance(Duration::from_secs(2));
        controller.tick(&readings(Some(70.0)), 2.0);
        rig.free_the_bus();
        rig.clock.advance(Duration::from_secs(2));
        let events = controller.tick(&readings(Some(70.0)), 2.0);

        assert_eq!(controller.phase("pwm1"), Some(Phase::Bios), "handed back normally");
        assert!(
            events.iter().all(|event| !matches!(event.event, ChannelEvent::Problem { .. })),
            "(status): expected no mention of a bypassed bus | {events:?}"
        );
    }
}
