//! The companion's window: plain Win32, drawn with Direct2D (see
//! [`crate::paint`]) on Mica, in the app's theme.
//!
//! It is one window for the whole update: the progress, then, in the same
//! place, a failure with the step it stopped at. A timer in the window's
//! thread ticks the [`Follower`] and redraws when something changed, at frame
//! rate while Windows animates and twice a second when it doesn't. A frame
//! that could not be drawn is retried by a second, slow, one-shot timer,
//! since the failure screen has no tick.

use std::cell::RefCell;
use std::ffi::c_void;
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use syspilot_proto::update::CompanionTheme;
use syspilot_proto::win::os_build;
use syspilot_proto::win::wide;
use syspilot_text::{Language, companion as text};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMSBT_MAINWINDOW, DWMSBT_NONE, DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_USE_IMMERSIVE_DARK_MODE,
    DWMWINDOWATTRIBUTE, DwmExtendFrameIntoClientArea, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, EndPaint, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
    PAINTSTRUCT,
};
use windows::Win32::UI::Accessibility::UiaRootObjectId;
use windows::Win32::UI::Controls::{MARGINS, WM_MOUSELEAVE};
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_ESCAPE, VK_LEFT, VK_RETURN,
    VK_RIGHT, VK_SHIFT, VK_SPACE, VK_TAB,
};
use windows::Win32::UI::Shell::{
    ITaskbarList3, TBPF_ERROR, TBPF_NOPROGRESS, TBPF_NORMAL, TaskbarList,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CREATESTRUCTW, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, ChangeWindowMessageFilterEx,
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetCursorPos,
    GetMessageW, IDC_ARROW, LoadCursorW, LoadIconW, MSG, MSGFLT_ALLOW, RegisterClassW,
    RegisterWindowMessageW, SET_WINDOW_POS_FLAGS, SW_HIDE, SW_SHOWNORMAL, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOZORDER, SetWindowLongPtrW, SetWindowPos, TranslateMessage, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_CAPTURECHANGED, WM_CLOSE, WM_DPICHANGED, WM_DWMCOLORIZATIONCOLORCHANGED,
    WM_ERASEBKGND, WM_GETOBJECT, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
    WM_NCCREATE, WM_PAINT, WM_SETTINGCHANGE, WM_SIZE, WM_SYSCOLORCHANGE, WM_THEMECHANGED, WM_TIMER,
    WNDCLASSW, WS_CAPTION, WS_OVERLAPPED, WS_SYSMENU,
};
use windows::core::{PCWSTR, Result, w};

use crate::access::{self, Access, Event, INVOKE_MESSAGE, View};
use crate::follow::{Follower, Tick};
use crate::keys::{self, Action, Focus, Key};
use crate::layout::{Layout, lay_out};
use crate::paint::{Drawn, Frame, Painter};
use crate::progress::BAR_END;
use crate::screen::{Command, Screen};
use crate::surface::{Choice, ProgressEnd, Surface, icon_name};
use crate::system;
use crate::theme::{Backdrop, Look, Palette, Scheme, backdrop, wanted_backdrop};
use crate::watch::{Phase, Step};
use crate::win32::{WindowHandle, create_in_process, dpi_of, initialise_com, module};

const CLASS: PCWSTR = w!("SysPilotCompanion");
/// A dialog's frame: a title and Close, nothing to resize or maximise.
const STYLE: WINDOW_STYLE = WINDOW_STYLE(WS_OVERLAPPED.0 | WS_CAPTION.0 | WS_SYSMENU.0);
const EX_STYLE: WINDOW_EX_STYLE = WINDOW_EX_STYLE(0);
/// The timer that ticks the follower and turns the spinner.
const TICK_TIMER: usize = 1;
/// About 30 frames a second: smooth for a bar and a spinner, light on the
/// processor.
const TICK_MS: u32 = 33;
/// The tick when nothing turns: the watch looks that often, so a faster
/// tick would only rebuild the screen it already has. See
/// [`State::tick_interval`].
const SLOW_TICK_MS: u32 = crate::LOOK_INTERVAL.as_millis() as u32;
/// One turn of the spinner, in seconds.
const SPIN_SECONDS: f32 = 1.2;
/// The one-shot timer that draws a frame that could not be drawn: the
/// failure screen has no tick to do it.
const RETRY_TIMER: usize = 2;
/// Slow, so that a device that stays broken costs a draw a second.
const RETRY_MS: u32 = 1000;

/// When the window draws again after a paint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Redraw {
    /// Never: the frame is on the window.
    Never,
    /// At once: the device was lost, and a new target is likely to work.
    Now,
    /// After [`RETRY_MS`]: drawing failed or gave up, and drawing at once
    /// would only fail again.
    Later,
}

/// What a paint that came out as `drawn` leaves to do. Nothing else may
/// ask: painting validates the window, and no timer ticks on the failure
/// screen, so a frame left undrawn would stay blank.
fn redraw_after(drawn: &Result<Drawn>) -> Redraw {
    match drawn {
        Ok(Drawn::Done) => Redraw::Never,
        Ok(Drawn::Again) => Redraw::Now,
        Ok(Drawn::GaveUp) | Err(_) => Redraw::Later,
    }
}

/// What the window is doing.
enum Mode {
    /// Not shown yet, or hidden.
    Idle,
    /// Following an update, until `end` is set.
    Following { shared: Arc<Mutex<Phase>>, follower: Follower, end: Option<ProgressEnd> },
    /// Telling of a failure, until the user picks.
    Failing { choice: Option<Choice> },
}

/// The taskbar button, which shows the bar too.
struct Taskbar {
    list: ITaskbarList3,
}

impl Taskbar {
    fn new() -> Option<Self> {
        // An in-process class registered by Windows; COM is initialised on
        // this thread.
        let list: ITaskbarList3 = create_in_process(&TaskbarList).ok()?;
        // SAFETY: a live list, initialised once before use.
        unsafe { list.HrInit() }.ok()?;
        Some(Self { list })
    }

