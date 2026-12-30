//! Installs, updates and removes the installer on this machine, as a test
//! instance, and fails if anything is wrong or left behind.
//!
//! Builds two packages of the instance `SysPilot-Test.msi` from the existing
//! release build (the built version and one above it) and goes through what a
//! user's machine goes through:
//!
//! 1. installing over what the 0.1 script installer left;
//! 2. updating while the app is open, keeping the profile;
//! 3. removing, which must restore the settings and leave no service, file,
//!    data, shortcut, preferences or Installed apps entry.
//!
//! The test instance has its own folder, service and upgrade code, so an
//! installed SysPilot is not touched. The only setting it enforces is a
//! scratch registry value under `HKLM\Software\SysPilot-Test`.

use std::fmt::Display;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::bounded::{Bounded, system32};
use crate::elevation::require_elevation;
use crate::leftovers::{installer_folder_findings, leftover_names};
use crate::msi::{Sequence, downgrade_refusal};
use crate::package::{self, Built, Options, release_directory, service_version};
use crate::processes::{self, ProcessInfo};
use crate::sha256::sha256_file_hex;
use crate::utf16::decode_utf16_le;
use crate::{diagnostics, registry, services, window};

const INSTANCE: &str = "SysPilot-Test.msi";
const SCRATCH_KEY: &str = r"SOFTWARE\SysPilot-Test\Msi";

/// How long the whole test may take. It ends every process the test started:
/// a CI step's own timeout does not end a step whose children still run, and
/// a run that hung that way was held for 28 minutes and kept no logs (#136).
pub const TEST_SECONDS: u64 = 600;

/// How long one msiexec run may take. Each takes seconds; one past this has
/// hung, and failing then keeps the logs that say where (#136). A hang, its
/// clean-up removals and the rest of the clean-up fit in the CI step's 15
/// minutes, so the failure reaches the log.
const INSTALLER_LIMIT: Duration = Duration::from_secs(180);
const CLEANUP_LIMIT: Duration = Duration::from_secs(120);

/// How long one `apply` or `export` may take: each is one request to the
/// installed service, and one past this is waiting on it.
const SERVICE_LIMIT: Duration = Duration::from_secs(60);

/// How long the app may take to show its window. The first start opens in
/// under a second on the runners; the one after the update, which rewrote
/// every library, takes up to 6 s, and once took over 40 s with its main
/// thread waiting for Windows to read a page of a just-installed library
/// (#251). The wait ends as soon as the window shows, so a longer limit costs
/// nothing on a start that goes well.
const APP_OPEN_LIMIT: Duration = Duration::from_secs(120);

/// A start slower than this is reported as a CI warning, so a slow tail stays
/// visible without failing the run.
const APP_OPEN_WARN: Duration = Duration::from_secs(10);

/// "A fatal error", which is how the package refuses to replace a newer one.
const ERROR_INSTALL_FAILURE: i32 = 1603;
const ERROR_UNKNOWN_PRODUCT: i32 = 1605;

const ENGLISH: &str = "A newer version of SysPilot-Test.msi is already installed.";
const PORTUGUESE: &str = "Uma versão mais recente do SysPilot-Test.msi já está instalada.";
const SPANISH: &str = "Ya hay instalada una versión más reciente de SysPilot-Test.msi.";
const FRENCH: &str = "Une version plus récente de SysPilot-Test.msi est déjà installée.";

/// What the package says to a user whose regional format has each language.
const REFUSALS: [(u32, &str); 9] = [
    (1033, ENGLISH),
    (1046, PORTUGUESE),
    (2070, PORTUGUESE),
    (1031, ENGLISH),
    (1034, SPANISH),
    (3082, SPANISH),
    (2058, SPANISH),
    (1036, FRENCH),
    (3084, FRENCH),
];

const PROFILE: &str = r#"schema = 1
updates = "automatic"

[[custom]]
id = "custom.package-test"
title = "Package test value"
action = { registry = { scope = "machine", key = 'SOFTWARE\SysPilot-Test\Msi', name = "Kept", data = { dword = 1 } } }
"#;

