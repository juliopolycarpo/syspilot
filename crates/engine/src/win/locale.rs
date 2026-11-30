//! The time zone, how Windows sets the clock and the time zone, and a
//! user's language settings. The lists the app picks from are the app's to
//! read: the service only checks a display language against what is
//! installed.
//!
//! The time zone goes through the time zone API, the automatic time zone
//! through its service's start type and the clock's source through the
//! Windows Time service's `Type` value, as Microsoft documents them. A
//! user's language settings are only read here, from their hive: Windows
//! sets them through the user's own International cmdlets, which the
//! service runs as that user.

use std::ptr;

use syspilot_proto::region::{validate_tag, validate_tip};
use syspilot_proto::win::{OwnedHandle, wide};
use windows_sys::Win32::Foundation::{
    ERROR_NO_MORE_ITEMS, ERROR_NOT_ALL_ASSIGNED, GetLastError, HANDLE, LUID,
};
use windows_sys::Win32::Globalization::{EnumUILanguagesW, MUI_LANGUAGE_NAME};
use windows_sys::Win32::Security::{
    AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED,
    SE_TIME_ZONE_NAME, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows_sys::Win32::System::EventLog::{
    EVT_HANDLE, EvtClose, EvtNext, EvtQuery, EvtQueryChannelPath, EvtQueryReverseDirection,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows_sys::Win32::System::Time::{
    DYNAMIC_TIME_ZONE_INFORMATION, EnumDynamicTimeZoneInformation, GetDynamicTimeZoneInformation,
    SetDynamicTimeZoneInformation, TIME_ZONE_ID_INVALID,
};
use windows_sys::core::{BOOL, PCWSTR};

use super::registry::value_names;
use super::services::notify_parameters_changed;
use super::{WinRegistry, WinServices, WinSessions, last_error, os_error};
use crate::os::{
    AUTO_TIME_ZONE_SERVICE, Hive, OsError, OsErrorKind, RegValue, Registry, ServiceStart, Services,
    Sessions, TIME_SERVICE_PARAMETERS_KEY, TimeAndLanguage, USER_DESKTOP_KEY,
    USER_INTERNATIONAL_KEY, UserLanguageSettings,
};

/// The time zone API, the Windows Time service and a user's hive.
pub struct WinTimeAndLanguage;

/// A user's languages and their keyboards.
const USER_PROFILE_KEY: &str = r"Control Panel\International\User Profile";
/// A user's country or region.
const GEO_KEY: &str = r"Control Panel\International\Geo";
/// The Windows Time service.
const TIME_SERVICE: &str = "W32Time";
/// The Windows Time service's limits on corrections.
const TIME_SERVICE_CONFIG_KEY: &str = r"SYSTEM\CurrentControlSet\Services\W32Time\Config";
/// The `Type` of the Windows Time service that syncs with no source.
const NO_SYNC: &str = "NoSync";
/// The event the Windows Time service logs instead of a correction larger
/// than `MaxPosPhaseCorrection` or `MaxNegPhaseCorrection` allows: "The time
/// service has detected that the system time needs to be changed by ...
/// seconds. The time service will not change the system time by more than
/// ... seconds."
const CORRECTION_REFUSED_EVENT: u32 = 34;

/// The largest correction, in seconds, the Windows Time service makes when
/// neither limit is set: Microsoft's default for computers outside a domain.
const DEFAULT_CORRECTION_LIMIT: u32 = 54_000;
/// A correction limit that means none.
const NO_CORRECTION_LIMIT: u32 = u32::MAX;

/// How far back, in seconds, a logged refusal still means the clock is off,
/// from the limits the registry holds now. The service reads them only when
/// it starts, so limits just set to none may not be in effect yet: the
/// default stands in for them. A service that does run without a limit
/// logs no refusal, and the correction it made moved the clock past the
/// window of any older one.
fn refusal_window(positive: u32, negative: u32) -> u32 {
    match positive.min(negative) {
        NO_CORRECTION_LIMIT => DEFAULT_CORRECTION_LIMIT,
        limit => limit,
    }
}

/// How long reading the Time service's events may take: a search of a
/// large System log is not finished at once.
const EVENT_READ_TIMEOUT_MS: u32 = 10_000;

/// Whether the Windows Time service logged that it refused a correction
/// (event [`CORRECTION_REFUSED_EVENT`]) within the last `limit` seconds of
/// the clock as it is now. A refusal leaves the clock as it was, and any
/// correction since would have moved it by more than `limit`, past the
/// window one way or the other; so such an event means the clock is still
/// off. Events with a time ahead of the clock are left out for the same
/// reason.
fn refused_within(limit: u32) -> Result<bool, OsError> {
    let context = "read the Windows Time service's events";
    let window_ms = u64::from(limit) * 1000;
    let query = wide(&format!(
        "*[System[Provider[@Name='Microsoft-Windows-Time-Service'] and (EventID={CORRECTION_REFUSED_EVENT}) and TimeCreated[timediff(@SystemTime) <= {window_ms} and timediff(@SystemTime) >= 0]]]"
    ));
    let channel = wide("System");
    // SAFETY: both strings are NUL-terminated and outlive the call; a null
    // session is the local computer.
    let raw = unsafe {
        EvtQuery(
            0,
            channel.as_ptr(),
            query.as_ptr(),
            EvtQueryChannelPath | EvtQueryReverseDirection,
        )
    };
    if raw == 0 {
        return Err(last_error(context));
    }
    let results = EventHandle(raw);
    let mut event: EVT_HANDLE = 0;
    let mut returned = 0u32;
    // SAFETY: `results` is an open query; `event` holds room for the one
    // handle asked for. A query's results may not be ready at once, and an
    // expired timeout fails with ERROR_TIMEOUT, so the call waits for them.
    if unsafe { EvtNext(results.0, 1, &mut event, EVENT_READ_TIMEOUT_MS, 0, &mut returned) } == 0 {
        // SAFETY: trivially safe; reads thread-local state.
        return match unsafe { GetLastError() } {
            ERROR_NO_MORE_ITEMS => Ok(false),
            code => Err(os_error(context, code)),
        };
    }
    drop(EventHandle(event));
    Ok(returned > 0)
}

/// An event log handle, closed when dropped.
struct EventHandle(EVT_HANDLE);

impl Drop for EventHandle {
    fn drop(&mut self) {
        // SAFETY: the handle came from `EvtQuery` or `EvtNext` and is
        // closed once.
        unsafe { EvtClose(self.0) };
    }
}

/// The text in a NUL-terminated UTF-16 buffer.
fn from_wide(buffer: &[u16]) -> String {
    let length = buffer.iter().position(|unit| *unit == 0).unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..length])
}

