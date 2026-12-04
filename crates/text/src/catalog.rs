//! Per-language overlays for the built-in tweak catalog (`catalog/tweaks/`).
//!
//! The service keeps the catalog language-neutral in English. The app overlays
//! `title`, `summary` and, where the English entry has them, `risk` and
//! `side-effects` from the files in `catalog/translations/<tag>/`, leaving
//! `detail` (policy paths, registry values) in English.

use std::collections::HashMap;
use std::sync::OnceLock;

use serde::Deserialize;

use crate::Language;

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
}

/// Top-level shape of a translation overlay file.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OverlayFile {
    #[serde(default)]
    tweak: Vec<OverlayEntry>,
}

/// Every embedded PT-BR catalog overlay file.
const PT_BR_FILES: [(&str, &str); 8] = [
    ("edge.toml", include_str!("../../../catalog/translations/pt-br/edge.toml")),
    ("other.toml", include_str!("../../../catalog/translations/pt-br/other.toml")),
    ("performance.toml", include_str!("../../../catalog/translations/pt-br/performance.toml")),
    ("power.toml", include_str!("../../../catalog/translations/pt-br/power.toml")),
    ("privacy.toml", include_str!("../../../catalog/translations/pt-br/privacy.toml")),
    ("region.toml", include_str!("../../../catalog/translations/pt-br/region.toml")),
    ("reliability.toml", include_str!("../../../catalog/translations/pt-br/reliability.toml")),
    ("security.toml", include_str!("../../../catalog/translations/pt-br/security.toml")),
];

/// Parses a set of `(file_name, toml_text)` overlay files into a map keyed by
/// tweak ID. Returns an error naming the file and offending ID if a file fails
/// to parse or contains a duplicate ID.
pub fn parse_overlay(files: &[(&str, &str)]) -> Result<HashMap<String, TweakText>, String> {
    let mut map = HashMap::new();
    for &(file, text) in files {
        let parsed: OverlayFile = toml::from_str(text).map_err(|error| {
            format!("(catalog overlay {file}): expected valid TOML | received: {error}")
        })?;
        for entry in parsed.tweak {
            let id = entry.id;
            let text = TweakText {
                title: entry.title,
                summary: entry.summary,
                risk: entry.risk,
                side_effects: entry.side_effects,
            };
            if map.insert(id.clone(), text).is_some() {
                return Err(format!(
                    "(catalog overlay {file}): expected unique tweak id | received duplicate: {id}"
                ));
            }
        }
    }
    Ok(map)
}

/// Returns the parsed PT-BR overlay, cached after first access.
fn pt_br_overlay() -> &'static HashMap<String, TweakText> {
    static OVERLAY: OnceLock<HashMap<String, TweakText>> = OnceLock::new();
    OVERLAY.get_or_init(|| parse_overlay(&PT_BR_FILES).unwrap_or_default())
}

/// Looks up the translated text for built-in tweak `id` in `language`.
/// Returns `None` for [`Language::English`] (the catalog's own source
/// language) or when no translation exists for `id`.
pub fn tweak(language: Language, id: &str) -> Option<&'static TweakText> {
    match language {
        Language::English => None,
        Language::PortugueseBrazil => pt_br_overlay().get(id),
    }
}

/// Returns the full embedded overlay for `language`, if that language has one.
/// Used by integration tests to verify complete coverage against the built-in
/// catalog.
pub fn overlay_for(language: Language) -> Result<Option<HashMap<String, TweakText>>, String> {
    match language {
        Language::English => Ok(None),
        Language::PortugueseBrazil => parse_overlay(&PT_BR_FILES).map(Some),
    }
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
    }
}
