//! Pipe client used by the UI, the CLI and the integration tests.

use std::fmt;
use std::io::{self, Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::frame::{FrameError, read_frame, write_frame};
use crate::message::{ErrorCode, Event, Refusal, Request, Response, ServiceError, Welcome};
use crate::product::{Instance, PROTOCOL_VERSION};
use crate::win::{PipeStream, is_owned_by_system_or_administrators};

/// Milliseconds to wait for a free pipe instance when the service is busy.
const CONNECT_TIMEOUT_MS: u32 = 3000;

/// How long the service gets to answer a request.
///
/// A request is answered by the service's event loop, which does one thing at
/// a time. The slowest answers the app asks for come after a look at the
/// machine (up to 20 s, the worker's probe timeout) or after a custom command
/// the request applies (the app gives each 60 s). Twice the longer of them
/// leaves room for a loop that is busy with another command first, and still
/// tells a service that has stopped answering within two minutes, where
/// before it waited for ever. A command a profile gives a longer timeout
/// (up to an hour) outlasts it, so a caller that sends a request which runs
/// one asks for the time with [`Client::request_allowing`], or lifts the
/// limit with [`Client::without_limit`]: the request would fail with
/// [`ClientError::TimedOut`] while the service goes on with it.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

/// How long the service gets to answer the handshake. The connection's own
/// thread answers `Hello`, without the event loop, and the service itself
/// gives a client 5 s to send one, so twice that is room enough.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// How soon the watchdog cancels again a call that is still blocked. A
/// cancel that lands before the call's thread has entered its read or write,
/// or between the two, is lost, so it is repeated until the call returns.
const CANCEL_RETRY: Duration = Duration::from_millis(50);

/// Why talking to the service failed.
#[derive(Debug)]
pub enum ClientError {
    /// The pipe does not exist: the service is not running.
    NotRunning,
    /// The pipe exists but was not created by LocalSystem or an
    /// administrator. Something else is impersonating the service.
    UntrustedServer,
    /// The service speaks another protocol version.
    ProtocolMismatch {
        /// What the service said about it.
        message: String,
    },
    /// The service refused the connection, before or at the handshake.
    Service(ServiceError),
    /// The service refused the request.
    Refused(Refusal),
    /// The service sent a response that does not fit the request.
    UnexpectedResponse {
        /// What the client was waiting for.
        expected: &'static str,
    },
    /// The connection broke.
    Frame(FrameError),
    /// The service didn't answer in time: it kept the connection and sent
    /// nothing, or no pipe instance came free to connect to. A client that
    /// timed out can't be used for another request; its answer may still
    /// arrive.
    TimedOut {
        /// How long the client waited.
        after: Duration,
    },
    /// Connecting failed for another reason.
    Io(io::Error),
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotRunning => f.write_str("the service isn't running"),
            Self::UntrustedServer => {
                f.write_str("the pipe isn't owned by the system, so SysPilot won't talk to it")
            }
            Self::ProtocolMismatch { message } => write!(f, "protocol mismatch: {message}"),
            Self::Service(error) => write!(f, "{}", error.message),
            Self::Refused(refusal) => refusal.fmt(f),
            Self::UnexpectedResponse { expected } => {
                write!(f, "(response): expected {expected} | received: another response type")
            }
            Self::Frame(error) => error.fmt(f),
            Self::TimedOut { after } => {
                write!(f, "(service answer): expected one within {after:?} | received: nothing")
            }
            Self::Io(error) => write!(f, "can't connect to the service: {error}"),
        }
    }
}

impl std::error::Error for ClientError {}

impl From<FrameError> for ClientError {
    fn from(error: FrameError) -> Self {
        Self::Frame(error)
    }
}

/// How a client ends a call that the service doesn't answer: how long a
/// call may take, and how to make the read or write it is blocked in fail.
///
/// A pipe read has no timeout of its own, so a watchdog thread runs beside
/// each call and cancels the blocked I/O once the time is up.
#[derive(Clone)]
pub struct Limit {
    timeout: Duration,
    interrupt: Arc<dyn Fn() + Send + Sync>,
}

impl Limit {
    /// A limit of `timeout` per call. `interrupt` makes the read or write
    /// that the call is blocked in fail, and does nothing when none is
    /// blocked; the watchdog calls it again until the call has returned.
    pub fn new(timeout: Duration, interrupt: impl Fn() + Send + Sync + 'static) -> Self {
        Self { timeout, interrupt: Arc::new(interrupt) }
    }

    /// A limit of `timeout` per call on `stream`, ended by cancelling its I/O.
    pub fn on_pipe(stream: &PipeStream, timeout: Duration) -> Self {
        let canceller = stream.canceller();
        Self::new(timeout, move || canceller.cancel())
    }
}