/// Fails unless `received` is `expected`; an empty text is shown as "nothing".
fn check<T: PartialEq + Display>(what: &str, expected: T, received: T) -> Result<(), String> {
    if expected == received {
        println!("ok  {what}");
        return Ok(());
    }
    let shown = |value: T| {
        let text = value.to_string();
        if text.is_empty() { "nothing".to_owned() } else { text }
    };
    Err(format!("({what}): expected {} | received: {}", shown(expected), shown(received)))
}

/// [`check`] for file names and paths, which Windows compares without case.
fn check_path(what: &str, expected: &str, received: &str) -> Result<(), String> {
    if expected.to_lowercase() == received.to_lowercase() {
        println!("ok  {what}");
        return Ok(());
    }
    check(what, expected, received)
}

/// The version after `version`: its last number one higher.
fn next_version(version: &str) -> Result<String, String> {
    let next = version.rsplit_once('.').and_then(|(start, last)| {
        Some(format!("{start}.{}", last.parse::<u32>().ok()?.checked_add(1)?))
    });
    next.ok_or_else(|| format!("(version): expected X.Y.Z | received: {version}"))
}

/// The processes of `now` that were not there in `earlier`.
fn started_since(earlier: &[ProcessInfo], now: &[ProcessInfo]) -> Vec<String> {
    now.iter()
        .filter(|process| {
            !earlier.iter().any(|old| old.id == process.id && old.created == process.created)
        })
        .map(|process| format!("{} ({})", process.name, process.id))
        .collect()
}

