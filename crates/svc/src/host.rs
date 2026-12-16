//! The service's event loop.
//!
//! One thread owns all state and sleeps in a single wait until something
//! happens: a client request, a registry change, a session or power event,
//! or the next thing that is due (a contested retry, a paused watch, a
//! sensor tick). With no client connected and nothing contested there is
//! nothing due, and the wait has no timeout.

use std::io;
use std::sync::Arc;
use std::sync::mpsc::SyncSender;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use syspilot_engine::enforcer::{StateStore, TriggerEvent};
use syspilot_engine::ops::WatchSpec;
use syspilot_hw::Hub;
use syspilot_proto::Instance;
use syspilot_proto::message::{
    DriverState, ErrorCode, Event as ClientEvent, FanAvailability, Refusal, RefusalReason, Request,
    Response, ServiceStatus, StatusProblem, tuning_history_id,
};
use syspilot_proto::profile::{FanCurve, UpdateMode};
use syspilot_proto::sensor::{SectionWriter, SensorList};
use syspilot_proto::win::{MappedSection, SecurityDescriptor};
use syspilot_proto::worker::FanPlan;
use windows_sys::Win32::System::Threading::{INFINITE, WaitForSingleObject};

use crate::core::{self, Core, Effects};
use crate::events::{Event, EventQueue};
use crate::fans;
use crate::hardware::{DRIVER_URL, Hardware};
use crate::logger::SensorLogger;
use crate::mmagent::MmAgentTrigger;
use crate::power::PowerTrigger;
use crate::process_native::NativeProcesses;
use crate::process_rules::Rules;
use crate::process_watch::ProcessWatch;
use crate::region::RegionTrigger;
use crate::tuning::{ApplyMark, Tuner, Tuning};
use crate::updates::{Updater, Updates};
use crate::watch::WatchSet;
use syspilot_proto::process::ProcessId;
use syspilot_proto::process_policy::Change as ProcessChange;

/// The sensor section: writable by the service, readable by local users.
/// The owner is explicit for the reason given at the pipe's descriptor.
const SECTION_SDDL: &str = "O:BAD:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GR;;;AU)";
/// The time between samples while a sensor client or a fan curve reads them.
const SAMPLE_PERIOD: Duration = Duration::from_secs(1);
/// The longest time between samples while only the log reads them. A sample
/// is also the end of an interval for the providers that average over the
/// time since the last one: the energy meter of a processor gives up past a
/// minute, since its counter may have wrapped twice (`EnergyMeter::watts`),
/// and every log row would carry no power. Half of that keeps the readings.
const LOG_SAMPLE_CAP: Duration = Duration::from_secs(30);

/// A client that receives events.
struct Subscriber {
    id: u64,
    sensors: bool,
    sink: SyncSender<ClientEvent>,
}

/// Whether the loop keeps running after an event.
#[derive(PartialEq)]
enum Flow {
    Continue,
    Stop,
}

/// What the host needs besides the core.
pub struct HostParts {
    /// Which pipe and section names to use.
    pub instance: Instance,
    /// Whether this is a console run rather than a Windows service.
    pub console: bool,
    /// The Windows build number, for the status view.
    pub os_build: u32,
    /// Sensors and inventory.
    pub hardware: Box<dyn Hardware>,
    /// Where sensor logs go.
    pub logger: SensorLogger,
    /// The log directory as shown to the user.
    pub log_dir: String,
    /// Where the fan controller keeps the BIOS registers it saved before its
    /// first write, so that a crash cannot lose them. A directory only the
    /// service's own account and administrators can write.
    pub fan_store_directory: String,
    /// What looks for and installs a new version. `None` for a copy that
    /// does not update itself: a console run or a test instance.
    pub updater: Option<Box<dyn Updater>>,
    /// Where Windows Installer logs an update, as shown to the user.
    pub update_log: String,
    /// What reads and sets hardware tuning values. Taken by [`Host::new`].
    pub tuner: Option<Box<dyn Tuner>>,
    /// The mark that outlives an apply the machine did not survive. Taken by
    /// [`Host::new`].
    pub tuning_mark: Option<Box<dyn ApplyMark>>,
}

/// A tuner for a host that was given none: every job fails at once, which
/// the status then says.
struct NoTuner(Arc<EventQueue>);

impl Tuner for NoTuner {
    fn start(&mut self, _job: syspilot_proto::tuning::TuneJob) {
        let problem = "(tuner): expected one for this service | received: none".to_owned();
        self.0.push(Event::TuningFinished(Err(problem)));
    }
}

/// A mark for a host that was given none: nothing is remembered.
struct NoMark;

impl ApplyMark for NoMark {
    fn is_set(&self) -> bool {
        false
    }
    fn set(&mut self) {}
    fn clear(&mut self) {}
}

/// The running service.
pub struct Host<S> {
    parts: HostParts,
    queue: Arc<EventQueue>,
    core: Core<S>,
    process_rules: Result<Rules<NativeProcesses, S>, String>,
    process_watch: Option<ProcessWatch>,
    trace_generation: u64,
    watches: WatchSet,
    section: MappedSection,
    subscribers: Vec<Subscriber>,
    /// Open sensor providers. Exists only while someone may want values.
    hub: Option<Hub>,
    /// Counts sensor sets; clients re-read the list when it changes.
    generation: u32,
    /// When the next sample is due. `None` while nobody needs values.
    next_sample: Option<Instant>,
    /// When the last sample was taken; `None` while nothing is sampled.
    last_sample: Option<Instant>,
    /// Whether a fan curve is followed, which reads sensor values at the
    /// reader period whoever else looks.
    follows_curves: bool,
    /// The time between two samples while a client or a curve reads them:
    /// [`SAMPLE_PERIOD`], shorter only in tests that wait for a tick (see
    /// `Host::sample_every`). See [`sample_period`] for the other cases.
    reader_period: Duration,
    /// The driver state the open providers were probed under.
    probed_driver: Option<DriverState>,
    logger_problem: Option<StatusProblem>,
    /// Requests that need a look at the machine that is still under way.
    /// They are answered when it ends; the loop does not wait for it.
    waiting: Vec<Parked>,
    /// Whether the hardware or the tuning said "later" to something since
    /// the last check. Nothing polls for the end: the hardware's notifier
    /// queues [`Event::LookEnded`], the tuner's job ends with
    /// [`Event::TuningFinished`], and a worker that never reports is
    /// asked about at [`Hardware::look_deadline`].
    look_pending: bool,
    started: Instant,
    /// The curves the hardware was last told to follow; `None` until the
    /// first plan, which a service that accepts curves sends even when it
    /// has none, so that a worker hands back what a crash left (see
    /// [`FanPlan`]). A service that does not accept curves sends no plan.
    fan_plan: Option<Vec<FanCurve>>,
    /// What clients were last told about the fan controller.
    fan_watch: fans::Watch,
    /// When and whether SysPilot updates itself.
    updates: Updates,
    /// When and whether tuning settings are applied.
    tuning: Tuning,
}

/// Where a request's answer goes.
type Reply = SyncSender<Response>;

/// A request waiting for a look at the machine, with who asked.
struct Parked {
    request: Request,
    elevated: bool,
    sid: Option<String>,
    reply: Reply,
}

fn unix_millis() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_millis() as u64)
}

