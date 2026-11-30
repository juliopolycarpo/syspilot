//! Win32 implementations of the [`crate::os`] traits.
//!
//! Everything calls the API directly: no child processes, no WMI, no COM.

mod locale;
mod power;
mod process;
mod registry;
mod services;

use std::ptr;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use syspilot_proto::win::OwnedHandle;
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_NOT_ALL_ASSIGNED, ERROR_PATH_NOT_FOUND,
    ERROR_PRIVILEGE_NOT_HELD, ERROR_SERVICE_DOES_NOT_EXIST, GetLastError, HANDLE, LUID,
};
use windows_sys::Win32::Security::{
    AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED,
    TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows_sys::core::PCWSTR;

pub use locale::WinTimeAndLanguage;
pub use power::WinPowerOptions;
pub use process::{WinLauncher, WinSessions, process_user_sid, session_user_sid, thread_user_sid};
pub use registry::WinRegistry;
pub use services::{WinServices, start_service};

use crate::os::{Clock, Os, OsError, OsErrorKind};

/// Builds an [`OsError`] from a Win32 error code.
fn os_error(context: impl Into<String>, code: u32) -> OsError {
    let kind = match code {
        ERROR_ACCESS_DENIED | ERROR_PRIVILEGE_NOT_HELD => OsErrorKind::AccessDenied,
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND | ERROR_SERVICE_DOES_NOT_EXIST => {
            OsErrorKind::NotFound
        }
        _ => OsErrorKind::Other,
    };
    OsError::new(kind, context, code)
}

/// Builds an [`OsError`] from the calling thread's last error.
fn last_error(context: impl Into<String>) -> OsError {
    // SAFETY: trivially safe; reads thread-local state.
    os_error(context, unsafe { GetLastError() })
}

/// Runs `action` with the privilege `name` turned on in this process's
/// token, and off again afterwards: LocalSystem's token holds most of its
/// privileges turned off. `context` is what an error says was being done.
///
/// A privilege the token doesn't hold is a refusal like any other, and
/// `action` is not run.
fn with_privilege<T>(
    name: PCWSTR,
    context: &str,
    action: impl FnOnce() -> Result<T, OsError>,
) -> Result<T, OsError> {
    let mut raw: HANDLE = ptr::null_mut();
    // SAFETY: `GetCurrentProcess` has no preconditions and returns a
    // pseudo-handle that needs no closing.
    let process = unsafe { GetCurrentProcess() };
    // SAFETY: `process` is valid; `raw` is a valid out-pointer.
    if unsafe { OpenProcessToken(process, TOKEN_ADJUST_PRIVILEGES, &mut raw) } == 0 {
        return Err(last_error(context));
    }
    let token = OwnedHandle::new(raw).map_err(|_| last_error(context))?;
    let mut luid = LUID { LowPart: 0, HighPart: 0 };
    // SAFETY: a null system name is the local one; `name` is a
    // NUL-terminated string; `luid` is a valid out-pointer.
    if unsafe { LookupPrivilegeValueW(ptr::null(), name, &mut luid) } == 0 {
        return Err(last_error(context));
    }
    let set = |attributes: u32| -> Result<(), OsError> {
        let privileges = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES { Luid: luid, Attributes: attributes }],
        };
        // SAFETY: `token` was opened with adjust access; `privileges` is a
        // complete structure for one privilege; no previous state is asked.
        let adjusted = unsafe {
            AdjustTokenPrivileges(token.raw(), 0, &privileges, 0, ptr::null_mut(), ptr::null_mut())
        };
        // SAFETY: trivially safe; reads thread-local state.
        let code = unsafe { GetLastError() };
        // A token without the privilege "succeeds" with this code.
        if adjusted == 0 || code == ERROR_NOT_ALL_ASSIGNED {
            let code = if adjusted == 0 { code } else { ERROR_ACCESS_DENIED };
            return Err(os_error(context, code));
        }
        Ok(())
    };
    set(SE_PRIVILEGE_ENABLED)?;
    let result = action();
    // Left on, the privilege would only be unused; the result is what
    // counts.
    let _ = set(0);
    result
}

