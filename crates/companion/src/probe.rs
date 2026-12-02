//! Looking at the machine: the service's pipe and Windows Installer.

use syspilot_proto::message::UpdateState;
use syspilot_proto::win::{OwnedHandle, wide};
use syspilot_proto::{Client, ClientError, Instance};
use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
use windows_sys::Win32::System::Threading::{OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE};

use crate::watch::{Observation, Service};

/// The mutex Windows Installer holds while it runs an installation. See
/// "_MSIExecute Mutex" in the Windows Installer documentation.
const INSTALLER_MUTEX: &str = r"Global\_MSIExecute";

/// Something that can take one look at the machine.
pub trait Probe {
    /// What answers on the pipe and whether Windows Installer is busy.
    fn observe(&mut self) -> Observation;
}

/// The real machine, for the service of one instance.
pub struct MachineProbe {
    instance: Instance,
    /// The version that was running when the update was started: its
    /// status is the only one worth asking for.
    from: String,
}

impl MachineProbe {
    /// A probe for the service of `instance`, updating away from `from`.
    pub fn new(instance: Instance, from: &str) -> Self {
        Self { instance, from: from.to_owned() }
    }

    fn service(&self) -> Service {
        let mut client = match Client::connect(&self.instance) {
            Ok(client) => client,
            Err(ClientError::ProtocolMismatch { .. }) => return Service::OtherProtocol,
            Err(ClientError::NotRunning) => return Service::Absent,
            // A busy pipe, a service stopping halfway through the handshake,
            // or a pipe that is not the service's: no answer either way.
            Err(_) => return Service::Unknown,
        };
        let version = client.welcome().version.clone();
        if version != self.from {
            // A new service's first status waits for its first look at the
            // hardware; the handshake already says all that is needed.
            return Service::Answering { version, update: UpdateState::Idle };
        }
        match client.status() {
            Ok(status) => Service::Answering { version, update: status.update.state },
            Err(_) => Service::Unknown,
        }
    }
}

/// Whether Windows Installer runs an installation.
fn installer_busy() -> bool {
    mutex_exists(INSTALLER_MUTEX)
}

/// Whether a mutex called `name` exists, without ever taking it.
///
/// Windows Installer answers a call with `ERROR_INSTALL_ALREADY_RUNNING`
/// (1618) "while the _MSIExecute Mutex is set" (see "_MSIExecute Mutex",
/// <https://learn.microsoft.com/windows/win32/msi/-msiexecute-mutex>), and
/// nothing there says it waits for the mutex. A probe that took the mutex,
/// even for the microseconds it takes to give it back, could therefore turn
/// an installation that starts at that instant into a 1618, and fail the
/// update this window follows. Opening it with SYNCHRONIZE access, and
/// closing the handle, changes nothing for the installer.
///
/// Existence alone says "installing": the installer creates the mutex
/// when it runs its sequence and closes it afterwards (decision 68 has the
/// measurement).
fn mutex_exists(name: &str) -> bool {
    let name = wide(name);
    // SAFETY: `name` is NUL-terminated and outlives the call.
    let handle = unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, 0, name.as_ptr()) };
    // SAFETY: `OpenMutexW` returned `handle` to this caller alone, or null on
    // failure, which `new` refuses.
    match unsafe { OwnedHandle::new(handle) } {
        // The handle is closed on drop, and nothing was waited on.
        Ok(_) => true,
        // Absent: no installation runs.
        Err(error) if error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) => false,
        // Nothing is known: access denied, say, which still means it exists.
        // Busy is the answer that waits: idle would call a new version ready
        // before Windows Installer has committed it, and start the restart
        // timeout halfway through the installation. The watch's timeouts
        // bound the wait.
        Err(_) => true,
    }
}

impl Probe for MachineProbe {
    fn observe(&mut self) -> Observation {
        Observation { service: self.service(), installer_busy: installer_busy() }
    }
}

#[cfg(test)]
pub use fake::{PanickingProbe, ScriptedProbe, StuckProbe};

#[cfg(test)]
mod fake {
    use std::sync::mpsc::{self, Receiver, Sender};

    use super::*;

    /// A probe that plays back a list of looks, then repeats the last one.
    pub struct ScriptedProbe(pub Vec<Observation>);

    impl Probe for ScriptedProbe {
        fn observe(&mut self) -> Observation {
            if self.0.len() > 1 { self.0.remove(0) } else { self.0[0].clone() }
        }
    }

    /// A probe whose look does not return: a service that took the
    /// connection and never answers. The look returns once the [`Sender`]
    /// from [`StuckProbe::new`] is dropped, with a new version and an idle
    /// Windows Installer, which ends the watch and the thread.
    pub struct StuckProbe(Receiver<()>);

    impl StuckProbe {
        /// A probe that is stuck, and what lets it go by being dropped.
        pub fn new() -> (Self, Sender<()>) {
            let (release, stuck) = mpsc::channel();
            (Self(stuck), release)
        }
    }

