//! The processes of the system, their threads, modules and command lines.

use std::mem::size_of;
use std::path::PathBuf;
use std::ptr;

use windows::Wdk::System::SystemInformation::{NtQuerySystemInformation, SystemProcessInformation};
use windows::Wdk::System::Threading::{NtQueryInformationProcess, ProcessCommandLineInformation};
use windows::Win32::Foundation::{HANDLE, HMODULE, STATUS_INFO_LENGTH_MISMATCH, UNICODE_STRING};
use windows::Win32::System::ProcessStatus::{
    EnumProcessModulesEx, K32GetModuleBaseNameW, LIST_MODULES_ALL,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_ACCESS_RIGHTS, PROCESS_NAME_WIN32, PROCESS_QUERY_INFORMATION,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, PROCESS_VM_READ,
    QueryFullProcessImageNameW, TerminateProcess, WaitForSingleObject,
};
use windows::Win32::System::WindowsProgramming::{
    SYSTEM_PROCESS_INFORMATION, SYSTEM_THREAD_INFORMATION,
};
use windows::core::{Owned, PWSTR};

/// One thread, as the kernel reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThreadInfo {
    /// Its id.
    pub id: usize,
    /// How often it was switched to since it started.
    pub context_switches: u32,
    /// `KTHREAD_STATE`.
    pub state: u32,
    /// `KWAIT_REASON`, of use while it waits.
    pub wait_reason: u32,
}

/// One process, as the kernel reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessInfo {
    /// Its id.
    pub id: u32,
    /// The file name of its executable; empty for the idle process.
    pub name: String,
    /// When it started, in 100 ns units: with the id, what tells it from a
    /// later process that reused the id.
    pub created: i64,
    /// Processor time used so far, in 100 ns units.
    pub processor_time: i64,
    /// Private memory, in bytes.
    pub private_bytes: usize,
    /// Its threads.
    pub threads: Vec<ThreadInfo>,
}

/// Room for a system with a few hundred processes, in 8-byte units.
const SNAPSHOT_START_UNITS: usize = 64 * 1024;

/// Every process of the system.
pub fn snapshot() -> Result<Vec<ProcessInfo>, String> {
    // `u64` elements give the buffer the alignment the structures need.
    let mut buffer = vec![0u64; SNAPSHOT_START_UNITS];
    loop {
        let bytes = (buffer.len() * size_of::<u64>()) as u32;
        let mut needed = 0;
        // SAFETY: `buffer` is writable for `bytes` bytes and `needed` is a
        // valid out-pointer.
        let status = unsafe {
            NtQuerySystemInformation(
                SystemProcessInformation,
                buffer.as_mut_ptr().cast(),
                bytes,
                &mut needed,
            )
        };
        if status == STATUS_INFO_LENGTH_MISMATCH {
            // Processes start between two calls, so with room to spare.
            buffer = vec![0u64; needed as usize / size_of::<u64>() + SNAPSHOT_START_UNITS];
            continue;
        }
        status.ok().map_err(|error| format!("(processes): cannot list them: {error}"))?;
        return Ok(parse_snapshot(&buffer));
    }
}

fn parse_snapshot(buffer: &[u64]) -> Vec<ProcessInfo> {
    let mut processes = Vec::new();
    let mut offset = 0;
    loop {
        // SAFETY: `offset` is 0 or the sum of the offsets the kernel wrote,
        // each of which leads to another entry inside `buffer`.
        let entry = unsafe { buffer.as_ptr().byte_add(offset) };
        // SAFETY: an initialised entry starts there (see above).
        let process = unsafe { entry.cast::<SYSTEM_PROCESS_INFORMATION>().read_unaligned() };
        // SAFETY: the entry's threads follow it directly.
        let threads = unsafe { entry.byte_add(size_of::<SYSTEM_PROCESS_INFORMATION>()) };
        // The times are in the part the header calls reserved: creation,
        // user and kernel time end it, 8 bytes each.
        let time = |at: usize| {
            let mut bytes = [0; 8];
            bytes.copy_from_slice(&process.Reserved1[at..at + 8]);
            i64::from_ne_bytes(bytes)
        };
        processes.push(ProcessInfo {
            id: process.UniqueProcessId.0 as usize as u32,
            // SAFETY: the name points into `buffer`, which is alive.
            name: unsafe { unicode_text(&process.ImageName) },
            created: time(24),
            processor_time: time(32) + time(40),
            private_bytes: process.PrivatePageCount,
            threads: (0..process.NumberOfThreads as usize)
                .map(|index| {
                    // SAFETY: `NumberOfThreads` entries follow the process.
                    let thread = unsafe { threads.cast::<SYSTEM_THREAD_INFORMATION>().add(index) };
                    // SAFETY: as above, and the kernel initialised it.
                    let thread = unsafe { thread.read_unaligned() };
                    ThreadInfo {
                        id: thread.ClientId.UniqueThread.0 as usize,
                        // The field the header calls reserved.
                        context_switches: thread.Reserved3,
                        state: thread.ThreadState,
                        wait_reason: thread.WaitReason,
                    }
                })
                .collect(),
        });
        if process.NextEntryOffset == 0 {
            return processes;
        }
        offset += process.NextEntryOffset as usize;
    }
}

