use std::process::{Command, Output};

const CLI: &str = env!("CARGO_BIN_EXE_syspilot-ctl");

fn invoke(arguments: &[&str]) -> Output {
    Command::new(CLI).args(arguments).output().expect("expected to start the CLI helper")
}

#[test]
fn success_and_usage_failures_use_separate_streams() {
    let version = invoke(&["--version"]);
    assert!(version.status.success(), "(version): expected success | received: {version:?}");
    assert!(version.stderr.is_empty(), "(version): expected empty stderr | received: {version:?}");
    assert_eq!(
        String::from_utf8(version.stdout).unwrap().trim_end(),
        concat!("SysPilot service ", env!("CARGO_PKG_VERSION")),
    );

    let wrong_command = "invalid-command";
    let invalid = invoke(&[wrong_command]);
    assert_eq!(
        invalid.status.code(),
        Some(2),
        "(invalid command): expected exit code 2 | received: {invalid:?}"
    );
    assert!(
        invalid.stdout.is_empty(),
        "(invalid command): expected empty stdout | received: {invalid:?}"
    );
    let error = String::from_utf8(invalid.stderr).unwrap();
    assert!(
        error.contains(wrong_command) && error.contains("syspilot-svc --help"),
        "(invalid command): expected {wrong_command:?} and usage hint | received: {error:?}"
    );
}

#[test]
fn service_management_stays_in_the_service_executable() {
    let refused = invoke(&["--instance", "SysPilot-Test.Cli", "install"]);
    assert_eq!(
        refused.status.code(),
        Some(1),
        "(install): expected exit code 1 | received: {refused:?}"
    );
    let error = String::from_utf8(refused.stderr).unwrap();
    assert!(
        error.contains("Use syspilot-svc"),
        "(install): expected service management refusal | received: {error:?}"
    );
}
