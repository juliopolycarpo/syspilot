//! Read-only process inspection.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::windows::ffi::OsStringExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{ERROR_NO_MORE_FILES, FILETIME};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows_sys::Win32::System::Threading::{
    ABOVE_NORMAL_PRIORITY_CLASS, ALL_PROCESSOR_GROUPS, BELOW_NORMAL_PRIORITY_CLASS,
    GetActiveProcessorCount, GetPriorityClass, GetProcessInformation, GetProcessTimes,
    HIGH_PRIORITY_CLASS, IDLE_PRIORITY_CLASS, NORMAL_PRIORITY_CLASS, OpenProcess,
    PROCESS_NAME_WIN32, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
    PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE,
    PROCESS_QUERY_LIMITED_INFORMATION, ProcessPowerThrottling, QueryFullProcessImageNameW,
    REALTIME_PRIORITY_CLASS,
};

use super::{Eco, Priority, ProcessId, ProcessRow, Settings};
use crate::win::{OwnedHandle, from_wide, last_error_code};

const PATH_CAPACITY: u32 = 32_768;

/// Tracks CPU use between successive views of the process table.
#[derive(Debug, Default)]
pub struct Sampler {
    previous: BTreeMap<ProcessId, (Instant, u64)>,
}

impl Sampler {
    /// Returns one row for each process in the snapshot. CPU use is available
    /// after two observations of the same process.
    pub fn sample(&mut self) -> io::Result<Vec<ProcessRow>> {
        // SAFETY: the constant asks Windows for every processor group.
        let processors = unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) };
        let mut current = BTreeMap::new();
        let mut rows = Vec::new();
        for (pid, name) in process_list()? {
            let mut row = ProcessRow {
                name,
                pid,
                path: None,
                id: None,
                cpu: None,
                memory: None,
                settings: Settings::default(),
            };
            if let Ok(handle) = open_process(pid, PROCESS_QUERY_LIMITED_INFORMATION) {
                let (read_row, times) = read_row(pid, &handle, row.name);
                row = read_row;
                if let Some((id, ticks, now)) = times {
                    row.cpu = self.previous.get(&id).and_then(|&(before, last_ticks)| {
                        cpu_percent(
                            now.saturating_duration_since(before),
                            last_ticks,
                            ticks,
                            processors,
                        )
                    });
                    current.insert(id, (now, ticks));
                }
            }
            rows.push(row);
        }
        self.previous = current;
        Ok(rows)
    }
}

fn cpu_percent(elapsed: Duration, before: u64, after: u64, processors: u32) -> Option<f32> {
    let capacity = elapsed.as_secs_f64() * f64::from(processors);
    if capacity == 0.0 {
        return None;
    }
    // FILETIME ticks are in 100 ns units. Subtract before converting so there
    // is no precision loss from the total time of a long-running process.
    let used = after.checked_sub(before)? as f64 / 10_000_000.0;
    Some((100.0 * used / capacity).min(100.0) as f32)
}

/// Identifiers in a snapshot of the processes running on this machine.
pub fn pids() -> io::Result<Vec<u32>> {
    Ok(process_list()?.into_iter().map(|(pid, _)| pid).collect())
}