    fn show(&self, window: HWND, screen: &Screen) {
        let (state, position) = match screen.bar {
            Some(bar) if bar.failed => (TBPF_ERROR, bar.position),
            Some(bar) => (TBPF_NORMAL, bar.position),
            None => (TBPF_NOPROGRESS, 0),
        };
        // SAFETY: `window` is this live window, whose button the taskbar
        // made.
        _ = unsafe { self.list.SetProgressState(window, state) };
        if state != TBPF_NOPROGRESS {
            // SAFETY: as above.
            _ = unsafe {
                self.list.SetProgressValue(window, u64::from(position), u64::from(BAR_END))
            };
        }
    }
}

/// Everything the window procedure works with.
struct State {
    theme: CompanionTheme,
    language: Language,
    painter: Painter,
    palette: Palette,
    backdrop: Backdrop,
    /// Whether Windows animates; the spinner stands still when it does not.
    animate: bool,
    /// The period the [`TICK_TIMER`] runs at, in milliseconds.
    tick_ms: u32,
    /// What is on show; `None` before anything was.
    screen: Option<Screen>,
    layout: Layout,
    hover: Option<usize>,
    pressed: Option<usize>,
    /// The button the keyboard is on, and whether its ring shows: only
    /// once the keyboard was used, as in any Windows dialog.
    focus: usize,
    focus_visible: bool,
    tracking_mouse: bool,
    mode: Mode,
    started: Instant,
    taskbar: Option<Taskbar>,
    /// The message the taskbar sends once the window's button exists.
    taskbar_created: u32,
    /// What screen readers are given.
    access: Access,
    /// What to tell them once the state is free again: raising an event
    /// can call back into the providers.
    pending: Vec<Event>,
    /// Whether the [`RETRY_TIMER`] runs.
    retry_pending: bool,
}

/// See the module documentation.
pub struct Window {
    handle: HWND,
    /// Shared with the window procedure through the pointer the window
    /// keeps (`Rc::as_ptr`), which stays valid when `Window` is moved.
    /// A `Box` would not do: moving one by value asserts unique access to
    /// the state and invalidates that pointer under Stacked Borrows.
    state: Rc<RefCell<State>>,
}

/// The window's outer size for content `width` × `height` DIPs at `dpi`.
fn outer_size(width: f32, height: f32, dpi: u32) -> (i32, i32) {
    let scale = dpi as f32 / 96.0;
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: (width * scale).ceil() as i32,
        bottom: (height * scale).ceil() as i32,
    };
    // SAFETY: `rect` is a valid in/out rectangle.
    _ = unsafe { AdjustWindowRectExForDpi(&mut rect, STYLE, false, EX_STYLE, dpi) };
    (rect.right - rect.left, rect.bottom - rect.top)
}

/// Where a window of `layout` opens: in the middle of the work area of the
/// screen the pointer is on, where the user just clicked Update now.
fn placement(layout: &Layout) -> (i32, i32, i32, i32) {
    let mut cursor = POINT::default();
    // SAFETY: `cursor` is a valid out-pointer.
    _ = unsafe { GetCursorPos(&mut cursor) };
    // SAFETY: always returns a monitor with this flag.
    let monitor = unsafe { MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    // SAFETY: `info` is sized for the call.
    let known = unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool();
    let (mut dpi_x, mut dpi_y) = (96, 96);
    // SAFETY: valid out-pointers.
    _ = unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) };
    let (width, height) = outer_size(layout.width, layout.height, dpi_x);
    if !known {
        return (CW_USEDEFAULT, CW_USEDEFAULT, width, height);
    }
    let work = info.rcWork;
    let x = work.left + (work.right - work.left - width) / 2;
    let y = work.top + (work.bottom - work.top - height) / 2;
    (x, y, width, height)
}

impl State {
    /// Applies the look Windows has now: colours, backdrop, title bar.
    fn apply_look(&mut self, window: HWND) {
        let look = system::look(self.theme);
        self.palette = Palette::new(look);
        self.animate = system::animations_on();
        self.style_window(window, look);
        self.retime(window);
    }

    /// How often the follower is ticked. The spinner needs a frame every
    /// [`TICK_MS`] while Windows animates; when it doesn't, only the bar
    /// creeps and the watch itself looks every [`SLOW_TICK_MS`], so a faster
    /// tick would only rebuild the same screen for nothing.
    ///
    /// A bar that has stopped moving is no reason to slow down while the
    /// spinner turns, so the bar's position does not come into it.
    fn tick_interval(&self) -> u32 {
        if self.animate { TICK_MS } else { SLOW_TICK_MS }
    }

    /// Moves a running [`TICK_TIMER`] to the period it should have now: the
    /// setting changed while the window followed the update.
    fn retime(&mut self, window: HWND) {
        let wanted = self.tick_interval();
        if matches!(self.mode, Mode::Following { .. })
            && wanted != self.tick_ms
            && WindowHandle(window).start_timer(TICK_TIMER, wanted)
        {
            self.tick_ms = wanted;
        }
    }

    /// Gives `window` the title bar and backdrop that go with `look`, the
    /// one the state's palette was made from.
    fn style_window(&mut self, window: HWND, look: Look) {
        let dark = matches!(look, Look::Fluent(Scheme::Dark, _));
        _ = set_dwm_integer(window, DWMWA_USE_IMMERSIVE_DARK_MODE, i32::from(dark));
        let wanted = wanted_backdrop(os_build(), matches!(look, Look::Contrast(_)));
        let accepted = wanted == Backdrop::Mica && set_mica(window, true);
        if !accepted {
            set_mica(window, false);
        }
        self.backdrop = backdrop(wanted, accepted);
        invalidate(window);
    }

