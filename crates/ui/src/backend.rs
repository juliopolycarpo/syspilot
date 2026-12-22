//! Where the app's data comes from.
//!
//! The views never talk to the pipe. They see a [`Backend`], which is the
//! service in normal use and a scripted fixture in demo mode and in tests.

use std::io::{Read, Write};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use syspilot_proto::action::{Action, CommandAction};
use syspilot_proto::catalog::Catalog;
use syspilot_proto::frame::FrameError;
use syspilot_proto::message::{
    ErrorCode, Event, RefusalReason, Request, SystemError, SystemErrorKind, SystemInfo,
};
use syspilot_proto::profile::Profile;
use syspilot_proto::region::RegionChoices;
use syspilot_proto::sensor::{Sample, SensorList};
use syspilot_proto::win::{PipeStream, ReadOnlySection};
use syspilot_proto::{Client, ClientError, EventStream, Instance};

use crate::model::{Hardware, Snapshot};

/// Enforcement events shown in the history page.
const HISTORY_LIMIT: u32 = 200;

/// Why the backend could not answer, as data: the app says it in its own
/// language with [`crate::model::refusal::request_failure_text`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// The service is not installed or not started.
    NotRunning,
    /// The service refused the request.
    Refused(RefusalReason),
    /// Talking to the service failed.
    Connection(ConnectionProblem),
    /// Anything else, as a sentence for the user. The demo's refusals.
    Other(String),
}

/// What went wrong talking to the service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionProblem {
    /// The service is from another release.
    Mismatch,
    /// Something other than the service answers on its pipe.
    Untrusted,
    /// The service answered with something the app doesn't understand.
    NotUnderstood,
    /// The service closed the connection.
    Closed,
    /// The connection broke.
    Broken,
    /// The service didn't answer in time.
    TimedOut,
    /// Windows refused the connection.
    CantConnect(SystemError),
    /// The service has as many connections from this account as it takes.
    TooMany,
}

/// `ClientError` is written for logs and tests ("(frame): expected …",
/// "protocol mismatch: …"); the app gets what happened, which it words.
impl From<ClientError> for Failure {
    fn from(error: ClientError) -> Self {
        let problem = match error {
            ClientError::NotRunning => return Self::NotRunning,
            ClientError::Refused(refusal) => return Self::Refused(refusal.reason),
            // Refused before the handshake, which sends no reason as data.
            // The one refusal there that isn't a bug is a connection too
            // many from this account (`Failed`, the service's `pipe.rs`).
            ClientError::Service(error) if error.code == ErrorCode::Failed => {
                ConnectionProblem::TooMany
            }
            ClientError::Service(error) => {
                return Self::Refused(RefusalReason::Stated(error.message));
            }
            ClientError::ProtocolMismatch { .. } => ConnectionProblem::Mismatch,
            ClientError::UntrustedServer => ConnectionProblem::Untrusted,
            // A frame that does not decode arrived whole: the service answered,
            // in a shape this app doesn't know, not over a broken connection.
            ClientError::UnexpectedResponse { .. }
            | ClientError::Frame(FrameError::Malformed(_)) => ConnectionProblem::NotUnderstood,
            ClientError::Frame(FrameError::Closed) => ConnectionProblem::Closed,
            ClientError::Frame(_) => ConnectionProblem::Broken,
            // The service kept the connection and said nothing, or had no
            // connection free. The app shows it like any other failure to
            // reach the service and tries again after a pause.
            ClientError::TimedOut { .. } => ConnectionProblem::TimedOut,
            ClientError::Io(error) => ConnectionProblem::CantConnect(SystemError {
                context: format!("connect to the service: {error}"),
                kind: SystemErrorKind::Other,
                code: error.raw_os_error().and_then(|code| u32::try_from(code).ok()).unwrap_or(0),
            }),
        };
        Self::Connection(problem)
    }
}

/// Something the service reported on its event stream.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    /// States, profile, status or the sensor set changed: load again.
    Data,
    /// A new sensor sample.
    Sample {
        /// Sensor set the IDs belong to.
        generation: u32,
        /// One reading per sensor.
        samples: Vec<Sample>,
    },
}

/// The app's source of data and its way to change things.
pub trait Backend: Send + Sync {
    fn process_rules(&self) -> Result<syspilot_proto::process_policy::Report, Failure> {
        Ok(Default::default())
    }
    /// Captures the processes visible to this user.
    fn processes(&self) -> Result<Vec<syspilot_proto::process::ProcessRow>, Failure> {
        Ok(Vec::new())
    }
    /// Reads everything the views show, in one request after the other.
    fn load(&self) -> Result<Snapshot, Failure>;
    /// Reads everything but the hardware answers (the status, the system
    /// information and the list of sensors), which leaves
    /// [`Snapshot::hardware_loaded`] `false`. The app runs this beside
    /// [`Backend::load_hardware`] when it has no such answers yet, so that
    /// what the service answers at once is not held back by them: the service
    /// answers them when its sensor worker has looked at the machine, which
    /// takes it 1.2 s where this was measured (decision 69).
    fn load_without_hardware(&self) -> Result<Snapshot, Failure>;
    /// Reads the hardware answers, the other part of the load.
    fn load_hardware(&self) -> Result<Hardware, Failure>;
    /// Asks for a change. Refused unless the app is elevated.
    fn send(&self, request: &Request) -> Result<(), Failure>;
    /// Starts listening for changes. While a listener exists, sensors are
    /// being sampled.
    fn listen(&self) -> Result<Box<dyn Listener>, Failure>;
    /// What the Time and language page offers to pick from. Read apart from
    /// [`Backend::load`]: Windows' lists are long and don't change while the
    /// app runs. They need no privilege, so the app reads them itself.
    fn region_choices(&self) -> Result<RegionChoices, Failure>;
}

/// An open stream of changes.
pub trait Listener: Send {
    /// Blocks until the next change. An error ends the stream.
    fn next_change(&mut self) -> Result<Change, Failure>;
}

