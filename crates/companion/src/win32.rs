//! Win32 and COM calls that more than one module makes, as safe functions:
//! each unsafe call is argued here once, and the callers have none.

use windows::Win32::Foundation::{HMODULE, HWND};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::core::{GUID, Interface, Result};

/// Joins this thread to COM, as a single-threaded apartment. A second call
/// on the thread changes nothing, and COM stays until the thread ends.
pub fn initialise_com() {
    // SAFETY: no reserved argument; a thread already in another mode only
    // makes the call report so.
    _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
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
    use windows::Win32::Graphics::Imaging::{CLSID_WICImagingFactory, IWICImagingFactory};

    use super::*;

    #[test]
    fn a_scratch_window_is_a_live_window_until_it_is_dropped() {
        use windows::Win32::UI::WindowsAndMessaging::IsWindow;
        let window = ScratchWindow::new();
        let handle = window.0;
        // SAFETY: plain query; a stale handle only makes it answer false.
        assert!(unsafe { IsWindow(Some(handle)) }.as_bool(), "(live): expected a window");
        drop(window);
        // SAFETY: as above.
        assert!(!unsafe { IsWindow(Some(handle)) }.as_bool(), "(dropped): expected it destroyed");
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
        initialise_com();
        // Twice is as good as once.
        initialise_com();
        let factory = create_in_process::<IWICImagingFactory>(&CLSID_WICImagingFactory);
        assert!(factory.is_ok(), "(WIC factory): expected one made | received: {factory:?}");
    }
}
