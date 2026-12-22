//! Tweak catalog schema.
//!
//! A tweak is a documented, reversible setting made of one or more
//! [`Action`]s. The catalog is written in TOML (`catalog/tweaks/*.toml`),
//! validated by [`Catalog::parse`], and sent to the UI over IPC.

use std::collections::HashSet;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::action::{Action, Trigger, declared_or_default_triggers, validate_triggers};
use crate::invalid::InvalidField;

/// Which UI level an entry is shown at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Level {
    /// Safe, reversible options in plain language.
    Simple,
    /// Everything, with full technical detail.
    Advanced,
}

/// What an entry is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Category {
    /// Responsiveness, latency and throughput.
    Performance,
    /// Power plans, processor power management and sleep.
    Power,
    /// Data sent to Microsoft or exposed to apps.
    Privacy,
    /// Attack surface and exploit mitigations.
    Security,
    /// Stability, recoverability and update behaviour.
    Reliability,
    /// Interface and quality-of-life adjustments.
    Other,
    /// Microsoft Edge's own settings, set through its policies.
    Edge,
    /// The clock, languages, typing and spelling.
    Region,
}

impl Category {
    /// Every category, in display order.
    pub const ALL: [Self; 8] = [
        Self::Performance,
        Self::Power,
        Self::Privacy,
        Self::Security,
        Self::Reliability,
        Self::Other,
        Self::Edge,
        Self::Region,
    ];
}

/// Effect of an entry on security or reliability.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Direction {
    /// Makes the system safer or more robust.
    Hardens,
    /// Trades safety or robustness for something else.
    Weakens,
}

/// What must happen before a change is fully in effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Reboot {
    /// Effective immediately.
    #[default]
    None,
    /// Effective after signing out and in again.
    SignOut,
    /// Effective after a restart.
    Restart,
}

/// One catalog entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct Tweak {
    /// Stable identifier, e.g. `privacy.advertising-id`.
    pub id: String,
    /// Short name in sentence case.
    pub title: String,
    /// Plain-language text: what the user will notice. Shown at both levels.
    pub summary: String,
    /// Technical explanation of the mechanism. Shown at the Advanced level.
    #[serde(default)]
    pub detail: String,
    /// Level the entry is shown at.
    pub level: Level,
    /// Category the entry belongs to.
    pub category: Category,
    /// Heading the entry is listed under on its category's page, empty for
    /// none. The entries of one section follow each other in the file.
    #[serde(default)]
    pub section: String,
    /// Whether the entry hardens or weakens the system. Mandatory for
    /// security entries.
    pub direction: Option<Direction>,
    /// The risk in plain words. Mandatory for entries that weaken.
    pub risk: Option<String>,
    /// Known side effects, empty when there are none.
    #[serde(default)]
    pub side_effects: String,
    /// What is needed before the change takes effect.
    #[serde(default)]
    pub reboot: Reboot,
    /// Primary source documenting the exact setting and its semantics.
    pub source: String,
    /// First Windows build the entry applies to.
    pub min_build: Option<u32>,
    /// Detect-only entry: reported, never applied. Used for facts such as
    /// Secure Boot that Windows does not let software change.
    #[serde(default)]
    pub audit: bool,
    /// The settings that make up the tweak.
    #[serde(rename = "action")]
    pub actions: Vec<Action>,
    /// When the tweak is re-evaluated. Empty means the defaults for its
    /// actions.
    #[serde(default)]
    pub triggers: Vec<Trigger>,
    /// IDs of the entries this one does nothing without. The service turns
    /// this entry on only while each of them is on, and turns none of them
    /// off while this one is on.
    #[serde(default)]
    pub requires: Vec<String>,
}

/// One catalog file.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Catalog {
    /// Entries in display order.
    #[serde(rename = "tweak", default)]
    pub tweaks: Vec<Tweak>,
}

/// Why a catalog was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogError {
    /// The file is not valid TOML or does not match the schema.
    Syntax(String),
    /// An entry breaks a catalog rule.
    Entry {
        /// ID of the offending entry (may itself be the invalid part).
        id: String,
        /// The broken rule.
        problem: EntryProblem,
    },
}

