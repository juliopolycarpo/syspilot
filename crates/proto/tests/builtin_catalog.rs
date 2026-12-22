//! Validates the built-in tweak catalog in `catalog/tweaks/`.
//!
//! The schema checks in `Catalog::parse_all` guarantee that every entry is
//! well-formed. This file adds the editorial rules from `docs/tweak-catalog.md`:
//! sources, wording, levels and coverage. Each rule is its own test and reports
//! every offending entry, one per line, as
//! `(catalog entry "<id>"): expected <shape> | received: <value>`.
//!
//! The rule checks are plain functions over strings, so the tests at the bottom
//! can prove that each rule fires without needing a bad catalog on disk.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Display;
use std::fs;
use std::path::{Path, PathBuf};

use syspilot_proto::action::{Action, Scope};
use syspilot_proto::catalog::{Catalog, Category, Direction, Level, Reboot, Tweak};

/// Hosts a `source` URL may point to: primary Microsoft documentation only.
const ALLOWED_SOURCE_HOSTS: [&str; 7] = [
    "learn.microsoft.com",
    "support.microsoft.com",
    "devblogs.microsoft.com",
    "techcommunity.microsoft.com",
    "www.microsoft.com",
    "msrc.microsoft.com",
    "docs.microsoft.com",
];

/// Windows 11 builds an entry may require: 21H2, 22H2 and 24H2.
const ALLOWED_MIN_BUILDS: [u32; 4] = [22000, 22621, 26100, 26200];

/// Longest title that fits the list view without truncation.
const MAX_TITLE_CHARS: usize = 60;

/// Capitalized words allowed after the first word of a title: product and
/// feature names as Microsoft writes them. Everything else that is capitalized
/// is treated as Title Case. Acronyms (`SMB`, `NTLMv2`) are never flagged
/// because their second letter is also upper case. Add a word here only when
/// it is a name, not to silence a Title Case title. Keep the list in
/// alphabetical order and drop a word once no title uses it; a test checks
/// both.
const PROPER_NOUNS: &[&str] = &[
    "Acrobat",
    "App",
    "Assistance",
    "AutoPlay",
    "AutoRun",
    "Bar",
    "Bin",
    "Bluetooth",
    "Boot",
    "Click",
    "Control",
    "Copilot",
    "Cortana",
    // Customer, Experience, Improvement and Program: the CEIP, a program's name.
    "Customer",
    "Defender",
    "Desktop",
    "Device",
    "Do",
    "Downloads",
    "Edge",
    "Error",
    "Experience",
    "Explorer",
    "File",
    "Find",
    "Game",
    "Improvement",
    "Installer",
    "Manager",
    "Meltdown",
    "Microsoft",
    "Mode",
    "My",
    "Notepad",
    "Paint",
    "PowerShell",
    "Program",
    "Recall",
    "Recycle",
    "Remote",
    "Reporting",
    "Rewards",
    "Search",
    "Secure",
    "Sense",
    "Settings",
    "Smart",
    "Spectre",
    "Spotlight",
    "Start",
    "Storage",
    "Store",
    "Task",
    "Update",
    "Wi-Fi",
    "Widgets",
    "Windows",
];

/// Verbs a title must not start with: titles say "Turn on" and "Turn off".
const FORBIDDEN_TITLE_VERBS: [&str; 4] = ["Disable", "Enable", "Activate", "Deactivate"];

/// Marketing words that never belong in a title or summary.
const FORBIDDEN_WORDS: [&str; 5] = ["boost", "supercharge", "blazing", "turbo", "ultimate"];

/// Microsoft's names for a feature that contain a marketing word, lower-cased.
/// The text may name the feature as Microsoft does, so that a user finds it
/// in the product's own settings.
const FEATURE_NAMES: [&str; 2] = ["startup boost", "startupboostenabled"];

/// British spellings that never belong in a text a user reads: the catalog is
/// written in US English, as `docs/tweak-catalog.md` says.
const BRITISH_SPELLINGS: [&str; 6] =
    ["colour", "grey", "licence", "organisation", "behaviour", "customis"];

/// Detect-only entries the catalog must carry (inclusive).
const AUDIT_ENTRIES: std::ops::RangeInclusive<usize> = 5..=10;

fn catalog_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..").join("catalog").join("tweaks")
}

/// Every `*.toml` file of the catalog directory as `(file stem, text)`, sorted
/// by name so failures are stable.
fn catalog_files() -> Vec<(String, String)> {
    let dir = catalog_dir();
    let entries = fs::read_dir(&dir).unwrap_or_else(|error| {
        panic!(
            "(catalog directory {}): expected a readable directory | received: {error}",
            dir.display()
        )
    });
    let mut files: Vec<(String, String)> = entries
        .map(|entry| entry.expect("a readable directory entry").path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "toml"))
        .map(|path| {
            let stem = path.file_stem().expect("a file name").to_string_lossy().into_owned();
            let text = fs::read_to_string(&path).unwrap_or_else(|error| {
                panic!("(catalog file {}): expected UTF-8 text | received: {error}", path.display())
            });
            (stem, text)
        })
        .collect();
    files.sort();
    files
}

/// Parses the whole catalog. Each file is parsed on its own first so a syntax
/// error names the file, then all files together so duplicate IDs are caught.
fn load_catalog() -> Catalog {
    let files = catalog_files();
    for (stem, text) in &files {
        if let Err(error) = Catalog::parse(text) {
            panic!("(catalog file {stem}.toml): expected a valid catalog | received: {error}");
        }
    }
    Catalog::parse_all(files.iter().map(|(_, text)| text.as_str()))
        .unwrap_or_else(|error| panic!("(catalog): expected unique entries | received: {error}"))
}

