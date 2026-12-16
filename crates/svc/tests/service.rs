//! End-to-end tests of the real executable, in a console and as an
//! installed Windows service.
//!
//! They need an elevated process, use the instance names `SysPilot-Test*`,
//! change nothing but scratch registry keys named `SysPilot-Test`, and
//! remove the test service, its data and the scratch keys when they finish.

use std::io::Read;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::ptr;
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use syspilot_engine::os::{Hive, RegValue, Registry, Sessions};
use syspilot_engine::win::{WinRegistry, WinSessions, process_user_sid};
use syspilot_proto::message::{ErrorCode, Request};
use syspilot_proto::profile::Profile;
use syspilot_proto::win::{OwnedHandle, current_process_token_with};
use syspilot_proto::{Client, ClientError, Instance};
use windows_sys::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::Security::{
    CreateRestrictedToken, ImpersonateLoggedOnUser, LUA_TOKEN, RevertToSelf, TOKEN_ALL_ACCESS,
};
use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, WaitForSingleObject};

const EXECUTABLE: &str = env!("CARGO_BIN_EXE_syspilot-svc");
const SCRATCH_ROOT: &str = r"Software\SysPilot-Test";
const PATIENCE: Duration = Duration::from_secs(20);

fn require_elevation() {
    // Only an elevated process may write the machine hive.
    let probe = format!("Probe-{}", std::process::id());
    let elevated =
        WinRegistry.write(&Hive::Machine, SCRATCH_ROOT, &probe, &RegValue::from_dword(1)).is_ok();
    let _ = WinRegistry.delete_value(&Hive::Machine, SCRATCH_ROOT, &probe);
    let _ = WinRegistry.delete_key_if_empty(&Hive::Machine, SCRATCH_ROOT);
    assert!(
        elevated,
        "(test environment): expected an elevated process (the tests install a service) | received: a standard user"
    );
}

/// `ERROR_SYSTEM_INTEGRITY_POLICY_VIOLATION`: what starting a program fails
/// with while Windows App Control has not yet cleared it.
const APP_CONTROL_BLOCK: i32 = 4551;

/// What to do about a file Windows App Control blocked: link it again.
const APP_CONTROL_REMEDY: &str = "relink it (touch crates/svc/src/main.rs) and run again";

/// What a test says when `syspilot-svc.exe` does not start. Windows App
/// Control blocks a freshly linked executable now and then; the same file
/// runs once it is linked again, so that cause is named with its remedy
/// rather than left as a bare OS error.
fn start_failure(error: &std::io::Error) -> String {
    if error.raw_os_error() == Some(APP_CONTROL_BLOCK) {
        format!(
            "(syspilot-svc.exe): expected it to start | received: Windows App Control blocked \
             the freshly linked file ({error}); {APP_CONTROL_REMEDY}"
        )
    } else {
        format!("(syspilot-svc.exe): expected it to start | received: {error}")
    }
}

/// Whether what a command printed on its error output is what a blocked
/// executable leaves. The test starts a file that runs, but the service
/// control manager starts the same file again for `install`: when Windows
/// blocks it there, `install` reports the OS error itself (4551) or that the
/// service stopped right after starting (the words are the ones in
/// `crates/svc/src/install.rs`).
fn looks_like_an_app_control_block(stderr: &str) -> bool {
    stderr.contains(&format!("os error {APP_CONTROL_BLOCK}"))
        || stderr.contains("stopped right after starting")
}

/// What a test says when a command that had to succeed did not. The cause
/// of a start the service control manager could not make is named with its
/// remedy, as [`start_failure`] does for the test's own start.
fn command_failure(arguments: &[&str], status: &str, stdout: &str, stderr: &str) -> String {
    let mut message = format!(
        "(`{}`): expected success | received: {status} with output {stdout:?} and error {stderr:?}",
        arguments.join(" ")
    );
    if looks_like_an_app_control_block(stderr) {
        message = format!(
            "{message}. Windows App Control may have blocked the freshly linked file; {APP_CONTROL_REMEDY}"
        );
    }
    message
}

/// Runs the executable against `instance`; an error is that it did not start.
fn try_run(instance: &Instance, arguments: &[&str]) -> std::io::Result<Output> {
    Command::new(EXECUTABLE).args(["--instance", instance.name()]).args(arguments).output()
}

/// Runs the executable against `instance` and returns its output.
fn run(instance: &Instance, arguments: &[&str]) -> Output {
    try_run(instance, arguments).unwrap_or_else(|error| panic!("{}", start_failure(&error)))
}