impl<S: StateStore + Clone + 'static> Host<S> {
    /// Creates the sensor section and the host. The pipe is not served yet;
    /// see [`crate::pipe::start`].
    pub fn new(core: Core<S>, queue: Arc<EventQueue>, mut parts: HostParts) -> io::Result<Self> {
        let security = SecurityDescriptor::from_sddl(SECTION_SDDL)?;
        let section = MappedSection::create(&parts.instance.sensor_section_name(), &security)?;
        // A profile that couldn't be read stands in as the default, whose
        // mode looks for updates. Whoever turned them off must not get a
        // network look because a file was held: Off until it is read.
        let update_mode =
            if core.profile_unread() { UpdateMode::Off } else { core.profile().updates };
        let mut updates = Updates::new(
            parts.updater.take(),
            update_mode,
            std::mem::take(&mut parts.update_log),
            Instant::now(),
        );
        if core.profile_unread() {
            updates.hold_mode_until_read();
        }
        let tuner = parts.tuner.take().unwrap_or_else(|| Box::new(NoTuner(queue.clone())));
        let mark = parts.tuning_mark.take().unwrap_or_else(|| Box::new(NoMark));
        // Nothing is known of the settings while the profile can't be read:
        // the default's none must not clear the mark of an apply that
        // Windows didn't survive (decision 54).
        let settings = (!core.profile_unread()).then(|| core.profile().tuning.clone());
        let tuning = Tuning::new(tuner, mark, settings, Instant::now());
        let for_hardware = queue.clone();
        parts.hardware.notify_when_look_ends(Arc::new(move || for_hardware.push(Event::LookEnded)));
        Ok(Self {
            updates,
            tuning,
            watches: WatchSet::new(queue.clone()),
            parts,
            queue,
            process_rules: Rules::load(NativeProcesses, core.store.clone()),
            process_watch: None,
            trace_generation: 0,
            core,
            section,
            subscribers: Vec::new(),
            hub: None,
            generation: 0,
            next_sample: None,
            last_sample: None,
            follows_curves: false,
            reader_period: SAMPLE_PERIOD,
            probed_driver: None,
            logger_problem: None,
            waiting: Vec::new(),
            look_pending: false,
            started: Instant::now(),
            fan_plan: None,
            fan_watch: fans::Watch::default(),
        })
    }

    /// Makes the host sample every `period`, so that a test that waits for a
    /// tick (a client that left is noticed by the tick that fails to reach
    /// it) doesn't wait a whole [`SAMPLE_PERIOD`]. The service never calls it.
    #[cfg(test)]
    fn sample_every(&mut self, period: Duration) {
        self.reader_period = period;
    }

    /// Applies the profile, then serves events until told to stop.
    pub fn run(&mut self) {
        self.core.boot();
        self.start_process_rules();
        self.parts.logger.configure(self.core.profile().logging.clone());
        self.settle();
        loop {
            while let Some(event) = self.queue.pop() {
                if self.handle(event) == Flow::Stop {
                    return self.shut_down();
                }
            }
            self.run_due(Instant::now());
            let timeout = self.time_until_next_wake(Instant::now());
            // Round up: waking a millisecond early would find nothing due
            // and loop once more for nothing.
            let timeout_ms = timeout.map_or(INFINITE, |wait| {
                wait.as_micros().div_ceil(1000).min(u128::from(INFINITE - 1)) as u32
            });
            // SAFETY: the queue's event handle is valid for as long as the
            // queue, which `self` keeps alive.
            unsafe { WaitForSingleObject(self.queue.signal(), timeout_ms) };
        }
    }

    fn shut_down(&mut self) {
        self.broadcast(ClientEvent::Stopping, false);
        self.subscribers.clear();
        // Dropping the parked requests fails them for their clients.
        self.waiting.clear();
        self.parts.hardware.release();
        self.parts.logger.close();
        self.tuning.stopping();
        self.stop_sampling();
        // Ends the sensor worker and waits for it. An installer replaces
        // the worker's file as soon as the service reports itself stopped,
        // which it cannot while the worker still runs.
        self.hub = None;
        // The pipe outlives the loop until the process exits; requests
        // that still arrive must fail instead of waiting for an answer.
        self.queue.close();
    }

    fn handle(&mut self, event: Event) -> Flow {
        match event {
            Event::Stop => return Flow::Stop,
            Event::Process { generation, id, started } => {
                if generation == self.trace_generation
                    && let Ok(rules) = &mut self.process_rules
                {
                    if started {
                        rules.started(id);
                    } else {
                        rules.exited(id);
                    }
                    // Piggyback on process traffic. Never wake an idle host to check drift.
                    rules.check(Instant::now());
                    if !rules.has_rules() {
                        self.process_watch = None;
                    }
                }
            }
            Event::ProcessTraceProblem { generation, stopped } => {
                if generation == self.trace_generation
                    && let Ok(rules) = &mut self.process_rules
                {
                    if stopped {
                        self.process_watch = None;
                        rules
                            .record("Process monitoring stopped. Save a rule to try again.".into());
                    } else {
                        rules.record(
                            "Windows dropped process events. Checking running processes again."
                                .into(),
                        );
                        rules.reconcile();
                    }
                }
            }
            Event::Request { request, elevated, sid, reply } => {
                return self.answer_or_park(*request, elevated, sid, reply);
            }
            Event::Subscribe { id, sensors, sink } => {
                self.subscribers.push(Subscriber { id, sensors, sink });
                self.settle();
            }
            Event::Unsubscribed(id) => {
                self.subscribers.retain(|subscriber| subscriber.id != id);
                self.settle();
                // The app closing is what an automatic update waits for.
                let clients = self.subscribers.len();
                self.update_step(|updates| updates.install_if_wanted(clients));
            }
            Event::UpdateFinished { job, outcome } => {
                let (clients, now) = (self.subscribers.len(), Instant::now());
                self.update_step(|updates| {
                    updates.finished(job, outcome, clients, now, unix_millis() / 1000);
                });
            }
            Event::RegistryChanged(id) => {
                if let Some(spec) = self.watches.fired(id, Instant::now()) {
                    self.key_changed(spec);
                }
            }
            Event::PowerSourceChanged => self.power_trigger(PowerTrigger::SourceChanged),
            Event::TuningFinished(outcome) => {
                self.tuning_step(|tuning| tuning.finished(outcome, Instant::now()));
                // The end of the first look is what a parked status waits for.
                if self.look_pending {
                    self.resume_after_look();
                }
            }
            Event::LookEnded => {
                if self.look_pending {
                    self.resume_after_look();
                } else {
                    // Nothing waits for what the look found: a worker started
                    // for a client that has left, or one that a request
                    // collected already.
                    self.parts.hardware.release();
                }
            }
            Event::RegionFinished(outcome) => {
                let effects =
                    self.core.region_finished(outcome, Instant::now(), unix_millis() / 1000);
                self.after_keeper(effects);
                self.sync_watches();
            }
            Event::MmAgentFinished(outcome) => {
                let effects = self.core.mmagent_finished(outcome, Instant::now());
                self.after_keeper(effects);
                self.sync_watches();
            }
            Event::SessionLogon(session) => {
                if let Some(sid) = syspilot_engine::win::session_user_sid(session) {
                    self.user_logged_on(sid);
                }
                // The vendor's own tool starts with the session and may write
                // its values over a setting.
                self.tuning_step(|tuning| tuning.logged_on(Instant::now()));
            }
            // An open handle into the hive of the user who left keeps Windows
            // from unloading it, so the watches go with the session. Windows
            // sends this while the session is still ending, so the session
            // list may still name it and its hive may still be loaded:
            // nothing is read here. The enforcer takes the user of that
            // session as signed out unless another session names them, and
            // the watches are listed again without them.
            Event::SessionLogoff(session) => {
                self.core.enforcer().session_ended(session);
                self.sync_watches();
            }
            // Buffered log rows should not be lost if the machine does not
            // come back, and the fans go back to the BIOS before it sleeps.
            Event::Suspend => {
                self.parts.logger.close();
                self.parts.hardware.set_fans_suspended(true);
            }
            Event::Resume => {
                self.parts.hardware.set_fans_suspended(false);
                self.trigger(&TriggerEvent::Resume);
                self.power_trigger(PowerTrigger::Resume);
                self.region_trigger(&RegionTrigger::Resume);
                self.mmagent_trigger(MmAgentTrigger::Resume);
                self.sync_watches();
                self.tuning_step(|tuning| tuning.resumed(Instant::now()));
            }
        }
        Flow::Continue
    }

    /// Answers a request, unless it needs a look at the machine that is
    /// still under way: then it is parked and answered when the look ends.
    /// The client waits either way, but the loop stays free to enforce.
    fn answer_or_park(
        &mut self,
        request: Request,
        elevated: bool,
        sid: Option<String>,
        reply: Reply,
    ) -> Flow {
        let must_wait = match request {
            // Both looks are started before either is waited for.
            Request::Status => {
                let tuning = self.tuning.first_look_pending(Instant::now());
                self.parts.hardware.report_pending() || tuning
            }
            Request::SystemInfo => self.parts.hardware.report_pending(),
            Request::Sensors => self.hub.is_none() && self.parts.hardware.providers_pending(),
            _ => false,
        };
        if must_wait {
            self.look_pending = true;
            self.waiting.push(Parked { request, elevated, sid, reply });
            return Flow::Continue;
        }
        let (response, effects) = self.respond(request, elevated, sid.as_deref());
        // The client may have gone; that is its business.
        let _ = reply.send(response);
        self.after_effects(effects);
        if effects.stop { Flow::Stop } else { Flow::Continue }
    }

    /// Takes up what was put off for a look at the machine. Whatever still
    /// has to wait says so again and is taken up when the look it waits for
    /// ends, which queues an event of its own.
    fn resume_after_look(&mut self) {
        self.look_pending = false;
        for parked in std::mem::take(&mut self.waiting) {
            // None of the requests that can be parked stops the service.
            let _ = self.answer_or_park(parked.request, parked.elevated, parked.sid, parked.reply);
        }
        self.settle();
        if !self.look_pending {
            self.parts.hardware.release();
        }
    }

    /// Lets the settings kept per user reach the user `sid`, who signed in,
    /// and watches their keys.
    fn user_logged_on(&mut self, sid: String) {
        self.retry_process_rules();
        self.trigger(&TriggerEvent::Logon { sid: sid.clone() });
        self.region_trigger(&RegionTrigger::Logon(sid));
        self.sync_watches();
    }

    /// Runs an enforcement trigger and reports what it changed. What it
    /// watches afterwards is up to the caller ([`Self::sync_watches`], once
    /// at the end of the handler): listing the keys opens each of them.
    fn trigger(&mut self, event: &TriggerEvent) {
        let effects = self.core.trigger(event);
        if effects.profile {
            // A profile that couldn't be read at start was read now: the
            // parts that keep a copy of it take it in, as after a change.
            self.after_effects(effects);
        } else if effects.states {
            self.broadcast(ClientEvent::StatesChanged, false);
        }
    }

    /// Lets the power settings react and tells subscribers when the status
    /// they show changed, or the history has a new line about what they did.
    fn power_trigger(&mut self, trigger: PowerTrigger) {
        let effects = self.core.power_trigger(trigger, Instant::now());
        self.after_keeper(effects);
    }

    /// Lets the time and language settings react, and tells subscribers
    /// what changed. The caller syncs the watches, as for [`Self::trigger`].
    fn region_trigger(&mut self, trigger: &RegionTrigger) {
        let effects = self.core.region_trigger(trigger, Instant::now());
        self.after_keeper(effects);
    }

    /// Lets the `MMAgent` settings react, and tells subscribers what changed.
    fn mmagent_trigger(&mut self, trigger: MmAgentTrigger) {
        let effects = self.core.mmagent_trigger(trigger);
        self.after_keeper(effects);
    }

    /// Tells subscribers what the power, time-and-language or `MMAgent`
    /// settings changed. The caller syncs the watches to what they now keep.
    fn after_keeper(&mut self, effects: Effects) {
        if effects.power || effects.region || effects.mmagent {
            self.broadcast(ClientEvent::StatusChanged, false);
        }
        if effects.states {
            self.broadcast(ClientEvent::StatesChanged, false);
        }
    }

    /// A watched key changed: the enforcer, the power settings and the time
    /// and language settings each look at what concerns them.
    fn key_changed(&mut self, spec: WatchSpec) {
        let power = self.core.power_watched(&spec);
        let region = self.core.region_watched(&spec).then(|| RegionTrigger::changed_in(&spec.hive));
        let mmagent = self.core.mmagent_watched(&spec);
        self.trigger(&TriggerEvent::Change(spec));
        if power {
            self.power_trigger(PowerTrigger::Changed);
        }
        if let Some(trigger) = region {
            self.region_trigger(&trigger);
        }
        if mmagent {
            self.mmagent_trigger(MmAgentTrigger::Changed);
        }
        self.sync_watches();
    }

    /// Brings the registry watches in line with what the enforcer, the power
    /// settings and the time and language settings keep now. Each handler
    /// that can change that calls it once, when it is done: it opens every
    /// applied unit's keys.
    ///
    /// A watch that is new here (the first for a key, or the one that moved
    /// down to a key just created) reports only what happens after it is
    /// armed, so the enforcer looks at its units once more right after, and
    /// the power settings and the time and language settings at what they
    /// keep (decision 53).
    fn sync_watches(&mut self) {
        let mut wanted = self.core.enforcer().watches();
        wanted.extend(self.core.power_watches());
        wanted.extend(self.core.region_watches());
        wanted.extend(self.core.mmagent_watches());
        // The enforcer's power tweaks watch the same plans key.
        wanted.sort();
        wanted.dedup();
        let armed = self.watches.reconcile(&wanted);
        if self.core.enforcer().recheck_armed(&armed) {
            self.broadcast(ClientEvent::StatesChanged, false);
        }
        // The restore a keeper makes here doesn't sync the watches again:
        // none is new, and a notification of its own finds nothing to do.
        let effects = self.core.recheck_keepers(&armed, Instant::now());
        self.after_keeper(effects);
    }

    /// Lets `step` act on the updates and tells subscribers when what they
    /// are shown about them has changed.
    fn update_step(&mut self, step: impl FnOnce(&mut Updates)) {
        let before = self.updates.status();
        step(&mut self.updates);
        if self.updates.status() != before {
            self.broadcast(ClientEvent::StatusChanged, false);
        }
    }

    /// Lets `step` act on the tuning and tells subscribers when what they
    /// are shown about it has changed, or the history has a new line about
    /// what it did.
    fn tuning_step(&mut self, step: impl FnOnce(&mut Tuning)) {
        let before = self.tuning.status();
        step(&mut self.tuning);
        if self.tuning.status() != before {
            self.broadcast(ClientEvent::StatusChanged, false);
        }
        self.write_tuning_history();
    }

    /// Has what the tuning did on its own written to the history, under the
    /// ID of each device, and tells subscribers when that added a line. The
    /// tuning doesn't reach the enforcer, which owns the history.
    fn write_tuning_history(&mut self) {
        let events = self.tuning.take_events();
        let told = !events.is_empty();
        for event in events {
            let id = tuning_history_id(&event.device);
            self.core.enforcer().note_as(&id, event.kind, event.detail, event.note);
        }
        if told {
            self.broadcast(ClientEvent::StatesChanged, false);
        }
    }

    /// Looks for a new version or installs it, on a client's request.
    fn update_on_request(&mut self, install: bool) -> Response {
        let mut asked = Ok(());
        self.update_step(|updates| {
            asked = if install { updates.install_now() } else { updates.check_now() };
        });
        match asked {
            Ok(()) => Response::Ok,
            Err(reason) => Response::Refused(Refusal::new(ErrorCode::Unsupported, reason)),
        }
    }

    /// Watches for launches and applies saved rules to what already runs,
    /// when there are rules or restorations to finish.
    fn start_process_rules(&mut self) {
        if self.process_rules.as_ref().is_ok_and(Rules::has_rules) {
            let watch = self.watch_processes();
            if let Ok(rules) = &mut self.process_rules {
                if let Err(error) = watch {
                    rules.record(error);
                }
                rules.reconcile();
            }
        }
    }

    /// Reads process rules that couldn't be read before, on a sign-in, the
    /// same trigger that retries a profile that couldn't be read. Without
    /// this, rules unreadable at start stay unapplied until an administrator
    /// happens to open the Processes page.
    fn retry_process_rules(&mut self) {
        if self.process_rules.is_err() {
            self.process_rules = Rules::load(NativeProcesses, self.core.store.clone());
            self.start_process_rules();
        }
    }

    /// Starts the watcher if it is off and reports whether it just started.
    fn watch_processes(&mut self) -> Result<bool, String> {
        if self.process_watch.is_none() {
            self.trace_generation = self.trace_generation.wrapping_add(1);
            let generation = self.trace_generation;
            let queue = self.queue.clone();
            let errors = self.queue.clone();
            self.process_watch = Some(
                ProcessWatch::start(
                    &self.parts.instance,
                    Arc::new(move |pid, created, started| {
                        queue.push(Event::Process {
                            generation,
                            id: ProcessId { pid, created },
                            started,
                        })
                    }),
                    Arc::new(move |stopped| {
                        errors.push(Event::ProcessTraceProblem { generation, stopped })
                    }),
                )
                .map_err(|error| format!("Can't watch for process launches. {error}"))?,
            );
            return Ok(true);
        }
        Ok(false)
    }

    fn process_request(&mut self, change: Option<ProcessChange>) -> Result<Response, String> {
        let reloaded = self.process_rules.is_err();
        if reloaded {
            self.process_rules = Rules::load(NativeProcesses, self.core.store.clone());
        }
        // Arm before the scan to cover starts between enumeration and subscription.
        let has_previous_rules = self.process_rules.as_ref().is_ok_and(Rules::has_rules);
        let saving = matches!(change, Some(ProcessChange::Save(_))) && self.process_rules.is_ok();
        let restarted = ((reloaded && has_previous_rules) || saving) && self.watch_processes()?;
        let rules = self.process_rules.as_mut().map_err(|error| error.clone())?;
        let result = change.map(|change| rules.change(change));
        if restarted && has_previous_rules {
            // Launches for any saved path could have been missed while monitoring was off.
            rules.reconcile();
        }
        if !rules.has_rules() {
            self.process_watch = None;
        }
        if let Some(result) = result {
            result?;
            Ok(Response::Ok)
        } else {
            let mut report = rules.report();
            if rules.has_rules() && self.process_watch.is_none() {
                report
                    .history
                    .insert(0, "Process monitoring is off. Save a rule to try again.".into());
            }
            Ok(Response::ProcessRules(report))
        }
    }

    fn respond(
        &mut self,
        request: Request,
        elevated: bool,
        sid: Option<&str>,
    ) -> (Response, Effects) {
        if let Some(refused) = core::refusal(&request, elevated) {
            return (refused, Effects::default());
        }
        // Values are judged against the devices here, where they are known;
        // the core checks the shape and stores the settings.
        let settings = match &request {
            Request::SetTuning(settings) => Some(settings),
            Request::SetProfile(profile) => Some(&profile.tuning),
            _ => None,
        };
        if let Some(reason) = settings.and_then(|settings| self.tuning.refusal(settings)) {
            let refused = Response::Refused(Refusal::new(ErrorCode::Invalid, reason));
            return (refused, Effects::default());
        }
        let response = match request {
            Request::ProcessRules | Request::ChangeProcess(_) => {
                let change =
                    if let Request::ChangeProcess(change) = request { Some(change) } else { None };
                self.process_request(change).unwrap_or_else(|error| {
                    Response::Refused(Refusal::new(ErrorCode::Failed, RefusalReason::Stated(error)))
                })
            }
            Request::CheckForUpdate => self.update_on_request(false),
            Request::InstallUpdate => self.update_on_request(true),
            Request::ApplyTuning => {
                self.tuning_step(|tuning| tuning.apply_again(Instant::now()));
                Response::Ok
            }
            // What another tool changed since the last look shows up with the
            // event that the look ends in.
            Request::RefreshTuning => {
                // Not through `tuning_step`: this only schedules a look, which
                // changes nothing clients are shown until it ends.
                self.tuning.refresh_if_stale(Instant::now());
                Response::Ok
            }
            Request::Status => Response::Status(Box::new(self.status(sid))),
            Request::Sensors => Response::Sensors(self.sensor_list()),
            Request::SystemInfo => Response::SystemInfo(self.parts.hardware.system_info()),
            Request::Hello { .. } | Request::Subscribe { .. } => {
                // The pipe module answers these; reaching here is a bug in it.
                let message = "(request): expected the connection layer to handle this";
                let reason = RefusalReason::Invalid(message.into());
                Response::Refused(Refusal::new(ErrorCode::Invalid, reason))
            }
            request => return self.core.handle_as(request, elevated, sid),
        };
        (response, Effects::default())
    }

    fn after_effects(&mut self, effects: Effects) {
        if effects.logging {
            self.parts.logger.configure(self.core.profile().logging.clone());
            self.logger_problem = None;
        }
        if effects.updates {
            let (mode, clients) = (self.core.profile().updates, self.subscribers.len());
            if self.updates.mode_unread() && !self.core.profile_unread() {
                // The profile was read after a start that held it, by a wake,
                // a sign-in or a request such as "Apply again": nobody
                // switched updates on, so the first look is the one a start
                // would have made, not one at once.
                let started = self.started;
                self.update_step(|updates| {
                    updates.set_mode_read_late(mode, clients, started, Instant::now());
                });
            } else {
                self.update_step(|updates| updates.set_mode(mode, clients, Instant::now()));
            }
        }
        // Whether or not they differ from the default's: a start that held
        // the profile has to learn that they are known now, which also ends
        // its hold when no setting is in effect.
        let read_late = self.tuning.settings_unread() && !self.core.profile_unread();
        if read_late {
            let settings = self.core.profile().tuning.clone();
            self.tuning_step(|tuning| tuning.set_settings_read_late(settings, Instant::now()));
        } else if effects.tuning {
            let settings = self.core.profile().tuning.clone();
            self.tuning_step(|tuning| tuning.set_settings(settings, Instant::now()));
        }
        if effects.profile {
            self.broadcast(ClientEvent::ProfileChanged, false);
        }
        if effects.power || effects.region || effects.mmagent {
            self.broadcast(ClientEvent::StatusChanged, false);
        }
        if effects.states {
            self.broadcast(ClientEvent::StatesChanged, false);
        }
        if effects != Effects::default() {
            self.settle();
        }
    }

    fn status(&mut self, sid: Option<&str>) -> ServiceStatus {
        let report = self.parts.hardware.driver();
        // A driver that appeared or went away changes which sensors exist.
        if self.hub.is_some() && self.probed_driver.as_ref() != Some(&report.state) {
            // Reopened by `settle`, at once or when the look has ended; a
            // client that asks for the list in between waits for it.
            self.hub = None;
            self.stop_sampling();
            self.settle();
            self.broadcast(ClientEvent::SensorsChanged, false);
        }
        let mut problems = self.core.problems();
        problems.extend(self.logger_problem.clone());
        let layout = self.parts.hardware.fan_layout();
        let runtime = self.parts.hardware.fan_runtime();
        let fans =
            fans::merge(&layout, &self.core.profile().fans, &runtime, self.core.fan_control());
        self.core.mmagent_ensure_read();
        ServiceStatus {
            version: env!("CARGO_PKG_VERSION").into(),
            instance: self.parts.instance.name().into(),
            uptime_secs: self.started.elapsed().as_secs(),
            console: self.parts.console,
            driver: report.state,
            driver_url: DRIVER_URL.into(),
            features: report.features,
            subscribers: self.subscribers.len() as u32,
            sampling: self.next_sample.is_some(),
            os_build: self.parts.os_build,
            log_dir: self.parts.log_dir.clone(),
            fan_control: self.core.fan_control(),
            fans,
            update: self.updates.status(),
            tuning: self.tuning.status(),
            power: self.core.power_status(),
            region: self.core.region_status(sid),
            mmagent: self.core.mmagent_status(),
            problems,
        }
    }

    fn sensor_list(&mut self) -> SensorList {
        if self.hub.is_none() {
            self.open_hub();
        }
        let list = self.hub.as_ref().map(|hub| hub.list().clone()).unwrap_or_default();
        // A list requested by a client that does not stay is not a reason
        // to keep the providers open.
        self.settle();
        list
    }

    /// Opens the sensor providers as a new sensor set.
    fn open_hub(&mut self) {
        self.probed_driver = Some(self.parts.hardware.driver().state);
        self.generation += 1;
        self.hub = Some(Hub::new(self.parts.hardware.providers(), self.generation));
    }

    /// Brings watches, providers and the sampling timer in line with what
    /// is currently needed. Cheap when nothing changed.
    fn settle(&mut self) {
        self.sync_watches();
        let follows_curves = self.fan_curves_to_follow();
        self.follows_curves = follows_curves;
        self.sync_fan_plan(follows_curves);
        // A curve needs the worker and its sensors even when nobody looks.
        let wants_values = self.parts.logger.is_enabled()
            || self.subscribers.iter().any(|subscriber| subscriber.sensors)
            || follows_curves;
        if wants_values {
            if self.hub.is_none() {
                if self.parts.hardware.providers_pending() {
                    // Taken up again by `resume_after_look`.
                    self.look_pending = true;
                    return;
                }
                self.open_hub();
            }
            match (self.next_sample, self.last_sample) {
                (None, _) => self.next_sample = Some(Instant::now()),
                // Sampling goes on, perhaps for a reader that has just come
                // while only the log was reading: the sample it waits for is
                // not due at the log's pace but at the reader period after
                // the last one.
                (Some(due), Some(last)) => {
                    self.next_sample = Some(due.min(last + self.sample_period()));
                }
                (Some(_), None) => {}
            }
        } else {
            self.stop_sampling();
            // Connected clients may still ask for the list; keep it for them.
            if self.subscribers.is_empty() {
                self.hub = None;
            }
            // A look started for someone who has left ends with its worker
            // (here, or at its `LookEnded`).
            if !self.look_pending {
                self.parts.hardware.release();
            }
        }
        // Dropping the hub ended the worker and with it the controller.
        self.poll_fans();
    }

    /// Whether the enabled curves are to be followed: this service accepts
    /// them, there is one, and the board may follow them. `false` is the
    /// idle state: no worker is kept for the fans. Before the first look at
    /// the machine the board is not known, and the curves count, so that the
    /// look happens.
    fn fan_curves_to_follow(&mut self) -> bool {
        if fans::enabled(self.core.profile()).next().is_none() || !self.core.fan_control() {
            return false;
        }
        match self.parts.hardware.known_fan_layout() {
            Some(layout) => layout.availability == FanAvailability::Controllable,
            None => true,
        }
    }

    /// Hands the hardware the curves to follow (the enabled ones when
    /// `follows_curves`, none otherwise) when they differ from the last ones.
    /// The first plan goes out even when it has no curve: the worker that
    /// receives it hands back any channel a crashed worker left in manual
    /// mode, and a plan with no curve is how it learns where the record is.
    ///
    /// Every settle comes here, and nearly every one finds the same curves:
    /// they are compared in place and copied only when the plan changes.
    fn sync_fan_plan(&mut self, follows_curves: bool) {
        if !self.core.fan_control() {
            return;
        }
        let wanted = fans::enabled(self.core.profile()).filter(|_| follows_curves);
        if self.fan_plan.as_ref().is_some_and(|plan| plan.iter().eq(wanted)) {
            return;
        }
        let curves =
            if follows_curves { fans::enabled_curves(self.core.profile()) } else { Vec::new() };
        // One copy is kept to compare with the next look; the plan takes the
        // curves themselves.
        self.fan_plan = Some(curves.clone());
        let plan = FanPlan { store_directory: self.parts.fan_store_directory.clone(), curves };
        self.parts.hardware.set_fan_plan(plan);
    }

    /// Looks at what the controller reports and tells subscribers when
    /// something they show has changed.
    fn poll_fans(&mut self) {
        // Compared where the report is kept: this runs after every sample
        // and almost always finds the same report.
        let mut changed = false;
        let watch = &mut self.fan_watch;
        self.parts.hardware.with_fan_runtime(&mut |runtime| changed = watch.changed(runtime));
        if changed {
            self.broadcast(ClientEvent::StatusChanged, false);
        }
    }

    /// The time to the next sample from the last one, for what reads them now.
    fn sample_period(&self) -> Duration {
        let sensor_clients = self.subscribers.iter().any(|subscriber| subscriber.sensors);
        sample_period(
            self.reader_period,
            sensor_clients || self.follows_curves,
            self.parts.logger.interval(),
        )
    }

    fn stop_sampling(&mut self) {
        self.last_sample = None;
        if self.next_sample.take().is_some() {
            // An empty sample tells readers the values they hold are stale.
            if let Ok(mut writer) = SectionWriter::new(self.section.words()) {
                writer.publish(0, self.generation, []);
            }
        }
    }

    /// Does whatever has become due: retries, resumed watches, a sample.
    fn run_due(&mut self, now: Instant) {
        // A look that has gone on too long: its end is the worker's silence.
        // Also with `look_pending` clear: the client it was for may have
        // left, and the worker still has to be given up on.
        if self.parts.hardware.look_deadline(now) == Some(Duration::ZERO) {
            self.resume_after_look();
        }
        if self.core.enforcer().time_until_deadline() == Some(Duration::ZERO) {
            self.trigger(&TriggerEvent::Timer);
            self.sync_watches();
        }
        for spec in self.watches.resume_due(now) {
            self.key_changed(spec);
        }
        if self.next_sample.is_some_and(|due| due <= now) {
            self.sample(now);
        }
        // Every wake comes here, so the status is copied only when there is
        // update work to compare it around.
        if self.updates.is_due(now) {
            self.update_step(|updates| updates.run_due(now));
        }
        self.tuning.run_due(now);
        let effects = self.core.region_run_due(now);
        if effects != Effects::default() {
            self.after_keeper(effects);
            self.sync_watches();
        }
    }

    fn sample(&mut self, now: Instant) {
        let Some(hub) = self.hub.as_mut() else { return };
        hub.sample();
        // One reading of the clock for the section and the log row.
        let unix_ms = unix_millis();
        if let Ok(mut writer) = SectionWriter::new(self.section.words()) {
            writer.publish(unix_ms, self.generation, hub.samples());
        }
        // A row is due by the instant the sample was scheduled for, not by
        // when the loop woke or the worker answered: those vary, and the
        // schedule is one period apart exactly (see `SensorLogger::record`).
        let scheduled = self.next_sample.unwrap_or(now);
        let recorded =
            self.parts.logger.record(scheduled, unix_ms / 1000, hub.list(), hub.values());
        let problem = recorded
            .err()
            .map(|error| StatusProblem::SensorLogFailed { detail: error.to_string() });
        if problem.is_some() != self.logger_problem.is_some() {
            self.logger_problem = problem;
            self.broadcast(ClientEvent::StatusChanged, false);
        }
        let readers = |host: &Self| host.subscribers.iter().any(|subscriber| subscriber.sensors);
        let had_readers = readers(self);
        self.broadcast(ClientEvent::Sampled, true);
        let has_readers = readers(self);
        self.poll_fans();
        // Keep a steady rhythm, but do not try to catch up after a stall
        // (sleep, a slow provider): skip to the next whole period. The
        // period is the one for those who read now, so that the sample that
        // found the last client gone already waits for the log's interval.
        let period = self.sample_period();
        let due = self.next_sample.map_or(now, |due| due + period);
        self.next_sample = Some(if due > now { due } else { now + period });
        self.last_sample = Some(now);
        // The tick is also how a vanished sensor client is noticed.
        if tick_settles(had_readers, has_readers, self.parts.logger.is_enabled()) {
            self.settle();
        }
    }

    /// Sends `event` to every subscriber, or only to those reading sensors.
    /// A subscriber that is gone or has stopped reading is dropped, which
    /// closes its connection.
    fn broadcast(&mut self, event: ClientEvent, sensors_only: bool) {
        self.subscribers.retain(|subscriber| {
            (sensors_only && !subscriber.sensors) || subscriber.sink.try_send(event).is_ok()
        });
    }

    fn time_until_next_wake(&mut self, now: Instant) -> Option<Duration> {
        let until = |at: Instant| at.saturating_duration_since(now);
        [
            self.core.enforcer().time_until_deadline(),
            self.watches.next_resume().map(until),
            self.next_sample.map(until),
            self.parts.hardware.look_deadline(now),
            self.updates.next_wake(now),
            self.tuning.next_wake(now),
            self.core.region_next_wake(now),
        ]
        .into_iter()
        .flatten()
        .min()
    }
}

