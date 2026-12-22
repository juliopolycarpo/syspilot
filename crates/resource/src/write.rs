//! Writing the version resource: what a build script calls.

use std::path::Path;

/// The resource script every executable shares, with `@NAME@` placeholders.
const TEMPLATE: &str = include_str!("../assets/version.rc");

/// Gives the executables of the package whose build script calls this a
/// version resource: `description` as FileDescription, the package version
/// as FileVersion and ProductVersion, `binary` as InternalName and, with
/// `.exe`, OriginalFilename, and "SysPilot" as ProductName.
///
/// `extra_script` is another resource script for the package, one with the
/// icon say, compiled together with it; resource paths inside it are
/// relative to its own folder.
///
/// Call it from a build script, which cargo runs in the package's folder and
/// with the `CARGO_PKG_VERSION` and `OUT_DIR` variables set. A failure ends
/// the build with a message that names the value. It tells cargo to run the
/// build script again when `build.rs` or `extra_script` changes, so a build
/// script names only the other files it reads.
///
/// Only with the `write` feature, which a build script's dependency on this
/// crate turns on: it brings in `embed-resource`, which a test has no use for.
#[cfg(feature = "write")]
pub fn embed(description: &str, binary: &str, extra_script: Option<&str>) {
    // Without a `rerun-if-changed` line cargo runs a build script again after
    // a change to any file of the package.
    println!("cargo:rerun-if-changed=build.rs");
    let version = std::env::var("CARGO_PKG_VERSION")
        .expect("(CARGO_PKG_VERSION): expected cargo to set it for the build script");
    let out_dir = std::path::PathBuf::from(
        std::env::var_os("OUT_DIR")
            .expect("(OUT_DIR): expected cargo to set it for the build script"),
    );

    let mut text =
        script(description, binary, &version).unwrap_or_else(|message| panic!("{message}"));
    let mut include_dirs = Vec::new();
    if let Some(extra) = extra_script {
        println!("cargo:rerun-if-changed={extra}");
        let absolute = std::path::absolute(extra).unwrap_or_else(|error| {
            panic!("(extra resource script): expected a path that resolves | received: {extra} ({error})")
        });
        text.push_str(&include_line(&absolute));
        if let Some(folder) = absolute.parent() {
            include_dirs.push(folder.to_path_buf());
        }
    }

    let combined = out_dir.join("syspilot-version.rc");
    std::fs::write(&combined, text).unwrap_or_else(|error| {
        panic!("(version resource): expected to write {} | received: {error}", combined.display())
    });
    embed_resource::compile(&combined, embed_resource::ParamsIncludeDirs(include_dirs))
        .manifest_required()
        .unwrap_or_else(|error| {
            panic!(
                "(version resource): expected {} to compile with the Windows SDK's rc.exe | received: {error}",
                combined.display()
            )
        });
}

/// The resource script for one executable: the template with its
/// placeholders filled in. The text may be any Unicode without `"` or `\`:
/// the template tells the resource compiler the file is UTF-8. `version` is the package version, three numbers
/// such as `0.4.0`: the installer's ProductVersion must be numeric and SysPilot
/// has no pre-releases, so a `-rc.1` or `+build` suffix is refused. The
/// numeric form for FILEVERSION has the three numbers and a zero.
fn script(description: &str, binary: &str, version: &str) -> Result<String, String> {
    for (what, value) in [("description", description), ("binary", binary), ("version", version)] {
        // Both would end or escape the string they are written into.
        if value.is_empty() || value.contains(['"', '\\']) {
            return Err(format!(
                "(resource {what}): expected a non-empty text without \" or \\ | received: {value:?}"
            ));
        }
    }
    let numbers = version_numbers(version)?;
    Ok(TEMPLATE
        .replace("@VERSION_NUMBERS@", &numbers)
        .replace("@DESCRIPTION@", description)
        .replace("@VERSION_TEXT@", version)
        .replace("@BINARY@", binary))
}