    fn show_screen(&mut self, window: HWND, screen: Screen) {
        if self.screen.as_ref() == Some(&screen) {
            return;
        }
        // Most ticks only move the bar: nothing to measure or lay out again.
        if let Some(shown) = &self.screen
            && shown.same_but_bar(&screen)
        {
            if let (Some(old), Some(new)) = (access::percent(shown), access::percent(&screen))
                && old != new
            {
                self.pending.push(Event::Progress(old, new));
                if let Some(taskbar) = &self.taskbar {
                    taskbar.show(window, &screen);
                }
            }
            self.access.move_bar(screen.bar);
            self.screen = Some(screen);
            invalidate(window);
            return;
        }
        let new_layout = lay_out(&screen, &self.painter);
        if new_layout.height != self.layout.height {
            let (width, height) = outer_size(new_layout.width, new_layout.height, dpi_of(window));
            // The window keeps its place and stacking.
            let flags = SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE;
            set_window_position(window, (0, 0), (width, height), flags);
            // The WM_SIZE this sends finds the state busy: resize here.
            self.painter.resize(window);
        }
        if self.screen.as_ref().map(|shown| &shown.buttons) != Some(&screen.buttons) {
            self.focus = screen.default_button().unwrap_or(0);
            self.hover = None;
            self.pressed = None;
        }
        if let Some(taskbar) = &self.taskbar {
            taskbar.show(window, &screen);
        }
        let before = self.screen.as_ref();
        if before.map(access::parts) != Some(access::parts(&screen)) {
            self.pending.push(Event::Structure);
        }
        if let (Some(old), Some(new)) = (before.and_then(access::percent), access::percent(&screen))
            && old != new
        {
            self.pending.push(Event::Progress(old, new));
        }
        if let Some(text) = access::announcement(before, &screen) {
            self.pending.push(Event::Announce(text));
        }
        self.access.update(View {
            window,
            screen: screen.clone(),
            layout: new_layout.clone(),
            focus: (!screen.buttons.is_empty()).then_some(self.focus),
            language: self.language,
        });
        self.layout = new_layout;
        self.screen = Some(screen);
        invalidate(window);
    }

    fn tick(&mut self, window: HWND) {
        let Mode::Following { shared, follower, end } = &mut self.mode else { return };
        let phase = shared.lock().unwrap_or_else(PoisonError::into_inner).clone();
        match follower.tick(&phase, Instant::now()) {
            Tick::Show(screen) => {
                self.show_screen(window, screen);
                // The spinner turns on every frame.
                if self.animate
                    && self.screen.as_ref().is_some_and(|screen| screen.current().is_some())
                {
                    invalidate(window);
                }
            }
            Tick::End(phase) => *end = Some(ProgressEnd::Ended(phase)),
        }
    }

    /// Draws the window, and says when it must be drawn again.
    fn paint(&mut self, window: HWND) -> Redraw {
        let Some(screen) = &self.screen else { return Redraw::Never };
        let spin = if self.animate {
            (self.started.elapsed().as_secs_f32() / SPIN_SECONDS).fract()
        } else {
            0.0
        };
        let frame = Frame {
            screen,
            layout: &self.layout,
            palette: &self.palette,
            backdrop: self.backdrop,
            hover: self.hover,
            pressed: self.pressed,
            focus: self.focus_visible.then_some(self.focus),
            spin,
        };
        redraw_after(&self.painter.paint(window, &frame))
    }

    /// Does what `redraw` says: asks for a paint now, starts the slow retry
    /// timer (once, until it fires or a frame is drawn), or stops that timer
    /// because the frame is on the window.
    fn schedule(&mut self, window: HWND, redraw: Redraw) {
        match redraw {
            Redraw::Now => invalidate(window),
            Redraw::Later => {
                if !self.retry_pending {
                    self.retry_pending = WindowHandle(window).start_timer(RETRY_TIMER, RETRY_MS);
                }
            }
            Redraw::Never => self.stop_retry(window),
        }
    }

    /// Stops the retry timer, if it runs.
    fn stop_retry(&mut self, window: HWND) {
        if self.retry_pending {
            WindowHandle(window).stop_timer(RETRY_TIMER);
            self.retry_pending = false;
        }
    }

    /// The user pressed the button at `index`.
    fn press(&mut self, index: usize) {
        let command = self
            .screen
            .as_ref()
            .and_then(|screen| screen.buttons.get(index))
            .map(|button| button.command);
        match command {
            Some(Command::OpenApp) => {
                if let Mode::Failing { choice } = &mut self.mode {
                    *choice = Some(Choice::OpenApp);
                }
            }
            Some(Command::Close) => self.close(),
            None => {}
        }
    }

    /// The window is closed: by its button, Esc, Alt+F4 or the title bar.
    fn close(&mut self) {
        match &mut self.mode {
            Mode::Following { end, .. } => *end = Some(ProgressEnd::Closed),
            Mode::Failing { choice } => *choice = Some(Choice::Close),
            Mode::Idle => {}
        }
    }

    /// Whether a ticked follower already ended the update.
    fn follow_ended(&self) -> bool {
        matches!(self.mode, Mode::Following { end: Some(_), .. })
    }

    fn button_count(&self) -> usize {
        self.screen.as_ref().map_or(0, |screen| screen.buttons.len())
    }

    fn key(&mut self, window: HWND, key: u16) -> bool {
        let key = match key {
            _ if key == VK_ESCAPE.0 => Key::Escape,
            _ if key == VK_RETURN.0 => Key::Enter,
            _ if key == VK_SPACE.0 => Key::Space,
            _ if key == VK_LEFT.0 => Key::Left,
            _ if key == VK_RIGHT.0 => Key::Right,
            _ if key == VK_TAB.0 => {
                // SAFETY: reads the key state of this thread's input.
                let shift = unsafe { GetKeyState(i32::from(VK_SHIFT.0)) } < 0;
                Key::Tab { back: shift }
            }
            _ => return false,
        };
        let focus = Focus { at: self.focus, visible: self.focus_visible };
        let default = self.screen.as_ref().and_then(Screen::default_button);
        match keys::action(key, self.button_count(), focus, default) {
            Action::Close => self.close(),
            Action::Press(index) => self.press(index),
            Action::Focus(index) => {
                self.focus = index;
                self.focus_visible = true;
                self.access.focus(Some(index));
                self.pending.push(Event::Focus(index));
                invalidate(window);
            }
            Action::Nothing => return false,
        }
        true
    }

