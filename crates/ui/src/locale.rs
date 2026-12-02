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
use syspilot_proto::win::{collect_name, from_wide, machine_subkeys, machine_text, wide};
use windows_sys::Win32::Foundation::LPARAM;
use windows_sys::Win32::Globalization::{
    EnumSystemGeoID, EnumSystemLocalesEx, EnumUILanguagesW, GEO_FRIENDLYNAME, GEOCLASS_NATION,
    GetGeoInfoW, GetLocaleInfoEx, LOCALE_SENGLISHDISPLAYNAME, LOCALE_SPECIFICDATA,
    LocaleNameToLCID, MUI_LANGUAGE_NAME,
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
    name_written(written, &buffer)
}

/// The name a `GetLocaleInfoEx` or `GetGeoInfoW` call left in `buffer`, given
/// the count of characters it reported writing, its terminator included.
/// `None` when the call failed: it reports 0 then, as it does for a name
/// longer than the buffer, and what is in the buffer is not a name.
fn name_written(written: i32, buffer: &[u16]) -> Option<String> {
    let used = usize::try_from(written).ok().filter(|used| *used > 0)?;
    Some(from_wide(buffer.get(..used)?))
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
            Some(LocationChoice { id, name: name_written(written, &buffer)? })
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
    fn the_subkeys_of_the_time_zones_are_listed() {
        let zones = machine_subkeys(TIME_ZONES_KEY);
        assert!(
            zones.iter().any(|zone| zone == "Tokyo Standard Time"),
            "(subkeys of the time zones): expected Tokyo Standard Time | received {} names",
            zones.len()
        );
    }

    #[test]
    fn a_name_the_call_wrote_is_read_up_to_its_terminator() {
        let mut buffer = [0u16; 8];
        for (slot, unit) in buffer.iter_mut().zip("Peru".encode_utf16()) {
            *slot = unit;
        }
        // Four characters and the terminator.
        assert_eq!(name_written(5, &buffer).as_deref(), Some("Peru"), "(written 5)");
        // Leftovers past the terminator are not part of the name.
        buffer[5] = u16::from(b'x');
        assert_eq!(name_written(5, &buffer).as_deref(), Some("Peru"), "(written 5, junk after)");
    }

    /// A call whose name doesn't fit reports 0 and may leave the start of it
    /// in the buffer: that is a failure, not a short name.
    #[test]
    fn a_call_that_wrote_nothing_has_no_name() {
        let mut buffer = [u16::from(b'a'); 8];
        assert_eq!(name_written(0, &buffer), None, "(written 0, buffer holding a partial name)");
        assert_eq!(name_written(-1, &buffer), None, "(written -1)");
        // A count past the buffer can't be true; it is no name either.
        assert_eq!(name_written(9, &buffer), None, "(written 9 of a buffer of 8)");
        buffer.fill(0);
        assert_eq!(name_written(0, &buffer), None, "(written 0, empty buffer)");
    }

    /// The real failure: a buffer too small for the name.
    #[test]
    fn a_name_longer_than_the_buffer_has_no_name() {
        let tag = wide("en-US");
        let mut buffer = [0u16; 4];
        // SAFETY: `tag` is NUL-terminated; `buffer` is valid for writes of the
        // length passed.
        let written = unsafe {
            GetLocaleInfoEx(
                tag.as_ptr(),
                LOCALE_SENGLISHDISPLAYNAME,
                buffer.as_mut_ptr(),
                buffer.len() as i32,
            )
        };
        assert_eq!(
            (written, name_written(written, &buffer)),
            (0, None),
            "(en-US English name in 4 characters): expected Windows to report 0 and no name"
        );
    }

    #[test]
    fn placeholder_language_ids_are_not_languages() {
        for id in [0, 0x0C00, 0x1000, 0x1400] {
            assert!(!is_language_id(id), "(language ID 0x{id:04X}): expected a placeholder");
        }
        assert!(is_language_id(0x0416), "(language ID 0x0416): expected Portuguese (Brazil)");
    }
}
