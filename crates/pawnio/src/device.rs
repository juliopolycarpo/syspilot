//! The real driver: one open handle on `\Device\PawnIO`.

use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::ptr;

use windows_sys::Wdk::System::IO::NtDeviceIoControlFile;
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND,
};
use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

use crate::abi::{
    DEVICE_PATH, IOCTL_EXECUTE_FN, IOCTL_LOAD_BINARY, IOCTL_VERSION, encode_execute_input,
};
use crate::error::{Error, status};
use crate::executor::Executor;
use crate::version::{MIN_DRIVER_VERSION, Version};

/// An open handle on the PawnIO device.
///
/// One handle holds one module: [`PawnIo::load`] succeeds once per handle,
/// and [`Executor::execute`] calls functions of that module. A service that
/// uses several modules opens a handle for each. The handle is closed (and
/// the module unloaded) on drop.
#[derive(Debug)]
pub struct PawnIo {
    // `File` closes the handle on drop and is `Send + Sync`: the driver
    // serialises calls on one handle with its own mutex. It is opened
    // without `FILE_FLAG_OVERLAPPED`, so the handle is synchronous and
    // `NtDeviceIoControlFile` returns the final status.
    device: File,
}

impl PawnIo {
    /// Opens the device and checks the driver version against
    /// [`MIN_DRIVER_VERSION`].
    ///
    /// # Errors
    ///
    /// [`Error::DriverAbsent`] when the device does not exist,
    /// [`Error::NotElevated`] when the caller may not open it,
    /// [`Error::DriverTooOld`] when the driver is older than supported.
    pub fn open() -> Result<Self, Error> {
        let device = Self::open_device()?;
        let found = device.driver_version()?;
        if found < MIN_DRIVER_VERSION {
            return Err(Error::DriverTooOld { found, required: MIN_DRIVER_VERSION });
        }
        Ok(device)
    }

    fn open_device() -> Result<Self, Error> {
        Self::open_path(DEVICE_PATH)
    }

    /// Opens the device at `path` for reading and writing, sharing it with
    /// other openers for both.
    fn open_path(path: &str) -> Result<Self, Error> {
        let device = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(path)
            .map_err(|error| open_error(&error))?;
        Ok(Self { device })
    }

    /// The driver version, from `IOCTL_PIO_VERSION`.
    pub fn driver_version(&self) -> Result<Version, Error> {
        let mut raw = 0u32;
        // SAFETY: the output buffer is a live `u32`, exactly the four bytes
        // the IOCTL requires; there is no input buffer.
        let result =
            unsafe { self.ioctl(IOCTL_VERSION, &[], ptr::from_mut(&mut raw).cast::<c_void>(), 4) };
        match result {
            status::SUCCESS => Ok(Version::from_raw(raw)),
            other => Err(Error::Status { operation: "version".into(), status: other }),
        }
    }

    /// Loads a module into this handle. `blob` is the release `.bin` file
    /// as is.
    ///
    /// # Errors
    ///
    /// [`Error::SignatureRefused`], [`Error::ModuleMalformed`],
    /// [`Error::NotSupported`] when the module refuses this machine,
    /// [`Error::AlreadyLoaded`] on a second load.
    pub fn load(&self, blob: &[u8]) -> Result<(), Error> {
        if u32::try_from(blob.len()).is_err() {
            return Err(Error::BufferTooLarge { bytes: blob.len() });
        }
        // SAFETY: `blob` is valid for reads for its whole length for the
        // duration of the call; the IOCTL has no output.
        let result = unsafe { self.ioctl(IOCTL_LOAD_BINARY, blob, ptr::null_mut(), 0) };
        match result {
            status::SUCCESS => Ok(()),
            other => Err(Error::from_load_status(other)),
        }
    }

