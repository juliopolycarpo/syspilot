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
    string_in_block(&data, name)
}

/// The string `name` from the US English block of the version block `data`,
/// as `GetFileVersionInfoW` fills it.
fn string_in_block(data: &[u8], name: &str) -> Option<String> {
    let query = wide(&format!(r"\StringFileInfo\040904B0\{name}"));
    let mut value: *mut core::ffi::c_void = std::ptr::null_mut();
    let mut length = 0_u32;
    // SAFETY: `data` is a version block; the out-pointers are valid.
    let found =
        unsafe { VerQueryValueW(data.as_ptr().cast(), query.as_ptr(), &mut value, &mut length) };
    if found == 0 || value.is_null() {
        return None;
    }
    // `VerQueryValueW` is told no size: it walks the lengths recorded inside
    // the block, so a block cut short can put the value's end past `data`.
    // That must give `None`, not a read past the end.
    let bytes = &data[value_range(data.as_ptr().addr(), data.len(), value.addr(), length)?];
    // Read as bytes, not as a `[u16]` slice at `value`: the vector's start
    // is only guaranteed one byte of alignment.
    let (pairs, _) = bytes.as_chunks::<2>();
    let units: Vec<u16> = pairs.iter().map(|pair| u16::from_le_bytes(*pair)).collect();
    Some(String::from_utf16_lossy(&units).trim_end_matches('\0').to_owned())
}

/// Where in a block of `block_len` bytes at address `block_start` the value
/// of `units` UTF-16 units at address `value` lies, as byte offsets; `None`
/// when any part of it is outside the block, or its size overflows.
fn value_range(
    block_start: usize,
    block_len: usize,
    value: usize,
    units: u32,
) -> Option<std::ops::Range<usize>> {
    let start = value.checked_sub(block_start)?;
    let end = start.checked_add((units as usize).checked_mul(2)?)?;
    (end <= block_len).then_some(start..end)
}

/// The string `id` of the string table in `language` (a `LANGID`, such as
/// `0x0416` for Portuguese (Brazil)) of the file at `path`, or `None` if the
/// file has no such table or no such string. The language is matched exactly,
/// with none of the fallbacks Windows uses when it loads a string.
pub fn resource_string(path: &str, id: u16, language: u16) -> Option<String> {
    use windows_sys::Win32::Foundation::FreeLibrary;
    use windows_sys::Win32::System::LibraryLoader::{
        FindResourceExW, LOAD_LIBRARY_AS_DATAFILE, LOAD_LIBRARY_AS_IMAGE_RESOURCE, LoadLibraryExW,
        LoadResource, LockResource, SizeofResource,
    };
    /// `RT_STRING`, the resource type of a string table block.
    const RT_STRING: u16 = 6;

    let file = wide(path);
    // SAFETY: a NUL-terminated path; the file is mapped as data, never run.
    let module = unsafe {
        LoadLibraryExW(
            file.as_ptr(),
            std::ptr::null_mut(),
            LOAD_LIBRARY_AS_DATAFILE | LOAD_LIBRARY_AS_IMAGE_RESOURCE,
        )
    };
    if module.is_null() {
        return None;
    }
    // A string table is stored in blocks of 16: string `id` is entry
    // `id % 16` of block `id / 16 + 1`, named by that number.
    let block_name = usize::from(id / 16 + 1) as *const u16;
    let kind = usize::from(RT_STRING) as *const u16;
    // SAFETY: `module` is loaded; the type and name are integer resources.
    let found = unsafe { FindResourceExW(module, kind, block_name, language) };
    let block = if found.is_null() {
        None
    } else {
        // SAFETY: `found` came from `module`, which is still loaded.
        let size = unsafe { SizeofResource(module, found) } as usize;
        // SAFETY: as above.
        let loaded = unsafe { LoadResource(module, found) };
        // SAFETY: `loaded` is a resource of `module`, or null, which gives null.
        let start = unsafe { LockResource(loaded) };
        // SAFETY: the resource is `size` bytes at `start` while `module` is
        // loaded, and it is copied out before the module is freed.
        (!start.is_null())
            .then(|| unsafe { std::slice::from_raw_parts(start.cast::<u8>(), size) }.to_vec())
    };
    // SAFETY: `module` was loaded above and nothing of it is used after this.
    unsafe { FreeLibrary(module) };
    string_in_table(&block?, usize::from(id % 16))
}