/// A backend handle that can be part of a component's input.
#[derive(Clone)]
pub struct BackendHandle(pub Arc<dyn Backend>);

impl PartialEq for BackendHandle {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// The catalog the service sent, and the version of the service that sent it.
///
/// The catalog is compiled into the service and does not change while it
/// runs, but a service that was stopped and started again may be a newer
/// version with another one. So the copy is dropped whenever the connection
/// to the service is lost ([`CatalogCache::clear`]) and is used only for a
/// service that says it is the same version.
#[derive(Debug, Default)]
struct CatalogCache(Mutex<Option<(String, Arc<Catalog>)>>);

impl CatalogCache {
    fn slot(&self) -> std::sync::MutexGuard<'_, Option<(String, Arc<Catalog>)>> {
        // Plain data, valid whatever a panicking holder was doing.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The catalog of the service of this `version`, if it was kept.
    fn get(&self, version: &str) -> Option<Arc<Catalog>> {
        let slot = self.slot();
        slot.as_ref().filter(|(kept, _)| kept == version).map(|(_, catalog)| Arc::clone(catalog))
    }

    fn keep(&self, version: &str, catalog: &Arc<Catalog>) {
        *self.slot() = Some((version.to_owned(), Arc::clone(catalog)));
    }

    /// Forgets the catalog: the next load asks for it again.
    fn clear(&self) {
        *self.slot() = None;
    }
}

/// Reads everything the views show over `client`. The catalog comes from
/// `cache` when it holds the one of this service's version; any failure
/// empties the cache, since the service may be gone or replaced.
fn load_snapshot<S: Read + Write>(
    client: &mut Client<S>,
    cache: &CatalogCache,
) -> Result<Snapshot, ClientError> {
    let result = read_snapshot(client, cache);
    if result.is_err() {
        cache.clear();
    }
    result
}

/// [`load_snapshot`] without the hardware answers, which a second connection
/// asks for ([`load_hardware`]): the first part of a load in two (decision 69).
fn load_without_hardware<S: Read + Write>(
    client: &mut Client<S>,
    cache: &CatalogCache,
) -> Result<Snapshot, ClientError> {
    let result = read_without_hardware(client, cache);
    if result.is_err() {
        cache.clear();
    }
    result
}

/// The hardware answers over `client`: the second part of a load in two. The
/// service answers all three when its sensor worker has looked at the machine,
/// so this part takes as long as that look, and every request before it in a
/// load takes a few milliseconds.
fn load_hardware<S: Read + Write>(
    client: &mut Client<S>,
    cache: &CatalogCache,
) -> Result<Hardware, ClientError> {
    let result = read_hardware(client);
    if result.is_err() {
        // The service may be gone or replaced, as for any failed load.
        cache.clear();
    }
    result
}

fn read_snapshot<S: Read + Write>(
    client: &mut Client<S>,
    cache: &CatalogCache,
) -> Result<Snapshot, ClientError> {
    Ok(read_without_hardware(client, cache)?.with_hardware(read_hardware(client)?))
}

/// The sensors, the system information and the status, in that order: the
/// list of sensors is asked for first, so that the subscription the app starts
/// with the load reaches the service while it waits for its worker and shares
/// the worker's one start (decision 42).
fn read_hardware<S: Read + Write>(client: &mut Client<S>) -> Result<Hardware, ClientError> {
    let sensors = client.sensors()?;
    let system = client.system_info()?;
    let status = client.status()?;
    Ok(Hardware { status, system, sensors })
}

fn read_without_hardware<S: Read + Write>(
    client: &mut Client<S>,
    cache: &CatalogCache,
) -> Result<Snapshot, ClientError> {
    let elevated = client.welcome().elevated;
    // The profile and the history are for administrators only; asking
    // without elevation would just be refused.
    let (profile, history) = if elevated {
        (Some(client.profile()?), client.history(HISTORY_LIMIT)?)
    } else {
        (None, Vec::new())
    };
    let version = client.welcome().version.clone();
    let catalog = match cache.get(&version) {
        Some(catalog) => catalog,
        None => {
            let mut catalog = client.catalog()?;
            catalog.take_texts(syspilot_text::catalog::english());
            let catalog = Arc::new(catalog);
            cache.keep(&version, &catalog);
            catalog
        }
    };
    let states = client.states()?;
    Ok(Snapshot {
        elevated,
        status: None,
        catalog,
        states,
        profile,
        history,
        sensors: SensorList::default(),
        hardware_loaded: false,
        system: SystemInfo::default(),
    })
}

/// A request that runs commands gets twice the time they can take, as
/// `REQUEST_TIMEOUT` is twice the longest request the app means to make: room
/// for a service loop that is busy with another command first.
const COMMAND_WAIT_FACTOR: u64 = 2;

/// Whether `request` makes the service run the commands of a custom action
/// the profile holds, so that [`command_wait`] needs the profile. The built-in
/// catalog has no command actions (`builtin_catalog` checks), so a tweak's
/// request runs none of its own.
fn names_a_stored_action(request: &Request) -> bool {
    matches!(
        request,
        Request::PutCustom(_) | Request::RemoveCustom { .. } | Request::Reapply { .. }
    )
}

/// The seconds the commands of `action` that `runs` counts can take: the
/// service ends each of them after the action's `timeout_secs`, and runs them
/// one after another before it answers.
fn command_secs(action: &Action, runs: impl FnOnce(&CommandAction) -> u64) -> u64 {
    match action {
        Action::Command(command) => u64::from(command.timeout_secs) * runs(command),
        Action::Registry(_) | Action::Service(_) | Action::Power(_) => 0,
    }
}

/// Seconds to put `action` in force: its check, then its apply.
fn applying_secs(action: &Action) -> u64 {
    command_secs(action, |command| 1 + u64::from(command.check.is_some()))
}

/// Seconds to take `action` out of force: its undo.
fn undoing_secs(action: &Action) -> u64 {
    command_secs(action, |command| u64::from(command.undo.is_some()))
}

/// How long the service gets to answer `request`, for the commands it runs,
/// or zero when it runs none (the client's own limit then stands). `stored` is
/// the profile the service holds now.
///
/// A custom action's apply, check and undo each end after its `timeout_secs`,
/// up to an hour for an action from a profile applied with the command line;
/// the app's own form gives 60 seconds. The request answers when they have
/// run. Switching an action on runs its check and apply, off or removing it
/// runs its undo, "Apply again" its check and apply, and a changed action
/// undoes the old one first. Not counted: another entry's failed command that
/// the same request retries, and a per-user command, which runs once for each
/// signed-in user.
fn command_wait(request: &Request, stored: &Profile) -> Duration {
    // Only an enabled action has been applied, so only it has an undo to run.
    let applied = |id: &str| stored.custom.iter().find(|custom| custom.id == id && custom.enabled);
    let seconds = match request {
        Request::PutCustom(custom) => {
            let undone = applied(&custom.id).map_or(0, |old| undoing_secs(&old.action));
            let applying = if custom.enabled { applying_secs(&custom.action) } else { 0 };
            undone + applying
        }
        Request::RemoveCustom { id } => applied(id).map_or(0, |old| undoing_secs(&old.action)),
        Request::Reapply { id } => applied(id).map_or(0, |old| applying_secs(&old.action)),
        _ => 0,
    };
    Duration::from_secs(seconds * COMMAND_WAIT_FACTOR)
}

/// Sends `request` over `client`. One that runs a custom action's commands
/// is given the time they can take ([`command_wait`]); that needs the profile,
/// which only an administrator can read, and a request from anyone else is
/// refused as it stands.
fn send_request<S: Read + Write>(
    client: &mut Client<S>,
    request: &Request,
) -> Result<(), ClientError> {
    let allowed = if names_a_stored_action(request) && client.welcome().elevated {
        command_wait(request, &client.profile()?)
    } else {
        Duration::ZERO
    };
    client.command_allowing(request, allowed)
}

/// The real service, reached over its pipe.
#[derive(Debug)]
pub struct ServiceBackend {
    sampler: Mutex<syspilot_proto::process::Sampler>,
    instance: Instance,
    /// Shared with the listeners, which empty it when the service goes away.
    catalog: Arc<CatalogCache>,
}

impl ServiceBackend {
    /// A backend for the service running as `instance`.
    pub fn new(instance: Instance) -> Self {
        Self { instance, catalog: Arc::default(), sampler: Mutex::default() }
    }