/// `major,minor,patch,0`, as FILEVERSION wants it. Anything but three plain
/// numbers is an error: a suffix would reach `wix build`, whose ProductVersion
/// takes numbers only (`scripts/package.ps1`).
fn version_numbers(version: &str) -> Result<String, String> {
    let parts: Option<Vec<u16>> =
        version
            .split('.')
            // `parse` alone would accept a leading `+`.
            .map(|part| {
                if part.bytes().all(|byte| byte.is_ascii_digit()) {
                    part.parse().ok()
                } else {
                    None
                }
            })
            .collect();
    match parts.as_deref() {
        Some([major, minor, patch]) => Ok(format!("{major},{minor},{patch},0")),
        _ => Err(format!(
            "(package version): expected major.minor.patch, each at most 65535, with no pre-release or build suffix | received: {version}"
        )),
    }
}

/// The line that pulls another script into the generated one. The path has
/// forward slashes: a backslash starts an escape in a resource script.
fn include_line(script: &Path) -> String {
    format!("\n#include \"{}\"\n", script.display().to_string().replace('\\', "/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_script_names_the_executable_and_the_version() {
        let text = script("SysPilot service", "syspilot-svc", "1.2.3").expect("valid arguments");
        for line in [
            "FILEVERSION 1,2,3,0",
            "PRODUCTVERSION 1,2,3,0",
            r#"VALUE "FileDescription", "SysPilot service""#,
            r#"VALUE "FileVersion", "1.2.3""#,
            r#"VALUE "InternalName", "syspilot-svc""#,
            r#"VALUE "OriginalFilename", "syspilot-svc.exe""#,
            r#"VALUE "ProductName", "SysPilot""#,
            r#"VALUE "ProductVersion", "1.2.3""#,
        ] {
            assert!(
                text.lines().any(|candidate| candidate.trim() == line),
                "(version script): expected a line `{line}` | received: {text}"
            );
        }
        assert!(
            !text.contains('@'),
            "(version script): expected every placeholder filled in | received: {text}"
        );
    }

    #[test]
    fn a_pre_release_or_build_suffix_is_refused() {
        for version in ["0.5.0-rc.1", "0.5.0+build.7", "0.5.0-rc.1+build.7", "1.+2.3"] {
            let received = script("SysPilot", "syspilot", version);
            assert!(
                received.as_ref().is_err_and(|message| message.starts_with("(package version)")
                    && message.contains("no pre-release or build suffix")
                    && message.ends_with(version)),
                "(package version {version}): expected refused, naming the suffix rule and the value | received: {received:?}"
            );
        }
    }

    #[test]
    fn a_version_without_three_numbers_is_refused() {
        for version in ["1.2", "1.2.3.4", "1.x.3", "1.2.70000"] {
            let received = script("SysPilot", "syspilot", version);
            assert!(
                received.as_ref().is_err_and(|message| message.starts_with("(package version)")),
                "(package version {version}): expected the version refused | received: {received:?}"
            );
        }
    }

    #[test]
    fn text_that_would_break_the_string_is_refused() {
        for (description, binary) in
            [("a \"b\"", "syspilot"), ("SysPilot", "c:\\x"), ("", "syspilot")]
        {
            let received = script(description, binary, "1.2.3");
            assert!(
                received.as_ref().is_err_and(|message| message.starts_with("(resource ")),
                "(resource text {description:?}, {binary:?}): expected it refused | received: {received:?}"
            );
        }
    }

    #[test]
    fn a_description_outside_ascii_is_written_under_the_utf8_code_page() {
        // rc.exe reads the file in the system's ANSI code page unless the
        // script says UTF-8 before the first string; the file is UTF-8. Seen
        // on a built executable: without the pragma an en dash read back as
        // "â€“" in Task Manager.
        let text = script("SysPilot \u{2013} service", "syspilot-svc", "1.2.3")
            .expect("a description with an en dash is valid");
        let pragma = text.find("#pragma code_page(65001)");
        let first_string = text.find("VERSIONINFO");
        assert!(
            pragma.is_some() && pragma < first_string,
            "(version script): expected `#pragma code_page(65001)` before the first resource | received: pragma at {pragma:?}, VERSIONINFO at {first_string:?}"
        );
        assert!(
            text.contains("\"SysPilot \u{2013} service\""),
            "(version script): expected the description kept as written | received: {text}"
        );
    }

    #[test]
    fn the_include_line_uses_forward_slashes() {
        let line = include_line(Path::new(r"C:\work\syspilot\assets\app.rc"));
        assert_eq!(
            line, "\n#include \"C:/work/syspilot/assets/app.rc\"\n",
            "(include line): expected forward slashes in the path"
        );
    }
}
