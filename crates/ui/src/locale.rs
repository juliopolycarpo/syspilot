//! The lists the Time and language page picks from: time zones, languages,
//! display languages, keyboard layouts and countries.
//!
//! Reading them needs no privilege, so the app reads them itself rather
//! than asking the service, which keeps them out of the service's size and
//! memory budget. They are read once, when the page is first opened.

use std::cell::RefCell;
use std::ptr;

use syspilot_proto::region::{
    LanguageChoice, LocationChoice, NamedChoice, RegionChoices, validate_tag,
};
use syspilot_proto::win::wide;
use windows_sys::Win32::Foundation::{ERROR_MORE_DATA, LPARAM};
use windows_sys::Win32::Globalization::{
    EnumSystemGeoID, EnumSystemLocalesEx, EnumUILanguagesW, GEO_FRIENDLYNAME, GEOCLASS_NATION,
    GetGeoInfoW, GetLocaleInfoEx, LOCALE_SENGLISHDISPLAYNAME, LOCALE_SPECIFICDATA,
    LocaleNameToLCID, MUI_LANGUAGE_NAME, lstrlenW,
};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_ENUMERATE_SUB_KEYS, RRF_RT_REG_SZ, RegCloseKey, RegEnumKeyExW,
    RegGetValueW, RegOpenKeyExW,
};
use windows_sys::Win32::System::Time::{
    DYNAMIC_TIME_ZONE_INFORMATION, EnumDynamicTimeZoneInformation,
};
use windows_sys::core::{BOOL, PCWSTR};

/// Where each time zone's display name is kept.
const TIME_ZONES_KEY: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Time Zones";
/// Where each keyboard layout's name is kept.
const KEYBOARD_LAYOUTS_KEY: &str = r"SYSTEM\CurrentControlSet\Control\Keyboard Layouts";
/// The language IDs that stand for no language of their own: none, and the
/// placeholders `LocaleNameToLCID` gives a locale with no ID
/// (`LOCALE_CUSTOM_UNSPECIFIED`), the user's default custom locale
/// (`LOCALE_CUSTOM_DEFAULT`) and its custom display language
/// (`LOCALE_CUSTOM_UI_DEFAULT`). No keyboard tip can name them.
const NO_LANGUAGE_IDS: [u16; 4] = [0, 0x0C00, 0x1000, 0x1400];

/// Whether `id` names a language of its own, one a keyboard tip can name.
fn is_language_id(id: u16) -> bool {
    !NO_LANGUAGE_IDS.contains(&id)
}

/// The text in a NUL-terminated UTF-16 buffer.
fn from_wide(buffer: &[u16]) -> String {
    let length = buffer.iter().position(|unit| *unit == 0).unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..length])
}

/// A text value under `HKEY_LOCAL_MACHINE`, if it is there.
fn machine_text(key: &str, name: &str) -> Option<String> {
    let (key, name) = (wide(key), wide(name));
    let mut buffer = [0u16; 512];
    let mut size = (buffer.len() * 2) as u32;
    // SAFETY: `key` and `name` are NUL-terminated; `buffer` is valid for
    // writes of `size` bytes; the type output is not asked for.
    let code = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ,
            ptr::null_mut(),
            buffer.as_mut_ptr().cast(),
            &mut size,
        )
    };
    (code == 0).then(|| from_wide(&buffer))
}

/// An open registry key, closed on drop.
struct OpenKey(HKEY);

impl Drop for OpenKey {
    fn drop(&mut self) {
        // SAFETY: the key was opened by `machine_subkeys`, is owned by this
        // guard alone and is not used after this call.
        unsafe { RegCloseKey(self.0) };
    }
}

