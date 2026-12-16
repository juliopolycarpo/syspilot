//! SysPilot service and command-line interface.
//!
//! This executable hosts the service and handles service management commands.
//! Packaged builds pass client commands to the sibling syspilot-ctl.exe.

mod catalog;
mod cli_helper;
mod core;
mod events;
mod fans;
mod hardware;
mod host;
mod install;
mod keeper;
mod logger;
mod mmagent;
mod mmagent_job;
mod pipe;
mod power;
mod privilege;
mod process_native;
mod process_rules;
mod process_watch;
mod processes;
mod region;
mod region_job;
mod runtime;
mod service;
mod storage;
#[cfg(test)]
mod testing;
mod tuning;
mod updates;
mod watch;
mod worker;

use std::process::ExitCode;

use syspilot_ctl::{Command, EXIT_USAGE, USAGE, parse, version, write_outcome};

fn main() -> ExitCode {
    let arguments: Vec<_> = std::env::args().skip(1).collect();
    let invocation = match parse(arguments.iter().cloned()) {
        Ok(invocation) => invocation,
        Err(problem) => {
            eprintln!("{problem}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    let instance = &invocation.instance;
    let outcome = match invocation.command {
        Command::Help => Ok(USAGE.to_owned()),
        Command::Version => Ok(version()),
        Command::Install { start } => install::install(instance, start),
        Command::Uninstall { keep_tweaks, wait_for_processes } => {
            install::uninstall(instance, keep_tweaks, wait_for_processes)
        }
        Command::Run => service::run_in_console(instance).map(|()| String::new()),
        Command::Service => service::run_as_service(instance).map(|()| String::new()),
        command => {
            // cargo run -p syspilot-svc builds this executable alone.
            #[cfg(debug_assertions)]
            return write_outcome(syspilot_ctl::run_client_command(instance, command));
            #[cfg(not(debug_assertions))]
            {
                drop(command);
                cli_helper::delegate(&arguments)
            }
        }
    };
    write_outcome(outcome)
}
