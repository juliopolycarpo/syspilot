//! Windows Installer: reading a package's version and starting an
//! installation.

use std::ffi::OsStr;
use std::io;
use std::os::windows::io::{AsRawHandle, RawHandle};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use syspilot_proto::win::wide;
use windows_sys::Win32::Foundation::{
    HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
};
use windows_sys::Win32::System::ApplicationInstallationAndServicing::{
    MSIDBOPEN_READONLY, MSIHANDLE, MsiCloseHandle, MsiDatabaseOpenViewW, MsiOpenDatabaseW,
    MsiRecordGetStringW, MsiViewExecute, MsiViewFetch,
};
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

use crate::release::Packages;

/// Longest version text read from a package, in UTF-16 units.
const VERSION_MAX: usize = 64;
const VERSION_QUERY: &str = "SELECT `Value` FROM `Property` WHERE `Property` = 'ProductVersion'";

/// A Windows Installer handle, closed on drop.
struct MsiHandle(MSIHANDLE);

impl Drop for MsiHandle {
    fn drop(&mut self) {
        // SAFETY: the handle came from a successful call and is closed once.
        unsafe { MsiCloseHandle(self.0) };
    }
}

/// Turns a Windows Installer status into a result.
fn checked(status: u32, action: &str, package: &Path) -> Result<(), String> {
    if status == 0 {
        Ok(())
    } else {
        Err(format!(
            "(package): expected to {action} of {} | received: Windows Installer error {status}",
            package.display()
        ))
    }
}

/// The Windows system directory, where `msiexec.exe` is. Asked of Windows
/// and not of the environment, which the caller could have changed.
fn system_directory() -> Result<PathBuf, String> {
    let mut buffer = [0u16; 260];
    // SAFETY: `buffer` is as long as the count given.
    let length = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
    if length == 0 || length >= buffer.len() {
        return Err("(system directory): expected Windows to name it | received: nothing".into());
    }
    Ok(PathBuf::from(String::from_utf16_lossy(&buffer[..length])))
}

/// The real Windows Installer.
pub struct WindowsInstaller;

impl Packages for WindowsInstaller {
    fn product_version(&self, package: &Path) -> Result<String, String> {
        let path = wide(&package.to_string_lossy());
        let query = wide(VERSION_QUERY);
        let mut handle: MSIHANDLE = 0;
        // SAFETY: `path` is NUL-terminated; the persist argument is the
        // read-only constant; `handle` is a valid out-pointer.
        let status = unsafe { MsiOpenDatabaseW(path.as_ptr(), MSIDBOPEN_READONLY, &mut handle) };
        checked(status, "open the database", package)?;
        let database = MsiHandle(handle);
        // SAFETY: `database` is open; `query` is NUL-terminated; `handle` is
        // a valid out-pointer.
        let status = unsafe { MsiDatabaseOpenViewW(database.0, query.as_ptr(), &mut handle) };
        checked(status, "query the properties", package)?;
        let view = MsiHandle(handle);
        // SAFETY: `view` is open; the query has no parameters, so no record.
        checked(unsafe { MsiViewExecute(view.0, 0) }, "query the properties", package)?;
        // SAFETY: `view` was executed; `handle` is a valid out-pointer.
        let status = unsafe { MsiViewFetch(view.0, &mut handle) };
        checked(status, "find the ProductVersion", package)?;
        let record = MsiHandle(handle);
        let mut buffer = [0u16; VERSION_MAX];
        let mut length = buffer.len() as u32;
        // SAFETY: `record` is a fetched record with one field; `buffer` is
        // `length` units long, and `length` receives the text's length
        // without the terminator.
        let status = unsafe { MsiRecordGetStringW(record.0, 1, buffer.as_mut_ptr(), &mut length) };
        checked(status, "read the ProductVersion", package)?;
        Ok(String::from_utf16_lossy(&buffer[..length as usize]))
    }

    fn install(&self, package: &Path, log: &Path) -> Result<(), String> {
        // By full path: nothing is searched for, so nothing else can run in
        // its place.
        let msiexec = system_directory()?.join("msiexec.exe");
        let arguments = [
            OsStr::new("/i"),
            package.as_os_str(),
            OsStr::new("/qn"),
            OsStr::new("/norestart"),
            OsStr::new("/l*v"),
            log.as_os_str(),
        ];
        start_detached(&msiexec, &arguments)
            .map(drop)
            .map_err(|error| format!("start {}: {error}", msiexec.display()))
    }
}

