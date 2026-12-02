//! Who is an elevated administrator.
//!
//! The answer gates every request that changes or reveals configuration.
//! Membership is tested with `CheckTokenMembership`, which reports `false`
//! for the filtered token of an administrator who has not elevated (the
//! group is present but deny-only), so "is in Administrators" here means
//! "is elevated".

use std::os::windows::io::AsRawHandle;
use std::ptr;

use syspilot_proto::win::{OwnedHandle, PipeStream, token_user_sid};
use windows_sys::Win32::Security::{
    CheckTokenMembership, CreateWellKnownSid, RevertToSelf, SECURITY_MAX_SID_SIZE, TOKEN_QUERY,
    WinBuiltinAdministratorsSid,
};
use windows_sys::Win32::System::Pipes::{GetNamedPipeClientProcessId, ImpersonateNamedPipeClient};
use windows_sys::Win32::System::Threading::{
    OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};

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
/// called: Windows refuses to impersonate a client that asked for dynamic
/// context tracking until the server has read from the pipe, and any local
/// user can ask for it.
pub fn pipe_client_is_elevated(pipe: &PipeStream) -> bool {
    // SAFETY: the handle is the server end of a connected pipe, owned by
    // `pipe` for the duration of the call.
    if unsafe { ImpersonateNamedPipeClient(pipe.as_raw_handle()) } == 0 {
        return false;
    }
    let elevated = effective_token_is_administrator();
    end_impersonation();
    elevated
}

/// The SID of the client on the other end of `pipe`. `None` on any
/// failure, which the service treats as not knowing who asks.
///
/// As for [`pipe_client_is_elevated`], a message must have been read first.
pub fn pipe_client_sid(pipe: &PipeStream) -> Option<String> {
    // SAFETY: the handle is the server end of a connected pipe, owned by
    // `pipe` for the duration of the call.
    if unsafe { ImpersonateNamedPipeClient(pipe.as_raw_handle()) } == 0 {
        return None;
    }
    let sid = syspilot_engine::win::thread_user_sid();
    end_impersonation();
    sid
}

/// Ends the impersonation of a pipe client that the calling thread started,
/// or ends the process.
///
/// A pipe thread serves requests for as long as the service runs. If
/// `RevertToSelf` failed and the thread went on, every later call on it would
/// act as the last client, which may be an unprivileged user, and the files,
/// registry keys and pipes it opens would be checked against that account.
/// The call has no documented failure for a thread that impersonates, so a
/// failure means the thread's state can't be trusted, and Microsoft's
/// guidance for impersonation is to stop the process. Aborting makes the
/// service control manager record the service as ended without a reason
/// (1067) and lets its recovery actions start a clean process.
///
/// No fake can reach the failing branch: `RevertToSelf` fails only when the
/// kernel can't replace the thread's token, which a test can't provoke, so
/// this function has no test of that branch.
fn end_impersonation() {
    // SAFETY: trivially safe; drops the impersonation the caller started.
    if unsafe { RevertToSelf() } == 0 {
        // A console run shows this; a service has no console, and the abort
        // is what its control manager records.
        eprintln!(
            "(RevertToSelf): expected the pipe thread to return to its own identity | received: {}; \
             stopping the process rather than serve as the client",
            std::io::Error::last_os_error()
        );
        std::process::abort();
    }
}

/// The SID of the account that owns the client process on the other end of
/// `pipe`, from that process's token. `None` on any failure, as for a client
/// whose process is gone or one this process may not look at.
///
/// Unlike [`pipe_client_sid`] it needs no message from the client and no
/// choice the client made, so it names the account the moment the pipe
/// connects. It is the process's account, not an identity a thread of the
/// client impersonates, which is enough to count connections; requests
/// still carry [`pipe_client_sid`]. The process id is the one the pipe
/// recorded at connect, so a client that exited and whose id another process
/// has taken since is read as that process.
pub fn pipe_client_process_sid(pipe: &PipeStream) -> Option<String> {
    let mut process_id = 0u32;
    // SAFETY: the handle is the server end of a connected pipe, owned by
    // `pipe` for the duration of the call; `process_id` is a valid
    // out-pointer.
    if unsafe { GetNamedPipeClientProcessId(pipe.as_raw_handle(), &mut process_id) } == 0 {
        return None;
    }
    process_owner_sid(process_id)
}

