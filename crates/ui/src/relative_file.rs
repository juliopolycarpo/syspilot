//! Files opened by name inside a folder this process already holds open.
//!
//! A path is parsed from its first folder on, every time it is used, so a
//! folder on the way that turned into a junction or a mount point after it was
//! checked leads somewhere else. Here the folder is a handle, the name is one
//! component, and the system looks that name up in the folder the handle
//! stands for: nothing before it is parsed again, whatever became of the
//! folder's path. `FILE_OPEN_REPARSE_POINT` keeps the name itself from being
//! followed when it is a link.
//!
//! [`user_folder`](crate::user_folder) uses it for the preferences file of
//! the signed-in user. The calls are the native ones (`NtCreateFile`,
//! `NtSetInformationFile` with a root directory) because Win32 has no open
//! relative to a handle, and its `SetFileInformationByHandle` refuses a rename
//! record that has a root directory (error 87).

use std::fs::File;
use std::io;
use std::mem::{offset_of, size_of};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr;

use syspilot_proto::win::SecurityDescriptor;
use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_CREATE, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_IF,
    FILE_OPEN_REPARSE_POINT, FILE_SYNCHRONOUS_IO_NONALERT, FileRenameInformation, NtCreateFile,
    NtSetInformationFile,
};
use windows_sys::Win32::Foundation::{
    HANDLE, NTSTATUS, OBJ_CASE_INSENSITIVE, RtlNtStatusToDosError, UNICODE_STRING,
};
use windows_sys::Win32::Security::SECURITY_DESCRIPTOR;
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_ATTRIBUTE_NORMAL, FILE_DISPOSITION_INFO, FILE_LIST_DIRECTORY,
    FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_RENAME_INFO, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FILE_WRITE_DATA, FileDispositionInfo, READ_CONTROL, SYNCHRONIZE,
    SetFileInformationByHandle,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

/// The UTF-16 units of `name` when it is one file name: no folder part, no
/// stream part, nothing that names the folder itself or its parent.
fn component(name: &str) -> io::Result<Vec<u16>> {
    let refused = name.is_empty()
        || name == "."
        || name == ".."
        || name.contains(['\\', '/', ':', '\0'])
        || name.encode_utf16().count() > 255;
    if refused {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "(file name {name:?}): expected one name of 1 to 255 characters with no \\ / : or . | received: that"
            ),
        ));
    }
    Ok(name.encode_utf16().collect())
}

/// The error for a failed native call: the Win32 error the status stands for,
/// so `kind()` reads as it does for a std call.
fn error_of(status: NTSTATUS) -> io::Error {
    // SAFETY: a pure table lookup that takes the status by value.
    let code = unsafe { RtlNtStatusToDosError(status) };
    io::Error::from_raw_os_error(i32::try_from(code).unwrap_or(i32::MAX))
}

/// Opens or makes `name` in `directory`, never following a link at that name.
/// `disposition` and `options` are the native ones; `security` is the
/// descriptor a new object gets, or null for the one it inherits.
fn open_in(
    directory: &impl AsRawHandle,
    name: &str,
    access: u32,
    share: u32,
    disposition: u32,
    options: u32,
    security: *const SECURITY_DESCRIPTOR,
) -> io::Result<File> {
    let mut units = component(name)?;
    // At most 255 units, so twice that fits a `u16`.
    let bytes = u16::try_from(units.len() * 2).unwrap_or(u16::MAX);
    let object_name =
        UNICODE_STRING { Length: bytes, MaximumLength: bytes, Buffer: units.as_mut_ptr() };
    let attributes = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: directory.as_raw_handle(),
        ObjectName: &object_name,
        // Windows file names match without regard to case.
        Attributes: OBJ_CASE_INSENSITIVE,
        SecurityDescriptor: security,
        SecurityQualityOfService: ptr::null(),
    };
    let mut handle: HANDLE = ptr::null_mut();
    let mut status_block = IO_STATUS_BLOCK::default();
    // SAFETY: `handle` and `status_block` are live locals the call writes
    // through; `attributes` points at `object_name`, which points at `units`,
    // and all three outlive the call, as does the descriptor `security`
    // points at when it isn't null (the caller holds it); `directory` is an
    // open handle; the allocation size and the extended attributes are null
    // with length 0.
    let status = unsafe {
        NtCreateFile(
            &mut handle,
            access,
            &attributes,
            &mut status_block,
            ptr::null(),
            FILE_ATTRIBUTE_NORMAL,
            share,
            disposition,
            options,
            ptr::null(),
            0,
        )
    };
    if status < 0 {
        return Err(error_of(status));
    }
    // SAFETY: the call succeeded, so `handle` is a new open handle that
    // nothing else owns or closes.
    Ok(File::from(unsafe { OwnedHandle::from_raw_handle(handle) }))
}