/// The text of the NUL-terminated UTF-16 string at `text`, without the
/// terminator.
///
/// # Safety
///
/// `text` must point at a string that is NUL-terminated and stays alive
/// and unchanged during the call.
unsafe fn text_at(text: *const u16) -> String {
    let length = (0..)
        .take_while(|&index| {
            // SAFETY: `take_while` only reaches `index` after every earlier
            // unit was non-NUL, so `index` is at most the terminator's
            // position and stays inside the string the caller vouches for.
            let unit = unsafe { text.add(index) };
            // SAFETY: `unit` points at an initialised unit of that string:
            // a character or the terminator itself.
            unsafe { *unit != 0 }
        })
        .count();
    // SAFETY: `text` is valid for `length` units (measured above).
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, length) })
}

/// The system clock.
pub struct WinClock {
    started: Instant,
}

impl Default for WinClock {
    fn default() -> Self {
        Self { started: Instant::now() }
    }
}

impl Clock for WinClock {
    fn monotonic(&self) -> Duration {
        self.started.elapsed()
    }

    fn unix_secs(&self) -> u64 {
        SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs())
    }
}

/// The real operating system.
pub fn os() -> Os {
    Os {
        registry: Box::new(WinRegistry),
        services: Box::new(WinServices),
        power: Box::new(WinPowerOptions),
        launcher: Box::new(WinLauncher),
        sessions: Box::new(WinSessions),
        clock: Box::new(WinClock::default()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_codes_map_to_the_kinds_the_engine_reacts_to() {
        assert_eq!(os_error("x", ERROR_ACCESS_DENIED).kind, OsErrorKind::AccessDenied);
        assert_eq!(os_error("x", ERROR_PRIVILEGE_NOT_HELD).kind, OsErrorKind::AccessDenied);
        assert_eq!(os_error("x", ERROR_FILE_NOT_FOUND).kind, OsErrorKind::NotFound);
        assert_eq!(os_error("x", ERROR_SERVICE_DOES_NOT_EXIST).kind, OsErrorKind::NotFound);
        assert_eq!(os_error("x", 87).kind, OsErrorKind::Other);
        assert_eq!(os_error("open key", 87).to_string(), "open key: failed (error 87)");
    }

    #[test]
    fn text_is_read_up_to_its_terminator() {
        for expected in ["", "S", "S-1-5-18", "pt-BR \u{e9}\u{1f600}"] {
            let mut units: Vec<u16> = expected.encode_utf16().collect();
            // What follows the terminator is not part of the text.
            units.extend([0, u16::from(b'x'), 0]);
            // SAFETY: `units` is NUL-terminated and alive for the call.
            let received = unsafe { text_at(units.as_ptr()) };
            assert_eq!(received, expected, "(string at a pointer): expected {expected:?}");
        }
    }

    #[test]
    fn an_action_runs_with_its_privilege_and_its_result_is_returned() {
        use windows_sys::Win32::Security::SE_TIME_ZONE_NAME;
        // Every user holds this one, turned off.
        let ran = with_privilege(SE_TIME_ZONE_NAME, "turn the privilege on", || Ok(7));
        assert_eq!(ran, Ok(7), "(privilege the token holds): expected the action's result");
        let failed: Result<(), OsError> =
            with_privilege(SE_TIME_ZONE_NAME, "turn the privilege on", || {
                Err(os_error("the action", 87))
            });
        assert_eq!(
            failed.map_err(|error| error.to_string()),
            Err("the action: failed (error 87)".to_owned()),
            "(action that fails): expected its own error"
        );
    }

    #[test]
    fn an_action_is_not_run_without_its_privilege() {
        let name = syspilot_proto::win::wide("SeSysPilotTestNoSuchPrivilege");
        let mut ran = false;
        let result = with_privilege(name.as_ptr(), "turn on a privilege nobody has", || {
            ran = true;
            Ok(())
        });
        // ERROR_NO_SUCH_PRIVILEGE.
        assert_eq!(
            result.map_err(|error| error.to_string()),
            Err("turn on a privilege nobody has: failed (error 1313)".to_owned()),
            "(unknown privilege): expected the lookup's error"
        );
        assert!(!ran, "(unknown privilege): expected the action not to run");
    }

    #[test]
    fn clock_is_monotonic_and_past_2025() {
        let clock = WinClock::default();
        let first = clock.monotonic();
        assert!(clock.monotonic() >= first);
        assert!(clock.unix_secs() > 1_735_689_600, "the wall clock is before 2025");
    }
}
