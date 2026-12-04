//! The data directory under `%ProgramData%` and the files in it.
//!
//! The profile can hold commands that the service runs as LocalSystem, so
//! who may write this directory decides who may become LocalSystem.
//! `%ProgramData%` lets any user create subdirectories, which means a
//! directory that already exists cannot be trusted just because it is
//! there: [`DataDir::secure`] refuses one that is not owned by LocalSystem
//! or Administrators, and (re)applies a protected ACL to one that is. A link
//! is refused too. A user can plant a junction to a directory LocalSystem
//! owns, and keeps the junction to point elsewhere later.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::ptr;
use std::time::Duration;

use syspilot_engine::enforcer::StateStore;
use syspilot_proto::Instance;
use syspilot_proto::win::{
    OwnedHandle, SecurityDescriptor, is_owned_by_system_or_administrators, last_error_code, wide,
};
use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS};
use windows_sys::Win32::Security::Authorization::{SE_FILE_OBJECT, SetSecurityInfo};
use windows_sys::Win32::Security::{
    ACL, DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, PROTECTED_DACL_SECURITY_INFORMATION,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateDirectoryW, CreateFileW, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle,
    OPEN_EXISTING, READ_CONTROL, WRITE_DAC,
};

use crate::core::PROFILE_NAME;

/// LocalSystem and Administrators: full control. Nobody else. Protected, so
/// nothing is inherited from `%ProgramData%`.
///
/// The owner is set to Administrators explicitly. Left to the default, a
/// directory created by an elevated administrator is owned by that user's
/// own SID, which is the same SID the user has when not elevated, and the
/// ownership check on the next start could not tell the two apart. Only an
/// elevated process may assign this owner, so creation fails for anyone
/// else.
const PRIVATE_SDDL: &str = "O:BAD:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";
/// As above, plus read access for users: sensor logs are not secrets.
const LOGS_SDDL: &str = "O:BAD:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)";

/// The directories of one instance.
#[derive(Debug, Clone)]
pub struct DataDir {
    root: PathBuf,
}

impl DataDir {
    /// The data directory of `instance` under `%ProgramData%`.
    pub fn for_instance(instance: &Instance) -> Self {
        let program_data =
            std::env::var_os("ProgramData").unwrap_or_else(|| r"C:\ProgramData".into());
        Self::at(Path::new(&program_data).join(instance.name()))
    }

    /// A data directory at an explicit path.
    pub fn at(root: PathBuf) -> Self {
        Self { root }
    }

    /// The root directory: holds the profile.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Snapshots and history.
    pub fn state(&self) -> PathBuf {
        self.root.join("state")
    }

    /// Sensor logs.
    pub fn logs(&self) -> PathBuf {
        self.root.join("logs")
    }

    /// Where the updater downloads a release and Windows Installer logs
    /// installing it. What lands here is run as LocalSystem once its
    /// signature has been verified, so nobody else may write it in between.
    pub fn updates(&self) -> PathBuf {
        self.root.join("updates")
    }

    /// Creates the directories with their ACLs, or verifies and repairs
    /// existing ones. Fails when an existing directory has an untrusted
    /// owner.
    pub fn secure(&self) -> Result<(), String> {
        secure_directory(&self.root, PRIVATE_SDDL)?;
        secure_directory(&self.state(), PRIVATE_SDDL)?;
        secure_directory(&self.updates(), PRIVATE_SDDL)?;
        secure_directory(&self.logs(), LOGS_SDDL)
    }

    /// Deletes the directory and everything in it.
    pub fn remove(&self) -> io::Result<()> {
        match fs::remove_dir_all(&self.root) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }
}

fn os_failure(action: &str, path: &Path, code: u32) -> String {
    format!("{action} {}: {}", path.display(), io::Error::from_raw_os_error(code as i32))
}