/// Inspect one process. Fails if the process can't be opened.
pub fn inspect(pid: u32) -> io::Result<ProcessRow> {
    let process = open_process(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
    Ok(read_row(pid, &process, String::new()).0)
}

/// The id and image file name (no directory) of every running process. Fails
/// rather than return part of the list.
pub fn process_list() -> io::Result<Vec<(u32, String)>> {
    // SAFETY: a process snapshot has no target PID.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    // SAFETY: the snapshot handle is new, or INVALID_HANDLE_VALUE on failure.
    let snapshot = unsafe { OwnedHandle::new(snapshot) }?;
    let mut entry =
        PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
    // SAFETY: the handle denotes a process snapshot and entry has dwSize set.
    if unsafe { Process32FirstW(snapshot.raw(), &mut entry) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut entries = Vec::new();
    loop {
        entries.push((entry.th32ProcessID, from_wide(&entry.szExeFile)));
        // SAFETY: same preconditions as Process32FirstW.
        if unsafe { Process32NextW(snapshot.raw(), &mut entry) } == 0 {
            let reason = last_error_code();
            return walk_ended(reason).map(|()| entries);
        }
    }
}

/// Whether a process walk that stopped with `last_error` reached the end of the
/// list. Anything but "no more files" is a failure part way.
fn walk_ended(last_error: u32) -> io::Result<()> {
    if last_error == ERROR_NO_MORE_FILES {
        return Ok(());
    }
    let error = io::Error::from_raw_os_error(i32::try_from(last_error).unwrap_or(i32::MAX));
    Err(io::Error::new(
        error.kind(),
        format!("(process list): expected the end of the list | received: {error}"),
    ))
}

/// Opens process `pid` with `rights`, which are `PROCESS_*` access flags.
pub fn open_process(pid: u32, rights: u32) -> io::Result<OwnedHandle> {
    // SAFETY: no pointers are passed.
    let raw = unsafe { OpenProcess(rights, 0, pid) };
    // SAFETY: `OpenProcess` returned `raw` to this caller alone, or null on
    // failure, which `new` refuses.
    unsafe { OwnedHandle::new(raw) }
}

fn read_row(
    pid: u32,
    handle: &OwnedHandle,
    fallback_name: String,
) -> (ProcessRow, Option<(ProcessId, u64, Instant)>) {
    let times = process_times(handle)
        .ok()
        .map(|(created, ticks)| (ProcessId { pid, created }, ticks, Instant::now()));
    // A path with an unpaired surrogate has no place in a row of text.
    let path = image_path(handle).ok().and_then(|path| path.into_os_string().into_string().ok());
    // Once opened, a PID from the snapshot may identify a different process.
    // Prefer the name read from the same handle as the rest of the row.
    let name = path
        .as_deref()
        .and_then(|path| Path::new(path).file_name())
        .and_then(OsStr::to_str)
        .map_or(fallback_name, str::to_owned);
    (
        ProcessRow {
            name,
            path,
            pid,
            id: times.map(|(id, _, _)| id),
            cpu: None,
            memory: working_set(handle).ok(),
            settings: read_settings(handle),
        },
        times,
    )
}

/// Read creation time and cumulative kernel + user CPU time from a process
/// handle opened with at least PROCESS_QUERY_LIMITED_INFORMATION.
pub fn process_times(process: &OwnedHandle) -> io::Result<(u64, u64)> {
    let mut created = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: the process handle and each FILETIME out-pointer are valid.
    if unsafe { GetProcessTimes(process.raw(), &mut created, &mut exit, &mut kernel, &mut user) }
        == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok((ticks(created), ticks(kernel).saturating_add(ticks(user))))
}

fn ticks(time: FILETIME) -> u64 {
    (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)
}

/// Read the full executable path from a process handle opened with at least
/// PROCESS_QUERY_LIMITED_INFORMATION.
pub fn image_path(process: &OwnedHandle) -> io::Result<PathBuf> {
    // The image usually fits in a short buffer. Repeat on an insufficient
    // buffer so long paths remain usable without allocating 64 KiB per row.
    let mut path = vec![0u16; 260];
    loop {
        let mut length = path.len() as u32;
        // SAFETY: process is an open handle and path has length UTF-16 units.
        if unsafe {
            QueryFullProcessImageNameW(
                process.raw(),
                PROCESS_NAME_WIN32,
                path.as_mut_ptr(),
                &mut length,
            )
        } != 0
        {
            return Ok(OsString::from_wide(&path[..length as usize]).into());
        }
        if last_error_code() != windows_sys::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER
            || path.len() == PATH_CAPACITY as usize
        {
            return Err(io::Error::last_os_error());
        }
        path.resize(PATH_CAPACITY as usize, 0);
    }
}

fn working_set(process: &OwnedHandle) -> io::Result<u64> {
    let size = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    let mut memory = PROCESS_MEMORY_COUNTERS { cb: size, ..Default::default() };
    // SAFETY: process is an open handle and memory has exactly size bytes.
    if unsafe { K32GetProcessMemoryInfo(process.raw(), &mut memory, size) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(memory.WorkingSetSize as u64)
}

/// Read priority and EcoQoS from a process handle opened with at least
/// PROCESS_QUERY_LIMITED_INFORMATION. Either field may be unreadable.
pub fn read_settings(process: &OwnedHandle) -> Settings {
    // SAFETY: process is an open handle.
    let priority = match unsafe { GetPriorityClass(process.raw()) } {
        IDLE_PRIORITY_CLASS => Some(Priority::Low),
        BELOW_NORMAL_PRIORITY_CLASS => Some(Priority::BelowNormal),
        NORMAL_PRIORITY_CLASS => Some(Priority::Normal),
        ABOVE_NORMAL_PRIORITY_CLASS => Some(Priority::AboveNormal),
        HIGH_PRIORITY_CLASS => Some(Priority::High),
        REALTIME_PRIORITY_CLASS => Some(Priority::Realtime),
        _ => None,
    };
    let eco = power_throttling(process).ok().map(|power| {
        let speed = PROCESS_POWER_THROTTLING_EXECUTION_SPEED;
        if power.ControlMask & speed == 0 {
            Eco::System
        } else if power.StateMask & speed == 0 {
            Eco::Off
        } else {
            Eco::On
        }
    });
    Settings { priority, eco }
}

/// Read raw process power-throttling masks so updates can preserve unrelated
/// flags. Requires at least PROCESS_QUERY_LIMITED_INFORMATION.
pub fn power_throttling(process: &OwnedHandle) -> io::Result<PROCESS_POWER_THROTTLING_STATE> {
    let mut power = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ..Default::default()
    };
    // SAFETY: process is an open handle and power matches the requested class.
    if unsafe {
        GetProcessInformation(
            process.raw(),
            ProcessPowerThrottling,
            (&raw mut power).cast(),
            size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(power)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_use_scales_to_the_machine() {
        let elapsed = Duration::from_secs(1);
        for (before, after, processors, expected) in [
            (100, 10_000_100, 4, Some(25.0)),
            (0, 40_000_001, 4, Some(100.0)),
            (500, 500, 4, Some(0.0)),
            (900, 500, 4, None),
            (500, 900, 0, None),
        ] {
            let actual = cpu_percent(elapsed, before, after, processors);
            assert_eq!(
                actual, expected,
                "(CPU usage {before}..{after}, {processors} processors): expected {expected:?} | received: {actual:?}"
            );
        }
        assert_eq!(cpu_percent(Duration::ZERO, 0, 1, 4), None);
    }

    #[test]
    fn opens_a_process_with_the_rights_asked_for() {
        let process = open_process(std::process::id(), PROCESS_QUERY_LIMITED_INFORMATION)
            .expect("(open this process): expected a handle");
        let image = image_path(&process).expect("(image path of this process): expected a path");
        let expected = std::env::current_exe().unwrap();
        assert_eq!(
            image.file_name(),
            expected.file_name(),
            "(image path): expected {} | received: {}",
            expected.display(),
            image.display()
        );
        let missing = open_process(u32::MAX, PROCESS_QUERY_LIMITED_INFORMATION);
        assert!(
            missing.is_err(),
            "(open of process {}): expected an error | received: {missing:?}",
            u32::MAX
        );
    }

    #[test]
    fn lists_this_process_by_its_file_name() {
        let pid = std::process::id();
        let executable = std::env::current_exe().unwrap();
        let name = executable.file_name().unwrap().to_string_lossy().into_owned();
        let listed = process_list().expect("process snapshot should be readable");
        assert!(
            listed.contains(&(pid, name.clone())),
            "(process list): expected {name} ({pid}) | received: {listed:?}"
        );
    }

    #[test]
    fn a_walk_ends_at_no_more_files_and_fails_at_anything_else() {
        assert!(walk_ended(ERROR_NO_MORE_FILES).is_ok(), "(end of the list): expected success");
        // 5 is ERROR_ACCESS_DENIED.
        let failure = walk_ended(5).unwrap_err().to_string();
        assert!(
            failure.starts_with("(process list): expected the end of the list | received: "),
            "(walk that failed part way): expected an error naming it | received: {failure}"
        );
    }

    #[test]
    fn opens_and_samples_the_current_process() {
        let pid = std::process::id();
        let row = inspect(pid).expect("current process should be readable");
        assert_eq!(
            row.id.map(|id| id.pid),
            Some(pid),
            "(PID): expected {pid} | received: {:?}",
            row.id
        );
        assert!(row.path.is_some(), "(image path): expected path | received: {:?}", row.path);
        assert!(
            row.settings.priority.is_some(),
            "(priority): expected class | received: {:?}",
            row.settings
        );
        assert!(
            row.memory.is_some_and(|size| size > 0),
            "(working set): expected nonzero bytes | received: {:?}",
            row.memory
        );
        let mut sampler = Sampler::default();
        let samples = sampler.sample().expect("first process snapshot should be readable");
        let own_row =
            samples.iter().find(|row| row.pid == pid).expect("expected current PID in snapshot");
        assert_eq!(own_row.id, row.id);
        assert_eq!(own_row.cpu, None);
        let samples = sampler.sample().expect("second process snapshot should be readable");
        let own_row =
            samples.iter().find(|row| row.pid == pid).expect("expected current PID in snapshot");
        assert!(
            own_row.cpu.is_some_and(|cpu| (0.0..=100.0).contains(&cpu)),
            "(CPU usage): expected 0..=100 percent | received: {:?}",
            own_row.cpu
        );
        let ids = pids().expect("process snapshot should be readable");
        assert!(ids.contains(&pid), "(process list): expected PID {pid} | received: {ids:?}");
    }
}
