//! Who is an elevated administrator.
//!
//! The answer gates every request that changes or reveals configuration.
//! Membership is tested with `CheckTokenMembership`, which reports `false`
//! for the filtered token of an administrator who has not elevated (the
//! group is present but deny-only), so "is in Administrators" here means
//! "is elevated".

use std::ptr;

use syspilot_proto::win::PipeStream;
use windows_sys::Win32::Security::{
    CheckTokenMembership, CreateWellKnownSid, RevertToSelf, SECURITY_MAX_SID_SIZE,
    WinBuiltinAdministratorsSid,
};
use windows_sys::Win32::System::Pipes::ImpersonateNamedPipeClient;

/// Whether the calling thread's effective token has the Administrators
/// group enabled. Any failure reads as "no".
fn effective_token_is_administrator() -> bool {
    // `u32` elements give the buffer the alignment a SID needs.
    let mut sid = [0u32; (SECURITY_MAX_SID_SIZE as usize).div_ceil(4)];
    let mut sid_size = size_of_val(&sid) as u32;
    // SAFETY: `sid` is writable for `sid_size` bytes; no domain SID is
    // needed for a built-in group.
    let created = unsafe {
        CreateWellKnownSid(
            WinBuiltinAdministratorsSid,
            ptr::null_mut(),
            sid.as_mut_ptr().cast(),
            &mut sid_size,
        )
    };
    if created == 0 {
        return false;
    }
    let mut is_member = 0;
    // SAFETY: a null token handle means "the calling thread's effective
    // token"; `sid` holds the SID created above; `is_member` is a valid
    // out-pointer.
    let checked =
        unsafe { CheckTokenMembership(ptr::null_mut(), sid.as_mut_ptr().cast(), &mut is_member) };
    checked != 0 && is_member != 0
}

/// Whether this process runs as an elevated administrator (or LocalSystem).
pub fn is_process_elevated() -> bool {
    effective_token_is_administrator()
}

/// Whether the client on the other end of `pipe` is an elevated
/// administrator. Any failure reads as "no".
///
/// At least one message must have been read from the pipe before this is
/// called; Windows refuses to impersonate a client that has sent nothing.
pub fn pipe_client_is_elevated(pipe: &PipeStream) -> bool {
    // SAFETY: the handle is the server end of a connected pipe, owned by
    // `pipe` for the duration of the call.
    if unsafe { ImpersonateNamedPipeClient(pipe.handle().raw()) } == 0 {
        return false;
    }
    let elevated = effective_token_is_administrator();
    // SAFETY: trivially safe; drops the impersonation started above.
    let reverted = unsafe { RevertToSelf() } != 0;
    // If the thread could not return to its own identity, the answer
    // obtained under the client's identity is not trusted either.
    elevated && reverted
}

/// The SID of the client on the other end of `pipe`. `None` on any
/// failure, which the service treats as not knowing who asks.
///
/// As for [`pipe_client_is_elevated`], a message must have been read first.
pub fn pipe_client_sid(pipe: &PipeStream) -> Option<String> {
    // SAFETY: the handle is the server end of a connected pipe, owned by
    // `pipe` for the duration of the call.
    if unsafe { ImpersonateNamedPipeClient(pipe.handle().raw()) } == 0 {
        return None;
    }
    let sid = syspilot_engine::win::thread_user_sid();
    // SAFETY: trivially safe; drops the impersonation started above.
    let reverted = unsafe { RevertToSelf() } != 0;
    sid.filter(|_| reverted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use syspilot_proto::win::OwnedHandle;
    use windows_sys::Win32::Security::{
        GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    /// What the process token itself says: `TokenIsElevated`, which is set
    /// for an elevated administrator and for LocalSystem, and clear for a
    /// standard user and for an administrator who has not elevated.
    fn token_says_elevated() -> bool {
        let mut token = ptr::null_mut();
        // SAFETY: `GetCurrentProcess` has no preconditions; it returns a
        // pseudo-handle that is always valid.
        let process = unsafe { GetCurrentProcess() };
        // SAFETY: `process` is that pseudo-handle; `token` is a valid
        // out-pointer.
        let opened = unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) };
        assert_ne!(opened, 0, "(OpenProcessToken): {}", std::io::Error::last_os_error());
        let token = OwnedHandle::new(token).expect("(process token): expected a handle");
        let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut returned = 0u32;
        // SAFETY: `elevation` is writable for the size passed; `returned` is
        // a valid out-pointer; `token` is open for `TOKEN_QUERY`.
        let queried = unsafe {
            GetTokenInformation(
                token.raw(),
                TokenElevation,
                (&raw mut elevation).cast(),
                size_of::<TOKEN_ELEVATION>() as u32,
                &mut returned,
            )
        };
        assert_ne!(queried, 0, "(GetTokenInformation): {}", std::io::Error::last_os_error());
        elevation.TokenIsElevated != 0
    }

    #[test]
    fn elevation_of_this_process_matches_its_token() {
        assert_eq!(
            is_process_elevated(),
            token_says_elevated(),
            "(is_process_elevated): expected the answer of the process token's TokenIsElevated"
        );
    }
}