/// A zone's ID: the name of its registry key.
fn zone_id(zone: &DYNAMIC_TIME_ZONE_INFORMATION) -> String {
    from_wide(&zone.TimeZoneKeyName)
}

/// Every time zone, in the order Windows lists them.
fn zones() -> Vec<DYNAMIC_TIME_ZONE_INFORMATION> {
    let mut found = Vec::new();
    for index in 0.. {
        let mut zone = DYNAMIC_TIME_ZONE_INFORMATION::default();
        // SAFETY: `zone` is writable and the size the call expects.
        if unsafe { EnumDynamicTimeZoneInformation(index, &mut zone) } != 0 {
            // `ERROR_NO_MORE_ITEMS` ends the list; any other failure ends
            // what can be listed.
            break;
        }
        found.push(zone);
    }
    found
}

/// Runs `action` with the privilege `name` turned on in this process's
/// token, and off again afterwards.
fn with_privilege<T>(
    name: PCWSTR,
    action: impl FnOnce() -> Result<T, OsError>,
) -> Result<T, OsError> {
    let context = "turn on the time zone privilege";
    let mut raw: HANDLE = ptr::null_mut();
    // SAFETY: `GetCurrentProcess` has no preconditions and returns a
    // pseudo-handle that needs no closing.
    let process = unsafe { GetCurrentProcess() };
    // SAFETY: `process` is valid; `raw` is a valid out-pointer.
    if unsafe { OpenProcessToken(process, TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &mut raw) } == 0 {
        return Err(last_error(context));
    }
    let token = OwnedHandle::new(raw).map_err(|_| last_error(context))?;
    let mut luid = LUID { LowPart: 0, HighPart: 0 };
    // SAFETY: a null system name is the local one; `name` is a static
    // NUL-terminated string; `luid` is a valid out-pointer.
    if unsafe { LookupPrivilegeValueW(ptr::null(), name, &mut luid) } == 0 {
        return Err(last_error(context));
    }
    let set = |attributes: u32| -> Result<(), OsError> {
        let privileges = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES { Luid: luid, Attributes: attributes }],
        };
        // SAFETY: `token` was opened with adjust access; `privileges` is a
        // complete structure for one privilege; no previous state is asked.
        let adjusted = unsafe {
            AdjustTokenPrivileges(token.raw(), 0, &privileges, 0, ptr::null_mut(), ptr::null_mut())
        };
        // SAFETY: trivially safe; reads thread-local state.
        let code = unsafe { GetLastError() };
        // A token without the privilege "succeeds" with this code.
        if adjusted == 0 || code == ERROR_NOT_ALL_ASSIGNED {
            return Err(os_error(context, if adjusted == 0 { code } else { 5 }));
        }
        Ok(())
    };
    set(SE_PRIVILEGE_ENABLED)?;
    let result = action();
    // Left on, the privilege would only be unused; the result is what
    // counts.
    let _ = set(0);
    result
}

