//! Hardware tuning as the service runs it.
//!
//! The profile holds a setting per device (see [`syspilot_proto::tuning`]).
//! The service decides *when* to look at the devices and when to apply a
//! setting; *how* is the tuner's business, a separate executable that runs
//! for the length of one job. The service loads no vendor library.
//!
//! A driver forgets tuning values when the machine restarts or the driver
//! does, and the vendor's own tool may write its values at logon. So a
//! setting is not written once: after a *trigger* (service start, a change of
//! the settings, wake, logon, "apply again") the devices are looked at a few
//! times over three minutes, and a device that does not hold its setting gets
//! it applied again. After three applies in one such round something else
//! keeps changing the values, and the device is left *contested* until the
//! next trigger. With nothing in effect and no client connected, nothing is
//! scheduled at all.
//!
//! Values that make the machine stop must not be applied again at the next
//! start. A mark is therefore kept on disk from just before an apply until
//! the service has run a minute with the values, or stops in an orderly way.
//! A service that finds the mark at start holds every setting back until the
//! user changes it or asks for it again. A start whose profile can't be read
//! knows no settings yet, and keeps the mark and the hold until the profile
//! is read (decision 54): what it then asks for is held back too.
//!
//! The same goes for values a card lost because its graphics engine stopped
//! responding: Windows writes a report when that happens
//! ([`GRAPHICS_REPORTS`]), a watch on the folder has the devices looked at,
//! and the settings are held back as after an abnormal stop (decision 105).
//!
//! Cards that share a PCI device ID differ only by bus in their key, and a
//! renumbered bus can hand one the other's saved values. The keys last seen
//! per kind of card are kept on disk ([`CARDS_FILE`]); a look that finds two
//! or more cards of a kind with other keys, one of them with a setting in
//! effect, holds their settings back until the user confirms them
//! (decision 78).
//!
//! A failure or a give-up is told once (see [`TuningEvent`]). What was told
//! is kept on disk beside the mark ([`TOLD_FILE`]), so that a PC that
//! restarts instead of sleeping does not tell the same thing at every boot.
//!
//! What the tuning does on its own is told to the user as [`TuningEvent`]s:
//! values set again after a start, a wake or a sign-in, or because something
//! else changed them; a device given up on or held back; a failure. The
//! tuning only queues them: the host takes them with
//! [`Tuning::take_events`] and has the enforcer, which owns the history,
//! write them. What the user asked for, by saving settings or applying them
//! again, queues none, except a failure: the page shows the result, and the
//! failure arrives after the request is answered.
//!
//! [`Tuning`] is the state machine, free of processes and files so that it
//! runs against `FakeTuner` and `FakeApplyMark` in tests. [`ProcessTuner`]
//! and [`FileApplyMark`] are the real things.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::{self, Write};
use std::os::windows::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use syspilot_proto::frame::{read_frame, write_frame};
use syspilot_proto::message::{HistoryCause, HistoryKind, HistoryNote, RefusalReason};
use syspilot_proto::tuning::{
    TUNER_EXECUTABLE, TuneJob, TuneReport, TunedDevice, TuningControl, TuningDevice, TuningSetting,
    TuningState, TuningStatus, card_kind, check_values,
};

use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_NOTIFY_CHANGE_FILE_NAME, FindFirstChangeNotificationW, FindNextChangeNotification,
};
use windows_sys::Win32::System::Threading::{INFINITE, WaitForSingleObject};

use crate::events::{Event, EventQueue};
use crate::storage::replace_file;
use crate::worker::{ended_within, spawn_sibling};

/// When the devices are looked at after a trigger, counted from it. The
/// later looks catch a vendor tool that writes its own values after logon.
const LOOKS_AFTER_TRIGGER: [Duration; 3] =
    [Duration::ZERO, Duration::from_secs(45), Duration::from_secs(180)];
/// How long after an apply the devices are looked at again. A service that
/// is still running then, and so the machine, has survived the values: the
/// look only has to end, whatever it reads.
const SURVIVAL_PERIOD: Duration = Duration::from_secs(60);
/// How long after a failed reset the devices are looked at again, doubled for
/// each retry after the first (decision 73).
const RESET_RETRY: Duration = Duration::from_secs(60);
/// How many times a failed reset is tried again in one round, on top of the
/// round's own looks. A device that keeps refusing is left alone after that
/// until the next trigger, as one that keeps changing is.
const RESET_RETRIES: u32 = 3;
/// Applies in one round before a device counts as contested.
const MAX_APPLIES: u8 = 3;
/// How old a report may be before a client's `RefreshTuning` has it made
/// again.
const REFRESH_AFTER: Duration = Duration::from_secs(10);
/// How long the tuner gets for one job, in milliseconds. A driver call
/// normally takes a few; one that takes this long hangs.
const JOB_TIMEOUT_MS: u32 = 15_000;
/// How long the tuner's pipes get to close once it has ended. They close
/// with it unless a program it started holds them too.
const PIPE_GRACE: Duration = Duration::from_secs(2);
/// Where Windows keeps its reports of failures it recovered from, below the
/// Windows folder.
const LIVE_REPORTS: &str = "LiveKernelReports";
/// The folder in [`LIVE_REPORTS`] with those of graphics engines that stopped
/// responding.
const GRAPHICS_REPORTS: &str = "WATCHDOG";
/// Name of the mark file in the state directory.
const APPLY_MARK_FILE: &str = "tuning-applying";
/// Name of the file that keeps what was told, in the state directory.
///
/// What the history already says about a failure or a give-up is kept across
/// a restart so that one that comes back at every boot is told once. Each
/// entry holds a fingerprint of the setting it was told for: a restart keeps
/// an entry only while the profile still holds that exact setting, so new
/// values, or the setting turned off, make the same refusal news again, as
/// they do in memory.
///
/// The file is TOML, but it is written and read by hand: the `toml` crate's
/// parser and writer cost the service 26 to 60 KB of its 1.5 MB (decision
/// 32). It is a list of flat tables of plain strings and a number, so no
/// escapes are needed, and a refusal is kept as a number made of its text:
///
/// ```text
/// [[failures]]
/// device = "gpu.amd-699f.bus-3"
/// setting = "on power-limit=-20"
/// reason = 1234567890
///
/// [[give-ups]]
/// device = "gpu.amd-699f.bus-3"
/// setting = "on power-limit=-20"
/// ```
const TOLD_FILE: &str = "tuning-told.toml";
/// Name of the file that keeps which cards the service last saw, in the state
/// directory (decision 78).
///
/// Cards that share a PCI device ID differ only by the bus in their key, so a
/// renumbered bus can hand one the other's saved values. For each kind of card
/// (the key without its bus, see [`card_kind`]) the file keeps the keys the
/// service last saw, or last had confirmed after they changed. Written and
/// read by hand like [`TOLD_FILE`], for the same reason: a line per kind, the
/// kind as the key and its card keys as the value.
///
/// ```text
/// "gpu.amd-699f" = "gpu.amd-699f.bus-3 gpu.amd-699f.bus-4"
/// ```
const CARDS_FILE: &str = "tuning-cards.toml";

/// What a finished job reported, or why it failed.
pub type Outcome = Result<TuneReport, String>;

/// Runs tuning jobs.
pub trait Tuner {
    /// Starts `job` without waiting for it. When it ends, an
    /// [`Event::TuningFinished`] reaches the event loop.
    fn start(&mut self, job: TuneJob);

    /// When Windows last reported that a graphics engine stopped responding,
    /// if it ever did.
    fn last_graphics_timeout(&self) -> Option<SystemTime> {
        None
    }
}

/// A setting as text, for telling one from another: whether it is on and each
/// value by control key, in key order.
fn fingerprint(setting: &TuningSetting) -> String {
    let mut text = String::from(if setting.enabled { "on" } else { "off" });
    for (key, value) in &setting.values {
        // Writing to a String can't fail.
        let _ = write!(text, " {key}={value}");
    }
    text
}

/// The cards in `report` grouped by kind: the keys of each kind, in order.
fn card_groups(report: &TuneReport) -> Vec<Vec<String>> {
    let mut groups: Vec<Vec<String>> = Vec::new();
    for device in &report.devices {
        let Some(kind) = card_kind(&device.key) else { continue };
        match groups.iter_mut().find(|group| kind_of(group) == kind) {
            Some(group) => group.push(device.key.clone()),
            None => groups.push(vec![device.key.clone()]),
        }
    }
    for group in &mut groups {
        group.sort();
    }
    groups
}

/// The kind of the cards in `group`, which holds keys of one kind and is not
/// empty ([`card_groups`] makes such groups).
fn kind_of(group: &[String]) -> &str {
    group.first().and_then(|key| card_kind(key)).unwrap_or_default()
}

/// A refusal's text as a number in decimal, to tell one from another.
/// FNV-1a, cut to 63 bits so that a TOML integer holds it. Two refusals that
/// collide are told as one, which costs a line.
fn reason_key(reason: &str) -> String {
    let step = |hash: u64, byte: u8| (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
    (reason.bytes().fold(0xcbf2_9ce4_8422_2325, step) >> 1).to_string()
}

/// Whether `text` can sit between quotes in the file as it is.
fn is_plain(text: &str) -> bool {
    text.chars().all(|character| character != '"' && character != '\\' && !character.is_control())
}

/// Whether `text` is a [`reason_key`]: digits only.
fn is_number(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

/// An entry as it is read from the told file: the table it is in and its keys,
/// as far as they could be read.
#[derive(Default)]
struct ToldBlock<'a> {
    table: &'a str,
    device: Option<&'a str>,
    setting: Option<&'a str>,
    reason: Option<&'a str>,
}

/// The mark that says "values were applied and the machine has not been
/// seen alive since". It must survive the service, which is its point. What
/// was told is kept beside it for the same reason, as the text
/// [`Tuning::told_text`] makes; a mark that keeps no told lines (the default)
/// has each boot tell them again.
pub trait ApplyMark {
    /// Whether the mark is there.
    fn is_set(&self) -> bool;
    /// Puts the mark there.
    fn set(&mut self);
    /// Takes the mark away.
    fn clear(&mut self);
    /// The text kept by [`ApplyMark::remember_told`] before the service
    /// started. Empty when none was kept or it cannot be read.
    fn told(&self) -> String {
        String::new()
    }
    /// Keeps `text` in place of what was kept before; empty text keeps
    /// nothing.
    fn remember_told(&mut self, _text: &str) {}
    /// The text kept by [`ApplyMark::remember_cards`] before the service
    /// started. Empty when none was kept or it cannot be read.
    fn cards(&self) -> String {
        String::new()
    }
    /// Keeps `text`, which says which cards the service last saw, in place of
    /// what was kept before; empty text keeps nothing.
    fn remember_cards(&mut self, _text: &str) {}
}

/// The mark as a file in the service's state directory, which only
/// LocalSystem and administrators can write, and what was told and which
/// cards were seen as two more files beside it.
pub struct FileApplyMark {
    mark: PathBuf,
    told: PathBuf,
    cards: PathBuf,
}

impl FileApplyMark {
    /// The mark in `state_directory`.
    pub fn in_directory(state_directory: PathBuf) -> Self {
        Self {
            mark: state_directory.join(APPLY_MARK_FILE),
            told: state_directory.join(TOLD_FILE),
            cards: state_directory.join(CARDS_FILE),
        }
    }
}

impl ApplyMark for FileApplyMark {
    fn is_set(&self) -> bool {
        self.mark.is_file()
    }

    fn set(&mut self) {
        // A mark that cannot be written only loses the protection it gives;
        // it is no reason to refuse the user's values.
        let _ = std::fs::write(&self.mark, b"");
    }

    fn clear(&mut self) {
        let _ = std::fs::remove_file(&self.mark);
    }

    fn told(&self) -> String {
        // A file that is missing or unreadable means nothing was told.
        std::fs::read_to_string(&self.told).unwrap_or_default()
    }

    fn remember_told(&mut self, text: &str) {
        // Told lines are a courtesy: when they cannot be kept, a line is
        // told again at the next start, and nothing else is lost.
        if text.is_empty() {
            let _ = std::fs::remove_file(&self.told);
        } else {
            let _ = replace_file(&self.told, text);
        }
    }

    fn cards(&self) -> String {
        // A file that is missing or unreadable means no card was seen: the
        // next look takes the cards as they are, and holds nothing.
        std::fs::read_to_string(&self.cards).unwrap_or_default()
    }

    fn remember_cards(&mut self, text: &str) {
        // When this can't be kept, a change of slots goes unnoticed once.
        if text.is_empty() {
            let _ = std::fs::remove_file(&self.cards);
        } else {
            let _ = replace_file(&self.cards, text);
        }
    }
}

/// Runs the tuner executable that sits next to the service's (see
/// [`spawn_sibling`]).
pub struct ProcessTuner {
    queue: Arc<EventQueue>,
    killed: Arc<LastKilled>,
    /// [`LIVE_REPORTS`] of this machine.
    reports: PathBuf,
}

impl ProcessTuner {
    /// A tuner that reports to `queue`, which also gets an
    /// [`Event::GraphicsReported`] when Windows adds a report.
    pub fn new(queue: Arc<EventQueue>) -> Self {
        let windows = std::env::var_os("SystemRoot").unwrap_or_default();
        let reports = Path::new(&windows).join(LIVE_REPORTS);
        watch_reports(&reports, queue.clone());
        Self { queue, killed: Arc::default(), reports }
    }
}

/// When the newest file in `folder` was created. `None` without one, or when
/// the folder can't be read. Not when it was written: Windows is still writing
/// a report when the watch tells of it, and it would count as new twice.
fn newest_file(folder: &Path) -> Option<SystemTime> {
    let files = std::fs::read_dir(folder).ok()?.flatten();
    files.filter_map(|file| file.metadata().ok()?.created().ok()).max()
}

/// Queues an [`Event::GraphicsReported`] whenever a file comes or goes
/// below `folder`, for as long as the process runs. A folder that can't be
/// watched only loses the prompt look: a later one still sees the report.
fn watch_reports(folder: &Path, queue: Arc<EventQueue>) {
    let wide: Vec<u16> = folder.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: `wide` is a null-terminated path that outlives the call.
    let change =
        unsafe { FindFirstChangeNotificationW(wide.as_ptr(), 1, FILE_NOTIFY_CHANGE_FILE_NAME) };
    if change == INVALID_HANDLE_VALUE {
        return;
    }
    // A handle is a number; the thread is the only one that uses it from
    // here, and it is never closed.
    let change = change as usize;
    std::thread::spawn(move || {
        let change = change as HANDLE;
        loop {
            // SAFETY: `change` stays open for as long as the thread runs.
            if unsafe { WaitForSingleObject(change, INFINITE) } != WAIT_OBJECT_0 {
                return;
            }
            queue.push(Event::GraphicsReported);
            // SAFETY: as above.
            if unsafe { FindNextChangeNotification(change) } == 0 {
                return;
            }
        }
    });
}

/// The tuner that was ended at its timeout, until it is seen to have ended.
///
/// The kill of a tuner stuck in a kernel call may not take, or not at once.
/// The state machine counts the job as over at the timeout, so the next job
/// would start a second tuner while the first still holds a context on the
/// card, and their writes would interleave. A job waits for this one first
/// ([`settle_last_tuner`]).
#[derive(Default)]
struct LastKilled(Mutex<Option<Child>>);

/// How long a job waits for the tuner that was ended at its timeout to be
/// gone, before it is refused. The wait is on the thread of the job, which
/// the event loop does not wait for.
const KILLED_TUNER_GRACE: Duration = Duration::from_secs(2);

/// Runs one job in the tuner process and waits for its report, at most
/// [`JOB_TIMEOUT_MS`].
fn run_tuner_process(job: TuneJob, killed: &LastKilled) -> Outcome {
    run_tuner(
        job,
        || spawn_sibling(TUNER_EXECUTABLE),
        JOB_TIMEOUT_MS,
        PIPE_GRACE,
        KILLED_TUNER_GRACE,
        killed,
    )
}

/// Fails unless the tuner that was ended at its timeout, if any, has ended.
/// Waits for it up to [`KILLED_TUNER_GRACE`]; a tuner that is gone is
/// collected and forgotten, and one that is not stays in `killed`.
fn settle_last_tuner(killed: &LastKilled, grace: Duration) -> Result<(), String> {
    // What the slot holds stays consistent whichever thread panicked.
    let mut slot = killed.0.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(mut last) = slot.take() else { return Ok(()) };
    if ended_within(&last, grace) {
        let _ = last.wait();
        return Ok(());
    }
    *slot = Some(last);
    Err(format!(
        "(tuner): expected the last tuner ended before another starts | received: it is still \
         running {} s after it was told to end",
        grace.as_secs_f64()
    ))
}

/// What a job that did not end in time reports, with the time it had in
/// seconds: "15 s" for the real timeout.
fn timeout_message(timeout_ms: u32) -> String {
    let seconds = f64::from(timeout_ms) / 1000.0;
    format!("(tuner): expected its report within {seconds} s | received: nothing")
}

/// A started child with the ends of its standard input and output.
type Spawned = (Child, ChildStdin, ChildStdout);

/// [`run_tuner_process`] with the child and the times it gets given, so
/// that a test can run it against a child that never reports.
fn run_tuner(
    job: TuneJob,
    spawn: impl FnOnce() -> io::Result<Spawned>,
    timeout_ms: u32,
    pipe_grace: Duration,
    killed_grace: Duration,
    killed: &LastKilled,
) -> Outcome {
    settle_last_tuner(killed, killed_grace)?;
    let (mut process, mut input, mut output) =
        spawn().map_err(|error| format!("(tuner): expected it started | received: {error}"))?;
    // Written from a thread of its own, so that a tuner that never takes a
    // job larger than the pipe's buffer still ends at the timeout: ending it
    // fails the write. Dropping the input after the job is what tells the
    // tuner that nothing more comes.
    //
    // Both threads answer through a channel and are never joined: a pipe a
    // program the tuner started still holds stays open after the tuner, and
    // a join would wait for that program.
    let (sent, was_sent) = mpsc::channel();
    std::thread::spawn(move || {
        let outcome = write_frame(&mut input, &job).and_then(|()| Ok(input.flush()?));
        drop(input);
        let _ = sent.send(outcome.map_err(|error| error.to_string()));
    });
    // The report is read while the tuner runs, so that one larger than the
    // pipe's buffer does not block it. The read ends when the tuner closes
    // its output, which ending the tuner does.
    let (reported, report) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = reported.send(read_frame::<_, TuneReport>(&mut output));
    });
    if !ended_within(&process, Duration::from_millis(u64::from(timeout_ms))) {
        // A tuner that is still there may be stuck in a driver call, where
        // the kill may not take, or not at once. Nothing is waited for
        // after it: the event loop must hear of the timeout, whatever the
        // tuner does. The threads end when its pipes close, whenever that
        // is, and are left alone until then. The timeout comes before what
        // the writer found: a tuner ended in the middle of a write fails it.
        let _ = process.kill();
        // Kept for the next job to look at, which starts no tuner over it.
        *killed.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(process);
        return Err(timeout_message(timeout_ms));
    }
    // It has ended: this only collects its exit status. The threads end now
    // that the pipes are closed, or get `pipe_grace` to, in all.
    let _ = process.wait();
    let deadline = Instant::now() + pipe_grace;
    let was_sent = match was_sent.recv_timeout(pipe_grace) {
        Ok(outcome) => outcome,
        // Still writing to a pipe someone else holds open: what counts is
        // whether a report came.
        Err(RecvTimeoutError::Timeout) => Ok(()),
        Err(RecvTimeoutError::Disconnected) => Err("the writing thread panicked".to_owned()),
    };
    let report = report.recv_timeout(deadline.saturating_duration_since(Instant::now()));
    match (was_sent, report) {
        (Err(error), _) => Err(format!("(tuner): expected to take its job | received: {error}")),
        (Ok(()), Ok(Ok(report))) => Ok(report),
        (Ok(()), Ok(Err(error))) => {
            Err(format!("(tuner): expected its report | received: {error}"))
        }
        (Ok(()), Err(_)) => Err("(tuner): expected its report | received: nothing".to_owned()),
    }
}

impl Tuner for ProcessTuner {
    fn start(&mut self, job: TuneJob) {
        let (queue, killed) = (self.queue.clone(), self.killed.clone());
        // The event loop must not wait for a driver.
        std::thread::spawn(move || {
            queue.push(Event::TuningFinished(run_tuner_process(job, &killed)));
        });
    }

    fn last_graphics_timeout(&self) -> Option<SystemTime> {
        newest_file(&self.reports.join(GRAPHICS_REPORTS))
    }
}

/// The job that puts every device with a setting in effect back to its
/// driver's defaults, for when SysPilot is removed. `None` when no setting
/// is in effect, so that a machine that never tuned anything starts no tuner.
pub fn reset_job(settings: &[TuningSetting]) -> Option<TuneJob> {
    let reset: Vec<String> = settings
        .iter()
        .filter(|setting| setting.enabled)
        .map(|setting| setting.device.clone())
        .collect();
    (!reset.is_empty()).then(|| TuneJob { apply: Vec::new(), reset })
}

/// Runs `job` and waits for it; for the command line, which has no event
/// loop. Returns the first problem a device or the tuner reported.
pub fn run_and_wait(job: TuneJob) -> Result<(), String> {
    // The command line starts one tuner and has none before it.
    first_problem(run_tuner_process(job, &LastKilled::default())?)
}

/// The report's own problem, or else the first problem a device in `report`
/// names, with the device's name.
fn first_problem(report: TuneReport) -> Result<(), String> {
    if let Some(problem) = report.problem {
        return Err(problem);
    }
    match report.devices.into_iter().find_map(|device| Some((device.name, device.problem?))) {
        Some((name, problem)) => Err(format!("{name}: {problem}")),
        None => Ok(()),
    }
}

/// Whether the values of `device` were read. One the driver lists and can't
/// read has no controls.
fn was_read(device: &TunedDevice) -> bool {
    !device.controls.is_empty()
}

/// Whether `device` holds something else than `setting` asks for: a listed
/// value, or the default of a control the setting does not list.
fn differs(device: &TunedDevice, setting: &TuningSetting) -> bool {
    let unknown = setting.values.keys().any(|key| device.controls.iter().all(|c| &c.key != key));
    unknown || differing_values(device, setting) > 0
}

/// How many controls of `device` hold something else than `setting` asks
/// for: the values an apply has to set. A control the setting lists and the
/// device lacks is not counted: there is no value to set, and the apply
/// fails on it.
fn differing_values(device: &TunedDevice, setting: &TuningSetting) -> usize {
    let differing = |control: &&TuningControl| control.current != control.value_in(&setting.values);
    device.controls.iter().filter(differing).count()
}

/// Why `settings` cannot be taken, judged against the devices in `report`:
/// a value outside its range or for a control the device lacks. Devices the
/// report does not list are not judged.
fn refusal(report: &TuneReport, settings: &[TuningSetting]) -> Option<RefusalReason> {
    settings.iter().find_map(|setting| {
        let device = report.devices.iter().find(|device| device.key == setting.device)?;
        let error = check_values(&device.controls, &setting.values).err()?;
        Some(RefusalReason::TuningValues { device: device.name.clone(), error })
    })
}

/// What began a round of looks, which is how the history words the values
/// its first apply sets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cause {
    /// The user saved settings or asked for them again. The page shows what
    /// that did, so the history has nothing to add.
    User,
    /// The service started.
    Start,
    /// The machine woke up.
    Wake,
    /// A user signed in.
    Logon,
}

impl Cause {
    /// What the history says the values were set after, or `None` for a
    /// round the user began.
    fn after(self) -> Option<HistoryCause> {
        match self {
            Self::User => None,
            Self::Start => Some(HistoryCause::Restart),
            Self::Wake => Some(HistoryCause::Wake),
            Self::Logon => Some(HistoryCause::SignIn),
        }
    }
}

/// One line for the History page: something the tuning of a device did on
/// its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TuningEvent {
    /// The device it is about, by key.
    pub device: String,
    /// What kind of line it is, which picks its badge.
    pub kind: HistoryKind,
    /// What happened.
    pub note: HistoryNote,
    /// The technical part the note leaves out: why an apply or a reset
    /// failed, as the driver or the tuner said it. Empty for other lines.
    pub detail: String,
}

impl TuningEvent {
    fn about(device: &str, kind: HistoryKind, note: HistoryNote) -> Self {
        Self { device: device.to_owned(), kind, note, detail: String::new() }
    }

    /// The line in English, as the history writes it.
    #[cfg(test)]
    fn text(&self) -> String {
        syspilot_proto::message::HistoryEvent {
            unix_secs: 0,
            id: String::new(),
            kind: self.kind,
            detail: self.detail.clone(),
            note: Some(self.note.clone()),
        }
        .text()
    }
}

/// A job under way and the round it started in.
#[derive(Default)]
struct Running {
    job: TuneJob,
    /// [`Tuning::round`] when the job started.
    round: u64,
    /// What the history says of a device once the apply to it has worked, by
    /// device key. Decided with the job, from what the look found: the round
    /// may have another cause by the time the job ends. A device that is not
    /// listed is not told, because the user asked for that apply.
    told: BTreeMap<String, HistoryNote>,
    /// [`Tuner::last_graphics_timeout`] when the job started. A report that
    /// comes later may be about a reset the job didn't see.
    timeout: Option<SystemTime>,
}

/// When and whether tuning settings are applied.
pub struct Tuning {
    tuner: Box<dyn Tuner>,
    mark: Box<dyn ApplyMark>,
    /// What the profile asks for. Empty while `settings_unread`.
    settings: Vec<TuningSetting>,
    /// The profile couldn't be read at start, so `settings` is not what it
    /// asks for but nothing. [`Tuning::set_settings_read_late`] ends it.
    settings_unread: bool,
    /// The last report and when it was made.
    report: Option<(TuneReport, Instant)>,
    /// Why the last job failed, if it did.
    problem: Option<String>,
    /// The job under way. One at a time.
    running: Option<Running>,
    /// Counts the triggers. A trigger clears `failed` so that devices are
    /// tried again, so a job that began before it must not put its failure
    /// back: that would skip the settings sent to recover from it.
    round: u64,
    /// When the devices are looked at next, soonest first.
    looks: BTreeSet<Instant>,
    /// Applies per device since the last trigger.
    applies: BTreeMap<String, u8>,
    /// Looks scheduled since the last trigger because a reset failed, or the
    /// devices couldn't be read after a graphics timeout, at most
    /// [`RESET_RETRIES`]. Without them a reset that fails at each look of the
    /// round leaves the device with its values until the next trigger.
    reset_retries: u32,
    /// Devices whose values something keeps changing. Nothing is applied to
    /// them until the next trigger; the other devices are not affected.
    contested: BTreeSet<String>,
    /// The mark was found at start, or a graphics engine that stopped
    /// responding took the values with it; nothing is applied until the user
    /// changes the settings or asks for them again.
    held: bool,
    /// [`Tuner::last_graphics_timeout`] when the last look that read the
    /// devices began, or at start.
    timeout_seen: Option<SystemTime>,
    /// Devices that held their setting when they were last read.
    in_place: BTreeSet<String>,
    /// When values were last applied, until a look ends [`SURVIVAL_PERIOD`]
    /// or more later.
    applied_at: Option<Instant>,
    /// Devices a setting was applied to since the service started. One of
    /// them whose setting is no longer in effect is put back to its defaults.
    managed: BTreeSet<String>,
    /// Devices whose last apply did not work, with the reason. They are not
    /// tried again until the next trigger.
    failed: BTreeMap<String, String>,
    /// What began the round now running.
    cause: Cause,
    /// Devices found holding their values since the last trigger. One that
    /// differs later was changed by something else, whatever began the round.
    kept: BTreeSet<String>,
    /// Devices a start's hold was told for. Every look of a round finds the
    /// same device held, and the history says so once.
    held_told: BTreeSet<String>,
    /// The failure last told per device. A wake or sign-in tries the device
    /// again; the same refusal then is no news. An apply that works, or the
    /// user asking for the device again, forgets it. Kept as a [`reason_key`],
    /// which is all a restart needs to tell the same refusal from another.
    failure_told: BTreeMap<String, String>,
    /// Devices whose giving up was told. Kept across rounds while each round
    /// gives up on the device again; one that gets through a round without
    /// that, or that the user asks for again, is forgotten, so a later
    /// contest is news again.
    contest_told: BTreeSet<String>,
    /// What the mark holds of `failure_told` and `contest_told`, as
    /// [`Tuning::told_text`] makes it. A restart takes it back.
    told_kept: String,
    /// The devices the user asked for whose values are not in place yet:
    /// those whose setting they changed, or every device for "Apply again".
    /// Setting them is the user's doing whatever begins a round in between,
    /// so only a look that finds the values in place, or an apply that
    /// works, takes a device out.
    asked_for: BTreeSet<String>,
    /// The keys the service last saw for each kind of card, or last had
    /// confirmed after they changed (see [`CARDS_FILE`]).
    known_cards: Vec<Vec<String>>,
    /// What the mark holds of `known_cards`, as [`Tuning::cards_text`] makes
    /// it.
    cards_kept: String,
    /// The kinds of card held back because two or more of them are there and
    /// their keys changed since `known_cards` (decision 78). Nothing is applied
    /// to their devices until the user confirms them. Worked out again by
    /// every look, so a hold ends when the keys are back as they were.
    moved: BTreeSet<String>,
    /// The kinds of card the user confirmed (by saving values for one) and
    /// whether they confirmed every kind ("Apply again"), until the next look
    /// that reads the cards takes them as they stand. Kept for that look
    /// because the last report may not list the cards at all.
    confirm_kinds: BTreeSet<String>,
    confirm_all: bool,
    /// What the tuning did on its own since [`Tuning::take_events`], oldest
    /// first.
    events: Vec<TuningEvent>,
}

