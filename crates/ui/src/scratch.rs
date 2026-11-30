//! A scratch directory for the tests that write files.

use std::io;
use std::path::{Path, PathBuf};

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
