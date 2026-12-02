//! A folder in another user's profile, checked before this process reads or
//! writes a file in it.
//!
//! An elevated app that was started with an administrator's credentials runs as
//! that administrator, in the session of a standard user, and keeps that user's
//! preferences in that user's `AppData\Local`. The standard user owns the
//! folders on the way and can swap any of them for a junction at any moment: a
//! write by a process with more rights than they have would then land wherever
//! the junction points. So [`open_checked_folder`] walks the chain one folder
//! at a time, opens each without following a link, checks its owner and its
//! volume on the open handle, and keeps all of them open. The share mode of
//! [`open_real_directory`] lets nobody rename or delete a folder that is held,
//! or one that contains a held folder, so the path means what was checked for
//! as long as the [`CheckedFolder`] lives.
//!
//! The file itself is named by path inside the held folder, as the companion's
//! copy is (`launch.rs`): nothing along that path can change meanwhile. It is
//! read without following a link, and written the way
//! `preferences::save` writes, to a sibling that is created new and then
//! renamed over it. Neither step writes through a link or a hard link that
//! someone planted at the file's name.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use syspilot_proto::win::{
    ADMINISTRATORS_SID, LOCAL_SYSTEM_SID, OwnedHandle, SecurityDescriptor, create_dir_with,
    object_owner_sid,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
};

use crate::folder_checks::{open_real_directory, require_volume};

/// The most of a file this reads: the preferences are a few hundred bytes.
const MAX_READ_BYTES: u64 = 1 << 20;

/// Whether a folder owned by `owner` may be trusted in the profile of the user
/// `user`: the user's own, or one made by SYSTEM or the Administrators group,
/// which is how Windows makes some folders of a profile. Anyone else owning a
/// folder in the chain could have changed who may write in it.
pub fn owner_is_trusted(owner: &str, user: &str) -> bool {
    owner.eq_ignore_ascii_case(user) || owner == LOCAL_SYSTEM_SID || owner == ADMINISTRATORS_SID
}

/// Refuses the open directory `handle` unless [`owner_is_trusted`] says its
/// owner may be.
fn require_trusted_owner(
    handle: &OwnedHandle,
    user: &str,
    what: &str,
    path: &Path,
) -> io::Result<()> {
    let owner = object_owner_sid(handle)?;
    if owner_is_trusted(&owner, user) {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "({what} {}): expected owner {user}, SYSTEM or Administrators | received: owner {owner}",
                path.display()
            ),
        ))
    }
}

/// A folder whose whole path has been checked and is held open.
#[derive(Debug)]
pub struct CheckedFolder {
    path: PathBuf,
    /// Whether the last folder of the chain was there. A chain that stops at a
    /// missing last folder holds the ones before it.
    exists: bool,
    /// Every folder of the chain, from the profile folder down.
    _held: Vec<OwnedHandle>,
}

/// Walks `profile` and then each of the names in `below`, one inside the
/// other, and holds every folder open after checking that it is a real
/// directory (no link), on the volume with serial number `volume`, and owned
/// by someone [`owner_is_trusted`] names for the user `user_sid`.
///
/// Every folder must exist, except that the last may be missing: then the
/// result says so (its reads then find no file), or, with `create`, the last is
/// made first, owned by Administrators. The owner is named because the default
/// is the account that makes it, which the next walk would refuse. The access
/// list is inherited from the folder above, so the user keeps full control.
pub fn open_checked_folder(
    profile: &Path,
    below: &[&str],
    user_sid: &str,
    volume: u32,
    create: bool,
) -> io::Result<CheckedFolder> {
    let mut held = Vec::with_capacity(below.len() + 1);
    let mut path = profile.to_path_buf();
    let mut exists = true;
    let mut names = std::iter::once(None).chain(below.iter().copied().map(Some)).peekable();
    while let Some(name) = names.next() {
        if let Some(name) = name {
            path.push(name);
        }
        let is_last = names.peek().is_none();
        let what = if name.is_none() { "profile folder" } else { "folder in the profile" };
        let handle = match open_real_directory(&path, what, 0) {
            Err(error) if is_last && error.kind() == io::ErrorKind::NotFound => {
                if !create {
                    exists = false;
                    break;
                }
                make_administrators_folder(&path)?;
                open_real_directory(&path, what, 0)?
            }
            other => other?,
        };
        require_trusted_owner(&handle, user_sid, what, &path)?;
        require_volume(&handle, volume, what, &path)?;
        held.push(handle);
    }
    Ok(CheckedFolder { path, exists, _held: held })
}

