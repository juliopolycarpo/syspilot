//! Builds SysPilot and its installer, a Windows Installer package under
//! `dist\`.
//!
//! The package holds the service, the sensor worker, the updater, the app
//! with its Windows App SDK runtime files and the licence texts. PawnIO
//! modules are added when they have been fetched with `cargo xtask
//! fetch-modules`; they stay separate files with their own licence text. The
//! PawnIO driver itself is never part of a package.
//!
//! The package is not signed with the release key here: that key never
//! reaches the build (see `release`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::authenticode::{self, Certificate};
use crate::bounded::run_checked;
use crate::checksum::write_checksum;
use crate::leftovers::dot_named_items;
use crate::{modules, wix};

/// The name of the product's instance.
pub const PRODUCT: &str = "SysPilot";

/// What every test instance's name starts with.
const TEST_PREFIX: &str = "SysPilot-Test";

/// SysPilot's own programs.
const EXECUTABLES: [&str; 7] = [
    "syspilot.exe",
    "syspilot-svc.exe",
    "syspilot-sensors.exe",
    "syspilot-update.exe",
    "syspilot-ctl.exe",
    "syspilot-tune.exe",
    "syspilot-companion.exe",
];

/// The window icon, a file the app's build puts beside it.
const WINDOW_ICON: &str = "syspilot.ico";

/// The texts that go with every package.
const DOCUMENTS: [&str; 3] = ["LICENSE", "THIRD-PARTY.md", "README.md"];

/// The most `syspilot-svc.exe` may take (docs/architecture/overhead.md).
const SERVICE_BUDGET: u64 = 1536 * 1024;

/// Where cargo puts the release build.
pub fn release_directory(repository: &Path) -> PathBuf {
    repository.join(r"target\x86_64-pc-windows-msvc\release")
}

/// What to package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    /// Assemble from an existing release build instead of building.
    pub skip_build: bool,
    /// [`PRODUCT`], or for tests a name starting with `SysPilot-Test`: the
    /// package then installs under that name, next to an installed SysPilot.
    pub instance: String,
    /// For tests of updating: the version the package declares instead of
    /// the one the executables were built with. Never for a release.
    pub package_version: Option<String>,
    /// The thumbprint of an Authenticode certificate in the current user's
    /// or the machine's personal store. When given, SysPilot's own
    /// executables and the package are signed with it.
    pub signing_thumbprint: Option<String>,
    /// The timestamp server for those signatures, or `None` for no stamp.
    pub timestamp_server: Option<String>,
}

impl Options {
    /// Refuses what must never be packaged.
    fn check(&self) -> Result<(), String> {
        if self.instance != PRODUCT && !self.instance.starts_with(TEST_PREFIX) {
            return Err(format!(
                "(instance): expected {PRODUCT} or a name starting with {TEST_PREFIX} | received: {}",
                self.instance
            ));
        }
        if self.package_version.is_some() && self.instance == PRODUCT {
            return Err(
                "(package version): expected --package-version only with a test instance | received: the product"
                    .to_owned(),
            );
        }
        Ok(())
    }

    /// The package's name, without an extension.
    fn name(&self, version: &str) -> String {
        format!("{}-{version}-x64", self.instance)
    }
}

/// A package that was built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Built {
    /// The .msi file.
    pub package: PathBuf,
    /// The folder with what went into it.
    pub stage: PathBuf,
}

