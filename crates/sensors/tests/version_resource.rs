//! The executable names itself "SysPilot sensor reader" for the taskbar, Task Manager and
//! Explorer's Details tab, through its version resource.

#[test]
fn the_executable_carries_its_version_resource() {
    syspilot_resource::assert_version_resource(
        env!("CARGO_BIN_EXE_syspilot-sensors"),
        "SysPilot sensor reader",
        "syspilot-sensors",
        env!("CARGO_PKG_VERSION"),
    );
}
