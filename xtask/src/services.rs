//! Looks at Windows services.

use std::mem::size_of;

use windows::Win32::Foundation::ERROR_SERVICE_DOES_NOT_EXIST;
use windows::Win32::System::Services::{
    OpenSCManagerW, OpenServiceW, QUERY_SERVICE_CONFIGW, QueryServiceConfigW, QueryServiceStatusEx,
    SC_HANDLE, SC_MANAGER_CONNECT, SC_STATUS_PROCESS_INFO, SERVICE_AUTO_START,
    SERVICE_QUERY_CONFIG, SERVICE_QUERY_STATUS, SERVICE_STATUS_PROCESS,
};
use windows::core::{HSTRING, Owned, PCWSTR};

/// What a service is doing and when it starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceInfo {
    /// `Running`, `Stopped`, ...
    pub state: &'static str,
    /// Whether it starts with Windows.
    pub automatic: bool,
}

/// `SERVICE_STATUS_CURRENT_STATE` by value, from 1.
const STATES: [&str; 7] = [
    "Stopped",
    "StartPending",
    "StopPending",
    "Running",
    "ContinuePending",
    "PausePending",
    "Paused",
];

/// The service `name`, or `None` when there is none.
pub fn query(name: &str) -> Result<Option<ServiceInfo>, String> {
    let failed =
        |error: windows::core::Error| format!("(service {name}): cannot query it: {error}");
    // SAFETY: the local machine's active database.
    let manager = unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) };
    // SAFETY: the handle is new and nothing else owns it.
    let manager: Owned<SC_HANDLE> = unsafe { Owned::new(manager.map_err(failed)?) };
    // SAFETY: `manager` is open; the name outlives the call.
    let service = match unsafe {
        OpenServiceW(*manager, &HSTRING::from(name), SERVICE_QUERY_STATUS | SERVICE_QUERY_CONFIG)
    } {
        Ok(service) => service,
        Err(error) if error.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult() => return Ok(None),
        Err(error) => return Err(failed(error)),
    };
    // SAFETY: the handle is new and nothing else owns it.
    let service: Owned<SC_HANDLE> = unsafe { Owned::new(service) };

    let mut status = [0u8; size_of::<SERVICE_STATUS_PROCESS>()];
    let mut needed = 0;
    // SAFETY: `service` is open; the buffer has the structure's size.
    unsafe {
        QueryServiceStatusEx(*service, SC_STATUS_PROCESS_INFO, Some(&mut status), &mut needed)
    }
    .map_err(failed)?;
    // SAFETY: the call filled the buffer with this structure.
    let status = unsafe { status.as_ptr().cast::<SERVICE_STATUS_PROCESS>().read_unaligned() };

    // The documented most the configuration can take, 8 KB; `u64` elements
    // give it the alignment it needs.
    let mut config = [0u64; 1024];
    // SAFETY: `service` is open; the buffer is writable for the size passed.
    unsafe {
        QueryServiceConfigW(
            *service,
            Some(config.as_mut_ptr().cast()),
            size_of_val(&config) as u32,
            &mut needed,
        )
    }
    .map_err(failed)?;
    // SAFETY: the call filled the start of the buffer with this structure.
    let config = unsafe { config.as_ptr().cast::<QUERY_SERVICE_CONFIGW>().read() };
    let state = (status.dwCurrentState.0 as usize).checked_sub(1);
    Ok(Some(ServiceInfo {
        state: state.and_then(|index| STATES.get(index)).copied().unwrap_or("Unknown"),
        automatic: config.dwStartType == SERVICE_AUTO_START,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_service_of_windows_runs_and_starts_with_it() {
        // The event log: always there and always on.
        let expected = ServiceInfo { state: "Running", automatic: true };
        assert_eq!(query("EventLog"), Ok(Some(expected)));
    }

    #[test]
    fn a_service_that_is_not_there() {
        assert_eq!(query("SysPilot-Test.no-such-service"), Ok(None));
    }
}