    /// A connection for a load. A service that can't be reached is not known
    /// to be the one whose catalog was kept, so the catalog goes.
    fn connect_forgetting_catalog(&self) -> Result<Client<PipeStream>, ClientError> {
        Client::connect(&self.instance).inspect_err(|_| self.catalog.clear())
    }
}

impl Backend for ServiceBackend {
    fn process_rules(&self) -> Result<syspilot_proto::process_policy::Report, Failure> {
        Ok(Client::connect(&self.instance)?.process_rules()?)
    }
    fn processes(&self) -> Result<Vec<syspilot_proto::process::ProcessRow>, Failure> {
        self.sampler
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .sample()
            .map_err(|error| Failure::Other(error.to_string()))
    }

    fn load(&self) -> Result<Snapshot, Failure> {
        let mut client = self.connect_forgetting_catalog()?;
        Ok(load_snapshot(&mut client, &self.catalog)?)
    }

    fn load_without_hardware(&self) -> Result<Snapshot, Failure> {
        let mut client = self.connect_forgetting_catalog()?;
        Ok(load_without_hardware(&mut client, &self.catalog)?)
    }

    fn load_hardware(&self) -> Result<Hardware, Failure> {
        let mut client = self.connect_forgetting_catalog()?;
        Ok(load_hardware(&mut client, &self.catalog)?)
    }

    fn send(&self, request: &Request) -> Result<(), Failure> {
        Ok(send_request(&mut Client::connect(&self.instance)?, request)?)
    }

    fn listen(&self) -> Result<Box<dyn Listener>, Failure> {
        let stream = Client::connect(&self.instance)?.subscribe(true)?;
        Ok(Box::new(ServiceListener {
            stream,
            instance: self.instance.clone(),
            section: None,
            catalog: Arc::clone(&self.catalog),
        }))
    }