/// The keyboards of a language from its key's values, in the order their
/// numbers give: tips are the value names, and other values (the language's
/// cached name) are not keyboards.
fn keyboards_in_order(values: Vec<(String, Option<u32>)>) -> Vec<String> {
    // An insertion into place rather than a sort: a language has a handful
    // of keyboards, and each sort instance costs the service kilobytes.
    let mut keyboards: Vec<(u32, String)> = Vec::new();
    for (name, order) in values {
        if validate_tip("keyboard", &name).is_err() {
            continue;
        }
        let order = order.unwrap_or(u32::MAX);
        let at = keyboards.iter().position(|(own, _)| *own > order).unwrap_or(keyboards.len());
        keyboards.insert(at, (order, name.to_ascii_uppercase()));
    }
    keyboards.into_iter().map(|(_, tip)| tip).collect()
}

/// The text of a value, if it is one.
fn read_text(hive: &Hive, key: &str, name: &str) -> Result<Option<String>, OsError> {
    Ok(WinRegistry.read(hive, key, name)?.as_ref().and_then(RegValue::text))
}

/// The texts of a list value, if it is one.
fn read_texts(hive: &Hive, key: &str, name: &str) -> Result<Option<Vec<String>>, OsError> {
    Ok(WinRegistry.read(hive, key, name)?.as_ref().and_then(RegValue::texts))
}

/// The display language a user chose, from their pending and their current
/// lists. A display language chosen since the user signed in is pending
/// until they sign in again; it is still their choice. A pending list with
/// no language in it is no choice, and the current one stands.
fn chosen_display_language(
    pending: Option<Vec<String>>,
    current: Option<Vec<String>>,
) -> Option<String> {
    let first = |list: Option<Vec<String>>| list?.into_iter().next().filter(|tag| !tag.is_empty());
    first(pending).or_else(|| first(current))
}

/// Collects the names an enumeration callback is given into the `Vec`
/// `lparam` points at.
///
/// # Safety
///
/// `lparam` must point at a live `Vec<String>` that nothing else uses during
/// the enumeration, and `name` at a NUL-terminated string.
unsafe extern "system" fn collect_name(name: PCWSTR, lparam: isize) -> BOOL {
    let length = (0..)
        .take_while(|&index| {
            // SAFETY: the caller passes a NUL-terminated string and the scan
            // stops at the terminator, so `index` stays inside it.
            let unit = unsafe { name.add(index) };
            // SAFETY: `unit` points at an initialised unit of that string.
            unsafe { *unit != 0 }
        })
        .count();
    // SAFETY: `name` is valid for `length` units (measured above).
    let text = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(name, length) });
    // SAFETY: see the function's safety section.
    let names = unsafe { &mut *(lparam as *mut Vec<String>) };
    names.push(text);
    1
}

/// The tags of the display languages installed.
fn display_languages() -> Vec<String> {
    let mut tags: Vec<String> = Vec::new();
    // SAFETY: `tags` outlives the call and is used by nothing else during
    // it; the callback matches `UILANGUAGE_ENUMPROCW`.
    unsafe {
        EnumUILanguagesW(Some(collect_name), MUI_LANGUAGE_NAME, ptr::from_mut(&mut tags) as isize)
    };
    tags.retain(|tag| validate_tag("display-language", tag).is_ok());
    tags
}

impl TimeAndLanguage for WinTimeAndLanguage {
    fn time_zone(&self) -> Result<String, OsError> {
        let mut zone = DYNAMIC_TIME_ZONE_INFORMATION::default();
        // SAFETY: `zone` is writable and the size the call expects.
        if unsafe { GetDynamicTimeZoneInformation(&mut zone) } == TIME_ZONE_ID_INVALID {
            return Err(last_error("read the time zone"));
        }
        Ok(zone_id(&zone))
    }

