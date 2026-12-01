//! Waiting for SysPilot's own programs to end.
//!
//! Windows Installer deletes the installed files right after the service's
//! `uninstall` has run. A program that is still ending holds its files open:
//! they go on the next close, the folder is then not empty when the
//! installer tries to remove it, and the installer leaves it without a word.
//! Restart Manager reports the app closed before its process has exited, so
//! the installer cannot be trusted to have waited long enough.
//!
//! `uninstall --wait-for-processes` therefore waits, up to a bound, until no
//! SysPilot program runs from the folder of the executable that is removing
//! it, and ends what still runs at the bound. A program that never closes,
//! such as an app that has not reached its message loop, is otherwise only
//! ended by the installer's own close action, which runs after the files and
//! the folder have been removed (decision 40).
//!
//! Ending a process only starts its end: `TerminateProcess` returns at once,
//! and the process holds its files until its object is signaled. A program is
//! therefore reported as ended only after the handle that ended it has been
//! waited on. The process list can't say: while a process is being torn down,
//! its image path stops being readable before the object is signaled, and a
//! program whose image can't be read is not counted as running.
//!
//! What can be seen of the system goes through [`ProcessTable`], so the
//! waiting is tested against `FakeProcessTable`, which plays a script, and
//! only a few tests start real processes.

use std::fmt;
use std::io;
use std::os::windows::ffi::OsStringExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use syspilot_proto::tuning::TUNER_EXECUTABLE;
use syspilot_proto::update::UPDATER_EXECUTABLE;
use syspilot_proto::win::{OwnedHandle, from_wide, last_error_code};
use syspilot_proto::worker::WORKER_EXECUTABLE;
use windows_sys::Win32::Foundation::{
    ERROR_INVALID_PARAMETER, ERROR_NO_MORE_FILES, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{
    GetExitCodeProcess, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, QueryFullProcessImageNameW, TerminateProcess,
    WaitForSingleObject,
};

/// The image file names of every program the package installs that can run
/// on its own: the app, the service (a stopped service's process may outlive
/// its stop by a moment), the sensor worker, the tuner and the updater.
const INSTALLED_PROGRAMS: [&str; 5] =
    ["syspilot.exe", "syspilot-svc.exe", WORKER_EXECUTABLE, TUNER_EXECUTABLE, UPDATER_EXECUTABLE];

/// How long `uninstall --wait-for-processes` waits at most.
///
/// Twice the 5 s the installer gives the app to close (`CloseApplication` in
/// `installer/syspilot.wxs`), and well above the 2 s a sensor worker gets to
/// exit by itself and the second a stopping service gives its last answers.
/// A program stuck for longer adds this much to a removal, no more: it is
/// reported and the removal goes on.
pub const EXIT_WAIT: Duration = Duration::from_secs(10);

/// How long the programs that were just ended get, all together, to exit.
/// Ending is immediate; the rest is the system tearing the process down and
/// closing its handles, which is done when its object is signaled.
pub const END_WAIT: Duration = Duration::from_secs(2);

/// How often the processes are looked at while waiting.
const POLL: Duration = Duration::from_millis(100);

/// The exit code `GetExitCodeProcess` reports for a process that has not
/// ended.
const STILL_ACTIVE: u32 = 259;

/// The longest path Windows allows, in UTF-16 units, and so the room
/// `QueryFullProcessImageNameW` is given.
const LONGEST_PATH: usize = 32_768;

/// What came of asking a process to end. `E` is what stands for the process
/// until it has been seen to exit ([`ProcessTable::Ending`]).
#[derive(Debug)]
pub enum Terminated<E> {
    /// The process is gone, or its id now names another program, which is left
    /// alone. There is nothing to wait for.
    Gone,
    /// The process refused to end because it was already on its way out. It
    /// was not ended by this call, but it may not have exited yet.
    Leaving(E),
    /// This call ended the process, which may not have exited yet.
    Ended(E),
}

/// What the system can say about its running processes.
pub trait ProcessTable {
    /// What stands for a process that is on its way out, until it has been
    /// seen to exit. For the system it is a handle to the process, which also
    /// keeps its id from passing to another program.
    type Ending;

    /// The id and image file name (`syspilot.exe`, no directory) of every
    /// running process.
    fn processes(&self) -> Result<Vec<(u32, String)>, String>;

    /// The full path of the executable of process `pid`, or `None` when the
    /// process has ended or may not be queried.
    fn image_path(&self, pid: u32) -> Option<PathBuf>;

    /// Ends process `pid` if it is still a SysPilot program that runs from
    /// `directory`. Ending only starts the end of the process: wait for it
    /// with [`ProcessTable::has_exited`]. A process that is gone or is now
    /// something else is left alone ([`Terminated::Gone`]). Windows reuses a
    /// process id soon after its process exits, so the id from an earlier
    /// look may name an unrelated program by now, and this runs as
    /// LocalSystem.
    fn terminate(&self, pid: u32, directory: &Path) -> Result<Terminated<Self::Ending>, String>;

    /// Waits up to `within` for the process behind `ending` to have exited,
    /// which is when it no longer holds its files: `Ok(true)` when it has,
    /// `Ok(false)` when it was still running after `within`.
    fn has_exited(&self, ending: &Self::Ending, within: Duration) -> Result<bool, String>;

    /// The time as this table sees it, which is what bounds are counted
    /// against: the system clock, unless a fake plays another.
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// A process that was asked to end, held by the handle that asked.
#[derive(Debug)]
pub struct SystemEnding {
    pid: u32,
    process: OwnedHandle,
}

/// Whether the executable at `image` is one of the installed programs and in
/// `directory` itself.
fn belongs_to(image: &Path, directory: &Path) -> bool {
    let named = image.file_name().is_some_and(|name| {
        INSTALLED_PROGRAMS.iter().any(|program| name.eq_ignore_ascii_case(program))
    });
    named && image.parent().is_some_and(|parent| same_folder(parent, directory))
}

/// The full path of the executable of the process `process` is a handle to,
/// opened with at least `PROCESS_QUERY_LIMITED_INFORMATION`. `None` when it
/// can't be told, as for a process that has ended.
fn image_of(process: &OwnedHandle) -> Option<PathBuf> {
    let mut path = vec![0u16; LONGEST_PATH];
    let mut length = path.len() as u32;
    // SAFETY: `process` was opened with the right the call needs; `path` has
    // room for `length` UTF-16 units, and the call writes back how many it
    // used.
    let named = unsafe {
        QueryFullProcessImageNameW(
            process.raw(),
            PROCESS_NAME_WIN32,
            path.as_mut_ptr(),
            &mut length,
        )
    };
    if named == 0 {
        return None;
    }
    Some(PathBuf::from(std::ffi::OsString::from_wide(path.get(..length as usize)?)))
}

/// Whether a process walk that stopped with `last_error` reached the end of
/// the list. Anything but "no more files" is a failure part way, whose
/// partial list would end a wait early without saying so.
fn walk_ended(last_error: u32) -> Result<(), String> {
    if last_error == ERROR_NO_MORE_FILES {
        return Ok(());
    }
    let error = io::Error::from_raw_os_error(i32::try_from(last_error).unwrap_or(i32::MAX));
    Err(format!("(process list): expected the end of the list | received: {error}"))
}

/// The processes of this machine.
pub struct SystemProcesses;

impl ProcessTable for SystemProcesses {
    type Ending = SystemEnding;

    fn processes(&self) -> Result<Vec<(u32, String)>, String> {
        let failed = |error: io::Error| {
            format!("(process list): expected the running processes | received: {error}")
        };
        // SAFETY: a process snapshot takes no process id and has no
        // preconditions; failure is checked by `OwnedHandle::new`.
        let snapshot = OwnedHandle::new(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) })
            .map_err(failed)?;
        let mut entry =
            PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        // SAFETY: `snapshot` is a valid snapshot handle and `entry` a live
        // PROCESSENTRY32W whose `dwSize` is set, as the call requires.
        if unsafe { Process32FirstW(snapshot.raw(), &mut entry) } == 0 {
            return Err(failed(io::Error::last_os_error()));
        }
        let mut found = Vec::new();
        loop {
            found.push((entry.th32ProcessID, from_wide(&entry.szExeFile)));
            // SAFETY: as for `Process32FirstW`.
            if unsafe { Process32NextW(snapshot.raw(), &mut entry) } == 0 {
                let reason = last_error_code();
                return walk_ended(reason).map(|()| found);
            }
        }
    }

    fn image_path(&self, pid: u32) -> Option<PathBuf> {
        // SAFETY: no pointers are passed; a failed open returns null, which
        // `OwnedHandle::new` rejects.
        let process =
            OwnedHandle::new(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) })
                .ok()?;
        image_of(&process)
    }

    fn terminate(&self, pid: u32, directory: &Path) -> Result<Terminated<SystemEnding>, String> {
        let failed = |error: io::Error| {
            format!("(end process {pid}): expected the process ended | received: {error}")
        };
        // `PROCESS_SYNCHRONIZE` so that the handle that ends the process can
        // also be waited on: the same handle is the one whose process is
        // known to be SysPilot's, and it keeps the id from being reused.
        let rights = PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE;
        // SAFETY: no pointers are passed; a failed open returns null, which
        // `OwnedHandle::new` rejects.
        let process = match OwnedHandle::new(unsafe { OpenProcess(rights, 0, pid) }) {
            Ok(process) => process,
            // No process has this id any more: it ended by itself.
            Err(error) if error.raw_os_error() == i32::try_from(ERROR_INVALID_PARAMETER).ok() => {
                return Ok(Terminated::Gone);
            }
            Err(error) => return Err(failed(error)),
        };
        // Asked of the handle that is about to end the process, so the id
        // can't change hands in between. A process that can't be identified
        // is not ended: what is ended must be known to be SysPilot's.
        if !image_of(&process).is_some_and(|image| belongs_to(&image, directory)) {
            return Ok(Terminated::Gone);
        }
        // SAFETY: `process` is a valid handle opened with the right this
        // call needs.
        if unsafe { TerminateProcess(process.raw(), 1) } != 0 {
            return Ok(Terminated::Ended(SystemEnding { pid, process }));
        }
        let refusal = io::Error::last_os_error();
        // A process that ended since the last look refuses with "access is
        // denied" for as long as something holds a handle to it. It was not
        // ended here, but its exit may still be going on: the exit code is
        // set when the process starts to end, the object is signaled when it
        // is done.
        let mut exit_code = 0u32;
        // SAFETY: `process` is valid and was opened with the right this call
        // needs; `exit_code` is a valid out-pointer.
        let known = unsafe { GetExitCodeProcess(process.raw(), &mut exit_code) } != 0;
        if known && exit_code != STILL_ACTIVE {
            Ok(Terminated::Leaving(SystemEnding { pid, process }))
        } else {
            Err(failed(refusal))
        }
    }

    fn has_exited(&self, ending: &SystemEnding, within: Duration) -> Result<bool, String> {
        // Whole milliseconds, rounded up so that a rest of the bound shorter
        // than one is still waited for. `u32::MAX` is `INFINITE`, which a
        // bound must never turn into.
        let millis = u32::try_from(within.as_nanos().div_ceil(1_000_000)).unwrap_or(u32::MAX - 1);
        // SAFETY: `ending.process` is a valid process handle opened with
        // `PROCESS_SYNCHRONIZE`, as the call requires.
        match unsafe { WaitForSingleObject(ending.process.raw(), millis) } {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            other => Err(format!(
                "(wait for process {}): expected the process exited or still running | received: \
                 wait result {other:#x} ({})",
                ending.pid,
                io::Error::last_os_error()
            )),
        }
    }
}

