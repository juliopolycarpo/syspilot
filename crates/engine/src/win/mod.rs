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

use syspilot_proto::win::{current_process_token_with, last_error_code, wide};
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_NOT_ALL_ASSIGNED, ERROR_PATH_NOT_FOUND,
    ERROR_PRIVILEGE_NOT_HELD, ERROR_SERVICE_DOES_NOT_EXIST, LUID,
};
use windows_sys::Win32::Security::{
    AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED,
    TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES,
};

pub use locale::WinTimeAndLanguage;
pub use power::WinPowerOptions;
pub use process::{WinLauncher, WinSessions, process_user_sid, session_user_sid, thread_user_sid};
pub use registry::{RegistryKey, WinRegistry, open_key};
pub use services::{ScHandle, WinServices, start_service};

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
    os_error(context, last_error_code())
}

/// Builds an [`OsError`] from the error a `syspilot_proto::win` helper
/// returned, which carries the Win32 code.
fn io_error(context: impl Into<String>, error: &std::io::Error) -> OsError {
    os_error(context, error.raw_os_error().unwrap_or(0) as u32)
}

/// Runs `action` with the privilege `name` turned on in this process's
/// token, and off again afterwards: LocalSystem's token holds most of its
/// privileges turned off. `context` is what an error says was being done.
///
/// A privilege the token doesn't hold is a refusal like any other, and
/// `action` is not run. `name` is the privilege's name, such as
/// `SeTimeZonePrivilege`; one with a NUL in it is refused too, as the system
/// would read only the part before it.
fn with_privilege<T>(
    name: &str,
    context: &str,
    action: impl FnOnce() -> Result<T, OsError>,
) -> Result<T, OsError> {
    if name.contains('\0') {
        return Err(OsError::stated(format!(
            "{context}: expected a privilege name without NUL | received: {name:?}"
        )));
    }
    let name = wide(name);
    let token = current_process_token_with(TOKEN_ADJUST_PRIVILEGES)
        .map_err(|error| io_error(context, &error))?;
    let mut luid = LUID { LowPart: 0, HighPart: 0 };
    // SAFETY: a null system name is the local one; `name` is a
    // NUL-terminated string that outlives the call; `luid` is a valid
    // out-pointer.
    if unsafe { LookupPrivilegeValueW(ptr::null(), name.as_ptr(), &mut luid) } == 0 {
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
        let code = last_error_code();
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
    fn an_io_error_keeps_the_win32_code_and_its_kind() {
        let denied = io_error("open the token", &std::io::Error::from_raw_os_error(5));
        assert_eq!(
            (denied.kind, denied.to_string()),
            (OsErrorKind::AccessDenied, "open the token: access denied (error 5)".to_owned()),
            "(io error 5): expected access denied with the code kept"
        );
    }

    #[test]
    fn an_action_runs_with_its_privilege_and_its_result_is_returned() {
        // Every user holds this one, turned off.
        let ran = with_privilege("SeTimeZonePrivilege", "turn the privilege on", || Ok(7));
        assert_eq!(ran, Ok(7), "(privilege the token holds): expected the action's result");
        let failed: Result<(), OsError> =
            with_privilege("SeTimeZonePrivilege", "turn the privilege on", || {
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
        let mut ran = false;
        let result = with_privilege(
            "SeSysPilotTestNoSuchPrivilege",
            "turn on a privilege nobody has",
            || {
                ran = true;
                Ok(())
            },
        );
        // ERROR_NO_SUCH_PRIVILEGE.
        assert_eq!(
            result.map_err(|error| error.to_string()),
            Err("turn on a privilege nobody has: failed (error 1313)".to_owned()),
            "(unknown privilege): expected the lookup's error"
        );
        assert!(!ran, "(unknown privilege): expected the action not to run");
    }

    /// The names the engine passes are real privileges: a misspelling would
    /// fail the lookup with ERROR_NO_SUCH_PRIVILEGE (1313), where a token
    /// that doesn't hold one is refused with access denied.
    #[test]
    fn the_privilege_names_the_engine_uses_exist() {
        for name in ["SeTimeZonePrivilege", "SeCreatePagefilePrivilege"] {
            let result = with_privilege(name, "look the privilege up", || Ok(()));
            let received = result.err().map(|error| error.to_string());
            assert!(
                received.as_deref().is_none_or(|text| !text.contains("error 1313")),
                "({name}): expected the privilege to exist | received: {received:?}"
            );
        }
    }

    /// The system reads a name up to its first NUL, so `SeTimeZonePrivilege`
    /// followed by a NUL and more text would turn on the privilege the first
    /// part names, not what was asked for.
    #[test]
    fn a_privilege_name_with_a_nul_is_refused_and_the_action_is_not_run() {
        let mut ran = false;
        let result = with_privilege("SeTimeZonePrivilege\0Extra", "turn the privilege on", || {
            ran = true;
            Ok(())
        });
        let message = result.map_err(|error| error.to_string());
        assert_eq!(
            message,
            Err("turn the privilege on: expected a privilege name without NUL | received: \"SeTimeZonePrivilege\\0Extra\"".to_owned()),
            "(privilege name with a NUL): expected a refusal naming the value"
        );
        assert!(!ran, "(privilege name with a NUL): expected the action not to run");
    }

    #[test]
    fn clock_is_monotonic_and_past_2025() {
        let clock = WinClock::default();
        let first = clock.monotonic();
        assert!(clock.monotonic() >= first);
        assert!(clock.unix_secs() > 1_735_689_600, "the wall clock is before 2025");
    }
}
