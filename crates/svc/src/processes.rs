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
//! A process holds its files until its object is signaled, and neither the
//! process list nor the image path says when that is: while a process is torn
//! down, its image path stops being readable before the object is signaled,
//! and `TerminateProcess` returns before either. So a program is held open
//! from the first look that finds it to be a SysPilot program of the folder,
//! and from then on only the handle says whether it has exited: it is waited
//! for until it is signaled, and ended and reported as ended only after that.
//! The handle also keeps the process id from passing to another program, so
//! the program need not be identified again before it is ended.
//!
//! What can be seen of the system goes through [`ProcessTable`], so the
//! waiting is tested against `FakeProcessTable`, which plays a script, and
//! only a few tests start real processes. The time goes through it too, the
//! clock and the sleep between two looks: the fake moves its clock by what
//! the wait sleeps, so how many looks fit in a bound does not depend on how
//! fast the machine runs them.

use std::fmt;
use std::io;
use std::os::windows::ffi::OsStringExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use syspilot_proto::tuning::TUNER_EXECUTABLE;
use syspilot_proto::update::UPDATER_EXECUTABLE;
use syspilot_proto::win::{OwnedHandle, from_wide, last_error_code};
use syspilot_proto::worker::WORKER_EXECUTABLE;
use windows_sys::Win32::Foundation::{ERROR_NO_MORE_FILES, WAIT_OBJECT_0, WAIT_TIMEOUT};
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
/// its stop by a moment), the command-line client, the sensor worker, the tuner and the updater.
const INSTALLED_PROGRAMS: [&str; 6] = [
    "syspilot.exe",
    "syspilot-svc.exe",
    crate::cli_helper::EXECUTABLE,
    WORKER_EXECUTABLE,
    TUNER_EXECUTABLE,
    UPDATER_EXECUTABLE,
];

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

/// What came of asking a held process to end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Terminated {
    /// This call ended the process, which may not have exited yet.
    Ended,
    /// The process refused to end because it was already on its way out. It
    /// was not ended by this call, but it may not have exited yet.
    Leaving,
}

/// What the system can say about its running processes.
pub trait ProcessTable {
    /// A process of a SysPilot program, held open. For the system it is a
    /// handle to the process: it says whether the process has exited, and
    /// while it is open the process id can't pass to another program.
    type Held;

    /// The id and image file name (`syspilot.exe`, no directory) of every
    /// running process.
    fn processes(&self) -> Result<Vec<(u32, String)>, String>;

    /// Opens process `pid` and holds it if it is a SysPilot program that runs
    /// from `directory`, which is asked of the open handle: Windows reuses a
    /// process id soon after its process exits, so the id from the process
    /// list may name an unrelated program by now, and this runs as
    /// LocalSystem. A process that is on its way out and whose image can no
    /// longer be read is held too, as that is how a program being torn down
    /// looks. `None` for a process that is gone, is another program, or can't
    /// be identified.
    fn hold(&self, pid: u32, directory: &Path) -> Option<Self::Held>;

    /// Waits up to `within` for the held process to have exited, which is
    /// when it no longer holds its files: `Ok(true)` when it has, `Ok(false)`
    /// when it was still running after `within`.
    fn has_exited(&self, held: &Self::Held, within: Duration) -> Result<bool, String>;

    /// Ends the held process. Ending only starts the end of the process, so
    /// wait for it with [`ProcessTable::has_exited`], which is also how a
    /// process that refuses to end is told from one that exits by itself.
    fn terminate(&self, held: &Self::Held) -> Result<Terminated, String>;

    /// The time as this table sees it, which is what bounds are counted
    /// against: the system clock, unless a fake plays another.
    fn now(&self) -> Instant {
        Instant::now()
    }

    /// Lets `pause` go by on the clock of [`ProcessTable::now`], which is how
    /// the wait between two looks passes: the thread sleeps, unless a fake
    /// plays the time and moves its clock instead.
    fn sleep(&self, pause: Duration) {
        std::thread::sleep(pause);
    }
}

