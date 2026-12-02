//! Registry access through the Win32 registry API.

use std::ptr;

use syspilot_proto::win::wide;
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS,
};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, HKEY_USERS, KEY_QUERY_VALUE, KEY_SET_VALUE, KEY_WOW64_64KEY,
    REG_OPTION_NON_VOLATILE, RegCloseKey, RegCreateKeyExW, RegDeleteKeyExW, RegDeleteValueW,
    RegEnumValueW, RegOpenKeyExW, RegQueryInfoKeyW, RegQueryValueExW, RegSetValueExW,
};

use super::os_error;
use crate::os::{Hive, OsError, RegValue, Registry};

/// The Windows registry. Always uses the 64-bit view.
pub struct WinRegistry;

/// An open registry key, closed on drop.
pub struct RegistryKey(HKEY);

impl RegistryKey {
    /// The key handle, for a call that takes one. It stays owned by `self`
    /// and is closed when `self` is dropped.
    pub fn raw(&self) -> HKEY {
        self.0
    }
}

impl Drop for RegistryKey {
    fn drop(&mut self) {
        // SAFETY: `self.0` was returned by a successful open/create call and
        // is closed exactly once.
        unsafe { RegCloseKey(self.0) };
    }
}

/// The predefined root and the NUL-terminated subkey path for `key`.
fn locate(hive: &Hive, key: &str) -> (HKEY, Vec<u16>) {
    match hive {
        Hive::Machine => (HKEY_LOCAL_MACHINE, wide(key)),
        Hive::User(sid) => (HKEY_USERS, wide(&format!(r"{sid}\{key}"))),
    }
}

/// Opens an existing key of `hive` with `access` rights, always in the 64-bit
/// view. `Ok(None)` when it does not exist.
pub fn open_key(hive: &Hive, key: &str, access: u32) -> Result<Option<RegistryKey>, OsError> {
    let (root, path) = locate(hive, key);
    let mut handle: HKEY = ptr::null_mut();
    // SAFETY: `path` is NUL-terminated and outlives the call; `handle` is a
    // valid out-pointer; `root` is a predefined key.
    let status =
        unsafe { RegOpenKeyExW(root, path.as_ptr(), 0, access | KEY_WOW64_64KEY, &mut handle) };
    match status {
        0 => Ok(Some(RegistryKey(handle))),
        ERROR_FILE_NOT_FOUND => Ok(None),
        code => Err(os_error(format!(r"open {hive}\{key}"), code)),
    }
}

/// The bytes [`read_value_growing`] first reads into: nearly every value the
/// catalog names fits, so a read is one call.
const VALUE_START_BYTES: usize = 256;

/// The most bytes [`read_value_growing`] buffers: 1 MiB, far above any value a
/// catalog entry names. A larger value is an error, not a bigger allocation:
/// the service also reads values of a signed-in user's hive, which that user
/// can fill with as much as they like.
const VALUE_MAX_BYTES: usize = 1024 * 1024;

/// How many reads [`read_value_growing`] makes before it gives up on a value
/// that grew each time.
const VALUE_ATTEMPTS: usize = 8;

/// Why [`read_value_growing`] gave no value.
#[derive(Debug, PartialEq, Eq)]
enum ValueReadFailure {
    /// The call failed with this status.
    Status(u32),
    /// The value needs `needed` bytes, more than [`VALUE_MAX_BYTES`].
    TooLarge { needed: u32 },
    /// [`VALUE_ATTEMPTS`] reads each found the value larger than the buffer.
    KeptGrowing,
}

/// Reads a value of any size up to [`VALUE_MAX_BYTES`] by calling `read` with
/// a buffer, and with a larger one each time it answers `ERROR_MORE_DATA` (and
/// leaves the size it needs in the size). `read` takes the buffer, the type
/// and the size in bytes, as `RegQueryValueExW` does, and gives its status.
/// `Ok(None)` when the value is missing.
fn read_value_growing(
    mut read: impl FnMut(&mut [u8], &mut u32, &mut u32) -> u32,
) -> Result<Option<RegValue>, ValueReadFailure> {
    let mut data = vec![0u8; VALUE_START_BYTES];
    for _ in 0..VALUE_ATTEMPTS {
        let mut kind = 0u32;
        let mut size = data.len() as u32;
        match read(&mut data, &mut kind, &mut size) {
            0 => {
                data.truncate(size as usize);
                return Ok(Some(RegValue { kind, data }));
            }
            // The value grew between calls, or was larger than the first
            // guess: `size` now holds what is needed.
            ERROR_MORE_DATA => {
                if size as usize > VALUE_MAX_BYTES {
                    return Err(ValueReadFailure::TooLarge { needed: size });
                }
                let next = (size as usize).max(data.len() * 2).min(VALUE_MAX_BYTES);
                // A call that reports a stale size must not hold the loop at
                // the same buffer.
                if next <= data.len() {
                    return Err(ValueReadFailure::KeptGrowing);
                }
                data = vec![0u8; next];
            }
            ERROR_FILE_NOT_FOUND => return Ok(None),
            code => return Err(ValueReadFailure::Status(code)),
        }
    }
    Err(ValueReadFailure::KeptGrowing)
}

