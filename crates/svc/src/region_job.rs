//! Running the time and language jobs: setting a user's language settings
//! as that user, and syncing the clock.
//!
//! Windows has no documented API that sets another user's language list,
//! keyboards or formats. Microsoft documents the International PowerShell
//! module for that, which acts on the user who runs it, so a job runs
//! Windows PowerShell as the user, in their session, with a script built
//! here from validated values (decision 25). Syncing the clock has no API
//! either: `w32tm /resync`, which Microsoft documents, does it. It ends with
//! 0 also when Windows refused a correction larger than its limit, so a
//! sync asks the event log too.

use std::sync::Arc;
use std::time::Duration;

use syspilot_engine::os::{Launcher, OsError, OsErrorKind, TimeAndLanguage};
use syspilot_engine::win::{WinLauncher, WinTimeAndLanguage, start_service};
use syspilot_proto::action::{CommandLine, RunAs};
use syspilot_proto::region::{JobFailure, UserPart, UserRegion};

use crate::events::{Event, EventQueue};
use crate::region::{RegionJob, RegionOutcome, RegionRunner};

/// Windows PowerShell 5.1, which every Windows has and whose International
/// module is the one Microsoft documents.
const POWERSHELL: &str = r"%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe";
/// The Windows Time service's own tool.
const W32TM: &str = r"%SystemRoot%\System32\w32tm.exe";
/// The Windows Time service.
const TIME_SERVICE: &str = "W32Time";
/// How long a user's job may take: loading PowerShell at sign-in, when
/// everything else starts too, can take seconds.
const USER_JOB_TIMEOUT: Duration = Duration::from_secs(120);
/// How long a sync may take, waiting for a time server included.
const SYNC_TIMEOUT: Duration = Duration::from_secs(60);
/// How long the Windows Time service gets to start.
const SERVICE_START_TIMEOUT: Duration = Duration::from_secs(30);
/// What each step of the script is about, by the exit code it ends with
/// when it fails, from 11.
const STEPS: [UserPart; 5] = [
    UserPart::Languages,
    UserPart::DefaultKeyboard,
    UserPart::DisplayLanguage,
    UserPart::Format,
    UserPart::Location,
];
/// The code `w32tm` ends with when no time server answered in time
/// (`HRESULT_FROM_WIN32(ERROR_TIMEOUT)`).
const SYNC_TIMED_OUT: u32 = 0x8007_05B4;
/// The code `w32tm` ends with when the Windows Time service isn't running
/// (`HRESULT_FROM_WIN32(ERROR_SERVICE_NOT_ACTIVE)`).
const SYNC_SERVICE_NOT_RUNNING: u32 = 0x8007_0426;

/// `text` as a PowerShell single-quoted string. Only quote marks are
/// special inside one, and PowerShell takes the typographic ones for quote
/// marks too; each is doubled. The values are validated before they get
/// here; this keeps a script whole whatever they hold.
fn quoted(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('\'');
    for character in text.chars() {
        if matches!(character, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
            out.push(character);
        }
        out.push(character);
    }
    out.push('\'');
    out
}

