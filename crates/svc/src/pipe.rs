//! The request pipe.
//!
//! One listener thread accepts connections; each connection gets a thread
//! that does the blocking pipe I/O and forwards requests to the event loop.
//! The loop itself never touches a pipe, so a client that stops reading can
//! only stall its own thread.
//!
//! Security properties, all enforced here:
//!
//! - The first pipe instance is created exclusively, so another process
//!   cannot own the name first and impersonate the service.
//! - Remote clients are rejected.
//! - Local authenticated users may connect, but cannot create further
//!   instances of the pipe.
//! - Each connection's privilege is decided once, from the client's token,
//!   after the handshake.
//! - A connection that has not sent its `Hello` within [`HANDSHAKE_LIMIT`]
//!   is closed, so a client that connects and stays silent cannot hold a
//!   slot. One watchdog thread ends those reads; it has no timer while no
//!   handshake is pending.
//! - One account holds at most [`MAX_CONNECTIONS_PER_USER`] connections,
//!   counted from the moment the pipe connects: the connections that stay
//!   silent count too, so it cannot take every slot and keep the others out.
//!   One past the limit is refused at once and holds no slot. Clients whose
//!   account can't be read share [`MAX_CONNECTIONS_UNREADABLE`], so hiding
//!   from the count buys little.
//! - A connection that waits for the loop's answer checks every
//!   [`LIVENESS_CHECK`] that its client is still there, and gives its seat
//!   and slot back when it isn't. A busy loop can't be made to hold them by
//!   a client that asked and left.

use std::io;
use std::os::windows::io::AsRawHandle;
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, sync_channel};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use syspilot_proto::frame::{FrameError, read_frame, write_frame};
use syspilot_proto::message::{
    ErrorCode, Event as ClientEvent, Request, Response, ServiceError, Welcome,
};
use syspilot_proto::win::{OwnedHandle, PipeStream, SecurityDescriptor, last_error_code, wide};
use syspilot_proto::{Instance, PROTOCOL_VERSION};
use windows_sys::Win32::Foundation::{ERROR_PIPE_CONNECTED, HANDLE};
use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX};
use windows_sys::Win32::System::IO::CancelIoEx;
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
    PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT, PeekNamedPipe,
};

use crate::events::{Event, EventQueue};
use crate::privilege::{
    is_process_elevated, pipe_client_is_elevated, pipe_client_process_sid, pipe_client_sid,
};

/// LocalSystem and Administrators: full control. Authenticated users: read
/// and write data, but not `FILE_CREATE_PIPE_INSTANCE` (which generic write
/// would include), so they cannot add instances of their own.
const PIPE_ACL: &str = "D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x12019b;;;AU)";
/// How often a connection with nothing to write checks that its client is
/// still there: an idle subscriber, or a request the loop hasn't answered. A
/// subscriber that carries sensor ticks learns of a closed client from the
/// failed write.
const LIVENESS_CHECK: Duration = Duration::from_secs(20);

static NEXT_SUBSCRIBER: AtomicU64 = AtomicU64::new(1);

/// The pipe's security descriptor.
///
/// Clients only trust a pipe owned by LocalSystem or Administrators. A
/// service gets such an owner by default, an elevated console run does not
/// (the owner would be the user), so the owner is set explicitly. A process
/// that is not elevated may not assign that owner; it keeps its own, and
/// clients refuse it, which is the right outcome for an unprivileged server.
fn pipe_sddl() -> String {
    let owner = if is_process_elevated() { "O:BA" } else { "" };
    format!("{owner}{PIPE_ACL}")
}
/// Connections served at once. Further clients wait for a free instance.
const MAX_CONNECTIONS: usize = 32;

/// Connections one account may hold at a time, from the moment each
/// connects: half of the [`MAX_CONNECTIONS`], so that one account cannot
/// take every one and keep the others out. An app window holds one for its
/// events and opens one more per load and per change while it runs, so this
/// is far above what a few windows and a command line use together.
const MAX_CONNECTIONS_PER_USER: usize = 16;
/// Connections all the clients whose account can't be read may hold together.
/// Any user can make their own process unreadable to the service (a token
/// whose DACL grants the service nothing), so this allowance is theirs to take
/// on top of their account's: it stays small enough that the two together,
/// [`MAX_CONNECTIONS_PER_USER`] and this, leave slots free for everyone else.
const MAX_CONNECTIONS_UNREADABLE: usize = 4;
/// What a connection past its account's allowance is told.
const TOO_MANY_FROM_ACCOUNT: &str = "SysPilot has too many connections open from this account. Close other SysPilot windows and try again.";
/// How long a connection has to send its `Hello`. Any signed-in user may
/// connect, so a client that sends nothing would otherwise hold its slot
/// until it exits (#152). A real client sends it as soon as it connects.
const HANDSHAKE_LIMIT: Duration = Duration::from_secs(5);
/// How soon the watchdog cancels again a read that is still pending. The
/// first cancel is lost when it lands before the connection's thread has
/// entered its read, so it is repeated until the thread leaves the handshake.
const CANCEL_RETRY: Duration = Duration::from_millis(50);
/// Events buffered per subscriber before it is considered gone.
const SUBSCRIBER_BACKLOG: usize = 64;
const BUFFER_BYTES: u32 = 64 * 1024;

/// Counts live connections so the listener can stop at the limit.
struct ConnectionLimit {
    max: usize,
    live: Mutex<usize>,
    freed: Condvar,
}

impl ConnectionLimit {
    fn new(max: usize) -> Self {
        Self { max, live: Mutex::new(0), freed: Condvar::new() }
    }

    /// Blocks until a connection slot is free, then takes it.
    fn acquire(&self) {
        let mut live = self.live.lock().unwrap_or_else(PoisonError::into_inner);
        while *live >= self.max {
            live = self.freed.wait(live).unwrap_or_else(PoisonError::into_inner);
        }
        *live += 1;
    }

    fn release(&self) {
        *self.live.lock().unwrap_or_else(PoisonError::into_inner) -= 1;
        self.freed.notify_one();
    }
}

/// The accounts of the open connections, one entry per connection, taken
/// when the pipe connects and kept until the connection ends. `None` is a
/// client whose account could not be read; those share one, smaller,
/// allowance ([`MAX_CONNECTIONS_UNREADABLE`]).
#[derive(Default)]
struct Seats {
    taken: Mutex<Vec<Option<String>>>,
}

/// One connection's place in [`Seats`], given back when it drops. It owns a
/// share of the seats so it can move to the connection's thread.
struct Seat {
    seats: Arc<Seats>,
    user: Option<String>,
}

impl Seats {
    /// A seat for `user`, or none when the account already holds `max`.
    fn take(self: &Arc<Self>, user: Option<&str>, max: usize) -> Option<Seat> {
        let mut taken = self.taken.lock().unwrap_or_else(PoisonError::into_inner);
        if taken.iter().filter(|held| held.as_deref() == user).count() >= max {
            return None;
        }
        let user = user.map(str::to_owned);
        taken.push(user.clone());
        Some(Seat { seats: self.clone(), user })
    }
}

impl Drop for Seat {
    fn drop(&mut self) {
        let mut taken = self.seats.taken.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(at) = taken.iter().position(|held| *held == self.user) {
            taken.swap_remove(at);
        }
    }
}

