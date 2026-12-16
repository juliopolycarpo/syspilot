//! Windows operations for process scheduling rules.

use std::io;

use syspilot_proto::process::{
    Eco, Priority, ProcessId, ProcessRow, Settings, image_path, inspect, pids, power_throttling,
    process_times, read_settings,
};
use syspilot_proto::win::{OwnedHandle, process_token, token_user_sid};
use windows_sys::Win32::Foundation::WAIT_TIMEOUT;
use windows_sys::Win32::Security::TOKEN_QUERY;
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::System::Threading::{
    ABOVE_NORMAL_PRIORITY_CLASS, BELOW_NORMAL_PRIORITY_CLASS, HIGH_PRIORITY_CLASS,
    IDLE_PRIORITY_CLASS, IsProcessCritical, NORMAL_PRIORITY_CLASS, OpenProcess,
    PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_INFORMATION, PROCESS_SYNCHRONIZE,
    ProcessPowerThrottling, REALTIME_PRIORITY_CLASS, SetPriorityClass, SetProcessInformation,
    WaitForSingleObject,
};

use crate::process_rules::Processes;

/// Read and change process scheduling on this machine.
pub(crate) struct NativeProcesses;

impl Processes for NativeProcesses {
    fn pids(&mut self) -> io::Result<Vec<u32>> {
        pids()
    }

    fn inspect(&mut self, pid: u32) -> io::Result<ProcessRow> {
        inspect(pid)
    }

    fn apply(&mut self, id: ProcessId, path: &str, settings: Settings) -> io::Result<Settings> {
        let process = open_target(id, path)?;
        let priority = settings.priority.map(|priority| set_priority(&process, priority));
        let eco = settings.eco.map(|eco| set_eco(&process, eco));
        // If neither requested write worked, tell the caller how Windows
        // refused it. After a partial write the observed state tells the
        // caller what to report and which settings it may need to restore.
        match (priority, eco) {
            (Some(Err(error)), None | Some(Err(_))) | (None, Some(Err(error))) => Err(error),
            _ => Ok(read_settings(&process)),
        }
    }
}

fn open_target(id: ProcessId, path: &str) -> io::Result<OwnedHandle> {
    let rights = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SET_INFORMATION | PROCESS_SYNCHRONIZE;
    // SAFETY: no pointers are passed.
    let raw = unsafe { OpenProcess(rights, 0, id.pid) };
    // SAFETY: OpenProcess created a handle for us or returned null on failure.
    let process = unsafe { OwnedHandle::new(raw) }?;
    // Keep this handle through the writes. A PID lookup alone can select a
    // different process after Windows reuses the PID.
    let (created, _) = process_times(&process)?;
    let image = image_path(&process)?;
    if created != id.created || image != path {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "(process {}): expected {path} created {} | received: {image} created {created}",
                id.pid, id.created
            ),
        ));
    }
    check_target(&process, id.pid)?;
    Ok(process)
}

fn check_target(process: &OwnedHandle, pid: u32) -> io::Result<()> {
    let mut critical = 0;
    // SAFETY: process has query access and critical is an out-pointer.
    if unsafe { IsProcessCritical(process.raw(), &mut critical) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut session = 0;
    // SAFETY: the open process handle keeps pid from being reused, and
    // session is a valid out-pointer.
    if unsafe { ProcessIdToSessionId(pid, &mut session) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = process_token(process, TOKEN_QUERY)?;
    let owner = token_user_sid(&token);
    if critical != 0
        || session == 0
        || matches!(owner.as_deref(), None | Some("S-1-5-18" | "S-1-5-19" | "S-1-5-20"))
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "(process {pid}): expected a noncritical user process | received: session {session}, critical {}, user SID {owner:?}",
                critical != 0
            ),
        ));
    }
    // SAFETY: the handle has synchronize access, and zero requests no wait.
    let status = unsafe { WaitForSingleObject(process.raw(), 0) };
    if status != WAIT_TIMEOUT {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "(process {pid}): expected a running process | received: wait status {status:#x}"
            ),
        ));
    }
    Ok(())
}