/// Whether `text` is a version of the shape X.Y.Z.
pub fn is_version(text: &str) -> bool {
    let parts: Vec<&str> = text.split('.').collect();
    parts.len() == 3
        && parts.iter().all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

/// The version the service program `executable` reports. The package and its
/// files are named after it, so one that fails or prints something else stops
/// the packaging here.
pub fn service_version(executable: &Path) -> Result<String, String> {
    let wrong = |received: String| {
        format!("(version): expected X.Y.Z from syspilot-svc --version | received: {received}")
    };
    let output = Command::new(executable)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .map_err(|error| wrong(format!("{} did not start: {error}", executable.display())))?;
    let mut printed = String::from_utf8_lossy(&output.stdout).into_owned();
    printed.push_str(&String::from_utf8_lossy(&output.stderr));
    let printed = printed.split_whitespace().collect::<Vec<_>>().join(" ");
    let shown = if printed.is_empty() { "nothing" } else { &printed };
    if !output.status.success() {
        return Err(wrong(format!("exit code {}, {shown}", output.status.code().unwrap_or(-1))));
    }
    match printed.rsplit(' ').next() {
        Some(version) if is_version(version) => Ok(version.to_owned()),
        _ => Err(wrong(shown.to_owned())),
    }
}

/// Whether an item at the top of cargo's release directory is cargo's own.
/// Everything else there is the app's runtime. A developer may have put
/// modules there to try the worker; the package takes them from the fetched
/// directory only.
fn is_cargos(name: &str, is_directory: bool) -> bool {
    let name = name.to_ascii_lowercase();
    if is_directory {
        return ["build", "deps", "examples", "incremental", ".fingerprint", "pawnio-modules"]
            .contains(&name.as_str());
    }
    // Cargo's lock files changed names across versions (.cargo-lock, then
    // .cargo-artifact-lock and .cargo-build-lock). windows-reactor-setup
    // (0.101 on) keeps a lock of its own next to the runtime it stages.
    [".d", ".pdb", ".rlib", ".exe"].iter().any(|extension| name.ends_with(extension))
        || name.starts_with(".cargo-")
        || name == ".windows-reactor-setup.lock"
}

fn copy_failed(path: &Path, error: std::io::Error) -> String {
    format!("(package): cannot copy {}: {error}", path.display())
}

/// Copies the items of `from` that `keep` accepts into the folder `to`,
/// folders with all they hold.
fn copy_items(from: &Path, to: &Path, keep: &dyn Fn(&str, bool) -> bool) -> Result<(), String> {
    fs::create_dir_all(to).map_err(|error| copy_failed(to, error))?;
    for entry in fs::read_dir(from).map_err(|error| copy_failed(from, error))? {
        let entry = entry.map_err(|error| copy_failed(from, error))?;
        let path = entry.path();
        let is_directory = path.is_dir();
        if !keep(&entry.file_name().to_string_lossy(), is_directory) {
            continue;
        }
        let target = to.join(entry.file_name());
        if is_directory {
            copy_items(&path, &target, &|_, _| true)?;
        } else {
            fs::copy(&path, &target).map_err(|error| copy_failed(&path, error))?;
        }
    }
    Ok(())
}

/// Copies the app's runtime from the release build into the empty `stage`.
/// Refuses build leftovers, whatever a future cargo calls them, at the top or
/// in a copied folder.
fn copy_runtime(release: &Path, stage: &Path) -> Result<(), String> {
    copy_items(release, stage, &|name, is_directory| !is_cargos(name, is_directory))?;
    let leftovers = dot_named_items(stage);
    if leftovers.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "(package): expected no hidden build files or folders in the package | received: {}",
            leftovers.join(", ")
        ))
    }
}

/// Fills `stage` with everything the package installs: the installer source
/// harvests the whole folder.
fn assemble(repository: &Path, release: &Path, stage: &Path) -> Result<(), String> {
    if stage.exists() {
        fs::remove_dir_all(stage)
            .map_err(|error| format!("(package): cannot empty {}: {error}", stage.display()))?;
    }
    copy_runtime(release, stage)?;
    let files = EXECUTABLES
        .iter()
        .map(|name| release.join(name))
        .chain(DOCUMENTS.iter().map(|name| repository.join(name)));
    for file in files {
        let target = stage.join(file.file_name().unwrap_or_default());
        fs::copy(&file, target).map_err(|error| copy_failed(&file, error))?;
    }
    let fetched = repository.join("pawnio-modules");
    let copied = if fetched.exists() {
        modules::copy_modules(&fetched, &stage.join("pawnio-modules"))?
    } else {
        Vec::new()
    };
    if copied.is_empty() {
        eprintln!(
            "warning: no PawnIO modules in {}: the package will not read driver-backed sensors. Run `cargo xtask fetch-modules` first.",
            fetched.display()
        );
    }
    Ok(())
}

