//! The executable names itself "SysPilot service" for the taskbar, Task Manager and
//! Explorer's Details tab, through its version resource.

#[test]
fn the_executable_carries_its_version_resource() {
    syspilot_resource::assert_version_resource(
        env!("CARGO_BIN_EXE_syspilot-svc"),
        "SysPilot service",
        "syspilot-svc",
        env!("CARGO_PKG_VERSION"),
    );
}
