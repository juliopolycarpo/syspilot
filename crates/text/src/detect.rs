//! Reading Windows' preferred UI languages and picking the first one
//! SysPilot supports.

use std::ptr;

use windows_sys::Win32::Globalization::{GetUserPreferredUILanguages, MUI_LANGUAGE_NAME};

use crate::Language;

/// Splits a Win32 double-NUL-terminated UTF-16 list (`MULTI_SZ`) into strings.
/// Stops at the first empty entry (the double NUL), ignoring any trailing
/// buffer contents.
fn parse_multi_sz(units: &[u16]) -> Vec<String> {
    let mut tags = Vec::new();
    for slice in units.split(|&unit| unit == 0) {
        if slice.is_empty() {
            break;
        }
        tags.push(String::from_utf16_lossy(slice));
    }
    tags
}

/// The current user's preferred Windows UI languages, in preference order
/// (`GetUserPreferredUILanguages` with `MUI_LANGUAGE_NAME`), e.g.
/// `["pt-BR", "en-US"]`. Empty if Windows reports an error.
pub fn windows_ui_languages() -> Vec<String> {
    let mut count: u32 = 0;
    let mut len: u32 = 0;
    // SAFETY: passing a null buffer queries the required length in UTF-16
    // units; `count` and `len` are valid writable pointers.
    let ok = unsafe {
        GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, ptr::null_mut(), &mut len)
    };
    if ok == 0 || len == 0 {
        return Vec::new();
    }
    let mut buffer = vec![0u16; len as usize];
    // SAFETY: `buffer` has `len` writable UTF-16 units as reported by the
    // first call; `count` and `len` are valid writable pointers.
    let ok = unsafe {
        GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, buffer.as_mut_ptr(), &mut len)
    };
    if ok == 0 {
        return Vec::new();
    }
    let used = (len as usize).min(buffer.len());
    parse_multi_sz(&buffer[..used])
}

/// Maps one Windows BCP-47 UI language tag to a supported [`Language`], or
/// `None` when the tag names a language SysPilot isn't translated into.
/// Every regional variant of a language matches it: `pt-PT` takes Brazilian
/// Portuguese and `es-MX` neutral Spanish, which read better to their users
/// than English.
pub fn match_tag(tag: &str) -> Option<Language> {
    let lower = tag.trim().to_ascii_lowercase();
    let primary = lower.split('-').next().unwrap_or_default();
    match primary {
        "en" => Some(Language::English),
        "pt" => Some(Language::PortugueseBrazil),
        "es" => Some(Language::Spanish),
        "fr" => Some(Language::French),
        _ => None,
    }
}

/// Picks the first supported language in `tags`, falling back to
/// [`Language::English`] when none match or the list is empty.
pub fn choose(tags: &[String]) -> Language {
    tags.iter().find_map(|tag| match_tag(tag)).unwrap_or(Language::English)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn multi_sz(items: &[&str]) -> Vec<u16> {
        let mut units = Vec::new();
        for item in items {
            units.extend(item.encode_utf16());
            units.push(0);
        }
        units.push(0);
        units
    }

    #[test]
    fn multi_sz_parses_each_entry_and_stops_at_double_nul() {
        let mut buffer = multi_sz(&["pt-BR", "en-US"]);
        buffer.extend("fr-FR".encode_utf16());
        buffer.push(0);
        assert_eq!(parse_multi_sz(&buffer), ["pt-BR", "en-US"]);
        assert!(parse_multi_sz(&[]).is_empty(), "(empty slice): expected no tags");
        assert!(parse_multi_sz(&[0]).is_empty(), "(single NUL): expected no tags");
        assert!(parse_multi_sz(&[0, 0]).is_empty(), "(double NUL): expected no tags");
    }

    #[test]
    fn matching_tags_recognise_every_language_case_insensitively() {
        for (language, tags) in [
            (Language::English, ["en", "en-US", "en-GB", "EN-AU", " en-us "]),
            (Language::PortugueseBrazil, ["pt", "pt-BR", "pt-PT", "PT-BR", " pt-br "]),
            (Language::Spanish, ["es", "es-ES", "es-MX", "ES-419", " es-ar "]),
            (Language::French, ["fr", "fr-FR", "fr-CA", "FR-BE", " fr-ch "]),
        ] {
            for tag in tags {
                assert_eq!(
                    match_tag(tag),
                    Some(language),
                    "({tag:?}): expected {language:?} | received another"
                );
            }
        }
        for tag in ["", "de-DE", "it", "english", "portuguese", "esperanto", "fra"] {
            assert_eq!(match_tag(tag), None, "({tag:?}): expected unsupported");
        }
    }

    #[test]
    fn choose_picks_the_first_supported_language_or_falls_back_to_english() {
        let list = |tags: &[&str]| tags.iter().map(|&tag| tag.to_owned()).collect::<Vec<_>>();
        assert_eq!(choose(&list(&["pt-BR", "en-US"])), Language::PortugueseBrazil);
        assert_eq!(choose(&list(&["en-US", "pt-BR"])), Language::English);
        assert_eq!(choose(&list(&["de-DE", "pt-BR", "en-US"])), Language::PortugueseBrazil);
        assert_eq!(choose(&list(&["fr-FR", "pt-BR", "en-US"])), Language::French);
        assert_eq!(choose(&list(&["es-MX", "en-US"])), Language::Spanish);
        assert_eq!(choose(&list(&["ja-JP", "de-DE"])), Language::English);
        assert_eq!(choose(&[]), Language::English);
    }

    #[test]
    fn windows_reports_at_least_one_preferred_ui_language() {
        let tags = windows_ui_languages();
        assert!(
            !tags.is_empty() && tags.iter().all(|tag| !tag.is_empty()),
            "(GetUserPreferredUILanguages): expected at least one non-empty tag | received: {tags:?}"
        );
    }
}
