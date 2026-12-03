//! Win32 and COM calls that more than one module makes, as safe functions:
//! each unsafe call is argued here once, and the callers have none.

use std::ffi::c_void;

use windows::Win32::Foundation::{HMODULE, HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{ClientToScreen, InvalidateRect, ScreenToClient};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::UI::WindowsAndMessaging::{
    GWLP_USERDATA, GetClientRect, GetWindowLongPtrW, IsWindowVisible, KillTimer, SHOW_WINDOW_CMD,
    SetForegroundWindow, SetTimer, ShowWindow,
};
use windows::core::{GUID, Interface, Result};

/// Joins this thread to COM, as a single-threaded apartment. A second call
/// on the thread succeeds and changes nothing (`S_FALSE`), and COM stays
/// until the thread ends: nothing calls `CoUninitialize`.
///
/// Fails with `RPC_E_CHANGED_MODE` when the thread is already a
/// multithreaded apartment. The accessibility providers share state that is
/// only sound in a single-threaded apartment (see `access::Element`), so a
/// caller must not go on to make a window after a failure.
pub fn initialise_com() -> Result<()> {
    // SAFETY: no reserved argument; a thread already in another mode only
    // makes the call report so.
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.ok()
}

/// A COM object of class `class` made in this process, as the interface `T`.
/// Fails when COM is not initialised on this thread.
pub fn create_in_process<T: Interface>(class: &GUID) -> Result<T> {
    // SAFETY: an in-process class asked for with no outer object; `T` is
    // the interface the result is read as.
    unsafe { CoCreateInstance(class, None, CLSCTX_INPROC_SERVER) }
}

/// This executable's module.
pub fn module() -> Result<HMODULE> {
    // SAFETY: a null name asks for this executable's module, always loaded.
    unsafe { GetModuleHandleW(None) }
}

/// The DPI of `window`, 96 when Windows has none to give for it.
pub fn dpi_of(window: HWND) -> u32 {
    // SAFETY: a window that is not live only makes the call return 0.
    match unsafe { GetDpiForWindow(window) } {
        0 => 96,
        dpi => dpi,
    }
}

/// A window handle, with the calls on a window that are safe whatever the
/// handle is: a destroyed window, another thread's or another process's, or
/// none at all. Each call has only integers, a handle and `&mut` or `&`
/// references as parameters, and the system validates the handle itself, so
/// a bad one makes the call fail or answer "no", never read through it.
///
/// Calls that carry a pointer or run the window's own procedure on the
/// caller's data stay `unsafe` at their callers: `SendMessageW` and
/// `PostMessageW` (a message's `LPARAM` can be a pointer), `DefWindowProcW`,
/// `SetWindowLongPtrW` (the window procedure trusts what it stores) and
/// `DestroyWindow` (the procedure's state must outlive the window).
///
/// A null handle is refused here before the system sees it, for the calls
/// where the system gives it a meaning: `InvalidateRect` redraws every
/// window on the desktop and `SetTimer` makes a thread timer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowHandle(pub HWND);

impl WindowHandle {
    /// Whether the handle is a window that exists (`IsWindow`). Any value only
    /// makes it answer false.
    #[cfg(test)]
    pub fn exists(self) -> bool {
        use windows::Win32::UI::WindowsAndMessaging::IsWindow;
        // SAFETY: a plain query; a stale or null handle answers false.
        unsafe { IsWindow(Some(self.0)) }.as_bool()
    }

    /// Whether the window and every window above it are shown
    /// (`IsWindowVisible`); false for a handle that is not a window.
    pub fn is_visible(self) -> bool {
        // SAFETY: a plain query; a stale or null handle answers false.
        unsafe { IsWindowVisible(self.0) }.as_bool()
    }

    /// Shows, hides or minimises the window as `command` says (`ShowWindow`)
    /// and answers whether it was visible before. A handle that is not a
    /// window makes the call do nothing and answer false.
    pub fn show(self, command: SHOW_WINDOW_CMD) -> bool {
        // SAFETY: the handle and an integer; the system validates both.
        unsafe { ShowWindow(self.0, command) }.as_bool()
    }

    /// Asks Windows to give the window the foreground and answers whether it
    /// did (`SetForegroundWindow`). Windows refuses unless the process has the
    /// right to it, and refuses a handle that is not a window.
    pub fn bring_to_foreground(self) -> bool {
        // SAFETY: only the handle, which the system validates.
        unsafe { SetForegroundWindow(self.0) }.as_bool()
    }

    /// Redraws the whole client area at the next `WM_PAINT`
    /// (`InvalidateRect` with no rectangle), and answers whether it asked.
    /// A null handle asks nothing: the system would take it for every window
    /// on the desktop.
    pub fn invalidate(self) -> bool {
        if self.0.is_invalid() {
            return false;
        }
        // SAFETY: no rectangle is passed, so the call reads no memory; a stale
        // handle makes it fail.
        unsafe { InvalidateRect(Some(self.0), None, false) }.as_bool()
    }

    /// Starts the timer `id` on the window, which then gets `WM_TIMER` every
    /// `milliseconds` (`SetTimer` with no callback), and answers whether it
    /// started. A window of another thread, or a handle that is not a window,
    /// refuses it; so does a null handle here, which the system would take as a
    /// timer of the thread's queue.
    pub fn start_timer(self, id: usize, milliseconds: u32) -> bool {
        if self.0.is_invalid() {
            return false;
        }
        // SAFETY: no callback is passed, so the system runs none of our code
        // from the timer; a bad handle makes the call fail.
        unsafe { SetTimer(Some(self.0), id, milliseconds, None) != 0 }
    }

    /// Stops the timer `id` of the window (`KillTimer`), and answers whether
    /// there was one.
    pub fn stop_timer(self, id: usize) -> bool {
        if self.0.is_invalid() {
            return false;
        }
        // SAFETY: an integer and a handle; the system looks the timer up by
        // both and fails for one that doesn't exist.
        unsafe { KillTimer(Some(self.0), id) }.is_ok()
    }

    /// The size of the client area, with `left` and `top` at 0
    /// (`GetClientRect`); an error for a handle that is not a window.
    pub fn client_rect(self) -> Result<RECT> {
        let mut rect = RECT::default();
        // SAFETY: `rect` is a valid out-reference; a bad handle makes the call
        // fail and leaves it alone.
        unsafe { GetClientRect(self.0, &mut rect) }?;
        Ok(rect)
    }

    /// The outer rectangle in screen coordinates, frame included
    /// (`GetWindowRect`); an error for a handle that is not a window.
    #[cfg(test)]
    pub fn window_rect(self) -> Result<RECT> {
        use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;
        let mut rect = RECT::default();
        // SAFETY: `rect` is a valid out-reference; a bad handle makes the call
        // fail and leaves it alone.
        unsafe { GetWindowRect(self.0, &mut rect) }?;
        Ok(rect)
    }

    /// Turns a point of the client area into one of the screen
    /// (`ClientToScreen`); an error for a handle that is not a window.
    pub fn client_to_screen(self, point: POINT) -> Result<POINT> {
        let mut converted = point;
        // SAFETY: `converted` is a valid in-out reference; a bad handle makes
        // the call fail and leaves it alone.
        unsafe { ClientToScreen(self.0, &mut converted) }.ok()?;
        Ok(converted)
    }

    /// Turns a point of the screen into one of the client area
    /// (`ScreenToClient`); an error for a handle that is not a window.
    pub fn screen_to_client(self, point: POINT) -> Result<POINT> {
        let mut converted = point;
        // SAFETY: `converted` is a valid in-out reference; a bad handle makes
        // the call fail and leaves it alone.
        unsafe { ScreenToClient(self.0, &mut converted) }.ok()?;
        Ok(converted)
    }

    /// Sends the mouse to the window until the button is up or
    /// [`WindowHandle::release_capture`] is called (`SetCapture`), and answers
    /// whether it asked. Windows only gives the capture to a window of the
    /// calling thread and ignores any other; a null handle is refused here,
    /// where the system would take it as a release.
    pub fn capture(self) -> bool {
        if self.0.is_invalid() {
            return false;
        }
        // SAFETY: only the handle, which the system validates.
        unsafe { SetCapture(self.0) };
        true
    }

    /// Gives the mouse back (`ReleaseCapture`), and answers whether
    /// Windows accepted that. Releasing with no capture held is accepted too.
    /// It belongs to the thread, not to a window, so there is no handle.
    pub fn release_capture() -> bool {
        // SAFETY: no arguments; with no capture on the thread it does nothing.
        unsafe { ReleaseCapture() }.is_ok()
    }

    /// The pointer-sized value the window keeps for its owner (`GWLP_USERDATA`),
    /// as an address; null when nothing was stored or the handle is not a
    /// window.
    ///
    /// Reading it is safe. Using what it points at is not, and stays with the
    /// caller, who knows what was stored.
    pub fn user_data(self) -> *const c_void {
        // SAFETY: a plain read of the window's own slot; a bad handle makes the
        // call return 0.
        let stored = unsafe { GetWindowLongPtrW(self.0, GWLP_USERDATA) };
        // The slot holds what `SetWindowLongPtrW` was given, a pointer that
        // was turned into an integer before being stored.
        std::ptr::with_exposed_provenance(stored as usize)
    }
}

/// A plain system window for tests that need a real `HWND`: the system's
/// `STATIC` class, never shown, and one that handles none of the task dialog
/// messages. Destroyed on drop, also when the test fails.
#[cfg(test)]
pub struct ScratchWindow(pub HWND);

#[cfg(test)]
impl ScratchWindow {
    pub fn new() -> Self {
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, WINDOW_EX_STYLE, WS_OVERLAPPED,
        };
        use windows::core::w;
        // SAFETY: the system's own STATIC class, which needs no module;
        // a window this thread owns and destroys.
        let window = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("SysPilot-Test scratch"),
                WS_OVERLAPPED,
                0,
                0,
                300,
                200,
                None,
                None,
                None,
                None,
            )
        };
        Self(window.expect("a hidden STATIC window"))
    }
}

