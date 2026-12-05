//! Running the memory management (`MMAgent`) jobs: reading and setting the
//! six `Get-MMAgent` values through Windows PowerShell.
//!
//! Windows has no documented Win32 C API for `MMAgent`; Microsoft documents the
//! `MMAgent` PowerShell module (`Get-MMAgent`, `Enable-MMAgent`,
//! `Disable-MMAgent`, `Set-MMAgent`). A job runs Windows PowerShell 5.1 as
//! `LocalSystem` with `-EncodedCommand` via [`Launcher::run_output`] outside
//! the service event loop.

use std::sync::Arc;
use std::time::Duration;

use syspilot_engine::os::{Launcher, OsError, OsErrorKind};
use syspilot_engine::win::WinLauncher;
use syspilot_proto::action::RunAs;
use syspilot_proto::mmagent::{MmAgentFailure, MmAgentSettings, validate_max_operation_api_files};

use crate::events::{Event, EventQueue};
use crate::mmagent::{MmAgentJob, MmAgentOutcome, MmAgentRunner};
use crate::region_job::powershell_command;

/// How long an `MMAgent` PowerShell job may take.
const MMAGENT_TIMEOUT: Duration = Duration::from_secs(60);
/// Maximum stdout bytes captured from PowerShell; the six `Key=Value` lines
/// are well under 1 KiB.
const MAX_OUTPUT_BYTES: usize = 16 * 1024;

/// PowerShell snippet that prints all six `Get-MMAgent` properties as
/// `Key=Value` lines.
const PRINT_LINES: &str = "\
$s = Get-MMAgent\n\
Write-Output ('ApplicationLaunchPrefetching=' + $s.ApplicationLaunchPrefetching)\n\
Write-Output ('ApplicationPreLaunch=' + $s.ApplicationPreLaunch)\n\
Write-Output ('MemoryCompression=' + $s.MemoryCompression)\n\
Write-Output ('OperationAPI=' + $s.OperationAPI)\n\
Write-Output ('PageCombining=' + $s.PageCombining)\n\
Write-Output ('MaxOperationAPIFiles=' + $s.MaxOperationAPIFiles)\n";

/// PowerShell script that reads all six `Get-MMAgent` settings.
pub fn read_script() -> String {
    format!("$ErrorActionPreference = 'Stop'\nImport-Module MMAgent\n{PRINT_LINES}")
}

/// PowerShell script that applies `target` to any `MMAgent` setting that
/// differs from the current state, then prints all six resulting values.
pub fn apply_script(target: &MmAgentSettings) -> String {
    let mut script =
        String::from("$ErrorActionPreference = 'Stop'\nImport-Module MMAgent\n$s = Get-MMAgent\n");
    let flags = [
        ("ApplicationLaunchPrefetching", target.application_launch_prefetching),
        ("ApplicationPreLaunch", target.application_pre_launch),
        ("MemoryCompression", target.memory_compression),
        ("OperationAPI", target.operation_api),
        ("PageCombining", target.page_combining),
    ];
    for (name, desired) in flags {
        let cmdlet = if desired { "Enable-MMAgent" } else { "Disable-MMAgent" };
        let wanted = if desired { "$true" } else { "$false" };
        script.push_str(&format!("if ($s.{name} -ne {wanted}) {{ {cmdlet} -{name} }}\n"));
    }
    script.push_str(&format!(
        "if ($s.MaxOperationAPIFiles -ne {count}) {{ Set-MMAgent -MaxOperationAPIFiles {count} }}\n",
        count = target.max_operation_api_files
    ));
    script.push_str(PRINT_LINES);
    script
}

