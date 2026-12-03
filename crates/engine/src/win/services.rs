//! Service start types through the service control manager.

use std::ptr;

use syspilot_proto::win::{last_error_code, wide};
use windows_sys::Win32::Foundation::{
    ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_NOT_ACTIVE,
};
use windows_sys::Win32::System::Services::{
    ChangeServiceConfig2W, ChangeServiceConfigW, CloseServiceHandle, ControlService,
    OpenSCManagerW, OpenServiceW, QUERY_SERVICE_CONFIGW, QueryServiceConfig2W, QueryServiceConfigW,
    QueryServiceStatus, SC_HANDLE, SC_MANAGER_CONNECT, SERVICE_AUTO_START, SERVICE_BOOT_START,
    SERVICE_CHANGE_CONFIG, SERVICE_CONFIG_DELAYED_AUTO_START_INFO, SERVICE_CONTROL_PARAMCHANGE,
    SERVICE_DELAYED_AUTO_START_INFO, SERVICE_DEMAND_START, SERVICE_DISABLED, SERVICE_NO_CHANGE,
    SERVICE_PAUSE_CONTINUE, SERVICE_QUERY_CONFIG, SERVICE_QUERY_STATUS, SERVICE_RUNNING,
    SERVICE_START, SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_SYSTEM_START, StartServiceW,
};

use super::{last_error, os_error};
use crate::os::{OsError, ServiceStart, Services};

/// The Windows service control manager.
pub struct WinServices;

/// A handle to the service control manager or to a service, closed on drop.
pub struct ScHandle(SC_HANDLE);

impl ScHandle {
    /// Takes ownership of `handle`, which `OpenSCManagerW`, `OpenServiceW` or
    /// `CreateServiceW` returned. `None` when it is null, which means the
    /// call failed: the thread's last error still says why.
    ///
    /// # Safety
    ///
    /// `handle` must be null or an open handle returned by one of those calls
    /// that nothing else owns or closes: the returned value closes it on
    /// drop, so a second owner would close it twice.
    ///
    /// ```compile_fail,E0133
    /// // Wrapping a handle is unsafe: nothing stops a second owner.
    /// let _ = syspilot_engine::win::ScHandle::new(std::ptr::null_mut());
    /// ```
    pub unsafe fn new(handle: SC_HANDLE) -> Option<Self> {
        // Lazy on purpose: a `Self` built for a null handle would be dropped
        // at once, and closing a null handle sets the last error to
        // `ERROR_INVALID_HANDLE`, hiding the failure of the call that
        // returned it.
        (!handle.is_null()).then(|| Self(handle))
    }

    /// The handle, for a call that takes one. It stays owned by `self` and
    /// is closed when `self` is dropped.
    pub fn raw(&self) -> SC_HANDLE {
        self.0
    }

    /// Opens the local service control manager with `access` (a combination
    /// of the `SC_MANAGER_*` rights). The error is the Win32 code of why it
    /// was refused.
    pub fn open_manager(access: u32) -> Result<Self, u32> {
        // SAFETY: null machine and database names select the local active
        // database.
        let manager = unsafe { OpenSCManagerW(ptr::null(), ptr::null(), access) };
        // SAFETY: `manager` is what `OpenSCManagerW` just returned and
        // nothing else holds it.
        unsafe { Self::new(manager) }.ok_or_else(last_error_code)
    }

    /// Opens the service called `name`, with `access` (a combination of the
    /// `SERVICE_*` rights), through this manager handle. `Ok(None)` when
    /// there is no such service; the error is the Win32 code of any other
    /// refusal.
    pub fn open_service(&self, name: &str, access: u32) -> Result<Option<Self>, u32> {
        let name = wide(name);
        // SAFETY: `self` is an open manager handle and `name` is
        // NUL-terminated.
        let service = unsafe { OpenServiceW(self.0, name.as_ptr(), access) };
        // SAFETY: `service` is what `OpenServiceW` just returned and nothing
        // else holds it.
        match unsafe { Self::new(service) } {
            Some(service) => Ok(Some(service)),
            None => match last_error_code() {
                ERROR_SERVICE_DOES_NOT_EXIST => Ok(None),
                code => Err(code),
            },
        }
    }