/// The text of a counted string; empty when it has none.
///
/// # Safety
///
/// `text.Buffer` must be null or readable for `text.Length` bytes.
unsafe fn unicode_text(text: &UNICODE_STRING) -> String {
    if text.Buffer.is_null() {
        return String::new();
    }
    // SAFETY: the caller vouches for the buffer; it is not null.
    let units = unsafe { std::slice::from_raw_parts(text.Buffer.0, usize::from(text.Length) / 2) };
    String::from_utf16_lossy(units)
}

/// The process `id`, or `None` when there is none.
pub fn find(id: u32) -> Result<Option<ProcessInfo>, String> {
    Ok(snapshot()?.into_iter().find(|process| process.id == id))
}

/// Opens the process `id` with `access`.
pub fn open(id: u32, access: PROCESS_ACCESS_RIGHTS) -> windows::core::Result<Owned<HANDLE>> {
    // SAFETY: a call by value; a wrong id is an error it returns.
    let handle = unsafe { OpenProcess(access, false, id) }?;
    // SAFETY: the handle is new and nothing else owns it.
    Ok(unsafe { Owned::new(handle) })
}

/// The full path of the executable of the process `id`, or `None` when it is
/// gone or can't be asked.
pub fn executable(id: u32) -> Option<PathBuf> {
    let process = open(id, PROCESS_QUERY_LIMITED_INFORMATION).ok()?;
    let mut buffer = vec![0u16; 32 * 1024];
    let mut length = buffer.len() as u32;
    // SAFETY: `process` is open; `buffer` is writable for `length` units.
    unsafe {
        QueryFullProcessImageNameW(
            *process,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut length,
        )
    }
    .ok()?;
    Some(PathBuf::from(String::from_utf16_lossy(&buffer[..length as usize])))
}

/// The command line of the process `id`, or `None` when it is gone or can't
/// be asked.
pub fn command_line(id: u32) -> Option<String> {
    let process = open(id, PROCESS_QUERY_LIMITED_INFORMATION).ok()?;
    // A command line has up to 32,767 units, behind a `UNICODE_STRING`.
    let mut buffer = vec![0u64; 9 * 1024];
    let mut needed = 0;
    // SAFETY: `process` is open; `buffer` is writable for the size passed.
    let status = unsafe {
        NtQueryInformationProcess(
            *process,
            ProcessCommandLineInformation,
            buffer.as_mut_ptr().cast(),
            (buffer.len() * size_of::<u64>()) as u32,
            &mut needed,
        )
    };
    status.ok().ok()?;
    // SAFETY: the call succeeded, so the buffer starts with the string.
    let text = unsafe { buffer.as_ptr().cast::<UNICODE_STRING>().read() };
    // SAFETY: its text follows it in `buffer`, which is alive.
    Some(unsafe { unicode_text(&text) })
}

/// The module names of the process `id`, in the order they were loaded.
pub fn module_names(id: u32) -> Result<Vec<String>, String> {
    let failed = |error: windows::core::Error| error.message().trim().to_owned();
    let process = open(id, PROCESS_QUERY_INFORMATION | PROCESS_VM_READ).map_err(failed)?;
    let mut modules = vec![HMODULE(ptr::null_mut()); 1024];
    let mut needed = 0;
    // SAFETY: `process` is open; `modules` is writable for the size passed.
    unsafe {
        EnumProcessModulesEx(
            *process,
            modules.as_mut_ptr(),
            size_of_val(modules.as_slice()) as u32,
            &mut needed,
            LIST_MODULES_ALL,
        )
    }
    .map_err(failed)?;
    modules.truncate(needed as usize / size_of::<HMODULE>());
    Ok(modules
        .into_iter()
        .map(|module| {
            let mut name = [0u16; 260];
            // SAFETY: `process` is open and `name` is a writable buffer; a
            // module that was unloaded since gives an empty name.
            let length = unsafe { K32GetModuleBaseNameW(*process, Some(module), &mut name) };
            String::from_utf16_lossy(&name[..length as usize])
        })
        .filter(|name| !name.is_empty())
        .collect())
}

/// How long [`end`] waits for a process to be gone, in milliseconds.
const END_LIMIT_MS: u32 = 10_000;

/// Ends the process `id` and waits until it is gone: `TerminateProcess` returns
/// before that, and until then its files can't be deleted. Best effort: it may
/// be gone already.
pub fn end(id: u32) {
    if let Ok(process) = open(id, PROCESS_TERMINATE | PROCESS_SYNCHRONIZE) {
        // SAFETY: `process` is open with the right to end it.
        let _ = unsafe { TerminateProcess(*process, 1) };
        // SAFETY: `process` is open with the right to wait for it.
        let _ = unsafe { WaitForSingleObject(*process, END_LIMIT_MS) };
    }
}

/// `KTHREAD_STATE` by value.
const STATES: [&str; 8] =
    ["Initialized", "Ready", "Running", "Standby", "Terminated", "Wait", "Transition", "Unknown"];