/// Who is on the other end of a connection that has not sent anything. Behind
/// a trait so a test can give its connections other accounts than its own.
trait ClientAccounts: Send + Sync {
    /// The SID of the account the client of `stream` runs as, or `None` when
    /// it can't be told.
    fn account_of(&self, stream: &PipeStream) -> Option<String>;
}

/// The service's answer: the owner of the client process's token.
struct ProcessOwners;

impl ClientAccounts for ProcessOwners {
    fn account_of(&self, stream: &PipeStream) -> Option<String> {
        pipe_client_process_sid(stream)
    }
}

/// A connection that has not finished its handshake.
struct Watched {
    id: u64,
    /// The pipe handle, as an integer so the entry can be shared between
    /// threads. Valid while the entry is in [`Handshakes`]: the connection
    /// removes it before its stream closes.
    handle: isize,
    due: Instant,
}

/// What the watchdog does at one moment.
struct Sweep {
    /// Handles whose read to cancel now.
    cancel: Vec<isize>,
    /// How long to sleep before the next look; `None` while nothing is
    /// pending, which means an untimed wait.
    wait: Option<Duration>,
}

/// Decides which handshakes are past their limit at `now` and when to look
/// again. A handshake that is due is scheduled for another cancel after
/// [`CANCEL_RETRY`], until its connection takes it off the list.
fn sweep(watched: &mut [Watched], now: Instant) -> Sweep {
    let mut cancel = Vec::new();
    for entry in watched.iter_mut().filter(|entry| entry.due <= now) {
        cancel.push(entry.handle);
        entry.due = now + CANCEL_RETRY;
    }
    let wait = watched.iter().map(|entry| entry.due.saturating_duration_since(now)).min();
    Sweep { cancel, wait }
}

/// The connections still in their handshake, and the one thread that ends
/// the reads of those that take too long. The thread sleeps until the
/// nearest limit and waits without a timeout while none is pending, so an
/// idle service has no wake-up from it.
#[derive(Default)]
struct Handshakes {
    watched: Mutex<Vec<Watched>>,
    changed: Condvar,
    next_id: AtomicU64,
}

/// A connection's entry in [`Handshakes`]; dropping it takes the entry off.
///
/// It holds the connection's stream for as long as it lives, and reads go
/// through it. The watchdog cancels I/O on the stream's raw handle, which is
/// sound only while the stream is open: the borrow means the stream can't
/// be closed (or moved, or read around the watch) until the watch has been
/// dropped and the entry is off the list.
struct HandshakeWatch<'a> {
    handshakes: &'a Handshakes,
    stream: &'a mut PipeStream,
    id: u64,
}

impl HandshakeWatch<'_> {
    /// The watched stream, for reading while the watch lasts.
    fn stream(&mut self) -> &mut PipeStream {
        self.stream
    }
}

impl Drop for HandshakeWatch<'_> {
    fn drop(&mut self) {
        // Under the lock the watchdog holds while it cancels, so no cancel
        // is in flight once this returns and the handle may close.
        let mut watched = self.handshakes.watched.lock().unwrap_or_else(PoisonError::into_inner);
        watched.retain(|entry| entry.id != self.id);
    }
}

impl Handshakes {
    /// Starts the clock for the connection on `stream`. The returned watch
    /// borrows the stream, so it is dropped before the stream can close.
    fn begin<'a>(&'a self, stream: &'a mut PipeStream, limit: Duration) -> HandshakeWatch<'a> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let entry =
            Watched { id, handle: stream.as_raw_handle() as isize, due: Instant::now() + limit };
        self.watched.lock().unwrap_or_else(PoisonError::into_inner).push(entry);
        self.changed.notify_one();
        HandshakeWatch { handshakes: self, stream, id }
    }

    /// The watchdog thread's body.
    fn watch(&self) {
        let mut watched = self.watched.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            let Sweep { cancel, wait } = sweep(&mut watched, Instant::now());
            for handle in cancel {
                // SAFETY: the entry is still listed and the lock is held, so
                // its connection has not dropped its watch and its stream is
                // still open. A null `OVERLAPPED` cancels every pending
                // operation on the handle, ours included.
                unsafe { CancelIoEx(handle as HANDLE, ptr::null()) };
            }
            watched = match wait {
                Some(wait) => {
                    self.changed
                        .wait_timeout(watched, wait)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
                None => self.changed.wait(watched).unwrap_or_else(PoisonError::into_inner),
            };
        }
    }
}

/// Reads a connection's first frame, ended by the watchdog when it takes
/// longer than `limit`.
fn read_first_request(
    stream: &mut PipeStream,
    handshakes: &Handshakes,
    limit: Duration,
) -> Result<Request, FrameError> {
    let mut watch = handshakes.begin(stream, limit);
    read_frame(watch.stream())
}

/// What the loop has handed to connections but they have not written yet:
/// answers to requests, and the events of live subscriptions. The loop
/// hands them to each connection's thread, which writes them; a process
/// that ends right after its last answer and its `Stopping` event, as a
/// console run does on `Shutdown`, waits here so that they are not lost.
#[derive(Debug, Default)]
pub struct PendingWrites {
    unwritten: Mutex<usize>,
    written: Condvar,
}

/// One answer, or one subscription's events, owed; dropping it, once they
/// are written or never will be, settles it.
struct OwedWrite<'a>(&'a PendingWrites);

impl Drop for OwedWrite<'_> {
    fn drop(&mut self) {
        *self.0.unwritten.lock().unwrap_or_else(PoisonError::into_inner) -= 1;
        self.0.written.notify_all();
    }
}

impl PendingWrites {
    fn owe(&self) -> OwedWrite<'_> {
        *self.unwritten.lock().unwrap_or_else(PoisonError::into_inner) += 1;
        OwedWrite(self)
    }

    /// Waits until everything owed has been written, or `bound` has passed.
    /// Returns whether it all was. Once the loop has shut down, something is
    /// only still owed while its write is under way: parked and queued
    /// requests were failed, and each subscription's channel closed after
    /// its `Stopping` event. A client that stops reading holds this up to
    /// `bound`.
    pub fn wait_until_written(&self, bound: Duration) -> bool {
        let unwritten = self.unwritten.lock().unwrap_or_else(PoisonError::into_inner);
        let (unwritten, _) = self
            .written
            .wait_timeout_while(unwritten, bound, |unwritten| *unwritten > 0)
            .unwrap_or_else(PoisonError::into_inner);
        *unwritten == 0
    }
}

fn create_instance(
    name: &[u16],
    security: &SecurityDescriptor,
    first: bool,
) -> io::Result<OwnedHandle> {
    let attributes = security.attributes();
    let open_mode = PIPE_ACCESS_DUPLEX | if first { FILE_FLAG_FIRST_PIPE_INSTANCE } else { 0 };
    // SAFETY: `name` is NUL-terminated; `attributes` borrows `security`,
    // which outlives the call.
    let handle = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            open_mode,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            BUFFER_BYTES,
            BUFFER_BYTES,
            0,
            attributes.as_ptr(),
        )
    };
    // SAFETY: `CreateNamedPipeW` returned `handle` to this caller alone, or
    // `INVALID_HANDLE_VALUE` on failure, which `new` refuses.
    unsafe { OwnedHandle::new(handle) }
}