/// A program that is still running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Running {
    /// Its process id.
    pub pid: u32,
    /// Its image file name.
    pub name: String,
}

impl fmt::Display for Running {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} ({})", self.name, self.pid)
    }
}

/// Whether two folders are the same one. Windows compares paths without
/// regard to case. A path that reaches a folder another way, such as a short
/// `PROGRA~1` name, does not match, which only means that nothing is waited
/// for.
fn same_folder(left: &Path, right: &Path) -> bool {
    left.to_string_lossy().to_lowercase() == right.to_string_lossy().to_lowercase()
}

/// The SysPilot programs that run from `directory` itself, not a folder
/// beside or inside it, leaving out process `own_pid`: the one that asks.
fn running_from(
    table: &impl ProcessTable,
    directory: &Path,
    own_pid: u32,
) -> Result<Vec<Running>, String> {
    let mut found = Vec::new();
    for (pid, name) in table.processes()? {
        let listed = INSTALLED_PROGRAMS.iter().any(|program| program.eq_ignore_ascii_case(&name));
        if pid == own_pid || !listed {
            continue;
        }
        let in_directory = table.image_path(pid).is_some_and(|image| {
            image.parent().is_some_and(|parent| same_folder(parent, directory))
        });
        if in_directory {
            found.push(Running { pid, name });
        }
    }
    Ok(found)
}

/// How a wait for the programs of a folder ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Wait {
    /// None was running: `None` when that was so at the first look, and how
    /// long it took to get there otherwise.
    Done(Option<Duration>),
    /// These were still running when the bound passed.
    TimedOut(Vec<Running>),
}

/// Waits until no SysPilot program runs from `directory`, for at most
/// `bound`, looking every `poll`. `own_pid` is not waited for.
///
/// Fails only when the processes cannot be listed: a bound that passes is a
/// result, with what was still running.
pub fn wait_for_exit(
    table: &impl ProcessTable,
    directory: &Path,
    own_pid: u32,
    bound: Duration,
    poll: Duration,
) -> Result<Wait, String> {
    let start = Instant::now();
    let mut waited = false;
    loop {
        let running = running_from(table, directory, own_pid)?;
        if running.is_empty() {
            return Ok(Wait::Done(waited.then(|| start.elapsed())));
        }
        let elapsed = start.elapsed();
        if elapsed >= bound {
            return Ok(Wait::TimedOut(running));
        }
        waited = true;
        // Not past the bound: the last look is at the bound itself.
        std::thread::sleep(poll.min(bound - elapsed));
    }
}

/// The names of `running`, as one list.
fn list(running: &[Running]) -> String {
    running.iter().map(Running::to_string).collect::<Vec<_>>().join(", ")
}