/// Builds the package `options` asks for.
pub fn build(repository: &Path, options: &Options) -> Result<Built, String> {
    options.check()?;
    let release = release_directory(repository);
    if !options.skip_build {
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let mut command = Command::new(cargo);
        command.args(["build", "--release", "--workspace", "--locked"]).current_dir(repository);
        run_checked("build", &mut command)?;
    }
    for name in EXECUTABLES.iter().chain([&WINDOW_ICON]) {
        if !release.join(name).is_file() {
            return Err(format!(
                "(release build): expected {name} in {} | received: no such file",
                release.display()
            ));
        }
    }
    let version = match &options.package_version {
        Some(version) => version.clone(),
        None => service_version(&release.join("syspilot-svc.exe"))?,
    };
    // Before anything is assembled: a wrong thumbprint fails at once.
    let certificate = options.signing_thumbprint.as_deref().map(Certificate::find).transpose()?;
    let dist = repository.join("dist");
    let stage = dist.join(options.name(&version));
    let package = dist.join(format!("{}.msi", options.name(&version)));
    assemble(repository, &release, &stage)?;
    if let Some(certificate) = &certificate {
        // Only SysPilot's own files. The runtime and the PawnIO modules carry
        // their makers' signatures and must stay byte for byte as they came.
        for name in EXECUTABLES {
            authenticode::sign(
                &stage.join(name),
                certificate,
                options.timestamp_server.as_deref(),
            )?;
        }
    }

    let wix = wix::prepare()?;
    if package.exists() {
        fs::remove_file(&package)
            .map_err(|error| format!("(package): cannot replace {}: {error}", package.display()))?;
    }
    run_checked(
        "installer",
        &mut installer_command(repository, &wix, options, &version, &stage, &package),
    )?;
    if let Some(certificate) = &certificate {
        authenticode::sign(&package, certificate, options.timestamp_server.as_deref())?;
    }
    let hash = write_checksum(&package)?;
    let size = fs::metadata(&package).map(|file| file.len()).unwrap_or_default();
    println!("{} ({:.1} MB)", package.display(), size as f64 / (1024.0 * 1024.0));
    println!("sha256 {hash}");
    Ok(Built { package, stage })
}

/// The `wix build` that makes `package` from `stage`.
fn installer_command(
    repository: &Path,
    wix: &Path,
    options: &Options,
    version: &str,
    stage: &Path,
    package: &Path,
) -> Command {
    let mut command = wix::command(wix);
    command
        .arg("build")
        .arg(repository.join(r"installer\syspilot.wxs"))
        .args(["-arch", "x64", "-ext", &wix::util_extension(), "-pdbtype", "none"])
        .args(["-d", &format!("Stage={}", stage.display())])
        .args(["-d", &format!("Version={version}")])
        .args(["-d", &format!("Instance={}", options.instance)]);
    // The compressed cabinet is most of a build's time, and the two packages
    // of the package test differ in the version alone: WiX reuses a cabinet
    // when every file in it has the same content, so the second takes
    // seconds. A package for release is always built from scratch.
    if options.instance != PRODUCT {
        command.arg("-cabcache").arg(repository.join(r"target\wix-cabinet-cache"));
    }
    command.arg("-o").arg(package);
    command
}

/// Fails when the release build of the service is over its size budget.
pub fn check_size(repository: &Path) -> Result<(), String> {
    let service = release_directory(repository).join("syspilot-svc.exe");
    let size = fs::metadata(&service)
        .map_err(|error| format!("(size budget): cannot read {}: {error}", service.display()))?
        .len();
    println!("{}", size_report(size)?);
    Ok(())
}