    impl Probe for StuckProbe {
        fn observe(&mut self) -> Observation {
            // Nothing is ever sent: this waits for the sender to be dropped.
            _ = self.0.recv();
            Observation { service: Service::OtherProtocol, installer_busy: false }
        }
    }

    /// A probe whose look panics, as a thread that died would.
    pub struct PanickingProbe;

    impl Probe for PanickingProbe {
        fn observe(&mut self) -> Observation {
            panic!("(PanickingProbe): panics on purpose, as a watch thread that died would")
        }
    }
}

#[cfg(test)]
mod tests {
    use windows_sys::Win32::System::Threading::{ReleaseMutex, WaitForSingleObject};

    use super::*;

    #[test]
    fn a_service_that_is_not_there_is_absent() {
        let instance = Instance::named("SysPilot-Test.companion-absent").unwrap();
        let mut probe = MachineProbe::new(instance, "0.3.0");
        assert_eq!(probe.observe().service, Service::Absent);
    }

    /// Creates the mutex `name` in this process, owned or not, as Windows
    /// Installer does while it runs.
    fn create_mutex(name: &str, owned: bool) -> OwnedHandle {
        use windows_sys::Win32::System::Threading::CreateMutexW;
        let wide_name = wide(name);
        // SAFETY: `wide_name` is NUL-terminated; no security attributes.
        let created =
            unsafe { CreateMutexW(std::ptr::null(), i32::from(owned), wide_name.as_ptr()) };
        // SAFETY: `CreateMutexW` returned `created` to this caller alone.
        unsafe { OwnedHandle::new(created) }.unwrap()
    }

    #[test]
    fn an_absent_mutex_is_idle_and_one_that_exists_is_busy_held_or_not() {
        let name = format!(r"Local\SysPilot-Test.companion-mutex-{}", std::process::id());
        assert!(!mutex_exists(&name), "(absent mutex): expected idle | received: busy");

        let mutex = create_mutex(&name, true);
        assert!(mutex_exists(&name), "(held mutex): expected busy | received: idle");
        // SAFETY: this thread owns the mutex since its creation.
        unsafe { ReleaseMutex(mutex.raw()) };
        // Existence is the signal: a probe that took the mutex to look would
        // call this one idle, and the installer, which can't wait for it,
        // would fail with 1618 if it started meanwhile.
        assert!(
            mutex_exists(&name),
            "(mutex that exists but nobody holds): expected busy | received: idle"
        );
        drop(mutex);
        assert!(!mutex_exists(&name), "(mutex closed): expected idle | received: busy");
    }

    #[test]
    fn the_probe_leaves_a_free_mutex_free_for_the_installer() {
        use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
        let name = format!(r"Local\SysPilot-Test.companion-free-{}", std::process::id());
        let mutex = create_mutex(&name, false);
        // Looked at from another thread: a mutex is owned by a thread, and
        // a probe that took it there would hold it until it gave it back.
        let asked = {
            let name = name.clone();
            std::thread::spawn(move || mutex_exists(&name)).join().unwrap()
        };
        assert!(asked, "(free mutex): expected it seen | received: not found");
        // SAFETY: `mutex` is an open mutex handle.
        let taken = unsafe { WaitForSingleObject(mutex.raw(), 0) };
        assert_eq!(taken, WAIT_OBJECT_0, "(free mutex after the probe): expected it still free");
        // SAFETY: this thread took the mutex just above.
        unsafe { ReleaseMutex(mutex.raw()) };
    }

    #[test]
    fn a_mutex_that_cannot_be_opened_counts_as_busy() {
        use syspilot_proto::win::SecurityDescriptor;
        use windows_sys::Win32::System::Threading::CreateMutexW;
        let name = format!(r"Local\SysPilot-Test.companion-denied-{}", std::process::id());
        // No access for anyone but the right to read the security: opening
        // it to wait on is refused.
        let descriptor = SecurityDescriptor::from_sddl("D:P(A;;0x20000;;;WD)").unwrap();
        let attributes = descriptor.attributes();
        let wide_name = wide(&name);
        // SAFETY: `wide_name` is NUL-terminated and `attributes` borrows
        // `descriptor`, both alive for the call; not owned on creation.
        let created = unsafe { CreateMutexW(attributes.as_ptr(), 0, wide_name.as_ptr()) };
        // SAFETY: `CreateMutexW` returned `created` to this caller alone.
        let _mutex = unsafe { OwnedHandle::new(created) }.unwrap();
        assert!(mutex_exists(&name), "(mutex without wait right): expected busy | received: idle");
    }

    #[test]
    fn the_scripted_probe_repeats_its_last_look() {
        let gone = Observation { service: Service::Absent, installer_busy: true };
        let back = Observation { service: Service::OtherProtocol, installer_busy: false };
        let mut probe = ScriptedProbe(vec![gone.clone(), back.clone()]);
        assert_eq!([probe.observe(), probe.observe(), probe.observe()], [gone, back.clone(), back]);
    }
}
