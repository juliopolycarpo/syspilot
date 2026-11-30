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

impl Registry for WinRegistry {
    fn read(&self, hive: &Hive, key: &str, name: &str) -> Result<Option<RegValue>, OsError> {
        let Some(handle) = open_key(hive, key, KEY_QUERY_VALUE)? else { return Ok(None) };
        let name_w = wide(name);
        let mut data = vec![0u8; 256];
        loop {
            let mut kind = 0u32;
            let mut size = data.len() as u32;
            // SAFETY: `name_w` is NUL-terminated; `data` is valid for writes
            // of `size` bytes; `kind` and `size` are valid out-pointers.
            let status = unsafe {
                RegQueryValueExW(
                    handle.0,
                    name_w.as_ptr(),
                    ptr::null(),
                    &mut kind,
                    data.as_mut_ptr(),
                    &mut size,
                )
            };
            match status {
                0 => {
                    data.truncate(size as usize);
                    return Ok(Some(RegValue { kind, data }));
                }
                // The value grew between calls, or was larger than the
                // first guess: `size` now holds what is needed.
                ERROR_MORE_DATA => data.resize(size.max(data.len() as u32 * 2) as usize, 0),
                ERROR_FILE_NOT_FOUND => return Ok(None),
                code => return Err(os_error(format!(r"read {hive}\{key}\{name}"), code)),
            }
        }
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
