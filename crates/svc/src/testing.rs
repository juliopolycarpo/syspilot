//! Helpers the unit tests of several modules share: a scratch directory that
//! goes when the test ends, and a junction for the tests of what the service
//! does when it meets a link.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use syspilot_proto::power::{BALANCED_PLAN, PowerChange};
use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
use windows_sys::Win32::System::Threading::WaitForSingleObject;

use crate::events::{Event, EventQueue};
use crate::privilege::is_process_elevated;

/// Fails a test that needs `what` when it doesn't run elevated, saying so:
/// what Windows answers without the rights differs and explains nothing.
#[track_caller]
pub fn require_elevation(what: &str) {
    assert!(
        is_process_elevated(),
        "(test environment): expected an elevated terminal, which {what} requires | received: a standard user"
    );
}

/// How long the tests that wait for an event give it to arrive.
pub const EVENT_PATIENCE: Duration = Duration::from_secs(10);

/// Takes events off `queue` until `pick` returns something for one, and
/// returns that. Events `pick` turns down are dropped. Gives `None` when no
/// event arrives for `patience`.
pub fn wait_for_event<T>(
    queue: &EventQueue,
    patience: Duration,
    mut pick: impl FnMut(Event) -> Option<T>,
) -> Option<T> {
    let milliseconds = u32::try_from(patience.as_millis()).unwrap_or(u32::MAX);
    loop {
        if let Some(event) = queue.pop() {
            if let Some(picked) = pick(event) {
                return Some(picked);
            }
            continue;
        }
        // SAFETY: the handle is valid for the lifetime of `queue`.
        if unsafe { WaitForSingleObject(queue.signal(), milliseconds) } != WAIT_OBJECT_0 {
            return None;
        }
    }
}

/// The GUID of Windows' Power saver plan.
pub const SAVER_PLAN: &str = "a1841308-3541-4fab-bc81-f71556f20b4a";

/// The change that has the machine on Balanced when plugged in and on Power
/// saver when on battery.
pub fn balanced_when_plugged_in_saver_on_battery() -> PowerChange {
    PowerChange::Plans { plugged_in: Some(BALANCED_PLAN.into()), battery: Some(SAVER_PLAN.into()) }
}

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
    fn waiting_for_an_event_skips_the_ones_turned_down() {
        let queue = EventQueue::new().unwrap();
        queue.push(Event::Resume);
        queue.push(Event::RegistryChanged(7));
        let picked = wait_for_event(&queue, EVENT_PATIENCE, |event| match event {
            Event::RegistryChanged(id) => Some(id),
            _ => None,
        });
        assert_eq!(picked, Some(7), "(event after a resume): expected the registry change's id");
    }

    #[test]
    fn waiting_for_an_event_gives_none_when_nothing_arrives() {
        let queue = EventQueue::new().unwrap();
        queue.push(Event::Resume);
        let picked = wait_for_event(&queue, Duration::from_millis(50), |event| match event {
            Event::RegistryChanged(id) => Some(id),
            _ => None,
        });
        assert_eq!(picked, None, "(only a resume queued): expected none after the wait");
    }

    #[test]
    fn the_plan_change_names_balanced_for_ac_and_saver_for_battery() {
        assert_eq!(
            balanced_when_plugged_in_saver_on_battery(),
            PowerChange::Plans {
                plugged_in: Some(BALANCED_PLAN.into()),
                battery: Some("a1841308-3541-4fab-bc81-f71556f20b4a".into()),
            },
            "(plan change): expected Balanced plugged in and Power saver on battery"
        );
    }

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