impl Tuning {
    /// The state at service start. With a setting in effect the devices are
    /// looked at as soon as the loop runs, unless the mark of an apply the
    /// machine did not survive is found.
    ///
    /// `settings` is `None` when the profile couldn't be read. Whether the
    /// mark still holds anything back then depends on settings nobody has
    /// seen, so it stays, and with it the hold, until
    /// [`Tuning::set_settings_read_late`] brings them.
    pub fn new(
        tuner: Box<dyn Tuner>,
        mark: Box<dyn ApplyMark>,
        settings: Option<Vec<TuningSetting>>,
        now: Instant,
    ) -> Self {
        let mut tuning = Self {
            timeout_seen: tuner.last_graphics_timeout(),
            in_place: BTreeSet::new(),
            tuner,
            mark,
            settings_unread: settings.is_none(),
            settings: settings.unwrap_or_default(),
            report: None,
            problem: None,
            running: None,
            round: 0,
            looks: BTreeSet::new(),
            applies: BTreeMap::new(),
            reset_retries: 0,
            contested: BTreeSet::new(),
            held: false,
            applied_at: None,
            managed: BTreeSet::new(),
            failed: BTreeMap::new(),
            cause: Cause::Start,
            kept: BTreeSet::new(),
            held_told: BTreeSet::new(),
            failure_told: BTreeMap::new(),
            contest_told: BTreeSet::new(),
            told_kept: String::new(),
            asked_for: BTreeSet::new(),
            known_cards: Vec::new(),
            cards_kept: String::new(),
            moved: BTreeSet::new(),
            confirm_kinds: BTreeSet::new(),
            confirm_all: false,
            events: Vec::new(),
        };
        tuning.restore_cards();
        tuning.begin(now);
        tuning
    }

    /// What a start does with the settings it has: holds them back when the
    /// mark of an apply the machine did not survive is found, or else starts
    /// a round. Settings that are not known yet wait for
    /// [`Tuning::set_settings_read_late`], which is a start for them.
    fn begin(&mut self, now: Instant) {
        if self.settings_unread {
            // Neither the mark nor what was told is judged against settings
            // nobody has seen: both stay as the last run left them.
            self.held = self.mark.is_set();
            return;
        }
        if !self.anything_in_effect() {
            // A mark with no setting left to hold back means nothing.
            self.mark.clear();
        } else if self.mark.is_set() {
            self.held = true;
        } else {
            self.trigger(now, Cause::Start);
        }
        // Also with nothing in effect: what was told for a setting that is
        // gone is dropped from the mark.
        self.restore_told();
    }

    /// Whether the profile couldn't be read at start and the tuning is still
    /// waiting for its settings.
    pub fn settings_unread(&self) -> bool {
        self.settings_unread
    }

    /// Takes the settings of a profile that couldn't be read at start and has
    /// been read since. Nobody asked for them: they are handled as a start
    /// would have, so a mark of an apply the machine did not survive holds
    /// them back, and without one a round begins as at a start. A user's
    /// change goes through [`Tuning::set_settings`], which lifts the hold.
    pub fn set_settings_read_late(&mut self, settings: Vec<TuningSetting>, now: Instant) {
        self.settings = settings;
        self.settings_unread = false;
        self.held = false;
        self.begin(now);
        if self.looked() {
            // What clients are shown changed, and a hold is told by a look.
            self.look_at(now);
        }
    }

    /// The lines for the History page that the tuning queued since the last
    /// call, oldest first. The caller writes them where the history lives.
    pub fn take_events(&mut self) -> Vec<TuningEvent> {
        std::mem::take(&mut self.events)
    }

    fn anything_in_effect(&self) -> bool {
        self.settings.iter().any(|setting| setting.enabled)
    }

    fn setting_in_effect(&self, device: &str) -> Option<&TuningSetting> {
        self.settings.iter().find(|setting| setting.enabled && setting.device == device)
    }

    /// Whether any job has ended, so that there is something to say: every
    /// job that ends leaves either a report or a problem.
    fn looked(&self) -> bool {
        self.report.is_some() || self.problem.is_some()
    }

    fn look_at(&mut self, at: Instant) {
        self.looks.insert(at);
    }

    /// Starts a new round: the devices are looked at now and twice more.
    fn trigger(&mut self, now: Instant, cause: Cause) {
        let ending = std::mem::replace(&mut self.cause, cause);
        self.round += 1;
        // The round ending gave up on these again, or not. A start's round
        // is no evidence: what a service before it told is kept through it,
        // since a tool that wins at sign-in has not acted yet.
        if ending != Cause::Start {
            self.forget_give_ups_not_repeated();
        }
        self.applies.clear();
        self.reset_retries = 0;
        self.contested.clear();
        self.failed.clear();
        self.kept.clear();
        for delay in LOOKS_AFTER_TRIGGER {
            self.look_at(now + delay);
        }
        self.keep_told();
    }

    /// A trigger from outside: only worth a round when something is, or
    /// was, in effect and is not held back.
    fn trigger_if_wanted(&mut self, now: Instant, cause: Cause) {
        if !self.held && (self.anything_in_effect() || !self.managed.is_empty()) {
            self.trigger(now, cause);
        }
    }

    /// Why `settings` cannot be taken, judged against what is known about
    /// the devices. `None` when nothing is known to be wrong.
    pub fn refusal(&self, settings: &[TuningSetting]) -> Option<RefusalReason> {
        self.report.as_ref().and_then(|(report, _)| refusal(report, settings))
    }

    /// Takes new settings from the profile and starts a round for them. The
    /// user has spoken: what was held back or contested is tried again.
    pub fn set_settings(&mut self, settings: Vec<TuningSetting>, now: Instant) {
        // The devices whose setting is new, changed or gone.
        let (old, new) = (&self.settings, &settings);
        let setting_of =
            |list: &[TuningSetting], key: &str| list.iter().find(|s| s.device == key).cloned();
        let asked: BTreeSet<String> = old
            .iter()
            .chain(new)
            .map(|setting| setting.device.clone())
            .filter(|key| setting_of(old, key) != setting_of(new, key))
            .collect();
        self.forget_told_for(&asked);
        // Saving values for a card is looking at it: the cards of its kind
        // are taken as they stand, others held for their slots stay held.
        self.confirm_cards(Some(&asked));
        // Added to what an earlier save still waits for.
        self.asked_for.extend(asked);
        self.settings = settings;
        self.release_hold();
        if self.anything_in_effect() || !self.managed.is_empty() {
            self.trigger(now, Cause::User);
        } else if self.looked() {
            // Nothing to apply, but what clients are shown changed.
            self.look_at(now);
        }
    }

    /// Lifts the hold a start after an abnormal stop put on the settings.
    /// Without a hold the mark is left alone: it then belongs to values
    /// applied moments ago, which the machine has yet to survive.
    fn release_hold(&mut self) {
        if std::mem::take(&mut self.held) {
            self.mark.clear();
            // What was told under the hold was told with its reason. A card
            // that stays held for its slots has its own line still to tell.
            self.held_told.clear();
        }
    }

    /// "Apply again": a new round, also for what was held back or contested.
    /// While the settings are unknown it does nothing: there is nothing to
    /// ask for, and lifting the hold would have the settings that come later
    /// set as the user's.
    pub fn apply_again(&mut self, now: Instant) {
        if self.settings_unread {
            return;
        }
        let asked: BTreeSet<String> =
            self.settings.iter().map(|setting| setting.device.clone()).collect();
        self.forget_told_for(&asked);
        self.confirm_cards(None);
        self.asked_for = asked;
        self.release_hold();
        self.trigger(now, Cause::User);
    }

    /// The user asked again for the devices in `asked`: a failure or a
    /// give-up told before answers an earlier request, so the same one now
    /// is news for theirs, and the page may not be open to show it.
    fn forget_told_for(&mut self, asked: &BTreeSet<String>) {
        for key in asked {
            self.failure_told.remove(key);
            self.contest_told.remove(key);
        }
        self.keep_told();
    }

    /// What is told, as the text the mark keeps for the next start (see
    /// [`TOLD_FILE`]): each entry with the setting it was told for.
    fn told_text(&self) -> String {
        let mut text = String::new();
        let mut push = |table: &str, device: &str, reason: Option<&str>| {
            let Some(setting) = self.settings.iter().find(|s| s.device == device) else { return };
            let setting = fingerprint(setting);
            // An entry that would need an escape is left out: at worst it is
            // told again.
            if is_plain(device) && is_plain(&setting) {
                text.push_str(&format!(
                    "[[{table}]]\ndevice = \"{device}\"\nsetting = \"{setting}\"\n"
                ));
                if let Some(reason) = reason {
                    text.push_str(&format!("reason = {reason}\n"));
                }
                text.push('\n');
            }
        };
        for (device, reason) in &self.failure_told {
            push("failures", device, Some(reason));
        }
        for device in &self.contest_told {
            push("give-ups", device, None);
        }
        text
    }

    /// Hands what is told to the mark when it differs from what the mark
    /// holds, so that a quiet look writes nothing.
    fn keep_told(&mut self) {
        let text = self.told_text();
        if text != self.told_kept {
            self.mark.remember_told(&text);
            self.told_kept = text;
        }
    }

    /// Takes back what a service before this start had told, for the
    /// settings that are unchanged since. Done after the start's round has
    /// begun, which would otherwise forget it (see [`Tuning::trigger`]).
    ///
    /// Text that is not of the shape [`TOLD_FILE`] shows, such as a file cut
    /// short or written by another version, means less was told: an entry
    /// missing a key is left out, a key not known is skipped, and the worst
    /// that follows is a line told again.
    fn restore_told(&mut self) {
        let text = self.mark.told();
        let mut blocks: Vec<ToldBlock> = Vec::new();
        for line in text.lines().map(str::trim) {
            if let Some(table) = line.strip_prefix("[[").and_then(|line| line.strip_suffix("]]")) {
                blocks.push(ToldBlock { table, ..ToldBlock::default() });
            } else if let (Some(block), Some((key, value))) =
                (blocks.last_mut(), line.split_once('='))
            {
                let value = value.trim();
                let quoted = value.strip_prefix('"').and_then(|value| value.strip_suffix('"'));
                let quoted = quoted.filter(|quoted| is_plain(quoted));
                match key.trim() {
                    "device" => block.device = quoted,
                    "setting" => block.setting = quoted,
                    "reason" => block.reason = Some(value).filter(|v| is_number(v)),
                    _ => {}
                }
            }
        }
        for ToldBlock { table, device, setting, reason } in blocks {
            let (Some(device), Some(setting)) = (device, setting) else { continue };
            let held = |s: &TuningSetting| s.device == device && fingerprint(s) == setting;
            if !self.settings.iter().any(held) {
                continue;
            }
            match (table, reason) {
                ("failures", Some(reason)) => {
                    self.failure_told.insert(device.to_owned(), reason.to_owned());
                }
                ("give-ups", _) => _ = self.contest_told.insert(device.to_owned()),
                _ => {}
            }
        }
        // What the mark holds is what it was just asked for, so what no
        // longer applies is dropped from it by the next keep.
        self.told_kept = text;
        self.keep_told();
    }

    /// Compares the cards in `report` with the keys last seen, and holds back
    /// the kinds of card that can't be told apart from their keys and a saved
    /// setting in effect names one of them: each saved setting may now name
    /// the other card (decision 78). Those are two or more cards with other
    /// keys than the known ones, a single card whose key isn't among several
    /// known, and fewer cards than were known (a late adapter, or one taken
    /// out). A kind seen for the first time, the same keys, and a kind that no
    /// setting in effect names are not held. A held kind stays so until a look
    /// sees the known keys again or the user confirms. A look that sees as many
    /// cards as are known or more takes them as the known ones when nothing is
    /// held; a look that sees fewer leaves the known ones as they are.
    fn check_cards(&mut self, report: &TuneReport) {
        // Neither judged nor learned while the profile is unread: with no
        // setting known nothing is named, so the cards as they are would be
        // taken as the known ones and the hold lost for good.
        if report.problem.is_some() || self.settings_unread {
            return;
        }
        let mut moved = BTreeSet::new();
        for group in card_groups(report) {
            let named = group.iter().any(|key| self.setting_in_effect(key).is_some());
            let kind = kind_of(&group);
            let confirmed = self.confirm_all || self.confirm_kinds.contains(kind);
            match self.known_cards.iter_mut().find(|known| kind_of(known) == kind) {
                None => self.known_cards.push(group),
                Some(known) if *known == group => {}
                Some(known) if confirmed => *known = group,
                Some(known) => {
                    // Cards that can't be told apart from the keys: several of
                    // them with other keys, one with a key that wasn't there
                    // while others were, or fewer than were known (a late
                    // adapter, or one taken out: the card left may be either).
                    let ambiguous = group.len() > 1
                        || group.len() < known.len()
                        || (known.len() > 1 && !known.contains(&group[0]));
                    if named && ambiguous {
                        // Held, and the known keys stay as they were: the
                        // hold ends when a look sees them again, or when the
                        // user confirms.
                        moved.insert(kind.to_owned());
                    } else if group.len() >= known.len() {
                        *known = group;
                    }
                }
            }
        }
        // Read: what the user confirmed is known now.
        self.confirm_all = false;
        self.confirm_kinds.clear();
        self.moved = moved;
        self.forget_holds_that_ended();
        self.keep_cards();
    }

    /// The user looked at the cards: the kinds in `only` (every kind when
    /// `None`) are no longer held back, and the next look that reads the cards
    /// takes them as they stand. `only` holds device keys, of which the kinds
    /// are what counts. Nothing depends on the last report, which may not
    /// list the cards (an interface that failed to).
    fn confirm_cards(&mut self, only: Option<&BTreeSet<String>>) {
        match only {
            None => {
                self.confirm_all = true;
                self.moved.clear();
            }
            Some(keys) => {
                let kinds: Vec<&str> = keys.iter().filter_map(|key| card_kind(key)).collect();
                self.confirm_kinds.extend(kinds.iter().map(|kind| (*kind).to_owned()));
                self.moved.retain(|kind| !kinds.contains(&kind.as_str()));
            }
        }
        self.forget_holds_that_ended();
    }

    /// Lets a hold on a card that is not held now be told again when it comes.
    fn forget_holds_that_ended(&mut self) {
        let (held, moved) = (self.held, &self.moved);
        let keep = |key: &String| held || card_kind(key).is_some_and(|kind| moved.contains(kind));
        self.held_told.retain(keep);
    }

    /// Whether `key` names a card that is held back until the user confirms
    /// that cards of its kind changed slots.
    fn moved_hold(&self, key: &str) -> bool {
        card_kind(key).is_some_and(|kind| self.moved.contains(kind))
    }

    /// The keys last seen, as the text the mark keeps for the next start (see
    /// [`CARDS_FILE`]). A kind that would need an escape is left out: at worst
    /// its cards are taken as new at the next start.
    fn cards_text(&self) -> String {
        let mut text = String::new();
        for group in &self.known_cards {
            let keys = group.join(" ");
            if is_plain(&keys) {
                // Writing to a String can't fail.
                let _ = writeln!(text, "\"{}\" = \"{keys}\"", kind_of(group));
            }
        }
        text
    }

    /// Hands what was seen to the mark when it differs from what the mark
    /// holds, so that a look that sees nothing new writes nothing.
    fn keep_cards(&mut self) {
        let text = self.cards_text();
        if text != self.cards_kept {
            self.mark.remember_cards(&text);
            self.cards_kept = text;
        }
    }

    /// Takes back the keys a service before this start saw. Text of another
    /// shape than [`CARDS_FILE`] shows means fewer cards were seen: an entry
    /// missing a key is left out, and what is left out is taken as new.
    fn restore_cards(&mut self) {
        let text = self.mark.cards();
        for line in text.lines() {
            // The keys sit between the quotes after the `=`; the kind before
            // it is only there for the reader.
            let quoted = line.split_once('=').and_then(|(_, keys)| {
                keys.trim().strip_prefix('"')?.strip_suffix('"').filter(|keys| is_plain(keys))
            });
            let mut group: Vec<String> =
                quoted.iter().flat_map(|keys| keys.split_whitespace().map(str::to_owned)).collect();
            group.sort();
            // One kind per line: anything else is a line this build didn't write.
            let valid = group
                .first()
                .and_then(|key| card_kind(key))
                .is_some_and(|kind| group.iter().all(|key| card_kind(key) == Some(kind)));
            if valid {
                self.known_cards.retain(|known| kind_of(known) != kind_of(&group));
                self.known_cards.push(group);
            }
        }
        // What the mark holds is what it was just asked for, so what could
        // not be read is dropped from it by the next keep.
        self.cards_kept = text;
        self.keep_cards();
    }

    /// The machine woke up: drivers may have put their defaults back.
    pub fn resumed(&mut self, now: Instant) {
        self.trigger_if_wanted(now, Cause::Wake);
    }

    /// Windows added or removed a report of a failure it recovered from. One of
    /// a graphics engine means a card may have lost its values; the others
    /// (the driver writes its own first) say nothing yet.
    pub fn graphics_reported(&mut self, now: Instant) {
        if self.anything_in_effect() && self.new_timeout() {
            // Each timeout has retries of its own, whatever used them before.
            self.reset_retries = 0;
            self.look_at(now);
        }
    }

    /// Whether a graphics engine stopped responding since the devices were
    /// last read.
    fn new_timeout(&self) -> bool {
        self.tuner.last_graphics_timeout() > self.timeout_seen
    }

    /// Holds the settings back when a graphics engine stopped responding and
    /// a device lost values it had: they may be what stopped it. The mark
    /// keeps the hold over a restart. A device that didn't hold its values
    /// before says nothing, and those the user just asked for are set.
    fn hold_after_timeout(&mut self, report: &TuneReport) {
        let lost = |device: &TunedDevice| {
            let key = &device.key;
            self.in_place.contains(key)
                && !self.asked_for.contains(key)
                && !self.moved_hold(key)
                && was_read(device)
                && self.setting_in_effect(key).is_some_and(|setting| differs(device, setting))
        };
        if !self.held && self.new_timeout() && report.devices.iter().any(lost) {
            self.held = true;
            self.applied_at = None;
            self.mark.set();
        }
    }

    /// Keeps which devices hold their setting. One that wasn't read stays as it
    /// was.
    fn note_in_place(&mut self, report: &TuneReport) {
        for device in report.devices.iter().filter(|device| was_read(device)) {
            if self.setting_in_effect(&device.key).is_some_and(|s| !differs(device, s)) {
                self.in_place.insert(device.key.clone());
            } else {
                self.in_place.remove(&device.key);
            }
        }
    }

    /// A user logged on: a vendor tool may be about to write its values.
    pub fn logged_on(&mut self, now: Instant) {
        self.trigger_if_wanted(now, Cause::Logon);
    }

    /// The service stops in an orderly way: whatever was applied, the machine
    /// survived it as far as this service can tell.
    pub fn stopping(&mut self) {
        // An apply under way may still be writing once the service is gone:
        // the machine has yet to survive its values.
        let applying = self.running.as_ref().is_some_and(|running| !running.job.apply.is_empty());
        if !self.held && !applying {
            self.mark.clear();
        }
    }

    /// Whether a status request has to wait for the first look at the
    /// devices. Asking makes that look due.
    pub fn first_look_pending(&mut self, now: Instant) -> bool {
        if self.looked() {
            return false;
        }
        if self.running.is_none() && self.looks.first().is_none_or(|due| *due > now) {
            self.look_at(now);
        }
        true
    }

    /// Has the devices looked at again for a client that shows them, unless
    /// what is known about them is recent. The client asks with every reload
    /// while it shows them, so this is what keeps the tuner from starting
    /// with each one.
    pub fn refresh_if_stale(&mut self, now: Instant) {
        let stale =
            self.report.as_ref().is_none_or(|(_, at)| now.duration_since(*at) > REFRESH_AFTER);
        if stale && self.looked() && self.running.is_none() {
            self.look_at(now);
        }
    }

    /// Starts `job`; `told` is what the history says of a device once the
    /// apply to it has worked (see [`Running::told`]).
    fn start(&mut self, job: TuneJob, told: BTreeMap<String, HistoryNote>) {
        // Stamped as the job goes out: an apply decided by a look that ended
        // after a trigger belongs to the round that trigger began.
        let timeout = self.tuner.last_graphics_timeout();
        self.running = Some(Running { job: job.clone(), round: self.round, told, timeout });
        self.tuner.start(job);
    }

    /// Starts a look when one is due and no job is under way.
    pub fn run_due(&mut self, now: Instant) {
        if self.running.is_some() || self.looks.first().is_none_or(|due| *due > now) {
            return;
        }
        self.looks.retain(|due| *due > now);
        self.start(TuneJob::default(), BTreeMap::new());
    }

    /// How long until [`Tuning::run_due`] has something to do. While a job
    /// runs its end wakes the loop.
    pub fn next_wake(&self, now: Instant) -> Option<Duration> {
        let due = self.looks.first().filter(|_| self.running.is_none())?;
        Some(due.saturating_duration_since(now))
    }

    /// A job ended.
    pub fn finished(&mut self, outcome: Outcome, now: Instant) {
        if self.take_outcome(outcome, now) {
            self.end_round_if_done();
        }
        // Whatever it told or made news again is kept for the next start.
        self.keep_told();
    }

    /// Judges the round that is running once its last look is done: the
    /// devices it gave up on stay told, the others are forgotten. Left to the
    /// next trigger, a machine that restarts every day would never see it, and
    /// a tool that comes back would stay old news. A start's round does not
    /// count (see [`Tuning::trigger`]).
    fn end_round_if_done(&mut self) {
        if self.cause != Cause::Start && self.running.is_none() && self.looks.is_empty() {
            self.forget_give_ups_not_repeated();
        }
    }

    /// Forgets the give-ups the round that ends did not repeat, so that a
    /// later contest is news again.
    fn forget_give_ups_not_repeated(&mut self) {
        let contested = &self.contested;
        self.contest_told.retain(|key| contested.contains(key));
    }

    /// Takes what a job reported. Whether the devices were read, so that the
    /// round may be over: a job that failed, or a report that lists no
    /// devices, says nothing of what the round found.
    fn take_outcome(&mut self, outcome: Outcome, now: Instant) -> bool {
        let Running { job, round, told, timeout } = self.running.take().unwrap_or_default();
        // A job from before the latest trigger still says what it did to the
        // devices, but its failure is not held against the round after it.
        let current = round == self.round;
        if job.is_look() {
            // Before the outcome is acted on: it may start an apply, which
            // sets the mark again, and that one must not be cleared here.
            self.clear_mark_if_survived(now);
        }
        let report = match outcome {
            Ok(report) => report,
            Err(reason) => {
                // What an apply did is unknown; it is not tried again by
                // itself, and the next look says where the devices stand.
                for setting in &job.apply {
                    if current {
                        self.failed.insert(setting.device.clone(), reason.clone());
                        self.tell_failure(&setting.device, &reason);
                    }
                    // Values may have been written: turning the setting off
                    // must still put the defaults back.
                    self.managed.insert(setting.device.clone());
                }
                if !job.apply.is_empty() {
                    // Values may have been written before it failed: the
                    // mark stays until the machine is seen alive with them.
                    self.applied_at = Some(now);
                    self.look_at(now + SURVIVAL_PERIOD);
                }
                // The devices of a reset keep what they have: tell it and
                // look again, or the round's last look may be the end of it.
                if current && !job.reset.is_empty() {
                    for key in &job.reset {
                        self.tell_reset_failure(key, &reason);
                    }
                    self.look_again_for_reset(now);
                }
                self.problem = Some(reason);
                self.look_again_after_timeout(&job, now);
                return false;
            }
        };
        // A report can carry a problem of its own: an interface that could
        // not list its devices.
        self.problem.clone_from(&report.problem);
        if job.is_look() {
            self.after_look(&report);
        } else {
            self.after_change(&job, &report, current, told, now);
        }
        let read = report.problem.is_none();
        // A card the driver can't read yet, or doesn't list, may have lost its
        // values: the timeout is judged once it is read, or given up on.
        let judged = self.in_place.iter().all(|key| {
            self.setting_in_effect(key).is_none()
                || report.devices.iter().any(|device| device.key == *key && was_read(device))
        });
        self.note_in_place(&report);
        if !judged && self.reset_retries < RESET_RETRIES {
            self.look_again_after_timeout(&job, now);
        } else if job.is_look() && read {
            self.timeout_seen = timeout;
        }
        self.report = Some((report, now));
        read
    }

    /// Queues the line for an apply to `device` that did not work. It is
    /// told when the user asked for the apply too: the failure comes after
    /// their request was answered, and the page may not be open to show it.
    /// The same refusal again, at a later wake or sign-in, is told once.
    fn tell_failure(&mut self, device: &str, reason: &str) {
        self.tell_failed(device, HistoryNote::TuningNotSet, reason);
    }

    /// Queues the line for a reset of `device` that did not work, told like
    /// [`Tuning::tell_failure`]: once for the same reason, until a reset or an
    /// apply works.
    fn tell_reset_failure(&mut self, device: &str, reason: &str) {
        self.tell_failed(device, HistoryNote::TuningDefaultsNotPutBack, reason);
    }

    fn tell_failed(&mut self, device: &str, note: HistoryNote, reason: &str) {
        let key = reason_key(reason);
        if self.failure_told.get(device) == Some(&key) {
            return;
        }
        self.failure_told.insert(device.to_owned(), key);
        let event = TuningEvent {
            detail: reason.to_owned(),
            ..TuningEvent::about(device, HistoryKind::Failed, note)
        };
        self.events.push(event);
    }

    /// A look that couldn't read the devices while the driver recovers from a
    /// timeout is made again, as after a reset that failed.
    fn look_again_after_timeout(&mut self, job: &TuneJob, now: Instant) {
        if job.is_look() && self.anything_in_effect() && self.new_timeout() {
            self.look_again_for_reset(now);
        }
    }

