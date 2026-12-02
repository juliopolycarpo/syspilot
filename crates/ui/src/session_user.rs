//! The user signed in to the app's Windows session, and where that user's
//! profile is.
//!
//! The app is elevated when the user is a standard user: Windows asks for an
//! administrator's credentials and starts the app as that administrator, in the
//! standard user's session. Whose preferences the app keeps depends on who is
//! signed in to the session, not on whose token the process has (decision 70).
//!
//! [`SessionUser`] is the question, [`WindowsSession`] the answer from the
//! system, and `FakeSessionUser` (tests) a scripted one.

use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use std::slice;

use syspilot_proto::win::{account_sid, from_wide, machine_text_unexpanded, windows_directory};
use windows_sys::Win32::System::RemoteDesktop::{
    WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION, WTS_INFO_CLASS, WTSDomainName, WTSFreeMemory,
    WTSQuerySessionInformationW, WTSUserName,
};
use windows_sys::core::PWSTR;

/// Where Windows lists the profiles: one subkey per user, named by SID, whose
/// `ProfileImagePath` is the profile folder. Only administrators can write it.
const PROFILE_LIST: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList";

/// What the app needs to know about the session it runs in.
pub trait SessionUser {
    /// The string SID of the user signed in to this session; `None` when
    /// nobody is, or the name can't be resolved.
    fn signed_in_sid(&self) -> Option<String>;

    /// The profile folder (`C:\Users\name`) of the user with `sid`; `None`
    /// when Windows lists none that can be trusted as a plain path.
    fn profile_directory(&self, sid: &str) -> Option<PathBuf>;
}

/// The answers of the system.
#[derive(Debug, Clone, Copy)]
pub struct WindowsSession;

impl SessionUser for WindowsSession {
    /// The session's user name and domain are what Windows reports for the
    /// session the process runs in (`WTSQuerySessionInformationW` with
    /// `WTS_CURRENT_SESSION`, which needs no privilege); the SID is that
    /// account's, resolved by `LookupAccountNameW`.
    fn signed_in_sid(&self) -> Option<String> {
        let account =
            qualified_account(&session_text(WTSDomainName)?, &session_text(WTSUserName)?)?;
        account_sid(&account).ok()
    }

    fn profile_directory(&self, sid: &str) -> Option<PathBuf> {
        if !is_account_sid(sid) {
            return None;
        }
        let text = machine_text_unexpanded(&format!(r"{PROFILE_LIST}\{sid}"), "ProfileImagePath")?;
        profile_path(&text, &windows_directory().ok()?)
    }
}

/// A buffer from `WTSQuerySessionInformationW`, freed with `WTSFreeMemory`.
struct WtsText(PWSTR);

impl Drop for WtsText {
    fn drop(&mut self) {
        // SAFETY: the pointer came from a successful
        // `WTSQuerySessionInformationW` and nothing else frees it.
        unsafe { WTSFreeMemory(self.0.cast()) };
    }
}

/// One text item of the current session (`WTSUserName`, `WTSDomainName`).
fn session_text(class: WTS_INFO_CLASS) -> Option<String> {
    let mut buffer: PWSTR = null_mut();
    let mut bytes = 0u32;
    // SAFETY: both out-pointers are valid. The current server and the current
    // session are asked about, which needs no permission.
    let queried = unsafe {
        WTSQuerySessionInformationW(
            WTS_CURRENT_SERVER_HANDLE,
            WTS_CURRENT_SESSION,
            class,
            &mut buffer,
            &mut bytes,
        )
    };
    if queried == 0 || buffer.is_null() {
        return None;
    }
    let owned = WtsText(buffer);
    // SAFETY: on success the buffer holds `bytes` bytes of UTF-16 text and
    // stays allocated until `owned` drops.
    let units = unsafe { slice::from_raw_parts(owned.0, bytes as usize / 2) };
    Some(from_wide(units))
}