impl fmt::Debug for Limit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Limit").field("timeout", &self.timeout).finish_non_exhaustive()
    }
}

/// A thread that ends a call which outlasts its [`Limit`]. Dropping it ends
/// the thread.
struct Watchdog {
    /// Dropped to tell the thread the call is over.
    release: Option<mpsc::Sender<()>>,
    expired: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Watchdog {
    /// Starts the clock for a call that may take `timeout`.
    fn start(limit: &Limit, timeout: Duration) -> io::Result<Self> {
        let (release, released) = mpsc::channel::<()>();
        let expired = Arc::new(AtomicBool::new(false));
        let (interrupt, flag) = (Arc::clone(&limit.interrupt), Arc::clone(&expired));
        let thread =
            std::thread::Builder::new().name("client-watchdog".into()).spawn(move || {
                // Nothing is ever sent: the call is over when the sender is gone.
                if released.recv_timeout(timeout) != Err(RecvTimeoutError::Timeout) {
                    return;
                }
                flag.store(true, Ordering::Release);
                loop {
                    interrupt();
                    if released.recv_timeout(CANCEL_RETRY) != Err(RecvTimeoutError::Timeout) {
                        return;
                    }
                }
            })?;
        Ok(Self { release: Some(release), expired, thread: Some(thread) })
    }

    /// Ends the watchdog, and tells whether it had to cancel the call.
    fn finish(self) -> bool {
        let expired = Arc::clone(&self.expired);
        drop(self);
        expired.load(Ordering::Acquire)
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        drop(self.release.take());
        if let Some(thread) = self.thread.take() {
            // The thread only waits and cancels; a panic in `interrupt` has
            // nothing more to tell.
            let _ = thread.join();
        }
    }
}

/// Runs `call` on `stream` within `limit`'s `timeout` (without a limit, as
/// long as it takes). A call that had to be cancelled and then failed on the
/// connection reports [`ClientError::TimedOut`]. One that finished anyway
/// keeps its result: the answer came, only just late.
fn within<S, T>(
    stream: &mut S,
    limit: Option<(&Limit, Duration)>,
    call: impl FnOnce(&mut S) -> Result<T, ClientError>,
) -> Result<T, ClientError> {
    let Some((limit, timeout)) = limit else { return call(stream) };
    let watchdog = Watchdog::start(limit, timeout).map_err(ClientError::Io)?;
    let result = call(stream);
    let cancelled = watchdog.finish();
    match result {
        // The connection failed after the watchdog cancelled it, so the
        // cancel is what failed it. Any other error is the service's own.
        Err(ClientError::Frame(_) | ClientError::Io(_)) if cancelled => {
            Err(ClientError::TimedOut { after: timeout })
        }
        other => other,
    }
}

/// What a pipe connect that failed with `error` means for the caller: no pipe
/// is no service, and a pipe that stayed busy for the whole wait is a service
/// that didn't answer in time.
fn connect_failure(error: io::Error) -> ClientError {
    match error.kind() {
        io::ErrorKind::NotFound => ClientError::NotRunning,
        io::ErrorKind::TimedOut => {
            ClientError::TimedOut { after: Duration::from_millis(u64::from(CONNECT_TIMEOUT_MS)) }
        }
        _ => ClientError::Io(error),
    }
}

/// A request/response connection to the service.
///
/// Generic over the transport so the protocol logic is testable without a
/// pipe; real clients use [`Client::connect`].
#[derive(Debug)]
pub struct Client<S = PipeStream> {
    stream: S,
    welcome: Welcome,
    /// How long a request may take; `None` for as long as it takes.
    limit: Option<Limit>,
    /// A request ran out of time: its answer may still arrive, and would be
    /// taken for the next one's.
    timed_out: Option<Duration>,
}

impl Client<PipeStream> {
    /// Connects to the service of `instance` and performs the handshake.
    ///
    /// A request is answered within [`REQUEST_TIMEOUT`] or fails with
    /// [`ClientError::TimedOut`]; see [`Client::without_limit`].
    pub fn connect(instance: &Instance) -> Result<Self, ClientError> {
        let stream = PipeStream::connect(&instance.pipe_name(), CONNECT_TIMEOUT_MS)
            .map_err(connect_failure)?;
        // Requests can carry commands that will run as SYSTEM, and responses
        // drive what an elevated UI shows: only talk to the real service.
        if !is_owned_by_system_or_administrators(&stream).map_err(ClientError::Io)? {
            return Err(ClientError::UntrustedServer);
        }
        let limit = Limit::on_pipe(&stream, REQUEST_TIMEOUT);
        Self::handshake_within(stream, limit)
    }
}

impl<S: Read + Write> Client<S> {
    /// Performs the handshake over an established transport. It, and every
    /// request after it, takes as long as the service does: use
    /// [`Client::handshake_within`] for a transport that may go quiet.
    pub fn handshake(stream: S) -> Result<Self, ClientError> {
        Self::handshake_with(stream, None)
    }

