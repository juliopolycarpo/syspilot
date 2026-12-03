//! Keeping SysPilot itself up to date.
//!
//! The service decides *when*: once a day it has the updater look for a new
//! version, and depending on the profile it then only says so or has it
//! installed. *How* is the updater's business, a separate executable that
//! runs for the length of one job (see [`syspilot_proto::update`]). The
//! service holds no network code and verifies nothing itself; it starts the
//! executable next to its own and reads one line.
//!
//! A job has a time limit ([`Job::limit`]), because WinHTTP's timeouts apply
//! to each read and a connection that sends a few bytes at a time passes all
//! of them. A job still running at its limit is ended and fails, which frees
//! [`Updates`] to start the next one. Only the updater is ended, never what it
//! started: decision 50.
//!
//! [`Updates`] is the state machine, free of processes and clocks so that it
//! runs against `FakeUpdater` in tests. [`ProcessUpdater`] is the real
//! thing.

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use syspilot_proto::message::{UpdateState, UpdateStatus};
use syspilot_proto::profile::UpdateMode;
use syspilot_proto::update::{
    CHECK_COMMAND, INSTALL_COMMAND, UPDATER_EXECUTABLE, UpdaterReport, clear_downloads,
};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

use crate::events::{Event, EventQueue};
use crate::worker::ended_within;

/// How long after the service starts the first look is made. Not at once: a
/// service start is usually a boot, when the machine is busy and may not be
/// online yet.
const FIRST_CHECK_DELAY: Duration = Duration::from_secs(10 * 60);
/// Time between looks.
const CHECK_PERIOD: Duration = Duration::from_secs(24 * 60 * 60);
/// How long Windows Installer gets to stop this service once it has been
/// started. A service that is still running after that was not updated.
const INSTALL_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// Longest reason kept from the updater, in characters.
const REASON_MAX: usize = 300;
/// How long a look gets. It makes two requests, and WinHTTP lets each wait
/// 120 s in all (its four timeouts: 15, 15, 30 and 60 s), so a server that
/// answers nothing holds a look for 240 s at most.
const CHECK_LIMIT: Duration = Duration::from_secs(5 * 60);
/// How long an installation gets, for a download of at most 512 MiB: that is
/// the cap at 0.6 Mbit/s, and a release (about 30 MiB) at 36 kbit/s.
const INSTALL_LIMIT: Duration = Duration::from_secs(2 * 60 * 60);

/// What the updater is asked to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Job {
    /// Look for a new version.
    Check,
    /// Download, verify and install the newest version.
    Install,
}

impl Job {
    /// How long the updater gets for this job before it is ended. The
    /// installation itself is not part of it: the updater exits as soon as it
    /// has started Windows Installer.
    const fn limit(self) -> Duration {
        match self {
            Self::Check => CHECK_LIMIT,
            Self::Install => INSTALL_LIMIT,
        }
    }
}

/// What a finished job reported, or why it failed.
pub type Outcome = Result<UpdaterReport, String>;

/// Runs update jobs.
pub trait Updater {
    /// Starts `job` without waiting for it. When it ends, an
    /// [`Event::UpdateFinished`] reaches the event loop.
    fn start(&mut self, job: Job);
}

/// Turns what the updater process left behind into an outcome.
fn outcome_of(succeeded: bool, stdout: &str, stderr: &str) -> Outcome {
    if succeeded {
        return UpdaterReport::parse_line(stdout).ok_or_else(|| {
            format!("(updater): expected one line of its protocol | received: {stdout:?}")
        });
    }
    // The first line is the sentence; anything after it is detail.
    let reason: String =
        stderr.trim().lines().next().unwrap_or("").chars().take(REASON_MAX).collect();
    Err(if reason.is_empty() { "The updater ended without saying why.".to_owned() } else { reason })
}

/// Runs the updater executable that sits next to the service's. It is
/// addressed by its full path, never searched for, so nothing else can be
/// run in its place.
pub struct ProcessUpdater {
    queue: Arc<EventQueue>,
    /// Where a download goes: a directory only LocalSystem and
    /// administrators can write.
    directory: PathBuf,
}

impl ProcessUpdater {
    /// An updater that reports to `queue` and downloads into `directory`.
    pub fn new(queue: Arc<EventQueue>, directory: PathBuf) -> Self {
        Self { queue, directory }
    }
}

/// Removes the packages earlier installations left in `directory`, and
/// partial downloads, with [`clear_downloads`]: what can't be removed now is
/// removed before a later look, and a directory that isn't there is no error.
///
/// The updater only clears the directory before its next download, so
/// without this an installed package (about 20 MB) would stay until the
/// next release. It is not done when the new service starts: Windows
/// Installer starts it while it still reads the package.
fn remove_installed_packages(directory: &Path) {
    let _ = clear_downloads(directory);
}

/// Starts the updater executable for `job`, with its output piped.
fn spawn_updater(job: Job, directory: &Path) -> io::Result<Child> {
    use std::os::windows::process::CommandExt;
    let updater = std::env::current_exe()?.with_file_name(UPDATER_EXECUTABLE);
    let mut command = Command::new(updater);
    match job {
        Job::Check => command.arg(CHECK_COMMAND),
        Job::Install => command.arg(INSTALL_COMMAND).arg(directory),
    };
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // A console service must not flash a window.
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
}

/// What a job that did not end within `limit` reports, in seconds: "300
/// seconds" for a look.
fn timeout_message(limit: Duration) -> String {
    format!(
        "The updater didn't finish within {} seconds, so SysPilot ended it.",
        limit.as_secs_f64()
    )
}

