//! Named fakes for the worker's fan control: a validated board whose NCT6779D
//! is replayed from a fixture, and nothing that touches a real driver.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use syspilot_hw::bus::replay::{ReplaySuperIo, SuperIoWrite, superio_hwm_key};
use syspilot_hw::bus::{BusKind, FakeBusLocks, Fixture, SuperIoSlot};
use syspilot_hw::chips::Detected;
use syspilot_hw::chips::nct67xx::Chip;
use syspilot_hw::driver::ModuleError;
use syspilot_hw::fan::board::BoardCatalog;
use syspilot_hw::fan::failsafe::{ControlSnapshot, OriginalStore, StoreError};
use syspilot_hw::fan::session::{FanSession, recorded_channel_keys};
use syspilot_proto::profile::{CurvePoint, FanCurve};

use crate::fans::{Access, FanAccess, OpenError};

/// The BIOS' mode register on the replayed chip: SmartFan IV.
pub const BIOS_MODE: u8 = 0x45;
/// The BIOS' duty on the replayed chip.
const BIOS_DUTY: u8 = 0x66;
/// The sensor the test curves read.
pub const CPU: &str = "cpu.package.temp";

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
tach = 1
label = "CPU fan"
min-duty = 20
may-stop = false
"#;

/// The records of an original store, shared by every session of one access,
/// which is how a "restarted" worker finds what a "crashed" one saved.
type Records = Arc<Mutex<Vec<(String, ControlSnapshot)>>>;

/// An original store over [`Records`].
struct SharedStore(Records);

impl OriginalStore for SharedStore {
    fn load(&mut self, channel: &str) -> Result<Option<ControlSnapshot>, StoreError> {
        let records = locked(&self.0);
        Ok(records.iter().find(|(id, _)| id == channel).map(|(_, record)| record.clone()))
    }
    fn save(&mut self, channel: &str, original: &ControlSnapshot) -> Result<(), StoreError> {
        let mut records = locked(&self.0);
        records.retain(|(id, _)| id != channel);
        records.push((channel.to_owned(), original.clone()));
        Ok(())
    }
    fn clear(&mut self, channel: &str) -> Result<(), StoreError> {
        locked(&self.0).retain(|(id, _)| id != channel);
        Ok(())
    }
    fn channels(&mut self) -> Result<Vec<String>, StoreError> {
        Ok(locked(&self.0).iter().map(|(id, _)| id.clone()).collect())
    }
}

/// The writes one replayed chip received.
type WriteLog = Arc<Mutex<Vec<SuperIoWrite>>>;

/// What a test looks at after the fact.
#[derive(Clone, Default)]
pub struct ReplayHandles {
    logs: Arc<Mutex<Vec<WriteLog>>>,
    directories: Arc<Mutex<Vec<String>>>,
    records: Records,
    buses: Arc<Mutex<Vec<Weak<FakeBusLocks>>>>,
    /// Another tool holds the ISA bus: buses opened from now on start held.
    isa_held: Arc<AtomicBool>,
    /// The store can't be read.
    store_unreadable: Arc<AtomicBool>,
    /// What loading the driver module fails with, while set.
    module_failure: Arc<Mutex<Option<ModuleError>>>,
}

impl ReplayHandles {
    /// How many of the buses the sessions opened are still held by anything:
    /// a session, or a panic hook that kept one alive.
    pub fn buses_still_open(&self) -> usize {
        locked(&self.buses).iter().filter(|bus| bus.strong_count() > 0).count()
    }

    /// Another monitoring tool takes the ISA bus mutex (`true`) or lets go
    /// of it, on every bus a session opened and still holds, and on the ones
    /// opened from now on.
    pub fn hold_isa_bus_elsewhere(&self, held: bool) {
        self.isa_held.store(held, Ordering::Relaxed);
        let buses: &[BusKind] = if held { &[BusKind::Isa] } else { &[] };
        for bus in locked(&self.buses).iter().filter_map(Weak::upgrade) {
            bus.set_held_by_another_program(buses);
        }
    }

    /// From now on, an attempt on a bus another tool holds waits `wait`
    /// before it fails, as the real mutex does for 100 ms, on every bus a
    /// session opened and still holds.
    pub fn make_a_held_bus_take(&self, wait: Duration) {
        for bus in locked(&self.buses).iter().filter_map(Weak::upgrade) {
            bus.wait_when_contended(wait);
        }
    }

    /// From now on, an open fails to load the driver module with `failure`;
    /// `None` loads it again.
    pub fn fail_module_load(&self, failure: Option<ModuleError>) {
        *locked(&self.module_failure) = failure;
    }

    /// From now on, an open can't read the store (`true`) or can again.
    pub fn fail_store(&self, unreadable: bool) {
        self.store_unreadable.store(unreadable, Ordering::Relaxed);
    }

    /// The channels the store holds a saved original for.
    pub fn stored_channels(&self) -> Vec<String> {
        locked(&self.records).iter().map(|(id, _)| id.clone()).collect()
    }

    /// The fan registers written so far, over every session, as
    /// `(address, value)`.
    pub fn fan_writes(&self) -> Vec<(u16, u8)> {
        let logs = locked(&self.logs);
        logs.iter().flat_map(fan_writes_in).collect()
    }