/// Creates `path` with the ACL in `sddl`, or, if it exists, checks its
/// owner and replaces its ACL.
fn secure_directory(path: &Path, sddl: &str) -> Result<(), String> {
    let descriptor = SecurityDescriptor::from_sddl(sddl)
        .map_err(|error| format!("(sddl): expected a valid descriptor | received: {error}"))?;
    let attributes = descriptor.attributes();
    let path_w = wide(&path.to_string_lossy());
    // Not `create_dir_with`: a directory that exists is no failure here, it is
    // inspected and secured below, so the error code is read by this caller.
    // SAFETY: `path_w` is NUL-terminated; `attributes` borrows `descriptor`,
    // which outlives the call.
    if unsafe { CreateDirectoryW(path_w.as_ptr(), attributes.as_ptr()) } != 0 {
        return Ok(());
    }
    let code = last_error_code();
    if code != ERROR_ALREADY_EXISTS {
        return Err(os_failure("create", path, code));
    }
    // One handle for the look and the change: what is checked is what gets
    // the ACL, whatever is put at the path in between. Without the right to
    // change the ACL the directory is still looked at, to say what it is.
    let directory = open_itself(&path_w, READ_CONTROL | WRITE_DAC)
        .or_else(|code| match code {
            ERROR_ACCESS_DENIED => open_itself(&path_w, READ_CONTROL),
            code => Err(code),
        })
        .map_err(|code| os_failure("inspect", path, code))?;
    let attributes = attributes_of(&directory).map_err(|code| os_failure("inspect", path, code))?;
    let found = if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        Some("a link")
    } else if attributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
        Some("a file")
    } else {
        None
    };
    if let Some(found) = found {
        return Err(format!(
            "(data directory): expected a directory | received: {found} at {}",
            path.display()
        ));
    }
    // The handle was opened with `READ_CONTROL`, which the owner query needs.
    if !is_owned_by_system_or_administrators(&directory)
        .map_err(|error| format!("inspect {}: {error}", path.display()))?
    {
        return Err(format!(
            "(data directory): expected {} to be owned by SYSTEM or Administrators | received: another owner. \
             Someone else created it; remove it and install again.",
            path.display()
        ));
    }

    let mut dacl: *mut ACL = ptr::null_mut();
    let (mut present, mut defaulted) = (0, 0);
    // SAFETY: `descriptor` is a valid security descriptor; the three
    // out-pointers are valid.
    let ok = unsafe {
        GetSecurityDescriptorDacl(descriptor.raw(), &mut present, &mut dacl, &mut defaulted)
    };
    if ok == 0 || present == 0 {
        return Err(os_failure("read the ACL for", path, last_error_code()));
    }
    // SAFETY: `directory` is an open handle; `dacl` points into `descriptor`,
    // which outlives the call; owner, group and SACL are not being set.
    let status = unsafe {
        SetSecurityInfo(
            directory.raw(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            dacl,
            ptr::null(),
        )
    };
    if status == 0 { Ok(()) } else { Err(os_failure("secure", path, status)) }
}

/// Opens what is at `path_w` itself with `access`: a link is opened as the
/// link, not as what it points at. On failure returns the Windows error.
pub(crate) fn open_itself(path_w: &[u16], access: u32) -> Result<OwnedHandle, u32> {
    // SAFETY: `path_w` is NUL-terminated; no security attributes and no
    // template are passed. Backup semantics are what opens a directory.
    let raw = unsafe {
        CreateFileW(
            path_w.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            ptr::null_mut(),
        )
    };
    let code = last_error_code();
    // SAFETY: `CreateFileW` returned `raw` to this caller alone, or
    // `INVALID_HANDLE_VALUE` on failure, which `new` refuses.
    unsafe { OwnedHandle::new(raw) }.map_err(|_| code)
}

/// The file attributes of an open file or directory.
pub(crate) fn attributes_of(file: &OwnedHandle) -> Result<u32, u32> {
    let mut information = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `file` is an open handle; `information` is a valid out-pointer.
    if unsafe { GetFileInformationByHandle(file.raw(), &mut information) } == 0 {
        return Err(last_error_code());
    }
    Ok(information.dwFileAttributes)
}

/// Stores documents as files: the profile in the root, everything else
/// under `state`.
#[derive(Debug, Clone)]
pub struct FileStore {
    dir: DataDir,
    /// The time between two tries to read a file that can't be read yet.
    read_pause: Duration,
    /// What a test runs after each try that failed, before the pause.
    #[cfg(test)]
    after_failed_try: Option<TryHook>,
}

/// A test's callback for [`FileStore`], with the `Debug` the store derives.
#[cfg(test)]
#[derive(Clone)]
struct TryHook(std::sync::Arc<dyn Fn() + Send + Sync>);

#[cfg(test)]
impl std::fmt::Debug for TryHook {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("TryHook")
    }
}

impl FileStore {
    /// A store on a directory prepared with [`DataDir::secure`].
    pub fn new(dir: DataDir) -> Self {
        Self {
            dir,
            read_pause: READ_RETRY,
            #[cfg(test)]
            after_failed_try: None,
        }
    }