/// The `DOMAIN\user` form `LookupAccountNameW` takes, from the session's two
/// strings. A session with no user (the strings are empty) gives `None`; one
/// with no domain gives the bare name, which the local machine resolves.
fn qualified_account(domain: &str, user: &str) -> Option<String> {
    if user.is_empty() {
        None
    } else if domain.is_empty() {
        Some(user.to_owned())
    } else {
        Some(format!(r"{domain}\{user}"))
    }
}

/// Whether `sid` is the SID of a person's account, in the forms Windows gives
/// local, domain and Microsoft Entra accounts (`S-1-5-21-...`, `S-1-12-1-...`),
/// and nothing else. It goes into a registry path, so only digits and hyphens
/// may follow the prefix.
fn is_account_sid(sid: &str) -> bool {
    ["S-1-5-21-", "S-1-12-1-"].iter().any(|prefix| {
        sid.strip_prefix(prefix).is_some_and(|rest| {
            !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_digit() || byte == b'-')
        })
    })
}

/// The profile folder in a `ProfileImagePath` value, read unexpanded, for a
/// machine whose Windows directory is `windows`.
///
/// Windows stores `%SystemDrive%\Users\name` or a plain path. `%SystemDrive%`
/// is expanded here with the drive of the Windows directory, which the kernel
/// names, and not with the environment, which the signed-in user sets. What
/// is left must be a plain `X:\...` path with no `.` or `..` part: a UNC share,
/// a `\\?\` path, another variable or a relative path gives `None`.
fn profile_path(stored: &str, windows: &Path) -> Option<PathBuf> {
    let drive = windows.to_str()?.get(..2).filter(|drive| is_drive(drive))?;
    let mut text = stored.to_owned();
    const VARIABLE: &str = "%SystemDrive%";
    while let Some(at) = text.to_ascii_lowercase().find(&VARIABLE.to_ascii_lowercase()) {
        text.replace_range(at..at + VARIABLE.len(), drive);
    }
    let rest = text.get(2..)?.strip_prefix('\\')?;
    let plain = is_drive(text.get(..2)?)
        && !rest.is_empty()
        && !text.contains('%')
        && rest.split('\\').all(|part| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && !part.contains([':', '/', '?', '*', '<', '>', '"', '|'])
        });
    plain.then(|| PathBuf::from(text))
}