/// A process held open: its id, and a handle that can wait for it and ask
/// about it, and end it when the system allowed that.
#[derive(Debug)]
pub struct SystemHeld {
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

/// Whether an opened process is one to hold: `image` is the path of its
/// executable when that could be read, and `exiting` whether it is on its way
/// out (only meaningful without an image).
///
/// With an image, it decides: an installed program in `directory`, and nothing
/// else. Without one, a process on its way out is held, because that is how a
/// program being torn down looks and it still holds its files. One that is
/// not exiting can't be identified, and holding it would let the service wait
/// for, and end, a process it knows nothing about: it is left alone.
fn wanted(image: Option<&Path>, exiting: bool, directory: &Path) -> bool {
    match image {
        Some(image) => belongs_to(image, directory),
        None => exiting,
    }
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

/// Opens process `pid` with `rights`, or `None` when it can't be: there is no
/// such process, or the caller may not have these rights to it.
fn open_process(pid: u32, rights: u32) -> Option<OwnedHandle> {
    // SAFETY: no pointers are passed.
    let process = unsafe { OpenProcess(rights, 0, pid) };
    // SAFETY: `OpenProcess` returned `process` to this caller alone, or null
    // on failure, which `new` refuses.
    unsafe { OwnedHandle::new(process) }.ok()
}

/// Whether `process`, opened with at least `PROCESS_QUERY_LIMITED_INFORMATION`,
/// has an exit status: it was ended or is ending, whether or not its exit is
/// done, which is when its object is signaled.
fn has_exit_status(process: &OwnedHandle) -> bool {
    let mut exit_code = 0u32;
    // SAFETY: `process` was opened with the right this call needs; `exit_code`
    // is a valid out-pointer.
    let known = unsafe { GetExitCodeProcess(process.raw(), &mut exit_code) } != 0;
    known && exit_code != STILL_ACTIVE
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
    type Held = SystemHeld;

    fn processes(&self) -> Result<Vec<(u32, String)>, String> {
        let failed = |error: io::Error| {
            format!("(process list): expected the running processes | received: {error}")
        };
        // SAFETY: a process snapshot takes no process id and has no
        // preconditions.
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        // SAFETY: `CreateToolhelp32Snapshot` returned `snapshot` to this
        // caller alone, or `INVALID_HANDLE_VALUE` on failure, which `new`
        // refuses.
        let snapshot = unsafe { OwnedHandle::new(snapshot) }.map_err(failed)?;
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

    fn hold(&self, pid: u32, directory: &Path) -> Option<SystemHeld> {
        let waiting = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE;
        // With the right to end the process when the system gives it. A handle
        // that may not is still worth holding: it waits, and ending the
        // process is then refused and said so.
        let process = open_process(pid, waiting | PROCESS_TERMINATE)
            .or_else(|| open_process(pid, waiting))?;
        // Asked of the handle that is kept, so the id can't change hands
        // after this: what is waited for and ended is known to be SysPilot's.
        let image = image_of(&process);
        // Only asked when there is no image to tell by, which is also when
        // the answer matters.
        let exiting = image.is_none() && has_exit_status(&process);
        wanted(image.as_deref(), exiting, directory).then_some(SystemHeld { pid, process })
    }

    fn has_exited(&self, held: &SystemHeld, within: Duration) -> Result<bool, String> {
        // Whole milliseconds, rounded up so that a rest of the bound shorter
        // than one is still waited for. `u32::MAX` is `INFINITE`, which a
        // bound must never turn into.
        let millis = u32::try_from(within.as_nanos().div_ceil(1_000_000)).unwrap_or(u32::MAX - 1);
        // SAFETY: `held.process` is a valid process handle opened with
        // `PROCESS_SYNCHRONIZE`, as the call requires.
        match unsafe { WaitForSingleObject(held.process.raw(), millis) } {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            other => Err(format!(
                "(wait for process {}): expected the process exited or still running | received: \
                 wait result {other:#x} ({})",
                held.pid,
                io::Error::last_os_error()
            )),
        }
    }

    fn terminate(&self, held: &SystemHeld) -> Result<Terminated, String> {
        // SAFETY: `held.process` is a valid handle; if it was opened without
        // the right this call needs, the call fails with "access is denied",
        // which is reported below.
        if unsafe { TerminateProcess(held.process.raw(), 1) } != 0 {
            return Ok(Terminated::Ended);
        }
        let refusal = io::Error::last_os_error();
        // A process that ended by itself refuses with "access is denied" for
        // as long as something holds a handle to it. It was not ended here,
        // but its exit may still be going on: the exit code is set when the
        // process starts to end, the object is signaled when it is done.
        if has_exit_status(&held.process) {
            return Ok(Terminated::Leaving);
        }
        Err(format!("(end process {}): expected the process ended | received: {refusal}", held.pid))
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

/// How a wait for the programs of a folder ended. `H` is a held process
/// ([`ProcessTable::Held`]).
#[derive(Debug)]
pub enum Wait<H> {
    /// None was running: `None` when that was so at the first look, and how
    /// long it took to get there otherwise.
    Done(Option<Duration>),
    /// These were still running when the bound passed, each held.
    TimedOut(Vec<(Running, H)>),
}

/// Waits until no SysPilot program runs from `directory`, for at most
/// `bound`, looking every `poll`. `own_pid` is not waited for.
///
/// Every look opens the programs of the folder that are not held yet
/// ([`ProcessTable::hold`]), and a held program is running until its handle
/// says it has exited: the process list is only where new ones are found, so
/// a program that has left the list, or whose image can't be read any more,
/// is not taken for one that has exited (#269).
///
/// Fails only when the processes cannot be listed: a bound that passes is a
/// result, with what was still running.
pub fn wait_for_exit<T: ProcessTable>(
    table: &T,
    directory: &Path,
    own_pid: u32,
    bound: Duration,
    poll: Duration,
) -> Result<Wait<T::Held>, String> {
    // Counted on the table's clock and slept on it too, so that a table that
    // plays the time decides how many looks fit in the bound, not how fast the
    // machine happens to run them.
    let start = table.now();
    let mut waited = false;
    let mut running: Vec<(Running, T::Held)> = Vec::new();
    loop {
        for (pid, name) in table.processes()? {
            let listed =
                INSTALLED_PROGRAMS.iter().any(|program| program.eq_ignore_ascii_case(&name));
            if pid == own_pid || !listed || running.iter().any(|(held, _)| held.pid == pid) {
                continue;
            }
            if let Some(process) = table.hold(pid, directory) {
                running.push((Running { pid, name }, process));
            }
        }
        // A wait that fails can't tell, so the program stays running: it is
        // asked again when it is ended, and named there if it still can't be.
        running.retain(|(_, process)| !table.has_exited(process, Duration::ZERO).unwrap_or(false));
        if running.is_empty() {
            return Ok(Wait::Done(waited.then(|| table.now().saturating_duration_since(start))));
        }
        let elapsed = table.now().saturating_duration_since(start);
        if elapsed >= bound {
            return Ok(Wait::TimedOut(running));
        }
        waited = true;
        // Not past the bound: the last look is at the bound itself.
        table.sleep(poll.min(bound - elapsed));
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

/// A program that was asked to end and is waited for.
struct Ending<H> {
    program: Running,
    process: H,
    /// What came of the request.
    asked: Result<Terminated, String>,
}

/// Waits as [`wait_for_exit`] does, for at most `bound`. What still runs then
/// is ended, and given `grace`, all together, to exit.
///
/// Ending is what the removal needs: a program that does not close holds its
/// files and, with them, the folder, which the installer tries to remove right
/// after this returns and does not try again. A program counts as ended when
/// its handle is signaled (see the module documentation). Every program is
/// asked to end before any is waited for, so one that is slow to exit does not
/// take the time of the others. One that refuses to end is waited for as well,
/// as it may exit by itself in the grace, and named only if it does not. Fails
/// only when the processes cannot be listed.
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
    let ending: Vec<_> = running
        .into_iter()
        .map(|(program, process)| {
            let asked = table.terminate(&process);
            Ending { program, process, asked }
        })
        .collect();
    // One bound for all of them, so that the last one waited for gets what is
    // left of it, which is all it needs if it has exited in the meantime.
    let deadline = table.now() + grace;
    let mut ended = Vec::new();
    let mut survivors = Vec::new();
    for Ending { program, process, asked } in ending {
        let left = deadline.saturating_duration_since(table.now());
        match (table.has_exited(&process, left), asked) {
            (Ok(true), Ok(Terminated::Ended)) => ended.push(program),
            // Already on its way out, or not ended here but gone all the
            // same: not told as ended.
            (Ok(true), _) => {}
            (Ok(false), Err(refusal)) => survivors.push(refusal),
            (Ok(false), Ok(_)) => survivors.push(format!(
                "(end {program}): expected it exited within {} s | received: still running",
                grace.as_secs_f64()
            )),
            (Err(why), _) => survivors.push(why),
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

    /// What asking a scripted process to end does.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum OnEnd {
        /// Its end begins.
        Leaves,
        /// The call fails with "access is denied".
        Refused,
        /// The call fails because the process is already ending by itself.
        AlreadyLeaving,
    }

    /// When the object of a scripted process that was asked to end is
    /// signaled, as `TerminateProcess` returns before it is.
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
        /// Where it runs from. `None` when it refuses to say, as a program
        /// that can't be queried does, whatever it is doing.
        image: Option<PathBuf>,
        /// For how many looks at the process list it is there.
        looks: usize,
        /// For how many looks its image can be read. Past that the process
        /// is being torn down: listed, not yet exited, and its image gone.
        readable_looks: usize,
        /// After how many looks its object is signaled when nothing asked it
        /// to end: the process exits by itself.
        exits_after: usize,
        on_end: OnEnd,
        signals: Signals,
        /// What its id runs by the time it is opened, when another program
        /// has taken the id over since the look at the list.
        image_at_open: Option<PathBuf>,
    }

    /// A process of the script that is held open.
    #[derive(Debug)]
    pub struct FakeHeld {
        pid: u32,
        /// The table's clock when it was asked to end, once it was.
        asked_at: Cell<Option<Duration>>,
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
    /// number of looks, then it has exited.
    #[derive(Default)]
    pub struct FakeProcessTable {
        scripted: Vec<FakeProcess>,
        looked: Cell<usize>,
        listing_fails: Option<String>,
        /// The ids that were ended, in order.
        ended: RefCell<Vec<u32>>,
        /// Every id that was asked to end, in order, whatever came of it.
        asked: RefCell<Vec<u32>>,
        /// Every wait for a process to exit, in order.
        waited: RefCell<Vec<FakeWait>>,
        /// How far the table's clock has moved. Only a sleep and a wait move
        /// it, by as long as each took, so a test can tell how much of a bound
        /// they used up. Nothing really waits.
        elapsed: Cell<Duration>,
    }

    /// Where the table's clock starts: any instant will do, as only the
    /// distance from it is played.
    fn epoch() -> Instant {
        static EPOCH: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);
        *EPOCH
    }

    impl FakeProcessTable {
        /// A process that runs `image`, listed for `looks` looks, after which
        /// it has exited by itself. Asked to end, it exits at once.
        pub fn running(mut self, pid: u32, image: &str, looks: usize) -> Self {
            let image = PathBuf::from(image);
            let name = image.file_name().map(|name| name.to_string_lossy().into_owned());
            self.scripted.push(FakeProcess {
                pid,
                name: name.unwrap_or_default(),
                image: Some(image),
                looks,
                readable_looks: usize::MAX,
                exits_after: looks,
                on_end: OnEnd::Leaves,
                signals: Signals::After(Duration::ZERO),
                image_at_open: None,
            });
            self
        }

        /// A process that runs `image` and is listed for `looks` looks, but
        /// whose image can be read for `readable` of them only: past that it
        /// is being torn down, and it exits when it leaves the list.
        pub fn tearing_down(self, pid: u32, image: &str, readable: usize, looks: usize) -> Self {
            self.running(pid, image, looks).readable_for(readable)
        }

        /// Sets for how many looks the image of the process added last can be
        /// read.
        pub fn readable_for(mut self, looks: usize) -> Self {
            if let Some(process) = self.scripted.last_mut() {
                process.readable_looks = looks;
            }
            self
        }

        /// Sets after how many looks the process added last has exited by
        /// itself, which may be later than it stays in the list.
        pub fn exiting_after_look(mut self, look: usize) -> Self {
            if let Some(process) = self.scripted.last_mut() {
                process.exits_after = look;
            }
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
            self.running(pid, image, usize::MAX)
                .on_end_of_last(OnEnd::Refused)
                .signaling(Signals::Never)
        }

        /// A process that can't be ended, as for [`Self::protected`], but exits
        /// by itself `after` it was asked to.
        pub fn protected_but_leaving(self, pid: u32, image: &str, after: Duration) -> Self {
            self.running(pid, image, usize::MAX)
                .on_end_of_last(OnEnd::Refused)
                .signaling(Signals::After(after))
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
                readable_looks: usize::MAX,
                exits_after: looks,
                on_end: OnEnd::Leaves,
                signals: Signals::After(Duration::ZERO),
                image_at_open: None,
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

        /// The waits made once something had been asked to end: the ones that
        /// give a program time to exit, not the looks of the first wait.
        pub fn waits_after_ending(&self) -> Vec<FakeWait> {
            self.waits().into_iter().filter(|wait| wait.asked_so_far > 0).collect()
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
                process.image_at_open = Some(PathBuf::from(later));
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

    impl FakeProcessTable {
        /// The script of process `pid`, which a held process always has.
        fn script_of(&self, pid: u32) -> Result<&FakeProcess, String> {
            self.scripted.iter().find(|process| process.pid == pid).ok_or_else(|| {
                format!("(scripted process {pid}): expected one | received: none of those ids")
            })
        }
    }

    impl ProcessTable for FakeProcessTable {
        type Held = FakeHeld;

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
                .map(|process| (process.pid, process.name.clone()))
                .collect())
        }

        fn hold(&self, pid: u32, directory: &Path) -> Option<FakeHeld> {
            let process = self.script_of(pid).ok()?;
            // What the id names now, as the real call asks the handle it opens.
            let image = process.image_at_open.as_ref().or(process.image.as_ref());
            let readable = self.looked.get() <= process.readable_looks;
            // A process of the script that has an image the script can't be
            // read any more is being torn down, which is what a real one
            // that is on its way out looks like. One that never says where it
            // runs from is not exiting, only unidentified.
            let exiting = image.is_some() && !readable;
            let seen = image.filter(|_| readable).map(PathBuf::as_path);
            wanted(seen, exiting, directory).then(|| FakeHeld { pid, asked_at: Cell::new(None) })
        }

        fn has_exited(&self, held: &FakeHeld, within: Duration) -> Result<bool, String> {
            self.waited.borrow_mut().push(FakeWait {
                pid: held.pid,
                asked_so_far: self.asked.borrow().len(),
                within,
            });
            let process = self.script_of(held.pid)?;
            if process.signals == Signals::Fails {
                return Err(format!(
                    "(wait for process {}): expected the process exited or still running | received: wait result 0xffffffff (The handle is invalid. (os error 6))",
                    held.pid
                ));
            }
            // By itself: it has exited once the script is past its last look.
            if self.looked.get() > process.exits_after {
                return Ok(true);
            }
            // Asked to end: the processes end in parallel, so it is signaled
            // `after` it was asked, whichever wait comes first.
            let signaled_at = match (process.signals, held.asked_at.get()) {
                (Signals::After(after), Some(asked_at)) => Some(asked_at + after),
                _ => None,
            };
            let now = self.elapsed.get();
            let seen = signaled_at.is_some_and(|signaled_at| signaled_at <= now + within);
            // A wait that sees the exit ends there, and not before the wait
            // began; one that doesn't runs out its time.
            self.elapsed.set(match signaled_at {
                Some(signaled_at) if seen => now.max(signaled_at),
                _ => now + within,
            });
            Ok(seen)
        }

        fn terminate(&self, held: &FakeHeld) -> Result<Terminated, String> {
            self.asked.borrow_mut().push(held.pid);
            held.asked_at.set(Some(self.elapsed.get()));
            let process = self.script_of(held.pid)?;
            // A process that has exited by itself refuses to end, and says it
            // is leaving, as the system does while something holds it.
            if self.looked.get() > process.exits_after {
                return Ok(Terminated::Leaving);
            }
            match process.on_end {
                OnEnd::Refused => Err(format!(
                    "(end process {}): expected the process ended | received: Access is denied. (os error 5)",
                    held.pid
                )),
                OnEnd::AlreadyLeaving => Ok(Terminated::Leaving),
                OnEnd::Leaves => {
                    self.ended.borrow_mut().push(held.pid);
                    Ok(Terminated::Ended)
                }
            }
        }

        fn now(&self) -> Instant {
            epoch() + self.elapsed.get()
        }

        fn sleep(&self, pause: Duration) {
            self.elapsed.set(self.elapsed.get() + pause);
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

    /// How a wait ended, with the process handles it holds left out.
    #[derive(Debug, PartialEq, Eq)]
    enum Seen {
        Done(Option<Duration>),
        TimedOut(Vec<Running>),
    }

    /// [`wait_for_exit`], as what a test compares.
    fn wait_seen<T: ProcessTable>(
        table: &T,
        directory: &Path,
        own_pid: u32,
        bound: Duration,
        poll: Duration,
    ) -> Result<Seen, String> {
        wait_for_exit(table, directory, own_pid, bound, poll).map(|wait| match wait {
            Wait::Done(waited) => Seen::Done(waited),
            Wait::TimedOut(running) => {
                Seen::TimedOut(running.into_iter().map(|(program, _)| program).collect())
            }
        })
    }

    #[test]
    fn nothing_to_wait_for_returns_at_the_first_look() {
        let table = FakeProcessTable::default();
        let outcome = wait_seen(&table, folder(), OWN_PID, FAR, QUICK);
        assert_eq!(outcome, Ok(Seen::Done(None)), "(wait for none): expected no wait");
        assert_eq!(table.looks(), 1, "(looks at the process list): expected 1");
    }

    #[test]
    fn waits_until_the_programs_have_ended() {
        let table = FakeProcessTable::default().running(4120, &image("syspilot.exe"), 3).running(
            4188,
            &image("syspilot-sensors.exe"),
            5,
        );
        let outcome = wait_seen(&table, folder(), OWN_PID, FAR, QUICK);
        // The app is there for looks 1 to 3 and the worker for 1 to 5; the
        // sixth look finds neither. A poll follows each of the first five, and
        // the wait is as long as those, on the table's clock.
        assert_eq!(
            outcome,
            Ok(Seen::Done(Some(5 * QUICK))),
            "(wait): expected Ok(Done(Some(5 ms))), five polls of {QUICK:?}"
        );
        assert_eq!(table.looks(), 6, "(looks at the process list): expected 6");
    }

    #[test]
    fn gives_up_at_the_bound_and_names_what_still_runs() {
        let table = FakeProcessTable::default()
            .running(4120, &image("syspilot.exe"), usize::MAX)
            .running(4188, &image("syspilot-sensors.exe"), usize::MAX);
        let started = table.now();
        let bound = Duration::from_millis(50);
        let outcome = wait_seen(&table, folder(), OWN_PID, bound, QUICK);
        let waited = table.now().saturating_duration_since(started);
        assert_eq!(
            waited, bound,
            "(time the wait took on the table's clock): expected the whole bound | received: {waited:?}"
        );
        assert_eq!(
            outcome,
            Ok(Seen::TimedOut(vec![
                program(4120, "syspilot.exe"),
                program(4188, "syspilot-sensors.exe")
            ]))
        );
        // A look every millisecond from 0 to 50 ms, the last at the bound.
        assert_eq!(
            table.looks(),
            51,
            "(looks at the process list): expected 51, one a millisecond from 0 to 50 ms | received: {}",
            table.looks()
        );
    }

    #[test]
    fn the_last_look_is_at_the_bound_when_the_poll_does_not_divide_it() {
        let table = FakeProcessTable::default().running(4120, &image("syspilot.exe"), usize::MAX);
        let started = table.now();
        let bound = Duration::from_millis(50);
        let outcome = wait_seen(&table, folder(), OWN_PID, bound, Duration::from_millis(30));
        assert_eq!(outcome, Ok(Seen::TimedOut(vec![program(4120, "syspilot.exe")])));
        // Looks at 0, 30 and 50 ms: the second sleep is cut to what the bound
        // has left, so the wait does not run on to 60 ms.
        let waited = table.now().saturating_duration_since(started);
        assert_eq!(
            waited, bound,
            "(time the wait took on the table's clock): expected the bound, 50 ms | received: {waited:?}"
        );
        assert_eq!(
            table.looks(),
            3,
            "(looks at the process list): expected 3, at 0, 30 and 50 ms | received: {}",
            table.looks()
        );
    }

    #[test]
    fn the_fake_moves_its_clock_by_what_it_sleeps() {
        let table = FakeProcessTable::default();
        let before = table.now();
        table.sleep(Duration::from_secs(10));
        table.sleep(Duration::from_millis(5));
        let passed = table.now().saturating_duration_since(before);
        assert_eq!(
            passed,
            Duration::from_millis(10_005),
            "(clock of the fake after sleeping 10 s and 5 ms): expected 10.005 s | received: {passed:?}"
        );
    }

    #[test]
    fn the_system_table_sleeps_on_the_system_clock() {
        let before = SystemProcesses.now();
        SystemProcesses.sleep(Duration::from_millis(40));
        let passed = SystemProcesses.now().saturating_duration_since(before);
        // At least half: a timer can wake a little early, and a loaded
        // machine only makes it later.
        assert!(
            passed >= Duration::from_millis(20),
            "(system clock after sleeping 40 ms): expected at least 20 ms | received: {passed:?}"
        );
    }

    #[test]
    fn with_no_time_to_wait_there_is_one_look() {
        // A program that is gone at that look is fine, one that is not is
        // reported.
        let table = FakeProcessTable::default().running(4120, &image("syspilot.exe"), 0);
        assert_eq!(
            wait_seen(&table, folder(), OWN_PID, Duration::ZERO, QUICK),
            Ok(Seen::Done(None))
        );
        assert_eq!(table.looks(), 1, "(looks at the process list): expected 1");
        let table = FakeProcessTable::default().running(4120, &image("syspilot.exe"), 1);
        let outcome = wait_seen(&table, folder(), OWN_PID, Duration::ZERO, QUICK);
        assert_eq!(outcome, Ok(Seen::TimedOut(vec![program(4120, "syspilot.exe")])));
    }

    #[test]
    fn the_process_that_asks_is_not_waited_for() {
        // The uninstall itself is a syspilot-svc.exe in the folder.
        let table =
            FakeProcessTable::default().running(OWN_PID, &image("syspilot-svc.exe"), usize::MAX);
        assert_eq!(wait_seen(&table, folder(), OWN_PID, FAR, QUICK), Ok(Seen::Done(None)));
        // Another one is: a service that was stopped moments ago.
        let table = FakeProcessTable::default()
            .running(OWN_PID, &image("syspilot-svc.exe"), usize::MAX)
            .running(7, &image("syspilot-svc.exe"), 2);
        let outcome = wait_seen(&table, folder(), OWN_PID, FAR, QUICK);
        assert!(
            matches!(outcome, Ok(Seen::Done(Some(_)))),
            "(wait): expected a wait for pid 7 | received: {outcome:?}"
        );
        assert_eq!(table.looks(), 3);
    }

    #[test]
    fn a_program_whose_image_can_no_longer_be_read_is_waited_for_until_it_exits() {
        // #269: the app is found at the first two looks. Torn down from the
        // third, it is still in the list and its object is not signaled, but
        // its image can't be read: a program that can't be identified is not
        // counted, which is how the wait used to end while it held its files.
        let table = FakeProcessTable::default().tearing_down(4120, &image("syspilot.exe"), 2, 6);
        let outcome = wait_seen(&table, folder(), OWN_PID, FAR, QUICK);
        assert!(
            matches!(outcome, Ok(Seen::Done(Some(_)))),
            "(wait): expected Ok(Done(Some(waited))) | received: {outcome:?}"
        );
        // Listed for looks 1 to 6 and exited after the sixth: the wait ends at
        // the seventh, the first at which its handle is signaled.
        assert_eq!(
            table.looks(),
            7,
            "(looks before the wait ended): expected the one after the process exited"
        );
    }

    #[test]
    fn a_program_that_leaves_the_list_before_it_exits_is_waited_for_until_it_exits() {
        // Gone from the list after the second look, exited after the fifth:
        // the list says nothing of the exit.
        let table = FakeProcessTable::default()
            .running(4120, &image("syspilot.exe"), 2)
            .exiting_after_look(5);
        let outcome = wait_seen(&table, folder(), OWN_PID, FAR, QUICK);
        assert!(
            matches!(outcome, Ok(Seen::Done(Some(_)))),
            "(wait): expected Ok(Done(Some(waited))) | received: {outcome:?}"
        );
        assert_eq!(
            table.looks(),
            6,
            "(looks before the wait ended): expected the one after the process exited"
        );
    }

    #[test]
    fn a_process_is_held_by_its_image_or_by_being_on_its_way_out() {
        let ours = image("syspilot.exe");
        let other_name = image("notepad.exe");
        let other_folder = r"C:\Windows\System32\syspilot.exe";
        // (what, image, exiting, held)
        let cases: [(&str, Option<&str>, bool, bool); 7] = [
            ("installed program of the folder", Some(&ours), false, true),
            ("installed program of the folder, exiting", Some(&ours), true, true),
            ("other name in the folder", Some(&other_name), false, false),
            ("other folder", Some(other_folder), false, false),
            // The image decides: a process that is leaving is not held for
            // it when the image says it is not SysPilot's.
            ("other folder, exiting", Some(other_folder), true, false),
            // What a program being torn down looks like.
            ("unreadable and on its way out", None, true, true),
            // Holding it would let the service wait for, and end, a process
            // it can't tell from an unrelated one with a SysPilot name.
            ("unreadable and still running", None, false, false),
        ];
        for (what, image, exiting, held) in cases {
            let image = image.map(Path::new);
            assert_eq!(
                wanted(image, exiting, folder()),
                held,
                "({what}): expected held={held} | received: image {image:?}, exiting {exiting}"
            );
        }
    }

    #[test]
    fn a_program_that_can_not_be_told_from_the_start_is_not_waited_for() {
        // Its image can't be read at the first look, and it is not on its way
        // out: nothing says it is SysPilot's.
        let table = FakeProcessTable::default().unreadable(4120, "syspilot.exe", usize::MAX);
        assert_eq!(wait_seen(&table, folder(), OWN_PID, FAR, QUICK), Ok(Seen::Done(None)));
        assert_eq!(table.looks(), 1, "(looks at the process list): expected 1");
    }

    #[test]
    fn the_fake_says_a_program_that_exited_by_itself_is_leaving_when_asked_to_end() {
        // As the system does: the program exited between the last look and
        // the end, and refusing to end it is not a failure.
        let table = FakeProcessTable::default().running(4120, &image("syspilot.exe"), 1);
        table.processes().unwrap();
        let held = table.hold(4120, folder()).expect("(hold at the first look): expected Some");
        table.processes().unwrap();
        assert_eq!(table.has_exited(&held, Duration::ZERO), Ok(true), "(exit after look 1)");
        assert_eq!(table.terminate(&held), Ok(Terminated::Leaving), "(end of an exited program)");
        assert_eq!(table.ended_ids(), Vec::<u32>::new(), "(programs ended): expected none");
    }

    #[test]
    fn a_program_that_is_found_while_it_is_torn_down_is_waited_for() {
        // Its image can't be read at the first look, but it is on its way
        // out: the exit status is set, so it is held and waited for.
        let table = FakeProcessTable::default().tearing_down(4120, &image("syspilot.exe"), 0, 4);
        let outcome = wait_seen(&table, folder(), OWN_PID, FAR, QUICK);
        assert!(
            matches!(outcome, Ok(Seen::Done(Some(_)))),
            "(wait): expected Ok(Done(Some(waited))) | received: {outcome:?}"
        );
        assert_eq!(table.looks(), 5, "(looks before the wait ended): expected 5");
    }

    #[test]
    fn a_program_that_has_exited_by_the_first_look_at_its_handle_is_nothing_to_wait_for() {
        // Found at the first look, and signaled before that look reaches its
        // handle: as the program of a real process that is ended between the
        // two. Not waited for, as one that had left the list already.
        let table = FakeProcessTable::default()
            .running(4120, &image("syspilot.exe"), 1)
            .exiting_after_look(0);
        let outcome = wait_seen(&table, folder(), OWN_PID, FAR, QUICK);
        assert_eq!(
            outcome,
            Ok(Seen::Done(None)),
            "(program signaled before the first look at its handle): expected no wait"
        );
        assert_eq!(table.looks(), 1, "(looks at the process list): expected 1");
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
            .running(6, &image("syspilot-ctl.exe"), 1)
            // A folder written in other case is the same folder.
            .running(7, r"c:\program files\syspilot-test.msi\syspilot.exe", 1)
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
        // No time to wait: one look, and what it found is still running.
        let Ok(Seen::TimedOut(running)) =
            wait_seen(&table, folder(), OWN_PID, Duration::ZERO, QUICK)
        else {
            panic!("(wait without time): expected the programs found at the first look");
        };
        assert_eq!(
            names(&running),
            [
                "syspilot.exe (1)",
                "SYSPILOT-SENSORS.EXE (2)",
                "syspilot-tune.exe (3)",
                "syspilot-update.exe (4)",
                "syspilot-svc.exe (5)",
                "syspilot-ctl.exe (6)",
                "syspilot.exe (7)",
            ],
            "(programs in {FOLDER}): expected all seven matching processes there"
        );
    }

    #[test]
    fn a_list_that_cannot_be_read_ends_the_wait_with_the_reason() {
        let table = FakeProcessTable::default().failing("access denied");
        let outcome = wait_seen(&table, folder(), OWN_PID, FAR, QUICK);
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
        // The fake's clock moves by what the wait sleeps: three looks find
        // the program running, so three one-millisecond pauses, and the
        // fourth finds it gone.
        assert_eq!(
            outcome.waited,
            Some(Duration::from_millis(3)),
            "(wait): expected three pauses | received: {outcome:?}"
        );
        assert_eq!((outcome.ended, outcome.survivors), (vec![], vec![]));
        assert_eq!(
            table.asked_to_end(),
            Vec::<u32>::new(),
            "(programs asked to end): expected none"
        );
    }

    #[test]
    fn a_program_still_running_at_the_bound_is_ended() {
        // The app that never closes, and a worker that left on its own. The
        // table plays the time, a millisecond a poll: the 20 ms bound has room
        // for 21 looks, however slow the machine, and the worker is gone at the
        // third (#320).
        let table = FakeProcessTable::default()
            .running(4120, &image("syspilot.exe"), usize::MAX)
            .running(4188, &image("syspilot-sensors.exe"), 2);
        let outcome = end_after(&table).unwrap();
        assert_eq!(outcome.waited, Some(SHORT), "(wait): expected the whole bound");
        assert_eq!(
            outcome.ended,
            vec![program(4120, "syspilot.exe")],
            "(programs ended at the bound): expected only the app, as the worker left on its third look"
        );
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
        let waits = table.waits_after_ending();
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
        let waits = table.waits_after_ending();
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
        assert_eq!(
            table.waits_after_ending().len(),
            1,
            "(waits for an exit): expected one for 4120"
        );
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
    fn a_program_that_refuses_to_end_and_exits_in_the_grace_is_not_named() {
        // Not ended here, but gone when the grace is over: nothing to say.
        let table = FakeProcessTable::default().protected_but_leaving(
            4120,
            &image("syspilot.exe"),
            Duration::from_millis(5),
        );
        let outcome = end_after(&table).unwrap();
        assert_eq!(
            (outcome.ended, outcome.survivors),
            (vec![], Vec::<String>::new()),
            "(program that refused to end and then exited): expected it not named"
        );
        assert_eq!(table.asked_to_end(), vec![4120], "(programs asked to end): expected 4120");
        assert_eq!(table.ended_ids(), Vec::<u32>::new(), "(programs ended): expected none");
    }

    #[test]
    fn a_program_that_was_tearing_down_when_found_is_waited_for_past_the_bound() {
        // #269: its image can't be read from the first look, so it can't be
        // identified, yet it is exiting and holds its files. Held for what it
        // is, it is waited for as long as the bound, then asked to end, which
        // finds it leaving, and waited for in the grace.
        let table = FakeProcessTable::default()
            .already_leaving(4120, &image("syspilot.exe"), Duration::from_millis(5))
            .readable_for(0);
        let outcome = wait_then_end(&table, folder(), OWN_PID, SHORT, FAR, QUICK).unwrap();
        assert_eq!(
            outcome,
            Outcome { waited: Some(SHORT), ended: vec![], survivors: vec![] },
            "(program that was already leaving): expected it waited for and not named"
        );
        assert_eq!(
            table.waits_after_ending().iter().map(|wait| wait.pid).collect::<Vec<_>>(),
            vec![4120],
            "(waits for an exit): expected one for 4120 once it was asked to end"
        );
    }

    #[test]
    fn an_id_taken_over_since_the_look_is_not_held_or_ended() {
        // The app exited after the look at the list and another program, in
        // another folder, got its id. It is not held, so nothing is asked to
        // end and nothing is told as ended.
        let table = FakeProcessTable::default().replaced(
            4120,
            &image("syspilot.exe"),
            r"C:\Windows\System32\syspilot.exe",
        );
        let outcome = end_after(&table).unwrap();
        assert_eq!(
            table.asked_to_end(),
            Vec::<u32>::new(),
            "(programs asked to end): expected none"
        );
        assert_eq!(table.ended_ids(), Vec::<u32>::new(), "(programs ended): expected none");
        assert_eq!(
            outcome,
            Outcome { waited: None, ended: vec![], survivors: vec![] },
            "(program of another folder): expected nothing to wait for"
        );
    }

    #[test]
    fn an_id_that_now_runs_another_program_of_the_folder_is_not_held() {
        // Same folder, a name that isn't one of the installed programs.
        let table = FakeProcessTable::default().replaced(
            4120,
            &image("syspilot.exe"),
            &image("notepad.exe"),
        );
        let outcome = end_after(&table).unwrap();
        assert_eq!(table.ended_ids(), Vec::<u32>::new(), "(programs ended): expected none");
        assert_eq!(
            outcome,
            Outcome { waited: None, ended: vec![], survivors: vec![] },
            "(program of another name): expected nothing to wait for"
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

    /// The full path of the executable of process `pid`, as the system tells
    /// it, or `None` when the process can't be opened or has no image to tell.
    fn image_of_pid(pid: u32) -> Option<PathBuf> {
        image_of(&open_process(pid, PROCESS_QUERY_LIMITED_INFORMATION)?)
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
            let image = image_of_pid(self.child.id());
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
        let image = image_of_pid(pid);
        assert!(
            image.as_deref().is_some_and(|image| same_folder(image, &executable)),
            "(image path of {pid}): expected {} | received: {image:?}",
            executable.display()
        );
    }

    #[test]
    fn a_process_that_does_not_exist_is_not_held() {
        let held = SystemProcesses.hold(u32::MAX, folder());
        assert!(
            held.is_none(),
            "(hold of a process that does not exist): expected None | received: {held:?}"
        );
    }

    #[test]
    fn a_real_program_of_the_folder_is_waited_for_and_one_of_another_name_is_not() {
        let app = RealProgram::start("real", "syspilot.exe");
        let other = RealProgram::start("other", "notepad.exe");
        let own = std::process::id();

        // Held for its bound: reported with its real id.
        let folder = app.folder_as_reported();
        let bound = Duration::from_millis(300);
        let outcome = wait_seen(&SystemProcesses, &folder, own, bound, POLL);
        // A copy that another test ends at the bound, elsewhere, can be listed
        // too while it is torn down (see below): only this program is asked
        // for, by its id.
        let ours = program(app.child.id(), "syspilot.exe");
        assert!(
            matches!(&outcome, Ok(Seen::TimedOut(running)) if running.contains(&ours)),
            "(program of the folder that outlives the bound): expected timed out with {ours:?} | received: {outcome:?}"
        );
        // Not a SysPilot name: nothing of the folder to wait for. A program
        // with a SysPilot name that another test ends at this moment, anywhere
        // on the system, is held while it is torn down (its image can't be
        // read then, decision 40), so the wait may last until it has exited:
        // a moment, never the bound.
        let folder = other.folder_as_reported();
        let outcome = wait_seen(&SystemProcesses, &folder, own, FAR, POLL);
        assert!(
            matches!(outcome, Ok(Seen::Done(None)))
                || matches!(outcome, Ok(Seen::Done(Some(waited))) if waited < Duration::from_secs(2)),
            "(folder with a program of another name): expected done, at most after a short wait for a program elsewhere that is exiting | received: {outcome:?}"
        );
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
        // Ended by `TerminateProcess` with exit code 1.
        let state = app.child.try_wait().unwrap();
        assert_eq!(
            state.and_then(|status| status.code()),
            Some(1),
            "(program that outlived the bound): expected the process exited with code 1 | received: {state:?}"
        );
    }

    #[test]
    fn a_real_process_is_ended_for_good_when_the_wait_for_it_returns() {
        let mut app = RealProgram::start("exited", "syspilot.exe");
        let folder = app.folder_as_reported();
        let held = SystemProcesses.hold(app.child.id(), &folder);
        let Some(held) = held else {
            panic!("(hold of a program of the folder): expected Some | received: None");
        };
        let ended = SystemProcesses.terminate(&held);
        assert_eq!(ended, Ok(Terminated::Ended), "(end of a program of the folder)");
        assert_eq!(
            SystemProcesses.has_exited(&held, FAR),
            Ok(true),
            "(wait for the process to exit): expected it exited"
        );
        let state = app.child.try_wait().unwrap();
        assert_eq!(
            state.and_then(|status| status.code()),
            Some(1),
            "(process the wait returned for): expected it exited with code 1 | received: {state:?}"
        );
    }

    #[test]
    fn a_real_process_is_waited_for_until_it_exits_and_not_before() {
        let mut app = RealProgram::start("waited", "syspilot.exe");
        let pid = app.child.id();
        let held = SystemHeld {
            pid,
            process: open_process(pid, PROCESS_SYNCHRONIZE)
                .expect("the child can be opened to wait for it"),
        };
        // It runs for two minutes: the wait ends at its bound, with no answer
        // but "not yet".
        assert_eq!(
            SystemProcesses.has_exited(&held, Duration::from_millis(100)),
            Ok(false),
            "(wait for a process that runs): expected it still running at the bound"
        );
        app.child.kill().unwrap();
        assert_eq!(
            SystemProcesses.has_exited(&held, FAR),
            Ok(true),
            "(wait for a process that was killed): expected it exited"
        );
    }

    #[test]
    fn a_process_that_has_exited_is_held_and_already_signaled() {
        let mut app = RealProgram::start("gone", "syspilot.exe");
        let pid = app.child.id();
        let folder = app.folder_as_reported();
        app.child.kill().unwrap();
        app.child.wait().unwrap();
        // `Child` still holds the process, so its id is not free: it can be
        // opened, its image can't be read and its exit status is set. That is
        // how a program being torn down looks, and it is held, not mistaken
        // for another program.
        let held = SystemProcesses.hold(pid, &folder);
        let Some(held) = held else {
            panic!("(hold of a process that has exited): expected Some | received: None");
        };
        assert_eq!(
            SystemProcesses.has_exited(&held, Duration::ZERO),
            Ok(true),
            "(process that has exited): expected its handle signaled"
        );
        // Ending it ends nothing: it says it is already leaving.
        assert_eq!(
            SystemProcesses.terminate(&held),
            Ok(Terminated::Leaving),
            "(end of a process that has exited)"
        );
    }

    #[test]
    fn a_process_of_another_folder_is_not_held_or_ended() {
        // The same program name in a folder other than the one asked about:
        // what an id taken over by another program looks like.
        let mut app = RealProgram::start("elsewhere", "syspilot.exe");
        let other = RealProgram::start("asked", "syspilot.exe");
        let asked = other.folder_as_reported();
        let held = SystemProcesses.hold(app.child.id(), &asked);
        assert!(
            held.is_none(),
            "(hold of a program of another folder): expected None | received: {held:?}"
        );
        let state = app.child.try_wait().unwrap();
        assert!(
            state.is_none(),
            "(program of another folder): expected it left running | received: {state:?}"
        );
    }

    #[test]
    fn a_process_of_another_name_is_not_held_or_ended() {
        let mut other = RealProgram::start("renamed", "notepad.exe");
        let folder = other.folder_as_reported();
        let held = SystemProcesses.hold(other.child.id(), &folder);
        assert!(
            held.is_none(),
            "(hold of a program of another name): expected None | received: {held:?}"
        );
        let state = other.child.try_wait().unwrap();
        assert!(
            state.is_none(),
            "(program of another name): expected it left running | received: {state:?}"
        );
    }

    /// The system's processes, which say once the wait has found process
    /// `pid` still running: what a test waits for before it ends that program,
    /// instead of guessing how long the wait takes to get there. The wait
    /// sleeps next, so a program that ends after this is one that ends while
    /// the wait sleeps.
    ///
    /// Not when the wait holds the program: it takes its first look at the
    /// handle after that, and a program ended in between is already gone at
    /// that look, which is `Done(None)` (#319).
    struct SaysWhenFoundRunning {
        pid: u32,
        found_running: std::sync::mpsc::Sender<()>,
    }

    impl ProcessTable for SaysWhenFoundRunning {
        type Held = SystemHeld;

        fn processes(&self) -> Result<Vec<(u32, String)>, String> {
            SystemProcesses.processes()
        }

        fn hold(&self, pid: u32, directory: &Path) -> Option<SystemHeld> {
            SystemProcesses.hold(pid, directory)
        }

        fn has_exited(&self, held: &SystemHeld, within: Duration) -> Result<bool, String> {
            let exited = SystemProcesses.has_exited(held, within);
            // Another test's copy of the program, being torn down elsewhere,
            // can be held by this wait too: only `pid` says anything here.
            if held.pid == self.pid && exited == Ok(false) {
                let _ = self.found_running.send(());
            }
            exited
        }

        fn terminate(&self, held: &SystemHeld) -> Result<Terminated, String> {
            SystemProcesses.terminate(held)
        }
    }

    #[test]
    fn a_real_program_that_ends_while_waiting_lets_the_wait_finish_once_it_has_exited() {
        let mut app = RealProgram::start("ends", "syspilot.exe");
        let folder = app.folder_as_reported();
        let own = std::process::id();
        let pid = app.child.id();
        let (found_running, wait_found_it_running) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| {
                let table = SaysWhenFoundRunning { pid, found_running };
                wait_seen(&table, &folder, own, Duration::from_secs(30), POLL)
            });
            // Ended only once the wait has found it running: a program that
            // has ended by the wait's first look at its handle is nothing to
            // wait for, and the outcome below would not tell.
            let seen = wait_found_it_running.recv_timeout(Duration::from_secs(10));
            // Also when it was never found, so that the wait ends and the
            // scope doesn't stay open for its whole bound before the
            // assertion below reports it.
            app.child.kill().unwrap();
            assert_eq!(
                seen,
                Ok(()),
                "(wait for the program of the folder): expected it found running within 10 s | received: {seen:?}"
            );
            let outcome = waiting.join().unwrap();
            assert!(
                matches!(outcome, Ok(Seen::Done(Some(_)))),
                "(wait for the program to end): expected Ok(Done(Some(waited))) | received: {outcome:?}"
            );
            // The wait is over only once the process object is signaled,
            // which `try_wait` asks of the same object (#269). The list and
            // the image path say nothing of that: both change before it.
            let state = app.child.try_wait().unwrap();
            assert_eq!(
                state.and_then(|status| status.code()),
                Some(1),
                "(program the wait returned for): expected the process exited with code 1 | received: {state:?}"
            );
        });
    }
}
