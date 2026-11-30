//! What the service and its updater exchange.
//!
//! The service never talks to the network and never runs an installer. When
//! it is time to look for a new version, or to install one, it starts
//! `syspilot-update.exe` from its own directory with one command and reads
//! one line from its standard output. Both always come from the same build,
//! so this carries no version.
//!
//! | Command               | Line on success                         |
//! | --------------------- | --------------------------------------- |
//! | `check`               | `current`, or `available <version>`     |
//! | `install <directory>` | `installing <version>`                  |
//!
//! A failure is a non-zero exit code and a sentence on standard error.

/// File name of the updater executable, next to the service's.
pub const UPDATER_EXECUTABLE: &str = "syspilot-update.exe";
/// The updater's command that looks for a new version.
pub const CHECK_COMMAND: &str = "check";
/// The updater's command that downloads, verifies and installs.
pub const INSTALL_COMMAND: &str = "install";
/// File name of Windows Installer's log of the last update, in the update
/// directory.
pub const INSTALL_LOG: &str = "install.log";
/// File name of the update companion: the window the app hands over to
/// while an update it started installs, next to the app.
pub const COMPANION_EXECUTABLE: &str = "syspilot-companion.exe";
/// What a download is called until it has been verified.
pub const PARTIAL_SUFFIX: &str = ".part";

/// Whether the file `name` in the update directory is what an earlier download
/// left: a package (`.msi`) or a partial download ([`PARTIAL_SUFFIX`]), in any
/// letter case. The installation log and anything else are not.
///
/// The updater clears these before its next download and the service after an
/// installation, so both decide with this one rule.
pub fn is_download_leftover(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.ends_with(".msi") || name.ends_with(PARTIAL_SUFFIX)
}

/// The colours the app hands to the update companion with `--theme`, so
/// that its window looks like the app the user just left.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompanionTheme {
    /// Whatever Windows is set to, followed as it changes.
    System,
    /// Light.
    Light,
    /// Dark.
    Dark,
}

impl CompanionTheme {
    /// Every theme.
    pub const ALL: [Self; 3] = [Self::System, Self::Light, Self::Dark];

    /// The value on the companion's command line.
    pub fn argument(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    /// Reads a value written by [`Self::argument`].
    pub fn parse(argument: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|theme| theme.argument() == argument)
    }
}

/// Longest version text accepted from the updater.
const VERSION_MAX: usize = 32;

/// What the updater found or did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdaterReport {
    /// The newest published version is not newer than this one.
    Current,
    /// A newer version is published and signed.
    Available(String),
    /// The new version was verified and Windows Installer has been started.
    Installing(String),
}

/// Whether `text` looks like a version: digits and dots, e.g. `0.2.1`. The
/// service shows it to the user, so nothing else may come through.
fn is_version(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= VERSION_MAX
        && text.split('.').all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

impl UpdaterReport {
    /// The line the updater prints.
    pub fn to_line(&self) -> String {
        match self {
            Self::Current => "current".to_owned(),
            Self::Available(version) => format!("available {version}"),
            Self::Installing(version) => format!("installing {version}"),
        }
    }

    /// Reads the updater's output. `None` for anything that is not exactly
    /// one of the lines above.
    pub fn parse_line(output: &str) -> Option<Self> {
        let mut words = output.trim().split(' ');
        let report = match (words.next()?, words.next()) {
            ("current", None) => Self::Current,
            ("available", Some(version)) if is_version(version) => {
                Self::Available(version.to_owned())
            }
            ("installing", Some(version)) if is_version(version) => {
                Self::Installing(version.to_owned())
            }
            _ => return None,
        };
        words.next().is_none().then_some(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_report_survives_its_line() {
        let reports = [
            UpdaterReport::Current,
            UpdaterReport::Available("0.2.1".into()),
            UpdaterReport::Installing("12.0.345".into()),
        ];
        for report in reports {
            let line = report.to_line();
            assert_eq!(UpdaterReport::parse_line(&format!("{line}\r\n")), Some(report), "{line}");
        }
    }

    #[test]
    fn anything_but_one_known_line_is_refused() {
        for output in [
            "",
            "current 0.2.1",
            "available",
            "available v0.2.1",
            "available 0.2.1 now",
            "available 0..1",
            "available 0.2.1\navailable 0.2.2",
            "installing <script>",
            "Available 0.2.1",
        ] {
            assert_eq!(
                UpdaterReport::parse_line(output),
                None,
                "(updater output): expected {output:?} to be refused"
            );
        }
        let long = format!("available {}", "1".repeat(VERSION_MAX + 1));
        assert_eq!(UpdaterReport::parse_line(&long), None);
    }

    #[test]
    fn packages_and_partial_downloads_are_leftovers_in_any_case() {
        for name in [
            "SysPilot-0.2.1-x64.msi",
            "SysPilot-0.2.0-x64.MSI",
            "SysPilot-0.2.1-x64.msi.part",
            "SysPilot-0.2.1-x64.MSI.PART",
            ".part",
        ] {
            assert!(
                is_download_leftover(name),
                "(update directory): expected {name:?} to be a leftover | received: kept"
            );
        }
    }

    #[test]
    fn the_log_and_other_files_are_not_leftovers() {
        for name in [INSTALL_LOG, "SysPilot-0.2.1-x64.msi.sig", "part", "msi.txt", "partial", ""] {
            assert!(
                !is_download_leftover(name),
                "(update directory): expected {name:?} to stay | received: a leftover"
            );
        }
    }

    #[test]
    fn every_companion_theme_survives_its_argument() {
        for theme in CompanionTheme::ALL {
            assert_eq!(CompanionTheme::parse(theme.argument()), Some(theme), "{theme:?}");
        }
        for other in ["", "Dark", "auto", "high-contrast"] {
            assert_eq!(
                CompanionTheme::parse(other),
                None,
                "(--theme): expected {other:?} to be refused | received: a theme"
            );
        }
    }
}
