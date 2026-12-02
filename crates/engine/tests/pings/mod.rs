//! The `ping.exe` processes the launcher tests start.
//!
//! A launcher test starts a long ping to see whether the launcher ends it, so
//! it has to find that ping afterwards, wait for it to end and, when the test
//! fails, end it itself. A ping is found by the packet size on its command
//! line, which the test makes unique to its run. The command lines are read
//! from the processes (`NtQueryInformationProcess`) and the wait is on their
//! process handles, which are signaled when a process has exited: no
//! PowerShell query (about 0.8 s each) and no repeated polling.
//!
//! The processes are only looked at once. A ping a test expects to appear must
//! exist when the test asks, which holds for the tests here: the launcher and
//! `cmd /c start` return after the process was created.

use std::time::{Duration, Instant};

use syspilot_proto::win::{OwnedHandle, from_wide, last_error_code};
use windows_sys::Wdk::System::Threading::{
    NtQueryInformationProcess, ProcessCommandLineInformation,
};
use windows_sys::Win32::Foundation::{ERROR_NO_MORE_FILES, UNICODE_STRING, WAIT_OBJECT_0};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    TerminateProcess, WaitForSingleObject,
};

/// The image file name of the processes this module looks for.
const PING: &str = "ping.exe";

/// Room for the longest command line Windows allows (32,767 UTF-16 units) and
/// for the `UNICODE_STRING` that heads what `NtQueryInformationProcess`
/// returns, in bytes.
const COMMAND_LINE_ROOM: usize = 32_768 * 2 + size_of::<UNICODE_STRING>();

/// A running `ping.exe`, held open: while the handle is open the process id
/// can't pass to another program, and the handle says when the ping exited.
pub struct Ping {
    process: OwnedHandle,
}

impl Ping {
    /// Whether the ping has exited, waiting up to `patience` for it to.
    pub fn exited_within(&self, patience: Duration) -> bool {
        // SAFETY: `process` was opened with `PROCESS_SYNCHRONIZE`, as the call
        // requires.
        unsafe { WaitForSingleObject(self.process.raw(), wait_millis(patience)) == WAIT_OBJECT_0 }
    }

    /// Asks the system to end the ping. A refusal means the ping is gone or on
    /// its way out, which is what is wanted.
    pub fn end(&self) {
        // SAFETY: `process` was opened with `PROCESS_TERMINATE`, as the call
        // requires.
        let _ = unsafe { TerminateProcess(self.process.raw(), 1) };
    }
}

/// The `ping.exe` processes running now with `marker` in their command line.
/// A ping that exited, or whose command line can no longer be read because it
/// is being torn down, is not among them.
pub fn running_with(marker: &str) -> Vec<Ping> {
    process_ids_named(PING)
        .into_iter()
        .filter_map(open)
        .filter(|process| command_line_of(process).is_some_and(|line| line.contains(marker)))
        .map(|process| Ping { process })
        .collect()
}

/// How many `ping.exe` processes with `marker` are still running after
/// waiting up to `patience` for them to exit all together: 0 as soon as none
/// does.
pub fn still_running_after(marker: &str, patience: Duration) -> usize {
    let deadline = Instant::now() + patience;
    running_with(marker)
        .iter()
        .filter(|ping| !ping.exited_within(deadline.saturating_duration_since(Instant::now())))
        .count()
}

/// The longest wait `WaitForSingleObject` can be given: `u32::MAX` is
/// `INFINITE`.
const LONGEST_WAIT_MILLIS: u32 = u32::MAX - 1;

/// `patience` as the milliseconds `WaitForSingleObject` takes: rounded up, so
/// that a wait lasts the whole patience and not up to a millisecond less
/// (#318), and never `INFINITE`.
fn wait_millis(patience: Duration) -> u32 {
    u32::try_from(patience.as_nanos().div_ceil(1_000_000))
        .map_or(LONGEST_WAIT_MILLIS, |millis| millis.min(LONGEST_WAIT_MILLIS))
}