    /// The status of the service, which needs `SERVICE_QUERY_STATUS` access.
    /// The error is the Win32 code of why it was refused.
    pub fn status(&self) -> Result<SERVICE_STATUS, u32> {
        let mut status = SERVICE_STATUS::default();
        // SAFETY: `self` is an open handle and `status` a valid out-pointer.
        if unsafe { QueryServiceStatus(self.0, &mut status) } == 0 {
            return Err(last_error_code());
        }
        Ok(status)
    }
}

impl Drop for ScHandle {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a non-null handle from `OpenSCManagerW`,
        // `OpenServiceW` or `CreateServiceW`, closed exactly once.
        unsafe { CloseServiceHandle(self.0) };
    }
}

/// Opens `service` with `access`. `Ok(None)` when it does not exist.
fn open_service(service: &str, access: u32) -> Result<Option<ScHandle>, OsError> {
    let manager = ScHandle::open_manager(SC_MANAGER_CONNECT)
        .map_err(|code| os_error("open the service control manager", code))?;
    manager
        .open_service(service, access)
        .map_err(|code| os_error(format!("open service {service}"), code))
}

impl Services for WinServices {
    fn start_type(&self, service: &str) -> Result<Option<ServiceStart>, OsError> {
        let Some(handle) = open_service(service, SERVICE_QUERY_CONFIG)? else { return Ok(None) };
        // The documented maximum size of the configuration is 8 KiB. `u64`
        // elements give the buffer the alignment the structure needs.
        let mut buffer = [0u64; 1024];
        let mut needed = 0u32;
        // SAFETY: `buffer` is writable, 8192 bytes long and suitably aligned
        // for `QUERY_SERVICE_CONFIGW`; `needed` is a valid out-pointer.
        let ok = unsafe {
            QueryServiceConfigW(
                handle.0,
                buffer.as_mut_ptr().cast::<QUERY_SERVICE_CONFIGW>(),
                size_of_val(&buffer) as u32,
                &mut needed,
            )
        };
        if ok == 0 {
            return Err(last_error(format!("query service {service}")));
        }
        // SAFETY: the call succeeded, so the buffer starts with an
        // initialised `QUERY_SERVICE_CONFIGW`.
        let start = unsafe { (*buffer.as_ptr().cast::<QUERY_SERVICE_CONFIGW>()).dwStartType };
        Ok(Some(match start {
            SERVICE_BOOT_START => ServiceStart::Boot,
            SERVICE_SYSTEM_START => ServiceStart::System,
            SERVICE_AUTO_START if is_delayed(&handle) => ServiceStart::AutomaticDelayed,
            SERVICE_AUTO_START => ServiceStart::Automatic,
            SERVICE_DEMAND_START => ServiceStart::Manual,
            SERVICE_DISABLED => ServiceStart::Disabled,
            other => {
                return Err(OsError::stated(format!(
                    "query service {service}: expected start type 0..=4 | received: {other}"
                )));
            }
        }))
    }