    /// Has the devices looked at again after a reset failed, a little later
    /// each time and at most [`RESET_RETRIES`] times in a round. A look finds
    /// the device still holding values nobody asks for and resets it.
    fn look_again_for_reset(&mut self, now: Instant) {
        if self.reset_retries < RESET_RETRIES {
            self.look_at(now + RESET_RETRY * 2u32.pow(self.reset_retries));
            self.reset_retries += 1;
        }
    }

    /// Records what an apply or a reset did and has the result looked at.
    /// `current` is whether the job began in the round that is now running;
    /// only then is a device's problem held against it. `told` is
    /// [`Running::told`] of the job.
    fn after_change(
        &mut self,
        job: &TuneJob,
        report: &TuneReport,
        current: bool,
        mut told: BTreeMap<String, HistoryNote>,
        now: Instant,
    ) {
        // A device's own problem, or else the report's: an interface that
        // could not list its devices skipped every change to them, so what
        // the job was to do there did not happen. Only one interface exists
        // today, so the report's problem is taken to concern every device.
        let problem_of = |key: &str| {
            let device = report.devices.iter().find(|device| device.key == key);
            device.and_then(|device| device.problem.clone()).or_else(|| report.problem.clone())
        };
        let mut reset_failed = false;
        for key in &job.reset {
            // A reset that failed, or never ran, is tried again by the next
            // look.
            match problem_of(key) {
                None => {
                    self.managed.remove(key);
                    // A failure after this is news again.
                    self.failure_told.remove(key);
                }
                Some(problem) => {
                    reset_failed = true;
                    if current {
                        self.tell_reset_failure(key, &problem);
                    }
                }
            }
        }
        // The looks of the round may all be used up by now, with the device
        // still holding values nobody asks for.
        if reset_failed && current {
            self.look_again_for_reset(now);
        }
        for setting in &job.apply {
            let read_back = report.devices.iter().find(|device| device.key == setting.device);
            match (problem_of(&setting.device), read_back) {
                (Some(problem), _) => {
                    // A Radeon's core, memory, fan and power values are
                    // written one after another, so some may be on the card.
                    // Turning the setting off must still reset it.
                    self.managed.insert(setting.device.clone());
                    if current {
                        self.tell_failure(&setting.device, &problem);
                        self.failed.insert(setting.device.clone(), problem);
                    }
                }
                // The tuner skips a device it can't find, without a problem:
                // nothing was written, so the card is not the service's to
                // reset, and nothing is told.
                (None, None) => {}
                (None, Some(device)) => {
                    self.managed.insert(setting.device.clone());
                    // Only the values read back say the apply worked: a card
                    // that came back between the tuner's two listings was
                    // skipped all the same. The next look sees to it.
                    if differs(device, setting) {
                        continue;
                    }
                    // It works now: a failure after this is news again, and
                    // so is setting the values once more.
                    self.failure_told.remove(&setting.device);
                    // Unless the user has saved other values since the job
                    // began: this apply is not what they wait for, and the
                    // apply of the new ones is still theirs to ask.
                    if self.setting_in_effect(&setting.device) == Some(setting) {
                        self.asked_for.remove(&setting.device);
                    }
                    if let Some(note) = told.remove(&setting.device) {
                        let kind = HistoryKind::Restored;
                        self.events.push(TuningEvent::about(&setting.device, kind, note));
                    }
                }
            }
        }
        if !job.apply.is_empty() {
            self.applied_at = Some(now);
            self.look_at(now + SURVIVAL_PERIOD);
        }
    }

    /// Takes the mark away once the service has been up [`SURVIVAL_PERIOD`]
    /// since the last apply. That is elapsed time, so a look that ended in
    /// failure counts as much as one that read the devices; an apply that
    /// ends is never the moment, since what it wrote has yet to be survived.
    fn clear_mark_if_survived(&mut self, now: Instant) {
        if self.applied_at.is_some_and(|at| now.duration_since(at) >= SURVIVAL_PERIOD) {
            self.applied_at = None;
            self.mark.clear();
        }
    }

    /// Compares the devices with the settings and starts what is needed.
    fn after_look(&mut self, report: &TuneReport) {
        // Before anything is decided: cards that changed slots get no apply.
        self.check_cards(report);
        self.hold_after_timeout(report);
        let present = |key: &str| report.devices.iter().find(|device| device.key == key);
        let reset: Vec<String> = self
            .managed
            .iter()
            .filter(|key| self.setting_in_effect(key).is_none() && present(key).is_some())
            .cloned()
            .collect();
        let mut apply: Vec<TuningSetting> = Vec::new();
        let mut holding: Vec<String> = Vec::new();
        let mut given_up: Vec<String> = Vec::new();
        let mut told: BTreeMap<String, HistoryNote> = BTreeMap::new();
        for setting in self.settings.iter().filter(|setting| setting.enabled) {
            let Some(device) = present(&setting.device) else { continue };
            let key = &setting.device;
            if !was_read(device) && self.new_timeout() {
                // Not written blind: whether the timeout took its values is
                // judged once it can be read.
            } else if !differs(device, setting) {
                holding.push(key.clone());
            } else if self.held || self.moved_hold(key) {
                // Nothing is written while a hold stands, nor to
                // cards that changed slots until the user confirms them.
                // That is news once: every look of the round finds the same.
                if self.held_told.insert(key.clone()) {
                    let note = if self.held {
                        HistoryNote::TuningHeld
                    } else {
                        HistoryNote::TuningHeldMoved
                    };
                    self.events.push(TuningEvent::about(key, HistoryKind::Contested, note));
                }
            } else if self.failed.contains_key(key) || self.contested.contains(key) {
                // Not tried again until the next trigger.
            } else if self.applies.get(key).is_some_and(|&count| count >= MAX_APPLIES) {
                given_up.push(key.clone());
            } else {
                apply.push(setting.clone());
                told.extend(self.told_apply(device, setting).map(|note| (key.clone(), note)));
            }
        }
        // Remembered for this round, so that values lost later are told as
        // another tool's doing, not as the round's cause.
        self.kept.extend(holding.iter().cloned());
        // What the user asked for is in place.
        self.asked_for.retain(|key| !holding.contains(key));
        // A device found holding its setting is ours too, also when this
        // service did not write the values: an earlier run of it did, before
        // a restart of the service the driver did not notice. That holds
        // under a hold as well, so that turning the setting off later still
        // resets the device.
        self.managed.extend(holding);
        for key in &given_up {
            // A tool that undoes the values at every sign-in is told once,
            // not at each.
            if self.contest_told.insert(key.clone()) {
                let note = HistoryNote::TuningContested;
                self.events.push(TuningEvent::about(key, HistoryKind::Contested, note));
            }
        }
        self.contested.extend(given_up);
        if apply.is_empty() && reset.is_empty() {
            return;
        }
        if !apply.is_empty() {
            for setting in &apply {
                *self.applies.entry(setting.device.clone()).or_default() += 1;
            }
            // Before the write: if the machine stops on these values, the
            // mark is what the next start finds.
            self.mark.set();
        }
        self.start(TuneJob { apply, reset }, told);
    }

    /// What the history says once the apply of `setting` to `device` has
    /// worked, or `None` when it is no news: the first apply of what the
    /// user asked for is theirs, whatever began the round it runs in.
    fn told_apply(&self, device: &TunedDevice, setting: &TuningSetting) -> Option<HistoryNote> {
        let key = &setting.device;
        // Set earlier in the round, or found holding its values: whatever
        // began the round, something else changed them since.
        let changed = self.applies.contains_key(key) || self.kept.contains(key);
        if !changed && self.asked_for.contains(key) {
            return None;
        }
        // Saving one card's settings doesn't make setting another again the
        // user's doing: a round they began has no cause of its own to name.
        let cause = match self.cause.after() {
            Some(cause) if !changed => cause,
            _ => HistoryCause::ChangedElsewhere,
        };
        let count = differing_values(device, setting);
        let count = u32::try_from(count).unwrap_or(u32::MAX);
        (count > 0).then_some(HistoryNote::TuningSetAgain { count, cause })
    }

    /// Where one device stands.
    fn state_of(&self, device: &TunedDevice) -> TuningState {
        let Some(setting) = self.setting_in_effect(&device.key) else {
            return TuningState::Unmanaged;
        };
        let differing = differs(device, setting);
        // A device that already holds its values is applied, hold or not;
        // the hold is only news for one that would be written.
        if self.held && differing {
            return TuningState::Held;
        }
        if self.moved_hold(&device.key) && differing {
            return TuningState::HeldMoved;
        }
        if let Some(reason) = self.failed.get(&device.key) {
            return TuningState::Failed { reason: reason.to_owned() };
        }
        match (differing, self.contested.contains(&device.key)) {
            (false, _) => TuningState::Applied,
            (true, true) => TuningState::Contested,
            (true, false) => TuningState::Different,
        }
    }

    /// What clients are told.
    pub fn status(&self) -> TuningStatus {
        let Some((report, _)) = &self.report else {
            return TuningStatus { devices: Vec::new(), problem: self.problem.clone() };
        };
        let setting_of = |key: &str| self.settings.iter().find(|setting| setting.device == key);
        let mut devices: Vec<TuningDevice> = report
            .devices
            .iter()
            .map(|device| {
                let state = match (&device.problem, self.setting_in_effect(&device.key)) {
                    // A device that cannot even be read.
                    (Some(reason), Some(_)) if device.controls.is_empty() => {
                        TuningState::Failed { reason: reason.clone() }
                    }
                    _ => self.state_of(device),
                };
                TuningDevice::reported(device, setting_of(&device.key), state)
            })
            .collect();
        // A setting for a device that is not there has to show somewhere. When
        // an interface could not list its devices, the device may well be
        // there: that is a failure to say so, not a missing card. With one
        // interface only, the problem is taken to concern every device.
        let absent = self
            .settings
            .iter()
            .filter(|setting| report.devices.iter().all(|device| device.key != setting.device));
        devices.extend(absent.map(|setting| match &report.problem {
            Some(reason) => TuningDevice {
                state: TuningState::Failed { reason: reason.clone() },
                ..TuningDevice::missing(setting)
            },
            None => TuningDevice::missing(setting),
        }));
        TuningStatus { devices, problem: self.problem.clone() }
    }
}

#[cfg(test)]
pub use fake::{FakeApplyMark, FakeTuner};

