//! The executable names itself "SysPilot update" for the taskbar and Task
//! Manager, through its version resource.

#[test]
fn the_executable_carries_its_version_resource() {
    syspilot_resource::assert_version_resource(
        env!("CARGO_BIN_EXE_syspilot-companion"),
        "SysPilot update",
        "syspilot-companion",
        env!("CARGO_PKG_VERSION"),
    );
}