fn set_priority(process: &OwnedHandle, priority: Priority) -> io::Result<()> {
    let class = match priority {
        Priority::Low => IDLE_PRIORITY_CLASS,
        Priority::BelowNormal => BELOW_NORMAL_PRIORITY_CLASS,
        Priority::Normal => NORMAL_PRIORITY_CLASS,
        Priority::AboveNormal => ABOVE_NORMAL_PRIORITY_CLASS,
        Priority::High => HIGH_PRIORITY_CLASS,
        Priority::Realtime => REALTIME_PRIORITY_CLASS,
    };
    // SAFETY: process has set-information access and class is a documented
    // process priority class.
    if unsafe { SetPriorityClass(process.raw(), class) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn set_eco(process: &OwnedHandle, eco: Eco) -> io::Result<()> {
    let mut power = power_throttling(process)?;
    let speed = PROCESS_POWER_THROTTLING_EXECUTION_SPEED;
    // Keep the process's other power settings, including its timer
    // resolution preference, when changing execution speed throttling.
    power.ControlMask &= !speed;
    power.StateMask &= !speed;
    if eco != Eco::System {
        power.ControlMask |= speed;
        if eco == Eco::On {
            power.StateMask |= speed;
        }
    }
    power.StateMask &= power.ControlMask;
    // SAFETY: process has set-information access and power matches the class.
    if unsafe {
        SetProcessInformation(
            process.raw(),
            ProcessPowerThrottling,
            (&raw const power).cast(),
            size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::windows::process::CommandExt as _;
    use std::process::{Child, Command, Stdio};

    use super::*;

    struct WaitingChild(Child);

    impl Drop for WaitingChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn rejects_a_stale_identity_even_with_the_right_executable() {
        let pid = std::process::id();
        let row = inspect(pid).expect("current process should be readable");
        let path = row.path.expect("current process should have a path");
        let id = ProcessId { pid, created: 0 };
        let error = open_target(id, &path).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        let message = error.to_string();
        assert!(
            message.contains("created 0"),
            "(stale process): expected creation time mismatch | received: {message}"
        );
        let live = row.id.expect("current process should have a creation time");
        let wrong_path = "SysPilot-Test.different.exe";
        let error = open_target(live, wrong_path).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        let message = error.to_string();
        assert!(
            message.contains(wrong_path),
            "(stale process): expected wrong path {wrong_path} | received: {message}"
        );
    }

    #[test]
    fn verifies_scheduling_settings_on_a_disposable_process() {
        let shell = syspilot_proto::win::windows_directory().unwrap().join("System32/cmd.exe");
        let child = WaitingChild(
            Command::new(shell)
                .args(["/D", "/C", "pause"])
                .creation_flags(NORMAL_PRIORITY_CLASS)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("expected idle test process"),
        );
        let pid = child.0.id();
        let mut native = NativeProcesses;
        let pids = native.pids().unwrap();
        assert!(
            pids.contains(&pid),
            "(native process list): expected PID {pid} | received: {pids:?}"
        );
        let row = native.inspect(pid).unwrap();
        let id = row.id.expect("expected known process identity");
        let path = row.path.expect("expected known process path");
        // SAFETY: no pointers are passed.
        let raw = unsafe {
            OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SET_INFORMATION, 0, pid)
        };
        // SAFETY: OpenProcess created a handle for us or returned null.
        let handle = unsafe { OwnedHandle::new(raw) }.unwrap();

        use windows_sys::Win32::System::Threading::{
            PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        };
        let timer = PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION;
        let power = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: timer,
            StateMask: timer,
        };
        // SAFETY: the test's child is open for set-information and power
        // matches the class.
        let set_timer = unsafe {
            SetProcessInformation(
                handle.raw(),
                ProcessPowerThrottling,
                (&raw const power).cast(),
                size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
            )
        };
        assert_ne!(
            set_timer,
            0,
            "(test process timer): expected throttling accepted | received: {}",
            io::Error::last_os_error()
        );

        let settings = Settings { priority: Some(Priority::BelowNormal), eco: Some(Eco::On) };
        let result = native.apply(id, &path, settings);
        // The test runner may run on session zero or under a system account.
        // The native entry point refuses those processes.
        let guarded = match result {
            Ok(observed) => {
                assert_eq!(
                    observed, settings,
                    "(scheduling): expected {settings:?} | received: {observed:?}"
                );
                false
            }
            Err(error) => {
                assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
                let message = error.to_string();
                assert!(
                    message.contains("noncritical user process"),
                    "(guard): expected a protected-process refusal | received: {message}"
                );
                set_priority(&handle, Priority::BelowNormal).unwrap();
                set_eco(&handle, Eco::On).unwrap();
                true
            }
        };
        for eco in [Eco::On, Eco::Off, Eco::System] {
            let expected = Settings { priority: settings.priority, eco: Some(eco) };
            if guarded {
                set_eco(&handle, eco).unwrap();
            } else {
                let observed = native.apply(id, &path, expected).unwrap();
                assert_eq!(
                    observed, expected,
                    "(scheduling): expected {expected:?} | received: {observed:?}"
                );
            }
            let observed = read_settings(&handle);
            assert_eq!(
                observed, expected,
                "(scheduling): expected {expected:?} | received: {observed:?}"
            );
            let power = power_throttling(&handle).unwrap();
            assert_eq!(
                power.ControlMask & timer,
                timer,
                "(timer control): expected mask containing {timer:#x} | received: {:#x}",
                power.ControlMask
            );
            assert_eq!(
                power.StateMask & timer,
                timer,
                "(timer state): expected mask containing {timer:#x} | received: {:#x}",
                power.StateMask
            );
        }
    }
}
