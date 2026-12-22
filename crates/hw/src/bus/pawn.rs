//! The bus traits implemented on PawnIO modules.
//!
//! Each type wraps an [`Executor`] that already holds the right module
//! (`IntelMSR` or `AMDFamily17` for [`PawnMsr`], `AMDFamily17` for
//! [`PawnSmn`], `LpcIO` for [`PawnSuperIo`], `SmbusI801` or `SmbusPIIX4` for
//! [`PawnSmbus`], `IntelPCHThermal` for [`PawnPchThermal`]). Tests drive them with a scripted executor and assert the
//! exact driver calls, which is how the "reads only" rule is checked at the
//! lowest level.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::{Arc, mpsc};

use syspilot_pawnio::Executor;
use windows_sys::Win32::System::Kernel::PROCESSOR_NUMBER;
use windows_sys::Win32::System::SystemInformation::GROUP_AFFINITY;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcessorNumberEx, GetCurrentThread, SetThreadGroupAffinity, SwitchToThread,
};

#[cfg(feature = "spd-paging")]
use super::SPD_PAGE_SELECT_ADDRESSES;
#[cfg(feature = "fan-control")]
use super::is_permitted_fan_register;
use super::{
    BusError, LogicalCpu, Msr, PchReading, PchRoute, PchThermal, SMN_THERMAL_BLOCK, Smbus, Smn,
    SuperIo, SuperIoSlot, Unlock, is_permitted_bank, is_permitted_smn_address,
};

/// The thread and processor calls [`ThreadPin`] makes, behind a trait so the
/// pin's failure paths run against `FakeProcessorScheduler` in the tests.
trait ProcessorScheduler: Send {
    /// Sets the calling thread's affinity and returns the one it had, or the
    /// Win32 error code.
    fn set_affinity(&mut self, target: GROUP_AFFINITY) -> Result<GROUP_AFFINITY, u32>;

    /// The processor the calling thread is running on right now.
    fn current_processor(&mut self) -> LogicalCpu;

    /// Gives up the rest of the thread's time slice.
    fn switch_to_thread(&mut self);
}

/// The real calls, on the calling thread.
struct SystemProcessorScheduler;

impl ProcessorScheduler for SystemProcessorScheduler {
    fn set_affinity(&mut self, target: GROUP_AFFINITY) -> Result<GROUP_AFFINITY, u32> {
        let mut previous = GROUP_AFFINITY { Mask: 0, Group: 0, Reserved: [0; 3] };
        // SAFETY: `GetCurrentThread` has no preconditions; it returns a pseudo
        // handle for the calling thread, which needs no closing.
        let thread = unsafe { GetCurrentThread() };
        // SAFETY: `thread` is that always-valid pseudo handle; both pointers
        // refer to live `GROUP_AFFINITY` values.
        let set = unsafe { SetThreadGroupAffinity(thread, &target, &mut previous) };
        if set == 0 {
            return Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(0) as u32);
        }
        Ok(previous)
    }

    fn current_processor(&mut self) -> LogicalCpu {
        let mut number = PROCESSOR_NUMBER { Group: 0, Number: 0, Reserved: 0 };
        // SAFETY: `number` is a live out-pointer; the call cannot fail.
        unsafe { GetCurrentProcessorNumberEx(&mut number) };
        LogicalCpu { group: number.Group, index: number.Number }
    }

    fn switch_to_thread(&mut self) {
        // SAFETY: `SwitchToThread` has no preconditions. Its result only says
        // whether another thread was ready, which does not matter here.
        unsafe { SwitchToThread() };
    }
}

/// What a failed restore reports as the operation, so a log line tells it
/// apart from a failed pin.
const RESTORE_OPERATION: &str = "SetThreadGroupAffinity (restoring the previous affinity)";

/// Pins the calling thread to one logical processor. [`ThreadPin::release`]
/// restores the previous affinity, which only a failed pin needs: a reader
/// thread keeps its pin until it ends.
///
/// There is no `Drop`: every path that wants the affinity back calls
/// `release`, which is also where a failed restore is reported.
#[must_use = "release the pin to restore the affinity"]
struct ThreadPin {
    previous: GROUP_AFFINITY,
}

impl ThreadPin {
    /// Pins the thread to `cpu` and checks it runs there. A mismatch restores
    /// the affinity before returning the error.
    fn to(scheduler: &mut dyn ProcessorScheduler, cpu: LogicalCpu) -> Result<Self, BusError> {
        let previous = scheduler.set_affinity(Self::affinity_of(cpu)).map_err(Self::os_error)?;
        let pin = Self { previous };
        match Self::confirm_running_on(scheduler, cpu) {
            Ok(()) => Ok(pin),
            // A failed restore is the worse news (the thread stays pinned),
            // so it wins over the mismatch.
            Err(mismatch) => pin.release(scheduler).and(Err(mismatch)),
        }
    }

    /// Restores the affinity the thread had before the pin.
    fn release(self, scheduler: &mut dyn ProcessorScheduler) -> Result<(), BusError> {
        scheduler
            .set_affinity(self.previous)
            .map(|_| ())
            .map_err(|win32| BusError::Os { operation: RESTORE_OPERATION, win32 })
    }

    /// Checks that the thread runs on `cpu`, giving it one `SwitchToThread`
    /// to get there. The reads that follow are only valid on that processor.
    ///
    /// `SetThreadAffinityMask` documents that a thread whose processor falls
    /// outside the new mask "is rescheduled on one of the allowable
    /// processors", and its page says nothing about when. The page of
    /// `SetThreadGroupAffinity` doesn't mention rescheduling at all. So the
    /// move is not assumed to be done when the call returns.
    ///
    /// <https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-setthreadaffinitymask>
    /// <https://learn.microsoft.com/en-us/windows/win32/api/processtopologyapi/nf-processtopologyapi-setthreadgroupaffinity>
    fn confirm_running_on(
        scheduler: &mut dyn ProcessorScheduler,
        cpu: LogicalCpu,
    ) -> Result<(), BusError> {
        if scheduler.current_processor() != cpu {
            scheduler.switch_to_thread();
            let after_switch = scheduler.current_processor();
            if after_switch != cpu {
                return Err(BusError::rejected(
                    "SetThreadGroupAffinity",
                    format!("the thread running on processor {}:{}", cpu.group, cpu.index),
                    format!(
                        "processor {}:{} after one SwitchToThread",
                        after_switch.group, after_switch.index
                    ),
                ));
            }
        }
        Ok(())
    }

    fn affinity_of(cpu: LogicalCpu) -> GROUP_AFFINITY {
        GROUP_AFFINITY { Mask: cpu.mask(), Group: cpu.group, Reserved: [0; 3] }
    }

    fn os_error(win32: u32) -> BusError {
        BusError::Os { operation: "SetThreadGroupAffinity", win32 }
    }
}

/// The scheduler a reader thread uses, made for the processor it serves.
type SchedulerFactory = Arc<dyn Fn(LogicalCpu) -> Box<dyn ProcessorScheduler> + Send + Sync>;

/// Stack reserve of a reader thread. A read is one driver call and a few
/// small buffers; Rust's default of 2 MiB would reserve 56 MiB of address
/// space for a 28-thread machine for nothing.
const READER_STACK_BYTES: usize = 256 * 1024;

/// The results of one reader thread's registers, tagged with the slot of the
/// plan they belong to.
type ReadReply = (usize, Vec<Result<u64, BusError>>);

/// What a reader thread is asked to read.
struct ReadJob {
    /// Position of the job in the `read_many` that sent it.
    slot: usize,
    /// Registers to read, in order.
    registers: Vec<u32>,
    reply: mpsc::Sender<ReadReply>,
}