    /// The same store running `hook` after each failed try to read a file,
    /// so that a test releases a held file at a known point between two
    /// tries, not after a sleep it has to hope is long enough. The service
    /// never calls it.
    #[cfg(test)]
    fn after_each_failed_try(mut self, hook: impl Fn() + Send + Sync + 'static) -> Self {
        self.after_failed_try = Some(TryHook(std::sync::Arc::new(hook)));
        self
    }

    /// The same store with `pause` between two tries to read a file that
    /// can't be read yet, so that a test of a file that stays held doesn't
    /// wait [`READ_RETRY`] for each try. The service never calls it.
    #[cfg(test)]
    fn retrying_every(mut self, pause: Duration) -> Self {
        self.read_pause = pause;
        self
    }

    fn path_of(&self, name: &str) -> PathBuf {
        if name == PROFILE_NAME { self.dir.root().join(name) } else { self.dir.state().join(name) }
    }
}

/// How often, and how far apart, a stored file that exists but can't be read
/// is tried before the failure is reported.
const READ_ATTEMPTS: u32 = 5;
const READ_RETRY: Duration = Duration::from_millis(100);

impl StateStore for FileStore {
    /// `Ok(None)` only for a file that isn't there. A file that isn't UTF-8
    /// comes back as lossy text, which doesn't parse, so the caller reports
    /// it as a damaged document. One that can't be read (another program holds
    /// it open, access is denied) is an error saying why, and
    /// [`StateStore::load`] turns it into a sentence that doesn't parse
    /// either, so a caller that starts as if nothing had been stored does not
    /// go on to overwrite it unknowingly.
    fn read(&self, name: &str) -> Result<Option<String>, String> {
        let path = self.path_of(name);
        let mut tried = 1;
        loop {
            match fs::read(&path) {
                Ok(bytes) => return Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(error) if tried == READ_ATTEMPTS => {
                    return Err(format!("{name} couldn't be read: {error}"));
                }
                Err(_) => {
                    #[cfg(test)]
                    if let Some(hook) = &self.after_failed_try {
                        (hook.0)();
                    }
                    tried += 1;
                    std::thread::sleep(self.read_pause);
                }
            }
        }
    }

    fn save(&self, name: &str, content: &str) -> Result<(), String> {
        replace_file(&self.path_of(name), content)
    }

    /// Renames the file, so its bytes stay as they are.
    fn keep_aside(&self, from: &str, to: &str) -> Result<(), String> {
        let (source, kept) = (self.path_of(from), self.path_of(to));
        let refused = |reason: &dyn std::fmt::Display| {
            format!("keep {} as {}: {reason}", source.display(), kept.display())
        };
        // A rename replaces what is at the target, which here would be a
        // copy kept earlier.
        if kept.exists() {
            return Err(refused(&"it exists already"));
        }
        fs::rename(&source, &kept).map_err(|error| refused(&error))
    }
}