/// Whether `path` is inside `folder`, in any case.
fn is_inside(path: &Path, folder: &Path) -> bool {
    let prefix = format!(r"{}\", folder.display()).to_lowercase();
    path.display().to_string().to_lowercase().starts_with(&prefix)
}

/// The places the test instance uses, and how it went so far.
struct PackageTest {
    folder: PathBuf,
    data: PathBuf,
    preferences: PathBuf,
    shortcut: PathBuf,
    logs: PathBuf,
    /// The Installed apps entry of the 0.1 script installer.
    script_entry: String,
    /// The app, once it was started.
    app: Option<Child>,
    /// Set when a run didn't end in time, so the clean-up first ends what the
    /// stuck installation may be waiting on.
    hung: bool,
}

impl PackageTest {
    fn new(repository: &Path) -> Result<Self, String> {
        let folder_of = |name: &str| {
            std::env::var_os(name).map(PathBuf::from).ok_or_else(|| {
                format!("(environment): expected {name} to be set | received: unset")
            })
        };
        let program_data = folder_of("ProgramData")?;
        Ok(Self {
            folder: folder_of("ProgramFiles")?.join(INSTANCE),
            data: program_data.join(INSTANCE),
            preferences: folder_of("LOCALAPPDATA")?.join(INSTANCE),
            shortcut: program_data
                .join(r"Microsoft\Windows\Start Menu\Programs")
                .join(format!("{INSTANCE}.lnk")),
            logs: repository.join(r"target\package-test"),
            script_entry: format!(
                r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{INSTANCE}"
            ),
            app: None,
            hung: false,
        })
    }

    /// Runs Windows Installer without a window and fails unless it exits with
    /// `expected`: 0, or the code of a refusal the test provokes.
    fn installer(
        &mut self,
        step: &str,
        mode: &str,
        package: &Path,
        expected: i32,
    ) -> Result<(), String> {
        let log = self.logs.join(format!("{step}.log"));
        let mut command = msiexec(mode, package)?;
        command.arg("/l*v").arg(&log);
        let what = format!("{step}, see {}", log.display());
        let run = Bounded { what: &what, limit: INSTALLER_LIMIT }.status(&mut command);
        let code = run.inspect_err(|_| self.hung = true)?;
        if code != expected {
            return Err(format!(
                "({step}): expected msiexec to exit with {expected} | received: {code}, see {}",
                log.display()
            ));
        }
        println!("ok  {step}");
        Ok(())
    }

    /// Runs a command of the installed service program and returns the lines
    /// it printed.
    fn service_command(&mut self, verb: &str, file: Option<&Path>) -> Result<Vec<String>, String> {
        let mut command = Command::new(self.folder.join("syspilot-svc.exe"));
        command.args(["--instance", INSTANCE, verb]).args(file).stdin(Stdio::null());
        let what = format!("service {verb}");
        let run = Bounded { what: &what, limit: SERVICE_LIMIT }.output(&mut command);
        let captured = run.inspect_err(|_| self.hung = true)?;
        if captured.code != 0 {
            return Err(format!(
                "({verb}): expected exit code 0 | received: {}, {}",
                captured.code,
                captured.lines().join(" ")
            ));
        }
        Ok(captured.lines())
    }

    /// Starts the installed app and waits until it shows its window, which is
    /// when it holds its files open. An app that ends first or shows none
    /// fails the test here, not at the removal that then finds it running,
    /// and the message says what the app was doing.
    fn open_app(&mut self) -> Result<(), String> {
        let path = self.folder.join("syspilot.exe");
        let child = Command::new(&path)
            .args(["--instance", INSTANCE])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| format!("(app): cannot start {}: {error}", path.display()))?;
        let app = self.app.insert(child);
        let started = Instant::now();
        let received = loop {
            if let Ok(Some(status)) = app.try_wait() {
                break format!("it ended with exit code {}", status.code().unwrap_or(-1));
            }
            let took = started.elapsed();
            if window::find_main_window(app.id()).is_some() {
                if took > APP_OPEN_WARN {
                    println!(
                        "::warning title=Slow app start::The app showed its window after {:.1} s (#251).",
                        took.as_secs_f64()
                    );
                }
                // The modules of a start that went well, for a later one that
                // shows no window to be compared with (#251).
                println!(
                    "ok  app open after {:.1} s ({})",
                    took.as_secs_f64(),
                    diagnostics::module_summary(app.id())
                );
                return Ok(());
            }
            if took >= APP_OPEN_LIMIT {
                break format!("no window in {} s", APP_OPEN_LIMIT.as_secs());
            }
            thread::sleep(Duration::from_millis(100));
        };
        Err(format!(
            "(app window): expected a visible SysPilot window within {} s | received: {received}; {}",
            APP_OPEN_LIMIT.as_secs(),
            diagnostics::describe(app, INSTANCE, &self.logs).join("; ")
        ))
    }

    fn app_has_ended(&mut self) -> bool {
        self.app.as_mut().is_none_or(|app| app.try_wait().is_ok_and(|status| status.is_some()))
    }

    /// The ids of the processes that run from the installed folder, whatever
    /// their name.
    fn installed_processes(&self) -> Result<Vec<u32>, String> {
        Ok(processes::snapshot()?
            .into_iter()
            .map(|process| process.id)
            .filter(|id| {
                processes::executable(*id).is_some_and(|path| is_inside(&path, &self.folder))
            })
            .collect())
    }

    fn check_service_runs(&self, when: &str) -> Result<(), String> {
        let service = services::query(INSTANCE)?;
        let state = service.as_ref().map_or("not installed", |service| service.state);
        check(&format!("service after {when}"), "Running", state)?;
        check("service start type automatic", true, service.is_some_and(|it| it.automatic))
    }

    fn check_entry(&self, version: &str) -> Result<(), String> {
        let entries = registry::installed_entries(INSTANCE);
        check("entries in Installed apps", 1, entries.len())?;
        check("version in Installed apps", version, &entries[0].version)?;
        check_path(
            "installed location",
            &format!(r"{}\", self.folder.display()),
            &entries[0].location,
        )
    }

    /// 1. Installing over what the script installer of 0.1 left: its two
    ///    scripts, its own Installed apps entry, and files Windows Installer
    ///    has no record of.
    fn install(&mut self, first: &Built, version: &str) -> Result<(), String> {
        for (file, text) in [
            ("install.ps1", "# left by the script installer"),
            ("uninstall.ps1", "# left by the script installer"),
            ("README.md", "an older text"),
            (r"left-by-0.1\a-file.txt", "a file no package knows"),
        ] {
            write_file(&self.folder.join(file), text)?;
        }
        fs::create_dir_all(self.folder.join("en-us")).map_err(|error| error.to_string())?;
        registry::set_text(&self.script_entry, "DisplayName", INSTANCE)?;

        self.installer("install", "/i", &first.package, 0)?;
        self.check_service_runs("install")?;
        check("start menu shortcut", true, self.shortcut.exists())?;
        check("script installer left", false, self.folder.join("install.ps1").exists())?;
        check("script uninstaller left", false, self.folder.join("uninstall.ps1").exists())?;
        let hash = |folder: &Path| {
            let file = folder.join("README.md");
            sha256_file_hex(&file)
                .map_err(|error| format!("(README.md): cannot read {}: {error}", file.display()))
        };
        check("older file replaced", hash(&first.stage)?, hash(&self.folder)?)?;
        let modules = |folder: &Path| leftover_names(&folder.join("pawnio-modules")).join(", ");
        check_path("PawnIO modules installed", &modules(&first.stage), &modules(&self.folder))?;
        self.check_entry(version)
    }

    /// 2. An update, with a profile to keep and the app open.
    fn update(&mut self, first: &Built, second: &Built, version: &str) -> Result<(), String> {
        let profile = self.logs.join("profile.toml");
        write_file(&profile, PROFILE)?;
        self.service_command("apply", Some(&profile))?;
        let kept = || registry::dword(SCRATCH_KEY, "Kept").unwrap_or(0);
        check("setting applied", 1, kept())?;
        write_file(&self.preferences.join("app.toml"), "level = \"advanced\"\n")?;
        self.open_app()?;

        self.installer("update", "/i", &second.package, 0)?;
        check("app closed by the update", true, self.app_has_ended())?;
        self.check_service_runs("update")?;
        self.check_entry(version)?;
        let exported = self.service_command("export", None)?.join("\n");
        check("update mode kept", true, exported.contains("updates = \"automatic\""))?;
        check("custom action kept", true, exported.contains("custom.package-test"))?;
        check("setting still applied", 1, kept())?;

        self.installer("older-package", "/i", &first.package, ERROR_INSTALL_FAILURE)?;
        // Whichever language this PC has, the refusal is one of the sentences
        // and not the name of the property that holds it. The log also
        // records the property being set, so only the message itself counts.
        let log = fs::read(self.logs.join("older-package.log")).unwrap_or_default();
        let log = decode_utf16_le(&log);
        let said = [ENGLISH, PORTUGUESE, SPANISH, FRENCH]
            .iter()
            .any(|sentence| log.contains(&format!("Product: {INSTANCE} -- {sentence}")));
        check("older package refused with its sentence", true, said)
    }

    /// 3. Removal, again with the app open.
    fn remove(&mut self, second: &Built) -> Result<(), String> {
        self.open_app()?;
        let before = processes::snapshot()?;
        self.installer("remove", "/x", &second.package, 0)?;
        check("app closed by the removal", true, self.app_has_ended())?;
        check("service left", false, services::query(INSTANCE)?.is_some())?;
        let service_key = format!(r"SYSTEM\CurrentControlSet\Services\{INSTANCE}");
        check("service registration left", false, registry::key_exists(&service_key))?;
        check("event log source left", false, registry::key_exists(&event_source_key()))?;
        check("processes left", 0, self.installed_processes()?.len())?;
        check("files left in the install folder", "", &leftover_names(&self.folder).join(", "))?;
        // An empty folder that stays is Windows Installer failing to remove
        // it: it does not try again, so waiting here would not help. What the
        // message adds is what the installer logged about the folder, and the
        // processes that started since, to name what held it.
        check("install folder left", false, self.folder.exists()).map_err(|failure| {
            let now = processes::snapshot().unwrap_or_default();
            format!(
                "{failure} (installer log: {}; started since the removal began: {})",
                installer_folder_findings(&self.logs.join("remove.log")).join("; "),
                started_since(&before, &now).join(", ")
            )
        })?;
        check("data folder left", false, self.data.exists())?;
        check("start menu shortcut left", false, self.shortcut.exists())?;
        check("user preferences left", false, self.preferences.exists())?;
        check("entries left in Installed apps", 0, registry::installed_entries(INSTANCE).len())?;
        check("scratch setting left", false, registry::key_exists(SCRATCH_KEY))
    }

    fn run(&mut self, first: &Built, second: &Built, versions: [&str; 2]) -> Result<(), String> {
        for (language, sentence) in REFUSALS {
            for sequence in [Sequence::Ui, Sequence::Execute] {
                check(
                    &format!(
                        "refusal of an older package for language {language} in {}",
                        sequence.table()
                    ),
                    sentence,
                    &downgrade_refusal(&first.package, language, sequence)?,
                )?;
            }
        }
        self.install(first, versions[0])?;
        self.update(first, second, versions[1])?;
        self.remove(second)
    }

    fn end_installed_processes(&self) {
        for id in self.installed_processes().unwrap_or_default() {
            processes::end(id);
        }
    }

    /// Removes whatever a failed step left. What goes wrong here is a
    /// warning: it must not hide the failure that brought us here.
    fn clean_up(&mut self, packages: &[&Built]) {
        let warn = |message: String| eprintln!("warning: {message}");
        if let Some(app) = &mut self.app {
            let _ = app.kill();
        }
        if self.hung {
            // Windows Installer goes on in its own service after its client is
            // stopped, and a custom action stuck on the service or the app
            // holds it, and every removal behind it.
            self.end_installed_processes();
        }
        for built in packages {
            let package = built.package.display();
            let what = format!("clean-up removal of {package}");
            let removed = msiexec("/x", &built.package).and_then(|mut command| {
                Bounded { what: &what, limit: CLEANUP_LIMIT }.status(&mut command)
            });
            match removed {
                // That package isn't installed, which is fine here.
                Ok(0 | ERROR_UNKNOWN_PRODUCT) => {}
                Ok(code) => warn(format!("the {what} ended with {code}")),
                Err(error) => warn(error),
            }
        }
        // A service the packages could not remove, such as one a failed
        // install registered before it rolled back. Its stop is bounded: a
        // service stuck stopping may be the failure.
        if services::query(INSTANCE).is_ok_and(|service| service.is_some()) {
            service_control("stop");
            let deadline = Instant::now() + Duration::from_secs(30);
            let stopped = || {
                services::query(INSTANCE)
                    .is_ok_and(|service| service.is_none_or(|it| it.state == "Stopped"))
            };
            while !stopped() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(200));
            }
            if !stopped() {
                warn(format!("the {INSTANCE} service did not stop in 30 s; ending its processes"));
            }
            service_control("delete");
        }
        // What still runs from the install folder (service, sensors, tuner)
        // would keep the folder from being removed.
        self.end_installed_processes();
        for folder in [&self.folder, &self.data, &self.preferences] {
            if folder.exists()
                && let Err(error) = fs::remove_dir_all(folder)
            {
                warn(format!("cannot remove {}: {error}", folder.display()));
            }
        }
        let _ = fs::remove_file(&self.shortcut);
        for key in [&self.script_entry, SCRATCH_KEY, &event_source_key()] {
            if let Err(error) = registry::delete_tree(key) {
                warn(error);
            }
        }
    }
}