    fn set_time_zone(&self, id: &str) -> Result<(), OsError> {
        let context = format!("set the time zone to {id}");
        let Some(mut zone) = zones().into_iter().find(|zone| zone_id(zone) == id) else {
            return Err(OsError::new(OsErrorKind::NotFound, context, ERROR_NO_MORE_ITEMS));
        };
        // Daylight saving time as the zone has it, not as an older setting
        // of a static zone may have left it.
        zone.DynamicDaylightTimeDisabled = false;
        with_privilege(SE_TIME_ZONE_NAME, || {
            // SAFETY: `zone` is a complete zone as Windows listed it.
            if unsafe { SetDynamicTimeZoneInformation(&zone) } == 0 {
                return Err(last_error(context.clone()));
            }
            Ok(())
        })
    }

    fn auto_time_zone(&self) -> Result<bool, OsError> {
        match WinServices.start_type(AUTO_TIME_ZONE_SERVICE)? {
            Some(start) => Ok(start != ServiceStart::Disabled),
            None => Err(OsError::new(
                OsErrorKind::NotFound,
                format!("read service {AUTO_TIME_ZONE_SERVICE}"),
                0,
            )),
        }
    }

    fn set_auto_time_zone(&self, on: bool) -> Result<(), OsError> {
        // Microsoft documents 3 (manual start) as on and 4 (disabled) as off.
        let start = if on { ServiceStart::Manual } else { ServiceStart::Disabled };
        WinServices.set_start_type(AUTO_TIME_ZONE_SERVICE, start)
    }

    fn auto_time(&self) -> Result<bool, OsError> {
        let kind = read_text(&Hive::Machine, TIME_SERVICE_PARAMETERS_KEY, "Type")?;
        // Without the value the service takes its default, which syncs.
        Ok(kind.is_none_or(|kind| !kind.eq_ignore_ascii_case(NO_SYNC)))
    }

    fn set_auto_time(&self, on: bool) -> Result<(), OsError> {
        if on == self.auto_time()? {
            return Ok(());
        }
        // On, a stand-alone PC's default; a domain member that was set to
        // sync from nothing starts from the internet too, which its domain's
        // policy corrects at the next refresh.
        let kind = if on { "NTP" } else { NO_SYNC };
        let value = RegValue::from_data(&syspilot_proto::action::RegData::Sz(kind.into()))
            .ok_or_else(|| os_error("encode the time source", 0))?;
        WinRegistry.write(&Hive::Machine, TIME_SERVICE_PARAMETERS_KEY, "Type", &value)?;
        notify_parameters_changed(TIME_SERVICE)
    }

    fn user_settings(&self, sid: &str) -> Result<UserLanguageSettings, OsError> {
        // A loaded hive isn't enough: an administrator who only elevated
        // the app has theirs loaded, but no session to run their job in.
        let has_session =
            WinSessions.interactive_user_sids().iter().any(|own| own.eq_ignore_ascii_case(sid));
        if !has_session {
            let context = format!("read the language settings of {sid}: no session of theirs");
            return Err(OsError::new(OsErrorKind::NotFound, context, 0));
        }
        let hive = Hive::User(sid.to_owned());
        if !WinRegistry.key_exists(&hive, "Control Panel")? {
            let context = format!("read the language settings of {sid}: not signed in");
            return Err(OsError::new(OsErrorKind::NotFound, context, 0));
        }
        let tags = read_texts(&hive, USER_PROFILE_KEY, "Languages")?.unwrap_or_default();
        let mut languages = Vec::new();
        for tag in tags.into_iter().filter(|tag| validate_tag("language", tag).is_ok()) {
            let key = format!(r"{USER_PROFILE_KEY}\{tag}");
            let mut values = Vec::new();
            for name in value_names(&hive, &key)? {
                let order = WinRegistry.read(&hive, &key, &name)?.and_then(|value| value.dword());
                values.push((name, order));
            }
            let keyboards = keyboards_in_order(values);
            languages.push(syspilot_proto::region::Language { tag, keyboards });
        }
        let default_keyboard = read_text(&hive, USER_PROFILE_KEY, "InputMethodOverride")?
            .filter(|tip| validate_tip("default-keyboard", tip).is_ok())
            .map(|tip| tip.to_ascii_uppercase());
        let display_language = chosen_display_language(
            read_texts(&hive, USER_DESKTOP_KEY, "PreferredUILanguagesPending")?,
            read_texts(&hive, USER_DESKTOP_KEY, "PreferredUILanguages")?,
        );
        let format = read_text(&hive, USER_INTERNATIONAL_KEY, "LocaleName")?;
        let location = read_text(&hive, GEO_KEY, "Nation")?.and_then(|nation| nation.parse().ok());
        Ok(UserLanguageSettings { languages, default_keyboard, display_language, format, location })
    }

