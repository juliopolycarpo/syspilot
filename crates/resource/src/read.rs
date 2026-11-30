//! Reading the version resource back, for the test of each executable.

use std::os::windows::ffi::OsStrExt;

use windows_sys::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
};

fn wide(text: &str) -> Vec<u16> {
    std::ffi::OsStr::new(text).encode_wide().chain(Some(0)).collect()
}

/// The string `name` (`FileDescription`, say) from the US English block of
/// the version resource of the file at `path`, or `None` if the file has no
/// version resource or no such string.
pub fn version_string(path: &str, name: &str) -> Option<String> {
    let file = wide(path);
    // SAFETY: a NUL-terminated path; the handle argument is unused.
    let size = unsafe { GetFileVersionInfoSizeW(file.as_ptr(), std::ptr::null_mut()) };
    if size == 0 {
        return None;
    }
    let mut data = vec![0_u8; size as usize];
    // SAFETY: `data` holds the `size` bytes asked for.
    let read = unsafe { GetFileVersionInfoW(file.as_ptr(), 0, size, data.as_mut_ptr().cast()) };
    if read == 0 {
        return None;
    }
    let query = wide(&format!(r"\StringFileInfo\040904B0\{name}"));
    let mut value: *mut core::ffi::c_void = std::ptr::null_mut();
    let mut length = 0_u32;
    // SAFETY: `data` is the block just read; the out-pointers are valid.
    let found =
        unsafe { VerQueryValueW(data.as_ptr().cast(), query.as_ptr(), &mut value, &mut length) };
    if found == 0 || value.is_null() {
        return None;
    }
    // SAFETY: the value is `length` UTF-16 units, NUL included, inside `data`.
    let units = unsafe { std::slice::from_raw_parts(value.cast::<u16>(), length as usize) };
    Some(String::from_utf16_lossy(units).trim_end_matches('\0').to_owned())
}

/// Panics unless the executable at `path` carries the version resource that
/// [`embed`](crate::embed()) writes for `description`, `binary` and `version`.
pub fn assert_version_resource(path: &str, description: &str, binary: &str, version: &str) {
    let original_filename = format!("{binary}.exe");
    for (name, expected) in [
        ("FileDescription", description),
        ("ProductName", "SysPilot"),
        ("FileVersion", version),
        ("ProductVersion", version),
        ("InternalName", binary),
        ("OriginalFilename", original_filename.as_str()),
    ] {
        let received = version_string(path, name);
        assert_eq!(
            received.as_deref(),
            Some(expected),
            "({binary} {name}): expected {expected:?} | received: {received:?}"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // What the reader returns for a file that has a resource is tested by
    // each executable's `tests/version_resource.rs`, on the file cargo built:
    // a Windows file's language block depends on the machine's language.

    #[test]
    fn a_file_that_is_missing_is_none() {
        let path = r"C:\syspilot-test-no-such-folder\missing.exe";
        let received = version_string(path, "FileDescription");
        assert_eq!(received, None, "(missing file {path}): expected None | received: {received:?}");
    }

    #[test]
    fn a_file_that_is_not_an_image_is_none() {
        // The manifest is a text file: it has no version resource.
        let path = concat!(env!("CARGO_MANIFEST_DIR"), r"\Cargo.toml");
        let received = version_string(path, "FileDescription");
        assert_eq!(received, None, "(text file {path}): expected None | received: {received:?}");
    }

    #[test]
    #[should_panic(expected = "(syspilot-test FileDescription): expected \"x\" | received: None")]
    fn the_assertion_names_the_value_that_differs() {
        assert_version_resource(
            r"C:\syspilot-test-no-such-folder\missing.exe",
            "x",
            "syspilot-test",
            "1.0.0",
        );
    }
}