/// Creates the pipe and starts serving it. Fails if the name is already
/// taken, which means another copy (or an impostor) is running. Returns what
/// its connections have yet to write.
pub fn start(instance: &Instance, queue: Arc<EventQueue>) -> io::Result<Arc<PendingWrites>> {
    start_with(instance, queue, PRODUCTION_LIMITS, Arc::new(ProcessOwners))
}

/// The limits the service runs with, which tests that don't test a limit use
/// too.
const PRODUCTION_LIMITS: PipeLimits = PipeLimits {
    handshake: HANDSHAKE_LIMIT,
    connections: MAX_CONNECTIONS,
    per_user: MAX_CONNECTIONS_PER_USER,
    unreadable: MAX_CONNECTIONS_UNREADABLE,
    liveness: LIVENESS_CHECK,
};

/// The limits [`start`] passes the production values of, so tests can use
/// short ones.
#[derive(Clone, Copy)]
struct PipeLimits {
    /// Connections one account may hold at a time.
    per_user: usize,
    /// Connections all the clients whose account can't be read may hold
    /// together.
    unreadable: usize,
    /// How long a connection has to send its `Hello`.
    handshake: Duration,
    /// Connections served at once.
    connections: usize,
    /// How often a connection with nothing to write checks that its client
    /// is still there.
    liveness: Duration,
}

impl PipeLimits {
    /// How many connections the clients of `account` may hold: their own
    /// share, or the one allowance that all unreadable clients split.
    fn allowance(&self, account: Option<&str>) -> usize {
        if account.is_some() { self.per_user } else { self.unreadable }
    }
}

/// What the listener gives each connection's thread a share of.
#[derive(Clone)]
struct ConnectionShared {
    queue: Arc<EventQueue>,
    pending: Arc<PendingWrites>,
    handshakes: Arc<Handshakes>,
    accounts: Arc<dyn ClientAccounts>,
}

fn start_with(
    instance: &Instance,
    queue: Arc<EventQueue>,
    limits: PipeLimits,
    accounts: Arc<dyn ClientAccounts>,
) -> io::Result<Arc<PendingWrites>> {
    let name = wide(&instance.pipe_name());
    let security = SecurityDescriptor::from_sddl(&pipe_sddl())?;
    let first = create_instance(&name, &security, true)?;
    let pending = Arc::new(PendingWrites::default());
    let handshakes = Arc::new(Handshakes::default());
    let for_watchdog = handshakes.clone();
    let shared = ConnectionShared { queue, pending: pending.clone(), handshakes, accounts };
    std::thread::Builder::new()
        .name("pipe-handshake-watchdog".into())
        .spawn(move || for_watchdog.watch())?;
    std::thread::Builder::new()
        .name("pipe-listener".into())
        .spawn(move || listen(name, security, first, shared, limits))?;
    Ok(pending)
}

fn listen(
    name: Vec<u16>,
    security: SecurityDescriptor,
    first: OwnedHandle,
    shared: ConnectionShared,
    limits: PipeLimits,
) {
    let limit = Arc::new(ConnectionLimit::new(limits.connections));
    let seats = Arc::new(Seats::default());
    let mut next = Some(first);
    let mut failures = 0;
    loop {
        limit.acquire();
        let instance =
            match next.take().map_or_else(|| create_instance(&name, &security, false), Ok) {
                Ok(instance) => instance,
                // Out of resources, for now: the service keeps enforcing
                // without a pipe, and nobody could be told. Giving up here
                // would leave it unreachable until it is restarted.
                Err(_) => {
                    limit.release();
                    std::thread::sleep(retry_delay(failures));
                    failures += 1;
                    continue;
                }
            };
        failures = 0;
        // SAFETY: `instance` is a pipe handle opened for synchronous I/O, so
        // no overlapped structure is needed.
        let connected = unsafe { ConnectNamedPipe(instance.raw(), ptr::null_mut()) } != 0
            // A client that connected between creation and this call.
            || last_error_code() == ERROR_PIPE_CONNECTED;
        if !connected {
            limit.release();
            continue;
        }
        let mut stream = PipeStream::from_handle(instance);
        // Counted against its account before it has sent a byte: a client
        // that stays silent holds its seat like any other, so one account
        // can't fill the slots with connections that never say hello. One
        // past the limit is refused here and gives its slot back at once.
        // The write can't block: a fresh connection's outbound buffer is
        // empty, and the refusal is far smaller than `BUFFER_BYTES`.
        let account = shared.accounts.account_of(&stream);
        let Some(seat) = seats.take(account.as_deref(), limits.allowance(account.as_deref()))
        else {
            refuse(&mut stream, ErrorCode::Failed, TOO_MANY_FROM_ACCOUNT);
            limit.release();
            continue;
        };
        let (shared, limit_for_thread) = (shared.clone(), limit.clone());
        let spawned = std::thread::Builder::new().name("pipe-connection".into()).spawn(move || {
            serve(stream, seat, &shared, limits);
            limit_for_thread.release();
        });
        if spawned.is_err() {
            limit.release();
        }
    }
}

/// How long the listener waits before it tries to create a pipe instance
/// again after `failures` attempts in a row failed: a second, doubling up
/// to a minute.
fn retry_delay(failures: u32) -> Duration {
    Duration::from_secs(1 << failures.min(6)).min(Duration::from_secs(60))
}

fn refuse(stream: &mut PipeStream, code: ErrorCode, message: impl Into<String>) {
    let _ = write_frame(stream, &Response::Error(ServiceError { code, message: message.into() }));
}

/// Whether the client end of `stream` is still open.
fn client_is_connected(stream: &PipeStream) -> bool {
    let mut available = 0;
    // SAFETY: the handle is a valid pipe handle; no data is copied (null
    // buffer of size zero) and `available` is a valid out-pointer.
    let peeked = unsafe {
        PeekNamedPipe(
            stream.as_raw_handle(),
            ptr::null_mut(),
            0,
            ptr::null_mut(),
            &mut available,
            ptr::null_mut(),
        )
    };
    peeked != 0
}

