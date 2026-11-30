//! Helpers the unit tests of several modules share: a scratch directory that
//! goes when the test ends, and a junction for the tests of what the service
//! does when it meets a link.

use std::fs;
use std::path::{Path, PathBuf};

/// A unique directory under the system temp directory, removed on drop, also
/// when the test fails.
pub struct TempDir(PathBuf);

impl TempDir {
    /// The directory of `area` and `tag` for this process, not created: what
    /// an earlier run left there is removed. Use it when the test creates the
    /// directory itself or needs it missing.
    pub fn new(area: &str, tag: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("SysPilot-Test-{area}-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        Self(path)
    }

    /// Like [`TempDir::new`], with the directory created and empty.
    pub fn created(area: &str, tag: &str) -> Self {
        let directory = Self::new(area, tag);
        fs::create_dir_all(&directory.0).unwrap_or_else(|error| {
            panic!(
                "(scratch directory): expected {} created | received: {error}",
                directory.0.display()
            )
        });
        directory
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Makes `link` a junction to the directory `target`. Remove the junction
/// itself with [`fs::remove_dir`], which leaves `target` alone.
pub fn make_junction(link: &Path, target: &Path) {
    let linked = std::process::Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output()
        .unwrap_or_else(|error| panic!("(mklink): expected it to run | received: {error}"));
    assert!(linked.status.success(), "(mklink /J): expected a junction | received: {linked:?}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_directory_is_not_created_and_a_created_one_is_empty() {
        let new = TempDir::new("testing", "new");
        assert!(!new.path().exists(), "(new): expected {} missing", new.path().display());
        let created = TempDir::created("testing", "created");
        assert_eq!(
            fs::read_dir(created.path()).unwrap().count(),
            0,
            "(created): expected an empty directory"
        );
    }

    #[test]
    fn a_directory_is_removed_with_its_contents_when_dropped() {
        let directory = TempDir::created("testing", "dropped");
        let path = directory.path().to_owned();
        fs::write(path.join("file.txt"), "x").unwrap();
        drop(directory);
        assert!(
            !path.exists(),
            "(dropped): expected {} removed | received: still there",
            path.display()
        );
    }

    #[test]
    fn what_an_earlier_run_left_is_removed_by_new() {
        let first = TempDir::created("testing", "leftover");
        let path = first.path().to_owned();
        fs::write(path.join("old.txt"), "x").unwrap();
        // Another guard for the same name, as the next run of a killed test.
        let second = TempDir::new("testing", "leftover");
        assert!(!second.path().join("old.txt").exists(), "(leftover file): expected it removed");
    }

    #[test]
    fn a_junction_reaches_its_target_and_removing_it_keeps_the_target() {
        let directory = TempDir::created("testing", "junction");
        let target = directory.path().join("target");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("inside.txt"), "x").unwrap();
        let link = directory.path().join("link");
        make_junction(&link, &target);
        assert!(link.join("inside.txt").is_file(), "(through the junction): expected the file");
        fs::remove_dir(&link).unwrap();
        assert!(
            target.join("inside.txt").is_file(),
            "(after removing the junction): expected the file kept"
        );
    }
}
