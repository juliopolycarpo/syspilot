//! Learning when the app's window is minimised or restored.
//!
//! The toolkit reports the window's size once, at the start, and nothing when
//! the window is minimised or restored, so the app listens to the window's own
//! `WM_SIZE` messages instead. [`watch`] subclasses the window; the callback
//! runs on the thread that owns the window, which is the thread of the app's
//! components, so it may queue a message for them.

use std::cell::Cell;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumThreadWindows, GetClassNameW, IsIconic, SIZE_MAXIMIZED, SIZE_MINIMIZED, SIZE_RESTORED,
    WM_NCDESTROY, WM_SIZE,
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

/// What the subclass keeps for a window: the last state it told of, and who
/// to tell. Behind the subclass's reference data, so it is only reached
/// through a shared reference: the callback may run again from inside
/// itself.
struct Watch {
    minimised: Cell<bool>,
    on_change: Box<dyn Fn(bool)>,
}

impl Watch {
    /// Tells of `minimised` when it differs from what was told last: a
    /// window that is maximised, then restored, says nothing the second time.
    fn set(&self, minimised: bool) {
        if self.minimised.replace(minimised) != minimised {
            (self.on_change)(minimised);
        }
    }
}

/// Calls `on_change(true)` when `window` is minimised and `on_change(false)`
/// when it comes back (restored or maximised), and never twice in a row with
/// the same value. Returns whether the window is minimised now, which
/// `on_change` is not called for, or `None` when it can't be watched:
/// `window` must belong to the calling thread, and `on_change` runs on it.
///
/// The watch ends with the window, which drops `on_change`. Call it once per
/// window: a second call replaces the first watch's data and leaks it.
pub fn watch(window: HWND, on_change: impl Fn(bool) + 'static) -> Option<bool> {
    // SAFETY: `IsIconic` only reads the window's state and accepts any handle.
    let minimised = unsafe { IsIconic(window) } != 0;
    let state = Box::into_raw(Box::new(Watch {
        minimised: Cell::new(minimised),
        on_change: Box::new(on_change),
    }));
    // SAFETY: `watch_procedure` matches `SUBCLASSPROC`; `state` is a live
    // allocation that `watch_procedure` takes back when the window is
    // destroyed. The call fails for a window of another thread.
    let installed =
        unsafe { SetWindowSubclass(window, Some(watch_procedure), SUBCLASS_ID, state as usize) };
    if installed == 0 {
        // SAFETY: the subclass was not installed, so nothing else has `state`.
        drop(unsafe { Box::from_raw(state) });
        return None;
    }
    Some(minimised)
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
    match message {
        WM_SIZE => {
            // SAFETY: `state` is the allocation `watch` made for this
            // subclass; it is freed only at `WM_NCDESTROY`, which is the
            // last message the window gets, and nothing but shared
            // references to it exist.
            let watch = unsafe { &*(state as *const Watch) };
            if let Some(minimised) = minimised_by_size_type(wparam) {
                watch.set(minimised);
            }
        }
        WM_NCDESTROY => {
            // SAFETY: removing this window's own subclass from inside its
            // procedure is what the documentation prescribes for this
            // message.
            unsafe { RemoveWindowSubclass(window, Some(watch_procedure), SUBCLASS_ID) };
            // SAFETY: the subclass is gone, so no later message reaches
            // `state`, which `watch` leaked for this moment.
            drop(unsafe { Box::from_raw(state as *mut Watch) });
        }
        _ => {}
    }
    // SAFETY: passes the message on with the arguments it came with.
    unsafe { DefSubclassProc(window, message, wparam, lparam) }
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