/// A catalog rule broken by one entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryProblem {
    /// The ID is malformed.
    InvalidId,
    /// Another entry already uses the ID.
    DuplicateId,
    /// A mandatory text is empty.
    MissingText(&'static str),
    /// The source is not an `https://` URL.
    InvalidSource,
    /// The entry has no actions.
    NoActions,
    /// One of the actions is malformed.
    Action(InvalidField),
    /// A security entry does not say whether it hardens or weakens.
    SecurityWithoutDirection,
    /// An entry weakens the system without describing the risk.
    WeakensWithoutRisk,
    /// A Simple-level entry weakens security or reliability.
    SimpleWeakens,
    /// A Simple-level entry cannot be reverted exactly.
    SimpleNotReversible,
    /// The entry requires an ID the catalog doesn't have.
    RequiresUnknown(String),
    /// The entry requires itself.
    RequiresItself,
    /// The entry's requirements lead back to it.
    RequiresCycle,
    /// The entry requires a check, which can't be turned on.
    RequiresCheck(String),
    /// The entry requires one that weakens the system.
    RequiresWeakening(String),
    /// A Simple-level entry requires an Advanced-level one, which the
    /// Simple level doesn't show.
    RequiresHigherLevel(String),
    /// The entry requires one that needs a later Windows build than it
    /// does itself.
    RequiresLaterBuild(String),
    /// An entry that weakens the system has requirements: turning it on
    /// would ask two questions.
    WeakensWithRequirement,
}

impl fmt::Display for CatalogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Syntax(message) => write!(f, "(catalog): {message}"),
            Self::Entry { id, problem } => write!(f, "(catalog entry {id:?}): {problem}"),
        }
    }
}

impl fmt::Display for EntryProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidId => {
                f.write_str("expected an id of dot-separated [a-z0-9-] words, like privacy.ad-id")
            }
            Self::DuplicateId => f.write_str("expected a unique id | received: a duplicate"),
            Self::MissingText(field) => write!(f, "expected non-empty {field} | received: \"\""),
            Self::InvalidSource => f.write_str("expected source to be an https:// URL"),
            Self::NoActions => f.write_str("expected at least one action | received: none"),
            Self::Action(error) => error.fmt(f),
            Self::SecurityWithoutDirection => {
                f.write_str("expected direction (hardens | weakens) on a security entry")
            }
            Self::WeakensWithoutRisk => {
                f.write_str("expected a risk text on an entry that weakens the system")
            }
            Self::SimpleWeakens => {
                f.write_str("expected level advanced for an entry that weakens the system")
            }
            Self::SimpleNotReversible => {
                f.write_str("expected level advanced for an entry that cannot be reverted")
            }
            Self::RequiresUnknown(id) => {
                write!(f, "expected requires to name catalog entries | received: {id:?}")
            }
            Self::RequiresItself => {
                f.write_str("expected requires to name other entries | received: its own id")
            }
            Self::RequiresCycle => {
                f.write_str("expected requirements that end | received: a cycle back to the entry")
            }
            Self::RequiresCheck(id) => write!(
                f,
                "expected requires to name entries that can be turned on | received: the check {id:?}"
            ),
            Self::RequiresWeakening(id) => write!(
                f,
                "expected requires to name entries that don't weaken the system | received: {id:?}"
            ),
            Self::RequiresHigherLevel(id) => write!(
                f,
                "expected a simple entry to require simple entries | received: the advanced {id:?}"
            ),
            Self::RequiresLaterBuild(id) => write!(
                f,
                "expected min-build at or above that of every required entry | received: a lower one than {id:?}"
            ),
            Self::WeakensWithRequirement => f.write_str(
                "expected no requires on an entry that weakens the system | received: both",
            ),
        }
    }
}

impl std::error::Error for CatalogError {}

impl Tweak {
    /// Whether every action can be reverted to its original state.
    pub fn is_reversible(&self) -> bool {
        self.actions.iter().all(Action::is_reversible)
    }