    /// Issues one IOCTL and returns its NTSTATUS.
    ///
    /// # Safety
    ///
    /// `output` must be null with `output_len == 0`, or valid for writes of
    /// `output_len` bytes until the call returns. `input.len()` and
    /// `output_len` must fit `u32` (callers check).
    unsafe fn ioctl(&self, code: u32, input: &[u8], output: *mut c_void, output_len: usize) -> u32 {
        let mut block = IO_STATUS_BLOCK::default();
        let input_ptr =
            if input.is_empty() { ptr::null() } else { input.as_ptr().cast::<c_void>() };
        // SAFETY: the handle is open for the life of `self`; `block` is a
        // valid out-pointer; the buffers are valid per this function's
        // contract; no event or APC is passed because the handle is
        // synchronous.
        let result = unsafe {
            NtDeviceIoControlFile(
                self.device.as_raw_handle(),
                ptr::null_mut(),
                None,
                ptr::null(),
                &mut block,
                code,
                input_ptr,
                input.len() as u32,
                output,
                output_len as u32,
            )
        };
        result as u32
    }
}

impl Executor for PawnIo {
    fn execute(&self, function: &str, input: &[u64], output: &mut [u64]) -> Result<(), Error> {
        let request = encode_execute_input(function, input)?;
        let output_bytes = std::mem::size_of_val(output);
        if u32::try_from(output_bytes).is_err() {
            return Err(Error::BufferTooLarge { bytes: output_bytes });
        }
        output.fill(0);
        let output_ptr =
            if output.is_empty() { ptr::null_mut() } else { output.as_mut_ptr().cast::<c_void>() };
        // SAFETY: `output_ptr` is null for an empty slice, otherwise valid
        // for `output_bytes` bytes of writes; `request` fits `u32`
        // (checked in `encode_execute_input`).
        let result = unsafe { self.ioctl(IOCTL_EXECUTE_FN, &request, output_ptr, output_bytes) };
        match result {
            status::SUCCESS => Ok(()),
            other => Err(Error::from_execute_status(function, input, other)),
        }
    }
}

/// The typed error for a failed open of the device, from the Win32 error the
/// open reported. An error with no Win32 code is reported as code 0.
fn open_error(error: &io::Error) -> Error {
    let win32 = error.raw_os_error().map_or(0, i32::cast_unsigned);
    match win32 {
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => Error::DriverAbsent { win32 },
        ERROR_ACCESS_DENIED => Error::NotElevated,
        other => Error::OpenFailed { win32: other },
    }
}

/// UTF-16, NUL-terminated, for `…W` APIs.
pub(crate) fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_strings_are_nul_terminated() {
        assert_eq!(wide("ab"), [0x61, 0x62, 0]);
    }

    #[test]
    fn an_open_that_fails_is_told_by_its_win32_code() {
        for (code, expected) in [
            (2, "DriverAbsent { win32: 2 }"),
            (3, "DriverAbsent { win32: 3 }"),
            (5, "NotElevated"),
            (32, "OpenFailed { win32: 32 }"),
            (1117, "OpenFailed { win32: 1117 }"),
        ] {
            let received = format!("{:?}", open_error(&io::Error::from_raw_os_error(code)));
            assert_eq!(received, expected, "(open failed with Win32 error {code})");
        }
        let without_code = format!("{:?}", open_error(&io::Error::other("no code")));
        assert_eq!(
            without_code, "OpenFailed { win32: 0 }",
            "(open failed with an error that has no Win32 code)"
        );
    }

    /// The device that isn't there, opened through the real `CreateFileW`:
    /// the error std reports is the one the driver check relies on.
    #[test]
    fn opening_a_device_that_does_not_exist_is_driver_absent() {
        let path = r"\\?\GLOBALROOT\Device\SysPilot-Test-NoSuchDevice";
        let result = PawnIo::open_path(path);
        assert!(
            matches!(result, Err(Error::DriverAbsent { win32: 2 | 3 })),
            "(open of {path}): expected DriverAbsent with Win32 error 2 or 3 | received: {result:?}"
        );
    }

    #[test]
    fn opening_never_panics_whatever_the_machine_state() {
        // Without the driver this is DriverAbsent, without elevation
        // NotElevated; with both it opens. Each is a typed outcome.
        match PawnIo::open() {
            Ok(_) | Err(Error::DriverAbsent { .. } | Error::NotElevated) => {}
            Err(other) => {
                panic!("(pawnio.open): expected a typed open outcome | received: {other}")
            }
        }
    }
}
