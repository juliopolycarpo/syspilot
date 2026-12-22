//! Verifies that every built-in catalog translation overlay matches
//! `catalog/tweaks/*.toml` one-for-one: no missing tweaks, no stale IDs, no
//! empty strings, `risk` and `side-effects` translated exactly where the
//! English tweak has them, and every section heading translated.

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

use syspilot_proto::catalog::{Catalog, Tweak};
use syspilot_text::Language;
use syspilot_text::catalog::{TweakText, english, overlay_for};

fn load_builtin_catalog() -> Catalog {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../catalog/tweaks");
    let mut files = Vec::new();
    for entry in fs::read_dir(&dir).expect("(catalog/tweaks): expected directory") {
        let path = entry.expect("(catalog/tweaks entry)").path();
        if path.extension().and_then(|ext| ext.to_str()) == Some("toml") {
            let name = path
                .file_name()
                .expect("(catalog file): expected file name")
                .to_string_lossy()
                .into_owned();
            let text = fs::read_to_string(&path).expect("(catalog file): expected UTF-8");
            files.push((name, text));
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let texts: Vec<&str> = files.iter().map(|(_, text)| text.as_str()).collect();
    Catalog::parse_all(&texts).expect("(built-in catalog): expected valid catalog")
}

/// Checks one optional field: translated exactly when the English tweak has
/// it, and never left in English.
fn check_optional(
    problems: &mut Vec<String>,
    tag: &str,
    id: &str,
    field: &str,
    english: Option<&str>,
    translated: Option<&str>,
) {
    match (english, translated) {
        (Some(_), None) => {
            problems.push(format!("({tag} {id}): expected a translated {field} | received: none"));
        }
        (Some(english), Some(translated))
            if translated.trim().is_empty() || translated == english =>
        {
            problems.push(format!(
                "({tag} {id}): expected a translated {field} | received: {translated:?}"
            ));
        }
        (None, Some(_)) => problems.push(format!(
            "({tag} {id}): expected no {field}, as the English tweak has none | received: one"
        )),
        _ => {}
    }
}

/// Every problem of one tweak's translation.
fn check_tweak(problems: &mut Vec<String>, tag: &str, tweak: &Tweak, text: &TweakText) {
    let id = tweak.id.as_str();
    for (field, english, translated) in
        [("title", &tweak.title, &text.title), ("summary", &tweak.summary, &text.summary)]
    {
        if translated.trim().is_empty() || translated == english {
            problems.push(format!(
                "({tag} {id}): expected a translated {field} | received: {translated:?}"
            ));
        }
    }
    check_optional(problems, tag, id, "risk", tweak.risk.as_deref(), text.risk.as_deref());
    let side_effects = Some(tweak.side_effects.as_str()).filter(|text| !text.is_empty());
    check_optional(problems, tag, id, "side-effects", side_effects, text.side_effects.as_deref());
    for choice in &tweak.choices {
        let id = format!("{id} choice {}", choice.key);
        let Some(text) = text.choices.get(&choice.key) else {
            problems.push(format!("({tag} {id}): expected a translation | received: none"));
            continue;
        };
        // A label may be the same word in two languages, such as "Normal".
        if text.label.trim().is_empty() {
            problems.push(format!("({tag} {id}): expected a translated label | received: none"));
        }
        let effect = Some(text.effect.as_str());
        check_optional(problems, tag, &id, "effect", Some(&choice.effect), effect);
        check_optional(problems, tag, &id, "risk", choice.risk.as_deref(), text.risk.as_deref());
    }
    for extra in text.choices.keys().filter(|key| tweak.choice(key).is_none()) {
        problems.push(format!(
            "({tag} {id}): expected choices of the English tweak | received: {extra}"
        ));
    }
}

#[test]
fn every_overlay_covers_every_builtin_tweak_and_nothing_else() {
    let catalog = load_builtin_catalog();
    assert!(!catalog.tweaks.is_empty(), "(built-in catalog): expected at least one tweak");
    let catalog_ids: BTreeSet<&str> = catalog.tweaks.iter().map(|t| t.id.as_str()).collect();
    let catalog_sections: BTreeSet<&str> = catalog
        .tweaks
        .iter()
        .map(|t| t.section.as_str())
        .filter(|section| !section.is_empty())
        .collect();

    let mut problems = Vec::new();
    for language in Language::ALL.into_iter().filter(|&language| language != Language::English) {
        let tag = language.tag();
        let overlay = match overlay_for(language) {
            Ok(Some(overlay)) => overlay,
            Ok(None) => {
                problems.push(format!("({tag} overlay): expected an overlay | received: none"));
                continue;
            }
            Err(error) => {
                problems.push(error);
                continue;
            }
        };
        let overlay_ids: BTreeSet<&str> = overlay.tweaks.keys().map(String::as_str).collect();
        for missing in catalog_ids.difference(&overlay_ids) {
            problems.push(format!("({tag} {missing}): expected a translation | received: none"));
        }
        for extra in overlay_ids.difference(&catalog_ids) {
            problems.push(format!(
                "({tag} {extra}): expected an ID of the built-in catalog | received: an unknown ID"
            ));
        }
        for tweak in &catalog.tweaks {
            if let Some(text) = overlay.tweaks.get(tweak.id.as_str()) {
                check_tweak(&mut problems, tag, tweak, text);
            }
        }
        let overlay_sections: BTreeSet<&str> =
            overlay.sections.keys().map(String::as_str).collect();
        for missing in catalog_sections.difference(&overlay_sections) {
            problems.push(format!(
                "({tag} section {missing:?}): expected a translation | received: none"
            ));
        }
        for extra in overlay_sections.difference(&catalog_sections) {
            problems.push(format!(
                "({tag} section {extra:?}): expected a section of the built-in catalog | received: an unknown section"
            ));
        }
        for (english, translated) in &overlay.sections {
            if translated.trim().is_empty() || translated == english {
                problems.push(format!(
                    "({tag} section {english:?}): expected a translated heading | received: {translated:?}"
                ));
            }
        }
    }
    assert!(
        problems.is_empty(),
        "(catalog overlays): expected every tweak translated in every language:\n{}",
        problems.join("\n")
    );
}

#[test]
fn the_embedded_english_catalog_has_every_file() {
    let (mut embedded, mut on_disk) = (english().clone(), load_builtin_catalog());
    // The folder is read by name, the embedded files are in display order.
    for catalog in [&mut embedded, &mut on_disk] {
        catalog.tweaks.sort_by(|a, b| a.id.cmp(&b.id));
    }
    assert_eq!(embedded.tweaks.len(), on_disk.tweaks.len(), "(entries of catalog/tweaks)");
    assert!(embedded == on_disk, "(embedded catalog): expected it to match catalog/tweaks");
}

#[test]
fn english_has_no_overlay() {
    assert!(
        matches!(overlay_for(Language::English), Ok(None)),
        "(en overlay): expected none, as the catalog is written in English"
    );
}