/// The time between two samples. `reader_period` while a sensor client or a
/// fan curve reads them. While only the log does (`log_interval` is `Some`),
/// the log's interval, since [`SensorLogger::record`] drops every sample before
/// it and each one costs a round trip to the worker and a read of every due
/// provider; at most [`LOG_SAMPLE_CAP`], so that the providers that need a
/// recent previous reading still get one. Never below `reader_period`.
fn sample_period(
    reader_period: Duration,
    readers: bool,
    log_interval: Option<Duration>,
) -> Duration {
    match log_interval {
        Some(interval) if !readers => interval.min(LOG_SAMPLE_CAP).max(reader_period),
        _ => reader_period,
    }
}

/// Whether a sample tick has to settle what the service samples for: when
/// the tick found the last client reading sensors gone, or when no client
/// reads and nothing is logged, so that sampling stops unless a fan curve
/// needs it.
///
/// Not on every tick without a reader: with logging on that is every
/// log interval (see [`sample_period`]) for as long as the service runs, and
/// settling lists and resolves every watched key again.
fn tick_settles(had_readers: bool, has_readers: bool, logging: bool) -> bool {
    !has_readers && (had_readers || !logging)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hardware::FakeHardware;
    use crate::pipe;
    use crate::privilege::is_process_elevated;
    use crate::region::{FakeRegionRunner, RegionJob, RegionKeeper};
    use crate::testing::{SAVER_PLAN, balanced_when_plugged_in_saver_on_battery};
    use crate::tuning::{FakeApplyMark, FakeTuner};
    use crate::updates::{FakeUpdater, Job};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::thread::JoinHandle;
    use syspilot_engine::fake::{FakeOs, FakePowerOptions, FakeRegistry, FakeTimeAndLanguage};
    use syspilot_engine::os::{Hive, Os, OsError, RegValue, Registry, UserLanguageSettings};
    use syspilot_engine::store::MemoryStateStore;
    use syspilot_engine::win::WinRegistry;
    use syspilot_proto::catalog::Catalog;
    use syspilot_proto::message::{FanChannelStatus, FanPhase, FanReadOnly, FanRuntime, FanStatus};
    use syspilot_proto::message::{HistoryKind, POWER_HISTORY_ID};
    use syspilot_proto::message::{UpdateState, UpdateStatus};
    use syspilot_proto::power::{BALANCED_PLAN, PowerConfig};
    use syspilot_proto::profile::{LoggingConfig, Profile};
    use syspilot_proto::region::RegionChange;
    use syspilot_proto::tuning::{
        TunedDevice, TuningControl, TuningKind, TuningSetting, TuningState, TuningUnit,
    };
    use syspilot_proto::update::UpdaterReport;
    use syspilot_proto::win::ReadOnlySection;
    use syspilot_proto::{Client, EventStream};

    const KEY: &str = r"SOFTWARE\SysPilot-Test\Host";
    const CATALOG: &str = r#"
[[tweak]]
id = "other.scratch"
title = "Scratch value"
summary = "Sets a scratch value."
level = "simple"
category = "other"
source = "https://learn.microsoft.com/windows/"
[[tweak.action]]
registry = { scope = "machine", key = 'SOFTWARE\SysPilot-Test\Host', name = "Value", data = { dword = 1 } }
"#;

    /// The directory the host hands the controller; the fake hardware only
    /// records it.
    const FAN_STORE: &str = r"C:\fake\SysPilot\state";
    /// Where the fake updater's installer would log.
    const UPDATE_LOG: &str = r"C:\fake\SysPilot\updates\install.log";

    static NEXT_INSTANCE: AtomicUsize = AtomicUsize::new(0);

    /// An instance name no other test in any process uses.
    fn unique_instance_name() -> String {
        format!(
            "SysPilot-Test.host-{}-{}",
            std::process::id(),
            NEXT_INSTANCE.fetch_add(1, Ordering::Relaxed)
        )
    }

    /// The fake registry, counting the key lookups the enforcer makes to
    /// list what to watch (`Enforcer::watches` looks at each applied
    /// unit's key). The same registry, so everything else behaves alike.
    struct CountingRegistry {
        inner: FakeRegistry,
        key_lookups: Arc<AtomicUsize>,
    }

    impl Registry for CountingRegistry {
        fn read(&self, hive: &Hive, key: &str, name: &str) -> Result<Option<RegValue>, OsError> {
            self.inner.read(hive, key, name)
        }

        fn write(
            &self,
            hive: &Hive,
            key: &str,
            name: &str,
            value: &RegValue,
        ) -> Result<(), OsError> {
            self.inner.write(hive, key, name, value)
        }

        fn delete_value(&self, hive: &Hive, key: &str, name: &str) -> Result<(), OsError> {
            self.inner.delete_value(hive, key, name)
        }

        fn key_exists(&self, hive: &Hive, key: &str) -> Result<bool, OsError> {
            self.key_lookups.fetch_add(1, Ordering::Relaxed);
            self.inner.key_exists(hive, key)
        }

        fn delete_key_if_empty(&self, hive: &Hive, key: &str) -> Result<bool, OsError> {
            self.inner.delete_key_if_empty(hive, key)
        }
    }

    /// A host over a fake OS and fake hardware, served on a real pipe and
    /// section under a unique test instance.
    struct RunningHost {
        instance: Instance,
        queue: Arc<EventQueue>,
        fake: FakeOs,
        /// How often the service looked whether a key exists.
        key_lookups: Arc<AtomicUsize>,
        power: FakePowerOptions,
        hardware: FakeHardware,
        updater: FakeUpdater,
        tuner: FakeTuner,
        region: FakeTimeAndLanguage,
        region_runner: FakeRegionRunner,
        log_dir: PathBuf,
        thread: Option<JoinHandle<()>>,
    }

    const CARD: &str = "gpu.amd-699f.bus-3";

    /// The one device the fake tuner knows: a card with a power limit.
    fn tunable_card() -> TunedDevice {
        let limit = TuningControl {
            key: "power-limit".into(),
            kind: TuningKind::PowerLimit,
            state: None,
            unit: TuningUnit::Percent,
            min: -75,
            max: 75,
            step: 1,
            default: 0,
            current: 0,
            wanted: None,
        };
        TunedDevice {
            key: CARD.into(),
            name: "Radeon RX 550 Series".into(),
            interface: "Fake".into(),
            controls: vec![limit],
            problem: None,
        }
    }

    fn power_limit(percent: i32) -> TuningSetting {
        TuningSetting {
            device: CARD.into(),
            enabled: true,
            values: [("power-limit".to_owned(), percent)].into(),
        }
    }

    impl RunningHost {
        fn start() -> Self {
            Self::start_with(false)
        }

        /// `fan_curves`: whether the service accepts fan curves, as a build
        /// with the `fan-control` feature does. The hardware is a fake either
        /// way.
        fn start_with(fan_curves: bool) -> Self {
            Self::start_sampling_every(fan_curves, SAMPLE_PERIOD)
        }

        /// [`RunningHost::start_with`] that samples every `sample_period`
        /// instead of every second, for a test that waits for a tick.
        fn start_sampling_every(fan_curves: bool, sample_period: Duration) -> Self {
            assert!(
                is_process_elevated(),
                "(test environment): expected an elevated process, which the Global\\ sensor section requires | received: a standard user"
            );
            let name = unique_instance_name();
            let instance = Instance::named(&name).unwrap();
            let queue = EventQueue::new().unwrap();
            let fake = FakeOs::default();
            let key_lookups = Arc::new(AtomicUsize::new(0));
            // The enforcer's `Os` and the keeper reach the same machine.
            let power = fake.power.clone();
            power.add_plan(BALANCED_PLAN, "Balanced");
            power.add_plan(SAVER_PLAN, "Power saver");
            let hardware = FakeHardware::default();
            let updater = FakeUpdater::default();
            let tuner = FakeTuner::answering(queue.clone());
            tuner.state().backend.devices = vec![tunable_card()];
            let region = FakeTimeAndLanguage::default();
            let region_runner = FakeRegionRunner::answering(queue.clone());
            let log_dir = std::env::temp_dir().join(&name);
            std::fs::create_dir_all(&log_dir).unwrap();

            pipe::start(&instance, queue.clone()).unwrap();
            // The host is built on the thread that runs it: it is not `Send`.
            let (ready, started) = std::sync::mpsc::channel();
            let thread = std::thread::spawn({
                let (instance, queue, fake) = (instance.clone(), queue.clone(), fake.clone());
                let key_lookups = key_lookups.clone();
                let (hardware, log_dir) = (hardware.clone(), log_dir.clone());
                let (updater, tuner) = (updater.clone(), tuner.clone());
                let options = Box::new(power.clone());
                let (region, region_runner) = (region.clone(), region_runner.clone());
                move || {
                    let catalog = Catalog::parse(CATALOG).unwrap();
                    let store = MemoryStateStore::default();
                    let keeper = RegionKeeper::new(Box::new(region), Box::new(region_runner));
                    let mut os = fake.os();
                    os.registry =
                        Box::new(CountingRegistry { inner: fake.registry.clone(), key_lookups });
                    let mut core = Core::new(os, options, keeper, store, catalog, 26100, true);
                    if fan_curves {
                        core.accept_fan_curves_in_tests();
                    }
                    let parts = HostParts {
                        instance,
                        console: true,
                        os_build: 26100,
                        hardware: Box::new(hardware),
                        logger: SensorLogger::new(log_dir.clone(), LoggingConfig::default()),
                        log_dir: log_dir.display().to_string(),
                        fan_store_directory: FAN_STORE.into(),
                        updater: Some(Box::new(updater)),
                        update_log: UPDATE_LOG.into(),
                        tuner: Some(Box::new(tuner)),
                        tuning_mark: Some(Box::new(FakeApplyMark::default())),
                    };
                    let mut host = Host::new(core, queue, parts).unwrap();
                    host.sample_every(sample_period);
                    ready.send(()).unwrap();
                    host.run();
                }
            });
            started.recv().unwrap();
            Self {
                instance,
                queue,
                fake,
                key_lookups,
                power,
                hardware,
                updater,
                tuner,
                region,
                region_runner,
                log_dir,
                thread: Some(thread),
            }
        }

        fn client(&self) -> Client {
            Client::connect(&self.instance).unwrap()
        }

        fn subscribe(&self, sensors: bool) -> EventStream {
            self.client().subscribe(sensors).unwrap()
        }

        fn value(&self) -> Option<RegValue> {
            self.fake.registry.value(&Hive::Machine, KEY, "Value")
        }
    }

    impl Drop for RunningHost {
        fn drop(&mut self) {
            self.queue.push(Event::Stop);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
            let _ = std::fs::remove_dir_all(&self.log_dir);
        }
    }

    /// Reads events until `wanted` arrives; other events are skipped.
    fn wait_for(events: &mut EventStream, wanted: ClientEvent) {
        for _ in 0..50 {
            if events.next_event().unwrap() == wanted {
                return;
            }
        }
        panic!("(client events): expected the event {wanted:?} | received: 50 other events");
    }

    /// How long a test waits for something the loop does on its own, which
    /// takes milliseconds when it works: the wait is only ever this long when
    /// the test fails.
    const LOOP_PATIENCE: Duration = Duration::from_secs(5);

    /// The sample period of the tests that wait for a tick, short enough that
    /// the wait is not felt, and long enough that the requests a test makes
    /// between two ticks don't leave a sensor subscriber behind its backlog.
    const FAST_TICK: Duration = Duration::from_millis(50);

    /// Reads a value every 20 ms, for [`LOOP_PATIENCE`] at most, until
    /// `reached` accepts it. Returns the last value read, so that a test can
    /// name it when it was never reached. For what nothing announces: a count
    /// the fake hardware keeps is waited for with `FakeHardware::wait_until`.
    fn settled<T>(mut read: impl FnMut() -> T, reached: impl Fn(&T) -> bool) -> T {
        let deadline = Instant::now() + LOOP_PATIENCE;
        let mut value = read();
        while !reached(&value) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
            value = read();
        }
        value
    }

    /// Waits for what a request thread sent on its channel, for
    /// [`LOOP_PATIENCE`] at most, so that an unanswered request fails the
    /// test with a message instead of waiting for nextest to kill it.
    fn answer_within_patience<T>(answers: &std::sync::mpsc::Receiver<T>, request: &str) -> T {
        match answers.recv_timeout(LOOP_PATIENCE) {
            Ok(answer) => answer,
            Err(error) => panic!(
                "({request}): expected an answer within {LOOP_PATIENCE:?} | received: {error}"
            ),
        }
    }

    fn enable_scratch(client: &mut Client) {
        client.command(&Request::SetTweak { id: "other.scratch".into(), enabled: true }).unwrap();
    }

    #[test]
    fn a_tick_settles_when_the_last_reader_left_or_nothing_is_wanted() {
        // (had readers, has readers, logging) and whether the tick settles.
        let cases = [
            ((true, true, false), false),
            ((true, true, true), false),
            ((false, true, true), false),
            ((true, false, false), true),
            ((true, false, true), true),
            ((false, false, false), true),
            ((false, false, true), false),
        ];
        for ((had, has, logging), expected) in cases {
            assert_eq!(
                tick_settles(had, has, logging),
                expected,
                "(readers before: {had}, after: {has}, logging: {logging}): expected {expected}"
            );
        }
    }

    #[test]
    fn status_describes_the_service() {
        let host = RunningHost::start();
        let status = host.client().status().unwrap();
        assert_eq!(
            status.instance,
            host.instance.name(),
            "(status instance): expected the host's instance name | received: {}",
            status.instance
        );
        assert_eq!(
            status.version,
            env!("CARGO_PKG_VERSION"),
            "(status version): expected the package version | received: {}",
            status.version
        );
        assert!(status.console, "(status console): expected a console run | received: a service");
        assert_eq!(
            status.driver,
            DriverState::Missing,
            "(status driver): expected Missing | received: {:?}",
            status.driver
        );
        assert_eq!(
            status.driver_url, "https://pawnio.eu/",
            "(status driver URL): expected the PawnIO site | received: {}",
            status.driver_url
        );
        assert_eq!(
            status.features.len(),
            1,
            "(status features): expected 1 | received: {:?}",
            status.features
        );
        assert!(
            !status.features[0].available,
            "(driver feature without the driver): expected it unavailable | received: available"
        );
        assert!(
            !status.sampling,
            "(status sampling): expected none, nobody asked for sensor values | received: \
             sampling"
        );
        assert_eq!(
            status.problems,
            Vec::<StatusProblem>::new(),
            "(status problems): expected none | received: {:?}",
            status.problems
        );
    }

    #[test]
    fn enabling_a_tweak_applies_it_and_notifies_subscribers() {
        let host = RunningHost::start();
        let mut events = host.subscribe(false);
        let mut client = host.client();
        enable_scratch(&mut client);
        assert_eq!(
            host.value(),
            Some(RegValue::from_dword(1)),
            "(scratch value after enabling): expected DWORD 1 | received: {:?}",
            host.value()
        );
        wait_for(&mut events, ClientEvent::ProfileChanged);
        wait_for(&mut events, ClientEvent::StatesChanged);
        let states = client.states().unwrap();
        assert!(
            states[0].enabled,
            "(state of other.scratch): expected enabled | received: {:?}",
            states[0]
        );
    }

    #[test]
    fn sampling_runs_only_while_a_sensor_subscriber_is_connected() {
        // The tick after the client left is what notices it.
        let host = RunningHost::start_sampling_every(false, FAST_TICK);
        let mut observer = host.subscribe(false);
        assert!(
            !host.client().status().unwrap().sampling,
            "(sampling with a plain subscriber): expected none | received: sampling"
        );
        assert_eq!(
            host.hardware.probes(),
            0,
            "(providers opened for a plain subscriber): expected none | received: {}",
            host.hardware.probes()
        );

        let mut sensors = host.subscribe(true);
        wait_for(&mut sensors, ClientEvent::Sampled);
        let mut client = host.client();
        assert!(
            client.status().unwrap().sampling,
            "(sampling with a sensor subscriber): expected sampling | received: none"
        );
        let list = client.sensors().unwrap();
        assert_eq!(
            list.sensors.len(),
            1,
            "(sensor list): expected 1 sensor | received: {:?}",
            list.sensors
        );
        assert_eq!(
            list.sensors[0].key, "cpu.temp",
            "(sensor key): expected cpu.temp | received: {}",
            list.sensors[0].key
        );

        let section = ReadOnlySection::open(&host.instance.sensor_section_name()).unwrap();
        let reader = section.reader().unwrap();
        let mut samples = Vec::new();
        let header = reader.read(&mut samples).unwrap();
        assert_eq!(
            header.generation, list.generation,
            "(section generation): expected the list's | received: {}",
            header.generation
        );
        assert_eq!(samples.len(), 1, "(section samples): expected 1 | received: {}", samples.len());
        assert_eq!(
            samples[0].value,
            Some(42.5),
            "(section cpu.temp): expected 42.5 | received: {:?}",
            samples[0].value
        );

        // The sensor client leaves: the next tick notices and stops.
        drop(sensors);
        let sampling = settled(|| client.status().unwrap().sampling, |sampling| !*sampling);
        assert!(
            !sampling,
            "(sampling after the sensor client left): expected it stopped | received: still sampling"
        );
        let header = reader.read(&mut samples).unwrap();
        assert!(
            samples.is_empty(),
            "(section after sampling stopped): expected no values | received: {samples:?}"
        );
        assert_eq!(
            header.timestamp_ms, 0,
            "(section timestamp after sampling stopped): expected 0 | received: {}",
            header.timestamp_ms
        );
        assert_eq!(
            host.hardware.probes(),
            1,
            "(providers opened over the test): expected 1 | received: {}",
            host.hardware.probes()
        );
        // The plain subscriber saw none of the sensor ticks.
        drop(client);
        enable_scratch(&mut host.client());
        // The first status had the tunable devices looked at, which it was
        // told about; that is the only thing before the profile change.
        let seen: Vec<ClientEvent> = std::iter::repeat_with(|| observer.next_event().unwrap())
            .take(2)
            .filter(|event| *event != ClientEvent::StatusChanged)
            .collect();
        assert_eq!(
            seen.first(),
            Some(&ClientEvent::ProfileChanged),
            "(plain subscriber's first event): expected ProfileChanged, no sensor tick | \
             received: {seen:?}"
        );
    }

    #[test]
    fn a_host_told_to_sample_faster_ticks_faster_than_the_service_does() {
        let host = RunningHost::start_sampling_every(false, FAST_TICK);
        let mut sensors = host.subscribe(true);
        let started = Instant::now();
        // The first sample is at once, the other two a period apart each.
        for _ in 0..3 {
            wait_for(&mut sensors, ClientEvent::Sampled);
        }
        let waited = started.elapsed();
        assert!(
            waited < SAMPLE_PERIOD,
            "(three samples every {FAST_TICK:?}): expected them within one {SAMPLE_PERIOD:?} | received: {waited:?}"
        );
    }

    #[test]
    fn a_look_at_the_machine_parks_its_requests_but_not_enforcement() {
        let host = RunningHost::start();
        host.hardware.set_looking(true);
        let (answered, answers) = std::sync::mpsc::channel();
        let asking: Vec<_> = [Request::Status, Request::Sensors, Request::SystemInfo]
            .into_iter()
            .map(|request| {
                let (mut client, answered) = (host.client(), answered.clone());
                std::thread::spawn(move || {
                    let response = client.request(&request).unwrap();
                    answered.send(std::mem::discriminant(&response)).unwrap();
                })
            })
            .collect();

        // Meanwhile the loop serves everything else, including a sensor
        // subscriber that cannot get values yet.
        let _sensors = host.subscribe(true);
        let mut client = host.client();
        enable_scratch(&mut client);
        assert_eq!(
            host.value(),
            Some(RegValue::from_dword(1)),
            "(scratch value enforced during the look): expected DWORD 1 | received: {:?}",
            host.value()
        );
        assert!(
            client.states().unwrap()[0].enabled,
            "(state of other.scratch during the look): expected enabled | received: disabled"
        );
        assert_eq!(
            answers.try_recv().ok(),
            None,
            "(host): expected hardware requests to wait for the look | received: an answer"
        );
        assert_eq!(
            host.hardware.probes(),
            0,
            "(providers opened during the look): expected none | received: {}",
            host.hardware.probes()
        );

        host.hardware.set_looking(false);
        // Each request thread sends before it ends, so a request the look's
        // end never answers fails here by name, not by a join that waits.
        for name in ["Status", "Sensors", "SystemInfo"] {
            answer_within_patience(&answers, &format!("parked {name} request after the look"));
        }
        for thread in asking {
            thread.join().unwrap();
        }
        assert_eq!(
            answers.try_iter().count(),
            0,
            "(parked requests): expected exactly 3 answers | received: more than 3"
        );
        let status = client.status().unwrap();
        assert!(
            status.sampling,
            "(sampling after the look ended): expected the subscriber's sampling started | \
             received: not sampling"
        );
    }

    /// What the app's first load relies on (decision 42): a sensor subscriber
    /// that connects while the list is waiting for the look at the hardware
    /// gets the providers that look opens, and the list and the readings
    /// belong to one sensor set.
    #[test]
    fn a_subscriber_that_arrives_while_the_list_waits_shares_its_providers() {
        let host = RunningHost::start();
        host.hardware.set_looking(true);
        let mut asking = host.client();
        let (listed, listing) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = listed.send(asking.sensors());
        });
        let parked =
            host.hardware.wait_until(LOOP_PATIENCE, |hardware| hardware.questions_asked() >= 1);
        assert!(
            parked,
            "(list request): expected it parked on the look | received: {} questions",
            host.hardware.questions_asked()
        );

        let mut sensors = host.subscribe(true);
        host.hardware.set_looking(false);
        let list = answer_within_patience(&listing, "parked sensor list").unwrap();
        wait_for(&mut sensors, ClientEvent::Sampled);

        assert_eq!(
            host.hardware.probes(),
            1,
            "(providers opened for a list and a subscriber that came during it): expected one"
        );
        let section = ReadOnlySection::open(&host.instance.sensor_section_name()).unwrap();
        let header = section.reader().unwrap().read(&mut Vec::new()).unwrap();
        assert_eq!(
            header.generation, list.generation,
            "(sensor set of the readings): expected the one the list described"
        );
    }

    /// The cost the app avoids by subscribing with its first load: a list
    /// answered with nobody subscribed has its providers closed again, and a
    /// subscriber that comes after opens them a second time, as another set.
    #[test]
    fn a_subscriber_that_arrives_after_the_list_was_answered_opens_the_providers_again() {
        let host = RunningHost::start();
        let list = host.client().sensors().unwrap();
        assert_eq!(
            host.hardware.probes(),
            1,
            "(providers opened for the list alone): expected one"
        );

        let mut sensors = host.subscribe(true);
        wait_for(&mut sensors, ClientEvent::Sampled);

        assert_eq!(
            host.hardware.probes(),
            2,
            "(providers opened for a list and a later subscriber): expected two"
        );
        let section = ReadOnlySection::open(&host.instance.sensor_section_name()).unwrap();
        let header = section.reader().unwrap().read(&mut Vec::new()).unwrap();
        assert_eq!(
            header.generation,
            list.generation + 1,
            "(sensor set of the readings): expected a new one after the list's"
        );
    }

    /// The regression behind the poll this replaced: a parked request used
    /// to be asked again every 25 ms. A look that ends without calling the
    /// notifier must now leave it parked, with no timer wake in between, and
    /// the call must be what answers it.
    #[test]
    fn a_parked_request_is_answered_by_the_end_of_the_look_not_by_a_timer() {
        let host = RunningHost::start();
        host.hardware.set_looking(true);
        let mut client = host.client();
        let (answered, answers) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = answered.send(client.request(&Request::SystemInfo));
        });
        let parked =
            host.hardware.wait_until(LOOP_PATIENCE, |hardware| hardware.questions_asked() >= 1);
        assert!(
            parked,
            "(request for the system info): expected it parked on the look | received: {} questions",
            host.hardware.questions_asked()
        );
        let asked = host.hardware.questions_asked();
        assert_eq!(asked, 1, "(questions before the look ended): expected one, from the request");

        // The look ends and nobody says so. The loop that polled asked again
        // every 25 ms, so four of its periods are enough to see one. The wait
        // is for a question that mustn't come: it ends the moment one does.
        let removed_poll = Duration::from_millis(25);
        host.hardware.end_look_silently();
        let asked_again = host
            .hardware
            .wait_until(removed_poll * 4, |hardware| hardware.questions_asked() > asked);
        assert!(
            !asked_again,
            "(questions while the look was over but not announced): expected none | received: {} after the first, a timer woke the loop",
            host.hardware.questions_asked() - asked
        );
        let early = answers.try_recv().ok();
        assert!(
            early.is_none(),
            "(request parked for a look): expected it waiting for the call | received: {early:?}"
        );

        host.hardware.set_looking(false);
        let response = answer_within_patience(&answers, "parked system info request").unwrap();
        assert!(
            matches!(response, Response::SystemInfo(_)),
            "(answer after the call): expected SystemInfo | received: {response:?}"
        );
    }

    /// A look started for a client that then left must not keep its worker:
    /// the host has the hardware let go, when the client leaves and when the
    /// look ends with nobody parked on it.
    #[test]
    fn a_worker_nobody_wants_any_more_is_released() {
        // The tick after the last sensor client left is what notices it.
        let host = RunningHost::start_sampling_every(false, FAST_TICK);
        let mut client = host.client();
        // A reply means the boot settle ran: later calls are counted from here.
        client.status().unwrap();

        // The last sensor client leaves: nothing wants values, so what the
        // look kept ready goes too, without waiting for a request.
        let mut sensors = host.subscribe(true);
        wait_for(&mut sensors, ClientEvent::Sampled);
        let before = host.hardware.releases();
        drop(sensors);
        let released =
            host.hardware.wait_until(LOOP_PATIENCE, |hardware| hardware.releases() > before);
        assert!(
            released,
            "(release after the last sensor client left): expected one | received: {before} releases before, {} after",
            host.hardware.releases()
        );

        // A look ends with nobody parked on it: the end releases too.
        let before = host.hardware.releases();
        host.hardware.set_looking(false);
        let released =
            host.hardware.wait_until(LOOP_PATIENCE, |hardware| hardware.releases() > before);
        assert!(
            released,
            "(release at the end of a look nobody waits for): expected one | received: {before} releases before, {} after",
            host.hardware.releases()
        );
    }

    #[test]
    fn a_look_past_its_deadline_is_given_up_on_even_when_nobody_waits_for_it() {
        let host = RunningHost::start();
        let mut client = host.client();
        client.status().unwrap();
        let before = host.hardware.releases();

        // The loop is idle: a request wakes it, which finds the look due.
        host.hardware.pass_look_deadline();
        client.status().unwrap();
        let released =
            host.hardware.wait_until(LOOP_PATIENCE, |hardware| hardware.releases() > before);
        assert!(
            released,
            "(release of a look past its deadline, nobody waiting): expected one | received: {before} releases before, {} after",
            host.hardware.releases()
        );
    }

    #[test]
    fn a_driver_that_appears_adds_its_sensors() {
        let host = RunningHost::start();
        let mut sensors = host.subscribe(true);
        wait_for(&mut sensors, ClientEvent::Sampled);
        let mut client = host.client();
        let before = client.sensors().unwrap();
        assert_eq!(
            before.sensors.len(),
            1,
            "(sensors before the driver): expected 1 | received: {:?}",
            before.sensors
        );

        host.hardware.set_driver(DriverState::Ready { version: "2.2.0".into() });
        let status = client.status().unwrap();
        assert!(
            status.features[0].available,
            "(driver feature after the driver appeared): expected available | received: \
             unavailable"
        );
        wait_for(&mut sensors, ClientEvent::SensorsChanged);
        let after = client.sensors().unwrap();
        assert_eq!(
            after.sensors.len(),
            2,
            "(sensors after the driver appeared): expected 2 | received: {:?}",
            after.sensors
        );
        assert_eq!(
            after.sensors[1].key, "board.fan1",
            "(second sensor after the driver appeared): expected board.fan1 | received: {}",
            after.sensors[1].key
        );
        assert_ne!(
            after.generation, before.generation,
            "(sensor set generation): expected a new one after the driver appeared | received: \
             {} again",
            after.generation
        );
    }

    #[test]
    fn logging_keeps_sampling_without_any_client() {
        let host = RunningHost::start();
        let logging = LoggingConfig { enabled: true, interval_secs: 1, ..LoggingConfig::default() };
        let mut client = host.client();
        client.command(&Request::SetLogging(logging)).unwrap();
        assert!(
            client.status().unwrap().sampling,
            "(sampling with logging on): expected sampling without a client | received: none"
        );
        client.command(&Request::SetLogging(LoggingConfig::default())).unwrap();
        assert!(
            !client.status().unwrap().sampling,
            "(sampling with logging off): expected none | received: sampling"
        );

        let logs: Vec<_> = std::fs::read_dir(&host.log_dir).unwrap().flatten().collect();
        assert_eq!(
            logs.len(),
            1,
            "(log files written): expected 1 | received: {:?}",
            logs.iter().map(|log| log.path()).collect::<Vec<_>>()
        );
        let text = std::fs::read_to_string(logs[0].path()).unwrap();
        assert!(
            text.starts_with("time,cpu.temp\n"),
            "(log header): expected it to start with time,cpu.temp | received: {text:?}"
        );
        assert!(
            text.trim_end().ends_with(",42.5"),
            "(log last row): expected a cpu.temp of 42.5 | received: {text:?}"
        );
    }

    #[test]
    fn the_first_status_waits_for_a_look_at_the_tunable_devices() {
        let host = RunningHost::start();
        assert_eq!(
            host.tuner.jobs(),
            Vec::new(),
            "(tuner jobs before any status): expected none | received: {:?}",
            host.tuner.jobs()
        );
        let status = host.client().status().unwrap();
        assert_eq!(
            host.tuner.jobs().len(),
            1,
            "(tuner jobs after the first status): expected 1 | received: {:?}",
            host.tuner.jobs()
        );
        assert_eq!(
            status.tuning.problem, None,
            "(tuning problem): expected none | received: {:?}",
            status.tuning.problem
        );
        let device = &status.tuning.devices[0];
        assert_eq!(
            (device.key.as_str(), &device.state),
            (CARD, &TuningState::Unmanaged),
            "(first device): expected the card, unmanaged | received: {device:?}"
        );
        assert_eq!(
            device.controls[0].current, 0,
            "(power limit before any setting): expected 0 | received: {}",
            device.controls[0].current
        );
    }

    #[test]
    fn a_tuning_setting_is_applied_and_subscribers_are_told() {
        let host = RunningHost::start();
        let mut client = host.client();
        client.status().unwrap();
        let mut events = host.subscribe(false);
        client.command(&Request::SetTuning(vec![power_limit(-20)])).unwrap();
        wait_for(&mut events, ClientEvent::ProfileChanged);
        // The look and the apply each end in an event of their own.
        let state = settled(
            || client.status().unwrap().tuning.devices[0].state.clone(),
            |state| *state == TuningState::Applied,
        );
        assert_eq!(
            state,
            TuningState::Applied,
            "(tuning state within {LOOP_PATIENCE:?}): expected Applied | received: {state:?}"
        );
        wait_for(&mut events, ClientEvent::StatusChanged);
        let status = client.status().unwrap();
        let control = &status.tuning.devices[0].controls[0];
        assert_eq!(
            (control.current, control.wanted),
            (-20, Some(-20)),
            "(power limit after applying): expected current and wanted -20 | received: \
             {control:?}"
        );
        let stored = client.profile().unwrap().tuning;
        assert_eq!(
            stored,
            [power_limit(-20)],
            "(stored tuning): expected the one setting | received: {stored:?}"
        );

        // Turned off: the driver's default comes back.
        let off = TuningSetting { enabled: false, ..power_limit(-20) };
        client.command(&Request::SetTuning(vec![off])).unwrap();
        let current = settled(
            || client.status().unwrap().tuning.devices[0].controls[0].current,
            |current| *current == 0,
        );
        assert_eq!(
            current, 0,
            "(power-limit within {LOOP_PATIENCE:?} of turning off): expected 0 | received: \
             {current}"
        );
    }

    #[test]
    fn a_tuning_value_outside_the_devices_range_is_refused_and_nothing_is_stored() {
        let host = RunningHost::start();
        let mut client = host.client();
        client.status().unwrap();
        let expected =
            "Radeon RX 550 Series: (tuning.values.power-limit): expected -75..=75 | received: 90";
        for request in [
            Request::SetTuning(vec![power_limit(90)]),
            Request::SetProfile(Profile { tuning: vec![power_limit(90)], ..Profile::default() }),
        ] {
            match client.request(&request) {
                Err(syspilot_proto::ClientError::Refused(error)) => {
                    assert_eq!(
                        (error.code, error.to_string().as_str()),
                        (ErrorCode::Invalid, expected)
                    );
                }
                other => panic!("(response): expected a service error | received: {other:?}"),
            }
        }
        let stored = client.profile().unwrap().tuning;
        assert!(
            stored.is_empty(),
            "(stored tuning after refusals): expected none | received: {stored:?}"
        );
        assert_eq!(
            host.tuner.jobs().len(),
            1,
            "(tuner jobs): expected only the look for the status | received: {:?}",
            host.tuner.jobs()
        );
    }

    #[test]
    fn statuses_start_no_tuner_and_a_refresh_of_a_recent_report_neither() {
        let host = RunningHost::start();
        let mut client = host.client();
        // A watching client used to have every status look again.
        let _events = host.subscribe(false);
        client.status().unwrap();
        client.status().unwrap();
        client.command(&Request::RefreshTuning).unwrap();
        client.status().unwrap();
        let jobs = host.tuner.jobs();
        assert_eq!(
            jobs.len(),
            1,
            "(tuner jobs): expected only the first status's look | received: {jobs:?}"
        );
    }

    #[test]
    fn apply_again_starts_a_new_round_of_tuning() {
        let host = RunningHost::start();
        let mut client = host.client();
        client.command(&Request::SetTuning(vec![power_limit(-20)])).unwrap();
        client.status().unwrap();
        // Something else writes its own value; the user asks for theirs.
        host.tuner.state().backend.devices[0].controls[0].current = 5;
        client.command(&Request::ApplyTuning).unwrap();
        let current = settled(
            || host.tuner.state().backend.devices[0].controls[0].current,
            |current| *current == -20,
        );
        assert_eq!(
            current, -20,
            "(power-limit within {LOOP_PATIENCE:?} of asking again): expected -20 | received: \
             {current}"
        );
    }

    /// The history as id, kind and detail, newest first.
    fn history_lines(client: &mut Client) -> Vec<(String, HistoryKind, String)> {
        let history = client.history(10).unwrap();
        history.into_iter().map(|event| (event.id.clone(), event.kind, event.text())).collect()
    }

    #[test]
    fn values_the_driver_lost_in_sleep_reach_the_history_and_subscribers_are_told() {
        let host = RunningHost::start();
        let mut client = host.client();
        client.status().unwrap();
        client.command(&Request::SetTuning(vec![power_limit(-20)])).unwrap();
        let state = settled(
            || client.status().unwrap().tuning.devices[0].state.clone(),
            |state| *state == TuningState::Applied,
        );
        assert_eq!(
            state,
            TuningState::Applied,
            "(tuning state within {LOOP_PATIENCE:?}): expected Applied | received: {state:?}"
        );
        let saved = history_lines(&mut client);
        assert_eq!(
            saved,
            [],
            "(history after values saved by the user): expected no line | received: {saved:?}"
        );

        // The driver forgets its values while the PC sleeps.
        host.tuner.state().backend.devices[0].controls[0].current = 0;
        let mut events = host.subscribe(false);
        host.queue.push(Event::Resume);
        let lines = settled(|| history_lines(&mut client), |lines| !lines.is_empty());
        assert_eq!(
            lines,
            [(
                tuning_history_id(CARD),
                HistoryKind::Restored,
                "Set 1 value again after the PC woke up".to_owned()
            )],
            "(values lost in sleep): expected one line under the card's ID within \
             {LOOP_PATIENCE:?} | received: {lines:?}"
        );
        // The history is told about apart from the status: it is what the
        // History page reads again.
        wait_for(&mut events, ClientEvent::StatesChanged);
    }

    #[test]
    fn a_failed_apply_reaches_the_history_even_when_the_user_asked_for_it() {
        let host = RunningHost::start();
        let mut client = host.client();
        client.status().unwrap();
        let reason = "(driver): expected ADL_OK (0) | received: -1";
        host.tuner.state().backend.failing.insert(CARD.into(), reason.into());
        let mut events = host.subscribe(false);
        client.command(&Request::SetTuning(vec![power_limit(-20)])).unwrap();
        // Saving the profile changes nothing the states show and does not
        // tell subscribers; the line is what does.
        let lines = settled(|| history_lines(&mut client), |lines| !lines.is_empty());
        assert_eq!(
            lines,
            [(
                tuning_history_id(CARD),
                HistoryKind::Failed,
                format!("The values couldn't be set: {reason}")
            )],
            "(apply refused by the driver): expected one failure under the card's ID within \
             {LOOP_PATIENCE:?} | received: {lines:?}"
        );
        wait_for(&mut events, ClientEvent::StatesChanged);
    }

    #[test]
    fn stopping_tells_subscribers_and_ends_the_loop() {
        let mut host = RunningHost::start();
        let mut events = host.subscribe(false);
        host.client().command(&Request::Shutdown).unwrap();
        wait_for(&mut events, ClientEvent::Stopping);
        host.thread.take().unwrap().join().unwrap();
    }

    #[test]
    fn an_ended_loop_whose_pipe_lingers_is_not_an_active_console_run() {
        let mut host = RunningHost::start();
        assert!(crate::install::console_run_is_active(&host.instance));

        // The loop ends but the process, and with it the pipe, lives on:
        // the state of a service that has just reported itself stopped.
        host.queue.push(Event::Stop);
        host.thread.take().unwrap().join().unwrap();
        let connected =
            Client::connect(&host.instance).map(drop).map_err(|error| error.to_string());
        assert_eq!(
            connected,
            Ok(()),
            "(pipe after the loop ended): expected it to accept connections"
        );
        assert!(
            !crate::install::console_run_is_active(&host.instance),
            "(console run check after the loop ended): expected no active run | received: active"
        );
    }

    #[test]
    fn standard_requests_reach_the_core() {
        let host = RunningHost::start();
        let mut client = host.client();
        let catalog = client.catalog().unwrap();
        assert_eq!(
            catalog.tweaks.len(),
            1,
            "(catalog tweaks): expected 1 | received: {}",
            catalog.tweaks.len()
        );
        let computer = client.system_info().unwrap().summary.computer;
        assert_eq!(computer, "FAKE-PC", "(computer name): expected FAKE-PC | received: {computer}");
        let enabled = client.profile().unwrap().enabled;
        assert_eq!(
            enabled,
            Vec::<String>::new(),
            "(enabled tweaks in a new profile): expected none | received: {enabled:?}"
        );
    }

    fn curve_on(pwm: u8) -> FanCurve {
        FanCurve {
            channel: format!("board.pwm{pwm}"),
            enabled: true,
            sources: vec!["cpu.temp".into()],
            points: vec![
                syspilot_proto::profile::CurvePoint(30, 20),
                syspilot_proto::profile::CurvePoint(80, 100),
            ],
            hysteresis_c: 2,
            min_duty_pct: 0,
            ramp_pct_per_sec: 10,
        }
    }

    fn board_layout(availability: FanAvailability) -> FanStatus {
        FanStatus {
            availability,
            board: "ACME B550".into(),
            channels: vec![FanChannelStatus {
                channel: "board.pwm1".into(),
                label: "CPU fan".into(),
                tach_sensor: Some("board.fan1".into()),
                min_duty_pct: 20,
                ..FanChannelStatus::default()
            }],
        }
    }

    fn manual_at(duty: u8) -> Vec<FanRuntime> {
        vec![FanRuntime {
            channel: "board.pwm1".into(),
            phase: FanPhase::Manual,
            target_duty_pct: Some(duty),
            problem: None,
        }]
    }

    fn plan_of(curves: Vec<FanCurve>) -> FanPlan {
        FanPlan { store_directory: FAN_STORE.into(), curves }
    }

    #[test]
    fn a_service_without_curves_sends_one_empty_plan_so_a_worker_can_hand_back_a_crash() {
        let host = RunningHost::start_with(true);
        host.hardware.set_fan_layout(board_layout(FanAvailability::Controllable));
        let mut client = host.client();
        enable_scratch(&mut client);
        assert!(
            !client.status().unwrap().sampling,
            "(sampling without curves or subscribers): expected no worker kept for the fans | \
             received: sampling"
        );
        let _sensors = host.subscribe(true);
        assert!(
            client.status().unwrap().sampling,
            "(sampling with a sensor subscriber): expected sampling | received: none"
        );
        assert_eq!(
            host.hardware.fan_plans(),
            [plan_of(Vec::new())],
            "(fan plan): expected one plan with no curve, which names the store | received: {:?}",
            host.hardware.fan_plans()
        );
        assert!(
            !client.status().unwrap().fans.channels[0].active,
            "(fan channel without curves): expected inactive | received: active"
        );
    }

    // A build with the feature always accepts curves, so only a default build
    // can be the service that does not.
    #[cfg(not(feature = "fan-control"))]
    #[test]
    fn a_service_that_does_not_accept_curves_never_mentions_fans_to_the_hardware() {
        let host = RunningHost::start();
        host.hardware.set_fan_layout(board_layout(FanAvailability::Controllable));
        let mut client = host.client();
        enable_scratch(&mut client);
        let _sensors = host.subscribe(true);
        assert!(
            client.status().unwrap().sampling,
            "(sampling with a sensor subscriber): expected sampling | received: none"
        );
        assert_eq!(
            host.hardware.fan_plans(),
            Vec::<FanPlan>::new(),
            "(fan plans for a service that accepts no curves): expected none | received: {:?}",
            host.hardware.fan_plans()
        );
    }

    #[test]
    fn curves_on_a_controllable_board_keep_sampling_and_reach_the_hardware_once() {
        let host = RunningHost::start_with(true);
        host.hardware.set_fan_layout(board_layout(FanAvailability::Controllable));
        let mut client = host.client();
        client.command(&Request::SetFans(vec![curve_on(1)])).unwrap();
        // No sensor client at all, and still the worker is kept running.
        assert!(
            client.status().unwrap().sampling,
            "(sampling with a curve): expected sampling, a curve needs sensor values | \
             received: none"
        );
        assert_eq!(
            host.hardware.fan_plans(),
            [plan_of(Vec::new()), plan_of(vec![curve_on(1)])],
            "(fan plans): expected the empty first plan, then the curves | received: {:?}",
            host.hardware.fan_plans()
        );

        // An unrelated change does not repeat the plan.
        enable_scratch(&mut client);
        assert_eq!(
            host.hardware.fan_plans().len(),
            2,
            "(fan plans after an unrelated change): expected the same curves not sent again | \
             received: {:?}",
            host.hardware.fan_plans()
        );

        let channel = &client.status().unwrap().fans.channels[0];
        assert!(
            channel.active,
            "(fan channel with a curve): expected active | received: {channel:?}"
        );
        assert_eq!(
            channel.curve.len(),
            2,
            "(curve points shown): expected 2 | received: {:?}",
            channel.curve
        );

        // No curves: the hardware is told to let go and sampling ends.
        client.command(&Request::SetFans(Vec::new())).unwrap();
        // The loop answers a command before it settles; a request after it
        // is served after the settling.
        let sampling = client.status().unwrap().sampling;
        let plans = host.hardware.fan_plans();
        assert_eq!(
            plans.len(),
            3,
            "(fan plans after the curves were removed): expected 3 | received: {plans:?}"
        );
        assert!(
            plans[2].curves.is_empty(),
            "(last fan plan): expected no curve | received: {plans:?}"
        );
        assert!(!sampling, "(sampling without curves): expected none | received: sampling");
    }

    #[test]
    fn curves_on_a_read_only_board_keep_no_worker_and_say_why() {
        let host = RunningHost::start_with(true);
        let reason = FanReadOnly::NotValidated;
        host.hardware
            .set_fan_layout(board_layout(FanAvailability::ReadOnly { reason: reason.clone() }));
        let mut client = host.client();
        client.command(&Request::SetFans(vec![curve_on(1)])).unwrap();
        let status = client.status().unwrap();
        assert!(
            !status.sampling,
            "(sampling on a board that cannot follow curves): expected no worker | received: \
             sampling"
        );
        assert_eq!(
            host.hardware.fan_plans(),
            [plan_of(Vec::new())],
            "(fan plan): expected no curve to reach a board that cannot follow them | received: \
             {:?}",
            host.hardware.fan_plans()
        );
        assert_eq!(
            status.fans.availability,
            FanAvailability::ReadOnly { reason },
            "(fan availability): expected read-only with the reason | received: {:?}",
            status.fans.availability
        );
        let channel = &status.fans.channels[0];
        assert!(
            !channel.active,
            "(fan channel on a read-only board): expected inactive | received: {channel:?}"
        );
        assert_eq!(
            channel.curve.len(),
            2,
            "(curve points shown): expected the curve still shown | received: {:?}",
            channel.curve
        );
        assert_eq!(
            channel.phase,
            FanPhase::Bios,
            "(fan phase on a read-only board): expected Bios | received: {:?}",
            channel.phase
        );
    }

    #[test]
    fn what_the_controller_reports_reaches_the_status_and_the_subscribers() {
        let host = RunningHost::start_sampling_every(true, FAST_TICK);
        host.hardware.set_fan_layout(board_layout(FanAvailability::Controllable));
        let mut events = host.subscribe(false);
        let mut client = host.client();
        client.command(&Request::SetFans(vec![curve_on(1)])).unwrap();
        wait_for(&mut events, ClientEvent::ProfileChanged);

        host.hardware.set_fan_runtime(manual_at(40));
        // The next sample polls the controller.
        wait_for(&mut events, ClientEvent::StatusChanged);
        let channel = &client.status().unwrap().fans.channels[0];
        assert_eq!(
            (channel.phase, channel.target_duty_pct),
            (FanPhase::Manual, Some(40)),
            "(reported fan state): expected Manual at 40 % | received: {channel:?}"
        );

        // A source that fails: full speed, with the reason.
        let failing = FanRuntime {
            channel: "board.pwm1".into(),
            phase: FanPhase::FailSafe,
            target_duty_pct: Some(100),
            problem: Some(syspilot_proto::message::FanProblem::Technical(
                "cpu.temp has no reading".into(),
            )),
        };
        host.hardware.set_fan_runtime(vec![failing]);
        wait_for(&mut events, ClientEvent::StatusChanged);
        let channel = &client.status().unwrap().fans.channels[0];
        assert_eq!(
            channel.phase,
            FanPhase::FailSafe,
            "(reported fan phase on a failing source): expected FailSafe | received: {channel:?}"
        );
        assert_eq!(
            channel.problem.as_ref().map(ToString::to_string).as_deref(),
            Some("cpu.temp has no reading"),
            "(reported fan problem): expected the source's reason | received: {:?}",
            channel.problem
        );
    }

    /// What the fake updater reports back, as the real one does through the
    /// queue.
    fn finish(host: &RunningHost, job: Job, report: UpdaterReport) {
        host.queue.push(Event::UpdateFinished { job, outcome: Ok(report) });
    }

    #[test]
    fn a_look_on_request_shows_the_new_version_and_installing_is_the_users_call() {
        let host = RunningHost::start();
        let mut events = host.subscribe(false);
        let mut client = host.client();
        let fresh = client.status().unwrap().update;
        assert_eq!(
            fresh,
            UpdateStatus::default(),
            "(update status): expected a quiet start | received: {fresh:?}"
        );

        client.command(&Request::CheckForUpdate).unwrap();
        wait_for(&mut events, ClientEvent::StatusChanged);
        assert_eq!(client.status().unwrap().update.state, UpdateState::Checking);
        assert_eq!(host.updater.jobs(), [Job::Check]);

        // The host stamps the look with the system clock, so the stamp lies
        // between the seconds read before the report and after the status.
        let before = unix_millis() / 1000;
        finish(&host, Job::Check, UpdaterReport::Available("9.9.9".into()));
        wait_for(&mut events, ClientEvent::StatusChanged);
        let update = client.status().unwrap().update;
        let after = unix_millis() / 1000;
        assert_eq!(update.state, UpdateState::Available { version: "9.9.9".into() });
        let stamp = update.checked_unix;
        assert!(
            stamp.is_some_and(|stamp| (before..=after).contains(&stamp)),
            "(update look time): expected a Unix second in {before}..={after} | received: {stamp:?}"
        );
        assert_eq!(host.updater.jobs(), [Job::Check], "telling mode installs nothing");

        client.command(&Request::InstallUpdate).unwrap();
        wait_for(&mut events, ClientEvent::StatusChanged);
        assert_eq!(client.status().unwrap().update.state, UpdateState::Installing);
        assert_eq!(host.updater.jobs(), [Job::Check, Job::Install]);
    }

    #[test]
    fn automatic_updates_install_once_the_last_client_has_gone() {
        let host = RunningHost::start();
        let mut client = host.client();
        client.command(&Request::SetUpdates(UpdateMode::Automatic)).unwrap();
        assert_eq!(client.status().unwrap().update.mode, UpdateMode::Automatic);
        assert_eq!(client.profile().unwrap().updates, UpdateMode::Automatic);

        // Found while an app is open: shown, not installed.
        let mut app = host.subscribe(false);
        finish(&host, Job::Check, UpdaterReport::Available("9.9.9".into()));
        // The app is told the status changed; no polling for it.
        wait_for(&mut app, ClientEvent::StatusChanged);
        assert_eq!(
            client.status().unwrap().update.state,
            UpdateState::Available { version: "9.9.9".into() },
            "(update): expected the found version in the status"
        );
        assert_eq!(host.updater.jobs(), [], "an open app is not closed unasked");

        drop(app);
        // The service notices a closed stream when it next writes to it.
        // Waiting for the installation by event would take a subscriber,
        // which is what keeps it from starting, so this one polls the fake.
        client.command(&Request::SetLogging(LoggingConfig::default())).unwrap();
        let jobs = settled(|| host.updater.jobs(), |jobs| *jobs == [Job::Install]);
        assert_eq!(
            jobs,
            [Job::Install],
            "(update jobs once the app had closed): expected the installation"
        );
    }

    /// Listing the watches opens every applied unit's key, so a wake that
    /// runs two handlers must still list them once. Regression: `trigger`
    /// and the region trigger each synced, twice per `Resume`.
    #[test]
    fn waking_lists_the_watches_once() {
        let host = RunningHost::start();
        let mut client = host.client();
        enable_scratch(&mut client);
        // Whatever a status looks up by itself is not the watches' cost.
        let lookups = || host.key_lookups.load(Ordering::Relaxed);
        client.status().unwrap();
        let before = lookups();
        client.status().unwrap();
        let status_cost = lookups() - before;

        // A plain subscriber settles once, which syncs the watches once.
        let before = lookups();
        let _observer = host.subscribe(false);
        client.status().unwrap();
        let one_sync = lookups() - before - status_cost;
        assert!(
            one_sync > 0,
            "(key lookups of one sync): expected some for the applied tweak | received: {one_sync}"
        );

        let before = lookups();
        host.queue.push(Event::Resume);
        // The status is answered after the wake, which the queue keeps in order.
        client.status().unwrap();
        let wake_cost = lookups() - before - status_cost;
        assert_eq!(
            wake_cost, one_sync,
            "(key lookups for one wake): expected the cost of one sync ({one_sync}) | received: {wake_cost}"
        );
    }

    /// A host over fakes that the test steps itself: no loop and no pipe,
    /// so each event is handled on the test's thread and what the host did
    /// is there to read afterwards.
    struct SteppedHost {
        host: Host<MemoryStateStore>,
        /// The machine the time and language keeper reaches.
        region: FakeTimeAndLanguage,
        /// The hardware the host samples, to script and to read back.
        hardware: FakeHardware,
        log_dir: PathBuf,
    }

    /// What a [`SteppedHost`] gets besides the machine, the catalog and the
    /// store: each is absent unless the test supplies it.
    #[derive(Default)]
    struct Wiring {
        updater: Option<Box<dyn Updater>>,
        tuning: Option<(Box<dyn Tuner>, Box<dyn ApplyMark>)>,
        /// The hardware the host is built over, so that it has the callback
        /// the host registers with its hardware when it is made.
        hardware: FakeHardware,
    }

    impl SteppedHost {
        fn new(fake: &FakeOs, catalog: &str) -> Self {
            Self::over(fake.os(), fake, catalog)
        }

        /// A host whose enforcer reaches the machine through `os`, which a
        /// test has changed from `fake.os()`; the rest is `fake`'s.
        fn over(os: Os, fake: &FakeOs, catalog: &str) -> Self {
            Self::build(os, fake, catalog, MemoryStateStore::default(), Wiring::default())
        }

        /// [`SteppedHost::new`] over a store the test keeps a handle to.
        fn with_store(fake: &FakeOs, catalog: &str, store: MemoryStateStore) -> Self {
            Self::build(fake.os(), fake, catalog, store, Wiring::default())
        }

        /// [`SteppedHost::new`] over hardware the test scripted before the
        /// host was made.
        fn with_hardware(fake: &FakeOs, catalog: &str, hardware: &FakeHardware) -> Self {
            let wiring = Wiring { hardware: hardware.clone(), ..Wiring::default() };
            Self::build(fake.os(), fake, catalog, MemoryStateStore::default(), wiring)
        }

        /// [`SteppedHost::with_store`] with an updater, whose jobs the test
        /// reads back from the clone it keeps.
        fn with_updater(
            fake: &FakeOs,
            catalog: &str,
            store: MemoryStateStore,
            updater: &FakeUpdater,
        ) -> Self {
            let wiring = Wiring { updater: Some(Box::new(updater.clone())), ..Wiring::default() };
            Self::build(fake.os(), fake, catalog, store, wiring)
        }

        /// [`SteppedHost::with_store`] with a tuner and the mark of its
        /// applies, which the test keeps clones of. The tuner answers only
        /// when [`SteppedHost::run_tuning_jobs`] says so.
        fn with_tuning(
            fake: &FakeOs,
            catalog: &str,
            store: MemoryStateStore,
            tuner: &FakeTuner,
            mark: &FakeApplyMark,
        ) -> Self {
            let tuning: (Box<dyn Tuner>, Box<dyn ApplyMark>) =
                (Box::new(tuner.clone()), Box::new(mark.clone()));
            let wiring = Wiring { tuning: Some(tuning), ..Wiring::default() };
            Self::build(fake.os(), fake, catalog, store, wiring)
        }

        /// A host of the instance `name`, which the test chooses to start the
        /// service again over the sensor section of one that stopped.
        fn named(name: &str, fake: &FakeOs, catalog: &str) -> Self {
            Self::build_as(
                name,
                fake.os(),
                fake,
                catalog,
                MemoryStateStore::default(),
                Wiring::default(),
            )
        }

        fn build(
            os: Os,
            fake: &FakeOs,
            catalog: &str,
            store: MemoryStateStore,
            wiring: Wiring,
        ) -> Self {
            Self::build_as(&unique_instance_name(), os, fake, catalog, store, wiring)
        }

        fn build_as(
            name: &str,
            os: Os,
            fake: &FakeOs,
            catalog: &str,
            store: MemoryStateStore,
            wiring: Wiring,
        ) -> Self {
            let Wiring { updater, tuning, hardware } = wiring;
            assert!(
                is_process_elevated(),
                "(test environment): expected an elevated process, which the Global\\ sensor section requires | received: a standard user"
            );
            let queue = EventQueue::new().unwrap();
            let region = FakeTimeAndLanguage::default();
            let keeper =
                RegionKeeper::new(Box::new(region.clone()), Box::new(FakeRegionRunner::default()));
            let catalog = Catalog::parse(catalog).unwrap();
            let core =
                Core::new(os, Box::new(fake.power.clone()), keeper, store, catalog, 26100, true);
            let log_dir = std::env::temp_dir().join(name);
            std::fs::create_dir_all(&log_dir).unwrap();
            let (tuner, tuning_mark) = match tuning {
                Some((tuner, mark)) => (Some(tuner), Some(mark)),
                None => (None, None),
            };
            let parts = HostParts {
                instance: Instance::named(name).unwrap(),
                console: true,
                os_build: 26100,
                hardware: Box::new(hardware.clone()),
                logger: SensorLogger::new(log_dir.clone(), LoggingConfig::default()),
                log_dir: log_dir.display().to_string(),
                fan_store_directory: FAN_STORE.into(),
                updater,
                update_log: UPDATE_LOG.into(),
                tuner,
                tuning_mark,
            };
            Self { host: Host::new(core, queue, parts).unwrap(), region, hardware, log_dir }
        }

        /// Sends `request` as an elevated administrator, `sid` being who
        /// asks, and returns the answer.
        fn ask(&mut self, request: Request, sid: Option<&str>) -> Response {
            let (reply, answer) = std::sync::mpsc::sync_channel(1);
            let flow = self.host.handle(Event::Request {
                request: Box::new(request),
                elevated: true,
                sid: sid.map(str::to_owned),
                reply,
            });
            assert!(
                flow == Flow::Continue,
                "(request): expected the loop to go on | received: stop"
            );
            answer.recv().unwrap()
        }

        /// Runs the look that is due and answers every job the tuning starts
        /// from `tuner`, until it starts no more. What the loop would do on
        /// its own when a look is due, without waiting for the clock.
        fn run_tuning_jobs(&mut self, tuner: &FakeTuner) {
            self.host.tuning.run_due(Instant::now());
            let mut answered = 0;
            while tuner.jobs().len() > answered {
                answered = tuner.jobs().len();
                self.host.handle(Event::TuningFinished(tuner.outcome_of_last()));
            }
        }

        /// The keys the host holds a watch on in the hive of the user `sid`.
        fn watched_in_hive_of(&self, sid: &str) -> Vec<String> {
            let hive = Hive::User(sid.to_owned());
            let watched = self.host.watches.specs();
            watched.into_iter().filter(|spec| spec.hive == hive).map(|spec| spec.key).collect()
        }
    }

    impl Drop for SteppedHost {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.log_dir);
        }
    }

    /// Regression test: process rules that couldn't be read at start stayed
    /// unapplied until an administrator opened the Processes page.
    #[test]
    fn process_rules_unreadable_at_start_are_read_again_on_sign_in() {
        let store = MemoryStateStore::default();
        store.make_unreadable("process-rules.state", true);
        let mut stepped = SteppedHost::with_store(&FakeOs::default(), CATALOG, store.clone());
        let host = &mut stepped.host;
        assert!(
            host.process_rules.is_err(),
            "(process rules at start): expected a read error | received: loaded rules"
        );
        store.make_unreadable("process-rules.state", false);
        host.user_logged_on("S-1-5-21-1-2-3-1001".into());
        assert!(
            host.process_rules.is_ok(),
            "(process rules after sign-in): expected loaded rules | received: {:?}",
            host.process_rules.as_ref().err()
        );
    }

    #[test]
    fn process_check_throttle_never_shortens_the_host_wait() {
        let mut stepped = SteppedHost::new(&FakeOs::default(), CATALOG);
        let host = &mut stepped.host;
        let now = Instant::now();
        let wait = host.time_until_next_wake(now);
        host.process_rules.as_mut().unwrap().check_after = Some(now);
        assert_eq!(host.time_until_next_wake(now), wait);
        host.run_due(now);
        assert_eq!(host.process_rules.as_ref().unwrap().check_after, Some(now));
        host.handle(Event::Process {
            generation: host.trace_generation,
            id: syspilot_proto::process::ProcessId { pid: 101, created: 1000 },
            started: true,
        });
        assert_eq!(host.process_rules.as_ref().unwrap().check_after, None);
    }

    #[test]
    fn process_rules_are_private_and_only_watch_while_needed() {
        use syspilot_proto::process::{Priority, Settings};
        use syspilot_proto::process_policy::Rule;
        let mut stepped = SteppedHost::new(&FakeOs::default(), CATALOG);
        let host = &mut stepped.host;
        let path = format!(r"C:\{}\test.exe", host.parts.instance);
        let save = Request::ChangeProcess(ProcessChange::Save(Rule {
            keep: false,
            path: path.clone(),
            settings: Settings { priority: Some(Priority::BelowNormal), eco: None },
        }));
        for request in [Request::ProcessRules, save.clone()] {
            assert!(matches!(
                host.respond(request, false, None).0,
                Response::Refused(Refusal { code: ErrorCode::AccessDenied, .. })
            ));
        }
        assert!(host.process_watch.is_none());
        assert_eq!(host.respond(save, true, None).0, Response::Ok);
        assert!(host.process_watch.is_some());
        let Response::ProcessRules(report) = host.respond(Request::ProcessRules, true, None).0
        else {
            panic!("(process rules): expected a report for the administrator")
        };
        assert_eq!(report.rules[0].path, path);
        assert_eq!(
            host.respond(Request::ChangeProcess(ProcessChange::Remove { path }), true, None).0,
            Response::Ok
        );
        assert!(host.process_watch.is_none());
    }

    #[test]
    fn saving_after_monitoring_stopped_reconciles_other_paths() {
        use syspilot_proto::process::{Priority, Settings, inspect};
        use syspilot_proto::process_policy::{Original, Rule, StoredRules};

        let process = inspect(std::process::id()).unwrap();
        let (path, id) = (process.path.unwrap(), process.id.unwrap());
        let other = format!(r"C:\SysPilot-Test-{}\unrelated.exe", id.pid);
        // The process already has the original priority. Reconciliation
        // should release its snapshot without writing any live settings.
        let store = MemoryStateStore::default();
        let state = StoredRules {
            rules: vec![Rule {
                keep: false,
                path: path.clone(),
                settings: Settings { priority: None, eco: process.settings.eco },
            }],
            originals: vec![Original {
                id,
                path,
                settings: Settings {
                    priority: Some(process.settings.priority.unwrap()),
                    eco: None,
                },
            }],
        };
        store.save("process-rules.state", &state.encode().unwrap()).unwrap();
        let mut stepped = SteppedHost::with_store(&FakeOs::default(), CATALOG, store.clone());
        let host = &mut stepped.host;
        host.watch_processes().unwrap();
        host.handle(Event::ProcessTraceProblem {
            generation: host.trace_generation,
            stopped: true,
        });
        assert!(host.process_watch.is_none());

        let save = Request::ChangeProcess(ProcessChange::Save(Rule {
            keep: false,
            path: other,
            settings: Settings { priority: Some(Priority::BelowNormal), eco: None },
        }));
        assert_eq!(host.respond(save, true, None).0, Response::Ok);
        assert!(host.process_watch.is_some());
        let saved =
            StoredRules::decode(&store.read("process-rules.state").unwrap().unwrap()).unwrap();
        assert!(
            saved.originals.is_empty(),
            "(restarted watcher): expected reconciliation of the previously saved path | received: {:?}",
            saved.originals
        );
    }

    /// Turns logging on at `interval_secs`.
    fn start_logging(stepped: &mut SteppedHost, interval_secs: u32) {
        let logging = LoggingConfig { enabled: true, interval_secs, ..LoggingConfig::default() };
        let answer = stepped.ask(Request::SetLogging(logging), None);
        assert!(
            matches!(answer, Response::Ok),
            "(turn logging on): expected Ok | received: {answer:?}"
        );
    }

    /// Connects a client that reads sensors, as id `id`. The events it is
    /// sent are kept in the returned receiver, which has room for the test.
    fn connect_sensor_client(
        stepped: &mut SteppedHost,
        id: u64,
    ) -> std::sync::mpsc::Receiver<ClientEvent> {
        let (sink, events) = std::sync::mpsc::sync_channel(64);
        stepped.host.handle(Event::Subscribe { id, sensors: true, sink });
        events
    }

    /// Takes the sample that is due and returns how long the host then waits
    /// for the next. The loop in `Host::run` does this once the time has come.
    fn wait_after_the_due_sample(host: &mut Host<MemoryStateStore>) -> Duration {
        let due =
            host.next_sample.expect("(sampling): expected a sample to be due | received: none");
        host.run_due(due);
        let next =
            host.next_sample.expect("(sampling): expected one more to be due | received: none");
        next.saturating_duration_since(due)
    }

    const LOG_INTERVAL: Duration = Duration::from_secs(5);

    #[test]
    fn the_sample_period_is_the_log_interval_only_while_nothing_but_the_log_reads() {
        let reader = Duration::from_secs(1);
        let five = Some(Duration::from_secs(5));
        let cases = [
            // (readers, log interval) and the period.
            ((false, None), reader, "nobody reads, nothing is logged"),
            ((true, None), reader, "a client reads"),
            ((false, five), LOG_INTERVAL, "only the log reads"),
            ((true, five), reader, "a client reads and the log does"),
            ((false, Some(Duration::from_secs(1))), reader, "a log interval of one second"),
            ((false, Some(Duration::from_secs(3_600))), LOG_SAMPLE_CAP, "the longest interval"),
            ((false, Some(Duration::from_secs(30))), LOG_SAMPLE_CAP, "an interval at the cap"),
        ];
        for ((readers, log_interval), expected, what) in cases {
            assert_eq!(
                sample_period(reader, readers, log_interval),
                expected,
                "(sample period, {what}): expected {expected:?}"
            );
        }
        // A test that samples faster than the service does keeps its pace
        // for a client and slows to the interval for the log alone.
        let fast = Duration::from_millis(50);
        assert_eq!(sample_period(fast, true, five), fast, "(fast period with a client)");
        assert_eq!(sample_period(fast, false, five), LOG_INTERVAL, "(fast period, log only)");
    }

    #[test]
    fn logging_alone_samples_at_the_log_interval_not_every_second() {
        let mut stepped = SteppedHost::new(&FakeOs::default(), CATALOG);
        start_logging(&mut stepped, 5);
        // The first sample is at once, so the first row comes without
        // waiting for an interval.
        let first_due = stepped.host.next_sample.expect("(sampling after logging was turned on)");
        assert!(
            first_due <= Instant::now(),
            "(first sample after logging was turned on): expected it already due"
        );
        for sample in 1..=2 {
            assert_eq!(
                wait_after_the_due_sample(&mut stepped.host),
                LOG_INTERVAL,
                "(wait after sample {sample} with only the log reading): expected the 5 s interval"
            );
        }
    }

    #[test]
    fn the_log_interval_is_capped_so_power_readings_keep_their_baseline() {
        let mut stepped = SteppedHost::new(&FakeOs::default(), CATALOG);
        start_logging(&mut stepped, 3_600);
        assert_eq!(
            wait_after_the_due_sample(&mut stepped.host),
            LOG_SAMPLE_CAP,
            "(wait with a log interval of an hour): expected the cap"
        );
    }

    #[test]
    fn a_sensor_client_that_connects_between_log_samples_is_not_kept_waiting() {
        let mut stepped = SteppedHost::new(&FakeOs::default(), CATALOG);
        start_logging(&mut stepped, 5);
        wait_after_the_due_sample(&mut stepped.host);
        let last = stepped.host.last_sample.expect("(the sample that was just taken)");

        let events = connect_sensor_client(&mut stepped, 7);
        assert_eq!(
            stepped.host.next_sample.map(|due| due.saturating_duration_since(last)),
            Some(SAMPLE_PERIOD),
            "(time from the last sample to the next after a client connected): expected 1 s, not the 5 s of the log"
        );
        assert_eq!(
            wait_after_the_due_sample(&mut stepped.host),
            SAMPLE_PERIOD,
            "(wait after a sample with a client reading): expected 1 s"
        );
        let seen: Vec<ClientEvent> = events.try_iter().collect();
        assert!(
            seen.contains(&ClientEvent::Sampled),
            "(events of the client that connected): expected a sample | received: {seen:?}"
        );
    }

    /// The controller reports the same thing sample after sample. Looking at
    /// it must not cost a copy or wake the clients.
    #[test]
    fn a_report_that_stays_the_same_is_neither_copied_nor_broadcast_at_each_sample() {
        let mut stepped = SteppedHost::new(&FakeOs::default(), CATALOG);
        start_logging(&mut stepped, 5);
        let events = connect_sensor_client(&mut stepped, 7);
        let status_changes = |events: &std::sync::mpsc::Receiver<ClientEvent>| {
            events.try_iter().filter(|event| *event == ClientEvent::StatusChanged).count()
        };
        status_changes(&events);
        stepped.hardware.set_fan_runtime(manual_at(40));
        wait_after_the_due_sample(&mut stepped.host);
        assert_eq!(
            status_changes(&events),
            1,
            "(first report): expected one StatusChanged for the new report"
        );
        for sample in 1..=2 {
            wait_after_the_due_sample(&mut stepped.host);
            assert_eq!(
                status_changes(&events),
                0,
                "(StatusChanged after sample {sample} of the same report): expected none"
            );
        }
        assert_eq!(
            stepped.hardware.fan_runtime_copies(),
            0,
            "(copies of the controller's report in two samples of the same report): expected none"
        );

        stepped.hardware.set_fan_runtime(manual_at(80));
        wait_after_the_due_sample(&mut stepped.host);
        assert_eq!(
            status_changes(&events),
            1,
            "(StatusChanged after the target moved by more than a step): expected one"
        );
    }

    #[test]
    fn a_log_that_is_alone_again_goes_back_to_the_interval() {
        let mut stepped = SteppedHost::new(&FakeOs::default(), CATALOG);
        start_logging(&mut stepped, 5);
        let _events = connect_sensor_client(&mut stepped, 7);
        assert_eq!(wait_after_the_due_sample(&mut stepped.host), SAMPLE_PERIOD, "(with a client)");

        stepped.host.handle(Event::Unsubscribed(7));
        assert_eq!(
            wait_after_the_due_sample(&mut stepped.host),
            LOG_INTERVAL,
            "(wait after the client left): expected the 5 s interval again"
        );
    }

    /// An app that keeps the sensor section open outlives the service it
    /// read: the next start (an update, a restart, the service manager's
    /// recovery) finds the section still there and must run anyway, with the
    /// old sample gone.
    #[test]
    fn a_host_started_over_a_section_an_app_kept_open_takes_it_over() {
        let fake = FakeOs::default();
        let name = unique_instance_name();
        let mut first = SteppedHost::named(&name, &fake, CATALOG);
        let _events = connect_sensor_client(&mut first, 7);
        wait_after_the_due_sample(&mut first.host);
        let section =
            ReadOnlySection::open(&Instance::named(&name).unwrap().sensor_section_name()).unwrap();
        let reader = section.reader().unwrap();
        let mut samples = Vec::new();
        reader.read(&mut samples).unwrap();
        assert!(
            !samples.is_empty(),
            "(sample of the first host): expected the one reading of the fake hardware | received: none"
        );
        drop(first);

        let _second = SteppedHost::named(&name, &fake, CATALOG);

        let header = reader.read(&mut samples).unwrap();
        assert_eq!(
            (header.timestamp_ms, samples.len()),
            (0, 0),
            "(section after the restart): expected the empty sample | received: {} entries at {}",
            samples.len(),
            header.timestamp_ms
        );
    }

    #[test]
    fn a_client_that_vanished_is_noticed_by_the_tick_and_the_log_slows() {
        let mut stepped = SteppedHost::new(&FakeOs::default(), CATALOG);
        start_logging(&mut stepped, 5);
        let events = connect_sensor_client(&mut stepped, 7);
        assert_eq!(wait_after_the_due_sample(&mut stepped.host), SAMPLE_PERIOD, "(with a client)");

        // Its connection is gone, with no `Unsubscribed` yet: the sample's
        // broadcast is what finds out.
        drop(events);
        assert_eq!(
            wait_after_the_due_sample(&mut stepped.host),
            LOG_INTERVAL,
            "(wait after the sample that found the client gone): expected the 5 s interval"
        );
    }

    #[test]
    fn a_fan_curve_keeps_the_second_while_the_log_is_on() {
        let hardware = FakeHardware::default();
        hardware.set_fan_layout(board_layout(FanAvailability::Controllable));
        let mut stepped = SteppedHost::with_hardware(&FakeOs::default(), CATALOG, &hardware);
        stepped.host.core.accept_fan_curves_in_tests();
        start_logging(&mut stepped, 5);
        assert_eq!(
            wait_after_the_due_sample(&mut stepped.host),
            LOG_INTERVAL,
            "(wait with no curve): expected the 5 s interval"
        );

        let answer = stepped.ask(Request::SetFans(vec![curve_on(1)]), None);
        assert!(
            matches!(answer, Response::Ok),
            "(set a curve): expected Ok | received: {answer:?}"
        );
        assert_eq!(
            wait_after_the_due_sample(&mut stepped.host),
            SAMPLE_PERIOD,
            "(wait with a curve followed): expected 1 s, the curve reads the sensors"
        );
    }

    /// A key in the real hive of the user this test runs as, so that the
    /// host has something to open a watch on. Removed on drop.
    struct HiveKey {
        hive: Hive,
        key: String,
    }

    impl HiveKey {
        fn new(tag: &str, sid: &str) -> Self {
            let hive = Hive::User(sid.to_owned());
            let key = format!(r"Software\SysPilot-Test\host-{tag}-{}", std::process::id());
            WinRegistry.write(&hive, &key, "Value", &RegValue::from_dword(0)).unwrap();
            Self { hive, key }
        }
    }

    impl Drop for HiveKey {
        fn drop(&mut self) {
            let registry = WinRegistry;
            let _ = registry.delete_value(&self.hive, &self.key, "Value");
            let _ = registry.delete_key_if_empty(&self.hive, &self.key);
            let _ = registry.delete_key_if_empty(&self.hive, r"Software\SysPilot-Test");
        }
    }

    /// A tweak that sets `key` for each user, as a catalog.
    fn per_user_tweak_catalog(key: &str) -> String {
        format!(
            r#"
[[tweak]]
id = "other.signout"
title = "Sign-out value"
summary = "Sets a value for each user."
level = "simple"
category = "other"
source = "https://learn.microsoft.com/windows/"
[[tweak.action]]
registry = {{ scope = "user", key = '{key}', name = "Value", data = {{ dword = 1 }} }}
"#
        )
    }

    /// Turns the tweak of [`per_user_tweak_catalog`] on.
    fn turn_the_per_user_tweak_on(stepped: &mut SteppedHost) {
        let set = Request::SetTweak { id: "other.signout".into(), enabled: true };
        let answer = stepped.ask(set, None);
        assert!(
            matches!(answer, Response::Ok),
            "(turn the tweak on): expected Ok | received: {answer:?}"
        );
    }

    /// The fake registry with another program that writes once, in the gap
    /// between the service's write of a value and the arming of the watch
    /// that follows it. The gap ends at the next look at which keys exist,
    /// which is how the service lists what to watch.
    struct RacingRegistry {
        inner: FakeRegistry,
        hive: Hive,
        key: String,
        name: String,
        /// What the other program writes.
        written: RegValue,
        /// Set by the service's write of the value, taken by the next lookup.
        service_wrote: AtomicBool,
        /// Whether the other program has written; shared with the test.
        raced: Arc<AtomicBool>,
    }

    impl RacingRegistry {
        fn new(inner: FakeRegistry, hive: Hive, key: &str, name: &str, written: RegValue) -> Self {
            Self {
                inner,
                hive,
                key: key.to_owned(),
                name: name.to_owned(),
                written,
                service_wrote: AtomicBool::new(false),
                raced: Arc::new(AtomicBool::new(false)),
            }
        }
    }

    impl Registry for RacingRegistry {
        fn read(&self, hive: &Hive, key: &str, name: &str) -> Result<Option<RegValue>, OsError> {
            self.inner.read(hive, key, name)
        }

        fn write(
            &self,
            hive: &Hive,
            key: &str,
            name: &str,
            value: &RegValue,
        ) -> Result<(), OsError> {
            self.inner.write(hive, key, name, value)?;
            let is_the_value = *hive == self.hive
                && key.eq_ignore_ascii_case(&self.key)
                && name.eq_ignore_ascii_case(&self.name);
            // Once: the service's own restore must not set it off again.
            if is_the_value && !self.raced.load(Ordering::Relaxed) {
                self.service_wrote.store(true, Ordering::Relaxed);
            }
            Ok(())
        }

        fn delete_value(&self, hive: &Hive, key: &str, name: &str) -> Result<(), OsError> {
            self.inner.delete_value(hive, key, name)
        }

        fn key_exists(&self, hive: &Hive, key: &str) -> Result<bool, OsError> {
            if self.service_wrote.swap(false, Ordering::Relaxed) {
                self.inner.set_external(
                    &self.hive,
                    &self.key,
                    &self.name,
                    Some(self.written.clone()),
                );
                self.raced.store(true, Ordering::Relaxed);
            }
            self.inner.key_exists(hive, key)
        }

        fn delete_key_if_empty(&self, hive: &Hive, key: &str) -> Result<bool, OsError> {
            self.inner.delete_key_if_empty(hive, key)
        }
    }

    /// #284: a watch reports what changes after it is armed, and the first
    /// one on a key is armed after the apply that makes the service keep the
    /// value. A program that wrote the value in the gap was never seen, and
    /// its value stayed until the next start, sign-in or "Apply again".
    #[test]
    fn a_value_written_between_the_apply_and_the_arming_of_its_watch_is_restored() {
        let sid = syspilot_engine::win::process_user_sid()
            .expect("(test environment): expected this process to have a user SID");
        let scratch = HiveKey::new("recheck", &sid);
        let fake = FakeOs::default();
        fake.sessions.open(3, &sid);
        let other_program = RacingRegistry::new(
            fake.registry.clone(),
            scratch.hive.clone(),
            &scratch.key,
            "Value",
            RegValue::from_dword(5),
        );
        let raced = other_program.raced.clone();
        let mut os = fake.os();
        os.registry = Box::new(other_program);
        let mut stepped = SteppedHost::over(os, &fake, &per_user_tweak_catalog(&scratch.key));

        turn_the_per_user_tweak_on(&mut stepped);

        assert!(
            raced.load(Ordering::Relaxed),
            "(test setup): expected the other program to write after the service's write | received: it never did"
        );
        assert_eq!(
            stepped.watched_in_hive_of(&sid),
            [scratch.key.as_str()],
            "(tweak on): expected the key watched"
        );
        let value = || fake.registry.value(&scratch.hive, &scratch.key, "Value");
        assert_eq!(
            value(),
            Some(RegValue::from_dword(1)),
            "(value the other program wrote before the watch was armed): expected it restored"
        );

        // The look is for a watch that is new. One that was armed before is
        // the notification's to report, and none is polled for.
        fake.registry.set_external(
            &scratch.hive,
            &scratch.key,
            "Value",
            Some(RegValue::from_dword(6)),
        );
        stepped.host.sync_watches();
        assert_eq!(
            value(),
            Some(RegValue::from_dword(6)),
            "(sync with no new watch): expected no look at the value"
        );
    }

    /// #293: the same gap for the power keeper. Its evaluation is the boot,
    /// and its watches are armed by the first sync after it, so a setting
    /// another program wrote in between stayed until the next start, sign-in,
    /// wake or "Apply again".
    #[test]
    fn a_power_setting_changed_between_the_boot_and_the_arming_of_its_watches_is_put_back() {
        let fake = FakeOs::default();
        fake.power.add_plan(BALANCED_PLAN, "Balanced");
        fake.power.set_switches_externally(true, true);
        let kept = PowerConfig {
            enforce: true,
            hibernation: Some(true),
            fast_startup: Some(true),
            ..PowerConfig::default()
        };
        let store = MemoryStateStore::default();
        let profile = Profile { power: kept, ..Profile::default() };
        store.save(crate::core::PROFILE_NAME, &profile.to_toml()).unwrap();
        let mut stepped = SteppedHost::with_store(&fake, CATALOG, store);
        // What `Host::run` does first: the keeper evaluates before any
        // watch is armed.
        stepped.host.core.boot();
        // Another program writes before the first sync arms the watches.
        fake.power.set_switches_externally(false, false);

        stepped.host.sync_watches();

        let power_watches = stepped.host.core.power_watches();
        let armed = stepped.host.watches.specs();
        assert!(
            power_watches.iter().all(|watch| armed.contains(watch)),
            "(sync): expected the power watches armed | received: {armed:?}"
        );
        let switches = |stepped: &SteppedHost| {
            let status = stepped.host.core.power_status();
            (status.hibernation, status.fast_startup)
        };
        assert_eq!(
            switches(&stepped),
            (Some(true), Some(true)),
            "(hibernation and fast startup written before the watches were armed): expected both put back"
        );

        // The look is for watches that are new. One armed before is the
        // notification's to report, and none is polled for.
        fake.power.set_switches_externally(false, false);
        stepped.host.sync_watches();
        assert_eq!(
            switches(&stepped),
            (Some(false), Some(false)),
            "(sync with no new watch): expected no look at the power settings"
        );
    }

    /// Regression: nothing followed a sign-out, so the watch on a signed-out
    /// user's key stayed open and Windows could not unload their hive. The
    /// session is still listed when Windows says it logs off, so the host
    /// can't wait for the list to say the user is gone.
    #[test]
    fn a_logoff_drops_the_watch_on_the_users_key_though_the_session_is_still_listed() {
        let sid = syspilot_engine::win::process_user_sid()
            .expect("(test environment): expected this process to have a user SID");
        let scratch = HiveKey::new("signout", &sid);
        let fake = FakeOs::default();
        fake.sessions.open(3, &sid);
        let mut stepped = SteppedHost::new(&fake, &per_user_tweak_catalog(&scratch.key));
        turn_the_per_user_tweak_on(&mut stepped);
        assert_eq!(
            stepped.watched_in_hive_of(&sid),
            [scratch.key.as_str()],
            "(user signed in): expected their key watched"
        );

        stepped.host.handle(Event::SessionLogoff(3));
        let watched = stepped.watched_in_hive_of(&sid);
        assert!(
            watched.is_empty(),
            "(session 3 logs off, still listed): expected no watch in their hive | received: {watched:?}"
        );

        stepped.host.user_logged_on(sid.clone());
        assert_eq!(
            stepped.watched_in_hive_of(&sid),
            [scratch.key.as_str()],
            "(signed in again): expected the key watched again"
        );
    }

    #[test]
    fn a_logoff_of_one_of_two_sessions_of_a_user_keeps_their_watch() {
        let sid = syspilot_engine::win::process_user_sid()
            .expect("(test environment): expected this process to have a user SID");
        let scratch = HiveKey::new("twosessions", &sid);
        let fake = FakeOs::default();
        fake.sessions.open(3, &sid);
        fake.sessions.open(4, &sid);
        let mut stepped = SteppedHost::new(&fake, &per_user_tweak_catalog(&scratch.key));
        turn_the_per_user_tweak_on(&mut stepped);

        stepped.host.handle(Event::SessionLogoff(4));
        assert_eq!(
            stepped.watched_in_hive_of(&sid),
            [scratch.key.as_str()],
            "(session 4 of 2 logs off, still listed): expected their key still watched"
        );

        fake.sessions.close(4);
        stepped.host.handle(Event::SessionLogoff(3));
        let watched = stepped.watched_in_hive_of(&sid);
        assert!(
            watched.is_empty(),
            "(the last session logs off): expected no watch in their hive | received: {watched:?}"
        );
    }

    /// The time and language settings watch the user's International key
    /// as well; it is a real key that every user's hive has, opened for
    /// change notifications only. The keeper still names the user when the
    /// session logs off, as it reads who is signed in only when asked.
    #[test]
    fn a_logoff_drops_the_watch_on_the_users_language_key_too() {
        let sid = syspilot_engine::win::process_user_sid()
            .expect("(test environment): expected this process to have a user SID");
        let fake = FakeOs::default();
        fake.sessions.open(5, &sid);
        let mut stepped = SteppedHost::new(&fake, CATALOG);
        let settings = UserLanguageSettings { format: Some("pt-BR".into()), ..Default::default() };
        stepped.region.set_user_externally(&sid, settings);
        let keep = Request::ChangeRegion(RegionChange::Enforce(true));
        let answer = stepped.ask(keep, Some(&sid));
        assert!(
            matches!(answer, Response::Ok),
            "(keep the settings): expected Ok | received: {answer:?}"
        );
        assert_eq!(
            stepped.watched_in_hive_of(&sid),
            [syspilot_engine::os::USER_INTERNATIONAL_KEY],
            "(user signed in): expected their language key watched"
        );

        stepped.host.handle(Event::SessionLogoff(5));
        let watched = stepped.watched_in_hive_of(&sid);
        assert!(
            watched.is_empty(),
            "(session 5 logs off, still listed): expected no watch in their hive | received: {watched:?}"
        );

        stepped.host.user_logged_on(sid.clone());
        assert_eq!(
            stepped.watched_in_hive_of(&sid),
            [syspilot_engine::os::USER_INTERNATIONAL_KEY],
            "(signed in again): expected their language key watched again"
        );
    }

    /// A connection that gives up on a request because its client left
    /// (#309) drops the receiver of the answer. The loop must neither stop
    /// nor skip the request: what it asked for is still done, and the
    /// answer is dropped without a word.
    #[test]
    fn a_request_whose_client_left_is_still_run_and_its_answer_dropped() {
        let fake = FakeOs::default();
        let mut stepped = SteppedHost::new(&fake, CATALOG);
        let (reply, answer) = std::sync::mpsc::sync_channel(1);
        drop(answer);

        let flow = stepped.host.handle(Event::Request {
            request: Box::new(Request::SetTweak { id: "other.scratch".into(), enabled: true }),
            elevated: true,
            sid: None,
            reply,
        });

        assert!(
            flow == Flow::Continue,
            "(request whose client left): expected the loop to go on | received: stop"
        );
        assert_eq!(
            fake.registry.value(&Hive::Machine, KEY, "Value"),
            Some(RegValue::from_dword(1)),
            "(scratch value after a request whose client left): expected it set all the same"
        );
    }

    /// A profile held at start leaves the logger, the update mode and the
    /// tuning at their defaults. When a wake reads it, they take it in as they
    /// do after a change; the host only told subscribers about the states.
    #[test]
    fn a_profile_read_late_reaches_the_parts_that_keep_a_copy_of_it() {
        let profile = Profile {
            logging: LoggingConfig { enabled: true, ..LoggingConfig::default() },
            ..Profile::default()
        };
        let store = MemoryStateStore::default();
        store.save(crate::core::PROFILE_NAME, &profile.to_toml()).unwrap();
        store.make_unreadable(crate::core::PROFILE_NAME, true);
        let mut stepped = SteppedHost::with_store(&FakeOs::default(), CATALOG, store.clone());
        assert!(
            !stepped.host.parts.logger.is_enabled(),
            "(logging while the profile can't be read): expected the default, off | received: on"
        );

        store.make_unreadable(crate::core::PROFILE_NAME, false);
        stepped.host.handle(Event::Resume);

        assert!(
            stepped.host.parts.logger.is_enabled(),
            "(logging after a wake read the profile): expected the profile's setting, on | \
             received: off"
        );
    }

    /// The default stands in for a profile that can't be read, and its mode
    /// looks for updates: a user who turned them off got a network look
    /// ten minutes after a start that held the file.
    #[test]
    fn a_profile_held_at_start_gets_no_update_look_from_a_user_who_turned_updates_off() {
        let profile = Profile { updates: UpdateMode::Off, ..Profile::default() };
        let store = MemoryStateStore::default();
        store.save(crate::core::PROFILE_NAME, &profile.to_toml()).unwrap();
        store.make_unreadable(crate::core::PROFILE_NAME, true);
        let updater = FakeUpdater::default();
        let mut stepped =
            SteppedHost::with_updater(&FakeOs::default(), CATALOG, store.clone(), &updater);

        let held =
            (stepped.host.updates.status().mode, stepped.host.updates.next_wake(Instant::now()));
        assert_eq!(
            held,
            (UpdateMode::Off, None),
            "(update mode and next look while the profile can't be read): expected off, none due"
        );

        store.make_unreadable(crate::core::PROFILE_NAME, false);
        stepped.host.handle(Event::Resume);

        let read =
            (stepped.host.updates.status().mode, stepped.host.updates.next_wake(Instant::now()));
        assert_eq!(
            read,
            (UpdateMode::Off, None),
            "(update mode and next look once the profile is read): expected the profile's off, none due"
        );
    }

    /// Nobody switched updates on when the profile was read, so the first look
    /// is the one a start with that mode would have made, not one at once.
    #[test]
    fn a_mode_read_late_gets_the_first_look_a_start_would_have_made() {
        for (way, read_late) in ways_to_read_a_profile_late() {
            let store = MemoryStateStore::default();
            store.save(crate::core::PROFILE_NAME, &Profile::default().to_toml()).unwrap();
            store.make_unreadable(crate::core::PROFILE_NAME, true);
            let updater = FakeUpdater::default();
            let mut stepped =
                SteppedHost::with_updater(&FakeOs::default(), CATALOG, store.clone(), &updater);
            // The start that holds the profile: "apply again" needs the
            // catalog's entries known, as the tuning tests have it.
            stepped.host.core.boot();
            assert_eq!(
                stepped.host.updates.status().mode,
                UpdateMode::Off,
                "(update mode while the profile can't be read, {way}): expected off"
            );

            store.make_unreadable(crate::core::PROFILE_NAME, false);
            read_late(&mut stepped);

            let mode = stepped.host.updates.status().mode;
            assert_eq!(mode, UpdateMode::Notify, "(update mode once {way} read the profile)");
            // FIRST_CHECK_DELAY is ten minutes from the start a moment ago.
            let wake = stepped.host.updates.next_wake(Instant::now());
            assert!(
                wake.is_some_and(|wait| wait > Duration::from_secs(9 * 60)
                    && wait <= Duration::from_secs(10 * 60)),
                "(next update look once {way} read the profile): expected about ten minutes | received: {wake:?}"
            );
            assert!(
                updater.jobs().is_empty(),
                "(update jobs once {way} read the profile): expected none started yet"
            );
        }
    }

    /// A saved profile that asks for a power limit, held at the next start
    /// (an antivirus scan, a backup).
    fn held_profile_with_a_power_limit(tuning: Vec<TuningSetting>) -> MemoryStateStore {
        let store = MemoryStateStore::default();
        let profile = Profile { tuning, ..Profile::default() };
        store.save(crate::core::PROFILE_NAME, &profile.to_toml()).unwrap();
        store.make_unreadable(crate::core::PROFILE_NAME, true);
        store
    }

    /// A tuner whose card is the one of [`tunable_card`].
    fn tuner_with_the_card() -> FakeTuner {
        let tuner = FakeTuner::default();
        tuner.state().backend.devices = vec![tunable_card()];
        tuner
    }

    /// What the card has as its power limit now.
    fn power_limit_on_the_card(tuner: &FakeTuner) -> i32 {
        tuner.state().backend.devices[0].controls[0].current
    }

    /// Something that makes the host read a profile it held at start.
    type ReadsTheProfile = fn(&mut SteppedHost);

    /// The ways a profile held at start gets read that reach the update mode
    /// and the tuning: a wake, an event of the host, and a tweak's "Apply
    /// again", which comes as a request.
    fn ways_to_read_a_profile_late() -> [(&'static str, ReadsTheProfile); 2] {
        [
            ("a wake", |stepped| {
                stepped.host.handle(Event::Resume);
            }),
            ("apply again", |stepped| {
                let answer = stepped.ask(Request::Reapply { id: "other.scratch".into() }, None);
                assert!(
                    matches!(answer, Response::Ok),
                    "(apply again of a tweak): expected Ok | received: {answer:?}"
                );
            }),
        ]
    }

    /// #295: a start that held the profile cleared the mark of an apply that
    /// Windows didn't survive, and the profile read later set the values as a
    /// user's change, which lifts the hold.
    #[test]
    fn a_profile_read_late_after_values_the_machine_did_not_survive_is_held_back() {
        for (way, read_late) in ways_to_read_a_profile_late() {
            let store = held_profile_with_a_power_limit(vec![power_limit(-20)]);
            let (tuner, mark) = (tuner_with_the_card(), FakeApplyMark::left_behind());
            let mut stepped =
                SteppedHost::with_tuning(&FakeOs::default(), CATALOG, store.clone(), &tuner, &mark);
            stepped.host.core.boot();
            assert!(
                mark.is_set(),
                "(mark after a start that can't read the profile, read by {way}): expected it kept | received: cleared"
            );

            store.make_unreadable(crate::core::PROFILE_NAME, false);
            read_late(&mut stepped);
            // What the first status does: looks at the card.
            stepped.host.tuning.first_look_pending(Instant::now());
            stepped.run_tuning_jobs(&tuner);

            let jobs = tuner.jobs();
            assert!(
                !jobs.is_empty() && jobs.iter().all(|job| job.apply.is_empty()),
                "(tuner jobs after the profile was read by {way}): expected looks only | received: {jobs:?}"
            );
            assert_eq!(
                power_limit_on_the_card(&tuner),
                0,
                "(power limit after the profile was read by {way}): expected the driver's default"
            );
            assert!(
                mark.is_set(),
                "(mark after the profile was read by {way}): expected it kept | received: cleared"
            );
            let states: Vec<_> =
                stepped.host.tuning.status().devices.into_iter().map(|d| d.state).collect();
            assert_eq!(
                states,
                [TuningState::Held],
                "(card state after the profile was read by {way})"
            );
        }
    }

    /// The profile read late gets what a start would have given it when the
    /// last stop was orderly: the values are set.
    #[test]
    fn a_profile_read_late_sets_the_tuning_as_a_start_would_after_an_orderly_stop() {
        for (way, read_late) in ways_to_read_a_profile_late() {
            let store = held_profile_with_a_power_limit(vec![power_limit(-20)]);
            let (tuner, mark) = (tuner_with_the_card(), FakeApplyMark::default());
            let mut stepped =
                SteppedHost::with_tuning(&FakeOs::default(), CATALOG, store.clone(), &tuner, &mark);
            stepped.host.core.boot();
            stepped.run_tuning_jobs(&tuner);
            assert_eq!(
                tuner.jobs(),
                Vec::new(),
                "(tuner jobs while the profile can't be read, {way}): expected none"
            );

            store.make_unreadable(crate::core::PROFILE_NAME, false);
            read_late(&mut stepped);
            stepped.run_tuning_jobs(&tuner);

            assert_eq!(
                power_limit_on_the_card(&tuner),
                -20,
                "(power limit after the profile was read by {way}): expected the profile's"
            );
            // Nobody asked for the values: the history says what set them,
            // which it doesn't for a user's saved change.
            let answer = stepped.ask(Request::History { limit: 10 }, None);
            let Response::History(events) = answer else {
                panic!("(history): expected a History response | received: {answer:?}")
            };
            let id = tuning_history_id(CARD);
            let lines: Vec<_> = events
                .into_iter()
                .filter(|event| event.id == id)
                .map(|event| (event.kind, event.text()))
                .collect();
            assert!(
                matches!(
                    lines.as_slice(),
                    [(HistoryKind::Restored, detail)] if detail.starts_with("Set 1 value again after ")
                ),
                "(history of the card after the profile was read by {way}): expected one line for the values set again | received: {lines:?}"
            );
        }
    }

    /// A profile that asks for no tuning ends the hold: the read has to reach
    /// the tuning although its settings equal the default's.
    #[test]
    fn a_profile_read_late_without_tuning_clears_the_mark_a_held_start_kept() {
        let store = held_profile_with_a_power_limit(Vec::new());
        let (tuner, mark) = (tuner_with_the_card(), FakeApplyMark::left_behind());
        let mut stepped =
            SteppedHost::with_tuning(&FakeOs::default(), CATALOG, store.clone(), &tuner, &mark);
        stepped.host.core.boot();
        assert!(mark.is_set(), "(mark while the profile can't be read): expected it kept");

        store.make_unreadable(crate::core::PROFILE_NAME, false);
        stepped.host.handle(Event::Resume);

        assert!(
            !mark.is_set(),
            "(mark once a profile with no tuning is read): expected it cleared | received: kept"
        );
        assert!(
            !stepped.host.tuning.settings_unread(),
            "(tuning settings once the profile is read): expected them known"
        );
    }

    #[test]
    fn the_machine_going_to_sleep_and_waking_reaches_the_controller() {
        let host = RunningHost::start_with(true);
        host.queue.push(Event::Suspend);
        host.queue.push(Event::Resume);
        let told = settled(|| host.hardware.fan_suspensions(), |told| told.len() == 2);
        assert_eq!(
            told,
            [true, false],
            "(fan suspensions told to the hardware): expected the sleep and then the wake"
        );
    }

    #[test]
    fn unplugging_switches_to_the_battery_plan_and_subscribers_are_told() {
        let host = RunningHost::start();
        let mut client = host.client();
        let plans = balanced_when_plugged_in_saver_on_battery();
        client.command(&Request::ChangePower(plans)).unwrap();
        let mut events = host.subscribe(false);

        host.power.set_on_battery(true);
        host.queue.push(Event::PowerSourceChanged);
        wait_for(&mut events, ClientEvent::StatusChanged);
        let status = host.client().status().unwrap();
        assert_eq!(
            status.power.active_plan, SAVER_PLAN,
            "(on battery): expected the battery plan active | received: {}",
            status.power.active_plan
        );
        let names: Vec<String> = status.power.plans.into_iter().map(|plan| plan.name).collect();
        assert_eq!(names, ["Balanced", "Power saver"]);
    }

    #[test]
    fn a_plan_switched_with_the_power_source_reaches_the_history_and_subscribers_are_told() {
        let host = RunningHost::start();
        let mut client = host.client();
        let plans = balanced_when_plugged_in_saver_on_battery();
        client.command(&Request::ChangePower(plans)).unwrap();
        assert_eq!(client.history(10).unwrap(), [], "(choosing plans by hand): expected no line");
        let mut events = host.subscribe(false);

        host.power.set_on_battery(true);
        host.queue.push(Event::PowerSourceChanged);
        // The history is told about apart from the status: it is what the
        // History page reads again.
        wait_for(&mut events, ClientEvent::StatesChanged);
        let history = client.history(10).unwrap();
        let texts: Vec<String> =
            history.iter().map(syspilot_proto::message::HistoryEvent::text).collect();
        let lines: Vec<(&str, HistoryKind, &str)> = history
            .iter()
            .zip(&texts)
            .map(|(event, text)| (event.id.as_str(), event.kind, text.as_str()))
            .collect();
        assert_eq!(
            lines,
            [(
                POWER_HISTORY_ID,
                HistoryKind::Applied,
                r#"Switched to "Power saver" because the PC is on battery"#
            )],
            "(unplugged): expected the switch in the history"
        );
    }

    #[test]
    fn a_language_change_is_for_the_user_on_the_pipe_and_its_end_is_told() {
        let host = RunningHost::start();
        let sid = syspilot_engine::win::process_user_sid()
            .expect("(test environment): expected this process to have a user SID");
        host.region.set_user_externally(&sid, Default::default());
        let mut events = host.subscribe(false);
        let mut client = host.client();
        client.command(&Request::ChangeRegion(RegionChange::Format("pt-BR".into()))).unwrap();
        // The fake runner says at once that the job worked.
        wait_for(&mut events, ClientEvent::StatusChanged);
        let started = host.region_runner.started();
        assert!(
            matches!(&started[..], [RegionJob::User { sid: own, settings }]
                if own == &sid && settings.format.as_deref() == Some("pt-BR")),
            "(jobs): expected the format set for {sid} | received: {started:?}"
        );
        let status = client.status().unwrap();
        let user = status.region.user.expect("(status): expected the asking user's settings");
        assert!(!user.applying, "(status): expected the job to have ended");
    }

    #[test]
    fn a_time_change_is_told_to_every_client() {
        let host = RunningHost::start();
        let mut events = host.subscribe(false);
        let mut client = host.client();
        client.command(&Request::ChangeRegion(RegionChange::AutoTime(false))).unwrap();
        // Clearing the history is told after it, so a missing event shows up
        // as the wrong one rather than as a wait.
        client.command(&Request::ClearHistory).unwrap();
        let first = events.next_event().unwrap();
        assert_eq!(
            first,
            ClientEvent::StatusChanged,
            "(time change): expected the status told first | received: {first:?}"
        );
    }

    #[test]
    fn kept_time_settings_are_put_back_when_the_pc_wakes() {
        let host = RunningHost::start();
        host.region.set_time_externally("UTC", false, true);
        let mut client = host.client();
        client.command(&Request::ChangeRegion(RegionChange::Enforce(true))).unwrap();
        let mut events = host.subscribe(false);
        host.region.set_time_externally("Tokyo Standard Time", false, true);
        host.queue.push(Event::Resume);
        // The line in the history is what tells it was put back.
        wait_for(&mut events, ClientEvent::StatesChanged);
        assert_eq!(host.region.current_time_zone(), "UTC", "(changed zone): expected it put back");
    }
}
