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
//! A failure is a non-zero exit code and, on standard error, a line that
//! [`UpdateFailure::parse_line`] reads (`unreachable <problem>`,
//! `no-release`), or a sentence in the updater's own words for anything
//! else. A line is followed by its English sentence, for whoever runs the
//! updater by hand.

use std::fs;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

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
/// The updater clears these before its next download and the service before
/// a look, both through [`clear_downloads`], so both decide with this one
/// rule.
pub fn is_download_leftover(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.ends_with(".msi") || name.ends_with(PARTIAL_SUFFIX)
}

/// Removes what earlier downloads left in `directory`, by the rule of
/// [`is_download_leftover`]: the log of the last installation and anything
/// else stay.
///
/// Best effort: a leftover that can't be removed now (something still holds
/// it open, such as a virus scanner or an updater that was just ended) is
/// skipped, so one stuck file never keeps a download from starting. A skipped
/// leftover is removed by a later call, and never read in the meantime: the
/// updater installs the package it has just verified, by its own name, and
/// never writes to a leftover of the same name: it fails there with a message
/// that says something still has the last download open.
///
/// Fails only when `directory` can't be listed.
pub fn clear_downloads(directory: &Path) -> io::Result<()> {
    for entry in fs::read_dir(directory)?.flatten() {
        let path = entry.path();
        if path.is_file() && is_download_leftover(&entry.file_name().to_string_lossy()) {
            let _ = fs::remove_file(&path);
        }
    }
    Ok(())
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

/// What went wrong reaching the release server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NetworkProblem {
    /// The server took too long to answer.
    TimedOut,
    /// The server's name couldn't be found, as when the PC is offline.
    NameNotFound,
    /// The connection couldn't be made, or was cut.
    ConnectionFailed,
    /// The server's certificate couldn't be trusted.
    CertificateUntrusted,
    /// Another WinHTTP error, by number.
    Other(u32),
}

impl NetworkProblem {
    /// The problem for a WinHTTP error number.
    pub fn from_code(code: u32) -> Self {
        match code {
            12002 => Self::TimedOut,
            12007 => Self::NameNotFound,
            12029 | 12030 => Self::ConnectionFailed,
            12175 => Self::CertificateUntrusted,
            other => Self::Other(other),
        }
    }

    /// The word of the updater's line, and back.
    fn word(self) -> String {
        match self {
            Self::TimedOut => "timed-out".to_owned(),
            Self::NameNotFound => "name-not-found".to_owned(),
            Self::ConnectionFailed => "connection-failed".to_owned(),
            Self::CertificateUntrusted => "certificate".to_owned(),
            Self::Other(code) => code.to_string(),
        }
    }

    fn from_word(word: &str) -> Option<Self> {
        Some(match word {
            "timed-out" => Self::TimedOut,
            "name-not-found" => Self::NameNotFound,
            "connection-failed" => Self::ConnectionFailed,
            "certificate" => Self::CertificateUntrusted,
            other => Self::Other(other.parse().ok()?),
        })
    }
}

impl std::fmt::Display for NetworkProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TimedOut => f.write_str("the server took too long to answer"),
            Self::NameNotFound => {
                f.write_str("the server's name couldn't be found; is this PC online?")
            }
            Self::ConnectionFailed => f.write_str("the connection couldn't be made or was cut"),
            Self::CertificateUntrusted => {
                f.write_str("the server's certificate couldn't be trusted")
            }
            Self::Other(code) => write!(f, "network error {code}"),
        }
    }
}

/// Why the last check or installation didn't work, as data, so that the
/// app and the companion say it in their language.
/// [`Display`](std::fmt::Display) is the English of the command line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UpdateFailure {
    /// The release server couldn't be reached.
    Unreachable(NetworkProblem),
    /// No release is published yet.
    NoRelease,
    /// The updater stopped, in its own technical words: a server answer
    /// it didn't expect, a package that failed a check.
    Updater(String),
    /// The updater didn't finish in time and was ended.
    TimedOut {
        /// How long it had, in milliseconds.
        limit_ms: u64,
    },
    /// The updater ended without saying why.
    Silent,
    /// The updater couldn't be started.
    NotStarted(String),
    /// Windows Installer was started, but the new version didn't install.
    NotInstalled {
        /// Windows Installer's log.
        log: String,
    },
}

/// The server updates come from.
pub const RELEASE_HOST: &str = "github.com";

impl UpdateFailure {
    /// The updater's first line on standard error for this failure, when it
    /// is one the line says; `None` for one only the service sees or one in
    /// the updater's own words.
    pub fn to_line(&self) -> Option<String> {
        match self {
            Self::Unreachable(problem) => Some(format!("unreachable {}", problem.word())),
            Self::NoRelease => Some("no-release".to_owned()),
            _ => None,
        }
    }

    /// What the updater said on standard error: the failure its first line
    /// names, or that line as its own words.
    pub fn parse_stderr(stderr: &str) -> Self {
        let first = stderr.trim().lines().next().unwrap_or("").trim();
        if first.is_empty() {
            return Self::Silent;
        }
        Self::parse_line(first).unwrap_or_else(|| Self::Updater(first.to_owned()))
    }

