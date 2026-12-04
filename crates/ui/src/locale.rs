//! The lists the Time and language page picks from: time zones, languages,
//! display languages, keyboard layouts and countries.
//!
//! Reading them needs no privilege, so the app reads them itself rather
//! than asking the service, which keeps them out of the service's size and
//! memory budget. They are read once, when the page is first opened.
//!
//! Every name is the one Windows Settings shows, in Windows' display
//! language, and every list is in the order Windows sorts that language.
//! Windows has no names in the app's own language unless that language is
//! installed, so the names follow Windows rather than the app.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::ptr;

use syspilot_proto::region::{
    LanguageChoice, LocationChoice, NamedChoice, RegionChoices, validate_tag,
};
use syspilot_proto::win::{
    collect_name, from_wide, machine_subkeys, machine_text, time_zones as time_zones_listed,
    ui_languages, wide,
};
use syspilot_text::Language;
use windows_sys::Win32::Foundation::LPARAM;
use windows_sys::Win32::Globalization::{
    CSTR_EQUAL, CSTR_GREATER_THAN, CSTR_LESS_THAN, CompareStringEx, EnumSystemGeoID,
    EnumSystemLocalesEx, GEO_FRIENDLYNAME, GEOCLASS_NATION, GetGeoInfoW, GetLocaleInfoEx,
    LINGUISTIC_IGNORECASE, LOCALE_SDECIMAL, LOCALE_SLOCALIZEDDISPLAYNAME, LOCALE_SPECIFICDATA,
    LocaleNameToLCID,
};
use windows_sys::Win32::UI::Shell::SHLoadIndirectString;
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

/// A locale's name in Windows' display language, such as "Portuguese
/// (Brazil)" or "Português (Brasil)", or `None` when Windows has none.
fn display_name(tag: &str) -> Option<String> {
    let tag_w = wide(tag);
    let mut buffer = [0u16; 256];
    // SAFETY: `tag_w` is NUL-terminated; `buffer` is valid for writes of
    // the length passed.
    let written = unsafe {
        GetLocaleInfoEx(
            tag_w.as_ptr(),
            LOCALE_SLOCALIZEDDISPLAYNAME,
            buffer.as_mut_ptr(),
            buffer.len() as i32,
        )
    };
    name_written(written, &buffer)
}

/// The text an indirect string such as `@tzres.dll,-40` stands for, in
/// Windows' display language, or `None` when it doesn't resolve.
fn indirect_text(source: &str) -> Option<String> {
    let source_w = wide(source);
    let mut buffer = [0u16; 256];
    // SAFETY: `source_w` is NUL-terminated; `buffer` is valid for writes of
    // the length passed; the reserved pointer must be null.
    let result = unsafe {
        SHLoadIndirectString(
            source_w.as_ptr(),
            buffer.as_mut_ptr(),
            buffer.len() as u32,
            ptr::null(),
        )
    };
    let text = from_wide(&buffer);
    (result >= 0 && !text.is_empty()).then_some(text)
}

/// The name under `key` that Windows Settings shows: the indirect string in
/// `indirect`, resolved, or else the plain text in `plain`, which holds the
/// name in the language Windows was installed in.
fn shown_name(key: &str, indirect: &str, plain: &str) -> Option<String> {
    machine_text(key, indirect)
        .and_then(|source| indirect_text(&source))
        .or_else(|| machine_text(key, plain))
}