fn category_name(category: Category) -> &'static str {
    match category {
        Category::Performance => "performance",
        Category::Power => "power",
        Category::Privacy => "privacy",
        Category::Security => "security",
        Category::Reliability => "reliability",
        Category::Other => "other",
        Category::Edge => "edge",
        Category::Region => "region",
        Category::Updates => "updates",
    }
}

/// Where Edge reads its mandatory policies, lower-cased. The Edge page
/// promises that its switches are Edge policies, and only it writes them.
const EDGE_POLICY_KEY: &str = r"software\policies\microsoft\edge";

/// Path of Edge's policy reference on learn.microsoft.com.
const EDGE_POLICY_DOCS: &str = "https://learn.microsoft.com/deployedge/";

/// An Edge entry writes Edge's machine policies only, cites Edge's policy
/// reference and is listed under a section. Any other entry leaves Edge's
/// policies alone.
fn edge_problems(tweak: &Tweak) -> Vec<String> {
    let mut found = Vec::new();
    let is_edge_policy = |action: &Action| {
        matches!(action, Action::Registry(registry)
            if registry.key.eq_ignore_ascii_case(EDGE_POLICY_KEY)
                && registry.scope == Scope::Machine)
    };
    // EdgeUpdate, a sibling key, is the updater's and not the browser's.
    let writes_edge_policy = tweak.actions.iter().any(|action| {
        matches!(action, Action::Registry(registry)
            if registry.key.to_lowercase() == EDGE_POLICY_KEY
                || registry.key.to_lowercase().starts_with(&format!("{EDGE_POLICY_KEY}\\")))
    });
    if tweak.category != Category::Edge {
        if writes_edge_policy {
            found.push(problem(&tweak.id, "Edge policies only in edge.toml", "an Edge policy"));
        }
        return found;
    }
    for action in tweak.actions.iter().filter(|action| !is_edge_policy(action)) {
        found.push(problem(
            &tweak.id,
            format!("machine registry values under {EDGE_POLICY_KEY}"),
            target_of(action).unwrap_or_else(|| "a command".into()),
        ));
    }
    if !tweak.source.starts_with(EDGE_POLICY_DOCS) {
        found.push(problem(&tweak.id, format!("source under {EDGE_POLICY_DOCS}"), &tweak.source));
    }
    if tweak.section.trim().is_empty() {
        found.push(problem(&tweak.id, "a section", "none"));
    }
    found
}

/// Sections whose entries do not follow each other: the page would show the
/// heading twice. Each problem names the first entry that comes back to a
/// section already left.
fn scattered_section_problems(tweaks: &[Tweak]) -> Vec<String> {
    let mut left: BTreeSet<(Category, &str)> = BTreeSet::new();
    let mut current: Option<(Category, &str)> = None;
    let mut found = Vec::new();
    for tweak in tweaks {
        let section = (tweak.category, tweak.section.as_str());
        if current == Some(section) {
            continue;
        }
        if let Some(previous) = current {
            left.insert(previous);
        }
        if !section.1.is_empty() && left.contains(&section) {
            found.push(problem(
                &tweak.id,
                format!("section {:?} in one run of entries", section.1),
                "a second run",
            ));
        }
        current = Some(section);
    }
    found
}

fn problem(id: &str, expected: impl Display, received: impl Display) -> String {
    format!("(catalog entry {id:?}): expected {expected} | received: {received}")
}

fn assert_clean(rule: &str, problems: &[String]) {
    assert!(problems.is_empty(), "{rule}: {} problem(s)\n{}", problems.len(), problems.join("\n"));
}

fn is_title_cased(word: &str) -> bool {
    let mut letters = word.chars();
    matches!((letters.next(), letters.next()), (Some(first), Some(second))
        if first.is_uppercase() && second.is_lowercase())
}

/// The Title Case words of a title after its first word, without punctuation
/// or a possessive: the words the sentence-case rule looks at.
fn title_cased_words(title: &str) -> impl Iterator<Item = &str> {
    title
        .split_whitespace()
        .skip(1)
        .map(|word| word.trim_matches(|c: char| !c.is_alphanumeric() && c != '-'))
        // A name's possessive is still the name: "Edge's address bar".
        .map(|word| {
            word.strip_suffix("'s").or_else(|| word.strip_suffix("\u{2019}s")).unwrap_or(word)
        })
        .filter(|word| is_title_cased(word))
}

/// Problems with the proper noun list itself: a word out of alphabetical
/// order, or one no title needs. Sorted, parallel catalog changes add words in
/// different places instead of all at the end; a word no title uses would let a
/// later Title Case title through unnoticed.
fn proper_noun_problems(nouns: &[&str], titles: &[&str]) -> Vec<String> {
    let mut found: Vec<String> = nouns
        .windows(2)
        .filter(|pair| pair[0].to_lowercase() >= pair[1].to_lowercase())
        .map(|pair| {
            format!(
                "(PROPER_NOUNS): expected {:?} after {:?} in alphabetical order | received: before",
                pair[0], pair[1]
            )
        })
        .collect();
    let used: BTreeSet<&str> = titles.iter().flat_map(|title| title_cased_words(title)).collect();
    found.extend(nouns.iter().filter(|noun| !used.contains(*noun)).map(|noun| {
        format!("(PROPER_NOUNS): expected each word in a title after its first word | received: {noun:?} in none")
    }));
    found
}