    /// Reads a line written by [`Self::to_line`]. `None` for anything else.
    pub fn parse_line(line: &str) -> Option<Self> {
        let mut words = line.trim().split(' ');
        let failure = match (words.next()?, words.next()) {
            ("unreachable", Some(word)) => Self::Unreachable(NetworkProblem::from_word(word)?),
            ("no-release", None) => Self::NoRelease,
            _ => return None,
        };
        words.next().is_none().then_some(failure)
    }
}

impl std::fmt::Display for UpdateFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreachable(problem) => {
                write!(f, "{RELEASE_HOST} couldn't be reached: {problem}")
            }
            Self::NoRelease => f.write_str("SysPilot has no published release yet."),
            Self::Updater(text) => f.write_str(text),
            Self::TimedOut { limit_ms } => write!(
                f,
                "The updater didn't finish within {} seconds, so SysPilot ended it.",
                *limit_ms as f64 / 1000.0
            ),
            Self::Silent => f.write_str("The updater ended without saying why."),
            Self::NotStarted(error) => write!(f, "The updater couldn't be started: {error}"),
            Self::NotInstalled { log } => write!(
                f,
                "The update was started but didn't install. Windows Installer's log is {log}."
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_the_updater_names_survives_its_line() {
        let failures = [
            UpdateFailure::NoRelease,
            UpdateFailure::Unreachable(NetworkProblem::TimedOut),
            UpdateFailure::Unreachable(NetworkProblem::NameNotFound),
            UpdateFailure::Unreachable(NetworkProblem::ConnectionFailed),
            UpdateFailure::Unreachable(NetworkProblem::CertificateUntrusted),
            UpdateFailure::Unreachable(NetworkProblem::Other(12152)),
        ];
        for failure in failures {
            let line = failure.to_line().unwrap_or_default();
            // The English sentence follows, for a person running it by hand.
            let stderr = format!("{line}\r\n{failure}\r\n");
            assert_eq!(UpdateFailure::parse_stderr(&stderr), failure, "{line}");
        }
    }

    #[test]
    fn the_updater_s_own_words_and_silence_are_kept_apart() {
        assert_eq!(UpdateFailure::parse_stderr("  \r\n"), UpdateFailure::Silent);
        assert_eq!(
            UpdateFailure::parse_stderr("(signature): expected a match | received: none\nmore"),
            UpdateFailure::Updater("(signature): expected a match | received: none".into())
        );
        for line in ["unreachable", "unreachable later", "no-release now", "unreachable 1 2"] {
            assert_eq!(UpdateFailure::parse_line(line), None, "(line {line:?}): expected none");
        }
        assert_eq!(
            UpdateFailure::TimedOut { limit_ms: 100 }.to_string(),
            "The updater didn't finish within 0.1 seconds, so SysPilot ended it."
        );
    }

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

    /// A directory under the system temp directory, removed on drop.
    struct ScratchDirectory(std::path::PathBuf);

    impl ScratchDirectory {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("SysPilot-Test.proto-update-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn files(&self) -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(&self.0)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for ScratchDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn clearing_removes_leftovers_and_keeps_the_log_and_folders() {
        let scratch = ScratchDirectory::new("clear");
        fs::create_dir_all(scratch.0.join("folder.msi")).unwrap();
        for name in ["SysPilot-0.2.0-x64.MSI", "SysPilot-0.2.1-x64.msi.part", INSTALL_LOG] {
            fs::write(scratch.0.join(name), b"x").unwrap();
        }
        assert!(clear_downloads(&scratch.0).is_ok());
        assert_eq!(
            scratch.files(),
            ["folder.msi", INSTALL_LOG],
            "(update directory): expected only the log and the folder to stay"
        );
    }

    #[test]
    fn a_leftover_that_is_held_open_is_skipped_and_the_others_go() {
        use std::os::windows::fs::OpenOptionsExt;
        let scratch = ScratchDirectory::new("held");
        // Held as a virus scanner or an updater that was just ended holds
        // it: no sharing at all, so no delete either.
        let held = scratch.0.join("SysPilot-0.2.1-x64.msi.part");
        let _holder = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .share_mode(0)
            .open(&held)
            .unwrap();
        for name in ["SysPilot-0.2.0-x64.msi", "SysPilot-0.2.2-x64.msi.part", INSTALL_LOG] {
            fs::write(scratch.0.join(name), b"x").unwrap();
        }
        let cleared = clear_downloads(&scratch.0);
        assert!(
            cleared.is_ok(),
            "(update directory): expected a file held open to be skipped | received: {cleared:?}"
        );
        assert_eq!(
            scratch.files(),
            ["SysPilot-0.2.1-x64.msi.part", INSTALL_LOG],
            "(update directory): expected the held file and the log to stay"
        );
    }

    #[test]
    fn clearing_a_directory_that_is_not_there_fails() {
        let scratch = ScratchDirectory::new("missing");
        let missing = scratch.0.join("nothing-here");
        let cleared = clear_downloads(&missing);
        assert_eq!(
            cleared.map_err(|error| error.kind()),
            Err(io::ErrorKind::NotFound),
            "(update directory): expected a directory that can't be listed to be an error"
        );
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
