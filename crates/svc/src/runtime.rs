//! Assembles the real service from its parts.

use std::sync::Arc;
use std::time::Duration;

use syspilot_engine::os::{Hive, Registry, reg_type};
use syspilot_engine::win::{self, WinRegistry};
use syspilot_proto::Instance;
use syspilot_proto::update::INSTALL_LOG;

use crate::catalog;
use crate::core::Core;
use crate::events::EventQueue;
use crate::host::{Host, HostParts};
use crate::logger::SensorLogger;
use crate::pipe;
use crate::privilege::is_process_elevated;
use crate::region::RegionKeeper;
use crate::region_job::ProcessRegionRunner;
use crate::storage::{DataDir, FileStore};
use crate::tuning::{FileApplyMark, ProcessTuner};
use crate::updates::{ProcessUpdater, Updater};
use crate::worker::WorkerHardware;

/// What a command that needs administrator rights says without them.
pub const NEEDS_ELEVATION: &str =
    "This needs administrator rights. Run it from an elevated terminal.";

/// Reads the Windows build number, e.g. 26100. Zero when it cannot be read.
pub fn os_build() -> u32 {
    let key = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
    let Ok(Some(value)) = WinRegistry.read(&Hive::Machine, key, "CurrentBuildNumber") else {
        return 0;
    };
    if value.kind != reg_type::SZ {
        return 0;
    }
    let units: Vec<u16> = value
        .data
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .take_while(|unit| *unit != 0)
        .collect();
    String::from_utf16_lossy(&units).trim().parse().unwrap_or(0)
}

/// Runs the service on the calling thread until it is told to stop.
/// `on_ready` is called once the service accepts requests.
pub fn serve(
    instance: &Instance,
    console: bool,
    queue: Arc<EventQueue>,
    on_ready: impl FnOnce(),
) -> Result<(), String> {
    if !is_process_elevated() {
        return Err(NEEDS_ELEVATION.into());
    }
    let data = DataDir::for_instance(instance);
    data.secure()?;
    // Taking the pipe name is also what makes this the only running copy,
    // so it happens before anything is applied.
    let writes = pipe::start(instance, queue.clone()).map_err(|error| match error.kind() {
        std::io::ErrorKind::PermissionDenied => {
            format!("{} is already running.", instance.name())
        }
        _ => format!("create the pipe {}: {error}", instance.pipe_name()),
    })?;

    let catalog = catalog::builtin().map_err(|error| format!("built-in catalog: {error}"))?;
    let build = os_build();
    let power = Box::new(win::WinPowerOptions);
    let region = RegionKeeper::new(
        Box::new(win::WinTimeAndLanguage),
        Box::new(ProcessRegionRunner::new(queue.clone())),
    );
    let store = FileStore::new(data.clone());
    let core = Core::new(win::os(), power, region, store, catalog, build, console);
    let logging = core.profile().logging.clone();
    // Only the installed product is replaced by a release. A console run or
    // a test instance looks for nothing and installs nothing.
    let updater: Option<Box<dyn Updater>> =
        (!console && instance.is_product()).then(|| -> Box<dyn Updater> {
            Box::new(ProcessUpdater::new(queue.clone(), data.updates()))
        });
    let parts = HostParts {
        instance: instance.clone(),
        console,
        os_build: build,
        hardware: Box::new(WorkerHardware::machine()),
        logger: SensorLogger::new(data.logs(), logging),
        log_dir: data.logs().display().to_string(),
        // The state directory is the one only SYSTEM and administrators can
        // write, which is what the saved BIOS registers need.
        fan_store_directory: data.state().display().to_string(),
        updater,
        update_log: data.updates().join(INSTALL_LOG).display().to_string(),
        tuner: Some(Box::new(ProcessTuner::new(queue.clone()))),
        tuning_mark: Some(Box::new(FileApplyMark::in_directory(data.state()))),
    };
    let mut host = Host::new(core, queue, parts)
        .map_err(|error| format!("create the sensor section: {error}"))?;
    on_ready();
    host.run();
    // The last answer, such as the one to `Shutdown`, and each subscriber's
    // `Stopping` event may still be on their way to the clients; the
    // process ending now would cut them off. The host's shutdown has
    // already failed the requests it parked or had not taken yet and
    // closed every subscription, so only what was handed over is waited
    // for, and the bound covers a client that stops reading.
    writes.wait_until_written(WRITE_GRACE);
    Ok(())
}

/// How long a stopping service waits for its last answers and events to
/// be written.
const WRITE_GRACE: Duration = Duration::from_secs(1);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn os_build_is_a_plausible_windows_build() {
        let build = os_build();
        assert!(build >= 10240, "expected a Windows 10 or later build number | received: {build}");
    }
}