    fn mouse(&mut self, window: HWND, message: u32, lparam: LPARAM) {
        let scale = 96.0 / dpi_of(window) as f32;
        let x = f32::from(lparam.0 as i16) * scale;
        let y = f32::from((lparam.0 >> 16) as i16) * scale;
        let at = self.layout.button_at(x, y);
        match message {
            WM_MOUSEMOVE => {
                if !self.tracking_mouse {
                    let mut track = TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: window,
                        dwHoverTime: 0,
                    };
                    // SAFETY: `track` is sized and names this live window.
                    self.tracking_mouse = unsafe { TrackMouseEvent(&mut track) }.is_ok();
                }
                if at != self.hover {
                    self.hover = at;
                    invalidate(window);
                }
            }
            WM_LBUTTONDOWN => {
                self.pressed = at;
                // This window takes the mouse until the button is up.
                WindowHandle(window).capture();
                invalidate(window);
            }
            WM_LBUTTONUP => {
                // Taken before the capture is released: releasing it sends
                // WM_CAPTURECHANGED, which forgets a button still pressed.
                let pressed = self.pressed.take();
                WindowHandle::release_capture();
                invalidate(window);
                if let Some(index) = pressed.filter(|&index| Some(index) == at) {
                    self.press(index);
                }
            }
            _ => {}
        }
    }

    fn handle(
        &mut self,
        window: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> Option<LRESULT> {
        match message {
            WM_PAINT => {
                let mut paint = PAINTSTRUCT::default();
                // SAFETY: a live window, inside WM_PAINT.
                unsafe { BeginPaint(window, &mut paint) };
                let redraw = self.paint(window);
                // SAFETY: matches BeginPaint.
                _ = unsafe { EndPaint(window, &paint) };
                // A frame lost with the device, or not drawn at all: no
                // tick may be left to ask, as on the failure screen, so ask
                // here.
                self.schedule(window, redraw);
            }
            // Everything is drawn in WM_PAINT; erasing would flash.
            WM_ERASEBKGND => return Some(LRESULT(1)),
            WM_SIZE => {
                self.painter.resize(window);
                invalidate(window);
            }
            WM_DPICHANGED => {
                // SAFETY: Windows passes the suggested rectangle with this
                // message.
                let suggested = unsafe { *(lparam.0 as *const RECT) };
                let dpi = u32::from(wparam.0 as u16);
                let (width, height) = outer_size(self.layout.width, self.layout.height, dpi);
                // Moved where Windows suggests.
                let flags = SWP_NOZORDER | SWP_NOACTIVATE;
                set_window_position(
                    window,
                    (suggested.left, suggested.top),
                    (width, height),
                    flags,
                );
                self.painter.resize(window);
                invalidate(window);
            }
            WM_TIMER if wparam.0 == TICK_TIMER => self.tick(window),
            // One shot: a paint that fails again starts it again.
            WM_TIMER if wparam.0 == RETRY_TIMER => {
                self.stop_retry(window);
                invalidate(window);
            }
            WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP => self.mouse(window, message, lparam),
            // The capture went elsewhere (Alt+Tab, a UAC prompt, WM_CANCELMODE
            // through `DefWindowProc`) before the button came up: the
            // WM_LBUTTONUP goes elsewhere too, and nothing else would
            // release the button.
            WM_CAPTURECHANGED => {
                if self.pressed.take().is_some() {
                    invalidate(window);
                }
            }
            WM_MOUSELEAVE => {
                self.tracking_mouse = false;
                if self.hover.take().is_some() {
                    invalidate(window);
                }
            }
            WM_KEYDOWN => {
                if !self.key(window, wparam.0 as u16) {
                    return None;
                }
            }
            WM_CLOSE => self.close(),
            INVOKE_MESSAGE => self.press(wparam.0),
            WM_SETTINGCHANGE
            | WM_THEMECHANGED
            | WM_SYSCOLORCHANGE
            | WM_DWMCOLORIZATIONCOLORCHANGED => {
                self.apply_look(window);
                return None;
            }
            _ if message == self.taskbar_created => {
                self.taskbar = Taskbar::new();
                if let (Some(taskbar), Some(screen)) = (&self.taskbar, &self.screen) {
                    taskbar.show(window, screen);
                }
            }
            _ => return None,
        }
        Some(LRESULT(0))
    }
}

fn invalidate(window: HWND) {
    WindowHandle(window).invalidate();
}

/// Asks for Mica, or takes it back, and says whether Windows took it.
fn set_mica(window: HWND, on: bool) -> bool {
    // The whole window is frame, so that Mica shows behind the content
    // where it is cleared to transparent.
    let margin = if on { -1 } else { 0 };
    let margins = MARGINS {
        cxLeftWidth: margin,
        cxRightWidth: margin,
        cyTopHeight: margin,
        cyBottomHeight: margin,
    };
    // SAFETY: valid margins on a live window.
    let extended = unsafe { DwmExtendFrameIntoClientArea(window, &margins) };
    let kind = if on { DWMSBT_MAINWINDOW } else { DWMSBT_NONE };
    let set = set_dwm_integer(window, DWMWA_SYSTEMBACKDROP_TYPE, kind.0);
    extended.is_ok() && set.is_ok()
}

/// Sets a window attribute that is one 32-bit integer: a BOOL or a
/// backdrop type.
fn set_dwm_integer(window: HWND, attribute: DWMWINDOWATTRIBUTE, value: i32) -> Result<()> {
    // SAFETY: `value` lives through the call and is as large as `size` says;
    // a window that is not live, or an attribute of another size, only makes
    // the call fail.
    unsafe {
        DwmSetWindowAttribute(
            window,
            attribute,
            (&raw const value).cast::<c_void>(),
            size_of::<i32>() as u32,
        )
    }
}

