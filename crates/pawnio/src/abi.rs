//! The driver's device interface: path, IOCTL codes and buffer layouts.
//!
//! Everything here is plain data and pure functions so the encoding can be
//! tested without a driver.

use crate::error::Error;

/// Win32 path of the device (`\Device\PawnIO` through the object manager
/// root).
pub const DEVICE_PATH: &str = r"\\?\GLOBALROOT\Device\PawnIO";

/// Device type PawnIO registers (`k_device_type` in `pawnio_um.h`).
const DEVICE_TYPE: u32 = 0xA1B2;

/// `CTL_CODE(DEVICE_TYPE, function, METHOD_BUFFERED, FILE_ANY_ACCESS)`.
const fn control_code(function: u32) -> u32 {
    const METHOD_BUFFERED: u32 = 0;
    const FILE_ANY_ACCESS: u32 = 0;
    (DEVICE_TYPE << 16) | (FILE_ANY_ACCESS << 14) | (function << 2) | METHOD_BUFFERED
}

/// Loads a module into the handle. Input: the release `.bin` file.
pub const IOCTL_LOAD_BINARY: u32 = control_code(0x821);
/// Calls a module function. Input: name and cells, output: cells.
pub const IOCTL_EXECUTE_FN: u32 = control_code(0x841);
/// Returns the driver version. Output: exactly four bytes.
pub const IOCTL_VERSION: u32 = control_code(0x861);

/// Bytes the function name occupies at the start of an execute request.
pub const FUNCTION_NAME_BYTES: usize = 32;
/// Longest function name: the driver needs a terminating NUL in the 32 bytes.
pub const MAX_FUNCTION_NAME_LEN: usize = FUNCTION_NAME_BYTES - 1;
/// Every callable function starts with this prefix.
pub const FUNCTION_PREFIX: &str = "ioctl_";

/// Checks `name` the way the driver would, so a bad name fails with a
/// precise error before any IOCTL.
pub fn validate_function_name(name: &str) -> Result<(), Error> {
    let reject =
        |reason: &'static str| Error::InvalidFunctionName { name: name.to_owned(), reason };
    if !name.is_ascii() {
        return Err(reject("not ASCII"));
    }
    if name.len() > MAX_FUNCTION_NAME_LEN {
        return Err(reject("longer than 31 characters"));
    }
    if !name.starts_with(FUNCTION_PREFIX) {
        return Err(reject("does not start with `ioctl_`"));
    }
    if name.len() == FUNCTION_PREFIX.len() {
        return Err(reject("nothing follows the `ioctl_` prefix"));
    }
    if name.bytes().any(|byte| byte == 0) {
        return Err(reject("contains a NUL"));
    }
    Ok(())
}

/// Input cells an [`ExecuteInput`] keeps on the stack. The largest module
/// signature in use takes nine (32 + 9 x 8 = 104 bytes), so this leaves
/// room to spare.
pub const INLINE_CELLS: usize = 16;
/// Size of the stack buffer of an [`ExecuteInput`].
const INLINE_BYTES: usize = FUNCTION_NAME_BYTES + INLINE_CELLS * size_of::<u64>();

/// The encoded input of one `IOCTL_EXECUTE_FN`. It dereferences to the bytes
/// to send.
///
/// Up to [`INLINE_CELLS`] cells it lives on the stack, so a call allocates
/// nothing; more cells fall back to a heap buffer of the exact size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecuteInput(Storage);

#[derive(Debug, Clone, PartialEq, Eq)]
enum Storage {
    Inline { bytes: [u8; INLINE_BYTES], len: usize },
    Heap(Vec<u8>),
}

impl ExecuteInput {
    /// Whether the bytes sit in the stack buffer rather than on the heap.
    #[cfg(test)]
    #[must_use]
    const fn is_inline(&self) -> bool {
        matches!(self.0, Storage::Inline { .. })
    }
}

impl std::ops::Deref for ExecuteInput {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match &self.0 {
            Storage::Inline { bytes, len } => &bytes[..*len],
            Storage::Heap(bytes) => bytes,
        }
    }
}

