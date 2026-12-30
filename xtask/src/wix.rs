//! Which WiX toolset the installer is built with, and how it gets here.
//! CI keys its cache of the tool on this file.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::bounded::run_checked;

/// The WiX version the installer source is written for. Version 5 is the last
/// one without the maintenance-fee licence terms of later versions.
pub const VERSION: &str = "5.0.2";

/// The Util extension, always of the tool's own version.
pub fn util_extension() -> String {
    format!("WixToolset.Util.wixext/{VERSION}")
}

/// A command that runs `program`. WiX 5 was built for .NET 6; it runs on
/// whichever newer runtime is there.
pub fn command(program: &Path) -> Command {
    let mut command = Command::new(program);
    command.env("DOTNET_ROLL_FORWARD", "Major");
    command
}

/// The version a `wix` executable reports, without the build metadata after a
/// `+` (`5.0.2+aa2f1d2d` is `5.0.2`), or `None` when it can't be run or exits
/// with a code other than 0, as a script or a stale shim on the PATH may.
fn version_of(wix: &Path) -> Option<String> {
    let output = command(wix).arg("--version").stdin(Stdio::null()).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let version = text.trim().split('+').next().unwrap_or_default();
    (!version.is_empty()).then(|| version.to_owned())
}

/// The programs called `name` in the folders of `search_path`, in order.
fn programs_on(search_path: &OsStr, name: &str) -> Vec<PathBuf> {
    std::env::split_paths(search_path)
        .flat_map(|folder| {
            ["exe", "cmd", "bat"].map(|extension| folder.join(format!("{name}.{extension}")))
        })
        .filter(|path| path.is_file())
        .collect()
}

/// The first `wix` on `search_path` that reports [`VERSION`]. One of another
/// version is passed over: a machine can hold a global tool of a newer major
/// version that would stop the build instead of letting the pinned install
/// take over.
fn find_on(search_path: &OsStr) -> Option<PathBuf> {
    programs_on(search_path, "wix")
        .into_iter()
        .find(|wix| version_of(wix).as_deref() == Some(VERSION))
}

/// The path of `wix.exe` in `<tool_root>\syspilot-wix\<version>`, installing
/// that version there with the .NET SDK unless the one in it reports it.
fn install(search_path: &OsStr, tool_root: &Path) -> Result<PathBuf, String> {
    let tools = tool_root.join("syspilot-wix").join(VERSION);
    let wix = tools.join("wix.exe");
    // Its wix.exe reports the version unless the install was cut short.
    if version_of(&wix).as_deref() == Some(VERSION) {
        return Ok(wix);
    }
    let dotnet = programs_on(search_path, "dotnet")
        .into_iter()
        .next()
        .or_else(|| {
            let programs = std::env::var_os("ProgramFiles")?;
            Some(Path::new(&programs).join(r"dotnet\dotnet.exe")).filter(|path| path.is_file())
        })
        .ok_or(
            "(wix): expected the WiX toolset or the .NET SDK to install it with | received: neither",
        )?;
    // dotnet refuses to install over what a broken install left.
    if tools.exists() {
        fs::remove_dir_all(&tools)
            .map_err(|error| format!("(wix): cannot remove {}: {error}", tools.display()))?;
    }
    let mut command = Command::new(dotnet);
    command.args(["tool", "install", "wix", "--version", VERSION, "--tool-path"]).arg(&tools);
    run_checked("wix install", &mut command)?;
    Ok(wix)
}