/// Makes the folder `path`, which Administrators own. One that appeared
/// meanwhile is fine: the walk opens whatever is there and checks it.
fn make_administrators_folder(path: &Path) -> io::Result<()> {
    let descriptor = SecurityDescriptor::from_sddl("O:BA")?;
    match create_dir_with(path, &descriptor) {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => Err(error),
        _ => Ok(()),
    }
}

impl CheckedFolder {
    /// Whether the last folder of the chain was there.
    #[cfg(test)]
    pub fn exists(&self) -> bool {
        self.exists
    }

    /// The text of the file `name` in the folder, `None` when there is no
    /// such file. A link or a directory at that name is refused, and bytes
    /// that aren't UTF-8 read as U+FFFD, so a damaged file still reads (as
    /// damaged) instead of failing the walk.
    pub fn read(&self, name: &str) -> io::Result<Option<String>> {
        if !self.exists {
            return Ok(None);
        }
        let path = self.path.join(name);
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&path)
        {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            other => other?,
        };
        let attributes = file.metadata()?.file_attributes();
        if attributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "(file {}): expected a plain file | received: a link or a directory",
                    path.display()
                ),
            ));
        }
        let mut bytes = Vec::new();
        file.take(MAX_READ_BYTES).read_to_end(&mut bytes)?;
        Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
    }

    /// Replaces the file `name` with `text`: writes `sibling`, a new file next
    /// to it, and renames that over `name`. A leftover at the sibling's name,
    /// a link or a hard link someone made, is removed as what it is first, and
    /// the sibling is then made new and not followed, so nothing but the
    /// sibling is written. The sibling is removed when the replace fails.
    pub fn replace(&self, name: &str, sibling: &str, text: &str) -> io::Result<()> {
        if !self.exists {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "(folder {}): expected it to exist | received: missing",
                    self.path.display()
                ),
            ));
        }
        let (target, sibling) = (self.path.join(name), self.path.join(sibling));
        match fs::remove_file(&sibling) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        let written = write_new(&sibling, text).and_then(|()| fs::rename(&sibling, &target));
        if written.is_err() {
            // Nothing to do if it can't be removed either.
            let _ = fs::remove_file(&sibling);
        }
        written
    }
}

