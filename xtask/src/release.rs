//! The checks of a release and its signature.
//!
//! An installed SysPilot installs a new version only when the package has a
//! signature from a key listed in `installer\update-signers`. The private
//! half of that key stays with the maintainer, in an SSH agent, and never
//! reaches the build: a release is built by CI as a draft, signed here, and
//! only then published.
//!
//! The signature is an OpenSSH file signature (`ssh-keygen -Y sign`) with the
//! namespace `syspilot-update`, written next to the package as
//! `<package>.sig`. The agent asks for approval when the key is used.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::bounded::{Bounded, run_checked, system32};
use crate::checksum::with_suffix;
use crate::msi::Package;
use crate::package::{is_version, release_directory};
use crate::scratch::ScratchDir;

/// What `installer\syspilot.wxs` fixes for the product. A test instance has
/// another name, and is never released.
const PRODUCT_NAME: &str = "SysPilot";
const MANUFACTURER: &str = "SysPilot contributors";

/// The namespace of the signatures, which the updater asks for too.
const NAMESPACE: &str = "syspilot-update";

/// How long checking a signature may take. Generous: it reads one file.
const VERIFY_LIMIT: Duration = Duration::from_secs(120);

/// The version a release tag names: `v0.4.0` gives `0.4.0`. Only vX.Y.Z is a
/// release tag (see .github/workflows/release.yml).
fn tag_version(tag: &str) -> Result<&str, String> {
    tag.strip_prefix('v')
        .filter(|version| is_version(version))
        .ok_or_else(|| format!("(tag): expected vX.Y.Z | received: {tag}"))
}

/// Fails unless `tag` is the one of the workspace's version.
pub fn check_tag(tag: &str) -> Result<(), String> {
    // This crate's version is the workspace's.
    let version = env!("CARGO_PKG_VERSION");
    if tag_version(tag)? == version {
        println!("{tag} is the workspace version");
        Ok(())
    } else {
        Err(format!("(tag): expected v{version}, the version in Cargo.toml | received: {tag}"))
    }
}

/// `changelog` without the date of its newest release. The release PR dates
/// that on the day it ran git-cliff; the tag's run dates it by the squash
/// commit, which may be a later day.
fn without_newest_date(changelog: &str) -> String {
    let mut found = false;
    changelog
        .split_inclusive('\n')
        .map(|line| {
            let heading = line.trim_end();
            let date = heading.starts_with("## [").then(|| heading.rsplit_once(" - ")).flatten();
            match date {
                Some((version, date)) if !found && is_date(date) => {
                    found = true;
                    format!("{version}{}", &line[heading.len()..])
                }
                _ => line.to_owned(),
            }
        })
        .collect()
}

/// Whether `text` is written as a date: `2026-12-24`.
fn is_date(text: &str) -> bool {
    text.len() == 10
        && text.bytes().enumerate().all(|(at, byte)| match at {
            4 | 7 => byte == b'-',
            _ => byte.is_ascii_digit(),
        })
}

/// Fails unless CHANGELOG.md is what git-cliff writes at `tag`.
pub fn check_changelog(repository: &Path, tag: &str) -> Result<(), String> {
    tag_version(tag)?;
    let scratch = ScratchDir::create("changelog")?;
    let fresh = scratch.path().join("CHANGELOG.md");
    let committed = repository.join("CHANGELOG.md");
    let mut cliff = Command::new("git-cliff");
    run_checked("git cliff", cliff.arg("--output").arg(&fresh).current_dir(repository))?;
    let read = |path: &Path| {
        fs::read_to_string(path)
            .map(|text| without_newest_date(&text))
            .map_err(|error| format!("(CHANGELOG.md): cannot read {}: {error}", path.display()))
    };
    if read(&committed)? == read(&fresh)? {
        println!("CHANGELOG.md is up to date");
        return Ok(());
    }
    // For the log; it exits with 1 when the files differ.
    let _ = Command::new("git").args(["diff", "--no-index"]).arg(&committed).arg(&fresh).status();
    Err(format!(
        "(CHANGELOG.md): expected the output of git cliff at {tag} | received: a different file. Delete the tag, regenerate the file in a release PR (git cliff --tag {tag} -o CHANGELOG.md) and tag again"
    ))
}