/// Parses the six `Key=Value` lines produced by [`read_script`] or
/// [`apply_script`].
pub fn parse_output(bytes: &[u8]) -> Result<MmAgentSettings, MmAgentFailure> {
    let text = std::str::from_utf8(bytes).map_err(|_| MmAgentFailure::BadOutput)?;
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);

    let mut alp = None;
    let mut apl = None;
    let mut mc = None;
    let mut oa = None;
    let mut pc = None;
    let mut max_files = None;

    let parse_bool = |raw: &str| -> Result<bool, MmAgentFailure> {
        if raw.eq_ignore_ascii_case("true") {
            Ok(true)
        } else if raw.eq_ignore_ascii_case("false") {
            Ok(false)
        } else {
            Err(MmAgentFailure::BadOutput)
        }
    };
    let set_bool = |slot: &mut Option<bool>, raw: &str| -> Result<(), MmAgentFailure> {
        if slot.is_some() {
            return Err(MmAgentFailure::BadOutput);
        }
        *slot = Some(parse_bool(raw)?);
        Ok(())
    };

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let (key, value) = line.split_once('=').ok_or(MmAgentFailure::BadOutput)?;
        let key = key.trim();
        let value = value.trim();
        match key {
            "ApplicationLaunchPrefetching" => set_bool(&mut alp, value)?,
            "ApplicationPreLaunch" => set_bool(&mut apl, value)?,
            "MemoryCompression" => set_bool(&mut mc, value)?,
            "OperationAPI" => set_bool(&mut oa, value)?,
            "PageCombining" => set_bool(&mut pc, value)?,
            "MaxOperationAPIFiles" => {
                if max_files.is_some() {
                    return Err(MmAgentFailure::BadOutput);
                }
                let parsed: u32 = value.parse().map_err(|_| MmAgentFailure::BadOutput)?;
                validate_max_operation_api_files(parsed).map_err(|_| MmAgentFailure::BadOutput)?;
                max_files = Some(parsed);
            }
            _ => return Err(MmAgentFailure::BadOutput),
        }
    }

    Ok(MmAgentSettings {
        application_launch_prefetching: alp.ok_or(MmAgentFailure::BadOutput)?,
        application_pre_launch: apl.ok_or(MmAgentFailure::BadOutput)?,
        memory_compression: mc.ok_or(MmAgentFailure::BadOutput)?,
        operation_api: oa.ok_or(MmAgentFailure::BadOutput)?,
        page_combining: pc.ok_or(MmAgentFailure::BadOutput)?,
        max_operation_api_files: max_files.ok_or(MmAgentFailure::BadOutput)?,
    })
}

fn launch_error(error: &OsError) -> MmAgentFailure {
    match error.kind {
        OsErrorKind::Timeout => MmAgentFailure::TimedOut { seconds: MMAGENT_TIMEOUT.as_secs() },
        _ => MmAgentFailure::NotStarted(error.system_error()),
    }
}

/// Runs `job` synchronously via `launcher`.
pub fn run_job(
    job: &MmAgentJob,
    launcher: &dyn Launcher,
) -> Result<MmAgentSettings, MmAgentFailure> {
    let script = match job {
        MmAgentJob::Read => read_script(),
        MmAgentJob::Apply(settings) => apply_script(settings),
    };
    let command = powershell_command(&script);
    let (code, output) = launcher
        .run_output(&command, RunAs::System, MMAGENT_TIMEOUT, MAX_OUTPUT_BYTES)
        .map_err(|error| launch_error(&error))?;
    if code != 0 {
        return Err(MmAgentFailure::ExitCode(i64::from(code)));
    }
    parse_output(&output)
}

/// Runs `MMAgent` jobs on background threads, posting
/// [`Event::MmAgentFinished`] to `queue`.
pub struct ProcessMmAgentRunner {
    queue: Arc<EventQueue>,
}

impl ProcessMmAgentRunner {
    /// A runner that reports outcomes to `queue`.
    pub fn new(queue: Arc<EventQueue>) -> Self {
        Self { queue }
    }
}