/// The pinned WiX toolset with its Util extension: the one on the PATH, or
/// else one in a directory of its version outside the repository, so that
/// every checkout of a machine shares it and CI can cache it on its own. (A
/// cache of `target\` strips the top-level files of each directory in it,
/// wix.exe among them.) That is under `RUNNER_TOOL_CACHE` on a runner and
/// under the user's local application data elsewhere.
pub fn prepare() -> Result<PathBuf, String> {
    let search_path = std::env::var_os("PATH").unwrap_or_default();
    let wix = match find_on(&search_path) {
        Some(wix) => wix,
        None => {
            let root = std::env::var_os("RUNNER_TOOL_CACHE")
                .filter(|root| !root.is_empty())
                .or_else(|| std::env::var_os("LOCALAPPDATA"))
                .ok_or("(wix): expected RUNNER_TOOL_CACHE or LOCALAPPDATA | received: neither")?;
            install(&search_path, Path::new(&root))?
        }
    };
    let found = version_of(&wix);
    if found.as_deref() != Some(VERSION) {
        return Err(format!(
            "(wix): expected version {VERSION} | received: {} from {}",
            found.as_deref().unwrap_or("no version"),
            wix.display()
        ));
    }
    let mut extension = command(&wix);
    extension.args(["extension", "add", "--global", &util_extension()]);
    run_checked("wix Util extension", &mut extension)?;
    Ok(wix)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scratch::ScratchDir;

    /// A batch file that stands in for a program.
    fn fake_tool(folder: &Path, name: &str, body: &str) -> PathBuf {
        fs::create_dir_all(folder).unwrap();
        let path = folder.join(format!("{name}.cmd"));
        fs::write(&path, format!("@echo off\r\n{body}\r\n")).unwrap();
        path
    }

    #[test]
    fn only_a_wix_of_the_pinned_version_is_taken_from_the_path() {
        let scratch = ScratchDir::create("wix-test").unwrap();
        let wix = |name: &str, body: &str| fake_tool(&scratch.path().join(name), "wix", body);
        let pinned = wix("pinned", "echo 5.0.2+aa2f1d2d");
        let plain = wix("plain", "echo 5.0.2");
        let newer = wix("newer", "echo 6.0.1+0f1e2d3c");
        let failing = wix("failing", "echo 5.0.2\r\nexit /b 3");
        let silent = wix("silent", "exit /b 0");
        wix("older", "echo 4.0.5");

        assert_eq!(version_of(&pinned).as_deref(), Some("5.0.2"));
        assert_eq!(version_of(&plain).as_deref(), Some("5.0.2"));
        assert_eq!(version_of(&newer).as_deref(), Some("6.0.1"));
        assert_eq!(version_of(&failing), None);
        assert_eq!(version_of(&silent), None);
        assert_eq!(version_of(&scratch.path().join("absent.cmd")), None);

        for (folders, expected) in [
            (vec!["pinned"], Some(&pinned)),
            (vec!["newer", "pinned"], Some(&pinned)),
            (vec!["older", "failing", "pinned"], Some(&pinned)),
            (vec!["newer"], None),
            (vec!["older"], None),
            (vec!["failing", "silent"], None),
            (vec!["empty"], None),
        ] {
            let path =
                std::env::join_paths(folders.iter().map(|name| scratch.path().join(name))).unwrap();
            assert_eq!(find_on(&path).as_ref(), expected, "PATH of {folders:?}");
        }
    }

    #[test]
    fn a_broken_install_is_replaced() {
        let scratch = ScratchDir::create("wix-test").unwrap();
        let tool_root = scratch.path().join("tools");
        let tools = tool_root.join(r"syspilot-wix\5.0.2");
        fs::create_dir_all(&tools).unwrap();
        fs::write(tools.join("wix.exe"), "not a program").unwrap();
        let calls = scratch.path().join("calls.txt");
        let folder = scratch.path().join("dotnet");
        let body = format!(
            "if exist \"{}\" echo the broken install was left there>>\"{calls}\"\r\necho %*>>\"{calls}\"",
            tools.display(),
            calls = calls.display()
        );
        fake_tool(&folder, "dotnet", &body);
        assert_eq!(install(folder.as_os_str(), &tool_root), Ok(tools.join("wix.exe")));
        // A batch file sees the quotes around an argument, and one with a `~`,
        // as in a short folder name, gets them.
        assert_eq!(
            fs::read_to_string(&calls).unwrap().trim().replace('"', ""),
            format!("tool install wix --version 5.0.2 --tool-path {}", tools.display())
        );
    }

    #[test]
    fn a_dotnet_that_fails_is_reported() {
        let scratch = ScratchDir::create("wix-test").unwrap();
        let folder = scratch.path().join("dotnet");
        fake_tool(&folder, "dotnet", "exit /b 7");
        assert_eq!(
            install(folder.as_os_str(), scratch.path()).unwrap_err(),
            "(wix install): expected dotnet.cmd to exit with 0 | received: 7"
        );
    }

    #[test]
    fn the_extension_has_the_tools_version() {
        assert_eq!(util_extension(), "WixToolset.Util.wixext/5.0.2");
    }
}
