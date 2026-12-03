//! The file a download is written to until it has been verified.
//!
//! One handle covers the file's whole life here: created, written, read back
//! for the hash and renamed to its final name. The handle shares reading and
//! nothing else, so while it is open no other process can write, truncate,
//! delete or rename the file, and the bytes that were hashed are the bytes
//! that end up under the package's name. Doing the same by path (create, close,
//! reopen to hash, rename) leaves a window between each step in which an
//! updater started later for the same directory could rewrite the file.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::mem::{offset_of, size_of};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};

use windows_sys::Win32::Foundation::{ERROR_SHARING_VIOLATION, HANDLE};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_RENAME_INFO, FILE_RENAME_INFO_0,
    FILE_SHARE_READ, FileRenameInfo, SetFileInformationByHandle,
};

/// A new file held open for reading and writing, which nobody else can
/// write, delete or rename while it is held.
#[derive(Debug)]
pub struct PartialDownload {
    file: File,
    path: PathBuf,
}

impl PartialDownload {
    /// Creates the file `path`, which must not exist: a file that is there
    /// belongs to another updater, or is a leftover that [`clear_downloads`]
    /// could not remove because someone holds it, and either way it is not
    /// ours to truncate.
    ///
    /// [`clear_downloads`]: syspilot_proto::update::clear_downloads
    pub fn create(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            // `create_new` needs write; `access_mode` below decides the access.
            .write(true)
            .create_new(true)
            // Reading is for the hash and DELETE is what a rename by handle
            // asks of the handle.
            .access_mode(FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE)
            .share_mode(FILE_SHARE_READ)
            .open(path)?;
        Ok(Self { file, path: path.to_owned() })
    }

    /// The handle, to write the download to and to read it back from. A
    /// `&File` writes, reads and seeks like the file does.
    pub fn file(&self) -> &File {
        &self.file
    }

    /// Renames the file to `target` through the handle, replacing a file that
    /// is there and that nobody holds open. The handle stays valid and names
    /// the file at its new place.
    pub fn rename_over(&self, target: &Path) -> io::Result<()> {
        let request = rename_request(target)?;
        // SAFETY: the handle is open with DELETE access; `request` starts
        // with a `FILE_RENAME_INFO` followed by the name it declares, and is
        // at least as long as the byte count passed.
        let renamed = unsafe {
            SetFileInformationByHandle(
                self.file.as_raw_handle() as HANDLE,
                FileRenameInfo,
                request.buffer.as_ptr().cast(),
                request.bytes,
            )
        };
        if renamed == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Closes the file and deletes it from where it was created. For a
    /// download that failed: the handle shares no deleting, so it goes first.
    pub fn discard(self) {
        let Self { file, path } = self;
        drop(file);
        let _ = fs::remove_file(path);
    }
}

/// The longest path Windows takes, in UTF-16 units.
const PATH_UNITS_MAX: usize = 32_767;

/// A `FILE_RENAME_INFO` and its name, in one buffer.
struct RenameRequest {
    /// Eight-byte units, so that the `FILE_RENAME_INFO` at the start, which
    /// holds a pointer, is aligned.
    buffer: Vec<u64>,
    /// The bytes of `buffer` that the request uses.
    bytes: u32,
}

/// Builds the request that renames a file to `target`, replacing what is
/// there. The name is `target` made absolute: the call takes no relative one.
fn rename_request(target: &Path) -> io::Result<RenameRequest> {
    let target = std::path::absolute(target)?;
    let name: Vec<u16> = target.as_os_str().encode_wide().collect();
    // No Windows path is longer, so the byte counts below fit a `u32`.
    if name.len() > PATH_UNITS_MAX {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "(rename target): expected at most {PATH_UNITS_MAX} UTF-16 units | received: {}",
                name.len()
            ),
        ));
    }
    let name_bytes = name.len() * size_of::<u16>();
    // `FILE_RENAME_INFO` ends in `FileName: [u16; 1]`: the name starts there
    // and runs past the struct. One more unit is a terminator, which the call
    // does not read.
    let start = offset_of!(FILE_RENAME_INFO, FileName);
    let bytes = (start + name_bytes + size_of::<u16>()) as u32;
    let declared = name_bytes as u32;

    let mut buffer = vec![0u64; (bytes as usize).div_ceil(size_of::<u64>())];
    let header = FILE_RENAME_INFO {
        Anonymous: FILE_RENAME_INFO_0 { ReplaceIfExists: 1 },
        RootDirectory: std::ptr::null_mut(),
        FileNameLength: declared,
        FileName: [0],
    };
    let base = buffer.as_mut_ptr();
    // SAFETY: `buffer` is at least `bytes` long, which is more than a
    // `FILE_RENAME_INFO`, and aligned to eight bytes, which is its alignment.
    unsafe { base.cast::<FILE_RENAME_INFO>().write(header) };
    // SAFETY: `start` is inside `buffer`, whose length is at least `bytes`.
    let name_at = unsafe { base.cast::<u8>().add(start) }.cast::<u16>();
    // SAFETY: the name's `name_bytes` fit between `start` and `bytes` in
    // `buffer`, `name_at` is two-byte aligned (`start` is 20) and `name` is a
    // separate allocation.
    unsafe { std::ptr::copy_nonoverlapping(name.as_ptr(), name_at, name.len()) };
    Ok(RenameRequest { buffer, bytes })
}