/// How Windows orders `a` and `b` in the user's language, ignoring case:
/// "África" before "Brasil", where byte order puts it after "Zâmbia".
fn collate(a: &str, b: &str) -> Ordering {
    let (a_w, b_w) = (wide(a), wide(b));
    // SAFETY: both strings are NUL-terminated and the lengths of -1 say so;
    // a null locale name is the user's; the other pointers may be null.
    let result = unsafe {
        CompareStringEx(
            ptr::null(),
            LINGUISTIC_IGNORECASE,
            a_w.as_ptr(),
            -1,
            b_w.as_ptr(),
            -1,
            ptr::null(),
            ptr::null(),
            0,
        )
    };
    match result {
        CSTR_LESS_THAN => Ordering::Less,
        CSTR_EQUAL => Ordering::Equal,
        CSTR_GREATER_THAN => Ordering::Greater,
        // The call failed: fall back to the order of the characters.
        _ => a.cmp(b),
    }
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
            let name = display_name(&tag)?;
            is_language_id(id).then_some(LanguageChoice { tag, name, id })
        })
        .collect();
    languages.sort_by(|a, b| collate(&a.name, &b.name).then_with(|| a.tag.cmp(&b.tag)));
    languages.dedup_by(|a, b| a.tag.eq_ignore_ascii_case(&b.tag));
    languages
}

/// The tags of the display languages installed.
fn display_languages() -> Vec<String> {
    let mut tags = ui_languages();
    tags.retain(|tag| validate_tag("display-language", tag).is_ok());
    tags
}

/// Every keyboard layout, by name.
fn keyboards() -> Vec<NamedChoice> {
    let mut keyboards: Vec<NamedChoice> = machine_subkeys(KEYBOARD_LAYOUTS_KEY)
        .into_iter()
        .filter(|id| id.len() == 8 && id.bytes().all(|b| b.is_ascii_hexdigit()))
        .filter_map(|id| {
            let key = format!(r"{KEYBOARD_LAYOUTS_KEY}\{id}");
            let name = shown_name(&key, "Layout Display Name", "Layout Text")?;
            Some(NamedChoice { id: id.to_ascii_uppercase(), name })
        })
        .collect();
    keyboards.sort_by(|a, b| collate(&a.name, &b.name).then_with(|| a.id.cmp(&b.id)));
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
    locations.sort_by(|a, b| collate(&a.name, &b.name));
    locations
}

/// Every time zone, west to east, with the name Windows shows.
fn time_zones() -> Vec<NamedChoice> {
    let mut zones: Vec<(i32, NamedChoice)> = time_zones_listed()
        .into_iter()
        .map(|zone| {
            let id = from_wide(&zone.TimeZoneKeyName);
            let name = shown_name(&format!(r"{TIME_ZONES_KEY}\{id}"), "MUI_Display", "Display")
                .unwrap_or_else(|| id.clone());
            // The bias is minutes to add to local time for UTC, so the west
            // has the largest.
            (-zone.Bias, NamedChoice { id, name })
        })
        .collect();
    zones.sort_by(|(a_bias, a), (b_bias, b)| {
        a_bias.cmp(b_bias).then_with(|| collate(&a.name, &b.name))
    });
    zones.into_iter().map(|(_, zone)| zone).collect()
}

/// The decimal separator of the user's regional format, such as `,` for
/// Portuguese (Brazil), or `None` when Windows doesn't say or says more
/// than one character.
pub fn decimal_separator() -> Option<char> {
    let mut buffer = [0u16; 8];
    // SAFETY: a null locale name is the user's; `buffer` is valid for
    // writes of the length passed.
    let written = unsafe {
        GetLocaleInfoEx(ptr::null(), LOCALE_SDECIMAL, buffer.as_mut_ptr(), buffer.len() as i32)
    };
    let text = name_written(written, &buffer)?;
    let mut characters = text.chars();
    let separator = characters.next()?;
    characters.next().is_none().then_some(separator)
}