fn title_problems(id: &str, title: &str) -> Vec<String> {
    let mut found = Vec::new();
    let length = title.chars().count();
    if length > MAX_TITLE_CHARS {
        found.push(problem(id, format!("title <= {MAX_TITLE_CHARS} chars"), length));
    }
    if title.trim_end().ends_with('.') {
        found.push(problem(id, "title without a trailing period", format!("{title:?}")));
    }
    if !title.chars().next().is_some_and(char::is_uppercase) {
        found.push(problem(id, "title starting with a capital letter", format!("{title:?}")));
    }
    // "Do not …" on a switch reads as a double negative once it is on.
    if title.starts_with("Do not ") || title.starts_with("Don't ") {
        found.push(problem(id, "title not starting with \"Do not\"", "Do not"));
    }
    let first_word = title.split_whitespace().next().unwrap_or_default();
    if FORBIDDEN_TITLE_VERBS.contains(&first_word) {
        found.push(problem(id, "title starting with \"Turn on\" or \"Turn off\"", first_word));
    }
    let title_cased: Vec<&str> =
        title_cased_words(title).filter(|word| !PROPER_NOUNS.contains(word)).collect();
    if !title_cased.is_empty() {
        found.push(problem(
            id,
            "sentence case (only the first word and proper nouns capitalized)",
            format!("capitalized words {title_cased:?}"),
        ));
    }
    found
}

fn summary_problems(id: &str, summary: &str) -> Vec<String> {
    let mut found = Vec::new();
    if !summary.trim_end().ends_with('.') {
        found.push(problem(id, "summary ending with a period", format!("{summary:?}")));
    }
    found
}

/// The verbs that `docs/ui-glossary.md` has users read with "n't", each with
/// its contraction. `cannot` is handled apart: it is one word.
const NEGATED_VERBS: [(&str, &str); 13] = [
    ("do", "don't"),
    ("does", "doesn't"),
    ("did", "didn't"),
    ("is", "isn't"),
    ("are", "aren't"),
    ("was", "wasn't"),
    ("were", "weren't"),
    ("has", "hasn't"),
    ("have", "haven't"),
    ("had", "hadn't"),
    ("should", "shouldn't"),
    ("could", "couldn't"),
    ("would", "wouldn't"),
];

/// Names that hold an uncontracted negation and are written as Microsoft
/// writes them, lower-cased. The text may name them so that a user finds the
/// feature in the product's own settings.
const NEGATION_NAMES: [&str; 1] = ["do not track"];

/// The uncontracted negations in `text` as (what was written, what to write).
fn uncontracted_negations(text: &str) -> Vec<(String, &'static str)> {
    let mut lowered = text.to_lowercase();
    for name in NEGATION_NAMES {
        lowered = lowered.replace(name, "");
    }
    // The apostrophe stays in a word, so "isn't" is one word and never "is".
    let words: Vec<&str> = lowered
        .split(|c: char| !c.is_alphanumeric() && c != '\'' && c != '\u{2019}')
        .filter(|word| !word.is_empty())
        .collect();
    let mut found = Vec::new();
    for pair in words.windows(2) {
        let [first, second] = pair else { continue };
        if *second != "not" {
            continue;
        }
        let contraction = match *first {
            // "will not" is "won't", and "can not" is "can't".
            "will" => Some("won't"),
            "can" => Some("can't"),
            verb => NEGATED_VERBS.iter().find(|(name, _)| *name == verb).map(|(_, short)| *short),
        };
        if let Some(contraction) = contraction {
            found.push((format!("{first} not"), contraction));
        }
    }
    found.extend(
        words.iter().filter(|word| **word == "cannot").map(|_| ("cannot".to_owned(), "can't")),
    );
    found
}

/// The app says "can't", so the sentences it shows from the catalog do too,
/// with every verb that `docs/ui-glossary.md` writes with "n't". `detail` is
/// technical text for the Advanced level and is left out.
fn contraction_problems(id: &str, field: &str, text: &str) -> Vec<String> {
    uncontracted_negations(text)
        .into_iter()
        .map(|(written, contraction)| {
            problem(
                id,
                format!("{field} with \"{contraction}\", not \"{written}\""),
                format!("{text:?}"),
            )
        })
        .collect()
}

/// Wording rules that apply to every text field a user reads.
fn wording_problems(id: &str, field: &str, text: &str) -> Vec<String> {
    let mut found = Vec::new();
    if text.contains('!') {
        found.push(problem(id, format!("{field} without exclamation marks"), format!("{text:?}")));
    }
    let mut lowered = text.to_lowercase();
    for name in FEATURE_NAMES {
        lowered = lowered.replace(name, "");
    }
    for word in FORBIDDEN_WORDS {
        if lowered.contains(word) {
            found.push(problem(
                id,
                format!("{field} without the word {word:?}"),
                format!("{text:?}"),
            ));
        }
    }
    for spelling in BRITISH_SPELLINGS {
        if lowered.contains(spelling) {
            found.push(problem(
                id,
                format!("{field} in US English, without {spelling:?}"),
                format!("{text:?}"),
            ));
        }
    }
    found
}

fn is_locale_segment(segment: &str) -> bool {
    let bytes = segment.as_bytes();
    bytes.len() == 5
        && bytes[2] == b'-'
        && bytes.iter().enumerate().all(|(i, b)| i == 2 || b.is_ascii_lowercase())
}

fn source_problem(id: &str, source: &str) -> Option<String> {
    let Some(rest) = source.strip_prefix("https://") else {
        return Some(problem(id, "source starting with https://", format!("{source:?}")));
    };
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    if !ALLOWED_SOURCE_HOSTS.contains(&host) {
        return Some(problem(id, format!("source host in {ALLOWED_SOURCE_HOSTS:?}"), host));
    }
    if is_locale_segment(path.split('/').next().unwrap_or_default()) {
        return Some(problem(id, "locale-free source URL (no /en-us/)", source));
    }
    None
}