/// Whether `text` is a drive letter and a colon.
fn is_drive(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// A scripted session for the tests: the signed-in user, and the profile
/// folders Windows lists.
#[cfg(test)]
#[derive(Debug, Clone, Default)]
pub struct FakeSessionUser {
    /// The SID `signed_in_sid` answers.
    pub signed_in: Option<String>,
    /// The profile folder of each SID.
    pub profiles: std::collections::BTreeMap<String, PathBuf>,
}

#[cfg(test)]
impl SessionUser for FakeSessionUser {
    fn signed_in_sid(&self) -> Option<String> {
        self.signed_in.clone()
    }

    fn profile_directory(&self, sid: &str) -> Option<PathBuf> {
        self.profiles.get(sid).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_session_account_is_domain_and_user_or_the_bare_name() {
        assert_eq!(qualified_account("PC", "alice").as_deref(), Some(r"PC\alice"));
        assert_eq!(qualified_account("", "alice").as_deref(), Some("alice"));
        assert_eq!(qualified_account("PC", ""), None, "(no user)");
        assert_eq!(qualified_account("", ""), None, "(no user, no domain)");
    }

    #[test]
    fn only_the_sids_of_accounts_may_name_a_profile_key() {
        for sid in [
            "S-1-5-21-1004336348-1177238915-682003330-1001",
            "S-1-12-1-1234567890-1234567890-1234567890-1234567890",
        ] {
            assert!(is_account_sid(sid), "(SID {sid}): expected an account SID");
        }
        for sid in [
            "",
            "S-1-5-18",
            "S-1-5-32-544",
            "S-1-5-21-",
            r"S-1-5-21-1\..\..\Other",
            "S-1-5-21-1 -2",
            "S-1-5-21-1-2.bak",
            "s-1-5-21-1-2-3-1001-x",
        ] {
            assert!(!is_account_sid(sid), "(SID {sid:?}): expected it refused");
        }
    }

    #[test]
    fn the_system_drive_of_a_stored_profile_path_is_the_windows_drive() {
        let windows = Path::new(r"D:\Windows");
        for (stored, expected) in [
            (r"C:\Users\alice", Some(r"C:\Users\alice")),
            (r"%SystemDrive%\Users\alice", Some(r"D:\Users\alice")),
            (r"%systemdrive%\Users\alice", Some(r"D:\Users\alice")),
            (r"%SYSTEMDRIVE%\Users\Alice Smith", Some(r"D:\Users\Alice Smith")),
            (r"C:\Users\alice.DOMAIN", Some(r"C:\Users\alice.DOMAIN")),
        ] {
            assert_eq!(
                profile_path(stored, windows),
                expected.map(PathBuf::from),
                "(ProfileImagePath {stored})"
            );
        }
    }

    #[test]
    fn a_stored_profile_path_that_is_not_a_plain_drive_path_gives_nothing() {
        let windows = Path::new(r"C:\Windows");
        for stored in [
            "",
            r"\\server\share\alice",
            r"\\?\C:\Users\alice",
            r"\\?\GLOBALROOT\Device\HarddiskVolume3\Users\alice",
            r"Users\alice",
            r"C:Users\alice",
            r"C:\",
            r"C:\Users\..\Windows",
            r"C:\Users\.\alice",
            r"C:\Users\\alice",
            r"%USERPROFILE%\alice",
            r"%SystemDrive%\Users\%USERNAME%",
            r"%SystemRoot%\Users\alice",
            r"C:\Users\alice:stream",
            "C:/Users/alice",
        ] {
            assert_eq!(profile_path(stored, windows), None, "(ProfileImagePath {stored:?})");
        }
        assert_eq!(
            profile_path(r"%SystemDrive%\Users\alice", Path::new(r"\\?\C:\Windows")),
            None,
            "(a Windows directory that isn't a plain drive path)"
        );
    }

    #[test]
    fn the_fake_answers_what_it_was_given() {
        let fake = FakeSessionUser {
            signed_in: Some("S-1-5-21-1-2-3-1001".to_owned()),
            profiles: [("S-1-5-21-1-2-3-1001".to_owned(), PathBuf::from(r"C:\Users\alice"))].into(),
        };
        assert_eq!(fake.signed_in_sid().as_deref(), Some("S-1-5-21-1-2-3-1001"));
        assert_eq!(
            fake.profile_directory("S-1-5-21-1-2-3-1001"),
            Some(PathBuf::from(r"C:\Users\alice"))
        );
        assert_eq!(fake.profile_directory("S-1-5-21-1-2-3-1002"), None);
        assert_eq!(FakeSessionUser::default().signed_in_sid(), None);
    }

    /// The session of this test run has a signed-in user on a desktop and on
    /// a CI runner, and the profile folder Windows lists for them exists. It
    /// is the account running the tests unless the terminal was started as
    /// another one, which this does not assume.
    #[test]
    fn this_session_names_a_user_whose_profile_folder_exists() {
        let session = WindowsSession;
        let sid = session.signed_in_sid().filter(|sid| is_account_sid(sid));
        let Some(sid) = sid else {
            // A session of a service account has no person to name; the app
            // then keeps its own file.
            eprintln!("skipped: this session has no signed-in user account");
            return;
        };
        let profile = session.profile_directory(&sid);
        assert!(
            profile.as_deref().is_some_and(Path::is_dir),
            "(profile folder of {sid}): expected a directory | received: {profile:?}"
        );
    }

    #[test]
    fn a_sid_that_is_not_an_account_has_no_profile() {
        let session = WindowsSession;
        for sid in ["S-1-5-18", r"S-1-5-21-1\..\x", ""] {
            assert_eq!(session.profile_directory(sid), None, "(SID {sid:?})");
        }
        assert_eq!(
            session.profile_directory("S-1-5-21-1-2-3-4"),
            None,
            "(SID with no profile key)"
        );
    }
}
