//! The texts of the built-in tweak catalog (`catalog/tweaks/`), in English and
//! in the other languages.
//!
//! The service carries the catalog without its descriptions (decision 100).
//! The app and the command line fill them in from [`english`]. The app overlays
//! `title`, `summary` and, where the English entry has them, `risk` and
//! `side-effects` from the files in `catalog/translations/<tag>/`, leaving
//! `detail` (policy paths, registry values) in English. The same files
//! translate the section headings that group entries on a page.

use std::collections::HashMap;
use std::sync::OnceLock;

use serde::Deserialize;
use syspilot_proto::catalog::Catalog;

use crate::Language;

/// The files of the built-in catalog, in the order their categories are shown.
const ENGLISH_FILES: [&str; 9] = [
    include_str!("../../../catalog/tweaks/performance.toml"),
    include_str!("../../../catalog/tweaks/power.toml"),
    include_str!("../../../catalog/tweaks/privacy.toml"),
    include_str!("../../../catalog/tweaks/security.toml"),
    include_str!("../../../catalog/tweaks/updates.toml"),
    include_str!("../../../catalog/tweaks/reliability.toml"),
    include_str!("../../../catalog/tweaks/other.toml"),
    include_str!("../../../catalog/tweaks/edge.toml"),
    include_str!("../../../catalog/tweaks/region.toml"),
];

/// The built-in catalog with its texts, parsed on first use. The build of the
/// service checks the same files; one that doesn't parse leaves this empty,
/// which the tests fail on first.
pub fn english() -> &'static Catalog {
    static ENGLISH: OnceLock<Catalog> = OnceLock::new();
    ENGLISH.get_or_init(|| Catalog::parse_all(ENGLISH_FILES).unwrap_or_default())
}

/// Translated display fields of one built-in tweak.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TweakText {
    /// Translated tweak title.
    pub title: String,
    /// Translated plain-language summary.
    pub summary: String,
    /// Translated risk explanation, present when the English tweak carries one.
    pub risk: Option<String>,
    /// Translated side effects, present when the English tweak lists some.
    pub side_effects: Option<String>,
    /// Translated choices, by their key.
    pub choices: HashMap<String, ChoiceText>,
}

/// Translated display fields of one choice of a tweak.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChoiceText {
    /// Translated name of the choice.
    pub label: String,
    /// Translated text on what the choice does.
    pub effect: String,
    /// Translated risk, present when the English choice carries one.
    pub risk: Option<String>,
}

/// One `[[tweak]]` table in a translation overlay file. Unknown keys are
/// refused, so a misspelt field fails the coverage test instead of leaving
/// its English text on screen.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OverlayEntry {
    id: String,
    title: String,
    summary: String,
    #[serde(default)]
    risk: Option<String>,
    #[serde(default, rename = "side-effects")]
    side_effects: Option<String>,
    #[serde(default, rename = "choice")]
    choices: Vec<OverlayChoice>,
}

/// One `[[tweak.choice]]` table in a translation overlay file.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OverlayChoice {
    key: String,
    label: String,
    effect: String,
    #[serde(default)]
    risk: Option<String>,
}

/// Top-level shape of a translation overlay file.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OverlayFile {
    /// Section headings of the catalog file, English to translated.
    #[serde(default)]
    section: HashMap<String, String>,
    #[serde(default)]
    tweak: Vec<OverlayEntry>,
}

/// One language's translations of the built-in catalog.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Overlay {
    /// Translated entries, by tweak ID.
    pub tweaks: HashMap<String, TweakText>,
    /// Translated section headings, by English heading.
    pub sections: HashMap<String, String>,
}

/// The overlay files of the language whose folder under
/// `catalog/translations/` is `$tag`, one per catalog file.
macro_rules! overlay_files {
    ($tag:literal) => {
        [
            (
                "edge.toml",
                include_str!(concat!("../../../catalog/translations/", $tag, "/edge.toml")),
            ),
            (
                "other.toml",
                include_str!(concat!("../../../catalog/translations/", $tag, "/other.toml")),
            ),
            (
                "performance.toml",
                include_str!(concat!("../../../catalog/translations/", $tag, "/performance.toml")),
            ),
            (
                "power.toml",
                include_str!(concat!("../../../catalog/translations/", $tag, "/power.toml")),
            ),
            (
                "privacy.toml",
                include_str!(concat!("../../../catalog/translations/", $tag, "/privacy.toml")),
            ),
            (
                "region.toml",
                include_str!(concat!("../../../catalog/translations/", $tag, "/region.toml")),
            ),
            (
                "reliability.toml",
                include_str!(concat!("../../../catalog/translations/", $tag, "/reliability.toml")),
            ),
            (
                "security.toml",
                include_str!(concat!("../../../catalog/translations/", $tag, "/security.toml")),
            ),
            (
                "updates.toml",
                include_str!(concat!("../../../catalog/translations/", $tag, "/updates.toml")),
            ),
        ]
    };
}

/// The embedded overlay files of `language`, or `None` for English.
fn files(language: Language) -> Option<[(&'static str, &'static str); 9]> {
    match language {
        Language::English => None,
        Language::PortugueseBrazil => Some(overlay_files!("pt-br")),
        Language::Spanish => Some(overlay_files!("es")),
        Language::French => Some(overlay_files!("fr")),
    }
}