/// What came of waiting for the programs of a folder and ending those that
/// did not leave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// How long it waited: `None` when nothing was running at the first look.
    pub waited: Option<Duration>,
    /// The programs still running when the bound passed, which were ended
    /// and have exited.
    pub ended: Vec<Running>,
    /// Why a program is still there after it was ended, one entry for each.
    pub survivors: Vec<String>,
}

/// Waits as [`wait_for_exit`] does, for at most `bound`. What still runs then
/// is ended, and given `grace`, all together, to exit.
///
/// Ending is what the removal needs: a program that does not close holds its
/// files and, with them, the folder, which the installer tries to remove right
/// after this returns and does not try again. A program counts as ended when
/// the handle that ended it is signaled, not when it has left the process
/// list (see the module documentation). Every program is asked to end before
/// any is waited for, so one that is slow to exit does not take the time of
/// the others. Fails only when the processes cannot be listed.
pub fn wait_then_end(
    table: &impl ProcessTable,
    directory: &Path,
    own_pid: u32,
    bound: Duration,
    grace: Duration,
    poll: Duration,
) -> Result<Outcome, String> {
    let running = match wait_for_exit(table, directory, own_pid, bound, poll)? {
        Wait::Done(waited) => {
            return Ok(Outcome { waited, ended: Vec::new(), survivors: Vec::new() });
        }
        Wait::TimedOut(running) => running,
    };
    let mut survivors = Vec::new();
    // What is on its way out, with whether this call ended it.
    let mut ending = Vec::new();
    for program in &running {
        match table.terminate(program.pid, directory) {
            Ok(Terminated::Ended(handle)) => ending.push((program, true, handle)),
            // Already exiting by itself: waited for, but not told as ended.
            Ok(Terminated::Leaving(handle)) => ending.push((program, false, handle)),
            // Gone by themselves since the last look, or no longer
            // SysPilot's: not ended here, and not told as ended.
            Ok(Terminated::Gone) => {}
            Err(why) => survivors.push(why),
        }
    }
    // One bound for all of them, so that the last one waited for gets what is
    // left of it, which is all it needs if it has exited in the meantime.
    let deadline = table.now() + grace;
    let mut ended = Vec::new();
    for (program, by_this_call, handle) in ending {
        let left = deadline.saturating_duration_since(table.now());
        match table.has_exited(&handle, left) {
            Ok(true) if by_this_call => ended.push(program.clone()),
            Ok(true) => {}
            Ok(false) => survivors.push(format!(
                "(end {program}): expected it exited within {} s | received: still running",
                grace.as_secs_f64()
            )),
            Err(why) => survivors.push(why),
        }
    }
    Ok(Outcome { waited: Some(bound), ended, survivors })
}

/// What to tell on the error output about a wait: how long it took when it
/// had to, what was ended and what could not be, why it gave up, and nothing
/// when there was nothing to wait for.
fn describe(directory: &Path, outcome: Result<Outcome, String>) -> Option<String> {
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(problem) => {
            return Some(format!("{problem}\nContinuing: the files may stay in use."));
        }
    };
    let waited = outcome.waited?;
    if outcome.ended.is_empty() && outcome.survivors.is_empty() {
        return Some(format!(
            "Waited {:.1} s for the SysPilot programs in this folder to exit.",
            waited.as_secs_f64()
        ));
    }
    let mut lines = Vec::new();
    if !outcome.ended.is_empty() {
        lines.push(format!(
            "(processes in {}): expected none within {} s | received: {}\nEnded them.",
            directory.display(),
            waited.as_secs_f64(),
            list(&outcome.ended)
        ));
    }
    if !outcome.survivors.is_empty() {
        lines.extend(outcome.survivors);
        lines.push("Continuing: the files may stay in use.".into());
    }
    Some(lines.join("\n"))
}

/// Waits, for up to [`EXIT_WAIT`], for the SysPilot programs that run from
/// the folder of this executable, ends those that are still there, and
/// returns what to tell about it, if anything. Never fails: a program that
/// cannot be waited for or ended must not keep SysPilot from being removed.
pub fn wait_for_own_folder() -> Option<String> {
    let executable = match std::env::current_exe() {
        Ok(executable) => executable,
        Err(error) => {
            let problem =
                format!("(own folder): expected the path of this executable | received: {error}");
            return describe(Path::new(""), Err(problem));
        }
    };
    let Some(directory) = executable.parent() else {
        let problem =
            format!("(own folder): expected a folder | received: {}", executable.display());
        return describe(Path::new(""), Err(problem));
    };
    let outcome =
        wait_then_end(&SystemProcesses, directory, std::process::id(), EXIT_WAIT, END_WAIT, POLL);
    describe(directory, outcome)
}

#[cfg(test)]
pub use fake::FakeProcessTable;

#[cfg(test)]
mod fake {
    use super::*;
    use std::cell::{Cell, RefCell};