#[cfg(test)]
impl Drop for ScratchWindow {
    fn drop(&mut self) {
        use windows::Win32::UI::WindowsAndMessaging::DestroyWindow;
        // SAFETY: the window made in `new`.
        _ = unsafe { DestroyWindow(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use windows::Win32::Foundation::{ERROR_INVALID_WINDOW_HANDLE, RPC_E_CHANGED_MODE};
    use windows::Win32::Graphics::Imaging::{CLSID_WICImagingFactory, IWICImagingFactory};
    use windows::Win32::System::Com::COINIT_MULTITHREADED;
    use windows::Win32::UI::WindowsAndMessaging::{SW_HIDE, SW_SHOWNOACTIVATE};

    use super::*;

    #[test]
    fn a_scratch_window_is_a_live_window_until_it_is_dropped() {
        let window = ScratchWindow::new();
        let handle = WindowHandle(window.0);
        assert!(handle.exists(), "(live): expected a window");
        drop(window);
        assert!(!handle.exists(), "(dropped): expected it destroyed");
        assert!(!WindowHandle(HWND::default()).exists(), "(null): expected no window");
    }

    #[test]
    fn a_window_is_hidden_until_it_is_shown_and_hidden_again_by_the_same_call() {
        let scratch = ScratchWindow::new();
        let window = WindowHandle(scratch.0);
        assert!(!window.is_visible(), "(new window): expected it hidden");
        // Not activated, so the test takes no focus from whoever runs it.
        assert!(!window.show(SW_SHOWNOACTIVATE), "(show): expected it was hidden before");
        assert!(window.is_visible(), "(after show): expected it visible");
        assert!(window.show(SW_HIDE), "(hide): expected it was visible before");
        assert!(!window.is_visible(), "(after hide): expected it hidden");
    }

    #[test]
    fn showing_and_asking_about_no_window_answers_no() {
        let none = WindowHandle(HWND::default());
        assert!(!none.is_visible(), "(null): expected not visible");
        assert!(!none.show(SW_HIDE), "(null): expected it was not visible");
        assert!(!none.bring_to_foreground(), "(null): expected Windows to refuse");
    }

    #[test]
    fn a_timer_is_started_once_and_stopped_once() {
        let scratch = ScratchWindow::new();
        let window = WindowHandle(scratch.0);
        assert!(window.start_timer(7, 60_000), "(start): expected a timer");
        assert!(window.stop_timer(7), "(first stop): expected it stopped");
        assert!(!window.stop_timer(7), "(second stop): expected no timer left");
    }

    #[test]
    fn no_window_gets_no_timer_and_no_redraw() {
        let none = WindowHandle(HWND::default());
        assert!(!none.start_timer(7, 60_000), "(null start): expected a refusal");
        assert!(!none.stop_timer(7), "(null stop): expected a refusal");
        assert!(!none.invalidate(), "(null invalidate): expected a refusal");
    }

    #[test]
    fn a_window_asks_for_a_redraw() {
        let scratch = ScratchWindow::new();
        assert!(WindowHandle(scratch.0).invalidate(), "(live window): expected the request made");
    }

    #[test]
    fn the_rectangles_of_a_window_are_its_size_and_place() {
        let scratch = ScratchWindow::new();
        let window = WindowHandle(scratch.0);
        // `ScratchWindow` makes a 300 x 200 window at the origin.
        let outer = window.window_rect().expect("the window's rectangle");
        assert_eq!(
            (outer.left, outer.top, outer.right - outer.left, outer.bottom - outer.top),
            (0, 0, 300, 200),
            "(outer rectangle): expected left, top, width and height of 0, 0, 300, 200"
        );
        let client = window.client_rect().expect("the client rectangle");
        assert_eq!(
            (client.left, client.top),
            (0, 0),
            "(client rectangle): expected it to start at 0, 0 | received: {client:?}"
        );
        assert!(
            client.right > 0 && client.right <= 300 && client.bottom > 0 && client.bottom <= 200,
            "(client rectangle): expected a size inside the window's 300 x 200 | received: {client:?}"
        );
    }

    #[test]
    fn the_rectangles_of_no_window_are_errors() {
        let none = WindowHandle(HWND::default());
        let invalid_window = ERROR_INVALID_WINDOW_HANDLE.to_hresult();
        let client = none.client_rect().map_err(|error| error.code());
        assert_eq!(
            client.map(|_| ()),
            Err(invalid_window),
            "(client rectangle of null): expected ERROR_INVALID_WINDOW_HANDLE"
        );
        let outer = none.window_rect().map_err(|error| error.code());
        assert_eq!(
            outer.map(|_| ()),
            Err(invalid_window),
            "(window rectangle of null): expected ERROR_INVALID_WINDOW_HANDLE"
        );
    }

    #[test]
    fn a_point_of_the_client_area_goes_to_the_screen_and_back() {
        let scratch = ScratchWindow::new();
        let window = WindowHandle(scratch.0);
        // The window sits at the screen's origin, so the frame decides the shift.
        let origin = window.client_to_screen(POINT::default()).expect("the client origin");
        let outer = window.window_rect().expect("the window's rectangle");
        assert!(
            origin.x >= outer.left && origin.y >= outer.top,
            "(client origin on screen): expected it inside the window {outer:?} | received: {origin:?}"
        );
        let back = window.screen_to_client(origin).expect("the screen origin of the client");
        assert_eq!(
            (back.x, back.y),
            (0, 0),
            "(client origin through the screen and back): expected 0, 0 | received: {back:?}"
        );
    }

    #[test]
    fn a_point_cannot_be_turned_by_no_window() {
        let none = WindowHandle(HWND::default());
        let invalid_window = ERROR_INVALID_WINDOW_HANDLE.to_hresult();
        let to_screen = none.client_to_screen(POINT { x: 3, y: 4 }).map_err(|error| error.code());
        assert_eq!(
            to_screen,
            Err(invalid_window),
            "(client to screen for null): expected ERROR_INVALID_WINDOW_HANDLE"
        );
        let to_client = none.screen_to_client(POINT { x: 3, y: 4 }).map_err(|error| error.code());
        assert_eq!(
            to_client,
            Err(invalid_window),
            "(screen to client for null): expected ERROR_INVALID_WINDOW_HANDLE"
        );
    }

    #[test]
    fn a_window_holds_the_mouse_until_it_is_released() {
        use windows::Win32::UI::Input::KeyboardAndMouse::GetCapture;
        let scratch = ScratchWindow::new();
        let window = WindowHandle(scratch.0);
        assert!(window.capture(), "(capture): expected the request made");
        // SAFETY: a plain query of this thread's capture.
        let holder = unsafe { GetCapture() };
        assert_eq!(holder, scratch.0, "(capture holder): expected the scratch window");
        assert!(WindowHandle::release_capture(), "(release): expected Windows to accept it");
        // SAFETY: a plain query of this thread's capture.
        let after = unsafe { GetCapture() };
        assert!(after.is_invalid(), "(after release): expected no capture | received: {after:?}");
        assert!(
            WindowHandle::release_capture(),
            "(release with no capture): expected Windows to accept it"
        );
    }

    #[test]
    fn no_window_takes_the_mouse() {
        assert!(!WindowHandle(HWND::default()).capture(), "(null capture): expected a refusal");
    }

    #[test]
    fn the_user_data_of_a_window_is_what_was_stored_in_it() {
        use windows::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW;
        let scratch = ScratchWindow::new();
        let window = WindowHandle(scratch.0);
        assert!(window.user_data().is_null(), "(new window): expected null");
        // SAFETY: stores an integer in the slot of a window this test owns,
        // whose class (STATIC) never reads it.
        unsafe { SetWindowLongPtrW(scratch.0, GWLP_USERDATA, 0x1234) };
        let received = window.user_data().addr();
        assert_eq!(
            received, 0x1234,
            "(user data): expected the stored address | received: {received:#x}"
        );
        assert!(
            WindowHandle(HWND::default()).user_data().is_null(),
            "(null window): expected null"
        );
    }

    #[test]
    fn a_window_that_does_not_exist_has_the_default_dpi() {
        assert_eq!(dpi_of(HWND::default()), 96, "(no window): expected the default 96 dpi");
    }

    #[test]
    fn the_module_is_this_executables() {
        let module = module().expect("this executable's module");
        assert!(!module.is_invalid(), "(module): expected a handle | received: {module:?}");
    }

    #[test]
    fn com_objects_are_made_once_com_is_initialised_on_the_thread() {
        initialise_com().expect("COM on a fresh thread");
        // Twice is as good as once.
        initialise_com().expect("COM a second time on the same thread");
        let factory = create_in_process::<IWICImagingFactory>(&CLSID_WICImagingFactory);
        assert!(factory.is_ok(), "(WIC factory): expected one made | received: {factory:?}");
    }

    #[test]
    fn a_fresh_thread_joins_com_and_a_second_call_reports_success_too() {
        let (first, second) = std::thread::spawn(|| (initialise_com(), initialise_com()))
            .join()
            .expect("the thread ends");
        assert!(first.is_ok(), "(first call): expected S_OK | received: {first:?}");
        assert!(
            second.is_ok(),
            "(second call): expected S_FALSE as success | received: {second:?}"
        );
    }

    #[test]
    fn a_multithreaded_thread_is_refused_rather_than_made_a_window_thread() {
        let refused = std::thread::spawn(|| {
            // SAFETY: no reserved argument; the thread is new, so this
            // makes it a multithreaded apartment.
            unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
                .ok()
                .expect("a fresh thread joins as multithreaded");
            initialise_com()
        })
        .join()
        .expect("the thread ends");
        let code = refused.as_ref().err().map(windows::core::Error::code);
        assert_eq!(
            code,
            Some(RPC_E_CHANGED_MODE),
            "(multithreaded thread): expected RPC_E_CHANGED_MODE | received: {refused:?}"
        );
    }
}