/// Copies what the publish job releases into the new folder `stage`: the
/// product's package and checksum (`dist` also holds the test packages) and
/// the notes.
pub fn stage_release(
    repository: &Path,
    tag: &str,
    notes: &Path,
    stage: &Path,
) -> Result<(), String> {
    let name = format!("{PRODUCT_NAME}-{}-x64.msi", tag_version(tag)?);
    let package = repository.join("dist").join(name);
    let files = [package.clone(), with_suffix(&package, ".sha256"), notes.to_path_buf()];
    for file in &files {
        if !file.is_file() {
            return Err(format!(
                "(release files): expected {} | received: no such file",
                file.display()
            ));
        }
    }
    fs::create_dir(stage)
        .map_err(|error| format!("(release files): cannot create {}: {error}", stage.display()))?;
    for file in &files {
        fs::copy(file, stage.join(file.file_name().unwrap_or_default()))
            .map_err(|error| format!("(release files): cannot copy {}: {error}", file.display()))?;
    }
    Ok(())
}

/// Fails unless the package at `path` is the product's for `tag`. A signature
/// makes it an update for every installed copy, and the draft is built by CI,
/// which the key does not trust. This stops a package of another version; it
/// does not tell a rebuilt package of the same version from the one CI built.
fn check_release_package(path: &Path, tag: &str) -> Result<(), String> {
    let version = tag_version(tag)?;
    let package = Package::open(path)?;
    for (property, expected, whose) in [
        ("ProductVersion", version, ", the tag's"),
        ("ProductName", PRODUCT_NAME, ""),
        ("Manufacturer", MANUFACTURER, ""),
    ] {
        let found = package.property(property)?;
        if found.as_deref() != Some(expected) {
            return Err(format!(
                "(package): expected {property} {expected}{whose} | received: {}",
                found.as_deref().unwrap_or("no such property")
            ));
        }
    }
    Ok(())
}

/// Empties and returns the folder a release's package is downloaded into. The
/// tag is checked before it is part of a path that gets deleted: `x\..\..\..\docs`
/// would name a folder outside `dist`.
fn reset_download_folder(repository: &Path, tag: &str) -> Result<PathBuf, String> {
    tag_version(tag)?;
    let folder = repository.join("dist").join(format!("release-{tag}"));
    if folder.exists() {
        fs::remove_dir_all(&folder).map_err(|error| {
            format!("(release {tag}): cannot empty {}: {error}", folder.display())
        })?;
    }
    Ok(folder)
}

/// The public key of `signer` in the list the updater is built with: a
/// signature from any other key would be refused by every installed copy.
fn public_key<'a>(signers: &'a str, signer: &str) -> Option<&'a str> {
    let line = signers.lines().find(|line| line.split_whitespace().next() == Some(signer))?;
    let key = &line[line.find("ssh-ed25519 ")?..];
    let end = key["ssh-ed25519 ".len()..].find(char::is_whitespace);
    Some(end.map_or(key, |end| &key[.."ssh-ed25519 ".len() + end]))
}

/// The programs a release is signed with.
pub trait ReleaseTools {
    /// Downloads the .msi files of the release `tag` into `folder`.
    fn download(&self, tag: &str, folder: &Path) -> Result<(), String>;
    /// Has the agent sign `package` with the key `public_key`, into
    /// `<package>.sig`.
    fn sign(&self, package: &Path, public_key: &str) -> Result<(), String>;
    /// Checks `signature`, made by `signer`, against `package`.
    fn verify(&self, package: &Path, signature: &Path, signer: &str) -> Result<(), String>;
    /// Adds `signature` to the release `tag`.
    fn upload(&self, tag: &str, signature: &Path) -> Result<(), String>;
    /// Takes the release `tag` out of draft.
    fn publish(&self, tag: &str) -> Result<(), String>;
}

/// `gh`, the OpenSSH client of Windows, and the updater when it is built.
pub struct InstalledTools<'a> {
    /// The checkout they work in.
    pub repository: &'a Path,
}

impl InstalledTools<'_> {
    fn signers(&self) -> PathBuf {
        self.repository.join(r"installer\update-signers")
    }

    fn gh(&self, tag: &str, arguments: &[&str]) -> Result<(), String> {
        let mut gh = Command::new("gh");
        gh.args(arguments).current_dir(self.repository);
        run_checked(&format!("release {tag}"), &mut gh)
    }
}

/// Windows' own ssh-keygen: it is the one that talks to the agent's pipe.
fn ssh_keygen() -> Result<PathBuf, String> {
    let keygen = system32(r"OpenSSH\ssh-keygen.exe")?;
    if keygen.is_file() {
        Ok(keygen)
    } else {
        Err(format!(
            "(ssh-keygen): expected the OpenSSH client of Windows | received: no {}",
            keygen.display()
        ))
    }
}

