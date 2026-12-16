//! Requests and responses for changing process scheduling settings.

use serde::{Deserialize, Serialize};

use crate::process::{ProcessId, Settings};

/// An elevated process policy request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Change {
    /// Changes the settings of one running process.
    Once {
        /// Running process identity.
        id: ProcessId,
        /// Executable path as observed by Windows.
        path: String,
        /// Settings to change.
        settings: Settings,
    },
    /// Saves a launch rule and applies it to current matches.
    Save(Rule),
    /// Removes a rule and restores settings on its remaining instances.
    Remove {
        /// Executable path of the rule.
        path: String,
    },
    /// Retries restoration for a removed rule. Refused if the path has been saved again.
    RetryRestore {
        /// Executable path of the removed rule.
        path: String,
    },
}

/// Scheduling settings applied to each instance of an executable on launch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    /// Recheck matched instances after launch.
    pub keep: bool,
    /// Full executable path as observed by Windows.
    pub path: String,
    /// Settings to apply.
    pub settings: Settings,
}

/// Whether two executable paths name the same file as far as a rule is
/// concerned. Windows ignores case in paths, and an image path keeps the
/// case the program was started with, so `C:\Apps\Editor.exe` and
/// `c:\apps\editor.exe` are one rule. Other spellings of a path, such as a
/// short `PROGRA~1` name, aren't matched; Windows reports full long paths.
// One copy for every caller: inlined, it pushed the service over its size
// budget (docs/architecture/overhead.md).
#[inline(never)]
pub fn same_image(left: &str, right: &str) -> bool {
    left.chars().flat_map(char::to_lowercase).eq(right.chars().flat_map(char::to_lowercase))
}

/// The rule among `rules` for the executable at `path`, matched as
/// [`same_image`] does.
pub fn rule_for<'a>(rules: &'a [Rule], path: Option<&str>) -> Option<&'a Rule> {
    let path = path?;
    rules.iter().find(|rule| same_image(&rule.path, path))
}

/// Saved process rules and the latest process changes, newest first.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    /// Instances paused after repeated mismatches or inspection failures.
    pub paused: Vec<ProcessId>,
    /// Launch rules.
    pub rules: Vec<Rule>,
    /// Removed paths with running instances still awaiting restoration.
    pub pending_restorations: Vec<String>,
    /// Process changes and failures since the service started.
    pub history: Vec<String>,
}

/// The service's on-disk process rules and restoration snapshots.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredRules {
    /// Launch rules.
    pub rules: Vec<Rule>,
    /// Original values of settings SysPilot attempted to change.
    pub originals: Vec<Original>,
}

/// Original values before a process rule took effect.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Original {
    /// Identity of the running instance.
    pub id: ProcessId,
    /// Executable path of the instance.
    pub path: String,
    /// Original values of the settings affected by the rule.
    pub settings: Settings,
}

impl StoredRules {
    /// Decodes the service's versioned hex-encoded postcard document.
    pub fn decode(text: &str) -> Result<Self, String> {
        let (version, hex) = text.split_once('\n').unwrap_or((text, ""));
        if version != "2" {
            return Err(format!("(process rules schema): expected 2 | received: {version:?}"));
        }
        if hex.len() % 2 != 0 {
            return Err("(process rules data): expected hex pairs | received: odd length".into());
        }
        let bytes: Result<Vec<_>, _> = (0..hex.len())
            .step_by(2)
            .map(|at| {
                hex.get(at..at + 2)
                    .filter(|pair| pair.bytes().all(|digit| digit.is_ascii_hexdigit()))
                    .and_then(|pair| u8::from_str_radix(pair, 16).ok())
                    .ok_or_else(|| {
                        format!("(process rules data): expected a hex pair at byte {at} | received: invalid encoding")
                    })
            })
            .collect();
        let bytes = bytes?;
        let (state, remainder) = postcard::take_from_bytes(&bytes).map_err(|error| {
            format!("(process rules data): expected a saved document | received: {error}")
        })?;
        if !remainder.is_empty() {
            return Err(format!(
                "(process rules data): expected no trailing bytes | received: {}",
                remainder.len()
            ));
        }
        Ok(state)
    }

    /// Encodes the document for atomic replacement by the service.
    pub fn encode(&self) -> Result<String, String> {
        const DIGITS: &[u8; 16] = b"0123456789abcdef";
        let bytes = postcard::to_stdvec(self).map_err(|error| error.to_string())?;
        let mut text = String::with_capacity(2 + 2 * bytes.len());
        text.push_str("2\n");
        for byte in bytes {
            text.push(char::from(DIGITS[usize::from(byte >> 4)]));
            text.push(char::from(DIGITS[usize::from(byte & 15)]));
        }
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::Priority;

    #[test]
    fn process_rules_round_trip_with_a_restoration_snapshot() {
        let path = r"C:\Users\User\App.exe".to_owned();
        let state = StoredRules {
            rules: vec![Rule {
                keep: true,
                path: path.clone(),
                settings: Settings { priority: Some(Priority::Low), eco: None },
            }],
            originals: vec![Original {
                id: ProcessId { pid: 22, created: 133_000_000_000_000_000 },
                path,
                settings: Settings { priority: Some(Priority::Normal), eco: None },
            }],
        };
        let document = state.encode().unwrap();
        assert_eq!(
            StoredRules::decode(&document).unwrap(),
            state,
            "(process rules): expected the saved rules and original settings | received: {document}"
        );
    }

    #[test]
    fn image_paths_match_regardless_of_case() {
        for (left, right, same) in [
            (r"C:\Apps\Editor.exe", r"c:\apps\editor.exe", true),
            (r"C:\Apps\Ünïcode.exe", r"C:\APPS\ÜNÏCODE.EXE", true),
            (r"C:\Apps\Editor.exe", r"C:\Apps\Editor2.exe", false),
            (r"C:\Apps\Editor.exe", r"D:\Apps\Editor.exe", false),
        ] {
            assert_eq!(
                same_image(left, right),
                same,
                "(same image {left:?} and {right:?}): expected {same} | received: {}",
                !same
            );
        }
    }

    #[test]
    fn a_rule_is_found_for_its_path_in_any_case() {
        let rules = [Rule {
            keep: false,
            path: r"C:\Apps\Editor.exe".into(),
            settings: Settings::default(),
        }];
        for (path, found) in [
            (Some(r"c:\apps\EDITOR.exe"), true),
            (Some(r"C:\Apps\Other.exe"), false),
            (None, false),
        ] {
            assert_eq!(
                rule_for(&rules, path).is_some(),
                found,
                "(rule for {path:?}): expected found: {found} | received: {}",
                !found
            );
        }
    }

    #[test]
    fn process_rules_reject_an_unknown_schema() {
        let error = StoredRules::decode("1\n0000").unwrap_err();
        assert_eq!(
            error, "(process rules schema): expected 2 | received: \"1\"",
            "(process rules schema 1): expected the unsupported schema error | received: {error}"
        );
    }

    #[test]
    fn process_rules_reject_invalid_or_trailing_bytes() {
        for (text, expected) in [
            ("2\n0", "odd length"),
            ("2\n\u{e9}", "invalid encoding"),
            ("2\n000000", "expected no trailing bytes"),
        ] {
            let error = StoredRules::decode(text).unwrap_err();
            assert!(
                error.contains(expected),
                "(process rules data {text:?}): expected error containing {expected:?} | received: {error}"
            );
        }
    }
}