/// Moves and sizes `window` to the outer rectangle, as `flags` say.
fn set_window_position(
    window: HWND,
    (x, y): (i32, i32),
    (width, height): (i32, i32),
    flags: SET_WINDOW_POS_FLAGS,
) {
    // SAFETY: a window that is not live only makes the call fail.
    _ = unsafe { SetWindowPos(window, None, x, y, width, height, flags) };
}

/// Tells screen readers what the state set aside, once it is free.
fn flush(state: &RefCell<State>) {
    let taken = state
        .try_borrow_mut()
        .ok()
        .map(|mut state| (std::mem::take(&mut state.pending), state.access.clone()));
    if let Some((events, access)) = taken {
        access.raise(events);
    }
}

unsafe extern "system" fn window_procedure(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_NCCREATE {
        // SAFETY: for WM_NCCREATE, `lparam` points at the CREATESTRUCTW,
        // whose parameter is the state `Window::open` passed.
        let created = unsafe { &*(lparam.0 as *const CREATESTRUCTW) };
        // SAFETY: stores the state's address with the live window.
        unsafe { SetWindowLongPtrW(window, GWLP_USERDATA, created.lpCreateParams as isize) };
    }
    // What WM_NCCREATE stored, or null before it.
    let state = WindowHandle(window).user_data().cast::<RefCell<State>>();
    // SAFETY: when set, it is the `Rc::as_ptr` of the state, which `Window`
    // keeps alive until after the window is destroyed. Moving the `Window`
    // (and its `Rc`) moves no state and retags nothing; every access, here
    // and in `Window`, is through a shared `&RefCell`, whose own borrow
    // flag (`try_borrow*`) arbitrates the mutation, so no `&mut State`
    // overlaps another reference. The window's thread is the only one that
    // dispatches its messages, and `Rc` is not `Send`.
    let state = unsafe { state.as_ref() };
    // A screen reader asks for the window's elements; answered without
    // holding the state, as the answer can call the providers.
    if message == WM_GETOBJECT
        && lparam.0 as i32 == UiaRootObjectId
        && let Some(access) =
            state.and_then(|state| state.try_borrow().ok()).map(|state| state.access.clone())
    {
        return access.answer(window, wparam, lparam);
    }
    let handled = state
        .and_then(|state| state.try_borrow_mut().ok())
        .and_then(|mut state| state.handle(window, message, wparam, lparam));
    if let Some(state) = state {
        flush(state);
    }
    match handled {
        Some(result) => result,
        // A close that arrives while the state is busy must not destroy
        // the window behind its owner's back.
        None if message == WM_CLOSE => LRESULT(0),
        // SAFETY: the default handling, for a live window.
        None => unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
}

impl Window {
    /// Makes the window, hidden, in the app's `theme` and `language`.
    pub fn open(theme: CompanionTheme, language: Language) -> Result<Self> {
        // COM for this thread, for Direct2D's helpers and the taskbar, and
        // as a single-threaded apartment, which the accessibility providers
        // need. A thread that is already multithreaded fails here, and the
        // caller falls back to the task dialog.
        initialise_com()?;
        let painter = Painter::new()?;
        let look = system::look(theme);
        let state = Rc::new(RefCell::new(State {
            theme,
            language,
            painter,
            palette: Palette::new(look),
            backdrop: Backdrop::Solid,
            animate: system::animations_on(),
            tick_ms: TICK_MS,
            screen: None,
            // A first layout, for the window's first size.
            layout: Layout::default(),
            hover: None,
            pressed: None,
            focus: 0,
            focus_visible: false,
            tracking_mouse: false,
            mode: Mode::Idle,
            started: Instant::now(),
            taskbar: None,
            // SAFETY: a NUL-terminated literal.
            taskbar_created: unsafe { RegisterWindowMessageW(w!("TaskbarButtonCreated")) },
            access: Access::new(),
            pending: Vec::new(),
            retry_pending: false,
        }));
        let first =
            lay_out(&Screen::working(None, Step::Preparing, 0, language), &state.borrow().painter);
        let (x, y, width, height) = placement(&first);
        state.borrow_mut().layout = first;

        let module = module()?;
        let class = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(window_procedure),
            hInstance: module.into(),
            // SAFETY: the resource ID in a name's place, as Windows takes it.
            hIcon: unsafe { LoadIconW(Some(module.into()), PCWSTR(icon_name())) }
                .unwrap_or_default(),
            // SAFETY: a system cursor.
            hCursor: unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default(),
            lpszClassName: CLASS,
            ..Default::default()
        };
        // SAFETY: `class` is valid; registering twice fails harmlessly.
        unsafe { RegisterClassW(&class) };
        let state_pointer = Rc::as_ptr(&state);
        let title = wide(text::title(language));
        // SAFETY: the class is registered; `title` is NUL-terminated for the
        // call; the state outlives the window, as `Window` destroys the window
        // before dropping its `Rc`. The pointer is read, never written through,
        // and only ever turned into a shared reference (see `window_procedure`).
        let handle = unsafe {
            CreateWindowExW(
                EX_STYLE,
                CLASS,
                PCWSTR(title.as_ptr()),
                STYLE,
                x,
                y,
                width,
                height,
                None,
                None,
                Some(module.into()),
                Some(state_pointer.cast::<c_void>()),
            )
        }?;
        // An elevated window hears from the unelevated taskbar only when
        // it lets that message through.
        let taskbar_created = state.borrow().taskbar_created;
        // SAFETY: a live window and a registered message.
        _ = unsafe { ChangeWindowMessageFilterEx(handle, taskbar_created, MSGFLT_ALLOW, None) };
        // The look the state was made with, not asked of Windows again.
        state.borrow_mut().style_window(handle, look);
        let window = Self { handle, state };
        // On failure the window is dropped, and destroyed, unseen.
        window.state.borrow_mut().painter.prepare(handle)?;
        Ok(window)
    }

    fn show(&self) {
        let window = WindowHandle(self.handle);
        if !window.is_visible() {
            window.show(SW_SHOWNORMAL);
            // The app that started this had the foreground, so Windows lets
            // it take it.
            window.bring_to_foreground();
        }
    }

    /// Runs the window's messages until `done` says so.
    fn run_until(&self, done: impl Fn(&State) -> bool) {
        loop {
            if done(&self.state.borrow()) {
                return;
            }
            let mut message = MSG::default();
            // SAFETY: a valid out-pointer; every window of this thread.
            let got = unsafe { GetMessageW(&mut message, None, 0, 0) };
            if got.0 <= 0 {
                return;
            }
            // SAFETY: a message just taken from the queue.
            _ = unsafe { TranslateMessage(&message) };
            // SAFETY: as above.
            unsafe { DispatchMessageW(&message) };
        }
    }
}

