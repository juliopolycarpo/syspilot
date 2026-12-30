//! Finds the SysPilot window of a process and saves a picture of it.
//!
//! The main window handle Windows keeps for a process is not reliable for an
//! elevated WinUI one: it can be the 50x50 `UAC_InputIndicatorOverlayWnd` the
//! process also owns. This walks the top-level windows instead and picks the
//! visible one whose title starts with "SysPilot" (the app sets
//! `SysPilot - <page>`).

use std::fs;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId,
    IsWindowVisible,
};
use windows::core::BOOL;

use crate::gdiplus::{Bitmap, GdiPlus};
use crate::processes;

/// `PW_RENDERFULLCONTENT`: ask the compositor for the real content.
const RENDER_FULL_CONTENT: PRINT_WINDOW_FLAGS = PRINT_WINDOW_FLAGS(2);

/// Whether `title` is one the app gives its main window.
fn is_main_window_title(title: &str) -> bool {
    title.starts_with("SysPilot")
}

/// Every top-level window of the process `process_id`, front to back.
fn windows_of(process_id: u32) -> Vec<HWND> {
    unsafe extern "system" fn collect(window: HWND, all: LPARAM) -> BOOL {
        // SAFETY: `all` is the vector `windows_of` passes, borrowed for the
        // enumeration and used by nothing else meanwhile.
        let all = unsafe { &mut *(all.0 as *mut Vec<HWND>) };
        all.push(window);
        true.into()
    }
    let mut all: Vec<HWND> = Vec::new();
    // SAFETY: `collect` matches the callback's signature and `all` outlives
    // the call. An enumeration that fails part way keeps what it found.
    let _ = unsafe { EnumWindows(Some(collect), LPARAM(&raw mut all as isize)) };
    all.retain(|window| {
        let mut owner = 0;
        // SAFETY: `owner` is a valid out-pointer; a window that is gone
        // leaves it 0.
        unsafe { GetWindowThreadProcessId(*window, Some(&mut owner)) };
        owner == process_id
    });
    all
}

fn title(window: HWND) -> String {
    let mut buffer = [0u16; 256];
    // SAFETY: `buffer` is writable; a window that is gone gives no text.
    let length = unsafe { GetWindowTextW(window, &mut buffer) };
    String::from_utf16_lossy(&buffer[..length.max(0) as usize])
}

fn class(window: HWND) -> String {
    let mut buffer = [0u16; 256];
    // SAFETY: as in `title`.
    let length = unsafe { GetClassNameW(window, &mut buffer) };
    String::from_utf16_lossy(&buffer[..length.max(0) as usize])
}

fn is_visible(window: HWND) -> bool {
    // SAFETY: a call by value; a window that is gone is not visible.
    unsafe { IsWindowVisible(window) }.as_bool()
}

/// The visible, titled SysPilot window of the process, when it has one.
pub fn find_main_window(process_id: u32) -> Option<HWND> {
    windows_of(process_id)
        .into_iter()
        .find(|window| is_visible(*window) && is_main_window_title(&title(*window)))
}

/// One line for each top-level window the process owns, of any class and
/// visible or not: for a report on one that shows no SysPilot window.
pub fn describe_windows(process_id: u32) -> Vec<String> {
    windows_of(process_id)
        .into_iter()
        .map(|window| {
            format!(
                "0x{:x} class={} visible={} title='{}'",
                window.0 as usize,
                class(window),
                is_visible(window),
                title(window)
            )
        })
        .collect()
}

/// Waits up to `limit` for the SysPilot window of the process.
pub fn wait_for_main_window(process_id: u32, limit: Duration) -> Result<HWND, String> {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(window) = find_main_window(process_id) {
            return Ok(window);
        }
        // A process that has ended shows no window any more: say so now,
        // not after the whole wait.
        if processes::find(process_id)?.is_none() {
            return Err(format!(
                "(window): expected process {process_id} to show a SysPilot window | received: it ended"
            ));
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "(window): expected process {process_id} to show a SysPilot window within {} seconds | received: none",
                limit.as_secs()
            ));
        }
        thread::sleep(Duration::from_millis(100));
    }
}