    fn region_choices(&self) -> Result<RegionChoices, Failure> {
        Ok(crate::locale::region_choices())
    }
}

/// The service's event stream plus its shared sensor section.
struct ServiceListener<S = PipeStream> {
    stream: EventStream<S>,
    instance: Instance,
    /// Mapped on the first sample: the service creates it when sampling
    /// starts.
    section: Option<ReadOnlySection>,
    /// Emptied when the stream ends: the service stopped or broke, and the
    /// next one to answer may be another version.
    catalog: Arc<CatalogCache>,
}

impl<S> ServiceListener<S> {
    /// Copies the current sample out of the section. `None` when the
    /// section is not there (yet) or was caught mid-write every time; the
    /// next sample is a second away.
    fn read_sample(&mut self) -> Option<Change> {
        if self.section.is_none() {
            self.section = ReadOnlySection::open(&self.instance.sensor_section_name()).ok();
        }
        let reader = self.section.as_ref()?.reader().ok()?;
        let mut samples = Vec::new();
        let header = reader.read(&mut samples).ok()?;
        Some(Change::Sample { generation: header.generation, samples })
    }
}

impl<S: Read + Send> Listener for ServiceListener<S> {
    fn next_change(&mut self) -> Result<Change, Failure> {
        let change = self.next_event_change();
        if change.is_err() {
            self.catalog.clear();
        }
        change
    }
}

impl<S: Read> ServiceListener<S> {
    fn next_event_change(&mut self) -> Result<Change, Failure> {
        loop {
            match self.stream.next_event()? {
                Event::Stopping => return Err(Failure::NotRunning),
                Event::Sampled => {
                    if let Some(sample) = self.read_sample() {
                        return Ok(sample);
                    }
                }
                Event::StatesChanged
                | Event::ProfileChanged
                | Event::SensorsChanged
                | Event::StatusChanged => return Ok(Change::Data),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use syspilot_proto::PROTOCOL_VERSION;
    use syspilot_proto::action::{
        CommandCheck, CommandLine, RegData, RegistryAction, RunAs, Scope,
    };
    use syspilot_proto::client::Limit;
    use syspilot_proto::frame::{read_frame, write_frame};
    use syspilot_proto::message::{Refusal, Response, ServiceError, Welcome};
    use syspilot_proto::profile::CustomAction;

    use crate::demo::{DemoBackend, Scenario};

    /// A service in memory. It answers each request from the demo's data, as
    /// the real one would from its own, and remembers what it was asked.
    struct FakeService {
        version: String,
        snapshot: Snapshot,
        refuse_states: AtomicBool,
        refuse_sensors: AtomicBool,
        /// Sent to whoever subscribes, right after the answer to it.
        events_after_subscribe: Vec<Event>,
        /// How long the service takes to answer a change, as it does when it
        /// runs a command first.
        change_takes: Duration,
        asked: Mutex<Vec<Request>>,
    }

    impl FakeService {
        fn of_version(version: &str) -> Arc<Self> {
            Self::sending(version, Vec::new())
        }

        fn sending(version: &str, events: Vec<Event>) -> Arc<Self> {
            let snapshot = DemoBackend::new(Scenario::Healthy).load().unwrap();
            Arc::new(Self {
                version: version.to_owned(),
                snapshot,
                refuse_states: AtomicBool::new(false),
                refuse_sensors: AtomicBool::new(false),
                events_after_subscribe: events,
                change_takes: Duration::ZERO,
                asked: Mutex::new(Vec::new()),
            })
        }

        /// A service that takes `takes` to answer a change, with `edit`
        /// applied to the demo's data.
        fn taking(takes: Duration, edit: impl FnOnce(&mut Snapshot)) -> Arc<Self> {
            let mut snapshot = DemoBackend::new(Scenario::Healthy).load().unwrap();
            edit(&mut snapshot);
            Arc::new(Self {
                version: "1.0.0".to_owned(),
                snapshot,
                refuse_states: AtomicBool::new(false),
                refuse_sensors: AtomicBool::new(false),
                events_after_subscribe: Vec::new(),
                change_takes: takes,
                asked: Mutex::new(Vec::new()),
            })
        }

        fn connect(self: &Arc<Self>) -> Client<FakeTransport> {
            let transport = FakeTransport {
                service: Arc::clone(self),
                replies: VecDeque::new(),
                wait: Duration::ZERO,
                cancelled: None,
            };
            Client::handshake(transport).unwrap()
        }

        /// A client with a limit of `limit` on each request, as the real one
        /// has `REQUEST_TIMEOUT`. Its watchdog ends a wait for the answer.
        fn connect_within(self: &Arc<Self>, limit: Duration) -> Client<FakeTransport> {
            let (cancel, cancelled) = mpsc::channel();
            let transport = FakeTransport {
                service: Arc::clone(self),
                replies: VecDeque::new(),
                wait: Duration::ZERO,
                cancelled: Some(cancelled),
            };
            let limit = Limit::new(limit, move || {
                // Nobody waits any more once the call has returned.
                let _ = cancel.send(());
            });
            Client::handshake_within(transport, limit).unwrap()
        }

        fn answer(&self, request: &Request) -> Response {
            let snapshot = &self.snapshot;
            match request {
                Request::Hello { .. } => Response::Hello(Welcome {
                    protocol: PROTOCOL_VERSION,
                    version: self.version.clone(),
                    elevated: snapshot.elevated,
                }),
                Request::Profile => Response::Profile(snapshot.profile.clone().unwrap_or_default()),
                Request::History { .. } => Response::History(snapshot.history.clone()),
                Request::Catalog => Response::Catalog((*snapshot.catalog).clone().without_texts()),
                Request::States if self.refuse_states.load(Ordering::Relaxed) => {
                    let message = "(states): the fake service refuses them".to_owned();
                    Response::Refused(Refusal::new(
                        ErrorCode::Failed,
                        RefusalReason::Stated(message),
                    ))
                }
                Request::States => Response::States(snapshot.states.clone()),
                Request::Sensors if self.refuse_sensors.load(Ordering::Relaxed) => {
                    let message = "(sensors): the fake service refuses them".to_owned();
                    Response::Refused(Refusal::new(
                        ErrorCode::Failed,
                        RefusalReason::Stated(message),
                    ))
                }
                Request::Sensors => Response::Sensors(snapshot.sensors.clone()),
                Request::SystemInfo => Response::SystemInfo(snapshot.system.clone()),
                Request::Status => Response::Status(Box::new(snapshot.status.clone().unwrap())),
                Request::Subscribe { .. } => Response::Subscribed,
                request if is_change(request) => Response::Ok,
                other => {
                    let message = format!("(request): the fake service has no answer to {other:?}");
                    Response::Refused(Refusal::new(
                        ErrorCode::Invalid,
                        RefusalReason::Stated(message),
                    ))
                }
            }
        }

        fn record(&self, request: Request) {
            self.asked.lock().unwrap().push(request);
        }

        fn requests_for(&self, wanted: fn(&Request) -> bool) -> usize {
            self.asked.lock().unwrap().iter().filter(|request| wanted(request)).count()
        }

        fn catalog_requests(&self) -> usize {
            self.requests_for(|request| matches!(request, Request::Catalog))
        }
    }

    /// The requests the fake service answers with `Response::Ok` after
    /// `change_takes`.
    fn is_change(request: &Request) -> bool {
        matches!(
            request,
            Request::SetTweak { .. }
                | Request::ChangeTweaks(_)
                | Request::PutCustom(_)
                | Request::RemoveCustom { .. }
                | Request::Reapply { .. }
        )
    }

    /// The wire to a [`FakeService`]: each frame written is a request, and its
    /// answer waits to be read.
    struct FakeTransport {
        service: Arc<FakeService>,
        replies: VecDeque<u8>,
        /// How long the next read waits before it returns the answer to a
        /// change.
        wait: Duration,
        /// Where the client's watchdog cancels that wait. A transport
        /// without one just waits.
        cancelled: Option<mpsc::Receiver<()>>,
    }

    impl Read for FakeTransport {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let wait = std::mem::take(&mut self.wait);
            let cancelled = match &self.cancelled {
                Some(cancelled) => !wait.is_zero() && cancelled.recv_timeout(wait).is_ok(),
                None => {
                    std::thread::sleep(wait);
                    false
                }
            };
            if cancelled {
                return Err(std::io::Error::other(
                    "(fake transport): the client cancelled the read",
                ));
            }
            self.replies.read(buffer)
        }
    }

    impl Write for FakeTransport {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            // The client writes one whole frame at a time.
            let request: Request = read_frame(&mut &bytes[..]).map_err(std::io::Error::other)?;
            let answer = self.service.answer(&request);
            write_frame(&mut self.replies, &answer).map_err(std::io::Error::other)?;
            if is_change(&request) {
                self.wait = self.service.change_takes;
            }
            if matches!(request, Request::Subscribe { .. }) {
                for event in &self.service.events_after_subscribe {
                    write_frame(&mut self.replies, &Response::Event(*event))
                        .map_err(std::io::Error::other)?;
                }
            }
            self.service.record(request);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn load(service: &Arc<FakeService>, cache: &CatalogCache) -> Result<Snapshot, ClientError> {
        load_snapshot(&mut service.connect(), cache)
    }

    #[test]
    fn a_second_load_from_the_same_service_does_not_ask_for_the_catalog_again() {
        let service = FakeService::of_version("1.0.0");
        let cache = CatalogCache::default();
        let first = load(&service, &cache).unwrap();
        let second = load(&service, &cache).unwrap();
        let asked = service.catalog_requests();
        assert_eq!(asked, 1, "(catalog requests after two loads): expected 1 | received: {asked}");
        assert!(
            Arc::ptr_eq(&first.catalog, &second.catalog),
            "(catalog of the second load): expected the first load's copy"
        );
        assert_eq!(first, second, "(the rest of the snapshot): expected it to be read each time");
        assert!(!first.catalog.tweaks.is_empty(), "(catalog): expected the service's tweaks");
    }

    /// The service names an entry and says what it sets; the descriptions are
    /// the app's own.
    #[test]
    fn the_descriptions_the_service_does_not_send_are_filled_in() {
        let service = FakeService::of_version("1.0.0");
        let sent = service.connect().catalog().unwrap();
        assert!(
            sent.tweaks.iter().all(|tweak| tweak.summary.is_empty()),
            "(fake service): expected a catalog without descriptions, as the service sends it"
        );
        let loaded = load(&service, &CatalogCache::default()).unwrap();
        assert_eq!(*loaded.catalog, *syspilot_text::catalog::english());
    }

    #[test]
    fn a_service_of_another_version_is_asked_for_its_own_catalog() {
        let (old, new) = (FakeService::of_version("1.0.0"), FakeService::of_version("1.1.0"));
        let cache = CatalogCache::default();
        load(&old, &cache).unwrap();
        load(&new, &cache).unwrap();
        let asked = (old.catalog_requests(), new.catalog_requests());
        assert_eq!(asked, (1, 1), "(catalog requests, old and new): expected 1 and 1");
        // What is kept is the newer one's: the old service is asked again.
        load(&old, &cache).unwrap();
        assert_eq!(old.catalog_requests(), 2, "(old service after the new one): expected 2");
    }

    #[test]
    fn a_failed_load_drops_the_catalog_that_was_kept() {
        let service = FakeService::of_version("1.0.0");
        let cache = CatalogCache::default();
        let loaded = load(&service, &cache).unwrap();
        let kept = cache.get("1.0.0").map(|kept| Arc::ptr_eq(&kept, &loaded.catalog));
        assert_eq!(kept, Some(true), "(cache after a load): expected the loaded catalog kept");

        service.refuse_states.store(true, Ordering::Relaxed);
        let failure = load(&service, &cache).unwrap_err();
        assert!(
            matches!(&failure, ClientError::Refused(error) if error.code == ErrorCode::Failed),
            "(failed load): expected the service's refusal | received: {failure:?}"
        );
        assert!(cache.get("1.0.0").is_none(), "(cache after a failed load): expected it empty");

        service.refuse_states.store(false, Ordering::Relaxed);
        load(&service, &cache).unwrap();
        assert_eq!(
            service.catalog_requests(),
            2,
            "(catalog requests after the failure): expected 2"
        );
    }

    #[test]
    fn the_part_without_hardware_never_asks_for_what_waits_for_the_worker() {
        let service = FakeService::of_version("1.0.0");
        let cache = CatalogCache::default();
        let part = load_without_hardware(&mut service.connect(), &cache).unwrap();
        let waiting = service.requests_for(|request| {
            matches!(request, Request::Sensors | Request::SystemInfo | Request::Status)
        });
        assert_eq!(
            waiting, 0,
            "(requests of the part without hardware): expected no sensors, system information or status request"
        );
        assert!(
            !part.hardware_loaded && part.status.is_none() && part.sensors.sensors.is_empty(),
            "(part without hardware): expected the hardware answers marked as on their way and empty"
        );
        // The rest is what the whole load reads: only the hardware answers differ.
        let whole = load(&service, &cache).unwrap();
        let hardware = whole.hardware().unwrap();
        assert_eq!(
            part.with_hardware(hardware),
            whole,
            "(part without hardware, then the hardware answers): expected the whole load's snapshot"
        );
    }

    #[test]
    fn the_part_with_the_hardware_asks_for_sensors_then_system_then_status_and_nothing_else() {
        let service = FakeService::of_version("1.0.0");
        let hardware = load_hardware(&mut service.connect(), &CatalogCache::default()).unwrap();
        assert_eq!(
            Some(hardware),
            service.snapshot.hardware(),
            "(hardware from the part): expected the service's"
        );
        let asked = service.asked.lock().unwrap().clone();
        let asked: Vec<_> =
            asked.iter().filter(|request| !matches!(request, Request::Hello { .. })).collect();
        assert!(
            matches!(asked.as_slice(), [Request::Sensors, Request::SystemInfo, Request::Status]),
            "(requests of the hardware part): expected sensors, system information, status | received: {asked:?}"
        );
    }

    #[test]
    fn a_failed_hardware_part_drops_the_catalog_that_was_kept_as_a_failed_load_does() {
        let service = FakeService::of_version("1.0.0");
        let cache = CatalogCache::default();
        load(&service, &cache).unwrap();
        assert_eq!(
            cache.get("1.0.0").as_deref(),
            Some(&*service.snapshot.catalog),
            "(cache after a load): expected the service's catalog kept"
        );

        service.refuse_sensors.store(true, Ordering::Relaxed);
        let failure = load_hardware(&mut service.connect(), &cache).unwrap_err();
        assert!(
            matches!(&failure, ClientError::Refused(error) if error.code == ErrorCode::Failed),
            "(refused list): expected the service's refusal | received: {failure:?}"
        );
        assert!(cache.get("1.0.0").is_none(), "(cache after a refused list): expected it empty");
    }

    #[test]
    fn a_failed_part_without_hardware_drops_the_catalog_that_was_kept() {
        let service = FakeService::of_version("1.0.0");
        let cache = CatalogCache::default();
        load(&service, &cache).unwrap();
        service.refuse_states.store(true, Ordering::Relaxed);
        let failure = load_without_hardware(&mut service.connect(), &cache).unwrap_err();
        assert!(
            matches!(&failure, ClientError::Refused(error) if error.code == ErrorCode::Failed),
            "(refused states): expected the service's refusal | received: {failure:?}"
        );
        assert!(cache.get("1.0.0").is_none(), "(cache after a failed part): expected it empty");
    }

    #[test]
    fn a_missing_service_fails_both_parts_of_a_load_the_same_way() {
        let instance = Instance::named("SysPilot-Test.ui-absent-parts").unwrap();
        let backend = ServiceBackend::new(instance);
        backend.catalog.keep("1.0.0", &Arc::new(Catalog::default()));
        assert_eq!(backend.load_without_hardware(), Err(Failure::NotRunning));
        assert!(
            backend.catalog.get("1.0.0").is_none(),
            "(cache after the service was not found): expected it empty"
        );
        assert_eq!(backend.load_hardware(), Err(Failure::NotRunning));
    }

    #[test]
    fn a_missing_service_drops_the_catalog_that_was_kept() {
        let instance = Instance::named("SysPilot-Test.ui-absent-cache").unwrap();
        let backend = ServiceBackend::new(instance);
        backend.catalog.keep("1.0.0", &Arc::new(Catalog::default()));
        assert_eq!(backend.load(), Err(Failure::NotRunning));
        assert!(
            backend.catalog.get("1.0.0").is_none(),
            "(cache after the service was not found): expected it empty"
        );
    }

    /// A listener on a fake service that sends `events`, with the catalog of
    /// a service of version 1.0.0 kept in `cache`.
    fn listener_after(
        events: Vec<Event>,
        cache: &Arc<CatalogCache>,
    ) -> ServiceListener<FakeTransport> {
        let service = FakeService::sending("1.0.0", events);
        cache.keep("1.0.0", &Arc::new(Catalog::default()));
        let stream = service.connect().subscribe(false).unwrap();
        let instance = Instance::named("SysPilot-Test.ui-fake-listener").unwrap();
        ServiceListener { stream, instance, section: None, catalog: Arc::clone(cache) }
    }

    #[test]
    fn a_listener_that_ends_drops_the_catalog_and_one_that_reports_data_keeps_it() {
        let cache = Arc::default();
        let mut listener = listener_after(vec![Event::StatesChanged], &cache);
        assert_eq!(listener.next_change(), Ok(Change::Data));
        let kept = cache.get("1.0.0").map(|catalog| *catalog == Catalog::default());
        assert_eq!(kept, Some(true), "(cache after a change): expected the catalog kept");
        // The stream has nothing more: the service closed it.
        assert_eq!(
            listener.next_change(),
            Err(Failure::Connection(ConnectionProblem::Closed)),
            "(closed stream): expected the closed-connection failure"
        );
        assert!(cache.get("1.0.0").is_none(), "(cache after the stream closed): expected empty");

        let cache = Arc::default();
        let mut stopping = listener_after(vec![Event::Stopping], &cache);
        assert_eq!(stopping.next_change(), Err(Failure::NotRunning));
        assert!(cache.get("1.0.0").is_none(), "(cache after Stopping): expected it empty");
    }

    #[test]
    fn a_missing_pipe_is_reported_as_the_service_not_running() {
        assert_eq!(Failure::from(ClientError::NotRunning), Failure::NotRunning);
        let instance = Instance::named("SysPilot-Test.ui-absent").unwrap();
        assert_eq!(ServiceBackend::new(instance).load(), Err(Failure::NotRunning));
    }

    #[test]
    fn a_refusal_keeps_its_reason_for_the_app_to_word() {
        let refused = Refusal::new(ErrorCode::AccessDenied, RefusalReason::NeedsAdmin);
        assert_eq!(
            Failure::from(ClientError::Refused(refused)),
            Failure::Refused(RefusalReason::NeedsAdmin),
            "(refusal): expected its reason kept"
        );
        // A connection refused before the handshake: one too many, worded
        // by the app, or a bug, in the service's words.
        let busy = ServiceError { code: ErrorCode::Failed, message: "Too many.".into() };
        assert_eq!(
            Failure::from(ClientError::Service(busy)),
            Failure::Connection(ConnectionProblem::TooMany),
            "(connection refused for too many): expected the problem, not the service's English"
        );
        let early = ServiceError { code: ErrorCode::Invalid, message: "(connection): x".into() };
        assert_eq!(
            Failure::from(ClientError::Service(early)),
            Failure::Refused(RefusalReason::Stated("(connection): x".into())),
            "(connection refused for a bug): expected the service's words"
        );
    }

    #[test]
    fn a_broken_connection_is_told_as_what_happened() {
        let failure = |error: ClientError| Failure::from(error);
        let connection = |problem| Failure::Connection(problem);
        let mismatch = ClientError::ProtocolMismatch { message: "3 and 2".into() };
        assert_eq!(failure(mismatch), connection(ConnectionProblem::Mismatch));
        assert_eq!(
            failure(ClientError::UnexpectedResponse { expected: "Hello" }),
            connection(ConnectionProblem::NotUnderstood)
        );
        assert_eq!(
            failure(ClientError::Frame(FrameError::Closed)),
            connection(ConnectionProblem::Closed)
        );
        assert_eq!(
            failure(ClientError::Frame(FrameError::Oversized { len: 9 })),
            connection(ConnectionProblem::Broken)
        );
        // A whole frame that does not decode is an answer the app can't read.
        // One payload byte that starts a variant index and never ends it.
        let frame: &[u8] = &[1, 0, 0, 0, 0xFF];
        let undecodable =
            syspilot_proto::frame::read_frame::<_, Event>(&mut &frame[..]).unwrap_err();
        assert!(
            matches!(undecodable, FrameError::Malformed(_)),
            "(test frame): expected FrameError::Malformed | received: {undecodable:?}"
        );
        assert_eq!(
            failure(ClientError::Frame(undecodable)),
            connection(ConnectionProblem::NotUnderstood)
        );
        assert_eq!(failure(ClientError::UntrustedServer), connection(ConnectionProblem::Untrusted));
        // A service that kept the connection and said nothing is a failure
        // to reach it, not "not running": the app shows it, and tries again.
        assert_eq!(
            failure(ClientError::TimedOut { after: std::time::Duration::from_secs(120) }),
            connection(ConnectionProblem::TimedOut)
        );
        // A Windows error keeps its code, for Windows' own words.
        let busy = std::io::Error::from_raw_os_error(231);
        assert!(
            matches!(
                failure(ClientError::Io(busy)),
                Failure::Connection(ConnectionProblem::CantConnect(SystemError { code: 231, .. }))
            ),
            "(pipe busy): expected the Windows code kept"
        );
    }

    /// The limit of a client in the tests that wait: what `REQUEST_TIMEOUT`
    /// is for the real one.
    const LIMIT: Duration = Duration::from_millis(200);

    /// How long a fake service takes over a change: more than [`LIMIT`], and
    /// less than the two seconds that a command with a timeout of one second
    /// is given.
    const CHANGE_TAKES: Duration = Duration::from_millis(700);

    fn line(program: &str) -> CommandLine {
        CommandLine { program: format!(r"C:\{program}.exe"), args: Vec::new() }
    }

    /// A command action whose commands each end after `timeout_secs`.
    fn command(timeout_secs: u32, check: bool, undo: bool) -> Action {
        Action::Command(CommandAction {
            apply: line("apply"),
            run_as: RunAs::System,
            timeout_secs,
            check: check.then(|| CommandCheck { command: line("check"), expect_exit: 0 }),
            undo: undo.then(|| line("undo")),
        })
    }

    fn registry_action() -> Action {
        Action::Registry(RegistryAction {
            scope: Scope::Machine,
            key: r"SOFTWARE\SysPilot-Test\Backend".to_owned(),
            name: "Value".to_owned(),
            data: RegData::Dword(1),
        })
    }

    fn custom(id: &str, enabled: bool, action: Action) -> CustomAction {
        CustomAction {
            id: id.to_owned(),
            title: "Scratch".to_owned(),
            enabled,
            action,
            triggers: Vec::new(),
        }
    }

    fn holding(custom: &[CustomAction]) -> Profile {
        Profile { custom: custom.to_vec(), ..Profile::default() }
    }

    fn seconds(request: &Request, stored: &[CustomAction]) -> u64 {
        command_wait(request, &holding(stored)).as_secs()
    }

    /// Asserts the seconds a request is allowed beyond the client's limit.
    #[track_caller]
    fn assert_seconds(request: &Request, stored: &[CustomAction], expected: u64, case: &str) {
        let received = seconds(request, stored);
        assert_eq!(
            received, expected,
            "(seconds allowed, {case}): expected {expected} | received: {received}"
        );
    }

    #[test]
    fn a_request_that_runs_no_command_is_given_no_extra_time() {
        let stored = [custom("custom.kept", true, command(600, true, true))];
        let requests = [
            Request::PutCustom(custom("custom.new", true, registry_action())),
            // New and off: there is nothing to apply, and nothing to undo.
            Request::PutCustom(custom("custom.new", false, command(600, true, true))),
            Request::RemoveCustom { id: "custom.none".to_owned() },
            Request::Reapply { id: "other.tweak".to_owned() },
            Request::SetTweak { id: "other.tweak".to_owned(), enabled: true },
            Request::ClearHistory,
        ];
        for request in requests {
            let received = seconds(&request, &stored);
            assert_eq!(
                received, 0,
                "(seconds allowed for {request:?}): expected 0 | received: {received}"
            );
        }
    }

    #[test]
    fn switching_a_command_on_allows_twice_the_time_of_its_check_and_apply() {
        let on = |action| Request::PutCustom(custom("custom.new", true, action));
        // Apply alone: 600 s, twice over.
        assert_seconds(&on(command(600, false, false)), &[], 1_200, "switched on, apply only");
        // Check and apply: 1200 s, twice over. An undo doesn't run.
        assert_seconds(&on(command(600, true, true)), &[], 2_400, "switched on, check and apply");
    }

    #[test]
    fn switching_a_command_off_or_removing_it_allows_twice_the_time_of_its_undo() {
        let stored = [custom("custom.kept", true, command(600, true, true))];
        let off = Request::PutCustom(custom("custom.kept", false, command(600, true, true)));
        assert_seconds(&off, &stored, 1_200, "switched off");
        let remove = Request::RemoveCustom { id: "custom.kept".to_owned() };
        assert_seconds(&remove, &stored, 1_200, "removed");
        let without_undo = [custom("custom.kept", true, command(600, true, false))];
        assert_seconds(&remove, &without_undo, 0, "removed, with no undo");
    }

    #[test]
    fn a_changed_command_undoes_the_old_one_before_it_applies_the_new_one() {
        let stored = [custom("custom.kept", true, command(300, false, true))];
        let changed = Request::PutCustom(custom("custom.kept", true, command(100, true, false)));
        // 300 s of undo at the old timeout, then 200 s of check and apply at
        // the new one, twice over.
        assert_seconds(&changed, &stored, 1_000, "changed while on");
    }

    #[test]
    fn an_action_that_is_off_has_no_undo_to_run() {
        let stored = [custom("custom.kept", false, command(600, true, true))];
        let on = Request::PutCustom(custom("custom.kept", true, command(100, false, false)));
        assert_seconds(&on, &stored, 200, "switched on");
        let again = Request::Reapply { id: "custom.kept".to_owned() };
        assert_seconds(&again, &stored, 0, "applied again, off");
        let remove = Request::RemoveCustom { id: "custom.kept".to_owned() };
        assert_seconds(&remove, &stored, 0, "removed, off");
    }

    #[test]
    fn applying_a_stored_command_again_allows_twice_the_time_of_its_check_and_apply() {
        let stored = [custom("custom.kept", true, command(600, true, true))];
        let again = Request::Reapply { id: "custom.kept".to_owned() };
        assert_seconds(&again, &stored, 2_400, "applied again");
    }

    #[test]
    fn only_the_requests_that_name_a_stored_action_ask_for_the_profile() {
        let stored = [custom("custom.kept", true, command(600, true, true))];
        let naming = [
            Request::PutCustom(custom("custom.kept", false, command(600, true, true))),
            Request::RemoveCustom { id: "custom.kept".to_owned() },
            Request::Reapply { id: "custom.kept".to_owned() },
        ];
        for request in naming {
            assert!(names_a_stored_action(&request), "(request that runs commands): {request:?}");
            assert!(
                seconds(&request, &stored) > 0,
                "(seconds allowed for {request:?}): expected more than 0"
            );
        }
        let others = [
            Request::SetTweak { id: "custom.kept".to_owned(), enabled: false },
            Request::ClearHistory,
            Request::ApplyPower,
            Request::ApplyRegion,
        ];
        for request in others {
            assert!(
                !names_a_stored_action(&request),
                "(request that reads no profile): {request:?}"
            );
            assert_eq!(
                seconds(&request, &stored),
                0,
                "(seconds allowed for {request:?}): expected 0"
            );
        }
    }

    #[test]
    fn a_change_that_runs_a_long_command_is_not_cut_off_at_the_limit() {
        // The command may run for a second, so the service gets two to answer
        // (twice its time): more than it takes here, and more than the limit.
        let service = FakeService::taking(CHANGE_TAKES, |_| {});
        let request = Request::PutCustom(custom("custom.slow", true, command(1, false, false)));
        let sent = send_request(&mut service.connect_within(LIMIT), &request);
        assert!(
            sent.is_ok(),
            "(PutCustom of a command of 1 s, answered after {CHANGE_TAKES:?} on a {LIMIT:?} limit): expected Ok | received: {sent:?}"
        );
    }

    #[test]
    fn removing_a_stored_command_waits_for_its_undo() {
        let stored = [custom("custom.slow", true, command(1, false, true))];
        let service =
            FakeService::taking(CHANGE_TAKES, |snapshot| snapshot.profile = Some(holding(&stored)));
        let request = Request::RemoveCustom { id: "custom.slow".to_owned() };
        let sent = send_request(&mut service.connect_within(LIMIT), &request);
        assert!(
            sent.is_ok(),
            "(RemoveCustom of a command with an undo of 1 s, answered after {CHANGE_TAKES:?} on a {LIMIT:?} limit): expected Ok | received: {sent:?}"
        );
        assert_eq!(
            service.requests_for(|request| matches!(request, Request::Profile)),
            1,
            "(profile reads before the request): expected 1"
        );
    }

    #[test]
    fn a_change_that_runs_no_command_keeps_the_limit_and_reads_no_profile() {
        let service = FakeService::taking(CHANGE_TAKES, |_| {});
        let request = Request::SetTweak { id: "other.tweak".to_owned(), enabled: true };
        let sent = send_request(&mut service.connect_within(LIMIT), &request);
        assert!(
            matches!(sent, Err(ClientError::TimedOut { after }) if after == LIMIT),
            "(SetTweak answered after {CHANGE_TAKES:?} on a {LIMIT:?} limit): expected TimedOut after {LIMIT:?} | received: {sent:?}"
        );
        assert_eq!(
            service.requests_for(|request| matches!(request, Request::Profile)),
            0,
            "(profile reads before a request that runs no command): expected 0"
        );
    }

    #[test]
    fn a_request_from_a_client_that_can_change_nothing_is_sent_without_reading_the_profile() {
        let service = FakeService::taking(Duration::ZERO, |snapshot| snapshot.elevated = false);
        let request = Request::PutCustom(custom("custom.slow", true, command(1, false, false)));
        send_request(&mut service.connect_within(LIMIT), &request).unwrap();
        assert_eq!(
            service.requests_for(|request| matches!(request, Request::Profile)),
            0,
            "(profile reads for an app that isn't elevated): expected 0"
        );
        assert_eq!(
            service.requests_for(|request| matches!(request, Request::PutCustom(_))),
            1,
            "(PutCustom requests the service received): expected 1"
        );
    }
}