/// Makes the file `path`, which must not exist, and writes `text` to it.
fn write_new(path: &Path, text: &str) -> io::Result<()> {
    let mut file: File = OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    file.write_all(text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scratch::{
        ProfileScratch, can_make_administrator_owned_folders, make_hard_link, make_junction,
        own_sid,
    };

    /// A SID that is neither the account running the tests nor SYSTEM or
    /// Administrators.
    const STRANGER_SID: &str = "S-1-5-21-1111111111-2222222222-3333333333-1001";

    #[test]
    fn the_signed_in_user_system_and_administrators_may_own_a_folder() {
        let user = STRANGER_SID;
        assert!(owner_is_trusted(user, user), "(the user)");
        assert!(owner_is_trusted(&user.to_ascii_lowercase(), user), "(the user, other case)");
        assert!(owner_is_trusted(LOCAL_SYSTEM_SID, user), "(SYSTEM)");
        assert!(owner_is_trusted(ADMINISTRATORS_SID, user), "(Administrators)");
    }

    #[test]
    fn another_user_or_a_group_may_not_own_a_folder() {
        let user = STRANGER_SID;
        for owner in [
            "S-1-5-21-1111111111-2222222222-3333333333-1002",
            "S-1-5-32-545",
            "S-1-1-0",
            "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464",
            "",
        ] {
            assert!(
                !owner_is_trusted(owner, user),
                "(owner {owner:?}): expected it refused for the user {user}"
            );
        }
    }

    #[test]
    fn a_chain_of_folders_the_user_owns_is_opened_and_read() {
        let profile = ProfileScratch::new("opened");
        fs::create_dir(profile.instance()).unwrap();
        fs::write(profile.instance().join("app.toml"), "theme = \"dark\"\n").unwrap();

        let folder = profile.open(&own_sid(), false).unwrap();
        assert!(folder.exists(), "(instance folder): expected it found");
        assert_eq!(folder.read("app.toml").unwrap().as_deref(), Some("theme = \"dark\"\n"));
        assert_eq!(folder.read("missing.toml").unwrap(), None, "(missing file)");
    }

    #[test]
    fn a_missing_last_folder_is_reported_and_made_only_when_asked() {
        let profile = ProfileScratch::new("last-missing");
        let folder = profile.open(&own_sid(), false).unwrap();
        assert!(!folder.exists(), "(missing instance folder): expected exists() == false");
        assert_eq!(folder.read("app.toml").unwrap(), None);
        assert!(!profile.instance().exists(), "(without create): expected no folder made");

        if !can_make_administrator_owned_folders() {
            return;
        }
        let made = profile.open(&own_sid(), true).unwrap();
        assert!(made.exists() && profile.instance().is_dir(), "(with create): expected it made");
        // The next walk, by a process with no say in who owns what, accepts it.
        drop(made);
        assert!(profile.open(&own_sid(), false).unwrap().exists());
    }

    #[test]
    fn a_missing_folder_before_the_last_is_an_error() {
        let profile = ProfileScratch::new("middle-missing");
        fs::remove_dir(profile.local()).unwrap();
        let refused = profile.open(&own_sid(), true).unwrap_err();
        assert_eq!(
            refused.kind(),
            io::ErrorKind::NotFound,
            "(missing AppData\\Local): expected NotFound | received: {refused}"
        );
        assert!(!profile.local().exists(), "(missing AppData\\Local): expected nothing made");
    }

    /// The standard user points a folder of the chain at another folder: one
    /// that an administrator owns, or one that is theirs to swap again. The
    /// walk followed it. The other tree here is owned as the chain is, so only
    /// the link check can refuse it.
    #[test]
    fn a_junction_in_the_chain_is_refused_wherever_it_is() {
        for name in ["instance", "local", "appdata"] {
            let profile = ProfileScratch::new(&format!("junction-{name}"));
            let elsewhere = profile.beside().join("elsewhere");
            let other_appdata = elsewhere.join("AppData");
            let other_local = other_appdata.join("Local");
            for folder in [&elsewhere, &other_appdata, &other_local] {
                profile.make_owned(folder);
            }
            profile.make_owned(&other_local.join("SysPilot-Test.ui"));
            let (link, target) = match name {
                "instance" => (profile.instance(), other_local.join("SysPilot-Test.ui")),
                "local" => (profile.local(), other_local),
                _ => (profile.root.join("AppData"), other_appdata),
            };
            if name != "instance" {
                // Only empty scratch folders are in the way.
                fs::remove_dir_all(&link).unwrap();
            }
            make_junction(&link, &target);

            let refused = profile.open(&own_sid(), true).unwrap_err();
            assert_eq!(
                refused.kind(),
                io::ErrorKind::PermissionDenied,
                "(junction at {name}): expected PermissionDenied | received: {refused}"
            );
            assert!(
                refused.to_string().contains("expected a directory | received: a link"),
                "(junction at {name}): expected the link rule | received: {refused}"
            );
        }
    }

    #[test]
    fn a_folder_another_user_owns_is_refused() {
        let profile = ProfileScratch::new("foreign");
        fs::create_dir(profile.instance()).unwrap();
        // The folders belong to the account running the tests; the signed-in
        // user is someone else.
        let refused = profile.open(STRANGER_SID, false).unwrap_err();
        assert_eq!(
            refused.kind(),
            io::ErrorKind::PermissionDenied,
            "(folders owned by another account): expected PermissionDenied | received: {refused}"
        );
        assert!(
            refused
                .to_string()
                .contains(&format!("expected owner {STRANGER_SID}, SYSTEM or Administrators")),
            "(folders owned by another account): expected the owner rule | received: {refused}"
        );
    }

    #[test]
    fn a_folder_that_is_a_file_is_refused() {
        let profile = ProfileScratch::new("file");
        fs::write(profile.instance(), "not a folder").unwrap();
        let refused = profile.open(&own_sid(), false).unwrap_err();
        assert!(
            refused.to_string().contains("expected a directory | received: a file"),
            "(a file where the folder should be): expected the directory rule | received: {refused}"
        );
    }

    #[test]
    fn folders_on_another_volume_than_the_windows_directory_are_refused() {
        let profile = ProfileScratch::new("volume");
        fs::create_dir(profile.instance()).unwrap();
        let refused = open_checked_folder(
            &profile.root,
            &["AppData", "Local", "SysPilot-Test.ui"],
            &own_sid(),
            profile.volume ^ 1,
            false,
        )
        .unwrap_err();
        assert!(
            refused.to_string().contains("expected the volume of the Windows directory"),
            "(other volume): expected the volume rule | received: {refused}"
        );
    }

    #[test]
    fn a_held_chain_cannot_be_renamed_and_a_released_one_can() {
        let profile = ProfileScratch::new("held");
        fs::create_dir(profile.instance()).unwrap();
        let folder = profile.open(&own_sid(), false).unwrap();

        let moved = profile.beside().join("moved");
        let sharing_violation = Some(32);
        for (label, path) in [("profile", profile.root.clone()), ("instance", profile.instance())] {
            let outcome = fs::rename(&path, &moved);
            assert_eq!(
                outcome.as_ref().err().and_then(io::Error::raw_os_error),
                sharing_violation,
                "({label} folder while held): expected os error 32 | received: {outcome:?}"
            );
        }
        drop(folder);
        fs::rename(&profile.root, &moved).unwrap_or_else(|error| {
            panic!("(profile folder once released): expected it can be renamed | received: {error}")
        });
        fs::rename(&moved, &profile.root).unwrap();
    }

    #[test]
    fn a_file_that_is_a_junction_is_not_read() {
        let profile = ProfileScratch::new("read-junction");
        fs::create_dir(profile.instance()).unwrap();
        let target = profile.beside().join("secret");
        profile.make_owned(&target);
        fs::write(target.join("app.toml"), "theme = \"dark\"\n").unwrap();
        make_junction(&profile.instance().join("app.toml"), &target);

        let folder = profile.open(&own_sid(), false).unwrap();
        let refused = folder.read("app.toml").unwrap_err();
        assert_eq!(
            refused.kind(),
            io::ErrorKind::PermissionDenied,
            "(app.toml as a junction): expected PermissionDenied | received: {refused}"
        );
    }

    #[test]
    fn a_replace_writes_the_file_and_leaves_no_sibling() {
        let profile = ProfileScratch::new("replace");
        fs::create_dir(profile.instance()).unwrap();
        let folder = profile.open(&own_sid(), false).unwrap();
        folder.replace("app.toml", "app.1.tmp", "first\n").unwrap();
        folder.replace("app.toml", "app.1.tmp", "second\n").unwrap();

        assert_eq!(folder.read("app.toml").unwrap().as_deref(), Some("second\n"));
        let mut names: Vec<_> = fs::read_dir(profile.instance())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["app.toml"], "(files in the instance folder): expected only app.toml");
    }

    /// The standard user makes the sibling's name a hard link to a file the
    /// elevated app can write and they can't. A write through the name
    /// changed that file.
    #[test]
    fn a_replace_does_not_write_through_a_hard_link_at_the_siblings_name() {
        let profile = ProfileScratch::new("hard-link");
        fs::create_dir(profile.instance()).unwrap();
        let victim = profile.beside().join("victim.txt");
        fs::write(&victim, "untouched").unwrap();
        make_hard_link(&profile.instance().join("app.1.tmp"), &victim);

        let folder = profile.open(&own_sid(), false).unwrap();
        folder.replace("app.toml", "app.1.tmp", "theme = \"dark\"\n").unwrap();

        assert_eq!(fs::read_to_string(&victim).unwrap(), "untouched", "(hard-linked file)");
        assert_eq!(folder.read("app.toml").unwrap().as_deref(), Some("theme = \"dark\"\n"));
    }

    #[test]
    fn a_replace_that_cannot_write_its_sibling_fails_and_keeps_the_old_file() {
        let profile = ProfileScratch::new("blocked");
        fs::create_dir(profile.instance()).unwrap();
        let folder = profile.open(&own_sid(), false).unwrap();
        folder.replace("app.toml", "app.1.tmp", "old\n").unwrap();
        // A folder with something in it can't be removed to make way.
        let blocker = profile.instance().join("app.1.tmp");
        fs::create_dir(&blocker).unwrap();
        fs::write(blocker.join("inside"), "x").unwrap();

        let refused = folder.replace("app.toml", "app.1.tmp", "new\n");
        assert!(refused.is_err(), "(sibling blocked): expected an error | received: {refused:?}");
        assert_eq!(folder.read("app.toml").unwrap().as_deref(), Some("old\n"));
    }

    #[test]
    fn a_replace_in_a_folder_that_is_not_there_is_refused() {
        let profile = ProfileScratch::new("replace-missing");
        let folder = profile.open(&own_sid(), false).unwrap();
        let refused = folder.replace("app.toml", "app.1.tmp", "x").unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::NotFound, "(missing folder): {refused}");
    }

    #[test]
    fn a_file_bigger_than_the_limit_reads_up_to_the_limit() {
        let profile = ProfileScratch::new("big");
        fs::create_dir(profile.instance()).unwrap();
        let big = vec![b'a'; MAX_READ_BYTES as usize + 10];
        fs::write(profile.instance().join("app.toml"), &big).unwrap();
        let folder = profile.open(&own_sid(), false).unwrap();
        let read = folder.read("app.toml").unwrap().unwrap();
        assert_eq!(read.len() as u64, MAX_READ_BYTES, "(read length)");
    }
}
