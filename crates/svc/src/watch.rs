//! Registry change notifications.
//!
//! Each watched key has an event that Windows signals when the key changes
//! and a thread-pool wait that turns the signal into an
//! [`Event::RegistryChanged`]. The thread pool multiplexes any number of
//! waits, so there is no 64-handle limit and no thread per key. Nothing
//! runs while nothing changes.

use std::ffi::c_void;
use std::ptr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use syspilot_engine::WatchSpec;
use syspilot_engine::win::{RegistryKey, open_key};
use syspilot_proto::win::OwnedHandle;
use windows_sys::Win32::System::Registry::{
    KEY_NOTIFY, REG_NOTIFY_CHANGE_LAST_SET, REG_NOTIFY_CHANGE_NAME, REG_NOTIFY_THREAD_AGNOSTIC,
    RegNotifyChangeKeyValue,
};
use windows_sys::Win32::System::Threading::{
    CloseThreadpoolWait, CreateEventW, CreateThreadpoolWait, PTP_CALLBACK_INSTANCE, PTP_WAIT,
    SetThreadpoolWait, WaitForThreadpoolWaitCallbacks,
};

use crate::events::{Event, EventQueue};

/// Notifications from one key within [`BURST_WINDOW`] before the watch is
/// paused. A key that something rewrites constantly must not turn into a
/// wake-up per write.
const BURST_LIMIT: u32 = 20;
const BURST_WINDOW: Duration = Duration::from_secs(1);
/// How long a bursting watch stays paused.
const BURST_PAUSE: Duration = Duration::from_secs(5);

/// What the thread-pool callback needs. Heap-allocated so its address stays
/// valid while the wait exists.
struct CallbackContext {
    queue: Arc<EventQueue>,
    id: u64,
}

/// Runs on a thread-pool thread when a watched key's event is signalled.
unsafe extern "system" fn on_key_changed(
    _instance: PTP_CALLBACK_INSTANCE,
    context: *mut c_void,
    _wait: PTP_WAIT,
    _result: u32,
) {
    // SAFETY: `context` is the `CallbackContext` registered with this wait.
    // `ActiveWatch::drop` waits for running callbacks before freeing it.
    let context = unsafe { &*context.cast::<CallbackContext>() };
    context.queue.push(Event::RegistryChanged(context.id));
}

/// One armed registry watch.
struct ActiveWatch {
    id: u64,
    spec: WatchSpec,
    key: RegistryKey,
    event: OwnedHandle,
    wait: PTP_WAIT,
    context: *mut CallbackContext,
    burst_started: Instant,
    burst_count: u32,
    /// Set while the watch is paused after a burst.
    resume_at: Option<Instant>,
}

impl ActiveWatch {
    fn open(spec: WatchSpec, id: u64, queue: &Arc<EventQueue>) -> Option<Self> {
        // A key that is missing or can't be opened is skipped; the next
        // reconcile tries again.
        let key = open_key(&spec.hive, &spec.key, KEY_NOTIFY).ok().flatten()?;
        // SAFETY: null attributes and name create an anonymous auto-reset
        // event, initially not signalled.
        let event = unsafe { CreateEventW(ptr::null(), 0, 0, ptr::null()) };
        // SAFETY: `CreateEventW` returned `event` to this caller alone, or
        // null on failure, which `new` refuses.
        let event = unsafe { OwnedHandle::new(event) }.ok()?;
        let context = Box::into_raw(Box::new(CallbackContext { queue: queue.clone(), id }));
        // SAFETY: the callback matches the required signature; `context`
        // stays valid until `drop` has waited for outstanding callbacks.
        let wait =
            unsafe { CreateThreadpoolWait(Some(on_key_changed), context.cast(), ptr::null()) };
        let mut watch = Self {
            id,
            spec,
            key,
            event,
            wait,
            context,
            burst_started: Instant::now(),
            burst_count: 0,
            resume_at: None,
        };
        // On failure `watch` is dropped here, which releases everything.
        (wait != 0 && watch.arm()).then_some(watch)
    }

