//! The machine's registry, for the package test. Keys are relative to
//! `HKEY_LOCAL_MACHINE`; text is read with `syspilot_proto::win`.

use std::mem::size_of;

use syspilot_proto::win::{machine_subkeys, machine_text, wide};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_READ, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ,
    RRF_RT_REG_DWORD, RegCreateKeyExW, RegDeleteTreeW, RegGetValueW, RegOpenKeyExW, RegSetValueExW,
};
use windows::core::{HSTRING, Owned, PCWSTR};

/// Whether the key is there.
pub fn key_exists(key: &str) -> bool {
    let mut handle = HKEY::default();
    // SAFETY: the name outlives the call; `handle` is a valid out-pointer.
    let code = unsafe {
        RegOpenKeyExW(HKEY_LOCAL_MACHINE, &HSTRING::from(key), None, KEY_READ, &mut handle)
    };
    if code != ERROR_SUCCESS {
        return false;
    }
    // SAFETY: the key was just opened and nothing else owns it.
    drop(unsafe { Owned::new(handle) });
    true
}

/// A `REG_DWORD` value, or `None` when there is none.
pub fn dword(key: &str, name: &str) -> Option<u32> {
    let mut value = 0u32;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: the names outlive the call; `value` is writable for `size`
    // bytes, all a value of this type has.
    let code = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            &HSTRING::from(key),
            &HSTRING::from(name),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut value).cast()),
            Some(&mut size),
        )
    };
    (code == ERROR_SUCCESS).then_some(value)
}

/// Creates the key when it isn't there and sets a text value in it.
pub fn set_text(key: &str, name: &str, value: &str) -> Result<(), String> {
    let mut handle = HKEY::default();
    // SAFETY: the name outlives the call; `handle` is a valid out-pointer.
    let code = unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            &HSTRING::from(key),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut handle,
            None,
        )
    };
    code.ok().map_err(|error| format!("(registry): cannot create HKLM\\{key}: {error}"))?;
    // SAFETY: the key was just opened and nothing else owns it.
    let handle = unsafe { Owned::new(handle) };
    let bytes: Vec<u8> = wide(value).into_iter().flat_map(u16::to_le_bytes).collect();
    // SAFETY: `handle` is open to set values; the data ends in a NUL.
    let code = unsafe { RegSetValueExW(*handle, &HSTRING::from(name), None, REG_SZ, Some(&bytes)) };
    code.ok().map_err(|error| format!("(registry): cannot set {name} in HKLM\\{key}: {error}"))
}

/// Deletes the key and everything under it. One that isn't there is fine.
pub fn delete_tree(key: &str) -> Result<(), String> {
    // SAFETY: the name outlives the call.
    let code = unsafe { RegDeleteTreeW(HKEY_LOCAL_MACHINE, &HSTRING::from(key)) };
    if code == ERROR_FILE_NOT_FOUND {
        return Ok(());
    }
    code.ok().map_err(|error| format!("(registry): cannot delete HKLM\\{key}: {error}"))
}

/// An entry in Installed apps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledEntry {
    /// `DisplayVersion`, empty when it has none.
    pub version: String,
    /// `InstallLocation`, empty when it has none.
    pub location: String,
}

/// The entries in Installed apps whose name is `name`.
pub fn installed_entries(name: &str) -> Vec<InstalledEntry> {
    [
        r"Software\Microsoft\Windows\CurrentVersion\Uninstall",
        r"Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall",
    ]
    .into_iter()
    .flat_map(|root| machine_subkeys(root).into_iter().map(move |entry| format!(r"{root}\{entry}")))
    .filter(|key| machine_text(key, "DisplayName").as_deref() == Some(name))
    .map(|key| InstalledEntry {
        version: machine_text(&key, "DisplayVersion").unwrap_or_default(),
        location: machine_text(&key, "InstallLocation").unwrap_or_default(),
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch key, deleted when the test ends.
    struct ScratchKey(String);

    impl Drop for ScratchKey {
        fn drop(&mut self) {
            let _ = delete_tree(&self.0);
        }
    }

    #[test]
    fn a_key_is_created_read_and_deleted_with_what_is_under_it() {
        let key = ScratchKey(format!(r"Software\SysPilot-Test\xtask-{}", std::process::id()));
        assert!(!key_exists(&key.0));
        let below = format!(r"{}\below", key.0);
        set_text(&below, "Name", "a value")
            .expect("(test environment): expected an elevated terminal, which writes HKLM");
        assert!(key_exists(&key.0));
        assert_eq!(machine_text(&below, "Name").as_deref(), Some("a value"));
        assert_eq!(dword(&below, "Name"), None, "a text is no number");
        delete_tree(&key.0).unwrap();
        assert!(!key_exists(&key.0));
        assert_eq!(delete_tree(&key.0), Ok(()), "a key that is gone");
    }

    #[test]
    fn numbers_and_entries_of_this_windows() {
        let version = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
        assert_eq!(dword(version, "CurrentMajorVersionNumber"), Some(10));
        assert_eq!(dword(version, "NoSuchValue"), None);
        assert_eq!(installed_entries("SysPilot-Test.no-such-app"), []);
    }
}
