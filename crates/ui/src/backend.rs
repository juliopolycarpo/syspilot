//! Where the app's data comes from.
//!
//! The views never talk to the pipe. They see a [`Backend`], which is the
//! service in normal use and a scripted fixture in demo mode and in tests.

use std::fmt;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex, PoisonError};

use syspilot_proto::catalog::Catalog;
use syspilot_proto::frame::FrameError;
use syspilot_proto::message::{Event, Request};
use syspilot_proto::region::RegionChoices;
use syspilot_proto::sensor::Sample;
use syspilot_proto::win::{PipeStream, ReadOnlySection};
use syspilot_proto::{Client, ClientError, EventStream, Instance};

use crate::model::Snapshot;

/// Enforcement events shown in the history page.
const HISTORY_LIMIT: u32 = 200;

/// Why the backend could not answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// The service is not installed or not started.
    NotRunning,
    /// Anything else, as a sentence for the user.
    Other(String),
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotRunning => f.write_str("The SysPilot service isn't running."),
            Self::Other(message) => f.write_str(message),
        }
    }
}

/// `ClientError` is written for logs and tests ("(frame): expected …",
/// "protocol mismatch: …"); the user gets a sentence about what happened to
/// the connection. The service's own messages are passed on as it wrote them.
impl From<ClientError> for Failure {
    fn from(error: ClientError) -> Self {
        let sentence = match error {
            ClientError::NotRunning => return Self::NotRunning,
            ClientError::Service(error) => error.message,
            ClientError::ProtocolMismatch { message } => message,
            ClientError::UntrustedServer => {
                "Something other than the SysPilot service is answering where the service should, so SysPilot stopped talking to it."
                    .to_owned()
            }
            // A frame that does not decode arrived whole: the service answered,
            // in a shape this app doesn't know, not over a broken connection.
            ClientError::UnexpectedResponse { .. } | ClientError::Frame(FrameError::Malformed(_)) => {
                "The service answered with something the app doesn't understand.".to_owned()
            }
            ClientError::Frame(FrameError::Closed) => "The service closed the connection.".to_owned(),
            ClientError::Frame(_) => "The connection to the service broke.".to_owned(),
            // The service kept the connection and said nothing, or had no
            // connection free. The app shows it like any other failure to
            // reach the service and tries again after a pause.
            ClientError::TimedOut { .. } => "The service didn't answer in time.".to_owned(),
            // Windows' own text already ends in "… . (os error 231)", so it
            // stands after the sentence rather than inside parentheses.
            ClientError::Io(error) => format!("SysPilot can't connect to its service. Windows says: {error}"),
        };
        Self::Other(sentence)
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
    /// Reads everything the views show.
    fn load(&self) -> Result<Snapshot, Failure>;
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

fn read_snapshot<S: Read + Write>(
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
            let catalog = Arc::new(client.catalog()?);
            cache.keep(&version, &catalog);
            catalog
        }
    };
    let states = client.states()?;
    // The sensors come before the status: listing them is what makes
    // the service look at the hardware, and the status reports what
    // that look found.
    let (sensors, system) = (client.sensors()?, client.system_info()?);
    let status = Some(client.status()?);
    Ok(Snapshot { elevated, status, catalog, states, profile, history, sensors, system })
}

/// The real service, reached over its pipe.
#[derive(Debug)]
pub struct ServiceBackend {
    instance: Instance,
    /// Shared with the listeners, which empty it when the service goes away.
    catalog: Arc<CatalogCache>,
}

impl ServiceBackend {
    /// A backend for the service running as `instance`.
    pub fn new(instance: Instance) -> Self {
        Self { instance, catalog: Arc::default() }
    }
}

impl Backend for ServiceBackend {
    fn load(&self) -> Result<Snapshot, Failure> {
        let mut client = Client::connect(&self.instance).inspect_err(|_| {
            // A service that can't be reached is not known to be the one
            // whose catalog was kept.
            self.catalog.clear();
        })?;
        Ok(load_snapshot(&mut client, &self.catalog)?)
    }