    /// Asks for one notification of the next change. Returns `false` when
    /// the key can no longer be watched (it was deleted).
    fn arm(&mut self) -> bool {
        // SAFETY: `key` and `event` are valid for the lifetime of `self`.
        // The thread-agnostic flag keeps the registration alive regardless
        // of which thread made it.
        let status = unsafe {
            RegNotifyChangeKeyValue(
                self.key.raw(),
                i32::from(self.spec.subtree),
                REG_NOTIFY_CHANGE_NAME | REG_NOTIFY_CHANGE_LAST_SET | REG_NOTIFY_THREAD_AGNOSTIC,
                self.event.raw(),
                1,
            )
        };
        if status != 0 {
            return false;
        }
        // SAFETY: `wait` and `event` are valid; a null timeout waits
        // indefinitely.
        unsafe { SetThreadpoolWait(self.wait, self.event.raw(), ptr::null()) };
        true
    }
}

impl Drop for ActiveWatch {
    fn drop(&mut self) {
        if self.wait != 0 {
            // SAFETY: `wait` is valid. A null event clears the handle, which
            // stops new callbacks from being queued.
            unsafe { SetThreadpoolWait(self.wait, ptr::null_mut(), ptr::null()) };
            // SAFETY: `wait` is still valid. Waiting (and cancelling queued
            // callbacks) guarantees none is running when the context is freed
            // below.
            unsafe { WaitForThreadpoolWaitCallbacks(self.wait, 1) };
            // SAFETY: `wait` is valid, no callback is pending or running any
            // more, and it is closed exactly once.
            unsafe { CloseThreadpoolWait(self.wait) };
        }
        // SAFETY: `context` came from `Box::into_raw` in `open` and no
        // callback can use it any more (see above).
        drop(unsafe { Box::from_raw(self.context) });
        // The key and the event close as the fields drop, after this.
    }
}

/// The set of registry keys currently watched.
pub struct WatchSet {
    queue: Arc<EventQueue>,
    active: Vec<ActiveWatch>,
    next_id: u64,
}

impl WatchSet {
    /// An empty set that reports changes to `queue`.
    pub fn new(queue: Arc<EventQueue>) -> Self {
        Self { queue, active: Vec::new(), next_id: 1 }
    }

    /// Makes the watched keys equal to `wanted`: existing watches are kept,
    /// missing ones added, the rest removed. A key that cannot be opened is
    /// skipped; it is retried on the next call.
    ///
    /// Returns the watches this call armed. A watch reports only what changes
    /// after it was armed, so whatever changed in the keys they cover since
    /// the caller last read them has to be looked at by the caller.
    pub fn reconcile(&mut self, wanted: &[WatchSpec]) -> Vec<WatchSpec> {
        self.active.retain(|watch| wanted.contains(&watch.spec));
        let mut armed = Vec::new();
        for spec in wanted {
            if self.active.iter().any(|watch| watch.spec == *spec) {
                continue;
            }
            if let Some(watch) = ActiveWatch::open(spec.clone(), self.next_id, &self.queue) {
                self.active.push(watch);
                armed.push(spec.clone());
            }
            self.next_id += 1;
        }
        armed
    }

    /// Handles [`Event::RegistryChanged`]: re-arms the watch and returns
    /// what it watches, or `None` when the watch is gone or was just paused
    /// because the key changes too often.
    pub fn fired(&mut self, id: u64, now: Instant) -> Option<WatchSpec> {
        let position = self.active.iter().position(|watch| watch.id == id)?;
        let watch = &mut self.active[position];
        if now.duration_since(watch.burst_started) > BURST_WINDOW {
            watch.burst_started = now;
            watch.burst_count = 0;
        }
        watch.burst_count += 1;
        if watch.burst_count > BURST_LIMIT {
            // Stay disarmed for a while. `resume_due` re-arms and reports
            // the key as changed, so nothing that happened meanwhile is
            // missed.
            watch.resume_at = Some(now + BURST_PAUSE);
            return None;
        }
        // Arm before the caller reads the key, so a change that lands in
        // between still produces a notification.
        if watch.arm() {
            Some(watch.spec.clone())
        } else {
            // The key was deleted. Report the change; the next reconcile
            // picks a key that still exists.
            Some(self.active.remove(position).spec.clone())
        }
    }