/// `KWAIT_REASON` by value.
const WAIT_REASONS: [&str; 39] = [
    "Executive",
    "FreePage",
    "PageIn",
    "PoolAllocation",
    "DelayExecution",
    "Suspended",
    "UserRequest",
    "WrExecutive",
    "WrFreePage",
    "WrPageIn",
    "WrPoolAllocation",
    "WrDelayExecution",
    "WrSuspended",
    "WrUserRequest",
    "WrSpare0",
    "WrQueue",
    "WrLpcReceive",
    "WrLpcReply",
    "WrVirtualMemory",
    "WrPageOut",
    "WrRendezvous",
    "WrKeyedEvent",
    "WrTerminated",
    "WrProcessInSwap",
    "WrCpuRateControl",
    "WrCalloutStack",
    "WrKernel",
    "WrResource",
    "WrPushLock",
    "WrMutex",
    "WrQuantumEnd",
    "WrDispatchInt",
    "WrPreempted",
    "WrYieldExecution",
    "WrFastMutex",
    "WrGuardedMutex",
    "WrRundown",
    "WrAlertByThreadId",
    "WrDeferredPreempt",
];

impl ThreadInfo {
    /// Its state, and what a waiting one waits for: `Wait/WrLpcReply`.
    pub fn state_name(&self) -> String {
        let state = STATES.get(self.state as usize).copied().unwrap_or("Unknown");
        if state != "Wait" {
            return state.to_owned();
        }
        match WAIT_REASONS.get(self.wait_reason as usize) {
            Some(reason) => format!("Wait/{reason}"),
            None => format!("Wait/Reason{}", self.wait_reason),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bounded::fixture::{Stopped, sleeper};
    use crate::bounded::{NO_WINDOW, system32};
    use crate::scratch::ScratchDir;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    #[test]
    fn this_process_is_in_the_snapshot_with_its_threads_and_times() {
        let own = find(std::process::id()).unwrap().unwrap();
        let executable = std::env::current_exe().unwrap();
        assert_eq!(own.name, executable.file_name().unwrap().to_str().unwrap());
        assert!(!own.threads.is_empty());
        assert!(own.threads.iter().any(|thread| thread.context_switches > 0), "{own:?}");
        assert!(own.private_bytes > 0);
        assert!(own.created > 0);
        assert!(own.processor_time >= 0);
    }

    #[test]
    fn a_child_is_described_and_ended() {
        let mut child = Stopped(sleeper().spawn().unwrap());
        let id = child.0.id();
        let line = command_line(id).unwrap();
        assert!(line.ends_with("-n 60 127.0.0.1"), "{line}");
        let path = executable(id).unwrap();
        assert!(path.ends_with("ping.exe") || path.ends_with("PING.EXE"), "{}", path.display());
        end(id);
        assert_eq!(child.0.wait().unwrap().code(), Some(1));
    }

    /// The package test's clean-up removes the install folder right after it
    /// ended what ran from there.
    #[test]
    fn the_folder_of_an_ended_process_can_be_removed_at_once() {
        let scratch = ScratchDir::create("processes-test").unwrap();
        let folder = scratch.path().join("installed");
        std::fs::create_dir(&folder).unwrap();
        let program = folder.join("program.exe");
        std::fs::copy(system32("ping.exe").unwrap(), &program).unwrap();
        let mut command = Command::new(&program);
        command.args(["-n", "60", "127.0.0.1"]).stdin(Stdio::null()).stdout(Stdio::null());
        let child = Stopped(command.creation_flags(NO_WINDOW).spawn().unwrap());
        end(child.0.id());
        let removed = std::fs::remove_dir_all(&folder);
        assert!(
            removed.is_ok(),
            "(folder of an ended process): expected it gone | received: {removed:?}"
        );
    }

    #[test]
    fn modules_come_with_the_executable_first() {
        let names = module_names(std::process::id()).unwrap();
        let executable = std::env::current_exe().unwrap();
        assert_eq!(names[0], executable.file_name().unwrap().to_str().unwrap());
        assert!(names.iter().any(|name| name.eq_ignore_ascii_case("ntdll.dll")), "{names:?}");
    }

    #[test]
    fn a_process_that_is_not_there() {
        // Ids are multiples of 4, so this one can't exist.
        let id = 4_194_301;
        assert_eq!(find(id), Ok(None));
        assert_eq!(executable(id), None);
        assert_eq!(command_line(id), None);
        assert!(module_names(id).is_err());
        end(id);
    }

    #[test]
    fn thread_states_are_named() {
        let thread =
            |state, wait_reason| ThreadInfo { id: 4, context_switches: 0, state, wait_reason };
        assert_eq!(thread(2, 17).state_name(), "Running");
        assert_eq!(thread(5, 17).state_name(), "Wait/WrLpcReply");
        assert_eq!(thread(5, 37).state_name(), "Wait/WrAlertByThreadId");
        assert_eq!(thread(5, 99).state_name(), "Wait/Reason99");
        assert_eq!(thread(42, 0).state_name(), "Unknown");
    }
}
