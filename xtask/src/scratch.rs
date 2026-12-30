//! A scratch directory that goes away with its owner.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// A fresh, empty scratch directory removed on drop.
pub struct ScratchDir(PathBuf);

impl ScratchDir {
    /// Creates `<temp>\syspilot-<purpose>-...`. `create_dir` (not
    /// `create_dir_all`) so a pre-existing directory, which someone else
    /// could have prepared, is an error.
    pub fn create(purpose: &str) -> Result<Self, String> {
        // The clock alone does not tell two calls in one process apart: on
        // Windows it can stand still between them. The count does.
        static CREATED: AtomicU32 = AtomicU32::new(0);
        let count = CREATED.fetch_add(1, Ordering::Relaxed);
        let nanos =
            SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
        let path = std::env::temp_dir()
            .join(format!("syspilot-{purpose}-{}-{nanos}-{count}", std::process::id()));
        fs::create_dir(&path)
            .map_err(|error| format!("({purpose}): cannot create {}: {error}", path.display()))?;
        Ok(Self(path))
    }

    /// The directory.
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_directories_differ_and_are_removed_with_their_contents() {
        let first = ScratchDir::create("scratch-test").unwrap();
        let second = ScratchDir::create("scratch-test").unwrap();
        assert_ne!(first.path(), second.path());
        fs::write(first.path().join("a.txt"), "a").unwrap();
        let path = first.path().to_path_buf();
        drop(first);
        assert!(!path.exists(), "(scratch): expected {} to be gone", path.display());
    }
}
