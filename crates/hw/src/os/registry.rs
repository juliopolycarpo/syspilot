//! Read-only access to `HKEY_LOCAL_MACHINE` values.
//!
//! Every function takes the key path relative to `HKLM` and returns `None`
//! when the key or value is missing, has another type or cannot be read.
//! Nothing here opens a key for writing.

use std::ffi::c_void;
use std::ptr;

use syspilot_proto::win::{machine_text, wide};
use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::System::Registry::{
    HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_QWORD, RegGetValueW,
};

use super::text::clean_text;

/// A `REG_SZ` value, cleaned with [`clean_text`].
pub(crate) fn read_string(subkey: &str, value: &str) -> Option<String> {
    machine_text(subkey, value).map(|text| clean_text(&text))
}

/// A `REG_DWORD` value.
pub(crate) fn read_u32(subkey: &str, value: &str) -> Option<u32> {
    read_fixed::<4>(subkey, value, RRF_RT_REG_DWORD).map(u32::from_le_bytes)
}

/// A `REG_QWORD` value.
pub(crate) fn read_u64(subkey: &str, value: &str) -> Option<u64> {
    read_fixed::<8>(subkey, value, RRF_RT_REG_QWORD).map(u64::from_le_bytes)
}

/// Reads a value of exactly `N` bytes. The buffer is owned here and sized by
/// `N`, so no caller can name a size that differs from the memory written.
fn read_fixed<const N: usize>(subkey: &str, value: &str, flags: u32) -> Option<[u8; N]> {
    let (subkey, value) = (wide(subkey), wide(value));
    let mut data = [0u8; N];
    let mut bytes = N as u32;
    // SAFETY: both names are NUL-terminated and outlive the call; `data` is
    // valid for writes of the `bytes` = `N` bytes declared to the call.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            subkey.as_ptr(),
            value.as_ptr(),
            flags,
            ptr::null_mut(),
            data.as_mut_ptr().cast::<c_void>(),
            &mut bytes,
        )
    };
    (status == ERROR_SUCCESS && bytes as usize == N).then_some(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CURRENT_VERSION: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";

    #[test]
    fn string_value_that_exists_is_read_and_trimmed() {
        let build = read_string(CURRENT_VERSION, "CurrentBuildNumber").unwrap();
        assert!(
            build.parse::<u32>().is_ok(),
            "CurrentBuildNumber: expected digits | received: {build:?}"
        );
    }

    #[test]
    fn dword_value_that_exists_is_read() {
        let major = read_u32(CURRENT_VERSION, "CurrentMajorVersionNumber").unwrap();
        assert!(major >= 10, "CurrentMajorVersionNumber: expected >= 10 | received: {major}");
    }

    #[test]
    fn qword_value_that_exists_is_read() {
        // `InstallTime` is a REG_QWORD (a FILETIME) on every Windows 10/11.
        let install_time = read_u64(CURRENT_VERSION, "InstallTime").unwrap();
        assert!(
            install_time > 0,
            "InstallTime: expected a FILETIME > 0 | received: {install_time}"
        );
    }

    #[test]
    fn missing_key_or_value_is_none() {
        assert_eq!(read_string(r"SOFTWARE\SysPilot-Test\no-such-key", "x"), None);
        assert_eq!(read_string(CURRENT_VERSION, "NoSuchValue"), None);
        assert_eq!(read_u32(CURRENT_VERSION, "NoSuchValue"), None);
        assert_eq!(read_u64(CURRENT_VERSION, "NoSuchValue"), None);
    }

    #[test]
    fn value_of_another_type_is_none() {
        // `ProductName` is a string; asking for a number must not reinterpret it.
        assert_eq!(read_u32(CURRENT_VERSION, "ProductName"), None);
        assert_eq!(read_u64(CURRENT_VERSION, "ProductName"), None);
        assert_eq!(read_string(CURRENT_VERSION, "CurrentMajorVersionNumber"), None);
        // A DWORD is not a QWORD either: the size must match exactly.
        assert_eq!(read_u64(CURRENT_VERSION, "CurrentMajorVersionNumber"), None);
    }
}