/// The system state an action manages, lower-cased because registry paths,
/// service names and GUIDs compare case-insensitively. Commands have no target.
fn target_of(action: &Action) -> Option<String> {
    let target = match action {
        Action::Registry(registry) => {
            format!("registry {:?}\\{}\\{}", registry.scope, registry.key, registry.name)
        }
        Action::Service(service) => format!("service {}", service.service),
        Action::Power(power) => format!("power {}/{}", power.subgroup, power.setting),
        Action::Command(_) => return None,
    };
    Some(target.to_lowercase())
}

/// Targets claimed by more than one entry. Two entries that write the same
/// value would fight over it, so each target belongs to exactly one entry.
fn shared_target_problems(tweaks: &[Tweak]) -> Vec<String> {
    let mut owners: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for tweak in tweaks {
        let targets: BTreeSet<String> = tweak.actions.iter().filter_map(target_of).collect();
        for target in targets {
            owners.entry(target).or_default().push(&tweak.id);
        }
    }
    owners
        .into_iter()
        .filter(|(_, ids)| ids.len() > 1)
        .map(|(target, ids)| {
            problem(
                ids[1],
                format!("a target owned by one entry ({target})"),
                format!("also in {:?}", ids[0]),
            )
        })
        .collect()
}

#[test]
fn every_category_has_one_file_and_its_entries_live_in_it() {
    // Fails first, and names the file, when any file does not parse.
    load_catalog();
    let files = catalog_files();
    let stems: Vec<&str> = files.iter().map(|(stem, _)| stem.as_str()).collect();
    let mut expected: Vec<&str> = Category::ALL.iter().map(|&c| category_name(c)).collect();
    expected.sort_unstable();
    assert_eq!(
        stems, expected,
        "(catalog directory): expected one file per category | received: {stems:?}"
    );

    let mut problems = Vec::new();
    for (stem, text) in &files {
        let parsed = Catalog::parse(text).expect("load_catalog accepted every file");
        for tweak in parsed.tweaks {
            if category_name(tweak.category) != stem {
                problems.push(problem(
                    &tweak.id,
                    format!("category {stem:?} to match {stem}.toml"),
                    category_name(tweak.category),
                ));
            }
        }
    }
    assert_clean("file layout", &problems);
}

#[test]
fn every_category_and_both_levels_have_entries() {
    let catalog = load_catalog();
    for category in Category::ALL {
        let count = catalog.tweaks.iter().filter(|t| t.category == category).count();
        assert!(
            count > 0,
            "(catalog): expected entries in category {} | received: {count}",
            category_name(category)
        );
    }
    for level in [Level::Simple, Level::Advanced] {
        let count = catalog.tweaks.iter().filter(|t| t.level == level).count();
        assert!(count > 0, "(catalog): expected entries at level {level:?} | received: {count}");
    }
}

#[test]
fn simple_covers_performance_and_advanced_covers_the_rest() {
    let catalog = load_catalog();
    let count = |level, category| {
        catalog.tweaks.iter().filter(|t| t.level == level && t.category == category).count()
    };
    assert!(
        count(Level::Simple, Category::Performance) > 0,
        "(catalog): expected simple performance entries | received: 0"
    );
    for category in [
        Category::Power,
        Category::Privacy,
        Category::Security,
        Category::Reliability,
        Category::Other,
        Category::Edge,
        Category::Region,
        Category::Updates,
    ] {
        assert!(
            count(Level::Advanced, category) > 0,
            "(catalog): expected advanced {} entries | received: 0",
            category_name(category)
        );
    }
}

#[test]
fn ids_carry_their_category_prefix() {
    let problems: Vec<String> = load_catalog()
        .tweaks
        .iter()
        .filter_map(|tweak| {
            let prefix = format!("{}.", category_name(tweak.category));
            (!tweak.id.starts_with(&prefix))
                .then(|| problem(&tweak.id, format!("id starting with {prefix:?}"), &tweak.id))
        })
        .collect();
    assert_clean("id prefixes", &problems);
}

#[test]
fn no_entry_uses_a_command_action() {
    let problems: Vec<String> = load_catalog()
        .tweaks
        .iter()
        .filter(|tweak| tweak.actions.iter().any(|a| matches!(a, Action::Command(_))))
        .map(|tweak| {
            problem(&tweak.id, "registry, service or power actions only", "a command action")
        })
        .collect();
    assert_clean("command actions", &problems);
}

#[test]
fn titles_are_sentence_case_short_and_unpunctuated() {
    let problems: Vec<String> =
        load_catalog().tweaks.iter().flat_map(|t| title_problems(&t.id, &t.title)).collect();
    assert_clean("titles", &problems);
}

#[test]
fn proper_nouns_are_sorted_and_each_names_a_title_word() {
    let catalog = load_catalog();
    let titles: Vec<&str> = catalog.tweaks.iter().map(|t| t.title.as_str()).collect();
    assert_clean("proper nouns", &proper_noun_problems(PROPER_NOUNS, &titles));
}

#[test]
fn proper_noun_problems_name_an_unsorted_pair_and_an_unused_word() {
    let problems =
        proper_noun_problems(&["Windows", "Edge", "Xbox"], &["Turn off Edge in Windows"]);
    assert_eq!(
        problems,
        [
            "(PROPER_NOUNS): expected \"Windows\" after \"Edge\" in alphabetical order | received: before",
            "(PROPER_NOUNS): expected each word in a title after its first word | received: \"Xbox\" in none",
        ]
    );
}

#[test]
fn titles_are_unique() {
    let mut seen: BTreeMap<String, &str> = BTreeMap::new();
    let catalog = load_catalog();
    let mut problems = Vec::new();
    for tweak in &catalog.tweaks {
        if let Some(first) = seen.insert(tweak.title.to_lowercase(), &tweak.id) {
            problems.push(problem(&tweak.id, "a unique title", format!("same as {first:?}")));
        }
    }
    assert_clean("unique titles", &problems);
}

