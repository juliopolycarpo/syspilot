//! Detecting an installed PawnIO without opening the device.

use std::ptr;

use windows_sys::Win32::Foundation::{ERROR_MORE_DATA, ERROR_SUCCESS};
use windows_sys::Win32::System::Registry::{
    HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6464KEY, RegGetValueW,
};

use crate::device::wide;

/// Where users get the driver.
pub const INSTALL_URL: &str = "https://pawnio.eu";

/// The uninstall key the PawnIO installer writes.
const UNINSTALL_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\PawnIO";

/// The units [`installed_version`] first reads into: 128 bytes hold a dotted
/// version, so a read is one call.
const START_UNITS: usize = 64;

/// The most units [`installed_version`] buffers: 8 KiB, far above any version.
/// A longer value reads as missing.
const MAX_UNITS: usize = 4096;

/// How many reads [`read_growing`] makes before it gives up on a value that
/// grew each time.
const ATTEMPTS: usize = 8;

/// The version the installer recorded, e.g. `2.2.0.0`, or `None` when the
/// uninstall entry is missing.
///
/// This works without elevation and without the device. It tells what was
/// installed, not what is running; [`crate::PawnIo::driver_version`] is
/// authoritative.
pub fn installed_version() -> Option<String> {
    let key = wide(UNINSTALL_KEY);
    let value = wide("DisplayVersion");
    let flags = RRF_RT_REG_SZ | RRF_SUBKEY_WOW6464KEY;
    let units = read_growing(|buffer, bytes| {
        // SAFETY: both names are NUL-terminated and outlive the call;
        // `buffer` is valid for writes of `*bytes` bytes (its length in
        // units, doubled).
        unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                key.as_ptr(),
                value.as_ptr(),
                flags,
                ptr::null_mut(),
                buffer.as_mut_ptr().cast(),
                bytes,
            )
        }
    })?;
    decode_registry_string(&units)
}

/// The buffer, in units, for the read that follows an `ERROR_MORE_DATA` on a
/// buffer of `current` units, given the `needed_bytes` the call reported.
/// `None` when the value needs more than [`MAX_UNITS`], or `current` is that
/// already.
///
/// One unit beyond the size reported, where the limit allows: the value may
/// grow between the calls. Always above `current`, so a call that reports a
/// stale size can't hold the loop at the same buffer.
fn next_units(needed_bytes: u32, current: usize) -> Option<usize> {
    let needed = (needed_bytes as usize).div_ceil(2);
    if needed > MAX_UNITS {
        return None;
    }
    let next = (needed + 1).max(current + 1).min(MAX_UNITS);
    (next > current).then_some(next)
}

/// Reads a `REG_SZ` value of any length by calling `read` with a buffer and
/// its size in bytes, as `RegGetValueW` takes them, and with a larger buffer
/// each time it answers `ERROR_MORE_DATA` (and leaves the size it needs in the
/// bytes). Gives the units the call that succeeded wrote; `None` after any
/// other status, a value past [`MAX_UNITS`], or [`ATTEMPTS`] reads that each
/// found the value larger again.
///
/// `syspilot-proto` has the same loop for `machine_text`; this crate does not
/// depend on it.
fn read_growing(mut read: impl FnMut(&mut [u16], &mut u32) -> u32) -> Option<Vec<u16>> {
    let mut units = vec![0u16; START_UNITS];
    for _ in 0..ATTEMPTS {
        let mut bytes = (units.len() * 2) as u32;
        match read(&mut units, &mut bytes) {
            ERROR_SUCCESS => {
                units.truncate((bytes as usize / 2).min(units.len()));
                return Some(units);
            }
            ERROR_MORE_DATA => units = vec![0u16; next_units(bytes, units.len())?],
            _ => return None,
        }
    }
    None
}

