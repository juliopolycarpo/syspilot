//! A scratch directory for the tests that write files.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use syspilot_proto::win::{
    SecurityDescriptor, create_dir_with, current_process_token, token_user_sid,
};

use crate::folder_checks::{open_real_directory, volume_serial};
use crate::user_folder::{CheckedFolder, open_checked_folder};

/// A directory under the system temp directory that a test owns: made empty
/// by [`ScratchDirectory::new`] and removed on drop, also when the test
/// fails.
///
/// It is strict about both ends. A leftover from an earlier run that can't
/// be cleared, and a directory that can't be removed afterwards, fail the
/// test with the path, since a test that leaves files behind is a defect of
/// its own (see AGENTS.md, "Tests that touch the system").
#[derive(Debug)]
pub struct ScratchDirectory(PathBuf);

/// `remove_dir_all`, where a directory that isn't there is not an error.
fn remove_if_present(path: &Path) -> io::Result<()> {
    match std::fs::remove_dir_all(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

impl ScratchDirectory {
    /// A new, empty directory named for `name` and this process, so that
    /// tests running side by side in one binary don't share one.
    pub fn new(name: &str) -> Self {
        let path = std::env::temp_dir()
            .join(format!("SysPilot-Test.ui-scratch-{name}-{}", std::process::id()));
        if let Err(error) = remove_if_present(&path) {
            panic!(
                "(scratch directory {}): expected a leftover to be removable | received: {error}",
                path.display()
            );
        }
        if let Err(error) = std::fs::create_dir_all(&path) {
            panic!(
                "(scratch directory {}): expected it to be created | received: {error}",
                path.display()
            );
        }
        Self(path)
    }

    /// The directory.
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchDirectory {
    fn drop(&mut self) {
        let removed = remove_if_present(&self.0);
        // A panic while one is already unwinding aborts the process, which
        // would hide the failure that started it.
        if let Err(error) = removed
            && !std::thread::panicking()
        {
            panic!(
                "(scratch directory {}): expected it to be removed | received: {error}",
                self.0.display()
            );
        }
    }
}

/// The SID of the account running the tests.
pub fn own_sid() -> String {
    let token = current_process_token().unwrap();
    token_user_sid(&token).expect("(own SID): expected the token's user")
}

/// A junction named `link` to `target`: a standard user can make one.
pub fn make_junction(link: &Path, target: &Path) {
    let made = Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output()
        .unwrap_or_else(|error| panic!("(mklink): expected it to run | received: {error}"));
    assert!(made.status.success(), "(mklink /J): expected a junction | received: {made:?}");
}

/// Turns the empty folder `directory` into a junction to `target`, as a
/// standard user can after another process has checked and opened it: a
/// second handle with write access takes `FSCTL_SET_REPARSE_POINT`. `mklink`
/// can't do it, as it makes a new folder.
pub fn set_mount_point(directory: &Path, target: &Path) {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::IO::DeviceIoControl;

    const FSCTL_SET_REPARSE_POINT: u32 = 0x0009_00A4;
    const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
    const BACKUP_SEMANTICS_AND_OPEN_REPARSE_POINT: u32 = 0x0200_0000 | 0x0020_0000;

    let handle = std::fs::OpenOptions::new()
        .write(true)
        .share_mode(7)
        .custom_flags(BACKUP_SEMANTICS_AND_OPEN_REPARSE_POINT)
        .open(directory)
        .unwrap_or_else(|error| {
            panic!(
                "(folder {}): expected a second handle with write access | received: {error}",
                directory.display()
            )
        });
    let substitute: Vec<u16> =
        format!(r"\??\{}", target.display()).encode_utf16().chain([0]).collect();
    let substitute_bytes = (substitute.len() - 1) * 2;
    // The mount point buffer: the tag, the length of what follows, then the
    // offsets and lengths of the two names (the print name is empty) and the
    // names with their terminators.
    let mut buffer = Vec::new();
    buffer.extend(IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
    buffer.extend(((8 + substitute_bytes + 2 + 2) as u16).to_le_bytes());
    buffer.extend(0u16.to_le_bytes());
    buffer.extend(0u16.to_le_bytes());
    buffer.extend((substitute_bytes as u16).to_le_bytes());
    buffer.extend(((substitute_bytes + 2) as u16).to_le_bytes());
    buffer.extend(0u16.to_le_bytes());
    buffer.extend(substitute.iter().flat_map(|unit| unit.to_le_bytes()));
    buffer.extend(0u16.to_le_bytes());

    let mut returned = 0u32;
    // SAFETY: `handle` is open with write access; `buffer` is a live buffer
    // of the length passed; there is no output buffer, and `returned` is a
    // live local; there is no OVERLAPPED, as the handle is synchronous.
    let set = unsafe {
        DeviceIoControl(
            handle.as_raw_handle(),
            FSCTL_SET_REPARSE_POINT,
            buffer.as_ptr().cast(),
            buffer.len() as u32,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    assert!(
        set != 0,
        "(FSCTL_SET_REPARSE_POINT on {}): expected a mount point | received: {}",
        directory.display(),
        io::Error::last_os_error()
    );
}

/// A hard link named `link` to the file `target`: a standard user can make
/// one to a file they can write.
pub fn make_hard_link(link: &Path, target: &Path) {
    let made = Command::new("cmd")
        .args(["/c", "mklink", "/H"])
        .arg(link)
        .arg(target)
        .output()
        .unwrap_or_else(|error| panic!("(mklink): expected it to run | received: {error}"));
    assert!(made.status.success(), "(mklink /H): expected a hard link | received: {made:?}");
}

/// Whether this run can make folders that Administrators own: an elevated
/// process can, and any other is refused (error 1307). It tries, in a folder
/// that is removed again, because the token's elevation flag says too little: a
/// token that `runas /trustlevel` restricted still reports it. A test that
/// makes one asserts the outcome for each case, so that a run without
/// elevation checks the refusal instead of passing without checking anything.
pub fn can_make_administrator_owned_folders() -> bool {
    let probe = std::env::temp_dir()
        .join(format!("SysPilot-Test.ui-scratch-owner-probe-{}", std::process::id()));
    let made = SecurityDescriptor::from_sddl("O:BA")
        .and_then(|descriptor| create_dir_with(&probe, &descriptor))
        .is_ok();
    if made {
        // A probe that can't be removed would be named in the next run's
        // failure, which is what a leftover should do.
        let _ = std::fs::remove_dir(&probe);
    }
    made
}

/// A scratch directory that stands for a user's profile folder
/// (`C:\Users\alice`): its `AppData\Local` is made, and every folder in it is
/// owned by the account running the tests, whatever the default owner of a
/// new folder is on this machine.
pub struct ProfileScratch {
    /// The stand-in for `C:\Users\alice`.
    pub root: PathBuf,
    /// The serial number of the volume it is on, which stands in for the
    /// Windows volume: `%TEMP%` need not be on it.
    pub volume: u32,
    _directory: ScratchDirectory,
}

impl ProfileScratch {
    /// The instance folder name the preferences tests use.
    pub const INSTANCE: &'static str = "SysPilot-Test.ui";

    pub fn new(name: &str) -> Self {
        let directory = ScratchDirectory::new(&format!("profile-{name}"));
        let root = directory.path().join("alice");
        let volume =
            volume_serial(&open_real_directory(directory.path(), "scratch directory", 0).unwrap())
                .unwrap();
        let scratch = Self { root, volume, _directory: directory };
        scratch.make_owned(&scratch.root);
        scratch.make_owned(&scratch.root.join("AppData"));
        scratch.make_owned(&scratch.local());
        scratch
    }

    /// The folder the scratch directory is in, where a test can put what the
    /// chain must not lead to.
    pub fn beside(&self) -> &Path {
        self.root.parent().unwrap_or(&self.root)
    }

    /// Makes `path`, owned by the account running the tests.
    pub fn make_owned(&self, path: &Path) {
        let descriptor = SecurityDescriptor::from_sddl(&format!("O:{}", own_sid())).unwrap();
        let made = create_dir_with(path, &descriptor);
        assert!(made.is_ok(), "(folder {}): expected it made | received: {made:?}", path.display());
    }

    /// `AppData\Local` of the stand-in profile.
    pub fn local(&self) -> PathBuf {
        self.root.join("AppData").join("Local")
    }

    /// The preferences folder of [`Self::INSTANCE`], which is not made.
    pub fn instance(&self) -> PathBuf {
        self.local().join(Self::INSTANCE)
    }

    /// The walk as the preferences make it, for the user `user_sid`.
    pub fn open(&self, user_sid: &str, create: bool) -> io::Result<CheckedFolder> {
        open_checked_folder(
            &self.root,
            &["AppData", "Local", Self::INSTANCE],
            user_sid,
            self.volume,
            create,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_scratch_directory_starts_empty_even_after_an_earlier_run_left_files() {
        let first = ScratchDirectory::new("restart");
        std::fs::write(first.path().join("leftover.txt"), b"x").unwrap();
        let path = first.path().to_path_buf();
        // What a killed test leaves: the directory stays, `Drop` never ran.
        let _ = std::mem::ManuallyDrop::new(first);

        let second = ScratchDirectory::new("restart");
        assert_eq!(second.path(), path, "(scratch path): expected the same name for the same run");
        let entries = std::fs::read_dir(second.path()).unwrap().count();
        assert_eq!(entries, 0, "(scratch contents): expected empty | received: {entries} entries");
    }

    #[test]
    fn a_scratch_directory_is_removed_when_the_test_is_done_with_it() {
        let path = {
            let scratch = ScratchDirectory::new("removed");
            std::fs::write(scratch.path().join("file.txt"), b"x").unwrap();
            scratch.path().to_path_buf()
        };
        assert!(!path.exists(), "(scratch directory): expected it removed | received: {path:?}");
    }

    #[test]
    fn a_scratch_directory_that_cannot_be_removed_fails_the_test_with_its_path() {
        let outcome = std::panic::catch_unwind(|| {
            use std::os::windows::fs::OpenOptionsExt;
            let scratch = ScratchDirectory::new("stuck");
            // A file held open without sharing keeps Windows from removing
            // the directory it is in. It is closed again as the panic
            // unwinds, after the scratch directory has failed to go.
            let _held = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .share_mode(0)
                .open(scratch.path().join("held.txt"))
                .unwrap();
            drop(scratch);
        });
        let message = match outcome {
            Err(payload) => payload
                .downcast_ref::<String>()
                .cloned()
                .unwrap_or_else(|| "(not a string)".to_owned()),
            Ok(()) => String::new(),
        };
        assert!(
            message.contains("expected it to be removed") && message.contains("stuck"),
            "(failure of a scratch directory that can't be removed): expected the path and the \
             cause | received: {message:?}"
        );
        // The file is closed now: clear what the test above left.
        let _ = ScratchDirectory::new("stuck");
    }
}
