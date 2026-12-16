#[test]
fn the_executable_carries_its_version_resource() {
    syspilot_resource::assert_version_resource(
        env!("CARGO_BIN_EXE_syspilot-ctl"),
        "SysPilot command-line client",
        "syspilot-ctl",
        env!("CARGO_PKG_VERSION"),
    );
}
