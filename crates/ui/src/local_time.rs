//! A moment as the user's clock and calendar show it.

use std::ptr::null;

use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows_sys::Win32::Globalization::{
    DATE_SHORTDATE, GetDateFormatEx, GetTimeFormatEx, TIME_NOSECONDS,
};
use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTimeEx};

/// Seconds from the start of a `FILETIME`, 1601, to the start of Unix time.
const FILETIME_TO_UNIX_SECS: u64 = 11_644_473_600;

/// `unix_secs` in the PC's time zone, with the daylight saving time of that
/// day. `None` for a time Windows can't show.
fn local(unix_secs: u64) -> Option<SYSTEMTIME> {
    let ticks = unix_secs.checked_add(FILETIME_TO_UNIX_SECS)?.checked_mul(10_000_000)?;
    let file_time = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    let (mut utc, mut local) = (SYSTEMTIME::default(), SYSTEMTIME::default());
    // SAFETY: both pointers are to values that live through the call.
    if unsafe { FileTimeToSystemTime(&file_time, &mut utc) } == 0 {
        return None;
    }
    // SAFETY: a null zone is the PC's current one; the other pointers are to
    // values that live through the call.
    let converted = unsafe { SystemTimeToTzSpecificLocalTimeEx(null(), &utc, &mut local) };
    (converted != 0).then_some(local)
}

/// The text a format function writes, which returns the length with the
/// ending zero, or 0 when it fails.
fn formatted(write: impl FnOnce(&mut [u16; 80]) -> i32) -> Option<String> {
    let mut buffer = [0; 80];
    let length = usize::try_from(write(&mut buffer)).ok()?.checked_sub(1)?;
    Some(String::from_utf16_lossy(buffer.get(..length)?))
}

/// The date and the time of `unix_secs`, without seconds, in the user's
/// regional format.
pub fn text(unix_secs: u64) -> Option<String> {
    let time = local(unix_secs)?;
    let date = formatted(|buffer| {
        let (text, length) = (buffer.as_mut_ptr(), buffer.len() as i32);
        // SAFETY: `text` has room for `length` units; a null locale is the
        // user's, and a null format is the one of the locale.
        unsafe { GetDateFormatEx(null(), DATE_SHORTDATE, &time, null(), text, length, null()) }
    })?;
    let clock = formatted(|buffer| {
        let (text, length) = (buffer.as_mut_ptr(), buffer.len() as i32);
        // SAFETY: as above.
        unsafe { GetTimeFormatEx(null(), TIME_NOSECONDS, &time, null(), text, length) }
    })?;
    Some(format!("{date} {clock}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_moment_has_a_date_and_a_time_in_the_users_format() {
        // 2026-06-15 12:00 UTC: the same year in every time zone.
        let shown = text(1_781_524_800).expect("a date Windows can show");
        assert!(shown.contains("26"), "(date): expected the year 2026 | received: {shown}");
        let later = text(1_781_524_800 + 60).expect("a date Windows can show");
        assert_ne!(shown, later, "(a minute later): expected another time");
    }

    #[test]
    fn the_local_time_differs_from_utc_by_whole_quarters_of_an_hour() {
        let time = local(1_781_524_800).expect("a date Windows can show");
        assert_eq!(
            (time.wYear, time.wMonth, time.wMinute % 15, time.wSecond),
            (2026, 6, 0, 0),
            "(2026-06-15 12:00 UTC): expected that day at a quarter of an hour"
        );
    }

    #[test]
    fn a_time_out_of_range_has_no_text() {
        assert_eq!(text(u64::MAX), None);
    }
}
