//! Per-user choices about the app itself: level, theme and hidden sensors.
//!
//! They live in a small TOML file under the user's local application data.
//! Nothing in it affects the system, so the app owns it without the service.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::{fs, io};

use serde::{Deserialize, Serialize};
use syspilot_proto::update::CompanionTheme;

use crate::model::ViewLevel;

/// File name inside the app's local data directory. Uninstalling removes
/// it, so the service's side knows the name too.
const FILE_NAME: &str = syspilot_proto::APP_PREFERENCES_FILE;

/// Which colours the app uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Theme {
    /// Whatever Windows is set to.
    #[default]
    System,
    /// Light.
    Light,
    /// Dark.
    Dark,
}

impl Theme {
    /// Every theme, in display order.
    pub const ALL: [Self; 3] = [Self::System, Self::Light, Self::Dark];

    /// Display name.
    pub fn name(self) -> &'static str {
        match self {
            Self::System => "Use Windows setting",
            Self::Light => "Light",
            Self::Dark => "Dark",
        }
    }

    /// The same choice, as the update companion is told it.
    pub fn for_companion(self) -> CompanionTheme {
        match self {
            Self::System => CompanionTheme::System,
            Self::Light => CompanionTheme::Light,
            Self::Dark => CompanionTheme::Dark,
        }
    }
}

/// The user's choices.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", default)]
pub struct Preferences {
    /// How much of the product is shown.
    pub level: ViewLevel,
    /// Whether the user has read the note shown before the Advanced level
    /// is used for the first time.
    pub advanced_acknowledged: bool,
    /// Colours.
    pub theme: Theme,
    /// Keys of the sensors the user hid from the Sensors page, e.g. a
    /// motherboard input nothing is connected to.
    pub hidden_sensors: BTreeSet<String>,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            level: ViewLevel::Simple,
            advanced_acknowledged: false,
            theme: Theme::System,
            hidden_sensors: BTreeSet::new(),
        }
    }
}

/// Where the preferences of `instance_name` are stored, given the value of
/// `%LOCALAPPDATA%`.
pub fn file_in(local_app_data: &Path, instance_name: &str) -> PathBuf {
    local_app_data.join(instance_name).join(FILE_NAME)
}

/// Reads the preferences. A missing or unreadable file gives the defaults:
/// losing them costs the user two clicks, so it is not worth an error.
pub fn load(file: &Path) -> Preferences {
    fs::read_to_string(file).ok().and_then(|text| toml::from_str(&text).ok()).unwrap_or_default()
}

/// Writes the preferences, creating the directory if needed.
///
/// The text goes to a sibling file that is then renamed over `file`, so a
/// full disk or a crash in the middle of the write leaves the old
/// preferences, not half of the new ones (which [`load`] would read as the
/// defaults).
pub fn save(file: &Path, preferences: &Preferences) -> io::Result<()> {
    if let Some(directory) = file.parent() {
        fs::create_dir_all(directory)?;
    }
    let text = toml::to_string(preferences).map_err(io::Error::other)?;
    let sibling = sibling_of(file, std::process::id());
    let written = fs::write(&sibling, text).and_then(|()| fs::rename(&sibling, file));
    if written.is_err() {
        // Nothing to do if it can't be removed either.
        let _ = fs::remove_file(&sibling);
    }
    written
}

