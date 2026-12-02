//! Named pipes for tests: the server end, which a test drives by hand.
//!
//! The real server is in `syspilot-svc`. A test here needs one that does
//! what the test says: accepts and stays silent, writes half a frame, closes.

use std::io;
use std::ptr;

use windows_sys::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
use windows_sys::Win32::System::Pipes::{
    CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};

use crate::win::{OwnedHandle, PipeStream, wide};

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
    Ok(PipeStream::from_handle(OwnedHandle::new(handle)?))
}