#[test]
fn summaries_end_with_a_period() {
    let problems: Vec<String> =
        load_catalog().tweaks.iter().flat_map(|t| summary_problems(&t.id, &t.summary)).collect();
    assert_clean("summaries", &problems);
}

/// The texts of the choices of `tweak`, each with the name of its field.
fn choice_texts(tweak: &Tweak) -> impl Iterator<Item = (String, &str)> {
    tweak.choices.iter().flat_map(|choice| {
        [
            ("label", Some(&choice.label)),
            ("effect", Some(&choice.effect)),
            ("risk", choice.risk.as_ref()),
        ]
        .into_iter()
        .filter_map(|(field, text)| {
            Some((format!("choice {} {field}", choice.key), text?.as_str()))
        })
    })
}

/// Longest label the list of choices shows whole.
const MAX_LABEL_CHARS: usize = 28;

#[test]
fn choices_have_short_labels_and_effects_that_are_sentences() {
    let mut problems = Vec::new();
    for tweak in &load_catalog().tweaks {
        for choice in &tweak.choices {
            let label = &choice.label;
            let length = label.chars().count();
            if length > MAX_LABEL_CHARS || label.ends_with('.') {
                let expected = format!("a label <= {MAX_LABEL_CHARS} chars without a period");
                problems.push(problem(&tweak.id, expected, format!("{label:?} ({length} chars)")));
            }
            for text in [Some(&choice.effect), choice.risk.as_ref()].into_iter().flatten() {
                problems.extend(summary_problems(&tweak.id, text));
            }
        }
    }
    assert_clean("choices", &problems);
}

#[test]
fn text_has_no_exclamation_marks_or_marketing_words() {
    let catalog = load_catalog();
    let mut problems = Vec::new();
    for tweak in &catalog.tweaks {
        problems.extend(wording_problems(&tweak.id, "title", &tweak.title));
        problems.extend(wording_problems(&tweak.id, "summary", &tweak.summary));
        problems.extend(wording_problems(&tweak.id, "detail", &tweak.detail));
        problems.extend(wording_problems(&tweak.id, "risk", tweak.risk.as_deref().unwrap_or("")));
        problems.extend(wording_problems(&tweak.id, "side-effects", &tweak.side_effects));
        for (field, text) in choice_texts(tweak) {
            problems.extend(wording_problems(&tweak.id, &field, text));
        }
    }
    assert_clean("wording", &problems);
}

#[test]
fn the_text_the_app_shows_in_plain_language_uses_contractions() {
    let catalog = load_catalog();
    let mut problems = Vec::new();
    for tweak in &catalog.tweaks {
        problems.extend(contraction_problems(&tweak.id, "title", &tweak.title));
        problems.extend(contraction_problems(&tweak.id, "summary", &tweak.summary));
        problems.extend(contraction_problems(
            &tweak.id,
            "risk",
            tweak.risk.as_deref().unwrap_or(""),
        ));
        problems.extend(contraction_problems(&tweak.id, "side-effects", &tweak.side_effects));
        for (field, text) in choice_texts(tweak) {
            problems.extend(contraction_problems(&tweak.id, &field, text));
        }
    }
    assert_clean("contractions", &problems);
}

#[test]
fn sources_are_locale_free_microsoft_documentation() {
    let problems: Vec<String> = load_catalog()
        .tweaks
        .iter()
        .filter_map(|tweak| source_problem(&tweak.id, &tweak.source))
        .collect();
    assert_clean("sources", &problems);
}

#[test]
fn touch_input_policy_requires_sign_out() {
    let catalog = load_catalog();
    let reboot = catalog.get("other.touch-input").map(|tweak| tweak.reboot);
    assert_eq!(
        reboot,
        Some(Reboot::SignOut),
        "(other.touch-input): expected sign-out | received: {reboot:?}"
    );
}

/// Edge 160 moved energy saver to a new policy and deprecated the old one,
/// which versions before it still read. One without the other leaves some
/// versions of Edge with energy saver on.
#[test]
fn edge_energy_saver_is_turned_off_before_and_after_edge_160() {
    let catalog = load_catalog();
    let entry = catalog.get("edge.efficiency-mode").expect("the catalog has the entry");
    let targets: Vec<String> = entry.actions.iter().filter_map(target_of).collect();
    for policy in ["efficiencymodeenabled", "batterysavermodeavailability"] {
        assert!(
            targets.iter().any(|target| target.ends_with(&format!("\\{policy}"))),
            "(edge.efficiency-mode): expected an action that sets {policy} | received: {targets:?}"
        );
    }
}

#[test]
fn security_entries_are_advanced_and_carry_a_direction() {
    let catalog = load_catalog();
    let mut problems = Vec::new();
    for tweak in catalog.tweaks.iter().filter(|t| t.category == Category::Security) {
        if tweak.direction.is_none() {
            problems.push(problem(&tweak.id, "direction hardens | weakens", "none"));
        }
        if tweak.level != Level::Advanced {
            problems.push(problem(
                &tweak.id,
                "level advanced for a security entry",
                format!("{:?}", tweak.level),
            ));
        }
    }
    assert_clean("security entries", &problems);
}

#[test]
fn weakening_entries_are_advanced_and_state_the_risk() {
    let catalog = load_catalog();
    // The loop below checks nothing when no entry weakens security, so a
    // change to `weakens()` that matched none would pass for the wrong reason.
    let weakening = catalog.tweaks.iter().filter(|t| t.weakens()).count();
    assert!(
        weakening > 0,
        "(weakening entries): expected at least one entry where weakens() is true | received: {weakening}"
    );
    let mut problems = Vec::new();
    for tweak in catalog.tweaks.iter().filter(|t| t.weakens()) {
        if tweak.level != Level::Advanced {
            problems.push(problem(
                &tweak.id,
                "level advanced for a weakening entry",
                format!("{:?}", tweak.level),
            ));
        }
        match tweak.risk.as_deref().map(str::trim) {
            None | Some("") => {
                problems.push(problem(&tweak.id, "a non-empty risk for a weakening entry", "none"));
            }
            Some(risk) if !risk.ends_with('.') => {
                problems.push(problem(&tweak.id, "risk ending with a period", format!("{risk:?}")));
            }
            Some(_) => {}
        }
    }
    assert_clean("weakening entries", &problems);
}

