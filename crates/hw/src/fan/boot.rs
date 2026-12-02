//! Which start of Windows a stored original was saved in. Compiled only with
//! the `fan-control` cargo feature.
//!
//! The BIOS programs the Super I/O chip again on every start, and the user can
//! change a header's fan mode in its setup in between, so the registers a
//! crashed predecessor saved say nothing about the chip after a reboot. The
//! store ([`super::store`]) keeps a [`BootId`] with each record and ignores a
//! record of an earlier boot (decision 48).
//!
//! The identity is the creation time of the System process. The kernel makes
//! that process while it starts and it lives as long as the kernel session, so
//! every reading in one session is the same value and a cold start gives
//! another. It is read from the process and never worked out from the clock
//! (the time now minus the time since the boot), so a clock that is stepped, by
//! the time service or by the user, doesn't change it and can't make a record
//! of this session look old.
//!
//! **Not covered: Fast Startup and hibernation.** Fast Startup, on by default,
//! shuts down by hibernating the kernel session instead of closing it, and a
//! resume from hibernation restores it. The System process, and so this
//! identity, is the same after both, although the firmware ran at power-on and
//! the BIOS programmed the chip again. A record saved before such a shutdown
//! still counts as the current boot's after it (decision 48, issue 277).

use syspilot_proto::win::OwnedHandle;
use windows_sys::Win32::Foundation::FILETIME;
use windows_sys::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};

/// The process id of the System process, which is 4 on every Windows since XP.
const SYSTEM_PROCESS_ID: u32 = 4;

/// One start of the Windows kernel: the same for every reading in that
/// session, and not the same as the one of another cold start. A resume from
/// hibernation, and a start after a Fast Startup shutdown, keep the session and
/// so the value (see the module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BootId(i64);

impl BootId {
    /// A boot identified by `raw`, as [`BootId::raw`] gave it.
    pub const fn from_raw(raw: i64) -> Self {
        Self(raw)
    }

    /// The number the store writes for this boot: the creation time of the
    /// System process, as a `FILETIME` (100 ns ticks since 1601).
    pub const fn raw(self) -> i64 {
        self.0
    }

    /// The boot this machine is in, or `None` when Windows doesn't say: the
    /// System process can't be opened or has no creation time.
    pub fn current() -> Option<Self> {
        system_process_creation_time().map(Self)
    }
}

/// The creation time of the System process as a `FILETIME` value, or `None`
/// when it can't be read or isn't a time.
fn system_process_creation_time() -> Option<i64> {
    // SAFETY: no pointers are passed.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, SYSTEM_PROCESS_ID) };
    // SAFETY: `OpenProcess` returned `process` to this caller alone, or null
    // on failure, which `new` refuses.
    let process = unsafe { OwnedHandle::new(process) }.ok()?;
    let unset = || FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut creation, mut exit, mut kernel, mut user) = (unset(), unset(), unset(), unset());
    // SAFETY: `process` was opened with the right the call needs, and the four
    // out-pointers are valid for a `FILETIME` each.
    let read =
        unsafe { GetProcessTimes(process.raw(), &mut creation, &mut exit, &mut kernel, &mut user) };
    if read == 0 {
        return None;
    }
    let ticks = (u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime);
    // A creation time of 0 is the value of a process that has none.
    i64::try_from(ticks).ok().filter(|&ticks| ticks > 0)
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    /// 100 ns ticks between 1601-01-01, where a `FILETIME` starts, and
    /// 1970-01-01.
    const FILETIME_AT_UNIX_EPOCH: i64 = 116_444_736_000_000_000;

    #[test]
    fn the_boot_is_read_from_the_system_process_on_this_machine() {
        let boot = BootId::current();
        assert!(
            boot.is_some(),
            "(boot id): expected the creation time of the System process (process 4) to be readable | received: none"
        );
    }

    #[test]
    fn two_readings_in_one_boot_are_the_same_boot() {
        assert_eq!(BootId::current(), BootId::current(), "(boot id of two readings)");
    }

    #[test]
    fn the_boot_is_a_time_in_the_past_and_after_windows_7() {
        let raw = BootId::current()
            .expect("(boot id): expected the System process's creation time to be readable | received: none")
            .raw();
        let now = SystemTime::now().duration_since(UNIX_EPOCH).expect("a clock after 1970");
        let now_as_filetime =
            FILETIME_AT_UNIX_EPOCH + i64::try_from(now.as_nanos() / 100).expect("a time in range");
        // 2009-10-22, when Windows 7 shipped: no machine booted before it runs this.
        let windows_7 = FILETIME_AT_UNIX_EPOCH + 1_256_169_600 * 10_000_000;
        assert!(
            windows_7 < raw && raw <= now_as_filetime,
            "(boot id): expected a FILETIME between {windows_7} and {now_as_filetime} | received: {raw}"
        );
    }

    #[test]
    fn a_boot_keeps_the_number_it_was_made_from() {
        assert_eq!(BootId::from_raw(133_000_000_000_000_000).raw(), 133_000_000_000_000_000);
        assert_ne!(BootId::from_raw(1), BootId::from_raw(2));
    }
}