    /// Whether the entry trades security or reliability for something else.
    pub fn weakens(&self) -> bool {
        self.direction == Some(Direction::Weakens)
    }

    /// This entry with its descriptions emptied: all the texts but the title,
    /// which refusals name. A risk stays there, empty, as a sign that there
    /// is one.
    fn without_texts(self) -> Self {
        Self {
            summary: String::new(),
            detail: String::new(),
            side_effects: String::new(),
            source: String::new(),
            risk: self.risk.map(|_| String::new()),
            ..self
        }
    }

    /// Takes the descriptions of `described`, the same entry with its texts.
    fn take_texts(&mut self, described: &Self) {
        self.summary.clone_from(&described.summary);
        self.detail.clone_from(&described.detail);
        self.side_effects.clone_from(&described.side_effects);
        self.source.clone_from(&described.source);
        self.risk.clone_from(&described.risk);
    }

    /// Triggers that apply to the action at `index`: the declared ones, or
    /// the defaults for that action.
    pub fn triggers_for(&self, index: usize) -> Vec<Trigger> {
        declared_or_default_triggers(&self.triggers, self.actions.get(index))
    }

    fn validate(&self) -> Result<(), EntryProblem> {
        let id_ok = !self.id.is_empty()
            && self.id.len() <= 80
            && self.id.contains('.')
            && self.id.split('.').all(|word| {
                !word.is_empty()
                    && word
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            });
        if !id_ok {
            return Err(EntryProblem::InvalidId);
        }
        for (field, text) in [("title", &self.title), ("summary", &self.summary)] {
            if text.trim().is_empty() {
                return Err(EntryProblem::MissingText(field));
            }
        }
        if !self.source.starts_with("https://") || self.source.contains(char::is_whitespace) {
            return Err(EntryProblem::InvalidSource);
        }
        if self.actions.is_empty() {
            return Err(EntryProblem::NoActions);
        }
        for action in &self.actions {
            action.validate().map_err(EntryProblem::Action)?;
        }
        validate_triggers(&self.triggers).map_err(EntryProblem::Action)?;
        if self.category == Category::Security && self.direction.is_none() {
            return Err(EntryProblem::SecurityWithoutDirection);
        }
        if self.weakens() && self.risk.as_deref().is_none_or(|risk| risk.trim().is_empty()) {
            return Err(EntryProblem::WeakensWithoutRisk);
        }
        if self.level == Level::Simple {
            if self.weakens() {
                return Err(EntryProblem::SimpleWeakens);
            }
            if !self.is_reversible() {
                return Err(EntryProblem::SimpleNotReversible);
            }
        }
        Ok(())
    }
}

impl Catalog {
    /// Parses and validates one catalog file. What its entries require is
    /// not checked: a requirement may be an entry of another file, so
    /// [`Self::parse_all`] and [`Self::validate`] check that.
    pub fn parse(text: &str) -> Result<Self, CatalogError> {
        let catalog: Self =
            toml::from_str(text).map_err(|error| CatalogError::Syntax(error.to_string()))?;
        catalog.check(true)?;
        Ok(catalog)
    }

    /// Parses several files into one catalog, rejecting IDs that repeat
    /// across files. A text is dropped once it is parsed, so a caller can
    /// produce the files one at a time.
    pub fn parse_all<S: AsRef<str>>(
        texts: impl IntoIterator<Item = S>,
    ) -> Result<Self, CatalogError> {
        let mut merged = Self::default();
        for text in texts {
            // `parse` validated every entry of this file and its IDs; what
            // merging can add is an ID that another file has.
            merged.tweaks.extend(Self::parse(text.as_ref())?.tweaks);
        }
        merged.check(false)?;
        merged.check_requirements()?;
        Ok(merged)
    }

    /// Checks every entry, that IDs are unique and what entries require.
    pub fn validate(&self) -> Result<(), CatalogError> {
        self.check(true)?;
        self.check_requirements()
    }