#[test]
fn advanced_entries_explain_themselves() {
    let problems: Vec<String> = load_catalog()
        .tweaks
        .iter()
        .filter(|t| t.level == Level::Advanced && t.detail.trim().is_empty())
        .map(|t| problem(&t.id, "a non-empty detail for an advanced entry", "empty"))
        .collect();
    assert_clean("advanced detail", &problems);
}

#[test]
fn min_build_is_a_windows_11_release() {
    let problems: Vec<String> = load_catalog()
        .tweaks
        .iter()
        .filter_map(|tweak| {
            let build = tweak.min_build?;
            (!ALLOWED_MIN_BUILDS.contains(&build))
                .then(|| problem(&tweak.id, format!("min-build in {ALLOWED_MIN_BUILDS:?}"), build))
        })
        .collect();
    assert_clean("min-build", &problems);
}

#[test]
fn audit_entries_harden_and_are_few() {
    let catalog = load_catalog();
    let audits: Vec<&Tweak> = catalog.tweaks.iter().filter(|t| t.audit).collect();
    assert!(
        AUDIT_ENTRIES.contains(&audits.len()),
        "(catalog): expected {AUDIT_ENTRIES:?} audit entries | received: {}",
        audits.len()
    );
    let mut problems = Vec::new();
    for tweak in audits {
        if tweak.category != Category::Security {
            problems.push(problem(
                &tweak.id,
                "category security for an audit entry",
                category_name(tweak.category),
            ));
        }
        if tweak.direction != Some(Direction::Hardens) {
            problems.push(problem(
                &tweak.id,
                "direction hardens for an audit entry",
                format!("{:?}", tweak.direction),
            ));
        }
    }
    assert_clean("audit entries", &problems);
}

#[test]
fn no_two_entries_manage_the_same_setting() {
    assert_clean("shared targets", &shared_target_problems(&load_catalog().tweaks));
}

#[test]
fn edge_entries_set_edge_policies_and_only_they_do() {
    let problems: Vec<String> = load_catalog().tweaks.iter().flat_map(edge_problems).collect();
    assert_clean("Edge policies", &problems);
}

#[test]
fn sections_are_sentence_case_and_their_entries_follow_each_other() {
    let catalog = load_catalog();
    let mut problems = scattered_section_problems(&catalog.tweaks);
    for tweak in catalog.tweaks.iter().filter(|tweak| !tweak.section.is_empty()) {
        problems.extend(title_problems(&tweak.id, &tweak.section));
    }
    assert_clean("sections", &problems);
}

mod rule_checks {
    //! Proves each rule fires on a bad input, so a green catalog test means
    //! "compliant" and not "the rule never ran".

    use super::*;

    const TWO_ENTRIES_ONE_TARGET: &str = r#"
[[tweak]]
id = "privacy.first"
title = "First"
summary = "First."
level = "simple"
category = "privacy"
source = "https://learn.microsoft.com/windows/privacy/manage-connections"
[[tweak.action]]
registry = { scope = "user", key = 'Software\Example', name = "Value", data = { dword = 0 } }

[[tweak]]
id = "privacy.second"
title = "Second"
summary = "Second."
level = "simple"
category = "privacy"
source = "https://learn.microsoft.com/windows/privacy/manage-connections"
[[tweak.action]]
registry = { scope = "user", key = 'SOFTWARE\EXAMPLE', name = "VALUE", data = { dword = 1 } }
"#;

    /// One entry with every non-command action shape and every trigger form
    /// that `docs/tweak-catalog.md` shows, so the guide cannot drift from the
    /// schema.
    const GUIDE_ACTION_SHAPES: &str = r#"
[[tweak]]
id = "reliability.guide-shapes"
title = "Guide shapes"
summary = "Guide shapes."
level = "advanced"
category = "reliability"
source = "https://learn.microsoft.com/windows/x"
triggers = ["boot", "logon", "resume", "change", { interval = 300 }]
[[tweak.action]]
registry = { scope = "machine", key = 'SOFTWARE\Example', name = "Value", data = { dword = 1 } }
[[tweak.action]]
registry = { scope = "user", key = 'Software\Example', name = "Value", data = "absent" }
[[tweak.action]]
service = { service = "DiagTrack", start = "disabled" }
[[tweak.action]]
power = { subgroup = "0012ee47-9041-4b5d-9b77-535fba8b1442", setting = "6738e2c4-e8a5-4a42-b16a-e040e769756e", ac = 0 }
"#;

    #[test]
    fn the_action_shapes_in_the_guide_parse() {
        let catalog = Catalog::parse(GUIDE_ACTION_SHAPES)
            .unwrap_or_else(|error| panic!("the guide's action shapes must parse: {error}"));
        assert_eq!(catalog.tweaks[0].actions.len(), 4);
        assert_eq!(catalog.tweaks[0].triggers.len(), 5);
    }

    #[test]
    fn long_titles_are_reported_with_their_length() {
        let title = "x".repeat(61);
        let found = title_problems("privacy.x", &format!("T{title}"));
        assert!(
            found.contains(
                &"(catalog entry \"privacy.x\"): expected title <= 60 chars | received: 62"
                    .to_owned()
            ),
            "{found:?}"
        );
    }