impl Registry for WinRegistry {
    fn read(&self, hive: &Hive, key: &str, name: &str) -> Result<Option<RegValue>, OsError> {
        let Some(handle) = open_key(hive, key, KEY_QUERY_VALUE)? else { return Ok(None) };
        let name_w = wide(name);
        let context = || format!(r"read {hive}\{key}\{name}");
        read_value_growing(|data, kind, size| {
            // SAFETY: `name_w` is NUL-terminated; `data` is valid for writes
            // of `*size` bytes (its length); `kind` and `size` are valid
            // out-pointers.
            unsafe {
                RegQueryValueExW(
                    handle.0,
                    name_w.as_ptr(),
                    ptr::null(),
                    kind,
                    data.as_mut_ptr(),
                    size,
                )
            }
        })
        .map_err(|failure| match failure {
            ValueReadFailure::Status(code) => os_error(context(), code),
            ValueReadFailure::TooLarge { needed } => OsError::stated(format!(
                "{}: expected a value of at most {VALUE_MAX_BYTES} bytes | received: {needed} bytes",
                context()
            )),
            ValueReadFailure::KeptGrowing => OsError::stated(format!(
                "{}: expected a value that holds still | received: one that grew on each of {VALUE_ATTEMPTS} reads",
                context()
            )),
        })
    }

    fn write(&self, hive: &Hive, key: &str, name: &str, value: &RegValue) -> Result<(), OsError> {
        let context = || format!(r"write {hive}\{key}\{name}");
        let (root, path) = locate(hive, key);
        let mut handle: HKEY = ptr::null_mut();
        // SAFETY: `path` is NUL-terminated and outlives the call; `handle`
        // is a valid out-pointer; unused pointer arguments are null.
        let status = unsafe {
            RegCreateKeyExW(
                root,
                path.as_ptr(),
                0,
                ptr::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE | KEY_WOW64_64KEY,
                ptr::null(),
                &mut handle,
                ptr::null_mut(),
            )
        };
        if status != 0 {
            return Err(os_error(context(), status));
        }
        let handle = RegistryKey(handle);
        let name_w = wide(name);
        // SAFETY: `name_w` is NUL-terminated; `value.data` is valid for
        // reads of its length, which is passed alongside.
        let status = unsafe {
            RegSetValueExW(
                handle.0,
                name_w.as_ptr(),
                0,
                value.kind,
                value.data.as_ptr(),
                value.data.len() as u32,
            )
        };
        if status == 0 { Ok(()) } else { Err(os_error(context(), status)) }
    }

    fn delete_value(&self, hive: &Hive, key: &str, name: &str) -> Result<(), OsError> {
        let Some(handle) = open_key(hive, key, KEY_SET_VALUE)? else { return Ok(()) };
        let name_w = wide(name);
        // SAFETY: `name_w` is NUL-terminated; `handle` is an open key.
        match unsafe { RegDeleteValueW(handle.0, name_w.as_ptr()) } {
            0 | ERROR_FILE_NOT_FOUND => Ok(()),
            code => Err(os_error(format!(r"delete {hive}\{key}\{name}"), code)),
        }
    }

    fn key_exists(&self, hive: &Hive, key: &str) -> Result<bool, OsError> {
        match open_key(hive, key, KEY_QUERY_VALUE) {
            Ok(found) => Ok(found.is_some()),
            // Being refused proves the key is there.
            Err(error) if error.code == ERROR_ACCESS_DENIED => Ok(true),
            Err(error) => Err(error),
        }
    }