/// The names of the subkeys of a key under `HKEY_LOCAL_MACHINE`; empty
/// when it can't be opened.
fn machine_subkeys(key: &str) -> Vec<String> {
    let key = wide(key);
    let mut handle: HKEY = ptr::null_mut();
    // SAFETY: `key` is NUL-terminated; `handle` is a valid out-pointer.
    if unsafe {
        RegOpenKeyExW(HKEY_LOCAL_MACHINE, key.as_ptr(), 0, KEY_ENUMERATE_SUB_KEYS, &mut handle)
    } != 0
    {
        return Vec::new();
    }
    let handle = OpenKey(handle);
    let mut names = Vec::new();
    let mut buffer = [0u16; 256];
    for index in 0.. {
        let mut length = buffer.len() as u32;
        // SAFETY: `handle` is open; `buffer` is valid for writes of
        // `length` units; the class and time outputs are not asked for.
        let code = unsafe {
            RegEnumKeyExW(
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
        match after_enumeration(code) {
            EnumerationStep::Take => {
                names.push(String::from_utf16_lossy(&buffer[..length as usize]));
            }
            EnumerationStep::Skip => {}
            EnumerationStep::Stop => break,
        }
    }
    names
}

/// What a subkey enumeration does after one `RegEnumKeyExW` call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EnumerationStep {
    /// The call returned a name: keep it and ask for the next index.
    Take,
    /// The name at this index did not fit the buffer: leave it out and ask
    /// for the next index.
    Skip,
    /// There is nothing more to read, or the key can't be read at all.
    Stop,
}

/// What to do after `RegEnumKeyExW` returned `code`.
///
/// Only a name too long for the buffer lets the loop go on: a name that long
/// is not a layout ID, and the entries after it still can be. Any other
/// error, such as `ERROR_KEY_DELETED` after the key was removed under us,
/// repeats for every index, so the loop stops instead of running through all
/// four billion of them.
fn after_enumeration(code: u32) -> EnumerationStep {
    match code {
        0 => EnumerationStep::Take,
        ERROR_MORE_DATA => EnumerationStep::Skip,
        // `ERROR_NO_MORE_ITEMS` is the normal end; the rest are failures.
        _ => EnumerationStep::Stop,
    }
}

/// Collects the names an enumeration callback is given into the `Vec`
/// `lparam` points at.
///
/// # Safety
///
/// `lparam` must point at a live `Vec<String>` that nothing else uses during
/// the enumeration, and `name` at a NUL-terminated string.
unsafe extern "system" fn collect_name(name: PCWSTR, lparam: isize) -> BOOL {
    // SAFETY: the caller passes a NUL-terminated string.
    let length = usize::try_from(unsafe { lstrlenW(name) }).unwrap_or(0);
    // SAFETY: `name` is valid for `length` units (measured above).
    let text = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(name, length) });
    // SAFETY: see the function's safety section.
    let names = unsafe { &mut *(lparam as *mut Vec<String>) };
    names.push(text);
    1
}

/// `collect_name` with the signature `EnumSystemLocalesEx` wants.
///
/// # Safety
///
/// As [`collect_name`].
unsafe extern "system" fn collect_locale(name: PCWSTR, _flags: u32, lparam: LPARAM) -> BOOL {
    // SAFETY: forwarded unchanged; see the function's safety section.
    unsafe { collect_name(name, lparam) }
}

thread_local! {
    /// The countries `EnumSystemGeoID` reports on this thread, which has no
    /// parameter for the callback.
    static GEO_IDS: RefCell<Vec<i32>> = const { RefCell::new(Vec::new()) };
}

extern "system" fn collect_geo_id(id: i32) -> BOOL {
    GEO_IDS.with_borrow_mut(|ids| ids.push(id));
    1
}

/// A locale's English display name, or `None` when Windows has none.
fn english_name(tag: &str) -> Option<String> {
    let tag_w = wide(tag);
    let mut buffer = [0u16; 256];
    // SAFETY: `tag_w` is NUL-terminated; `buffer` is valid for writes of
    // the length passed.
    let written = unsafe {
        GetLocaleInfoEx(
            tag_w.as_ptr(),
            LOCALE_SENGLISHDISPLAYNAME,
            buffer.as_mut_ptr(),
            buffer.len() as i32,
        )
    };
    (written > 0).then(|| from_wide(&buffer))
}

