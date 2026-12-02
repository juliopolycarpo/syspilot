//! Looking at a folder before an elevated program trusts it.
//!
//! The update companion's folder (`launch.rs`) and the preferences folder of
//! another user (`user_folder.rs`) are both used by a process with more rights
//! than whoever can change the path to them. The checks they share are here:
//! open the directory itself without following a link, hold it so that nobody
//! can swap it, and know which volume it is on.

use std::fs::File;
use std::io;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::IntoRawHandle;
use std::path::Path;
use std::ptr::null_mut;

use syspilot_proto::win::{OwnedHandle, windows_directory};
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_READ,
    FILE_SHARE_WRITE, GetVolumeInformationByHandleW, READ_CONTROL,
};

/// The serial number of the volume the open directory `handle` is on.
pub fn volume_serial(handle: &OwnedHandle) -> io::Result<u32> {
    let mut serial = 0u32;
    // SAFETY: `handle` is an open directory handle; `serial` is a valid
    // out-pointer; the name and file-system buffers are null with length 0, so
    // those outputs are not asked for.
    let read = unsafe {
        GetVolumeInformationByHandleW(
            handle.raw(),
            null_mut(),
            0,
            &mut serial,
            null_mut(),
            null_mut(),
            null_mut(),
            0,
        )
    };
    if read == 0 { Err(io::Error::last_os_error()) } else { Ok(serial) }
}

/// The serial number of the volume that holds the Windows directory, which
/// the kernel names.
pub fn windows_volume_serial() -> io::Result<u32> {
    let windows = windows_directory()?;
    volume_serial(&open_real_directory(&windows, "Windows directory", 0)?)
}

/// Opens the directory at `directory` itself and refuses a link or a file.
/// Whose it is is left to the caller. `what` names it in the message. The
/// returned handle keeps it in place.
///
/// Existing is not enough. A user can put a junction where a folder is
/// expected, with a target that an administrator or SYSTEM owns; a program
/// with more rights that trusts the target would write or run what the user
/// arranged there. So the path is opened as what it is, not as what it points
/// at (`FILE_FLAG_OPEN_REPARSE_POINT`), a link or a file is refused, and
/// whatever is read about the directory afterwards, its owner and its volume,
/// is read from that same handle.
///
/// The handle shares reading and writing but not deleting or renaming, so
/// while it is held nobody can swap the directory, or one of its parents,
/// for something else.
///
/// `extra_access` is asked for on top of what looking needs, such as
/// `WRITE_DAC` to set the access list through the handle.
pub fn open_real_directory(
    directory: &Path,
    what: &str,
    extra_access: u32,
) -> io::Result<OwnedHandle> {
    // A directory opens only with backup semantics; reading its owner needs
    // READ_CONTROL, and its attributes FILE_READ_ATTRIBUTES. FILE_LIST_DIRECTORY
    // is there for the share mode: Windows holds an open to its sharing rules
    // only when it asks for data access, and without them nothing would stop
    // another process from renaming the directory away.
    let opened = std::fs::OpenOptions::new()
        .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES | FILE_LIST_DIRECTORY | extra_access)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(directory)?;
    held_real_directory(opened, what, directory)
}

/// Refuses the open `opened` unless it is a directory and not a link, and
/// hands back its handle to hold. `what` and `path` name it in the message.
pub fn held_real_directory(opened: File, what: &str, path: &Path) -> io::Result<OwnedHandle> {
    let attributes = opened.metadata()?.file_attributes();
    let found = if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        Some("a link")
    } else if attributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
        Some("a file")
    } else {
        None
    };
    if let Some(found) = found {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("({what} {}): expected a directory | received: {found}", path.display()),
        ));
    }
    // SAFETY: `into_raw_handle` gave up the file's ownership of the handle, so
    // the wrapper is its only owner.
    unsafe { OwnedHandle::new(opened.into_raw_handle() as HANDLE) }
}

/// Refuses the open directory `handle` unless it is on the volume with serial
/// number `volume`. `what` and `path` name it in the message.
pub fn require_volume(
    handle: &OwnedHandle,
    volume: u32,
    what: &str,
    path: &Path,
) -> io::Result<()> {
    let found = volume_serial(handle)?;
    if found == volume {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "({what} {}): expected the volume of the Windows directory, serial {volume:08x} | received: serial {found:08x}",
                path.display()
            ),
        ))
    }
}