    fn delete_key_if_empty(&self, hive: &Hive, key: &str) -> Result<bool, OsError> {
        // Never remove a key directly under the hive root: those belong to
        // Windows, whatever a snapshot says.
        if !key.contains('\\') {
            return Ok(false);
        }
        let Some(handle) = open_key(hive, key, KEY_QUERY_VALUE)? else { return Ok(false) };
        let mut subkeys = 0u32;
        let mut values = 0u32;
        // SAFETY: `handle` is an open key; the two counters are valid
        // out-pointers and every other output is null (not requested).
        let status = unsafe {
            RegQueryInfoKeyW(
                handle.0,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null(),
                &mut subkeys,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut values,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        if status != 0 {
            return Err(os_error(format!(r"inspect {hive}\{key}"), status));
        }
        if subkeys != 0 || values != 0 {
            return Ok(false);
        }
        drop(handle);
        let (root, path) = locate(hive, key);
        // SAFETY: `path` is NUL-terminated and outlives the call.
        match unsafe { RegDeleteKeyExW(root, path.as_ptr(), KEY_WOW64_64KEY, 0) } {
            0 => Ok(true),
            ERROR_FILE_NOT_FOUND => Ok(false),
            code => Err(os_error(format!(r"delete key {hive}\{key}"), code)),
        }
    }
}

/// The names of the values of `key`. Empty when the key does not exist.
pub(super) fn value_names(hive: &Hive, key: &str) -> Result<Vec<String>, OsError> {
    let Some(handle) = open_key(hive, key, KEY_QUERY_VALUE)? else { return Ok(Vec::new()) };
    let mut found = Vec::new();
    // A value name has at most 16,383 characters, the registry's limit.
    let mut buffer = vec![0u16; 16_384];
    for index in 0.. {
        let mut length = buffer.len() as u32;
        // SAFETY: `handle` is an open key; `buffer` is valid for writes of
        // `length` units; the type and data outputs are null (not requested).
        let status = unsafe {
            RegEnumValueW(
                handle.0,
                index,
                buffer.as_mut_ptr(),
                &mut length,
                ptr::null(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        match status {
            0 => found.push(String::from_utf16_lossy(&buffer[..length as usize])),
            ERROR_NO_MORE_ITEMS => break,
            code => return Err(os_error(format!(r"list the values of {hive}\{key}"), code)),
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A value whose length is `lengths[n]` on the nth call (the last one
    /// repeats), as `RegQueryValueExW` answers: the data when the buffer
    /// holds it, `ERROR_MORE_DATA` and the size otherwise.
    struct GrowingValue {
        lengths: Vec<usize>,
        calls: usize,
    }

    impl GrowingValue {
        fn of_lengths(lengths: &[usize]) -> Self {
            Self { lengths: lengths.to_vec(), calls: 0 }
        }

        /// The shape `read_value_growing` takes.
        fn read(&mut self, data: &mut [u8], kind: &mut u32, size: &mut u32) -> u32 {
            let length = self.lengths[self.calls.min(self.lengths.len() - 1)];
            self.calls += 1;
            *size = length as u32;
            if data.len() < length {
                return ERROR_MORE_DATA;
            }
            data[..length].fill(7);
            *kind = 3;
            0
        }
    }

    #[test]
    fn a_value_that_always_wants_more_fails_after_a_few_reads() {
        // 2.5 times larger on each call: more than the doubling of the
        // buffer, so no read fits, and within the cap for all eight.
        let lengths: Vec<usize> =
            std::iter::successors(Some(256usize), |length| Some(length * 5 / 2))
                .skip(1)
                .take(VALUE_ATTEMPTS + 1)
                .collect();
        let mut value = GrowingValue::of_lengths(&lengths);
        let read = read_value_growing(|data, kind, size| value.read(data, kind, size));
        assert_eq!(
            read,
            Err(ValueReadFailure::KeptGrowing),
            "(value larger on every read): expected KeptGrowing | received: {read:?}"
        );
        assert_eq!(
            value.calls, VALUE_ATTEMPTS,
            "(reads): expected {VALUE_ATTEMPTS} | received: {}",
            value.calls
        );
    }

    #[test]
    fn a_buffer_at_the_cap_that_still_wants_more_ends_the_read() {
        // The value is rewritten smaller than the cap but each read still
        // says more data: once the buffer is at the cap, a larger one is not
        // allowed, and the read ends without allocating it again.
        let mut calls = 0;
        let read = read_value_growing(|_, _, size| {
            calls += 1;
            *size = VALUE_MAX_BYTES as u32;
            ERROR_MORE_DATA
        });
        assert_eq!(
            read,
            Err(ValueReadFailure::KeptGrowing),
            "(value that wants more than the cap holds): expected KeptGrowing | received: {read:?}"
        );
        assert_eq!(
            calls, 2,
            "(reads): expected one to reach the cap and one at it | received: {calls}"
        );
    }

    #[test]
    fn a_value_over_the_cap_is_refused_without_buffering_it() {
        let mut value = GrowingValue::of_lengths(&[VALUE_MAX_BYTES + 1]);
        let read = read_value_growing(|data, kind, size| value.read(data, kind, size));
        assert_eq!(
            read,
            Err(ValueReadFailure::TooLarge { needed: VALUE_MAX_BYTES as u32 + 1 }),
            "(value one byte over {VALUE_MAX_BYTES}): expected TooLarge | received: {read:?}"
        );
        assert_eq!(value.calls, 1, "(reads): expected the first answer to settle it");
    }

    #[test]
    fn a_value_of_exactly_the_cap_is_read() {
        let mut value = GrowingValue::of_lengths(&[VALUE_MAX_BYTES]);
        let read = read_value_growing(|data, kind, size| value.read(data, kind, size));
        let length = read.as_ref().ok().and_then(Option::as_ref).map(|value| value.data.len());
        assert_eq!(
            length,
            Some(VALUE_MAX_BYTES),
            "(value of {VALUE_MAX_BYTES} bytes): expected it whole | received: {read:?}"
        );
    }

    #[test]
    fn a_value_that_grew_once_is_read_whole_in_a_second_call() {
        let mut value = GrowingValue::of_lengths(&[5000, 5000]);
        let read = read_value_growing(|data, kind, size| value.read(data, kind, size));
        assert_eq!(
            read,
            Ok(Some(RegValue { kind: 3, data: vec![7; 5000] })),
            "(value of 5000 bytes): expected it whole | received: {read:?}"
        );
        assert_eq!(value.calls, 2, "(reads): expected one that wanted more and one that fit");
    }

    #[test]
    fn a_value_that_fits_the_first_buffer_is_read_in_one_call() {
        let mut value = GrowingValue::of_lengths(&[10]);
        let read = read_value_growing(|data, kind, size| value.read(data, kind, size));
        assert_eq!(read, Ok(Some(RegValue { kind: 3, data: vec![7; 10] })), "(small value)");
        assert_eq!(value.calls, 1, "(reads): expected one");
    }

    #[test]
    fn a_missing_value_is_none_and_another_status_is_kept() {
        let missing = read_value_growing(|_, _, _| ERROR_FILE_NOT_FOUND);
        assert_eq!(missing, Ok(None), "(missing value): expected Ok(None)");
        let refused = read_value_growing(|_, _, _| ERROR_ACCESS_DENIED);
        assert_eq!(
            refused,
            Err(ValueReadFailure::Status(ERROR_ACCESS_DENIED)),
            "(refused read): expected the status kept"
        );
    }

    #[test]
    fn the_values_of_a_key_windows_ships_are_listed_by_name() {
        let key = r"SYSTEM\CurrentControlSet\Control\Keyboard Layouts";
        let values = value_names(&Hive::Machine, &format!(r"{key}\00000409")).unwrap();
        assert!(
            values.iter().any(|name| name == "Layout Text"),
            "(US layout): expected a Layout Text value | received: {values:?}"
        );
    }

    #[test]
    fn a_key_windows_ships_opens_with_a_handle_of_its_own() {
        let key = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
        let opened = open_key(&Hive::Machine, key, KEY_QUERY_VALUE)
            .unwrap_or_else(|error| panic!("(open {key}): expected success | received: {error}"))
            .unwrap_or_else(|| panic!("(open {key}): expected the key | received: none"));
        assert!(!opened.raw().is_null(), "(handle of {key}): expected a non-null handle");
    }

    #[test]
    fn opening_a_missing_key_is_none_not_an_error() {
        let missing = r"SOFTWARE\SysPilot-Test\Never\Created";
        let opened = open_key(&Hive::Machine, missing, KEY_QUERY_VALUE);
        assert!(
            matches!(opened, Ok(None)),
            "(open of a missing key): expected Ok(None) | received: {:?}",
            opened.map(|key| key.map(|_| "a key"))
        );
    }

    #[test]
    fn a_missing_key_has_no_names() {
        let missing = r"SOFTWARE\SysPilot-Test\Never\Created";
        assert_eq!(
            value_names(&Hive::Machine, missing).unwrap(),
            Vec::<String>::new(),
            "(missing key): expected no names, not an error"
        );
    }
}