    #[test]
    fn title_case_and_trailing_periods_are_reported() {
        let found = title_problems("privacy.x", "Turn Off the Advertising ID.");
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found[0].contains("trailing period"), "{found:?}");
        assert!(found[1].contains("[\"Off\", \"Advertising\"]"), "{found:?}");
    }

    #[test]
    fn acronyms_and_proper_nouns_are_sentence_case() {
        assert!(title_problems("security.x", "Require SMB signing in Windows").is_empty());
        assert!(title_problems("security.x", "Turn off SMBv1 and NTLMv2 fallback").is_empty());
        let possessive = title_problems("edge.x", "Hide quick links on Edge's new tab page");
        assert!(possessive.is_empty(), "(Edge's): expected a name | received: {possessive:?}");
        let curly = title_problems("edge.x", "Hide quick links on Edge\u{2019}s new tab page");
        assert!(curly.is_empty(), "(Edge\u{2019}s): expected a name | received: {curly:?}");
        let other = title_problems("edge.x", "Hide the Browser's new tab page");
        assert_eq!(other.len(), 1, "(Browser's): expected Title Case | received: {other:?}");
    }

    #[test]
    fn titles_must_not_start_with_disable_or_enable() {
        let found = title_problems("privacy.x", "Disable telemetry");
        assert!(found.iter().any(|p| p.contains("Turn on")), "{found:?}");
    }

    #[test]
    fn titles_must_not_start_with_do_not() {
        for title in ["Do not restart after a crash", "Don't restart after a crash"] {
            let found = title_problems("reliability.x", title);
            assert!(found.iter().any(|p| p.contains("received: Do not")), "({title}): {found:?}");
        }
        let found = title_problems("reliability.x", "Turn off automatic restart after a crash");
        assert!(
            found.is_empty(),
            "(\"Turn off\" title): expected no problems | received: {found:?}"
        );
    }

    #[test]
    fn summaries_need_a_period() {
        assert_eq!(summary_problems("privacy.x", "Stops ads").len(), 1);
        assert!(summary_problems("privacy.x", "Stops ads.").is_empty());
    }

    #[test]
    fn wording_rejects_exclamation_marks_and_marketing_words() {
        assert_eq!(wording_problems("privacy.x", "summary", "Faster!").len(), 1);
        assert_eq!(wording_problems("privacy.x", "title", "Boost games").len(), 1);
        assert!(wording_problems("privacy.x", "title", "Turn off tips").is_empty());
    }

    #[test]
    fn plain_language_text_rejects_cannot() {
        let found = contraction_problems("privacy.x", "summary", "You cannot undo this.");
        assert!(
            found.len() == 1 && found[0].contains("\"can't\""),
            "(\"cannot\" in a summary): expected one problem naming \"can't\" | received: {found:?}"
        );
        for clean in ["You can't undo this.", "Windows Cannotate."] {
            let found = contraction_problems("privacy.x", "summary", clean);
            assert!(found.is_empty(), "({clean:?}): expected no problems | received: {found:?}");
        }
    }

    #[test]
    fn plain_language_text_rejects_every_uncontracted_negation() {
        // (text, the phrases it is expected to be flagged for, with the
        // contraction each should be)
        let cases: [(&str, &[(&str, &str)]); 12] = [
            ("Windows does not collect logs.", &[("does not", "doesn't")]),
            ("Servers that do not sign messages.", &[("do not", "don't")]),
            (
                "Drivers that are not signed. It was not asked.",
                &[("are not", "aren't"), ("was not", "wasn't")],
            ),
            (
                "Windows will not ask, and you can not undo it.",
                &[("will not", "won't"), ("can not", "can't")],
            ),
            (
                "It should not, could not and would not.",
                &[
                    ("should not", "shouldn't"),
                    ("could not", "couldn't"),
                    ("would not", "wouldn't"),
                ],
            ),
            // Case and line breaks don't hide a phrase.
            ("IS\nNOT shown.", &[("is not", "isn't")]),
            // The contracted forms are what the rule asks for.
            ("Windows doesn't collect logs and isn't asked.", &[]),
            // "not" that doesn't follow one of the verbs, or only starts a word.
            ("Not every PC has it. That is notable, and not new.", &[]),
            // A name Microsoft writes with "Do Not" keeps it.
            ("Edge sends a Do Not Track request.", &[]),
            // The name is exempt, the text around it is not.
            ("Edge does not send a Do Not Track request.", &[("does not", "doesn't")]),
            // "not" as the last word has nothing before it to pair with.
            ("not", &[]),
            ("Windows cannot undo it.", &[("cannot", "can't")]),
        ];
        for (text, expected) in cases {
            let found = uncontracted_negations(text);
            let found: Vec<(&str, &str)> =
                found.iter().map(|(written, short)| (written.as_str(), *short)).collect();
            assert_eq!(
                found, expected,
                "({text:?}): expected the flagged phrases {expected:?} | received: {found:?}"
            );
        }
    }

    #[test]
    fn an_uncontracted_negation_is_reported_with_its_entry_field_and_phrase() {
        let found =
            contraction_problems("security.x", "side-effects", "Clients that do not sign fail.");
        assert_eq!(
            found,
            [
                "(catalog entry \"security.x\"): expected side-effects with \"don't\", not \"do not\" | received: \"Clients that do not sign fail.\""
            ],
            "(\"do not\" in a side effect): expected one problem in the house shape"
        );
    }

    #[test]
    fn wording_rejects_british_spellings() {
        let found = wording_problems("other.x", "side-effects", "The switch is greyed out.");
        assert!(
            found.len() == 1 && found[0].contains("\"grey\""),
            "(\"greyed out\"): expected one problem naming \"grey\" | received: {found:?}"
        );
        let found = wording_problems("other.x", "side-effects", "The switch is grayed out.");
        assert!(found.is_empty(), "(US spelling): expected no problems | received: {found:?}");
    }

    #[test]
    fn sources_must_be_allow_listed_and_locale_free() {
        let id = "privacy.x";
        assert!(source_problem(id, "https://learn.microsoft.com/windows/x#anchor").is_none());
        let host = source_problem(id, "https://example.com/x").expect("a host problem");
        assert!(host.contains("received: example.com"), "{host}");
        // Each refusal is pinned to its own message: any other problem would
        // also be `Some`.
        let refused = [
            ("https://learn.microsoft.com/en-us/windows/x", "locale-free"),
            ("http://learn.microsoft.com/x", "source starting with https://"),
            (
                "https://learn.microsoft.com.evil.example/x",
                "received: learn.microsoft.com.evil.example",
            ),
        ];
        for (source, expected) in refused {
            let found = source_problem(id, source);
            assert!(
                found.as_deref().is_some_and(|text| text.contains(expected)),
                "({source}): expected a problem containing {expected:?} | received: {found:?}"
            );
        }
    }

    /// An Edge entry on its own, for the Edge rules to bend one field at a
    /// time.
    const EDGE_ENTRY: &str = r#"