/// Builds the input of `IOCTL_EXECUTE_FN`: the name, zero-padded to
/// [`FUNCTION_NAME_BYTES`], then each cell as a little-endian `u64`.
pub fn encode_execute_input(name: &str, cells: &[u64]) -> Result<ExecuteInput, Error> {
    validate_function_name(name)?;
    let len = FUNCTION_NAME_BYTES + std::mem::size_of_val(cells);
    if u32::try_from(len).is_err() {
        return Err(Error::BufferTooLarge { bytes: len });
    }
    // `target` is zeroed, so the name padding needs no write of its own.
    let fill = |target: &mut [u8]| {
        target[..name.len()].copy_from_slice(name.as_bytes());
        for (slot, cell) in
            target[FUNCTION_NAME_BYTES..].as_chunks_mut::<8>().0.iter_mut().zip(cells)
        {
            *slot = cell.to_le_bytes();
        }
    };
    if len <= INLINE_BYTES {
        let mut bytes = [0u8; INLINE_BYTES];
        fill(&mut bytes[..len]);
        Ok(ExecuteInput(Storage::Inline { bytes, len }))
    } else {
        let mut bytes = vec![0u8; len];
        fill(&mut bytes);
        Ok(ExecuteInput(Storage::Heap(bytes)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_codes_match_the_published_values() {
        assert_eq!(IOCTL_LOAD_BINARY, 0xA1B2_2084);
        assert_eq!(IOCTL_EXECUTE_FN, 0xA1B2_2104);
        assert_eq!(IOCTL_VERSION, 0xA1B2_2184);
    }

    #[test]
    fn input_is_name_padded_to_32_bytes_then_little_endian_cells() {
        let input = encode_execute_input("ioctl_read_msr", &[0x1A2, u64::MAX]).unwrap();
        assert_eq!(input.len(), 32 + 16);
        assert_eq!(&input[..14], b"ioctl_read_msr");
        assert!(input[14..32].iter().all(|b| *b == 0), "name padding must be zero");
        assert_eq!(&input[32..40], &[0xA2, 0x01, 0, 0, 0, 0, 0, 0]);
        assert_eq!(&input[40..48], &[0xFF; 8]);
    }

    #[test]
    fn input_without_cells_is_just_the_name_block() {
        let input = encode_execute_input("ioctl_find_bars", &[]).unwrap();
        assert_eq!(input.len(), FUNCTION_NAME_BYTES);
    }

    #[test]
    fn a_31_character_name_is_accepted_and_32_is_not() {
        let longest = format!("{FUNCTION_PREFIX}{}", "a".repeat(25));
        assert_eq!(longest.len(), 31);
        assert_eq!(validate_function_name(&longest), Ok(()));
        let too_long = format!("{longest}a");
        assert_eq!(
            validate_function_name(&too_long),
            Err(Error::InvalidFunctionName { name: too_long, reason: "longer than 31 characters" })
        );
    }

    #[test]
    fn bad_names_fail_with_the_reason_of_the_first_rule_they_break() {
        let table = [
            ("read_msr", "does not start with `ioctl_`"),
            ("IOCTL_read_msr", "does not start with `ioctl_`"),
            ("", "does not start with `ioctl_`"),
            ("xioctl_read", "does not start with `ioctl_`"),
            ("ioctl_", "nothing follows the `ioctl_` prefix"),
            ("ioctl_lê", "not ASCII"),
            ("ioctl_a\0b", "contains a NUL"),
        ];
        for (name, reason) in table {
            assert_eq!(
                validate_function_name(name),
                Err(Error::InvalidFunctionName { name: name.to_owned(), reason }),
                "(validate_function_name {name:?})"
            );
        }
    }

    #[test]
    fn the_largest_known_signature_is_encoded_without_a_heap_buffer() {
        let input = encode_execute_input("ioctl_read_msr", &[7; 9]).unwrap();
        assert!(input.is_inline(), "(encode 9 cells): expected a stack buffer | received: heap");
        assert_eq!(input.len(), 32 + 9 * 8);
    }

    #[test]
    fn the_inline_boundary_is_16_cells_and_both_sides_encode_the_same_bytes() {
        let at_limit: Vec<u64> = (1..=INLINE_CELLS as u64).collect();
        let over_limit: Vec<u64> = (1..=INLINE_CELLS as u64 + 1).collect();
        let inline = encode_execute_input("ioctl_x", &at_limit).unwrap();
        let heap = encode_execute_input("ioctl_x", &over_limit).unwrap();
        assert!(inline.is_inline(), "(16 cells): expected a stack buffer | received: heap");
        assert!(!heap.is_inline(), "(17 cells): expected a heap buffer | received: stack");
        assert_eq!(inline.len(), 32 + 16 * 8);
        assert_eq!(heap.len(), 32 + 17 * 8);
        // The heap path writes the same layout: name block, then cells in order.
        assert_eq!(&heap[..inline.len()], &inline[..], "(prefix of 17 cells vs 16 cells)");
        assert_eq!(&heap[32 + 16 * 8..], &17u64.to_le_bytes());
    }

    #[test]
    fn encoding_rejects_a_bad_name_before_building_a_buffer() {
        assert_eq!(
            encode_execute_input("not_ioctl", &[1]),
            Err(Error::InvalidFunctionName {
                name: "not_ioctl".into(),
                reason: "does not start with `ioctl_`"
            })
        );
    }
}
