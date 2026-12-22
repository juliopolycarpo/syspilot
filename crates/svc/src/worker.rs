//! The service's side of the sensor worker.
//!
//! Reading sensors pulls in Windows components that cost several megabytes
//! and never give them back, and it talks to buses and a driver that can
//! stall. The service therefore never reads hardware itself. While someone
//! needs values it runs the worker executable, asks it for a sample once a
//! second, and lets it exit when nobody is looking. An idle service stays
//! small, and a stuck device can only stall the worker.
//!
//! The protocol is in [`syspilot_proto::worker`].

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

use syspilot_hw::{Provider, SensorSpec};
use syspilot_proto::frame::{read_frame, write_frame};
use syspilot_proto::message::{DriverState, FanRuntime, FanStatus, Feature, SystemInfo};
use syspilot_proto::sensor::SensorList;
use syspilot_proto::win::OwnedHandle;
use syspilot_proto::worker::{
    FANS_REQUEST, FanPlan, Probed, RESUME_REQUEST, SAMPLE_REQUEST, SUSPEND_REQUEST,
    WORKER_EXECUTABLE, WorkerFrame,
};

use crate::hardware::{DriverReport, Hardware, LookEnded};

/// How long a worker may take to probe the machine. A probe takes tens of
/// milliseconds, so this only bounds a device that never answers.
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);
/// How long a worker may take to answer a sample request. The service's
/// event loop waits for it, so this bounds what a stuck device can cost.
const SAMPLE_TIMEOUT: Duration = Duration::from_millis(750);
/// How long a worker gets to exit by itself before it is terminated.
const EXIT_GRACE: Duration = Duration::from_secs(2);
/// How long a terminated worker may take to be gone before it is left to
/// [`KILLED_WORKERS`]. The event loop waits for it too.
const KILL_GRACE: Duration = Duration::from_millis(250);
/// How long after a worker failed a new one is started. Long enough for a
/// machine that is resuming or overloaded to settle.
const RESTART_DELAY: Duration = Duration::from_secs(5);
/// The wait doubles after each restart that fails, up to this.
const RESTART_DELAY_LIMIT: Duration = Duration::from_secs(60);

/// Starts `executable` from the service's own directory with piped standard
/// input and output, no error output and no window. It is addressed by its
/// full path, never searched for, so nothing else can be run in its place.
pub(crate) fn spawn_sibling(executable: &str) -> io::Result<(Child, ChildStdin, ChildStdout)> {
    spawn_piped(&sibling_path(executable)?, executable)
}

/// The full path of `executable` in the service's own directory.
pub(crate) fn sibling_path(executable: &str) -> io::Result<PathBuf> {
    Ok(std::env::current_exe()?.with_file_name(executable))
}

