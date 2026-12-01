//! The raw reply of `GetLogicalProcessorInformationEx(RelationAll)`, shared by
//! the two parsers of it: `cpu::topology` (the cores that CPU sensors are
//! read on) and `sysinfo::topology` (the system information page).

use syspilot_proto::win::last_error_code;
use windows_sys::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER;
use windows_sys::Win32::System::SystemInformation::{
    GetLogicalProcessorInformationEx, RelationAll, SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX,
};

/// Initial buffer for the query; a machine with many cores asks for more.
const INITIAL_BUFFER_BYTES: usize = 4096;
/// How many times the query is retried with the size the OS asked for. The
/// size can grow between a query and the next (a processor-set change), so
/// one retry is not always enough.
const QUERY_ATTEMPTS: usize = 3;

/// The records of every relationship, as the OS wrote them, or the Win32
/// error that ended the query.
pub(crate) fn read_processor_records() -> Result<Vec<u8>, u32> {
    read_with_initial_buffer(INITIAL_BUFFER_BYTES)
}

/// [`read_processor_records`] starting from a buffer of `initial_bytes`, so a
/// test can force the size query.
fn read_with_initial_buffer(initial_bytes: usize) -> Result<Vec<u8>, u32> {
    // `u64` words keep the buffer 8-byte aligned, as the API's structures need.
    let mut words = vec![0u64; initial_bytes.div_ceil(8)];
    let mut win32 = ERROR_INSUFFICIENT_BUFFER;
    for _ in 0..QUERY_ATTEMPTS {
        let mut length = (words.len() * 8) as u32;
        // SAFETY: the pointer addresses `words`, which is aligned for the
        // record type and valid for writes of `length` bytes; `length` is a
        // valid in/out pointer.
        let ok = unsafe {
            GetLogicalProcessorInformationEx(
                RelationAll,
                words.as_mut_ptr().cast::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX>(),
                &mut length,
            )
        };
        if ok != 0 {
            return Ok(words
                .iter()
                .flat_map(|word| word.to_ne_bytes())
                .take(length as usize)
                .collect());
        }
        win32 = last_error_code();
        if win32 != ERROR_INSUFFICIENT_BUFFER {
            return Err(win32);
        }
        // On this error `length` holds the size needed.
        words = vec![0u64; (length as usize).div_ceil(8)];
    }
    Err(win32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_machine_answers_with_whole_records() {
        let records = read_processor_records().expect("(processor records): expected a reply");
        assert!(records.len() >= 8, "(processor records): expected a record | received: empty");
    }

    #[test]
    fn a_buffer_too_small_for_the_reply_is_grown_and_the_reply_is_the_same() {
        let normal = read_processor_records().unwrap();
        // One word cannot hold even one record, so the first call fails with
        // the size it needs and the second succeeds.
        let grown = read_with_initial_buffer(8).unwrap();
        assert_eq!(
            grown, normal,
            "(processor records from an 8 byte buffer): expected the reply of a 4096 byte buffer"
        );
    }

    #[test]
    fn a_buffer_of_exactly_the_size_needed_is_not_grown() {
        let normal = read_processor_records().unwrap();
        let exact = read_with_initial_buffer(normal.len());
        assert_eq!(
            exact.as_ref().ok(),
            Some(&normal),
            "(processor records from a {} byte buffer, the size the reply needs): expected the same reply | received: {exact:?}",
            normal.len()
        );
    }
}