/// The ids of the running processes whose image file is `name`.
fn process_ids_named(name: &str) -> Vec<u32> {
    // SAFETY: a process snapshot takes no process id and has no preconditions.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    // SAFETY: `CreateToolhelp32Snapshot` returned `snapshot` to this caller
    // alone, or `INVALID_HANDLE_VALUE` on failure, which `new` refuses.
    let snapshot = unsafe { OwnedHandle::new(snapshot) }.unwrap_or_else(|error| {
        panic!("(process list): expected the running processes | received: {error}")
    });
    let mut entry =
        PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
    let mut ids = Vec::new();
    // SAFETY: `snapshot` is a valid snapshot handle and `entry` a live
    // PROCESSENTRY32W whose `dwSize` is set, as the call requires.
    let mut more = unsafe { Process32FirstW(snapshot.raw(), &mut entry) } != 0;
    while more {
        if from_wide(&entry.szExeFile).eq_ignore_ascii_case(name) {
            ids.push(entry.th32ProcessID);
        }
        // SAFETY: as for `Process32FirstW`.
        more = unsafe { Process32NextW(snapshot.raw(), &mut entry) } != 0;
    }
    // Anything but the end of the list is a failure part way, whose partial
    // list would hide a ping.
    let last_error = last_error_code();
    assert_eq!(
        last_error, ERROR_NO_MORE_FILES,
        "(process list): expected the walk to end with ERROR_NO_MORE_FILES | received: error {last_error}"
    );
    ids
}

/// Opens process `pid` with the rights this module uses, or `None` when it
/// can't be: it has gone, or is not the caller's to open.
fn open(pid: u32) -> Option<OwnedHandle> {
    let rights = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | PROCESS_TERMINATE;
    // SAFETY: no pointers are passed.
    let process = unsafe { OpenProcess(rights, 0, pid) };
    // SAFETY: `OpenProcess` returned `process` to this caller alone, or null
    // on failure, which `new` refuses.
    unsafe { OwnedHandle::new(process) }.ok()
}

/// The command line of `process`, opened with at least
/// `PROCESS_QUERY_LIMITED_INFORMATION`. `None` when it can't be read, as for a
/// process that has exited.
fn command_line_of(process: &OwnedHandle) -> Option<String> {
    // `u64`s, so that the start of the buffer is aligned for the
    // `UNICODE_STRING` the call writes there.
    let mut buffer = vec![0u64; COMMAND_LINE_ROOM.div_ceil(size_of::<u64>())];
    let room = u32::try_from(buffer.len() * size_of::<u64>()).ok()?;
    let mut returned = 0u32;
    // SAFETY: `process` has the right the call needs; `buffer` is valid for
    // writes of `room` bytes and `returned` is a valid out-pointer.
    let status = unsafe {
        NtQueryInformationProcess(
            process.raw(),
            ProcessCommandLineInformation,
            buffer.as_mut_ptr().cast(),
            room,
            &mut returned,
        )
    };
    // An NTSTATUS below zero is a failure.
    if status < 0 {
        return None;
    }
    // SAFETY: the call succeeded, so `buffer` starts with an initialised
    // `UNICODE_STRING`, and is aligned for one.
    let header = unsafe { buffer.as_ptr().cast::<UNICODE_STRING>().read() };
    if header.Buffer.is_null() || header.Length == 0 {
        return Some(String::new());
    }
    // SAFETY: on success `header.Buffer` points at `header.Length` bytes of
    // UTF-16 text inside `buffer`, which outlives the slice.
    let line = unsafe { std::slice::from_raw_parts(header.Buffer, usize::from(header.Length) / 2) };
    Some(String::from_utf16_lossy(line))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_patience_is_waited_in_whole_milliseconds_rounded_up_and_never_forever() {
        let cases = [
            (Duration::ZERO, 0),
            (Duration::from_nanos(1), 1),
            (Duration::from_micros(999), 1),
            (Duration::from_millis(1), 1),
            (Duration::from_micros(1_001), 2),
            // The 99.7 ms that was left of a 100 ms patience on CI, which
            // the wait took for 99 (#318).
            (Duration::from_micros(99_700), 100),
            (Duration::from_millis(100), 100),
            (Duration::from_millis(u64::from(u32::MAX)), LONGEST_WAIT_MILLIS),
            (Duration::MAX, LONGEST_WAIT_MILLIS),
        ];
        for (patience, expected) in cases {
            assert_eq!(
                wait_millis(patience),
                expected,
                "(milliseconds to wait for {patience:?}): expected {expected}"
            );
        }
    }
}