/// Writes `content` to `path` so that a crash or a power cut leaves either
/// the old file or the new one: a sibling file is written and renamed over
/// the target. When the write or the rename fails the sibling is removed, so
/// a full disk or a locked target doesn't leave a `.tmp` behind per try.
pub fn replace_file(path: &Path, content: &str) -> Result<(), String> {
    let temporary = path.with_extension("tmp");
    let written = fs::File::create(&temporary).and_then(|mut file| {
        file.write_all(content.as_bytes())?;
        file.sync_all()
    });
    written.and_then(|()| fs::rename(&temporary, path)).map_err(|error| {
        // The original error is the one to report; a failed removal adds nothing.
        let _ = fs::remove_file(&temporary);
        format!("save {}: {error}", path.display())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{Core, REJECTED_PROFILE_NAME};
    use crate::privilege::is_process_elevated;
    use crate::region::RegionKeeper;
    use crate::testing::{TempDir, make_junction};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::Instant;
    use syspilot_engine::enforcer::{REJECTED_APPLIED_STATE_NAME, TriggerEvent};
    use syspilot_proto::catalog::Catalog;
    use syspilot_proto::message::{Request, Response};
    use syspilot_proto::profile::Profile;
    use syspilot_proto::win::create_dir_with;

    #[test]
    fn data_dir_is_named_after_the_instance() {
        let dir = DataDir::for_instance(&Instance::named("SysPilot-Test").unwrap());
        for (what, path, tail) in [
            ("root", dir.root().to_path_buf(), "SysPilot-Test"),
            ("state", dir.state(), r"SysPilot-Test\state"),
            ("logs", dir.logs(), r"SysPilot-Test\logs"),
            ("updates", dir.updates(), r"SysPilot-Test\updates"),
        ] {
            assert!(
                path.ends_with(tail),
                "(data directory, {what}): expected a path ending in {tail} | received: {}",
                path.display()
            );
        }
    }

    #[test]
    fn secure_creates_the_directories_and_is_repeatable() {
        let temp = TempDir::new("storage", "secure");
        let dir = DataDir::at(temp.path().join("data"));
        fs::create_dir_all(temp.path()).unwrap();
        if !is_process_elevated() {
            // A standard user may not hand ownership to Administrators.
            let problem = dir.secure().unwrap_err();
            assert!(
                problem.starts_with("create "),
                "(secure as a standard user): expected a refusal naming the directory it creates | received: {problem}"
            );
            return;
        }
        dir.secure().unwrap();
        let missing: Vec<_> = [dir.state(), dir.logs(), dir.updates()]
            .into_iter()
            .filter(|path| !path.is_dir())
            .collect();
        assert!(
            missing.is_empty(),
            "(directories after secure): expected state, logs and updates | received missing: {missing:?}"
        );
        // The second run meets the directories it created and accepts them.
        dir.secure().unwrap();
    }

    #[test]
    fn secure_refuses_a_directory_owned_by_an_ordinary_account() {
        let temp = TempDir::new("storage", "owner");
        fs::create_dir_all(temp.path()).unwrap();
        // Owned by the account running the tests, as a directory planted by
        // a standard user would be.
        let own_sid = syspilot_engine::win::process_user_sid().unwrap();
        let descriptor = SecurityDescriptor::from_sddl(&format!("O:{own_sid}")).unwrap();
        let path = temp.path().join("data");
        let created = create_dir_with(&path, &descriptor).map_err(|error| error.to_string());
        assert_eq!(created, Ok(()), "(directory owned by {own_sid}): expected it made");

        let problem = DataDir::at(path).secure().unwrap_err();
        assert!(problem.contains("owned by SYSTEM or Administrators"), "{problem}");
    }

    #[test]
    fn secure_refuses_a_file_in_place_of_the_directory() {
        let temp = TempDir::new("storage", "file");
        fs::create_dir_all(temp.path()).unwrap();
        let path = temp.path().join("data");
        fs::write(&path, "not a directory").unwrap();
        let problem = DataDir::at(path.clone()).secure().unwrap_err();
        assert_eq!(
            problem,
            format!(
                "(data directory): expected a directory | received: a file at {}",
                path.display()
            )
        );
    }

    #[test]
    fn replace_file_writes_the_content_and_leaves_no_temporary_file() {
        let temp = TempDir::created("storage", "replace-ok");
        let target = temp.path().join("profile.toml");
        replace_file(&target, "first").unwrap();
        replace_file(&target, "second").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "second");
        assert!(!target.with_extension("tmp").exists(), "(temporary file after a save)");
    }

    /// A failed rename left `profile.tmp` behind, one more with each retry
    /// of the save.
    #[test]
    fn replace_file_removes_its_temporary_file_when_the_rename_fails() {
        let temp = TempDir::created("storage", "replace-fails");
        // A directory can't be replaced by a file, so the rename is refused.
        let target = temp.path().join("profile.toml");
        fs::create_dir(&target).unwrap();
        let problem = replace_file(&target, "content").unwrap_err();
        assert!(
            problem.starts_with(&format!("save {}: ", target.display())),
            "(error of a save over a directory): expected `save <path>: <reason>` | received: {problem}"
        );
        assert!(
            !target.with_extension("tmp").exists(),
            "(temporary file after the failed save): expected it removed | received: it exists"
        );
    }

    /// The ACL of `path` as `icacls` lists it.
    fn acl_listing_of(path: &Path) -> String {
        let output = std::process::Command::new("cmd")
            .args(["/c", "icacls"])
            .arg(path)
            .output()
            .unwrap_or_else(|error| panic!("(icacls): expected it to run | received: {error}"));
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    /// `%ProgramData%` lets any user create a junction where the data
    /// directory will be. The check followed it to its target, found
    /// LocalSystem or Administrators as the owner there, replaced that
    /// directory's ACL and went on to keep the profile behind a link its
    /// creator can point elsewhere.
    #[test]
    fn secure_refuses_a_junction_and_leaves_its_target_alone() {
        let temp = TempDir::new("storage", "junction");
        let target = temp.path().join("target");
        fs::create_dir_all(&target).unwrap();
        let link = temp.path().join("data");
        make_junction(&link, &target);
        let acl_before = acl_listing_of(&target);

        let problem = DataDir::at(link.clone()).secure().unwrap_err();
        assert_eq!(
            problem,
            format!(
                "(data directory): expected a directory | received: a link at {}",
                link.display()
            )
        );
        assert_eq!(
            acl_listing_of(&target),
            acl_before,
            "(junction target): expected its ACL untouched"
        );
        let inside: Vec<_> = fs::read_dir(&target).unwrap().flatten().collect();
        assert!(
            inside.is_empty(),
            "(junction target): expected nothing created in it | received: {inside:?}"
        );
        // Removes the junction itself; the guard removes the rest.
        fs::remove_dir(&link).unwrap();
    }

    #[test]
    fn store_round_trips_and_separates_profile_from_state() {
        let temp = TempDir::new("storage", "store");
        let dir = DataDir::at(temp.path().to_owned());
        fs::create_dir_all(dir.state()).unwrap();
        let store = FileStore::new(dir.clone());

        assert_eq!(store.load(PROFILE_NAME), None);
        store.save(PROFILE_NAME, "schema = 1\n").unwrap();
        store.save("applied.toml", "one").unwrap();
        store.save("applied.toml", "two").unwrap();

        assert_eq!(store.load(PROFILE_NAME).as_deref(), Some("schema = 1\n"));
        assert_eq!(store.load("applied.toml").as_deref(), Some("two"));
        let profile = dir.root().join(PROFILE_NAME);
        assert!(
            profile.is_file(),
            "(profile): expected a file in the root | received none at {profile:?}"
        );
        let applied = dir.state().join("applied.toml");
        assert!(
            applied.is_file(),
            "(applied.toml): expected a file in state | received none at {applied:?}"
        );
        let temporary = dir.state().join("applied.tmp");
        assert!(
            !temporary.exists(),
            "(temporary file): expected none left behind | received: {temporary:?}"
        );
    }

    /// The pause between tries to read a file a test holds for good. Nothing
    /// is released between the tries, so a store that gives up after
    /// [`READ_ATTEMPTS`] of them does so in milliseconds instead of the
    /// 0.4 s the service gives a file another program is about to release.
    const HELD_RETRY: Duration = Duration::from_millis(5);

    /// Opens `path` for reading, shared for everything but deletion and
    /// writing, as a program that holds a file exclusively would.
    fn hold_exclusively(path: &Path) -> fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        fs::OpenOptions::new().read(true).share_mode(0).open(path).unwrap_or_else(|error| {
            panic!("(hold {}): expected it open | received: {error}", path.display())
        })
    }

    /// What Windows PowerShell 5.1 writes for `"schema = 1" > profile.toml`.
    fn utf16_with_byte_order_mark(text: &str) -> Vec<u8> {
        let mut bytes = vec![0xFF, 0xFE];
        bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        bytes
    }

    #[test]
    fn a_file_that_is_not_utf8_loads_as_text_that_does_not_parse() {
        let temp = TempDir::new("storage", "utf16");
        let dir = DataDir::at(temp.path().to_owned());
        fs::create_dir_all(dir.state()).unwrap();
        let store = FileStore::new(dir.clone());
        fs::write(dir.root().join(PROFILE_NAME), utf16_with_byte_order_mark("schema = 1\n"))
            .unwrap();

        let text = store.load(PROFILE_NAME).expect("a file that exists is not `None`");
        let parsed = Profile::parse(&text);
        assert!(
            matches!(parsed, Err(syspilot_proto::profile::ProfileError::Syntax(_))),
            "(UTF-16 profile): expected a syntax error | received: {parsed:?} for text {text:?}"
        );
    }

    #[test]
    fn a_file_that_cannot_be_read_loads_as_a_reason_and_is_left_alone() {
        let temp = TempDir::new("storage", "held");
        let dir = DataDir::at(temp.path().to_owned());
        fs::create_dir_all(dir.state()).unwrap();
        let store = FileStore::new(dir.clone()).retrying_every(HELD_RETRY);
        let path = dir.state().join("applied.toml");
        fs::write(&path, "units = []\n").unwrap();
        let held = hold_exclusively(&path);

        let text = store.load("applied.toml").expect("a held file is not `None`");
        assert!(
            text.starts_with("applied.toml couldn't be read: "),
            "(held file): expected the reason | received: {text:?}"
        );
        let error = store.read("applied.toml").expect_err("a held file is not read");
        assert_eq!(error, text, "(read of a held file): expected the same reason, as an error");
        drop(held);
        assert_eq!(fs::read_to_string(&path).unwrap(), "units = []\n", "the file is untouched");
        assert_eq!(store.load("applied.toml").as_deref(), Some("units = []\n"));
    }

    #[test]
    fn a_store_told_to_retry_faster_gives_up_on_a_held_file_sooner_and_says_why() {
        let temp = TempDir::new("storage", "held-fast");
        let dir = DataDir::at(temp.path().to_owned());
        fs::create_dir_all(dir.state()).unwrap();
        let path = dir.state().join("applied.toml");
        fs::write(&path, "units = []\n").unwrap();
        let _held = hold_exclusively(&path);

        let store = FileStore::new(dir.clone()).retrying_every(HELD_RETRY);
        let started = Instant::now();
        let error = store.read("applied.toml").expect_err("a held file is not read");
        let waited = started.elapsed();
        assert!(
            error.starts_with("applied.toml couldn't be read: "),
            "(held file): expected the reason | received: {error:?}"
        );
        let service_wait = READ_RETRY * (READ_ATTEMPTS - 1);
        assert!(
            waited < service_wait,
            "(time to give up on a held file at {HELD_RETRY:?} between tries): expected less than the service's {service_wait:?} | received: {waited:?}"
        );
    }

    #[test]
    fn a_file_held_for_a_moment_is_read_once_it_is_released() {
        let temp = TempDir::new("storage", "released");
        let dir = DataDir::at(temp.path().to_owned());
        fs::create_dir_all(dir.state()).unwrap();
        let path = dir.state().join("applied.toml");
        fs::write(&path, "units = []\n").unwrap();
        // The file is released after the first try that finds it held, so the
        // second try reads it whatever the machine's load: no sleep is raced.
        let held = Mutex::new(Some(hold_exclusively(&path)));
        let failed_tries = Arc::new(AtomicU32::new(0));
        let counted = Arc::clone(&failed_tries);
        let store = FileStore::new(dir.clone()).retrying_every(HELD_RETRY).after_each_failed_try(
            move || {
                counted.fetch_add(1, Ordering::SeqCst);
                held.lock().unwrap_or_else(PoisonError::into_inner).take();
            },
        );

        let text = store.load("applied.toml");
        assert_eq!(text.as_deref(), Some("units = []\n"), "(file held briefly): expected its text");
        assert_eq!(
            failed_tries.load(Ordering::SeqCst),
            1,
            "(tries that found the file held): expected exactly the first"
        );
    }

    /// A [`Core`] over `store` and a fake machine, with nothing in the catalog.
    fn core_over(store: FileStore) -> Core<FileStore> {
        let fake = syspilot_engine::fake::FakeOs::default();
        let region = RegionKeeper::new(
            Box::new(syspilot_engine::fake::FakeTimeAndLanguage::default()),
            Box::new(crate::region::FakeRegionRunner::default()),
        );
        let catalog = Catalog::parse("").expect("an empty catalog parses");
        Core::new(fake.os(), Box::new(fake.power.clone()), region, store, catalog, 26100, true)
    }

    /// The profile saved from Windows PowerShell 5.1 with `>` is UTF-16.
    /// It loaded as no profile at all: the service started with nothing
    /// enabled, said nothing, kept no copy, and the next change overwrote it.
    #[test]
    fn a_utf16_profile_is_set_aside_and_reported_at_start() {
        let temp = TempDir::new("storage", "start-profile");
        let dir = DataDir::at(temp.path().to_owned());
        fs::create_dir_all(dir.state()).unwrap();
        let bytes = utf16_with_byte_order_mark("schema = 1\nenabled = []\n");
        fs::write(dir.root().join(PROFILE_NAME), bytes).unwrap();

        let core = core_over(FileStore::new(dir.clone()));
        let problems: Vec<String> = core.problems().iter().map(ToString::to_string).collect();
        assert!(
            problems.len() == 1 && problems[0].starts_with("The saved profile couldn't be read"),
            "(UTF-16 profile): expected one problem about the saved profile | received: {problems:?}"
        );
        assert!(
            dir.state().join(REJECTED_PROFILE_NAME).is_file(),
            "(UTF-16 profile): expected a copy set aside | received: none"
        );
    }

    #[test]
    fn a_utf16_original_state_is_reported_in_the_history_at_start() {
        let temp = TempDir::new("storage", "start-applied");
        let dir = DataDir::at(temp.path().to_owned());
        fs::create_dir_all(dir.state()).unwrap();
        let bytes = utf16_with_byte_order_mark("units = []\n");
        fs::write(dir.state().join("applied.toml"), &bytes).unwrap();

        let mut core = core_over(FileStore::new(dir.clone()));
        let (Response::History(history), _) = core.handle(Request::History { limit: 10 }, true)
        else {
            panic!("(history): expected a History response");
        };
        assert!(
            history.iter().any(|event| event.text().starts_with("The saved original settings")),
            "(UTF-16 applied.toml): expected a line that they couldn't be read | received: {history:?}"
        );
        // The copy has the bytes of the file, not its lossy text.
        let kept = fs::read(dir.state().join(REJECTED_APPLIED_STATE_NAME));
        assert_eq!(
            kept.as_ref().ok(),
            Some(&bytes),
            "(UTF-16 applied.toml): expected the copy set aside byte for byte | received: {kept:?}"
        );
    }

    #[test]
    fn keeping_a_file_aside_renames_it_and_names_the_file_when_it_cannot() {
        let temp = TempDir::new("storage", "aside");
        let dir = DataDir::at(temp.path().to_owned());
        fs::create_dir_all(dir.state()).unwrap();
        let store = FileStore::new(dir.clone());
        let bytes = utf16_with_byte_order_mark("units = []\n");
        fs::write(dir.state().join("applied.toml"), &bytes).unwrap();

        store.keep_aside("applied.toml", "applied.kept.toml").unwrap();
        assert_eq!(fs::read(dir.state().join("applied.kept.toml")).unwrap(), bytes);
        assert!(!dir.state().join("applied.toml").exists(), "(original): expected it moved");

        let error = store.keep_aside("applied.toml", "applied.again.toml").unwrap_err();
        assert!(
            error.starts_with("keep ") && error.contains("applied.toml"),
            "(keep aside of a missing file): expected the file named | received: {error}"
        );

        // What was kept is never replaced by another.
        fs::write(dir.state().join("applied.toml"), "next").unwrap();
        let error = store.keep_aside("applied.toml", "applied.kept.toml").unwrap_err();
        assert!(
            error.ends_with("it exists already"),
            "(keep aside onto a kept file): expected the refusal | received: {error}"
        );
        assert_eq!(fs::read(dir.state().join("applied.kept.toml")).unwrap(), bytes);
        assert_eq!(fs::read_to_string(dir.state().join("applied.toml")).unwrap(), "next");
    }

    /// A file another program holds can't be read, so what it holds is
    /// unknown: it stays as it is, and the history says why nothing is applied.
    #[test]
    fn a_held_original_state_is_left_alone_and_reported_in_the_history_at_start() {
        let temp = TempDir::new("storage", "start-held-applied");
        let dir = DataDir::at(temp.path().to_owned());
        fs::create_dir_all(dir.state()).unwrap();
        let path = dir.state().join("applied.toml");
        fs::write(&path, "unit = []\n").unwrap();
        let held = hold_exclusively(&path);

        let mut core = core_over(FileStore::new(dir.clone()).retrying_every(HELD_RETRY));
        let (Response::History(history), _) = core.handle(Request::History { limit: 10 }, true)
        else {
            panic!("(history): expected a History response");
        };
        drop(held);
        assert!(
            history.iter().any(|event| event.text().starts_with(
                "The saved original settings couldn't be read, so nothing is changed"
            )),
            "(held applied.toml): expected a line that nothing is changed | received: {history:?}"
        );
        assert!(
            !dir.state().join(REJECTED_APPLIED_STATE_NAME).exists(),
            "(held applied.toml): expected no copy, as nothing was read"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "unit = []\n", "the file is untouched");
    }

    /// A profile another program holds can't be read, so what it holds is
    /// unknown: it stays as it is, no copy is made of what wasn't read, and a
    /// change is refused rather than saved over it.
    #[test]
    fn a_held_profile_is_left_alone_and_a_change_is_refused_at_start() {
        let temp = TempDir::new("storage", "start-held-profile");
        let dir = DataDir::at(temp.path().to_owned());
        fs::create_dir_all(dir.state()).unwrap();
        let path = dir.root().join(PROFILE_NAME);
        fs::write(&path, "schema = 1\nenabled = []\n").unwrap();
        let held = hold_exclusively(&path);

        let mut core = core_over(FileStore::new(dir.clone()).retrying_every(HELD_RETRY));
        let problems: Vec<String> = core.problems().iter().map(ToString::to_string).collect();
        let (answer, _) = core.handle(Request::SetLogging(Default::default()), true);
        drop(held);

        assert!(
            problems.len() == 1
                && problems[0].starts_with("The saved profile can't be read right now"),
            "(held profile.toml): expected one problem saying so | received: {problems:?}"
        );
        assert!(
            matches!(&answer, Response::Refused(error) if error.to_string().contains("profile.toml couldn't be read")),
            "(change while profile.toml is held): expected a refusal with the reason | received: {answer:?}"
        );
        assert!(
            !dir.state().join(REJECTED_PROFILE_NAME).exists(),
            "(held profile.toml): expected no copy, as nothing was read"
        );
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "schema = 1\nenabled = []\n",
            "(held profile.toml): expected the file untouched"
        );
    }

    /// The profile is moved, not copied: the damaged file doesn't stay for
    /// the next change to replace, and its bytes are the copy's.
    #[test]
    fn a_damaged_profile_is_moved_to_the_state_directory_with_its_bytes() {
        let temp = TempDir::new("storage", "moved-profile");
        let dir = DataDir::at(temp.path().to_owned());
        fs::create_dir_all(dir.state()).unwrap();
        let bytes = utf16_with_byte_order_mark("schema = 1\nenabled = []\n");
        fs::write(dir.root().join(PROFILE_NAME), &bytes).unwrap();

        let _core = core_over(FileStore::new(dir.clone()));

        assert_eq!(
            fs::read(dir.state().join(REJECTED_PROFILE_NAME)).ok(),
            Some(bytes),
            "(UTF-16 profile): expected the copy to hold the file's bytes"
        );
        assert!(
            !dir.root().join(PROFILE_NAME).exists(),
            "(UTF-16 profile): expected the damaged file moved, not left to be replaced"
        );
    }

    /// A held history was read as empty, and the first line recorded replaced
    /// it. The hold is released before that line, because a save onto a file
    /// that is still held fails whatever the service does: what the test
    /// needs is a file that can be written and a service that mustn't.
    #[test]
    fn a_history_held_at_start_keeps_its_lines_when_one_is_recorded_after_the_hold() {
        let temp = TempDir::new("storage", "start-held-history");
        let dir = DataDir::at(temp.path().to_owned());
        fs::create_dir_all(dir.state()).unwrap();
        let path = dir.state().join("history.toml");
        let text =
            "[[event]]\nunix_secs = 1\nid = \"a\"\nkind = \"Applied\"\ndetail = \"an old line\"\n";
        fs::write(&path, text).unwrap();
        let held = hold_exclusively(&path);

        let mut core = core_over(FileStore::new(dir.clone()).retrying_every(HELD_RETRY));
        drop(held);
        core.enforcer().note("a", syspilot_proto::message::HistoryKind::Applied, "a new line");

        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            text,
            "(history.toml, released, after a line was recorded): expected it untouched"
        );
        assert!(
            !dir.state().join("history.rejected.toml").exists(),
            "(held history.toml): expected no copy, as nothing was read"
        );

        // The next read that works puts the new line after the old one.
        core.enforcer().trigger(&TriggerEvent::Resume);
        let saved = fs::read_to_string(&path).unwrap();
        let positions = (saved.find("an old line"), saved.find("a new line"));
        assert!(
            matches!(positions, (Some(old), Some(new)) if old < new),
            "(history.toml after a read that works): expected the old line, then the new | received: {saved:?}"
        );
    }

    #[test]
    fn save_into_a_missing_directory_fails_with_the_path() {
        let temp = TempDir::new("storage", "missing");
        let store = FileStore::new(DataDir::at(temp.path().to_owned()));
        let problem = store.save("applied.toml", "x").unwrap_err();
        assert!(
            problem.starts_with("save ") && problem.contains("applied.toml"),
            "(save into a missing directory): expected a reason starting `save ` and naming applied.toml | received: {problem}"
        );
    }

    #[test]
    fn remove_deletes_everything_and_tolerates_absence() {
        let temp = TempDir::new("storage", "remove");
        let dir = DataDir::at(temp.path().to_owned());
        fs::create_dir_all(dir.state()).unwrap();
        fs::write(dir.state().join("x"), "x").unwrap();
        dir.remove().unwrap();
        assert!(
            !dir.root().exists(),
            "(data directory after remove): expected it gone | received: {:?}",
            dir.root()
        );
        dir.remove().unwrap();
    }
}