impl Surface for Window {
    fn follow(&mut self, shared: &Arc<Mutex<Phase>>, follower: Follower) -> ProgressEnd {
        let ended = {
            let mut state = self.state.borrow_mut();
            state.mode = Mode::Following { shared: Arc::clone(shared), follower, end: None };
            state.tick(self.handle);
            state.follow_ended()
        };
        flush(&self.state);
        // The watch can have ended the update before the window was made
        // (it takes about 100 ms): the first tick then showed no screen, and
        // showing the window would flash it empty and take the foreground.
        if !ended {
            self.show();
            // Stopped below, before the window goes.
            {
                let mut state = self.state.borrow_mut();
                state.tick_ms = state.tick_interval();
                WindowHandle(self.handle).start_timer(TICK_TIMER, state.tick_ms);
            }
            self.run_until(State::follow_ended);
            WindowHandle(self.handle).stop_timer(TICK_TIMER);
        }
        let mut state = self.state.borrow_mut();
        match std::mem::replace(&mut state.mode, Mode::Idle) {
            Mode::Following { end: Some(end), .. } => end,
            // The message loop ended without an answer: Windows is shutting
            // the session down.
            _ => ProgressEnd::Closed,
        }
    }

    fn fail(&mut self, headline: &str, reason: &str, can_open: bool) -> Choice {
        {
            let mut state = self.state.borrow_mut();
            let screen =
                Screen::failed(headline, reason, can_open, state.screen.as_ref(), state.language);
            state.mode = Mode::Failing { choice: None };
            state.show_screen(self.handle, screen);
        }
        flush(&self.state);
        self.show();
        self.run_until(|state| matches!(state.mode, Mode::Failing { choice: Some(_) }));
        let mut state = self.state.borrow_mut();
        match std::mem::replace(&mut state.mode, Mode::Idle) {
            Mode::Failing { choice: Some(choice) } => choice,
            _ => Choice::Close,
        }
    }

