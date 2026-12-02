//! Named pipes for tests: the server end, which a test drives by hand.
//!
//! The real server is in `syspilot-svc`. A test here needs one that does
//! what the test says: accepts and stays silent, writes half a frame, closes.

use std::io;
use std::ptr;

use std::os::windows::io::AsRawHandle;

use windows_sys::Win32::Foundation::ERROR_PIPE_CONNECTED;
use windows_sys::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};

use crate::win::{OwnedHandle, PipeStream, last_error_code, wide};

/// A pipe name no other test or process shares.
pub(crate) fn unique_name(tag: &str) -> String {
    format!(r"\\.\pipe\SysPilot-Test.{tag}.{}", std::process::id())
}

/// One server instance of the pipe `name`, in byte mode with blocking I/O,
/// as the service makes them. A client may connect as soon as this returns,
/// before anything calls `ConnectNamedPipe`. `max_instances` is what the
/// pipe allows in all; a pipe with all of them taken answers a new client
/// with `ERROR_PIPE_BUSY`.
pub(crate) fn server_instance(name: &str, max_instances: u32) -> io::Result<PipeStream> {
    let wide_name = wide(name);
    // SAFETY: `wide_name` is NUL-terminated and outlives the call; the
    // security attributes are null, which gives the pipe the default
    // descriptor.
    let handle = unsafe {
        CreateNamedPipeW(
            wide_name.as_ptr(),
            PIPE_ACCESS_DUPLEX,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            max_instances,
            4096,
            4096,
            0,
            ptr::null(),
        )
    };
    // SAFETY: `CreateNamedPipeW` returned `handle` to this caller alone, or
    // `INVALID_HANDLE_VALUE` on failure, which `new` refuses.
    let handle = unsafe { OwnedHandle::new(handle) }?;
    Ok(PipeStream::from_handle(handle))
}

/// Drops the client of `server` and waits for the next one, so that the
/// instance is free for a waiting client: a client waits for an instance
/// only while the server has a `ConnectNamedPipe` pending. Blocks until a
/// client has connected.
pub(crate) fn serve_the_next_client(server: &PipeStream) -> io::Result<()> {
    // SAFETY: the handle is the open server end of a pipe instance, owned by
    // `server` for the duration of the call.
    if unsafe { DisconnectNamedPipe(server.as_raw_handle()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: as above; the instance is synchronous, so no `OVERLAPPED` is
    // passed.
    let connected = unsafe { ConnectNamedPipe(server.as_raw_handle(), ptr::null_mut()) } != 0
        // A client that connected between the two calls.
        || last_error_code() == ERROR_PIPE_CONNECTED;
    if connected { Ok(()) } else { Err(io::Error::last_os_error()) }
}