    /// What ending a scripted process does.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum OnEnd {
        /// The process leaves the list and its end begins.
        Leaves,
        /// The call fails with "access is denied".
        Refused,
        /// The call fails because the process is already ending by itself.
        AlreadyLeaving,
    }

    /// When the object of a scripted process that is ending is signaled, as
    /// `TerminateProcess` returns before it is.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Signals {
        /// This long after it was asked to end: a wait of at least that long
        /// sees it.
        After(Duration),
        /// Never: the process is stuck.
        Never,
        /// The wait itself fails.
        Fails,
    }

    /// One scripted process.
    struct FakeProcess {
        pid: u32,
        name: String,
        image: Option<PathBuf>,
        /// For how many looks at the process list it is there.
        looks: usize,
        on_end: OnEnd,
        signals: Signals,
        /// What its id runs by the time it is asked to end, when another
        /// program has taken the id over.
        image_at_end: Option<PathBuf>,
    }

    /// A process of the script that is on its way out.
    #[derive(Debug)]
    pub struct FakeEnding {
        pid: u32,
        signals: Signals,
        /// The table's clock when it was asked to end.
        asked_at: Duration,
    }

    /// One wait for a process to exit, as the table saw it.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct FakeWait {
        pub pid: u32,
        /// How many processes had been asked to end by then.
        pub asked_so_far: usize,
        /// The longest the wait could take.
        pub within: Duration,
    }

    /// A process table that plays a script: each process is listed for a
    /// number of looks, then it has ended.
    #[derive(Default)]
    pub struct FakeProcessTable {
        scripted: Vec<FakeProcess>,
        looked: Cell<usize>,
        listing_fails: Option<String>,
        /// The ids that were ended, in order, and so are not listed.
        ended: RefCell<Vec<u32>>,
        /// The ids whose program had exited, or had been replaced by another
        /// one under the same id, when they were asked to end: not listed
        /// either, and nothing was ended.
        gone: RefCell<Vec<u32>>,
        /// Every id that was asked to end, in order, whatever came of it.
        asked: RefCell<Vec<u32>>,
        /// Every wait for a process to exit, in order.
        waited: RefCell<Vec<FakeWait>>,
        /// How far the table's clock has moved. Only a wait moves it, by as
        /// long as the wait took, so a test can tell how much of a bound the
        /// waits before it used up.
        elapsed: Cell<Duration>,
    }

    /// Where the table's clock starts: any instant will do, as only the
    /// distance from it is played.
    fn epoch() -> Instant {
        static EPOCH: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);
        *EPOCH
    }

    impl FakeProcessTable {
        /// A process that runs `image`, listed for `looks` looks. Asked to
        /// end, it exits at once.
        pub fn running(mut self, pid: u32, image: &str, looks: usize) -> Self {
            let image = PathBuf::from(image);
            let name = image.file_name().map(|name| name.to_string_lossy().into_owned());
            self.scripted.push(FakeProcess {
                pid,
                name: name.unwrap_or_default(),
                image: Some(image),
                looks,
                on_end: OnEnd::Leaves,
                signals: Signals::After(Duration::ZERO),
                image_at_end: None,
            });
            self
        }

        /// A process that runs `image` for good and, asked to end, never
        /// exits.
        pub fn staying(self, pid: u32, image: &str) -> Self {
            self.running(pid, image, usize::MAX).signaling(Signals::Never)
        }

        /// A process that runs `image` for good and, asked to end, exits only
        /// `after` that: `TerminateProcess` has returned and the process is
        /// still being torn down.
        pub fn slow_to_exit(self, pid: u32, image: &str, after: Duration) -> Self {
            self.running(pid, image, usize::MAX).signaling(Signals::After(after))
        }

        /// A process that runs `image` for good and, asked to end, can't be
        /// waited for: the wait fails.
        pub fn unwaitable(self, pid: u32, image: &str) -> Self {
            self.running(pid, image, usize::MAX).signaling(Signals::Fails)
        }

        /// A process that runs `image` for good and can't be ended: the
        /// system says access is denied.
        pub fn protected(self, pid: u32, image: &str) -> Self {
            self.running(pid, image, usize::MAX).on_end_of_last(OnEnd::Refused)
        }

        /// A process that runs `image` for good and is already ending by
        /// itself when it is asked to end: it exits `after` that.
        pub fn already_leaving(self, pid: u32, image: &str, after: Duration) -> Self {
            self.running(pid, image, usize::MAX)
                .on_end_of_last(OnEnd::AlreadyLeaving)
                .signaling(Signals::After(after))
        }

        /// Sets what ending the process added last does.
        fn on_end_of_last(mut self, on_end: OnEnd) -> Self {
            if let Some(process) = self.scripted.last_mut() {
                process.on_end = on_end;
            }
            self
        }

        /// Sets when the object of the process added last is signaled.
        fn signaling(mut self, signals: Signals) -> Self {
            if let Some(process) = self.scripted.last_mut() {
                process.signals = signals;
            }
            self
        }

        /// A process of `name` that refuses to say where it runs from.
        pub fn unreadable(mut self, pid: u32, name: &str, looks: usize) -> Self {
            self.scripted.push(FakeProcess {
                pid,
                name: name.into(),
                image: None,
                looks,
                on_end: OnEnd::Leaves,
                signals: Signals::After(Duration::ZERO),
                image_at_end: None,
            });
            self
        }

        /// The ids that were asked to end, in order.
        pub fn asked_to_end(&self) -> Vec<u32> {
            self.asked.borrow().clone()
        }

        /// Every wait for a process to exit, in order.
        pub fn waits(&self) -> Vec<FakeWait> {
            self.waited.borrow().clone()
        }

        /// The ids that were really ended, in order.
        pub fn ended_ids(&self) -> Vec<u32> {
            self.ended.borrow().clone()
        }

        /// A process that runs `image` for good, until its program exits and
        /// another takes its id: from then on the id runs `later`.
        pub fn replaced(self, pid: u32, image: &str, later: &str) -> Self {
            let mut table = self.running(pid, image, usize::MAX);
            if let Some(process) = table.scripted.last_mut() {
                process.image_at_end = Some(PathBuf::from(later));
            }
            table
        }

        /// A table that cannot list its processes.
        pub fn failing(mut self, reason: &str) -> Self {
            self.listing_fails = Some(reason.into());
            self
        }

        /// How many times the list was asked for.
        pub fn looks(&self) -> usize {
            self.looked.get()
        }
    }

    impl ProcessTable for FakeProcessTable {
        type Ending = FakeEnding;

        fn processes(&self) -> Result<Vec<(u32, String)>, String> {
            self.looked.set(self.looked.get() + 1);
            if let Some(reason) = &self.listing_fails {
                return Err(format!(
                    "(process list): expected the running processes | received: {reason}"
                ));
            }
            Ok(self
                .scripted
                .iter()
                .filter(|process| self.looked.get() <= process.looks)
                .filter(|process| !self.ended.borrow().contains(&process.pid))
                .filter(|process| !self.gone.borrow().contains(&process.pid))
                .map(|process| (process.pid, process.name.clone()))
                .collect())
        }

        fn image_path(&self, pid: u32) -> Option<PathBuf> {
            self.scripted.iter().find(|process| process.pid == pid)?.image.clone()
        }

        fn terminate(&self, pid: u32, directory: &Path) -> Result<Terminated<FakeEnding>, String> {
            self.asked.borrow_mut().push(pid);
            let process = self.scripted.iter().find(|process| process.pid == pid);
            // What the id names now, as the real call asks the handle it
            // is about to end the process with.
            let image = process
                .and_then(|process| process.image_at_end.as_ref().or(process.image.as_ref()));
            let Some(process) =
                process.filter(|_| image.is_some_and(|image| belongs_to(image, directory)))
            else {
                // Gone from the list: the program that was there has exited.
                self.gone.borrow_mut().push(pid);
                return Ok(Terminated::Gone);
            };
            let ending = FakeEnding { pid, signals: process.signals, asked_at: self.elapsed.get() };
            match process.on_end {
                OnEnd::Refused => Err(format!(
                    "(end process {pid}): expected the process ended | received: Access is denied. (os error 5)"
                )),
                OnEnd::AlreadyLeaving => {
                    self.gone.borrow_mut().push(pid);
                    Ok(Terminated::Leaving(ending))
                }
                OnEnd::Leaves => {
                    self.ended.borrow_mut().push(pid);
                    Ok(Terminated::Ended(ending))
                }
            }
        }

        fn has_exited(&self, ending: &FakeEnding, within: Duration) -> Result<bool, String> {
            self.waited.borrow_mut().push(FakeWait {
                pid: ending.pid,
                asked_so_far: self.asked.borrow().len(),
                within,
            });
            let now = self.elapsed.get();
            match ending.signals {
                Signals::After(after) => {
                    // The processes end in parallel: it is signaled `after`
                    // it was asked to end, whichever wait comes first.
                    let signaled_at = ending.asked_at + after;
                    let seen = signaled_at <= now + within;
                    // A wait that sees the exit ends there, and not before the
                    // wait began; one that doesn't runs out its time.
                    self.elapsed.set(if seen { now.max(signaled_at) } else { now + within });
                    Ok(seen)
                }
                Signals::Never => {
                    self.elapsed.set(now + within);
                    Ok(false)
                }
                Signals::Fails => Err(format!(
                    "(wait for process {}): expected the process exited or still running | received: wait result 0xffffffff (The handle is invalid. (os error 6))",
                    ending.pid
                )),
            }
        }

        fn now(&self) -> Instant {
            epoch() + self.elapsed.get()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;
    use std::fs;
    use std::process::{Child, Command, Stdio};

    const FOLDER: &str = r"C:\Program Files\SysPilot-Test.msi";
    const OWN_PID: u32 = 100;
    /// A bound a test never reaches unless it is testing the bound.
    const FAR: Duration = Duration::from_secs(60);
    const QUICK: Duration = Duration::from_millis(1);

    fn folder() -> &'static Path {
        Path::new(FOLDER)
    }

    fn image(name: &str) -> String {
        format!(r"{FOLDER}\{name}")
    }

    fn names(running: &[Running]) -> Vec<String> {
        running.iter().map(Running::to_string).collect()
    }

    fn program(pid: u32, name: &str) -> Running {
        Running { pid, name: name.into() }
    }

    #[test]
    fn nothing_to_wait_for_returns_at_the_first_look() {
        let table = FakeProcessTable::default();
        let outcome = wait_for_exit(&table, folder(), OWN_PID, FAR, QUICK);
        assert_eq!(outcome, Ok(Wait::Done(None)), "(wait for none): expected no wait");
        assert_eq!(table.looks(), 1, "(looks at the process list): expected 1");
    }

    #[test]
    fn waits_until_the_programs_have_ended() {
        let table = FakeProcessTable::default().running(4120, &image("syspilot.exe"), 3).running(
            4188,
            &image("syspilot-sensors.exe"),
            5,
        );
        let outcome = wait_for_exit(&table, folder(), OWN_PID, FAR, QUICK);
        assert!(
            matches!(outcome, Ok(Wait::Done(Some(_)))),
            "(wait): expected Ok(Done(Some(waited))) | received: {outcome:?}"
        );
        // The app is there for looks 1 to 3 and the worker for 1 to 5; the
        // sixth look finds neither.
        assert_eq!(table.looks(), 6, "(looks at the process list): expected 6");
    }

    #[test]
    fn gives_up_at_the_bound_and_names_what_still_runs() {
        let table = FakeProcessTable::default()
            .running(4120, &image("syspilot.exe"), usize::MAX)
            .running(4188, &image("syspilot-sensors.exe"), usize::MAX);
        let started = Instant::now();
        let outcome = wait_for_exit(&table, folder(), OWN_PID, Duration::from_millis(50), QUICK);
        assert!(started.elapsed() >= Duration::from_millis(50), "(wait): expected the whole bound");
        assert_eq!(
            outcome,
            Ok(Wait::TimedOut(vec![
                program(4120, "syspilot.exe"),
                program(4188, "syspilot-sensors.exe")
            ]))
        );
        assert!(
            table.looks() > 2,
            "(looks at the process list): expected several | received: {}",
            table.looks()
        );
    }

    #[test]
    fn with_no_time_to_wait_there_is_one_look() {
        // A program that is gone at that look is fine, one that is not is
        // reported.
        let table = FakeProcessTable::default().running(4120, &image("syspilot.exe"), 0);
        assert_eq!(
            wait_for_exit(&table, folder(), OWN_PID, Duration::ZERO, QUICK),
            Ok(Wait::Done(None))
        );
        assert_eq!(table.looks(), 1, "(looks at the process list): expected 1");
        let table = FakeProcessTable::default().running(4120, &image("syspilot.exe"), 1);
        let outcome = wait_for_exit(&table, folder(), OWN_PID, Duration::ZERO, QUICK);
        assert_eq!(outcome, Ok(Wait::TimedOut(vec![program(4120, "syspilot.exe")])));
    }

    #[test]
    fn the_process_that_asks_is_not_waited_for() {
        // The uninstall itself is a syspilot-svc.exe in the folder.
        let table =
            FakeProcessTable::default().running(OWN_PID, &image("syspilot-svc.exe"), usize::MAX);
        assert_eq!(wait_for_exit(&table, folder(), OWN_PID, FAR, QUICK), Ok(Wait::Done(None)));
        // Another one is: a service that was stopped moments ago.
        let table = FakeProcessTable::default()
            .running(OWN_PID, &image("syspilot-svc.exe"), usize::MAX)
            .running(7, &image("syspilot-svc.exe"), 2);
        let outcome = wait_for_exit(&table, folder(), OWN_PID, FAR, QUICK);
        assert!(
            matches!(outcome, Ok(Wait::Done(Some(_)))),
            "(wait): expected a wait for pid 7 | received: {outcome:?}"
        );
        assert_eq!(table.looks(), 3);
    }

    #[test]
    fn only_listed_programs_in_exactly_this_folder_count() {
        let table = FakeProcessTable::default()
            // Counted: each listed name, one only in another case.
            .running(1, &image("syspilot.exe"), 1)
            .running(2, &image("SYSPILOT-SENSORS.EXE"), 1)
            .running(3, &image("syspilot-tune.exe"), 1)
            .running(4, &image("syspilot-update.exe"), 1)
            .running(5, &image("syspilot-svc.exe"), 1)
            // A folder written in other case is the same folder.
            .running(6, r"c:\program files\syspilot-test.msi\syspilot.exe", 1)
            // Not counted: a folder beside this one with the same start...
            .running(10, &format!("{FOLDER}.old\\syspilot.exe"), 1)
            // ... one inside it ...
            .running(11, &image(r"en-us\syspilot.exe"), 1)
            // ... the folder above it ...
            .running(12, r"C:\Program Files\syspilot.exe", 1)
            // ... a program that is not SysPilot's, from this folder ...
            .running(13, &image("notepad.exe"), 1)
            .running(14, &image("syspilot-ui.exe"), 1)
            // ... and one that cannot say where it runs from.
            .unreadable(15, "syspilot.exe", 1);
        let running = running_from(&table, folder(), OWN_PID).unwrap();
        assert_eq!(
            names(&running),
            [
                "syspilot.exe (1)",
                "SYSPILOT-SENSORS.EXE (2)",
                "syspilot-tune.exe (3)",
                "syspilot-update.exe (4)",
                "syspilot-svc.exe (5)",
                "syspilot.exe (6)",
            ],
            "(programs in {FOLDER}): expected the six listed names there"
        );
    }

    #[test]
    fn a_list_that_cannot_be_read_ends_the_wait_with_the_reason() {
        let table = FakeProcessTable::default().failing("access denied");
        let outcome = wait_for_exit(&table, folder(), OWN_PID, FAR, QUICK);
        assert_eq!(
            outcome,
            Err("(process list): expected the running processes | received: access denied".into())
        );
        assert_eq!(table.looks(), 1, "(looks at the process list): expected 1");
    }

    /// A bound for a test that reaches it, and the grace after it.
    const SHORT: Duration = Duration::from_millis(20);

    fn end_after(table: &FakeProcessTable) -> Result<Outcome, String> {
        wait_then_end(table, folder(), OWN_PID, SHORT, SHORT, QUICK)
    }

    #[test]
    fn nothing_running_is_nothing_to_end() {
        let table = FakeProcessTable::default();
        assert_eq!(
            end_after(&table),
            Ok(Outcome { waited: None, ended: vec![], survivors: vec![] })
        );
        assert_eq!(
            table.asked_to_end(),
            Vec::<u32>::new(),
            "(programs asked to end): expected none"
        );
    }

    #[test]
    fn a_program_that_leaves_in_time_is_not_ended() {
        let table = FakeProcessTable::default().running(4120, &image("syspilot.exe"), 3);
        let outcome = wait_then_end(&table, folder(), OWN_PID, FAR, SHORT, QUICK).unwrap();
        assert!(outcome.waited.is_some(), "(wait): expected a wait | received: {outcome:?}");
        assert_eq!((outcome.ended, outcome.survivors), (vec![], vec![]));
        assert_eq!(
            table.asked_to_end(),
            Vec::<u32>::new(),
            "(programs asked to end): expected none"
        );
    }

    #[test]
    fn a_program_still_running_at_the_bound_is_ended() {
        // The app that never closes, and a worker that left on its own.
        let table = FakeProcessTable::default()
            .running(4120, &image("syspilot.exe"), usize::MAX)
            .running(4188, &image("syspilot-sensors.exe"), 2);
        let outcome = end_after(&table).unwrap();
        assert_eq!(outcome.waited, Some(SHORT), "(wait): expected the whole bound");
        assert_eq!(outcome.ended, vec![program(4120, "syspilot.exe")]);
        assert_eq!(outcome.survivors, Vec::<String>::new());
        assert_eq!(table.asked_to_end(), vec![4120], "(programs asked to end): expected only 4120");
    }

    #[test]
    fn the_program_that_asks_is_not_ended() {
        let table =
            FakeProcessTable::default().running(OWN_PID, &image("syspilot-svc.exe"), usize::MAX);
        assert_eq!(
            end_after(&table),
            Ok(Outcome { waited: None, ended: vec![], survivors: vec![] })
        );
        assert_eq!(
            table.asked_to_end(),
            Vec::<u32>::new(),
            "(programs asked to end): expected none"
        );
    }

    #[test]
    fn a_program_that_stays_after_it_was_ended_is_named() {
        let table = FakeProcessTable::default().staying(4120, &image("syspilot.exe"));
        let outcome = end_after(&table).unwrap();
        assert!(
            outcome.ended.is_empty(),
            "(ended programs): expected none | received: {:?}",
            outcome.ended
        );
        assert_eq!(
            outcome.survivors,
            vec![
                "(end syspilot.exe (4120)): expected it exited within 0.02 s | received: still running"
                    .to_string()
            ]
        );
    }

    #[test]
    fn a_program_is_not_told_as_ended_until_its_process_has_exited() {
        // `TerminateProcess` has returned and the process is still being torn
        // down: it holds its files, and the installer would meet them in use.
        let slow = || {
            FakeProcessTable::default().slow_to_exit(
                4120,
                &image("syspilot.exe"),
                Duration::from_secs(1),
            )
        };
        // The grace is over before the process has exited.
        let outcome = end_after(&slow()).unwrap();
        assert!(
            outcome.ended.is_empty(),
            "(ended programs): expected none while the process runs | received: {:?}",
            outcome.ended
        );
        assert_eq!(
            outcome.survivors,
            vec![
                "(end syspilot.exe (4120)): expected it exited within 0.02 s | received: still running"
                    .to_string()
            ]
        );
        // With the time it needs, the same program is ended.
        let outcome = wait_then_end(&slow(), folder(), OWN_PID, SHORT, FAR, QUICK).unwrap();
        assert_eq!(outcome.ended, vec![program(4120, "syspilot.exe")]);
        assert_eq!(outcome.survivors, Vec::<String>::new());
    }

    #[test]
    fn every_program_is_asked_to_end_before_any_is_waited_for_within_one_grace() {
        // The first never exits: it must not use up the time of the second.
        let table = FakeProcessTable::default().staying(4120, &image("syspilot.exe")).slow_to_exit(
            4188,
            &image("syspilot-sensors.exe"),
            Duration::from_millis(5),
        );
        let grace = Duration::from_secs(30);
        let outcome = wait_then_end(&table, folder(), OWN_PID, SHORT, grace, QUICK).unwrap();
        let waits = table.waits();
        assert_eq!(
            waits.iter().map(|wait| (wait.pid, wait.asked_so_far)).collect::<Vec<_>>(),
            vec![(4120, 2), (4188, 2)],
            "(waits for an exit): expected both programs asked to end before the first wait"
        );
        // The table's clock only moves when a wait runs out its time: the
        // first wait gets the whole grace and a program that never exits uses
        // all of it, so the second gets none. It still sees that program has
        // exited, as the two were ended together and it was signaled meanwhile.
        assert_eq!(
            waits.iter().map(|wait| wait.within).collect::<Vec<_>>(),
            vec![grace, Duration::ZERO],
            "(time given to each wait): expected one grace shared, the rest of it for the second | received: {waits:?}"
        );
        assert_eq!(outcome.ended, vec![program(4188, "syspilot-sensors.exe")]);
        assert_eq!(outcome.survivors.len(), 1, "(survivors): expected only 4120 | {outcome:?}");
    }

    #[test]
    fn each_wait_gets_what_the_ones_before_it_left_of_the_grace() {
        // Both are signaled meanwhile: the first wait ends at 5 ms, the second
        // has the rest of the 100 ms and finds its program signaled at 12 ms.
        let table = FakeProcessTable::default()
            .slow_to_exit(4120, &image("syspilot.exe"), Duration::from_millis(5))
            .slow_to_exit(4188, &image("syspilot-sensors.exe"), Duration::from_millis(12));
        let grace = Duration::from_millis(100);
        let outcome = wait_then_end(&table, folder(), OWN_PID, SHORT, grace, QUICK).unwrap();
        let waits = table.waits();
        assert_eq!(
            waits.iter().map(|wait| wait.within).collect::<Vec<_>>(),
            vec![grace, Duration::from_millis(95)],
            "(time given to each wait): expected the grace, then what the first left of it | received: {waits:?}"
        );
        assert_eq!(
            (outcome.ended, outcome.survivors),
            (
                vec![program(4120, "syspilot.exe"), program(4188, "syspilot-sensors.exe")],
                Vec::<String>::new()
            )
        );
    }

    #[test]
    fn a_program_already_leaving_is_waited_for_and_not_told_as_ended() {
        let image = image("syspilot.exe");
        // It exits in time: waited for, and nothing is said of it.
        let table = FakeProcessTable::default().already_leaving(4120, &image, QUICK);
        let outcome = wait_then_end(&table, folder(), OWN_PID, SHORT, FAR, QUICK).unwrap();
        assert_eq!((outcome.ended, outcome.survivors), (vec![], vec![]));
        assert_eq!(table.waits().len(), 1, "(waits for an exit): expected one for 4120");
        assert_eq!(table.ended_ids(), Vec::<u32>::new(), "(programs ended): expected none");
        // It does not: it is named, as one that was ended would be.
        let table = FakeProcessTable::default().already_leaving(4120, &image, FAR);
        let outcome = end_after(&table).unwrap();
        assert_eq!(outcome.ended, vec![]);
        assert_eq!(
            outcome.survivors,
            vec![
                "(end syspilot.exe (4120)): expected it exited within 0.02 s | received: still running"
                    .to_string()
            ]
        );
    }

    #[test]
    fn a_wait_that_fails_is_named() {
        let table = FakeProcessTable::default().unwaitable(4120, &image("syspilot.exe"));
        let outcome = end_after(&table).unwrap();
        assert_eq!(outcome.ended, vec![]);
        assert_eq!(
            outcome.survivors,
            vec![
                "(wait for process 4120): expected the process exited or still running | received: wait result 0xffffffff (The handle is invalid. (os error 6))"
                    .to_string()
            ]
        );
    }

    #[test]
    fn a_program_that_cannot_be_ended_says_why() {
        let table = FakeProcessTable::default().protected(4120, &image("syspilot.exe"));
        let outcome = end_after(&table).unwrap();
        assert!(
            outcome.ended.is_empty(),
            "(ended programs): expected none | received: {:?}",
            outcome.ended
        );
        assert_eq!(
            outcome.survivors,
            vec![
                "(end process 4120): expected the process ended | received: Access is denied. (os error 5)"
                    .to_string()
            ]
        );
    }

    #[test]
    fn an_id_taken_over_since_the_look_is_not_ended() {
        // The app exited after the last look and another program, in another
        // folder, got its id. Nothing may be ended, and nothing is told as
        // ended.
        let table = FakeProcessTable::default().replaced(
            4120,
            &image("syspilot.exe"),
            r"C:\Windows\System32\syspilot.exe",
        );
        let outcome = end_after(&table).unwrap();
        assert_eq!(table.asked_to_end(), vec![4120], "(programs asked to end): expected 4120");
        assert_eq!(table.ended_ids(), Vec::<u32>::new(), "(programs ended): expected none");
        assert!(
            outcome.ended.is_empty(),
            "(ended programs): expected none | received: {:?}",
            outcome.ended
        );
        assert!(
            outcome.survivors.is_empty(),
            "(programs that stayed): expected none | received: {:?}",
            outcome.survivors
        );
    }

    #[test]
    fn an_id_that_now_runs_another_program_of_the_folder_is_not_ended() {
        // Same folder, a name that isn't one of the installed programs.
        let table = FakeProcessTable::default().replaced(
            4120,
            &image("syspilot.exe"),
            &image("notepad.exe"),
        );
        let outcome = end_after(&table).unwrap();
        assert_eq!(table.ended_ids(), Vec::<u32>::new(), "(programs ended): expected none");
        assert!(
            outcome.ended.is_empty(),
            "(ended programs): expected none | received: {:?}",
            outcome.ended
        );
    }

    #[test]
    fn a_list_that_cannot_be_read_ends_nothing() {
        let table = FakeProcessTable::default()
            .running(4120, &image("syspilot.exe"), usize::MAX)
            .failing("access denied");
        assert_eq!(
            end_after(&table),
            Err("(process list): expected the running processes | received: access denied".into())
        );
        assert_eq!(
            table.asked_to_end(),
            Vec::<u32>::new(),
            "(programs asked to end): expected none"
        );
    }

    #[test]
    fn what_happened_is_told_in_one_message_and_silence_is_none() {
        let done = |waited, ended: Vec<Running>, survivors: Vec<String>| {
            describe(Path::new(r"C:\x"), Ok(Outcome { waited, ended, survivors }))
        };
        assert_eq!(done(None, vec![], vec![]), None);
        assert_eq!(
            done(Some(Duration::from_millis(1250)), vec![], vec![]),
            Some("Waited 1.2 s for the SysPilot programs in this folder to exit.".into())
        );
        assert_eq!(
            done(
                Some(Duration::from_secs(10)),
                vec![program(4120, "syspilot.exe"), program(4188, "syspilot-sensors.exe")],
                vec![]
            )
            .as_deref(),
            Some(
                "(processes in C:\\x): expected none within 10 s | received: \
                 syspilot.exe (4120), syspilot-sensors.exe (4188)\nEnded them."
            )
        );
        assert_eq!(
            done(
                Some(Duration::from_secs(10)),
                vec![program(4120, "syspilot.exe")],
                vec!["(end process 4188): expected the process ended | received: denied".into()]
            )
            .as_deref(),
            Some(
                "(processes in C:\\x): expected none within 10 s | received: syspilot.exe (4120)\n\
                 Ended them.\n\
                 (end process 4188): expected the process ended | received: denied\n\
                 Continuing: the files may stay in use."
            )
        );
        let told = describe(
            Path::new(r"C:\x"),
            Err("(process list): expected the running processes | received: denied".into()),
        );
        assert_eq!(
            told.as_deref(),
            Some(
                "(process list): expected the running processes | received: denied\n\
                 Continuing: the files may stay in use."
            )
        );
    }

    #[test]
    fn folders_are_compared_without_regard_to_case() {
        assert!(same_folder(Path::new(r"C:\A\B"), Path::new(r"c:\a\b")));
        assert!(!same_folder(Path::new(r"C:\A\B"), Path::new(r"C:\A\B\C")));
        assert!(!same_folder(Path::new(r"C:\A\B"), Path::new(r"C:\A\B2")));
    }

    #[test]
    fn each_program_the_service_starts_is_listed() {
        for program in [WORKER_EXECUTABLE, TUNER_EXECUTABLE, UPDATER_EXECUTABLE] {
            assert!(
                INSTALLED_PROGRAMS.contains(&program),
                "(INSTALLED_PROGRAMS): expected {program}"
            );
        }
    }

    #[test]
    fn a_walk_ends_at_no_more_files_and_fails_at_anything_else() {
        assert_eq!(walk_ended(ERROR_NO_MORE_FILES), Ok(()));
        // 5 is ERROR_ACCESS_DENIED.
        let failure = walk_ended(5).unwrap_err();
        assert!(
            failure.starts_with("(process list): expected the end of the list | received: "),
            "(walk that failed part way): expected an error naming it | received: {failure}"
        );
    }

    /// A copy of `ping.exe` named `name` in a folder of its own under the
    /// system temp directory, running for a long time until it is ended.
    /// The child is killed before its folder, a field, is removed.
    struct RealProgram {
        folder: TempDir,
        child: Child,
    }

    impl RealProgram {
        /// The folder as the system reports it for the running process: the
        /// temp directory may be written with 8.3 names that it spells out.
        fn folder_as_reported(&self) -> PathBuf {
            let image = SystemProcesses.image_path(self.child.id());
            let parent = image.as_deref().and_then(Path::parent).map(Path::to_owned);
            parent.unwrap_or_else(|| self.folder.path().to_owned())
        }

        fn start(tag: &str, name: &str) -> Self {
            use std::os::windows::process::CommandExt;
            // Owned from here, so a copy or start that fails still removes it.
            let folder = TempDir::created("processes", tag);
            let system = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap();
            let copy = folder.path().join(name);
            fs::copy(system.join(r"System32\PING.EXE"), &copy).unwrap();
            let child = Command::new(&copy)
                .args(["-n", "120", "127.0.0.1"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
                .spawn()
                .unwrap();
            Self { folder, child }
        }
    }

    impl Drop for RealProgram {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    #[test]
    fn the_system_lists_this_process_and_where_it_runs_from() {
        let pid = std::process::id();
        let executable = std::env::current_exe().unwrap();
        let name = executable.file_name().unwrap().to_string_lossy().into_owned();
        let listed = SystemProcesses.processes().unwrap();
        assert!(
            listed
                .iter()
                .any(|(listed_pid, listed_name)| *listed_pid == pid && *listed_name == name),
            "(process list): expected {name} ({pid}) | received: {} processes",
            listed.len()
        );
        let image = SystemProcesses.image_path(pid);
        assert!(
            image.as_deref().is_some_and(|image| same_folder(image, &executable)),
            "(image path of {pid}): expected {} | received: {image:?}",
            executable.display()
        );
    }

    #[test]
    fn a_process_that_does_not_exist_has_no_image_path() {
        assert_eq!(SystemProcesses.image_path(u32::MAX), None);
    }

    #[test]
    fn a_real_program_of_the_folder_is_waited_for_and_one_of_another_name_is_not() {
        let app = RealProgram::start("real", "syspilot.exe");
        let other = RealProgram::start("other", "notepad.exe");
        let own = std::process::id();

        // Held for its bound: reported with its real id.
        let folder = app.folder_as_reported();
        let bound = Duration::from_millis(300);
        let outcome = wait_for_exit(&SystemProcesses, &folder, own, bound, POLL);
        assert_eq!(outcome, Ok(Wait::TimedOut(vec![program(app.child.id(), "syspilot.exe")])));
        // Not a SysPilot name: nothing to wait for.
        let folder = other.folder_as_reported();
        assert_eq!(wait_for_exit(&SystemProcesses, &folder, own, FAR, POLL), Ok(Wait::Done(None)));
    }

    #[test]
    fn a_real_program_that_does_not_leave_is_ended() {
        let mut app = RealProgram::start("end", "syspilot.exe");
        let folder = app.folder_as_reported();
        let own = std::process::id();
        let bound = Duration::from_millis(300);
        let outcome =
            wait_then_end(&SystemProcesses, &folder, own, bound, Duration::from_secs(10), POLL)
                .unwrap();
        assert_eq!(
            (outcome.ended, outcome.survivors),
            (vec![program(app.child.id(), "syspilot.exe")], Vec::<String>::new()),
            "(program that outlived the bound): expected it ended"
        );
        // No polling: the outcome is only given once the handle that ended
        // the process is signaled, and `try_wait` asks the same object.
        // `TerminateProcess` returns before that, and the process list is no
        // witness: it stopped counting a process whose image can't be read
        // while its object was still unsignaled (#268).
        let state = app.child.try_wait().unwrap();
        assert!(
            state.is_some(),
            "(program that outlived the bound): expected the process exited | received: still running"
        );
    }

    #[test]
    fn a_real_process_is_ended_for_good_when_the_wait_for_it_returns() {
        let mut app = RealProgram::start("exited", "syspilot.exe");
        let folder = app.folder_as_reported();
        let ended = SystemProcesses.terminate(app.child.id(), &folder);
        let Ok(Terminated::Ended(ending)) = ended else {
            panic!("(end of a program of the folder): expected Ended | received: {ended:?}");
        };
        assert_eq!(
            SystemProcesses.has_exited(&ending, FAR),
            Ok(true),
            "(wait for the process to exit): expected it exited"
        );
        let state = app.child.try_wait().unwrap();
        assert!(
            state.is_some(),
            "(process the wait returned for): expected it exited | received: still running"
        );
    }

    #[test]
    fn a_real_process_is_waited_for_until_it_exits_and_not_before() {
        let mut app = RealProgram::start("waited", "syspilot.exe");
        let pid = app.child.id();
        // SAFETY: no pointers are passed; a failed open returns null, which
        // `OwnedHandle::new` rejects.
        let process = OwnedHandle::new(unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) });
        let ending = SystemEnding { pid, process: process.unwrap() };
        // It runs for two minutes: the wait ends at its bound, with no answer
        // but "not yet".
        assert_eq!(
            SystemProcesses.has_exited(&ending, Duration::from_millis(100)),
            Ok(false),
            "(wait for a process that runs): expected it still running at the bound"
        );
        app.child.kill().unwrap();
        assert_eq!(
            SystemProcesses.has_exited(&ending, FAR),
            Ok(true),
            "(wait for a process that was killed): expected it exited"
        );
    }

    #[test]
    fn ending_a_process_that_is_gone_ends_nothing() {
        let mut app = RealProgram::start("gone", "syspilot.exe");
        let pid = app.child.id();
        let folder = app.folder_as_reported();
        app.child.kill().unwrap();
        app.child.wait().unwrap();
        // The id may be listed for a moment more, and is then free. Either
        // way nothing is ended here: it is gone, or, when it still names the
        // process whose handle the child holds, one that has exited.
        let result = SystemProcesses.terminate(pid, &folder);
        match result {
            Ok(Terminated::Gone) => {}
            Ok(Terminated::Leaving(ending)) => assert_eq!(
                SystemProcesses.has_exited(&ending, FAR),
                Ok(true),
                "(process that exited before it was asked to end): expected it exited"
            ),
            other => panic!(
                "(end of a process that is gone): expected Gone or Leaving | received: {other:?}"
            ),
        }
    }

    #[test]
    fn a_process_of_another_folder_is_not_ended() {
        // The same program name in a folder other than the one asked about:
        // what an id taken over by another program looks like.
        let mut app = RealProgram::start("elsewhere", "syspilot.exe");
        let other = RealProgram::start("asked", "syspilot.exe");
        let asked = other.folder_as_reported();
        let result = SystemProcesses.terminate(app.child.id(), &asked);
        assert!(
            matches!(result, Ok(Terminated::Gone)),
            "(end of a program of another folder): expected Gone | received: {result:?}"
        );
        let state = app.child.try_wait().unwrap();
        assert!(
            state.is_none(),
            "(program of another folder): expected it left running | received: {state:?}"
        );
    }

    #[test]
    fn a_process_of_another_name_is_not_ended() {
        let mut other = RealProgram::start("renamed", "notepad.exe");
        let folder = other.folder_as_reported();
        let result = SystemProcesses.terminate(other.child.id(), &folder);
        assert!(
            matches!(result, Ok(Terminated::Gone)),
            "(end of a program of another name): expected Gone | received: {result:?}"
        );
        let state = other.child.try_wait().unwrap();
        assert!(
            state.is_none(),
            "(program of another name): expected it left running | received: {state:?}"
        );
    }

    #[test]
    fn a_real_program_that_ends_while_waiting_lets_the_wait_finish() {
        let mut app = RealProgram::start("ends", "syspilot.exe");
        let folder = app.folder_as_reported();
        let own = std::process::id();
        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| {
                wait_for_exit(&SystemProcesses, &folder, own, Duration::from_secs(30), POLL)
            });
            std::thread::sleep(Duration::from_millis(300));
            app.child.kill().unwrap();
            let outcome = waiting.join().unwrap();
            assert!(
                matches!(outcome, Ok(Wait::Done(Some(_)))),
                "(wait for the program to end): expected Ok(Done(Some(waited))) | received: {outcome:?}"
            );
        });
    }
}