impl MmAgentRunner for ProcessMmAgentRunner {
    fn start(&mut self, job: MmAgentJob) {
        let queue = Arc::clone(&self.queue);
        std::thread::spawn(move || {
            let result = run_job(&job, &WinLauncher);
            queue.push(Event::MmAgentFinished(MmAgentOutcome { job, result }));
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use syspilot_engine::fake::FakeLauncher;

    fn sample_settings() -> MmAgentSettings {
        MmAgentSettings {
            application_launch_prefetching: true,
            application_pre_launch: true,
            memory_compression: true,
            operation_api: false,
            page_combining: false,
            max_operation_api_files: 512,
        }
    }

    fn sample_stdout() -> &'static [u8] {
        b"\xEF\xBB\xBFApplicationLaunchPrefetching=True\r\n\
          ApplicationPreLaunch=True\r\n\
          MemoryCompression=True\r\n\
          OperationAPI=False\r\n\
          PageCombining=False\r\n\
          MaxOperationAPIFiles=512\r\n"
    }

    #[test]
    fn parse_output_reads_all_six_fields_with_bom_and_crlf() {
        let parsed = parse_output(sample_stdout()).unwrap();
        assert_eq!(parsed, sample_settings(), "(parse_output): expected exact settings");
    }

    #[test]
    fn parse_output_rejects_missing_duplicate_and_out_of_range_values() {
        assert_eq!(
            parse_output(b"ApplicationLaunchPrefetching=True\n"),
            Err(MmAgentFailure::BadOutput),
            "(missing fields): expected BadOutput"
        );
        let out_of_range = b"ApplicationLaunchPrefetching=True\nApplicationPreLaunch=True\nMemoryCompression=True\nOperationAPI=True\nPageCombining=False\nMaxOperationAPIFiles=8193\n";
        assert_eq!(
            parse_output(out_of_range),
            Err(MmAgentFailure::BadOutput),
            "(out of range 8193): expected BadOutput"
        );
        let duplicate = b"ApplicationLaunchPrefetching=True\nApplicationLaunchPrefetching=False\nApplicationPreLaunch=True\nMemoryCompression=True\nOperationAPI=True\nPageCombining=False\nMaxOperationAPIFiles=512\n";
        assert_eq!(
            parse_output(duplicate),
            Err(MmAgentFailure::BadOutput),
            "(duplicate key): expected BadOutput"
        );
    }

    #[test]
    fn apply_script_updates_all_six_mmagent_options() {
        let mut settings = sample_settings();
        settings.memory_compression = false;
        settings.max_operation_api_files = 1024;
        let script = apply_script(&settings);
        assert!(script.contains("Enable-MMAgent -ApplicationLaunchPrefetching"));
        assert!(script.contains("Enable-MMAgent -ApplicationPreLaunch"));
        assert!(script.contains("Disable-MMAgent -MemoryCompression"));
        assert!(script.contains("Disable-MMAgent -OperationAPI"));
        assert!(script.contains("Disable-MMAgent -PageCombining"));
        assert!(script.contains("Set-MMAgent -MaxOperationAPIFiles 1024"));
    }

    #[test]
    fn run_job_uses_launcher_run_output_and_maps_errors() {
        let launcher = FakeLauncher::default();
        let program = r"%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe";
        launcher.script_output(program, Ok((0, sample_stdout().to_vec())));
        assert_eq!(run_job(&MmAgentJob::Read, &launcher), Ok(sample_settings()));

        launcher.script_output(program, Ok((1, Vec::new())));
        assert_eq!(run_job(&MmAgentJob::Read, &launcher), Err(MmAgentFailure::ExitCode(1)));

        launcher.script_output(
            program,
            Err(OsError::new(OsErrorKind::Timeout, "powershell timed out", 258)),
        );
        assert_eq!(
            run_job(&MmAgentJob::Read, &launcher),
            Err(MmAgentFailure::TimedOut { seconds: 60 })
        );
    }
}
