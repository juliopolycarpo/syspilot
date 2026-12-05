//! Command execution and logged-on users.

use std::ffi::c_void;
use std::fs::File;
use std::io::Read as _;
use std::os::windows::io::FromRawHandle as _;
use std::ptr;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::Duration;

use syspilot_proto::action::{CommandLine, RunAs};
use syspilot_proto::win::{
    OwnedHandle, current_process_token, last_error_code, token_user_sid, wide,
};
use windows_sys::Win32::Foundation::{
    ERROR_INSUFFICIENT_BUFFER, ERROR_NO_TOKEN, ERROR_PRIVILEGE_NOT_HELD, HANDLE,
    HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::TOKEN_QUERY;
use windows_sys::Win32::System::Environment::{
    CreateEnvironmentBlock, DestroyEnvironmentBlock, ExpandEnvironmentStringsForUserW,
    ExpandEnvironmentStringsW,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::RemoteDesktop::{
    WTS_SESSION_INFOW, WTSActive, WTSEnumerateSessionsW, WTSFreeMemory, WTSQueryUserToken,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW,
    CreateProcessW, GetCurrentThread, GetExitCodeProcess, OpenThreadToken, PROCESS_INFORMATION,
    ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOW, TerminateProcess, WaitForSingleObject,
};

use super::last_error;
use crate::os::{Launcher, OsError, OsErrorKind, Sessions};

/// Runs commands with `CreateProcess`, as the service account or as the
/// active interactive user.
pub struct WinLauncher;

/// Logged-on users from the Remote Desktop Services session list.
pub struct WinSessions;

/// A user environment block, destroyed on drop.
struct EnvironmentBlock(*mut c_void);

impl Drop for EnvironmentBlock {
    fn drop(&mut self) {
        // SAFETY: the block came from `CreateEnvironmentBlock` and is
        // destroyed exactly once.
        unsafe { DestroyEnvironmentBlock(self.0) };
    }
}

/// Quotes one argument so that the C runtime of the child parses it back
/// to exactly `argument` (the `CommandLineToArgvW` rules).
fn quote_argument(argument: &str, out: &mut String) {
    let needs_quotes = argument.is_empty() || argument.contains([' ', '\t', '\n', '\x0b', '"']);
    if !needs_quotes {
        out.push_str(argument);
        return;
    }
    out.push('"');
    let mut backslashes = 0;
    for character in argument.chars() {
        match character {
            '\\' => backslashes += 1,
            '"' => {
                // Backslashes before a quote are doubled, and the quote
                // itself is escaped.
                out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            other => {
                out.extend(std::iter::repeat_n('\\', backslashes));
                out.push(other);
                backslashes = 0;
            }
        }
    }
    // Backslashes before the closing quote are doubled so it stays a quote.
    out.extend(std::iter::repeat_n('\\', backslashes * 2));
    out.push('"');
}

/// The full command line: the quoted program followed by quoted arguments.
fn build_command_line(program: &str, arguments: &[String]) -> String {
    let mut line = String::new();
    quote_argument(program, &mut line);
    for argument in arguments {
        line.push(' ');
        quote_argument(argument, &mut line);
    }
    line
}

/// Expands `%Variable%` references using this process's environment.
fn expand_environment(text: &str) -> Result<String, OsError> {
    let source = wide(text);
    let mut buffer = vec![0u16; 512];
    loop {
        // SAFETY: `source` is NUL-terminated; `buffer` is valid for writes
        // of the length passed.
        let needed = unsafe {
            ExpandEnvironmentStringsW(source.as_ptr(), buffer.as_mut_ptr(), buffer.len() as u32)
        } as usize;
        if needed == 0 {
            return Err(last_error(format!("expand {text}")));
        }
        if needed <= buffer.len() {
            // `needed` counts the terminating NUL.
            return Ok(String::from_utf16_lossy(&buffer[..needed - 1]));
        }
        // The same cap as the user version, so a variable that expands to
        // something enormous fails instead of growing the buffer without end.
        if needed > MAX_EXPANSION_UNITS {
            return Err(OsError::stated(format!(
                "expand {text}: expected at most {MAX_EXPANSION_UNITS} UTF-16 units | received: {needed}"
            )));
        }
        buffer.resize(needed, 0);
    }
}

/// The most UTF-16 units tried for an expansion. Windows paths stop at 32767
/// units, so a result that needs more is not a path and fails.
const MAX_EXPANSION_UNITS: usize = 1 << 16;

/// Expands `%Variable%` references using the environment of the user that
/// `token` belongs to (the one `CreateProcessAsUserW` gives their process),
/// not this process's: the service's `LOCALAPPDATA` is the system profile's.
fn expand_environment_for_user(text: &str, token: &OwnedHandle) -> Result<String, OsError> {
    let source = wide(text);
    let mut buffer = vec![0u16; 512];
    loop {
        // SAFETY: `token` is a valid primary token; `source` is
        // NUL-terminated; `buffer` is valid for writes of the length passed.
        let expanded = unsafe {
            ExpandEnvironmentStringsForUserW(
                token.raw(),
                source.as_ptr(),
                buffer.as_mut_ptr(),
                buffer.len() as u32,
            )
        };
        if expanded != 0 {
            let length = buffer.iter().position(|unit| *unit == 0).unwrap_or(buffer.len());
            return Ok(String::from_utf16_lossy(&buffer[..length]));
        }
        // Unlike `ExpandEnvironmentStringsW`, this function reports no needed
        // size, so a buffer that is too small is doubled.
        if last_error_code() != ERROR_INSUFFICIENT_BUFFER || buffer.len() >= MAX_EXPANSION_UNITS {
            return Err(last_error(format!("expand {text} for the user")));
        }
        buffer.resize(buffer.len() * 2, 0);
    }
}

/// Expands the variables of a command's program from the environment the
/// command runs in: the user's for a command run with `user_token`, this
/// process's otherwise.
fn expand_program(program: &str, user_token: Option<&OwnedHandle>) -> Result<String, OsError> {
    match user_token {
        Some(token) => expand_environment_for_user(program, token),
        None => expand_environment(program),
    }
}

/// The primary token of a logged-on user, preferring the active session:
/// any user, or the one with `sid`. `Ok(None)` when this process may not
/// obtain user tokens (it is not running as LocalSystem, i.e. console mode)
/// and the process's own user stands in: for any user, or when `sid` is
/// that user.
fn user_token(sid: Option<&str>) -> Result<Option<OwnedHandle>, OsError> {
    let mut sessions = session_ids();
    // Active sessions first: that is the user in front of the machine.
    sessions.sort_by_key(|(_, active)| !active);
    for (session, _) in sessions {
        match query_user_token(session) {
            Ok(token) => {
                let wanted = sid.is_none_or(|sid| {
                    token_user_sid(&token).is_some_and(|owner| owner.eq_ignore_ascii_case(sid))
                });
                if wanted {
                    return Ok(Some(token));
                }
            }
            Err(ERROR_PRIVILEGE_NOT_HELD) => {
                let stands_in = sid.is_none_or(|sid| {
                    process_user_sid().is_some_and(|own| own.eq_ignore_ascii_case(sid))
                });
                if stands_in {
                    return Ok(None);
                }
                break;
            }
            // A session nobody is logged on to: try the next one.
            Err(_) => {}
        }
    }
    let context = match sid {
        None => "run as user: no user is logged on".to_owned(),
        Some(sid) => format!("run as user {sid}: not logged on"),
    };
    Err(OsError::new(OsErrorKind::NotFound, context, ERROR_NO_TOKEN))
}

/// The `count` entries an enumeration call returned at `first`. A call that
/// succeeds with no entries may hand back a null pointer, which
/// `slice::from_raw_parts` must not be given even for a length of 0.
///
/// # Safety
///
/// When `count` is not 0, `first` must point to `count` initialised values
/// that stay valid and unchanged for `'a`.
unsafe fn entries<'a, T>(first: *const T, count: u32) -> &'a [T] {
    if first.is_null() || count == 0 {
        return &[];
    }
    // SAFETY: not null, and the caller promises `count` valid values.
    unsafe { std::slice::from_raw_parts(first, count as usize) }
}

/// IDs of all sessions, with whether each is the active one.
fn session_ids() -> Vec<(u32, bool)> {
    let mut info: *mut WTS_SESSION_INFOW = ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: a null server handle is the local server; both out-pointers
    // are valid.
    if unsafe { WTSEnumerateSessionsW(ptr::null_mut(), 0, 1, &mut info, &mut count) } == 0 {
        return Vec::new();
    }
    // SAFETY: on success `info` is null or points to `count` initialised
    // entries, and stays allocated until the `WTSFreeMemory` below.
    let sessions = unsafe { entries(info, count) }
        .iter()
        .map(|session| (session.SessionId, session.State == WTSActive))
        .collect();
    // SAFETY: `info` was allocated by `WTSEnumerateSessionsW` and is freed
    // exactly once, after the slice above is no longer used.
    unsafe { WTSFreeMemory(info.cast()) };
    sessions
}

/// The SID of the user this process runs as.
pub fn process_user_sid() -> Option<String> {
    current_process_token().ok().and_then(|token| token_user_sid(&token))
}

/// The SID of the user the calling thread impersonates, if it does.
pub fn thread_user_sid() -> Option<String> {
    let mut token: HANDLE = ptr::null_mut();
    // SAFETY: `GetCurrentThread` has no preconditions; it returns a
    // pseudo-handle that is always valid and needs no closing.
    let thread = unsafe { GetCurrentThread() };
    // SAFETY: `thread` is the pseudo-handle from above; `token` is a valid
    // out-pointer. Opening as self checks access with the process's own
    // identity, which may read the impersonated user's token.
    if unsafe { OpenThreadToken(thread, TOKEN_QUERY, 1, &mut token) } == 0 {
        return None;
    }
    // SAFETY: the call succeeded, so `OpenThreadToken` stored a new token
    // handle in `token` that nothing else owns.
    let token = unsafe { OwnedHandle::new(token) }.ok()?;
    token_user_sid(&token)
}

/// The SID of the user logged on to `session`, if any.
///
/// Outside LocalSystem (console mode) user tokens cannot be queried; the
/// user running this process stands in, so development runs behave like a
/// service with exactly one logged-on user.
pub fn session_user_sid(session: u32) -> Option<String> {
    match query_user_token(session) {
        Ok(token) => token_user_sid(&token),
        Err(ERROR_PRIVILEGE_NOT_HELD) => process_user_sid(),
        Err(_) => None,
    }
}

/// The primary token of the user logged on to `session`. The error is the
/// Win32 code of why it wasn't given: `ERROR_PRIVILEGE_NOT_HELD` outside
/// LocalSystem, `ERROR_NO_TOKEN` for a session nobody is logged on to.
fn query_user_token(session: u32) -> Result<OwnedHandle, u32> {
    let mut token: HANDLE = ptr::null_mut();
    // SAFETY: `token` is a valid out-pointer.
    if unsafe { WTSQueryUserToken(session, &mut token) } == 0 {
        return Err(last_error_code());
    }
    // SAFETY: the call succeeded, so `WTSQueryUserToken` stored a new token
    // handle in `token` that nothing else owns.
    unsafe { OwnedHandle::new(token) }.map_err(|error| error.raw_os_error().unwrap_or(0) as u32)
}

impl Sessions for WinSessions {
    fn interactive_sessions(&self) -> Vec<(u32, String)> {
        session_ids()
            .into_iter()
            .filter_map(|(session, _)| Some((session, session_user_sid(session)?)))
            .collect()
    }
}

impl Launcher for WinLauncher {
    fn run(&self, command: &CommandLine, run_as: RunAs, timeout: Duration) -> Result<i32, OsError> {
        let user_token = match run_as {
            RunAs::System => None,
            RunAs::User => user_token(None)?,
        };
        run_with_token(command, user_token, timeout, None).map(|(code, _)| code)
    }

    fn run_as_user(
        &self,
        sid: &str,
        command: &CommandLine,
        timeout: Duration,
    ) -> Result<i32, OsError> {
        run_with_token(command, user_token(Some(sid))?, timeout, None).map(|(code, _)| code)
    }

    fn run_output(
        &self,
        command: &CommandLine,
        run_as: RunAs,
        timeout: Duration,
        max_bytes: usize,
    ) -> Result<(i32, Vec<u8>), OsError> {
        let user_token = match run_as {
            RunAs::System => None,
            RunAs::User => user_token(None)?,
        };
        run_with_token(command, user_token, timeout, Some(max_bytes))
    }
}

/// Reads at most `max_bytes` from `pipe` and drains the rest until EOF so a
/// chatty child never blocks on a full pipe buffer.
fn read_bounded(mut pipe: File, max_bytes: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(count) => {
                let room = max_bytes.saturating_sub(out.len());
                if room > 0 {
                    let take = count.min(room);
                    out.extend_from_slice(&chunk[..take]);
                }
            }
        }
    }
    out
}

/// How long [`run_with_token`] waits for captured output to reach its end
/// once the command and its job are gone. The job's processes are dead by
/// then; only a process outside the job that inherited the write end by
/// accident (another thread's `std::process::Command` spawning in the
/// moment the handle was inheritable) can keep it open.
const OUTPUT_GRACE: Duration = Duration::from_secs(2);

/// Waits up to `grace` for the reader thread to deliver the output it read.
fn wait_for_output(
    output: &Receiver<Vec<u8>>,
    grace: Duration,
    context: &str,
) -> Result<Vec<u8>, OsError> {
    match output.recv_timeout(grace) {
        Ok(bytes) => Ok(bytes),
        Err(RecvTimeoutError::Timeout) => Err(OsError::new(
            OsErrorKind::Timeout,
            format!(
                "{context}: output still open {} s after the program ended",
                grace.as_secs_f32()
            ),
            WAIT_TIMEOUT,
        )),
        Err(RecvTimeoutError::Disconnected) => Err(OsError::new(
            OsErrorKind::Other,
            format!("{context}: the output reader stopped without a result"),
            0,
        )),
    }
}

/// Creates an anonymous stdout pipe whose write end is inherited by the child
/// process and whose read end stays private to the parent.
fn create_stdout_pipe(context: &str) -> Result<(File, OwnedHandle), OsError> {
    let mut read_raw: HANDLE = ptr::null_mut();
    let mut write_raw: HANDLE = ptr::null_mut();
    // SAFETY: `read_raw` and `write_raw` are valid out-pointers; null
    // security attributes create non-inheritable handles by default.
    if unsafe { CreatePipe(&mut read_raw, &mut write_raw, ptr::null(), 0) } == 0 {
        return Err(last_error(context));
    }
    // SAFETY: `CreatePipe` succeeded, so `read_raw` is a new open pipe handle
    // owned by the caller.
    let read_pipe = unsafe { File::from_raw_handle(read_raw) };
    // SAFETY: `CreatePipe` succeeded, so `write_raw` is a new open pipe handle
    // owned by the caller.
    let write_pipe = unsafe { OwnedHandle::new(write_raw) }.map_err(|_| last_error(context))?;
    // SAFETY: `write_pipe` is a valid pipe handle owned here; only the write
    // end is marked inheritable so the child never inherits the read end.
    if unsafe { SetHandleInformation(write_pipe.raw(), HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) }
        == 0
    {
        return Err(last_error(context));
    }
    Ok((read_pipe, write_pipe))
}

/// Runs `command` as the user `user_token` belongs to, in that user's
/// session, or as this process without one; see [`Launcher::run`] and
/// [`Launcher::run_output`].
fn run_with_token(
    command: &CommandLine,
    user_token: Option<OwnedHandle>,
    timeout: Duration,
    capture_output: Option<usize>,
) -> Result<(i32, Vec<u8>), OsError> {
    // Expanded for the account the command runs as; arguments are passed as
    // written, never expanded.
    let program = expand_program(&command.program, user_token.as_ref())?;
    let context = || format!("run {program}");
    let application = wide(&program);
    // `CreateProcessW` may modify the command line buffer in place.
    let mut command_line = wide(&build_command_line(&program, &command.args));
    let environment = match &user_token {
        Some(token) => {
            let mut block: *mut c_void = ptr::null_mut();
            // SAFETY: `block` is a valid out-pointer; `token` is a valid
            // primary token.
            if unsafe { CreateEnvironmentBlock(&mut block, token.raw(), 0) } == 0 {
                return Err(last_error(context()));
            }
            Some(EnvironmentBlock(block))
        }
        None => None,
    };

    // A job that kills its processes when closed, which happens when this
    // function returns, however it returns: a command's processes never
    // outlive it. That covers a timed-out command, and also one that exits
    // in time after starting something meant to keep running (`cmd /c
    // start ...`, a script that launches a helper), which ends with it.
    // SAFETY: null attributes and name create an anonymous job.
    let job = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
    // SAFETY: `CreateJobObjectW` returned `job` to this caller alone, or null
    // on failure, which `new` refuses.
    let job = unsafe { OwnedHandle::new(job) }.map_err(|_| last_error(context()))?;
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: `limits` matches the information class and outlives the
    // call; the size passed is its size.
    let ok = unsafe {
        SetInformationJobObject(
            job.raw(),
            JobObjectExtendedLimitInformation,
            ptr::from_ref(&limits).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if ok == 0 {
        return Err(last_error(context()));
    }

    let mut desktop = wide(r"winsta0\default");
    let mut startup =
        STARTUPINFOW { cb: size_of::<STARTUPINFOW>() as u32, ..STARTUPINFOW::default() };
    if user_token.is_some() {
        // The interactive desktop of the user's session.
        startup.lpDesktop = desktop.as_mut_ptr();
    }
    let pipe = match capture_output {
        Some(max_bytes) => {
            let (read_pipe, write_pipe) = create_stdout_pipe(&context())?;
            startup.dwFlags |= STARTF_USESTDHANDLES;
            startup.hStdInput = INVALID_HANDLE_VALUE;
            startup.hStdOutput = write_pipe.raw();
            startup.hStdError = INVALID_HANDLE_VALUE;
            Some((read_pipe, write_pipe, max_bytes))
        }
        None => None,
    };
    let inherit_handles = i32::from(pipe.is_some());
    let mut process = PROCESS_INFORMATION::default();
    let flags = CREATE_SUSPENDED | CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT;
    let environment_pointer =
        environment.as_ref().map_or(ptr::null(), |block| block.0.cast_const());
    let created = match &user_token {
        // SAFETY: `token` is a valid primary token of the user's session;
        // `application` and `command_line` are NUL-terminated and outlive
        // the call; `environment_pointer` is the Unicode block
        // `CreateEnvironmentBlock` built for this same token;
        // `startup` and `process` are valid for the call.
        Some(token) => unsafe {
            CreateProcessAsUserW(
                token.raw(),
                application.as_ptr(),
                command_line.as_mut_ptr(),
                ptr::null(),
                ptr::null(),
                inherit_handles,
                flags,
                environment_pointer,
                ptr::null(),
                &startup,
                &mut process,
            )
        },
        // SAFETY: `application` and `command_line` are NUL-terminated and
        // outlive the call; no token means no environment block, so
        // `environment_pointer` is null and the child inherits ours;
        // `startup` and `process` are valid for the call.
        None => unsafe {
            CreateProcessW(
                application.as_ptr(),
                command_line.as_mut_ptr(),
                ptr::null(),
                ptr::null(),
                inherit_handles,
                flags,
                environment_pointer,
                ptr::null(),
                &startup,
                &mut process,
            )
        },
    };
    if created == 0 {
        return Err(last_error(context()));
    }
    let reader = pipe.map(|(read_pipe, write_pipe, max_bytes)| {
        // Close the parent's write end before reading so the pipe reaches EOF
        // as soon as the child (and any descendant) exits.
        drop(write_pipe);
        let (sender, receiver) = mpsc::channel();
        // Detached: `wait_for_output` bounds the wait for its result, and the
        // thread ends at EOF whoever holds the write end last.
        std::thread::spawn(move || {
            // The receiver is gone only when the wait gave up; nothing to do.
            let _ = sender.send(read_bounded(read_pipe, max_bytes));
        });
        receiver
    });
    // SAFETY: `created` is non-zero, so the process creation call stored a
    // new process handle in `process` that nothing else owns.
    let process_handle =
        unsafe { OwnedHandle::new(process.hProcess) }.map_err(|_| last_error(context()))?;
    // SAFETY: as above, for the primary thread's handle.
    let thread_handle =
        unsafe { OwnedHandle::new(process.hThread) }.map_err(|_| last_error(context()))?;

    // The process is still suspended, so it cannot spawn a child that
    // escapes the job. A process that can't join the job, or can't be
    // resumed, is ended here: it would otherwise sit suspended past this
    // function, or run on outside the job it is meant to die with.
    start_inside_job(
        || {
            // SAFETY: both handles are valid and owned here.
            if unsafe { AssignProcessToJobObject(job.raw(), process_handle.raw()) } == 0 {
                return Err(last_error(format!("put {program} in its job")));
            }
            Ok(())
        },
        || {
            // SAFETY: `thread_handle` is the suspended primary thread.
            if unsafe { ResumeThread(thread_handle.raw()) } == u32::MAX {
                return Err(last_error(format!("resume {program}")));
            }
            Ok(())
        },
        || terminate_process(&process_handle),
    )?;

    let timeout_ms = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX - 1);
    // SAFETY: `process_handle` is a valid process handle.
    match unsafe { WaitForSingleObject(process_handle.raw(), timeout_ms) } {
        WAIT_OBJECT_0 => {
            let mut exit_code = 0u32;
            // SAFETY: `process_handle` is valid; `exit_code` is a valid
            // out-pointer.
            if unsafe { GetExitCodeProcess(process_handle.raw(), &mut exit_code) } == 0 {
                return Err(last_error(context()));
            }
            let output = match reader {
                Some(receiver) => {
                    // A process the command started (`cmd /c start ...`)
                    // inherits the write end and would hold the output open
                    // until it ends. It dies with the job when this function
                    // returns anyway, so end it now and let the pipe close.
                    // SAFETY: `job` is the handle `CreateJobObjectW`
                    // returned, with full access, open until it drops.
                    unsafe { TerminateJobObject(job.raw(), 1) };
                    wait_for_output(&receiver, OUTPUT_GRACE, &context())?
                }
                None => Vec::new(),
            };
            Ok((exit_code as i32, output))
        }
        WAIT_TIMEOUT => {
            // The result is ignored: the process is being killed on a
            // timeout and there is nothing to recover if the call fails.
            // SAFETY: `job` is the handle `CreateJobObjectW` returned
            // (full access, so it may terminate), owned here and open
            // until it drops. A job whose process already exited is
            // terminated harmlessly.
            unsafe { TerminateJobObject(job.raw(), 1) };
            terminate_process(&process_handle);
            Err(OsError::new(
                OsErrorKind::Timeout,
                format!("{}: still running after {} s", context(), timeout.as_secs()),
                WAIT_TIMEOUT,
            ))
        }
        _ => {
            // `WAIT_FAILED`: the wait gave no answer, but the process may be
            // running. Read the error before the call below can replace it.
            let error = last_error(context());
            terminate_process(&process_handle);
            Err(error)
        }
    }
}

/// Ends `process`, ignoring the result: it is called on a path that is
/// already failing, and an already exited process makes the call fail
/// without effect.
fn terminate_process(process: &OwnedHandle) {
    // SAFETY: `process` is a process handle with full access, owned by the
    // caller and open until it drops.
    unsafe { TerminateProcess(process.raw(), 1) };
}

/// Lets a process that was created suspended run, once it is in its job:
/// `assign` puts it there, then `resume` lets it start. When either fails,
/// `terminate` ends the process and the failure is returned before anything
/// runs: a process outside its job would outlive the command that started it
/// (see [`run_with_token`]), and one never resumed would wait forever.
///
/// Each step reads its own error, as the steps after it may replace it.
fn start_inside_job(
    assign: impl FnOnce() -> Result<(), OsError>,
    resume: impl FnOnce() -> Result<(), OsError>,
    terminate: impl FnOnce(),
) -> Result<(), OsError> {
    if let Err(error) = assign() {
        terminate();
        return Err(error);
    }
    if let Err(error) = resume() {
        terminate();
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use syspilot_proto::win::current_process_token_with;
    use windows_sys::Win32::Security::{TOKEN_DUPLICATE, TOKEN_IMPERSONATE};

    use super::*;

    fn quoted(argument: &str) -> String {
        let mut out = String::new();
        quote_argument(argument, &mut out);
        out
    }

    #[test]
    fn output_wait_returns_what_the_reader_sent() {
        let (sender, receiver) = mpsc::channel();
        sender.send(b"read".to_vec()).unwrap();
        let output = wait_for_output(&receiver, Duration::from_millis(10), "run x");
        assert_eq!(
            output,
            Ok(b"read".to_vec()),
            "(reader sent \"read\"): expected Ok(the bytes) | received: {output:?}"
        );
    }

    #[test]
    fn output_wait_gives_up_on_a_pipe_that_stays_open() {
        // The sender stays alive and silent: a write end held open elsewhere.
        let (_sender, receiver) = mpsc::channel::<Vec<u8>>();
        let error = wait_for_output(&receiver, Duration::from_millis(10), "run x").unwrap_err();
        assert_eq!(
            error.kind,
            OsErrorKind::Timeout,
            "(silent reader): expected a Timeout error | received: {error:?}"
        );
        assert!(
            error.context.starts_with("run x: output still open"),
            "(silent reader): expected the command named in the context | received: {}",
            error.context
        );
    }

    #[test]
    fn output_wait_reports_a_reader_that_stopped_without_a_result() {
        let (sender, receiver) = mpsc::channel::<Vec<u8>>();
        drop(sender);
        let error = wait_for_output(&receiver, Duration::from_millis(10), "run x").unwrap_err();
        assert_eq!(
            error.kind,
            OsErrorKind::Other,
            "(reader dropped its sender): expected an Other error | received: {error:?}"
        );
    }

    #[test]
    fn no_entries_come_from_a_null_pointer_or_a_count_of_zero() {
        // SAFETY: a null pointer is never read.
        let from_null = unsafe { entries::<u32>(ptr::null(), 0) };
        assert!(from_null.is_empty(), "(null, 0 entries): expected an empty slice");
        // A null pointer with a count is as much "nothing to read".
        // SAFETY: a null pointer is never read.
        let counted_null = unsafe { entries::<u32>(ptr::null(), 3) };
        assert!(counted_null.is_empty(), "(null, 3 entries): expected an empty slice");
        let values = [7u32, 8];
        // SAFETY: a count of 0 reads nothing.
        let none = unsafe { entries(values.as_ptr(), 0) };
        assert!(
            none.is_empty(),
            "(2 values, count 0): expected an empty slice | received: {none:?}"
        );
    }

    /// A session that doesn't exist has no user token. Tests don't run as
    /// LocalSystem, so the call is refused for lack of the privilege; as
    /// LocalSystem it fails because nobody is logged on.
    #[test]
    fn a_session_that_does_not_exist_gives_a_win32_code_and_no_token() {
        let received = query_user_token(0xFFFF_FFF0).err();
        assert!(
            matches!(received, Some(ERROR_PRIVILEGE_NOT_HELD | ERROR_NO_TOKEN)),
            "(query_user_token of session 0xFFFFFFF0): expected error 1314 or 1008 | received: {received:?}"
        );
        assert_eq!(
            session_user_sid(0xFFFF_FFF0).is_some(),
            process_user_sid().is_some() && received == Some(ERROR_PRIVILEGE_NOT_HELD),
            "(session_user_sid of a missing session): expected the process's user only when the token is refused for lack of the privilege"
        );
    }

    #[test]
    fn the_counted_entries_are_those_at_the_pointer() {
        let values = [7u32, 8, 9];
        // SAFETY: `values` holds at least 2 initialised values and outlives the slice.
        let first_two = unsafe { entries(values.as_ptr(), 2) };
        assert_eq!(first_two, [7, 8], "(count 2 of 3): expected the first two values");
    }

    #[test]
    fn plain_arguments_are_not_quoted() {
        assert_eq!(quoted("/flushdns"), "/flushdns");
        assert_eq!(quoted(r"C:\path\file.txt"), r"C:\path\file.txt");
    }

    #[test]
    fn arguments_with_spaces_or_quotes_are_quoted_and_escaped() {
        assert_eq!(quoted(""), r#""""#);
        assert_eq!(quoted("a b"), r#""a b""#);
        assert_eq!(quoted(r#"say "hi""#), r#""say \"hi\"""#);
        assert_eq!(quoted(r"C:\dir with space\"), r#""C:\dir with space\\""#);
        assert_eq!(quoted(r#"a\"b"#), r#""a\\\"b""#);
    }

    #[test]
    fn command_line_starts_with_the_quoted_program() {
        let line = build_command_line(r"C:\Program Files\x.exe", &["/a".into(), "b c".into()]);
        assert_eq!(line, r#""C:\Program Files\x.exe" /a "b c""#);
    }

    #[test]
    fn environment_variables_are_expanded() {
        let expanded = expand_environment(r"%SystemRoot%\System32\cmd.exe").unwrap();
        assert!(!expanded.contains('%'), "{expanded}");
        assert!(expanded.to_ascii_lowercase().ends_with(r"\system32\cmd.exe"), "{expanded}");
        assert_eq!(expand_environment(r"C:\plain.exe").unwrap(), r"C:\plain.exe");
    }

    #[test]
    fn an_expansion_longer_than_the_first_buffer_is_whole() {
        let root = expand_environment("%SystemRoot%").unwrap();
        // Around the 512 units tried first, and well past them.
        for (plain, variables) in [(511 - root.len(), 1), (512 - root.len(), 1), (0, 80)] {
            let text = format!("{}{}", "x".repeat(plain), "%SystemRoot%".repeat(variables));
            let expected = format!("{}{}", "x".repeat(plain), root.repeat(variables));
            let expanded = expand_environment(&text).unwrap();
            assert_eq!(
                expanded,
                expected,
                "({plain} characters and {variables} variables, {} units expanded): \
                 expected every unit",
                expected.len()
            );
        }
    }

    /// A primary token of this process's user, with the rights the user
    /// environment calls need. No elevation or other user is involved.
    fn own_token() -> OwnedHandle {
        current_process_token_with(TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_IMPERSONATE).unwrap_or_else(
            |error| {
                panic!(
                    "(current_process_token_with): expected the process token to open | received: {error}"
                )
            },
        )
    }

    /// Sets a variable in this process's environment only, under a name no
    /// user environment has, and returns the name.
    fn process_only_variable(value: &str) -> &'static str {
        const NAME: &str = "SYSPILOT_TEST_PROCESS_ONLY_VARIABLE";
        // SAFETY: the name is unique to this test module and only the test
        // that calls this reads it, so no other thread reads or writes it.
        unsafe { std::env::set_var(NAME, value) };
        NAME
    }

    /// Regression test: an expansion needing more than `MAX_EXPANSION_UNITS`
    /// units was allocated whatever its size; only the user version had a cap.
    #[test]
    fn an_expansion_larger_than_the_cap_fails_naming_its_size() {
        const NAME: &str = "SYSPILOT_TEST_HUGE_EXPANSION_VARIABLE";
        // Under the 32767-unit limit of one variable, but three of them
        // together pass the cap.
        let value = "a".repeat(30_000);
        // SAFETY: the name is unique to this test, which is the only code
        // that reads or writes it.
        unsafe { std::env::set_var(NAME, &value) };
        let text = format!("%{NAME}%%{NAME}%%{NAME}%");
        let result = expand_environment(&text);
        // SAFETY: as above.
        unsafe { std::env::remove_var(NAME) };
        let received = result.map_err(|error| error.to_string());
        assert_eq!(
            received,
            Err(format!(
                "expand {text}: expected at most {MAX_EXPANSION_UNITS} UTF-16 units | received: 90001"
            )),
            "(expansion of 90000 units): expected the cap to refuse it"
        );
    }

    #[test]
    fn an_expansion_within_the_cap_still_succeeds() {
        const NAME: &str = "SYSPILOT_TEST_LARGE_EXPANSION_VARIABLE";
        let value = "b".repeat(30_000);
        // SAFETY: the name is unique to this test, which is the only code
        // that reads or writes it.
        unsafe { std::env::set_var(NAME, &value) };
        let result = expand_environment(&format!("%{NAME}%x"));
        // SAFETY: as above.
        unsafe { std::env::remove_var(NAME) };
        assert_eq!(
            result.map(|text| text.len()),
            Ok(30_001),
            "(expansion of 30001 units): expected it in full"
        );
    }

    #[test]
    fn a_user_command_program_expands_from_the_user_not_this_process() {
        let token = own_token();
        let name = process_only_variable("from-the-process");
        let text = format!(r"%{name}%\Tool\x.exe");
        // The regression: this process's `ExpandEnvironmentStringsW` knows the
        // variable, the user's environment does not.
        let from_process = expand_program(&text, None).unwrap();
        assert_eq!(
            from_process, r"from-the-process\Tool\x.exe",
            "(service command): expected this process's environment | received: {from_process}"
        );
        let from_user = expand_program(&text, Some(&token)).unwrap();
        assert_eq!(
            from_user, text,
            "(user command, variable only in this process): expected it left as written, from \
             the user's environment | received: {from_user}"
        );
    }

    #[test]
    fn a_user_command_program_gets_the_users_own_variables() {
        let token = own_token();
        let local = std::env::var("LOCALAPPDATA").unwrap();
        let expanded = expand_program(r"%LOCALAPPDATA%\Tool\x.exe", Some(&token)).unwrap();
        assert!(
            expanded.eq_ignore_ascii_case(&format!(r"{local}\Tool\x.exe")),
            "(own token): expected LOCALAPPDATA of this user {local} | received: {expanded}"
        );
        for plain in [r"C:\plain.exe", ""] {
            let kept = expand_program(plain, Some(&token)).unwrap();
            assert_eq!(kept, plain, "(text without variables): expected it unchanged");
        }
    }

    #[test]
    fn an_expansion_for_a_user_longer_than_the_first_buffer_is_whole() {
        let token = own_token();
        let root = expand_environment_for_user("%SystemRoot%", &token).unwrap();
        // Around the 512 units tried first, past the next doubling, and a
        // result that fits no buffer the loop will try.
        for (plain, variables) in [(511 - root.len(), 1), (512 - root.len(), 1), (0, 200)] {
            let text = format!("{}{}", "x".repeat(plain), "%SystemRoot%".repeat(variables));
            let expected = format!("{}{}", "x".repeat(plain), root.repeat(variables));
            let expanded = expand_environment_for_user(&text, &token).unwrap();
            assert_eq!(
                expanded,
                expected,
                "({plain} characters and {variables} variables, {} units expanded): \
                 expected every unit",
                expected.len()
            );
        }
        let too_long = "x".repeat(MAX_EXPANSION_UNITS);
        let refused = expand_environment_for_user(&too_long, &token);
        assert!(
            refused.is_err(),
            "({MAX_EXPANSION_UNITS} units of text): expected an error, not a result | received: \
             {refused:?}"
        );
    }

    /// The steps `start_inside_job` takes, recorded in order. `fail_at` names
    /// the step that fails, so each test says which one it breaks.
    struct RecordedSteps {
        log: std::cell::RefCell<Vec<&'static str>>,
        fail_at: Option<&'static str>,
    }

    impl RecordedSteps {
        fn failing_at(step: &'static str) -> Self {
            Self { log: Default::default(), fail_at: Some(step) }
        }

        fn step(&self, name: &'static str) -> Result<(), OsError> {
            self.log.borrow_mut().push(name);
            if self.fail_at == Some(name) {
                return Err(OsError::stated(format!("{name} failed")));
            }
            Ok(())
        }

        /// Runs `start_inside_job` over the recorded steps.
        fn start(&self) -> Result<(), OsError> {
            start_inside_job(
                || self.step("assign"),
                || self.step("resume"),
                || self.log.borrow_mut().push("terminate"),
            )
        }
    }

    #[test]
    fn a_process_in_its_job_is_resumed_and_left_alone() {
        let steps = RecordedSteps { log: Default::default(), fail_at: None };
        let started = steps.start();
        assert_eq!(started, Ok(()), "(process that joins its job): expected Ok");
        assert_eq!(
            *steps.log.borrow(),
            ["assign", "resume"],
            "(steps): expected assign then resume, no terminate"
        );
    }

    #[test]
    fn a_process_that_cannot_join_its_job_is_ended_before_it_runs() {
        let steps = RecordedSteps::failing_at("assign");
        let started = steps.start();
        assert_eq!(
            started,
            Err(OsError::stated("assign failed")),
            "(assignment refused): expected the assignment's error | received: {started:?}"
        );
        assert_eq!(
            *steps.log.borrow(),
            ["assign", "terminate"],
            "(steps): expected the process ended, never resumed"
        );
    }

    #[test]
    fn a_process_that_cannot_be_resumed_is_ended() {
        let steps = RecordedSteps::failing_at("resume");
        let started = steps.start();
        assert_eq!(
            started,
            Err(OsError::stated("resume failed")),
            "(resume refused): expected the resume's error | received: {started:?}"
        );
        assert_eq!(
            *steps.log.borrow(),
            ["assign", "resume", "terminate"],
            "(steps): expected the process ended after the failed resume"
        );
    }

    #[test]
    fn a_thread_that_impersonates_no_one_has_no_user_sid() {
        assert_eq!(thread_user_sid(), None, "(thread): expected no user SID without impersonation");
    }

    #[test]
    fn this_process_has_a_user_sid() {
        let sid = process_user_sid().unwrap();
        assert!(sid.starts_with("S-1-"), "{sid}");
    }
}