/// Clears the inherit flag of `handle`, so that a process started later does
/// not receive it. A null or invalid handle (a process with no console has
/// none) is left alone.
fn make_uninheritable(handle: RawHandle) -> io::Result<()> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Ok(());
    }
    // SAFETY: `handle` is neither null nor invalid; clearing a flag does not
    // close it or change what it refers to.
    if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Starts `program` with no window and none of this process's streams, and
/// returns without waiting for it.
///
/// `Command` always starts a process with `bInheritHandles` set, so a child
/// holds every inheritable handle of this process, whatever `Stdio` says. The
/// service gave this process pipes for stdout and stderr, which it reads until
/// they close: a child that kept them would hold the service's read open until
/// the child ended, and the service would learn that an installation had
/// started only when it finished. The three standard handles are therefore
/// made uninheritable first. This process still writes through them: the flag
/// only decides what a child receives.
fn start_detached(program: &Path, arguments: &[&OsStr]) -> io::Result<Child> {
    // Best effort: when a handle cannot be changed the child still starts, as
    // it did before this was done.
    let _ = make_uninheritable(io::stdin().as_raw_handle());
    let _ = make_uninheritable(io::stdout().as_raw_handle());
    let _ = make_uninheritable(io::stderr().as_raw_handle());
    Command::new(program)
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // The installer runs from a service and shows nothing.
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::{BufRead, BufReader, Read};
    use std::time::{Duration, Instant};
    use syspilot_proto::win::OwnedHandle;
    use windows_sys::Win32::Foundation::{GetHandleInformation, WAIT_TIMEOUT};
    use windows_sys::Win32::System::ApplicationInstallationAndServicing::{
        MSIDBOPEN_CREATE, MsiCreateRecord, MsiDatabaseCommit, MsiRecordSetStringW,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
    };

    /// Set in the process that plays the updater in
    /// `a_child_does_not_hold_the_streams_of_the_process_that_started_it`.
    const STARTER_VARIABLE: &str = "SYSPILOT_TEST_UPDATE_STARTER";
    /// What the stand-in updater prints before the process id of its child.
    const CHILD_MARK: &str = "stand-in installer process id: ";

    /// Opens the process `id` with `access`, or `None` when there is none.
    fn open_process(id: u32, access: u32) -> Option<OwnedHandle> {
        // SAFETY: plain call; no pointers are passed.
        let handle = unsafe { OpenProcess(access, 0, id) };
        // SAFETY: `OpenProcess` returned `handle` to this caller alone, or
        // null on failure, which `new` refuses.
        unsafe { OwnedHandle::new(handle) }.ok()
    }

    /// Ends the process it names when dropped, so that a failed assertion
    /// leaves no `ping` behind.
    struct ProcessGuard(u32);

    impl ProcessGuard {
        fn is_running(&self) -> bool {
            let Some(handle) = open_process(self.0, PROCESS_SYNCHRONIZE) else { return false };
            // SAFETY: `handle` is an open process handle with the right to wait.
            let wait = unsafe { WaitForSingleObject(handle.raw(), 0) };
            wait == WAIT_TIMEOUT
        }
    }

    impl Drop for ProcessGuard {
        fn drop(&mut self) {
            let Some(handle) = open_process(self.0, PROCESS_TERMINATE) else { return };
            // SAFETY: `handle` is open and has the right to terminate.
            unsafe { TerminateProcess(handle.raw(), 1) };
        }
    }

    /// A file under the temp directory, removed on drop.
    struct ScratchFile(PathBuf);

    impl Drop for ScratchFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    /// The flags of `handle`.
    fn flags_of(handle: RawHandle) -> u32 {
        let mut flags = 0;
        // SAFETY: `handle` is open; `flags` is a valid out-pointer.
        let succeeded = unsafe { GetHandleInformation(handle, &mut flags) };
        assert_ne!(
            succeeded,
            0,
            "(handle flags): expected to read them | received: {}",
            io::Error::last_os_error()
        );
        flags
    }

    /// Not a test of its own: it is what
    /// `a_child_does_not_hold_the_streams_of_the_process_that_started_it`
    /// runs as the updater. It starts a long-lived child the way `install`
    /// starts Windows Installer, prints its process id and ends.
    #[test]
    fn stand_in_updater_that_starts_a_long_lived_child() {
        if std::env::var_os(STARTER_VARIABLE).is_none() {
            return;
        }
        let ping = system_directory().unwrap().join("ping.exe");
        let arguments = [OsStr::new("-n"), OsStr::new("20"), OsStr::new("127.0.0.1")];
        let child_id = start_detached(&ping, &arguments).unwrap().id();
        println!("{CHILD_MARK}{child_id}");
    }

    #[test]
    fn a_child_does_not_hold_the_streams_of_the_process_that_started_it() {
        let mut starter = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "msi::tests::stand_in_updater_that_starts_a_long_lived_child",
                "--nocapture",
            ])
            .env(STARTER_VARIABLE, "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = BufReader::new(starter.stdout.take().unwrap());
        let mut stderr = starter.stderr.take().unwrap();

        // Up to the line that names the child, then the guard that ends it.
        let mut child = None;
        let mut line = String::new();
        while child.is_none() && stdout.read_line(&mut line).unwrap() > 0 {
            child = line.trim().strip_prefix(CHILD_MARK).and_then(|id| id.parse().ok());
            line.clear();
        }
        let child = ProcessGuard(
            child.expect("(stand-in updater): expected the id of its child | received: none"),
        );

        // Reading to the end returns once every holder of the pipes has
        // closed them. The child runs for about 20 s: if it held them, this
        // would take that long.
        let started = Instant::now();
        let mut rest = String::new();
        stdout.read_to_string(&mut rest).unwrap();
        let mut errors = String::new();
        stderr.read_to_string(&mut errors).unwrap();
        let waited = started.elapsed();
        let status = starter.wait().unwrap();
        assert!(
            waited < Duration::from_secs(10),
            "(streams of the stand-in updater): expected them closed once it ended | received: still open after {waited:?}, until its child ended"
        );
        assert!(
            status.success(),
            "(stand-in updater): expected success | received: {status}\n{errors}"
        );
        assert!(
            child.is_running(),
            "(streams of the stand-in updater): expected them closed while its child still runs | received: closed only when the child ended"
        );
    }

    #[test]
    fn a_handle_that_children_would_inherit_is_made_not_to_be() {
        let file = File::open("NUL").unwrap();
        let handle = file.as_raw_handle();
        // SAFETY: `handle` is open; the flag is the one named.
        let set = unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) };
        assert_ne!(
            set,
            0,
            "(test setup): expected to make the handle inheritable | received: {}",
            io::Error::last_os_error()
        );
        assert_eq!(flags_of(handle) & HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT, "(test setup)");

        make_uninheritable(handle).unwrap();
        assert_eq!(
            flags_of(handle) & HANDLE_FLAG_INHERIT,
            0,
            "(inherit flag): expected it cleared | received: still set"
        );
    }

    #[test]
    fn no_handle_and_an_invalid_handle_are_left_alone() {
        make_uninheritable(std::ptr::null_mut())
            .expect("(null handle): expected it left alone | received");
        make_uninheritable(INVALID_HANDLE_VALUE)
            .expect("(invalid handle): expected it left alone | received");
    }

    #[test]
    fn the_system_directory_holds_windows_installer() {
        let directory = system_directory().unwrap();
        assert!(directory.join("msiexec.exe").is_file(), "{}", directory.display());
    }

    /// Runs `statement` on `database`, with `record` as its parameters when
    /// there is one.
    fn run_statement(database: &MsiHandle, statement: &str, record: Option<&MsiHandle>) {
        let statement_wide = wide(statement);
        let mut handle: MSIHANDLE = 0;
        // SAFETY: `database` is open; `statement_wide` is NUL-terminated;
        // `handle` is a valid out-pointer.
        let status =
            unsafe { MsiDatabaseOpenViewW(database.0, statement_wide.as_ptr(), &mut handle) };
        assert_eq!(
            status, 0,
            "(fixture {statement}): expected to open the view | received: {status}"
        );
        let view = MsiHandle(handle);
        // SAFETY: `view` is open; `record` is open when given, and 0 means no
        // parameters.
        let status = unsafe { MsiViewExecute(view.0, record.map_or(0, |record| record.0)) };
        assert_eq!(status, 0, "(fixture {statement}): expected it to run | received: {status}");
    }

    /// Writes a package to `path` whose `Property` table holds a
    /// `ProductVersion` row of `version`, or no row when it is `None`. It has
    /// no other table: the code under test reads nothing else.
    fn write_package(path: &Path, version: Option<&str>) {
        let path_wide = wide(&path.to_string_lossy());
        let mut handle: MSIHANDLE = 0;
        // SAFETY: `path_wide` is NUL-terminated; the persist argument is the
        // create constant; `handle` is a valid out-pointer.
        let status = unsafe { MsiOpenDatabaseW(path_wide.as_ptr(), MSIDBOPEN_CREATE, &mut handle) };
        assert_eq!(
            status,
            0,
            "(fixture {}): expected a new database | received: Windows Installer error {status}",
            path.display()
        );
        let database = MsiHandle(handle);
        run_statement(
            &database,
            "CREATE TABLE `Property` (`Property` CHAR(72) NOT NULL, `Value` LONGCHAR NOT NULL \
             PRIMARY KEY `Property`)",
            None,
        );
        if let Some(version) = version {
            // SAFETY: plain call; the record has the one parameter the
            // statement below takes.
            let record = MsiHandle(unsafe { MsiCreateRecord(1) });
            let version_wide = wide(version);
            // SAFETY: `record` is open; `version_wide` is NUL-terminated.
            let status = unsafe { MsiRecordSetStringW(record.0, 1, version_wide.as_ptr()) };
            assert_eq!(status, 0, "(fixture): expected the version set | received: {status}");
            run_statement(
                &database,
                "INSERT INTO `Property` (`Property`, `Value`) VALUES ('ProductVersion', ?)",
                Some(&record),
            );
        }
        // SAFETY: `database` is open and was created above.
        let status = unsafe { MsiDatabaseCommit(database.0) };
        assert_eq!(status, 0, "(fixture): expected the commit | received: {status}");
    }

    /// A package path under the temp directory that is removed on drop, named
    /// for `test` so that tests running together don't share one.
    fn scratch_package(test: &str) -> ScratchFile {
        ScratchFile(
            std::env::temp_dir()
                .join(format!("SysPilot-Test.update-{test}-{}.msi", std::process::id())),
        )
    }

    #[test]
    fn a_package_with_a_product_version_is_read() {
        let scratch = scratch_package("with-version");
        write_package(&scratch.0, Some("1.2.3"));
        assert_eq!(WindowsInstaller.product_version(&scratch.0), Ok("1.2.3".to_string()));
    }

    #[test]
    fn a_package_without_a_product_version_is_reported_with_its_path() {
        let scratch = scratch_package("no-version");
        let file = &scratch.0;
        write_package(file, None);
        let problem = WindowsInstaller.product_version(file).unwrap_err();
        assert_eq!(
            problem,
            format!(
                "(package): expected to find the ProductVersion of {} | received: Windows Installer error 259",
                file.display()
            )
        );
        // Every handle is closed: an open database would keep the file.
        std::fs::remove_file(file)
            .expect("(package after the error): expected it deletable | received: still held open");
    }

    #[test]
    fn a_product_version_longer_than_64_units_is_refused() {
        let scratch = scratch_package("long-version");
        let file = &scratch.0;
        write_package(file, Some(&"1".repeat(VERSION_MAX + 1)));
        let problem = WindowsInstaller.product_version(file).unwrap_err();
        assert_eq!(
            problem,
            format!(
                "(package): expected to read the ProductVersion of {} | received: Windows Installer error 234",
                file.display()
            )
        );
        std::fs::remove_file(file)
            .expect("(package after the error): expected it deletable | received: still held open");
    }

    #[test]
    fn a_file_that_is_not_a_package_is_reported_with_its_path() {
        let scratch = ScratchFile(
            std::env::temp_dir()
                .join(format!("SysPilot-Test.update-not-a-package-{}.msi", std::process::id())),
        );
        let file = &scratch.0;
        std::fs::write(file, b"not a package").unwrap();
        // A wrong expectation panics here or below; the guard still removes
        // the file.
        let problem = WindowsInstaller.product_version(file).unwrap_err();
        assert_eq!(
            problem,
            format!(
                "(package): expected to open the database of {} | received: Windows Installer error 110",
                file.display()
            )
        );
    }
}