/// Everything a handle may share, so that opening a name doesn't wait on a
/// reader and removing it doesn't fail on one.
const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

/// Opens the file `name` in `directory` for reading. A link at that name is
/// opened as the link, not followed, so the caller sees its attributes.
pub fn open_existing_in(directory: &impl AsRawHandle, name: &str) -> io::Result<File> {
    open_in(
        directory,
        name,
        FILE_READ_DATA | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
        SHARE_ALL,
        FILE_OPEN,
        FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
        ptr::null(),
    )
}

/// Makes the file `name` in `directory`, which must not be there, and opens it
/// for writing, and for [`rename_over`]. Nothing else may open it meanwhile.
pub fn create_new_in(directory: &impl AsRawHandle, name: &str) -> io::Result<File> {
    open_in(
        directory,
        name,
        FILE_WRITE_DATA | DELETE | SYNCHRONIZE,
        0,
        FILE_CREATE,
        FILE_NON_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
        ptr::null(),
    )
}

/// Opens the folder `name` in `directory` and holds it the way
/// `folder_checks::open_real_directory` does: its owner, attributes and volume
/// can be read, and it can't be renamed or deleted while the handle is open.
/// With `make_with`, a missing folder is made with that descriptor, and one
/// that appeared meanwhile is opened as it is, for the caller to check. A link
/// at that name is opened as the link, not followed, so the caller's attribute
/// check sees and refuses it.
pub fn open_directory_in(
    directory: &impl AsRawHandle,
    name: &str,
    make_with: Option<&SecurityDescriptor>,
) -> io::Result<File> {
    let (disposition, security) = match make_with {
        Some(descriptor) => (FILE_OPEN_IF, descriptor.raw().cast_const().cast()),
        None => (FILE_OPEN, ptr::null()),
    };
    open_in(
        directory,
        name,
        READ_CONTROL | FILE_READ_ATTRIBUTES | FILE_LIST_DIRECTORY | SYNCHRONIZE,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        disposition,
        FILE_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
        security,
    )
}