/// Parses a set of `(file_name, toml_text)` overlay files. Returns an error
/// naming the file and the offending ID or heading if a file fails to parse
/// or repeats one.
pub fn parse_overlay(files: &[(&str, &str)]) -> Result<Overlay, String> {
    let mut overlay = Overlay::default();
    for &(file, text) in files {
        let parsed: OverlayFile = toml::from_str(text).map_err(|error| {
            format!("(catalog overlay {file}): expected valid TOML | received: {error}")
        })?;
        for (english, translated) in parsed.section {
            if overlay.sections.insert(english.clone(), translated).is_some() {
                return Err(format!(
                    "(catalog overlay {file}): expected unique section | received duplicate: {english}"
                ));
            }
        }
        for entry in parsed.tweak {
            let id = entry.id;
            let mut choices = HashMap::new();
            for OverlayChoice { key, label, effect, risk } in entry.choices {
                let text = ChoiceText { label, effect, risk };
                if choices.insert(key.clone(), text).is_some() {
                    return Err(format!(
                        "(catalog overlay {file}): expected unique choices of {id} | received duplicate: {key}"
                    ));
                }
            }
            let text = TweakText {
                title: entry.title,
                summary: entry.summary,
                risk: entry.risk,
                side_effects: entry.side_effects,
                choices,
            };
            if overlay.tweaks.insert(id.clone(), text).is_some() {
                return Err(format!(
                    "(catalog overlay {file}): expected unique tweak id | received duplicate: {id}"
                ));
            }
        }
    }
    Ok(overlay)
}

/// The parsed overlay of `language`, cached after first access. `None` for
/// [`Language::English`], the catalog's own language. A file that doesn't
/// parse leaves the overlay empty, so the English text shows; the
/// `catalog_translations` test fails on it first.
fn cached_overlay(language: Language) -> Option<&'static Overlay> {
    static OVERLAYS: [OnceLock<Overlay>; Language::ALL.len()] =
        [const { OnceLock::new() }; Language::ALL.len()];
    let slot = Language::ALL.iter().position(|&each| each == language)?;
    let files = files(language)?;
    Some(OVERLAYS[slot].get_or_init(|| parse_overlay(&files).unwrap_or_default()))
}

/// Looks up the translated text for built-in tweak `id` in `language`.
/// Returns `None` for [`Language::English`] (the catalog's own source
/// language) or when no translation exists for `id`.
pub fn tweak(language: Language, id: &str) -> Option<&'static TweakText> {
    cached_overlay(language)?.tweaks.get(id)
}

/// Looks up the translated section heading `english` in `language`, or
/// `None` for English or a heading the overlay lacks.
pub fn section(language: Language, english: &str) -> Option<&'static str> {
    cached_overlay(language)?.sections.get(english).map(String::as_str)
}

/// Returns the full embedded overlay for `language`, if that language has one.
/// Used by integration tests to verify complete coverage against the built-in
/// catalog.
pub fn overlay_for(language: Language) -> Result<Option<Overlay>, String> {
    files(language).map(|files| parse_overlay(&files)).transpose()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_ids_are_rejected_with_file_and_id() {
        let bad = [
            (
                "a.toml",
                "[[tweak]]\nid = \"privacy.advertising-id\"\ntitle = \"A\"\nsummary = \"B\"\n",
            ),
            (
                "b.toml",
                "[[tweak]]\nid = \"privacy.advertising-id\"\ntitle = \"C\"\nsummary = \"D\"\n",
            ),
        ];
        let error = parse_overlay(&bad).unwrap_err();
        assert!(
            error.contains("b.toml") && error.contains("privacy.advertising-id"),
            "(duplicate id): expected file and id in error | received: {error}"
        );
    }

    #[test]
    fn choices_are_read_by_key_and_a_key_twice_is_refused() {
        let choice = "[[tweak.choice]]\nkey = \"off\"\nlabel = \"C\"\neffect = \"D\"\n";
        let entry =
            format!("[[tweak]]\nid = \"other.x\"\ntitle = \"A\"\nsummary = \"B\"\n{choice}");
        let overlay = parse_overlay(&[("a.toml", &entry)]).unwrap();
        let expected = ChoiceText { label: "C".into(), effect: "D".into(), risk: None };
        assert_eq!(overlay.tweaks["other.x"].choices.get("off"), Some(&expected));

        let twice = format!("{entry}{choice}");
        let error = parse_overlay(&[("a.toml", &twice)]).unwrap_err();
        assert!(
            error.contains("other.x") && error.contains("duplicate: off"),
            "(a choice twice): expected the entry and the key in the error | received: {error}"
        );
    }

    #[test]
    fn an_unknown_key_is_refused_with_the_file() {
        let misspelt = [(
            "a.toml",
            "[[tweak]]
id = \"privacy.advertising-id\"
title = \"A\"
summary = \"B\"
side_effects = \"C\"
",
        )];
        let error = parse_overlay(&misspelt).unwrap_err();
        assert!(
            error.contains("a.toml") && error.contains("side_effects"),
            "(misspelt key): expected the file and the key in the error | received: {error}"
        );
    }

    #[test]
    fn english_uses_source_catalog_directly() {
        assert_eq!(tweak(Language::English, "privacy.advertising-id"), None);
        assert!(tweak(Language::PortugueseBrazil, "privacy.advertising-id").is_some());
        assert_eq!(section(Language::English, "Search"), None);
        assert_eq!(section(Language::PortugueseBrazil, "Search"), Some("Pesquisa"));
    }

    #[test]
    fn a_section_in_two_files_is_refused_with_the_heading() {
        let twice = [
            (
                "a.toml",
                "[section]
\"Search\" = \"A\"
",
            ),
            (
                "b.toml",
                "[section]
\"Search\" = \"B\"
",
            ),
        ];
        let error = parse_overlay(&twice).unwrap_err();
        assert!(
            error.contains("b.toml") && error.contains("Search"),
            "(duplicate section): expected the file and the heading in the error | received: {error}"
        );
    }
}
