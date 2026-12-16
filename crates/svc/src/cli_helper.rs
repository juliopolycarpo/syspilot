//! Finds the installed command-line client beside the service executable.

/// The packaged CLI helper, also waited for during uninstall.
pub(crate) const EXECUTABLE: &str = "syspilot-ctl.exe";

#[cfg(any(test, not(debug_assertions)))]
use std::{io, path::Path, process::Command};

#[cfg(any(test, not(debug_assertions)))]
fn sibling_command(service: &Path, arguments: &[String]) -> Command {
    let mut command = Command::new(service.with_file_name(EXECUTABLE));
    command.args(arguments);
    command
}

#[cfg(any(test, not(debug_assertions)))]
fn client_exit_code(command: &mut Command) -> io::Result<i32> {
    // status() inherits all three streams, including redirected handles.
    Ok(command.status()?.code().unwrap_or(1))
}

#[cfg(not(debug_assertions))]
pub(crate) fn delegate(arguments: &[String]) -> Result<String, String> {
    // Follow filesystem aliases to the directory of the actual service file.
    let service = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .map_err(|error| format!("Can't locate syspilot-svc.exe: {error}"))?;
    match client_exit_code(&mut sibling_command(&service, arguments)) {
        Ok(code) => std::process::exit(code),
        Err(error) => {
            Err(format!("Can't start {}: {error}", service.with_file_name(EXECUTABLE).display()))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::*;

    #[test]
    fn selects_the_sibling_and_keeps_arguments_intact() {
        let service = Path::new(r"C:\Program Files\SysPilot\syspilot-svc.exe");
        let arguments =
            ["--instance", "SysPilot-Test.Cli", "export", r"C:\with spaces\profile.toml"]
                .map(str::to_owned);
        let command = sibling_command(service, &arguments);
        assert_eq!(command.get_program(), service.with_file_name(EXECUTABLE));
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            arguments.iter().map(OsStr::new).collect::<Vec<_>>(),
        );
    }

    #[test]
    fn retains_the_childs_full_exit_code() {
        const CHILD_EXIT: &str = "SYSPILOT_TEST_CLI_DELEGATE_EXIT";
        if std::env::var_os(CHILD_EXIT).is_some() {
            std::process::exit(513);
        }
        let mut child = Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", "cli_helper::tests::retains_the_childs_full_exit_code"])
            .env(CHILD_EXIT, "1")
            .stdout(std::process::Stdio::null());
        let code = client_exit_code(&mut child).unwrap();
        assert_eq!(code, 513, "(delegated exit code): expected 513 | received: {code}");
    }
}