    fn send(&self, request: &Request) -> Result<(), Failure> {
        Ok(Client::connect(&self.instance)?.command(request)?)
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
    use syspilot_proto::PROTOCOL_VERSION;
    use syspilot_proto::frame::{read_frame, write_frame};
    use syspilot_proto::message::{ErrorCode, Response, ServiceError, Welcome};

    use crate::demo::{DemoBackend, Scenario};

    /// A service in memory. It answers each request from the demo's data, as
    /// the real one would from its own, and remembers what it was asked.
    struct FakeService {
        version: String,
        snapshot: Snapshot,
        refuse_states: AtomicBool,
        /// Sent to whoever subscribes, right after the answer to it.
        events_after_subscribe: Vec<Event>,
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
                events_after_subscribe: events,
                asked: Mutex::new(Vec::new()),
            })
        }

        fn connect(self: &Arc<Self>) -> Client<FakeTransport> {
            let transport = FakeTransport { service: Arc::clone(self), replies: VecDeque::new() };
            Client::handshake(transport).unwrap()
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
                Request::Catalog => Response::Catalog((*snapshot.catalog).clone()),
                Request::States if self.refuse_states.load(Ordering::Relaxed) => {
                    let message = "(states): the fake service refuses them".to_owned();
                    Response::Error(ServiceError { code: ErrorCode::Failed, message })
                }
                Request::States => Response::States(snapshot.states.clone()),
                Request::Sensors => Response::Sensors(snapshot.sensors.clone()),
                Request::SystemInfo => Response::SystemInfo(snapshot.system.clone()),
                Request::Status => Response::Status(Box::new(snapshot.status.clone().unwrap())),
                Request::Subscribe { .. } => Response::Subscribed,
                other => {
                    let message = format!("(request): the fake service has no answer to {other:?}");
                    Response::Error(ServiceError { code: ErrorCode::Invalid, message })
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

    /// The wire to a [`FakeService`]: each frame written is a request, and its
    /// answer waits to be read.
    struct FakeTransport {
        service: Arc<FakeService>,
        replies: VecDeque<u8>,
    }

    impl Read for FakeTransport {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            self.replies.read(buffer)
        }
    }

    impl Write for FakeTransport {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            // The client writes one whole frame at a time.
            let request: Request = read_frame(&mut &bytes[..]).map_err(std::io::Error::other)?;
            let answer = self.service.answer(&request);
            write_frame(&mut self.replies, &answer).map_err(std::io::Error::other)?;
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
            matches!(&failure, ClientError::Service(error) if error.code == ErrorCode::Failed),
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
            Err(Failure::Other("The service closed the connection.".to_owned())),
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
    fn other_failures_keep_the_service_message() {
        let refused = ServiceError { code: ErrorCode::AccessDenied, message: "not allowed".into() };
        let failure = Failure::from(ClientError::Service(refused));
        assert_eq!(failure, Failure::Other("not allowed".into()));
        assert_eq!(failure.to_string(), "not allowed");
    }

    /// The text of a failure that is not the service's own message must be a
    /// sentence for the user: none of the `(field): expected … | received: …`
    /// or lowercase fragments that `ClientError` prints for logs.
    #[test]
    fn a_broken_connection_is_told_in_sentences() {
        let failure = |error: ClientError| Failure::from(error).to_string();
        let mismatch = ClientError::ProtocolMismatch {
            message: "The service speaks protocol version 3 and the app version 2. Update both to the same release.".into(),
        };
        assert_eq!(
            failure(mismatch),
            "The service speaks protocol version 3 and the app version 2. Update both to the same release."
        );
        assert_eq!(
            failure(ClientError::UnexpectedResponse { expected: "Hello" }),
            "The service answered with something the app doesn't understand."
        );
        assert_eq!(
            failure(ClientError::Frame(FrameError::Closed)),
            "The service closed the connection."
        );
        assert_eq!(
            failure(ClientError::Frame(FrameError::Oversized { len: 9 })),
            "The connection to the service broke."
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
            "The service answered with something the app doesn't understand."
        );
        assert_eq!(
            failure(ClientError::UntrustedServer),
            "Something other than the SysPilot service is answering where the service should, so SysPilot stopped talking to it."
        );
        // A service that kept the connection and said nothing is a failure
        // to reach it, not "not running": the app shows it, and tries again.
        assert_eq!(
            Failure::from(ClientError::TimedOut { after: std::time::Duration::from_secs(120) }),
            Failure::Other("The service didn't answer in time.".to_owned())
        );
        // A real Windows error, which carries its own period and "(os error N)".
        let busy = std::io::Error::from_raw_os_error(231);
        let expected = format!("SysPilot can't connect to its service. Windows says: {busy}");
        assert_eq!(failure(ClientError::Io(busy)), expected);
        assert!(
            !expected.contains(")).") && !expected.contains(".)"),
            "(Windows error text): expected no nested parentheses | received: {expected:?}"
        );
        for error in [
            ClientError::UntrustedServer,
            ClientError::UnexpectedResponse { expected: "Hello" },
            ClientError::Frame(FrameError::Closed),
            ClientError::TimedOut { after: std::time::Duration::from_secs(3) },
            ClientError::Io(std::io::Error::other("x")),
        ] {
            let text = Failure::from(error).to_string();
            assert!(
                !text.contains("expected") && !text.contains('|') && !text.starts_with('('),
                "(failure text): expected a sentence | received: {text:?}"
            );
        }
    }
}