    /// Performs the handshake over an established transport, with `limit` on
    /// it and on each request after it. The handshake gets the shorter of
    /// the limit and `HANDSHAKE_TIMEOUT`.
    pub fn handshake_within(stream: S, limit: Limit) -> Result<Self, ClientError> {
        Self::handshake_with(stream, Some(limit))
    }

    fn handshake_with(mut stream: S, limit: Option<Limit>) -> Result<Self, ClientError> {
        let bound = limit.as_ref().map(|limit| (limit, limit.timeout.min(HANDSHAKE_TIMEOUT)));
        let welcome = within(&mut stream, bound, |stream| {
            write_frame(stream, &Request::Hello { protocol: PROTOCOL_VERSION })?;
            match read_frame(stream)? {
                Response::Hello(welcome) => Ok(welcome),
                Response::Error(error) if error.code == ErrorCode::ProtocolMismatch => {
                    Err(ClientError::ProtocolMismatch { message: error.message })
                }
                Response::Error(error) => Err(ClientError::Service(error)),
                _ => Err(ClientError::UnexpectedResponse { expected: "Hello" }),
            }
        })?;
        Ok(Self { stream, welcome, limit, timed_out: None })
    }

    /// Lets requests take as long as the service does, as they did before
    /// [`REQUEST_TIMEOUT`]. For a request that runs a command whose own
    /// timeout is longer, such as `enable` of a custom command with one of
    /// ten minutes.
    #[must_use]
    pub fn without_limit(mut self) -> Self {
        self.limit = None;
        self
    }

    /// What the service said in the handshake.
    pub fn welcome(&self) -> &Welcome {
        &self.welcome
    }

    /// Sends one request and returns its response. A [`Response::Refused`]
    /// becomes [`ClientError::Refused`], a [`Response::Error`]
    /// [`ClientError::Service`]. When the service doesn't answer in
    /// time the request fails with [`ClientError::TimedOut`], and so does
    /// every request after it: the connection may still receive the answer.
    pub fn request(&mut self, request: &Request) -> Result<Response, ClientError> {
        self.request_allowing(request, Duration::ZERO)
    }

    /// [`Client::request`] with `allowed` as the time the service gets to
    /// answer, when that is longer than the client's limit: for a request that
    /// runs commands, whose own timeouts can add up to more. The limit is never
    /// shortened, and a client without one stays without.
    pub fn request_allowing(
        &mut self,
        request: &Request,
        allowed: Duration,
    ) -> Result<Response, ClientError> {
        if let Some(after) = self.timed_out {
            return Err(ClientError::TimedOut { after });
        }
        let bound = self.limit.as_ref().map(|limit| (limit, limit.timeout.max(allowed)));
        let result = within(&mut self.stream, bound, |stream| {
            write_frame(stream, request)?;
            match read_frame(stream)? {
                Response::Error(error) => Err(ClientError::Service(error)),
                Response::Refused(refusal) => Err(ClientError::Refused(refusal)),
                response => Ok(response),
            }
        });
        if let Err(ClientError::TimedOut { after }) = result {
            self.timed_out = Some(after);
        }
        result
    }