/// One thread pinned to one logical processor, waiting for jobs.
///
/// The thread pins itself when its first job arrives, so the move to a parked
/// core (the slow part of a per-read move, decision 84) happens once, in parallel with the other readers, and never on the sampling
/// thread. The pin is kept until the thread ends. A pin that fails (or lands
/// elsewhere) answers that job with the error and is tried again with the
/// next one, as the single read did.
struct PinnedReader {
    /// `None` only while dropping, so the thread sees its channel close.
    jobs: Option<mpsc::Sender<ReadJob>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl PinnedReader {
    fn spawn(
        cpu: LogicalCpu,
        module: Arc<dyn Executor>,
        scheduler: Box<dyn ProcessorScheduler>,
    ) -> Result<Self, BusError> {
        let (jobs, inbox) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name(format!("syspilot-msr-{}-{}", cpu.group, cpu.index))
            .stack_size(READER_STACK_BYTES)
            .spawn(move || Self::serve(cpu, &*module, scheduler, &inbox))
            .map_err(|error| {
                BusError::rejected(
                    "pinned reader thread",
                    format!("a thread for processor {}:{}", cpu.group, cpu.index),
                    error.to_string(),
                )
            })?;
        Ok(Self { jobs: Some(jobs), thread: Some(thread) })
    }

    /// The thread's loop: blocks on the inbox, so it costs nothing between
    /// samples, and ends when the sender is dropped.
    fn serve(
        cpu: LogicalCpu,
        module: &dyn Executor,
        mut scheduler: Box<dyn ProcessorScheduler>,
        inbox: &mpsc::Receiver<ReadJob>,
    ) {
        let mut pinned = false;
        for job in inbox {
            let placed = if pinned {
                Ok(())
            } else {
                ThreadPin::to(&mut *scheduler, cpu).map(|_kept_until_the_thread_ends| pinned = true)
            };
            let values = job
                .registers
                .iter()
                .map(|&register| match &placed {
                    // A failed pin leaves the thread elsewhere: never read there.
                    Err(error) => Err(error.clone()),
                    Ok(()) => module
                        .execute_scalar("ioctl_read_msr", &[u64::from(register)])
                        .map_err(BusError::from),
                })
                .collect();
            // The caller may have stopped waiting; nothing to do then.
            let _ = job.reply.send((job.slot, values));
        }
    }

    /// Whether the job reached the thread.
    fn send(&self, job: ReadJob) -> bool {
        self.jobs.as_ref().is_some_and(|jobs| jobs.send(job).is_ok())
    }
}

impl Drop for PinnedReader {
    fn drop(&mut self) {
        // Closing the channel ends the loop; the join returns once a read in
        // progress is done, so no thread outlives the bus.
        self.jobs = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The error for a reader that went away before it answered.
fn reader_ended(cpu: LogicalCpu) -> BusError {
    BusError::rejected(
        "pinned reader thread",
        format!("an answer from the thread of processor {}:{}", cpu.group, cpu.index),
        "the thread ended",
    )
}

/// `ioctl_read_msr` on threads pinned to the target processors.
///
/// The driver module reads on whichever processor runs the call, so each
/// logical processor read gets one thread, pinned once and kept until the
/// `PawnMsr` is dropped. The first read of a processor starts its thread;
/// a processor nothing asks for never gets one. [`Msr::read_many`] hands each
/// thread its registers and waits for all of them, so the sampling thread
/// never moves between processors.
pub struct PawnMsr {
    module: Arc<dyn Executor>,
    schedulers: SchedulerFactory,
    readers: HashMap<LogicalCpu, PinnedReader>,
}

impl PawnMsr {
    /// Wraps a handle holding `IntelMSR` or `AMDFamily17`.
    pub fn new(module: Arc<dyn Executor>) -> Self {
        Self::with_schedulers(module, Arc::new(|_| Box::new(SystemProcessorScheduler)))
    }

    fn with_schedulers(module: Arc<dyn Executor>, schedulers: SchedulerFactory) -> Self {
        Self { module, schedulers, readers: HashMap::new() }
    }

    /// Hands `job` to the reader of `cpu`, starting the reader when there is none.
    fn dispatch(&mut self, cpu: LogicalCpu, job: ReadJob) -> Result<(), BusError> {
        let reader = match self.readers.entry(cpu) {
            Entry::Occupied(known) => known.into_mut(),
            Entry::Vacant(free) => {
                free.insert(PinnedReader::spawn(cpu, self.module.clone(), (self.schedulers)(cpu))?)
            }
        };
        if reader.send(job) {
            Ok(())
        } else {
            // The thread is gone (its channel is closed): start a new one next time.
            self.readers.remove(&cpu);
            Err(reader_ended(cpu))
        }
    }
}

impl Msr for PawnMsr {
    fn read(&mut self, cpu: LogicalCpu, register: u32) -> Result<u64, BusError> {
        let mut out = Vec::with_capacity(1);
        self.read_many(&[(cpu, register)], &mut out);
        out.pop().unwrap_or_else(|| Err(reader_ended(cpu)))
    }

    /// Groups the requests by processor, hands each reader its registers (in
    /// request order) and collects the answers, so the readers pin and read
    /// at the same time and a slow processor delays only its own registers.
    /// `out` gets one result per request, in request order.
    fn read_many(&mut self, requests: &[(LogicalCpu, u32)], out: &mut Vec<Result<u64, BusError>>) {
        // One entry per processor, in order of first appearance, with the
        // positions in `requests` it serves.
        let mut plan: Vec<(LogicalCpu, Vec<usize>)> = Vec::new();
        let mut slot_of: HashMap<LogicalCpu, usize> = HashMap::new();
        for (position, &(cpu, _)) in requests.iter().enumerate() {
            let slot = *slot_of.entry(cpu).or_insert_with(|| {
                plan.push((cpu, Vec::new()));
                plan.len() - 1
            });
            plan[slot].1.push(position);
        }

        let mut results: Vec<Option<Result<u64, BusError>>> = vec![None; requests.len()];
        let (reply, answers) = mpsc::channel();
        let mut waiting = 0usize;
        for (slot, (cpu, positions)) in plan.iter().enumerate() {
            let registers = positions.iter().map(|&position| requests[position].1).collect();
            match self.dispatch(*cpu, ReadJob { slot, registers, reply: reply.clone() }) {
                Ok(()) => waiting += 1,
                Err(error) => {
                    for &position in positions {
                        results[position] = Some(Err(error.clone()));
                    }
                }
            }
        }
        // Only the jobs hold a sender now, so a reader that dies without
        // answering ends the wait instead of blocking it.
        drop(reply);
        while waiting > 0 {
            let Ok((slot, values)) = answers.recv() else { break };
            for (&position, value) in plan[slot].1.iter().zip(values) {
                results[position] = Some(value);
            }
            waiting -= 1;
        }

        out.extend(results.into_iter().enumerate().map(|(position, result)| {
            result.unwrap_or_else(|| {
                // No answer: forget the reader so the next sample starts a new one.
                let cpu = requests[position].0;
                self.readers.remove(&cpu);
                Err(reader_ended(cpu))
            })
        }));
    }
}

/// `ioctl_read_smn` of `AMDFamily17`.
pub struct PawnSmn {
    module: Arc<dyn Executor>,
}

impl PawnSmn {
    /// Wraps a handle holding `AMDFamily17`.
    pub fn new(module: Arc<dyn Executor>) -> Self {
        Self { module }
    }
}

impl Smn for PawnSmn {
    fn read(&mut self, address: u32) -> Result<u32, BusError> {
        if !is_permitted_smn_address(address) {
            return Err(BusError::rejected(
                "ioctl_read_smn",
                format!(
                    "an address in the thermal block {:#x}..={:#x}",
                    SMN_THERMAL_BLOCK.start(),
                    SMN_THERMAL_BLOCK.end()
                ),
                format!("{address:#x}"),
            ));
        }
        let value = self.module.execute_scalar("ioctl_read_smn", &[u64::from(address)])?;
        u32::try_from(value).map_err(|_| {
            BusError::rejected(
                "ioctl_read_smn",
                "a 32-bit register value",
                format!("{value:#x} for SMN address {address:#x}"),
            )
        })
    }
}

/// The `LpcIO` module as a [`SuperIo`].
pub struct PawnSuperIo {
    module: Arc<dyn Executor>,
    slot: Option<SuperIoSlot>,
    /// Set by `hwm_set_index(base, 0x4E)`, consumed by `hwm_write_bank`;
    /// every other operation clears it, so a bank write can only directly
    /// follow the bank-select index.
    bank_select_armed: Option<u16>,
}

/// Index of the Nuvoton bank-select register in the hardware monitor.
const NUVOTON_BANK_SELECT_INDEX: u8 = 0x4E;
/// Logical-device-select configuration register.
const LOGICAL_DEVICE_SELECT_REGISTER: u64 = 0x07;
/// ITE leaves configuration mode by writing this value to register `0x02`.
const ITE_EXIT_REGISTER: u64 = 0x02;
const ITE_EXIT_VALUE: u64 = 0x02;

impl PawnSuperIo {
    /// Wraps a handle holding `LpcIO`. Call [`SuperIo::select_slot`] first.
    pub fn new(module: Arc<dyn Executor>) -> Self {
        Self { module, slot: None, bank_select_armed: None }
    }

    fn selected_slot(&self, operation: &str) -> Result<SuperIoSlot, BusError> {
        self.slot.ok_or_else(|| {
            BusError::rejected(
                operation,
                "select_slot before any other operation",
                "no slot selected",
            )
        })
    }

    fn write_port(&self, port: u16, value: u8) -> Result<(), BusError> {
        Ok(self.module.execute("ioctl_pio_outb", &[u64::from(port), u64::from(value)], &mut [])?)
    }

    fn read_port(&self, port: u16) -> Result<u8, BusError> {
        let value = self.module.execute_scalar("ioctl_pio_inb", &[u64::from(port)])?;
        one_byte("ioctl_pio_inb", value, format_args!("port {port:#x}"))
    }
}

/// `value` as a byte, refused when the module returned more than one: a
/// truncated value would be indistinguishable from a real reading.
fn one_byte(operation: &str, value: u64, source: std::fmt::Arguments<'_>) -> Result<u8, BusError> {
    u8::try_from(value).map_err(|_| {
        BusError::rejected(
            operation,
            "a value that fits one byte",
            format!("{value:#x} from {source}"),
        )
    })
}

impl SuperIo for PawnSuperIo {
    fn select_slot(&mut self, slot: SuperIoSlot) -> Result<(), BusError> {
        self.bank_select_armed = None;
        let cell = match slot {
            SuperIoSlot::Primary => 0,
            SuperIoSlot::Secondary => 1,
        };
        self.module.execute("ioctl_select_slot", &[cell], &mut [])?;
        self.slot = Some(slot);
        Ok(())
    }

    fn enter_config_mode(&mut self, unlock: Unlock) -> Result<(), BusError> {
        self.bank_select_armed = None;
        let slot = self.selected_slot("enter_config_mode")?;
        let port = slot.register_port();
        match unlock {
            Unlock::WinbondNuvoton => {
                self.write_port(port, 0x87)?;
                self.write_port(port, 0x87)
            }
            Unlock::Ite => {
                let last = match slot {
                    SuperIoSlot::Primary => 0x55,
                    SuperIoSlot::Secondary => 0xAA,
                };
                for byte in [0x87, 0x01, 0x55, last] {
                    self.write_port(port, byte)?;
                }
                Ok(())
            }
        }
    }

    fn exit_config_mode(&mut self, unlock: Unlock) -> Result<(), BusError> {
        self.bank_select_armed = None;
        let slot = self.selected_slot("exit_config_mode")?;
        match unlock {
            Unlock::WinbondNuvoton => self.write_port(slot.register_port(), 0xAA),
            Unlock::Ite => Ok(self.module.execute(
                "ioctl_superio_outb",
                &[ITE_EXIT_REGISTER, ITE_EXIT_VALUE],
                &mut [],
            )?),
        }
    }

    fn select_logical_device(&mut self, device: u8) -> Result<(), BusError> {
        self.bank_select_armed = None;
        self.selected_slot("select_logical_device")?;
        Ok(self.module.execute(
            "ioctl_superio_outb",
            &[LOGICAL_DEVICE_SELECT_REGISTER, u64::from(device)],
            &mut [],
        )?)
    }

    fn config_read(&mut self, register: u8) -> Result<u8, BusError> {
        self.bank_select_armed = None;
        self.selected_slot("config_read")?;
        let value = self.module.execute_scalar("ioctl_superio_inb", &[u64::from(register)])?;
        one_byte("ioctl_superio_inb", value, format_args!("configuration register {register:#x}"))
    }

    fn discover_io_ranges(&mut self) -> Result<(), BusError> {
        self.bank_select_armed = None;
        self.selected_slot("discover_io_ranges")?;
        Ok(self.module.execute("ioctl_find_bars", &[], &mut [])?)
    }

    fn hwm_set_index(&mut self, base: u16, index: u8) -> Result<(), BusError> {
        self.bank_select_armed = None;
        self.write_port(base.wrapping_add(5), index)?;
        if index == NUVOTON_BANK_SELECT_INDEX {
            self.bank_select_armed = Some(base);
        }
        Ok(())
    }

    fn hwm_write_bank(&mut self, base: u16, bank: u8) -> Result<(), BusError> {
        let armed = self.bank_select_armed.take();
        if armed != Some(base) {
            return Err(BusError::rejected(
                "hwm_write_bank",
                format!(
                    "a write directly after selecting index {NUVOTON_BANK_SELECT_INDEX:#04x} at base {base:#06x}"
                ),
                "no matching bank-select index was set",
            ));
        }
        if !is_permitted_bank(bank) {
            return Err(BusError::rejected(
                "hwm_write_bank",
                "a bank number 0..=0x0f, or 0x80 for the high byte of 16-bit registers",
                format!("bank {bank:#x}"),
            ));
        }
        self.write_port(base.wrapping_add(6), bank)
    }

    fn hwm_read_index(&mut self, base: u16) -> Result<u8, BusError> {
        self.bank_select_armed = None;
        self.read_port(base.wrapping_add(5))
    }

    fn hwm_read_data(&mut self, base: u16) -> Result<u8, BusError> {
        self.bank_select_armed = None;
        self.read_port(base.wrapping_add(6))
    }

    #[cfg(feature = "fan-control")]
    fn hwm_write_fan_register(
        &mut self,
        base: u16,
        address: u16,
        value: u8,
    ) -> Result<(), BusError> {
        self.bank_select_armed = None;
        if !is_permitted_fan_register(address) {
            return Err(BusError::rejected(
                "hwm_write_fan_register",
                "a fan-mode or manual-duty register of the NCT6776F or NCT6779D",
                format!("address {address:#06x}"),
            ));
        }
        let [bank, index] = address.to_be_bytes();
        let (index_port, data_port) = (base.wrapping_add(5), base.wrapping_add(6));
        let written = (|| {
            self.write_port(index_port, NUVOTON_BANK_SELECT_INDEX)?;
            self.write_port(data_port, bank)?;
            self.write_port(index_port, index)?;
            self.write_port(data_port, value)
        })();
        // Leave bank 0 selected, as the readers expect, even when a write
        // failed. Selecting the bank register first means this cannot land a
        // data write on the register the failed sequence left indexed.
        let restored = self
            .write_port(index_port, NUVOTON_BANK_SELECT_INDEX)
            .and_then(|()| self.write_port(data_port, 0));
        written.and(restored)
    }
}

/// `ioctl_smbus_xfer` of `SmbusI801` or `SmbusPIIX4` as an [`Smbus`].
pub struct PawnSmbus {
    module: Arc<dyn Executor>,
}

const SMBUS_READ: u64 = 1;
#[cfg(feature = "spd-paging")]
const SMBUS_WRITE: u64 = 0;
#[cfg(feature = "spd-paging")]
const PROTOCOL_BYTE: u64 = 1;
const PROTOCOL_BYTE_DATA: u64 = 2;
const PROTOCOL_WORD_DATA: u64 = 3;
/// `ioctl_smbus_xfer` has a fixed signature: nine input cells (address,
/// direction, command, protocol, five data cells) and five output cells. The
/// driver rejects any other size with `STATUS_INVALID_PARAMETER` before it
/// touches the bus.
const XFER_INPUT_CELLS: usize = 9;
const XFER_OUTPUT_CELLS: usize = 5;

impl PawnSmbus {
    /// Wraps a handle holding `SmbusI801` or `SmbusPIIX4`.
    pub fn new(module: Arc<dyn Executor>) -> Self {
        Self { module }
    }

    /// One transfer, given as address, direction, command and protocol; the
    /// cells after `protocol` carry no data for the protocols this layer uses.
    fn transfer(&self, head: [u64; 4]) -> Result<[u64; XFER_OUTPUT_CELLS], BusError> {
        let mut request = [0u64; XFER_INPUT_CELLS];
        request[..4].copy_from_slice(&head);
        let mut reply = [0u64; XFER_OUTPUT_CELLS];
        self.module.execute("ioctl_smbus_xfer", &request, &mut reply)?;
        Ok(reply)
    }

    /// A read. The only transfer in the default build: no direction is
    /// passed around, so no write can be built from here.
    fn read(&self, address: u8, command: u8, protocol: u64) -> Result<u64, BusError> {
        Ok(self.transfer([u64::from(address), SMBUS_READ, u64::from(command), protocol])?[0])
    }

    /// "Write byte" with value 0 to a page-select device, which acts on its
    /// own address and ignores the data. The one SMBus write SysPilot can
    /// make, and the assert keeps it aimed at `0x36`/`0x37`: a write to any
    /// other address could reconfigure a clock generator or a voltage
    /// regulator.
    #[cfg(feature = "spd-paging")]
    fn write_page_select(&self, target: u8) -> Result<(), BusError> {
        assert!(
            SPD_PAGE_SELECT_ADDRESSES.contains(&target),
            "(smbus write): expected target 0x36 or 0x37 | received: {target:#04x}"
        );
        self.transfer([u64::from(target), SMBUS_WRITE, 0, PROTOCOL_BYTE])?;
        Ok(())
    }
}

impl Smbus for PawnSmbus {
    fn read_byte_data(&mut self, address: u8, command: u8) -> Result<u8, BusError> {
        let value = self.read(address, command, PROTOCOL_BYTE_DATA)?;
        u8::try_from(value).map_err(|_| {
            BusError::rejected(
                "ioctl_smbus_xfer byte read",
                "a value that fits one byte",
                format!("{value:#x}"),
            )
        })
    }

    fn read_word_data(&mut self, address: u8, command: u8) -> Result<u16, BusError> {
        let value = self.read(address, command, PROTOCOL_WORD_DATA)?;
        u16::try_from(value).map_err(|_| {
            BusError::rejected(
                "ioctl_smbus_xfer word read",
                "a value that fits one word",
                format!("{value:#x}"),
            )
        })
    }

    #[cfg(feature = "spd-paging")]
    fn select_spd_page(&mut self, page: u8) -> Result<(), BusError> {
        let target = *SPD_PAGE_SELECT_ADDRESSES.get(usize::from(page)).ok_or_else(|| {
            BusError::rejected("select_spd_page", "page 0 or 1", format!("page {page}"))
        })?;
        self.write_page_select(target)
    }
}

/// `ioctl_read_raw` of `IntelPCHThermal` as a [`PchThermal`].
///
/// The module has no write function, so this is the only call the type makes.
pub struct PawnPchThermal {
    module: Arc<dyn Executor>,
}

/// `ioctl_read_raw` has a fixed signature: no input cells and two output
/// cells, the raw register and the route.
const PCH_READ_OUTPUT_CELLS: usize = 2;

impl PawnPchThermal {
    /// Wraps a handle holding `IntelPCHThermal`.
    pub fn new(module: Arc<dyn Executor>) -> Self {
        Self { module }
    }
}

impl PchThermal for PawnPchThermal {
    fn read_raw(&mut self) -> Result<PchReading, BusError> {
        let mut cells = [0u64; PCH_READ_OUTPUT_CELLS];
        self.module.execute("ioctl_read_raw", &[], &mut cells)?;
        let [raw, route] = cells;
        let route = PchRoute::from_cell(route).ok_or_else(|| {
            BusError::rejected(
                "ioctl_read_raw",
                "route 1 (PCI thermal BAR0) or 2 (fixed PWRM window)",
                format!("route {route}"),
            )
        })?;
        let raw = u32::try_from(raw).map_err(|_| {
            BusError::rejected(
                "ioctl_read_raw",
                "a register value that fits 32 bits",
                format!("{raw:#x}"),
            )
        })?;
        Ok(PchReading { raw, route })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use syspilot_pawnio::{Error as DriverError, RecordedCall, ScriptedExecutor};

    /// Fails unless `result` is the bus layer's own refusal, which means the
    /// driver was never called, and not some other error.
    fn assert_rejected<T: std::fmt::Debug>(result: Result<T, BusError>, what: &str) {
        assert!(
            matches!(result, Err(BusError::Rejected { .. })),
            "({what}): expected BusError::Rejected | received: {result:?}"
        );
    }

    fn scripted() -> (Arc<ScriptedExecutor>, Arc<dyn Executor>) {
        let scripted = Arc::new(ScriptedExecutor::new());
        scripted.repeat_when_empty(Ok(vec![0]));
        let dynamic: Arc<dyn Executor> = scripted.clone();
        (scripted, dynamic)
    }

    fn call(function: &str, input: &[u64], output_cells: usize) -> RecordedCall {
        RecordedCall { function: function.into(), input: input.to_vec(), output_cells }
    }

    /// The affinity of the calling thread. A failed call fails the test: a
    /// zeroed mask would make "the previous affinity is back" pass without
    /// reading anything.
    fn thread_affinity() -> GROUP_AFFINITY {
        let mut affinity = GROUP_AFFINITY { Mask: 0, Group: 0, Reserved: [0; 3] };
        // SAFETY: `GetCurrentThread` has no preconditions.
        let thread = unsafe { GetCurrentThread() };
        // SAFETY: `thread` is a valid pseudo handle and `affinity` a live
        // out-pointer.
        let ok = unsafe {
            windows_sys::Win32::System::Threading::GetThreadGroupAffinity(thread, &mut affinity)
        };
        assert_ne!(
            ok,
            0,
            "(GetThreadGroupAffinity): expected success | received: {}",
            std::io::Error::last_os_error()
        );
        affinity
    }

    /// The first logical processor the test thread may run on.
    fn allowed_cpu() -> LogicalCpu {
        let affinity = thread_affinity();
        LogicalCpu { group: affinity.Group, index: affinity.Mask.trailing_zeros() as u8 }
    }

    fn current_processor() -> (u16, u32) {
        let cpu = SystemProcessorScheduler.current_processor();
        (cpu.group, u32::from(cpu.index))
    }

    /// Where the thread lands after one affinity call of the fake scheduler.
    #[derive(Debug, Clone, Copy)]
    enum Landing {
        /// On the target processor before the call returns.
        Immediately,
        /// On the target processor once the thread calls `SwitchToThread`.
        AfterSwitch,
        /// Stays on the processor it was on.
        Never,
    }

    /// What the fake scheduler saw and still holds.
    struct FakeProcessorState {
        /// `(group, mask)` of every affinity call, restores included.
        affinity_calls: Vec<(u16, usize)>,
        /// The affinity the thread had before any pin.
        original: (u16, usize),
        /// The affinity the thread has now.
        affinity: (u16, usize),
        processor: LogicalCpu,
        /// A pin that was told to land after a switch, and hasn't yet.
        pending: Option<LogicalCpu>,
        /// One entry per pin call, oldest first; empty means `Immediately`.
        landings: Vec<Landing>,
        switches: usize,
        /// The Win32 error the restore of `original` fails with, if any.
        restore_fails_with: Option<u32>,
        /// Where every affinity call waits for the other readers' calls, as
        /// a parked core makes it wait; `None` means no wait.
        meeting: Option<Arc<PinMeeting>>,
    }

    /// A point where affinity calls wait until `expected` of them are in, so
    /// a test sees whether the readers pin at the same time without timing
    /// anything: a reader that pins alone waits here for a call that never
    /// comes, and the wait gives up after `PinMeeting::PATIENCE`.
    struct PinMeeting {
        expected: usize,
        arrived: std::sync::Mutex<usize>,
        changed: std::sync::Condvar,
        gave_up: std::sync::atomic::AtomicBool,
    }

    impl PinMeeting {
        /// Only a failing test waits this long.
        const PATIENCE: std::time::Duration = std::time::Duration::from_secs(2);

        fn new(expected: usize) -> Arc<Self> {
            Arc::new(Self {
                expected,
                arrived: std::sync::Mutex::new(0),
                changed: std::sync::Condvar::new(),
                gave_up: std::sync::atomic::AtomicBool::new(false),
            })
        }

        /// One affinity call is in; returns once `expected` are, or gives up.
        fn arrive(&self) {
            let mut arrived = self.arrived.lock().unwrap();
            *arrived += 1;
            self.changed.notify_all();
            let (_arrived, wait) = self
                .changed
                .wait_timeout_while(arrived, Self::PATIENCE, |arrived| *arrived < self.expected)
                .unwrap();
            if wait.timed_out() {
                self.gave_up.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }

        fn arrivals(&self) -> usize {
            *self.arrived.lock().unwrap()
        }

        fn gave_up(&self) -> bool {
            self.gave_up.load(std::sync::atomic::Ordering::Relaxed)
        }
    }

    /// A `ProcessorScheduler` with a scripted thread and processor. Clones
    /// share the state, so a test keeps a handle after boxing one.
    #[derive(Clone)]
    struct FakeProcessorScheduler {
        state: Arc<std::sync::Mutex<FakeProcessorState>>,
    }

    impl FakeProcessorScheduler {
        /// A thread allowed on processors 0 to 3 of group 0, running on 0.
        fn new() -> Self {
            Self {
                state: Arc::new(std::sync::Mutex::new(FakeProcessorState {
                    affinity_calls: Vec::new(),
                    original: (0, 0b1111),
                    affinity: (0, 0b1111),
                    processor: LogicalCpu { group: 0, index: 0 },
                    pending: None,
                    landings: Vec::new(),
                    switches: 0,
                    restore_fails_with: None,
                    meeting: None,
                })),
            }
        }

        fn locked(&self) -> std::sync::MutexGuard<'_, FakeProcessorState> {
            self.state.lock().unwrap()
        }

        fn landing(self, landings: &[Landing]) -> Self {
            self.state.lock().unwrap().landings = landings.to_vec();
            self
        }

        fn failing_restore(self, win32: u32) -> Self {
            self.state.lock().unwrap().restore_fails_with = Some(win32);
            self
        }

        /// Makes every affinity call wait at `meeting` before it returns.
        fn meeting_at(self, meeting: &Arc<PinMeeting>) -> Self {
            self.state.lock().unwrap().meeting = Some(meeting.clone());
            self
        }

        fn affinity_calls(&self) -> Vec<(u16, usize)> {
            self.state.lock().unwrap().affinity_calls.clone()
        }

        fn switches(&self) -> usize {
            self.state.lock().unwrap().switches
        }

        fn boxed(&self) -> Box<dyn ProcessorScheduler> {
            Box::new(self.clone())
        }
    }

    impl ProcessorScheduler for FakeProcessorScheduler {
        fn set_affinity(&mut self, target: GROUP_AFFINITY) -> Result<GROUP_AFFINITY, u32> {
            let meeting = self.locked().meeting.clone();
            // Outside the lock: a waiting call must not hold up the other readers.
            if let Some(meeting) = meeting {
                meeting.arrive();
            }
            let mut state = self.locked();
            let wanted = (target.Group, target.Mask);
            state.affinity_calls.push(wanted);
            let previous = state.affinity;
            let previous = GROUP_AFFINITY { Mask: previous.1, Group: previous.0, Reserved: [0; 3] };
            if wanted == state.original
                && let Some(win32) = state.restore_fails_with
            {
                return Err(win32);
            }
            state.affinity = wanted;
            if wanted == state.original {
                // A restore: the thread may keep running where it is.
                return Ok(previous);
            }
            let landing = if state.landings.is_empty() {
                Landing::Immediately
            } else {
                state.landings.remove(0)
            };
            let target_cpu = LogicalCpu { group: wanted.0, index: wanted.1.trailing_zeros() as u8 };
            match landing {
                Landing::Immediately => state.processor = target_cpu,
                Landing::AfterSwitch => state.pending = Some(target_cpu),
                Landing::Never => {}
            }
            Ok(previous)
        }

        fn current_processor(&mut self) -> LogicalCpu {
            self.state.lock().unwrap().processor
        }

        fn switch_to_thread(&mut self) {
            let mut state = self.state.lock().unwrap();
            state.switches += 1;
            if let Some(landed) = state.pending.take() {
                state.processor = landed;
            }
        }
    }

    const CPU_1: LogicalCpu = LogicalCpu { group: 0, index: 1 };
    const CPU_2: LogicalCpu = LogicalCpu { group: 0, index: 2 };

    fn mask_of(cpu: LogicalCpu) -> (u16, usize) {
        (cpu.group, cpu.mask())
    }

    /// The fakes handed to reader threads, one per processor, in the order the
    /// threads asked for them. A test keeps the list to see every call after
    /// the threads are gone.
    type MadeSchedulers = Arc<std::sync::Mutex<Vec<(LogicalCpu, FakeProcessorScheduler)>>>;

    /// A factory that gives each reader thread its own fake, set up by
    /// `configure`. A fake shared between threads would have one "current
    /// processor" for all of them.
    fn fleet(
        configure: impl Fn(LogicalCpu, FakeProcessorScheduler) -> FakeProcessorScheduler
        + Send
        + Sync
        + 'static,
    ) -> (MadeSchedulers, SchedulerFactory) {
        let made = MadeSchedulers::default();
        let record = made.clone();
        let factory: SchedulerFactory = Arc::new(move |cpu| {
            let fake = configure(cpu, FakeProcessorScheduler::new());
            record.lock().unwrap().push((cpu, fake.clone()));
            fake.boxed()
        });
        (made, factory)
    }

    fn fake_of(made: &MadeSchedulers, cpu: LogicalCpu) -> FakeProcessorScheduler {
        let made = made.lock().unwrap();
        let found = made.iter().find(|(owner, _)| *owner == cpu);
        match found {
            Some((_, fake)) => fake.clone(),
            None => panic!(
                "(reader thread): expected one started for processor {}:{} | received: {:?}",
                cpu.group,
                cpu.index,
                made.iter().map(|(owner, _)| *owner).collect::<Vec<_>>()
            ),
        }
    }

    /// A module that answers `register + 0x1000` and notes the thread each
    /// read ran on, so results can be matched to requests without a queue
    /// order that parallel readers would shuffle.
    #[derive(Default)]
    struct EchoModule {
        reads: std::sync::Mutex<Vec<(u64, std::thread::ThreadId)>>,
    }

    impl EchoModule {
        fn registers_read(&self) -> Vec<u64> {
            self.reads.lock().unwrap().iter().map(|&(register, _)| register).collect()
        }

        fn thread_of(&self, register: u64) -> std::thread::ThreadId {
            let reads = self.reads.lock().unwrap();
            let found = reads.iter().find(|&&(read, _)| read == register);
            match found {
                Some(&(_, thread)) => thread,
                None => panic!(
                    "(module reads): expected register {register:#x} | received: {:?}",
                    reads.iter().map(|&(read, _)| read).collect::<Vec<_>>()
                ),
            }
        }
    }

    impl Executor for EchoModule {
        fn execute(
            &self,
            function: &str,
            input: &[u64],
            output: &mut [u64],
        ) -> Result<(), DriverError> {
            assert_eq!(function, "ioctl_read_msr", "(module call): expected an MSR read");
            self.reads
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((input[0], std::thread::current().id()));
            output[0] = input[0] + 0x1000;
            Ok(())
        }
    }

    fn echo_msr(factory: SchedulerFactory) -> (PawnMsr, Arc<EchoModule>) {
        let module = Arc::new(EchoModule::default());
        (PawnMsr::with_schedulers(module.clone(), factory), module)
    }

    /// The point of the pinned readers: the move onto a core (slow on a parked
    /// one waking) happens when its reader starts, not on every sample. The
    /// scheduler counts every affinity call, so one pin and no restore over six
    /// samples is the same fact as a move paid once.
    #[test]
    fn a_processor_is_pinned_once_and_not_per_sample() {
        let (made, factory) = fleet(|_, fake| fake);
        let (mut msr, module) = echo_msr(factory);
        let requests = [(CPU_1, 0x10), (CPU_2, 0x20)];
        let mut out = Vec::new();

        msr.read_many(&requests, &mut out);
        for cpu in [CPU_1, CPU_2] {
            assert_eq!(
                fake_of(&made, cpu).affinity_calls(),
                [mask_of(cpu)],
                "(affinity calls of {}:{} after the first sample): expected the pin",
                cpu.group,
                cpu.index
            );
        }

        for _ in 0..5 {
            out.clear();
            msr.read_many(&requests, &mut out);
        }
        assert_eq!(out, [Ok(0x1010), Ok(0x1020)], "(last sample): expected both values");
        assert_eq!(
            module.registers_read().len(),
            12,
            "(register reads): expected two per sample over six samples"
        );
        for cpu in [CPU_1, CPU_2] {
            assert_eq!(
                fake_of(&made, cpu).affinity_calls(),
                [mask_of(cpu)],
                "(affinity calls of {}:{} after six samples): expected the one pin, no repeat",
                cpu.group,
                cpu.index
            );
        }
    }

    /// The readers pin at the same time: each affinity call waits until both
    /// are in, so pins made one after the other never meet and the meeting
    /// gives up.
    #[test]
    fn readers_pin_at_the_same_time() {
        let meeting = PinMeeting::new(2);
        let at_meeting = meeting.clone();
        let (_, factory) = fleet(move |_, fake| fake.meeting_at(&at_meeting));
        let (mut msr, _) = echo_msr(factory);
        let mut out = Vec::new();
        msr.read_many(&[(CPU_1, 0x10), (CPU_2, 0x20)], &mut out);
        assert!(
            !meeting.gave_up(),
            "(first sample of two processors): expected both pins in progress together |              received: a pin waited {:?} for the other and gave up",
            PinMeeting::PATIENCE
        );
        assert_eq!(
            (meeting.arrivals(), out),
            (2, vec![Ok(0x1010), Ok(0x1020)]),
            "(first sample): expected two pins and both values"
        );
    }

    #[test]
    fn results_come_back_one_per_request_in_request_order() {
        let (_, factory) = fleet(|_, fake| fake);
        let (mut msr, module) = echo_msr(factory);
        let cpu_3 = LogicalCpu { group: 0, index: 3 };
        let requests = [(CPU_1, 0x10), (CPU_2, 0x20), (CPU_1, 0x11), (cpu_3, 0x30), (CPU_2, 0x21)];
        let mut out = vec![Ok(7)];
        msr.read_many(&requests, &mut out);
        assert_eq!(
            out,
            [Ok(7), Ok(0x1010), Ok(0x1020), Ok(0x1011), Ok(0x1030), Ok(0x1021)],
            "(batch results): expected the existing entry, then one value per request in order"
        );
        let on_cpu_1: Vec<u64> = module
            .registers_read()
            .into_iter()
            .filter(|register| register & 0xF0 == 0x10)
            .collect();
        assert_eq!(on_cpu_1, [0x10, 0x11], "(reads of processor 0:1): expected request order");
    }

    #[test]
    fn a_read_runs_on_a_thread_of_its_own_and_the_same_one_every_time() {
        let (_, factory) = fleet(|_, fake| fake);
        let (mut msr, module) = echo_msr(factory);
        assert_eq!(msr.read(CPU_1, 0x10), Ok(0x1010));
        assert_eq!(msr.read(CPU_2, 0x20), Ok(0x1020));
        assert_eq!(msr.read(CPU_1, 0x11), Ok(0x1011));
        assert_ne!(
            module.thread_of(0x10),
            std::thread::current().id(),
            "(read thread): expected a reader thread, not the caller"
        );
        assert_eq!(
            module.thread_of(0x10),
            module.thread_of(0x11),
            "(read thread of processor 0:1): expected the same thread for both reads"
        );
        assert_ne!(
            module.thread_of(0x10),
            module.thread_of(0x20),
            "(read threads): expected one thread per processor"
        );
    }

    #[test]
    fn a_processor_nobody_asks_for_gets_no_thread() {
        let (made, factory) = fleet(|_, fake| fake);
        let (mut msr, _) = echo_msr(factory);
        assert!(
            made.lock().unwrap().is_empty(),
            "(reader threads): expected none before the first read"
        );
        msr.read_many(&[(CPU_2, 0x20), (CPU_2, 0x21)], &mut Vec::new());
        let owners: Vec<_> = made.lock().unwrap().iter().map(|(cpu, _)| *cpu).collect();
        assert_eq!(owners, [CPU_2], "(reader threads): expected one, for processor 0:2");
    }

    /// Regression for the leak this design could add: a reader thread that
    /// outlived the bus would keep its processor pinned and its scheduler
    /// alive. A thread holds a clone of its fake's state; once the threads
    /// end, only the test's handle is left.
    #[test]
    fn dropping_the_bus_ends_every_reader_thread() {
        let (made, factory) = fleet(|_, fake| fake);
        let (mut msr, _) = echo_msr(factory);
        msr.read_many(&[(CPU_1, 0x10), (CPU_2, 0x20)], &mut Vec::new());
        let handles = |made: &MadeSchedulers| {
            made.lock()
                .unwrap()
                .iter()
                .map(|(_, fake)| Arc::strong_count(&fake.state))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            handles(&made),
            [2, 2],
            "(scheduler handles while reading): expected the list's copy and the thread's"
        );
        drop(msr);
        assert_eq!(
            handles(&made),
            [1, 1],
            "(scheduler handles after the drop): expected only the list's copy, so every reader \
             thread has ended"
        );
    }

    #[test]
    fn a_processor_that_cannot_be_pinned_fails_alone_and_is_tried_again() {
        let (made, factory) =
            fleet(|cpu, fake| if cpu == CPU_2 { fake.landing(&[Landing::Never]) } else { fake });
        let (mut msr, module) = echo_msr(factory);
        let requests = [(CPU_1, 0x10), (CPU_2, 0x20), (CPU_2, 0x21), (CPU_1, 0x11)];

        let mut out = Vec::new();
        msr.read_many(&requests, &mut out);
        assert_eq!(out.len(), 4, "(batch results): expected one per request | received: {out:?}");
        assert_eq!(out[0], Ok(0x1010));
        assert_eq!(out[3], Ok(0x1011));
        for failed in [1, 2] {
            assert_eq!(
                out[failed].clone().unwrap_err().to_string(),
                "(SetThreadGroupAffinity): expected the thread running on processor 0:2 | \
                 received: processor 0:0 after one SwitchToThread",
                "(batch result {failed}): expected the pin mismatch of processor 0:2"
            );
        }
        assert_eq!(
            module.registers_read(),
            [0x10, 0x11],
            "(module reads): expected none on the processor that never landed"
        );
        assert_eq!(
            fake_of(&made, CPU_2).affinity_calls(),
            [mask_of(CPU_2), (0, 0b1111)],
            "(affinity calls of 0:2): expected the failed pin to be undone"
        );

        out.clear();
        msr.read_many(&requests, &mut out);
        assert_eq!(
            out,
            [Ok(0x1010), Ok(0x1020), Ok(0x1021), Ok(0x1011)],
            "(next sample): expected the processor to be pinned again and read"
        );
    }

    #[test]
    fn a_thread_that_lands_after_one_switch_is_read_on_the_target() {
        let (made, factory) = fleet(|_, fake| fake.landing(&[Landing::AfterSwitch]));
        let (mut msr, _) = echo_msr(factory);
        assert_eq!(msr.read(CPU_2, 0x10), Ok(0x1010));
        assert_eq!(
            fake_of(&made, CPU_2).switches(),
            1,
            "(SwitchToThread calls): expected exactly one"
        );
    }

    /// Regression: the read followed `SetThreadGroupAffinity` without checking
    /// the processor, so a thread that hadn't moved yet read the register of
    /// another processor.
    #[test]
    fn a_thread_that_never_lands_is_not_read_and_gets_its_affinity_back() {
        let (made, factory) = fleet(|_, fake| fake.landing(&[Landing::Never]));
        let (mut msr, module) = echo_msr(factory);
        let error = msr.read(CPU_2, 0x10).unwrap_err();
        assert_eq!(
            error.to_string(),
            "(SetThreadGroupAffinity): expected the thread running on processor 0:2 | received: \
             processor 0:0 after one SwitchToThread"
        );
        assert!(module.registers_read().is_empty(), "(module reads): expected none on 0:0");
        let fake = fake_of(&made, CPU_2);
        assert_eq!(fake.switches(), 1, "(SwitchToThread calls): expected exactly one");
        assert_eq!(
            fake.affinity_calls(),
            [mask_of(CPU_2), (0, 0b1111)],
            "(affinity calls): expected the failed pin to be undone"
        );
    }

    /// Regression: the restore of the affinity was only checked with
    /// `debug_assert`, so a release build left the thread pinned and returned
    /// the reading as if nothing had happened.
    #[test]
    fn a_failed_restore_after_a_mismatch_is_the_error_returned() {
        let (_, factory) = fleet(|_, fake| fake.landing(&[Landing::Never]).failing_restore(5));
        let (mut msr, module) = echo_msr(factory);
        let error = msr.read(CPU_2, 0x10).unwrap_err();
        assert_eq!(
            error,
            BusError::Os { operation: RESTORE_OPERATION, win32: 5 },
            "(restore after mismatch): expected the restore error | received: {error}"
        );
        assert!(module.registers_read().is_empty(), "(module reads): expected none");
    }

    #[test]
    fn msr_read_sends_the_register_as_one_cell() {
        let (scripted, module) = scripted();
        scripted.reply_ok(&[0x0064_0E00]);
        let mut msr = PawnMsr::new(module);
        assert_eq!(msr.read(allowed_cpu(), 0x1A2), Ok(0x0064_0E00));
        assert_eq!(scripted.calls(), [call("ioctl_read_msr", &[0x1A2], 1)]);
    }

    #[test]
    fn msr_read_runs_on_the_requested_processor_and_restores_affinity() {
        let cpu = allowed_cpu();
        let before = thread_affinity_mask();
        let mut scheduler = SystemProcessorScheduler;
        let pin = ThreadPin::to(&mut scheduler, cpu).unwrap();
        // `to` already checked the processor once; sample a few more times to
        // see the thread stays there.
        let mut seen = Vec::new();
        for _ in 0..5 {
            std::thread::yield_now();
            seen.push(current_processor());
        }
        assert!(
            seen.iter()
                .all(|&(group, number)| group == cpu.group && number == u32::from(cpu.index)),
            "(thread pin): expected processor {}:{} | received: {seen:?}",
            cpu.group,
            cpu.index
        );
        pin.release(&mut scheduler).unwrap();
        assert_eq!(
            thread_affinity_mask(),
            before,
            "(thread pin): expected the previous affinity back"
        );
    }

    #[test]
    fn pinning_to_a_processor_that_does_not_exist_is_an_os_error() {
        let (scripted, module) = scripted();
        let mut msr = PawnMsr::new(module);
        let error = msr.read(LogicalCpu { group: 63, index: 63 }, 0x1A2).unwrap_err();
        assert!(
            matches!(error, BusError::Os { operation: "SetThreadGroupAffinity", .. }),
            "{error}"
        );
        assert!(scripted.calls().is_empty(), "the driver must not be called unpinned");
    }

    fn thread_affinity_mask() -> usize {
        thread_affinity().Mask
    }

    #[test]
    fn a_batch_reads_every_register_in_order_and_leaves_the_callers_affinity_alone() {
        let (scripted, module) = scripted();
        scripted.reply_ok(&[11]).reply_ok(&[22]).reply_ok(&[33]);
        let cpu = allowed_cpu();
        let before = thread_affinity_mask();
        let mut out = Vec::new();
        PawnMsr::new(module).read_many(&[(cpu, 0x1B1), (cpu, 0x19C), (cpu, 0x611)], &mut out);
        assert_eq!(out, [Ok(11), Ok(22), Ok(33)], "(batch results): expected one per request");
        assert_eq!(
            scripted.calls(),
            [
                call("ioctl_read_msr", &[0x1B1], 1),
                call("ioctl_read_msr", &[0x19C], 1),
                call("ioctl_read_msr", &[0x611], 1)
            ]
        );
        assert_eq!(
            thread_affinity_mask(),
            before,
            "(batch pin): expected the caller's affinity untouched"
        );
    }

    #[test]
    fn a_batch_skips_the_read_on_a_processor_it_cannot_pin_and_carries_on() {
        let (scripted, module) = scripted();
        scripted.reply_ok(&[7]);
        let cpu = allowed_cpu();
        let missing = LogicalCpu { group: 63, index: 63 };
        let mut out = Vec::new();
        PawnMsr::new(module).read_many(&[(cpu, 0x19C), (missing, 0x19C), (cpu, 0x1B1)], &mut out);
        assert_eq!(out.len(), 3, "(batch results): expected one per request | received: {out:?}");
        assert_eq!(out[0], Ok(7));
        assert!(
            matches!(out[1], Err(BusError::Os { operation: "SetThreadGroupAffinity", .. })),
            "(batch result 1): expected the pin error | received: {:?}",
            out[1]
        );
        // The scripted module answers 0 once the queued replies are used up.
        assert_eq!(out[2], Ok(0), "(batch result 2): expected the read to reach the driver");
        assert_eq!(
            scripted.calls().len(),
            2,
            "(driver calls): expected none for the unpinnable processor"
        );
    }

    #[test]
    fn msr_denial_keeps_the_driver_error() {
        let (scripted, module) = scripted();
        scripted.reply_err(DriverError::ArgumentDenied {
            function: "ioctl_read_msr".into(),
            argument: Some(0x10),
        });
        let mut msr = PawnMsr::new(module);
        let error = msr.read(allowed_cpu(), 0x10).unwrap_err();
        assert!(matches!(error, BusError::Driver(DriverError::ArgumentDenied { .. })));
    }

    #[test]
    fn smn_read_returns_32_bits_and_rejects_wider_values() {
        let (scripted, module) = scripted();
        scripted.reply_ok(&[0x0123_4567]).reply_ok(&[0x1_0000_0000]);
        let mut smn = PawnSmn::new(module);
        assert_eq!(smn.read(0x0005_9800), Ok(0x0123_4567));
        let error = smn.read(0x0005_9800).unwrap_err();
        assert_eq!(
            error.to_string(),
            "(ioctl_read_smn): expected a 32-bit register value | received: 0x100000000 for SMN \
             address 0x59800"
        );
        assert_eq!(scripted.calls()[0], call("ioctl_read_smn", &[0x0005_9800], 1));
    }

    /// Regression: `read_port` and `config_read` cast the module's value with
    /// `as u8`, so `0x1FF` read as `0xFF` and `0x100` as a plausible `0x00`,
    /// where the SMN, SMBus and PCH reads refuse a value that doesn't fit.
    #[test]
    fn a_port_or_configuration_read_wider_than_a_byte_is_rejected() {
        let (scripted, module) = scripted();
        let mut chip = PawnSuperIo::new(module);
        chip.select_slot(SuperIoSlot::Primary).unwrap();
        scripted
            .reply_ok(&[0xAB])
            .reply_ok(&[0x100])
            .reply_ok(&[0xFF])
            .reply_ok(&[0x1FF])
            .reply_ok(&[0x1_0000_0000]);
        assert_eq!(chip.hwm_read_data(0x0290), Ok(0xAB));
        let error = chip.hwm_read_data(0x0290).unwrap_err();
        assert_eq!(
            error.to_string(),
            "(ioctl_pio_inb): expected a value that fits one byte | received: 0x100 from port \
             0x296"
        );
        assert_eq!(chip.config_read(0x20), Ok(0xFF), "(a full byte): expected it kept");
        let error = chip.config_read(0x21).unwrap_err();
        assert_eq!(
            error.to_string(),
            "(ioctl_superio_inb): expected a value that fits one byte | received: 0x1ff from \
             configuration register 0x21"
        );
        assert_rejected(chip.hwm_read_index(0x0290), "index read of 0x100000000");
    }

    #[test]
    fn smn_reads_outside_the_thermal_block_never_reach_the_driver() {
        let (scripted, module) = scripted();
        let mut smn = PawnSmn::new(module);
        for address in [0x0005_97FF, 0x0005_9C00, 0x0000_0000, 0x0003_0000, u32::MAX] {
            let error = smn.read(address).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!(
                    "(ioctl_read_smn): expected an address in the thermal block \
                     0x59800..=0x59bff | received: {address:#x}"
                )
            );
        }
        assert_eq!(scripted.calls(), vec![], "no call was made");
    }

    #[test]
    fn the_thermal_block_covers_every_ccd_register_the_k10temp_layouts_use() {
        // Tctl, and the last CCD register of the widest layout (family 0x1A
        // models 0x00..=0x1F: offset 0x1F0, 16 CCDs; family 0x19 model 0x60:
        // offset 0x308, 12 slots).
        for address in
            [0x59800, 0x59800 + 0x154, 0x59800 + 0x1F0 + 15 * 4, 0x59800 + 0x308 + 11 * 4]
        {
            assert!(is_permitted_smn_address(address), "{address:#x}");
        }
    }

    #[test]
    fn super_io_refuses_every_operation_before_a_slot_is_selected() {
        let (scripted, module) = scripted();
        let mut chip = PawnSuperIo::new(module);
        assert_rejected(chip.enter_config_mode(Unlock::WinbondNuvoton), "enter config mode");
        assert_rejected(chip.exit_config_mode(Unlock::Ite), "exit config mode");
        assert_rejected(chip.select_logical_device(0x0B), "select logical device");
        assert_rejected(chip.config_read(0x20), "config read");
        assert_rejected(chip.discover_io_ranges(), "discover io ranges");
        assert!(scripted.calls().is_empty());
    }

    #[test]
    fn nuvoton_unlock_writes_0x87_twice_and_exit_writes_0xaa_to_the_register_port() {
        let (scripted, module) = scripted();
        let mut chip = PawnSuperIo::new(module);
        chip.select_slot(SuperIoSlot::Secondary).unwrap();
        chip.enter_config_mode(Unlock::WinbondNuvoton).unwrap();
        chip.exit_config_mode(Unlock::WinbondNuvoton).unwrap();
        assert_eq!(
            scripted.calls(),
            [
                call("ioctl_select_slot", &[1], 0),
                call("ioctl_pio_outb", &[0x4E, 0x87], 0),
                call("ioctl_pio_outb", &[0x4E, 0x87], 0),
                call("ioctl_pio_outb", &[0x4E, 0xAA], 0),
            ]
        );
    }

    #[test]
    fn ite_unlock_ends_with_the_slot_specific_byte_and_exit_writes_register_two() {
        let (scripted, module) = scripted();
        let mut chip = PawnSuperIo::new(module);
        chip.select_slot(SuperIoSlot::Primary).unwrap();
        chip.enter_config_mode(Unlock::Ite).unwrap();
        chip.select_slot(SuperIoSlot::Secondary).unwrap();
        chip.enter_config_mode(Unlock::Ite).unwrap();
        chip.exit_config_mode(Unlock::Ite).unwrap();
        let calls = scripted.calls();
        let primary: Vec<_> = calls[1..5].iter().map(|c| c.input.clone()).collect();
        assert_eq!(primary, [[0x2E, 0x87], [0x2E, 0x01], [0x2E, 0x55], [0x2E, 0x55]]);
        let secondary: Vec<_> = calls[6..10].iter().map(|c| c.input.clone()).collect();
        assert_eq!(secondary, [[0x4E, 0x87], [0x4E, 0x01], [0x4E, 0x55], [0x4E, 0xAA]]);
        assert_eq!(calls[10], call("ioctl_superio_outb", &[0x02, 0x02], 0));
    }

    #[test]
    fn logical_device_select_writes_register_seven_and_nothing_else() {
        let (scripted, module) = scripted();
        let mut chip = PawnSuperIo::new(module);
        chip.select_slot(SuperIoSlot::Primary).unwrap();
        chip.select_logical_device(0x0B).unwrap();
        assert_eq!(scripted.calls()[1], call("ioctl_superio_outb", &[0x07, 0x0B], 0));
    }

    #[test]
    fn config_reads_and_discovery_use_read_functions_and_find_bars() {
        let (scripted, module) = scripted();
        scripted.reply_ok(&[]).reply_ok(&[0xC5]).reply_ok(&[0x60]).reply_ok(&[]);
        let mut chip = PawnSuperIo::new(module);
        chip.select_slot(SuperIoSlot::Primary).unwrap();
        assert_eq!(chip.config_read(0x20), Ok(0xC5));
        assert_eq!(chip.config_read(0x21), Ok(0x60));
        chip.discover_io_ranges().unwrap();
        let calls = scripted.calls();
        assert_eq!(calls[1], call("ioctl_superio_inb", &[0x20], 1));
        assert_eq!(calls[2], call("ioctl_superio_inb", &[0x21], 1));
        assert_eq!(calls[3], call("ioctl_find_bars", &[], 0));
    }

    #[test]
    fn config_word_is_big_endian() {
        let (scripted, module) = scripted();
        scripted.reply_ok(&[]).reply_ok(&[0x86]).reply_ok(&[0x28]);
        let mut chip = PawnSuperIo::new(module);
        chip.select_slot(SuperIoSlot::Primary).unwrap();
        assert_eq!(chip.config_read_word(0x20), Ok(0x8628));
    }

    #[test]
    fn a_bank_write_is_only_possible_right_after_the_bank_select_index() {
        let (scripted, module) = scripted();
        let mut chip = PawnSuperIo::new(module);
        chip.select_slot(SuperIoSlot::Primary).unwrap();

        // Without the index: refused, nothing is written.
        assert_rejected(chip.hwm_write_bank(0x0290, 1), "bank write without an index");

        // With another index: refused.
        chip.hwm_set_index(0x0290, 0x73).unwrap();
        assert_rejected(chip.hwm_write_bank(0x0290, 1), "bank write after another index");

        // With the bank-select index at another base: refused.
        chip.hwm_set_index(0x0290, 0x4E).unwrap();
        assert_rejected(chip.hwm_write_bank(0x0A20, 1), "bank write at another base");

        // The index, then an unrelated read, then the write: refused.
        chip.hwm_set_index(0x0290, 0x4E).unwrap();
        chip.hwm_read_data(0x0290).unwrap();
        assert_rejected(chip.hwm_write_bank(0x0290, 1), "bank write after a read");

        // The allowed sequence.
        chip.hwm_set_index(0x0290, 0x4E).unwrap();
        chip.hwm_write_bank(0x0290, 1).unwrap();
        // The permission is consumed by one write.
        assert_rejected(chip.hwm_write_bank(0x0290, 1), "second bank write on one index");

        let writes: Vec<_> = scripted
            .calls()
            .into_iter()
            .filter(|c| c.function == "ioctl_pio_outb")
            .map(|c| c.input)
            .collect();
        assert_eq!(
            writes,
            [
                vec![0x0295, 0x73],
                vec![0x0295, 0x4E],
                vec![0x0295, 0x4E],
                vec![0x0295, 0x4E],
                vec![0x0296, 0x01],
            ]
        );
    }

    #[test]
    fn only_banks_0_to_0x0f_and_the_high_byte_select_are_written() {
        let (scripted, module) = scripted();
        let mut chip = PawnSuperIo::new(module);
        chip.select_slot(SuperIoSlot::Primary).unwrap();
        for refused in [0x10, 0x40, 0x81, 0xFF] {
            chip.hwm_set_index(0x0290, 0x4E).unwrap();
            let error = chip.hwm_write_bank(0x0290, refused).unwrap_err();
            assert!(error.to_string().contains(&format!("bank {refused:#x}")), "{error}");
        }
        for accepted in [0x00, 0x0F, 0x80] {
            chip.hwm_set_index(0x0290, 0x4E).unwrap();
            chip.hwm_write_bank(0x0290, accepted).unwrap();
        }
        let data_port_writes: Vec<_> = scripted
            .calls()
            .into_iter()
            .filter(|c| c.function == "ioctl_pio_outb" && c.input[0] == 0x0296)
            .map(|c| c.input[1])
            .collect();
        assert_eq!(data_port_writes, [0x00, 0x0F, 0x80], "refused banks reach no port");
    }

    #[test]
    fn hwm_reads_use_the_address_and_data_ports() {
        let (scripted, module) = scripted();
        scripted.reply_ok(&[0x73]).reply_ok(&[0x2B]);
        let mut chip = PawnSuperIo::new(module);
        assert_eq!(chip.hwm_read_index(0x0290), Ok(0x73));
        assert_eq!(chip.hwm_read_data(0x0290), Ok(0x2B));
        assert_eq!(
            scripted.calls(),
            [call("ioctl_pio_inb", &[0x0295], 1), call("ioctl_pio_inb", &[0x0296], 1)]
        );
    }

    #[test]
    fn smbus_reads_use_byte_data_and_word_data_protocols_in_the_fixed_signature() {
        let (scripted, module) = scripted();
        scripted.reply_ok(&[0x0C]).reply_ok(&[0xC001]);
        let mut bus = PawnSmbus::new(module);
        assert_eq!(bus.read_byte_data(0x50, 2), Ok(0x0C));
        assert_eq!(bus.read_word_data(0x18, 5), Ok(0xC001));
        assert_eq!(
            scripted.calls(),
            [
                call("ioctl_smbus_xfer", &[0x50, 1, 2, 2, 0, 0, 0, 0, 0], 5),
                call("ioctl_smbus_xfer", &[0x18, 1, 5, 3, 0, 0, 0, 0, 0], 5),
            ],
            "nine input cells and five output cells, as the module's signature requires"
        );
    }

    #[test]
    fn a_read_value_wider_than_its_protocol_is_rejected() {
        let (scripted, module) = scripted();
        scripted.reply_ok(&[0x100]).reply_ok(&[0x1_0000]);
        let mut bus = PawnSmbus::new(module);
        let byte = bus.read_byte_data(0x50, 0).unwrap_err();
        assert_eq!(
            byte.to_string(),
            "(ioctl_smbus_xfer byte read): expected a value that fits one byte | received: 0x100"
        );
        let word = bus.read_word_data(0x18, 5).unwrap_err();
        assert_eq!(
            word.to_string(),
            "(ioctl_smbus_xfer word read): expected a value that fits one word | received: 0x10000"
        );
    }

    #[cfg(feature = "spd-paging")]
    #[test]
    fn the_only_smbus_write_targets_a_page_select_address() {
        let (scripted, module) = scripted();
        let mut bus = PawnSmbus::new(module);
        bus.select_spd_page(0).unwrap();
        bus.select_spd_page(1).unwrap();
        assert_eq!(
            scripted.calls(),
            [
                call("ioctl_smbus_xfer", &[0x36, 0, 0, 1, 0, 0, 0, 0, 0], 5),
                call("ioctl_smbus_xfer", &[0x37, 0, 0, 1, 0, 0, 0, 0, 0], 5),
            ]
        );
        for page in [2, 7, 0x36, 0xFF] {
            assert_rejected(bus.select_spd_page(page), &format!("SPD page {page:#x}"));
        }
        assert_eq!(scripted.calls().len(), 2, "refused pages must not reach the driver");
    }

    #[cfg(feature = "spd-paging")]
    #[test]
    #[should_panic(expected = "(smbus write): expected target 0x36 or 0x37 | received: 0x50")]
    fn a_write_to_a_device_address_trips_the_assertion_before_the_driver() {
        let (scripted, module) = scripted();
        let bus = PawnSmbus::new(module);
        // Only reachable from inside this module: the trait has no such method.
        let _ = bus.write_page_select(0x50);
        assert!(scripted.calls().is_empty());
    }

    /// The driver calls of one fan-register write at base `0x0A20`: bank
    /// select, index, data, then back to bank 0.
    #[cfg(feature = "fan-control")]
    fn fan_write_calls(bank: u8, index: u8, value: u8) -> Vec<RecordedCall> {
        vec![
            call("ioctl_pio_outb", &[0x0A25, 0x4E], 0),
            call("ioctl_pio_outb", &[0x0A26, u64::from(bank)], 0),
            call("ioctl_pio_outb", &[0x0A25, u64::from(index)], 0),
            call("ioctl_pio_outb", &[0x0A26, u64::from(value)], 0),
            call("ioctl_pio_outb", &[0x0A25, 0x4E], 0),
            call("ioctl_pio_outb", &[0x0A26, 0], 0),
        ]
    }

    #[cfg(feature = "fan-control")]
    #[test]
    fn a_fan_register_write_selects_the_bank_writes_the_data_and_leaves_bank_zero() {
        let (scripted, module) = scripted();
        let mut io = PawnSuperIo::new(module);
        io.hwm_write_fan_register(0x0A20, 0x0109, 0x80).unwrap();
        io.hwm_write_fan_register(0x0A20, 0x0902, 0x00).unwrap();
        let mut expected = fan_write_calls(0x01, 0x09, 0x80);
        expected.extend(fan_write_calls(0x09, 0x02, 0x00));
        assert_eq!(scripted.calls(), expected);
    }

    #[cfg(feature = "fan-control")]
    #[test]
    fn a_fan_register_write_to_any_other_register_never_reaches_the_driver() {
        let (scripted, module) = scripted();
        let mut io = PawnSuperIo::new(module);
        // The output type, a temperature source, the duty read-back, the
        // bank-select register itself, and a register on a bank only a later
        // chip has.
        for address in [0x0004, 0x0100, 0x0001, 0x004E, 0x0621, 0x0A09, 0x0B09, 0x0103, 0xFFFF] {
            let error = io.hwm_write_fan_register(0x0A20, address, 0xFF).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!(
                    "(hwm_write_fan_register): expected a fan-mode or manual-duty register of the NCT6776F or NCT6779D | received: address {address:#06x}"
                )
            );
        }
        assert!(scripted.calls().is_empty(), "refused writes must not reach the driver");
    }

    #[cfg(feature = "fan-control")]
    #[test]
    fn a_failed_fan_register_write_still_returns_to_bank_zero_and_reports_the_error() {
        let (scripted, module) = scripted();
        // Bank select and bank number succeed; the index write fails.
        scripted
            .reply_ok(&[])
            .reply_ok(&[])
            .reply_err(DriverError::Timeout { function: "ioctl_pio_outb".into() });
        let mut io = PawnSuperIo::new(module);
        let error = io.hwm_write_fan_register(0x0A20, 0x0109, 0x80).unwrap_err();
        assert_eq!(
            error,
            BusError::Driver(DriverError::Timeout { function: "ioctl_pio_outb".into() })
        );
        let calls = scripted.calls();
        assert_eq!(calls.len(), 5, "the data write is skipped, the bank reset is attempted");
        assert_eq!(calls[3], call("ioctl_pio_outb", &[0x0A25, 0x4E], 0));
        assert_eq!(calls[4], call("ioctl_pio_outb", &[0x0A26, 0], 0));
    }

    #[test]
    fn a_missing_smbus_device_is_a_no_device_error() {
        let (scripted, module) = scripted();
        scripted.reply_err(DriverError::NoSuchDevice { function: "ioctl_smbus_xfer".into() });
        let mut bus = PawnSmbus::new(module);
        assert!(bus.read_byte_data(0x57, 0).unwrap_err().is_no_device());
    }

    #[test]
    fn a_pch_read_is_one_call_with_no_input_and_names_the_route() {
        let (scripted, module) = scripted();
        scripted.reply_ok(&[0x00C8, 1]).reply_ok(&[0x8000_0231, 2]);
        let mut sensor = PawnPchThermal::new(module);
        assert_eq!(sensor.read_raw(), Ok(PchReading { raw: 0x00C8, route: PchRoute::PciBar0 }));
        assert_eq!(
            sensor.read_raw(),
            Ok(PchReading { raw: 0x8000_0231, route: PchRoute::FixedPwrm })
        );
        // The module has no write function; the only call is the raw read.
        assert_eq!(
            scripted.calls(),
            [call("ioctl_read_raw", &[], 2), call("ioctl_read_raw", &[], 2)]
        );
    }

    #[test]
    fn a_pch_read_with_an_unknown_route_or_a_wide_register_is_rejected() {
        let (scripted, module) = scripted();
        scripted.reply_ok(&[0x00C8, 3]).reply_ok(&[0x1_0000_0000, 2]);
        let mut sensor = PawnPchThermal::new(module);
        assert_eq!(
            sensor.read_raw().unwrap_err().to_string(),
            "(ioctl_read_raw): expected route 1 (PCI thermal BAR0) or 2 (fixed PWRM window) | \
             received: route 3"
        );
        assert_eq!(
            sensor.read_raw().unwrap_err().to_string(),
            "(ioctl_read_raw): expected a register value that fits 32 bits | received: 0x100000000"
        );
    }

    #[test]
    fn a_pch_read_that_the_module_declines_keeps_the_driver_error() {
        let (scripted, module) = scripted();
        scripted.reply_err(DriverError::NotReady { function: "ioctl_read_raw".into() });
        let mut sensor = PawnPchThermal::new(module);
        assert!(matches!(sensor.read_raw(), Err(BusError::Driver(DriverError::NotReady { .. }))));
    }
}