/// Starts the program at `path` as [`spawn_sibling`] describes. `name` is
/// what an error calls it.
fn spawn_piped(path: &Path, name: &str) -> io::Result<(Child, ChildStdin, ChildStdout)> {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
    let mut process = Command::new(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        // A console service must not flash a window.
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()?;
    match process.stdin.take().zip(process.stdout.take()) {
        Some((input, output)) => Ok((process, input, output)),
        None => {
            let _ = process.kill();
            Err(io::Error::other(format!("{name} has no standard streams")))
        }
    }
}

/// A job object that ends every process in it once its last handle closes,
/// which a process's end closes too, however the process ended: a crash, or
/// a stop the service did not finish.
pub(crate) struct KillOnCloseJob(OwnedHandle);

impl KillOnCloseJob {
    pub(crate) fn new() -> io::Result<Self> {
        use windows_sys::Win32::System::JobObjects::{
            CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };
        // SAFETY: null attributes and name create an anonymous job.
        let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        // SAFETY: `CreateJobObjectW` returned `job` to this caller alone, or null
        // on failure, which `new` refuses.
        let job = unsafe { OwnedHandle::new(job) }?;
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: `limits` matches the information class and outlives the
        // call; the size passed is its size.
        let set = unsafe {
            SetInformationJobObject(
                job.raw(),
                JobObjectExtendedLimitInformation,
                std::ptr::from_ref(&limits).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if set == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(job))
    }

    /// The job's handle, for queries that `KillOnCloseJob` has no method for.
    #[cfg(test)]
    pub(crate) fn raw(&self) -> windows_sys::Win32::Foundation::HANDLE {
        self.0.raw()
    }

    /// Puts `process` in the job; what it starts from then on is in it too.
    pub(crate) fn hold(&self, process: &Child) -> io::Result<()> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
        // SAFETY: both handles are valid for the duration of the call.
        if unsafe { AssignProcessToJobObject(self.0.raw(), process.as_raw_handle()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// The service's job for its workers. It is never dropped: it closes when the
/// service's process ends, after the workers got their grace to exit.
fn service_job() -> io::Result<&'static KillOnCloseJob> {
    static JOB: OnceLock<Result<KillOnCloseJob, String>> = OnceLock::new();
    JOB.get_or_init(|| KillOnCloseJob::new().map_err(|error| error.to_string()))
        .as_ref()
        .map_err(|error| io::Error::other(error.clone()))
}

/// Starts the program at `path` as [`spawn_sibling`] does, in `job`.
///
/// The process runs for the moment between its start and its assignment
/// outside the job. That is fine for the sensor worker, which starts no
/// process of its own, so nothing can slip out of the job; creating it
/// suspended would need its primary thread's handle, which `std` does not
/// hand out. A process that can't be held is ended: it would outlive the
/// service.
fn spawn_in_job(
    path: &Path,
    name: &str,
    job: &KillOnCloseJob,
) -> io::Result<(Child, ChildStdin, ChildStdout)> {
    let (mut process, input, output) = spawn_piped(path, name)?;
    if let Err(error) = job.hold(&process) {
        let _ = process.kill();
        let _ = process.wait();
        return Err(io::Error::other(format!(
            "(job of the service): expected {name} to join it | received: {error}"
        )));
    }
    Ok((process, input, output))
}

/// Waits until `process` has ended, at most `time`, without polling.
/// Returns whether it ended.
pub(crate) fn ended_within(process: &Child, time: Duration) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
    use windows_sys::Win32::System::Threading::{INFINITE, WaitForSingleObject};
    // Below `INFINITE`, which would wait for good.
    let milliseconds = u32::try_from(time.as_millis()).unwrap_or(INFINITE - 1).min(INFINITE - 1);
    // SAFETY: the handle is the child's, valid for as long as `process` is.
    unsafe { WaitForSingleObject(process.as_raw_handle(), milliseconds) == WAIT_OBJECT_0 }
}

/// Children that were terminated and not seen to have ended.
///
/// `TerminateProcess` doesn't complete while the process has a driver call
/// pending. Waiting for that could take forever, and starting another child
/// meanwhile would have two of them on the same bus or card, so what starts
/// the next one asks [`KilledChildren::settle`] first.
#[derive(Default)]
pub(crate) struct KilledChildren(Mutex<Vec<Child>>);

impl KilledChildren {
    const fn new() -> Self {
        Self(Mutex::new(Vec::new()))
    }

    fn children(&self) -> MutexGuard<'_, Vec<Child>> {
        // What the list holds stays consistent whichever thread panicked.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Remembers `child`, which was terminated and may still run.
    pub(crate) fn keep(&self, child: Child) {
        self.children().push(child);
    }

    /// Forgets the children that have ended, waiting up to `grace` for each,
    /// and fails if one still runs. `name` is what the failure calls them.
    pub(crate) fn settle(&self, name: &str, grace: Duration) -> Result<(), String> {
        let mut children = self.children();
        children.retain(|child| !ended_within(child, grace));
        if children.is_empty() {
            return Ok(());
        }
        Err(format!(
            "({name}): expected the last {name} ended before another starts | received: it is \
             still running after it was told to end"
        ))
    }

    /// How many children are remembered.
    #[cfg(test)]
    pub(crate) fn count(&self) -> usize {
        self.children().len()
    }
}

/// The sensor workers that outlasted their termination.
static KILLED_WORKERS: KilledChildren = KilledChildren::new();

/// Waits up to `exit_grace` for `process` to exit by itself, then has `kill`
/// terminate it. One that still runs `kill_grace` later is left to `killed`:
/// the event loop runs this, and must not wait for a driver.
fn end_process(
    mut process: Child,
    exit_grace: Duration,
    kill: impl FnOnce(&mut Child),
    kill_grace: Duration,
    killed: &KilledChildren,
) {
    if ended_within(&process, exit_grace) {
        return;
    }
    kill(&mut process);
    if !ended_within(&process, kill_grace) {
        killed.keep(process);
    }
}

/// The two ends of a started worker.
pub struct WorkerLink {
    /// Where sample requests are written. Dropping it ends the worker.
    pub requests: Box<dyn Write + Send>,
    /// Where the worker's frames arrive.
    pub frames: Box<dyn Read + Send>,
    /// The process, when the worker is one.
    pub process: Option<Child>,
}

/// Starts workers.
pub trait WorkerSpawner: Send + Sync {
    /// Starts one worker.
    fn spawn(&self) -> io::Result<WorkerLink>;
}

/// Starts the worker executable that sits next to the service's (see
/// [`spawn_sibling`]).
pub struct ProcessSpawner;

impl WorkerSpawner for ProcessSpawner {
    fn spawn(&self) -> io::Result<WorkerLink> {
        KILLED_WORKERS.settle("sensor worker", Duration::ZERO).map_err(io::Error::other)?;
        // In the service's job: a worker stuck in a bus or driver read does
        // not see its input close, and must not outlive a service that ended
        // without stopping it, or the next one would share the bus with it.
        let path = sibling_path(WORKER_EXECUTABLE)?;
        let (process, requests, frames) = spawn_in_job(&path, WORKER_EXECUTABLE, service_job()?)?;
        Ok(WorkerLink {
            requests: Box::new(requests),
            frames: Box::new(frames),
            process: Some(process),
        })
    }
}

/// What the service wants of the fans and what the controller last said,
/// shared by [`WorkerHardware`] (which is told) and the worker that is
/// currently live (which carries it out and reports).
#[derive(Default)]
struct FanLink {
    /// The curves to follow. `None` until the service first has any.
    plan: Option<FanPlan>,
    /// Counts plans, so that a worker knows whether it has the latest.
    serial: u64,
    /// The machine is asleep or about to be: the controller lets go.
    suspended: bool,
    /// The controller's last report. Empty when no worker is live, which
    /// reads as "the BIOS holds every channel".
    runtime: Vec<FanRuntime>,
    /// The live worker's features, once a sensor's reads kept failing. `None`
    /// means the report's stand.
    features: Option<Vec<Feature>>,
    /// `features` changed since the service last asked.
    features_changed: bool,
    /// The input of the worker that is sampling, so that a plan or a sleep
    /// reaches it at once and not with the next sample. Weak: the worker
    /// owns its input, and ending it must close the pipe.
    pipe: Weak<Mutex<WorkerPipe>>,
}

impl FanLink {
    /// Drops what the live worker said: it failed or sampling stopped.
    fn forget_worker(&mut self) {
        self.runtime.clear();
        self.features_changed |= self.features.take().is_some();
    }
}

type SharedFans = Arc<Mutex<FanLink>>;

fn fans_of(shared: &SharedFans) -> MutexGuard<'_, FanLink> {
    // What the link holds stays consistent whichever thread panicked.
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The input of one worker and what that worker was already told about the
/// fans; a new worker has been told nothing.
///
/// Lock order: the link first and only briefly, never while holding this.
struct WorkerPipe {
    writer: Box<dyn Write + Send>,
    sent_serial: u64,
    sent_suspended: bool,
}

fn pipe_of(pipe: &Mutex<WorkerPipe>) -> MutexGuard<'_, WorkerPipe> {
    pipe.lock().unwrap_or_else(PoisonError::into_inner)
}

impl WorkerPipe {
    fn send(&mut self, bytes: &[u8]) -> Option<()> {
        self.writer.write_all(bytes).and_then(|()| self.writer.flush()).ok()
    }

    /// Tells the worker about a newer plan and a change of sleep, if any.
    /// `None` when the worker cannot be written to.
    fn push_fans(&mut self, shared: &SharedFans) -> Option<()> {
        let (plan, serial, suspended) = {
            let link = fans_of(shared);
            let news = (link.serial != self.sent_serial).then(|| link.plan.clone()).flatten();
            (news, link.serial, link.suspended)
        };
        if let Some(plan) = plan {
            // The byte and the frame go out in one write.
            let mut bytes = vec![FANS_REQUEST];
            write_frame(&mut bytes, &plan).ok()?;
            self.send(&bytes)?;
        }
        self.sent_serial = serial;
        if suspended != self.sent_suspended {
            self.send(&[if suspended { SUSPEND_REQUEST } else { RESUME_REQUEST }])?;
            self.sent_suspended = suspended;
        }
        Some(())
    }
}

/// A running worker as the service holds it.
struct Worker {
    /// `None` once the worker was told to end.
    requests: Option<Arc<Mutex<WorkerPipe>>>,
    /// Frames, read by a thread so that waiting for one can time out.
    frames: Receiver<WorkerFrame>,
    process: Option<Child>,
    fans: SharedFans,
}

impl Worker {
    /// Starts the thread that reads the worker's frames. `probed` is called
    /// once, after the worker's report is queued or, when it never comes,
    /// after its output has closed; nothing after that calls it.
    fn start(link: WorkerLink, fans: SharedFans, probed: LookEnded) -> Self {
        let (sender, frames) = mpsc::channel();
        let mut source = link.frames;
        // Ends when the worker closes its output or the receiver is gone.
        std::thread::spawn(move || {
            let mut reported = false;
            while let Ok(frame) = read_frame::<_, WorkerFrame>(&mut source) {
                let is_report = matches!(frame, WorkerFrame::Probed(_));
                if sender.send(frame).is_err() {
                    break;
                }
                if is_report && !reported {
                    reported = true;
                    probed();
                }
            }
            // The receiver sees the end of the stream only once the sender
            // is gone, so it goes before the call that has it look.
            drop(sender);
            if !reported {
                probed();
            }
        });
        let pipe = WorkerPipe { writer: link.requests, sent_serial: 0, sent_suspended: false };
        Self { requests: Some(Arc::new(Mutex::new(pipe))), frames, process: link.process, fans }
    }

    /// Waits for the worker's report of what it found.
    fn probed(&mut self) -> Result<Probed, String> {
        match self.frames.recv_timeout(PROBE_TIMEOUT) {
            Ok(WorkerFrame::Probed(probed)) => Ok(*probed),
            Ok(_) => {
                Err("(sensor worker): expected its report first | received: another frame".into())
            }
            Err(RecvTimeoutError::Timeout) => Err(format!(
                "(sensor worker): expected a report within {} s | received: nothing",
                PROBE_TIMEOUT.as_secs()
            )),
            Err(RecvTimeoutError::Disconnected) => {
                Err("(sensor worker): expected a report | received: the worker ended".into())
            }
        }
    }

    /// The worker's report if it has arrived, without waiting. `Some(None)`
    /// means the worker will never send one.
    fn probed_by_now(&mut self) -> Option<Option<Probed>> {
        match self.frames.try_recv() {
            Ok(WorkerFrame::Probed(probed)) => Some(Some(*probed)),
            Ok(_) | Err(TryRecvError::Disconnected) => Some(None),
            Err(TryRecvError::Empty) => None,
        }
    }

    /// Asks for one sample. `None` when the worker is gone or takes longer
    /// than `timeout`. The fan plan and the controller's reports travel
    /// along: the plan goes first, and a report that arrives before the
    /// answer is kept.
    fn sample(&mut self, timeout: Duration) -> Option<Vec<Option<f64>>> {
        let pipe = self.requests.clone()?;
        // A worker that samples is the one a plan or a sleep must reach.
        fans_of(&self.fans).pipe = Arc::downgrade(&pipe);
        {
            let mut pipe = pipe_of(&pipe);
            pipe.push_fans(&self.fans)?;
            pipe.send(&[SAMPLE_REQUEST])?;
        }
        let deadline = Instant::now() + timeout;
        loop {
            let wait = deadline.saturating_duration_since(Instant::now());
            match self.frames.recv_timeout(wait) {
                Ok(WorkerFrame::Sample(values)) => return Some(values),
                Ok(WorkerFrame::Fans(runtime)) => fans_of(&self.fans).runtime = runtime,
                Ok(WorkerFrame::Features(features)) => {
                    let mut link = fans_of(&self.fans);
                    link.features = Some(features);
                    link.features_changed = true;
                }
                Ok(WorkerFrame::Probed(_)) | Err(_) => return None,
            }
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // The end of its input is the worker's signal to finish what it is
        // doing and exit, which lets it leave buses and devices tidy.
        self.requests = None;
        if let Some(process) = self.process.take() {
            let kill = |process: &mut Child| {
                let _ = process.kill();
            };
            end_process(process, EXIT_GRACE, kill, KILL_GRACE, &KILLED_WORKERS);
        }
    }
}

/// Where a provider stands with its worker.
enum Link {
    /// The worker answers.
    Live(Worker),
    /// The worker failed. A new one is started at `retry_at`; if that one
    /// fails too, the next wait is `delay`.
    Down { retry_at: Instant, delay: Duration },
    /// A new worker was started and is probing the machine. Nobody waits
    /// for it: each sample only looks whether its report has arrived.
    Restarting { worker: Worker, since: Instant, delay: Duration },
}

/// The sensor specs a sensor list describes, in its order.
fn specs_of(sensors: &SensorList) -> Vec<SensorSpec> {
    sensors
        .sensors
        .iter()
        .filter_map(|sensor| {
            let device = sensors.devices.get(sensor.device as usize)?;
            Some(SensorSpec {
                device: device.name.clone(),
                class: device.class,
                key: sensor.key.clone(),
                label: sensor.label.clone(),
                kind: sensor.kind,
            })
        })
        .collect()
}

/// Where the values a worker answers with go in the provider's sensors.
///
/// The provider's list is fixed for as long as the hub holds it, but what a
/// probe finds is not: an adapter that connected or a volume that came up
/// since changes the list, and so does a chip channel whose register read as
/// implausible at the time. A replacement worker is therefore matched to the
/// provider's list by sensor, not by position.
#[derive(Debug, PartialEq)]
struct Placement {
    /// How many values the worker answers with: one per sensor it lists.
    reported: usize,
    /// For each of the provider's sensors, the position of its value in the
    /// answer, or `None` when the worker no longer lists it.
    slots: Vec<Option<usize>>,
}

impl Placement {
    /// The worker lists the provider's sensors, in its order.
    fn identity(count: usize) -> Self {
        Self { reported: count, slots: (0..count).map(Some).collect() }
    }

    /// For a worker that lists `reported`, the provider's sensors being
    /// `listed`. A sensor is the same when its whole spec is.
    fn between(listed: &[SensorSpec], reported: &[SensorSpec]) -> Self {
        let slots =
            listed.iter().map(|spec| reported.iter().position(|other| other == spec)).collect();
        Self { reported: reported.len(), slots }
    }

    /// The provider's values for an answer. `None` when the answer doesn't
    /// have one value per sensor the worker lists: they would land on the
    /// wrong sensors.
    fn place(&self, answer: &[Option<f64>]) -> Option<Vec<Option<f64>>> {
        if answer.len() != self.reported {
            return None;
        }
        Some(self.slots.iter().map(|slot| slot.and_then(|position| answer[position])).collect())
    }
}

/// The worker's sensors, presented to the service's hub as one provider.
struct WorkerProvider {
    link: Link,
    spawner: Arc<dyn WorkerSpawner>,
    /// Wait before the first restart; doubled after each failed one.
    restart_delay: Duration,
    /// How long a sample waits for the worker's answer.
    sample_timeout: Duration,
    specs: Vec<SensorSpec>,
    /// How the live worker's answer maps onto `specs`.
    placement: Placement,
    needs_driver: Vec<bool>,
    fans: SharedFans,
}

impl WorkerProvider {
    /// Presents `sensors`, read by the worker `link` holds or will start.
    fn new(
        link: Link,
        sensors: &SensorList,
        spawner: Arc<dyn WorkerSpawner>,
        restart_delay: Duration,
        sample_timeout: Duration,
        fans: SharedFans,
    ) -> Self {
        let needs_driver = sensors.sensors.iter().map(|sensor| sensor.driver).collect();
        let specs = specs_of(sensors);
        Self {
            link,
            spawner,
            restart_delay,
            sample_timeout,
            placement: Placement::identity(specs.len()),
            specs,
            needs_driver,
            fans,
        }
    }

    /// The state after a failure: no worker, and a restart after `delay`.
    fn down(delay: Duration) -> Link {
        Link::Down { retry_at: Instant::now() + delay, delay: (delay * 2).min(RESTART_DELAY_LIMIT) }
    }

    /// Asks `worker` for a sample. The worker stays live only when it answers
    /// with one value per sensor it lists; otherwise it is replaced after
    /// `delay`. A worker kept after a missed answer would still owe it: the
    /// late frame waits in the channel and answers the next request, which
    /// leaves every later sample one request old.
    fn sampled(&self, mut worker: Worker, delay: Duration) -> (Link, Option<Vec<Option<f64>>>) {
        match worker.sample(self.sample_timeout).and_then(|answer| self.placement.place(&answer)) {
            Some(values) => (Link::Live(worker), Some(values)),
            None => {
                // The worker hands the fans back when it ends; what it
                // last reported is no longer true.
                fans_of(&self.fans).forget_worker();
                (Self::down(delay), None)
            }
        }
    }

    /// One step with the worker: its values, or `None` while there are none.
    /// Only a live worker is ever waited for, and only once: after a missed
    /// answer it is replaced, so a stuck device costs one stall per restart.
    fn step(&mut self) -> Option<Vec<Option<f64>>> {
        let link = std::mem::replace(&mut self.link, Self::down(self.restart_delay));
        let (link, values) = match link {
            Link::Live(worker) => self.sampled(worker, self.restart_delay),
            Link::Down { retry_at, delay } if Instant::now() >= retry_at => {
                match self.spawner.spawn() {
                    Ok(link) => {
                        let worker = Worker::start(link, self.fans.clone(), nobody_to_tell());
                        (Link::Restarting { worker, since: Instant::now(), delay }, None)
                    }
                    Err(_) => (Self::down(delay), None),
                }
            }
            Link::Down { retry_at, delay } => (Link::Down { retry_at, delay }, None),
            Link::Restarting { mut worker, since, delay } => match worker.probed_by_now() {
                // Whatever it found, it is kept: its first sample carries
                // the fan plan, which hands back a channel a killed worker
                // left in manual mode. Its list may differ from the one the
                // hub holds, so its values are placed by sensor.
                Some(Some(probed)) => {
                    self.placement = Placement::between(&self.specs, &specs_of(&probed.sensors));
                    self.sampled(worker, delay)
                }
                Some(None) => (Self::down(delay), None),
                None if since.elapsed() > PROBE_TIMEOUT => (Self::down(delay), None),
                None => (Link::Restarting { worker, since, delay }, None),
            },
        };
        self.link = link;
        // `sampled` is the only source of values and hands out one per sensor.
        values
    }
}

impl Provider for WorkerProvider {
    fn sensors(&self) -> Vec<SensorSpec> {
        self.specs.clone()
    }

    fn sample(&mut self, out: &mut Vec<Option<f64>>) {
        match self.step() {
            Some(values) => out.extend(values),
            None => out.extend(std::iter::repeat_n(None, self.specs.len())),
        }
    }

    fn sensor_needs_driver(&self, index: usize) -> bool {
        self.needs_driver.get(index).copied().unwrap_or(false)
    }
}

impl Drop for WorkerProvider {
    fn drop(&mut self) {
        // Sampling stopped: the worker ends and with it the controller, and
        // nothing is left that could see a sensor read again.
        fans_of(&self.fans).forget_worker();
    }
}

/// The machine's hardware, reached through workers.
pub struct WorkerHardware {
    spawner: Arc<dyn WorkerSpawner>,
    /// Wait before a failed worker is replaced; see [`WorkerProvider`].
    restart_delay: Duration,
    /// How long a sample waits for the worker's answer.
    sample_timeout: Duration,
    /// How long a worker started without waiting may take to report.
    probe_timeout: Duration,
    /// Reads the installed driver version without opening the driver. A
    /// change means the last report is out of date.
    installed_driver: fn() -> Option<String>,
    /// The last report, with the installed driver version it was made under.
    report: Option<(Option<String>, Probed)>,
    /// A worker that was started without waiting and has not reported yet.
    probing: Option<(Worker, Instant)>,
    /// A worker that has reported and can become the next providers.
    ready: Option<(Worker, Probed)>,
    /// The last worker started without waiting failed. Kept until
    /// [`Hardware::providers`] is asked, so that it answers "none" instead
    /// of trying again while the caller waits.
    failed: bool,
    /// What the service wants of the fans and what the controller said.
    fans: SharedFans,
    /// Called when a worker started without waiting has reported or ended.
    look_ended: LookEnded,
}

/// A worker's end-of-look call for one that is waited for in place.
fn nobody_to_tell() -> LookEnded {
    Arc::new(|| {})
}

impl WorkerHardware {
    /// Hardware read by workers from `spawner`.
    pub fn new(spawner: Arc<dyn WorkerSpawner>, installed_driver: fn() -> Option<String>) -> Self {
        Self {
            spawner,
            restart_delay: RESTART_DELAY,
            sample_timeout: SAMPLE_TIMEOUT,
            probe_timeout: PROBE_TIMEOUT,
            installed_driver,
            report: None,
            probing: None,
            ready: None,
            failed: false,
            fans: SharedFans::default(),
            look_ended: nobody_to_tell(),
        }
    }

    /// Whether the stored report still describes the machine.
    fn report_is_current(&self) -> bool {
        let installed = (self.installed_driver)();
        self.report.as_ref().is_some_and(|(seen, _)| *seen == installed)
    }

    /// Looks whether the worker started by [`Self::probe_without_waiting`]
    /// has reported. Returns whether it is still being waited for.
    fn still_probing(&mut self) -> bool {
        let Some((mut worker, since)) = self.probing.take() else { return false };
        match worker.probed_by_now() {
            Some(Some(probed)) => {
                self.remember(Ok(probed.clone()));
                self.ready = Some((worker, probed));
            }
            Some(None) => {
                self.fail("(sensor worker): expected a report | received: the worker ended")
            }
            None if since.elapsed() >= self.probe_timeout => {
                self.fail("(sensor worker): expected a report in time | received: nothing");
            }
            None => {
                self.probing = Some((worker, since));
                return true;
            }
        }
        false
    }

    fn fail(&mut self, problem: &str) {
        self.remember(Err(problem.to_owned()));
        self.failed = true;
    }

    /// Starts a worker and returns at once. Returns whether one is now on
    /// its way; `false` means it could not be started, which is remembered
    /// like any failed look.
    fn probe_without_waiting(&mut self) -> bool {
        match self.spawner.spawn() {
            Ok(link) => {
                let worker = Worker::start(link, self.fans.clone(), self.look_ended.clone());
                self.probing = Some((worker, Instant::now()));
                true
            }
            Err(error) => {
                self.fail(&format!("The sensor worker couldn't be started: {error}"));
                false
            }
        }
    }

    /// The real machine.
    pub fn machine() -> Self {
        Self::new(Arc::new(ProcessSpawner), syspilot_hw::driver::installed_version)
    }

    fn start(&mut self) -> Result<(Worker, Probed), String> {
        let link = self
            .spawner
            .spawn()
            .map_err(|error| format!("The sensor worker couldn't be started: {error}"))?;
        // Waited for right here: nobody needs telling.
        let mut worker = Worker::start(link, self.fans.clone(), nobody_to_tell());
        let probed = worker.probed()?;
        Ok((worker, probed))
    }

    /// Sends what is new to the live worker's input, if there is one. A
    /// worker that cannot be written to is dealt with by its next sample.
    fn push_to(&self, pipe: Option<Arc<Mutex<WorkerPipe>>>) {
        if let Some(pipe) = pipe {
            let _ = pipe_of(&pipe).push_fans(&self.fans);
        }
    }

    /// The last report, if it still describes the machine and lists sensors.
    fn known_sensors(&self) -> Option<&SensorList> {
        let (_, probed) = self.report.as_ref().filter(|_| self.report_is_current())?;
        (!probed.sensors.sensors.is_empty()).then_some(&probed.sensors)
    }

    /// The providers when no worker could be had: the sensors last reported,
    /// for which one is started later, as after a worker that failed. A start
    /// can fail for a while, as it does until a stuck worker is gone. None
    /// when no sensor is known.
    fn providers_to_come(&self) -> Vec<Box<dyn Provider>> {
        self.known_sensors().map_or_else(Vec::new, |sensors| {
            vec![self.provider(WorkerProvider::down(self.restart_delay), sensors)]
        })
    }

    fn provider(&self, link: Link, sensors: &SensorList) -> Box<dyn Provider> {
        Box::new(WorkerProvider::new(
            link,
            sensors,
            self.spawner.clone(),
            self.restart_delay,
            self.sample_timeout,
            self.fans.clone(),
        ))
    }

    /// Stores a report, or the fact that none could be made. Either way
    /// the next question is answered from memory until the driver changes.
    /// A failure doesn't replace a report that lists sensors: the machine
    /// still has them.
    fn remember(&mut self, outcome: Result<Probed, String>) {
        if outcome.is_err() && self.known_sensors().is_some() {
            return;
        }
        let installed = (self.installed_driver)();
        let probed = outcome.unwrap_or_else(|error| {
            Probed::nothing(match &installed {
                Some(_) => DriverState::Failed { error },
                None => DriverState::Missing,
            })
        });
        self.report = Some((installed, probed));
    }

    /// The current report, made by a short-lived worker if there is none
    /// or the installed driver changed since.
    fn report(&mut self) -> &Probed {
        if !self.report_is_current() {
            // The worker is dropped right after reporting, which ends it.
            let outcome = self.start().map(|(_worker, probed)| probed);
            self.remember(outcome);
        }
        // `remember` stored one above if there was none.
        &self.report.get_or_insert_with(|| (None, Probed::nothing(DriverState::Missing))).1
    }
}

impl Hardware for WorkerHardware {
    fn driver(&mut self) -> DriverReport {
        let report = self.report();
        let (state, mut features) = (report.driver.clone(), report.features.clone());
        if let Some(read) = &fans_of(&self.fans).features {
            features.clone_from(read);
        }
        DriverReport { state, features }
    }

    fn take_features_changed(&mut self) -> bool {
        std::mem::take(&mut fans_of(&self.fans).features_changed)
    }

    fn report_pending(&mut self) -> bool {
        self.still_probing() || (!self.report_is_current() && self.probe_without_waiting())
    }

    fn providers_pending(&mut self) -> bool {
        if self.still_probing() {
            return true;
        }
        self.ready.is_none() && !self.failed && self.probe_without_waiting()
    }

    fn notify_when_look_ends(&mut self, notify: LookEnded) {
        self.look_ended = notify;
    }

    /// A worker that never reports is given up on at the probe timeout; no
    /// call tells of that, so the loop is woken for it.
    fn look_deadline(&self, now: Instant) -> Option<Duration> {
        let (_, since) = self.probing.as_ref()?;
        Some((*since + self.probe_timeout).saturating_duration_since(now))
    }

    fn release(&mut self) {
        // A worker that has reported but was not looked at yet is still in
        // `probing`: collect it first, or dropping `ready` would miss it.
        // One that is still probing is not dropped here, which would wait
        // for it to leave the probe or kill it in the middle; it ends when
        // the call that tells of its report has the loop release again.
        if !self.still_probing() {
            // Dropping the worker ends it.
            self.ready = None;
            // A failure nobody was waiting for is no reason to answer the
            // next client with "none"; the report remembers it.
            self.failed = false;
        }
    }

    fn providers(&mut self) -> Vec<Box<dyn Provider>> {
        if std::mem::take(&mut self.failed) {
            return self.providers_to_come();
        }
        // A worker that already reported, or else one that is waited for.
        let started = match self.ready.take() {
            Some(ready) => Ok(ready),
            None => self.start(),
        };
        match started {
            Ok((worker, probed)) => {
                let providers = if probed.sensors.sensors.is_empty() {
                    Vec::new()
                } else {
                    vec![self.provider(Link::Live(worker), &probed.sensors)]
                };
                self.remember(Ok(probed));
                providers
            }
            Err(error) => {
                self.remember(Err(error));
                self.providers_to_come()
            }
        }
    }

    fn system_info(&mut self) -> SystemInfo {
        self.report().system.clone()
    }

    fn fan_layout(&mut self) -> FanStatus {
        self.report().fans.clone()
    }

    fn known_fan_layout(&mut self) -> Option<FanStatus> {
        let current = self.report_is_current();
        self.report.as_ref().filter(|_| current).map(|(_, probed)| probed.fans.clone())
    }

    fn set_fan_plan(&mut self, plan: FanPlan) {
        let pipe = {
            let mut link = fans_of(&self.fans);
            link.plan = Some(plan);
            link.serial += 1;
            link.pipe.upgrade()
        };
        self.push_to(pipe);
    }

    fn with_fan_runtime(&mut self, visit: &mut dyn FnMut(&[FanRuntime])) {
        // Under the link's lock, which the worker's reader takes to store a
        // report: `visit` only compares.
        visit(&fans_of(&self.fans).runtime);
    }

    fn set_fans_suspended(&mut self, suspended: bool) {
        let pipe = {
            let mut link = fans_of(&self.fans);
            link.suspended = suspended;
            link.pipe.upgrade()
        };
        // A machine about to sleep cannot wait for the next sample.
        self.push_to(pipe);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wait_for_a_child_ends_with_it_or_with_its_time() {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        let start = |program: &str, arguments: &[&str]| {
            Command::new(program)
                .args(arguments)
                .stdout(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .unwrap_or_else(|error| {
                    panic!("({program}): expected it to start | received: {error}")
                })
        };
        let mut quick = start("cmd", &["/c", "exit", "0"]);
        assert!(
            ended_within(&quick, Duration::from_secs(10)),
            "(child that exits at once): expected it ended within 10 s"
        );
        let _ = quick.wait();

        // Started itself, not through `cmd`: ending `cmd` would leave it.
        let mut slow = start("ping", &["-n", "6", "127.0.0.1"]);
        let asked = Instant::now();
        let ended = ended_within(&slow, Duration::from_millis(50));
        let waited = asked.elapsed();
        let _ = slow.kill();
        let _ = slow.wait();
        assert!(!ended, "(child that runs five seconds): expected it not ended after 50 ms");
        assert!(
            waited >= Duration::from_millis(40) && waited < Duration::from_secs(3),
            "(wait of 50 ms): expected about 50 ms | received: {waited:?}"
        );
    }

    /// Regression: the worker was not in a job, so one stuck in a bus read
    /// outlived a service that ended hard, and the restarted service started a
    /// second one on the same bus. `sort` waits for its input to end, as a
    /// stuck worker waits on its device; the input is held open here, so
    /// nothing but the job can end it.
    #[test]
    fn a_process_held_by_the_job_ends_with_the_job_and_one_outside_it_does_not() {
        let job = KillOnCloseJob::new()
            .unwrap_or_else(|error| panic!("(job): expected one created | received: {error}"));
        let (mut held, _held_input, _held_output) = spawn_in_job(Path::new("sort"), "sort", &job)
            .unwrap_or_else(|error| {
                panic!("(sort in the job): expected it started and held | received: {error}")
            });
        let (mut outside, _outside_input, _outside_output) = spawn_piped(Path::new("sort"), "sort")
            .unwrap_or_else(|error| {
                panic!("(sort outside the job): expected it started | received: {error}")
            });
        assert!(
            !ended_within(&held, Duration::from_millis(200)),
            "(process in a job that is open): expected it still running"
        );

        drop(job);
        let held_ended = ended_within(&held, Duration::from_secs(10));
        let outside_ended = ended_within(&outside, Duration::from_millis(200));
        let _ = held.kill();
        let _ = outside.kill();
        let _ = held.wait();
        let _ = outside.wait();
        assert!(held_ended, "(process in a job that closed): expected it ended within 10 s");
        assert!(!outside_ended, "(process outside the job): expected it still running");
    }

    /// `sort`, which stays until its input ends or it is terminated.
    fn child_that_stays() -> (Child, ChildStdin) {
        let (process, input, _output) = spawn_piped(Path::new("sort"), "sort")
            .unwrap_or_else(|error| panic!("(sort): expected it started | received: {error}"));
        (process, input)
    }

    /// Regression: after the kill the event loop waited without a limit, for
    /// as long as a worker stuck in a driver call took to end.
    #[test]
    fn a_worker_that_outlasts_its_kill_is_not_waited_for_and_blocks_the_next_one() {
        let killed = KilledChildren::new();
        let (process, input) = child_that_stays();
        let before = Instant::now();
        let short = Duration::from_millis(50);
        // A kill that doesn't take, as with a driver call pending.
        end_process(process, short, |_| {}, short, &killed);
        let waited = before.elapsed();
        let refused = killed.settle("sensor worker", Duration::ZERO);

        // The end of its input lets it go, as the end of the call would.
        drop(input);
        let let_through = killed.settle("sensor worker", Duration::from_secs(10));
        assert!(
            waited < Duration::from_secs(3),
            "(wait for a process that stays): expected about 0.1 s | received: {waited:?}"
        );
        assert_eq!(
            refused,
            Err("(sensor worker): expected the last sensor worker ended before another starts \
                 | received: it is still running after it was told to end"
                .to_owned())
        );
        assert_eq!(let_through, Ok(()), "(after it ended): expected the next one let through");
        assert_eq!(killed.count(), 0, "(after it ended): expected it forgotten");
    }

    #[test]
    fn a_process_that_ends_in_time_is_not_remembered() {
        let killed = KilledChildren::new();
        let patience = Duration::from_secs(10);
        let (exits, input) = child_that_stays();
        drop(input);
        let not_needed = |_: &mut Child| panic!("(process that exits): expected no kill");
        end_process(exits, patience, not_needed, patience, &killed);

        let (stays, _input) = child_that_stays();
        let kill = |process: &mut Child| process.kill().unwrap();
        end_process(stays, Duration::ZERO, kill, patience, &killed);
        assert_eq!(killed.count(), 0, "(processes that ended): expected none remembered");
    }

    #[test]
    fn the_service_has_one_job_for_all_its_workers() {
        let first = service_job().unwrap_or_else(|error| {
            panic!("(service job): expected one created | received: {error}")
        });
        let second = service_job().unwrap_or_else(|error| {
            panic!("(service job, asked again): expected the same one | received: {error}")
        });
        assert!(std::ptr::eq(first, second), "(service job): expected one for the process");
    }

    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use syspilot_hw::Hub;
    use syspilot_proto::message::{Feature, SystemSummary};
    use syspilot_proto::sensor::{DeviceClass, DeviceInfo, SensorInfo, SensorKind};

    /// What every fake worker reports: two temperature sensors, the second
    /// one needing the driver.
    fn fake_report() -> Probed {
        let sensor = |id, key: &str, driver| SensorInfo {
            id,
            device: 0,
            key: key.into(),
            label: key.into(),
            kind: SensorKind::Temperature,
            driver,
        };
        Probed {
            driver: DriverState::Ready { version: "2.2.0".into() },
            features: vec![Feature {
                key: "cpu-sensors".into(),
                title: "Processor temperature and power".into(),
                available: true,
                detail: "Fake processor".into(),
                problem: None,
            }],
            system: SystemInfo {
                summary: SystemSummary { computer: "FAKE-PC".into(), ..SystemSummary::default() },
                sections: Vec::new(),
            },
            sensors: SensorList {
                generation: 0,
                devices: vec![DeviceInfo { name: "Fake".into(), class: DeviceClass::Cpu }],
                sensors: vec![sensor(0, "cpu.temp", false), sensor(1, "board.temp", true)],
            },
            fans: Default::default(),
        }
    }

    /// The values a fake worker answers every request with.
    const FAKE_VALUES: [Option<f64>; 2] = [Some(41.0), None];

    /// A worker on a thread of this process: speaks the protocol with
    /// [`fake_report`] and [`FAKE_VALUES`] until its input ends.
    fn fake_worker(mut requests: impl Read, mut frames: impl Write) {
        if write_frame(&mut frames, &WorkerFrame::Probed(Box::new(fake_report()))).is_err() {
            return;
        }
        let mut request = [0u8; 1];
        while matches!(requests.read(&mut request), Ok(1)) {
            if write_frame(&mut frames, &WorkerFrame::Sample(FAKE_VALUES.to_vec())).is_err() {
                return;
            }
        }
    }

    /// Says on the first request that the processor can't be read, answers
    /// it, and ends at the next.
    fn fake_unreadable_worker(mut requests: impl Read, mut frames: impl Write) {
        let mut features = fake_report().features;
        features[0].available = false;
        let sent = [
            WorkerFrame::Probed(Box::new(fake_report())),
            WorkerFrame::Features(features),
            WorkerFrame::Sample(FAKE_VALUES.to_vec()),
        ];
        let mut request = [0u8; 1];
        for frame in sent {
            if matches!(frame, WorkerFrame::Features(_))
                && !matches!(requests.read(&mut request), Ok(1))
            {
                return;
            }
            if write_frame(&mut frames, &frame).is_err() {
                return;
            }
        }
        // Read so that the request is taken before the pipe closes.
        let _ = requests.read(&mut request);
    }

    /// How a [`FakeSpawner`]'s workers behave.
    #[derive(Clone, Copy, PartialEq)]
    enum Behaviour {
        /// Like the real worker.
        Works,
        /// Reports, then never answers a sample request.
        StopsAnswering,
        /// The first worker stops answering; the ones after it work.
        OnlyFirstStopsAnswering,
        /// Cannot be started.
        FailsToStart,
        /// The second worker cannot be started; the others work.
        OnlySecondFailsToStart,
        /// Starts and ends without a report.
        EndsAtOnce,
        /// Starts and never reports or ends.
        NeverReports,
        /// See [`fake_unreadable_worker`].
        CannotRead,
    }

    /// Starts fake workers over in-memory pipes.
    struct FakeSpawner {
        behaviour: Behaviour,
        started: Arc<AtomicU32>,
        /// How many working fakes found their input closed and returned.
        ended: Arc<AtomicU32>,
        /// The far ends of silent workers, kept open so that they look
        /// stuck instead of gone.
        held: Arc<Mutex<Vec<Box<dyn Send>>>>,
    }

    impl FakeSpawner {
        fn new(behaviour: Behaviour) -> (Self, Arc<AtomicU32>) {
            let started = Arc::new(AtomicU32::new(0));
            let spawner = Self {
                behaviour,
                started: started.clone(),
                ended: Arc::default(),
                held: Arc::default(),
            };
            (spawner, started)
        }
    }

    impl WorkerSpawner for FakeSpawner {
        fn spawn(&self) -> io::Result<WorkerLink> {
            if self.behaviour == Behaviour::FailsToStart {
                return Err(io::Error::new(io::ErrorKind::NotFound, "no executable"));
            }
            let earlier = self.started.fetch_add(1, Ordering::Relaxed);
            if self.behaviour == Behaviour::OnlySecondFailsToStart && earlier == 1 {
                return Err(io::Error::other("the last one is still running"));
            }
            let (request_reader, request_writer) = io::pipe()?;
            let (frame_reader, mut frame_writer) = io::pipe()?;
            let works = match self.behaviour {
                Behaviour::Works | Behaviour::OnlySecondFailsToStart => true,
                Behaviour::OnlyFirstStopsAnswering => earlier > 0,
                Behaviour::StopsAnswering
                | Behaviour::FailsToStart
                | Behaviour::EndsAtOnce
                | Behaviour::NeverReports => false,
                Behaviour::CannotRead => false,
            };
            if self.behaviour == Behaviour::EndsAtOnce {
                // Both far ends close: the reader finds the end of the stream.
                drop((request_reader, frame_writer));
            } else if self.behaviour == Behaviour::NeverReports {
                let mut held = self.held.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                held.push(Box::new(request_reader));
                held.push(Box::new(frame_writer));
            } else if self.behaviour == Behaviour::CannotRead {
                std::thread::spawn(move || fake_unreadable_worker(request_reader, frame_writer));
            } else if works {
                let ended = self.ended.clone();
                std::thread::spawn(move || {
                    fake_worker(request_reader, frame_writer);
                    ended.fetch_add(1, Ordering::Relaxed);
                });
            } else {
                write_frame(&mut frame_writer, &WorkerFrame::Probed(Box::new(fake_report())))
                    .map_err(io::Error::other)?;
                let mut held = self.held.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                held.push(Box::new(request_reader));
                held.push(Box::new(frame_writer));
            }
            Ok(WorkerLink {
                requests: Box::new(request_writer),
                frames: Box::new(frame_reader),
                process: None,
            })
        }
    }

    fn no_driver() -> Option<String> {
        None
    }

    /// How long these tests give a worker for a sample: the service's own
    /// limit would make each test of a silent worker wait three quarters of
    /// a second, and nothing here depends on its length.
    const TEST_SAMPLE_TIMEOUT: Duration = Duration::from_millis(250);

    fn hardware(behaviour: Behaviour) -> (WorkerHardware, Arc<AtomicU32>) {
        let (spawner, started) = FakeSpawner::new(behaviour);
        let mut hardware = WorkerHardware::new(Arc::new(spawner), no_driver);
        hardware.sample_timeout = TEST_SAMPLE_TIMEOUT;
        (hardware, started)
    }

    #[test]
    fn service_reads_the_workers_sensors_through_one_provider() {
        let (mut hardware, started) = hardware(Behaviour::Works);
        let mut providers = hardware.providers();
        assert_eq!(providers.len(), 1);
        let keys: Vec<String> = providers[0].sensors().into_iter().map(|spec| spec.key).collect();
        assert_eq!(keys, ["cpu.temp", "board.temp"]);

        let mut values = Vec::new();
        providers[0].sample(&mut values);
        assert_eq!(values, FAKE_VALUES);

        // The report that came with the providers answers these too.
        assert_eq!(hardware.driver().state, DriverState::Ready { version: "2.2.0".into() });
        assert_eq!(hardware.driver().features[0].key, "cpu-sensors");
        assert_eq!(hardware.system_info().summary.computer, "FAKE-PC");
        assert_eq!(started.load(Ordering::Relaxed), 1, "one worker served everything");
    }

    #[test]
    fn sensors_that_need_the_driver_stay_marked_across_the_worker() {
        let (mut hardware, _started) = hardware(Behaviour::Works);
        let relisted = Hub::new(hardware.providers(), 7);
        let marks: Vec<bool> = relisted.list().sensors.iter().map(|sensor| sensor.driver).collect();
        assert_eq!(marks, [false, true]);
        assert_eq!(relisted.list().devices, fake_report().sensors.devices);
        assert_eq!(relisted.list().generation, 7, "the service numbers the sensor set");
    }

    #[test]
    fn status_alone_uses_one_short_lived_worker_and_remembers_its_report() {
        let (mut hardware, started) = hardware(Behaviour::Works);
        assert_eq!(hardware.driver().features.len(), 1);
        assert_eq!(hardware.system_info().summary.computer, "FAKE-PC");
        assert_eq!(hardware.driver().features.len(), 1);
        assert_eq!(started.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn features_the_worker_cannot_read_stand_until_it_ends() {
        let available = |hardware: &mut WorkerHardware| hardware.driver().features[0].available;
        for dropped in [false, true] {
            let (mut hardware, _started) = hardware(Behaviour::CannotRead);
            let mut providers = hardware.providers();
            assert!(!hardware.take_features_changed(), "(before a sample): expected no change");

            providers[0].sample(&mut Vec::new());
            assert!(
                !available(&mut hardware),
                "(unreadable): expected unavailable | received: available"
            );
            assert!(hardware.take_features_changed(), "(unreadable): expected a change");
            assert!(!hardware.take_features_changed(), "(asked again): expected no change");

            if dropped {
                providers.clear();
            } else {
                providers[0].sample(&mut Vec::new());
            }
            let ended = if dropped { "sampling stopped" } else { "the worker failed" };
            assert!(available(&mut hardware), "({ended}): expected the report's features");
            assert!(hardware.take_features_changed(), "({ended}): expected a change");
        }
    }

    #[test]
    fn a_worker_that_stops_answering_costs_one_timeout_and_reads_nothing() {
        let (mut hardware, _started) = hardware(Behaviour::StopsAnswering);
        let mut providers = hardware.providers();
        let mut values = Vec::new();

        let before = Instant::now();
        providers[0].sample(&mut values);
        assert_eq!(values, [None, None]);
        assert!(before.elapsed() >= TEST_SAMPLE_TIMEOUT, "the first sample waits for the worker");

        values.clear();
        let before = Instant::now();
        providers[0].sample(&mut values);
        assert_eq!(values, [None, None]);
        assert!(
            before.elapsed() < TEST_SAMPLE_TIMEOUT / 2,
            "(worker provider): expected a failed worker not to be waited for again | waited: {:?}",
            before.elapsed()
        );
    }

    /// How long a test gives something on another thread to happen.
    const PATIENCE: Duration = Duration::from_secs(5);

    /// Calls `check` every 2 ms until it returns `Ok`, and returns that. Past
    /// `deadline` the test fails with `(what): ` and the `Err` the last call
    /// returned, which says what was expected and what was received.
    fn poll_until<T>(
        deadline: Instant,
        what: &str,
        mut check: impl FnMut() -> Result<T, String>,
    ) -> T {
        loop {
            match check() {
                Ok(done) => return done,
                Err(problem) => assert!(Instant::now() < deadline, "({what}): {problem}"),
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Asks until the look has ended, as the event loop does.
    fn wait_until(mut pending: impl FnMut() -> bool) {
        poll_until(Instant::now() + PATIENCE, "worker hardware", || {
            if pending() {
                Err("expected the look to end | received: still pending after 5 s".into())
            } else {
                Ok(())
            }
        });
    }

    #[test]
    fn polling_returns_the_first_success() {
        let mut calls = 0;
        let found = poll_until(Instant::now() + PATIENCE, "counter", || {
            calls += 1;
            if calls < 3 { Err(format!("expected 3 calls | received: {calls}")) } else { Ok(calls) }
        });
        assert_eq!(found, 3, "(polls until the check passes): expected the third call's value");
    }

    #[test]
    #[should_panic(expected = "(counter): expected 3 calls | received: 1")]
    fn polling_past_the_deadline_fails_with_what_the_check_said() {
        // A deadline already gone: the first failed check is the last.
        poll_until::<()>(
            Instant::now(),
            "counter",
            || Err("expected 3 calls | received: 1".into()),
        );
    }

    #[test]
    fn a_look_without_waiting_serves_the_report_and_then_the_providers() {
        let (mut hardware, started) = hardware(Behaviour::Works);
        wait_until(|| hardware.report_pending());
        assert_eq!(hardware.system_info().summary.computer, "FAKE-PC");
        assert!(!hardware.providers_pending(), "the worker that reported is ready to be used");

        let mut providers = hardware.providers();
        let mut values = Vec::new();
        providers[0].sample(&mut values);
        assert_eq!(values, FAKE_VALUES);
        assert_eq!(started.load(Ordering::Relaxed), 1, "one worker did all of it");

        // With that worker handed out, the next providers need a new one.
        wait_until(|| hardware.providers_pending());
        hardware.release();
        assert!(!hardware.report_pending(), "the report itself is still current");
        assert_eq!(started.load(Ordering::Relaxed), 2);
    }

    /// Has `hardware` call a channel when a look ends, as the service does
    /// with its event queue.
    fn calls_when_a_look_ends(hardware: &mut WorkerHardware) -> mpsc::Receiver<()> {
        let (told, calls) = mpsc::channel();
        let told = Mutex::new(told);
        hardware.notify_when_look_ends(Arc::new(move || {
            let _ = told.lock().unwrap_or_else(PoisonError::into_inner).send(());
        }));
        calls
    }

    #[test]
    fn a_worker_that_reports_calls_the_notifier_once_and_the_look_is_then_over() {
        let (mut hardware, _started) = hardware(Behaviour::Works);
        let calls = calls_when_a_look_ends(&mut hardware);
        assert!(hardware.report_pending(), "the worker has yet to report");
        calls.recv_timeout(Duration::from_secs(5)).unwrap_or_else(|error| {
            panic!("(look ended by a report): expected a call within 5 s | received: {error}")
        });
        assert!(!hardware.report_pending(), "(look after the call): expected it over");
        assert_eq!(hardware.system_info().summary.computer, "FAKE-PC");

        // The worker goes on to answer samples; those are not looks.
        let mut providers = hardware.providers();
        let mut values = Vec::new();
        providers[0].sample(&mut values);
        assert_eq!(
            calls.try_recv().ok(),
            None,
            "(call after the report): expected none while the worker samples"
        );
    }

    #[test]
    fn a_worker_that_ends_without_a_report_calls_the_notifier_and_the_look_fails() {
        let (mut hardware, _started) = hardware(Behaviour::EndsAtOnce);
        let calls = calls_when_a_look_ends(&mut hardware);
        assert!(hardware.report_pending(), "the worker has yet to be found gone");
        calls.recv_timeout(Duration::from_secs(5)).unwrap_or_else(|error| {
            panic!(
                "(look ended by the worker's end): expected a call within 5 s | received: {error}"
            )
        });
        assert!(!hardware.report_pending(), "(look after the call): expected it over");
        assert_eq!(hardware.driver().state, DriverState::Missing);
    }

    /// Waits until `count` fake workers have found their input closed.
    fn wait_for_ended(ended: &AtomicU32, count: u32) {
        poll_until(Instant::now() + PATIENCE, "fake worker", || {
            let so_far = ended.load(Ordering::Relaxed);
            if so_far >= count {
                Ok(())
            } else {
                Err(format!(
                    "expected its input closed | received: {so_far} of {count} ended after 5 s"
                ))
            }
        });
    }

    /// A worker started for a client that left, whose report nobody looked
    /// at. Regression: `release` dropped only `ready`, so the worker stayed
    /// in `probing` and ran until some later request collected it.
    #[test]
    fn releasing_ends_a_worker_that_reported_but_was_not_collected() {
        let (spawner, _started) = FakeSpawner::new(Behaviour::Works);
        let ended = spawner.ended.clone();
        let mut hardware = WorkerHardware::new(Arc::new(spawner), no_driver);
        let calls = calls_when_a_look_ends(&mut hardware);
        assert!(hardware.providers_pending(), "the worker has yet to report");
        calls.recv_timeout(Duration::from_secs(5)).unwrap_or_else(|error| {
            panic!("(look ended by a report): expected a call within 5 s | received: {error}")
        });

        hardware.release();
        wait_for_ended(&ended, 1);
        assert!(hardware.probing.is_none(), "(release): expected no worker left in `probing`");
        assert!(hardware.ready.is_none(), "(release): expected no worker left in `ready`");
    }

    #[test]
    fn a_release_during_the_probe_waits_for_the_report_and_then_ends_the_worker() {
        let (spawner, _started) = FakeSpawner::new(Behaviour::Works);
        let ended = spawner.ended.clone();
        let mut hardware = WorkerHardware::new(Arc::new(spawner), no_driver);
        let calls = calls_when_a_look_ends(&mut hardware);
        assert!(hardware.providers_pending());
        // Before or after the report: either way the worker is not cut short
        // and not left, which the call below, as the host's, settles.
        hardware.release();
        calls.recv_timeout(Duration::from_secs(5)).unwrap_or_else(|error| {
            panic!("(look ended by a report): expected a call within 5 s | received: {error}")
        });
        hardware.release();
        wait_for_ended(&ended, 1);
        assert_eq!(
            hardware.report.as_ref().map(|(_, probed)| probed.system.summary.computer.as_str()),
            Some("FAKE-PC"),
            "(report kept after release): expected the one the worker made"
        );
    }

    #[test]
    fn a_failed_look_nobody_waited_for_does_not_make_the_next_client_get_nothing() {
        let (mut hardware, started) = hardware(Behaviour::EndsAtOnce);
        let calls = calls_when_a_look_ends(&mut hardware);
        assert!(hardware.providers_pending());
        calls.recv_timeout(Duration::from_secs(5)).unwrap_or_else(|error| {
            panic!(
                "(look ended by the worker's end): expected a call within 5 s | received: {error}"
            )
        });
        hardware.release();
        assert!(
            !hardware.failed,
            "(release): expected the failure nobody waited for to be cleared"
        );
        assert!(
            hardware.providers_pending(),
            "(next client after a release): expected a new look | received: none"
        );
        assert_eq!(started.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn a_worker_that_never_reports_is_given_up_on_at_the_probe_timeout() {
        let (mut hardware, _started) = hardware(Behaviour::NeverReports);
        hardware.probe_timeout = Duration::from_millis(100);
        let calls = calls_when_a_look_ends(&mut hardware);
        assert_eq!(hardware.look_deadline(Instant::now()), None, "(deadline with no look)");
        assert!(hardware.report_pending());
        let deadline = hardware
            .look_deadline(Instant::now())
            .unwrap_or_else(|| panic!("(deadline of a look under way): expected one"));
        assert!(
            deadline <= Duration::from_millis(100),
            "(deadline of a look under way): expected at most 100 ms | received: {deadline:?}"
        );
        assert_eq!(
            calls.try_recv().ok(),
            None,
            "(call from a worker that is silent): expected none"
        );

        // The loop sleeps until the deadline and asks again then.
        std::thread::sleep(deadline + Duration::from_millis(20));
        assert_eq!(hardware.look_deadline(Instant::now()), Some(Duration::ZERO));
        assert!(!hardware.report_pending(), "(look past its deadline): expected given up on");
        assert_eq!(hardware.look_deadline(Instant::now()), None, "(deadline once given up)");
    }

    #[test]
    fn a_look_that_cannot_start_is_not_pending_and_gives_no_providers() {
        let (mut hardware, _started) = hardware(Behaviour::FailsToStart);
        assert!(!hardware.providers_pending());
        assert!(hardware.providers().is_empty());
        assert!(!hardware.report_pending(), "the failure is the report until the driver changes");
        assert_eq!(hardware.driver().state, DriverState::Missing);
    }

    #[test]
    fn a_failed_worker_is_replaced_without_waiting_and_the_values_come_back() {
        let (mut hardware, started) = hardware(Behaviour::OnlyFirstStopsAnswering);
        hardware.restart_delay = Duration::ZERO;
        let mut providers = hardware.providers();
        let mut values = Vec::new();
        providers[0].sample(&mut values);
        assert_eq!(values, [None, None], "the first worker missed its answer");

        // The replacement reports on its own thread; no sample waits for it.
        poll_until(Instant::now() + PATIENCE, "worker provider", || {
            values.clear();
            let before = Instant::now();
            providers[0].sample(&mut values);
            assert!(
                before.elapsed() < TEST_SAMPLE_TIMEOUT,
                "(worker provider): expected a restart not to block a sample | waited: {:?}",
                before.elapsed()
            );
            if values == FAKE_VALUES {
                Ok(())
            } else {
                Err(format!("expected values from the replacement worker | received: {values:?}"))
            }
        });
        assert_eq!(started.load(Ordering::Relaxed), 2, "exactly one replacement");
    }

    /// The number of the worker in the value it answers with: worker 2's
    /// third answer is `203.0`, so a reading says whose answer it is.
    fn tagged(worker: u32, answer: u32) -> f64 {
        f64::from(worker * 100 + answer)
    }

    /// A worker that answers every request with [`tagged`] values. Before
    /// its first answer it waits for `gate` (when it has one) and tells
    /// `first_request_read` that the request arrived.
    fn tagged_worker(
        mut requests: impl Read,
        mut frames: impl Write,
        worker: u32,
        gate: Option<(mpsc::Receiver<()>, Arc<AtomicBool>)>,
    ) {
        if write_frame(&mut frames, &WorkerFrame::Probed(Box::new(fake_report()))).is_err() {
            return;
        }
        let mut gate = gate;
        let mut answers = 0;
        let mut request = [0u8; 1];
        while matches!(requests.read(&mut request), Ok(1)) {
            answers += 1;
            if let Some((release, first_request_read)) = gate.take() {
                first_request_read.store(true, Ordering::Release);
                // A dropped sender also lets the answer go, so a failed test
                // does not leave this thread waiting.
                let _ = release.recv();
            }
            let sample = WorkerFrame::Sample(vec![Some(tagged(worker, answers)), None]);
            if write_frame(&mut frames, &sample).is_err() {
                return;
            }
        }
    }

    /// Starts workers for the late first sample of a replacement: worker 0
    /// reports and then never answers, worker 1 answers its first request
    /// only when the test says so, and later ones answer at once.
    struct LateFirstSampleSpawner {
        started: AtomicU32,
        /// Opens worker 1's gate; taken when worker 1 starts.
        gate: Mutex<Option<(mpsc::Receiver<()>, Arc<AtomicBool>)>>,
        /// The far ends of worker 0, kept open so that it looks stuck.
        held: Mutex<Vec<Box<dyn Send>>>,
    }

    impl WorkerSpawner for LateFirstSampleSpawner {
        fn spawn(&self) -> io::Result<WorkerLink> {
            let worker = self.started.fetch_add(1, Ordering::Relaxed);
            let (request_reader, request_writer) = io::pipe()?;
            let (frame_reader, mut frame_writer) = io::pipe()?;
            if worker == 0 {
                write_frame(&mut frame_writer, &WorkerFrame::Probed(Box::new(fake_report())))
                    .map_err(io::Error::other)?;
                let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
                held.push(Box::new(request_reader));
                held.push(Box::new(frame_writer));
            } else {
                let gate = (worker == 1)
                    .then(|| self.gate.lock().unwrap_or_else(PoisonError::into_inner).take())
                    .flatten();
                std::thread::spawn(move || {
                    tagged_worker(request_reader, frame_writer, worker, gate);
                });
            }
            Ok(WorkerLink {
                requests: Box::new(request_writer),
                frames: Box::new(frame_reader),
                process: None,
            })
        }
    }

    /// Regression: a replacement whose first answer came after the timeout
    /// was kept live. The late answer stayed in the channel and was taken
    /// for the answer to the next request, so every sample after it was one
    /// request old and nothing noticed.
    #[test]
    fn a_replacement_whose_first_sample_is_late_is_replaced_not_kept() {
        let (release, gate) = mpsc::channel();
        let first_request_read = Arc::new(AtomicBool::new(false));
        let spawner = LateFirstSampleSpawner {
            started: AtomicU32::new(0),
            gate: Mutex::new(Some((gate, first_request_read.clone()))),
            held: Mutex::default(),
        };
        let mut hardware = WorkerHardware::new(Arc::new(spawner), no_driver);
        hardware.restart_delay = Duration::ZERO;
        hardware.sample_timeout = Duration::from_millis(50);
        let mut providers = hardware.providers();
        let mut values = Vec::new();

        // Worker 0 misses its answer; worker 1 replaces it and, once it has
        // reported, is asked a first time and does not answer in time.
        let deadline = Instant::now() + PATIENCE;
        poll_until(deadline, "replacement worker", || {
            if first_request_read.load(Ordering::Acquire) {
                return Ok(());
            }
            values.clear();
            providers[0].sample(&mut values);
            assert_eq!(values, [None, None], "no worker has answered yet");
            Err("expected a first sample request | received: none before the deadline".into())
        });
        // The answer to that request is late now.
        release.send(()).unwrap_or_else(|error| {
            panic!("(replacement worker): expected it to wait for its gate | received: {error}")
        });

        // The next reading must come from a worker that answered the request
        // it was asked, which is worker 2's first answer, not worker 1's.
        poll_until(deadline, "replacement worker", || {
            values.clear();
            providers[0].sample(&mut values);
            if values == [None, None] {
                Err("expected values from a later worker | received: none before the deadline"
                    .into())
            } else {
                Ok(())
            }
        });
        assert_eq!(
            values,
            [Some(tagged(2, 1)), None],
            "(first reading after a late first sample): expected worker 2's first answer | \
             received: an answer to an earlier request"
        );
    }

    /// Starts workers that answer every request with one value too few.
    struct ShortAnswerSpawner {
        started: AtomicU32,
    }

    impl WorkerSpawner for ShortAnswerSpawner {
        fn spawn(&self) -> io::Result<WorkerLink> {
            self.started.fetch_add(1, Ordering::Relaxed);
            let (mut request_reader, request_writer) = io::pipe()?;
            let (frame_reader, mut frame_writer) = io::pipe()?;
            std::thread::spawn(move || {
                let probed = WorkerFrame::Probed(Box::new(fake_report()));
                if write_frame(&mut frame_writer, &probed).is_err() {
                    return;
                }
                let mut request = [0u8; 1];
                while matches!(request_reader.read(&mut request), Ok(1)) {
                    let short = WorkerFrame::Sample(vec![Some(1.0)]);
                    if write_frame(&mut frame_writer, &short).is_err() {
                        return;
                    }
                }
            });
            Ok(WorkerLink {
                requests: Box::new(request_writer),
                frames: Box::new(frame_reader),
                process: None,
            })
        }
    }

    /// A sample with a different number of values than the worker listed
    /// sensors would put values on the wrong IDs: it reads as nothing and
    /// the worker is replaced.
    #[test]
    fn a_worker_that_answers_with_the_wrong_number_of_values_reads_nothing_and_is_replaced() {
        let spawner = Arc::new(ShortAnswerSpawner { started: AtomicU32::new(0) });
        let mut hardware = WorkerHardware::new(spawner.clone(), no_driver);
        hardware.restart_delay = Duration::ZERO;
        hardware.sample_timeout = TEST_SAMPLE_TIMEOUT;
        let mut providers = hardware.providers();
        for round in 1..=2 {
            let mut values = Vec::new();
            providers[0].sample(&mut values);
            assert_eq!(
                values,
                [None, None],
                "(sample {round} from a worker answering one value for two sensors): expected none"
            );
        }
        assert_eq!(
            spawner.started.load(Ordering::Relaxed),
            2,
            "(workers started): expected the short answer to end the first and start a second"
        );
    }

    #[test]
    fn a_replacement_that_cannot_start_is_retried_ever_later() {
        let first = WorkerProvider::down(Duration::from_secs(5));
        let Link::Down { delay, .. } = first else { panic!("expected the down state") };
        assert_eq!(delay, Duration::from_secs(10), "the next wait is doubled");
        let Link::Down { delay, .. } = WorkerProvider::down(Duration::from_secs(45)) else {
            panic!("expected the down state")
        };
        assert_eq!(delay, RESTART_DELAY_LIMIT, "and capped");
    }

    #[test]
    fn a_worker_that_cannot_start_is_reported_once_and_not_retried() {
        let (spawner, started) = FakeSpawner::new(Behaviour::FailsToStart);
        let mut installed = WorkerHardware::new(Arc::new(spawner), || Some("2.2.0".into()));
        assert!(installed.providers().is_empty());
        let DriverState::Failed { error } = installed.driver().state else {
            panic!("(worker hardware): expected a failed driver state when the worker is missing");
        };
        assert!(error.starts_with("The sensor worker couldn't be started"), "{error}");
        assert_eq!(installed.system_info(), SystemInfo::default());
        assert_eq!(started.load(Ordering::Relaxed), 0);

        let (mut absent, _) = hardware(Behaviour::FailsToStart);
        assert_eq!(absent.driver().state, DriverState::Missing, "no driver, nothing to fail");
    }

    /// Regression: a start refused while a stuck worker was still running
    /// left the machine without sensors after that worker was gone, because
    /// the refusal replaced the report and nothing tried again.
    #[test]
    fn a_start_that_fails_for_a_while_keeps_the_sensors_and_is_tried_again() {
        for waited_for in [true, false] {
            let (mut hardware, _started) = hardware(Behaviour::OnlySecondFailsToStart);
            hardware.restart_delay = Duration::ZERO;
            drop(hardware.providers());

            if !waited_for {
                assert!(!hardware.providers_pending(), "(refused start): expected none pending");
            }
            let mut providers = hardware.providers();
            assert_eq!(providers.len(), 1, "(refused start): expected the known sensors listed");
            assert_eq!(hardware.driver().state, DriverState::Ready { version: "2.2.0".into() });
            let mut values = Vec::new();
            poll_until(Instant::now() + PATIENCE, "worker provider", || {
                values.clear();
                providers[0].sample(&mut values);
                if values == FAKE_VALUES {
                    Ok(())
                } else {
                    Err(format!("expected values from a later worker | received: {values:?}"))
                }
            });
        }
    }

    #[test]
    fn a_driver_that_was_installed_since_makes_the_report_stale() {
        static INSTALLED: AtomicU32 = AtomicU32::new(0);
        fn installed() -> Option<String> {
            (INSTALLED.load(Ordering::Relaxed) == 1).then(|| "2.2.0".to_owned())
        }
        let (spawner, started) = FakeSpawner::new(Behaviour::Works);
        let mut hardware = WorkerHardware::new(Arc::new(spawner), installed);
        hardware.driver();
        hardware.driver();
        assert_eq!(started.load(Ordering::Relaxed), 1);

        INSTALLED.store(1, Ordering::Relaxed);
        hardware.driver();
        assert_eq!(started.load(Ordering::Relaxed), 2, "the machine is probed again");
    }

    #[test]
    fn dropping_the_worker_ends_it() {
        let (request_reader, request_writer) = io::pipe().unwrap();
        let (frame_reader, frame_writer) = io::pipe().unwrap();
        let worker_thread = std::thread::spawn(move || fake_worker(request_reader, frame_writer));
        let link = WorkerLink {
            requests: Box::new(request_writer),
            frames: Box::new(frame_reader),
            process: None,
        };
        let mut worker = Worker::start(link, SharedFans::default(), nobody_to_tell());
        worker.probed().unwrap();
        drop(worker);
        // The fake returns when its input ends; a join that never returns
        // would fail the test by timing out.
        worker_thread.join().unwrap();
    }

    /// What a fan-aware fake worker was asked to do, in order.
    #[derive(Debug, Clone, PartialEq)]
    enum Told {
        Plan(usize),
        Suspend,
        Resume,
    }

    /// What the fake controller answers a plan with.
    fn manual_report() -> Vec<FanRuntime> {
        vec![FanRuntime {
            channel: "board.pwm1".into(),
            phase: syspilot_proto::message::FanPhase::Manual,
            target_duty_pct: Some(40),
            problem: None,
        }]
    }

    /// The sensors a fan-aware fake worker lists, which a probe of the real
    /// machine can change from one to the next.
    #[derive(Clone, Copy)]
    enum Listing {
        /// [`fake_report`]'s two sensors, answered with [`FAKE_VALUES`].
        Usual,
        /// A network sensor, then the usual two: an adapter connected.
        NetworkFirst,
        /// Only the second usual sensor: the first one's reading went away.
        SecondOnly,
    }

    impl Listing {
        /// What the worker reports and the values it answers each sample with.
        fn report_and_answer(self) -> (Probed, Vec<Option<f64>>) {
            let mut report = fake_report();
            match self {
                Listing::Usual => (report, FAKE_VALUES.to_vec()),
                Listing::NetworkFirst => {
                    let mut network = report.sensors.sensors[0].clone();
                    network.key = "net.eth0.rx".into();
                    network.label = "Ethernet download".into();
                    report.sensors.sensors.insert(0, network);
                    for (id, sensor) in report.sensors.sensors.iter_mut().enumerate() {
                        sensor.id = id as u32;
                    }
                    (report, vec![Some(7.0), FAKE_VALUES[0], FAKE_VALUES[1]])
                }
                Listing::SecondOnly => {
                    report.sensors.sensors.remove(0);
                    report.sensors.sensors[0].id = 0;
                    (report, vec![Some(9.0)])
                }
            }
        }
    }

    /// A worker that speaks the fan part of the protocol: it records what it
    /// is told, answers a plan with a controller report as the real worker
    /// does, and answers samples until `answers` of them were given.
    fn fan_worker(
        mut requests: impl Read,
        mut frames: impl Write,
        told: Arc<Mutex<Vec<Told>>>,
        answers: u32,
        listing: Listing,
    ) {
        let (report, answer) = listing.report_and_answer();
        if write_frame(&mut frames, &WorkerFrame::Probed(Box::new(report))).is_err() {
            return;
        }
        let record = |entry| told.lock().unwrap_or_else(PoisonError::into_inner).push(entry);
        let mut answered = 0;
        let mut request = [0u8; 1];
        while matches!(requests.read(&mut request), Ok(1)) {
            let sent = match request[0] {
                SAMPLE_REQUEST if answered < answers => {
                    answered += 1;
                    write_frame(&mut frames, &WorkerFrame::Sample(answer.clone()))
                }
                FANS_REQUEST => {
                    let Ok(plan) = read_frame::<_, FanPlan>(&mut requests) else { return };
                    record(Told::Plan(plan.curves.len()));
                    write_frame(&mut frames, &WorkerFrame::Fans(manual_report()))
                }
                SUSPEND_REQUEST => {
                    record(Told::Suspend);
                    Ok(())
                }
                RESUME_REQUEST => {
                    record(Told::Resume);
                    Ok(())
                }
                _ => Ok(()),
            };
            if sent.is_err() {
                return;
            }
        }
    }

    /// Starts fan-aware workers; the first one stops answering after
    /// `first_answers` samples, the ones after it do not. The first lists
    /// the usual sensors and the ones after it `replacements_list`.
    struct FanSpawner {
        told: Arc<Mutex<Vec<Told>>>,
        started: Arc<AtomicU32>,
        first_answers: u32,
        replacements_list: Listing,
    }

    impl WorkerSpawner for FanSpawner {
        fn spawn(&self) -> io::Result<WorkerLink> {
            let earlier = self.started.fetch_add(1, Ordering::Relaxed);
            let answers = if earlier == 0 { self.first_answers } else { u32::MAX };
            let listing = if earlier == 0 { Listing::Usual } else { self.replacements_list };
            let (request_reader, request_writer) = io::pipe()?;
            let (frame_reader, frame_writer) = io::pipe()?;
            let told = self.told.clone();
            std::thread::spawn(move || {
                fan_worker(request_reader, frame_writer, told, answers, listing);
            });
            Ok(WorkerLink {
                requests: Box::new(request_writer),
                frames: Box::new(frame_reader),
                process: None,
            })
        }
    }

    fn fan_hardware(first_answers: u32) -> (WorkerHardware, Arc<Mutex<Vec<Told>>>) {
        let (hardware, told, _started) = fan_hardware_replaced_by(first_answers, Listing::Usual);
        (hardware, told)
    }

    /// [`fan_hardware`] whose replacement workers list `replacements_list`.
    /// Also returns how many workers were started.
    fn fan_hardware_replaced_by(
        first_answers: u32,
        replacements_list: Listing,
    ) -> (WorkerHardware, Arc<Mutex<Vec<Told>>>, Arc<AtomicU32>) {
        let told = Arc::new(Mutex::new(Vec::new()));
        let started = Arc::new(AtomicU32::new(0));
        let spawner = FanSpawner {
            told: told.clone(),
            started: started.clone(),
            first_answers,
            replacements_list,
        };
        let mut hardware = WorkerHardware::new(Arc::new(spawner), no_driver);
        hardware.restart_delay = Duration::ZERO;
        hardware.sample_timeout = TEST_SAMPLE_TIMEOUT;
        (hardware, told, started)
    }

    fn told_so_far(told: &Mutex<Vec<Told>>) -> Vec<Told> {
        told.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Waits until the fake worker, on its own thread, has been told `count`
    /// things.
    fn wait_for_told(told: &Mutex<Vec<Told>>, count: usize) -> Vec<Told> {
        poll_until(Instant::now() + PATIENCE, "fake worker", || {
            let now = told_so_far(told);
            if now.len() >= count {
                Ok(now)
            } else {
                Err(format!("expected {count} fan requests | received: {now:?}"))
            }
        })
    }

    fn some_plan(curves: usize) -> FanPlan {
        let curve = syspilot_proto::profile::FanCurve {
            channel: "board.pwm1".into(),
            enabled: true,
            sources: vec!["cpu.temp".into()],
            points: vec![
                syspilot_proto::profile::CurvePoint(30, 20),
                syspilot_proto::profile::CurvePoint(80, 100),
            ],
            hysteresis_c: 0,
            min_duty_pct: 0,
            ramp_pct_per_sec: 10,
        };
        FanPlan { store_directory: "unused".into(), curves: vec![curve; curves] }
    }

    #[test]
    fn a_plan_rides_with_the_next_sample_and_the_controllers_report_comes_back() {
        let (mut hardware, told) = fan_hardware(u32::MAX);
        let mut providers = hardware.providers();
        hardware.set_fan_plan(some_plan(2));
        assert_eq!(hardware.fan_runtime(), Vec::<FanRuntime>::new(), "nothing reported yet");

        let mut values = Vec::new();
        providers[0].sample(&mut values);
        assert_eq!(values, FAKE_VALUES, "the report in front of the sample does not hide it");
        assert_eq!(wait_for_told(&told, 1), [Told::Plan(2)]);
        assert_eq!(hardware.fan_runtime(), manual_report());

        // The same plan is not sent again.
        values.clear();
        providers[0].sample(&mut values);
        assert_eq!(told_so_far(&told), [Told::Plan(2)]);
    }

    #[test]
    fn sleep_and_wake_reach_the_live_worker_without_waiting_for_a_sample() {
        let (mut hardware, told) = fan_hardware(u32::MAX);
        let mut providers = hardware.providers();
        let mut values = Vec::new();
        providers[0].sample(&mut values);

        hardware.set_fans_suspended(true);
        assert_eq!(wait_for_told(&told, 1), [Told::Suspend], "no sample was asked for");
        hardware.set_fans_suspended(true);
        hardware.set_fans_suspended(false);
        assert_eq!(wait_for_told(&told, 2), [Told::Suspend, Told::Resume]);
    }

    #[test]
    fn a_plan_set_while_no_worker_samples_waits_for_the_next_one() {
        let (mut hardware, told) = fan_hardware(u32::MAX);
        hardware.set_fan_plan(some_plan(1));
        hardware.set_fans_suspended(true);
        assert_eq!(told_so_far(&told), Vec::<Told>::new(), "there is no worker to tell");

        let mut providers = hardware.providers();
        let mut values = Vec::new();
        providers[0].sample(&mut values);
        assert_eq!(wait_for_told(&told, 2), [Told::Plan(1), Told::Suspend]);
    }

    #[test]
    fn a_replacement_worker_gets_the_plan_and_a_lost_one_takes_its_report_with_it() {
        // The first worker answers one sample, then goes silent.
        let (mut hardware, told) = fan_hardware(1);
        let mut providers = hardware.providers();
        hardware.set_fan_plan(some_plan(1));
        let mut values = Vec::new();
        providers[0].sample(&mut values);
        wait_for_told(&told, 1);
        assert_eq!(hardware.fan_runtime(), manual_report());

        // The silent worker costs one timeout, and what it reported is gone.
        values.clear();
        providers[0].sample(&mut values);
        assert_eq!(values, [None, None]);
        assert_eq!(hardware.fan_runtime(), Vec::<FanRuntime>::new());

        // Its replacement is told the plan again.
        poll_until(Instant::now() + PATIENCE, "worker provider", || {
            if !hardware.fan_runtime().is_empty() {
                return Ok(());
            }
            values.clear();
            providers[0].sample(&mut values);
            Err("expected the replacement to report | received: nothing".into())
        });
        assert_eq!(wait_for_told(&told, 2), [Told::Plan(1), Told::Plan(1)]);
    }

    /// Regression: a replacement whose sensor list differed from the hub's
    /// went straight back to `Down`, again at every restart, so the values
    /// stayed empty. It was never sampled either, which is what carries the
    /// plan, so a channel the killed worker left in manual mode was never
    /// handed back.
    #[test]
    fn a_replacement_that_found_one_more_sensor_is_kept_and_gets_the_plan() {
        let (mut hardware, told, started) = fan_hardware_replaced_by(1, Listing::NetworkFirst);
        let mut providers = hardware.providers();
        hardware.set_fan_plan(some_plan(1));
        let mut values = Vec::new();
        providers[0].sample(&mut values);
        wait_for_told(&told, 1);

        // The first worker goes silent; the replacement lists a network
        // sensor in front of the two the hub holds.
        values.clear();
        providers[0].sample(&mut values);
        assert_eq!(values, [None, None], "the first worker missed its answer");
        poll_until(Instant::now() + PATIENCE, "worker provider", || {
            values.clear();
            providers[0].sample(&mut values);
            if values == FAKE_VALUES {
                Ok(())
            } else {
                Err(format!(
                    "expected the replacement's values on the hub's two sensors | received: \
                     {values:?}, {} workers started",
                    started.load(Ordering::Relaxed)
                ))
            }
        });
        assert_eq!(
            wait_for_told(&told, 2),
            [Told::Plan(1), Told::Plan(1)],
            "(replacement): expected the plan to reach it"
        );
        assert_eq!(
            started.load(Ordering::Relaxed),
            2,
            "(workers started): expected the replacement to be kept"
        );
        assert_eq!(
            providers[0].sensors().len(),
            2,
            "(provider's sensors): expected the hub's list unchanged"
        );
    }

    #[test]
    fn a_replacement_that_lost_a_sensor_reads_nothing_for_it_and_keeps_the_rest() {
        let (mut hardware, _told, started) = fan_hardware_replaced_by(1, Listing::SecondOnly);
        let mut providers = hardware.providers();
        let mut values = Vec::new();
        providers[0].sample(&mut values);
        values.clear();
        providers[0].sample(&mut values);
        assert_eq!(values, [None, None], "the first worker missed its answer");

        poll_until(Instant::now() + PATIENCE, "worker provider", || {
            values.clear();
            providers[0].sample(&mut values);
            if values == [None, Some(9.0)] {
                Ok(())
            } else {
                Err(format!(
                    "expected [None, Some(9.0)] from the replacement | received: {values:?}, {} \
                     workers started",
                    started.load(Ordering::Relaxed)
                ))
            }
        });
        assert_eq!(started.load(Ordering::Relaxed), 2, "(workers started): expected 2");
    }

    #[test]
    fn a_placement_follows_the_sensors_and_refuses_an_answer_of_the_wrong_length() {
        let (usual_report, _) = Listing::Usual.report_and_answer();
        let usual = specs_of(&usual_report.sensors);
        let (network_first, _) = Listing::NetworkFirst.report_and_answer();
        let more = specs_of(&network_first.sensors);

        assert_eq!(Placement::identity(2).place(&[Some(1.0), None]), Some(vec![Some(1.0), None]));
        let gained = Placement::between(&usual, &more);
        assert_eq!(gained.slots, [Some(1), Some(2)], "(sensors of the hub in the new answer)");
        assert_eq!(
            gained.place(&[Some(7.0), Some(1.0), Some(2.0)]),
            Some(vec![Some(1.0), Some(2.0)])
        );
        assert_eq!(
            gained.place(&[Some(1.0), Some(2.0)]),
            None,
            "(answer of 2 values for a worker that lists 3): expected it refused"
        );
        let lost = Placement::between(&more, &usual);
        assert_eq!(lost.slots, [None, Some(0), Some(1)]);
        assert_eq!(lost.place(&[Some(1.0), Some(2.0)]), Some(vec![None, Some(1.0), Some(2.0)]));
    }

    #[test]
    fn ending_the_sampling_clears_the_report() {
        let (mut hardware, _told) = fan_hardware(u32::MAX);
        let mut providers = hardware.providers();
        hardware.set_fan_plan(some_plan(1));
        let mut values = Vec::new();
        providers[0].sample(&mut values);
        assert_eq!(hardware.fan_runtime(), manual_report());
        drop(providers);
        assert_eq!(hardware.fan_runtime(), Vec::<FanRuntime>::new());
    }

    #[test]
    fn the_worker_executable_is_expected_beside_the_service() {
        // No worker is started here; this pins where it is looked for.
        let expected = std::env::current_exe().unwrap().with_file_name(WORKER_EXECUTABLE);
        assert_eq!(expected.file_name().unwrap(), "syspilot-sensors.exe");
    }
}