/// Whether `error` is Windows saying that another process has the file open
/// in a way that refuses what was asked.
pub fn is_in_use(error: &io::Error) -> bool {
    error.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scratch::ScratchDirectory;
    use std::io::{Read, Seek, SeekFrom, Write};

    /// ERROR_FILE_EXISTS, which `CREATE_NEW` answers with.
    const FILE_EXISTS: i32 = 80;

    #[test]
    fn a_second_updater_cannot_create_the_file_of_the_first() {
        let scratch = ScratchDirectory::new("partial-create");
        let path = scratch.0.join("a.msi.part");
        let first = PartialDownload::create(&path).unwrap();
        first.file().write_all(b"first").unwrap();

        let error = PartialDownload::create(&path).unwrap_err();
        assert_eq!(
            error.raw_os_error(),
            Some(FILE_EXISTS),
            "(second create): expected ERROR_FILE_EXISTS | received: {error}"
        );
        let mut content = Vec::new();
        let mut file = first.file();
        file.seek(SeekFrom::Start(0)).unwrap();
        file.read_to_end(&mut content).unwrap();
        assert_eq!(content, b"first", "(file of the first): expected it untouched");
    }

    #[test]
    fn while_it_is_held_others_can_read_it_and_nothing_else() {
        let scratch = ScratchDirectory::new("partial-held");
        let path = scratch.0.join("a.msi.part");
        let held = PartialDownload::create(&path).unwrap();
        held.file().write_all(b"bytes").unwrap();

        assert_eq!(fs::read(&path).unwrap(), b"bytes", "(read): expected others may read it");
        let writing = OpenOptions::new().write(true).open(&path).unwrap_err();
        assert!(
            is_in_use(&writing),
            "(open to write): expected a sharing violation | received: {writing}"
        );
        let truncating = File::create(&path).unwrap_err();
        assert!(
            is_in_use(&truncating),
            "(truncate): expected a sharing violation | received: {truncating}"
        );
        let deleting = fs::remove_file(&path).unwrap_err();
        assert!(
            is_in_use(&deleting),
            "(delete): expected a sharing violation | received: {deleting}"
        );
        let renaming = fs::rename(&path, scratch.0.join("b.msi")).unwrap_err();
        assert!(
            is_in_use(&renaming),
            "(rename by path): expected a sharing violation | received: {renaming}"
        );
        assert_eq!(fs::read(&path).unwrap(), b"bytes", "(file): expected it untouched");
    }

    #[test]
    fn rename_over_moves_the_held_file_and_replaces_what_is_there() {
        let scratch = ScratchDirectory::new("partial-rename");
        let (path, target) = (scratch.0.join("a.msi.part"), scratch.0.join("a.msi"));
        fs::write(&target, b"old").unwrap();
        let held = PartialDownload::create(&path).unwrap();
        held.file().write_all(b"new").unwrap();

        held.rename_over(&target).unwrap();
        // Still the same open file, now under its new name.
        held.file().write_all(b"er").unwrap();
        drop(held);
        assert_eq!(scratch.files(), ["a.msi"]);
        assert_eq!(fs::read(&target).unwrap(), b"newer");
    }

    #[test]
    fn rename_over_a_file_someone_holds_fails_and_leaves_both() {
        let scratch = ScratchDirectory::new("partial-rename-busy");
        let (path, target) = (scratch.0.join("a.msi.part"), scratch.0.join("a.msi"));
        fs::write(&target, b"installing").unwrap();
        // How Windows Installer holds a package: readers only.
        let _installer =
            OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(&target).unwrap();
        let held = PartialDownload::create(&path).unwrap();
        held.file().write_all(b"new").unwrap();

        let error = held.rename_over(&target).unwrap_err();
        assert!(
            error
                .raw_os_error()
                .is_some_and(|code| code == ERROR_SHARING_VIOLATION as i32 || code == 5),
            "(rename onto a held package): expected a sharing violation or access denied | received: {error}"
        );
        drop(held);
        assert_eq!(scratch.files(), ["a.msi", "a.msi.part"]);
        assert_eq!(fs::read(&target).unwrap(), b"installing");
    }

    #[test]
    fn rename_over_takes_a_name_past_the_old_path_limit_and_non_ascii_names() {
        let scratch = ScratchDirectory::new("partial-long");
        // `\\?\` lifts the 260-character limit; the directory is made
        // level by level so that no single name is over 255.
        let mut long = PathBuf::from(format!(r"\\?\{}", scratch.0.display()));
        for _ in 0..4 {
            long.push("d".repeat(100));
        }
        fs::create_dir_all(&long).unwrap();
        let target = long.join("SysPilot-0.2.1-x64-é.msi");
        assert!(
            target.as_os_str().len() > 260,
            "(test setup): expected a path over 260 characters"
        );
        let held = PartialDownload::create(&long.join("a.part")).unwrap();
        held.file().write_all(b"long").unwrap();

        held.rename_over(&target).unwrap();
        drop(held);
        assert_eq!(fs::read(&target).unwrap(), b"long");
    }

    #[test]
    fn the_request_declares_the_name_it_carries_in_a_buffer_that_holds_it() {
        let target = Path::new(r"C:\ProgramData\SysPilot\updates\SysPilot-0.2.1-x64.msi");
        let request = rename_request(target).unwrap();
        let name: Vec<u16> = target.as_os_str().encode_wide().collect();
        let start = offset_of!(FILE_RENAME_INFO, FileName);

        // The layout the call expects on x64: a flag word padded to the
        // pointer after it, the pointer, the length, then the name.
        assert_eq!(size_of::<FILE_RENAME_INFO>(), 24, "(FILE_RENAME_INFO): expected 24 bytes");
        assert_eq!(start, 20, "(FILE_RENAME_INFO): expected the name at byte 20");
        assert_eq!(request.bytes as usize, start + name.len() * 2 + 2);
        assert!(
            request.buffer.len() * size_of::<u64>() >= request.bytes as usize,
            "(request buffer): expected it to hold {} bytes | received: {}",
            request.bytes,
            request.buffer.len() * size_of::<u64>()
        );
        // SAFETY: `buffer` holds a `FILE_RENAME_INFO` that `rename_request`
        // wrote, at its alignment.
        let info = unsafe { &*request.buffer.as_ptr().cast::<FILE_RENAME_INFO>() };
        assert_eq!(info.FileNameLength as usize, name.len() * 2);
        // SAFETY: the union's two fields overlay the same bytes, and the
        // flag was written as one.
        assert_eq!(unsafe { info.Anonymous.ReplaceIfExists }, 1);
        let bytes: &[u8] = {
            // SAFETY: the buffer is `buffer.len() * 8` bytes long.
            unsafe {
                std::slice::from_raw_parts(
                    request.buffer.as_ptr().cast::<u8>(),
                    request.buffer.len() * 8,
                )
            }
        };
        let carried: Vec<u16> = bytes[start..start + name.len() * 2]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect();
        assert_eq!(carried, name, "(carried name): expected the target path");
    }

    #[test]
    fn a_relative_target_is_made_absolute_and_a_huge_one_is_refused() {
        let request = rename_request(Path::new("relative.msi")).unwrap();
        let start = offset_of!(FILE_RENAME_INFO, FileName);
        // SAFETY: as in the test above.
        let info = unsafe { &*request.buffer.as_ptr().cast::<FILE_RENAME_INFO>() };
        let current = std::env::current_dir().unwrap().join("relative.msi");
        assert_eq!(
            info.FileNameLength as usize,
            current.as_os_str().encode_wide().count() * 2,
            "(relative target): expected the absolute path of {}",
            current.display()
        );
        assert!(request.bytes as usize > start);

        let huge = PathBuf::from(format!(r"\\?\C:\{}", "a".repeat(PATH_UNITS_MAX)));
        let error = match rename_request(&huge) {
            Ok(_) => panic!("(huge target): expected an error | received: a request"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{error}");
        assert_eq!(
            error.to_string(),
            format!(
                "(rename target): expected at most {PATH_UNITS_MAX} UTF-16 units | received: {}",
                huge.as_os_str().len()
            )
        );
    }

    #[test]
    fn discard_closes_and_deletes_the_file() {
        let scratch = ScratchDirectory::new("partial-discard");
        let path = scratch.0.join("a.msi.part");
        let held = PartialDownload::create(&path).unwrap();
        held.file().write_all(b"bad").unwrap();
        held.discard();
        assert!(
            scratch.files().is_empty(),
            "(directory): expected it empty | received: {:?}",
            scratch.files()
        );
    }
}