/// The file a save by the process `id` writes before it renames it over
/// `file`. Two windows of one instance may save at the same moment: with one
/// name for both, the first rename would put a file the other still writes
/// to in place of the preferences.
fn sibling_of(file: &Path, id: u32) -> PathBuf {
    file.with_extension(format!("{id}.tmp"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scratch::ScratchDirectory;

    #[test]
    fn each_process_writes_to_a_sibling_file_of_its_own() {
        let file = Path::new(r"C:\Data\app.toml");
        assert_eq!(sibling_of(file, 7), Path::new(r"C:\Data\app.7.tmp"));
        assert_ne!(sibling_of(file, 7), sibling_of(file, 8), "(two processes)");
    }

    #[test]
    fn the_companion_is_told_the_theme_the_app_uses() {
        assert_eq!(Theme::System.for_companion(), CompanionTheme::System);
        assert_eq!(Theme::Light.for_companion(), CompanionTheme::Light);
        assert_eq!(Theme::Dark.for_companion(), CompanionTheme::Dark);
    }

    #[test]
    fn preferences_survive_a_save_and_load() {
        let scratch = ScratchDirectory::new("round-trip");
        let file = file_in(scratch.path(), "SysPilot-Test.ui");
        assert!(file.ends_with(r"SysPilot-Test.ui\app.toml"), "{file:?}");

        let chosen = Preferences {
            level: ViewLevel::Advanced,
            advanced_acknowledged: true,
            theme: Theme::Dark,
            hidden_sensors: BTreeSet::from(["board.temp.auxtin1".to_owned()]),
        };
        save(&file, &chosen).unwrap();
        assert_eq!(load(&file), chosen);
        let text = fs::read_to_string(&file).unwrap();
        assert!(text.contains("level = \"advanced\""), "{text}");
    }

    #[test]
    fn a_save_that_fails_leaves_the_old_preferences_in_place() {
        let scratch = ScratchDirectory::new("failed-save");
        let file = file_in(scratch.path(), "SysPilot-Test.ui");
        let before = Preferences { theme: Theme::Light, ..Preferences::default() };
        save(&file, &before).unwrap();
        // A folder where the sibling file would go makes the write fail
        // before the old file is touched. A save that writes to the file
        // itself doesn't need the sibling and so goes through.
        fs::create_dir(sibling_of(&file, std::process::id())).unwrap();

        let after = Preferences { theme: Theme::Dark, ..Preferences::default() };
        let outcome = save(&file, &after);
        assert!(
            outcome.is_err(),
            "(save with the sibling file blocked): expected an error | received: {outcome:?}"
        );
        assert_eq!(
            load(&file),
            before,
            "(preferences after the failed save): expected the old ones"
        );
    }

    #[test]
    fn a_save_leaves_no_sibling_file_behind() {
        let scratch = ScratchDirectory::new("no-sibling");
        let file = file_in(scratch.path(), "SysPilot-Test.ui");
        save(&file, &Preferences::default()).unwrap();
        save(&file, &Preferences { theme: Theme::Dark, ..Preferences::default() }).unwrap();
        let names: Vec<_> = fs::read_dir(file.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(
            names,
            [std::ffi::OsString::from(FILE_NAME)],
            "(files in the preferences folder): expected only the preferences"
        );
    }

    #[test]
    fn a_file_from_before_hidden_sensors_hides_nothing() {
        let scratch = ScratchDirectory::new("older");
        let file = file_in(scratch.path(), "SysPilot-Test.ui");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "level = \"advanced\"\ntheme = \"dark\"\n").unwrap();
        let loaded = load(&file);
        assert_eq!(loaded.level, ViewLevel::Advanced, "(older file): expected its level kept");
        assert!(loaded.hidden_sensors.is_empty(), "{:?}", loaded.hidden_sensors);
    }

    #[test]
    fn missing_or_damaged_file_gives_the_defaults() {
        let scratch = ScratchDirectory::new("damaged");
        let file = file_in(scratch.path(), "SysPilot-Test.ui");
        assert_eq!(load(&file), Preferences::default());

        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "level = 7\n").unwrap();
        assert_eq!(load(&file), Preferences::default());
        assert_eq!(Preferences::default().level, ViewLevel::Simple);
    }

    #[test]
    fn unknown_keys_from_a_newer_version_are_ignored() {
        let scratch = ScratchDirectory::new("newer");
        let file = file_in(scratch.path(), "SysPilot-Test.ui");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "theme = \"light\"\nsomething-new = true\n").unwrap();
        assert_eq!(load(&file).theme, Theme::Light);
    }
}
