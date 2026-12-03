//! A scratch directory for the updater's tests.

use std::fs;
use std::path::PathBuf;

/// A directory under the system temp directory, removed on drop.
pub struct ScratchDirectory(pub PathBuf);

impl ScratchDirectory {
    pub fn new(name: &str) -> Self {
        let path = std::env::temp_dir()
            .join(format!("SysPilot-Test.update-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    /// The names of the files in it, sorted.
    pub fn files(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(&self.0)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }
}

impl Drop for ScratchDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