/// Text of a `REG_SZ` buffer: up to the first NUL, trimmed, `None` if empty.
fn decode_registry_string(units: &[u16]) -> Option<String> {
    let end = units.iter().position(|unit| *unit == 0).unwrap_or(units.len());
    let text = String::from_utf16_lossy(&units[..end]);
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_UNSUPPORTED_TYPE,
    };

    #[test]
    fn registry_text_stops_at_the_first_nul() {
        let units: Vec<u16> = "2.2.0.0\0junk".encode_utf16().collect();
        assert_eq!(decode_registry_string(&units), Some("2.2.0.0".to_owned()));
    }

    #[test]
    fn empty_or_blank_registry_text_is_none() {
        assert_eq!(decode_registry_string(&[]), None);
        assert_eq!(decode_registry_string(&[0, 0x31]), None);
        let blank: Vec<u16> = "  \0".encode_utf16().collect();
        assert_eq!(decode_registry_string(&blank), None);
    }

    #[test]
    fn a_missing_terminator_is_tolerated() {
        let units: Vec<u16> = "2.0.0".encode_utf16().collect();
        assert_eq!(decode_registry_string(&units), Some("2.0.0".to_owned()));
    }

    #[test]
    fn installed_version_when_present_parses_as_a_version() {
        // Machine-dependent: absent on CI, present where PawnIO is installed.
        if let Some(text) = installed_version() {
            assert!(
                crate::Version::parse(&text).is_some(),
                "(pawnio.installed_version): expected a dotted version | received: {text:?}"
            );
        }
    }

    /// `RegGetValueW` as the registry answers it for a `REG_SZ` value whose
    /// length in units, terminator included, is the next of `lengths` at each
    /// call (the last one repeats), so a value that grows between two calls
    /// can be had without the registry.
    struct GrowingValue {
        lengths: Vec<usize>,
        status: Option<u32>,
        calls: usize,
    }

    impl GrowingValue {
        fn of_lengths(lengths: &[usize]) -> Self {
            Self { lengths: lengths.to_vec(), status: None, calls: 0 }
        }

        /// A value that can't be read, whatever its length: the call fails
        /// with `status`.
        fn failing_with(status: u32) -> Self {
            Self { lengths: vec![1], status: Some(status), calls: 0 }
        }

        fn read(&mut self, units: &mut [u16], bytes: &mut u32) -> u32 {
            let length = self.lengths[self.calls.min(self.lengths.len() - 1)];
            self.calls += 1;
            if let Some(status) = self.status {
                return status;
            }
            let needed = (length * 2) as u32;
            if *bytes < needed {
                *bytes = needed;
                return ERROR_MORE_DATA;
            }
            units[..length - 1].fill(u16::from(b'1'));
            units[length - 1] = 0;
            *bytes = needed;
            ERROR_SUCCESS
        }
    }

    fn text_read_from(value: &mut GrowingValue) -> Option<String> {
        read_growing(|units, bytes| value.read(units, bytes))
            .and_then(|units| decode_registry_string(&units))
    }

    #[test]
    fn a_version_that_fits_the_first_buffer_takes_one_read() {
        let mut value = GrowingValue::of_lengths(&[8]);
        assert_eq!(text_read_from(&mut value).as_deref(), Some("1111111"), "(text read)");
        assert_eq!(value.calls, 1, "(reads of a value that fits the first buffer)");
    }

    #[test]
    fn only_the_units_the_read_wrote_are_decoded() {
        // The call reports 4 units written into a buffer of 64: what the
        // buffer held beyond them is not part of the value.
        let mut value = GrowingValue::of_lengths(&[4]);
        let units = read_growing(|units, bytes| {
            units.fill(u16::from(b'9'));
            value.read(units, bytes)
        });
        assert_eq!(units.as_ref().map(Vec::len), Some(4), "(units kept): expected the 4 written");
    }

    #[test]
    fn a_value_longer_than_the_first_buffer_is_read_whole() {
        let length = START_UNITS * 10;
        let mut value = GrowingValue::of_lengths(&[length]);
        assert_eq!(
            text_read_from(&mut value).as_deref().map(str::len),
            Some(length - 1),
            "(characters read of a value of {length} units): expected all but the terminator"
        );
        assert_eq!(value.calls, 2, "(reads: one that sized the value, one that took it)");
    }

    /// The value was longer again by the time the second call came, which
    /// the read used to answer with nothing.
    #[test]
    fn a_value_that_grows_between_the_reads_is_still_read_whole() {
        let mut value = GrowingValue::of_lengths(&[100, 300, 900]);
        assert_eq!(
            text_read_from(&mut value).as_deref().map(str::len),
            Some(899),
            "(characters read of a value that grew twice): expected 899"
        );
        assert_eq!(
            value.calls, 4,
            "(reads of a value that grew twice): expected one for each length and one with room for the last"
        );
    }

    #[test]
    fn a_value_that_keeps_growing_is_given_up_after_the_attempts() {
        let lengths: Vec<usize> = (1..=100).map(|step| START_UNITS + step * 10).collect();
        let mut value = GrowingValue::of_lengths(&lengths);
        assert_eq!(
            text_read_from(&mut value),
            None,
            "(a value that is longer at every read): expected no text"
        );
        assert_eq!(
            value.calls, ATTEMPTS,
            "(reads of a value that is longer at every read): expected the attempts"
        );
    }

    #[test]
    fn a_value_beyond_the_largest_buffer_reads_as_missing() {
        let mut value = GrowingValue::of_lengths(&[MAX_UNITS + 1]);
        assert_eq!(
            text_read_from(&mut value),
            None,
            "(a value of {} units): expected no text",
            MAX_UNITS + 1
        );
        assert_eq!(value.calls, 1, "(reads of a value past the limit): expected no second try");
        let mut value = GrowingValue::of_lengths(&[MAX_UNITS]);
        assert_eq!(
            text_read_from(&mut value).map(|text| text.len()),
            Some(MAX_UNITS - 1),
            "(a value of {MAX_UNITS} units, the most there is room for)"
        );
    }

    #[test]
    fn a_read_that_fails_for_another_reason_is_not_repeated() {
        for status in [ERROR_FILE_NOT_FOUND, ERROR_ACCESS_DENIED, ERROR_UNSUPPORTED_TYPE] {
            let mut value = GrowingValue::failing_with(status);
            assert_eq!(text_read_from(&mut value), None, "(status {status}): expected no text");
            assert_eq!(value.calls, 1, "(reads that failed with status {status})");
        }
    }

    #[test]
    fn the_next_buffer_covers_what_was_reported_and_a_unit_more() {
        assert_eq!(next_units(200, 64), Some(101), "(200 bytes: 100 units and one more)");
        assert_eq!(next_units(201, 64), Some(102), "(an odd size rounds up)");
        assert_eq!(next_units(0, 64), Some(65), "(nothing reported still grows)");
    }

    #[test]
    fn the_next_buffer_is_always_larger_than_the_last() {
        for (needed_bytes, current) in [(10, 64), (128, 64), (130, 64), (2, 1000)] {
            let next = next_units(needed_bytes, current);
            assert!(
                next.is_some_and(|units| units > current),
                "(after {needed_bytes} bytes reported over {current} units): expected more than {current} | received: {next:?}"
            );
        }
    }

    #[test]
    fn the_next_buffer_stops_at_the_largest() {
        let largest = (MAX_UNITS * 2) as u32;
        assert_eq!(next_units(largest, 64), Some(MAX_UNITS), "(a value that just fits)");
        assert_eq!(next_units(largest + 2, 64), None, "(a value one unit too long)");
        assert_eq!(next_units(u32::MAX, 64), None, "(a size of u32::MAX)");
        assert_eq!(
            next_units(largest, MAX_UNITS),
            None,
            "(a buffer of the largest size, found too small again)"
        );
    }
}