/// Runs the updater that `spawn` starts and waits for it, at most `limit`.
/// Returns what it reported, or why it failed.
///
/// An updater still running at the limit is ended, and only it: whatever it
/// started goes on, which is what keeps a running Windows Installer alive
/// (decision 50). Nothing is waited for after that. A stuck process may not
/// end at once, and the event loop must hear of the timeout either way.
///
/// What the updater prints is read once it has ended: it is one line, far
/// less than a pipe holds, so it never blocks the updater.
fn run_updater(spawn: impl FnOnce() -> io::Result<Child>, limit: Duration) -> Outcome {
    let mut process =
        spawn().map_err(|error| format!("The updater couldn't be started: {error}"))?;
    if !ended_within(&process, limit) {
        let _ = process.kill();
        return Err(timeout_message(limit));
    }
    // It has ended: this reads what it left in its pipes, which close with
    // it. `start_detached` in the updater keeps the installer it starts from
    // holding them.
    let output = process
        .wait_with_output()
        .map_err(|error| format!("(updater): expected its output | received: {error}"))?;
    outcome_of(
        output.status.success(),
        &String::from_utf8_lossy(&output.stdout),
        &String::from_utf8_lossy(&output.stderr),
    )
}

impl Updater for ProcessUpdater {
    fn start(&mut self, job: Job) {
        let (queue, directory) = (self.queue.clone(), self.directory.clone());
        start_job(queue, job, job.limit(), move || {
            if job == Job::Check {
                remove_installed_packages(&directory);
            }
            spawn_updater(job, &directory)
        });
    }
}

/// Runs `job` on a thread of its own, so that the event loop doesn't wait for
/// a download, and queues how it ended. The updater that `spawn` starts gets
/// `limit`; a test gives it less than [`Job::limit`].
fn start_job(
    queue: Arc<EventQueue>,
    job: Job,
    limit: Duration,
    spawn: impl FnOnce() -> io::Result<Child> + Send + 'static,
) {
    std::thread::spawn(move || {
        let outcome = run_updater(spawn, limit);
        queue.push(Event::UpdateFinished { job, outcome });
    });
}

/// When and whether SysPilot updates itself.
pub struct Updates {
    /// `None` for a copy that does not update itself: a console run or a
    /// test instance, which no release replaces.
    updater: Option<Box<dyn Updater>>,
    mode: UpdateMode,
    state: UpdateState,
    checked_unix: Option<u64>,
    /// The job under way. One at a time.
    running: Option<Job>,
    /// Whether the look under way is the daily one that nobody asked for. If
    /// updates are turned off before it ends, what it found isn't shown,
    /// as turning them off hides what an earlier look found.
    look_unasked: bool,
    /// When the next look is due. `None` when updates are off.
    next_check: Option<Instant>,
    /// Until when a started installation may take to stop this service.
    install_deadline: Option<Instant>,
    /// Where Windows Installer's log is, for the message after a failure.
    log: String,
    /// Whether `mode` stands in for a profile that couldn't be read at start.
    /// [`Updates::set_mode_read_late`] ends it.
    mode_unread: bool,
}

/// What a request for an update is answered with when there is no updater.
pub const UNAVAILABLE: &str =
    "This copy of SysPilot doesn't update itself. Install a release to get updates.";

impl Updates {
    /// The state at service start. With updates on, the first look is due
    /// [`FIRST_CHECK_DELAY`] from `now`.
    pub fn new(
        updater: Option<Box<dyn Updater>>,
        mode: UpdateMode,
        log: String,
        now: Instant,
    ) -> Self {
        let scheduled = updater.is_some() && mode != UpdateMode::Off;
        Self {
            updater,
            mode,
            state: UpdateState::Idle,
            checked_unix: None,
            running: None,
            look_unasked: false,
            next_check: scheduled.then(|| now + FIRST_CHECK_DELAY),
            install_deadline: None,
            log,
            mode_unread: false,
        }
    }

    /// Marks the mode given to [`Updates::new`] as a stand-in for a profile
    /// that couldn't be read, so that the host takes the real one in with
    /// [`Updates::set_mode_read_late`].
    pub fn hold_mode_until_read(&mut self) {
        self.mode_unread = true;
    }

    /// Whether the mode is still the stand-in of a start that held the profile.
    pub fn mode_unread(&self) -> bool {
        self.mode_unread
    }

    /// What clients are told.
    pub fn status(&self) -> UpdateStatus {
        if self.updater.is_none() {
            return UpdateStatus {
                mode: self.mode,
                state: UpdateState::Unavailable,
                checked_unix: None,
            };
        }
        UpdateStatus { mode: self.mode, state: self.state.clone(), checked_unix: self.checked_unix }
    }

    fn start(&mut self, job: Job) {
        if let Some(updater) = self.updater.as_mut() {
            updater.start(job);
            self.running = Some(job);
        }
    }

    /// Whether an installation was started and has neither failed nor run
    /// out of time. Nothing else is started meanwhile: the service is about
    /// to be stopped.
    fn installing(&self) -> bool {
        self.state == UpdateState::Installing
    }