#[cfg(test)]
mod fake {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, MutexGuard, PoisonError};
    use syspilot_hw::tuning::{FakeTuningBackend, TuningBackend};

    /// What the fake tuner holds: the devices, the jobs it was given and,
    /// when it answers by itself, where the answer goes.
    #[derive(Default)]
    pub struct FakeTunerState {
        /// The devices, as a backend in memory.
        pub backend: FakeTuningBackend,
        /// Every job started, oldest first.
        pub jobs: Vec<TuneJob>,
        /// When set, the next job fails with this instead of being run.
        pub failure: Option<String>,
        /// When a graphics engine last stopped responding.
        pub graphics_timeout: Option<SystemTime>,
        queue: Option<Arc<EventQueue>>,
    }

    /// A tuner over devices in memory. On its own it only records jobs and
    /// the test plays the outcome back with [`FakeTuner::outcome_of_last`];
    /// given a queue, it answers each job through it as the real one does.
    #[derive(Clone, Default)]
    pub struct FakeTuner(Arc<Mutex<FakeTunerState>>);

    impl FakeTuner {
        /// A tuner that answers through `queue`.
        pub fn answering(queue: Arc<EventQueue>) -> Self {
            let tuner = Self::default();
            tuner.state().queue = Some(queue);
            tuner
        }

        /// The devices and the record of jobs.
        pub fn state(&self) -> MutexGuard<'_, FakeTunerState> {
            self.0.lock().unwrap_or_else(PoisonError::into_inner)
        }

        /// Every job started, oldest first.
        pub fn jobs(&self) -> Vec<TuneJob> {
            self.state().jobs.clone()
        }

        fn run(state: &mut FakeTunerState, job: &TuneJob) -> Outcome {
            if let Some(failure) = state.failure.take() {
                return Err(failure);
            }
            let backend: Box<dyn TuningBackend + '_> = Box::new(&mut state.backend);
            Ok(syspilot_hw::tuning::run(job, &mut [backend]))
        }

        /// Carries out the last job against the devices and returns what the
        /// real tuner would report.
        pub fn outcome_of_last(&self) -> Outcome {
            let mut state = self.state();
            let job = state.jobs.last().cloned().unwrap_or_default();
            Self::run(&mut state, &job)
        }
    }

    impl Tuner for FakeTuner {
        fn start(&mut self, job: TuneJob) {
            let mut state = self.state();
            state.jobs.push(job.clone());
            if let Some(queue) = state.queue.clone() {
                let outcome = Self::run(&mut state, &job);
                queue.push(Event::TuningFinished(outcome));
            }
        }

        fn last_graphics_timeout(&self) -> Option<SystemTime> {
            self.state().graphics_timeout
        }
    }

    /// A mark in memory, with what was told and which cards were seen kept as
    /// the text the real mark keeps in its files. Clones share all of it, so a
    /// test can "restart" with a clone.
    #[derive(Clone, Default)]
    pub struct FakeApplyMark {
        set: Arc<AtomicBool>,
        told: Arc<Mutex<Option<String>>>,
        cards: Arc<Mutex<Option<String>>>,
    }

    impl FakeApplyMark {
        /// A mark that is already there, as after a machine that stopped.
        pub fn left_behind() -> Self {
            Self { set: Arc::new(AtomicBool::new(true)), ..Self::default() }
        }

        /// A mark that holds `text` where the told lines are kept: a file
        /// another version wrote, or one cut short.
        pub fn holding_told_text(text: &str) -> Self {
            let mark = Self::default();
            *mark.told_text() = Some(text.to_owned());
            mark
        }

        /// The kept text, `None` when nothing is kept (no file).
        pub fn told_text(&self) -> MutexGuard<'_, Option<String>> {
            self.told.lock().unwrap_or_else(PoisonError::into_inner)
        }

        /// A mark that holds `text` where the cards seen are kept.
        pub fn holding_cards_text(text: &str) -> Self {
            let mark = Self::default();
            *mark.cards_text() = Some(text.to_owned());
            mark
        }

        /// The kept text of the cards seen, `None` when nothing is kept.
        pub fn cards_text(&self) -> MutexGuard<'_, Option<String>> {
            self.cards.lock().unwrap_or_else(PoisonError::into_inner)
        }
    }

    impl ApplyMark for FakeApplyMark {
        fn is_set(&self) -> bool {
            self.set.load(Ordering::Relaxed)
        }

        fn set(&mut self) {
            self.set.store(true, Ordering::Relaxed);
        }

        fn clear(&mut self) {
            self.set.store(false, Ordering::Relaxed);
        }

        fn told(&self) -> String {
            self.told_text().clone().unwrap_or_default()
        }

        fn remember_told(&mut self, text: &str) {
            *self.told_text() = (!text.is_empty()).then(|| text.to_owned());
        }

        fn cards(&self) -> String {
            self.cards_text().clone().unwrap_or_default()
        }

        fn remember_cards(&mut self, text: &str) {
            *self.cards_text() = (!text.is_empty()).then(|| text.to_owned());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;
    use crate::worker::KillOnCloseJob;
    use syspilot_proto::tuning::{TuningControl, TuningKind, TuningUnit};

    const CARD: &str = "gpu.amd-699f.bus-3";

    fn control(key: &str, min: i32, max: i32, default: i32) -> TuningControl {
        TuningControl {
            key: key.into(),
            kind: TuningKind::PowerLimit,
            state: None,
            unit: TuningUnit::Percent,
            min,
            max,
            step: 1,
            default,
            current: default,
            wanted: None,
        }
    }

    fn card() -> TunedDevice {
        TunedDevice {
            key: CARD.into(),
            name: "Radeon RX 550 Series".into(),
            interface: "Fake".into(),
            controls: vec![
                control("power-limit", -75, 75, 0),
                control("core-p7-voltage", 700, 1075, 1050),
            ],
            problem: None,
        }
    }

    fn setting(values: &[(&str, i32)]) -> TuningSetting {
        TuningSetting {
            device: CARD.into(),
            enabled: true,
            values: values.iter().map(|(key, value)| ((*key).to_owned(), *value)).collect(),
        }
    }

    /// [`setting`] turned off: the values are kept for later.
    fn setting_off(values: &[(&str, i32)]) -> TuningSetting {
        TuningSetting { enabled: false, ..setting(values) }
    }

    /// Asserts whether `mark` is there. `when` says at which point of the
    /// test, so that a failure reads without the source at hand.
    #[track_caller]
    fn assert_mark_is(mark: &dyn ApplyMark, expected: bool, when: &str) {
        let word = |set: bool| if set { "set" } else { "cleared" };
        let received = mark.is_set();
        assert!(
            received == expected,
            "(mark {when}): expected {} | received: {}",
            word(expected),
            word(received)
        );
    }

    struct Fixture {
        tuner: FakeTuner,
        mark: FakeApplyMark,
        tuning: Tuning,
        now: Instant,
    }

    impl Fixture {
        fn new(settings: Vec<TuningSetting>) -> Self {
            Self::with_mark(settings, FakeApplyMark::default())
        }

        fn with_mark(settings: Vec<TuningSetting>, mark: FakeApplyMark) -> Self {
            Self::start_with(Some(settings), mark)
        }

        /// A start whose profile can't be read, so the settings are unknown.
        fn unread(mark: FakeApplyMark) -> Self {
            Self::start_with(None, mark)
        }

        fn start_with(settings: Option<Vec<TuningSetting>>, mark: FakeApplyMark) -> Self {
            let (tuner, now) = (FakeTuner::default(), Instant::now());
            tuner.state().backend.devices = vec![card()];
            let tuning =
                Tuning::new(Box::new(tuner.clone()), Box::new(mark.clone()), settings, now);
            Self { tuner, mark, tuning, now }
        }

        /// Lets `seconds` pass, then runs what is due and answers every job
        /// that starts, until nothing is under way.
        fn pass(&mut self, seconds: u64) {
            self.now += Duration::from_secs(seconds);
            self.tuning.run_due(self.now);
            self.settle();
        }

        /// Like [`Fixture::pass`], to `seconds` after `start`.
        fn pass_to(&mut self, start: Instant, seconds: u64) {
            let elapsed = self.now.duration_since(start).as_secs();
            self.pass(seconds - elapsed);
        }

        fn settle(&mut self) {
            while self.tuning.running.is_some() {
                self.end_running_job();
            }
        }

        /// Lets the job under way end, with the fake's devices as they are now.
        fn end_running_job(&mut self) {
            let outcome = self.tuner.outcome_of_last();
            self.tuning.finished(outcome, self.now);
        }

        /// Runs the look that is due and lets it end, so that it decides on
        /// an apply and starts it, unanswered.
        fn look_until_apply_starts(&mut self) {
            self.tuning.run_due(self.now);
            self.end_running_job();
            self.assert_last_job("apply", "after the look");
        }

        /// Saves `values` for [`CARD`] with the setting turned off.
        fn turn_off(&mut self, values: &[(&str, i32)]) {
            self.tuning.set_settings(vec![setting_off(values)], self.now);
        }

        /// Makes the driver refuse every write to [`CARD`] with `reason`.
        fn refuse(&self, reason: &str) {
            self.tuner.state().backend.failing.insert(CARD.into(), reason.into());
        }

        /// How many of the jobs started so far are of `kind`: "look",
        /// "apply", "reset" or "apply+reset".
        fn count_jobs(&self, kind: &str) -> usize {
            self.kinds_of_jobs().iter().filter(|started| **started == kind).count()
        }

        /// The told lines as the mark keeps them, empty when it keeps none.
        fn kept_told_text(&self) -> String {
            self.mark.told_text().clone().unwrap_or_default()
        }

        #[track_caller]
        fn assert_last_job(&self, expected: &str, when: &str) {
            let jobs = self.kinds_of_jobs();
            assert_eq!(
                jobs.last(),
                Some(&expected),
                "(last job {when}): expected {expected:?} | received: {jobs:?}"
            );
        }

        fn device(&self) -> TuningDevice {
            let status = self.tuning.status();
            status.devices.into_iter().find(|device| device.key == CARD).unwrap_or_else(|| {
                panic!("(tuning status): expected the device {CARD} | received: none")
            })
        }

        #[track_caller]
        fn assert_mark(&self, expected: bool, when: &str) {
            assert_mark_is(&self.mark, expected, when);
        }

        #[track_caller]
        fn assert_state(&self, expected: &TuningState, when: &str) {
            let state = self.device().state;
            assert!(
                state == *expected,
                "(state {when}): expected {expected:?} | received: {state:?}"
            );
        }

        /// Asserts that the service counts the device as one it applied a
        /// setting to, which is what turning the setting off later resets.
        #[track_caller]
        fn assert_managed(&self, when: &str) {
            let managed = &self.tuning.managed;
            assert!(
                managed.contains(CARD),
                "(managed devices {when}): expected {CARD} | received: {managed:?}"
            );
        }

        fn current(&self, key: &str) -> i32 {
            let device = self.device();
            let found = device.controls.iter().find(|control| control.key == key);
            match found {
                Some(control) => control.current,
                None => {
                    let keys: Vec<_> = device.controls.iter().map(|c| c.key.as_str()).collect();
                    panic!("(tuning status): expected a control {key} | received: {keys:?}")
                }
            }
        }

        /// What another tool does: writes its own value behind our back.
        fn overwrite(&self, key: &str, value: i32) {
            let mut state = self.tuner.state();
            let controls = &mut state.backend.devices[0].controls;
            match controls.iter_mut().find(|control| control.key == key) {
                Some(control) => control.current = value,
                None => {
                    let keys: Vec<_> = controls.iter().map(|c| c.key.as_str()).collect();
                    panic!("(fake device): expected a control {key} | received: {keys:?}")
                }
            }
        }

        /// What the tuning queued for the History page since the last call,
        /// as the device, the kind and the English line.
        fn told(&mut self) -> Vec<Told> {
            self.tuning
                .take_events()
                .into_iter()
                .map(|event| Told(event.device.clone(), event.kind, event.text()))
                .collect()
        }

        /// Stops the service in an orderly way and starts it again with
        /// `settings`, on the same devices and the same mark and told lines.
        fn restart(&mut self, settings: Vec<TuningSetting>) {
            self.tuning.stopping();
            self.now += Duration::from_secs(30);
            let (tuner, mark) = (self.tuner.clone(), self.mark.clone());
            self.tuning = Tuning::new(Box::new(tuner), Box::new(mark), Some(settings), self.now);
        }

        fn kinds_of_jobs(&self) -> Vec<&'static str> {
            let kind = |job: &TuneJob| match (job.apply.is_empty(), job.reset.is_empty()) {
                (true, true) => "look",
                (false, true) => "apply",
                (true, false) => "reset",
                (false, false) => "apply+reset",
            };
            self.tuner.jobs().iter().map(kind).collect()
        }
    }

    /// Kind of the identical cards of the tests below: one PCI device ID.
    const TWIN: &str = "gpu.amd-699f";
    /// Kind of a card of another model.
    const LONE: &str = "gpu.amd-67df";

    fn on(kind: &str, bus: u32) -> String {
        format!("{kind}.bus-{bus}")
    }

    fn device_on(kind: &str, bus: u32) -> TunedDevice {
        TunedDevice { key: on(kind, bus), ..card() }
    }

    /// A setting for the device `key` that lists a power limit.
    fn setting_for(key: &str, power_limit: i32) -> TuningSetting {
        TuningSetting { device: key.into(), ..setting(&[("power-limit", power_limit)]) }
    }

    /// Cards that share a device ID and sit on buses 3 and 4, each with a
    /// saved power limit of its own.
    fn saved_twins() -> Vec<TuningSetting> {
        vec![setting_for(&on(TWIN, 3), -10), setting_for(&on(TWIN, 4), -30)]
    }

    impl Fixture {
        /// A start over `devices` instead of the single card.
        fn over(
            devices: Vec<TunedDevice>,
            settings: Vec<TuningSetting>,
            mark: FakeApplyMark,
        ) -> Self {
            let fixture = Self::with_mark(settings, mark);
            fixture.tuner.state().backend.devices = devices;
            fixture
        }

        /// The identical cards of [`saved_twins`], on buses 3 and 4, at a start
        /// that left no mark and no keys seen.
        fn twins_on_buses_3_and_4() -> Self {
            Self::over(
                vec![device_on(TWIN, 3), device_on(TWIN, 4)],
                saved_twins(),
                FakeApplyMark::default(),
            )
        }

        /// What the fake's driver does when a PCIe device ahead of the cards
        /// appears: the devices, in order, get these keys.
        fn renumber(&self, keys: &[String]) {
            let mut state = self.tuner.state();
            assert_eq!(
                state.backend.devices.len(),
                keys.len(),
                "(renumbered keys): expected one per device"
            );
            for (device, key) in state.backend.devices.iter_mut().zip(keys) {
                device.key.clone_from(key);
            }
        }

        /// The machine restarts with its cards on `keys`: the drivers start
        /// at their defaults and the service starts with `settings`.
        fn reboot_onto(&mut self, keys: &[String], settings: Vec<TuningSetting>) {
            self.renumber(keys);
            for device in &mut self.tuner.state().backend.devices {
                for control in &mut device.controls {
                    control.current = control.default;
                }
            }
            self.restart(settings);
        }

        /// The power limit the device `key` has now, in the fake's driver.
        fn power_limit_of(&self, key: &str) -> i32 {
            let state = self.tuner.state();
            let found = state.backend.devices.iter().find(|device| device.key == key);
            let control = found.and_then(|d| d.controls.iter().find(|c| c.key == "power-limit"));
            match control {
                Some(control) => control.current,
                None => panic!("(fake device): expected {key} with a power limit | received: none"),
            }
        }

        /// Where the device `key` stands in the status.
        fn state_on(&self, key: &str) -> TuningState {
            let status = self.tuning.status();
            let keys: Vec<_> = status.devices.iter().map(|device| device.key.clone()).collect();
            match status.devices.into_iter().find(|device| device.key == key) {
                Some(device) => device.state,
                None => panic!("(tuning status): expected the device {key} | received: {keys:?}"),
            }
        }

        /// How many writes the fake's driver has seen, of any device.
        fn writes(&self) -> usize {
            self.tuner.state().backend.calls.len()
        }

        #[track_caller]
        fn assert_held_for_moved_slots(&self, keys: &[String], when: &str) {
            for key in keys {
                let state = self.state_on(key);
                assert!(
                    state == TuningState::HeldMoved,
                    "(state of {key} {when}): expected HeldMoved | received: {state:?}"
                );
            }
        }
    }

    /// The line the history gets for a card held for its slots.
    fn held_for_slots(key: &str) -> Told {
        told_line(key, HistoryKind::Contested, syspilot_proto::tuning::HELD_MOVED_TEXT)
    }

    /// Two identical cards, each with its saved values, swap keys when a
    /// device ahead of them renumbers the buses (3, 4 to 4, 5). Without the
    /// hold the card now on bus 4 got the values saved for the other one.
    #[test]
    fn identical_cards_whose_buses_were_renumbered_are_held_until_the_user_confirms() {
        let (old, new) = ([on(TWIN, 3), on(TWIN, 4)], [on(TWIN, 4), on(TWIN, 5)]);
        let mut fixture = Fixture::twins_on_buses_3_and_4();
        fixture.pass(0);
        assert_eq!(
            (fixture.power_limit_of(&old[0]), fixture.power_limit_of(&old[1])),
            (-10, -30),
            "(power limits before the renumbering): expected each card's own"
        );
        let writes_before = fixture.writes();
        fixture.told();

        fixture.reboot_onto(&new, saved_twins());
        fixture.pass(0);
        fixture.pass(45);

        assert_eq!(
            fixture.writes(),
            writes_before,
            "(writes after the renumbering): expected none | received: {:?}",
            fixture.tuner.state().backend.calls
        );
        assert_eq!(fixture.power_limit_of(&new[0]), 0, "(card on bus 4): expected the default");
        fixture.assert_held_for_moved_slots(&new[..1], "after the renumbering");
        assert_eq!(
            fixture.state_on(&new[1]),
            TuningState::Unmanaged,
            "(state of the card on bus 5): expected no setting for it"
        );
        assert_eq!(
            fixture.told(),
            [held_for_slots(&new[0])],
            "(history after two looks): expected the hold told once"
        );

        // Held again by a service that starts later: it kept what it saw.
        fixture.reboot_onto(&new, saved_twins());
        fixture.pass(0);
        assert_eq!(fixture.writes(), writes_before, "(writes after a second restart)");
        fixture.assert_held_for_moved_slots(&new[..1], "after a second restart");

        // The user confirms: the values are applied.
        fixture.tuning.apply_again(fixture.now);
        fixture.pass(0);
        assert_eq!(fixture.power_limit_of(&new[0]), -30, "(card on bus 4 after confirming)");
        assert_eq!(fixture.state_on(&new[0]), TuningState::Applied, "(state of {})", new[0]);

        // And it is the keys of now that are known: no question next time.
        fixture.reboot_onto(&new, saved_twins());
        fixture.pass(0);
        assert_eq!(fixture.power_limit_of(&new[0]), -30, "(card on bus 4 after a restart)");
        assert_eq!(fixture.state_on(&new[0]), TuningState::Applied, "(state of {})", new[0]);
    }

    /// A card that appears or moves while the service runs is seen by the
    /// next look, which a wake or a sign-in makes.
    #[test]
    fn a_renumbering_seen_while_running_holds_the_cards_and_putting_it_back_ends_the_hold() {
        let (old, new) = ([on(TWIN, 3), on(TWIN, 4)], [on(TWIN, 4), on(TWIN, 5)]);
        let mut fixture = Fixture::twins_on_buses_3_and_4();
        fixture.pass(0);
        let writes_before = fixture.writes();

        fixture.renumber(&new);
        fixture.tuning.resumed(fixture.now);
        fixture.pass(0);
        assert_eq!(fixture.writes(), writes_before, "(writes after the wake): expected none");
        assert_eq!(
            fixture.power_limit_of(&new[0]),
            -10,
            "(card now on bus 4): expected the values it had, not the ones saved for bus 4"
        );
        fixture.assert_held_for_moved_slots(&new[..1], "after the wake");

        // The cards are where they were: nobody has to be asked.
        fixture.renumber(&old);
        fixture.tuning.logged_on(fixture.now);
        fixture.pass(0);
        assert_eq!(fixture.state_on(&old[0]), TuningState::Applied, "(state of {})", old[0]);
        assert_eq!(fixture.state_on(&old[1]), TuningState::Applied, "(state of {})", old[1]);
    }

    #[test]
    fn identical_cards_on_the_buses_they_had_are_applied_as_before() {
        let keys = [on(TWIN, 3), on(TWIN, 4)];
        let mut fixture = Fixture::twins_on_buses_3_and_4();
        fixture.pass(0);
        fixture.reboot_onto(&keys, saved_twins());
        fixture.pass(0);
        assert_eq!(
            (fixture.power_limit_of(&keys[0]), fixture.power_limit_of(&keys[1])),
            (-10, -30),
            "(power limits after a restart on the same buses): expected each card's own"
        );
        assert_eq!(fixture.state_on(&keys[0]), TuningState::Applied, "(state of {})", keys[0]);
        assert_eq!(fixture.state_on(&keys[1]), TuningState::Applied, "(state of {})", keys[1]);
    }

    /// A card with a device ID of its own can't trade keys with another, so
    /// its move is only a card that was not found and a key nobody saved.
    #[test]
    fn a_card_of_another_model_that_moved_does_not_hold_the_identical_ones() {
        let before = [on(TWIN, 3), on(TWIN, 4), on(LONE, 6)];
        let after = [on(TWIN, 3), on(TWIN, 4), on(LONE, 7)];
        let mut settings = saved_twins();
        settings.push(setting_for(&on(LONE, 6), -5));
        let devices = before.iter().map(|key| TunedDevice { key: key.clone(), ..card() });
        let mut fixture =
            Fixture::over(devices.collect(), settings.clone(), FakeApplyMark::default());
        fixture.pass(0);

        fixture.reboot_onto(&after, settings);
        fixture.pass(0);
        assert_eq!(fixture.state_on(&after[0]), TuningState::Applied, "(state of {})", after[0]);
        assert_eq!(fixture.state_on(&after[1]), TuningState::Applied, "(state of {})", after[1]);
        assert_eq!(fixture.state_on(&after[2]), TuningState::Unmanaged, "(state of {})", after[2]);
        assert_eq!(fixture.state_on(&before[2]), TuningState::Missing, "(state of {})", before[2]);

        // Its saved values go to the key it has now, when the user says so.
        fixture.tuning.set_settings(
            vec![
                setting_for(&after[0], -10),
                setting_for(&after[1], -30),
                setting_for(&after[2], -5),
            ],
            fixture.now,
        );
        fixture.pass(0);
        assert_eq!(fixture.power_limit_of(&after[2]), -5, "(card of another model, after save)");
    }

    /// One card left of two: it may be either of them, so its values wait for
    /// the user, even on a bus that was one of the known ones.
    #[test]
    fn a_lone_card_left_of_two_identical_ones_is_held() {
        let mut fixture = Fixture::twins_on_buses_3_and_4();
        fixture.pass(0);
        fixture.tuner.state().backend.devices.truncate(1);
        fixture.reboot_onto(&[on(TWIN, 4)], saved_twins());
        let writes_before = fixture.writes();
        fixture.pass(0);
        assert_eq!(fixture.writes(), writes_before, "(writes for the card left): expected none");
        assert_eq!(fixture.power_limit_of(&on(TWIN, 4)), 0, "(the card left): expected untouched");
        fixture.assert_held_for_moved_slots(&[on(TWIN, 4)], "when one of two is left");
    }

    #[test]
    fn saving_values_for_a_held_card_confirms_it_and_applies_what_was_saved() {
        let new = [on(TWIN, 4), on(TWIN, 5)];
        let mut fixture = Fixture::twins_on_buses_3_and_4();
        fixture.pass(0);
        fixture.reboot_onto(&new, saved_twins());
        fixture.pass(0);
        fixture.assert_held_for_moved_slots(&new[..1], "before the save");

        // The user edits the values first: these are what they want on bus 4.
        let edited = vec![setting_for(&new[0], -40), setting_for(&new[1], -10)];
        fixture.tuning.set_settings(edited, fixture.now);
        fixture.pass(0);
        assert_eq!(
            (fixture.power_limit_of(&new[0]), fixture.power_limit_of(&new[1])),
            (-40, -10),
            "(power limits after the save): expected the edited values"
        );
        assert_eq!(fixture.state_on(&new[0]), TuningState::Applied, "(state of {})", new[0]);
    }

    #[test]
    fn saving_values_for_another_card_leaves_the_held_cards_held() {
        let (twins, lone) = ([on(TWIN, 4), on(TWIN, 5)], on(LONE, 6));
        let devices = vec![device_on(TWIN, 3), device_on(TWIN, 4), device_on(LONE, 6)];
        let mut settings = saved_twins();
        settings.push(setting_for(&lone, -5));
        let mut fixture = Fixture::over(devices, settings.clone(), FakeApplyMark::default());
        fixture.pass(0);
        fixture.reboot_onto(&[twins[0].clone(), twins[1].clone(), lone.clone()], settings.clone());
        fixture.pass(0);
        fixture.assert_held_for_moved_slots(&twins[..1], "before the save");
        let writes_before = fixture.writes();

        let mut saved = settings;
        saved[2] = setting_for(&lone, -15);
        fixture.tuning.set_settings(saved, fixture.now);
        fixture.pass(0);
        assert_eq!(fixture.power_limit_of(&lone), -15, "(the card that was saved)");
        assert_eq!(fixture.power_limit_of(&twins[0]), 0, "(the held card): expected untouched");
        fixture.assert_held_for_moved_slots(&twins[..1], "after saving another card");
        let calls = fixture.tuner.state().backend.calls.clone();
        assert_eq!(
            calls[writes_before..],
            [(lone.clone(), BTreeMap::from([("power-limit".to_owned(), -15)]))],
            "(writes after the save): expected the other card's alone"
        );
    }

    /// Renumbered cards that no saved setting in effect names have nothing to
    /// hold: their keys are taken as they are, so that a setting turned on
    /// later is not a surprise.
    #[test]
    fn renumbered_cards_that_no_setting_names_are_not_held_and_become_the_known_ones() {
        let keys = [on(TWIN, 4), on(TWIN, 5), on(LONE, 6)];
        let before = vec![device_on(TWIN, 3), device_on(TWIN, 4), device_on(LONE, 6)];
        let settings = vec![setting_for(&keys[2], -5)];
        let mut fixture = Fixture::over(before, settings.clone(), FakeApplyMark::default());
        fixture.pass(0);
        fixture.reboot_onto(&keys, settings);
        fixture.pass(0);
        assert_eq!(fixture.state_on(&keys[2]), TuningState::Applied, "(state of {})", keys[2]);
        let expected =
            format!("\"{TWIN}\" = \"{} {}\"\n\"{LONE}\" = \"{}\"\n", keys[0], keys[1], keys[2]);
        assert_eq!(
            fixture.mark.cards_text().clone(),
            Some(expected),
            "(cards kept): expected the keys of both kinds as they stand"
        );
    }

    #[test]
    fn keys_kept_by_an_earlier_service_are_what_the_cards_are_compared_with() {
        let text = format!("\"{TWIN}\" = \"{} {}\"\n", on(TWIN, 3), on(TWIN, 4));
        let new = [on(TWIN, 4), on(TWIN, 5)];
        let mut fixture = Fixture::over(
            vec![device_on(TWIN, 4), device_on(TWIN, 5)],
            saved_twins(),
            FakeApplyMark::holding_cards_text(&text),
        );
        fixture.pass(0);
        assert_eq!(fixture.writes(), 0, "(writes at the first start after a renumbering)");
        fixture.assert_held_for_moved_slots(&new[..1], "at the first start");
    }

    /// A file that is cut short or from another version says nothing about
    /// the cards: they are the known ones from now on, and nothing is held.
    #[test]
    fn a_cards_file_that_cannot_be_read_holds_nothing_and_is_written_again() {
        let new = [on(TWIN, 4), on(TWIN, 5)];
        let mut fixture = Fixture::over(
            vec![device_on(TWIN, 4), device_on(TWIN, 5)],
            saved_twins(),
            // Lines this build didn't write: no keys, and a key of no card.
            FakeApplyMark::holding_cards_text("[[cards]]\nkind = \"x\"\n\"y\" = \"z\"\n"),
        );
        fixture.pass(0);
        assert_eq!(fixture.power_limit_of(&new[0]), -30, "(card on bus 4): expected applied");
        assert_eq!(
            fixture.mark.cards_text().clone(),
            Some(format!("\"{TWIN}\" = \"{} {}\"\n", new[0], new[1])),
            "(cards kept): expected the keys seen"
        );
    }

    /// A start over `devices` that shares `mark` (so the keys seen before) and
    /// has looked at them.
    fn start_over(
        devices: Vec<TunedDevice>,
        settings: Vec<TuningSetting>,
        mark: &FakeApplyMark,
    ) -> Fixture {
        // The start before this one stopped in an orderly way.
        let mut shared = mark.clone();
        shared.clear();
        let mut fixture = Fixture::over(devices, settings, shared);
        fixture.pass(0);
        fixture
    }

    /// A card that shows late, or is taken out, leaves the card seen held, as
    /// it may be either, and the known keys as they were: the look that sees
    /// both on those keys ends the hold by itself.
    #[test]
    fn a_look_that_sees_fewer_cards_holds_them_and_does_not_replace_the_known_ones() {
        let keys = [on(TWIN, 3), on(TWIN, 4)];
        let mark = FakeApplyMark::default();
        let both = || vec![device_on(TWIN, 3), device_on(TWIN, 4)];
        start_over(both(), saved_twins(), &mark);
        let known = mark.cards_text().clone();

        let mut late = start_over(vec![device_on(TWIN, 3)], saved_twins(), &mark);
        assert_eq!(late.writes(), 0, "(writes for the card seen alone): expected none");
        late.assert_held_for_moved_slots(&keys[..1], "when it is the only card seen");
        assert_eq!(
            *mark.cards_text(),
            known,
            "(cards kept after a look that saw one card): expected both keys as before"
        );

        // The adapter shows: both on the known keys, nothing to confirm.
        late.tuner.state().backend.devices.push(device_on(TWIN, 4));
        late.pass(45);
        assert_eq!(
            (late.power_limit_of(&keys[0]), late.power_limit_of(&keys[1])),
            (-10, -30),
            "(power limits once both are back): expected each card's own"
        );
        assert_eq!(late.state_on(&keys[0]), TuningState::Applied, "(state of {})", keys[0]);
        assert_eq!(late.state_on(&keys[1]), TuningState::Applied, "(state of {})", keys[1]);
    }

    /// Known 3 and 4, the cards moved to 4 and 5, and the first look sees only
    /// 4: held, since it may be either card. The known keys stay what they
    /// were, so the look that sees both is held too (4 and 5 are not what was
    /// known), until the user confirms.
    #[test]
    fn a_late_adapter_after_a_renumbering_is_held_until_the_user_confirms() {
        let mark = FakeApplyMark::default();
        start_over(vec![device_on(TWIN, 3), device_on(TWIN, 4)], saved_twins(), &mark);
        let known = mark.cards_text().clone();

        let mut fixture = start_over(vec![device_on(TWIN, 4)], saved_twins(), &mark);
        assert_eq!(*mark.cards_text(), known, "(cards kept after seeing only bus 4)");
        assert_eq!(fixture.writes(), 0, "(writes for the card seen alone): expected none");
        fixture.assert_held_for_moved_slots(&[on(TWIN, 4)], "when only bus 4 is seen");

        fixture.tuner.state().backend.devices.push(device_on(TWIN, 5));
        fixture.pass(45);
        assert_eq!(*mark.cards_text(), known, "(cards kept once both are seen)");
        assert_eq!(fixture.writes(), 0, "(writes when both are seen): expected none");
        fixture.assert_held_for_moved_slots(&[on(TWIN, 4)], "once both are seen");

        fixture.tuning.apply_again(fixture.now);
        fixture.pass(0);
        assert_eq!(fixture.power_limit_of(&on(TWIN, 4)), -30, "(card on bus 4 after confirming)");
        assert_eq!(
            fixture.state_on(&on(TWIN, 4)),
            TuningState::Applied,
            "(state of {})",
            on(TWIN, 4)
        );
    }

    /// A card taken out for good is one question: confirming makes the card
    /// left the only known one, and it is set from its own key.
    #[test]
    fn a_card_taken_out_is_asked_about_once() {
        let mark = FakeApplyMark::default();
        start_over(vec![device_on(TWIN, 3), device_on(TWIN, 4)], saved_twins(), &mark);

        let mut fixture = start_over(vec![device_on(TWIN, 4)], saved_twins(), &mark);
        fixture.assert_held_for_moved_slots(&[on(TWIN, 4)], "after one card was taken out");

        fixture.tuning.apply_again(fixture.now);
        fixture.pass(0);
        assert_eq!(fixture.power_limit_of(&on(TWIN, 4)), -30, "(the card left, once confirmed)");
        fixture.pass(45);
        assert_eq!(
            fixture.state_on(&on(TWIN, 4)),
            TuningState::Applied,
            "(state of {})",
            on(TWIN, 4)
        );
        assert_eq!(
            mark.cards_text().clone(),
            Some(format!("\"{TWIN}\" = \"{}\"\n", on(TWIN, 4))),
            "(cards kept after confirming): expected only bus 4"
        );
    }

    /// Known 3 and 4, one card seen on bus 5: it may be either of them, and
    /// its key was not among the known ones.
    #[test]
    fn a_single_card_whose_key_was_not_among_several_known_ones_is_held() {
        let mark = FakeApplyMark::default();
        start_over(vec![device_on(TWIN, 3), device_on(TWIN, 4)], saved_twins(), &mark);
        let mut settings = saved_twins();
        settings.push(setting_for(&on(TWIN, 5), -50));

        let moved = start_over(vec![device_on(TWIN, 5)], settings, &mark);
        assert_eq!(moved.writes(), 0, "(writes for the card on bus 5): expected none");
        moved.assert_held_for_moved_slots(&[on(TWIN, 5)], "when it is the only card seen");
    }

    /// "Apply again" lifts the hold even when the last report couldn't list
    /// the cards; the next look that can takes them as they stand. Without
    /// that the hold came back with the next look, and nothing was applied.
    #[test]
    fn apply_again_confirms_the_cards_although_the_last_report_had_a_problem() {
        let new = [on(TWIN, 4), on(TWIN, 5)];
        let mut fixture = Fixture::twins_on_buses_3_and_4();
        fixture.pass(0);
        fixture.reboot_onto(&new, saved_twins());
        fixture.pass(0);
        fixture.assert_held_for_moved_slots(&new[..1], "before asking again");

        // The interface fails to list its devices at the next look.
        fixture.tuner.state().backend.unlisted = Some("the driver didn't answer".into());
        fixture.pass(45);
        fixture.tuning.apply_again(fixture.now);
        fixture.pass(0);
        fixture.tuner.state().backend.unlisted = None;
        fixture.pass(45);
        assert_eq!(fixture.power_limit_of(&new[0]), -30, "(card on bus 4 after asking again)");
        assert_eq!(fixture.state_on(&new[0]), TuningState::Applied, "(state of {})", new[0]);
    }

    /// Under a start's hold the cards that changed slots are told as held for
    /// the start's reason. When a save lifts that hold but not theirs, the
    /// history has to say why they stay held, which it never had.
    #[test]
    fn a_hold_for_moved_slots_is_told_once_the_start_hold_is_lifted() {
        let (twin, lone) = (on(TWIN, 4), on(LONE, 6));
        let known = format!("\"{TWIN}\" = \"{} {}\"\n", on(TWIN, 3), on(TWIN, 4));
        let mark = FakeApplyMark::left_behind();
        *mark.cards_text() = Some(known);
        let mut settings = saved_twins();
        settings.push(setting_for(&lone, -5));
        let devices = vec![device_on(TWIN, 4), device_on(TWIN, 5), device_on(LONE, 6)];
        let mut fixture = Fixture::over(devices, settings.clone(), mark);
        assert!(
            fixture.tuning.first_look_pending(fixture.now),
            "(first look): expected pending | received: not pending"
        );
        fixture.pass(0);
        assert_eq!(
            fixture.told(),
            [
                told_line(&twin, HistoryKind::Contested, syspilot_proto::tuning::HELD_TEXT),
                told_line(&lone, HistoryKind::Contested, syspilot_proto::tuning::HELD_TEXT),
            ],
            "(history under the start's hold): expected the start's reason for {twin} and {lone}"
        );

        // A save for the other model lifts the start's hold, not the twins'.
        settings[2] = setting_for(&lone, -15);
        fixture.tuning.set_settings(settings, fixture.now);
        fixture.pass(0);
        assert_eq!(
            fixture.told(),
            [held_for_slots(&twin)],
            "(history after the start's hold was lifted): expected the hold for the moved slots"
        );
        assert_eq!(fixture.power_limit_of(&lone), -15, "(the card that was saved)");
        fixture.assert_held_for_moved_slots(&[twin], "after the save");
    }

    /// A look made before the profile is read finds no setting that names a
    /// card. It must not take the renumbered keys as the known ones: the
    /// settings read late would find nothing to hold, and the card on bus 4
    /// would get the values saved for the other.
    #[test]
    fn cards_are_neither_judged_nor_learned_while_the_profile_is_unread() {
        let new = [on(TWIN, 4), on(TWIN, 5)];
        let known = format!("\"{TWIN}\" = \"{} {}\"\n", on(TWIN, 3), on(TWIN, 4));
        let mut fixture = Fixture::unread(FakeApplyMark::holding_cards_text(&known));
        fixture.tuner.state().backend.devices = vec![device_on(TWIN, 4), device_on(TWIN, 5)];

        assert!(
            fixture.tuning.first_look_pending(fixture.now),
            "(first look): expected pending | received: not pending"
        );
        fixture.pass(0);
        assert_eq!(
            fixture.mark.cards_text().clone(),
            Some(known),
            "(cards kept after a look with the profile unread): expected the keys as they were"
        );

        fixture.tuning.set_settings_read_late(saved_twins(), fixture.now);
        fixture.pass(0);
        assert_eq!(fixture.writes(), 0, "(writes after the late read): expected none");
        fixture.assert_held_for_moved_slots(&new[..1], "after the late read");
    }

    #[test]
    fn with_nothing_to_look_at_no_cards_file_is_written() {
        let fixture = Fixture::new(Vec::new());
        assert_eq!(
            *fixture.mark.cards_text(),
            None,
            "(cards kept before any look): expected nothing"
        );
    }

    #[test]
    fn with_no_setting_nothing_is_scheduled_until_somebody_asks() {
        let mut fixture = Fixture::new(Vec::new());
        assert_eq!(fixture.tuning.next_wake(fixture.now), None, "(next wake)");
        fixture.pass(3600);
        assert_eq!(fixture.tuner.jobs(), Vec::new(), "an idle service starts no tuner");
        assert_eq!(
            fixture.tuning.status(),
            TuningStatus::default(),
            "(status of a service with no setting): expected the empty status"
        );

        assert!(fixture.tuning.first_look_pending(fixture.now), "a status request waits");
        assert_eq!(fixture.tuning.next_wake(fixture.now), Some(Duration::ZERO), "(next wake)");
        fixture.pass(0);
        assert!(
            !fixture.tuning.first_look_pending(fixture.now),
            "(first look): expected not pending | received: pending"
        );
        let device = fixture.device();
        assert_eq!(
            (device.enabled, &device.state),
            (false, &TuningState::Unmanaged),
            "(device with no setting): expected it off and unmanaged"
        );
        let keys: Vec<&str> = device.controls.iter().map(|control| control.key.as_str()).collect();
        assert_eq!(keys, ["power-limit", "core-p7-voltage"], "(controls of the card)");
        assert_eq!(fixture.tuning.next_wake(fixture.now), None, "and then nothing again");
    }

    #[test]
    fn a_setting_is_applied_at_start_checked_again_and_then_left_alone() {
        let mut fixture = Fixture::new(vec![setting(&[("power-limit", -20)])]);
        assert_eq!(fixture.tuning.next_wake(fixture.now), Some(Duration::ZERO), "(next wake)");
        fixture.pass(0);
        assert_eq!(fixture.kinds_of_jobs(), ["look", "apply"], "(jobs started)");
        assert_eq!(fixture.current("power-limit"), -20, "(power-limit on the card)");
        // The report of the apply already shows the values in place.
        assert_eq!(fixture.device().state, TuningState::Applied, "(state of the card)");
        // It stays until the machine is seen alive.
        fixture.assert_mark(true, "right after the apply");

        fixture.pass(45);
        fixture.assert_mark(true, "45 s after the apply, short of the survival period");
        fixture.pass(15);
        fixture.assert_mark(false, "60 s after the apply");
        fixture.pass(120);
        assert_eq!(
            fixture.kinds_of_jobs(),
            ["look", "apply", "look", "look", "look"],
            "(jobs started)"
        );
        assert_eq!(fixture.tuning.next_wake(fixture.now), None, "the round is over");
        let device = fixture.device();
        assert!(device.enabled, "(device {device:?}): expected enabled | received: disabled");
        assert_eq!(
            device.controls[0].wanted,
            Some(-20),
            "(wanted power-limit): expected the saved value"
        );
        assert_eq!(device.controls[1].wanted, None, "not listed: the default is expected");
    }

    #[test]
    fn values_another_tool_wrote_are_applied_again_and_then_contested() {
        let mut fixture = Fixture::new(vec![setting(&[("power-limit", -20)])]);
        fixture.pass(0);
        fixture.overwrite("power-limit", 5);
        fixture.pass(45);
        assert_eq!(fixture.current("power-limit"), -20, "(second apply): expected ours back");
        fixture.overwrite("power-limit", 5);
        fixture.pass(60);
        assert_eq!(fixture.current("power-limit"), -20, "(third apply)");
        fixture.overwrite("power-limit", 5);
        fixture.pass(60);
        assert_eq!(fixture.current("power-limit"), 5, "the fourth time it is left alone");
        assert_eq!(fixture.device().state, TuningState::Contested, "(state of the card)");
        fixture.pass(3600);
        assert_eq!(
            fixture.count_jobs("apply"),
            usize::from(MAX_APPLIES),
            "(applies of a contested device): expected the most it tries"
        );

        // The user asks again: a new round.
        fixture.tuning.apply_again(fixture.now);
        fixture.pass(0);
        assert_eq!(fixture.current("power-limit"), -20, "(power-limit on the card)");
        assert_eq!(fixture.device().state, TuningState::Applied, "(state of the card)");
    }

    #[test]
    fn a_control_the_setting_does_not_list_is_held_at_its_default() {
        let mut fixture = Fixture::new(vec![setting(&[("power-limit", -20)])]);
        fixture.pass(0);
        fixture.overwrite("core-p7-voltage", 900);
        fixture.pass(45);
        assert_eq!(fixture.current("core-p7-voltage"), 1050, "(core-p7-voltage on the card)");
    }

    #[test]
    fn a_mark_left_by_a_machine_that_stopped_holds_the_settings_back() {
        let mut fixture = Fixture::with_mark(
            vec![setting(&[("core-p7-voltage", 800)])],
            FakeApplyMark::left_behind(),
        );
        assert_eq!(fixture.tuning.next_wake(fixture.now), None, "nothing is applied by itself");
        fixture.tuning.logged_on(fixture.now);
        fixture.tuning.resumed(fixture.now);
        assert_eq!(fixture.tuning.next_wake(fixture.now), None, "not at logon or wake either");

        assert!(
            fixture.tuning.first_look_pending(fixture.now),
            "(first look): expected pending | received: not pending"
        );
        fixture.pass(0);
        assert_eq!(fixture.kinds_of_jobs(), ["look"], "a look for the status, and no apply");
        assert_eq!(fixture.device().state, TuningState::Held, "(state of the card)");
        assert_eq!(fixture.current("core-p7-voltage"), 1050, "(core-p7-voltage on the card)");
        fixture.tuning.stopping();
        // Stopping does not forget what the last start found.
        fixture.assert_mark(true, "after a stop that follows a held start");

        fixture.tuning.apply_again(fixture.now);
        fixture.pass(0);
        assert_eq!(fixture.current("core-p7-voltage"), 800, "(core-p7-voltage on the card)");
        assert_eq!(fixture.device().state, TuningState::Applied, "(state of the card)");
    }

    /// A card that holds its setting, some time after the round that set it.
    fn settled() -> Fixture {
        let mut fixture =
            Fixture::new(vec![setting(&[("core-p7-voltage", 800), ("power-limit", -9)])]);
        fixture.pass(0);
        fixture.pass(60);
        fixture.pass(180);
        fixture.assert_state(&TuningState::Applied, "before the timeout");
        fixture.assert_mark(false, "before the timeout");
        fixture.tuning.take_events();
        fixture
    }

    /// The graphics engine stops responding: Windows reports it and the card
    /// is back at its default voltage, with its power limit still set.
    fn time_out(fixture: &mut Fixture) {
        fixture.tuner.state().graphics_timeout = Some(SystemTime::now());
        fixture.overwrite("core-p7-voltage", 1050);
        fixture.tuning.graphics_reported(fixture.now);
        fixture.pass(0);
    }

    /// Regression test for #605: the values lost in a timeout were shown as
    /// applied until a look, which then set them again.
    #[test]
    fn values_lost_when_the_graphics_engine_stopped_are_held_back() {
        let mut fixture = settled();
        time_out(&mut fixture);

        fixture.assert_state(&TuningState::Held, "after the timeout");
        assert_eq!(fixture.current("core-p7-voltage"), 1050, "(core-p7-voltage on the card)");
        let told: Vec<_> = fixture.tuning.take_events().into_iter().map(|e| e.note).collect();
        assert_eq!(told, [HistoryNote::TuningHeld], "(history after the timeout)");
        fixture.tuning.logged_on(fixture.now);
        fixture.pass(180);
        assert_eq!(fixture.current("core-p7-voltage"), 1050, "(core-p7-voltage after a sign-in)");

        // It outlives the service, and the user ends it.
        fixture.tuning.stopping();
        fixture.assert_mark(true, "after a stop under the hold");
        fixture.tuning.apply_again(fixture.now);
        fixture.pass(0);
        fixture.assert_state(&TuningState::Applied, "after the user asked again");
        assert_eq!(fixture.current("core-p7-voltage"), 800, "(core-p7-voltage on the card)");
    }

    #[test]
    fn a_timeout_that_left_the_values_in_place_holds_nothing() {
        let mut fixture = settled();
        fixture.tuner.state().graphics_timeout = Some(SystemTime::now());
        fixture.tuning.graphics_reported(fixture.now);
        fixture.pass(0);
        fixture.assert_state(&TuningState::Applied, "after a timeout that changed nothing");

        // That report is old news when another tool changes a value later.
        fixture.overwrite("core-p7-voltage", 1050);
        fixture.tuning.logged_on(fixture.now);
        fixture.pass(0);
        fixture.assert_state(&TuningState::Applied, "after another tool changed a value");
        assert_eq!(fixture.current("core-p7-voltage"), 800, "(core-p7-voltage on the card)");
    }

    /// The report came after the look had read the card, so the look must not
    /// take it for one it has judged.
    #[test]
    fn a_reset_during_a_look_is_judged_by_the_next_one() {
        let mut fixture = settled();
        fixture.tuning.look_at(fixture.now);
        fixture.tuning.run_due(fixture.now);
        let read_before_the_reset = fixture.tuner.outcome_of_last();
        fixture.tuner.state().graphics_timeout = Some(SystemTime::now());
        fixture.overwrite("core-p7-voltage", 1050);
        fixture.tuning.graphics_reported(fixture.now);
        fixture.tuning.finished(read_before_the_reset, fixture.now);
        fixture.pass(0);
        fixture.assert_state(&TuningState::Held, "after a reset during a look");
    }

    /// The driver writes a report of its own before Windows does, and a look
    /// then would set the values again.
    #[test]
    fn a_report_of_something_else_starts_no_look() {
        let mut fixture = settled();
        let looks = fixture.count_jobs("look");
        fixture.overwrite("core-p7-voltage", 1050);
        fixture.tuning.graphics_reported(fixture.now);
        fixture.pass(0);
        assert_eq!(fixture.count_jobs("look"), looks, "(looks after another kind of report)");
    }

    #[test]
    fn a_look_that_fails_after_a_timeout_is_made_again() {
        let mut fixture = settled();
        fixture.tuner.state().failure = Some("the driver is starting".into());
        time_out(&mut fixture);
        assert_eq!(fixture.tuning.next_wake(fixture.now), Some(RESET_RETRY), "(next look)");
        fixture.pass(RESET_RETRY.as_secs());
        fixture.assert_state(&TuningState::Held, "after the look that worked");
    }

    /// While the driver recovers it may list the card and fail to read it, or
    /// not list it: that says nothing of the values.
    #[test]
    fn a_card_that_cannot_be_read_after_a_timeout_is_judged_once_it_is() {
        let unreadable =
            TunedDevice { controls: Vec::new(), problem: Some("busy".into()), ..card() };
        for (listed, found) in [("unreadable", vec![unreadable]), ("missing", Vec::new())] {
            for (lost, expected) in [(true, TuningState::Held), (false, TuningState::Applied)] {
                let mut fixture = settled();
                fixture.tuner.state().graphics_timeout = Some(SystemTime::now());
                fixture.tuning.graphics_reported(fixture.now);
                fixture.tuning.run_due(fixture.now);
                let report = TuneReport { devices: found.clone(), problem: None };
                fixture.tuning.finished(Ok(report), fixture.now);
                assert!(!fixture.tuning.held, "(hold, card {listed}): expected none yet");

                if lost {
                    fixture.overwrite("core-p7-voltage", 1050);
                }
                fixture.pass(RESET_RETRY.as_secs());
                fixture.assert_state(&expected, &format!("{listed} card read, lost: {lost}"));
            }
        }
    }

    #[test]
    fn each_timeout_has_its_own_retries() {
        let mut fixture = settled();
        fixture.tuning.reset_retries = RESET_RETRIES;
        fixture.tuner.state().failure = Some("the driver is starting".into());
        time_out(&mut fixture);
        assert_eq!(
            fixture.tuning.next_wake(fixture.now),
            Some(RESET_RETRY),
            "(next look after earlier retries were used up)"
        );
        fixture.pass(RESET_RETRY.as_secs());
        fixture.assert_state(&TuningState::Held, "after the look that worked");
    }

    /// Values that were not in place before the timeout were not lost in it.
    #[test]
    fn a_timeout_does_not_hold_a_card_that_refused_its_values() {
        let mut fixture = Fixture::new(vec![setting(&[("core-p7-voltage", 800)])]);
        fixture.refuse("no");
        fixture.pass(0);
        time_out(&mut fixture);
        fixture.assert_state(&TuningState::Failed { reason: "no".into() }, "after the timeout");
        assert!(!fixture.tuning.held, "(hold): expected none for a card that refused its values");
    }

    #[test]
    fn a_hold_after_a_timeout_is_kept_by_the_next_start() {
        let mut fixture = settled();
        time_out(&mut fixture);
        fixture.tuning.stopping();
        let mut next = Fixture::with_mark(
            vec![setting(&[("core-p7-voltage", 800), ("power-limit", -9)])],
            fixture.mark.clone(),
        );
        assert!(next.tuning.first_look_pending(next.now), "(first look): expected pending");
        next.pass(0);
        next.assert_state(&TuningState::Held, "at the next start");
        assert_eq!(next.current("core-p7-voltage"), 1050, "(core-p7-voltage on the card)");
    }

    #[test]
    fn a_report_from_before_the_start_holds_nothing() {
        let tuner = FakeTuner::default();
        tuner.state().backend.devices = vec![card()];
        tuner.state().graphics_timeout = Some(SystemTime::now());
        let (mark, now) = (FakeApplyMark::default(), Instant::now());
        let settings = Some(vec![setting(&[("core-p7-voltage", 800)])]);
        let tuning = Tuning::new(Box::new(tuner.clone()), Box::new(mark.clone()), settings, now);
        let mut fixture = Fixture { tuner, mark, tuning, now };
        fixture.pass(0);
        fixture.assert_state(&TuningState::Applied, "at a start with an old report");
    }

    #[test]
    fn a_graphics_report_starts_no_look_when_nothing_is_in_effect() {
        let mut fixture = Fixture::new(vec![setting_off(&[("core-p7-voltage", 800)])]);
        fixture.tuning.graphics_reported(fixture.now);
        assert_eq!(fixture.tuning.next_wake(fixture.now), None, "(next look): expected none");
    }

    #[test]
    fn a_new_report_reaches_the_queue_and_is_the_newest_file() {
        let folder = TempDir::created("tuning", "graphics-reports");
        let reports = folder.path().join(GRAPHICS_REPORTS);
        assert_eq!(newest_file(&reports), None, "(folder that isn't there)");
        std::fs::create_dir(&reports).unwrap();
        assert_eq!(newest_file(&reports), None, "(empty folder)");
        let queue = EventQueue::new().unwrap();
        watch_reports(folder.path(), queue.clone());

        std::fs::write(reports.join("WATCHDOG-1.dmp"), b"report").unwrap();
        let seen =
            crate::testing::wait_for_event(&queue, crate::testing::EVENT_PATIENCE, |event| {
                matches!(event, Event::GraphicsReported).then_some(())
            });
        assert_eq!(seen, Some(()), "(queue): expected the new report");
        let created = newest_file(&reports);
        assert!(created.is_some(), "(folder with a report): expected its time");
        // Windows goes on writing it: that is no newer report.
        std::thread::sleep(Duration::from_millis(50));
        std::fs::write(reports.join("WATCHDOG-1.dmp"), b"the whole report").unwrap();
        assert_eq!(newest_file(&reports), created, "(report written further)");
    }

    #[test]
    fn a_held_device_that_holds_its_values_is_applied_and_is_reset_when_turned_off() {
        let mut fixture = Fixture::with_mark(
            vec![setting(&[("core-p7-voltage", 800)])],
            FakeApplyMark::left_behind(),
        );
        // The values of the run before the stop are still on the card.
        fixture.overwrite("core-p7-voltage", 800);
        assert!(
            fixture.tuning.first_look_pending(fixture.now),
            "(first status of a held start): expected to wait for a look | received: no wait"
        );
        fixture.pass(0);
        assert_eq!(fixture.kinds_of_jobs(), ["look"], "nothing is written while held");
        fixture.assert_state(&TuningState::Applied, "of a held device that holds its values");

        // Turned off, the card must not keep what this service adopted.
        fixture.turn_off(&[("core-p7-voltage", 800)]);
        fixture.pass(0);
        assert_eq!(
            fixture.kinds_of_jobs(),
            ["look", "look", "reset"],
            "(jobs after turning off): expected a reset to follow"
        );
        assert_eq!(fixture.current("core-p7-voltage"), 1050, "(core-p7-voltage on the card)");
    }

    #[test]
    fn new_settings_release_what_was_held_and_a_mark_without_settings_means_nothing() {
        let mut fixture = Fixture::with_mark(
            vec![setting(&[("core-p7-voltage", 800)])],
            FakeApplyMark::left_behind(),
        );
        fixture.tuning.set_settings(vec![setting(&[("core-p7-voltage", 1000)])], fixture.now);
        fixture.pass(0);
        assert_eq!(fixture.current("core-p7-voltage"), 1000, "(core-p7-voltage on the card)");

        let idle = Fixture::with_mark(Vec::new(), FakeApplyMark::left_behind());
        idle.assert_mark(false, "found at a start with no settings");
        let off = setting_off(&[("power-limit", -20)]);
        let switched_off = Fixture::with_mark(vec![off], FakeApplyMark::left_behind());
        switched_off.assert_mark(false, "found at a start with every setting off");
    }

    /// #295: a profile that couldn't be read gave the start the default's
    /// empty settings, and a mark with no setting left to hold back means
    /// nothing, so the mark of an abnormal stop was cleared.
    #[test]
    fn a_start_that_can_not_read_the_settings_keeps_the_mark_and_the_hold() {
        let mut fixture = Fixture::unread(FakeApplyMark::left_behind());
        fixture.assert_mark(true, "found at a start whose settings can't be read");
        assert!(
            fixture.tuning.settings_unread(),
            "(settings of a start that can't read the profile): expected them unknown"
        );

        fixture.tuning.logged_on(fixture.now);
        fixture.tuning.resumed(fixture.now);
        assert_eq!(fixture.tuning.next_wake(fixture.now), None, "nothing is scheduled by itself");
        fixture.tuning.stopping();
        fixture.assert_mark(true, "after a stop while the settings were unknown");

        let clear = Fixture::unread(FakeApplyMark::default());
        clear.assert_mark(false, "at a start whose settings can't be read, after an orderly stop");
    }

    #[test]
    fn settings_read_late_are_held_back_when_the_last_start_stopped_abnormally() {
        let mut fixture = Fixture::unread(FakeApplyMark::left_behind());
        fixture
            .tuning
            .set_settings_read_late(vec![setting(&[("core-p7-voltage", 800)])], fixture.now);
        assert!(
            !fixture.tuning.settings_unread(),
            "(settings after the late read): expected them known"
        );
        assert_eq!(fixture.tuning.next_wake(fixture.now), None, "nothing is applied by itself");

        assert!(
            fixture.tuning.first_look_pending(fixture.now),
            "(first look): expected pending | received: not pending"
        );
        fixture.pass(0);
        assert_eq!(
            fixture.kinds_of_jobs(),
            ["look"],
            "(jobs after settings read late over a mark): expected a look and no apply"
        );
        assert_eq!(fixture.current("core-p7-voltage"), 1050, "(value on the card)");
        fixture.assert_state(&TuningState::Held, "of a device whose settings were read late");
        fixture.assert_mark(true, "after settings read late over a mark");
        assert_eq!(
            fixture.told(),
            [line(HistoryKind::Contested, syspilot_proto::tuning::HELD_TEXT)],
            "(first look after the late read): expected the hold told"
        );

        // A wake or a sign-in keeps the hold, as at any held start.
        fixture.tuning.logged_on(fixture.now);
        fixture.tuning.resumed(fixture.now);
        assert_eq!(fixture.tuning.next_wake(fixture.now), None, "not at logon or wake either");

        // The user lifting it is a change: it sets the values.
        fixture.tuning.apply_again(fixture.now);
        fixture.pass(0);
        assert_eq!(fixture.current("core-p7-voltage"), 800, "(core-p7-voltage on the card)");
        fixture.assert_state(&TuningState::Applied, "after the user asked again");
    }

    /// A status asked for before the profile was read has the devices looked
    /// at already: the late read has them looked at again, as a saved change
    /// does, for the clients and for the line that tells the hold.
    #[test]
    fn a_late_read_over_a_mark_has_the_devices_looked_at_again_to_tell_the_hold() {
        let mut fixture = Fixture::unread(FakeApplyMark::left_behind());
        assert!(
            fixture.tuning.first_look_pending(fixture.now),
            "(first look): expected pending | received: not pending"
        );
        fixture.pass(0);
        assert_eq!(fixture.told(), [], "(look before the settings are known): expected no line");

        fixture
            .tuning
            .set_settings_read_late(vec![setting(&[("core-p7-voltage", 800)])], fixture.now);
        assert_eq!(fixture.tuning.next_wake(fixture.now), Some(Duration::ZERO), "a look is due");
        fixture.pass(0);
        assert_eq!(fixture.kinds_of_jobs(), ["look", "look"], "(jobs): expected no apply");
        assert_eq!(
            fixture.told(),
            [line(HistoryKind::Contested, syspilot_proto::tuning::HELD_TEXT)],
            "(look after the late read): expected the hold told"
        );
    }

    #[test]
    fn settings_read_late_are_set_as_a_start_would_when_the_last_stop_was_orderly() {
        let mut fixture = Fixture::unread(FakeApplyMark::default());
        assert_eq!(fixture.tuning.next_wake(fixture.now), None, "nothing is known to apply");

        fixture.tuning.set_settings_read_late(vec![setting(&[("power-limit", -20)])], fixture.now);
        assert_eq!(fixture.tuning.next_wake(fixture.now), Some(Duration::ZERO), "(next wake)");
        fixture.pass(0);
        assert_eq!(fixture.kinds_of_jobs(), ["look", "apply"], "(jobs started)");
        assert_eq!(fixture.current("power-limit"), -20, "(power-limit on the card)");
        fixture.assert_mark(true, "right after the apply");
        // A start's round, not the user's: the history says why the values
        // were set, which a saved change would not.
        assert_eq!(
            fixture.told(),
            [line(HistoryKind::Restored, "Set 1 value again after a restart")],
            "(values set after a late read): expected the line of a start"
        );
        // The look a minute after the apply ends the mark, as at a start.
        fixture.pass(45);
        fixture.pass(15);
        fixture.assert_mark(false, "60 s after the apply");
    }

    #[test]
    fn settings_read_late_with_nothing_in_effect_end_the_hold_and_clear_the_mark() {
        for (what, settings) in [
            ("no setting", Vec::new()),
            ("every setting off", vec![setting_off(&[("power-limit", -20)])]),
        ] {
            let mut fixture = Fixture::unread(FakeApplyMark::left_behind());
            fixture.tuning.set_settings_read_late(settings, fixture.now);
            fixture.assert_mark(false, &format!("after a late read of {what}"));
            assert!(!fixture.tuning.settings_unread(), "(settings after a late read of {what})");

            // The hold is gone with the mark: the user's next setting is set.
            fixture.tuning.set_settings(vec![setting(&[("power-limit", -20)])], fixture.now);
            fixture.pass(0);
            assert_eq!(
                fixture.current("power-limit"),
                -20,
                "(value after a late read of {what} and a saved setting)"
            );
        }
    }

    /// "Apply again" is a request to lift a hold for settings that are known.
    #[test]
    fn asking_again_while_the_settings_are_unknown_leaves_the_hold() {
        let mut fixture = Fixture::unread(FakeApplyMark::left_behind());
        fixture.tuning.apply_again(fixture.now);
        fixture.assert_mark(true, "after asking again while the settings are unknown");
        assert_eq!(fixture.tuning.next_wake(fixture.now), None, "no round begins");

        fixture
            .tuning
            .set_settings_read_late(vec![setting(&[("core-p7-voltage", 800)])], fixture.now);
        assert!(
            fixture.tuning.first_look_pending(fixture.now),
            "(first look): expected pending | received: not pending"
        );
        fixture.pass(0);
        assert_eq!(
            fixture.kinds_of_jobs(),
            ["look"],
            "(jobs after the late read): expected a look and no apply"
        );
        assert_eq!(fixture.current("core-p7-voltage"), 1050, "(value on the card)");
    }

    /// What was told is judged against the settings: with none known it would
    /// all be dropped from the file, and told again after the read.
    #[test]
    fn what_was_told_stays_in_the_file_until_the_settings_are_read() {
        let kept = kept_failure_entry(REFUSAL);
        let mut fixture = Fixture::unread(FakeApplyMark::holding_told_text(&kept));
        assert_eq!(
            fixture.kept_told_text(),
            kept,
            "(told lines while the settings can't be read): expected them left in the file"
        );

        fixture.tuning.set_settings_read_late(vec![setting(&[("power-limit", -20)])], fixture.now);
        fixture.refuse(REFUSAL);
        fixture.pass(0);
        assert_eq!(fixture.told(), [], "(same refusal after the late read): expected it known");
        assert_eq!(fixture.kept_told_text(), kept, "(told lines after the late read)");
    }

    #[test]
    fn asking_again_or_saving_keeps_the_mark_of_values_not_yet_survived() {
        let mut fixture = Fixture::new(vec![setting(&[("core-p7-voltage", 800)])]);
        fixture.pass(0);
        fixture.assert_mark(true, "right after the apply");
        // Ten seconds in, the user asks again and saves the same values:
        // nothing is applied, and the machine has still not survived them.
        fixture.pass(10);
        fixture.tuning.apply_again(fixture.now);
        fixture.pass(0);
        fixture.tuning.set_settings(vec![setting(&[("core-p7-voltage", 800)])], fixture.now);
        fixture.pass(0);
        assert_eq!(
            fixture.count_jobs("apply"),
            1,
            "(applies after a trigger and a save of the same values): expected only the first"
        );
        fixture.assert_mark(true, "10 s after an apply, with a trigger and a save since");
        fixture.pass(50);
        fixture.assert_mark(false, "60 s after the apply");
    }

    #[test]
    fn an_apply_whose_tuner_failed_keeps_the_mark_only_until_the_machine_is_seen_alive() {
        let mut fixture = fixture_with_an_apply_under_way(vec![setting(&[("power-limit", -20)])]);
        // The tuner hangs in the apply and is ended: what it wrote is unknown.
        let hung = "(tuner): expected its report within 15 s | received: nothing";
        fixture.tuning.finished(Err(hung.into()), fixture.now);
        fixture.assert_mark(true, "right after the apply that failed");
        assert_eq!(
            fixture.tuning.status().problem.as_deref(),
            Some(hung),
            "(status problem after the apply whose tuner failed)"
        );

        fixture.pass(60);
        fixture.assert_mark(false, "at a look 60 s after the apply that failed");
        assert_eq!(
            fixture.device().state,
            TuningState::Failed { reason: hung.into() },
            "(state of the card)"
        );
        fixture.pass(120);
        assert_eq!(
            fixture.count_jobs("apply"),
            1,
            "(applies after the one whose tuner failed): expected no second"
        );
    }

    #[test]
    fn a_look_that_fails_a_minute_after_an_apply_still_clears_the_mark() {
        let mut fixture = Fixture::new(vec![setting(&[("power-limit", -20)])]);
        fixture.pass(0);
        fixture.assert_mark(true, "right after the apply");
        // The service has run a minute with the values; that the look which
        // finds out cannot read the devices does not change it.
        fixture.tuner.state().failure =
            Some("(tuner): expected it started | received: not found".into());
        fixture.pass(60);
        assert_eq!(fixture.kinds_of_jobs(), ["look", "apply", "look"], "(jobs started)");
        assert_eq!(
            fixture.tuning.status().problem.as_deref(),
            Some("(tuner): expected it started | received: not found"),
            "(status problem after a look that failed)"
        );
        fixture.assert_mark(false, "after a look that failed 60 s after the apply");
        // No look is made up for the failed one, or a tuner that cannot be
        // started would be tried over and over. Only the round's last is left.
        assert_eq!(
            fixture.tuning.next_wake(fixture.now),
            Some(Duration::from_secs(120)),
            "(next wake)"
        );
    }

    #[test]
    fn an_apply_that_ends_a_minute_after_the_last_one_leaves_the_mark() {
        let mut fixture = Fixture::new(vec![setting(&[("power-limit", -20)])]);
        fixture.pass(0);
        fixture.overwrite("power-limit", 5);
        // The look at 45 s finds another tool's value and starts a second
        // apply. It ends at 70 s, over a minute after the first, and what it
        // wrote is as yet unsurvived: only a look ends the wait.
        fixture.now += Duration::from_secs(45);
        fixture.tuning.run_due(fixture.now);
        fixture.end_running_job();
        assert_eq!(fixture.kinds_of_jobs(), ["look", "apply", "look", "apply"], "(jobs started)");
        fixture.now += Duration::from_secs(25);
        fixture.end_running_job();
        fixture.assert_mark(true, "when an apply ends 70 s after the one before it");
    }

    #[test]
    fn a_look_that_ends_the_wait_and_applies_again_leaves_the_mark_of_that_apply() {
        let mut fixture = Fixture::new(vec![setting(&[("power-limit", -20)])]);
        fixture.pass(0);
        // Another tool's value is found by the look 60 s on: the first
        // apply is survived, and the second has yet to be.
        fixture.overwrite("power-limit", 5);
        fixture.pass(60);
        assert_eq!(fixture.kinds_of_jobs(), ["look", "apply", "look", "apply"], "(jobs started)");
        fixture.assert_mark(true, "after the apply a look 60 s on decided");
    }

    #[test]
    fn an_orderly_stop_takes_the_mark_away() {
        let mut fixture = Fixture::new(vec![setting(&[("power-limit", -20)])]);
        fixture.pass(0);
        fixture.assert_mark(true, "right after the apply");
        fixture.tuning.stopping();
        fixture.assert_mark(false, "after an orderly stop");
    }

    #[test]
    fn turning_a_setting_off_puts_the_defaults_back_once() {
        let mut fixture = Fixture::new(vec![setting(&[("power-limit", -20)])]);
        fixture.pass(0);
        fixture.turn_off(&[("power-limit", -20)]);
        fixture.pass(0);
        assert_eq!(fixture.kinds_of_jobs(), ["look", "apply", "look", "reset"], "(jobs started)");
        assert_eq!(fixture.current("power-limit"), 0, "(power-limit on the card)");
        let device = fixture.device();
        assert_eq!(
            (device.enabled, &device.state),
            (false, &TuningState::Unmanaged),
            "(device whose setting was turned off): expected it off and unmanaged"
        );
        assert_eq!(device.controls[0].wanted, Some(-20), "the values are kept for later");

        // Later looks leave the device to its driver.
        fixture.overwrite("power-limit", 9);
        fixture.pass(45);
        fixture.pass(180);
        assert_eq!(fixture.current("power-limit"), 9, "(power-limit on the card)");
        assert_eq!(
            fixture.count_jobs("reset"),
            1,
            "(resets after the setting was turned off): expected the one"
        );
    }

    #[test]
    fn a_device_that_kept_its_values_through_a_service_restart_is_reset_when_turned_off() {
        // The driver still holds what the service applied before it restarted.
        let mut fixture = Fixture::new(vec![setting(&[("power-limit", -20)])]);
        fixture.overwrite("power-limit", -20);
        fixture.pass(0);
        assert_eq!(fixture.kinds_of_jobs(), ["look"], "nothing to apply: the values are there");

        fixture.turn_off(&[("power-limit", -20)]);
        fixture.pass(0);
        assert_eq!(fixture.kinds_of_jobs(), ["look", "look", "reset"], "(jobs started)");
        assert_eq!(
            fixture.current("power-limit"),
            0,
            "(power-limit after turning off): expected the default 0 | received: the setting kept"
        );
    }

    #[test]
    fn an_apply_whose_tuner_failed_is_still_put_back_when_turned_off() {
        let mut fixture = fixture_with_an_apply_under_way(vec![setting(&[("power-limit", -20)])]);
        // The tuner wrote the value and then hung.
        fixture.overwrite("power-limit", -20);
        fixture.tuning.finished(Err("(tuner): hung".into()), fixture.now);

        fixture.turn_off(&[("power-limit", -20)]);
        fixture.pass(0);
        assert_eq!(fixture.current("power-limit"), 0, "(after turning off): expected the default");
    }

    /// Plays a look and leaves the apply it leads to under way, unanswered.
    fn fixture_with_an_apply_under_way(settings: Vec<TuningSetting>) -> Fixture {
        let mut fixture = Fixture::new(settings);
        fixture.tuning.run_due(fixture.now);
        fixture.end_running_job();
        assert_eq!(fixture.kinds_of_jobs(), ["look", "apply"], "the apply is under way");
        fixture
    }

    #[test]
    fn a_tuner_failure_from_before_a_trigger_does_not_block_the_round_it_started() {
        let mut fixture = fixture_with_an_apply_under_way(vec![setting(&[("power-limit", -20)])]);
        // The user asks again while the apply runs, and then the tuner hangs
        // and is ended. That failure belongs to the round before the trigger.
        fixture.tuning.apply_again(fixture.now);
        fixture.tuning.finished(Err("(tuner): hung".into()), fixture.now);
        fixture.assert_state(&TuningState::Different, "after the failure of an earlier round");
        // What the failed apply wrote is unknown all the same.
        fixture.assert_managed("after the failure of an earlier round");
        fixture.assert_mark(true, "after the failure of an earlier round");

        fixture.pass(0);
        assert_eq!(fixture.kinds_of_jobs(), ["look", "apply", "look", "apply"], "(jobs started)");
        assert_eq!(fixture.current("power-limit"), -20, "(power-limit on the card)");
        fixture.assert_state(&TuningState::Applied, "after the new round");
    }

    #[test]
    fn a_device_problem_from_before_a_trigger_does_not_block_the_round_it_started() {
        // 90 is outside -75..=75: applying it ends in a problem on the device.
        let mut fixture = fixture_with_an_apply_under_way(vec![setting(&[("power-limit", 90)])]);
        // The user saves a value that fits while that apply runs.
        fixture.tuning.set_settings(vec![setting(&[("power-limit", -20)])], fixture.now);
        fixture.end_running_job();
        fixture.assert_state(&TuningState::Different, "after the problem of an earlier round");
        fixture.assert_managed("after the problem of an earlier round");
        fixture.assert_mark(true, "after the problem of an earlier round");

        fixture.pass(0);
        assert_eq!(fixture.current("power-limit"), -20, "(power-limit on the card)");
        fixture.assert_state(&TuningState::Applied, "after the new round");
    }

    #[test]
    fn a_device_whose_apply_failed_part_way_is_put_back_when_turned_off() {
        let mut fixture = Fixture::new(vec![setting(&[("power-limit", -20)])]);
        let reason = "(driver): expected ADL_OK (0) | received: -1";
        fixture.refuse(reason);
        fixture.pass(0);
        fixture.assert_state(&TuningState::Failed { reason: reason.into() }, "after the apply");
        // The card took the power limit before a later write failed, as a
        // Radeon's separate writes can leave it.
        fixture.overwrite("power-limit", -20);
        fixture.tuner.state().backend.failing.clear();

        fixture.turn_off(&[("power-limit", -20)]);
        fixture.pass(0);
        assert_eq!(
            fixture.kinds_of_jobs(),
            ["look", "apply", "look", "reset"],
            "(jobs after turning off): expected a reset to follow the failed apply"
        );
        assert_eq!(fixture.current("power-limit"), 0, "(power-limit on the card)");
    }

    /// A card that holds -20 and whose setting was just turned off: the round
    /// has looks at 0, 45 and 180 s, each of which resets the card. Returns
    /// the fixture and the instant the setting was turned off.
    fn fixture_with_a_setting_just_turned_off() -> (Fixture, Instant) {
        let mut fixture = Fixture::new(vec![setting(&[("power-limit", -20)])]);
        fixture.overwrite("power-limit", -20);
        fixture.pass(0);
        fixture.assert_managed("after the look that found the values in place");
        fixture.turn_off(&[("power-limit", -20)]);
        let start = fixture.now;
        (fixture, start)
    }

    #[track_caller]
    fn assert_wake(fixture: &Fixture, expected: Option<u64>, when: &str) {
        let received = fixture.tuning.next_wake(fixture.now).map(|wait| wait.as_secs());
        assert!(
            received == expected,
            "(next wake {when}): expected {expected:?} s | received: {received:?} s"
        );
    }

    #[test]
    fn a_reset_the_card_refuses_at_every_look_of_the_round_is_looked_at_again_and_then_given_up() {
        let (mut fixture, start) = fixture_with_a_setting_just_turned_off();
        let reason = "(driver): expected ADL_OK (0) | received: -1";
        fixture.refuse(reason);

        // The round's own looks (0, 45 and 180 s) and the retries a failure
        // schedules (60 s after the first, 120 after the second, 240 after
        // the third), until the retries are used up.
        fixture.pass_to(start, 0);
        assert_wake(&fixture, Some(45), "after the reset at 0 s");
        fixture.pass_to(start, 45);
        fixture.pass_to(start, 60);
        fixture.pass_to(start, 165);
        fixture.pass_to(start, 180);
        assert_eq!(fixture.count_jobs("reset"), 5, "(resets by the last look of the round)");
        assert_wake(&fixture, Some(120), "after the last look of the round");
        fixture.assert_managed("after resets that failed");

        fixture.pass_to(start, 300);
        assert_eq!(fixture.count_jobs("reset"), 6, "(resets with the retries used up)");
        assert_wake(&fixture, None, "after the retries are used up");
        fixture.pass_to(start, 3600);
        assert_eq!(fixture.count_jobs("reset"), 6, "(resets an hour later): expected none more");

        // The same refusal at each try is one line, in the words of a reset.
        assert_eq!(
            fixture.told(),
            [line(HistoryKind::Failed, &format!("The defaults couldn't be put back: {reason}"))],
            "(history after the same refusal at every try): expected one line, in the words of a reset"
        );

        // A trigger gives the device its tries again.
        fixture.tuning.apply_again(fixture.now);
        fixture.pass(0);
        assert_eq!(fixture.count_jobs("reset"), 7, "(resets after Apply again)");
        assert_wake(&fixture, Some(45), "after Apply again");
    }

    #[test]
    fn a_reset_that_works_on_a_retry_ends_the_retries() {
        let (mut fixture, start) = fixture_with_a_setting_just_turned_off();
        fixture.refuse("(driver): expected ADL_OK (0) | received: -1");
        fixture.pass_to(start, 0);
        fixture.pass_to(start, 45);
        assert_eq!(fixture.count_jobs("reset"), 2, "(resets while the card refuses)");

        fixture.tuner.state().backend.failing.clear();
        fixture.pass_to(start, 60);
        assert_eq!(fixture.count_jobs("reset"), 3, "(resets by the retry)");
        assert_eq!(fixture.current("power-limit"), 0, "(power-limit): expected the default back");
        assert!(
            fixture.tuning.managed.is_empty(),
            "(managed devices after the reset worked): expected none | received: {:?}",
            fixture.tuning.managed
        );

        // The looks already scheduled find nothing to reset, and no retry
        // follows them.
        fixture.pass_to(start, 3600);
        assert_eq!(fixture.count_jobs("reset"), 3, "(resets an hour later): expected none more");
        assert_wake(&fixture, None, "after the reset worked");
    }

    #[test]
    fn a_reset_the_tuner_fails_at_every_look_of_the_round_is_looked_at_again_and_told() {
        let (mut fixture, start) = fixture_with_a_setting_just_turned_off();
        let reason = "(tuner): expected a report within 15 s | received: none";
        // Runs the look that is due and fails the reset it decides on, as a
        // tuner that hangs does.
        let fail_the_reset = |fixture: &mut Fixture, seconds: u64| {
            fixture.now = start + Duration::from_secs(seconds);
            fixture.tuning.run_due(fixture.now);
            fixture.end_running_job();
            fixture.assert_last_job("reset", "after the look");
            fixture.tuner.state().failure = Some(reason.to_owned());
            fixture.end_running_job();
        };
        for seconds in [0, 45, 60, 165, 180] {
            fail_the_reset(&mut fixture, seconds);
        }
        assert_wake(&fixture, Some(120), "after the last look of the round");
        fixture.assert_managed("after resets whose tuner failed");
        assert_eq!(
            fixture.tuning.status().problem.as_deref(),
            Some(reason),
            "(status problem after resets whose tuner failed)"
        );

        fail_the_reset(&mut fixture, 300);
        assert_wake(&fixture, None, "after the retries are used up");
        assert_eq!(
            fixture.told(),
            [line(HistoryKind::Failed, &format!("The defaults couldn't be put back: {reason}"))],
            "(history after the same tuner failure at every try): expected one line, in the words of a reset"
        );

        // The tuner is back: the next trigger resets the card.
        fixture.tuning.apply_again(fixture.now);
        fixture.pass(0);
        assert_eq!(fixture.current("power-limit"), 0, "(power-limit after Apply again)");
    }

    #[test]
    fn a_failed_apply_schedules_its_survival_look_and_no_reset_retry() {
        let mut fixture = Fixture::new(vec![setting(&[("power-limit", -20)])]);
        let start = fixture.now;
        fixture.refuse("(driver): expected ADL_OK (0) | received: -1");
        fixture.pass_to(start, 0);
        assert_eq!(fixture.tuning.reset_retries, 0, "(reset retries after a failed apply)");
    }

    #[test]
    fn an_apply_decided_after_a_trigger_belongs_to_the_round_of_that_trigger() {
        let mut fixture = Fixture::new(vec![setting(&[("power-limit", -20)])]);
        fixture.tuning.run_due(fixture.now);
        // The look is under way when the user asks again; its end decides
        // the apply, and that apply is the new round's.
        fixture.tuning.apply_again(fixture.now);
        fixture.end_running_job();
        assert_eq!(fixture.kinds_of_jobs(), ["look", "apply"], "the apply is under way");
        fixture.tuning.finished(Err("(tuner): hung".into()), fixture.now);
        let failed = TuningState::Failed { reason: "(tuner): hung".into() };
        fixture.assert_state(&failed, "after the failure of the round's own apply");
    }

    /// How many times [`ProcessTreeJob::descendants`] asks Windows for a
    /// listing before it gives up.
    const MAX_JOB_QUERIES: u32 = 5;

    /// A job that ends every process in it when the test drops it, so that
    /// what a test starts does not outlive the test.
    struct ProcessTreeJob {
        job: KillOnCloseJob,
        /// The process [`Self::assign`] put in; the others are its
        /// descendants.
        assigned: std::cell::Cell<Option<u32>>,
    }

    impl ProcessTreeJob {
        fn new() -> io::Result<Self> {
            Ok(Self { job: KillOnCloseJob::new()?, assigned: std::cell::Cell::new(None) })
        }

        /// Puts `child` in the job; the processes it starts from then on
        /// are in it too.
        fn assign(&self, child: &Child) -> io::Result<()> {
            self.job.hold(child)?;
            self.assigned.set(Some(child.id()));
            Ok(())
        }

        /// The ids of the processes in the job that [`Self::assign`] did
        /// not put there: those the assigned one started.
        fn descendants(&self) -> Vec<u32> {
            self.descendants_with_room_for(16)
        }

        /// [`Self::descendants`], asking Windows with room for `room` ids.
        fn descendants_with_room_for(&self, room: usize) -> Vec<u32> {
            self.descendants_and_queries(room).0
        }

        /// The listing of [`Self::descendants`] and how many times Windows
        /// was asked for it. A job that holds more than `room` ids answers
        /// ERROR_MORE_DATA with the number of processes it holds, and the
        /// next ask has room for that many and some more, for processes that
        /// start meanwhile. It fails after [`MAX_JOB_QUERIES`] asks, which a
        /// job that grows faster than the test reads it would need.
        fn descendants_and_queries(&self, mut room: usize) -> (Vec<u32>, u32) {
            use windows_sys::Win32::Foundation::ERROR_MORE_DATA;
            use windows_sys::Win32::System::JobObjects::{
                JobObjectBasicProcessIdList, QueryInformationJobObject,
            };
            /// Ids asked for beyond the count Windows reported.
            const SLACK: usize = 8;
            for query in 1..=MAX_JOB_QUERIES {
                // `JOBOBJECT_BASIC_PROCESS_ID_LIST` with room for `room` ids:
                // two `u32` counts (one slot here, as a pointer is 8 bytes
                // wide) and then the ids, in pointer-sized slots.
                let mut list = vec![0usize; 1 + room];
                // SAFETY: `list` is aligned for the information class, has the
                // layout of it with `room` ids, outlives the call, and the size
                // passed is its size.
                let queried = unsafe {
                    QueryInformationJobObject(
                        self.job.raw(),
                        JobObjectBasicProcessIdList,
                        list.as_mut_ptr().cast(),
                        (list.len() * size_of::<usize>()) as u32,
                        std::ptr::null_mut(),
                    )
                };
                if queried == 0 {
                    let error = io::Error::last_os_error();
                    assert_eq!(
                        error.raw_os_error(),
                        Some(ERROR_MORE_DATA as i32),
                        "(job): expected its process ids or ERROR_MORE_DATA | received: {error}"
                    );
                    // The first count, the low half of the first slot: how
                    // many processes the job holds.
                    room = (list[0] & 0xFFFF_FFFF) + SLACK;
                    continue;
                }
                // The second count, the high half of the first slot.
                let listed = list[0] >> 32;
                // Process ids are 32-bit; the list holds them in pointer-sized slots.
                let ids = list[1..].iter().take(listed).filter_map(|&id| u32::try_from(id).ok());
                let ids = ids.filter(|&id| Some(id) != self.assigned.get()).collect();
                return (ids, query);
            }
            panic!(
                "(job): expected its process ids within {MAX_JOB_QUERIES} queries | received: \
                 ERROR_MORE_DATA each time, the last with room for {room}"
            );
        }

        /// Whether a process the assigned one started runs `image` (a file
        /// name such as `PING.EXE`, in any case). By name, because the
        /// console host Windows starts for `cmd` joins the job too, and
        /// before `ping` does.
        fn runs(&self, image: &str) -> bool {
            self.descendants()
                .into_iter()
                .filter_map(image_name)
                .any(|name| name.eq_ignore_ascii_case(image))
        }
    }

    /// The file name of the executable process `pid` runs, or `None` once it
    /// has ended or cannot be opened.
    fn image_name(pid: u32) -> Option<String> {
        use syspilot_proto::win::OwnedHandle;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
            QueryFullProcessImageNameW,
        };
        // SAFETY: no pointers are passed.
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        // SAFETY: `OpenProcess` returned `process` to this caller alone, or null
        // on failure, which `new` refuses.
        let process = unsafe { OwnedHandle::new(process) }.ok()?;
        let mut path = [0u16; 1024];
        let mut length = path.len() as u32;
        // SAFETY: `process` was opened with the right the call needs; `path`
        // has room for `length` UTF-16 units, and the call writes back how
        // many it used.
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
        let path = String::from_utf16_lossy(path.get(..length as usize)?);
        path.rsplit('\\').next().map(str::to_owned)
    }

    /// Resumes every thread of the process `pid`, which was started
    /// suspended: std does not hand out the primary thread's handle, so the
    /// threads are found in a snapshot of the system's threads.
    fn resume_threads_of(pid: u32) -> io::Result<()> {
        use syspilot_proto::win::OwnedHandle;
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
        };
        use windows_sys::Win32::System::Threading::{
            OpenThread, ResumeThread, THREAD_SUSPEND_RESUME,
        };
        // SAFETY: a thread snapshot takes no process id and has no
        // preconditions.
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        // SAFETY: `CreateToolhelp32Snapshot` returned `snapshot` to this caller
        // alone, or `INVALID_HANDLE_VALUE` on failure, which `new` refuses.
        let snapshot = unsafe { OwnedHandle::new(snapshot) }?;
        let mut entry =
            THREADENTRY32 { dwSize: size_of::<THREADENTRY32>() as u32, ..Default::default() };
        let mut resumed = 0;
        // SAFETY: `snapshot` is a valid snapshot handle and `entry` a live
        // THREADENTRY32 whose `dwSize` is set, as the call requires.
        let mut more = unsafe { Thread32First(snapshot.raw(), &mut entry) } != 0;
        while more {
            if entry.th32OwnerProcessID == pid {
                // SAFETY: no pointers are passed.
                let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
                // SAFETY: `OpenThread` returned `thread` to this caller alone, or
                // null on failure, which `new` refuses.
                let thread = unsafe { OwnedHandle::new(thread) }?;
                // SAFETY: `thread` is a valid handle opened with
                // THREAD_SUSPEND_RESUME, the right ResumeThread needs.
                if unsafe { ResumeThread(thread.raw()) } == u32::MAX {
                    return Err(io::Error::last_os_error());
                }
                resumed += 1;
            }
            // SAFETY: as for `Thread32First`.
            more = unsafe { Thread32Next(snapshot.raw(), &mut entry) } != 0;
        }
        if resumed == 0 {
            return Err(io::Error::other(format!(
                "(suspended child): expected a thread of process {pid} to resume | received: none"
            )));
        }
        Ok(())
    }

    /// A child that neither reads its input nor reports, as a tuner stuck in
    /// a driver call. `cmd` starts `ping` and ends with the kill, but `ping`
    /// lives on with the pipes it inherited, so anything that waits for the
    /// pipes to close waits as long as `ping` runs: about seven seconds.
    ///
    /// Both go into `job`, which ends `ping` when the test is done. `cmd`
    /// starts suspended and runs only once it is in the job, so `ping`, which
    /// it starts, is in the job too.
    ///
    /// Returns once `ping` runs, so that the tuner's timeout, which starts
    /// then, cannot end `cmd` before `ping` exists on a slow machine.
    fn spawn_stuck_child(job: &ProcessTreeJob) -> io::Result<Spawned> {
        spawn_cmd_running_ping(job, &["/c", "ping", "-n", "8", "127.0.0.1", ">nul"])
    }

    /// A child that ends at once and leaves a program behind that holds its
    /// pipes: `cmd` starts `ping` without waiting for it.
    fn spawn_child_that_leaves_its_pipes_held(job: &ProcessTreeJob) -> io::Result<Spawned> {
        spawn_cmd_running_ping(
            job,
            &["/c", "start", "", "/b", "ping", "-n", "8", "127.0.0.1", ">nul"],
        )
    }

    /// Starts `cmd` with `arguments` in `job` and returns once the `ping`
    /// they start runs.
    fn spawn_cmd_running_ping(job: &ProcessTreeJob, arguments: &[&str]) -> io::Result<Spawned> {
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};
        use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, CREATE_SUSPENDED};
        let mut process = Command::new("cmd")
            .args(arguments)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED)
            .spawn()?;
        if let Err(error) = job.assign(&process).and_then(|()| resume_threads_of(process.id())) {
            let _ = process.kill();
            return Err(error);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while !job.runs("PING.EXE") {
            if Instant::now() >= deadline {
                let _ = process.kill();
                let running: Vec<String> =
                    job.descendants().into_iter().filter_map(image_name).collect();
                return Err(io::Error::other(format!(
                    "(stuck child): expected cmd to start PING.EXE in the job within 5 s | received: {running:?}"
                )));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let streams = process.stdin.take().zip(process.stdout.take());
        streams
            .map(|(input, output)| (process, input, output))
            .ok_or_else(|| io::Error::other("the child has no standard streams"))
    }

    /// A job with more processes than the first buffer holds is still listed
    /// whole: Windows answers ERROR_MORE_DATA and the list is asked for again
    /// with more room, instead of the test failing for a reason of its own.
    #[test]
    fn the_job_is_listed_whole_when_it_holds_more_than_the_first_buffer() {
        let tree = ProcessTreeJob::new().unwrap();
        let _child = spawn_stuck_child(&tree).unwrap();
        // Room for one id is short of the assigned process plus `ping`, so
        // the first ask fails with ERROR_MORE_DATA. Processes may join or
        // leave the job between asks (the console host joins before
        // `ping`), so two listings are not compared: what matters is that
        // the retry happened and the process that was started is in it.
        let (ids, queries) = tree.descendants_and_queries(1);
        let images: Vec<String> = ids.iter().copied().filter_map(image_name).collect();
        assert!(
            queries >= 2,
            "(queries for a listing from room for one id): expected the retry after ERROR_MORE_DATA | received: {queries}"
        );
        assert!(
            images.iter().any(|name| name.eq_ignore_ascii_case("PING.EXE")),
            "(descendants listed from room for one id): expected PING.EXE | received: {images:?}"
        );
    }

    /// The time, in milliseconds, a tuner that never reports gets in the
    /// tests below. It starts when the stand-in child runs, and the only
    /// thing it waits for is itself, so it is as short as can be felt.
    const STUCK_TUNER_LIMIT_MS: u32 = 100;

    /// The wait for a tuner ended at its timeout, short so that a test of a
    /// tuner that stays doesn't wait out the service's [`KILLED_TUNER_GRACE`].
    const SHORT_KILLED_GRACE: Duration = Duration::from_millis(100);

    #[test]
    fn a_tuner_that_never_reports_is_given_up_on_at_the_timeout_without_waiting_for_it_and_kept_for_the_next_job()
     {
        // The second job is larger than a pipe's buffer, so that its write is
        // still under way when the timeout ends the tuner.
        let large = TuneJob {
            apply: (0..2000)
                .map(|n| TuningSetting {
                    device: format!("gpu.fake-{n}.{}", "x".repeat(40)),
                    enabled: true,
                    values: BTreeMap::new(),
                })
                .collect(),
            reset: Vec::new(),
        };
        for job in [TuneJob::default(), large] {
            let tree = ProcessTreeJob::new().unwrap();
            // From when the child runs: waiting for `ping` is not the tuner's time.
            let started = std::cell::Cell::new(Instant::now());
            let spawn = || {
                let spawned = spawn_stuck_child(&tree);
                started.set(Instant::now());
                spawned
            };
            let killed = LastKilled::default();
            let outcome = run_tuner(
                job,
                spawn,
                STUCK_TUNER_LIMIT_MS,
                PIPE_GRACE,
                SHORT_KILLED_GRACE,
                &killed,
            );
            let took = started.get().elapsed();
            // `ping` outlived the kill with the pipes, or the test would not
            // show that nothing waits for them. Looked for by name: `cmd`
            // may still be listed while its kill takes effect, and its
            // console host is in the job too.
            assert!(
                tree.runs("PING.EXE"),
                "(processes cmd started, in the tuner's job): expected PING.EXE still running | received: {:?}",
                tree.descendants().into_iter().filter_map(image_name).collect::<Vec<_>>()
            );
            assert_eq!(
                outcome,
                Err("(tuner): expected its report within 0.1 s | received: nothing".to_owned()),
                "(outcome for a tuner that never reports)"
            );
            assert!(
                took < Duration::from_secs(3),
                "(time to give up on a tuner): expected about {STUCK_TUNER_LIMIT_MS} ms | received: {took:?}"
            );
            // The tuner ended at its timeout is kept for the next job to look
            // at. The outcome above is the timeout's own message: a failed
            // spawn is also an `Err`, and would leave nothing in `killed`.
            let kept = killed.0.lock().unwrap_or_else(PoisonError::into_inner).is_some();
            assert!(
                kept,
                "(last killed tuner): expected the one ended at its timeout | received: none"
            );
            // The kill takes at once here, so the next job is let through.
            assert_eq!(
                settle_last_tuner(&killed, Duration::from_secs(10)),
                Ok(()),
                "(next job after the tuner ended at its timeout): expected it let through"
            );
        }
    }

    /// A tuner that ended without a report while a program it had started
    /// still held its pipes was waited for until that program ended, with
    /// the event loop never told and every later job blocked behind it.
    #[test]
    fn a_tuner_that_ended_is_not_waited_for_while_something_holds_its_pipes() {
        let tree = ProcessTreeJob::new().unwrap();
        let started = std::cell::Cell::new(Instant::now());
        let spawn = || {
            let spawned = spawn_child_that_leaves_its_pipes_held(&tree);
            started.set(Instant::now());
            spawned
        };
        let killed = LastKilled::default();
        let outcome = run_tuner(
            TuneJob::default(),
            spawn,
            5000,
            Duration::from_millis(200),
            SHORT_KILLED_GRACE,
            &killed,
        );
        let took = started.get().elapsed();
        assert!(
            tree.runs("PING.EXE"),
            "(program the child started): expected PING.EXE still running, with the pipes | received: {:?}",
            tree.descendants().into_iter().filter_map(image_name).collect::<Vec<_>>()
        );
        assert_eq!(
            outcome,
            Err("(tuner): expected its report | received: nothing".to_owned()),
            "(outcome for a tuner that ended without a report)"
        );
        assert!(
            took < Duration::from_secs(3),
            "(time to give up on the pipes): expected about 0.2 s after the child ended | received: {took:?}"
        );
    }

    /// A child that stays until it is ended, as a tuner stuck in a kernel
    /// call does when the kill doesn't take: `sort` waits for its input to
    /// end, and the returned handle keeps it open.
    fn spawn_child_that_stays() -> (Child, ChildStdin) {
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        let mut process = Command::new("sort")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .unwrap_or_else(|error| panic!("(sort): expected it to start | received: {error}"));
        let input = process.stdin.take().unwrap_or_else(|| {
            panic!("(sort): expected its standard input | received: none");
        });
        (process, input)
    }

    /// `killed` holding `process`, as a timeout leaves it.
    fn killed_holding(process: Child) -> LastKilled {
        LastKilled(Mutex::new(Some(process)))
    }

    /// A spawn that counts its calls and starts nothing.
    fn counting_spawn(calls: &std::cell::Cell<u32>) -> impl FnOnce() -> io::Result<Spawned> + '_ {
        move || {
            calls.set(calls.get() + 1);
            Err(io::Error::other("no tuner in this test"))
        }
    }

    /// Regression: a tuner ended at its timeout was forgotten at once, and the
    /// next job started another while the first, stuck in a driver call, still
    /// held a context on the card.
    #[test]
    fn a_job_starts_no_tuner_while_the_one_ended_at_its_timeout_still_runs() {
        let (stuck, _held_input) = spawn_child_that_stays();
        let killed = killed_holding(stuck);
        let calls = std::cell::Cell::new(0);
        let outcome = run_tuner(
            TuneJob::default(),
            counting_spawn(&calls),
            JOB_TIMEOUT_MS,
            PIPE_GRACE,
            SHORT_KILLED_GRACE,
            &killed,
        );
        let still_there = killed.0.lock().unwrap_or_else(PoisonError::into_inner).take();
        let Some(mut still_there) = still_there else {
            panic!("(last killed tuner): expected it kept while it runs | received: forgotten");
        };
        let _ = still_there.kill();
        let _ = still_there.wait();
        assert_eq!(
            calls.get(),
            0,
            "(tuners started over a running one): expected none | received: {}",
            calls.get()
        );
        let refusal = outcome.expect_err("(job over a running tuner): expected it refused");
        assert_eq!(
            refusal,
            "(tuner): expected the last tuner ended before another starts | received: it is still running 0.1 s after it was told to end",
            "(refusal): expected the last tuner named"
        );
    }

    #[test]
    fn a_job_starts_once_the_tuner_ended_at_its_timeout_is_gone() {
        let (mut stuck, _held_input) = spawn_child_that_stays();
        let _ = stuck.kill();
        let killed = killed_holding(stuck);
        let calls = std::cell::Cell::new(0);
        let outcome = run_tuner(
            TuneJob::default(),
            counting_spawn(&calls),
            JOB_TIMEOUT_MS,
            PIPE_GRACE,
            SHORT_KILLED_GRACE,
            &killed,
        );
        assert_eq!(calls.get(), 1, "(tuners started after the last one ended): expected one");
        assert_eq!(
            outcome,
            Err("(tuner): expected it started | received: no tuner in this test".to_owned()),
            "(outcome): expected the spawn's own failure, not a refusal"
        );
        let kept = killed.0.lock().unwrap_or_else(PoisonError::into_inner).is_some();
        assert!(!kept, "(last killed tuner): expected it forgotten once it ended");
    }

    #[test]
    fn with_no_tuner_ended_at_a_timeout_a_job_waits_for_nothing() {
        assert_eq!(
            settle_last_tuner(&LastKilled::default(), Duration::ZERO),
            Ok(()),
            "(job with no tuner ended at a timeout): expected it let through"
        );
    }

    #[test]
    fn the_timeout_the_service_runs_with_is_named_in_whole_seconds() {
        assert_eq!(
            timeout_message(JOB_TIMEOUT_MS),
            "(tuner): expected its report within 15 s | received: nothing",
            "(timeout message of the service's limit): expected whole seconds"
        );
    }

    #[test]
    fn a_contested_device_does_not_stop_another_from_being_kept() {
        const OTHER: &str = "gpu.amd-67df.bus-4";
        let mut fixture = Fixture::new(Vec::new());
        fixture.tuner.state().backend.devices.push(TunedDevice { key: OTHER.into(), ..card() });
        let other = TuningSetting { device: OTHER.into(), ..setting(&[("power-limit", 10)]) };
        fixture.tuning.set_settings(vec![setting(&[("power-limit", -20)]), other], fixture.now);
        fixture.pass(0);
        // Another tool fights over the first card only.
        for _ in 0..4 {
            fixture.overwrite("power-limit", 5);
            fixture.pass(60);
        }
        assert_eq!(fixture.device().state, TuningState::Contested, "(state of the card)");

        // The second card loses its value too, and a client's look finds it.
        fixture.tuner.state().backend.devices[1].controls[0].current = 0;
        fixture.now += Duration::from_secs(60);
        fixture.tuning.refresh_if_stale(fixture.now);
        fixture.pass(0);
        let status = fixture.tuning.status();
        let second =
            status.devices.iter().find(|device| device.key == OTHER).unwrap_or_else(|| {
                panic!("(tuning status): expected the device {OTHER} | received: none")
            });
        assert_eq!(
            (second.controls[0].current, &second.state),
            (10, &TuningState::Applied),
            "(second card): expected its setting kept | received: given up with the first"
        );
    }

    #[test]
    fn a_stop_while_an_apply_runs_keeps_the_mark() {
        let mut fixture = fixture_with_an_apply_under_way(vec![setting(&[("power-limit", -20)])]);
        fixture.tuning.stopping();
        fixture.assert_mark(true, "after a stop during an apply");
    }

    #[test]
    fn the_first_device_problem_of_a_report_is_the_outcome() {
        assert_eq!(
            first_problem(TuneReport::default()),
            Ok(()),
            "(report with no device): expected no problem"
        );
        let broken = TunedDevice { problem: Some("the driver refused".into()), ..card() };
        let report = TuneReport { devices: vec![card(), broken], problem: None };
        assert_eq!(
            first_problem(report.clone()),
            Err("Radeon RX 550 Series: the driver refused".into()),
            "(report with a device problem): expected the first one, named by its card"
        );
        let unlisted = TuneReport { problem: Some("(adapters): expected a list".into()), ..report };
        assert_eq!(
            first_problem(unlisted),
            Err("(adapters): expected a list".into()),
            "(report with a problem of its own): expected that problem"
        );
    }

    #[test]
    fn devices_that_could_not_be_listed_are_failed_not_missing() {
        const UNLISTED: &str = "(ADL2_Adapter_AdapterInfo_Get): expected ADL_OK (0) | received: -1";
        let mut fixture = Fixture::new(vec![setting(&[("power-limit", -20)])]);
        fixture.tuner.state().backend.unlisted = Some(UNLISTED.into());
        fixture.pass(0);
        let status = fixture.tuning.status();
        assert_eq!(status.problem.as_deref(), Some(UNLISTED), "(status problem)");
        let states: Vec<_> = status.devices.iter().map(|device| &device.state).collect();
        assert_eq!(
            states,
            [&TuningState::Failed { reason: UNLISTED.into() }],
            "(device states): expected the setting's device failed, not missing | received: {states:?}"
        );
        let jobs = fixture.kinds_of_jobs();
        assert_eq!(jobs, ["look"], "(jobs): expected no apply to a device nobody listed");

        // Listed again: the setting is applied.
        fixture.tuner.state().backend.unlisted = None;
        fixture.tuning.apply_again(fixture.now);
        fixture.pass(0);
        fixture.assert_state(&TuningState::Applied, "once the devices are listed again");
    }

    #[test]
    fn a_reset_skipped_because_the_devices_could_not_be_listed_is_tried_again() {
        let mut fixture = Fixture::new(vec![setting(&[("power-limit", -20)])]);
        fixture.pass(0);
        assert_eq!(fixture.current("power-limit"), -20, "(power-limit on the card)");

        fixture.turn_off(&[("power-limit", -20)]);
        fixture.tuning.run_due(fixture.now);
        fixture.end_running_job();
        fixture.assert_last_job("reset", "after the look");
        // The reset finds no device to reset.
        fixture.tuner.state().backend.unlisted = Some("(adapters): expected a list".into());
        fixture.end_running_job();
        fixture.assert_managed("after a reset that never ran");

        fixture.tuner.state().backend.unlisted = None;
        fixture.pass(45);
        let current = fixture.tuner.state().backend.devices[0].controls[0].current;
        assert_eq!(
            current, 0,
            "(power-limit after the next look): expected 0 | received: {current}"
        );
    }

    #[test]
    fn an_apply_skipped_because_the_devices_could_not_be_listed_fails() {
        let mut fixture = Fixture::new(vec![setting(&[("power-limit", -20)])]);
        fixture.look_until_apply_starts();
        // Listed for the report, not for the apply: the fake cannot tell the
        // two apart, so the device is left out of both.
        fixture.tuner.state().backend.unlisted = Some("(adapters): expected a list".into());
        fixture.end_running_job();
        // The next look lists the device again and finds the value missing:
        // the apply failed, so it is not tried again before a trigger, and
        // does not count towards giving up on a contested device.
        fixture.tuner.state().backend.unlisted = None;
        fixture.pass(45);
        fixture.assert_state(
            &TuningState::Failed { reason: "(adapters): expected a list".into() },
            "at the next look after an apply that never ran",
        );
        let current = fixture.current("power-limit");
        assert_eq!(
            current, 0,
            "(power-limit): expected the default, not applied | received: {current}"
        );
    }

    #[test]
    fn a_device_never_applied_to_is_never_reset() {
        let mut fixture = Fixture::new(Vec::new());
        fixture.overwrite("power-limit", 9);
        fixture.turn_off(&[("power-limit", -20)]);
        assert!(
            fixture.tuning.first_look_pending(fixture.now),
            "(first status of a setting turned off): expected to wait for a look | received: no wait"
        );
        fixture.pass(0);
        assert_eq!(fixture.kinds_of_jobs(), ["look"], "(jobs started)");
        assert_eq!(fixture.current("power-limit"), 9, "another tool's value is not ours to undo");
    }

    #[test]
    fn a_value_the_device_refuses_fails_once_and_is_not_retried() {
        let mut fixture = Fixture::new(vec![setting(&[("power-limit", 90)])]);
        fixture.pass(0);
        let failed = fixture.device().state;
        assert_eq!(
            failed,
            TuningState::Failed {
                reason: "(tuning.values.power-limit): expected -75..=75 | received: 90".into()
            },
            "(state of a card refused a value outside its range)"
        );
        fixture.pass(45);
        fixture.pass(180);
        assert_eq!(fixture.kinds_of_jobs(), ["look", "apply", "look", "look"], "(jobs started)");
    }

    #[test]
    fn settings_are_refused_against_what_is_known_about_the_devices() {
        let mut fixture = Fixture::new(Vec::new());
        // Nothing is known yet: nothing can be said against a setting.
        assert_eq!(
            fixture.tuning.refusal(&[setting(&[("power-limit", 90)])]),
            None,
            "(settings before any look): expected none refused"
        );
        fixture.tuning.first_look_pending(fixture.now);
        fixture.pass(0);
        assert_eq!(
            fixture
                .tuning
                .refusal(&[setting(&[("power-limit", 90)])])
                .map(|r| r.to_string())
                .as_deref(),
            Some(
                "Radeon RX 550 Series: (tuning.values.power-limit): expected -75..=75 | received: 90"
            ),
            "(setting outside the range): expected a refusal naming the card"
        );
        assert_eq!(
            fixture
                .tuning
                .refusal(&[setting(&[("fan-max-speed", 1)])])
                .map(|r| r.to_string())
                .as_deref(),
            Some(
                r#"Radeon RX 550 Series: (tuning.values): expected a control of the device | received: "fan-max-speed""#
            ),
            "(setting of a control the card lacks): expected a refusal naming the card"
        );
        assert_eq!(
            fixture.tuning.refusal(&[setting(&[("power-limit", -20)])]),
            None,
            "(setting inside the range): expected none refused"
        );
        let elsewhere =
            TuningSetting { device: "gpu.amd-0000.bus-9".into(), ..setting(&[("x", 1)]) };
        assert_eq!(fixture.tuning.refusal(&[elsewhere]), None, "an absent device is not judged");
    }

    #[test]
    fn a_setting_for_a_device_that_is_not_there_is_listed_as_missing() {
        let elsewhere = TuningSetting { device: "gpu.amd-0000.bus-9".into(), ..setting(&[]) };
        let mut fixture = Fixture::new(vec![elsewhere]);
        fixture.pass(0);
        assert_eq!(fixture.kinds_of_jobs(), ["look"], "nothing to apply to");
        let status = fixture.tuning.status();
        let keys: Vec<&str> = status.devices.iter().map(|device| device.key.as_str()).collect();
        assert_eq!(
            keys,
            [CARD, "gpu.amd-0000.bus-9"],
            "(devices listed): expected the card, then the setting's device"
        );
        let missing = &status.devices[1];
        assert_eq!(missing.state, TuningState::Missing, "(state of the absent device)");
        assert!(missing.enabled, "(absent device): expected its setting on | received: off");
        assert_eq!(missing.controls, [], "(absent device): expected no controls listed");
    }

    #[test]
    fn a_tuner_that_fails_is_the_statuss_problem_and_a_later_look_clears_it() {
        let mut fixture = Fixture::new(Vec::new());
        fixture.tuner.state().failure =
            Some("(tuner): expected it started | received: not found".into());
        fixture.tuning.first_look_pending(fixture.now);
        fixture.pass(0);
        assert!(!fixture.tuning.first_look_pending(fixture.now), "a failed look is still a look");
        let status = fixture.tuning.status();
        assert_eq!(
            status.problem.as_deref(),
            Some("(tuner): expected it started | received: not found"),
            "(status problem after a failed look)"
        );
        assert_eq!(status.devices, [], "(devices after a failed look): expected none");

        fixture.tuning.refresh_if_stale(fixture.now);
        fixture.pass(0);
        let status = fixture.tuning.status();
        assert_eq!(status.problem, None, "(status problem after a later look)");
        let keys: Vec<&str> = status.devices.iter().map(|device| device.key.as_str()).collect();
        assert_eq!(keys, [CARD], "(devices after a later look): expected the card");
    }

    #[test]
    fn a_refresh_looks_again_only_at_a_report_that_is_no_longer_recent() {
        let mut fixture = Fixture::new(Vec::new());
        fixture.tuning.first_look_pending(fixture.now);
        fixture.pass(0);
        fixture.tuning.refresh_if_stale(fixture.now);
        assert_eq!(fixture.tuning.next_wake(fixture.now), None, "the report is fresh");
        fixture.now += REFRESH_AFTER;
        fixture.tuning.refresh_if_stale(fixture.now);
        assert_eq!(fixture.tuning.next_wake(fixture.now), None, "the report is just recent");
        fixture.now += Duration::from_secs(1);
        fixture.tuning.refresh_if_stale(fixture.now);
        assert_eq!(fixture.tuning.next_wake(fixture.now), Some(Duration::ZERO), "(next wake)");
        fixture.overwrite("power-limit", 7);
        fixture.pass(0);
        assert_eq!(fixture.current("power-limit"), 7, "what another tool set is shown");
    }

    #[test]
    fn wake_and_logon_start_a_round_only_when_something_is_in_effect() {
        let mut idle = Fixture::new(Vec::new());
        idle.tuning.resumed(idle.now);
        idle.tuning.logged_on(idle.now);
        assert_eq!(idle.tuning.next_wake(idle.now), None, "(next wake)");

        let mut fixture = Fixture::new(vec![setting(&[("power-limit", -20)])]);
        fixture.pass(0);
        fixture.pass(200);
        assert_eq!(fixture.tuning.next_wake(fixture.now), None, "(next wake)");
        // The driver came back from sleep with its defaults.
        fixture.overwrite("power-limit", 0);
        fixture.tuning.resumed(fixture.now);
        fixture.pass(0);
        assert_eq!(fixture.current("power-limit"), -20, "(power-limit on the card)");
    }

    /// A history line as a test reads it: the device, the kind and the
    /// English the command line prints.
    #[derive(Debug, Clone, PartialEq, Eq)]
    struct Told(String, HistoryKind, String);

    fn told_line(device: &str, kind: HistoryKind, text: impl Into<String>) -> Told {
        Told(device.to_owned(), kind, text.into())
    }

    /// A line about [`CARD`], as the tuning queues it.
    fn line(kind: HistoryKind, detail: &str) -> Told {
        told_line(CARD, kind, detail)
    }

    #[test]
    fn values_set_again_after_a_restart_are_told_with_how_many_and_only_once() {
        let mut one = Fixture::new(vec![setting(&[("power-limit", -20)])]);
        one.pass(0);
        assert_eq!(
            one.told(),
            [line(HistoryKind::Restored, "Set 1 value again after a restart")],
            "(service start, one value at its default): expected one line saying so"
        );
        assert_eq!(one.told(), [], "(second take): expected the lines handed over once");

        let mut two =
            Fixture::new(vec![setting(&[("power-limit", -20), ("core-p7-voltage", 800)])]);
        two.pass(0);
        assert_eq!(
            two.told(),
            [line(HistoryKind::Restored, "Set 2 values again after a restart")],
            "(service start, two values at their defaults): expected one line with the count"
        );
        // The rest of the round finds the values in place.
        two.pass(45);
        two.pass(180);
        assert_eq!(two.told(), [], "(later looks of the round): expected nothing to tell");
    }

    #[test]
    fn a_service_start_that_finds_the_values_in_place_tells_nothing() {
        let mut fixture = Fixture::new(vec![setting(&[("power-limit", -20)])]);
        // The driver kept what an earlier run set.
        fixture.overwrite("power-limit", -20);
        fixture.pass(0);
        assert_eq!(fixture.told(), [], "(values already in place): expected no line");
    }

    #[test]
    fn values_set_after_a_wake_or_a_sign_in_say_which() {
        let mut fixture = Fixture::new(vec![setting(&[("power-limit", -20)])]);
        fixture.pass(0);
        fixture.pass(200);
        fixture.told();

        // The driver comes back from sleep with its defaults.
        fixture.overwrite("power-limit", 0);
        fixture.tuning.resumed(fixture.now);
        fixture.pass(0);
        assert_eq!(
            fixture.told(),
            [line(HistoryKind::Restored, "Set 1 value again after the PC woke up")],
            "(values lost in sleep): expected the wake named"
        );

        fixture.pass(200);
        fixture.overwrite("power-limit", 5);
        fixture.tuning.logged_on(fixture.now);
        fixture.pass(0);
        assert_eq!(
            fixture.told(),
            [line(HistoryKind::Restored, "Set 1 value again after someone signed in")],
            "(values changed at sign-in): expected the sign-in named"
        );
    }

    #[test]
    fn what_the_user_saves_or_asks_for_again_is_not_told() {
        let mut fixture = Fixture::new(Vec::new());
        fixture.tuning.set_settings(vec![setting(&[("power-limit", -20)])], fixture.now);
        fixture.pass(0);
        assert_eq!(fixture.current("power-limit"), -20, "(power-limit on the card)");
        assert_eq!(fixture.told(), [], "(values saved by the user): expected no line");

        fixture.pass(200);
        fixture.overwrite("power-limit", 5);
        fixture.tuning.apply_again(fixture.now);
        fixture.pass(0);
        assert_eq!(fixture.current("power-limit"), -20, "(power-limit on the card)");
        assert_eq!(fixture.told(), [], "(apply again by the user): expected no line");

        fixture.turn_off(&[("power-limit", -20)]);
        fixture.pass(0);
        assert_eq!(fixture.current("power-limit"), 0, "(power-limit on the card)");
        assert_eq!(fixture.told(), [], "(setting turned off by the user): expected no line");
    }

    /// #115: a wake or sign-in before the first look of a save ended made
    /// the round its own, and the user's values were told as set again.
    #[test]
    fn a_wake_or_sign_in_before_a_saves_first_apply_does_not_make_it_news() {
        for sign_in in [false, true] {
            let mut fixture = Fixture::new(Vec::new());
            fixture.tuning.set_settings(vec![setting(&[("power-limit", -20)])], fixture.now);
            // The first look of the save is under way.
            fixture.tuning.run_due(fixture.now);
            assert_eq!(fixture.kinds_of_jobs(), ["look"], "(sign-in: {sign_in}): job under way");
            if sign_in {
                fixture.tuning.logged_on(fixture.now);
            } else {
                fixture.tuning.resumed(fixture.now);
            }
            fixture.settle();
            fixture.pass(0);
            assert_eq!(fixture.current("power-limit"), -20, "(sign-in: {sign_in}): value set");
            assert_eq!(
                fixture.told(),
                [],
                "(sign-in: {sign_in}, values the user saved, set for the first time): \
                 expected no line"
            );

            // Once they are in place, losing them to the next wake is news.
            fixture.pass(200);
            fixture.overwrite("power-limit", 0);
            fixture.tuning.resumed(fixture.now);
            fixture.pass(0);
            assert_eq!(
                fixture.told(),
                [line(HistoryKind::Restored, "Set 1 value again after the PC woke up")],
                "(sign-in: {sign_in}, values lost in a later sleep): expected the wake named"
            );
        }
    }

    #[test]
    fn values_another_tool_keeps_changing_are_told_each_time_and_the_give_up_once() {
        let mut fixture = Fixture::new(vec![setting(&[("power-limit", -20)])]);
        fixture.pass(0);
        fixture.overwrite("power-limit", 5);
        fixture.pass(45);
        fixture.overwrite("power-limit", 5);
        fixture.pass(60);
        fixture.overwrite("power-limit", 5);
        fixture.pass(60);
        let changed = "Set 1 value again after something else made a change";
        assert_eq!(
            fixture.told(),
            [
                line(HistoryKind::Restored, "Set 1 value again after a restart"),
                line(HistoryKind::Restored, changed),
                line(HistoryKind::Restored, changed),
                line(HistoryKind::Contested, syspilot_proto::tuning::CONTESTED_TEXT),
            ],
            "(three applies, then a fourth change): expected the three sets and the give-up"
        );

        fixture.pass(3600);
        assert_eq!(fixture.told(), [], "(a contested device): expected the give-up told once");

        // Asking again is the user's: it starts over and says nothing of it.
        fixture.tuning.apply_again(fixture.now);
        fixture.pass(0);
        assert_eq!(fixture.current("power-limit"), -20, "(power-limit on the card)");
        assert_eq!(fixture.told(), [], "(apply again after a give-up): expected no line");
    }

    #[test]
    fn a_device_that_held_its_values_and_lost_them_later_was_changed_by_something_else() {
        let mut fixture = Fixture::new(vec![setting(&[("power-limit", -20)])]);
        fixture.overwrite("power-limit", -20);
        fixture.pass(0);
        fixture.overwrite("power-limit", 5);
        fixture.pass(45);
        assert_eq!(
            fixture.told(),
            [line(HistoryKind::Restored, "Set 1 value again after something else made a change")],
            "(values lost after a look found them in place): expected it not blamed on the start"
        );
    }

    #[test]
    fn an_apply_is_worded_by_the_round_it_was_decided_in() {
        let mut fixture = fixture_with_an_apply_under_way(vec![setting(&[("power-limit", -20)])]);
        // The user asks again while the apply of the start runs: the apply
        // is still the start's, and it did set the values.
        fixture.tuning.apply_again(fixture.now);
        fixture.end_running_job();
        assert_eq!(
            fixture.told(),
            [line(HistoryKind::Restored, "Set 1 value again after a restart")],
            "(apply of the start that ends after the user asked again)"
        );
    }

    /// The user saves values, and saves others while the apply of the first
    /// runs. That apply worked, but it isn't what the user wants now: the
    /// look after it finds the values of the first save where the second is
    /// wanted, and setting the second is still the user's own doing.
    #[test]
    fn a_save_made_during_an_apply_is_not_blamed_on_another_tool() {
        let mut fixture = Fixture::new(Vec::new());
        fixture.tuning.set_settings(vec![setting(&[("power-limit", -20)])], fixture.now);
        fixture.look_until_apply_starts();

        fixture.tuning.set_settings(vec![setting(&[("power-limit", -30)])], fixture.now);
        fixture.end_running_job();
        assert_eq!(fixture.current("power-limit"), -20, "(first save, read back)");
        fixture.pass(0);

        assert_eq!(fixture.current("power-limit"), -30, "(second save, after the next look)");
        assert_eq!(
            fixture.told(),
            [],
            "(second save made during the apply of the first): expected no Restored line"
        );
    }

    #[test]
    fn a_start_that_holds_the_values_back_says_so_once_for_each_device() {
        let mut fixture = Fixture::with_mark(
            vec![setting(&[("core-p7-voltage", 800)])],
            FakeApplyMark::left_behind(),
        );
        assert!(
            fixture.tuning.first_look_pending(fixture.now),
            "(first status of a held start): expected to wait for a look | received: no wait"
        );
        fixture.pass(0);
        assert_eq!(
            fixture.told(),
            [line(HistoryKind::Contested, syspilot_proto::tuning::HELD_TEXT)],
            "(first look of a held start): expected the hold told"
        );

        // A client's later look finds the same hold.
        fixture.now += REFRESH_AFTER + Duration::from_secs(1);
        fixture.tuning.refresh_if_stale(fixture.now);
        fixture.pass(0);
        assert_eq!(fixture.told(), [], "(later look of the same hold): expected nothing new");

        // Lifting the hold is the user's: it sets the values and says nothing.
        fixture.tuning.apply_again(fixture.now);
        fixture.pass(0);
        assert_eq!(fixture.current("core-p7-voltage"), 800, "(core-p7-voltage on the card)");
        assert_eq!(fixture.told(), [], "(apply again after a hold): expected no line");
    }

    #[test]
    fn a_held_device_that_has_its_values_anyway_is_not_told_as_held() {
        let mut fixture = Fixture::with_mark(
            vec![setting(&[("core-p7-voltage", 800)])],
            FakeApplyMark::left_behind(),
        );
        fixture.overwrite("core-p7-voltage", 800);
        assert!(
            fixture.tuning.first_look_pending(fixture.now),
            "(first status of a held start): expected to wait for a look | received: no wait"
        );
        fixture.pass(0);
        assert_eq!(fixture.told(), [], "(held start, values in place): expected no line");
    }

    #[test]
    fn a_failed_apply_is_told_with_the_reason_once_whoever_asked_for_it() {
        let mut fixture = Fixture::new(Vec::new());
        fixture.refuse(REFUSAL);
        fixture.tuning.set_settings(vec![setting(&[("power-limit", -20)])], fixture.now);
        fixture.pass(0);
        assert_eq!(
            fixture.told(),
            [failure_line(REFUSAL)],
            "(apply the user asked for, refused by the driver): expected only the failure"
        );

        // Not tried again before the next trigger, so not told again.
        fixture.pass(45);
        fixture.pass(180);
        assert_eq!(fixture.told(), [], "(later looks of the round): expected nothing new");
    }

    #[test]
    fn a_value_the_device_refuses_is_told_as_a_failure_with_the_devices_words() {
        let mut fixture = Fixture::new(vec![setting(&[("power-limit", 90)])]);
        fixture.pass(0);
        assert_eq!(
            fixture.told(),
            [line(
                HistoryKind::Failed,
                "The values couldn't be set: (tuning.values.power-limit): expected -75..=75 | received: 90"
            )],
            "(value outside the range): expected a failure and no put-back line"
        );
    }

    #[test]
    fn a_tuner_that_fails_during_an_apply_is_told_for_the_round_it_belongs_to() {
        let mut fixture = fixture_with_an_apply_under_way(vec![setting(&[("power-limit", -20)])]);
        fixture.tuning.finished(Err("(tuner): hung".into()), fixture.now);
        assert_eq!(
            fixture.told(),
            [line(HistoryKind::Failed, "The values couldn't be set: (tuner): hung")],
            "(tuner ended during the start's apply): expected the failure of the device"
        );

        // From before a trigger it is not held against the round after it.
        let mut earlier = fixture_with_an_apply_under_way(vec![setting(&[("power-limit", -20)])]);
        earlier.tuning.apply_again(earlier.now);
        earlier.tuning.finished(Err("(tuner): hung".into()), earlier.now);
        assert_eq!(earlier.told(), [], "(failure from before a trigger): expected no line");
    }

    #[test]
    fn a_tuner_that_fails_during_a_look_tells_nothing_about_a_device() {
        let mut fixture = Fixture::new(vec![setting(&[("power-limit", -20)])]);
        fixture.tuner.state().failure =
            Some("(tuner): expected it started | received: not found".into());
        fixture.pass(0);
        assert_eq!(
            fixture.tuning.status().problem.as_deref(),
            Some("(tuner): expected it started | received: not found"),
            "(status problem after a look that failed)"
        );
        assert_eq!(
            fixture.told(),
            [],
            "(look that failed): expected no line, the status carries that problem"
        );
    }

    #[test]
    fn each_device_is_told_under_its_own_key() {
        const OTHER: &str = "gpu.amd-67df.bus-4";
        let mut fixture = Fixture::new(Vec::new());
        fixture.tuner.state().backend.devices.push(TunedDevice { key: OTHER.into(), ..card() });
        let other = TuningSetting {
            device: OTHER.into(),
            ..setting(&[("power-limit", 10), ("core-p7-voltage", 900)])
        };
        fixture.tuning.set_settings(vec![setting(&[("power-limit", -20)]), other], fixture.now);
        fixture.pass(0);
        fixture.told();

        // Both cards come back from sleep with their defaults.
        for device in &mut fixture.tuner.state().backend.devices {
            for control in &mut device.controls {
                control.current = control.default;
            }
        }
        fixture.tuning.resumed(fixture.now);
        fixture.pass(0);
        assert_eq!(
            fixture.told(),
            [
                told_line(CARD, HistoryKind::Restored, "Set 1 value again after the PC woke up"),
                told_line(OTHER, HistoryKind::Restored, "Set 2 values again after the PC woke up"),
            ],
            "(two cards after a wake): expected a line for each, under its own key"
        );
    }

    /// Review of #101: every wake or sign-in tried a refusing device again
    /// and told the same refusal again.
    #[test]
    fn the_same_refusal_at_each_wake_is_told_once_until_an_apply_works() {
        let failure = failure_line(REFUSAL);
        let mut fixture = Fixture::new(vec![setting(&[("power-limit", -20)])]);
        fixture.refuse(REFUSAL);
        fixture.pass(0);
        assert_eq!(
            fixture.told(),
            std::slice::from_ref(&failure),
            "(start, refused): expected the failure"
        );

        fixture.tuning.resumed(fixture.now);
        fixture.pass(0);
        fixture.tuning.logged_on(fixture.now);
        fixture.pass(0);
        assert_eq!(fixture.told(), [], "(wake and sign-in, same refusal): expected nothing new");

        // It works once, then fails again: that is news.
        fixture.tuner.state().backend.failing.clear();
        fixture.tuning.resumed(fixture.now);
        fixture.pass(0);
        fixture.told();
        fixture.overwrite("power-limit", 0);
        fixture.refuse(REFUSAL);
        fixture.tuning.resumed(fixture.now);
        fixture.pass(0);
        assert_eq!(
            fixture.told(),
            [failure],
            "(refused again after an apply that worked): expected the failure told again"
        );
    }

    /// Review of #101: a tool that undoes the values at every sign-in had the
    /// give-up told at each.
    #[test]
    fn a_give_up_that_comes_back_every_sign_in_is_told_once() {
        let mut fixture = Fixture::new(vec![setting(&[("power-limit", -20)])]);
        // Each round: set, undone three times, given up.
        fixture.pass(0);
        undo_values(&mut fixture, 3);
        assert_eq!(
            fixture.told(),
            first_round_told(),
            "(first round): expected the sets and the give-up told"
        );

        fixture.tuning.logged_on(fixture.now);
        fixture.pass(0);
        undo_values(&mut fixture, 3);
        let lines = fixture.told();
        assert_eq!(
            lines,
            [signed_in(), changed(), changed()],
            "(next sign-in, given up again): expected no second give-up"
        );
    }

    /// Review of #101: saving one card's settings made setting another card
    /// again look like the user's doing, so it went untold.
    #[test]
    fn saving_one_card_does_not_hide_another_card_set_again() {
        const OTHER: &str = "gpu.amd-67df.bus-4";
        let mut fixture = Fixture::new(Vec::new());
        fixture.tuner.state().backend.devices.push(TunedDevice { key: OTHER.into(), ..card() });
        let other = TuningSetting { device: OTHER.into(), ..setting(&[("power-limit", 10)]) };
        fixture
            .tuning
            .set_settings(vec![setting(&[("power-limit", -20)]), other.clone()], fixture.now);
        fixture.pass(0);
        fixture.pass(200);
        fixture.told();

        // Something resets the other card; the user then edits only CARD.
        {
            let mut state = fixture.tuner.state();
            let devices = &mut state.backend.devices;
            if let Some(device) = devices.iter_mut().find(|device| device.key == OTHER) {
                device.controls.iter_mut().for_each(|control| control.current = control.default);
            }
        }
        fixture.tuning.set_settings(vec![setting(&[("power-limit", -30)]), other], fixture.now);
        fixture.pass(0);
        assert_eq!(
            fixture.told(),
            [told_line(
                OTHER,
                HistoryKind::Restored,
                "Set 1 value again after something else made a change"
            )],
            "(user saved CARD only, OTHER reset by something else): expected a line for OTHER alone"
        );
    }

    /// Review of #101: the refusal told at a wake hid the same refusal of
    /// the values the user saved after it.
    #[test]
    fn a_refusal_of_what_the_user_asks_for_is_told_even_when_told_before() {
        let failure = failure_line(REFUSAL);
        for request in ["new values saved", "apply again"] {
            let mut fixture = refusing_fixture(REFUSAL);
            fixture.pass(0);
            assert_eq!(fixture.told(), std::slice::from_ref(&failure), "({request}, at start)");

            if request == "apply again" {
                fixture.tuning.apply_again(fixture.now);
            } else {
                fixture.tuning.set_settings(vec![setting(&[("power-limit", -30)])], fixture.now);
            }
            fixture.pass(0);
            assert_eq!(
                fixture.told(),
                std::slice::from_ref(&failure),
                "({request}, same refusal): expected the failure told for the user's request"
            );
        }
    }

    /// Review of #101: "Apply again" on a contested card told the next
    /// give-up as old news.
    #[test]
    fn a_give_up_after_the_user_applies_again_is_told() {
        let mut fixture = Fixture::new(vec![setting(&[("power-limit", -20)])]);
        fixture.pass(0);
        undo_values(&mut fixture, 3);
        assert_eq!(
            fixture.told(),
            first_round_told(),
            "(first round): expected the sets and the give-up told"
        );

        fixture.tuning.apply_again(fixture.now);
        fixture.pass(0);
        undo_values(&mut fixture, 3);
        let lines = fixture.told();
        assert_eq!(
            lines,
            [changed(), changed(), gave_up()],
            "(given up again after apply again): expected the give-up told"
        );
    }

    /// Review of #101: a card gone between the look and the apply was told
    /// as set again, though the tuner skipped it.
    #[test]
    fn a_card_gone_before_its_apply_is_not_told_as_set_again() {
        let mut fixture = Fixture::new(vec![setting(&[("power-limit", -20)])]);
        fixture.pass(0);
        fixture.pass(200);
        fixture.told();
        fixture.overwrite("power-limit", 0);
        fixture.tuning.resumed(fixture.now);
        // The look finds the card changed and starts the apply.
        fixture.look_until_apply_starts();
        // The card goes away, as at a driver reset, before the apply runs.
        fixture.tuner.state().backend.devices.clear();
        fixture.settle();
        assert_eq!(fixture.told(), [], "(card gone before the apply): expected no Restored line");
    }

    /// Review of #117: a card missing from the tuner's first listing and
    /// back by its read-back was skipped, yet told as set again.
    #[test]
    fn an_apply_whose_values_do_not_read_back_is_not_told_as_set_again() {
        let mut fixture = Fixture::new(vec![setting(&[("power-limit", -20)])]);
        fixture.pass(0);
        fixture.pass(200);
        fixture.told();
        fixture.overwrite("power-limit", 0);
        fixture.tuning.resumed(fixture.now);
        fixture.tuning.run_due(fixture.now);
        let look = fixture.tuner.outcome_of_last();
        fixture.tuning.finished(look.clone(), fixture.now);
        fixture.assert_last_job("apply", "after the look");
        // The apply skipped the card, and the read-back lists it with the
        // values it had: what the look saw.
        fixture.tuning.finished(look, fixture.now);
        assert_eq!(fixture.told(), [], "(values not read back): expected no Restored line");
    }

    /// Review of #117: a card the apply skipped was taken for one the
    /// service wrote to, and reset when the setting was turned off.
    #[test]
    fn a_card_skipped_by_its_apply_is_not_reset_when_turned_off() {
        let mut fixture = Fixture::new(vec![setting(&[("power-limit", -20)])]);
        // Another tool's value, before the service ever wrote to the card.
        fixture.overwrite("power-limit", 9);
        fixture.look_until_apply_starts();
        let gone = fixture.tuner.state().backend.devices.remove(0);
        fixture.settle();
        fixture.tuner.state().backend.devices.push(gone);

        fixture.turn_off(&[("power-limit", -20)]);
        fixture.pass(0);
        assert_eq!(
            fixture.kinds_of_jobs(),
            ["look", "apply", "look"],
            "(card skipped, then turned off): expected no reset"
        );
        assert_eq!(fixture.current("power-limit"), 9, "another tool's value is not ours to undo");
    }

    #[test]
    fn values_to_set_are_the_controls_that_differ() {
        let device = card();
        assert_eq!(differing_values(&device, &setting(&[])), 0, "(all at their defaults)");
        assert_eq!(
            differing_values(&device, &setting(&[("power-limit", -20)])),
            1,
            "(one listed value away from the current one): expected one counted"
        );
        assert_eq!(
            differing_values(&device, &setting(&[("power-limit", -20), ("core-p7-voltage", 800)])),
            2,
            "(two listed values away from the current ones): expected two counted"
        );
        // Listing the value a control holds is no difference.
        assert_eq!(
            differing_values(&device, &setting(&[("power-limit", 0)])),
            0,
            "(listed value the control holds): expected none counted"
        );
        let mut moved = card();
        moved.controls[1].current = 900;
        assert_eq!(
            differing_values(&moved, &setting(&[])),
            1,
            "(a control away from its default that the setting does not list)"
        );
        assert_eq!(
            differing_values(&device, &setting(&[("fan-max-speed", 3000)])),
            0,
            "(a listed control the device lacks): expected none counted"
        );
    }

    const REFUSAL: &str = "(driver): expected ADL_OK (0) | received: -1";

    fn failure_line(reason: &str) -> Told {
        line(HistoryKind::Failed, &format!("The values couldn't be set: {reason}"))
    }

    fn restart() -> Told {
        line(HistoryKind::Restored, "Set 1 value again after a restart")
    }

    fn changed() -> Told {
        line(HistoryKind::Restored, "Set 1 value again after something else made a change")
    }

    fn signed_in() -> Told {
        line(HistoryKind::Restored, "Set 1 value again after someone signed in")
    }

    fn gave_up() -> Told {
        line(HistoryKind::Contested, syspilot_proto::tuning::CONTESTED_TEXT)
    }

    /// What the first round of a start tells when something else undoes the
    /// values three times: the set, two puts back and the give-up.
    fn first_round_told() -> Vec<Told> {
        vec![restart(), changed(), changed(), gave_up()]
    }

    /// The told lines the mark keeps for one refusal of [`CARD`]'s
    /// `power-limit = -20`, which the file holds as the number
    /// [`reason_key`] gives, not as text.
    fn kept_failure_entry(reason: &str) -> String {
        let key = reason_key(reason);
        format!(
            "[[failures]]\ndevice = {CARD:?}\nsetting = \"on power-limit=-20\"\nreason = {key}\n\n"
        )
    }

    /// The told lines the mark keeps for one give-up on [`CARD`]'s
    /// `power-limit = -20`.
    fn kept_give_up_entry() -> String {
        format!("[[give-ups]]\ndevice = {CARD:?}\nsetting = \"on power-limit=-20\"\n\n")
    }

    /// A card whose driver refuses the saved values.
    fn refusing_fixture(reason: &str) -> Fixture {
        let fixture = Fixture::new(vec![setting(&[("power-limit", -20)])]);
        fixture.refuse(reason);
        fixture
    }

    /// Something undoes the values `times` times, a minute apart, as a vendor
    /// tool does at sign-in.
    fn undo_values(fixture: &mut Fixture, times: usize) {
        for _ in 0..times {
            fixture.overwrite("power-limit", 5);
            fixture.pass(60);
        }
    }

    /// #116: a card that always refuses wrote a Failed line at every boot.
    #[test]
    fn the_same_refusal_after_a_restart_is_not_told_again() {
        let mut fixture = refusing_fixture(REFUSAL);
        fixture.pass(0);
        assert_eq!(fixture.told(), [failure_line(REFUSAL)], "(first boot): expected the failure");

        fixture.restart(vec![setting(&[("power-limit", -20)])]);
        fixture.pass(0);
        assert_eq!(fixture.told(), [], "(second boot, same refusal): expected nothing new");
        // Still shown on the Tuning page: only the history stays quiet.
        let state = fixture.device().state;
        assert_eq!(
            state,
            TuningState::Failed { reason: REFUSAL.into() },
            "(second boot, same refusal): expected the page to show it"
        );
    }

    #[test]
    fn a_different_refusal_after_a_restart_is_told() {
        let mut fixture = refusing_fixture(REFUSAL);
        fixture.pass(0);
        fixture.told();

        let other = "(driver): expected ADL_OK (0) | received: -5";
        fixture.refuse(other);
        fixture.restart(vec![setting(&[("power-limit", -20)])]);
        fixture.pass(0);
        assert_eq!(fixture.told(), [failure_line(other)], "(second boot, another reason)");

        // The new reason is what is kept now.
        fixture.restart(vec![setting(&[("power-limit", -20)])]);
        fixture.pass(0);
        assert_eq!(fixture.told(), [], "(third boot, the other reason again)");
    }

    #[test]
    fn a_refusal_after_a_restart_with_other_values_is_told() {
        let mut fixture = refusing_fixture(REFUSAL);
        fixture.pass(0);
        fixture.told();

        fixture.restart(vec![setting(&[("power-limit", -30)])]);
        fixture.pass(0);
        assert_eq!(
            fixture.told(),
            [failure_line(REFUSAL)],
            "(second boot, values changed): expected the refusal told for the new values"
        );
    }

    #[test]
    fn a_refusal_after_a_restart_that_had_the_setting_off_is_told() {
        let mut fixture = refusing_fixture(REFUSAL);
        fixture.pass(0);
        fixture.told();

        fixture.restart(vec![setting_off(&[("power-limit", -20)])]);
        fixture.pass(0);
        assert_eq!(*fixture.mark.told_text(), None, "(told lines with the setting off)");

        fixture.restart(vec![setting(&[("power-limit", -20)])]);
        fixture.pass(0);
        assert_eq!(
            fixture.told(),
            [failure_line(REFUSAL)],
            "(setting back on after a boot without it): expected the refusal told again"
        );
    }

    #[test]
    fn a_refusal_that_cleared_before_a_restart_is_news_when_it_returns() {
        let mut fixture = refusing_fixture(REFUSAL);
        fixture.pass(0);
        fixture.told();

        // It works once, which forgets the failure, then fails again.
        fixture.tuner.state().backend.failing.clear();
        fixture.tuning.resumed(fixture.now);
        fixture.pass(0);
        fixture.told();
        assert_eq!(*fixture.mark.told_text(), None, "(told lines after an apply that worked)");
        fixture.overwrite("power-limit", 0);
        fixture.refuse(REFUSAL);
        fixture.restart(vec![setting(&[("power-limit", -20)])]);
        fixture.pass(0);
        assert_eq!(fixture.told(), [failure_line(REFUSAL)], "(refused again after a restart)");
    }

    /// #116: a vendor tool that always wins at sign-in wrote a give-up line
    /// at every boot.
    #[test]
    fn a_give_up_after_a_restart_is_not_told_again() {
        let mut fixture = Fixture::new(vec![setting(&[("power-limit", -20)])]);
        fixture.pass(0);
        undo_values(&mut fixture, 3);
        assert_eq!(
            fixture.told(),
            first_round_told(),
            "(first boot): expected the sets and the give-up told"
        );

        // The service starts, then the tool wins at sign-in. The start's own
        // round finds the values holding, which says nothing of the tool.
        fixture.restart(vec![setting(&[("power-limit", -20)])]);
        fixture.pass(0);
        fixture.tuning.logged_on(fixture.now);
        fixture.pass(0);
        undo_values(&mut fixture, 4);
        let lines = fixture.told();
        assert_eq!(
            lines,
            [restart(), changed(), changed(), changed()],
            "(second boot, given up at sign-in again): expected no second give-up"
        );
    }

    #[test]
    fn a_give_up_in_the_round_of_a_restart_is_not_told_again() {
        let mut fixture = Fixture::new(vec![setting(&[("power-limit", -20)])]);
        fixture.pass(0);
        undo_values(&mut fixture, 3);
        fixture.told();

        fixture.restart(vec![setting(&[("power-limit", -20)])]);
        fixture.pass(0);
        undo_values(&mut fixture, 3);
        let lines = fixture.told();
        assert_eq!(
            lines,
            [restart(), changed(), changed()],
            "(second boot, given up in the start's round): expected no second give-up"
        );
    }

    #[test]
    fn a_tool_that_stopped_winning_makes_the_next_give_up_news() {
        let mut fixture = Fixture::new(vec![setting(&[("power-limit", -20)])]);
        fixture.pass(0);
        undo_values(&mut fixture, 3);
        fixture.told();

        // The tool is gone: a start and a sign-in pass with the values held.
        // Each wake cuts the round before it short, before its last look, so
        // it is the trigger that ends that round (the last look does it in
        // `a_give_up_is_forgotten_when_the_round_after_a_restart_ends_without_one`).
        fixture.restart(vec![setting(&[("power-limit", -20)])]);
        fixture.pass(0);
        fixture.tuning.logged_on(fixture.now);
        fixture.pass(0);
        fixture.tuning.resumed(fixture.now);
        fixture.pass(0);
        fixture.tuning.resumed(fixture.now);
        fixture.pass(0);
        undo_values(&mut fixture, 4);
        let lines = fixture.told();
        assert_eq!(
            lines,
            [restart(), changed(), changed(), changed(), gave_up()],
            "(tool back after rounds without it): expected the give-up told"
        );
    }

    /// A PC that restarts every day has no trigger after its sign-in, so the
    /// round ends with its last look. Left to a later trigger, the give-up
    /// stayed in the file for good and a tool that came back was old news.
    #[test]
    fn a_give_up_is_forgotten_when_the_round_after_a_restart_ends_without_one() {
        let same = || vec![setting(&[("power-limit", -20)])];
        let mut fixture = Fixture::new(same());
        fixture.pass(0);
        undo_values(&mut fixture, 3);
        assert_eq!(
            fixture.told(),
            first_round_told(),
            "(first boot): expected the sets and the give-up told"
        );

        // The tool is gone at the second boot: the sign-in round finds the
        // values held at each of its looks, and nothing triggers after it.
        fixture.restart(same());
        fixture.pass(0);
        fixture.tuning.logged_on(fixture.now);
        for seconds in [0, 45, 180] {
            fixture.pass(seconds);
        }
        assert_eq!(
            fixture.kept_told_text(),
            "",
            "(kept told lines after a sign-in round without a give-up): expected none kept"
        );

        // The tool is back at the third boot.
        fixture.restart(same());
        fixture.pass(0);
        fixture.tuning.logged_on(fixture.now);
        fixture.pass(0);
        undo_values(&mut fixture, 4);
        let lines = fixture.told();
        assert_eq!(
            lines,
            [changed(), changed(), changed(), gave_up()],
            "(third boot, the tool back): expected the give-up told"
        );
    }

    /// The start's round ends at its last look too, and it does not count:
    /// the tool that wins at sign-in may come minutes after the service
    /// starts, and forgetting the give-up first would tell it twice.
    #[test]
    fn a_give_up_survives_the_end_of_the_start_round_before_the_tool_acts() {
        let same = || vec![setting(&[("power-limit", -20)])];
        let mut fixture = Fixture::new(same());
        fixture.pass(0);
        undo_values(&mut fixture, 3);
        assert_eq!(
            fixture.told(),
            first_round_told(),
            "(first boot): expected the sets and the give-up told"
        );

        fixture.restart(same());
        for seconds in [0, 45, 180] {
            fixture.pass(seconds);
        }
        assert_eq!(
            fixture.kept_told_text(),
            kept_give_up_entry(),
            "(kept told lines after the start's round ended): expected the give-up kept"
        );

        // The tool wins at a late sign-in.
        fixture.tuning.logged_on(fixture.now);
        fixture.pass(0);
        undo_values(&mut fixture, 4);
        let lines = fixture.told();
        assert_eq!(
            lines,
            [restart(), changed(), changed(), changed()],
            "(sign-in after the start's round ended): expected no second give-up"
        );
    }

    #[test]
    fn a_give_up_after_a_restart_with_other_values_is_told() {
        let mut fixture = Fixture::new(vec![setting(&[("power-limit", -20)])]);
        fixture.pass(0);
        undo_values(&mut fixture, 3);
        fixture.told();

        fixture.restart(vec![setting(&[("power-limit", -30)])]);
        fixture.pass(0);
        undo_values(&mut fixture, 3);
        let lines = fixture.told();
        assert_eq!(
            lines,
            first_round_told(),
            "(second boot, values changed): expected the give-up told"
        );
    }

    #[test]
    fn told_lines_that_cannot_be_read_mean_nothing_was_told() {
        let texts = [
            ("a file cut short", "[[failures]]\nreason = \"(dri"),
            ("not a document of this shape", "failures = 3\n"),
            ("empty", ""),
        ];
        for (what, text) in texts {
            let mark = FakeApplyMark::holding_told_text(text);
            let mut fixture =
                Fixture::with_mark(vec![setting(&[("power-limit", -20)])], mark.clone());
            fixture.refuse(REFUSAL);
            fixture.pass(0);
            assert_eq!(
                fixture.told(),
                [failure_line(REFUSAL)],
                "(told lines kept as {what}): expected the failure told and tuning running"
            );
            // The next start finds what the service wrote, not the damage.
            fixture.restart(vec![setting(&[("power-limit", -20)])]);
            fixture.pass(0);
            assert_eq!(fixture.told(), [], "({what}, restarted): expected nothing new");
        }
    }

    #[test]
    fn told_lines_of_another_version_keep_what_this_one_knows() {
        // A key this version does not know is ignored, and so is an entry
        // that is not of its shape, without costing the entries that are.
        let text = format!(
            "later = 1\n\
             [[failures]]\ndevice = {CARD:?}\nsetting = \"on power-limit=-20\"\n\
             reason = {}\nmore = \"x\"\n\
             [[failures]]\ndevice = 3\nreason = 7\n",
            reason_key(REFUSAL)
        );
        let mut fixture = Fixture::with_mark(
            vec![setting(&[("power-limit", -20)])],
            FakeApplyMark::holding_told_text(&text),
        );
        fixture.refuse(REFUSAL);
        fixture.pass(0);
        assert_eq!(fixture.told(), [], "(file with an extra key): expected the refusal known");

        // An entry that lacks a key, or has a refusal that is not a number,
        // is left out.
        for (what, text) in [
            ("no setting", "[[failures]]\ndevice = \"x\"\nreason = 7\n"),
            (
                "a refusal that is not a number",
                "[[failures]]\ndevice = \"x\"\nsetting = \"on\"\nreason = \"7\"\n",
            ),
        ] {
            let fixture = Fixture::with_mark(
                vec![TuningSetting { device: "x".into(), ..setting(&[]) }],
                FakeApplyMark::holding_told_text(text),
            );
            assert!(
                fixture.tuning.failure_told.is_empty(),
                "(entry with {what}): expected it left out | received: {:?}",
                fixture.tuning.failure_told
            );
        }
    }

    #[test]
    fn what_was_told_is_kept_with_kebab_case_keys_and_dropped_when_nothing_is_left() {
        let mut fixture = refusing_fixture(REFUSAL);
        fixture.pass(0);
        assert_eq!(
            fixture.kept_told_text(),
            kept_failure_entry(REFUSAL),
            "(kept told lines after a refusal): expected one failure entry in kebab-case keys"
        );
        // Turning the setting off drops it from the file with the setting.
        fixture.tuning.set_settings(Vec::new(), fixture.now);
        assert_eq!(*fixture.mark.told_text(), None, "(told lines after the setting is gone)");

        let mut contested = Fixture::new(vec![setting(&[("power-limit", -20)])]);
        contested.pass(0);
        undo_values(&mut contested, 3);
        assert_eq!(
            contested.kept_told_text(),
            kept_give_up_entry(),
            "(kept told lines after a give-up): expected one give-up entry"
        );
    }

    #[test]
    fn a_quiet_look_writes_no_told_lines_again() {
        let mut fixture = refusing_fixture(REFUSAL);
        fixture.pass(0);
        *fixture.mark.told_text() = Some("sentinel".into());
        fixture.pass(45);
        fixture.pass(200);
        assert_eq!(
            fixture.mark.told_text().as_deref(),
            Some("sentinel"),
            "(told lines after looks that told nothing): expected them left alone"
        );
    }

    #[test]
    fn a_refusal_with_quotes_and_line_breaks_is_told_once_across_restarts() {
        let awkward =
            "(driver): \"ADL\" failed at C:\\Windows\\a.dll\r\nline\ttab \u{7} \u{e9}\u{1f600}";
        let mut fixture = refusing_fixture(awkward);
        fixture.pass(0);
        assert_eq!(fixture.told(), [failure_line(awkward)], "(first boot)");
        fixture.restart(vec![setting(&[("power-limit", -20)])]);
        fixture.pass(0);
        assert_eq!(fixture.told(), [], "(second boot, the same text): expected nothing new");
    }

    #[test]
    fn a_refusal_is_kept_as_a_number_that_fits_a_toml_integer() {
        let mut fixture = refusing_fixture(REFUSAL);
        fixture.pass(0);
        let key = reason_key(REFUSAL);
        assert_eq!(
            fixture.kept_told_text(),
            kept_failure_entry(REFUSAL),
            "(kept told lines after a refusal): expected the reason as the number {key}, not its text"
        );
        // Plain digits that fit an `i64`: parsing and printing gives them back.
        assert_eq!(
            key.parse::<i64>().map(|number| number.to_string()),
            Ok(key.clone()),
            "(reason key {key}): expected a TOML integer"
        );
        let other = reason_key("(driver): expected ADL_OK (0) | received: -5");
        assert_ne!(key, other, "(reason keys of two refusals): expected them to differ");
    }

    #[test]
    fn an_entry_that_would_need_an_escape_is_left_out_of_the_file() {
        const ODD: &str = "gpu.\"odd\"";
        let mut fixture = refusing_fixture(REFUSAL);
        fixture.tuner.state().backend.devices.push(TunedDevice { key: ODD.into(), ..card() });
        fixture.tuner.state().backend.failing.insert(ODD.into(), REFUSAL.into());
        let odd = TuningSetting { device: ODD.into(), ..setting(&[("power-limit", -20)]) };
        fixture.tuning.set_settings(vec![setting(&[("power-limit", -20)]), odd], fixture.now);
        fixture.pass(0);
        assert_eq!(
            fixture.told(),
            [
                failure_line(REFUSAL),
                told_line(
                    ODD,
                    HistoryKind::Failed,
                    format!("The values couldn't be set: {REFUSAL}")
                ),
            ],
            "(both cards refused): expected a line for each"
        );
        assert_eq!(
            fixture.kept_told_text(),
            kept_failure_entry(REFUSAL),
            "(kept told lines): expected only the card with a plain key"
        );
    }

    #[test]
    fn a_fingerprint_tells_values_and_the_setting_being_on_apart() {
        let base = fingerprint(&setting(&[("power-limit", -20), ("core-p7-voltage", 800)]));
        let others = [
            fingerprint(&setting(&[("power-limit", -21), ("core-p7-voltage", 800)])),
            fingerprint(&setting(&[("power-limit", -20)])),
            fingerprint(&TuningSetting {
                enabled: false,
                ..setting(&[("power-limit", -20), ("core-p7-voltage", 800)])
            }),
        ];
        for other in &others {
            assert_ne!(
                *other, base,
                "(fingerprints): expected {other:?} to differ from {base:?} | received: equal"
            );
        }
        let reordered = fingerprint(&setting(&[("core-p7-voltage", 800), ("power-limit", -20)]));
        assert_eq!(reordered, base, "(same values listed in another order)");
    }

    #[test]
    fn told_lines_are_files_that_come_and_go() {
        let scratch = TempDir::created("tuning", "told");
        let mut mark = FileApplyMark::in_directory(scratch.path().to_owned());
        assert_eq!(mark.told(), "", "(directory with no file)");

        let told = "[[give-ups]]\ndevice = \"d\"\nsetting = \"on\"\n\n";
        mark.remember_told(told);
        let file = scratch.path().join(TOLD_FILE);
        assert!(file.is_file(), "(told file): expected {file:?} to exist | received: nothing");
        assert!(
            !scratch.path().join("tuning-told.tmp").exists(),
            "(told file): expected no temporary file left | received: one"
        );
        let reader = FileApplyMark::in_directory(scratch.path().to_owned());
        assert_eq!(reader.told(), told, "(seen by another handle, as after a restart)");

        mark.remember_told("");
        assert!(
            !file.exists(),
            "(told file): expected it removed when nothing is told | received: it exists"
        );
        mark.remember_told("");
    }

    #[test]
    fn the_cards_seen_are_a_file_that_comes_and_goes() {
        let scratch = TempDir::created("tuning", "cards");
        let mut mark = FileApplyMark::in_directory(scratch.path().to_owned());
        assert_eq!(mark.cards(), "", "(directory with no file)");

        let cards = "\"gpu.amd-699f\" = \"gpu.amd-699f.bus-3\"\n";
        mark.remember_cards(cards);
        let file = scratch.path().join(CARDS_FILE);
        assert!(file.is_file(), "(cards file): expected {file:?} to exist | received: nothing");
        let reader = FileApplyMark::in_directory(scratch.path().to_owned());
        assert_eq!(reader.cards(), cards, "(seen by another handle, as after a restart)");

        mark.remember_cards("");
        assert!(
            !file.exists(),
            "(cards file): expected it removed when nothing is kept | received: it exists"
        );
        mark.remember_cards("");
    }

    #[test]
    fn the_mark_is_a_file_that_comes_and_goes() {
        let directory = TempDir::created("tuning", "mark");
        let mut mark = FileApplyMark::in_directory(directory.path().to_owned());
        assert_mark_is(&mark, false, "in a directory that has none");
        mark.set();
        assert_mark_is(&mark, true, "after being set");
        let file = directory.path().join(APPLY_MARK_FILE);
        assert!(file.is_file(), "(mark file): expected {file:?} to exist | received: nothing");
        let reader = FileApplyMark::in_directory(directory.path().to_owned());
        assert_mark_is(&reader, true, "seen by another handle, as after a restart");
        mark.clear();
        mark.clear();
        assert_mark_is(&mark, false, "after being cleared twice");
    }

    #[test]
    fn removal_resets_exactly_the_devices_with_a_setting_in_effect() {
        let off = TuningSetting { device: "gpu.off".into(), enabled: false, ..setting(&[]) };
        assert_eq!(reset_job(&[]), None, "(no setting): expected no reset job");
        assert_eq!(
            reset_job(std::slice::from_ref(&off)),
            None,
            "(only a setting turned off): expected no reset job"
        );
        let job = reset_job(&[setting(&[("power-limit", -20)]), off]);
        assert_eq!(
            job,
            Some(TuneJob { apply: Vec::new(), reset: vec![CARD.into()] }),
            "(one setting in effect, one off): expected a reset of the one in effect"
        );
    }

    #[test]
    fn a_device_differs_by_a_listed_value_a_default_or_an_unknown_control() {
        let device = card();
        assert!(!differs(&device, &setting(&[])), "all at their defaults, nothing listed");
        assert!(
            differs(&device, &setting(&[("power-limit", -20)])),
            "(a listed value away from the current one): expected a difference | received: none"
        );
        let mut moved = card();
        moved.controls[1].current = 900;
        assert!(differs(&moved, &setting(&[])), "a default that is not in place");
        assert!(
            !differs(&moved, &setting(&[("core-p7-voltage", 900)])),
            "(a listed value the control holds): expected no difference | received: one"
        );
        assert!(
            differs(&device, &setting(&[("fan-max-speed", 3000)])),
            "(a listed control the device lacks): expected a difference | received: none"
        );
    }
}