[[tweak]]
id = "edge.sync"
title = "Turn off sync"
summary = "Edge no longer syncs."
level = "simple"
category = "edge"
section = "Sync"
source = "https://learn.microsoft.com/deployedge/microsoft-edge-policies/syncdisabled"
[[tweak.action]]
registry = { scope = "machine", key = 'SOFTWARE\Policies\Microsoft\Edge', name = "SyncDisabled", data = { dword = 1 } }
"#;

    fn edge_entry(from: &str, to: &str) -> Tweak {
        assert!(EDGE_ENTRY.contains(from), "the fixture no longer contains {from:?}");
        let text = EDGE_ENTRY.replacen(from, to, 1);
        let catalog = Catalog::parse(&text).expect("the changed fixture is valid");
        catalog.tweaks.into_iter().next().expect("one entry")
    }

    #[test]
    fn an_edge_entry_needs_edge_policies_its_docs_and_a_section() {
        let clean = edge_problems(&edge_entry("", ""));
        assert!(clean.is_empty(), "(edge fixture): expected no problems | received: {clean:?}");

        let user_scope = edge_problems(&edge_entry("scope = \"machine\"", "scope = \"user\""));
        let other_key = edge_problems(&edge_entry(r"Microsoft\Edge'", r"Microsoft\EdgeUpdate'"));
        let other_docs = edge_problems(&edge_entry("deployedge/", "windows/"));
        let no_section = edge_problems(&edge_entry("section = \"Sync\"\n", ""));
        for (case, found, expected) in [
            ("user scope", &user_scope, "machine registry values"),
            ("EdgeUpdate key", &other_key, "machine registry values"),
            ("Windows docs", &other_docs, "source under"),
            ("no section", &no_section, "a section"),
        ] {
            assert!(
                found.len() == 1 && found[0].contains(expected),
                "({case}): expected one problem with {expected:?} | received: {found:?}"
            );
        }
    }

    #[test]
    fn an_entry_of_another_category_may_not_set_edge_policies() {
        let elsewhere = edge_entry("category = \"edge\"", "category = \"privacy\"");
        let found = edge_problems(&elsewhere);
        assert!(
            found.len() == 1 && found[0].contains("only in edge.toml"),
            "(privacy entry with an Edge policy): expected one problem | received: {found:?}"
        );
        let mut updater = elsewhere;
        if let Action::Registry(registry) = &mut updater.actions[0] {
            registry.key = r"SOFTWARE\Policies\Microsoft\EdgeUpdate".into();
        }
        let found = edge_problems(&updater);
        assert!(
            found.is_empty(),
            "(EdgeUpdate policy): expected no problems | received: {found:?}"
        );
    }

    #[test]
    fn a_section_that_comes_back_is_reported_at_its_return() {
        let entry = |id: &str, section: &str| {
            let mut tweak = edge_entry("", "");
            tweak.id = id.into();
            tweak.section = section.into();
            tweak
        };
        let together =
            [entry("edge.a", "Sync"), entry("edge.b", "Sync"), entry("edge.c", "Privacy")];
        let found = scattered_section_problems(&together);
        assert!(found.is_empty(), "(one run per section): expected none | received: {found:?}");

        let apart = [entry("edge.a", "Sync"), entry("edge.b", "Privacy"), entry("edge.c", "Sync")];
        let found = scattered_section_problems(&apart);
        assert!(
            found.len() == 1 && found[0].contains("\"edge.c\""),
            "(Sync twice): expected one problem naming edge.c | received: {found:?}"
        );

        // Entries without a section have no heading to repeat.
        let unsectioned = [entry("edge.a", ""), entry("edge.b", "Sync"), entry("edge.c", "")];
        let found = scattered_section_problems(&unsectioned);
        assert!(found.is_empty(), "(no section): expected none | received: {found:?}");
    }

    #[test]
    fn a_feature_name_with_a_marketing_word_is_allowed() {
        let named = "Turns off Startup boost (StartupBoostEnabled).";
        let found = wording_problems("edge.x", "detail", named);
        assert!(found.is_empty(), "({named:?}): expected no problems | received: {found:?}");
        let found = wording_problems("edge.x", "summary", "Gives Edge a boost.");
        assert!(found.len() == 1, "(\"a boost\"): expected one problem | received: {found:?}");
    }

    #[test]
    fn two_entries_writing_one_value_are_reported_once() {
        let catalog = Catalog::parse(TWO_ENTRIES_ONE_TARGET).expect("the fixture is valid");
        let found = shared_target_problems(&catalog.tweaks);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("privacy.second") && found[0].contains("privacy.first"));
    }
}