    fn hide(&mut self) {
        WindowHandle(self.handle).show(SW_HIDE);
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        let access = self.state.borrow().access.clone();
        access.disconnect(self.handle);
        // SAFETY: the window this owns; its state is dropped after it.
        _ = unsafe { DestroyWindow(self.handle) };
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use windows::Win32::Foundation::{E_HANDLE, RPC_E_CHANGED_MODE};
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
    use windows::Win32::UI::WindowsAndMessaging::{SendMessageW, WM_CANCELMODE};

    use super::*;
    use crate::follow::GiveUp;

    /// Follows an update the watch has already `ended` as, on a window that
    /// is not shown yet.
    fn follow_already_ended(window: &mut Window, ended: Phase) -> ProgressEnd {
        let shared = Arc::new(Mutex::new(ended));
        let give_up = GiveUp::new(Duration::from_secs(60), Phase::Failed("stuck".into()));
        window.follow(&shared, Follower::new(None, give_up, Language::English))
    }

    /// A window showing a failure with two buttons, and the mouse position
    /// (client pixels, as a mouse message has it) in the middle of the first.
    fn window_with_a_button() -> (Window, LPARAM) {
        let window =
            Window::open(CompanionTheme::Light, Language::English).expect("a hidden window");
        let mut state = window.state.borrow_mut();
        state.show_screen(
            window.handle,
            Screen::failed("It failed", "Why", true, None, Language::English),
        );
        state.mode = Mode::Failing { choice: None };
        let button = state.layout.buttons[0];
        let scale = dpi_of(window.handle) as f32 / 96.0;
        let x = ((button.x + button.width / 2.0) * scale) as i32;
        let y = ((button.y + button.height / 2.0) * scale) as i32;
        let at = LPARAM(((y as isize) << 16) | (x as isize & 0xFFFF));
        drop(state);
        (window, at)
    }

    fn send(window: &Window, message: u32, lparam: LPARAM) {
        // SAFETY: a live window of this thread; the message carries no pointer.
        unsafe { SendMessageW(window.handle, message, Some(WPARAM(0)), Some(lparam)) };
    }

    fn pressed(window: &Window) -> Option<usize> {
        window.state.borrow().pressed
    }

    #[test]
    fn no_window_opens_on_a_multithreaded_thread() {
        let code = std::thread::spawn(|| {
            // SAFETY: no reserved argument; the thread is new, so this
            // makes it a multithreaded apartment.
            unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
                .ok()
                .expect("a fresh thread joins as multithreaded");
            Window::open(CompanionTheme::Light, Language::English).err().map(|error| error.code())
        })
        .join()
        .expect("the thread ends");
        assert_eq!(
            code,
            Some(RPC_E_CHANGED_MODE),
            "(window on a multithreaded thread): expected RPC_E_CHANGED_MODE | received: {code:?}"
        );
    }

    #[test]
    fn a_screen_of_another_height_resizes_the_window_and_its_target_while_the_state_is_busy() {
        let window =
            Window::open(CompanionTheme::Light, Language::English).expect("a hidden window");
        let working = Screen::working(None, Step::Installing, 10, Language::English);
        let failed = Screen::failed(
            "It failed",
            &"A long reason. ".repeat(12),
            false,
            Some(&working),
            Language::English,
        );
        let mut state = window.state.borrow_mut();
        for (what, screen) in [("working", working), ("failed", failed)] {
            // The state is borrowed here, so the WM_SIZE this sends finds it
            // busy and goes to `DefWindowProc`: `show_screen` must resize the
            // painter's target itself.
            state.show_screen(window.handle, screen);
            let scale = dpi_of(window.handle) as f32 / 96.0;
            let wanted = (
                (state.layout.width * scale).ceil() as i32,
                (state.layout.height * scale).ceil() as i32,
            );
            let client = WindowHandle(window.handle).client_rect().expect("the client rectangle");
            assert_eq!(
                (client.right - client.left, client.bottom - client.top),
                wanted,
                "({what} screen): expected the client area to match the layout"
            );
            assert_eq!(
                state.painter.target_pixel_size(),
                Some((wanted.0 as u32, wanted.1 as u32)),
                "({what} screen): expected the render target as big as the client area"
            );
            assert!(
                matches!(paint_now(&mut state, window.handle), Ok(Drawn::Done)),
                "({what} screen): expected a paint that draws"
            );
        }
    }

    /// Paints the state's screen as `WM_PAINT` does, but says how it went.
    fn paint_now(state: &mut State, window: HWND) -> Result<Drawn> {
        let screen = state.screen.as_ref().expect("a screen shown");
        let frame = Frame {
            screen,
            layout: &state.layout,
            palette: &state.palette,
            backdrop: state.backdrop,
            hover: None,
            pressed: None,
            focus: None,
            spin: 0.0,
        };
        state.painter.paint(window, &frame)
    }

    #[test]
    fn the_pointer_the_window_keeps_is_the_states_whatever_is_done_with_the_window() {
        let (window, at) = window_with_a_button();
        // `main` moves the window by value into a `Box<dyn Surface>`.
        let moved = Box::new(window);
        let kept = WindowHandle(moved.handle).user_data();
        assert_eq!(
            kept.addr(),
            Rc::as_ptr(&moved.state).addr(),
            "(user data after the window moved): expected the state's address"
        );
        send(&moved, WM_LBUTTONDOWN, at);
        assert_eq!(
            pressed(&moved),
            Some(0),
            "(message after the move): expected it reach the state"
        );
    }

    #[test]
    fn a_button_left_pressed_when_the_capture_is_lost_is_released() {
        let (window, at) = window_with_a_button();
        send(&window, WM_LBUTTONDOWN, at);
        assert_eq!(pressed(&window), Some(0), "(mouse down on the first button): expected it held");
        // Alt+Tab or a UAC prompt takes the capture: no button-up comes.
        WindowHandle::release_capture();
        assert_eq!(
            pressed(&window),
            None,
            "(capture lost before the button came up): expected no button held"
        );
    }

    #[test]
    fn a_cancelled_mode_releases_a_button_held_down() {
        let (window, at) = window_with_a_button();
        send(&window, WM_LBUTTONDOWN, at);
        // `DefWindowProc` answers this by releasing the capture.
        send(&window, WM_CANCELMODE, LPARAM(0));
        assert_eq!(
            pressed(&window),
            None,
            "(WM_CANCELMODE with the button down): expected no button held"
        );
    }

    #[test]
    fn a_click_still_presses_its_button_when_the_capture_is_released_on_button_up() {
        let (window, at) = window_with_a_button();
        send(&window, WM_LBUTTONDOWN, at);
        send(&window, WM_LBUTTONUP, at);
        let mode = &window.state.borrow().mode;
        assert!(
            matches!(mode, Mode::Failing { choice: Some(Choice::OpenApp) }),
            "(click on Open SysPilot): expected the choice to open the app | received: {}",
            match mode {
                Mode::Failing { choice } => format!("{choice:?}"),
                _ => "another mode".to_owned(),
            }
        );
    }

    #[test]
    fn an_update_that_ended_before_the_window_showed_never_shows_it() {
        for ended in [Phase::AlreadyCurrent, Phase::Failed("why".into())] {
            let mut window =
                Window::open(CompanionTheme::Light, Language::English).expect("a hidden window");
            let end = follow_already_ended(&mut window, ended.clone());
            assert_eq!(
                end,
                ProgressEnd::Ended(ended.clone()),
                "({ended:?} before the first tick): expected the update's end"
            );
            let visible = WindowHandle(window.handle).is_visible();
            assert!(
                !visible,
                "({ended:?} before the first tick): expected the window still hidden | \
                 received: shown"
            );
            let screen = window.state.borrow().screen.clone();
            assert_eq!(
                screen, None,
                "({ended:?} before the first tick): expected no screen drawn | received: {screen:?}"
            );
        }
    }

    #[test]
    fn the_follower_ticks_at_frame_rate_only_while_windows_animates() {
        let window =
            Window::open(CompanionTheme::Light, Language::English).expect("a hidden window");
        let mut state = window.state.borrow_mut();
        for (animate, expected) in [(true, TICK_MS), (false, SLOW_TICK_MS)] {
            state.animate = animate;
            assert_eq!(
                state.tick_interval(),
                expected,
                "(tick with animations {}): expected the period in milliseconds",
                if animate { "on" } else { "off" }
            );
        }
        assert_eq!(
            SLOW_TICK_MS, 500,
            "(slow tick): expected the watch's 500 ms look interval, in milliseconds"
        );
    }

    #[test]
    fn a_tick_timer_that_runs_moves_to_the_period_the_setting_now_asks_for() {
        let window =
            Window::open(CompanionTheme::Light, Language::English).expect("a hidden window");
        let mut state = window.state.borrow_mut();
        state.animate = false;
        // Not following: no timer to move, and none is started.
        state.retime(window.handle);
        assert_eq!(
            state.tick_ms, TICK_MS,
            "(animations off while not following): expected the period left alone"
        );
        assert!(
            !WindowHandle(window.handle).stop_timer(TICK_TIMER),
            "(animations off while not following): expected no tick timer | received: one running"
        );
        let give_up = GiveUp::new(Duration::from_secs(60), Phase::Failed("stuck".into()));
        state.mode = Mode::Following {
            shared: Arc::new(Mutex::new(Phase::Working(Step::Preparing))),
            follower: Follower::new(None, give_up, Language::English),
            end: None,
        };
        state.retime(window.handle);
        assert_eq!(
            state.tick_ms, SLOW_TICK_MS,
            "(animations off while following): expected the slow period"
        );
        assert!(
            WindowHandle(window.handle).stop_timer(TICK_TIMER),
            "(animations off while following): expected the tick timer running | received: none"
        );
    }

    #[test]
    fn a_paint_that_failed_or_gave_up_is_drawn_later_and_a_lost_frame_at_once() {
        use windows::Win32::Foundation::E_FAIL;
        let failed: Result<Drawn> = Err(windows::core::Error::from(E_FAIL));
        for (what, drawn, expected) in [
            ("drawn", Ok(Drawn::Done), Redraw::Never),
            ("lost with the device", Ok(Drawn::Again), Redraw::Now),
            ("lost too often", Ok(Drawn::GaveUp), Redraw::Later),
            ("EndDraw or the new target failed", failed, Redraw::Later),
        ] {
            assert_eq!(redraw_after(&drawn), expected, "(paint {what}): expected the redraw");
        }
    }

    #[test]
    fn a_window_with_no_tick_timer_starts_a_retry_when_a_paint_gives_up_or_fails() {
        let window =
            Window::open(CompanionTheme::Light, Language::English).expect("a hidden window");
        let mut state = window.state.borrow_mut();
        // The failure screen runs no tick timer: only the retry can draw.
        assert!(!state.retry_pending, "(new window): expected no retry waiting");
        state.schedule(window.handle, Redraw::Later);
        assert!(state.retry_pending, "(paint gave up): expected a retry waiting | received: none");
        assert!(
            WindowHandle(window.handle).stop_timer(RETRY_TIMER),
            "(paint gave up): expected the retry timer to run | received: none"
        );
    }

    #[test]
    fn the_retry_is_spent_when_it_fires_so_that_a_failing_paint_can_start_it_again() {
        let window =
            Window::open(CompanionTheme::Light, Language::English).expect("a hidden window");
        window.state.borrow_mut().schedule(window.handle, Redraw::Later);
        // SAFETY: a live window of this thread; the timer id is the only
        // argument, and the message carries no pointer.
        unsafe {
            SendMessageW(window.handle, WM_TIMER, Some(WPARAM(RETRY_TIMER)), Some(LPARAM(0)))
        };
        assert!(
            !window.state.borrow().retry_pending,
            "(retry fired): expected the timer spent | received: still waiting"
        );
        assert!(
            !WindowHandle(window.handle).stop_timer(RETRY_TIMER),
            "(retry fired): expected no timer left | received: one running"
        );
        let mut state = window.state.borrow_mut();
        state.schedule(window.handle, Redraw::Later);
        assert!(state.retry_pending, "(paint failed again): expected a new retry waiting");
    }

    #[test]
    fn a_good_frame_stops_the_retry() {
        let window =
            Window::open(CompanionTheme::Light, Language::English).expect("a hidden window");
        let mut state = window.state.borrow_mut();
        state.schedule(window.handle, Redraw::Later);
        state.schedule(window.handle, Redraw::Never);
        assert!(!state.retry_pending, "(good frame): expected no retry waiting");
        assert!(
            !WindowHandle(window.handle).stop_timer(RETRY_TIMER),
            "(good frame): expected the retry timer stopped | received: one running"
        );
    }

    #[test]
    fn a_window_is_moved_and_sized_to_the_outer_rectangle_given() {
        let window =
            Window::open(CompanionTheme::Light, Language::English).expect("a hidden window");
        set_window_position(window.handle, (10, 20), (300, 200), SWP_NOZORDER | SWP_NOACTIVATE);
        let rect = WindowHandle(window.handle).window_rect().expect("the window's rectangle");
        assert_eq!(
            (rect.left, rect.top, rect.right - rect.left, rect.bottom - rect.top),
            (10, 20, 300, 200),
            "(outer rectangle): expected left, top, width and height of 10, 20, 300, 200"
        );
    }

    #[test]
    fn a_window_attribute_is_set_on_a_window_and_refused_on_none() {
        let window =
            Window::open(CompanionTheme::Light, Language::English).expect("a hidden window");
        let set = set_dwm_integer(window.handle, DWMWA_USE_IMMERSIVE_DARK_MODE, 1);
        assert!(
            set.is_ok(),
            "(dark title bar on a live window): expected it set | received: {set:?}"
        );
        let refused = set_dwm_integer(HWND::default(), DWMWA_USE_IMMERSIVE_DARK_MODE, 1)
            .map_err(|error| error.code());
        assert_eq!(refused, Err(E_HANDLE), "(no window): expected the invalid handle error");
    }

    #[test]
    fn the_window_grows_with_the_dpi_and_takes_its_frame_around_the_content() {
        let (width, height) = outer_size(520.0, 300.0, 96);
        assert!(
            width > 520 && height > 300,
            "(96 dpi): expected the frame around 520x300 | received: {width}x{height}"
        );
        let (wide, high) = outer_size(520.0, 300.0, 144);
        assert!(
            wide >= 780 && high >= 450 && wide > width && high > height,
            "(144 dpi): expected at least 780x450 | received: {wide}x{high}"
        );
    }
}