/// Every specific locale, by name, with its language ID.
fn languages() -> Vec<LanguageChoice> {
    let mut tags: Vec<String> = Vec::new();
    // SAFETY: `tags` outlives the call and is used by nothing else during
    // it; the callback matches `LOCALE_ENUMPROCEX`.
    unsafe {
        EnumSystemLocalesEx(
            Some(collect_locale),
            LOCALE_SPECIFICDATA,
            ptr::from_mut(&mut tags) as LPARAM,
            ptr::null(),
        )
    };
    let mut languages: Vec<LanguageChoice> = tags
        .into_iter()
        .filter(|tag| validate_tag("language", tag).is_ok())
        .filter_map(|tag| {
            let tag_w = wide(&tag);
            // SAFETY: `tag_w` is NUL-terminated.
            let id = (unsafe { LocaleNameToLCID(tag_w.as_ptr(), 0) } & 0xFFFF) as u16;
            let name = english_name(&tag)?;
            is_language_id(id).then_some(LanguageChoice { tag, name, id })
        })
        .collect();
    languages.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.tag.cmp(&b.tag)));
    languages.dedup_by(|a, b| a.tag.eq_ignore_ascii_case(&b.tag));
    languages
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

/// Every keyboard layout, by name.
fn keyboards() -> Vec<NamedChoice> {
    let mut keyboards: Vec<NamedChoice> = machine_subkeys(KEYBOARD_LAYOUTS_KEY)
        .into_iter()
        .filter(|id| id.len() == 8 && id.bytes().all(|b| b.is_ascii_hexdigit()))
        .filter_map(|id| {
            let name = machine_text(&format!(r"{KEYBOARD_LAYOUTS_KEY}\{id}"), "Layout Text")?;
            Some(NamedChoice { id: id.to_ascii_uppercase(), name })
        })
        .collect();
    keyboards.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    keyboards
}

/// Every country or region, by name.
fn locations() -> Vec<LocationChoice> {
    GEO_IDS.with_borrow_mut(Vec::clear);
    // SAFETY: the callback matches `GEO_ENUMPROC` and only touches this
    // thread's list.
    unsafe { EnumSystemGeoID(GEOCLASS_NATION as u32, 0, Some(collect_geo_id)) };
    let ids = GEO_IDS.with_borrow_mut(std::mem::take);
    let mut locations: Vec<LocationChoice> = ids
        .into_iter()
        .filter_map(|id| {
            let mut buffer = [0u16; 128];
            // SAFETY: `buffer` is valid for writes of the length passed.
            // Language 0 is the user's own.
            let written = unsafe {
                GetGeoInfoW(id, GEO_FRIENDLYNAME, buffer.as_mut_ptr(), buffer.len() as i32, 0)
            };
            let id = u32::try_from(id).ok().filter(|id| *id != 0)?;
            (written > 0).then(|| LocationChoice { id, name: from_wide(&buffer) })
        })
        .collect();
    locations.sort_by(|a, b| a.name.cmp(&b.name));
    locations
}

/// Every time zone, west to east, with the name Windows shows.
fn time_zones() -> Vec<NamedChoice> {
    let mut zones: Vec<(i32, NamedChoice)> = Vec::new();
    for index in 0.. {
        let mut zone = DYNAMIC_TIME_ZONE_INFORMATION::default();
        // SAFETY: `zone` is writable and the size the call expects.
        if unsafe { EnumDynamicTimeZoneInformation(index, &mut zone) } != 0 {
            // `ERROR_NO_MORE_ITEMS` ends the list; any other failure ends
            // what can be listed.
            break;
        }
        let id = from_wide(&zone.TimeZoneKeyName);
        let name = machine_text(&format!(r"{TIME_ZONES_KEY}\{id}"), "Display")
            .unwrap_or_else(|| id.clone());
        // The bias is minutes to add to local time for UTC, so the west
        // has the largest.
        zones.push((-zone.Bias, NamedChoice { id, name }));
    }
    zones.sort_by(|(a_bias, a), (b_bias, b)| a_bias.cmp(b_bias).then_with(|| a.name.cmp(&b.name)));
    zones.into_iter().map(|(_, zone)| zone).collect()
}