/// Entry `index` of a string table block: 16 strings, each a UTF-16 length
/// followed by that many units, with no terminator. An empty entry is `None`.
fn string_in_table(block: &[u8], index: usize) -> Option<String> {
    let (units, _) = block.as_chunks::<2>();
    let units: Vec<u16> = units.iter().map(|pair| u16::from_le_bytes(*pair)).collect();
    let mut at = 0;
    for _ in 0..index {
        at += 1 + usize::from(*units.get(at)?);
    }
    let length = usize::from(*units.get(at)?);
    let text = units.get(at + 1..at + 1 + length)?;
    (length > 0).then(|| String::from_utf16_lossy(text))
}

/// Panics unless the executable at `path` carries the version resource that
/// `embed` writes for `description`, `binary` and `version`.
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
    fn a_string_table_entry_is_found_by_its_place_in_the_block() {
        // Entries 0 and 2 are empty, 1 is "ab", 3 is "caf\u{e9}"; the rest of
        // the 16 are left out, as a block cut short.
        let units: [u16; 8] = [0, 2, u16::from(b'a'), u16::from(b'b'), 0, 4, 0x63, 0x61];
        let mut block: Vec<u8> = units.iter().flat_map(|unit| unit.to_le_bytes()).collect();
        block.extend([0x66, 0, 0xe9, 0]);
        for (index, expected) in
            [(0, None), (1, Some("ab")), (2, None), (3, Some("caf\u{e9}")), (4, None), (15, None)]
        {
            let received = string_in_table(&block, index);
            assert_eq!(
                received.as_deref(),
                expected,
                "(string table entry {index}): expected {expected:?} | received: {received:?}"
            );
        }
    }

    #[test]
    fn a_string_table_of_a_missing_file_is_none() {
        let path = r"C:\syspilot-test-no-such-folder\missing.exe";
        let received = resource_string(path, 101, 0x0409);
        assert_eq!(received, None, "(missing file {path}): expected None | received: {received:?}");
    }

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

    /// One node of a version block: header, key, value and children, each
    /// part on a 4-byte boundary counted from the node's start, as the
    /// system lays them out.
    fn node(
        key: &str,
        value: &[u8],
        value_length: u16,
        is_text: bool,
        children: &[Vec<u8>],
    ) -> Vec<u8> {
        fn pad(bytes: &mut Vec<u8>) {
            while !bytes.len().is_multiple_of(4) {
                bytes.push(0);
            }
        }
        let mut bytes = vec![0, 0];
        bytes.extend(value_length.to_le_bytes());
        bytes.extend(u16::from(is_text).to_le_bytes());
        bytes.extend(wide(key).iter().flat_map(|unit| unit.to_le_bytes()));
        pad(&mut bytes);
        bytes.extend(value);
        for child in children {
            pad(&mut bytes);
            bytes.extend(child);
        }
        let length = u16::try_from(bytes.len()).expect("a test block is far below 64 KiB");
        bytes[..2].copy_from_slice(&length.to_le_bytes());
        bytes
    }

    /// A version block with `strings` in the US English table.
    fn block_with(strings: &[(&str, &str)]) -> Vec<u8> {
        let entries: Vec<Vec<u8>> = strings
            .iter()
            .map(|(name, text)| {
                let units = wide(text);
                let value: Vec<u8> = units.iter().flat_map(|unit| unit.to_le_bytes()).collect();
                node(name, &value, units.len() as u16, true, &[])
            })
            .collect();
        let table = node("040904B0", &[], 0, true, &entries);
        let info = node("StringFileInfo", &[], 0, true, &[table]);
        // `VS_FIXEDFILEINFO`: the signature, then zeros up to its 52 bytes.
        let mut fixed = 0xFEEF_04BD_u32.to_le_bytes().to_vec();
        fixed.resize(52, 0);
        node("VS_VERSION_INFO", &fixed, 52, false, &[info])
    }

    #[test]
    fn a_string_in_the_block_is_read_without_its_terminator() {
        let block =
            block_with(&[("FileDescription", "SysPilot test"), ("ProductName", "caf\u{e9}")]);
        for (name, expected) in [("FileDescription", "SysPilot test"), ("ProductName", "caf\u{e9}")]
        {
            let received = string_in_block(&block, name);
            assert_eq!(
                received.as_deref(),
                Some(expected),
                "(string {name} of a built block): expected {expected:?} | received: {received:?}"
            );
        }
    }

    #[test]
    fn a_string_the_block_lacks_is_none() {
        let block = block_with(&[("FileDescription", "SysPilot test")]);
        let received = string_in_block(&block, "ProductName");
        assert_eq!(
            received, None,
            "(string ProductName missing from the block): expected None | received: {received:?}"
        );
    }

    /// A block cut short: the lengths recorded inside it still say it is whole.
    /// `VerQueryValueW` is told no buffer size and walks by those lengths, so it
    /// finds the string and reports a length that runs past the end of what was
    /// read. The reader used to build a slice of that length.
    #[test]
    fn a_string_that_runs_past_a_cut_short_block_is_none() {
        let block = block_with(&[("FileDescription", "SysPilot test")]);
        let whole = string_in_block(&block, "FileDescription");
        assert_eq!(
            whole.as_deref(),
            Some("SysPilot test"),
            "(whole block): expected the string | received: {whole:?}"
        );
        // Cut in the middle of the string's value: its first unit stays.
        let value = wide("SysPilot test");
        let value_bytes: Vec<u8> = value.iter().flat_map(|unit| unit.to_le_bytes()).collect();
        let value_at = block
            .windows(value_bytes.len())
            .position(|window| window == value_bytes)
            .expect("(built block): expected the value in it");
        let cut = &block[..value_at + 2];
        let received = string_in_block(cut, "FileDescription");
        assert_eq!(
            received,
            None,
            "(string of {} units in a block cut to {} of {} bytes): expected None | received: {received:?}",
            value.len(),
            cut.len(),
            block.len()
        );
    }

    #[test]
    fn a_block_that_is_not_a_version_block_has_no_strings() {
        let received = string_in_block(&[0; 64], "FileDescription");
        assert_eq!(received, None, "(zeroed block): expected None | received: {received:?}");
    }

    #[test]
    fn a_value_is_accepted_only_inside_the_block() {
        // (block start, block length, value address, UTF-16 units, expected)
        let cases = [
            (1000, 100, 1000, 10, Some(0..20)),
            (1000, 100, 1040, 5, Some(40..50)),
            // Ends exactly at the end of the block.
            (1000, 100, 1080, 10, Some(80..100)),
            // One unit past the end.
            (1000, 100, 1080, 11, None),
            // Starts at the end: only an empty value fits.
            (1000, 100, 1100, 0, Some(100..100)),
            (1000, 100, 1100, 1, None),
            // Before the block, and one byte before it.
            (1000, 100, 400, 2, None),
            (1000, 100, 999, 1, None),
            // The length overflows: 2 * u32::MAX bytes from the last address.
            (0, usize::MAX, usize::MAX - 1, u32::MAX, None),
        ];
        for (start, length, value, units, expected) in cases {
            let received = value_range(start, length, value, units);
            assert_eq!(
                received, expected,
                "(value at {value} of {units} units in a block at {start}, {length} bytes): expected {expected:?} | received: {received:?}"
            );
        }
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
