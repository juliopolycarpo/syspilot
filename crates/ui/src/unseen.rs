//! Learning when nothing of the app's window can be seen: it is minimised, or
//! the Windows session is locked or disconnected.
//!
//! The toolkit reports the window's size once, at the start, and nothing when
//! the window is minimised or restored, so the app listens to the window's own
//! `WM_SIZE` messages instead. The same window gets `WM_WTSSESSION_CHANGE` once
//! it has asked for session notifications: a locked screen, a switch to another
//! user and a disconnected remote session all show nothing of the app.
//! [`watch`] subclasses the window; the callback runs on the thread that owns
//! the window, which is the thread of the app's components, so it may queue a
//! message for them.

use std::cell::Cell;
use std::rc::Rc;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::RemoteDesktop::{
    NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification, WTSUnRegisterSessionNotification,
};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumThreadWindows, GetClassNameW, IsIconic, SIZE_MAXIMIZED, SIZE_MINIMIZED, SIZE_RESTORED,
    WM_DESTROY, WM_NCDESTROY, WM_SIZE, WM_WTSSESSION_CHANGE, WTS_CONSOLE_CONNECT,
    WTS_CONSOLE_DISCONNECT, WTS_REMOTE_CONNECT, WTS_REMOTE_DISCONNECT, WTS_SESSION_LOCK,
    WTS_SESSION_UNLOCK,
};

/// The class of the top-level window WinUI 3 makes for a desktop app.
const MAIN_WINDOW_CLASS: &str = "WinUIDesktopWin32WindowClass";

/// Identifies this subclass on a window: a window can have several, told
/// apart by procedure and identifier.
const SUBCLASS_ID: usize = 1;

/// What a `WM_SIZE` message says about the window being minimised: `Some`
/// for a change of state, `None` for the other kinds of resize (`SIZE_MAXSHOW`
/// and `SIZE_MAXHIDE` concern the windows that a pop-up hides or shows).
fn minimised_by_size_type(size_type: usize) -> Option<bool> {
    match u32::try_from(size_type).ok()? {
        SIZE_MINIMIZED => Some(true),
        SIZE_RESTORED | SIZE_MAXIMIZED => Some(false),
        _ => None,
    }
}

/// The reasons the window may be out of sight. Each is kept apart, so that
/// ending one (an unlock) doesn't show a window that is still minimised, and a
/// restore doesn't show one on a locked screen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Reasons {
    minimised: bool,
    locked: bool,
    /// The session has no display attached: a switch to another user, or a
    /// remote session that was disconnected.
    disconnected: bool,
}

impl Reasons {
    /// Whether nothing of the window can be seen.
    fn unseen(self) -> bool {
        self.minimised || self.locked || self.disconnected
    }

    /// What a `WM_WTSSESSION_CHANGE` event (its `wparam`) does to the reasons.
    /// The other events (`WTS_SESSION_LOGON`, `WTS_SESSION_REMOTE_CONTROL` and
    /// the rest) change none.
    fn after_session_event(self, event: usize) -> Self {
        let Ok(event) = u32::try_from(event) else {
            return self;
        };
        match event {
            WTS_SESSION_LOCK => Self { locked: true, ..self },
            WTS_SESSION_UNLOCK => Self { locked: false, ..self },
            WTS_CONSOLE_DISCONNECT | WTS_REMOTE_DISCONNECT => Self { disconnected: true, ..self },
            WTS_CONSOLE_CONNECT | WTS_REMOTE_CONNECT => Self { disconnected: false, ..self },
            _ => self,
        }
    }
}

/// What the subclass keeps for a window: the reasons it is out of sight, and
/// who to tell when that changes. Behind the subclass's reference data, so it
/// is only reached through a shared reference: the callback may run again from
/// inside itself.
struct Watch {
    reasons: Cell<Reasons>,
    /// Whether the window asked for session notifications, and so has to give
    /// them up before it is destroyed.
    session_registered: bool,
    on_change: Box<dyn Fn(bool)>,
}