/// Removes what stands at `name` in `directory`: a file, or a link as the link
/// (a hard link loses this name only). A folder is removed only when it is
/// empty. Fails with `NotFound` when there is nothing.
pub fn remove_in(directory: &impl AsRawHandle, name: &str) -> io::Result<()> {
    let entry = open_in(
        directory,
        name,
        DELETE | SYNCHRONIZE,
        SHARE_ALL,
        FILE_OPEN,
        FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
        ptr::null(),
    )?;
    let disposition = FILE_DISPOSITION_INFO { DeleteFile: 1 };
    // SAFETY: `entry` is an open handle with `DELETE` access, and
    // `disposition` is a live `FILE_DISPOSITION_INFO` of the size passed.
    let marked = unsafe {
        SetFileInformationByHandle(
            entry.as_raw_handle(),
            FileDispositionInfo,
            (&raw const disposition).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    };
    if marked == 0 {
        return Err(io::Error::last_os_error());
    }
    // The name goes when the last handle closes, which is this one.
    drop(entry);
    Ok(())
}

/// The `FILE_RENAME_INFO` that moves a file to `name` inside the folder
/// `root`, replacing what is there, as the bytes the call takes: the header
/// and then the name, in a buffer of `u64` for its alignment.
fn rename_info(root: HANDLE, name: &[u16]) -> Vec<u64> {
    let name_bytes = name.len() * 2;
    let mut buffer = vec![0u64; (size_of::<FILE_RENAME_INFO>() + name_bytes).div_ceil(8)];
    // SAFETY: the buffer is `buffer.len() * 8` bytes of initialized memory,
    // and `u8` has no alignment to meet; this is the only reference to it.
    let bytes = unsafe {
        std::slice::from_raw_parts_mut(buffer.as_mut_ptr().cast::<u8>(), buffer.len() * 8)
    };
    // The union that holds `ReplaceIfExists` is the first field.
    bytes[offset_of!(FILE_RENAME_INFO, Anonymous)] = 1;
    let root_at = offset_of!(FILE_RENAME_INFO, RootDirectory);
    bytes[root_at..root_at + size_of::<usize>()].copy_from_slice(&(root as usize).to_le_bytes());
    let length_at = offset_of!(FILE_RENAME_INFO, FileNameLength);
    bytes[length_at..length_at + 4].copy_from_slice(&(name_bytes as u32).to_le_bytes());
    let name_at = offset_of!(FILE_RENAME_INFO, FileName);
    for (index, unit) in name.iter().enumerate() {
        bytes[name_at + index * 2..][..2].copy_from_slice(&unit.to_le_bytes());
    }
    buffer
}

/// Renames the open `file` to `name` inside `directory`, replacing a file or
/// a link there (as the link, not what it points at). `file` needs `DELETE`
/// access, as [`create_new_in`] gives it, and `directory` must be on the same
/// volume.
pub fn rename_over(file: &File, directory: &impl AsRawHandle, name: &str) -> io::Result<()> {
    let units = component(name)?;
    let info = rename_info(directory.as_raw_handle(), &units);
    let mut status_block = IO_STATUS_BLOCK::default();
    // SAFETY: `file` is an open handle and `status_block` a live local;
    // `info` holds a rename record (its layout is that of
    // `FILE_RENAME_INFORMATION`) for a name of `units.len()` units, in a
    // buffer of at least the size passed, with the folder's handle as root.
    let status = unsafe {
        NtSetInformationFile(
            file.as_raw_handle(),
            &mut status_block,
            info.as_ptr().cast(),
            (size_of::<FILE_RENAME_INFO>() + units.len() * 2) as u32,
            FileRenameInformation,
        )
    };
    if status < 0 { Err(error_of(status)) } else { Ok(()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scratch::{ScratchDirectory, make_hard_link, make_junction, own_sid};
    use std::fs;
    use std::io::{Read, Write};
    use std::os::windows::fs::OpenOptionsExt;

    /// A scratch folder held open the way `user_folder` holds its folders.
    fn held(directory: &ScratchDirectory) -> File {
        fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(0x0200_0000 | 0x0020_0000) // BACKUP_SEMANTICS | OPEN_REPARSE_POINT
            .open(directory.path())
            .unwrap()
    }

    #[test]
    fn a_name_that_is_not_one_file_name_is_refused() {
        for name in ["", ".", "..", "a\\b", "a/b", "app.toml:stream", "nul\0", &"x".repeat(256)] {
            let refused = component(name).unwrap_err();
            assert_eq!(
                refused.kind(),
                io::ErrorKind::InvalidInput,
                "(name {name:?}): expected InvalidInput | received: {refused}"
            );
        }
    }

    #[test]
    fn an_ordinary_name_becomes_its_utf16_units() {
        let units = component("app.toml").unwrap();
        assert_eq!(units, "app.toml".encode_utf16().collect::<Vec<_>>());
        assert_eq!(component(&"x".repeat(255)).unwrap().len(), 255, "(longest name)");
    }

    #[test]
    fn a_rename_info_holds_the_root_the_length_and_the_name() {
        let name: Vec<u16> = "app.toml".encode_utf16().collect();
        let root = 0x1234usize as HANDLE;
        let info = rename_info(root, &name);
        let bytes: Vec<u8> = info.iter().flat_map(|word| word.to_le_bytes()).collect();
        let at = |offset: usize, length: usize| &bytes[offset..offset + length];
        assert_eq!(bytes[offset_of!(FILE_RENAME_INFO, Anonymous)], 1, "(ReplaceIfExists)");
        assert_eq!(
            at(offset_of!(FILE_RENAME_INFO, RootDirectory), size_of::<usize>()),
            0x1234usize.to_le_bytes(),
            "(RootDirectory)"
        );
        assert_eq!(
            at(offset_of!(FILE_RENAME_INFO, FileNameLength), 4),
            16u32.to_le_bytes(),
            "(FileNameLength)"
        );
        let stored: Vec<u8> = name.iter().flat_map(|unit| unit.to_le_bytes()).collect();
        assert_eq!(at(offset_of!(FILE_RENAME_INFO, FileName), 16), stored, "(FileName)");
        assert!(info.len() * 8 >= size_of::<FILE_RENAME_INFO>() + 16, "(buffer size)");
    }

    #[test]
    fn a_file_is_made_written_renamed_over_another_and_read() {
        let scratch = ScratchDirectory::new("relative-roundtrip");
        let directory = held(&scratch);
        fs::write(scratch.path().join("app.toml"), "old").unwrap();

        let mut sibling = create_new_in(&directory, "app.1.tmp").unwrap();
        sibling.write_all(b"new").unwrap();
        rename_over(&sibling, &directory, "app.toml").unwrap();
        drop(sibling);

        let mut text = String::new();
        open_existing_in(&directory, "APP.TOML").unwrap().read_to_string(&mut text).unwrap();
        assert_eq!(text, "new", "(app.toml after the rename; the name matches any case)");
        assert!(!scratch.path().join("app.1.tmp").exists(), "(sibling): expected it renamed away");
    }

    #[test]
    fn making_a_file_that_is_there_fails_and_opening_one_that_is_not_fails() {
        let scratch = ScratchDirectory::new("relative-exists");
        let directory = held(&scratch);
        fs::write(scratch.path().join("there"), "x").unwrap();

        let made = create_new_in(&directory, "there").unwrap_err();
        assert_eq!(made.kind(), io::ErrorKind::AlreadyExists, "(create_new_in): {made}");
        let opened = open_existing_in(&directory, "absent").unwrap_err();
        assert_eq!(opened.kind(), io::ErrorKind::NotFound, "(open_existing_in): {opened}");
        let removed = remove_in(&directory, "absent").unwrap_err();
        assert_eq!(removed.kind(), io::ErrorKind::NotFound, "(remove_in): {removed}");
    }

    #[test]
    fn removing_takes_a_file_a_hard_link_name_and_an_empty_junction_but_not_what_they_point_at() {
        let scratch = ScratchDirectory::new("relative-remove");
        let directory = held(&scratch);
        let victim = scratch.path().join("victim.txt");
        fs::write(&victim, "kept").unwrap();
        make_hard_link(&scratch.path().join("linked"), &victim);
        let target = scratch.path().join("target");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("inside"), "kept").unwrap();
        make_junction(&scratch.path().join("junction"), &target);
        fs::write(scratch.path().join("plain"), "x").unwrap();

        for name in ["linked", "junction", "plain"] {
            remove_in(&directory, name)
                .unwrap_or_else(|error| panic!("(remove {name}): expected it removed | {error}"));
            assert!(!scratch.path().join(name).exists(), "(after removing {name})");
        }
        assert_eq!(fs::read_to_string(&victim).unwrap(), "kept", "(hard link's other name)");
        assert_eq!(fs::read_to_string(target.join("inside")).unwrap(), "kept", "(junction target)");
    }

    #[test]
    fn a_folder_with_something_in_it_is_not_removed() {
        let scratch = ScratchDirectory::new("relative-full");
        let directory = held(&scratch);
        fs::create_dir(scratch.path().join("full")).unwrap();
        fs::write(scratch.path().join("full").join("inside"), "x").unwrap();
        let refused = remove_in(&directory, "full");
        assert!(
            refused.is_err(),
            "(remove a full folder): expected an error | received: {refused:?}"
        );
        assert!(scratch.path().join("full").join("inside").exists(), "(its content)");
    }

    #[test]
    fn a_folder_is_made_once_and_then_opened_as_it_is() {
        let scratch = ScratchDirectory::new("relative-mkdir");
        let directory = held(&scratch);
        let inherit = SecurityDescriptor::from_sddl(&format!("O:{}", own_sid())).unwrap();

        let made = open_directory_in(&directory, "made", Some(&inherit)).unwrap();
        assert!(scratch.path().join("made").is_dir(), "(made): expected a directory");
        fs::write(scratch.path().join("made").join("inside"), "x").unwrap();
        drop(made);
        let again = open_directory_in(&directory, "made", Some(&inherit)).unwrap();
        assert!(
            again.metadata().unwrap().is_dir()
                && scratch.path().join("made").join("inside").exists(),
            "(second open): expected the same folder, content kept"
        );

        fs::write(scratch.path().join("file"), "x").unwrap();
        let refused = open_directory_in(&directory, "file", Some(&inherit)).unwrap_err();
        assert_eq!(
            refused.raw_os_error(),
            Some(267),
            "(a file at the name): expected ERROR_DIRECTORY | received: {refused}"
        );
    }

    #[test]
    fn a_junction_at_a_folder_name_is_opened_as_the_junction_and_not_followed() {
        let scratch = ScratchDirectory::new("relative-mkdir-junction");
        let directory = held(&scratch);
        let target = scratch.path().join("target");
        fs::create_dir(&target).unwrap();
        make_junction(&scratch.path().join("link"), &target);

        let inherit = SecurityDescriptor::from_sddl(&format!("O:{}", own_sid())).unwrap();
        let opened = open_directory_in(&directory, "link", Some(&inherit)).unwrap();
        let attributes =
            std::os::windows::fs::MetadataExt::file_attributes(&opened.metadata().unwrap());
        assert_ne!(
            attributes & 0x400,
            0,
            "(attributes of the opened folder name): expected a reparse point | received: {attributes:#x}"
        );
    }

    #[test]
    fn a_junction_at_the_name_is_opened_as_the_junction_and_not_followed() {
        let scratch = ScratchDirectory::new("relative-junction");
        let directory = held(&scratch);
        let target = scratch.path().join("target");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("app.toml"), "secret").unwrap();
        make_junction(&scratch.path().join("link"), &target);

        let opened = open_existing_in(&directory, "link").unwrap();
        let attributes =
            std::os::windows::fs::MetadataExt::file_attributes(&opened.metadata().unwrap());
        assert_ne!(
            attributes & 0x400,
            0,
            "(attributes of the opened name): expected a reparse point | received: {attributes:#x}"
        );
    }
}