/// Saves `window` as a PNG at `path` and returns its width and height.
///
/// `PrintWindow` with full-content rendering captures the window as composed
/// (WinUI content included) even when other windows cover it, in physical
/// pixels at its current DPI.
pub fn capture(window: HWND, path: &Path) -> Result<(u32, u32), String> {
    // So that the rectangle is in physical pixels. Refused when it was set
    // before, as by an earlier capture, which is fine.
    // SAFETY: a call by value that only changes this process.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let mut rect = RECT::default();
    // SAFETY: `rect` is a valid out-pointer.
    unsafe { GetWindowRect(window, &mut rect) }
        .map_err(|error| format!("(window): cannot read its size: {error}"))?;
    let (width, height) = (rect.right - rect.left, rect.bottom - rect.top);
    if width <= 0 || height <= 0 {
        return Err(format!("(window): expected a visible window | received: {width}x{height}"));
    }
    let gdiplus = GdiPlus::start()?;
    let bitmap = Bitmap::new(&gdiplus, width, height)?;
    let printed = bitmap.canvas()?.with_device_context(|context| {
        // SAFETY: the device context is valid inside this closure.
        unsafe { PrintWindow(window, context, RENDER_FULL_CONTENT) }.as_bool()
    })?;
    if !printed {
        return Err("(window): expected PrintWindow to draw it | received: a refusal".to_owned());
    }
    let png = bitmap.png()?;
    let written =
        path.parent().map_or(Ok(()), fs::create_dir_all).and_then(|()| fs::write(path, png));
    written.map_err(|error| format!("(capture): cannot write {}: {error}", path.display()))?;
    Ok((width as u32, height as u32))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bounded::fixture;
    use crate::scratch::ScratchDir;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
    };
    use windows::core::{HSTRING, w};

    /// A window of this process, closed on drop.
    struct TestWindow(HWND);

    impl TestWindow {
        fn create(title: &str, visible: bool) -> Self {
            let style = WS_OVERLAPPEDWINDOW | if visible { WS_VISIBLE } else { Default::default() };
            // SAFETY: a system window class and no parent, menu or data.
            let window = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    w!("STATIC"),
                    &HSTRING::from(title),
                    style,
                    0,
                    0,
                    200,
                    100,
                    None,
                    None,
                    None,
                    None,
                )
            };
            Self(window.unwrap())
        }
    }

    impl Drop for TestWindow {
        fn drop(&mut self) {
            // SAFETY: the window was made by this thread.
            let _ = unsafe { DestroyWindow(self.0) };
        }
    }

    #[test]
    fn only_the_apps_titles_match() {
        for (title, expected) in
            [("SysPilot - Home", true), ("", false), ("Not SysPilot", false), ("syspilot", false)]
        {
            assert_eq!(is_main_window_title(title), expected, "title {title:?}");
        }
    }

    /// One test: the windows belong to the process, so two tests that ran in
    /// one process would see each other's.
    #[test]
    fn the_visible_syspilot_window_is_found_described_and_captured() {
        let id = std::process::id();
        let _untitled = TestWindow::create("", true);
        let _hidden = TestWindow::create("SysPilot - hidden", false);
        let _other = TestWindow::create("Other", true);
        assert_eq!(find_main_window(id), None, "only decoys");
        assert_eq!(
            wait_for_main_window(id, Duration::from_secs(1)).unwrap_err(),
            format!(
                "(window): expected process {id} to show a SysPilot window within 1 seconds | received: none"
            )
        );

        let main = TestWindow::create("SysPilot - Home", true);
        assert_eq!(find_main_window(id), Some(main.0));
        assert_eq!(wait_for_main_window(id, Duration::from_secs(1)), Ok(main.0));
        assert_eq!(find_main_window(0), None, "another process");

        let described = describe_windows(id);
        for expected in [
            "class=Static visible=false title='SysPilot - hidden'",
            "class=Static visible=true title='SysPilot - Home'",
            "class=Static visible=true title=''",
        ] {
            let found = described.iter().filter(|line| line.ends_with(expected)).count();
            assert_eq!(found, 1, "{expected} in {described:?}");
        }
        assert_eq!(describe_windows(0), Vec::<String>::new());

        let scratch = ScratchDir::create("window-test").unwrap();
        let shot = scratch.path().join("folder").join("shot.png");
        let (width, height) = capture(main.0, &shot).unwrap();
        assert!(width > 0 && height > 0);
        let png = fs::read(&shot).unwrap();
        assert_eq!(png[..8], *b"\x89PNG\r\n\x1a\n");
        // The IHDR chunk: the size of the picture is the window's.
        assert_eq!(png[16..20], width.to_be_bytes());
        assert_eq!(png[20..24], height.to_be_bytes());
    }

    #[test]
    fn a_process_that_ended_is_not_waited_for() {
        let mut child = fixture::cmd("exit").spawn().unwrap();
        child.wait().unwrap();
        let id = child.id();
        // The handle keeps the id from being reused, not the process listed.
        let started = Instant::now();
        assert_eq!(
            wait_for_main_window(id, Duration::from_secs(20)).unwrap_err(),
            format!(
                "(window): expected process {id} to show a SysPilot window | received: it ended"
            )
        );
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    }
}