    /// The fan registers the `index`th session opened wrote, which tells
    /// that session's own hand-back from a later session's recovery of the
    /// same record. Empty for a session that was never opened.
    pub fn fan_writes_of_session(&self, index: usize) -> Vec<(u16, u8)> {
        locked(&self.logs).get(index).map(fan_writes_in).unwrap_or_default()
    }

    /// The store directories the plans named, in order.
    pub fn directories(&self) -> Vec<String> {
        locked(&self.directories).clone()
    }
}

/// The fan-register writes of one chip's log, as `(address, value)`.
fn fan_writes_in(log: &WriteLog) -> Vec<(u16, u8)> {
    locked(log)
        .iter()
        .filter_map(|write| match write {
            SuperIoWrite::HwmFanRegister { address, value, .. } => Some((*address, *value)),
            _ => None,
        })
        .collect()
}

/// The guard of a fake's mutex; a poisoned one still holds what was logged.
fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Opens a session on a fresh replayed chip each time, or refuses with a
/// fixed reason.
struct ReplayAccess {
    handles: ReplayHandles,
    refuse: Option<String>,
    /// The chip's mode register as each fresh replayed chip holds it.
    mode: u8,
}

impl FanAccess for ReplayAccess {
    fn open(
        &mut self,
        curves: &[FanCurve],
        store_directory: &Path,
    ) -> Result<Option<FanSession>, OpenError> {
        locked(&self.handles.directories).push(store_directory.display().to_string());
        if let Some(refusal) = &self.refuse {
            return Err(refusal.clone().into());
        }
        if self.handles.store_unreadable.load(Ordering::Relaxed) {
            let error = StoreError("an injected read failure".into());
            return Err(OpenError::from_store(&error, vec!["board.pwm1".into()]));
        }
        let recorded = recorded_channel_keys(&mut SharedStore(self.handles.records.clone()))
            .map_err(|error| error.to_string())?;
        if let Some(failure) = locked(&self.handles.module_failure).as_ref() {
            return Err(OpenError::from_module(failure, recorded));
        }
        let mut fixture = Fixture::new();
        for (address, value) in [(0x102u16, self.mode), (0x109, BIOS_DUTY), (0x001, BIOS_DUTY)] {
            fixture.set(
                superio_hwm_key(SuperIoSlot::Primary, (address >> 8) as u8, address as u8),
                u64::from(value),
            );
        }
        let io = ReplaySuperIo::new(fixture);
        locked(&self.handles.logs).push(io.write_log());
        // The bus lock stands for the open driver handle: the session's bus
        // holds it, so it lives exactly as long as something holds the bus.
        let locks = Arc::new(if self.handles.isa_held.load(Ordering::Relaxed) {
            FakeBusLocks::held_by_another_program(&[BusKind::Isa])
        } else {
            FakeBusLocks::free()
        });
        locked(&self.handles.buses).push(Arc::downgrade(&locks));
        let catalog = BoardCatalog::parse("test", BOARD).map_err(|error| error.to_string())?;
        let grant = catalog
            .offer("ACME", "TEST BOARD", Chip::Nct6779D)
            .map_err(|reason| reason.to_string())?;
        let detected = Detected::Nuvoton {
            slot: SuperIoSlot::Primary,
            chip: Chip::Nct6779D,
            id_and_revision: 0xC562,
            base: 0x0A20,
            lock_register: 0,
        };
        FanSession::start(
            &grant,
            &detected,
            curves,
            Box::new(io),
            locks,
            Box::new(SharedStore(self.handles.records.clone())),
        )
        .map_err(|error| OpenError::from_session(&error, recorded))
    }
}

/// An access on the replayed validated board, and the handles to inspect it.
pub fn replay_access() -> (Access, ReplayHandles) {
    let handles = ReplayHandles::default();
    let access = ReplayAccess { handles: handles.clone(), refuse: None, mode: BIOS_MODE };
    (Box::new(access), handles)
}

/// An access on the replayed board as a crashed worker left it: output 1 in
/// manual mode (the mode register with its high nibble cleared) and its saved
/// BIOS registers still in the store.
pub fn crashed_replay_access() -> (Access, ReplayHandles) {
    let handles = ReplayHandles::default();
    locked(&handles.records).push((
        "pwm1".into(),
        ControlSnapshot { registers: vec![(0x109, BIOS_DUTY), (0x102, BIOS_MODE)] },
    ));
    let access = ReplayAccess { handles: handles.clone(), refuse: None, mode: BIOS_MODE & 0x0F };
    (Box::new(access), handles)
}

/// An access that always refuses with `reason`, as a busy bus would.
pub fn refusing_access(reason: &str) -> (Access, ReplayHandles) {
    let handles = ReplayHandles::default();
    let access =
        ReplayAccess { handles: handles.clone(), refuse: Some(reason.to_owned()), mode: BIOS_MODE };
    (Box::new(access), handles)
}

/// A three-point curve for `board.pwm1` driven by [`CPU`]: 20 % at 30 degrees,
/// 60 % at 60, 100 % at 80.
pub fn curve(enabled: bool) -> FanCurve {
    FanCurve {
        channel: "board.pwm1".into(),
        enabled,
        sources: vec![CPU.into()],
        points: vec![CurvePoint(30, 20), CurvePoint(60, 60), CurvePoint(80, 100)],
        hysteresis_c: 0,
        min_duty_pct: 0,
        ramp_pct_per_sec: 100,
    }
}