    /// Checks what every entry requires: entries of this catalog that can
    /// be turned on at the same level and build, with no way back to the
    /// entry itself.
    fn check_requirements(&self) -> Result<(), CatalogError> {
        for tweak in self.tweaks.iter().filter(|tweak| !tweak.requires.is_empty()) {
            let entry = |problem| CatalogError::Entry { id: tweak.id.clone(), problem };
            if tweak.weakens() {
                return Err(entry(EntryProblem::WeakensWithRequirement));
            }
            for id in &tweak.requires {
                if *id == tweak.id {
                    return Err(entry(EntryProblem::RequiresItself));
                }
                let Some(required) = self.get(id) else {
                    return Err(entry(EntryProblem::RequiresUnknown(id.clone())));
                };
                if required.audit {
                    return Err(entry(EntryProblem::RequiresCheck(id.clone())));
                }
                if required.weakens() {
                    return Err(entry(EntryProblem::RequiresWeakening(id.clone())));
                }
                if tweak.level == Level::Simple && required.level == Level::Advanced {
                    return Err(entry(EntryProblem::RequiresHigherLevel(id.clone())));
                }
                if required.min_build.unwrap_or(0) > tweak.min_build.unwrap_or(0) {
                    return Err(entry(EntryProblem::RequiresLaterBuild(id.clone())));
                }
            }
            if self.requirements_of(&tweak.id).iter().any(|required| required.id == tweak.id) {
                return Err(entry(EntryProblem::RequiresCycle));
            }
        }
        Ok(())
    }