/// The script that sets the parts of `settings` that are there for the
/// user who runs it. Each part but the default keyboard is compared with
/// what the user has first, so that a part already in place isn't written
/// again; the default keyboard is set whenever the languages are. A failing
/// step ends the script with its code (see [`STEPS`]).
pub fn user_script(settings: &UserRegion) -> String {
    let mut script = String::from(
        "$ErrorActionPreference = 'Stop'\n$step = 0\ntrap { exit (10 + $step) }\nImport-Module International\n",
    );
    if !settings.languages.is_empty() {
        let wanted: Vec<String> = settings
            .languages
            .iter()
            .map(|language| format!("{}={}", language.tag, language.keyboards.join(",")))
            .collect();
        // A language kept without keyboards takes what Windows gives it
        // (Windows adds one whenever the list is set), so its keyboards are
        // left out of the comparison and left as they are.
        let open: Vec<String> = settings
            .languages
            .iter()
            .filter(|language| language.keyboards.is_empty())
            .map(|language| quoted(&language.tag))
            .collect();
        script.push_str(&format!(
            "$step = 1\n$open = @({})\n$old = Get-WinUserLanguageList\n",
            open.join(",")
        ));
        script.push_str(
            "$now = ($old | ForEach-Object { $_.LanguageTag + '=' + $(if ($open -contains $_.LanguageTag) { '' } else { $_.InputMethodTips -join ',' }) }) -join ';'\n",
        );
        script.push_str(&format!("if ($now -ne {}) {{\n", quoted(&wanted.join(";"))));
        // A language the user has keeps its own options, such as
        // handwriting, and only gets its keyboards set.
        script.push_str("  $list = Get-WinUserLanguageList\n  $list.Clear()\n");
        for language in &settings.languages {
            let tag = quoted(&language.tag);
            script.push_str(&format!(
                "  $language = $old | Where-Object {{ $_.LanguageTag -eq {tag} }} | Select-Object -First 1\n"
            ));
            script.push_str(&format!(
                "  if ($null -eq $language) {{ $list.Add({tag}); $language = $list[$list.Count - 1] }} else {{ $list.Add($language) }}\n"
            ));
            if !language.keyboards.is_empty() {
                script.push_str("  $language.InputMethodTips.Clear()\n");
            }
            for tip in &language.keyboards {
                script.push_str(&format!("  $language.InputMethodTips.Add({})\n", quoted(tip)));
            }
        }
        script.push_str("  Set-WinUserLanguageList -LanguageList $list -Force\n}\n$step = 2\n");
        match &settings.default_keyboard {
            Some(tip) => script.push_str(&format!(
                "Set-WinDefaultInputMethodOverride -InputTip {}\n",
                quoted(tip)
            )),
            // Without a tip the override is removed, and Windows takes the
            // first keyboard of the first language.
            None => script.push_str("Set-WinDefaultInputMethodOverride\n"),
        }
    }
    if let Some(tag) = &settings.display_language {
        let tag = quoted(tag);
        script.push_str(&format!(
            "$step = 3\n$override = Get-WinUILanguageOverride\nif ($null -eq $override -or $override.Name -ne {tag}) {{ Set-WinUILanguageOverride -Language {tag} }}\n"
        ));
    }
    if let Some(tag) = &settings.format {
        let tag = quoted(tag);
        script.push_str(&format!(
            "$step = 4\nif ((Get-Culture).Name -ne {tag}) {{ Set-Culture -CultureInfo {tag} }}\n"
        ));
    }
    if let Some(location) = settings.location {
        script.push_str(&format!(
            "$step = 5\nif ((Get-WinHomeLocation).GeoId -ne {location}) {{ Set-WinHomeLocation -GeoId {location} }}\n"
        ));
    }
    script.push_str("exit 0\n");
    script
}