/// Everything the Time and language page picks from, as this PC has it.
pub fn region_choices() -> RegionChoices {
    RegionChoices {
        time_zones: time_zones(),
        languages: languages(),
        display_languages: display_languages(),
        keyboards: keyboards(),
        locations: locations(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Foundation::{ERROR_KEY_DELETED, ERROR_NO_MORE_ITEMS};

    #[test]
    fn a_subkey_listing_goes_on_only_after_a_name_or_one_too_long() {
        assert_eq!(after_enumeration(0), EnumerationStep::Take, "(success)");
        assert_eq!(after_enumeration(ERROR_MORE_DATA), EnumerationStep::Skip, "(more data)");
        assert_eq!(
            after_enumeration(ERROR_NO_MORE_ITEMS),
            EnumerationStep::Stop,
            "(no more items)"
        );
    }

    /// A key removed during the listing answers every index with the same
    /// error. The loop used to `continue` on it and run through all of the
    /// `u32` indices, and wrapped in a release build.
    #[test]
    fn a_subkey_listing_stops_on_an_error_that_repeats() {
        for code in [ERROR_KEY_DELETED, 5 /* access denied */, 1 /* incorrect function */] {
            assert_eq!(
                after_enumeration(code),
                EnumerationStep::Stop,
                "(RegEnumKeyExW status {code}): expected Stop | received: a step that goes on"
            );
        }
    }

    #[test]
    fn time_zones_run_west_to_east() {
        let zones = time_zones();
        let utc = zones.iter().position(|zone| zone.id == "UTC");
        let tokyo = zones.iter().position(|zone| zone.id == "Tokyo Standard Time");
        let hawaii = zones.iter().position(|zone| zone.id == "Hawaiian Standard Time");
        assert!(
            hawaii.is_some() && hawaii < utc && utc < tokyo,
            "(time zones): expected Hawaii, UTC, Tokyo in that order | received: {hawaii:?}, {utc:?}, {tokyo:?}"
        );
    }

    #[test]
    fn the_lists_hold_what_every_windows_has() {
        let choices = region_choices();
        let english = choices.language("en-US").expect("(languages): expected en-US");
        assert_eq!(
            (english.name.as_str(), english.id),
            ("English (United States)", 0x0409),
            "(en-US): expected its display name and language ID"
        );
        assert!(
            choices.keyboards.iter().any(|keyboard| keyboard.id == "00000409"),
            "(keyboards): expected the US layout, 00000409"
        );
        assert!(!choices.display_languages.is_empty(), "(display languages): expected one");
        assert!(
            choices.locations.iter().any(|location| location.id == 244),
            "(locations): expected the United States, geographical ID 244"
        );
        let names: Vec<&str> = choices.keyboards.iter().map(|k| k.name.as_str()).collect();
        assert!(names.is_sorted(), "(keyboards): expected sorted by name");
    }

    #[test]
    fn a_missing_key_or_value_reads_as_nothing() {
        assert_eq!(
            machine_text(r"SOFTWARE\SysPilot-Test\Never\Created", "Value"),
            None,
            "(missing value): expected no text"
        );
        assert!(
            machine_subkeys(r"SOFTWARE\SysPilot-Test\Never\Created").is_empty(),
            "(missing key): expected no subkeys"
        );
        assert_eq!(
            from_wide(&[0x41, 0, 0x42]),
            "A",
            "(wide text with a null): expected it cut at the null"
        );
    }

    #[test]
    fn the_subkeys_of_a_key_that_exists_are_listed_and_the_key_is_closed_after() {
        let zones = machine_subkeys(TIME_ZONES_KEY);
        assert!(
            zones.iter().any(|zone| zone == "Tokyo Standard Time"),
            "(subkeys of the time zones): expected Tokyo Standard Time | received {} names",
            zones.len()
        );
    }

    #[test]
    fn an_enumeration_callback_adds_the_name_it_is_given_to_the_list() {
        let mut names: Vec<String> = Vec::new();
        for text in ["en-US", "pt-BR", "", "日本語"] {
            let name = wide(text);
            // SAFETY: `name` is NUL-terminated and `names` is a live
            // `Vec<String>` that nothing else uses during the call.
            let kept = unsafe { collect_name(name.as_ptr(), ptr::from_mut(&mut names) as isize) };
            assert_eq!(kept, 1, "(callback for {text:?}): expected to ask for the next name");
        }
        assert_eq!(names, ["en-US", "pt-BR", "", "日本語"], "(collected names): expected each");
    }

    #[test]
    fn placeholder_language_ids_are_not_languages() {
        for id in [0, 0x0C00, 0x1000, 0x1400] {
            assert!(!is_language_id(id), "(language ID 0x{id:04X}): expected a placeholder");
        }
        assert!(is_language_id(0x0416), "(language ID 0x0416): expected Portuguese (Brazil)");
    }
}