    /// Takes a new mode from the profile.
    pub fn set_mode(&mut self, mode: UpdateMode, clients: usize, now: Instant) {
        let was = std::mem::replace(&mut self.mode, mode);
        if self.updater.is_none() || was == mode {
            return;
        }
        if mode == UpdateMode::Off {
            self.next_check = None;
            // Off also means not mentioning what an earlier look found.
            if matches!(self.state, UpdateState::Available { .. } | UpdateState::Failed { .. }) {
                self.state = UpdateState::Idle;
            }
        } else if was == UpdateMode::Off {
            // Switched on: the user expects to learn soon where they stand.
            self.next_check = Some(now);
        }
        self.install_if_wanted(clients);
    }

    /// Takes the mode of a profile that couldn't be read when the service
    /// started at `started`, and was held as Off until then. Like
    /// [`Updates::set_mode`], except for the first look: nobody switched
    /// updates on, so it is due when a start with this mode would have made
    /// it, [`FIRST_CHECK_DELAY`] after `started`, and not at once.
    pub fn set_mode_read_late(
        &mut self,
        mode: UpdateMode,
        clients: usize,
        started: Instant,
        now: Instant,
    ) {
        let was_off = self.mode == UpdateMode::Off;
        self.mode_unread = false;
        self.set_mode(mode, clients, now);
        if was_off && mode != UpdateMode::Off && self.updater.is_some() {
            self.next_check = Some((started + FIRST_CHECK_DELAY).max(now));
        }
    }

    /// Looks for a new version now, whatever the mode: the user asked.
    pub fn check_now(&mut self) -> Result<(), &'static str> {
        if self.updater.is_none() {
            return Err(UNAVAILABLE);
        }
        // A daily look already under way answers the user's question too.
        self.look_unasked = false;
        if self.running.is_none() && !self.installing() {
            self.state = UpdateState::Checking;
            self.start(Job::Check);
        }
        Ok(())
    }

    /// Installs the newest version now, whatever the mode and whoever is
    /// connected: the user asked. The updater looks again by itself, so this
    /// needs no earlier check.
    pub fn install_now(&mut self) -> Result<(), &'static str> {
        if self.updater.is_none() {
            return Err(UNAVAILABLE);
        }
        match self.running {
            Some(Job::Install) => {}
            // The look under way ends in a moment; its report then finds
            // the state at Installing and starts the installation. The look
            // is now the user's as well: if it fails, that failure answers
            // their request and stays on show, even with updates off.
            Some(Job::Check) => {
                self.look_unasked = false;
                self.state = UpdateState::Installing;
            }
            None if self.installing() => {}
            None => {
                self.state = UpdateState::Installing;
                self.start(Job::Install);
            }
        }
        Ok(())
    }

    /// In automatic mode, installs what was found while no app is open: an
    /// installation closes the app, which must not happen under the user's
    /// hands. The host calls it when the number of connected `clients`
    /// changes.
    pub fn install_if_wanted(&mut self, clients: usize) {
        let found = matches!(self.state, UpdateState::Available { .. });
        if self.mode == UpdateMode::Automatic && found && clients == 0 && self.running.is_none() {
            self.state = UpdateState::Installing;
            self.start(Job::Install);
        }
    }

    /// A job ended. `unix_secs` is the time for "last checked".
    pub fn finished(
        &mut self,
        job: Job,
        outcome: Outcome,
        clients: usize,
        now: Instant,
        unix_secs: u64,
    ) {
        self.running = None;
        // The user asked to install while a look was under way.
        let install_asked = job == Job::Check && self.installing();
        if job == Job::Check && self.mode != UpdateMode::Off {
            self.next_check = Some(now + CHECK_PERIOD);
        }
        match outcome {
            Ok(UpdaterReport::Current) => {
                self.checked_unix = Some(unix_secs);
                self.state = UpdateState::Idle;
            }
            Ok(UpdaterReport::Available(version)) => {
                self.checked_unix = Some(unix_secs);
                self.state = UpdateState::Available { version };
                if install_asked {
                    self.state = UpdateState::Installing;
                    self.start(Job::Install);
                } else {
                    self.install_if_wanted(clients);
                }
            }
            // Windows Installer runs now and will stop this service. If it
            // has not by the deadline, it failed.
            Ok(UpdaterReport::Installing(_)) => {
                self.state = UpdateState::Installing;
                self.install_deadline = Some(now + INSTALL_TIMEOUT);
            }
            Err(reason) => self.state = UpdateState::Failed { reason },
        }
        let unasked = std::mem::take(&mut self.look_unasked);
        let found =
            matches!(self.state, UpdateState::Available { .. } | UpdateState::Failed { .. });
        if job == Job::Check && unasked && self.mode == UpdateMode::Off && found {
            self.state = UpdateState::Idle;
        }
    }

    /// Does what has become due: the daily look, and giving up on an
    /// installation that never stopped the service.
    pub fn run_due(&mut self, now: Instant) {
        if self.install_deadline.is_some_and(|deadline| deadline <= now) {
            self.install_deadline = None;
            self.state = UpdateState::Failed {
                reason: format!(
                    "The update was started but didn't install. Windows Installer's log is {}.",
                    self.log
                ),
            };
        }
        let due = self.next_check.is_some_and(|due| due <= now);
        if due && self.running.is_none() && !self.installing() {
            // A version already found stays on show while it is looked for
            // again.
            if !matches!(self.state, UpdateState::Available { .. }) {
                self.state = UpdateState::Checking;
            }
            self.start(Job::Check);
            self.look_unasked = true;
        }
    }

    /// Whether [`Updates::run_due`] has something to do at `now`. The loop
    /// asks before it, so that a wake for anything else (every sample tick)
    /// does not copy the status twice to find nothing changed.
    pub fn is_due(&self, now: Instant) -> bool {
        self.next_wake(now) == Some(Duration::ZERO)
    }

    /// How long until [`Updates::run_due`] has something to do.
    pub fn next_wake(&self, now: Instant) -> Option<Duration> {
        // While a job runs or an installation is under way the look waits;
        // the job's end wakes the loop.
        let check = self.next_check.filter(|_| self.running.is_none() && !self.installing());
        [check, self.install_deadline]
            .into_iter()
            .flatten()
            .map(|at| at.saturating_duration_since(now))
            .min()
    }
}