    fn display_languages(&self) -> Vec<String> {
        display_languages()
    }

    fn correction_refused(&self) -> Result<bool, OsError> {
        let limit = |name: &str| -> Result<u32, OsError> {
            let value = WinRegistry.read(&Hive::Machine, TIME_SERVICE_CONFIG_KEY, name)?;
            Ok(value.and_then(|value| value.dword()).unwrap_or(DEFAULT_CORRECTION_LIMIT))
        };
        refused_within(refusal_window(
            limit("MaxPosPhaseCorrection")?,
            limit("MaxNegPhaseCorrection")?,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyboards_follow_their_numbers_and_other_values_are_left_out() {
        let values = vec![
            ("CachedLanguageName".to_owned(), None),
            ("0416:00000416".to_owned(), Some(2)),
            ("0416:00020409".to_owned(), Some(1)),
            ("0416:d0010416".to_owned(), Some(3)),
        ];
        assert_eq!(
            keyboards_in_order(values),
            ["0416:00020409", "0416:00000416", "0416:D0010416"],
            "(keyboards): expected the order of their numbers, in upper case"
        );
    }

    #[test]
    fn a_pending_display_language_wins_unless_its_list_is_empty() {
        let list = |tags: &[&str]| Some(tags.iter().map(|tag| (*tag).to_owned()).collect());
        assert_eq!(
            chosen_display_language(list(&["pt-BR"]), list(&["en-US"])).as_deref(),
            Some("pt-BR"),
            "(pending): expected it over the current one"
        );
        assert_eq!(
            chosen_display_language(list(&[]), list(&["en-US"])).as_deref(),
            Some("en-US"),
            "(empty pending list): expected the current one"
        );
        assert_eq!(
            chosen_display_language(None, list(&[""])),
            None,
            "(empty tag): expected no choice"
        );
    }

    #[test]
    fn the_time_zone_can_be_read_and_a_display_language_is_installed() {
        let zone = WinTimeAndLanguage.time_zone().unwrap();
        assert!(!zone.is_empty(), "(time zone): expected an ID");
        assert!(
            zones().iter().any(|listed| zone_id(listed) == zone),
            "(time zones): expected the current zone {zone:?} among those Windows lists"
        );
        assert!(
            !WinTimeAndLanguage.display_languages().is_empty(),
            "(display languages): expected at least one installed"
        );
    }

    #[test]
    fn the_time_services_refusals_can_be_asked_for() {
        // Whatever the log holds, the question is answered.
        let answer = WinTimeAndLanguage.correction_refused();
        assert!(answer.is_ok(), "(refusals): expected an answer | received: {answer:?}");
        // Nothing is logged with a time ahead of the clock in a window of 0.
        assert_eq!(refused_within(0), Ok(false), "(window of 0 s): expected no refusal");
        // The widest window reads the whole System log, which takes longest.
        let whole_log = refused_within(u32::MAX);
        assert!(whole_log.is_ok(), "(whole log): expected an answer | received: {whole_log:?}");
    }

    #[test]
    fn limits_set_to_none_still_look_for_refusals_within_the_default() {
        // The running service may not have read "no limit" yet.
        assert_eq!(
            refusal_window(NO_CORRECTION_LIMIT, NO_CORRECTION_LIMIT),
            DEFAULT_CORRECTION_LIMIT,
            "(no limits): expected the default window"
        );
        assert_eq!(refusal_window(NO_CORRECTION_LIMIT, 3600), 3600, "(one limit): expected it");
        assert_eq!(refusal_window(7200, 3600), 3600, "(two limits): expected the smaller");
    }

    #[test]
    fn this_users_settings_can_be_read_from_their_hive() {
        let sid = super::super::process_user_sid().unwrap();
        let settings = WinTimeAndLanguage.user_settings(&sid).unwrap();
        assert!(
            !settings.languages.is_empty(),
            "(languages of {sid}): expected at least one | received: {settings:?}"
        );
        let missing = WinTimeAndLanguage.user_settings("S-1-5-21-0-0-0-999999").unwrap_err();
        assert_eq!(
            missing.kind,
            OsErrorKind::NotFound,
            "(signed-out user): expected not found | received: {missing}"
        );
        // LocalSystem's hive is always loaded, but it has no session.
        let no_session = WinTimeAndLanguage.user_settings("S-1-5-18").unwrap_err();
        assert_eq!(
            no_session.kind,
            OsErrorKind::NotFound,
            "(hive loaded, no session): expected not found | received: {no_session}"
        );
    }
}