    /// Every entry `id` requires, directly or through another, each once
    /// and after what it requires itself: turning them on in this order
    /// never turns one on before its own requirement. An ID the catalog
    /// lacks is left out. `id` itself is in the list only when its
    /// requirements lead back to it, which a checked catalog rules out.
    pub fn requirements_of(&self, id: &str) -> Vec<&Tweak> {
        fn visit<'a>(
            catalog: &'a Catalog,
            tweak: &'a Tweak,
            seen: &mut HashSet<&'a str>,
            ordered: &mut Vec<&'a Tweak>,
        ) {
            for required in tweak.requires.iter().filter_map(|id| catalog.get(id)) {
                if seen.insert(required.id.as_str()) {
                    visit(catalog, required, seen, ordered);
                    ordered.push(required);
                }
            }
        }
        let mut ordered = Vec::new();
        if let Some(tweak) = self.get(id) {
            visit(self, tweak, &mut HashSet::new(), &mut ordered);
        }
        ordered
    }

    /// The catalog with the descriptions of its entries emptied, as the
    /// service carries it: it applies the entries and describes none.
    pub fn without_texts(self) -> Self {
        Self { tweaks: self.tweaks.into_iter().map(Tweak::without_texts).collect() }
    }

    /// Fills in the descriptions the service's catalog doesn't have, from
    /// `described`. What an entry sets stays as the service said. An entry
    /// that `described` doesn't have, or that has its texts, is left as it
    /// is.
    pub fn take_texts(&mut self, described: &Self) {
        for tweak in self.tweaks.iter_mut().filter(|tweak| tweak.summary.is_empty()) {
            if let Some(described) = described.get(&tweak.id) {
                tweak.take_texts(described);
            }
        }
    }

    /// The entries `id` requires that aren't among `enabled`, in the order
    /// of [`Self::requirements_of`]. Empty when `id` may be turned on.
    pub fn unmet_requirements(&self, enabled: &[String], id: &str) -> Vec<&Tweak> {
        let mut unmet = self.requirements_of(id);
        unmet.retain(|required| required.id != id && !enabled.contains(&required.id));
        unmet
    }

    /// The entries among `enabled` that require `id`, directly or through
    /// another, in catalog order. Empty when `id` may be turned off.
    pub fn enabled_dependents(&self, enabled: &[String], id: &str) -> Vec<&Tweak> {
        self.tweaks
            .iter()
            .filter(|tweak| tweak.id != id && enabled.contains(&tweak.id))
            .filter(|tweak| self.requirements_of(&tweak.id).iter().any(|r| r.id == id))
            .collect()
    }

    /// Checks that IDs are unique and, with `entries`, every entry too,
    /// each before its ID.
    fn check(&self, entries: bool) -> Result<(), CatalogError> {
        let mut seen = HashSet::new();
        for tweak in &self.tweaks {
            let entry = |problem| CatalogError::Entry { id: tweak.id.clone(), problem };
            if entries {
                tweak.validate().map_err(entry)?;
            }
            if !seen.insert(tweak.id.as_str()) {
                return Err(entry(EntryProblem::DuplicateId));
            }
        }
        Ok(())
    }

    /// Looks an entry up by ID.
    pub fn get(&self, id: &str) -> Option<&Tweak> {
        self.tweaks.iter().find(|tweak| tweak.id == id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID: &str = r#"
[[tweak]]
id = "privacy.advertising-id"
title = "Turn off the advertising ID"
summary = "Apps can no longer use your advertising ID to personalise ads."
level = "simple"
category = "privacy"
source = "https://learn.microsoft.com/windows/privacy/manage-connections"

[[tweak.action]]
registry = { scope = "user", key = 'Software\Microsoft\Windows\CurrentVersion\AdvertisingInfo', name = "Enabled", data = { dword = 0 } }
"#;

    /// Returns the valid sample with one line replaced or appended, so each
    /// test changes exactly one property.
    fn with_change(from: &str, to: &str) -> String {
        assert!(VALID.contains(from), "fixture no longer contains {from:?}");
        VALID.replacen(from, to, 1)
    }

    fn problem_of(text: &str) -> EntryProblem {
        match Catalog::parse(text) {
            Err(CatalogError::Entry { problem, .. }) => problem,
            other => panic!("expected an entry problem | received: {other:?}"),
        }
    }

    #[test]
    fn valid_entry_parses_with_defaults() {
        let catalog = Catalog::parse(VALID).unwrap();
        let tweak = catalog.get("privacy.advertising-id").unwrap();
        assert_eq!(tweak.level, Level::Simple);
        assert_eq!(tweak.reboot, Reboot::None);
        assert!(tweak.is_reversible());
        assert_eq!(tweak.triggers_for(0), [Trigger::Logon, Trigger::Change]);
    }

    #[test]
    fn syntax_errors_are_reported() {
        let error = Catalog::parse("[[tweak]]\nid = 3").unwrap_err();
        assert!(matches!(error, CatalogError::Syntax(_)), "{error}");
    }

    #[test]
    fn simple_entry_that_weakens_is_rejected() {
        let text = with_change(
            "category = \"privacy\"",
            "category = \"security\"\ndirection = \"weakens\"\nrisk = \"Removes a mitigation.\"",
        );
        assert_eq!(problem_of(&text), EntryProblem::SimpleWeakens);
    }

    #[test]
    fn simple_entry_that_is_not_reversible_is_rejected() {
        let text = with_change(
            "registry = { scope = \"user\", key = 'Software\\Microsoft\\Windows\\CurrentVersion\\AdvertisingInfo', name = \"Enabled\", data = { dword = 0 } }",
            "command = { apply = { program = 'C:\\x.exe' }, run-as = \"system\", timeout-secs = 5 }",
        );
        assert_eq!(problem_of(&text), EntryProblem::SimpleNotReversible);
    }

    #[test]
    fn security_entry_needs_a_direction() {
        let text = with_change("category = \"privacy\"", "category = \"security\"");
        assert_eq!(problem_of(&text), EntryProblem::SecurityWithoutDirection);
    }

    #[test]
    fn weakening_entry_needs_a_risk_text() {
        let text = with_change(
            "level = \"simple\"",
            "level = \"advanced\"\ndirection = \"weakens\"\nrisk = \"  \"",
        );
        assert_eq!(problem_of(&text), EntryProblem::WeakensWithoutRisk);
    }

    #[test]
    fn source_must_be_https() {
        let text = with_change("https://learn", "http://learn");
        assert_eq!(problem_of(&text), EntryProblem::InvalidSource);
    }

    #[test]
    fn malformed_ids_are_rejected() {
        for id in ["Privacy.Ad", "privacy", "privacy..ad", "privacy.ad id"] {
            let text = with_change("privacy.advertising-id", id);
            assert_eq!(problem_of(&text), EntryProblem::InvalidId, "{id}");
        }
    }

    #[test]
    fn the_history_id_of_the_power_settings_is_never_a_catalog_id() {
        // The History page shows a line with this ID as the power settings'
        // and not as a tweak's, which only holds while no tweak can have it.
        let text = with_change("privacy.advertising-id", crate::message::POWER_HISTORY_ID);
        assert_eq!(
            problem_of(&text),
            EntryProblem::InvalidId,
            "(catalog id {:?}): expected it refused as an ID",
            crate::message::POWER_HISTORY_ID
        );
    }

    #[test]
    fn the_history_id_of_a_tuned_device_is_never_a_catalog_id() {
        // The History page shows a line with this ID under the device's
        // name and not under a tweak's, which only holds while no tweak can
        // have it, whatever the device is called and whatever categories
        // the catalog gets.
        for key in ["gpu.amd-699f.bus-3", "gpu", "tuning"] {
            let id = crate::message::tuning_history_id(key);
            let text = with_change("privacy.advertising-id", &id);
            assert_eq!(
                problem_of(&text),
                EntryProblem::InvalidId,
                "(catalog id {id:?}): expected it refused as an ID"
            );
        }
    }

    #[test]
    fn invalid_action_names_the_field() {
        let text = with_change("key = 'Software", "key = 'HKCU\\Software");
        match problem_of(&text) {
            EntryProblem::Action(error) => assert_eq!(error.field, "registry.key"),
            other => panic!("expected an action problem | received: {other:?}"),
        }
    }

    #[test]
    fn duplicate_ids_across_files_are_rejected() {
        let error = Catalog::parse_all([VALID, VALID]).unwrap_err();
        assert_eq!(
            error,
            CatalogError::Entry {
                id: "privacy.advertising-id".into(),
                problem: EntryProblem::DuplicateId
            }
        );
    }

    #[test]
    fn a_bad_entry_in_a_later_file_is_reported_as_parsing_that_file_reports_it() {
        let bad = with_change("key = 'Software", "key = 'HKCU\\Software");
        let alone = Catalog::parse(&bad).unwrap_err();
        let other_file = VALID.replace("privacy.advertising-id", "privacy.other");
        assert_eq!(
            Catalog::parse_all([other_file.as_str(), bad.as_str()]).unwrap_err(),
            alone,
            "(bad entry in the second file): expected the error of parsing it alone"
        );
    }

    #[test]
    fn a_duplicate_inside_one_file_is_reported_by_parse_and_parse_all() {
        let twice = format!("{VALID}\n{VALID}");
        let expected = CatalogError::Entry {
            id: "privacy.advertising-id".into(),
            problem: EntryProblem::DuplicateId,
        };
        assert_eq!(Catalog::parse(&twice).unwrap_err(), expected, "(parse of one file)");
        assert_eq!(Catalog::parse_all([twice.as_str()]).unwrap_err(), expected, "(parse_all)");
    }

    #[test]
    fn files_with_different_ids_merge_in_order() {
        let other_file = VALID.replace("privacy.advertising-id", "privacy.other");
        let merged = Catalog::parse_all([VALID, other_file.as_str()]).unwrap();
        let ids: Vec<&str> = merged.tweaks.iter().map(|tweak| tweak.id.as_str()).collect();
        assert_eq!(ids, ["privacy.advertising-id", "privacy.other"], "(merged IDs): in file order");
    }

    #[test]
    fn owned_texts_made_one_at_a_time_merge_like_borrowed_ones() {
        let other_file = VALID.replace("privacy.advertising-id", "privacy.other");
        let made_lazily = [VALID, other_file.as_str()].map(str::to_owned).into_iter();
        assert_eq!(
            Catalog::parse_all(made_lazily).unwrap(),
            Catalog::parse_all([VALID, other_file.as_str()]).unwrap(),
            "(parse_all over Strings): expected the catalog of the borrowed texts"
        );
    }

    /// The valid sample under another ID, with `extra` lines after the ID.
    fn entry(id: &str, extra: &str) -> String {
        VALID.replace("id = \"privacy.advertising-id\"", &format!("id = \"{id}\"\n{extra}"))
    }

    fn requirement_problem(files: &[String]) -> (String, EntryProblem) {
        match Catalog::parse_all(files) {
            Err(CatalogError::Entry { id, problem }) => (id, problem),
            other => panic!("expected an entry problem | received: {other:?}"),
        }
    }

    fn ids(tweaks: &[&Tweak]) -> Vec<String> {
        tweaks.iter().map(|tweak| tweak.id.clone()).collect()
    }

    #[test]
    fn a_requirement_in_another_file_is_accepted() {
        let files = [entry("privacy.top", "requires = [\"other.base\"]"), entry("other.base", "")];
        let catalog = Catalog::parse_all(&files).unwrap();
        assert_eq!(catalog.get("privacy.top").unwrap().requires, ["other.base"]);
        assert_eq!(catalog.get("other.base").unwrap().requires, [""; 0]);
        assert_eq!(catalog.validate(), Ok(()), "(validate of the merged catalog)");
    }

    #[test]
    fn broken_requirements_are_rejected_by_rule() {
        let weakening = "level = \"advanced\"\ndirection = \"weakens\"\nrisk = \"A risk.\"";
        let cases: [(&str, Vec<String>, EntryProblem); 8] = [
            (
                "an unknown ID",
                vec![entry("privacy.top", "requires = [\"other.none\"]")],
                EntryProblem::RequiresUnknown("other.none".into()),
            ),
            (
                "its own ID",
                vec![entry("privacy.top", "requires = [\"privacy.top\"]")],
                EntryProblem::RequiresItself,
            ),
            (
                "a cycle",
                vec![
                    entry("privacy.top", "requires = [\"privacy.mid\"]"),
                    entry("privacy.mid", "requires = [\"privacy.top\"]"),
                ],
                EntryProblem::RequiresCycle,
            ),
            (
                "a check",
                vec![
                    entry("privacy.top", "requires = [\"privacy.check\"]"),
                    entry("privacy.check", "audit = true"),
                ],
                EntryProblem::RequiresCheck("privacy.check".into()),
            ),
            (
                "a weakening entry",
                vec![
                    entry("privacy.top", "requires = [\"privacy.weak\"]"),
                    entry("privacy.weak", weakening).replacen("level = \"simple\"\n", "", 1),
                ],
                EntryProblem::RequiresWeakening("privacy.weak".into()),
            ),
            (
                "an advanced entry from a simple one",
                vec![
                    entry("privacy.top", "requires = [\"privacy.deep\"]"),
                    entry("privacy.deep", "").replace("\"simple\"", "\"advanced\""),
                ],
                EntryProblem::RequiresHigherLevel("privacy.deep".into()),
            ),
            (
                "an entry of a later build",
                vec![
                    entry("privacy.top", "min-build = 22621\nrequires = [\"privacy.new\"]"),
                    entry("privacy.new", "min-build = 26100"),
                ],
                EntryProblem::RequiresLaterBuild("privacy.new".into()),
            ),
            (
                "a requirement on a weakening entry",
                vec![
                    entry("privacy.top", &format!("{weakening}\nrequires = [\"privacy.base\"]"))
                        .replacen("level = \"simple\"\n", "", 1),
                    entry("privacy.base", ""),
                ],
                EntryProblem::WeakensWithRequirement,
            ),
        ];
        for (name, files, expected) in cases {
            let (id, problem) = requirement_problem(&files);
            assert_eq!(
                (id.as_str(), &problem),
                ("privacy.top", &expected),
                "({name}): expected privacy.top rejected with {expected:?}"
            );
            assert!(!problem.to_string().is_empty(), "({name}): expected a message");
        }
    }

    #[test]
    fn parsing_one_file_leaves_requirements_to_the_merged_catalog() {
        let alone = entry("privacy.top", "requires = [\"other.base\"]");
        let catalog = Catalog::parse(&alone).unwrap();
        assert_eq!(
            catalog.validate(),
            Err(CatalogError::Entry {
                id: "privacy.top".into(),
                problem: EntryProblem::RequiresUnknown("other.base".into()),
            }),
            "(validate of one file whose requirement is elsewhere)"
        );
    }

    /// `top` requires `mid` and `side`; `mid` requires `base`.
    #[test]
    fn texts_taken_out_come_back_from_a_described_catalog() {
        let text = VALID.replace(
            "level = \"advanced\"",
            "level = \"advanced\"\ndetail = \"How.\"\nside-effects = \"What else.\"",
        );
        let full = Catalog::parse(&text).unwrap();
        let mut bare = full.clone().without_texts();
        for (bare, full) in bare.tweaks.iter().zip(&full.tweaks) {
            assert_eq!(
                (&bare.id, &bare.title, &bare.actions, bare.risk.is_some()),
                (&full.id, &full.title, &full.actions, full.risk.is_some()),
                "(without texts): expected what the service uses unchanged"
            );
            let texts = [&bare.summary, &bare.detail, &bare.side_effects, &bare.source];
            assert!(texts.iter().all(|text| text.is_empty()), "({}): {texts:?}", bare.id);
        }
        bare.take_texts(&full);
        assert_eq!(bare, full);

        // An entry the described catalog lacks keeps its title only, and one
        // that has its texts keeps those.
        let mut unknown = full.clone().without_texts();
        unknown.take_texts(&Catalog::default());
        assert_eq!(unknown, full.clone().without_texts());
        let mut other = full.clone();
        other.tweaks[0].summary = "Another version's text.".into();
        let expected = other.clone();
        other.take_texts(&full);
        assert_eq!(other, expected);
    }

    fn chain() -> Catalog {
        Catalog::parse_all([
            entry("privacy.top", "requires = [\"privacy.mid\", \"privacy.side\"]"),
            entry("privacy.mid", "requires = [\"privacy.base\"]"),
            entry("privacy.base", ""),
            entry("privacy.side", ""),
            entry("privacy.alone", ""),
        ])
        .unwrap()
    }

    #[test]
    fn requirements_are_listed_through_the_chain_each_after_its_own() {
        let catalog = chain();
        assert_eq!(
            ids(&catalog.requirements_of("privacy.top")),
            ["privacy.base", "privacy.mid", "privacy.side"]
        );
        assert_eq!(ids(&catalog.requirements_of("privacy.alone")), [""; 0]);
        assert_eq!(ids(&catalog.requirements_of("privacy.none")), [""; 0], "(an unknown ID)");
    }

    #[test]
    fn unmet_requirements_leave_out_what_is_on() {
        let catalog = chain();
        let enabled = ["privacy.mid".to_owned()];
        assert_eq!(
            ids(&catalog.unmet_requirements(&enabled, "privacy.top")),
            ["privacy.base", "privacy.side"],
            "(mid on, its own requirement off): expected base still listed"
        );
        let all = ["privacy.base", "privacy.mid", "privacy.side"].map(str::to_owned);
        assert_eq!(ids(&catalog.unmet_requirements(&all, "privacy.top")), [""; 0]);
    }

    #[test]
    fn enabled_dependents_are_found_through_the_chain() {
        let catalog = chain();
        let enabled =
            ["privacy.top", "privacy.mid", "privacy.base", "privacy.alone"].map(str::to_owned);
        assert_eq!(
            ids(&catalog.enabled_dependents(&enabled, "privacy.base")),
            ["privacy.top", "privacy.mid"]
        );
        assert_eq!(ids(&catalog.enabled_dependents(&enabled, "privacy.top")), [""; 0]);
        let only_base = ["privacy.base".to_owned()];
        assert_eq!(
            ids(&catalog.enabled_dependents(&only_base, "privacy.base")),
            [""; 0],
            "(dependents that are off): expected none"
        );
    }

    #[test]
    fn catalog_survives_the_wire_encoding() {
        let catalog = Catalog::parse(VALID).unwrap();
        let wire = postcard::to_stdvec(&catalog).unwrap();
        assert_eq!(postcard::from_bytes::<Catalog>(&wire).unwrap(), catalog);
    }
}