#[cfg(test)]
pub use fake::FakeUpdater;

#[cfg(test)]
mod fake {
    use super::*;
    use std::sync::{Mutex, PoisonError};

    /// An updater that only records the jobs it was given. The test plays
    /// the outcome back through [`Updates::finished`] or the event queue.
    #[derive(Clone, Default)]
    pub struct FakeUpdater(Arc<Mutex<Vec<Job>>>);

    impl FakeUpdater {
        /// Every job started, oldest first.
        pub fn jobs(&self) -> Vec<Job> {
            self.0.lock().unwrap_or_else(PoisonError::into_inner).clone()
        }
    }

    impl Updater for FakeUpdater {
        fn start(&mut self, job: Job) {
            self.0.lock().unwrap_or_else(PoisonError::into_inner).push(job);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{EVENT_PATIENCE, TempDir, wait_for_event};
    use std::cell::Cell;

    const LOG: &str = r"C:\ProgramData\SysPilot\updates\install.log";
    const UNIX: u64 = 1_800_000_000;

    struct Fixture {
        updater: FakeUpdater,
        updates: Updates,
        start: Instant,
    }

    impl Fixture {
        fn new(mode: UpdateMode) -> Self {
            let (updater, start) = (FakeUpdater::default(), Instant::now());
            let updates = Updates::new(Some(Box::new(updater.clone())), mode, LOG.into(), start);
            Self { updater, updates, start }
        }

        fn state(&self) -> UpdateState {
            self.updates.status().state
        }

        fn finish(&mut self, job: Job, outcome: Outcome, clients: usize) {
            self.updates.finished(job, outcome, clients, self.start, UNIX);
        }

        /// Runs the first scheduled look and reports `version` as found.
        fn find(&mut self, version: &str, clients: usize) {
            self.updates.run_due(self.start + FIRST_CHECK_DELAY);
            self.finish(Job::Check, Ok(UpdaterReport::Available(version.into())), clients);
        }
    }

    fn available(version: &str) -> UpdateState {
        UpdateState::Available { version: version.into() }
    }

    #[test]
    fn a_look_first_removes_the_packages_earlier_installations_left() {
        let directory = TempDir::new("updates", "download");
        std::fs::create_dir_all(directory.path().join("kept-folder")).unwrap();
        for name in ["SysPilot-0.2.0-x64.MSI", "SysPilot-0.2.1-x64.msi.part", "install.log"] {
            std::fs::write(directory.path().join(name), b"x").unwrap();
        }
        remove_installed_packages(directory.path());
        let mut left: Vec<String> = std::fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(
            left,
            ["install.log", "kept-folder"],
            "(updates directory): expected only the log and folders to stay"
        );
        // A directory that does not exist is no error.
        remove_installed_packages(&directory.path().join("missing"));
    }

    #[test]
    fn the_first_look_waits_and_then_repeats_daily() {
        let mut fixture = Fixture::new(UpdateMode::Notify);
        let start = fixture.start;
        assert_eq!(fixture.updates.next_wake(start), Some(FIRST_CHECK_DELAY));
        fixture.updates.run_due(start + FIRST_CHECK_DELAY - Duration::from_secs(1));
        assert_eq!(fixture.updater.jobs(), [], "nothing is due yet");

        let due = start + FIRST_CHECK_DELAY;
        fixture.updates.run_due(due);
        assert_eq!(fixture.updater.jobs(), [Job::Check]);
        assert_eq!(fixture.state(), UpdateState::Checking);
        assert_eq!(fixture.updates.next_wake(due), None, "the job's end wakes the loop");
        fixture.updates.run_due(due + CHECK_PERIOD);
        assert_eq!(fixture.updater.jobs(), [Job::Check], "one job at a time");

        fixture.updates.finished(Job::Check, Ok(UpdaterReport::Current), 0, due, UNIX);
        let status = fixture.updates.status();
        assert_eq!((status.state, status.checked_unix), (UpdateState::Idle, Some(UNIX)));
        assert_eq!(fixture.updates.next_wake(due), Some(CHECK_PERIOD));
    }

    #[test]
    fn work_is_due_exactly_when_run_due_would_do_something() {
        let mut fixture = Fixture::new(UpdateMode::Notify);
        let start = fixture.start;
        let first = start + FIRST_CHECK_DELAY;
        assert!(!fixture.updates.is_due(start), "(daily look): expected not due at the start");
        assert!(!fixture.updates.is_due(first - Duration::from_secs(1)), "(daily look): 1 s early");
        assert!(fixture.updates.is_due(first), "(daily look): expected due at its time");

        // While the job runs the look waits, however late it is.
        fixture.updates.run_due(first);
        assert!(!fixture.updates.is_due(first + CHECK_PERIOD), "(look under way): expected idle");

        // The installation's deadline is work of its own.
        fixture.finish(Job::Check, Ok(UpdaterReport::Available("0.2.1".into())), 1);
        fixture.updates.install_now().unwrap();
        fixture.finish(Job::Install, Ok(UpdaterReport::Installing("0.2.1".into())), 0);
        assert!(!fixture.updates.is_due(start + INSTALL_TIMEOUT - Duration::from_secs(1)));
        assert!(
            fixture.updates.is_due(start + INSTALL_TIMEOUT),
            "(install deadline): expected due"
        );

        let off = Fixture::new(UpdateMode::Off);
        assert!(!off.updates.is_due(off.start + CHECK_PERIOD), "(off): expected nothing due");
    }

    #[test]
    fn telling_mode_shows_a_new_version_and_installs_nothing() {
        let mut fixture = Fixture::new(UpdateMode::Notify);
        fixture.find("0.2.1", 0);
        assert_eq!(fixture.state(), available("0.2.1"));
        fixture.updates.install_if_wanted(0);
        assert_eq!(fixture.updater.jobs(), [Job::Check]);

        // The next daily look keeps it on show.
        fixture.updates.run_due(fixture.start + CHECK_PERIOD);
        assert_eq!(fixture.state(), available("0.2.1"));
        assert_eq!(fixture.updater.jobs(), [Job::Check, Job::Check]);
    }

    #[test]
    fn automatic_mode_installs_what_it_finds_while_no_app_is_open() {
        let mut fixture = Fixture::new(UpdateMode::Automatic);
        fixture.find("0.2.1", 0);
        assert_eq!(fixture.updater.jobs(), [Job::Check, Job::Install]);
        assert_eq!(fixture.state(), UpdateState::Installing);
    }

    #[test]
    fn automatic_mode_waits_for_the_app_to_close() {
        let mut fixture = Fixture::new(UpdateMode::Automatic);
        fixture.find("0.2.1", 1);
        assert_eq!(fixture.state(), available("0.2.1"), "an open app is not closed unasked");
        fixture.updates.install_if_wanted(1);
        assert_eq!(fixture.updater.jobs(), [Job::Check]);
        fixture.updates.install_if_wanted(0);
        assert_eq!(fixture.updater.jobs(), [Job::Check, Job::Install]);
    }

    #[test]
    fn switching_to_automatic_installs_what_was_already_found() {
        let mut fixture = Fixture::new(UpdateMode::Notify);
        fixture.find("0.2.1", 0);
        fixture.updates.set_mode(UpdateMode::Automatic, 0, fixture.start);
        assert_eq!(fixture.updater.jobs(), [Job::Check, Job::Install]);
    }

    #[test]
    fn off_neither_looks_nor_mentions_anything() {
        let mut fixture = Fixture::new(UpdateMode::Off);
        assert_eq!(fixture.updates.next_wake(fixture.start), None);
        fixture.updates.run_due(fixture.start + CHECK_PERIOD);
        assert_eq!(fixture.updater.jobs(), [], "(off): expected no look");

        // Switching off drops what an earlier look found.
        let mut fixture = Fixture::new(UpdateMode::Notify);
        fixture.find("0.2.1", 0);
        fixture.updates.set_mode(UpdateMode::Off, 0, fixture.start);
        assert_eq!(fixture.state(), UpdateState::Idle);
        assert_eq!(fixture.updates.next_wake(fixture.start), None);
        assert_eq!(fixture.updates.status().mode, UpdateMode::Off);

        // Switching on again looks at once.
        fixture.updates.set_mode(UpdateMode::Notify, 0, fixture.start);
        assert_eq!(fixture.updates.next_wake(fixture.start), Some(Duration::ZERO));
    }

    #[test]
    fn a_mode_read_late_is_looked_for_when_a_start_with_it_would_have_looked() {
        // Read 30 seconds after the start: the look keeps its place.
        let mut fixture = Fixture::new(UpdateMode::Off);
        let read = fixture.start + Duration::from_secs(30);
        fixture.updates.set_mode_read_late(UpdateMode::Notify, 0, fixture.start, read);
        assert_eq!(
            fixture.updates.next_wake(read),
            Some(FIRST_CHECK_DELAY - Duration::from_secs(30)),
            "(first look of a mode read after 30 s): expected it ten minutes after the start"
        );
        assert_eq!(fixture.updates.status().mode, UpdateMode::Notify);

        // Read after that time has passed: due at once.
        let mut fixture = Fixture::new(UpdateMode::Off);
        let read = fixture.start + FIRST_CHECK_DELAY + Duration::from_secs(1);
        fixture.updates.set_mode_read_late(UpdateMode::Automatic, 0, fixture.start, read);
        assert_eq!(
            fixture.updates.next_wake(read),
            Some(Duration::ZERO),
            "(first look of a mode read after ten minutes): expected it due"
        );

        // A mode that is off schedules nothing.
        let mut fixture = Fixture::new(UpdateMode::Off);
        fixture.updates.set_mode_read_late(UpdateMode::Off, 0, fixture.start, fixture.start);
        assert_eq!(
            fixture.updates.next_wake(fixture.start),
            None,
            "(off read late): expected no look"
        );

        // The user switching updates on is the case that looks at once.
        let mut fixture = Fixture::new(UpdateMode::Off);
        fixture.updates.set_mode(UpdateMode::Notify, 0, fixture.start);
        assert_eq!(fixture.updates.next_wake(fixture.start), Some(Duration::ZERO));
    }

    #[test]
    fn a_held_mode_is_unread_until_the_profile_gives_its_own() {
        let mut fixture = Fixture::new(UpdateMode::Off);
        assert!(!fixture.updates.mode_unread(), "(mode of a start that read the profile)");

        fixture.updates.hold_mode_until_read();
        assert!(fixture.updates.mode_unread(), "(mode held for a profile that can't be read)");

        fixture.updates.set_mode_read_late(UpdateMode::Off, 0, fixture.start, fixture.start);
        assert!(!fixture.updates.mode_unread(), "(mode once the profile was read, even as Off)");
    }

    #[test]
    fn the_user_can_look_and_install_in_any_mode() {
        let mut fixture = Fixture::new(UpdateMode::Off);
        assert_eq!(fixture.updates.check_now(), Ok(()));
        assert_eq!(fixture.state(), UpdateState::Checking);
        fixture.finish(Job::Check, Ok(UpdaterReport::Available("0.2.1".into())), 1);
        assert_eq!(fixture.state(), available("0.2.1"));
        assert_eq!(fixture.updates.next_wake(fixture.start), None, "off schedules no further look");

        // With the app open, because it is the app that asked.
        assert_eq!(fixture.updates.install_now(), Ok(()));
        assert_eq!(fixture.updates.install_now(), Ok(()), "asking twice starts one job");
        assert_eq!(fixture.updater.jobs(), [Job::Check, Job::Install]);
        assert_eq!(fixture.state(), UpdateState::Installing);
    }

    #[test]
    fn a_daily_look_that_ends_after_updates_were_turned_off_shows_nothing() {
        for outcome in [Ok(UpdaterReport::Available("9.9.9".into())), Err("offline".into())] {
            let mut fixture = Fixture::new(UpdateMode::Notify);
            fixture.updates.run_due(fixture.start + FIRST_CHECK_DELAY);
            fixture.updates.set_mode(UpdateMode::Off, 1, fixture.start);
            fixture.finish(Job::Check, outcome.clone(), 1);
            assert_eq!(
                fixture.state(),
                UpdateState::Idle,
                "(daily look ending with {outcome:?} after updates were turned off): expected Idle"
            );
            assert_eq!(fixture.updates.next_wake(fixture.start), None, "(off): no further look");
        }
    }

    #[test]
    fn a_look_the_user_asked_for_shows_its_result_after_updates_were_turned_off() {
        // Asked for while updates were on, ending after they were turned off.
        let mut fixture = Fixture::new(UpdateMode::Notify);
        fixture.updates.check_now().unwrap();
        fixture.updates.set_mode(UpdateMode::Off, 1, fixture.start);
        fixture.finish(Job::Check, Ok(UpdaterReport::Available("9.9.9".into())), 1);
        assert_eq!(fixture.state(), available("9.9.9"), "(look the user started)");

        // Asked for while the daily look was already under way: that look
        // answers the user.
        let mut fixture = Fixture::new(UpdateMode::Notify);
        fixture.updates.run_due(fixture.start + FIRST_CHECK_DELAY);
        fixture.updates.check_now().unwrap();
        assert_eq!(fixture.updater.jobs(), [Job::Check], "(one look at a time)");
        fixture.updates.set_mode(UpdateMode::Off, 1, fixture.start);
        fixture.finish(Job::Check, Ok(UpdaterReport::Available("9.9.9".into())), 1);
        assert_eq!(fixture.state(), available("9.9.9"), "(daily look the user also asked for)");
    }

    #[test]
    fn an_install_the_user_asked_for_during_a_daily_look_shows_its_failure_after_off() {
        let mut fixture = Fixture::new(UpdateMode::Notify);
        let first = fixture.start + FIRST_CHECK_DELAY;
        fixture.updates.run_due(first);
        fixture.updates.set_mode(UpdateMode::Off, 1, fixture.start);
        fixture.updates.install_now().unwrap();
        fixture.finish(Job::Check, Err("offline".into()), 1);
        assert_eq!(
            fixture.state(),
            UpdateState::Failed { reason: "offline".into() },
            "(Install now during a daily look, then a failed look, with updates off): \
             expected the failure the user's request ended in"
        );
    }

    #[test]
    fn asking_to_install_during_a_look_installs_when_the_look_ends() {
        let mut fixture = Fixture::new(UpdateMode::Notify);
        fixture.updates.check_now().unwrap();
        fixture.updates.install_now().unwrap();
        assert_eq!(fixture.updater.jobs(), [Job::Check], "the look is not interrupted");
        fixture.finish(Job::Check, Ok(UpdaterReport::Available("0.2.1".into())), 1);
        assert_eq!(fixture.updater.jobs(), [Job::Check, Job::Install]);

        // And when the look finds nothing, there is nothing to install.
        let mut fixture = Fixture::new(UpdateMode::Notify);
        fixture.updates.check_now().unwrap();
        fixture.updates.install_now().unwrap();
        fixture.finish(Job::Check, Ok(UpdaterReport::Current), 1);
        assert_eq!(fixture.state(), UpdateState::Idle);
        assert_eq!(fixture.updater.jobs(), [Job::Check]);
    }

    #[test]
    fn a_started_installation_that_never_stops_the_service_is_a_failure() {
        let mut fixture = Fixture::new(UpdateMode::Automatic);
        fixture.find("0.2.1", 0);
        fixture.finish(Job::Install, Ok(UpdaterReport::Installing("0.2.1".into())), 0);
        let start = fixture.start;
        assert_eq!(fixture.state(), UpdateState::Installing);
        assert_eq!(fixture.updates.next_wake(start), Some(INSTALL_TIMEOUT));

        // Nothing else starts while Windows Installer may still be at work.
        fixture.updates.run_due(start + INSTALL_TIMEOUT - Duration::from_secs(1));
        fixture.updates.check_now().unwrap();
        assert_eq!(fixture.updater.jobs(), [Job::Check, Job::Install]);

        fixture.updates.run_due(start + INSTALL_TIMEOUT);
        assert_eq!(
            fixture.state(),
            UpdateState::Failed {
                reason: format!(
                    "The update was started but didn't install. Windows Installer's log is {LOG}."
                )
            }
        );
    }

    #[test]
    fn a_failed_job_says_why_and_the_daily_look_goes_on() {
        let mut fixture = Fixture::new(UpdateMode::Notify);
        fixture.updates.run_due(fixture.start + FIRST_CHECK_DELAY);
        fixture.finish(Job::Check, Err("github.com couldn't be reached".into()), 0);
        assert_eq!(
            fixture.state(),
            UpdateState::Failed { reason: "github.com couldn't be reached".into() }
        );
        assert_eq!(fixture.updates.status().checked_unix, None, "a failed look is not a look");
        assert_eq!(fixture.updates.next_wake(fixture.start), Some(CHECK_PERIOD));
    }

    #[test]
    fn a_copy_without_an_updater_says_so_and_does_nothing() {
        let start = Instant::now();
        let mut updates = Updates::new(None, UpdateMode::Automatic, LOG.into(), start);
        assert_eq!(updates.status().state, UpdateState::Unavailable);
        assert_eq!(updates.next_wake(start), None);
        assert_eq!(updates.check_now(), Err(UNAVAILABLE));
        assert_eq!(updates.install_now(), Err(UNAVAILABLE));
        updates.run_due(start + CHECK_PERIOD);
        updates.set_mode(UpdateMode::Notify, 0, start);
        assert_eq!(updates.status().mode, UpdateMode::Notify, "the choice is still kept");
        assert_eq!(updates.status().state, UpdateState::Unavailable);
    }

    #[test]
    fn the_updaters_output_becomes_an_outcome() {
        assert_eq!(outcome_of(true, "current\r\n", ""), Ok(UpdaterReport::Current));
        assert_eq!(
            outcome_of(true, "available 0.2.1\n", "ignored"),
            Ok(UpdaterReport::Available("0.2.1".into()))
        );
        assert_eq!(
            outcome_of(true, "<html>", "").unwrap_err(),
            "(updater): expected one line of its protocol | received: \"<html>\""
        );
        assert_eq!(
            outcome_of(false, "available 0.2.1", "github.com couldn't be reached\ndetail\n"),
            Err("github.com couldn't be reached".into()),
            "(updater): expected a failed run to be a failure whatever it printed"
        );
        assert_eq!(
            outcome_of(false, "", "  \n").unwrap_err(),
            "The updater ended without saying why."
        );
        let long = "x".repeat(REASON_MAX + 50);
        assert_eq!(outcome_of(false, "", &long).unwrap_err().len(), REASON_MAX);
    }

    /// Starts `program` as a stand-in for the updater: piped output, no
    /// window.
    fn spawn_stand_in(program: &str, arguments: &[&str]) -> io::Result<Child> {
        use std::os::windows::process::CommandExt;
        Command::new(program)
            .args(arguments)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
    }

    /// An updater that outlasts every limit the tests give it, and has no
    /// child for a kill to miss: `ping` sends 20 echoes, a second apart.
    fn spawn_stuck_updater() -> io::Result<Child> {
        spawn_stand_in("ping", &["-n", "20", "127.0.0.1"])
    }

    /// Whether the process `id` ended within `patience`; also when it is
    /// already gone.
    fn has_ended_within(id: u32, patience: Duration) -> bool {
        use syspilot_proto::win::OwnedHandle;
        use windows_sys::Win32::Foundation::{ERROR_INVALID_PARAMETER, WAIT_OBJECT_0};
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
        };
        // SAFETY: no pointers are passed.
        let opened = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, id) };
        // SAFETY: `OpenProcess` returned `opened` to this caller alone, or null
        // on failure, which `new` refuses.
        let process = match unsafe { OwnedHandle::new(opened) } {
            Ok(process) => process,
            // No process has that id any more.
            Err(error) => return error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32),
        };
        let milliseconds = u32::try_from(patience.as_millis()).unwrap_or(u32::MAX - 1);
        // SAFETY: `process` is an open handle with the right to wait.
        unsafe { WaitForSingleObject(process.raw(), milliseconds) == WAIT_OBJECT_0 }
    }

    /// The limit the tests give an updater that never ends. The wait is on
    /// the process, so the limit is the only time they spend, and it is
    /// counted from the start of the process: short enough not to be felt.
    const STUCK_LIMIT: Duration = Duration::from_millis(100);

    #[test]
    fn an_updater_that_never_ends_is_ended_at_the_limit() {
        let id = Cell::new(0);
        let started = Cell::new(Instant::now());
        let spawn = || {
            let spawned = spawn_stuck_updater();
            started.set(Instant::now());
            id.set(spawned.as_ref().map_or(0, Child::id));
            spawned
        };
        let outcome = run_updater(spawn, STUCK_LIMIT);
        let took = started.get().elapsed();
        assert_eq!(
            outcome,
            Err("The updater didn't finish within 0.1 seconds, so SysPilot ended it.".to_owned()),
            "(outcome for an updater that never ends)"
        );
        assert!(
            took < Duration::from_secs(5),
            "(time to give up on an updater): expected about {STUCK_LIMIT:?} | received: {took:?}"
        );
        assert!(
            has_ended_within(id.get(), Duration::from_secs(5)),
            "(updater process {}): expected it ended with the timeout | received: still running",
            id.get()
        );
    }

    #[test]
    fn an_updater_that_reports_in_time_is_read_as_before() {
        let spawn = || spawn_stand_in("cmd", &["/c", "echo", "current"]);
        assert_eq!(run_updater(spawn, Duration::from_secs(30)), Ok(UpdaterReport::Current));

        let spawn = || spawn_stand_in("cmd", &["/c", "exit", "3"]);
        assert_eq!(
            run_updater(spawn, Duration::from_secs(30)),
            Err("The updater ended without saying why.".to_owned()),
            "(outcome for an updater that failed without a sentence)"
        );
    }

    #[test]
    fn an_updater_that_cannot_be_started_says_why() {
        let spawn = || Err(io::Error::other("no such file"));
        assert_eq!(
            run_updater(spawn, Duration::from_secs(30)),
            Err("The updater couldn't be started: no such file".to_owned())
        );
    }

    #[test]
    fn a_look_gets_five_minutes_and_an_installation_two_hours_and_both_are_named_in_seconds() {
        assert_eq!(Job::Check.limit(), Duration::from_secs(300));
        assert_eq!(Job::Install.limit(), Duration::from_secs(7200));
        assert_eq!(
            timeout_message(Job::Check.limit()),
            "The updater didn't finish within 300 seconds, so SysPilot ended it."
        );
        assert_eq!(
            timeout_message(Job::Install.limit()),
            "The updater didn't finish within 7200 seconds, so SysPilot ended it."
        );
    }

    #[test]
    fn the_limits_outlast_what_an_honest_job_can_take() {
        // A look: two requests, each up to the sum of WinHTTP's four timeouts.
        let request = Duration::from_secs(15 + 15 + 30 + 60);
        assert!(
            Job::Check.limit() > 2 * request,
            "(limit of a look): expected more than {:?} | received: {:?}",
            2 * request,
            Job::Check.limit()
        );
        // An installation: the largest package the updater downloads
        // (`PACKAGE_MAX` in its `release.rs`), at 0.6 Mbit/s.
        let package_max = 512 * 1024 * 1024;
        let bytes_per_second = 600_000 / 8;
        let needed = Duration::from_secs(package_max / bytes_per_second);
        assert!(
            Job::Install.limit() >= needed,
            "(limit of an installation): expected at least {needed:?} | received: {:?}",
            Job::Install.limit()
        );
    }

    /// The updater process as the service runs it, with an executable that
    /// never ends and a limit of the test's choosing. Records the jobs it
    /// starts as `FakeUpdater` does.
    struct StuckProcessUpdater {
        jobs: FakeUpdater,
        queue: Arc<EventQueue>,
        limit: Duration,
    }

    impl Updater for StuckProcessUpdater {
        fn start(&mut self, job: Job) {
            self.jobs.start(job);
            start_job(self.queue.clone(), job, self.limit, spawn_stuck_updater);
        }
    }

    /// With no limit a job that never ends keeps `running` set, and every
    /// later look and installation is refused until the service restarts.
    #[test]
    fn a_job_that_never_ends_is_ended_at_its_limit_and_the_next_one_runs() {
        let queue = EventQueue::new().unwrap();
        let jobs = FakeUpdater::default();
        let updater =
            StuckProcessUpdater { jobs: jobs.clone(), queue: queue.clone(), limit: STUCK_LIMIT };
        let start = Instant::now();
        let mut updates =
            Updates::new(Some(Box::new(updater)), UpdateMode::Notify, LOG.into(), start);
        let reason = "The updater didn't finish within 0.1 seconds, so SysPilot ended it.";
        let failed = UpdateState::Failed { reason: reason.to_owned() };

        let end_of_job = |updates: &mut Updates| {
            let picked = wait_for_event(&queue, EVENT_PATIENCE, |event| match event {
                Event::UpdateFinished { job, outcome } => Some((job, outcome)),
                _ => None,
            });
            let (job, outcome) = picked.unwrap_or_else(|| {
                panic!("(update queue): expected the end of the job | received: none in {EVENT_PATIENCE:?}")
            });
            updates.finished(job, outcome, 0, start, UNIX);
            job
        };

        updates.check_now().unwrap();
        assert_eq!(updates.status().state, UpdateState::Checking);
        assert_eq!(end_of_job(&mut updates), Job::Check);
        assert_eq!(updates.status().state, failed, "(state after a look that never ended)");
        assert_eq!(updates.next_wake(start), Some(CHECK_PERIOD), "the daily look goes on");

        // Not refused as "one job at a time": a second look runs.
        updates.check_now().unwrap();
        assert_eq!(jobs.jobs(), [Job::Check, Job::Check], "(jobs after asking again)");
        assert_eq!(end_of_job(&mut updates), Job::Check);

        // And so does an installation, which fails the same way.
        updates.install_now().unwrap();
        assert_eq!(jobs.jobs(), [Job::Check, Job::Check, Job::Install]);
        assert_eq!(updates.status().state, UpdateState::Installing);
        assert_eq!(end_of_job(&mut updates), Job::Install);
        assert_eq!(
            updates.status().state,
            failed,
            "(state after an installation that never ended)"
        );

        updates.check_now().unwrap();
        assert_eq!(jobs.jobs().len(), 4, "(jobs after the failed installation): expected a look");
        assert_eq!(end_of_job(&mut updates), Job::Check);
    }
}