    /// Turns the connection into an event stream.
    pub fn subscribe(mut self, sensors: bool) -> Result<EventStream<S>, ClientError> {
        match self.request(&Request::Subscribe { sensors })? {
            Response::Subscribed => Ok(EventStream { stream: self.stream }),
            _ => Err(ClientError::UnexpectedResponse { expected: "Subscribed" }),
        }
    }
}

/// A subscribed connection. Dropping it ends the subscription.
#[derive(Debug)]
pub struct EventStream<S = PipeStream> {
    stream: S,
}

impl<S: Read> EventStream<S> {
    /// Blocks until the service pushes the next event, however long that
    /// takes: a subscription that has nothing to report is quiet.
    pub fn next_event(&mut self) -> Result<Event, ClientError> {
        match read_frame(&mut self.stream)? {
            Response::Event(event) => Ok(event),
            _ => Err(ClientError::UnexpectedResponse { expected: "Event" }),
        }
    }
}

/// Generates typed request helpers that unwrap the matching response.
macro_rules! typed_requests {
    ($($(#[$doc:meta])* $name:ident($($arg:ident: $ty:ty),*) => $request:expr, $variant:ident -> $out:ty;)*) => {
        impl<S: Read + Write> Client<S> {
            $(
                $(#[$doc])*
                pub fn $name(&mut self $(, $arg: $ty)*) -> Result<$out, ClientError> {
                    match self.request(&$request)? {
                        Response::$variant(value) => Ok(value),
                        _ => Err(ClientError::UnexpectedResponse { expected: stringify!($variant) }),
                    }
                }
            )*
        }
    };
}

typed_requests! {
    /// Saved process rules and recent changes for an administrator.
    process_rules() => Request::ProcessRules, ProcessRules -> crate::process_policy::Report;
    /// The tweak catalog.
    catalog() => Request::Catalog, Catalog -> crate::catalog::Catalog;
    /// State of every tweak and custom action.
    states() => Request::States, States -> Vec<crate::message::EntryStatus>;
    /// The stored profile.
    profile() => Request::Profile, Profile -> crate::profile::Profile;
    /// Recent enforcement events, newest first.
    history(limit: u32) => Request::History { limit }, History -> Vec<crate::message::HistoryEvent>;
    /// Sensor metadata.
    sensors() => Request::Sensors, Sensors -> crate::sensor::SensorList;
    /// Static system information.
    system_info() => Request::SystemInfo, SystemInfo -> crate::message::SystemInfo;
}

impl<S: Read + Write> Client<S> {
    /// Service health and capabilities.
    pub fn status(&mut self) -> Result<crate::message::ServiceStatus, ClientError> {
        // Not one of the generated helpers: this response comes boxed.
        match self.request(&Request::Status)? {
            Response::Status(status) => Ok(*status),
            _ => Err(ClientError::UnexpectedResponse { expected: "Status" }),
        }
    }

    /// Sends a request whose only successful answer is [`Response::Ok`].
    pub fn command(&mut self, request: &Request) -> Result<(), ClientError> {
        self.command_allowing(request, Duration::ZERO)
    }

    /// [`Client::command`] with the longer time of [`Client::request_allowing`].
    pub fn command_allowing(
        &mut self,
        request: &Request,
        allowed: Duration,
    ) -> Result<(), ClientError> {
        match self.request_allowing(request, allowed)? {
            Response::Ok => Ok(()),
            _ => Err(ClientError::UnexpectedResponse { expected: "Ok" }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_pipe;
    use std::collections::VecDeque;
    use std::io::Cursor;
    use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
    use std::time::Instant;
    use windows_sys::Win32::Foundation::ERROR_OPERATION_ABORTED;

    /// An in-memory transport: reads come from a script of pre-encoded
    /// responses, writes are recorded.
    #[derive(Debug)]
    struct ScriptedTransport {
        responses: Cursor<Vec<u8>>,
        sent: Vec<u8>,
    }

    impl ScriptedTransport {
        fn replying(responses: &[Response]) -> Self {
            let mut wire = Vec::new();
            for response in responses {
                write_frame(&mut wire, response).unwrap();
            }
            Self { responses: Cursor::new(wire), sent: Vec::new() }
        }

        fn sent_requests(&self) -> Vec<Request> {
            let mut cursor = Cursor::new(self.sent.clone());
            std::iter::from_fn(|| read_frame(&mut cursor).ok()).collect()
        }
    }

    impl Read for ScriptedTransport {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.responses.read(buffer)
        }
    }

    impl Write for ScriptedTransport {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            self.sent.extend_from_slice(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn welcome(elevated: bool) -> Response {
        Response::Hello(Welcome { protocol: PROTOCOL_VERSION, version: "0.1.0".into(), elevated })
    }

    fn service_error(code: ErrorCode) -> Response {
        Response::Error(ServiceError { code, message: "refused".into() })
    }

    #[test]
    fn process_rule_report_round_trips() {
        let report = crate::process_policy::Report {
            rules: vec![],
            paused: vec![crate::process::ProcessId { pid: 42, created: 123 }],
            pending_restorations: vec![r"C:\Apps\Editor.exe".into()],
            history: vec!["Started".into()],
        };
        let mut client = Client::handshake(ScriptedTransport::replying(&[
            welcome(true),
            Response::ProcessRules(report.clone()),
        ]))
        .unwrap();
        assert_eq!(client.process_rules().unwrap(), report);
        assert_eq!(client.stream.sent_requests().last(), Some(&Request::ProcessRules));
    }

    #[test]
    fn handshake_sends_the_protocol_version_first() {
        let client = Client::handshake(ScriptedTransport::replying(&[welcome(true)])).unwrap();
        assert!(client.welcome().elevated);
        assert_eq!(client.stream.sent_requests(), [Request::Hello { protocol: PROTOCOL_VERSION }]);
    }

    #[test]
    fn protocol_mismatch_is_a_distinct_error() {
        let transport = ScriptedTransport::replying(&[service_error(ErrorCode::ProtocolMismatch)]);
        let error = Client::handshake(transport).unwrap_err();
        assert!(matches!(error, ClientError::ProtocolMismatch { .. }), "{error:?}");
    }

    #[test]
    fn service_errors_surface_with_their_code() {
        let transport =
            ScriptedTransport::replying(&[welcome(false), service_error(ErrorCode::AccessDenied)]);
        let mut client = Client::handshake(transport).unwrap();
        let error = client.command(&Request::ClearHistory).unwrap_err();
        assert!(
            matches!(&error, ClientError::Service(refusal) if refusal.code == ErrorCode::AccessDenied),
            "(service error): expected Service(AccessDenied) | received: {error:?}"
        );
    }

    #[test]
    fn a_refusal_surfaces_with_its_reason() {
        let refused = Response::Refused(crate::message::Refusal::new(
            ErrorCode::AccessDenied,
            crate::message::RefusalReason::NeedsAdmin,
        ));
        let transport = ScriptedTransport::replying(&[welcome(false), refused]);
        let mut client = Client::handshake(transport).unwrap();
        let error = client.command(&Request::ClearHistory).unwrap_err();
        assert!(
            matches!(
                &error,
                ClientError::Refused(refusal)
                    if refusal.reason == crate::message::RefusalReason::NeedsAdmin
            ),
            "(refusal): expected Refused(NeedsAdmin) | received: {error:?}"
        );
        assert_eq!(
            error.to_string(),
            "This needs administrator rights. Run the command again from an elevated terminal.",
            "(refusal, command line): expected the English sentence"
        );
    }

    #[test]
    fn typed_helper_rejects_a_mismatched_response() {
        let transport = ScriptedTransport::replying(&[welcome(false), Response::Ok]);
        let mut client = Client::handshake(transport).unwrap();
        let error = client.states().unwrap_err();
        assert!(
            matches!(error, ClientError::UnexpectedResponse { expected: "States" }),
            "{error:?}"
        );
    }

    #[test]
    fn subscription_yields_pushed_events_then_reports_the_close() {
        let transport = ScriptedTransport::replying(&[
            welcome(false),
            Response::Subscribed,
            Response::Event(Event::StatesChanged),
            Response::Event(Event::Stopping),
        ]);
        let mut events = Client::handshake(transport).unwrap().subscribe(true).unwrap();
        assert_eq!(events.next_event().unwrap(), Event::StatesChanged);
        assert_eq!(events.next_event().unwrap(), Event::Stopping);
        let error = events.next_event().unwrap_err();
        assert!(matches!(error, ClientError::Frame(FrameError::Closed)), "{error:?}");
    }

    #[test]
    fn connecting_without_a_service_reports_not_running() {
        let instance = Instance::named("SysPilot-Test.absent").unwrap();
        let error = Client::connect(&instance).unwrap_err();
        assert!(matches!(error, ClientError::NotRunning), "{error:?}");
    }

    #[test]
    fn a_failed_connect_is_told_by_why() {
        let busy_for_the_whole_wait = io::Error::from(io::ErrorKind::TimedOut);
        let received = connect_failure(busy_for_the_whole_wait);
        assert!(
            matches!(received, ClientError::TimedOut { after } if after == Duration::from_secs(3)),
            "(connect that waited out a busy pipe): expected TimedOut after 3 s | received: {received:?}"
        );
        let received = connect_failure(io::Error::from(io::ErrorKind::NotFound));
        assert!(matches!(received, ClientError::NotRunning), "(no pipe): {received:?}");
        let received = connect_failure(io::Error::from(io::ErrorKind::PermissionDenied));
        assert!(
            matches!(received, ClientError::Io(ref error) if error.kind() == io::ErrorKind::PermissionDenied),
            "(refused connect): expected Io(PermissionDenied) | received: {received:?}"
        );
    }

    #[test]
    fn a_timeout_is_told_in_the_house_shape() {
        let text = ClientError::TimedOut { after: Duration::from_secs(120) }.to_string();
        assert_eq!(text, "(service answer): expected one within 120s | received: nothing");
    }

    /// The time a limit lasts in the tests that let one run out.
    const LIMIT: Duration = Duration::from_millis(150);

    /// The in-memory wire to a service that answers when a test says so. The
    /// client's reads block until a response is delivered, or until its
    /// watchdog cancels them, which fails them as cancelling a pipe read does:
    /// with `ERROR_OPERATION_ABORTED`.
    #[derive(Debug, Default)]
    struct Wire {
        state: Mutex<WireState>,
        changed: Condvar,
    }

    #[derive(Debug, Default)]
    struct WireState {
        inbox: VecDeque<u8>,
        sent_bytes: usize,
        cancelled: bool,
        interrupts: usize,
        /// Interrupts that have no effect, as one has that lands before the
        /// read it was meant for has begun.
        lost_interrupts: usize,
    }

    impl Wire {
        /// The state, also after a test thread panicked holding it: the
        /// panic is that test's failure, not this one's.
        fn lock(&self) -> MutexGuard<'_, WireState> {
            self.state.lock().unwrap_or_else(PoisonError::into_inner)
        }

        fn deliver(&self, response: &Response) {
            let mut frame = Vec::new();
            write_frame(&mut frame, response).unwrap();
            self.lock().inbox.extend(frame);
            self.changed.notify_all();
        }

        fn interrupt(&self) {
            let mut state = self.lock();
            state.interrupts += 1;
            if state.interrupts > state.lost_interrupts {
                state.cancelled = true;
            }
            self.changed.notify_all();
        }

        fn limit(self: &Arc<Self>, timeout: Duration) -> Limit {
            let wire = Arc::clone(self);
            Limit::new(timeout, move || wire.interrupt())
        }

        fn interrupts(&self) -> usize {
            self.lock().interrupts
        }

        fn sent_bytes(&self) -> usize {
            self.lock().sent_bytes
        }
    }

    /// The client's end of a [`Wire`].
    #[derive(Debug)]
    struct WireEnd(Arc<Wire>);

    impl Read for WireEnd {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let wire = &self.0;
            let mut state = wire.lock();
            let give_up = Instant::now() + Duration::from_secs(10);
            loop {
                if !state.inbox.is_empty() {
                    return state.inbox.read(buffer);
                }
                if state.cancelled {
                    return Err(io::Error::from_raw_os_error(
                        ERROR_OPERATION_ABORTED.cast_signed(),
                    ));
                }
                let left = give_up.saturating_duration_since(Instant::now());
                assert!(
                    !left.is_zero(),
                    "(wire read): expected the client to cancel it | received: still blocked after 10 s"
                );
                state = wire
                    .changed
                    .wait_timeout(state, left)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            }
        }
    }

    impl Write for WireEnd {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            self.0.lock().sent_bytes += buffer.len();
            Ok(buffer.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// A client that has done its handshake over a wire, with a limit of
    /// [`LIMIT`]. The service answers nothing after that unless a test says.
    fn client_on_a_wire() -> (Arc<Wire>, Client<WireEnd>) {
        let wire = Arc::new(Wire::default());
        wire.deliver(&welcome(false));
        let client =
            Client::handshake_within(WireEnd(Arc::clone(&wire)), wire.limit(LIMIT)).unwrap();
        (wire, client)
    }

    #[test]
    fn a_request_the_service_never_answers_fails_as_timed_out() {
        let (wire, mut client) = client_on_a_wire();
        let started = Instant::now();
        let error = client.status().unwrap_err();
        let waited = started.elapsed();
        assert!(
            matches!(error, ClientError::TimedOut { after } if after == LIMIT),
            "(request with no answer): expected TimedOut after {LIMIT:?} | received: {error:?}"
        );
        assert!(
            waited >= LIMIT && waited < Duration::from_secs(5),
            "(request with no answer): expected to wait out {LIMIT:?} | received: {waited:?}"
        );
        assert!(wire.interrupts() >= 1, "(cancels of the blocked read): expected at least 1");
    }

    #[test]
    fn a_handshake_the_service_never_answers_fails_as_timed_out() {
        let wire = Arc::new(Wire::default());
        let started = Instant::now();
        let error =
            Client::handshake_within(WireEnd(Arc::clone(&wire)), wire.limit(LIMIT)).unwrap_err();
        let waited = started.elapsed();
        assert!(
            matches!(error, ClientError::TimedOut { after } if after == LIMIT),
            "(handshake with no answer): expected TimedOut after {LIMIT:?} | received: {error:?}"
        );
        assert!(
            waited >= LIMIT && waited < Duration::from_secs(5),
            "(handshake with no answer): expected to wait out {LIMIT:?} | received: {waited:?}"
        );
        let mut hello = Vec::new();
        write_frame(&mut hello, &Request::Hello { protocol: PROTOCOL_VERSION }).unwrap();
        assert_eq!(
            wire.sent_bytes(),
            hello.len(),
            "(bytes written before the wait): expected the Hello frame"
        );
    }

    #[test]
    fn after_a_timeout_every_request_fails_without_touching_the_connection() {
        let (wire, mut client) = client_on_a_wire();
        client.status().unwrap_err();
        let (interrupts, sent) = (wire.interrupts(), wire.sent_bytes());
        // The answer to the first may still arrive: another request would
        // read it as its own.
        wire.deliver(&Response::Ok);
        let error = client.command(&Request::ClearHistory).unwrap_err();
        assert!(
            matches!(error, ClientError::TimedOut { after } if after == LIMIT),
            "(request after a timeout): expected TimedOut | received: {error:?}"
        );
        assert_eq!(wire.sent_bytes(), sent, "(bytes written for a request after a timeout)");
        assert_eq!(wire.interrupts(), interrupts, "(cancels for a request after a timeout)");
    }

    #[test]
    fn a_cancel_that_lands_before_the_read_began_is_repeated() {
        let (wire, mut client) = client_on_a_wire();
        wire.lock().lost_interrupts = 2;
        let error = client.status().unwrap_err();
        assert!(matches!(error, ClientError::TimedOut { .. }), "{error:?}");
        let interrupts = wire.interrupts();
        assert!(
            interrupts >= 3,
            "(cancels of the blocked read): expected the first 2 lost and a third | received: {interrupts}"
        );
    }

    #[test]
    fn an_answer_in_time_is_not_a_timeout_and_cancels_nothing() {
        let wire = Arc::new(Wire::default());
        wire.deliver(&welcome(false));
        let mut client = Client::handshake_within(
            WireEnd(Arc::clone(&wire)),
            wire.limit(Duration::from_secs(5)),
        )
        .unwrap();
        let late = Arc::clone(&wire);
        let service = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            late.deliver(&Response::Ok);
        });
        let answered = client.command(&Request::ClearHistory);
        service.join().unwrap();
        assert!(
            answered.is_ok(),
            "(request answered in time): expected Ok | received: {answered:?}"
        );
        assert_eq!(wire.interrupts(), 0, "(cancels of a call that returned in time)");
    }

    #[test]
    fn a_client_without_a_limit_waits_as_long_as_the_service_takes() {
        let (wire, client) = client_on_a_wire();
        let mut client = client.without_limit();
        let late = Arc::clone(&wire);
        let service = std::thread::spawn(move || {
            std::thread::sleep(LIMIT * 3);
            late.deliver(&Response::Ok);
        });
        let answered = client.command(&Request::ClearHistory);
        service.join().unwrap();
        assert!(
            answered.is_ok(),
            "(request answered after {:?} without a limit): expected Ok | received: {answered:?}",
            LIMIT * 3
        );
        assert_eq!(wire.interrupts(), 0, "(cancels of a call without a limit)");
    }

    /// Answers `Response::Ok` after `delay`, as a service does that runs a
    /// command before it answers.
    fn answer_ok_after(wire: &Arc<Wire>, delay: Duration) -> std::thread::JoinHandle<()> {
        let late = Arc::clone(wire);
        std::thread::spawn(move || {
            std::thread::sleep(delay);
            late.deliver(&Response::Ok);
        })
    }

    #[test]
    fn a_request_allowed_longer_than_the_limit_waits_for_a_slow_answer() {
        let (wire, mut client) = client_on_a_wire();
        let service = answer_ok_after(&wire, LIMIT * 3);
        let answered = client.command_allowing(&Request::ClearHistory, LIMIT * 20);
        service.join().unwrap();
        assert!(
            answered.is_ok(),
            "(request answered after {:?} with {:?} allowed): expected Ok | received: {answered:?}",
            LIMIT * 3,
            LIMIT * 20
        );
        assert_eq!(wire.interrupts(), 0, "(cancels of a call that returned in the allowed time)");
    }

    #[test]
    fn a_request_allowed_longer_than_the_limit_still_ends_when_no_answer_comes() {
        let (wire, mut client) = client_on_a_wire();
        let allowed = LIMIT * 2;
        let error = client.request_allowing(&Request::Status, allowed).unwrap_err();
        assert!(
            matches!(error, ClientError::TimedOut { after } if after == allowed),
            "(request with no answer, {allowed:?} allowed): expected TimedOut after {allowed:?} | received: {error:?}"
        );
        assert!(wire.interrupts() >= 1, "(cancels of the blocked read): expected at least 1");
    }

    #[test]
    fn an_allowance_shorter_than_the_limit_does_not_shorten_it() {
        let (_wire, mut client) = client_on_a_wire();
        let error = client.request_allowing(&Request::Status, LIMIT / 3).unwrap_err();
        assert!(
            matches!(error, ClientError::TimedOut { after } if after == LIMIT),
            "(request with no answer, {:?} allowed): expected TimedOut after the limit {LIMIT:?} | received: {error:?}",
            LIMIT / 3
        );
    }

    #[test]
    fn the_allowance_is_for_the_one_request() {
        let (wire, mut client) = client_on_a_wire();
        let service = answer_ok_after(&wire, LIMIT / 3);
        client.command_allowing(&Request::ClearHistory, LIMIT * 20).unwrap();
        service.join().unwrap();
        let error = client.status().unwrap_err();
        assert!(
            matches!(error, ClientError::TimedOut { after } if after == LIMIT),
            "(plain request after an allowed one): expected TimedOut after {LIMIT:?} | received: {error:?}"
        );
    }

    #[test]
    fn an_allowance_does_not_give_a_client_without_a_limit_one() {
        let (wire, client) = client_on_a_wire();
        let mut client = client.without_limit();
        let service = answer_ok_after(&wire, LIMIT * 3);
        let answered = client.command_allowing(&Request::ClearHistory, LIMIT / 3);
        service.join().unwrap();
        assert!(
            answered.is_ok(),
            "(request answered after {:?} on a client without a limit): expected Ok | received: {answered:?}",
            LIMIT * 3
        );
        assert_eq!(wire.interrupts(), 0, "(cancels of a call without a limit)");
    }

    #[test]
    fn a_subscription_waits_as_long_as_the_next_event_takes() {
        let (wire, client) = client_on_a_wire();
        wire.deliver(&Response::Subscribed);
        let mut events = client.subscribe(true).unwrap();
        let late = Arc::clone(&wire);
        let service = std::thread::spawn(move || {
            std::thread::sleep(LIMIT * 3);
            late.deliver(&Response::Event(Event::StatesChanged));
        });
        let event = events.next_event();
        service.join().unwrap();
        assert!(
            matches!(event, Ok(Event::StatesChanged)),
            "(event after {:?} on a quiet subscription): expected StatesChanged | received: {event:?}",
            LIMIT * 3
        );
        assert_eq!(wire.interrupts(), 0, "(cancels of the event stream)");
    }

    /// Runs the client on a thread and waits at most 10 s for what it
    /// returns, so that a call that never returns fails the test instead of
    /// hanging it. The pipe's server end stays open meanwhile: a silent peer,
    /// not a closed one.
    fn finished_within_ten_seconds<T: Send + 'static>(
        server: impl Send + 'static,
        client: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, mpsc::RecvTimeoutError> {
        let (done, outcome) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(client());
        });
        let result = outcome.recv_timeout(Duration::from_secs(10));
        drop(server);
        result
    }

    #[test]
    fn a_server_that_accepts_and_never_writes_ends_the_handshake_as_timed_out() {
        let name = test_pipe::unique_name("silent-handshake");
        let server = test_pipe::server_instance(&name, 1).unwrap();
        let stream = PipeStream::connect(&name, 1000).unwrap();
        let limit = Limit::on_pipe(&stream, Duration::from_millis(300));
        let started = Instant::now();
        let result = finished_within_ten_seconds(server, move || {
            Client::handshake_within(stream, limit).map(drop)
        });
        let waited = started.elapsed();
        assert!(
            matches!(result, Ok(Err(ClientError::TimedOut { .. }))),
            "(handshake with a server that never writes): expected TimedOut | received: {result:?}"
        );
        assert!(
            waited >= Duration::from_millis(300) && waited < Duration::from_secs(5),
            "(handshake with a server that never writes): expected about 300 ms | received: {waited:?}"
        );
    }

    #[test]
    fn a_server_that_stops_answering_after_the_handshake_ends_the_request_as_timed_out() {
        let name = test_pipe::unique_name("silent-request");
        let mut server = test_pipe::server_instance(&name, 1).unwrap();
        let stream = PipeStream::connect(&name, 1000).unwrap();
        let limit = Limit::on_pipe(&stream, Duration::from_millis(300));
        // The service reads each frame and answers the Hello only.
        let (release, released) = mpsc::channel::<()>();
        let serving = std::thread::spawn(move || {
            let hello: Request = read_frame(&mut server).unwrap();
            write_frame(&mut server, &welcome(false)).unwrap();
            let asked: Result<Request, _> = read_frame(&mut server);
            let _ = released.recv();
            (hello, asked.map_err(|error| error.to_string()))
        });
        let started = Instant::now();
        let result = finished_within_ten_seconds((), move || {
            let mut client = Client::handshake_within(stream, limit)?;
            client.status().map(drop)
        });
        let waited = started.elapsed();
        let _ = release.send(());
        let (hello, asked) = serving.join().unwrap();
        assert_eq!(
            hello,
            Request::Hello { protocol: PROTOCOL_VERSION },
            "(first frame the server read)"
        );
        assert!(
            matches!(asked, Ok(Request::Status)),
            "(second frame the server read): expected Status | received: {asked:?}"
        );
        assert!(
            matches!(result, Ok(Err(ClientError::TimedOut { .. }))),
            "(request to a server that stopped answering): expected TimedOut | received: {result:?}"
        );
        assert!(
            waited >= Duration::from_millis(300) && waited < Duration::from_secs(5),
            "(request to a server that stopped answering): expected about 300 ms | received: {waited:?}"
        );
    }
}