/// Runs a command that must succeed and returns what it printed.
fn succeed(instance: &Instance, arguments: &[&str]) -> String {
    let output = run(instance, arguments);
    let (stdout, stderr) =
        (String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
    assert!(
        output.status.success(),
        "{}",
        command_failure(arguments, &output.status.to_string(), &stdout, &stderr)
    );
    stdout.into_owned()
}

/// Polls until `condition` holds. Fails with `what` after [`PATIENCE`].
fn wait_until(what: &str, condition: impl FnMut() -> bool) {
    wait_until_or(what, || None, condition);
}

/// Polls until `condition` holds. Fails with `what` after [`PATIENCE`], or
/// at once with the text `abort` returns: what is waited for may never come
/// once the program that would bring it has exited.
fn wait_until_or(
    what: &str,
    mut abort: impl FnMut() -> Option<String>,
    mut condition: impl FnMut() -> bool,
) {
    let deadline = Instant::now() + PATIENCE;
    while !condition() {
        if let Some(reason) = abort() {
            panic!("(waiting for {what}): expected it to happen | received: {reason}");
        }
        assert!(
            Instant::now() < deadline,
            "(waiting for {what}): expected it within {} seconds | received: still not the case",
            PATIENCE.as_secs()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A scratch key under `Software\SysPilot-Test` in one hive.
struct Scratch {
    hive: Hive,
    key: String,
}

impl Scratch {
    fn machine(tag: &str) -> Self {
        Self { hive: Hive::Machine, key: format!(r"{SCRATCH_ROOT}\{tag}") }
    }

    fn user(tag: &str) -> Self {
        let sid = process_user_sid().expect("the test user has a SID");
        Self { hive: Hive::User(sid), key: format!(r"{SCRATCH_ROOT}\{tag}") }
    }

    fn read(&self, name: &str) -> Option<RegValue> {
        WinRegistry.read(&self.hive, &self.key, name).expect("the scratch key is readable")
    }

    fn write(&self, name: &str, value: u32) {
        WinRegistry
            .write(&self.hive, &self.key, name, &RegValue::from_dword(value))
            .expect("scratch write");
    }

    fn exists(&self) -> bool {
        WinRegistry.key_exists(&self.hive, &self.key).expect("the scratch hive is readable")
    }
}

impl Drop for Scratch {
    /// Removes whatever a failed test left behind.
    fn drop(&mut self) {
        for name in ["Kept", "FromCommand"] {
            let _ = WinRegistry.delete_value(&self.hive, &self.key, name);
        }
        let _ = WinRegistry.delete_key_if_empty(&self.hive, &self.key);
        let _ = WinRegistry.delete_key_if_empty(&self.hive, SCRATCH_ROOT);
    }
}

/// A profile file in the temp directory, removed on drop.
struct ProfileFile(PathBuf);

impl ProfileFile {
    fn write(tag: &str, text: &str) -> Self {
        Profile::parse(text).expect("the test profile is valid");
        let path =
            std::env::temp_dir().join(format!("SysPilot-Test-{tag}-{}.toml", std::process::id()));
        std::fs::write(&path, text).expect("the temp directory is writable");
        Self(path)
    }

    fn path(&self) -> &str {
        self.0.to_str().expect("the temp path is Unicode")
    }
}

impl Drop for ProfileFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// While alive, the calling thread acts as a standard user: the same token
/// Windows gives an administrator who has not elevated.
struct StandardUser {
    /// Held so that it closes after the impersonation ends (see `Drop`).
    _token: OwnedHandle,
}

impl StandardUser {
    fn impersonate() -> Self {
        let mut filtered: HANDLE = ptr::null_mut();
        // Closed when it goes out of scope, on a failed assertion as well.
        let process_token = current_process_token_with(TOKEN_ALL_ACCESS).unwrap_or_else(|error| {
            panic!("(current_process_token_with): expected the process token | received: {error}")
        });
        // SAFETY: `process_token` is valid; no SIDs or privileges are
        // listed explicitly; the flag asks for the standard-user variant.
        let created = unsafe {
            CreateRestrictedToken(
                process_token.raw(),
                LUA_TOKEN,
                0,
                ptr::null(),
                0,
                ptr::null(),
                0,
                ptr::null(),
                &mut filtered,
            )
        };
        assert_ne!(created, 0, "create the filtered token: {}", std::io::Error::last_os_error());
        // SAFETY: the assert above passed, so `CreateRestrictedToken` stored a
        // new token handle in `filtered` that nothing else owns.
        let filtered =
            unsafe { OwnedHandle::new(filtered) }.expect("(filtered token): expected a handle");
        // SAFETY: `filtered` is a valid token, created by the call above.
        let impersonating = unsafe { ImpersonateLoggedOnUser(filtered.raw()) };
        assert_ne!(impersonating, 0, "impersonate: {}", std::io::Error::last_os_error());
        Self { _token: filtered }
    }
}

impl Drop for StandardUser {
    fn drop(&mut self) {
        // SAFETY: takes no arguments; ends the impersonation started in
        // `impersonate` on this thread. The token in `_token` closes after
        // this body returns, so never while it is still being impersonated.
        unsafe { RevertToSelf() };
    }
}

/// A program the test started, ended if the test fails before it does so
/// itself. When the child's error output is a pipe, a thread drains it into
/// memory, so that a child that fills the pipe never blocks and a test that
/// finds the child gone can say what it printed.
struct ConsoleRun {
    child: Child,
    stderr: Arc<Mutex<Vec<u8>>>,
    reader: Option<JoinHandle<()>>,
}

impl ConsoleRun {
    fn new(mut child: Child) -> Self {
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let reader = child.stderr.take().map(|mut pipe| {
            let sink = Arc::clone(&stderr);
            std::thread::spawn(move || {
                let mut chunk = [0u8; 4096];
                while let Ok(read @ 1..) = pipe.read(&mut chunk) {
                    let mut kept = sink.lock().unwrap_or_else(PoisonError::into_inner);
                    kept.extend_from_slice(&chunk[..read]);
                }
            })
        });
        Self { child, stderr, reader }
    }

    /// What the child has printed on its error output so far.
    fn printed(&self) -> String {
        let kept = self.stderr.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8_lossy(&kept).into_owned()
    }

    /// `Some(what happened)` once the child has exited, `None` while it runs.
    fn exited(&mut self) -> Option<String> {
        let status = match self.child.try_wait() {
            Ok(None) => return None,
            Ok(Some(status)) => status,
            Err(error) => {
                return Some(format!("(console run): expected its status | received: {error}"));
            }
        };
        // The pipe closes with the child, and the reader still has the last
        // bytes to copy. A grandchild that inherited the pipe keeps it open,
        // so the wait is bounded.
        let deadline = Instant::now() + Duration::from_secs(1);
        while self.reader.as_ref().is_some_and(|reader| !reader.is_finished())
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        Some(format!(
            "(console run): expected it running | received: it exited with {status}; error output: {:?}",
            self.printed()
        ))
    }

    /// Waits up to `patience` for the child to exit and returns how. A child
    /// still running then is killed, so that nothing outlives the test (a
    /// test nextest kills runs no `Drop`), and the test fails.
    fn wait_for_exit(&mut self, patience: Duration) -> ExitStatus {
        // Waits on the process handle, which is signaled when the child has
        // exited, instead of asking `try_wait` every 50 ms. Whole
        // milliseconds, below `u32::MAX`, which is `INFINITE`.
        let millis = u32::try_from(patience.as_millis()).unwrap_or(u32::MAX - 1);
        // SAFETY: `child` owns its process handle, which stays open for the
        // call and which std opens with the right to wait.
        let exited = unsafe { WaitForSingleObject(self.child.as_raw_handle(), millis) };
        if exited == WAIT_OBJECT_0 {
            return self.child.wait().unwrap_or_else(|error| {
                panic!("(console run): expected its exit status | received: {error}")
            });
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        panic!(
            "(console run): expected it to exit within {patience:?} | received: still running, killed; error output: {:?}",
            self.printed()
        );
    }
}

impl Drop for ConsoleRun {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Removes the service and the data of an instance when the test ends,
/// also when it fails before its own `uninstall`: an installed test service
/// starts with Windows, runs as LocalSystem from `target` and keeps
/// enforcing the scratch profile. Removing what is gone already is no
/// error, so a test that got to its own `uninstall` loses nothing.
///
/// Declare it before anything that runs the instance, so that it drops
/// after it.
struct Uninstalled<'a>(&'a Instance);

impl Drop for Uninstalled<'_> {
    /// Never panics: this also runs while a failed test unwinds, where a
    /// second panic aborts the process and hides the first message. A
    /// cleanup that did not work is printed instead.
    fn drop(&mut self) {
        if let Some(problem) = cleanup_problem(self.0, &try_run(self.0, &["uninstall"])) {
            eprintln!("{problem}");
        }
    }
}

/// What to say about the `uninstall` that cleans up after a test, or `None`
/// when it worked.
fn cleanup_problem(instance: &Instance, result: &std::io::Result<Output>) -> Option<String> {
    let name = instance.name();
    match result {
        Err(error) => Some(format!("(cleanup of {name}): {}", start_failure(error))),
        Ok(output) if output.status.success() => None,
        Ok(output) => Some(format!(
            "(cleanup of {name}): expected `uninstall` to succeed | received: {} with error {:?}; \
             look for a leftover service or data directory of that name",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        )),
    }
}

fn data_dir(instance: &Instance) -> PathBuf {
    PathBuf::from(std::env::var_os("ProgramData").expect("ProgramData is set"))
        .join(instance.name())
}

// WiX closes the app by image name across install folders. Use another
// program the uninstaller waits for so the MSI test cannot end this one.
const WAIT_FIXTURE: &str = "syspilot-tune.exe";

#[test]
fn installer_does_not_close_the_uninstall_wait_fixture() {
    let installer = include_str!("../../../installer/syspilot.wxs");
    let target = format!("Target=\"{WAIT_FIXTURE}\"");
    assert!(
        !installer.contains(&target),
        "(uninstall wait fixture): expected an image outside the installer close targets | received: {target}"
    );
}

/// A folder under the temp directory that holds a copy of the executable
/// and, as a stand-in for the app, a renamed copy of `ping.exe`.
/// Removed on drop.
struct InstalledFolder(PathBuf);

impl InstalledFolder {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("SysPilot-Test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("the temp directory is writable");
        // Owned from here, so a copy that fails still removes the folder.
        let mut folder = Self(path);
        // The spelling the system gives a running program's path: long names
        // and no `\\?\` prefix, which `canonicalize` adds.
        let long = std::fs::canonicalize(&folder.0).expect("the folder exists");
        folder.0 = PathBuf::from(long.to_string_lossy().trim_start_matches(r"\\?\"));
        let system = PathBuf::from(std::env::var_os("SystemRoot").expect("SystemRoot is set"));
        std::fs::copy(EXECUTABLE, folder.0.join("syspilot-svc.exe")).expect("copy the executable");
        std::fs::copy(system.join(r"System32\PING.EXE"), folder.0.join(WAIT_FIXTURE))
            .expect("copy ping.exe");
        folder
    }

    /// Starts the stand-in for the app. It pings forever, so it lives until
    /// the test ends it (or drops the returned run, which kills it).
    fn start_app(&self) -> ConsoleRun {
        use std::os::windows::process::CommandExt;
        let child = Command::new(self.0.join(WAIT_FIXTURE))
            .args(["-t", "127.0.0.1"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .expect("the stand-in for the app starts");
        ConsoleRun::new(child)
    }

    /// Runs `uninstall` from the copy of the executable in this folder.
    fn uninstall(&self, instance: &Instance, flags: &[&str]) -> Output {
        run_uninstall(&self.0, instance.name(), flags)
            .unwrap_or_else(|error| panic!("{}", start_failure(&error)))
    }

    /// Starts the same `uninstall` on a thread and returns where its output
    /// arrives, so that the test can look at a command that has not returned.
    /// The thread outlives a test that fails first, which then ends the
    /// stand-in for the app and so lets the command return.
    fn start_uninstall(
        &self,
        instance: &Instance,
        flags: &[&str],
    ) -> mpsc::Receiver<std::io::Result<Output>> {
        let folder = self.0.clone();
        let name = instance.name().to_owned();
        let flags: Vec<String> = flags.iter().map(|flag| (*flag).to_owned()).collect();
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let flags: Vec<&str> = flags.iter().map(String::as_str).collect();
            let _ = sender.send(run_uninstall(&folder, &name, &flags));
        });
        receiver
    }
}

/// Runs `uninstall` from the copy of the executable in `folder`.
fn run_uninstall(folder: &Path, instance: &str, flags: &[&str]) -> std::io::Result<Output> {
    Command::new(folder.join("syspilot-svc.exe"))
        .args(["--instance", instance, "uninstall"])
        .args(flags)
        .output()
}

impl Drop for InstalledFolder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const PROFILE_HEADER: &str = "schema = 1\n\n";

/// A custom action that keeps the scratch value `Kept` at 1.
fn keep_value_action(scratch: &Scratch, scope: &str) -> String {
    format!(
        "[[custom]]\nid = \"custom.keep-{scope}\"\ntitle = \"Keep the {scope} scratch value\"\n\
         action = {{ registry = {{ scope = \"{scope}\", key = '{}', name = \"Kept\", data = {{ dword = 1 }} }} }}\n",
        scratch.key
    )
}

#[test]
fn console_run_enforces_a_profile_and_refuses_standard_users() {
    require_elevation();
    let instance = Instance::named("SysPilot-Test.console").unwrap();
    let scratch = Scratch::machine("console");
    // A value that exists before, so that turning the action off has
    // something to put back.
    scratch.write("Kept", 7);
    let _ = run(&instance, &["uninstall"]);
    let _uninstalled = Uninstalled(&instance);

    let child = Command::new(EXECUTABLE)
        .args(["--instance", instance.name(), "run"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|error| panic!("{}", start_failure(&error)));
    let mut console = ConsoleRun::new(child);
    let connectable = || Client::connect(&instance).is_ok();
    wait_until_or("the console run to accept connections", || console.exited(), connectable);

    let status = succeed(&instance, &["status"]);
    assert!(status.starts_with("SysPilot-Test.console"), "{status}");
    assert!(status.contains("(console, up "), "{status}");

    // A second copy must not start.
    let second = run(&instance, &["run"]);
    assert!(!second.status.success());
    let complaint = String::from_utf8_lossy(&second.stderr);
    assert!(complaint.contains("already running"), "{complaint}");

    let profile_text = format!("{PROFILE_HEADER}{}", keep_value_action(&scratch, "machine"));
    let profile = ProfileFile::write("console", &profile_text);
    let applied = succeed(&instance, &["apply", profile.path()]);
    assert!(applied.contains("1 custom action"), "{applied}");
    assert_eq!(
        scratch.read("Kept"),
        Some(RegValue::from_dword(1)),
        "(scratch value `Kept` after apply): expected the profile's 1"
    );

    // Something else changes the value: it is put back.
    scratch.write("Kept", 0);
    wait_until_or(
        "the changed value to be restored",
        || console.exited(),
        || scratch.read("Kept") == Some(RegValue::from_dword(1)),
    );
    let history = succeed(&instance, &["history"]);
    assert!(history.contains("restored") && history.contains("custom.keep-machine"), "{history}");
    let list = succeed(&instance, &["list", "--enabled"]);
    assert!(list.starts_with("custom.keep-machine  on  Keep the machine scratch value"), "{list}");
    assert!(succeed(&instance, &["export"]).contains("custom.keep-machine"));

    // The same user without elevation may look but not touch.
    {
        let _standard_user = StandardUser::impersonate();
        let mut client = Client::connect(&instance).unwrap_or_else(|error| {
            panic!("(pipe as a standard user): expected a connection | received: {error:?}")
        });
        assert!(
            !client.welcome().elevated,
            "(filtered token): expected it not treated as elevated | received: elevated"
        );
        client.status().expect("(status as a standard user): expected it open to everyone");
        for request in [Request::SetProfile(Profile::default()), Request::Profile] {
            match client.request(&request) {
                Err(ClientError::Refused(error)) => assert_eq!(
                    error.code,
                    ErrorCode::AccessDenied,
                    "(error code for {request:?}): expected AccessDenied"
                ),
                other => panic!("expected AccessDenied for {request:?} | received: {other:?}"),
            }
        }
    }
    assert_eq!(
        scratch.read("Kept"),
        Some(RegValue::from_dword(1)),
        "the refused request changed nothing"
    );

    // Turning it off restores the value from before.
    let empty = ProfileFile::write("console-empty", "schema = 1\n");
    succeed(&instance, &["apply", empty.path()]);
    assert_eq!(
        scratch.read("Kept"),
        Some(RegValue::from_dword(7)),
        "(scratch value `Kept` after an empty profile): expected the 7 from before"
    );

    let mut client = Client::connect(&instance).unwrap_or_else(|error| {
        panic!("(pipe before shutdown): expected a connection | received: {error:?}")
    });
    if let Err(error) = client.command(&Request::Shutdown) {
        panic!("(shutdown request): expected it accepted | received: {error:?}");
    }
    let exit = console.wait_for_exit(PATIENCE);
    assert!(
        exit.success(),
        "(console run after shutdown): expected exit success | received: {exit}; error output: {:?}",
        console.printed()
    );

    let removed = succeed(&instance, &["uninstall"]);
    assert!(removed.contains("wasn't installed as a service"), "{removed}");
    assert!(!data_dir(&instance).exists(), "the data directory was left behind");
}

#[test]
fn installed_service_enforces_restores_and_uninstalls_without_a_trace() {
    require_elevation();
    let instance = Instance::named("SysPilot-Test").unwrap();
    let machine = Scratch::machine("service");
    let user = Scratch::user("service");
    // The command writes to a key of its own: `reg delete /v` leaves the
    // key behind, which must not be mistaken for a failed registry revert.
    let command = Scratch::machine("service-command");
    // Clears what an interrupted earlier run may have left installed.
    succeed(&instance, &["uninstall"]);
    let _uninstalled = Uninstalled(&instance);
    assert!(!machine.exists() && !user.exists(), "scratch keys from an earlier run remain");

    let installed = succeed(&instance, &["install"]);
    assert_eq!(
        installed.trim(),
        "SysPilot-Test service installed and running.",
        "(first `install`): expected the service installed and running"
    );
    let status = succeed(&instance, &["status"]);
    assert!(status.contains("(service, up "), "{status}");

    // A machine setting, a setting of the signed-in user, and a command run
    // as LocalSystem that has an undo.
    let reg_exe = r"%SystemRoot%\System32\reg.exe";
    let command_key = format!(r"HKLM\{}", command.key);
    let profile_text = format!(
        "{PROFILE_HEADER}{}{}[[custom]]\nid = \"custom.command\"\ntitle = \"Write through a command\"\n\
         triggers = [\"boot\"]\n\
         action = {{ command = {{ apply = {{ program = '{reg_exe}', args = [\"add\", '{command_key}', \"/v\", \"FromCommand\", \"/t\", \"REG_DWORD\", \"/d\", \"5\", \"/f\"] }}, \
         undo = {{ program = '{reg_exe}', args = [\"delete\", '{command_key}', \"/v\", \"FromCommand\", \"/f\"] }}, \
         run-as = \"system\", timeout-secs = 30 }} }}\n",
        keep_value_action(&machine, "machine"),
        keep_value_action(&user, "user"),
    );
    let profile = ProfileFile::write("service", &profile_text);
    succeed(&instance, &["apply", profile.path()]);
    assert_eq!(
        machine.read("Kept"),
        Some(RegValue::from_dword(1)),
        "(machine scratch value `Kept` after apply): expected the profile's 1"
    );
    // Per-user settings reach users with an interactive session. A test run
    // from a service session (continuous integration) has none; the
    // setting then waits for a logon and is reported as can't check.
    let own_sid = process_user_sid().expect("the test user has a SID");
    if WinSessions.interactive_user_sids().contains(&own_sid) {
        assert_eq!(
            user.read("Kept"),
            Some(RegValue::from_dword(1)),
            "the signed-in user's hive was not written"
        );
    } else {
        assert_eq!(user.read("Kept"), None, "a hive without a session was written");
        let list = succeed(&instance, &["list"]);
        assert!(list.contains("custom.keep-user     on (can't check)"), "{list}");
    }
    wait_until("the command to have run", || {
        command.read("FromCommand") == Some(RegValue::from_dword(5))
    });

    // Installing again updates the registration and keeps it running.
    let updated = succeed(&instance, &["install"]);
    assert_eq!(
        updated.trim(),
        "SysPilot-Test service updated and running.",
        "(second `install`): expected the registration updated and the service running"
    );

    // Something keeps changing the value. It is restored a few times, then
    // the service stops fighting and reports the conflict.
    let contested = || succeed(&instance, &["list"]).contains("contested");
    for _ in 0..6 {
        if contested() {
            break;
        }
        machine.write("Kept", 0);
        wait_until("the value to be restored or reported as contested", || {
            machine.read("Kept") == Some(RegValue::from_dword(1)) || contested()
        });
    }
    assert!(contested(), "{}", succeed(&instance, &["list"]));
    assert_eq!(
        machine.read("Kept"),
        Some(RegValue::from_dword(0)),
        "a contested value is left alone"
    );
    let history = succeed(&instance, &["history"]);
    assert!(history.contains("restored") && history.contains("contested"), "{history}");

    let removed = succeed(&instance, &["uninstall"]);
    assert!(removed.contains("service removed and settings put back"), "{removed}");
    assert!(!machine.exists(), "the machine scratch key was not restored to absent");
    assert!(!user.exists(), "the user scratch key was not restored to absent");
    assert_eq!(command.read("FromCommand"), None, "the command's undo did not run");
    assert!(!data_dir(&instance).exists(), "the data directory was left behind");
    let gone = run(&instance, &["status"]);
    assert!(!gone.status.success());
    assert!(String::from_utf8_lossy(&gone.stderr).contains("isn't running"));
    // Removing what is not there is not an error.
    succeed(&instance, &["uninstall"]);
}

/// A standard user can read `logs`, so one can hold a file in it open
/// without delete sharing. Deleting the data then failed `uninstall` after
/// the service was gone, and the installer rolled back with no way to put
/// the service back.
#[test]
fn uninstall_reports_data_a_user_holds_open_and_still_succeeds() {
    use std::os::windows::fs::OpenOptionsExt;
    /// `FILE_SHARE_READ | FILE_SHARE_WRITE`: everything but delete.
    const SHARE_NOT_DELETE: u32 = 0x1 | 0x2;
    require_elevation();
    let instance = Instance::named("SysPilot-Test.held").unwrap();
    let _uninstalled = Uninstalled(&instance);
    let logs = data_dir(&instance).join("logs");
    std::fs::create_dir_all(&logs).expect("the data directory is writable");
    let log = logs.join("held.csv");
    std::fs::write(&log, "time\n").expect("the log is writable");
    let held = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(SHARE_NOT_DELETE)
        .open(&log)
        .expect("the log opens");

    let output = run(&instance, &["uninstall", "--keep-tweaks"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "(uninstall): expected success | received: {output:?}");
    assert!(
        stdout.contains("Some data couldn't be removed"),
        "(uninstall): expected a note about the data left | received: {stdout:?}"
    );
    assert!(log.is_file(), "(held log): expected it kept | received: gone");

    // Once nothing holds it, a second removal finishes the job.
    drop(held);
    succeed(&instance, &["uninstall", "--keep-tweaks"]);
    assert!(!data_dir(&instance).exists(), "the data directory was left behind");
}

#[test]
fn uninstall_waits_for_the_programs_of_its_folder_only_when_asked() {
    require_elevation();
    let instance = Instance::named("SysPilot-Test.waits").unwrap();
    let folder = InstalledFolder::new("waits");

    // Not asked: it returns with the app still running, and says nothing.
    // This first run also gets the copy of the executable past the first-run
    // scan, so that the second starts quickly.
    let mut app = folder.start_app();
    let plain = folder.uninstall(&instance, &[]);
    let stderr = String::from_utf8_lossy(&plain.stderr);
    assert!(plain.status.success(), "(uninstall): expected success | received: {plain:?}");
    assert_eq!(stderr, "", "(uninstall): expected nothing on stderr | received: {stderr:?}");
    let state = app.child.try_wait().expect("the stand-in can be asked");
    assert_eq!(state, None, "(uninstall): expected the app still running | received: {state:?}");
    drop(app);

    // Asked: it must not return while the app lives, and returns once the
    // app has ended. The app lives until this test ends it, so a command that
    // doesn't wait returns at once and fails the first check, and one that
    // looks only after the end finds nothing to wait for and prints nothing,
    // which fails the last. The command prints nothing before it returns, so
    // the proof that it has reached its wait is that it has not returned after
    // a hold that is long for a command with so little to do.
    const HOLD: Duration = Duration::from_secs(1);
    let mut app = folder.start_app();
    let waiting = folder.start_uninstall(&instance, &["--wait-for-processes"]);
    match waiting.recv_timeout(HOLD) {
        Err(mpsc::RecvTimeoutError::Timeout) => {}
        early => panic!(
            "(uninstall --wait-for-processes): expected it to wait while the app runs, for {HOLD:?} | received: {early:?}"
        ),
    }
    let state = app.child.try_wait().expect("the stand-in can be asked");
    assert_eq!(
        state, None,
        "(stand-in app): expected it running while waited for | received: {state:?}"
    );
    drop(app);

    let waited = waiting
        .recv_timeout(PATIENCE)
        .unwrap_or_else(|error| {
            panic!(
                "(uninstall --wait-for-processes): expected it to return within {PATIENCE:?} of the app ending | received: {error}"
            )
        })
        .unwrap_or_else(|error| panic!("{}", start_failure(&error)));
    let stderr = String::from_utf8_lossy(&waited.stderr);
    assert!(waited.status.success(), "(uninstall): expected success | received: {waited:?}");
    assert!(
        stderr.starts_with("Waited ")
            && stderr.trim_end().ends_with(" s for the SysPilot programs in this folder to exit."),
        "(uninstall --wait-for-processes): expected `Waited N s for the SysPilot programs in this folder to exit.` on stderr | received: {stderr:?}"
    );
}

#[test]
fn a_start_blocked_by_app_control_names_the_cause_and_the_remedy() {
    let blocked = std::io::Error::from_raw_os_error(APP_CONTROL_BLOCK);
    let message = start_failure(&blocked);
    for part in ["Windows App Control", "os error 4551", "touch crates/svc/src/main.rs"] {
        assert!(
            message.contains(part),
            "(start failure 4551): expected the message to contain {part:?} | received: {message}"
        );
    }
}

#[test]
fn a_command_blocked_by_app_control_names_the_cause_and_the_remedy() {
    // What `install` prints when the service control manager's start is
    // blocked, and when the service stopped again without a reason of its own.
    let blocked = "install the service: Uma politica bloqueou este arquivo. (os error 4551)";
    let stopped = "The service stopped right after starting. Windows reported: x (os error 1067).";
    for stderr in [blocked, stopped] {
        let message = command_failure(&["install"], "exit code: 1", "", stderr);
        for part in ["Windows App Control may have blocked", "touch crates/svc/src/main.rs", stderr]
        {
            assert!(
                message.contains(part),
                "(command failure with {stderr:?}): expected {part:?} | received: {message}"
            );
        }
    }
}

#[test]
fn a_command_that_fails_otherwise_does_not_blame_app_control() {
    let message = command_failure(&["list"], "exit code: 1", "", "the profile is invalid");
    assert!(
        message.starts_with("(`list`): expected success | received: exit code: 1")
            && message.contains("the profile is invalid")
            && !message.contains("App Control"),
        "(command failure): expected the plain failure without a mention of App Control | received: {message}"
    );
}

/// A console child that prints `text` on its error output and exits with `code`.
fn child_that_prints_and_exits(text: &str, code: u32) -> ConsoleRun {
    let child = Command::new("cmd.exe")
        .args(["/c", &format!("echo {text}>&2 & exit {code}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("cmd.exe starts");
    ConsoleRun::new(child)
}

/// A console child that does nothing for about a minute.
fn child_that_keeps_running() -> ConsoleRun {
    let child = Command::new(std::env::var_os("SystemRoot").map_or_else(
        || PathBuf::from("ping.exe"),
        |root| PathBuf::from(root).join(r"System32\PING.EXE"),
    ))
    .args(["-n", "60", "127.0.0.1"])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::piped())
    .spawn()
    .expect("ping.exe starts");
    ConsoleRun::new(child)
}

#[test]
fn a_console_child_that_exited_reports_its_status_and_what_it_printed() {
    let mut child = child_that_prints_and_exits("refused to start", 3);
    let mut reported = None;
    wait_until("the child to exit", || {
        reported = child.exited();
        reported.is_some()
    });
    let reported = reported.expect("the child exited");
    for part in ["expected it running", "exit code: 3", "refused to start"] {
        assert!(
            reported.contains(part),
            "(exited console child): expected {part:?} | received: {reported}"
        );
    }
}

#[test]
fn a_console_child_that_runs_reports_nothing_and_is_ended_on_drop() {
    let mut child = child_that_keeps_running();
    assert_eq!(child.exited(), None, "(running console child): expected nothing to report");
    let id = child.child.id();
    drop(child);
    let probe = Command::new("tasklist.exe")
        .args(["/FI", &format!("PID eq {id}"), "/NH"])
        .output()
        .expect("tasklist.exe starts");
    let listing = String::from_utf8_lossy(&probe.stdout);
    assert!(
        !listing.contains("PING.EXE"),
        "(console child after drop): expected process {id} ended | received: {listing}"
    );
}

#[test]
fn waiting_for_a_child_that_exits_returns_how_it_exited() {
    let mut child = child_that_prints_and_exits("done", 0);
    let status = child.wait_for_exit(Duration::from_secs(20));
    assert!(status.success(), "(console child): expected exit success | received: {status}");
}

#[test]
#[should_panic(expected = "expected it to exit within 200ms | received: still running, killed")]
fn waiting_for_a_child_that_does_not_exit_kills_it_and_fails() {
    let mut child = child_that_keeps_running();
    child.wait_for_exit(Duration::from_millis(200));
}

#[test]
#[should_panic(expected = "(waiting for the thing): expected it to happen | received: it is gone")]
fn a_wait_ends_at_once_when_what_is_waited_for_cannot_come_any_more() {
    // Ignoring the abort would end in the timeout's message instead.
    wait_until_or("the thing", || Some("it is gone".into()), || false);
}

#[test]
fn a_wait_ends_when_the_condition_holds_before_anything_aborts() {
    let mut asked = 0;
    wait_until_or(
        "the third look",
        || None,
        || {
            asked += 1;
            asked == 3
        },
    );
    assert_eq!(asked, 3, "(condition looks): expected the wait to stop as it held");
}

#[test]
fn a_cleanup_that_cannot_start_or_fails_is_described_and_one_that_worked_is_not() {
    use std::os::windows::process::ExitStatusExt;
    let instance = Instance::named("SysPilot-Test.cleanup").unwrap();
    let output = |code: u32, stderr: &str| Output {
        status: ExitStatus::from_raw(code),
        stdout: Vec::new(),
        stderr: stderr.as_bytes().to_vec(),
    };
    assert_eq!(cleanup_problem(&instance, &Ok(output(0, ""))), None);

    let failed = cleanup_problem(&instance, &Ok(output(1, "access denied"))).expect("a failure");
    for part in ["SysPilot-Test.cleanup", "expected `uninstall` to succeed", "access denied"] {
        assert!(
            failed.contains(part),
            "(cleanup that failed): expected {part:?} | received: {failed}"
        );
    }

    let blocked = std::io::Error::from_raw_os_error(APP_CONTROL_BLOCK);
    let unstarted = cleanup_problem(&instance, &Err(blocked)).expect("a spawn failure");
    for part in ["SysPilot-Test.cleanup", "Windows App Control", "os error 4551"] {
        assert!(
            unstarted.contains(part),
            "(cleanup that could not start): expected {part:?} | received: {unstarted}"
        );
    }
}

#[test]
fn a_start_that_fails_otherwise_shows_the_plain_error() {
    // ERROR_FILE_NOT_FOUND
    let missing = std::io::Error::from_raw_os_error(2);
    let message = start_failure(&missing);
    assert!(
        message.starts_with("(syspilot-svc.exe): expected it to start | received: ")
            && message.contains("os error 2")
            && !message.contains("App Control"),
        "(start failure 2): expected the plain error without a mention of App Control | received: {message}"
    );
}
#[test]
fn uninstall_keeps_unreadable_process_originals_for_retry() {
    require_elevation();
    let instance = Instance::named("SysPilot-Test.process-uninstall").unwrap();
    succeed(&instance, &["uninstall", "--keep-tweaks"]);
    let _uninstalled = Uninstalled(&instance);
    succeed(&instance, &["install", "--no-start"]);
    let journal = data_dir(&instance).join("state").join("process-rules.state");
    std::fs::create_dir_all(journal.parent().unwrap()).unwrap();
    std::fs::write(&journal, "damaged process journal").unwrap();

    let output = run(&instance, &["uninstall"]);
    let retained = std::fs::read_to_string(&journal).ok();
    if retained.is_some() {
        std::fs::remove_file(journal).unwrap();
    }
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && error.contains("process-rules.state"),
        "(uninstall with damaged process journal): expected the journal error | received: {output:?}"
    );
    assert_eq!(retained.as_deref(), Some("damaged process journal"));
}