/// Windows' own message for the Win32 error `code`, in `language` when its
/// language pack is installed and in Windows' language otherwise, without
/// the line break Windows ends it with. `None` for a code Windows has no
/// message for.
pub fn system_message(code: u32, language: Language) -> Option<String> {
    use windows_sys::Win32::System::Diagnostics::Debug::{
        FORMAT_MESSAGE_FROM_SYSTEM, FORMAT_MESSAGE_IGNORE_INSERTS, FormatMessageW,
    };
    let wanted: u32 = match language {
        Language::English => 0x0409,
        Language::PortugueseBrazil => 0x0416,
        Language::Spanish => 0x0C0A,
        Language::French => 0x040C,
    };
    let mut buffer = [0u16; 1024];
    // Windows' language (0) when the app's isn't installed: its message is
    // still better than none.
    for language_id in [wanted, 0] {
        // SAFETY: no source or arguments are read (FROM_SYSTEM with
        // IGNORE_INSERTS); `buffer` is valid for writes of the length passed.
        let written = unsafe {
            FormatMessageW(
                FORMAT_MESSAGE_FROM_SYSTEM | FORMAT_MESSAGE_IGNORE_INSERTS,
                ptr::null(),
                code,
                language_id,
                buffer.as_mut_ptr(),
                buffer.len() as u32,
                ptr::null(),
            )
        };
        if written > 0 {
            let text = String::from_utf16_lossy(&buffer[..written as usize]);
            return Some(text.trim().to_owned()).filter(|text| !text.is_empty());
        }
    }
    None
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
    fn windows_has_a_message_for_access_denied_and_none_for_a_code_it_lacks() {
        for language in Language::ALL {
            let denied = system_message(5, language);
            assert!(
                denied.as_deref().is_some_and(|text| !text.ends_with('\n') && !text.is_empty()),
                "({language:?} error 5): expected Windows' message, trimmed | received: {denied:?}"
            );
        }
        let unknown = system_message(0x2FFF_FFFF, Language::English);
        assert_eq!(unknown, None, "(code 0x2FFFFFFF): expected no message | received: {unknown:?}");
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
            (Some(english.name.clone()), english.id),
            (display_name("en-US"), 0x0409),
            "(en-US): expected its name in Windows' display language and its language ID"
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
        assert!(
            names.is_sorted_by(|a, b| collate(a, b) != Ordering::Greater),
            "(keyboards): expected sorted by name as Windows sorts"
        );
        assert!(
            choices.keyboards.iter().all(|keyboard| !keyboard.name.starts_with('@')),
            "(keyboards): expected every indirect name resolved"
        );
    }

    #[test]
    fn names_sort_as_windows_sorts_them() {
        for (a, b) in [("África do Sul", "Zâmbia"), ("brasil", "Chile"), ("Éire", "France")] {
            assert_eq!(
                collate(a, b),
                Ordering::Less,
                "(collate {a:?}, {b:?}): expected {a:?} first | received: {b:?} first or equal"
            );
        }
        assert_eq!(
            collate("Peru", "peru"),
            Ordering::Equal,
            "(collate, case only): expected equal"
        );
    }

    #[test]
    fn an_indirect_name_resolves_and_a_missing_module_does_not() {
        // Every Windows names its UTC zone indirectly, from tzres.dll, as
        // "(UTC) Coordinated Universal Time" in its own language.
        let key = format!(r"{TIME_ZONES_KEY}\UTC");
        let source = machine_text(&key, "MUI_Display");
        let utc = source.as_deref().and_then(indirect_text);
        assert!(
            utc.as_ref().is_some_and(|name| name.contains("UTC")),
            "({source:?}): expected the UTC zone's name | received: {utc:?}"
        );
        assert_eq!(indirect_text("@no-such-file.dll,-1"), None, "(missing module)");
        let zone = shown_name(&key, "MUI_Display", "Display");
        assert!(
            zone.as_ref().is_some_and(|name| !name.starts_with('@')),
            "(UTC time zone): expected a resolved name | received: {zone:?}"
        );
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
                LOCALE_SLOCALIZEDDISPLAYNAME,
                buffer.as_mut_ptr(),
                buffer.len() as i32,
            )
        };
        assert_eq!(
            (written, name_written(written, &buffer)),
            (0, None),
            "(en-US name in 4 characters): expected Windows to report 0 and no name"
        );
    }

    #[test]
    fn the_regional_format_has_one_decimal_separator() {
        let separator = decimal_separator();
        assert!(
            separator.is_some_and(|separator| !separator.is_alphanumeric()),
            "(LOCALE_SDECIMAL): expected one character that is not a digit | received: {separator:?}"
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