fn event_source_key() -> String {
    format!(r"SYSTEM\CurrentControlSet\Services\EventLog\Application\{INSTANCE}")
}

/// `msiexec <mode> <package>` without a window or a restart.
fn msiexec(mode: &str, package: &Path) -> Result<Command, String> {
    let mut command = Command::new(system32("msiexec.exe")?);
    command.arg(mode).arg(package).args(["/qn", "/norestart"]).stdin(Stdio::null());
    Ok(command)
}

/// Asks the service manager to `verb` the test instance's service. Best
/// effort, for the clean-up.
fn service_control(verb: &str) {
    if let Ok(program) = system32("sc.exe") {
        let _ = Command::new(program).args([verb, INSTANCE]).stdout(Stdio::null()).status();
    }
}

fn write_file(path: &Path, text: &str) -> Result<(), String> {
    path.parent()
        .map_or(Ok(()), fs::create_dir_all)
        .and_then(|()| fs::write(path, text))
        .map_err(|error| format!("(test set-up): cannot write {}: {error}", path.display()))
}

/// Runs the whole test in this process, with no limit on its time.
pub fn run_unbounded(repository: &Path) -> Result<(), String> {
    require_elevation("the test installs a service")?;
    let mut test = PackageTest::new(repository)?;
    fs::create_dir_all(&test.logs)
        .map_err(|error| format!("(logs): cannot create {}: {error}", test.logs.display()))?;
    let version = service_version(&release_directory(repository).join("syspilot-svc.exe"))?;
    let newer = next_version(&version)?;
    let package = |package_version: Option<&str>| {
        let options = Options {
            skip_build: true,
            instance: INSTANCE.to_owned(),
            package_version: package_version.map(str::to_owned),
            signing_thumbprint: None,
            timestamp_server: None,
        };
        package::build(repository, &options)
    };
    let first = package(None)?;
    let second = package(Some(&newer))?;
    // A package without the modules would pass every check below and leave
    // the copying, the installer's harvest and their removal to the release
    // workflow.
    if leftover_names(&first.stage.join("pawnio-modules")).is_empty() {
        return Err(
            "(pawnio-modules): expected the fetched modules in the package | received: none. Run cargo xtask fetch-modules first"
                .to_owned(),
        );
    }
    let result = test.run(&first, &second, [&version, &newer]);
    match &result {
        Ok(()) => println!("The package installs, updates and removes cleanly."),
        // Said before the clean-up, which takes a while and warns.
        Err(failure) => {
            eprintln!("{failure}");
            test.clean_up(&[&second, &first]);
        }
    }
    result
}

