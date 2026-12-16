//! Command-line client for SysPilot's named pipe.

use std::process::ExitCode;

use syspilot_ctl::{Command, EXIT_USAGE, USAGE, parse, run_client_command, version, write_outcome};

fn main() -> ExitCode {
    let invocation = match parse(std::env::args().skip(1)) {
        Ok(invocation) => invocation,
        Err(problem) => {
            eprintln!("{problem}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    let outcome = match invocation.command {
        Command::Help => Ok(USAGE.to_owned()),
        Command::Version => Ok(version()),
        Command::Install { .. } | Command::Uninstall { .. } | Command::Run | Command::Service => {
            Err("Use syspilot-svc for service management commands.".into())
        }
        command => run_client_command(&invocation.instance, command),
    };
    write_outcome(outcome)
}