impl ReleaseTools for InstalledTools<'_> {
    fn download(&self, tag: &str, folder: &Path) -> Result<(), String> {
        let folder = folder.display().to_string();
        self.gh(tag, &["release", "download", tag, "--pattern", "*.msi", "--dir", &folder])
    }

    fn sign(&self, package: &Path, public_key: &str) -> Result<(), String> {
        let scratch = ScratchDir::create("release-key")?;
        let key = scratch.path().join("release-key.pub");
        fs::write(&key, format!("{public_key}\n"))
            .map_err(|error| format!("(signing): cannot write {}: {error}", key.display()))?;
        // With a public key, ssh-keygen asks the agent for the private half.
        let mut keygen = Command::new(ssh_keygen()?);
        keygen.args(["-Y", "sign", "-f"]).arg(&key);
        keygen.args(["-n", NAMESPACE, "-O", "hashalg=sha512"]).arg(package);
        run_checked("signing", &mut keygen)
            .map_err(|error| format!("{error}. Is the agent running and the key in it?"))
    }

    fn verify(&self, package: &Path, signature: &Path, signer: &str) -> Result<(), String> {
        // The way a user can, with OpenSSH and the list in the repository.
        let input = File::open(package)
            .map_err(|error| format!("(signature): cannot read {}: {error}", package.display()))?;
        let mut keygen = Command::new(ssh_keygen()?);
        keygen.args(["-Y", "verify", "-f"]).arg(self.signers());
        keygen.args(["-I", signer, "-n", NAMESPACE, "-s"]).arg(signature).stdin(input);
        let code = Bounded { what: "signature check", limit: VERIFY_LIMIT }.status(&mut keygen)?;
        if code != 0 {
            return Err(format!(
                "(signature): expected ssh-keygen to verify {} | received: exit code {code}",
                signature.display()
            ));
        }
        // And the way an installed copy will: the same code, with the same
        // compiled-in keys.
        let updater = release_directory(self.repository).join("syspilot-update.exe");
        if !updater.is_file() {
            eprintln!(
                "warning: the updater is not built here, so only ssh-keygen checked the signature"
            );
            return Ok(());
        }
        run_checked("updater", Command::new(updater).arg("verify").arg(package).arg(signature))
    }

    fn upload(&self, tag: &str, signature: &Path) -> Result<(), String> {
        let signature = signature.display().to_string();
        self.gh(tag, &["release", "upload", tag, &signature, "--clobber"])
    }

    fn publish(&self, tag: &str) -> Result<(), String> {
        self.gh(tag, &["release", "edit", tag, "--draft=false"])
    }
}

/// What to sign.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Subject {
    /// A package on this machine.
    Package(PathBuf),
    /// The package of a release on GitHub (a draft counts). Its signature is
    /// uploaded to it, and `publish` then offers it to every installed copy.
    Release { tag: String, publish: bool },
}

/// Signs `subject` with the key called `signer` in `installer\update-signers`.
pub fn sign_release(
    repository: &Path,
    subject: &Subject,
    signer: &str,
    tools: &dyn ReleaseTools,
) -> Result<(), String> {
    let signers = repository.join(r"installer\update-signers");
    let list = fs::read_to_string(&signers)
        .map_err(|error| format!("(signer): cannot read {}: {error}", signers.display()))?;
    let key = public_key(&list, signer).ok_or_else(|| {
        format!(
            "(signer): expected a line for {signer} with an ssh-ed25519 key in {} | received: none",
            signers.display()
        )
    })?;
    let package = match subject {
        Subject::Package(package) => package.clone(),
        Subject::Release { tag, .. } => download_package(repository, tag, tools)?,
    };
    let signature = with_suffix(&package, ".sig");
    if signature.exists() {
        fs::remove_file(&signature).map_err(|error| {
            format!("(signing): cannot replace {}: {error}", signature.display())
        })?;
    }
    tools.sign(&package, key)?;
    if !signature.is_file() {
        return Err(format!(
            "(signing): expected the agent to write {} | received: no such file",
            signature.display()
        ));
    }
    tools.verify(&package, &signature, signer)?;
    if let Subject::Release { tag, publish } = subject {
        tools.upload(tag, &signature)?;
        if *publish {
            tools.publish(tag)?;
            println!("Release {tag} is signed and published.");
        } else {
            println!(
                "Release {tag} is signed. It is offered to installed copies once it is published."
            );
        }
    }
    println!("{}", signature.display());
    Ok(())
}