/// Runs the test as a process of its own that is stopped, with everything it
/// started, after `seconds`.
pub fn run(seconds: u64) -> Result<(), String> {
    let program = std::env::current_exe()
        .map_err(|error| format!("(package test): cannot find this program: {error}"))?;
    let mut command = Command::new(program);
    command.args(["test-package", "--unbounded"]);
    let bounded = Bounded { what: "package test", limit: Duration::from_secs(seconds) };
    match bounded.status(&mut command)? {
        0 => Ok(()),
        code => Err(format!("(package test): expected exit code 0 | received: {code}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_check_shows_both_values_and_nothing_for_an_empty_one() {
        assert_eq!(check("same", 1, 1), Ok(()));
        assert_eq!(
            check("files left", "", "a.txt").unwrap_err(),
            "(files left): expected nothing | received: a.txt"
        );
        assert_eq!(
            check("case", "Running", "running").unwrap_err(),
            "(case): expected Running | received: running"
        );
        assert_eq!(check_path("path", r"C:\Program Files\X", r"c:\program files\x"), Ok(()));
        assert_eq!(
            check_path("path", r"C:\X", r"C:\Y").unwrap_err(),
            r"(path): expected C:\X | received: C:\Y"
        );
    }

    #[test]
    fn the_next_version_has_a_higher_last_number() {
        assert_eq!(next_version("0.7.9").as_deref(), Ok("0.7.10"));
        assert_eq!(
            next_version("seven").unwrap_err(),
            "(version): expected X.Y.Z | received: seven"
        );
    }

    #[test]
    fn a_reused_id_counts_as_a_new_process() {
        let process = |id, created| ProcessInfo {
            id,
            name: "a.exe".to_owned(),
            created,
            processor_time: 0,
            private_bytes: 0,
            threads: Vec::new(),
        };
        let earlier = [process(4, 1), process(8, 1)];
        let now = [process(4, 1), process(8, 2), process(12, 2)];
        assert_eq!(started_since(&earlier, &now), ["a.exe (8)", "a.exe (12)"]);
    }

    #[test]
    fn a_namesake_folder_is_not_inside() {
        let folder = Path::new(r"C:\Program Files\SysPilot-Test.msi");
        assert!(is_inside(Path::new(r"c:\program files\syspilot-test.msi\a.exe"), folder));
        assert!(!is_inside(Path::new(r"C:\Program Files\SysPilot-Test.msi2\a.exe"), folder));
    }

    /// The test must never touch the product.
    #[test]
    fn everything_is_the_test_instances() {
        assert!(INSTANCE.starts_with("SysPilot-Test"));
        let test = PackageTest::new(Path::new(r"C:\repository")).unwrap();
        for path in [&test.folder, &test.data, &test.preferences, &test.shortcut] {
            assert!(path.display().to_string().contains(INSTANCE), "{}", path.display());
        }
        for key in [&test.script_entry, &event_source_key()] {
            assert!(key.ends_with(INSTANCE), "{key}");
        }
        for (_, sentence) in REFUSALS {
            assert!(sentence.contains(INSTANCE), "{sentence}");
        }
        assert!(PROFILE.contains(SCRATCH_KEY));
    }
}