impl Watch {
    /// Takes in `change` of the reasons, and tells of the result when whether
    /// the window is unseen differs from what was told last: a window that is
    /// maximised, then restored, or one that is locked while minimised, says
    /// nothing the second time.
    fn change(&self, change: impl FnOnce(Reasons) -> Reasons) {
        let before = self.reasons.get();
        let after = change(before);
        self.reasons.set(after);
        if before.unseen() != after.unseen() {
            (self.on_change)(after.unseen());
        }
    }
}

/// Calls `on_change(true)` when `window` becomes unseen (minimised, or the
/// session locked or disconnected) and `on_change(false)` when it is seen
/// again (restored or maximised, and the session unlocked and connected), and
/// never twice in a row with the same value. Returns whether the window is
/// unseen now, which `on_change` is not called for, or `None` when it can't be
/// watched: `window` must belong to the calling thread, and `on_change` runs
/// on it.
///
/// The session is taken as unlocked and connected when the watch starts: the
/// app is opened by someone using the session. Without session notifications
/// (the request failed), only minimising is watched.
///
/// The watch ends with the window, which drops `on_change`. Call it once per
/// window: a second call replaces the first watch's data and leaks it.
pub fn watch(window: HWND, on_change: impl Fn(bool) + 'static) -> Option<bool> {
    // SAFETY: `IsIconic` only reads the window's state and accepts any handle.
    let minimised = unsafe { IsIconic(window) } != 0;
    let reasons = Reasons { minimised, ..Reasons::default() };
    // SAFETY: registers a window handle for messages; it fails, and the watch
    // goes without session notifications, for a window that doesn't exist or
    // belongs to another thread.
    let session_registered =
        unsafe { WTSRegisterSessionNotification(window, NOTIFY_FOR_THIS_SESSION) } != 0;
    // The subclass owns one strong reference, which `WM_NCDESTROY` gives up.
    // Each message in flight holds another for as long as it runs (see
    // `hold_watch`), so a callback that destroys its own window can't free the
    // state it is running from.
    let state = Rc::into_raw(Rc::new(Watch {
        reasons: Cell::new(reasons),
        session_registered,
        on_change: Box::new(on_change),
    }));
    // SAFETY: `watch_procedure` matches `SUBCLASSPROC`; `state` is the
    // subclass's strong reference, which `watch_procedure` takes back when the
    // window is destroyed. The call fails for a window of another thread.
    let installed =
        unsafe { SetWindowSubclass(window, Some(watch_procedure), SUBCLASS_ID, state as usize) };
    if installed == 0 {
        if session_registered {
            // SAFETY: undoes the registration made above for the same window.
            unsafe { WTSUnRegisterSessionNotification(window) };
        }
        // SAFETY: the subclass was not installed, so its reference is still
        // the one `into_raw` gave up, and nothing else has `state`.
        drop(unsafe { Rc::from_raw(state) });
        return None;
    }
    Some(reasons.unseen())
}

/// Takes a strong reference to the watch behind a subclass's reference data,
/// to keep it alive for one message.
///
/// # Safety
///
/// `state` must be the pointer `watch` made with `Rc::into_raw`, and the
/// subclass's own reference must not have been given up yet.
unsafe fn hold_watch(state: usize) -> Rc<Watch> {
    let pointer = state as *const Watch;
    // SAFETY: the caller says `pointer` came from `Rc::into_raw` and the
    // subclass's reference is alive, so the count is at least one.
    unsafe { Rc::increment_strong_count(pointer) };
    // SAFETY: the count was raised above, so this reference is ours to drop.
    unsafe { Rc::from_raw(pointer) }
}

