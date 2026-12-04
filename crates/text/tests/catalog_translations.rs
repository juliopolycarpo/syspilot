//! Verifies that every built-in catalog translation overlay matches
//! `catalog/tweaks/*.toml` one-for-one: no missing tweaks, no stale IDs, no
//! empty strings, and `risk` translated whenever the English tweak has one.

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

use syspilot_proto::catalog::Catalog;
use syspilot_text::Language;
use syspilot_text::catalog::{TweakText, overlay_for};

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

#[test]
fn pt_br_overlay_covers_every_builtin_tweak_and_nothing_else() {
    let catalog = load_builtin_catalog();
    assert!(!catalog.tweaks.is_empty(), "(built-in catalog): expected at least one tweak");

    let overlay = overlay_for(Language::PortugueseBrazil)
        .expect("(pt-BR overlay): expected valid TOML with unique IDs")
        .expect("(pt-BR overlay): expected an overlay map");

    let catalog_ids: BTreeSet<&str> = catalog.tweaks.iter().map(|t| t.id.as_str()).collect();
    let overlay_ids: BTreeSet<&str> = overlay.keys().map(String::as_str).collect();

    let missing: Vec<&str> = catalog_ids.difference(&overlay_ids).copied().collect();
    assert!(
        missing.is_empty(),
        "(pt-BR catalog overlay): expected every tweak translated | missing: {missing:?}"
    );

    let extra: Vec<&str> = overlay_ids.difference(&catalog_ids).copied().collect();
    assert!(
        extra.is_empty(),
        "(pt-BR catalog overlay): expected no unknown tweak IDs | extra: {extra:?}"
    );

    let mut problems = Vec::new();
    for tweak in &catalog.tweaks {
        let Some(TweakText { title, summary, risk }) = overlay.get(tweak.id.as_str()) else {
            continue;
        };
        if title.trim().is_empty() {
            problems.push(format!("({}): expected non-empty PT-BR title", tweak.id));
        }
        if summary.trim().is_empty() {
            problems.push(format!("({}): expected non-empty PT-BR summary", tweak.id));
        }
        if title == &tweak.title {
            problems.push(format!(
                "({}): expected translated PT-BR title | received English: {title:?}",
                tweak.id
            ));
        }
        if summary == &tweak.summary {
            problems.push(format!(
                "({}): expected translated PT-BR summary | received English: {summary:?}",
                tweak.id
            ));
        }
        match (&tweak.risk, risk) {
            (Some(en_risk), None) => {
                problems.push(format!(
                    "({}): expected PT-BR risk for weakening tweak | received: None",
                    tweak.id
                ));
                let _ = en_risk;
            }
            (Some(en_risk), Some(pt_risk)) if pt_risk.trim().is_empty() || pt_risk == en_risk => {
                problems.push(format!(
                    "({}): expected translated PT-BR risk | received: {pt_risk:?}",
                    tweak.id
                ));
            }
            (None, Some(_)) => {
                problems.push(format!(
                    "({}): expected no PT-BR risk (English tweak has none) | received: Some",
                    tweak.id
                ));
            }
            _ => {}
        }
    }
    assert!(
        problems.is_empty(),
        "(pt-BR catalog overlay): expected every field translated:\n{}",
        problems.join("\n")
    );
}
