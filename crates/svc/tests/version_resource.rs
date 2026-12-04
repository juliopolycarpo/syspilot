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

/// What `strings.rc` gives each language: a non-empty string 101, the
/// description of the service that the installer points services.msc at.
#[test]
fn the_executable_describes_the_service_in_every_language_the_app_speaks() {
    let path = env!("CARGO_BIN_EXE_syspilot-svc");
    // English (United States), Portuguese (Brazil), Spanish, French.
    for (language, starts) in [
        (0x0409, "Keeps the settings"),
        (0x0416, "Mantém"),
        (0x000A, "Mantiene"),
        (0x000C, "Maintient"),
    ] {
        let received = syspilot_resource::resource_string(path, 101, language);
        assert!(
            received.as_deref().is_some_and(|text| text.starts_with(starts)),
            "(string 101 in language {language:#06x}): expected a description starting {starts:?} | received: {received:?}"
        );
    }
}