/// The subclass's window procedure.
unsafe extern "system" fn watch_procedure(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _subclass_id: usize,
    state: usize,
) -> LRESULT {
    // SAFETY: `state` is what `watch` gave `SetWindowSubclass`, and the
    // subclass's reference is given up only at `WM_NCDESTROY`, the last message
    // the window gets. This reference keeps the watch alive until the handler
    // returns, also when a callback destroys the window and `WM_NCDESTROY`
    // arrives from inside it.
    let watch = unsafe { hold_watch(state) };
    match message {
        WM_SIZE => {
            if let Some(minimised) = minimised_by_size_type(wparam) {
                watch.change(|reasons| Reasons { minimised, ..reasons });
            }
        }
        WM_WTSSESSION_CHANGE => {
            watch.change(|reasons| reasons.after_session_event(wparam));
        }
        WM_DESTROY => {
            if watch.session_registered {
                // SAFETY: gives up the registration `watch` made for this
                // window, which still exists: the call the documentation asks
                // for when the window is destroyed.
                unsafe { WTSUnRegisterSessionNotification(window) };
            }
        }
        WM_NCDESTROY => {
            // SAFETY: removing this window's own subclass from inside its
            // procedure is what the documentation prescribes for this
            // message.
            unsafe { RemoveWindowSubclass(window, Some(watch_procedure), SUBCLASS_ID) };
            // SAFETY: the subclass is gone, so no later message reaches
            // `state`; this gives up the reference `watch` leaked for this
            // moment. Any message still running holds its own.
            drop(unsafe { Rc::from_raw(state as *const Watch) });
        }
        _ => {}
    }
    // SAFETY: passes the message on with the arguments it came with.
    unsafe { DefSubclassProc(window, message, wparam, lparam) }
}

/// What one try at watching the main window came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// There was no main window yet.
    NoWindow,
    /// The window is watched.
    Watched,
    /// The window exists and can't be watched (it belongs to another thread,
    /// or the subclass was refused): trying again would fail the same way.
    Refused,
}

/// How far the app is in getting its main window watched. The toolkit runs
/// the effects of the first draw before it creates the window (reactor
/// 0.101), so the window can't be looked for there. The app looks from its
/// messages instead, which come once the window exists, until a try finds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lookup {
    /// Not watched yet; `misses` tries found no window.
    Searching { misses: u8 },
    /// Watching the window.
    Watching,
    /// Not watching, and not trying any more.
    GaveUp,
}

impl Lookup {
    /// The tries that may find no window before the app stops looking: a
    /// toolkit that names its window otherwise would be asked on every message
    /// for nothing. The window exists from the first message on, so a few
    /// are plenty.
    pub const MAX_MISSES: u8 = 8;

    /// The state before the first try.
    pub const START: Self = Self::Searching { misses: 0 };

    /// Whether the next message should try to watch the window.
    pub fn should_try(self) -> bool {
        matches!(self, Self::Searching { .. })
    }

    /// The state after a try that came to `outcome`. A state that is not
    /// searching stays as it is.
    pub fn after(self, outcome: Outcome) -> Self {
        let Self::Searching { misses } = self else {
            return self;
        };
        match outcome {
            Outcome::Watched => Self::Watching,
            Outcome::Refused => Self::GaveUp,
            Outcome::NoWindow if misses + 1 >= Self::MAX_MISSES => Self::GaveUp,
            Outcome::NoWindow => Self::Searching { misses: misses + 1 },
        }
    }
}

/// The app's top-level window, found among the windows of the calling thread:
/// the toolkit gives no handle to it. `None` before the window exists.
pub fn main_window() -> Option<HWND> {
    window_of_class(MAIN_WINDOW_CLASS)
}

/// What [`window_of_class`] asks the enumeration, and where it puts the answer.
struct Search<'a> {
    class: &'a str,
    found: HWND,
}

/// The first top-level window of the calling thread whose class is `class`.
fn window_of_class(class: &str) -> Option<HWND> {
    let mut search = Search { class, found: std::ptr::null_mut() };
    // SAFETY: `GetCurrentThreadId` has no preconditions.
    let thread = unsafe { GetCurrentThreadId() };
    // SAFETY: `pick_of_class` matches `WNDENUMPROC` and reads `Search`
    // through the pointer, which refers to `search`; the enumeration is over
    // when the call returns.
    unsafe { EnumThreadWindows(thread, Some(pick_of_class), (&raw mut search) as LPARAM) };
    (!search.found.is_null()).then_some(search.found)
}