fn size_report(size: u64) -> Result<String, String> {
    if size > SERVICE_BUDGET {
        return Err(format!(
            "(size budget): expected syspilot-svc.exe to take at most {SERVICE_BUDGET} bytes | received: {size}. See docs/architecture/overhead.md"
        ));
    }
    Ok(format!(
        "syspilot-svc.exe: {size} bytes, {} under the budget of {SERVICE_BUDGET}",
        SERVICE_BUDGET - size
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scratch::ScratchDir;

    fn options(instance: &str) -> Options {
        Options {
            skip_build: true,
            instance: instance.to_owned(),
            package_version: None,
            signing_thumbprint: None,
            timestamp_server: None,
        }
    }

    #[test]
    fn only_the_product_and_test_instances_are_packaged() {
        assert_eq!(options("SysPilot").check(), Ok(()));
        assert_eq!(options("SysPilot-Test.msi").check(), Ok(()));
        assert_eq!(
            options("Other").check().unwrap_err(),
            "(instance): expected SysPilot or a name starting with SysPilot-Test | received: Other"
        );
        let mut product = options("SysPilot");
        product.package_version = Some("9.9.9".to_owned());
        assert_eq!(
            product.check().unwrap_err(),
            "(package version): expected --package-version only with a test instance | received: the product"
        );
        assert_eq!(options("SysPilot").name("0.4.0"), "SysPilot-0.4.0-x64");
    }

    #[test]
    fn versions_have_three_numbers() {
        for good in ["0.4.12", "10.20.130"] {
            assert!(is_version(good), "{good}");
        }
        for bad in ["", "0.4", "0.4.12.1", "0.4.12-rc.1", "0.4.", "a.b.c", "0.4.12\n"] {
            assert!(!is_version(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_service_that_does_not_say_its_version_is_refused() {
        let scratch = ScratchDir::create("package-test").unwrap();
        let service = |name: &str, body: &str| {
            let path = scratch.path().join(format!("{name}.cmd"));
            fs::write(&path, format!("@echo off\r\n{body}\r\n")).unwrap();
            service_version(&path)
        };
        assert_eq!(service("good", "echo SysPilot service 0.4.12").as_deref(), Ok("0.4.12"));
        for (name, body, received) in [
            (
                "fails",
                "echo error: the pipe is busy>&2\r\nexit /b 3",
                "exit code 3, error: the pipe is busy",
            ),
            (
                "fails-late",
                "echo SysPilot service 0.4.12\r\nexit /b 1",
                "exit code 1, SysPilot service 0.4.12",
            ),
            ("silent", "exit /b 0", "nothing"),
            ("two-parts", "echo SysPilot service 0.4", "SysPilot service 0.4"),
            ("pre-release", "echo SysPilot service 0.4.12-rc.1", "SysPilot service 0.4.12-rc.1"),
            ("words", "echo error: unknown option --version", "error: unknown option --version"),
        ] {
            assert_eq!(
                service(name, body).unwrap_err(),
                format!(
                    "(version): expected X.Y.Z from syspilot-svc --version | received: {received}"
                ),
                "service that {name}"
            );
        }
    }

    #[test]
    fn the_runtime_is_everything_that_is_not_cargos() {
        let scratch = ScratchDir::create("package-test").unwrap();
        let release = scratch.path().join("release [1]");
        for file in [
            r"deps\a.dll",
            r".fingerprint\x",
            r"pawnio-modules\Old.bin",
            r"en-us\resources.dll",
            "Microsoft.UI.Xaml.dll",
            "syspilot.ico",
            "syspilot.exe",
            "syspilot.pdb",
            "syspilot.d",
            ".cargo-build-lock",
            ".windows-reactor-setup.lock",
        ] {
            let path = release.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "x").unwrap();
        }
        let stage = scratch.path().join("stage");
        copy_runtime(&release, &stage).unwrap();
        assert_eq!(
            crate::leftovers::leftover_names(&stage),
            ["Microsoft.UI.Xaml.dll", "en-us", "resources.dll", "syspilot.ico"]
        );

        fs::write(release.join(r"en-us\.lock"), "x").unwrap();
        assert_eq!(
            copy_runtime(&release, &scratch.path().join("refused")).unwrap_err(),
            r"(package): expected no hidden build files or folders in the package | received: en-us\.lock"
        );
    }

    #[test]
    fn only_a_test_package_reuses_a_cabinet() {
        let arguments = |instance: &str| -> Vec<String> {
            let place = Path::new(r"C:\a (2)");
            let wix = Path::new("wix.exe");
            installer_command(place, wix, &options(instance), "1.2.3", place, place)
                .get_args()
                .map(|argument| argument.to_string_lossy().into_owned())
                .collect()
        };
        let product = arguments("SysPilot");
        assert!(!product.contains(&"-cabcache".to_owned()), "{product:?}");
        for expected in ["Instance=SysPilot", "Version=1.2.3", r"Stage=C:\a (2)"] {
            assert!(product.contains(&expected.to_owned()), "{expected} in {product:?}");
        }
        assert!(arguments("SysPilot-Test.x").contains(&"-cabcache".to_owned()));
    }

    #[test]
    fn the_size_budget_is_a_limit() {
        assert_eq!(
            size_report(1_572_000).unwrap(),
            "syspilot-svc.exe: 1572000 bytes, 864 under the budget of 1572864"
        );
        assert!(size_report(SERVICE_BUDGET).is_ok());
        assert_eq!(
            size_report(SERVICE_BUDGET + 1).unwrap_err(),
            "(size budget): expected syspilot-svc.exe to take at most 1572864 bytes | received: 1572865. See docs/architecture/overhead.md"
        );
    }
}