/// Writes events to a subscriber until it leaves or the loop drops it. A
/// quiet one is asked after every `liveness`.
fn forward_events(stream: &mut PipeStream, events: &Receiver<ClientEvent>, liveness: Duration) {
    loop {
        match events.recv_timeout(liveness) {
            Ok(event) => {
                if write_frame(stream, &Response::Event(event)).is_err() {
                    return;
                }
            }
            // A quiet subscription gives no failed write to notice a closed
            // client by, so ask the pipe.
            Err(RecvTimeoutError::Timeout) => {
                if !client_is_connected(stream) {
                    return;
                }
            }
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// Waits for the loop's answer to a request, asking the pipe every
/// `liveness` whether the client is still there. `None` means nothing will be
/// written: the client left, or the loop shut down and closed the channel.
///
/// The loop can be busy for minutes with one long request, and an app whose
/// call timed out reconnects, leaving nobody to read this answer. Returning
/// once the client is gone frees its seat and slot; without that, the retries
/// of one app fill the account's seats (#309). The loop still runs the
/// request, and its late answer goes to the dropped receiver, which it
/// ignores.
fn wait_for_answer(
    stream: &PipeStream,
    response: &Receiver<Response>,
    liveness: Duration,
) -> Option<Response> {
    loop {
        match response.recv_timeout(liveness) {
            Ok(response) => return Some(response),
            Err(RecvTimeoutError::Timeout) => {
                if !client_is_connected(stream) {
                    return None;
                }
            }
            Err(RecvTimeoutError::Disconnected) => return None,
        }
    }
}

/// Serves one connection until the client leaves or the service stops. The
/// `seat` is held for as long as it lasts.
fn serve(mut stream: PipeStream, _seat: Seat, shared: &ConnectionShared, limits: PipeLimits) {
    let ConnectionShared { queue, pending, handshakes, .. } = shared;
    match read_first_request(&mut stream, handshakes, limits.handshake) {
        Ok(Request::Hello { protocol }) if protocol == PROTOCOL_VERSION => {}
        Ok(Request::Hello { protocol }) => {
            let message = format!(
                "The service speaks protocol version {PROTOCOL_VERSION} and the app version {protocol}. Update both to the same release."
            );
            return refuse(&mut stream, ErrorCode::ProtocolMismatch, message);
        }
        Ok(_) => {
            return refuse(&mut stream, ErrorCode::Invalid, "(connection): expected Hello first");
        }
        Err(_) => return,
    }
    // Decided once: a token cannot gain privileges during a connection, nor
    // change hands.
    let elevated = pipe_client_is_elevated(&stream);
    let sid = pipe_client_sid(&stream);
    let welcome =
        Welcome { protocol: PROTOCOL_VERSION, version: env!("CARGO_PKG_VERSION").into(), elevated };
    if write_frame(&mut stream, &Response::Hello(welcome)).is_err() {
        return;
    }

    loop {
        let request = match read_frame(&mut stream) {
            Ok(request) => request,
            Err(_) => return,
        };
        match request {
            Request::Hello { .. } => {
                refuse(
                    &mut stream,
                    ErrorCode::Invalid,
                    "(connection): Hello was already exchanged",
                );
            }
            Request::Subscribe { sensors } => {
                // Owed for the whole subscription: the loop's shutdown sends
                // `Stopping` and then closes the channel, so this settles
                // once that last event is written.
                let _owed = pending.owe();
                let id = NEXT_SUBSCRIBER.fetch_add(1, Ordering::Relaxed);
                let (sink, events) = sync_channel(SUBSCRIBER_BACKLOG);
                queue.push(Event::Subscribe { id, sensors, sink });
                // From here the connection only carries events.
                if write_frame(&mut stream, &Response::Subscribed).is_ok() {
                    forward_events(&mut stream, &events, limits.liveness);
                }
                queue.push(Event::Unsubscribed(id));
                return;
            }
            request => {
                // Owed from before the loop can see the request until the
                // answer is written, or the connection gives up on it.
                let _owed = pending.owe();
                let (reply, response) = sync_channel(1);
                let sid = sid.clone();
                queue.push(Event::Request { request: Box::new(request), elevated, sid, reply });
                // No answer means the client left, or the loop is shutting
                // down.
                let Some(response) = wait_for_answer(&stream, &response, limits.liveness) else {
                    return;
                };
                if write_frame(&mut stream, &response).is_err() {
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{EVENT_PATIENCE, require_elevation, wait_for_event};
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicUsize;
    use syspilot_proto::Client;
    use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, OPEN_EXISTING, SECURITY_CONTEXT_TRACKING, SECURITY_IDENTIFICATION,
        SECURITY_SQOS_PRESENT,
    };

    /// What needs an elevated terminal in a test that holds connections open:
    /// the pipe lets only SYSTEM and Administrators create its next instance.
    const SECOND_INSTANCE: &str = "a second instance of the pipe";

    static NEXT_INSTANCE: AtomicUsize = AtomicUsize::new(0);

    /// A client in a [`ScriptedAccounts`] script whose account can't be read.
    const UNREADABLE: Option<&str> = None;

    /// Gives the connections of a test the accounts it names, in the order
    /// they arrive, as if each came from another user, or [`UNREADABLE`] for
    /// one the service can't read. The test connects one at a time and the
    /// listener accepts in that order. A connection past the script reads as
    /// unreadable too.
    struct ScriptedAccounts {
        upcoming: Mutex<VecDeque<Option<&'static str>>>,
    }

    impl ScriptedAccounts {
        fn arriving(accounts: &[Option<&'static str>]) -> Arc<Self> {
            Arc::new(Self { upcoming: Mutex::new(accounts.iter().copied().collect()) })
        }
    }

    impl ClientAccounts for ScriptedAccounts {
        fn account_of(&self, _stream: &PipeStream) -> Option<String> {
            let next = self.upcoming.lock().unwrap_or_else(PoisonError::into_inner).pop_front();
            next.flatten().map(str::to_owned)
        }
    }

    /// A pipe server on a unique test instance. The test plays the event
    /// loop by taking events off the queue.
    struct TestServer {
        instance: Instance,
        queue: Arc<EventQueue>,
        pending: Arc<PendingWrites>,
    }

    impl TestServer {
        fn start() -> Self {
            Self::start_limited(PRODUCTION_LIMITS)
        }

        fn start_limited(limits: PipeLimits) -> Self {
            Self::start_with_accounts(limits, Arc::new(ProcessOwners))
        }

        fn start_with_accounts(limits: PipeLimits, accounts: Arc<dyn ClientAccounts>) -> Self {
            let name = format!(
                "SysPilot-Test.pipe-{}-{}",
                std::process::id(),
                NEXT_INSTANCE.fetch_add(1, Ordering::Relaxed)
            );
            let instance = Instance::named(&name).unwrap();
            let queue = EventQueue::new().unwrap();
            let pending = start_with(&instance, queue.clone(), limits, accounts).unwrap();
            Self { instance, queue, pending }
        }

        /// Connects without the pipe-owner check of `Client::connect`: a
        /// test run by a standard user owns its own pipe, which that check
        /// rightly refuses. The check is covered by the service tests.
        fn connect(&self) -> Client {
            let stream = PipeStream::connect(&self.instance.pipe_name(), 3000).unwrap();
            Client::handshake(stream).unwrap()
        }

        /// Connects and completes the handshake as soon as the server has a
        /// connection to give. The pipe name can be gone for a moment between
        /// two instances, so a failed attempt is retried for 5 s.
        fn connect_when_served(&self, what: &str) -> Client {
            let give_up = Instant::now() + Duration::from_secs(5);
            loop {
                let attempt = PipeStream::connect(&self.instance.pipe_name(), 1000)
                    .map_err(|error| error.to_string())
                    .and_then(|stream| {
                        Client::handshake(stream).map_err(|error| error.to_string())
                    });
                match attempt {
                    Ok(client) => return client,
                    Err(error) => {
                        assert!(
                            Instant::now() < give_up,
                            "({what}): expected served | received: {error}"
                        );
                        std::thread::sleep(Duration::from_millis(20));
                    }
                }
            }
        }

        /// Connects and completes the `Hello` exchange, and returns the raw
        /// stream, so that a test can send a request and leave without
        /// reading the answer.
        fn connect_stream(&self) -> PipeStream {
            let mut stream = PipeStream::connect(&self.instance.pipe_name(), 3000).unwrap();
            write_frame(&mut stream, &Request::Hello { protocol: PROTOCOL_VERSION }).unwrap();
            let welcome = read_frame::<_, Response>(&mut stream).unwrap();
            assert!(
                matches!(welcome, Response::Hello(_)),
                "(first answer): expected Hello | received: {welcome:?}"
            );
            stream
        }

        /// Blocks until an event arrives and returns it.
        fn next_event(&self) -> Event {
            wait_for_event(&self.queue, EVENT_PATIENCE, Some).unwrap_or_else(|| {
                panic!("(service queue): expected an event | received: none in {EVENT_PATIENCE:?}")
            })
        }
    }

    #[test]
    fn handshake_reports_the_clients_elevation() {
        let server = TestServer::start();
        let client = server.connect();
        assert_eq!(client.welcome().protocol, PROTOCOL_VERSION);
        assert_eq!(client.welcome().version, env!("CARGO_PKG_VERSION"));
        assert_eq!(client.welcome().elevated, crate::privilege::is_process_elevated());
    }

    #[test]
    fn request_is_forwarded_and_its_reply_returned() {
        let server = TestServer::start();
        let mut client = server.connect();
        std::thread::scope(|scope| {
            let request = scope.spawn(|| client.request(&Request::States));
            match server.next_event() {
                Event::Request { request, reply, .. } => {
                    assert_eq!(*request, Request::States);
                    reply.send(Response::States(vec![])).unwrap();
                }
                _ => panic!("expected a Request event"),
            }
            assert_eq!(request.join().unwrap().unwrap(), Response::States(vec![]));
        });
    }

    #[test]
    fn waiting_for_writes_returns_at_once_when_none_is_owed() {
        let pending = PendingWrites::default();
        assert!(pending.wait_until_written(Duration::ZERO), "(owed writes): expected none");
    }

    #[test]
    fn waiting_for_writes_gives_up_at_its_bound() {
        let pending = PendingWrites::default();
        let owed = pending.owe();
        assert!(
            !pending.wait_until_written(Duration::from_millis(20)),
            "(wait with a write owed): expected false at the bound | received: true"
        );
        drop(owed);
        assert!(
            pending.wait_until_written(Duration::ZERO),
            "(owed writes after settling): expected none"
        );
    }

    /// The regression behind a console run's `Shutdown`: the loop hands its
    /// answer over and the process may end straight after, so the answer
    /// must count as owed until the connection has written it.
    #[test]
    fn an_answer_is_owed_from_the_request_until_it_is_written() {
        let server = TestServer::start();
        let mut client = server.connect();
        std::thread::scope(|scope| {
            let request = scope.spawn(|| client.request(&Request::States));
            let Event::Request { reply, .. } = server.next_event() else {
                panic!("expected a Request event");
            };
            assert!(
                !server.pending.wait_until_written(Duration::from_millis(50)),
                "(reply before the loop answered): expected owed | received: written"
            );
            reply.send(Response::States(vec![])).unwrap();
            assert!(
                server.pending.wait_until_written(Duration::from_secs(5)),
                "(reply after the loop answered): expected written within 5 s | received: still owed"
            );
            assert_eq!(request.join().unwrap().unwrap(), Response::States(vec![]));
        });
    }

    /// Pins "until written", not "until handed over": an answer larger
    /// than the pipe's buffers cannot be written while its client does not
    /// read, so it must still be owed then.
    #[test]
    fn an_answer_stays_owed_while_its_write_is_under_way() {
        let server = TestServer::start();
        let mut stream = PipeStream::connect(&server.instance.pipe_name(), 3000).unwrap();
        write_frame(&mut stream, &Request::Hello { protocol: PROTOCOL_VERSION }).unwrap();
        assert!(matches!(read_frame(&mut stream).unwrap(), Response::Hello(_)));
        write_frame(&mut stream, &Request::States).unwrap();
        let Event::Request { reply, .. } = server.next_event() else {
            panic!("expected a Request event");
        };
        let message = "x".repeat(4 * BUFFER_BYTES as usize);
        let large = Response::Error(ServiceError { code: ErrorCode::Invalid, message });
        reply.send(large.clone()).unwrap();
        assert!(
            !server.pending.wait_until_written(Duration::from_millis(200)),
            "(answer larger than the pipe buffers, client not reading): expected owed | received: written"
        );
        assert_eq!(read_frame::<_, Response>(&mut stream).unwrap(), large);
        assert!(
            server.pending.wait_until_written(Duration::from_secs(5)),
            "(answer once the client read it): expected written within 5 s | received: still owed"
        );
    }

    #[test]
    fn an_answer_the_loop_drops_is_no_longer_owed() {
        let server = TestServer::start();
        let mut client = server.connect();
        std::thread::scope(|scope| {
            let request = scope.spawn(|| client.request(&Request::States));
            let Event::Request { reply, .. } = server.next_event() else {
                panic!("expected a Request event");
            };
            drop(reply);
            assert!(
                server.pending.wait_until_written(Duration::from_secs(5)),
                "(reply the loop dropped): expected settled within 5 s | received: still owed"
            );
            let answer = request.join().unwrap();
            assert!(
                matches!(answer, Err(syspilot_proto::ClientError::Frame(_))),
                "(client of a dropped reply): expected the connection closed | received: {answer:?}"
            );
        });
    }

    /// A pipe server whose connections look at their client every 50 ms
    /// while they wait for the loop, and whose account holds one seat.
    fn start_one_seat_server() -> TestServer {
        TestServer::start_limited(PipeLimits {
            handshake: HANDSHAKE_LIMIT,
            connections: 2,
            per_user: 1,
            unreadable: 1,
            liveness: Duration::from_millis(50),
        })
    }

    /// The regression behind #309: a connection waited for the loop's answer
    /// with no look at its client, so a client that gave up and left kept
    /// its seat and slot until the loop answered. The test plays a loop that
    /// is busy, not gone: it holds the request and its reply for the whole
    /// test, so a connection that only returns when the channel closes
    /// never gives the seat back.
    #[test]
    fn a_client_that_leaves_while_the_loop_is_busy_gives_its_seat_back() {
        let server = start_one_seat_server();
        let mut stream = server.connect_stream();
        write_frame(&mut stream, &Request::States).unwrap();
        let Event::Request { reply, .. } = server.next_event() else {
            panic!("expected a Request event");
        };
        drop(stream);

        // The account's one seat is free again although nothing answered.
        let again = server
            .connect_when_served("connection of the account after its client left mid-request");
        assert_eq!(again.welcome().protocol, PROTOCOL_VERSION);
        assert!(
            server.pending.wait_until_written(Duration::from_secs(5)),
            "(request of a client that left): expected settled within 5 s | received: still owed"
        );
        // The loop's late answer finds nobody and is dropped.
        // A refused send hands the answer back.
        assert_eq!(
            reply.send(Response::States(vec![])),
            Err(std::sync::mpsc::SendError(Response::States(vec![]))),
            "(late answer for a connection that left): expected the send refused"
        );
    }

    /// The other side of the check above: a client that is still there waits
    /// for as long as the loop takes. The loop answers after 300 ms, six
    /// times the look interval.
    #[test]
    fn a_slow_answer_still_reaches_a_client_that_waits_for_it() {
        let server = start_one_seat_server();
        let mut client = server.connect();
        std::thread::scope(|scope| {
            let request = scope.spawn(|| client.request(&Request::States));
            let Event::Request { reply, .. } = server.next_event() else {
                panic!("expected a Request event");
            };
            std::thread::sleep(Duration::from_millis(300));
            reply.send(Response::States(vec![])).unwrap_or_else(|_| {
                panic!("(answer after several looks at a waiting client): expected the connection still waiting | received: its end dropped")
            });
            assert_eq!(
                request.join().unwrap().unwrap(),
                Response::States(vec![]),
                "(answer after several looks at a waiting client)"
            );
        });
    }

    #[test]
    fn second_first_instance_is_refused() {
        let server = TestServer::start();
        let error = start(&server.instance, EventQueue::new().unwrap()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
    }

    #[test]
    fn wrong_protocol_version_is_refused_with_both_versions() {
        let server = TestServer::start();
        let mut stream = PipeStream::connect(&server.instance.pipe_name(), 3000).unwrap();
        write_frame(&mut stream, &Request::Hello { protocol: PROTOCOL_VERSION + 1 }).unwrap();
        match read_frame(&mut stream).unwrap() {
            Response::Error(error) => {
                assert_eq!(error.code, ErrorCode::ProtocolMismatch);
                assert_eq!(
                    error.message,
                    format!(
                        "The service speaks protocol version {PROTOCOL_VERSION} and the app version {}. Update both to the same release.",
                        PROTOCOL_VERSION + 1
                    ),
                    "(protocol mismatch message): expected both versions named"
                );
            }
            other => panic!("expected ProtocolMismatch | received: {other:?}"),
        }
    }

    #[test]
    fn request_before_hello_is_refused() {
        let server = TestServer::start();
        let mut stream = PipeStream::connect(&server.instance.pipe_name(), 3000).unwrap();
        write_frame(&mut stream, &Request::Status).unwrap();
        match read_frame(&mut stream).unwrap() {
            Response::Error(error) => assert_eq!(error.code, ErrorCode::Invalid),
            other => panic!("expected Invalid | received: {other:?}"),
        }
    }

    /// Fails unless reading from `stream` ends with `FrameError::Closed`
    /// within 5 s: the server dropped the connection between frames. Any
    /// other error (a malformed or truncated frame, a transport failure)
    /// means the server answered or broke, and fails too. The read runs on
    /// its own thread because a pipe read has no timeout; a connection the
    /// server never closes leaves that thread behind, which the process
    /// exit after the failing test ends.
    fn assert_closed_by_server(mut stream: PipeStream, what: &str) {
        let (done, outcome) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(read_frame::<_, Response>(&mut stream));
        });
        match outcome.recv_timeout(Duration::from_secs(5)) {
            Ok(Err(FrameError::Closed)) => {}
            Ok(Err(error)) => {
                panic!("({what}): expected FrameError::Closed | received: {error:?}")
            }
            Ok(Ok(response)) => {
                panic!("({what}): expected closed | received a response: {response:?}")
            }
            Err(_) => panic!("({what}): expected closed within 5 s | received: still open"),
        }
    }

    fn watched(id: u64, due: Instant) -> Watched {
        Watched { id, handle: id as isize, due }
    }

    #[test]
    fn the_watchdog_waits_without_a_timeout_while_no_handshake_is_pending() {
        let result = sweep(&mut [], Instant::now());
        assert!(result.cancel.is_empty(), "(handles to cancel): expected none");
        assert_eq!(result.wait, None, "(wait with nothing pending): expected an untimed wait");
    }

    #[test]
    fn the_watchdog_sleeps_until_the_nearest_limit() {
        let now = Instant::now();
        let mut entries =
            [watched(1, now + Duration::from_secs(4)), watched(2, now + Duration::from_secs(2))];
        let result = sweep(&mut entries, now);
        assert!(result.cancel.is_empty(), "(handles to cancel before any limit): expected none");
        assert_eq!(result.wait, Some(Duration::from_secs(2)), "(wait for the nearest limit)");
    }

    #[test]
    fn the_watchdog_cancels_the_handshakes_past_their_limit_and_retries_them() {
        let now = Instant::now();
        let mut entries = [
            watched(1, now - Duration::from_millis(1)),
            watched(2, now + Duration::from_secs(2)),
            watched(3, now),
        ];
        let result = sweep(&mut entries, now);
        assert_eq!(result.cancel, [1, 3], "(handles to cancel): expected the two that are due");
        assert_eq!(result.wait, Some(CANCEL_RETRY), "(wait after a cancel): expected the retry");
        // The next look finds nothing due until the retry has passed.
        let result = sweep(&mut entries, now + CANCEL_RETRY);
        assert_eq!(result.cancel, [1, 3], "(handles to cancel after the retry): expected a repeat");
    }

    /// The regression behind #152: a client that connects and sends nothing
    /// held its slot until it exited. With one slot and a 300 ms limit, the
    /// silent client must be dropped and a second one served.
    #[test]
    fn a_client_that_sends_nothing_loses_its_slot_after_the_handshake_limit() {
        let limits = PipeLimits {
            handshake: Duration::from_millis(300),
            connections: 1,
            per_user: 1,
            unreadable: 1,
            liveness: LIVENESS_CHECK,
        };
        let server = TestServer::start_limited(limits);
        let started = Instant::now();
        let silent = PipeStream::connect(&server.instance.pipe_name(), 3000).unwrap();

        // The server ends the connection: the client reads end of file or an
        // error instead of waiting for ever.
        assert_closed_by_server(silent, "silent connection");
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "(time to close a silent connection): expected about 300 ms | received: {:?}",
            started.elapsed()
        );

        // Its slot is free: a second client completes the handshake.
        let client = server.connect_when_served("second client after the first timed out");
        assert_eq!(client.welcome().protocol, PROTOCOL_VERSION);
    }

    #[test]
    fn a_client_that_stalls_inside_its_first_frame_is_dropped_too() {
        let limits = PipeLimits {
            handshake: Duration::from_millis(300),
            connections: 4,
            per_user: 4,
            unreadable: 1,
            liveness: LIVENESS_CHECK,
        };
        let server = TestServer::start_limited(limits);
        let mut slow = PipeStream::connect(&server.instance.pipe_name(), 3000).unwrap();
        // Two of the four header bytes, then nothing.
        io::Write::write_all(&mut slow, &[8, 0]).unwrap();
        assert_closed_by_server(slow, "connection after half a frame header");
    }

    #[test]
    fn a_client_that_finished_its_handshake_may_stay_idle_past_the_limit() {
        let limits = PipeLimits {
            handshake: Duration::from_millis(200),
            connections: 4,
            per_user: 4,
            unreadable: 1,
            liveness: LIVENESS_CHECK,
        };
        let server = TestServer::start_limited(limits);
        let mut client = server.connect();
        // Nothing the server exposes says that the limit has passed for this
        // connection, so the wait is a fixed time. A delayed watchdog makes
        // the test weaker, never flaky: keep it well past the limit.
        std::thread::sleep(Duration::from_millis(700));
        std::thread::scope(|scope| {
            let request = scope.spawn(|| client.request(&Request::States));
            let Event::Request { reply, .. } = server.next_event() else {
                panic!("expected a Request event");
            };
            reply.send(Response::States(vec![])).unwrap();
            assert_eq!(
                request.join().unwrap().unwrap(),
                Response::States(vec![]),
                "(request after idling three times the handshake limit)"
            );
        });
    }

    #[test]
    fn an_account_gets_its_seats_back_and_does_not_take_another_accounts() {
        let seats = Arc::new(Seats::default());
        let first = seats.take(Some("S-1-5-21-1"), 2);
        let second = seats.take(Some("S-1-5-21-1"), 2);
        assert!(first.is_some() && second.is_some(), "(two seats of two): expected both given");
        assert!(seats.take(Some("S-1-5-21-1"), 2).is_none(), "(third seat of two): expected none");
        assert!(seats.take(Some("S-1-5-21-2"), 2).is_some(), "(another account): expected a seat");
        // Clients whose account can't be read share one allowance.
        let unknown = seats.take(None, 1);
        assert!(unknown.is_some() && seats.take(None, 1).is_none(), "(unknown accounts)");
        drop(first);
        assert!(seats.take(Some("S-1-5-21-1"), 2).is_some(), "(after one left): expected a seat");
    }

    /// Reads what the server says to `stream` unasked, within 5 s: a refusal
    /// is sent at connect, so the client need not send anything first. The
    /// read runs on its own thread because a pipe read has no timeout; a
    /// server that holds the connection instead fails the test, not hangs it.
    fn refusal_of(mut stream: PipeStream, what: &str) -> ServiceError {
        let (done, outcome) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(read_frame::<_, Response>(&mut stream));
        });
        match outcome.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(Response::Error(error))) => error,
            Ok(Ok(other)) => {
                panic!("({what}): expected an Error response | received: {other:?}")
            }
            Ok(Err(error)) => {
                panic!("({what}): expected an Error response | received a failed read: {error}")
            }
            Err(_) => panic!(
                "({what}): expected a refusal within 5 s | received: nothing, the connection is held"
            ),
        }
    }

    #[test]
    fn one_account_cannot_hold_more_connections_than_its_share() {
        require_elevation(SECOND_INSTANCE);
        let limits = PipeLimits {
            handshake: HANDSHAKE_LIMIT,
            connections: 4,
            per_user: 2,
            unreadable: 1,
            liveness: LIVENESS_CHECK,
        };
        let server = TestServer::start_limited(limits);
        let held = [server.connect(), server.connect()];
        let third = PipeStream::connect(&server.instance.pipe_name(), 3000).unwrap();
        let refusal = refusal_of(third, "third connection of an account allowed two");
        assert_eq!(refusal.code, ErrorCode::Failed, "(refusal code): expected Failed");
        assert_eq!(
            refusal.message, TOO_MANY_FROM_ACCOUNT,
            "(third connection of an account allowed two): expected it refused with the reason"
        );
        // A seat comes back when its connection ends.
        drop(held);
        let again = server.connect_when_served("connection after the others left");
        assert_eq!(again.welcome().protocol, PROTOCOL_VERSION);
    }

    /// The regression behind #281: seats were counted after `Hello`, so one
    /// account's connections that never sent it took every slot and counted
    /// against nothing. With three slots and two seats an account, its third
    /// silent connection must be refused at connect and hold no slot, so
    /// that another account still gets in. The handshake limit is far past
    /// the test: no silent connection is cut by the watchdog meanwhile.
    #[test]
    fn silent_connections_of_one_account_cannot_take_the_slots_another_account_needs() {
        require_elevation(SECOND_INSTANCE);
        let limits = PipeLimits {
            handshake: Duration::from_secs(60),
            connections: 3,
            per_user: 2,
            unreadable: 1,
            liveness: LIVENESS_CHECK,
        };
        let (first, second) = (Some("S-1-5-21-1"), Some("S-1-5-21-2"));
        let accounts = ScriptedAccounts::arriving(&[first, first, first, second]);
        let server = TestServer::start_with_accounts(limits, accounts);
        let name = server.instance.pipe_name();
        let silent =
            [PipeStream::connect(&name, 3000).unwrap(), PipeStream::connect(&name, 3000).unwrap()];
        let over = PipeStream::connect(&name, 3000).unwrap();
        // The third gave its slot back and the account's two silent
        // connections are still open: the other account gets in beside them.
        let other =
            server.connect_when_served("other account while one has two silent connections");
        assert_eq!(other.welcome().protocol, PROTOCOL_VERSION);
        let refusal = refusal_of(over, "third silent connection of an account allowed two");
        assert_eq!(
            refusal.message, TOO_MANY_FROM_ACCOUNT,
            "(third silent connection of an account allowed two): expected it refused with the reason"
        );
        drop(silent);
    }

    /// A user can make their own process unreadable to the service (a token
    /// whose DACL grants it nothing), so the clients it can't name are a
    /// second allowance that user can take on top of their account's. With
    /// four slots, two seats an account and the same two for unreadable
    /// clients, one user would hold all four and lock everyone else out; one
    /// seat for them leaves a slot for the other account.
    #[test]
    fn unreadable_clients_cannot_add_up_to_every_slot_with_one_account() {
        require_elevation(SECOND_INSTANCE);
        let limits = PipeLimits {
            handshake: Duration::from_secs(60),
            connections: 4,
            per_user: 2,
            unreadable: 1,
            liveness: LIVENESS_CHECK,
        };
        let (own, other) = (Some("S-1-5-21-1"), Some("S-1-5-21-2"));
        let accounts = ScriptedAccounts::arriving(&[own, own, UNREADABLE, UNREADABLE, other]);
        let server = TestServer::start_with_accounts(limits, accounts);
        let name = server.instance.pipe_name();
        let silent = [
            PipeStream::connect(&name, 3000).unwrap(),
            PipeStream::connect(&name, 3000).unwrap(),
            PipeStream::connect(&name, 3000).unwrap(),
        ];
        let over = PipeStream::connect(&name, 3000).unwrap();
        let served =
            server.connect_when_served("other account while one user fills two allowances");
        assert_eq!(served.welcome().protocol, PROTOCOL_VERSION);
        let refusal = refusal_of(over, "second silent connection of the unreadable clients");
        assert_eq!(
            refusal.message, TOO_MANY_FROM_ACCOUNT,
            "(second connection of clients allowed one): expected it refused with the reason"
        );
        drop(silent);
    }

    #[test]
    fn clients_whose_account_cannot_be_read_get_the_smaller_allowance() {
        let limits = PRODUCTION_LIMITS;
        assert_eq!(
            limits.allowance(Some("S-1-5-21-1")),
            MAX_CONNECTIONS_PER_USER,
            "(allowance of a named account)"
        );
        assert_eq!(
            limits.allowance(None),
            MAX_CONNECTIONS_UNREADABLE,
            "(allowance of the unreadable clients)"
        );
        assert!(
            limits.unreadable < limits.per_user,
            "(unreadable allowance): expected less than an account's {} | received: {}",
            limits.per_user,
            limits.unreadable
        );
    }

    /// What the review of #290 found: an account that takes its own seats and
    /// the unreadable ones must not reach every slot. Eight is a margin, not
    /// a measure: it is the least that keeps a few windows of other users and
    /// an administrator's command line working.
    #[test]
    fn one_account_and_the_unreadable_clients_together_leave_slots_for_everyone_else() {
        let limits = PRODUCTION_LIMITS;
        let left = limits.connections.saturating_sub(limits.per_user + limits.unreadable);
        assert!(
            left >= 8,
            "(slots left by one account plus the unreadable clients): expected at least 8 of {} | received: {left}",
            limits.connections
        );
    }

    /// Connects as a client that asks for dynamic context tracking, which
    /// `PipeStream::connect` does not: the service can then impersonate it
    /// only once it has read a message. Any local user can ask for it.
    fn connect_with_dynamic_tracking(name: &str) -> PipeStream {
        let name = wide(name);
        // SAFETY: `name` is NUL-terminated and outlives the call; all other
        // arguments are plain values or null.
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                ptr::null(),
                OPEN_EXISTING,
                SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION | SECURITY_CONTEXT_TRACKING,
                ptr::null_mut(),
            )
        };
        // SAFETY: `CreateFileW` returned `handle` to this caller alone, or
        // `INVALID_HANDLE_VALUE` on failure, which `new` refuses.
        let handle = unsafe { OwnedHandle::new(handle) }.unwrap_or_else(|error| {
            panic!("(connect with dynamic tracking): expected a pipe handle | received: {error}")
        });
        PipeStream::from_handle(handle)
    }

    /// Why the account comes from the client's process: impersonating the
    /// client works before any read only when it asks for static tracking,
    /// so a client that asks for dynamic tracking would stay unnamed and
    /// pick its allowance.
    #[test]
    fn the_account_of_a_silent_client_is_known_even_when_it_cannot_be_impersonated() {
        let name = format!(r"\\.\pipe\SysPilot-Test.pipe-owner-{}", std::process::id());
        let security = SecurityDescriptor::from_sddl(&pipe_sddl()).unwrap();
        let mut server =
            PipeStream::from_handle(create_instance(&wide(&name), &security, true).unwrap());
        let mut client = connect_with_dynamic_tracking(&name);
        let own = syspilot_engine::win::process_user_sid();
        assert!(
            own.as_deref().is_some_and(|sid| sid.starts_with("S-1-")),
            "(this process's SID): expected a SID like S-1-5-... | received: {own:?}"
        );

        assert_eq!(
            pipe_client_sid(&server),
            None,
            "(impersonating a dynamic-tracking client that has sent nothing): expected Windows to refuse"
        );
        assert_eq!(
            ProcessOwners.account_of(&server),
            own,
            "(account of a silent client in this process): expected this process's own SID"
        );

        // Once the server has read a message, impersonation works as well and
        // names the same account.
        io::Write::write_all(&mut client, b"x").unwrap();
        io::Read::read_exact(&mut server, &mut [0u8; 1]).unwrap();
        assert_eq!(
            pipe_client_sid(&server),
            own,
            "(impersonating the client after one read): expected this process's own SID"
        );
    }

    #[test]
    fn the_listener_waits_longer_after_each_failure_up_to_a_minute() {
        let delays: Vec<u64> =
            [0, 1, 2, 5, 6, 7, u32::MAX].map(|failures| retry_delay(failures).as_secs()).to_vec();
        assert_eq!(delays, [1, 2, 4, 32, 60, 60, 60], "(seconds after 0, 1, 2, 5, 6, 7, max)");
    }

    #[test]
    fn subscriber_receives_events_and_its_departure_is_noticed() {
        let server = TestServer::start();
        let mut events = server.connect().subscribe(true).unwrap();
        let Event::Subscribe { id, sensors, sink } = server.next_event() else {
            panic!("expected a Subscribe event");
        };
        assert!(sensors);

        sink.send(ClientEvent::StatesChanged).unwrap();
        assert_eq!(events.next_event().unwrap(), ClientEvent::StatesChanged);

        drop(events);
        // The connection thread notices the closed pipe on its next write
        // and tells the loop. Waited for through the loop's queue, not by
        // yielding: under load the thread may not run for a while.
        sink.send(ClientEvent::Sampled).unwrap();
        match server.next_event() {
            Event::Unsubscribed(gone) => assert_eq!(gone, id),
            _ => panic!("expected an Unsubscribed event"),
        }
    }

    /// The regression behind #65: the loop's shutdown sends `Stopping` and
    /// closes the subscription, and the process may end straight after, so
    /// the subscription must stay owed until that event is written.
    #[test]
    fn a_subscription_is_owed_until_its_last_event_is_written() {
        let server = TestServer::start();
        let mut events = server.connect().subscribe(false).unwrap();
        let Event::Subscribe { sink, .. } = server.next_event() else {
            panic!("expected a Subscribe event");
        };
        assert!(
            !server.pending.wait_until_written(Duration::from_millis(50)),
            "(live subscription): expected owed | received: settled"
        );
        // What `Host::shut_down` does: the last event, then the channel closes.
        sink.send(ClientEvent::Stopping).unwrap();
        drop(sink);
        assert!(
            server.pending.wait_until_written(Duration::from_secs(5)),
            "(closed subscription): expected settled within 5 s | received: still owed"
        );
        assert_eq!(events.next_event().unwrap(), ClientEvent::Stopping);
    }

    #[test]
    fn a_watch_lists_its_connection_reads_through_the_stream_and_leaves_the_list_when_dropped() {
        let name = format!(r"\\.\pipe\SysPilot-Test.pipe-watch-{}", std::process::id());
        let security = SecurityDescriptor::from_sddl(&pipe_sddl()).unwrap();
        let mut server =
            PipeStream::from_handle(create_instance(&wide(&name), &security, true).unwrap());
        let mut client = PipeStream::connect(&name, 3000).unwrap();
        io::Write::write_all(&mut client, b"hello").unwrap();
        let handshakes = Handshakes::default();
        let listed = || handshakes.watched.lock().unwrap().len();

        let mut watch = handshakes.begin(&mut server, Duration::from_secs(60));
        assert_eq!(listed(), 1, "(entries while watched): expected 1");
        let mut received = [0u8; 5];
        io::Read::read_exact(watch.stream(), &mut received).unwrap();
        assert_eq!(&received, b"hello", "(bytes read through the watch): expected hello");
        drop(watch);
        assert_eq!(listed(), 0, "(entries after the watch is dropped): expected 0");
    }

    #[test]
    fn closed_client_is_detected_without_writing() {
        let name = format!(r"\\.\pipe\SysPilot-Test.pipe-peek-{}", std::process::id());
        let security = SecurityDescriptor::from_sddl(&pipe_sddl()).unwrap();
        let server =
            PipeStream::from_handle(create_instance(&wide(&name), &security, true).unwrap());
        let client = PipeStream::connect(&name, 3000).unwrap();
        assert!(client_is_connected(&server));
        drop(client);
        assert!(!client_is_connected(&server));
    }

    #[test]
    fn clients_trust_the_pipe_only_when_the_server_is_elevated() {
        let server = TestServer::start();
        match Client::connect(&server.instance) {
            Ok(_) => assert!(is_process_elevated(), "a pipe owned by a standard user was trusted"),
            Err(error) => {
                assert!(!is_process_elevated(), "{error:?}");
                assert!(matches!(error, syspilot_proto::ClientError::UntrustedServer), "{error:?}");
            }
        }
    }
}