/// Stops the enumeration at the first window of the searched class.
unsafe extern "system" fn pick_of_class(window: HWND, search: LPARAM) -> i32 {
    // SAFETY: `search` is the address of `window_of_class`'s `Search`, which
    // is alive and not otherwise used for the whole enumeration.
    let search = unsafe { &mut *(search as *mut Search) };
    // One more than the class's length, so that a longer name is cut and
    // can't match; one more for the terminating NUL.
    let mut name = vec![0u16; search.class.encode_utf16().count() + 2];
    // SAFETY: `name` is a writable buffer of the length given.
    let length = unsafe { GetClassNameW(window, name.as_mut_ptr(), name.len() as i32) };
    // Window class names are not case sensitive: the system reports its
    // `STATIC` class as `Static`.
    let reported = String::from_utf16_lossy(&name[..length.max(0) as usize]);
    let matches = reported.eq_ignore_ascii_case(search.class);
    if matches {
        search.found = window;
    }
    // Nonzero continues the enumeration.
    i32::from(!matches)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, SIZE_MAXHIDE, SendMessageW, WS_MINIMIZE,
        WS_OVERLAPPEDWINDOW,
    };

    use super::*;

    /// A top-level window of the system's `STATIC` class that is never shown,
    /// destroyed when it goes out of scope, also when a test fails.
    struct HiddenWindow(HWND);

    impl HiddenWindow {
        fn create(style: u32) -> Self {
            Self::create_of_class("STATIC", style)
        }

        fn create_of_class(class: &str, style: u32) -> Self {
            let class: Vec<u16> = class.encode_utf16().chain([0]).collect();
            // SAFETY: the class name is NUL-terminated and outlives the call;
            // the other pointers are null, which means none.
            let window = unsafe {
                CreateWindowExW(
                    0,
                    class.as_ptr(),
                    std::ptr::null(),
                    style,
                    0,
                    0,
                    100,
                    100,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null(),
                )
            };
            assert!(
                !window.is_null(),
                "(CreateWindowExW {class:?}): expected a window | received: none"
            );
            Self(window)
        }

        /// Sends the window the `WM_SIZE` that comes with `size_type`.
        fn resized(&self, size_type: u32) {
            // SAFETY: the window is alive and belongs to this thread; the
            // message carries no pointers.
            unsafe { SendMessageW(self.0, WM_SIZE, size_type as WPARAM, 0) };
        }

        /// Sends the window the `WM_WTSSESSION_CHANGE` that the system sends
        /// for `event`, as if the session had changed (nothing is locked).
        fn session_event(&self, event: u32) {
            // SAFETY: the window is alive and belongs to this thread; the
            // message carries no pointers, and its `lparam` is a session id
            // that the subclass doesn't read.
            unsafe { SendMessageW(self.0, WM_WTSSESSION_CHANGE, event as WPARAM, 0) };
        }
    }

    impl Drop for HiddenWindow {
        fn drop(&mut self) {
            // SAFETY: the window is alive unless a test destroyed it already,
            // in which case this fails and there is nothing left to do.
            unsafe { DestroyWindow(self.0) };
        }
    }

    /// Records what a watch told.
    #[derive(Clone, Default)]
    struct Told(Rc<RefCell<Vec<bool>>>);

    impl Told {
        fn callback(&self) -> impl Fn(bool) + 'static {
            let told = Rc::clone(&self.0);
            move |minimised| told.borrow_mut().push(minimised)
        }

        fn all(&self) -> Vec<bool> {
            self.0.borrow().clone()
        }
    }

    #[test]
    fn the_app_keeps_looking_for_its_window_until_a_try_finds_it() {
        // The first messages come before the window can be found, as with a
        // toolkit that creates it late.
        let mut lookup = Lookup::START;
        assert!(lookup.should_try(), "(start): expected a try on the first message");
        for _ in 0..3 {
            lookup = lookup.after(Outcome::NoWindow);
            assert!(lookup.should_try(), "(no window yet): expected another try | {lookup:?}");
        }
        lookup = lookup.after(Outcome::Watched);
        assert_eq!(lookup, Lookup::Watching, "(window found): expected it watched");
        assert!(!lookup.should_try(), "(watching): expected no more tries");
        assert_eq!(
            lookup.after(Outcome::NoWindow),
            Lookup::Watching,
            "(watching): expected no change"
        );
    }

    #[test]
    fn the_app_stops_looking_after_a_few_tries_without_a_window() {
        let mut lookup = Lookup::START;
        for tries in 1..Lookup::MAX_MISSES {
            lookup = lookup.after(Outcome::NoWindow);
            assert!(lookup.should_try(), "(after {tries} misses): expected it to keep trying");
        }
        lookup = lookup.after(Outcome::NoWindow);
        assert_eq!(
            lookup,
            Lookup::GaveUp,
            "(after {} misses): expected it to give up | received: {lookup:?}",
            Lookup::MAX_MISSES
        );
        assert!(!lookup.should_try());
        assert_eq!(lookup.after(Outcome::Watched), Lookup::GaveUp, "(gave up): expected no change");
    }

    #[test]
    fn a_window_that_can_not_be_watched_is_not_tried_again() {
        let lookup = Lookup::START.after(Outcome::NoWindow).after(Outcome::Refused);
        assert_eq!(lookup, Lookup::GaveUp, "(refused window): expected it given up");
    }

    #[test]
    fn size_types_that_change_the_state_say_which() {
        for (name, size_type, expected) in [
            ("SIZE_MINIMIZED", SIZE_MINIMIZED as usize, Some(true)),
            ("SIZE_RESTORED", SIZE_RESTORED as usize, Some(false)),
            ("SIZE_MAXIMIZED", SIZE_MAXIMIZED as usize, Some(false)),
            ("SIZE_MAXHIDE", SIZE_MAXHIDE as usize, None),
            ("a value wider than 32 bits", usize::MAX, None),
        ] {
            let received = minimised_by_size_type(size_type);
            assert_eq!(
                received, expected,
                "(WM_SIZE {name}): expected minimised: {expected:?} | received: {received:?}"
            );
        }
    }

    #[test]
    fn session_events_set_and_clear_their_own_reason() {
        let none = Reasons::default();
        for (name, event, before, expected) in [
            ("WTS_SESSION_LOCK", WTS_SESSION_LOCK, none, Reasons { locked: true, ..none }),
            ("WTS_SESSION_UNLOCK", WTS_SESSION_UNLOCK, Reasons { locked: true, ..none }, none),
            (
                "WTS_CONSOLE_DISCONNECT",
                WTS_CONSOLE_DISCONNECT,
                none,
                Reasons { disconnected: true, ..none },
            ),
            (
                "WTS_REMOTE_DISCONNECT",
                WTS_REMOTE_DISCONNECT,
                none,
                Reasons { disconnected: true, ..none },
            ),
            (
                "WTS_CONSOLE_CONNECT",
                WTS_CONSOLE_CONNECT,
                Reasons { disconnected: true, ..none },
                none,
            ),
            (
                "WTS_REMOTE_CONNECT",
                WTS_REMOTE_CONNECT,
                Reasons { disconnected: true, ..none },
                none,
            ),
            // Connecting doesn't unlock, and unlocking doesn't connect.
            (
                "WTS_REMOTE_CONNECT while locked",
                WTS_REMOTE_CONNECT,
                Reasons { locked: true, disconnected: true, ..none },
                Reasons { locked: true, ..none },
            ),
            (
                "WTS_SESSION_UNLOCK while disconnected",
                WTS_SESSION_UNLOCK,
                Reasons { locked: true, disconnected: true, ..none },
                Reasons { disconnected: true, ..none },
            ),
            // Unlocking doesn't restore a minimised window.
            (
                "WTS_SESSION_UNLOCK while minimised",
                WTS_SESSION_UNLOCK,
                Reasons { minimised: true, locked: true, ..none },
                Reasons { minimised: true, ..none },
            ),
            // `WTS_SESSION_LOGON` (5) and `WTS_SESSION_REMOTE_CONTROL` (9).
            (
                "WTS_SESSION_LOGON",
                5,
                Reasons { locked: true, ..none },
                Reasons { locked: true, ..none },
            ),
            ("WTS_SESSION_REMOTE_CONTROL", 9, none, none),
        ] {
            let received = before.after_session_event(event as usize);
            assert_eq!(
                received, expected,
                "({name}): expected reasons: {expected:?} | received: {received:?}"
            );
        }
        let received = none.after_session_event(usize::MAX);
        assert_eq!(
            received, none,
            "(an event wider than 32 bits): expected no change | received: {received:?}"
        );
    }

    #[test]
    fn a_window_is_unseen_for_any_one_of_its_reasons() {
        let none = Reasons::default();
        for (name, reasons, expected) in [
            ("none", none, false),
            ("minimised", Reasons { minimised: true, ..none }, true),
            ("locked", Reasons { locked: true, ..none }, true),
            ("disconnected", Reasons { disconnected: true, ..none }, true),
            ("all three", Reasons { minimised: true, locked: true, disconnected: true }, true),
        ] {
            let received = reasons.unseen();
            assert_eq!(
                received, expected,
                "({name}): expected unseen: {expected} | received: {received}"
            );
        }
    }

    #[test]
    fn a_locked_session_is_told_once_and_the_unlock_brings_the_window_back() {
        let window = HiddenWindow::create(WS_OVERLAPPEDWINDOW);
        let told = Told::default();
        assert_eq!(watch(window.0, told.callback()), Some(false));

        window.session_event(WTS_SESSION_LOCK);
        window.session_event(WTS_SESSION_LOCK);
        assert_eq!(told.all(), [true], "(locked twice): expected one report");

        window.session_event(WTS_SESSION_UNLOCK);
        window.session_event(WTS_SESSION_UNLOCK);
        assert_eq!(told.all(), [true, false], "(unlocked twice): expected one more report");
    }

    #[test]
    fn a_disconnected_session_is_unseen_until_it_connects() {
        let window = HiddenWindow::create(WS_OVERLAPPEDWINDOW);
        let told = Told::default();
        watch(window.0, told.callback());

        // A switch to another user, then back.
        window.session_event(WTS_CONSOLE_DISCONNECT);
        window.session_event(WTS_CONSOLE_CONNECT);
        assert_eq!(
            told.all(),
            [true, false],
            "(console disconnect, connect): expected a round trip"
        );

        // A remote session that drops, then is taken up again.
        window.session_event(WTS_REMOTE_DISCONNECT);
        window.session_event(WTS_REMOTE_CONNECT);
        assert_eq!(
            told.all(),
            [true, false, true, false],
            "(remote disconnect, connect): expected a round trip"
        );
    }

    #[test]
    fn a_session_that_connects_while_locked_stays_unseen_until_the_unlock() {
        let window = HiddenWindow::create(WS_OVERLAPPEDWINDOW);
        let told = Told::default();
        watch(window.0, told.callback());

        window.session_event(WTS_SESSION_LOCK);
        window.session_event(WTS_REMOTE_DISCONNECT);
        window.session_event(WTS_REMOTE_CONNECT);
        assert_eq!(told.all(), [true], "(connected while locked): expected no report");
        window.session_event(WTS_SESSION_UNLOCK);
        assert_eq!(told.all(), [true, false], "(unlocked): expected the return");
    }

    #[test]
    fn a_lock_while_minimised_stays_unseen_through_the_restore_until_the_unlock() {
        let window = HiddenWindow::create(WS_OVERLAPPEDWINDOW);
        let told = Told::default();
        watch(window.0, told.callback());

        window.resized(SIZE_MINIMIZED);
        window.session_event(WTS_SESSION_LOCK);
        assert_eq!(told.all(), [true], "(locked while minimised): expected no second report");

        // Restored on the lock screen, which shows nothing of the window.
        window.resized(SIZE_RESTORED);
        assert_eq!(told.all(), [true], "(restored while locked): expected no report");

        window.session_event(WTS_SESSION_UNLOCK);
        assert_eq!(told.all(), [true, false], "(unlocked, restored): expected the return");
    }

    #[test]
    fn an_unlock_while_minimised_stays_unseen_until_the_restore() {
        let window = HiddenWindow::create(WS_OVERLAPPEDWINDOW);
        let told = Told::default();
        watch(window.0, told.callback());

        window.session_event(WTS_SESSION_LOCK);
        window.resized(SIZE_MINIMIZED);
        window.session_event(WTS_SESSION_UNLOCK);
        assert_eq!(told.all(), [true], "(unlocked while minimised): expected no report");

        window.resized(SIZE_RESTORED);
        assert_eq!(told.all(), [true, false], "(restored): expected the return");
    }

    #[test]
    fn a_session_event_that_is_not_a_lock_or_a_connection_says_nothing() {
        let window = HiddenWindow::create(WS_OVERLAPPEDWINDOW);
        let told = Told::default();
        watch(window.0, told.callback());

        for event in [5, 6, 9, 10] {
            window.session_event(event);
        }
        assert!(told.all().is_empty(), "(logon, logoff, remote control): expected no report");
    }

    #[test]
    fn a_window_that_starts_minimised_stays_unseen_through_a_lock_and_unlock() {
        let window = HiddenWindow::create(WS_OVERLAPPEDWINDOW | WS_MINIMIZE);
        let told = Told::default();
        assert_eq!(watch(window.0, told.callback()), Some(true));

        window.session_event(WTS_SESSION_LOCK);
        window.session_event(WTS_SESSION_UNLOCK);
        assert!(told.all().is_empty(), "(lock, unlock while minimised): expected no report");
    }

    #[test]
    fn a_window_that_is_minimised_then_restored_says_so_once_each() {
        let window = HiddenWindow::create(WS_OVERLAPPEDWINDOW);
        let told = Told::default();
        assert_eq!(watch(window.0, told.callback()), Some(false));

        window.resized(SIZE_MINIMIZED);
        window.resized(SIZE_MINIMIZED);
        assert_eq!(told.all(), [true], "(minimised twice): expected one report");

        window.resized(SIZE_RESTORED);
        window.resized(SIZE_RESTORED);
        assert_eq!(told.all(), [true, false], "(restored twice): expected one more report");
    }

    #[test]
    fn maximising_a_minimised_window_brings_it_back() {
        let window = HiddenWindow::create(WS_OVERLAPPEDWINDOW);
        let told = Told::default();
        watch(window.0, told.callback());

        window.resized(SIZE_MINIMIZED);
        window.resized(SIZE_MAXIMIZED);
        assert_eq!(told.all(), [true, false], "(maximised from minimised): expected a return");

        // Maximising a window that is not minimised changes nothing.
        window.resized(SIZE_MAXIMIZED);
        window.resized(SIZE_RESTORED);
        assert_eq!(told.all(), [true, false], "(maximised, then restored): expected no report");
    }

    #[test]
    fn a_resize_that_is_not_a_change_of_state_says_nothing() {
        let window = HiddenWindow::create(WS_OVERLAPPEDWINDOW);
        let told = Told::default();
        watch(window.0, told.callback());

        window.resized(SIZE_MINIMIZED);
        window.resized(SIZE_MAXHIDE);
        assert_eq!(told.all(), [true], "(SIZE_MAXHIDE while minimised): expected no report");
    }

    #[test]
    fn a_window_that_starts_minimised_is_returned_not_told() {
        let window = HiddenWindow::create(WS_OVERLAPPEDWINDOW | WS_MINIMIZE);
        let told = Told::default();
        assert_eq!(watch(window.0, told.callback()), Some(true));
        assert!(told.all().is_empty(), "(minimised at the start): expected the answer, not a call");

        // Already minimised: the same news is not news.
        window.resized(SIZE_MINIMIZED);
        assert!(told.all().is_empty(), "(minimised again): expected no report");
        window.resized(SIZE_RESTORED);
        assert_eq!(told.all(), [false], "(restored): expected a report");
    }

    #[test]
    fn destroying_the_window_ends_the_watch_and_drops_the_callback() {
        /// Says when it is dropped.
        struct Flag(Rc<RefCell<bool>>);
        impl Drop for Flag {
            fn drop(&mut self) {
                *self.0.borrow_mut() = true;
            }
        }

        let window = HiddenWindow::create(WS_OVERLAPPEDWINDOW);
        let dropped = Rc::new(RefCell::new(false));
        let flag = Flag(Rc::clone(&dropped));
        watch(window.0, move |_| _ = &flag);
        assert!(!*dropped.borrow(), "(callback of a live window): expected it kept");

        drop(window);
        assert!(*dropped.borrow(), "(callback of a destroyed window): expected it dropped");
    }

    #[test]
    fn a_callback_that_destroys_its_window_ends_the_watch_without_touching_freed_state() {
        /// Says when it is dropped.
        struct Flag(Rc<RefCell<bool>>);
        impl Drop for Flag {
            fn drop(&mut self) {
                *self.0.borrow_mut() = true;
            }
        }

        let window = HiddenWindow::create(WS_OVERLAPPEDWINDOW);
        let handle = window.0 as usize;
        let dropped = Rc::new(RefCell::new(false));
        let flag = Flag(Rc::clone(&dropped));
        // What the callback saw of its own captured state right after the
        // window was destroyed from inside it.
        let dropped_in_callback = Rc::new(RefCell::new(None));
        let seen = Rc::clone(&dropped_in_callback);
        let seen_flag = Rc::clone(&dropped);
        watch(window.0, move |_| {
            _ = &flag;
            // SAFETY: the window is alive and belongs to this thread.
            unsafe { DestroyWindow(handle as HWND) };
            *seen.borrow_mut() = Some(*seen_flag.borrow());
        });

        window.resized(SIZE_MINIMIZED);

        assert_eq!(
            *dropped_in_callback.borrow(),
            Some(false),
            "(callback that destroyed its window): expected its state kept until it returned | received: dropped during the call"
        );
        assert!(
            *dropped.borrow(),
            "(callback of a destroyed window): expected it dropped once the message ended"
        );
    }

    #[test]
    fn a_window_of_another_thread_can_not_be_watched() {
        let (made, made_receiver) = std::sync::mpsc::channel::<usize>();
        let (done, done_receiver) = std::sync::mpsc::channel::<()>();
        let owner = std::thread::spawn(move || {
            let window = HiddenWindow::create(WS_OVERLAPPEDWINDOW);
            made.send(window.0 as usize).expect("the test is waiting");
            // Alive until the test has tried; the receiver is gone if it failed.
            let _ = done_receiver.recv();
        });
        let window = made_receiver.recv().expect("the owner made a window") as HWND;
        let told = Told::default();
        assert_eq!(
            watch(window, told.callback()),
            None,
            "(window of another thread): expected it refused"
        );
        drop(done);
        owner.join().expect("the owner ended");
    }

    #[test]
    fn the_window_search_finds_the_class_on_this_thread_only() {
        let class = "STATIC";
        assert_eq!(window_of_class(class), None, "(no window yet): expected none");

        let window = HiddenWindow::create_of_class(class, WS_OVERLAPPEDWINDOW);
        assert_eq!(window_of_class(class), Some(window.0), "(window of its class): expected it");
        assert_eq!(window_of_class("static"), Some(window.0), "(another case): expected it");
        assert_eq!(window_of_class("STATICS"), None, "(a longer class name): expected none");
        assert_eq!(window_of_class("STATI"), None, "(a shorter class name): expected none");
        assert_eq!(window_of_class(MAIN_WINDOW_CLASS), None, "(the app's class): expected none");

        let (made, made_receiver) = std::sync::mpsc::channel::<()>();
        let (done, done_receiver) = std::sync::mpsc::channel::<()>();
        let elsewhere = std::thread::spawn(move || {
            let _window = HiddenWindow::create(WS_OVERLAPPEDWINDOW);
            made.send(()).expect("the test is waiting");
            let _ = done_receiver.recv();
        });
        made_receiver.recv().expect("the other thread made a window");
        assert_eq!(window_of_class(class), Some(window.0), "(two threads): expected this one's");
        drop(done);
        elsewhere.join().expect("the other thread ended");
    }
}