/// `bytes` in Base64 with padding, as `-EncodedCommand` takes it.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let triple = chunk
            .iter()
            .enumerate()
            .fold(0u32, |acc, (index, byte)| acc | u32::from(*byte) << (16 - 8 * index));
        for index in 0..4 {
            if index <= chunk.len() {
                out.push(char::from(ALPHABET[(triple >> (18 - 6 * index) & 0x3F) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// The command that runs `script` in Windows PowerShell without a profile
/// or a prompt. The script travels encoded, so no part of it is parsed as
/// an argument.
pub fn powershell_command(script: &str) -> CommandLine {
    let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    CommandLine {
        program: POWERSHELL.into(),
        args: ["-NoProfile", "-NonInteractive", "-EncodedCommand"]
            .into_iter()
            .map(str::to_owned)
            .chain([base64(&utf16)])
            .collect(),
    }
}

/// What a user's job ending with `code` means for the user.
fn user_job_result(code: i32) -> Result<(), JobFailure> {
    match code {
        0 => Ok(()),
        11..=15 => Err(JobFailure::Refused { step: STEPS[(code - 11) as usize], exit_code: code }),
        other => Err(JobFailure::ExitCode { program: "PowerShell".into(), code: i64::from(other) }),
    }
}

/// What a launch that failed means for the user. `not_found` says what a
/// [`OsErrorKind::NotFound`] means for this launch: a user with no session
/// for a user's job, a missing program for a sync.
fn launch_problem(error: &OsError, timeout: Duration, not_found: JobFailure) -> JobFailure {
    match error.kind {
        OsErrorKind::NotFound => not_found,
        OsErrorKind::Timeout => JobFailure::TimedOut { seconds: timeout.as_secs() },
        _ => JobFailure::NotStarted(error.system_error()),
    }
}

/// What `w32tm /resync` ending with `code` means for the user.
fn sync_result(code: i32) -> Result<(), JobFailure> {
    match code as u32 {
        0 => Ok(()),
        SYNC_TIMED_OUT => Err(JobFailure::NoTimeServer),
        SYNC_SERVICE_NOT_RUNNING => Err(JobFailure::TimeServiceStopped),
        other => Err(JobFailure::ExitCode { program: "w32tm".into(), code: i64::from(other) }),
    }
}

/// Runs `job` with `launcher` and waits for it. A sync asks `system`
/// whether Windows refused the correction, which `w32tm` doesn't say in its
/// exit code.
pub fn run_job(
    job: &RegionJob,
    launcher: &dyn Launcher,
    system: &dyn TimeAndLanguage,
) -> Result<(), JobFailure> {
    match job {
        RegionJob::User { sid, settings } => {
            let command = powershell_command(&user_script(settings));
            match launcher.run_as_user(sid, &command, USER_JOB_TIMEOUT) {
                Ok(code) => user_job_result(code),
                Err(error) => {
                    Err(launch_problem(&error, USER_JOB_TIMEOUT, JobFailure::NotSignedIn))
                }
            }
        }
        RegionJob::SyncClock => {
            let command = CommandLine { program: W32TM.into(), args: vec!["/resync".into()] };
            match launcher.run(&command, RunAs::System, SYNC_TIMEOUT) {
                // A refusal the log can't confirm is taken as a sync: the
                // log is only read to explain a clock left as it was.
                Ok(0) if system.correction_refused() == Ok(true) => Err(JobFailure::ClockTooFar),
                Ok(code) => sync_result(code),
                Err(error) => Err(launch_problem(&error, SYNC_TIMEOUT, JobFailure::NoW32tm)),
            }
        }
    }
}

/// Runs jobs on threads of their own, with the real launcher.
pub struct ProcessRegionRunner {
    queue: Arc<EventQueue>,
}

impl ProcessRegionRunner {
    /// A runner that reports to `queue`.
    pub fn new(queue: Arc<EventQueue>) -> Self {
        Self { queue }
    }
}

impl RegionRunner for ProcessRegionRunner {
    fn start(&mut self, job: RegionJob) {
        let queue = self.queue.clone();
        // The event loop must not wait for PowerShell or a time server.
        std::thread::spawn(move || {
            let run = |job: &RegionJob| run_job(job, &WinLauncher, &WinTimeAndLanguage);
            let result = if job == RegionJob::SyncClock {
                // `w32tm` only talks to the service, which a PC that isn't
                // in a domain starts on demand.
                start_service(TIME_SERVICE, SERVICE_START_TIMEOUT)
                    .map_err(|error| JobFailure::TimeServiceDidNotStart(error.system_error()))
                    .and_then(|()| run(&job))
            } else {
                run(&job)
            };
            queue.push(Event::RegionFinished(RegionOutcome { job, result }));
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use syspilot_engine::fake::{FakeLauncher, FakeSessions, FakeTimeAndLanguage};
    use syspilot_proto::region::Language;

    const SID: &str = "S-1-5-21-1-2-3-1001";

    fn everything() -> UserRegion {
        UserRegion {
            sid: SID.into(),
            languages: vec![
                Language { tag: "pt-BR".into(), keyboards: vec!["0416:00020409".into()] },
                Language { tag: "en-US".into(), keyboards: vec![] },
            ],
            default_keyboard: Some("0416:00020409".into()),
            display_language: Some("en-US".into()),
            format: Some("pt-BR".into()),
            location: Some(32),
        }
    }

    #[test]
    fn quote_marks_are_doubled_whatever_their_shape() {
        assert_eq!(quoted("pt-BR"), "'pt-BR'", "(quoted text): expected single quotes around it");
        assert_eq!(quoted("a'b"), "'a''b'", "(quoted apostrophe): expected it doubled");
        assert_eq!(
            quoted("a\u{2019}b"),
            "'a\u{2019}\u{2019}b'",
            "(quoted curly apostrophe): expected it doubled, as PowerShell reads it as a quote"
        );
    }

    #[test]
    fn the_script_sets_each_part_there_is_after_comparing_it() {
        let script = user_script(&everything());
        for expected in [
            "if ($now -ne 'pt-BR=0416:00020409;en-US=') {",
            "$language.InputMethodTips.Add('0416:00020409')",
            "Set-WinUserLanguageList -LanguageList $list -Force",
            "Set-WinDefaultInputMethodOverride -InputTip '0416:00020409'",
            "Set-WinUILanguageOverride -Language 'en-US'",
            "Set-Culture -CultureInfo 'pt-BR'",
            "Set-WinHomeLocation -GeoId 32",
        ] {
            assert!(
                script.contains(expected),
                "(script): expected {expected:?} | received:\n{script}"
            );
        }
        let steps: Vec<&str> = script.lines().filter(|line| line.starts_with("$step = ")).collect();
        assert_eq!(
            steps,
            ["$step = 0", "$step = 1", "$step = 2", "$step = 3", "$step = 4", "$step = 5"],
            "(steps): expected the six steps numbered in order | received:\n{script}"
        );
        assert!(
            script.ends_with("exit 0\n"),
            "(script): expected it to end with exit 0 | received:\n{script}"
        );
    }

    #[test]
    fn the_script_leaves_out_the_parts_that_are_not_there() {
        let script = user_script(&UserRegion {
            sid: SID.into(),
            location: Some(244),
            ..UserRegion::default()
        });
        assert!(
            script.contains("Set-WinHomeLocation -GeoId 244"),
            "(script): expected the home location set | received:\n{script}"
        );
        for absent in [
            "Set-WinUserLanguageList",
            "Set-WinDefaultInputMethodOverride",
            "Set-Culture",
            "Set-WinUILanguageOverride",
        ] {
            assert!(
                !script.contains(absent),
                "(script): expected no {absent} | received:\n{script}"
            );
        }
    }

    #[test]
    fn a_language_kept_without_keyboards_keeps_what_windows_gives_it() {
        // `everything` keeps en-US without keyboards and pt-BR with one.
        let script = user_script(&everything());
        assert!(
            script.contains("$open = @('en-US')"),
            "(open languages): expected only en-US, which has no keyboards | received:\n{script}"
        );
        assert!(
            script.contains("if ($open -contains $_.LanguageTag) { '' }"),
            "(comparison): expected an open language's keyboards left out | received:\n{script}"
        );
        let clears = script.matches("$language.InputMethodTips.Clear()").count();
        assert_eq!(clears, 1, "(keyboards cleared): expected only pt-BR's | received:\n{script}");
    }

    #[test]
    fn no_default_keyboard_removes_the_override() {
        let settings = UserRegion { default_keyboard: None, ..everything() };
        let script = user_script(&settings);
        assert!(
            script.lines().any(|line| line == "Set-WinDefaultInputMethodOverride"),
            "(script): expected a bare Set-WinDefaultInputMethodOverride | received:\n{script}"
        );
    }

    #[test]
    fn base64_matches_the_standard_alphabet_and_padding() {
        for (input, expected) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foobar", "Zm9vYmFy"),
            ("\u{ff}\u{fe}", "w7/Dvg=="),
        ] {
            assert_eq!(
                base64(input.as_bytes()),
                expected,
                "(base64 of {input:?}): expected {expected}"
            );
        }
    }

    #[test]
    fn the_command_is_windows_powershell_with_the_script_encoded() {
        let command = powershell_command("exit 0");
        assert_eq!(
            command.program, POWERSHELL,
            "(program): expected Windows PowerShell under System32"
        );
        assert_eq!(
            &command.args[..3],
            ["-NoProfile", "-NonInteractive", "-EncodedCommand"],
            "(arguments): expected no profile, no prompts and an encoded command"
        );
        // "exit 0" in UTF-16LE.
        assert_eq!(
            command.args[3], "ZQB4AGkAdAAgADAA",
            "(encoded script): expected \"exit 0\" in UTF-16LE as base64"
        );
    }

    #[test]
    fn a_users_job_runs_as_that_user_and_its_code_names_the_step() {
        // The user is signed in: a run as a user who isn't is not found.
        let sessions = FakeSessions::default();
        sessions.set(&[SID]);
        let launcher = FakeLauncher::with_sessions(sessions);
        let system = FakeTimeAndLanguage::default();
        launcher.script(POWERSHELL, Ok(14));
        let job = RegionJob::User { sid: SID.into(), settings: everything() };
        let problem = run_job(&job, &launcher, &system).unwrap_err();
        assert_eq!(
            problem,
            JobFailure::Refused { step: UserPart::Format, exit_code: 14 },
            "(failed job): expected the step that failed and the exit code"
        );
        assert_eq!(
            problem.to_string(),
            "Windows refused the regional format (PowerShell exit code 14).",
            "(failed job, history): expected the English sentence"
        );
        let launched = launcher.launched();
        assert_eq!(launched[0].user.as_deref(), Some(SID), "(job): expected to run as the user");
        assert_eq!(run_job(&job, &launcher, &system), Ok(()), "(exit code 0): expected success");
    }

    #[test]
    fn a_user_who_is_not_signed_in_is_said_so() {
        // The default launcher knows no one signed in, so it refuses the run
        // as Windows does.
        let launcher = FakeLauncher::default();
        let system = FakeTimeAndLanguage::default();
        let job = RegionJob::User { sid: SID.into(), settings: everything() };
        assert_eq!(
            run_job(&job, &launcher, &system),
            Err(JobFailure::NotSignedIn),
            "(user not logged on): expected a message saying they aren't signed in"
        );
    }

    #[test]
    fn a_sync_is_w32tm_resync_as_the_service_and_its_codes_are_explained() {
        let launcher = FakeLauncher::default();
        let system = FakeTimeAndLanguage::default();
        launcher.script(W32TM, Ok(SYNC_TIMED_OUT as i32));
        launcher.script(W32TM, Ok(0x8000_4005_u32 as i32));
        assert_eq!(
            run_job(&RegionJob::SyncClock, &launcher, &system),
            Err(JobFailure::NoTimeServer),
            "(w32tm timed out): expected the plain-language timeout message"
        );
        let unknown = run_job(&RegionJob::SyncClock, &launcher, &system).unwrap_err();
        assert_eq!(
            unknown.to_string(),
            "w32tm ended with code 0x80004005.",
            "(w32tm unknown code): expected the code in hexadecimal"
        );
        assert_eq!(
            run_job(&RegionJob::SyncClock, &launcher, &system),
            Ok(()),
            "(w32tm exit code 0): expected success"
        );
        let launched = launcher.launched();
        assert_eq!(launched[0].command.args, ["/resync"], "(w32tm arguments): expected /resync");
        assert_eq!(
            (launched[0].run_as, launched[0].user.as_deref()),
            (RunAs::System, None),
            "(w32tm identity): expected the service's own, with no user"
        );
    }

    #[test]
    fn a_sync_whose_program_is_missing_does_not_blame_the_user() {
        let launcher = FakeLauncher::default();
        let system = FakeTimeAndLanguage::default();
        let missing = OsError::new(OsErrorKind::NotFound, "run w32tm: file not found", 2);
        launcher.script(W32TM, Err(missing));
        assert_eq!(
            run_job(&RegionJob::SyncClock, &launcher, &system),
            Err(JobFailure::NoW32tm),
            "(w32tm not found): expected the program named, not a user"
        );
    }

    #[test]
    fn a_sync_windows_refused_as_too_large_is_not_taken_for_one() {
        let launcher = FakeLauncher::default();
        let system = FakeTimeAndLanguage::default();
        // `w32tm /resync` ends with 0 when it refuses, as after a BIOS reset.
        system.refuse_corrections(true);
        assert_eq!(
            run_job(&RegionJob::SyncClock, &launcher, &system),
            Err(JobFailure::ClockTooFar),
            "(refused correction): expected the clock named as too far off"
        );
        system.refuse_corrections(false);
        assert_eq!(
            run_job(&RegionJob::SyncClock, &launcher, &system),
            Ok(()),
            "(accepted correction): expected success"
        );
    }
}
