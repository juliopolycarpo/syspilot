//! Read-only process inspection.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io;
use std::path::Path;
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
        for (pid, name) in entries()? {
            let mut row = ProcessRow {
                name,
                pid,
                path: None,
                id: None,
                cpu: None,
                memory: None,
                settings: Settings::default(),
            };
            if let Ok(handle) = open(pid) {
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
    Ok(entries()?.into_iter().map(|(pid, _)| pid).collect())
}

/// Inspect one process. Fails if the process can't be opened.
pub fn inspect(pid: u32) -> io::Result<ProcessRow> {
    Ok(read_row(pid, &open(pid)?, String::new()).0)
}

fn entries() -> io::Result<Vec<(u32, String)>> {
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
            return if last_error_code() == ERROR_NO_MORE_FILES {
                Ok(entries)
            } else {
                Err(io::Error::last_os_error())
            };
        }
    }
}

fn open(pid: u32) -> io::Result<OwnedHandle> {
    // SAFETY: no pointers are passed.
    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    // SAFETY: OpenProcess created a handle for us or returned null on failure.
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
    let path = image_path(handle).ok();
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
pub fn image_path(process: &OwnedHandle) -> io::Result<String> {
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
            return String::from_utf16(&path[..length as usize])
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error));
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