/// The SID of the account process `process_id` runs as, from its token.
/// `None` when there is no such process or this process may not look at it.
fn process_owner_sid(process_id: u32) -> Option<String> {
    // SAFETY: no pointers are passed.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, process_id) };
    // SAFETY: `OpenProcess` returned `process` to this caller alone, or null
    // on failure, which `new` refuses.
    let process = unsafe { OwnedHandle::new(process) }.ok()?;
    let mut token = ptr::null_mut();
    // SAFETY: `process` was opened with the right this call needs; `token`
    // is a valid out-pointer.
    if unsafe { OpenProcessToken(process.raw(), TOKEN_QUERY, &mut token) } == 0 {
        return None;
    }
    // SAFETY: the call succeeded, so `OpenProcessToken` stored a new token
    // handle in `token` that nothing else owns.
    let token = unsafe { OwnedHandle::new(token) }.ok()?;
    token_user_sid(&token)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::ManuallyDrop;
    use syspilot_proto::win::token_is_elevated;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    /// A handle to this process's token.
    fn own_token() -> OwnedHandle {
        let mut token = ptr::null_mut();
        // SAFETY: `GetCurrentProcess` has no preconditions; it returns a
        // pseudo-handle that is always valid.
        let process = unsafe { GetCurrentProcess() };
        // SAFETY: `process` is that pseudo-handle; `token` is a valid
        // out-pointer.
        let opened = unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) };
        assert_ne!(opened, 0, "(OpenProcessToken): {}", std::io::Error::last_os_error());
        // SAFETY: the assert above passed, so `OpenProcessToken` stored a new
        // token handle in `token` that nothing else owns.
        unsafe { OwnedHandle::new(token) }.expect("(process token): expected a handle")
    }

    /// What the process token itself says: `TokenIsElevated`, which is set
    /// for an elevated administrator and for LocalSystem, and clear for a
    /// standard user and for an administrator who has not elevated.
    fn token_says_elevated() -> bool {
        token_is_elevated(&own_token()).expect("(process token): expected its elevation to be read")
    }

    #[test]
    fn a_process_is_named_by_the_account_its_token_belongs_to() {
        assert_eq!(
            process_owner_sid(std::process::id()),
            syspilot_engine::win::process_user_sid(),
            "(account of this process): expected the SID of its own token"
        );
    }

    /// Not a process that has ended: its token stays readable for as long as
    /// anything holds a handle to it, which CI's runner does and a quiet
    /// machine doesn't.
    #[test]
    fn a_process_id_no_process_has_names_no_account() {
        assert_eq!(
            process_owner_sid(u32::MAX),
            None,
            "(account of process id {}): expected none, no process has it",
            u32::MAX
        );
    }

    #[test]
    fn a_handle_that_is_not_a_pipe_has_no_client_process_to_name() {
        let not_a_pipe = PipeStream::from_handle(own_token());
        assert_eq!(
            pipe_client_process_sid(&not_a_pipe),
            None,
            "(client account of a token handle): expected none, it is not a pipe"
        );
    }

    /// A stream over a handle value that no process has: handle values are
    /// small multiples of 4, so this one was never issued. It is wrapped in
    /// `ManuallyDrop` so it is never closed, which would be a close of a
    /// handle this process doesn't own.
    fn stream_over_a_handle_nothing_issued() -> ManuallyDrop<PipeStream> {
        const NEVER_ISSUED: usize = 0x7FFF_FFFC;
        // SAFETY: the value is never used to own anything: the `ManuallyDrop`
        // around the stream keeps it from being closed, and the calls under
        // test only pass it to the kernel, which refuses it.
        let handle = unsafe { OwnedHandle::new(NEVER_ISSUED as *mut _) }
            .expect("(handle value): expected neither null nor INVALID_HANDLE_VALUE");
        ManuallyDrop::new(PipeStream::from_handle(handle))
    }

    #[test]
    fn a_handle_nothing_issued_has_no_elevated_client() {
        let stream = stream_over_a_handle_nothing_issued();
        assert!(
            !pipe_client_is_elevated(&stream),
            "(pipe_client_is_elevated of handle {:#x}): expected false, no pipe is there",
            stream.as_raw_handle() as usize
        );
    }

    #[test]
    fn a_handle_nothing_issued_has_no_client_sid() {
        let stream = stream_over_a_handle_nothing_issued();
        assert_eq!(
            pipe_client_sid(&stream),
            None,
            "(pipe_client_sid of handle {:#x}): expected none, no pipe is there",
            stream.as_raw_handle() as usize
        );
    }

    /// The refusal comes before the thread impersonates anything, so there is
    /// nothing to revert and the process stays up.
    #[test]
    fn a_handle_that_is_not_a_pipe_has_no_elevated_client() {
        let not_a_pipe = PipeStream::from_handle(own_token());
        assert!(
            !pipe_client_is_elevated(&not_a_pipe),
            "(pipe_client_is_elevated of a token handle): expected false, it is not a pipe"
        );
    }

    #[test]
    fn a_handle_that_is_not_a_pipe_has_no_client_sid() {
        let not_a_pipe = PipeStream::from_handle(own_token());
        assert_eq!(
            pipe_client_sid(&not_a_pipe),
            None,
            "(pipe_client_sid of a token handle): expected none, it is not a pipe"
        );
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