    fn set_start_type(&self, service: &str, start: ServiceStart) -> Result<(), OsError> {
        let context = || format!("configure service {service}");
        let handle = open_service(service, SERVICE_CHANGE_CONFIG)?
            .ok_or_else(|| os_error(context(), ERROR_SERVICE_DOES_NOT_EXIST))?;
        let start_type = match start {
            ServiceStart::Boot => SERVICE_BOOT_START,
            ServiceStart::System => SERVICE_SYSTEM_START,
            ServiceStart::Automatic | ServiceStart::AutomaticDelayed => SERVICE_AUTO_START,
            ServiceStart::Manual => SERVICE_DEMAND_START,
            ServiceStart::Disabled => SERVICE_DISABLED,
        };
        // SAFETY: `handle` is open with change access; `SERVICE_NO_CHANGE`
        // and null pointers leave every other setting untouched.
        let ok = unsafe {
            ChangeServiceConfigW(
                handle.0,
                SERVICE_NO_CHANGE,
                start_type,
                SERVICE_NO_CHANGE,
                ptr::null(),
                ptr::null(),
                ptr::null_mut(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
            )
        };
        if ok == 0 {
            return Err(last_error(context()));
        }
        if start_type == SERVICE_AUTO_START {
            let info = SERVICE_DELAYED_AUTO_START_INFO {
                fDelayedAutostart: i32::from(start == ServiceStart::AutomaticDelayed),
            };
            // SAFETY: `info` is the structure this information level
            // expects and outlives the call.
            let ok = unsafe {
                ChangeServiceConfig2W(
                    handle.0,
                    SERVICE_CONFIG_DELAYED_AUTO_START_INFO,
                    ptr::from_ref(&info).cast(),
                )
            };
            if ok == 0 {
                return Err(last_error(context()));
            }
        }
        Ok(())
    }
}

/// Starts `service` and waits up to `timeout` for it to run. A service that
/// already runs is fine.
pub fn start_service(service: &str, timeout: std::time::Duration) -> Result<(), OsError> {
    let context = || format!("start service {service}");
    let handle = open_service(service, SERVICE_START | SERVICE_QUERY_STATUS)?
        .ok_or_else(|| os_error(context(), ERROR_SERVICE_DOES_NOT_EXIST))?;
    // SAFETY: `handle` is open with start access; no arguments are passed.
    if unsafe { StartServiceW(handle.0, 0, ptr::null()) } == 0 {
        let code = last_error_code();
        if code != ERROR_SERVICE_ALREADY_RUNNING {
            return Err(os_error(context(), code));
        }
    }
    let started = std::time::Instant::now();
    loop {
        let status = handle.status().map_err(|code| os_error(context(), code))?;
        match status.dwCurrentState {
            SERVICE_RUNNING => return Ok(()),
            SERVICE_START_PENDING if started.elapsed() < timeout => {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            state => {
                return Err(OsError::stated(format!("{}: still in state {state}", context())));
            }
        }
    }
}

/// Tells a running `service` that its parameters changed, so that it reads
/// them again. A service that doesn't run reads them when it starts, so
/// that is fine too.
pub(super) fn notify_parameters_changed(service: &str) -> Result<(), OsError> {
    let Some(handle) = open_service(service, SERVICE_PAUSE_CONTINUE)? else { return Ok(()) };
    let mut status = SERVICE_STATUS::default();
    // SAFETY: `handle` is open with the access this control needs; `status`
    // is writable.
    if unsafe { ControlService(handle.0, SERVICE_CONTROL_PARAMCHANGE, &mut status) } == 0 {
        let code = last_error_code();
        if code != ERROR_SERVICE_NOT_ACTIVE {
            return Err(os_error(format!("tell service {service} its parameters changed"), code));
        }
    }
    Ok(())
}

/// Whether an automatic service has the delayed-start flag. A failed query
/// reads as "not delayed".
fn is_delayed(handle: &ScHandle) -> bool {
    let mut info = SERVICE_DELAYED_AUTO_START_INFO { fDelayedAutostart: 0 };
    let mut needed = 0u32;
    // SAFETY: `info` is writable and exactly the size passed; `needed` is a
    // valid out-pointer.
    let ok = unsafe {
        QueryServiceConfig2W(
            handle.0,
            SERVICE_CONFIG_DELAYED_AUTO_START_INFO,
            ptr::from_mut(&mut info).cast(),
            size_of::<SERVICE_DELAYED_AUTO_START_INFO>() as u32,
            &mut needed,
        )
    };
    ok != 0 && info.fDelayedAutostart != 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::os::OsErrorKind;

    /// A service no Windows has.
    const MISSING: &str = "SysPilot-Test-NoSuchService";

    #[test]
    fn a_service_that_does_not_exist_is_not_found_when_started() {
        let error = start_service(MISSING, std::time::Duration::from_secs(1)).unwrap_err();
        assert_eq!(
            error.kind,
            OsErrorKind::NotFound,
            "(start {MISSING}): expected NotFound | received: {error}"
        );
    }

    #[test]
    fn a_null_handle_is_no_handle() {
        // SAFETY: a null handle is owned by no one and closed by no one.
        let wrapped = unsafe { ScHandle::new(ptr::null_mut()) };
        assert!(wrapped.is_none(), "(null service handle): expected no handle | received: one");
    }

    /// Regression test: a null handle used to be wrapped and dropped, and
    /// closing it replaced the error of the failed call with
    /// `ERROR_INVALID_HANDLE`, which made `uninstall` report "open the
    /// service: Invalid handle" for a service that was not installed.
    #[test]
    fn refusing_a_null_handle_keeps_the_error_of_the_call_that_returned_it() {
        let name = wide(MISSING);
        // SAFETY: null machine and database names select the local active
        // database.
        let opened = unsafe { OpenSCManagerW(ptr::null(), ptr::null(), SC_MANAGER_CONNECT) };
        // SAFETY: `opened` is what `OpenSCManagerW` just returned and nothing
        // else holds it.
        let manager = unsafe { ScHandle::new(opened) }
            .expect("(service control manager): expected to open it");
        // SAFETY: `manager` is open; `name` is NUL-terminated.
        let service = unsafe { OpenServiceW(manager.raw(), name.as_ptr(), SERVICE_QUERY_STATUS) };
        // SAFETY: a null handle (the service does not exist) is owned by no one.
        let wrapped = unsafe { ScHandle::new(service) };
        assert!(wrapped.is_none(), "(missing service): expected no handle");
        let code = last_error_code();
        assert_eq!(
            code, ERROR_SERVICE_DOES_NOT_EXIST,
            "(last error after refusing the handle): expected ERROR_SERVICE_DOES_NOT_EXIST | received: {code}"
        );
    }

    #[test]
    fn a_handle_to_the_manager_is_kept_and_given_out() {
        // SAFETY: null machine and database names select the local active
        // database.
        let opened = unsafe { OpenSCManagerW(ptr::null(), ptr::null(), SC_MANAGER_CONNECT) };
        // SAFETY: `opened` is what `OpenSCManagerW` just returned and nothing
        // else holds it.
        let manager = unsafe { ScHandle::new(opened) };
        let given_out = manager.as_ref().map(ScHandle::raw);
        assert_eq!(
            given_out,
            Some(opened),
            "(manager handle): expected the handle that was opened | received: {given_out:?}"
        );
    }

    #[test]
    fn the_manager_opens_and_a_service_that_does_not_exist_is_none() {
        let manager = ScHandle::open_manager(SC_MANAGER_CONNECT).unwrap_or_else(|code| {
            panic!("(open_manager): expected the manager to open | received: error {code}")
        });
        let missing = manager.open_service(MISSING, SERVICE_QUERY_STATUS).map(|s| s.is_some());
        assert_eq!(missing, Ok(false), "(open_service {MISSING}): expected Ok(None)");
    }

    #[test]
    fn a_running_system_service_reports_its_status() {
        let manager = ScHandle::open_manager(SC_MANAGER_CONNECT).unwrap_or_else(|code| {
            panic!("(open_manager): expected the manager to open | received: error {code}")
        });
        // The RPC service runs on every Windows, and anyone may query it.
        let service = manager
            .open_service("RpcSs", SERVICE_QUERY_STATUS)
            .unwrap_or_else(|code| {
                panic!("(open_service RpcSs): expected a handle | received: error {code}")
            })
            .expect("(open_service RpcSs): expected the service to exist");
        let state = service.status().map(|status| status.dwCurrentState);
        assert_eq!(state, Ok(SERVICE_RUNNING), "(status of RpcSs): expected the running state");
    }

    #[test]
    fn a_manager_handle_is_no_service_and_its_status_is_refused() {
        let manager = ScHandle::open_manager(SC_MANAGER_CONNECT).unwrap_or_else(|code| {
            panic!("(open_manager): expected the manager to open | received: error {code}")
        });
        let status = manager.status().map(|status| status.dwCurrentState);
        // ERROR_INVALID_HANDLE.
        assert_eq!(status, Err(6), "(status of a manager handle): expected the system's error");
    }

    #[test]
    fn a_refused_service_name_returns_the_system_error_not_none() {
        let manager = ScHandle::open_manager(SC_MANAGER_CONNECT).unwrap_or_else(|code| {
            panic!("(open_manager): expected the manager to open | received: error {code}")
        });
        let opened = manager.open_service("", SERVICE_QUERY_STATUS).map(|s| s.is_some());
        // ERROR_INVALID_NAME.
        assert_eq!(opened, Err(123), "(open_service with an empty name): expected the error");
    }

    #[test]
    fn a_service_that_does_not_exist_needs_no_telling_of_new_parameters() {
        let result = notify_parameters_changed(MISSING);
        assert_eq!(result, Ok(()), "(notify {MISSING}): expected nothing to tell");
    }
}