/// Downloads the one package of the release `tag` and checks that it is the
/// tag's, so nothing is signed if not.
fn download_package(
    repository: &Path,
    tag: &str,
    tools: &dyn ReleaseTools,
) -> Result<PathBuf, String> {
    let folder = reset_download_folder(repository, tag)?;
    tools.download(tag, &folder)?;
    let mut packages: Vec<PathBuf> = fs::read_dir(&folder)
        .map_err(|error| format!("(release {tag}): cannot list {}: {error}", folder.display()))?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "msi"))
        .collect();
    match (packages.pop(), packages.len()) {
        (Some(package), 0) => {
            check_release_package(&package, tag)?;
            Ok(package)
        }
        (None, _) => Err(format!("(release {tag}): expected one .msi | received: 0")),
        (Some(_), others) => {
            Err(format!("(release {tag}): expected one .msi | received: {}", others + 1))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::msi::write_property_package;
    use std::cell::RefCell;

    const GOOD: [(&str, &str); 3] = [
        ("ProductVersion", "0.4.0"),
        ("ProductName", "SysPilot"),
        ("Manufacturer", "SysPilot contributors"),
    ];

    #[test]
    fn only_three_numbers_behind_a_v_are_a_release_tag() {
        assert_eq!(tag_version("v0.4.12"), Ok("0.4.12"));
        for tag in [
            "v0.4",
            "V0.4.0",
            "0.4.0",
            "v0.4.0-rc.1",
            "v0.4.0.1",
            "v0.4.x",
            " v0.4.0",
            "v0.4.0\n",
            "",
        ] {
            assert_eq!(
                tag_version(tag).unwrap_err(),
                format!("(tag): expected vX.Y.Z | received: {tag}")
            );
        }
    }

    #[test]
    fn a_tag_must_be_the_workspace_version() {
        let version = env!("CARGO_PKG_VERSION");
        assert_eq!(check_tag(&format!("v{version}")), Ok(()));
        assert_eq!(
            check_tag("v0.0.1").unwrap_err(),
            format!("(tag): expected v{version}, the version in Cargo.toml | received: v0.0.1")
        );
    }

    #[test]
    fn only_the_newest_date_is_left_out_of_the_changelog() {
        let text = |newest: &str, older: &str| {
            format!(
                "# Changelog\n\n## [0.2.0](url) - {newest}\n\n- a - b\n\n## [0.1.0](url) - {older}\n"
            )
        };
        let written = without_newest_date(&text("2026-12-01", "2026-11-01"));
        assert_eq!(
            written,
            "# Changelog\n\n## [0.2.0](url)\n\n- a - b\n\n## [0.1.0](url) - 2026-11-01\n"
        );
        assert_eq!(written, without_newest_date(&text("2026-12-03", "2026-11-01")));
        assert_ne!(written, without_newest_date(&text("2026-12-01", "2026-11-02")));
        assert_eq!(without_newest_date("## [x](url) - soon\n"), "## [x](url) - soon\n");
    }

    #[test]
    fn the_release_files_are_collected_or_named() {
        let scratch = ScratchDir::create("release-test").unwrap();
        let dist = scratch.path().join("dist");
        fs::create_dir(&dist).unwrap();
        let notes = scratch.path().join("release-notes.md");
        fs::write(&notes, "notes").unwrap();
        fs::write(dist.join("SysPilot-1.2.3-x64.msi"), "package").unwrap();
        fs::write(dist.join("SysPilot-Test.msi-1.2.3-x64.msi"), "test package").unwrap();
        let stage = scratch.path().join("stage");
        let checksum = dist.join("SysPilot-1.2.3-x64.msi.sha256");
        assert_eq!(
            stage_release(scratch.path(), "v1.2.3", &notes, &stage).unwrap_err(),
            format!("(release files): expected {} | received: no such file", checksum.display())
        );
        fs::write(&checksum, "hash").unwrap();
        stage_release(scratch.path(), "v1.2.3", &notes, &stage).unwrap();
        assert_eq!(
            crate::leftovers::leftover_names(&stage),
            ["SysPilot-1.2.3-x64.msi", "SysPilot-1.2.3-x64.msi.sha256", "release-notes.md"]
        );
    }

    #[test]
    fn a_package_must_be_the_products_for_the_tag() {
        let scratch = ScratchDir::create("release-test").unwrap();
        let check = |name: &str, tag: &str, change: Option<(&str, &str)>| {
            let path = scratch.path().join(format!("{name}.msi"));
            let properties: Vec<(&str, &str)> = GOOD
                .iter()
                .map(|(key, value)| match change {
                    Some((changed, value)) if changed == *key => (*key, value),
                    _ => (*key, *value),
                })
                .filter(|(_, value)| !value.is_empty())
                .collect();
            write_property_package(&path, &properties);
            check_release_package(&path, tag)
        };
        assert_eq!(check("good", "v0.4.0", None), Ok(()));
        for (name, tag, change, message) in [
            ("older", "v0.4.1", None, "ProductVersion 0.4.1, the tag's | received: 0.4.0"),
            (
                "none",
                "v0.4.0",
                Some(("ProductVersion", "")),
                "ProductVersion 0.4.0, the tag's | received: no such property",
            ),
            (
                "longer",
                "v0.4.0",
                Some(("ProductVersion", "0.4.0.1")),
                "ProductVersion 0.4.0, the tag's | received: 0.4.0.1",
            ),
            (
                "test-instance",
                "v0.4.0",
                Some(("ProductName", "SysPilot-Test.msi")),
                "ProductName SysPilot | received: SysPilot-Test.msi",
            ),
            (
                "other-case",
                "v0.4.0",
                Some(("ProductName", "syspilot")),
                "ProductName SysPilot | received: syspilot",
            ),
            (
                "stranger",
                "v0.4.0",
                Some(("Manufacturer", "Somebody else")),
                "Manufacturer SysPilot contributors | received: Somebody else",
            ),
        ] {
            assert_eq!(
                check(name, tag, change).unwrap_err(),
                format!("(package): expected {message}")
            );
        }
    }

    #[test]
    fn the_signers_key_is_read_from_the_list() {
        let list = "# comment\nother namespaces=\"x\" ssh-ed25519 AAAAother\nsyspilot namespaces=\"syspilot-update\" ssh-ed25519 AAAAkey a comment\nrsa ssh-rsa AAAA\n";
        assert_eq!(public_key(list, "syspilot"), Some("ssh-ed25519 AAAAkey"));
        assert_eq!(public_key(list, "other"), Some("ssh-ed25519 AAAAother"));
        assert_eq!(public_key(list, "sys"), None);
        assert_eq!(public_key(list, "rsa"), None);
        let repository =
            fs::read_to_string(crate::repository_root().join("installer/update-signers"));
        assert!(public_key(&repository.unwrap(), "syspilot").is_some());
    }

    /// Records what it is asked for, and "downloads" `packages`: a name with
    /// the version its database declares.
    struct FakeReleaseTools {
        calls: RefCell<Vec<String>>,
        packages: Vec<(&'static str, &'static str)>,
        verifies: bool,
    }

    impl FakeReleaseTools {
        fn with(packages: &[(&'static str, &'static str)]) -> Self {
            Self { calls: RefCell::default(), packages: packages.to_vec(), verifies: true }
        }

        fn called(&self, call: impl Into<String>) {
            self.calls.borrow_mut().push(call.into());
        }
    }

    impl ReleaseTools for FakeReleaseTools {
        fn download(&self, tag: &str, folder: &Path) -> Result<(), String> {
            self.called(format!("download {tag}"));
            fs::create_dir_all(folder).map_err(|error| error.to_string())?;
            for (name, version) in &self.packages {
                let mut properties = GOOD;
                properties[0].1 = version;
                write_property_package(&folder.join(name), &properties);
            }
            Ok(())
        }

        fn sign(&self, package: &Path, public_key: &str) -> Result<(), String> {
            self.called(format!("sign with {public_key}"));
            let signature = with_suffix(package, ".sig");
            assert!(!signature.exists(), "an old signature is removed first");
            fs::write(signature, "signature").map_err(|error| error.to_string())
        }

        fn verify(&self, _: &Path, _: &Path, signer: &str) -> Result<(), String> {
            self.called(format!("verify {signer}"));
            if self.verifies { Ok(()) } else { Err("(signature): refused".to_owned()) }
        }

        fn upload(&self, tag: &str, signature: &Path) -> Result<(), String> {
            let name = signature.file_name().unwrap().to_string_lossy();
            self.called(format!("upload {name} to {tag}"));
            Ok(())
        }

        fn publish(&self, tag: &str) -> Result<(), String> {
            self.called(format!("publish {tag}"));
            Ok(())
        }
    }

    /// A checkout with a signer list and a folder beside `dist`.
    fn checkout() -> ScratchDir {
        let scratch = ScratchDir::create("release-test").unwrap();
        for folder in ["installer", "docs", "dist"] {
            fs::create_dir(scratch.path().join(folder)).unwrap();
        }
        fs::write(scratch.path().join("installer/update-signers"), "syspilot ssh-ed25519 KEY\n")
            .unwrap();
        fs::write(scratch.path().join("docs/keep.txt"), "documentation").unwrap();
        scratch
    }

    fn release(tag: &str, publish: bool) -> Subject {
        Subject::Release { tag: tag.to_owned(), publish }
    }

    #[test]
    fn a_release_is_downloaded_checked_signed_verified_and_published_in_order() {
        let checkout = checkout();
        let tools = FakeReleaseTools::with(&[("SysPilot-0.4.0-x64.msi", "0.4.0")]);
        sign_release(checkout.path(), &release("v0.4.0", true), "syspilot", &tools).unwrap();
        assert_eq!(
            *tools.calls.borrow(),
            [
                "download v0.4.0",
                "sign with ssh-ed25519 KEY",
                "verify syspilot",
                "upload SysPilot-0.4.0-x64.msi.sig to v0.4.0",
                "publish v0.4.0"
            ]
        );
        let draft = FakeReleaseTools::with(&[("a.msi", "0.4.0")]);
        sign_release(checkout.path(), &release("v0.4.0", false), "syspilot", &draft).unwrap();
        assert!(!draft.calls.borrow().contains(&"publish v0.4.0".to_owned()));
        assert!(
            !checkout.path().join("dist/release-v0.4.0/SysPilot-0.4.0-x64.msi").exists(),
            "the earlier download is removed"
        );
    }

    #[test]
    fn a_wrong_package_is_never_signed() {
        for (packages, message) in [
            (
                vec![("a.msi", "0.3.9")],
                "(package): expected ProductVersion 0.4.0, the tag's | received: 0.3.9",
            ),
            (vec![], "(release v0.4.0): expected one .msi | received: 0"),
            (
                vec![("a.msi", "0.4.0"), ("b.msi", "0.4.0")],
                "(release v0.4.0): expected one .msi | received: 2",
            ),
        ] {
            let checkout = checkout();
            let tools = FakeReleaseTools::with(&packages);
            let result =
                sign_release(checkout.path(), &release("v0.4.0", true), "syspilot", &tools);
            assert_eq!(result.unwrap_err(), message);
            assert_eq!(*tools.calls.borrow(), ["download v0.4.0"]);
        }
    }

    #[test]
    fn a_wrong_tag_deletes_and_downloads_nothing() {
        let checkout = checkout();
        for tag in [r"x\..\..\..\docs", r"v1.2.3\..\..\docs", "v1.2.3/../../docs", "v1.2.3 "] {
            let tools = FakeReleaseTools::with(&[]);
            assert_eq!(
                sign_release(checkout.path(), &release(tag, true), "syspilot", &tools).unwrap_err(),
                format!("(tag): expected vX.Y.Z | received: {tag}")
            );
            assert_eq!(*tools.calls.borrow(), Vec::<String>::new());
        }
        assert!(checkout.path().join("docs/keep.txt").is_file());
    }

    #[test]
    fn a_signature_that_does_not_verify_is_not_uploaded() {
        let checkout = checkout();
        let mut tools = FakeReleaseTools::with(&[("a.msi", "0.4.0")]);
        tools.verifies = false;
        let result = sign_release(checkout.path(), &release("v0.4.0", true), "syspilot", &tools);
        assert_eq!(result.unwrap_err(), "(signature): refused");
        assert_eq!(tools.calls.borrow().last().unwrap(), "verify syspilot");
    }

    #[test]
    fn a_package_on_this_machine_is_signed_and_goes_nowhere() {
        let checkout = checkout();
        let package = checkout.path().join("local.msi");
        fs::write(&package, "package").unwrap();
        fs::write(with_suffix(&package, ".sig"), "an old signature").unwrap();
        let tools = FakeReleaseTools::with(&[]);
        let subject = Subject::Package(package);
        sign_release(checkout.path(), &subject, "syspilot", &tools).unwrap();
        assert_eq!(*tools.calls.borrow(), ["sign with ssh-ed25519 KEY", "verify syspilot"]);
        assert_eq!(
            sign_release(checkout.path(), &subject, "nobody", &tools).unwrap_err(),
            format!(
                "(signer): expected a line for nobody with an ssh-ed25519 key in {} | received: none",
                checkout.path().join(r"installer\update-signers").display()
            )
        );
    }
}