    /// When the earliest paused watch should resume.
    pub fn next_resume(&self) -> Option<Instant> {
        self.active.iter().filter_map(|watch| watch.resume_at).min()
    }

    /// Re-arms the watches whose pause is over and returns them: their
    /// keys must be treated as changed.
    pub fn resume_due(&mut self, now: Instant) -> Vec<WatchSpec> {
        let mut resumed = Vec::new();
        self.active.retain_mut(|watch| {
            if watch.resume_at.is_none_or(|at| at > now) {
                return true;
            }
            watch.resume_at = None;
            watch.burst_count = 0;
            watch.burst_started = now;
            resumed.push(watch.spec.clone());
            watch.arm()
        });
        resumed
    }

    /// Number of keys being watched.
    #[cfg(test)]
    fn len(&self) -> usize {
        self.active.len()
    }

    /// The keys being watched, in the order they were opened.
    #[cfg(test)]
    pub(crate) fn specs(&self) -> Vec<WatchSpec> {
        self.active.iter().map(|watch| watch.spec.clone()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{EVENT_PATIENCE, wait_for_event};
    use syspilot_engine::os::{Hive, RegValue, Registry};
    use syspilot_engine::win::{WinRegistry, process_user_sid};
    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
    use windows_sys::Win32::System::Threading::WaitForSingleObject;

    /// A scratch key in the current user's hive, removed on drop.
    struct ScratchKey {
        hive: Hive,
        key: String,
    }

    impl ScratchKey {
        fn new(tag: &str) -> Self {
            let hive = Hive::User(process_user_sid().unwrap());
            let key = format!(r"Software\SysPilot-Test\watch-{tag}-{}", std::process::id());
            let scratch = Self { hive, key };
            scratch.write("Value", 0);
            scratch
        }

        fn write(&self, name: &str, value: u32) {
            WinRegistry.write(&self.hive, &self.key, name, &RegValue::from_dword(value)).unwrap();
        }

        fn spec(&self) -> WatchSpec {
            WatchSpec { hive: self.hive.clone(), key: self.key.clone(), subtree: false }
        }

        /// Deletes the key itself, while a watch may hold it open.
        fn delete(&self) {
            let registry = WinRegistry;
            for name in ["Value", "Other"] {
                registry.delete_value(&self.hive, &self.key, name).unwrap();
            }
            let deleted = registry.delete_key_if_empty(&self.hive, &self.key).unwrap();
            assert!(deleted, "(scratch key {}): expected it deleted | received: kept", self.key);
        }
    }

    impl Drop for ScratchKey {
        fn drop(&mut self) {
            let registry = WinRegistry;
            for name in ["Value", "Other"] {
                let _ = registry.delete_value(&self.hive, &self.key, name);
            }
            let _ = registry.delete_key_if_empty(&self.hive, &self.key);
            let _ = registry.delete_key_if_empty(&self.hive, r"Software\SysPilot-Test");
        }
    }

    /// Waits for the next `RegistryChanged` event, up to ten seconds.
    fn next_change(queue: &EventQueue) -> Option<u64> {
        wait_for_event(queue, EVENT_PATIENCE, |event| match event {
            Event::RegistryChanged(id) => Some(id),
            _ => None,
        })
    }

    #[test]
    fn change_to_a_watched_key_is_reported_and_the_watch_re_arms() {
        let scratch = ScratchKey::new("change");
        let queue = EventQueue::new().unwrap();
        let mut watches = WatchSet::new(queue.clone());
        watches.reconcile(&[scratch.spec()]);
        assert_eq!(watches.len(), 1);

        for round in 1..=3 {
            scratch.write("Value", round);
            let id = next_change(&queue).expect("a change notification within ten seconds");
            assert_eq!(watches.fired(id, Instant::now()), Some(scratch.spec()), "round {round}");
        }
    }

    #[test]
    fn reconcile_keeps_existing_watches_and_drops_unwanted_ones() {
        let first = ScratchKey::new("keep");
        let second = ScratchKey::new("drop");
        let queue = EventQueue::new().unwrap();
        let mut watches = WatchSet::new(queue.clone());
        watches.reconcile(&[first.spec(), second.spec()]);
        assert_eq!(watches.len(), 2);

        watches.reconcile(&[first.spec()]);
        assert_eq!(watches.len(), 1);
        second.write("Value", 9);
        first.write("Value", 9);
        let id = next_change(&queue).unwrap();
        assert_eq!(
            watches.fired(id, Instant::now()),
            Some(first.spec()),
            "only the kept key reports"
        );
    }

    /// The host looks again at what a new watch covers, because the watch
    /// reports only what happens after it is armed.
    #[test]
    fn reconcile_returns_the_watches_it_armed_and_not_those_it_kept_or_could_not_open() {
        let first = ScratchKey::new("armed-first");
        let second = ScratchKey::new("armed-second");
        let missing = WatchSpec {
            hive: Hive::Machine,
            key: r"SOFTWARE\SysPilot-Test\no-such-key".into(),
            subtree: false,
        };
        let mut watches = WatchSet::new(EventQueue::new().unwrap());

        assert_eq!(
            watches.reconcile(&[first.spec(), missing.clone()]),
            [first.spec()],
            "(first call): expected the key that opened, not the missing one"
        );
        assert_eq!(
            watches.reconcile(&[first.spec(), second.spec(), missing]),
            [second.spec()],
            "(second call): expected only the new key, not the kept one or the missing one"
        );
        assert_eq!(
            watches.reconcile(&[first.spec(), second.spec()]),
            Vec::<WatchSpec>::new(),
            "(third call): expected nothing armed when nothing is new"
        );
    }

    #[test]
    fn a_watch_that_moves_down_from_an_ancestor_to_a_new_key_is_returned_as_armed() {
        let scratch = ScratchKey::new("moves");
        let ancestor = WatchSpec {
            hive: scratch.hive.clone(),
            key: r"Software\SysPilot-Test".into(),
            subtree: false,
        };
        let mut watches = WatchSet::new(EventQueue::new().unwrap());
        assert_eq!(watches.reconcile(std::slice::from_ref(&ancestor)), [ancestor]);

        // The key appears and the caller wants it watched instead.
        assert_eq!(
            watches.reconcile(&[scratch.spec()]),
            [scratch.spec()],
            "(watch moved down to the key): expected it armed again"
        );
        assert_eq!(watches.len(), 1, "(watches after the move): expected the ancestor dropped");
    }

    #[test]
    fn a_watch_whose_key_was_deleted_is_reported_once_and_dropped() {
        let scratch = ScratchKey::new("deleted");
        let queue = EventQueue::new().unwrap();
        let mut watches = WatchSet::new(queue.clone());
        watches.reconcile(&[scratch.spec()]);
        assert_eq!(watches.len(), 1);

        scratch.delete();
        let id = next_change(&queue).expect("a change notification within ten seconds");
        // Re-arming a deleted key fails: the change is still reported, so
        // the caller looks at the key, and the watch is gone for the next
        // reconcile to replace.
        assert_eq!(
            watches.fired(id, Instant::now()),
            Some(scratch.spec()),
            "(fired for a deleted key): expected the change reported"
        );
        assert_eq!(
            watches.len(),
            0,
            "(watches after the key was deleted): expected the watch dropped"
        );
        assert_eq!(watches.fired(id, Instant::now()), None, "(second fire): expected a stale id");
    }

    #[test]
    fn a_paused_watch_whose_key_vanished_is_reported_as_changed_and_dropped() {
        let scratch = ScratchKey::new("vanished");
        let queue = EventQueue::new().unwrap();
        let mut watches = WatchSet::new(queue.clone());
        watches.reconcile(&[scratch.spec()]);

        let burst_time = Instant::now();
        for round in 0..=BURST_LIMIT {
            scratch.write("Value", round + 1);
            let id = next_change(&queue).unwrap();
            watches.fired(id, burst_time);
        }
        let resume_at = watches.next_resume().expect("a paused watch has a resume time");

        // The key goes while the watch sleeps; nothing was armed to see it.
        scratch.delete();
        assert_eq!(
            watches.resume_due(resume_at),
            [scratch.spec()],
            "(resume of a paused watch): expected its key reported as changed"
        );
        assert_eq!(watches.len(), 0, "(watches after resume): expected the vanished key dropped");
        assert_eq!(watches.next_resume(), None, "(resume time of a dropped watch)");
    }

    #[test]
    fn a_change_queued_for_a_watch_that_was_reconciled_away_is_ignored() {
        let scratch = ScratchKey::new("stale");
        let queue = EventQueue::new().unwrap();
        let mut watches = WatchSet::new(queue.clone());
        watches.reconcile(&[scratch.spec()]);

        // The callback has run and its event is queued when the watch goes.
        scratch.write("Value", 1);
        // SAFETY: the handle is valid for the lifetime of `queue`.
        let signalled = unsafe { WaitForSingleObject(queue.signal(), 10_000) };
        assert_eq!(signalled, WAIT_OBJECT_0, "(change notification): expected one within 10 s");
        watches.reconcile(&[]);
        assert_eq!(watches.len(), 0);
        let Some(Event::RegistryChanged(id)) = queue.pop() else {
            panic!("(queue): expected the change queued before the watch went");
        };
        assert_eq!(
            watches.fired(id, Instant::now()),
            None,
            "(fired for a reconciled-away watch): expected it ignored"
        );
    }

    #[test]
    fn dropping_a_watch_while_its_callback_may_be_queued_is_safe() {
        // Dropping waits for callbacks that are running and cancels the ones
        // queued, which is what lets it free the context they read. A
        // callback that wins the race leaves an event behind; one that loses
        // leaves none. Either way, nothing crashes and the id is stale.
        for round in 0..50 {
            let scratch = ScratchKey::new(&format!("race{round}"));
            let queue = EventQueue::new().unwrap();
            let mut watches = WatchSet::new(queue.clone());
            watches.reconcile(&[scratch.spec()]);
            scratch.write("Value", round + 1);
            watches.reconcile(&[]);
            while let Some(event) = queue.pop() {
                if let Event::RegistryChanged(id) = event {
                    assert_eq!(
                        watches.fired(id, Instant::now()),
                        None,
                        "(round {round}, fired for a dropped watch): expected it ignored"
                    );
                }
            }
        }
    }

    #[test]
    fn missing_key_is_skipped() {
        let queue = EventQueue::new().unwrap();
        let mut watches = WatchSet::new(queue);
        let missing = WatchSpec {
            hive: Hive::Machine,
            key: r"SOFTWARE\SysPilot-Test\no-such-key".into(),
            subtree: false,
        };
        watches.reconcile(&[missing]);
        assert_eq!(watches.len(), 0);
    }

    #[test]
    fn unknown_watch_id_is_ignored() {
        let mut watches = WatchSet::new(EventQueue::new().unwrap());
        assert_eq!(watches.fired(42, Instant::now()), None);
    }

    #[test]
    fn bursting_key_is_paused_then_resumed_as_changed() {
        let scratch = ScratchKey::new("burst");
        let queue = EventQueue::new().unwrap();
        let mut watches = WatchSet::new(queue.clone());
        watches.reconcile(&[scratch.spec()]);

        // One instant for the whole burst: the outcome must not depend on
        // how fast this machine delivers notifications.
        let burst_time = Instant::now();
        let mut paused = false;
        for round in 0..=BURST_LIMIT {
            // Always a new value: Windows does not notify for a write that
            // leaves the data unchanged.
            scratch.write("Value", round + 1);
            let id = next_change(&queue).unwrap();
            paused = watches.fired(id, burst_time).is_none();
        }
        assert!(paused, "the watch kept re-arming after {BURST_LIMIT} notifications in a second");
        let resume_at = watches.next_resume().expect("a paused watch has a resume time");

        assert!(watches.resume_due(burst_time).is_empty(), "the pause is not over yet");
        assert_eq!(watches.resume_due(resume_at), [scratch.spec()]);
        assert_eq!(watches.next_resume(), None);

        // Armed again: the next change is reported.
        scratch.write("Other", 1);
        let id = next_change(&queue).unwrap();
        assert_eq!(watches.fired(id, resume_at), Some(scratch.spec()));
    }
}
