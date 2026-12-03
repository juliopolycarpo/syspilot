//! Finding a new release, and getting it onto the machine verified.
//!
//! Everything outside the process sits behind two traits, so the whole path
//! runs against fakes in tests: [`Releases`] is where releases are
//! published, [`Packages`] is Windows Installer.
//!
//! The order of [`install`] is the security of the updater. The package is
//! downloaded into a directory only LocalSystem and administrators can
//! write, its signature is verified against a key compiled into this
//! executable, and only then is anything in it read or run. The release tag
//! and every byte that arrives before that point are hints, never facts.

use std::fs::{self, File};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use syspilot_proto::update::{INSTALL_LOG, PARTIAL_SUFFIX, UpdaterReport, clear_downloads};

use crate::partial::{self, PartialDownload};
use crate::sshsig::{self, FileSignature, Key, SIGNATURE_FILE_MAX};
use crate::version::Version;

/// Largest package downloaded. A release is about 30 MiB.
const PACKAGE_MAX: u64 = 512 * 1024 * 1024;

/// What the user reads when the download's file is already there or open:
/// held by an updater started earlier, which a restart of the service doesn't
/// end (decision 50), by a virus scanner, or left by something that can't be
/// told apart from those. It says only what is true of all of them.
const DOWNLOAD_BUSY: &str =
    "Something still has the last download open. Try again in a few minutes.";

/// What the user reads when the package of the version to install is still
/// open: Windows Installer has it, after an installation that the service
/// stopped waiting for.
const INSTALLER_BUSY: &str =
    "Windows Installer is still installing an update. Try again when it has finished.";

/// Whether another process has `file` open, in any way. A file that isn't
/// there is not.
fn is_held_open(file: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    // No sharing: the open fails while anyone else has the file open.
    let exclusive = fs::OpenOptions::new().read(true).share_mode(0).open(file);
    exclusive.is_err_and(|error| partial::is_in_use(&error))
}

/// File name of the package of `version` in a release.
pub fn package_name(version: Version) -> String {
    format!("SysPilot-{version}-x64.msi")
}

/// File name of the signature of the package of `version`.
fn signature_name(version: Version) -> String {
    format!("{}.sig", package_name(version))
}

/// Where releases are published.
pub trait Releases {
    /// The tag of the newest published release, e.g. `v0.2.1`.
    fn latest_tag(&mut self) -> Result<String, String>;

    /// Writes the file `asset` of the release `tag` to `sink`. `Ok(false)`
    /// when the release has no such file.
    fn fetch(&mut self, tag: &str, asset: &str, sink: &mut dyn Write) -> Result<bool, String>;
}

/// Windows Installer, as far as the updater needs it.
pub trait Packages {
    /// The `ProductVersion` a package declares.
    fn product_version(&self, package: &Path) -> Result<String, String>;

    /// Starts installing `package` without any window and returns at once.
    /// The installation replaces this executable, so nothing waits for it;
    /// what happened is in `log`.
    fn install(&self, package: &Path, log: &Path) -> Result<(), String>;
}

/// A sink that takes at most `left` bytes, so that nothing from the network
/// can fill the disk or the memory.
struct Limited<W> {
    inner: W,
    left: u64,
}

impl<W: Write> Write for Limited<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() as u64 > self.left {
            return Err(io::Error::other("the download is larger than a release can be"));
        }
        self.left -= bytes.len() as u64;
        self.inner.write_all(bytes)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// The newest release if it is newer than `current` and carries a signature
/// of the right kind from a trusted key. A release that is published but not
/// signed yet is not offered: `None`, as if it were not there.
fn newer_signed_release(
    releases: &mut dyn Releases,
    trusted: &[Key],
    current: Version,
) -> Result<Option<(Version, FileSignature)>, String> {
    let tag = releases.latest_tag()?;
    let version = Version::from_tag(&tag).ok_or_else(|| {
        format!("(release tag): expected v<major>.<minor>.<patch> | received: {tag:?}")
    })?;
    if version <= current {
        return Ok(None);
    }
    let mut text = Limited { inner: Vec::new(), left: SIGNATURE_FILE_MAX };
    if !releases.fetch(&version.tag(), &signature_name(version), &mut text)? {
        return Ok(None);
    }
    let signature = FileSignature::parse(&String::from_utf8_lossy(&text.inner))?;
    signature.check_shape(trusted)?;
    Ok(Some((version, signature)))
}

/// Looks for a release newer than `current`.
pub fn check(
    releases: &mut dyn Releases,
    trusted: &[Key],
    current: Version,
) -> Result<UpdaterReport, String> {
    Ok(match newer_signed_release(releases, trusted, current)? {
        Some((version, _)) => UpdaterReport::Available(version.to_string()),
        None => UpdaterReport::Current,
    })
}

/// Downloads the package of `version` into `directory` and returns it once
/// `signature` has been verified over it. A package that does not verify is
/// deleted.
///
/// The download is one open file ([`PartialDownload`]) from its creation to
/// its rename, so a second updater for the same directory, which a restart of
/// the service can start while the first still runs, can neither rewrite the
/// bytes that were hashed nor take the file from under the rename: it fails
/// with [`DOWNLOAD_BUSY`] and the first finishes.
fn download_verified(
    releases: &mut dyn Releases,
    trusted: &[Key],
    version: Version,
    signature: &FileSignature,
    directory: &Path,
) -> Result<PathBuf, String> {
    let name = package_name(version);
    let package = directory.join(&name);
    let partial = directory.join(format!("{name}{PARTIAL_SUFFIX}"));
    let failure =
        |action: &str, error: io::Error| format!("{action} {}: {error}", partial.display());

    // One handle from the creation of the file to its rename: nobody else
    // can write, delete or rename it meanwhile, so the bytes that are hashed
    // below are the bytes that get the package's name.
    let partial_file = PartialDownload::create(&partial).map_err(|error| {
        if error.kind() == io::ErrorKind::AlreadyExists || partial::is_in_use(&error) {
            DOWNLOAD_BUSY.to_owned()
        } else {
            failure("create", error)
        }
    })?;
    let mut sink = Limited { inner: partial_file.file(), left: PACKAGE_MAX };
    let found = releases.fetch(&version.tag(), &name, &mut sink);
    let synced = partial_file.file().sync_all();
    let verified = (|| {
        if !found? {
            return Err(format!(
                "(release {version}): expected the file {name} | received: no such file"
            ));
        }
        synced.map_err(|error| failure("write", error))?;
        let mut content = partial_file.file();
        content.seek(SeekFrom::Start(0)).map_err(|error| failure("read", error))?;
        let digest = sshsig::digest_of(content).map_err(|error| failure("read", error))?;
        signature.verify(trusted, &digest)
    })();
    if let Err(problem) = verified {
        partial_file.discard();
        return Err(problem);
    }
    if let Err(error) = partial_file.rename_over(&package) {
        partial_file.discard();
        return Err(failure("rename", error));
    }
    // The file now has the package's name and the handle goes. From here on
    // the name holds only what was verified: it is only ever given by this
    // rename, so whatever replaces it is another verified package.
    drop(partial_file);
    Ok(package)
}

/// Installs the newest release if it is newer than `current`: downloads it
/// into `directory`, verifies it and hands it to Windows Installer.
pub fn install(
    releases: &mut dyn Releases,
    packages: &dyn Packages,
    trusted: &[Key],
    current: Version,
    directory: &Path,
) -> Result<UpdaterReport, String> {
    let Some((version, signature)) = newer_signed_release(releases, trusted, current)? else {
        return Ok(UpdaterReport::Current);
    };
    clear_downloads(directory)
        .map_err(|error| format!("clear {}: {error}", directory.display()))?;
    // What clear_downloads could not remove is held by someone. A package
    // that an earlier try left to Windows Installer, which is still running
    // after the service gave up on it (`INSTALL_TIMEOUT`), is the case that
    // matters: say so now and not after downloading 30 MiB, when the rename
    // onto it fails with a sharing violation.
    if is_held_open(&directory.join(package_name(version))) {
        return Err(INSTALLER_BUSY.to_owned());
    }
    let package = download_verified(releases, trusted, version, &signature, directory)?;

    // The tag said which version this is; the signed package has the last
    // word. A signed package of another version under this tag is a replay
    // of an old release, and Windows Installer would refuse it later with
    // less to say.
    let declared = packages.product_version(&package)?;
    if Version::parse(&declared) != Some(version) {
        let _ = fs::remove_file(&package);
        return Err(format!("(package version): expected {version} | received: {declared:?}"));
    }
    packages.install(&package, &directory.join(INSTALL_LOG))?;
    Ok(UpdaterReport::Installing(version.to_string()))
}

/// Verifies `signature_file` over `file` with the keys of this build: what
/// the updater will do with a release, for whoever is about to publish one.
pub fn verify_file(file: &Path, signature_file: &Path, trusted: &[Key]) -> Result<(), String> {
    let text = fs::read_to_string(signature_file)
        .map_err(|error| format!("read {}: {error}", signature_file.display()))?;
    let content = File::open(file).map_err(|error| format!("open {}: {error}", file.display()))?;
    let digest =
        sshsig::digest_of(content).map_err(|error| format!("read {}: {error}", file.display()))?;
    FileSignature::parse(&text)?.verify(trusted, &digest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scratch::ScratchDirectory;
    use crate::sshsig::fixtures::TestSigner;
    use std::cell::RefCell;
    use std::collections::HashMap;
    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

    /// A release host with one newest tag and the files put into it.
    #[derive(Default)]
    struct FakeReleases {
        latest: String,
        assets: HashMap<(String, String), Vec<u8>>,
        /// Every asset asked for, in order.
        fetched: Vec<String>,
        /// What another process does while a package is being downloaded: it
        /// runs once all the package's bytes are written and before the
        /// fetch returns, the moment the download file is complete and not
        /// yet verified.
        while_downloading: Option<Box<dyn FnMut()>>,
    }

    impl FakeReleases {
        fn with_latest(tag: &str) -> Self {
            Self { latest: tag.to_owned(), ..Self::default() }
        }

        fn publish(&mut self, tag: &str, asset: &str, content: &[u8]) {
            self.assets.insert((tag.to_owned(), asset.to_owned()), content.to_vec());
        }

        /// A release with a package signed by `signer`.
        fn signed(tag: &str, package: &[u8], signer: &TestSigner) -> Self {
            let version = Version::from_tag(tag).unwrap();
            let mut releases = Self::with_latest(tag);
            releases.publish(tag, &package_name(version), package);
            releases.publish(tag, &signature_name(version), signer.sign(package).as_bytes());
            releases
        }
    }

    impl Releases for FakeReleases {
        fn latest_tag(&mut self) -> Result<String, String> {
            Ok(self.latest.clone())
        }

        fn fetch(&mut self, tag: &str, asset: &str, sink: &mut dyn Write) -> Result<bool, String> {
            self.fetched.push(asset.to_owned());
            match self.assets.get(&(tag.to_owned(), asset.to_owned())) {
                None => Ok(false),
                Some(content) => {
                    // In pieces, as a network delivers.
                    for piece in content.chunks(7) {
                        sink.write_all(piece).map_err(|error| error.to_string())?;
                    }
                    if asset.ends_with(".msi")
                        && let Some(rival) = self.while_downloading.as_mut()
                    {
                        rival();
                    }
                    Ok(true)
                }
            }
        }
    }

    /// An installer that reports a fixed version and records what it was
    /// asked to install.
    struct FakePackages {
        version: String,
        installed: RefCell<Vec<(PathBuf, PathBuf)>>,
    }

    impl FakePackages {
        fn declaring(version: &str) -> Self {
            Self { version: version.to_owned(), installed: RefCell::default() }
        }
    }

    impl Packages for FakePackages {
        fn product_version(&self, _package: &Path) -> Result<String, String> {
            Ok(self.version.clone())
        }

        fn install(&self, package: &Path, log: &Path) -> Result<(), String> {
            self.installed.borrow_mut().push((package.to_owned(), log.to_owned()));
            Ok(())
        }
    }

    fn version(text: &str) -> Version {
        Version::parse(text).unwrap()
    }

    const PACKAGE: &[u8] = b"not really a Windows Installer package";

    #[test]
    fn a_newer_signed_release_is_available() {
        let signer = TestSigner::new(1);
        let mut releases = FakeReleases::signed("v0.2.1", PACKAGE, &signer);
        let report = check(&mut releases, &[signer.key()], version("0.2.0"));
        assert_eq!(report, Ok(UpdaterReport::Available("0.2.1".into())));
        assert_eq!(
            releases.fetched,
            ["SysPilot-0.2.1-x64.msi.sig"],
            "a check downloads no package"
        );
    }

    #[test]
    fn the_same_or_an_older_release_is_not_an_update() {
        let signer = TestSigner::new(1);
        for current in ["0.2.1", "0.3.0", "1.0.0"] {
            let mut releases = FakeReleases::signed("v0.2.1", PACKAGE, &signer);
            let report = check(&mut releases, &[signer.key()], version(current));
            assert_eq!(report, Ok(UpdaterReport::Current), "{current}");
            assert!(releases.fetched.is_empty(), "nothing is fetched for {current}");
        }
    }

    #[test]
    fn a_release_that_is_not_signed_yet_is_not_offered() {
        let signer = TestSigner::new(1);
        let mut releases = FakeReleases::with_latest("v0.2.1");
        releases.publish("v0.2.1", "SysPilot-0.2.1-x64.msi", PACKAGE);
        assert_eq!(
            check(&mut releases, &[signer.key()], version("0.2.0")),
            Ok(UpdaterReport::Current)
        );
        let scratch = ScratchDirectory::new("unsigned");
        let packages = FakePackages::declaring("0.2.1");
        let report =
            install(&mut releases, &packages, &[signer.key()], version("0.2.0"), &scratch.0);
        assert_eq!(report, Ok(UpdaterReport::Current));
        assert!(packages.installed.borrow().is_empty() && scratch.files().is_empty());
    }

    #[test]
    fn a_release_signed_by_someone_else_is_an_error_at_the_check_already() {
        let (signer, stranger) = (TestSigner::new(1), TestSigner::new(2));
        let mut releases = FakeReleases::signed("v0.2.1", PACKAGE, &stranger);
        let problem = check(&mut releases, &[signer.key()], version("0.2.0")).unwrap_err();
        assert_eq!(
            problem,
            "(signature): expected a key SysPilot releases are signed with | received: another key"
        );
    }

    #[test]
    fn a_tag_that_is_not_a_version_is_refused_before_anything_is_fetched() {
        let signer = TestSigner::new(1);
        for tag in ["latest", "v0.2", "v0.2.1/../../x", ""] {
            let mut releases = FakeReleases::with_latest(tag);
            let problem = check(&mut releases, &[signer.key()], version("0.2.0")).unwrap_err();
            assert_eq!(
                problem,
                format!("(release tag): expected v<major>.<minor>.<patch> | received: {tag:?}")
            );
            assert!(releases.fetched.is_empty());
        }
    }

    #[test]
    fn a_verified_release_is_handed_to_the_installer() {
        let signer = TestSigner::new(1);
        let mut releases = FakeReleases::signed("v0.2.1", PACKAGE, &signer);
        let scratch = ScratchDirectory::new("install");
        // What an earlier attempt left behind goes; the old log stays until
        // the installer writes the new one.
        for stale in ["SysPilot-0.2.0-x64.msi", "SysPilot-0.2.1-x64.msi.part", INSTALL_LOG] {
            fs::write(scratch.0.join(stale), b"stale").unwrap();
        }
        let packages = FakePackages::declaring("0.2.1");

        let report =
            install(&mut releases, &packages, &[signer.key()], version("0.2.0"), &scratch.0);
        assert_eq!(report, Ok(UpdaterReport::Installing("0.2.1".into())));
        let package = scratch.0.join("SysPilot-0.2.1-x64.msi");
        assert_eq!(fs::read(&package).unwrap(), PACKAGE);
        assert_eq!(*packages.installed.borrow(), [(package, scratch.0.join(INSTALL_LOG))]);
        assert_eq!(scratch.files(), ["SysPilot-0.2.1-x64.msi", INSTALL_LOG]);
    }

    #[test]
    fn a_leftover_that_is_held_open_does_not_stop_the_download() {
        let signer = TestSigner::new(1);
        let mut releases = FakeReleases::signed("v0.2.2", PACKAGE, &signer);
        let scratch = ScratchDirectory::new("held");
        // The partial download of an updater that is still running, held the
        // way every updater holds its file. It is for another version, so it
        // is not in this download's way.
        let held = scratch.0.join("SysPilot-0.2.1-x64.msi.part");
        let _holder = PartialDownload::create(&held).unwrap();
        let packages = FakePackages::declaring("0.2.2");

        let report =
            install(&mut releases, &packages, &[signer.key()], version("0.2.0"), &scratch.0);
        assert_eq!(
            report,
            Ok(UpdaterReport::Installing("0.2.2".into())),
            "(install): expected a leftover held open by someone else to be skipped"
        );
        assert_eq!(scratch.files(), ["SysPilot-0.2.1-x64.msi.part", "SysPilot-0.2.2-x64.msi"]);
    }

    #[test]
    fn a_second_install_into_the_same_directory_leaves_the_first_download_alone() {
        use std::cell::Cell;
        use std::rc::Rc;

        // The service restarted while an updater downloaded (decision 50
        // leaves it running) and the user asked to install: a second updater
        // starts in the same directory. It runs here at the worst moment for
        // the first, once the file is complete and before it is verified.
        let signer = TestSigner::new(1);
        let scratch = ScratchDirectory::new("two-updaters");
        let mut first = FakeReleases::signed("v0.2.2", PACKAGE, &signer);
        let rival_report = Rc::new(RefCell::new(None));
        let rival_installed = Rc::new(Cell::new(0));
        first.while_downloading = Some(Box::new({
            let (directory, key) = (scratch.0.clone(), signer.key());
            let (report, installed) = (rival_report.clone(), rival_installed.clone());
            move || {
                // A different package of the same release, signed by the
                // same key: what a rival that overwrites the file would leave.
                let mut releases = FakeReleases::signed(
                    "v0.2.2",
                    b"bytes of the second updater",
                    &TestSigner::new(1),
                );
                let packages = FakePackages::declaring("0.2.2");
                let outcome =
                    install(&mut releases, &packages, &[key], version("0.2.0"), &directory);
                installed.set(packages.installed.borrow().len());
                *report.borrow_mut() = Some(outcome);
            }
        }));
        let packages = FakePackages::declaring("0.2.2");

        let report = install(&mut first, &packages, &[signer.key()], version("0.2.0"), &scratch.0);

        assert_eq!(
            report,
            Ok(UpdaterReport::Installing("0.2.2".into())),
            "(first install): expected it to finish with its own download"
        );
        let package = scratch.0.join("SysPilot-0.2.2-x64.msi");
        assert_eq!(
            fs::read(&package).unwrap(),
            PACKAGE,
            "(package): expected the bytes the first updater verified"
        );
        assert_eq!(*packages.installed.borrow(), [(package, scratch.0.join(INSTALL_LOG))]);
        assert_eq!(
            *rival_report.borrow(),
            Some(Err(DOWNLOAD_BUSY.to_owned())),
            "(second install): expected it to stop at the file the first holds"
        );
        assert_eq!(rival_installed.get(), 0, "(second install): expected nothing installed");
        assert_eq!(scratch.files(), ["SysPilot-0.2.2-x64.msi"]);
    }

    /// Opens `path` the way Windows Installer holds its package: readers
    /// only.
    fn hold_like_the_installer(path: &Path) -> File {
        use std::os::windows::fs::OpenOptionsExt;
        fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(path).unwrap()
    }

    #[test]
    fn a_package_that_windows_installer_still_has_open_is_reported_before_downloading() {
        let signer = TestSigner::new(1);
        let mut releases = FakeReleases::signed("v0.2.2", PACKAGE, &signer);
        let scratch = ScratchDirectory::new("installer-busy");
        // The service gave up on an installation after `INSTALL_TIMEOUT` and
        // the user tries again while `msiexec` still has the package open.
        let package = scratch.0.join("SysPilot-0.2.2-x64.msi");
        fs::write(&package, b"being installed").unwrap();
        let _installer = hold_like_the_installer(&package);
        let packages = FakePackages::declaring("0.2.2");

        let problem =
            install(&mut releases, &packages, &[signer.key()], version("0.2.0"), &scratch.0)
                .unwrap_err();

        assert_eq!(problem, INSTALLER_BUSY);
        assert_eq!(releases.fetched, ["SysPilot-0.2.2-x64.msi.sig"], "no package was fetched");
        assert!(packages.installed.borrow().is_empty());
        assert_eq!(scratch.files(), ["SysPilot-0.2.2-x64.msi"], "no download file was made");
        assert_eq!(
            fs::read(&package).unwrap(),
            b"being installed",
            "(package): expected it untouched"
        );
    }

    #[test]
    fn a_file_is_held_open_only_while_someone_has_it() {
        let scratch = ScratchDirectory::new("held-open");
        let file = scratch.0.join("a.msi");
        assert!(!is_held_open(&file), "(absent file): expected not held open");
        fs::write(&file, b"x").unwrap();
        assert!(!is_held_open(&file), "(file nobody has open): expected not held open");
        let holder = hold_like_the_installer(&file);
        assert!(is_held_open(&file), "(file open by another handle): expected held open");
        drop(holder);
        assert!(!is_held_open(&file), "(file after its holder closed): expected not held open");
    }

    #[test]
    fn a_download_file_another_updater_holds_is_neither_truncated_nor_taken() {
        use std::io::{Read, Seek, SeekFrom};

        let signer = TestSigner::new(1);
        let mut releases = FakeReleases::signed("v0.2.2", PACKAGE, &signer);
        let scratch = ScratchDirectory::new("holder");
        let name = format!("SysPilot-0.2.2-x64.msi{PARTIAL_SUFFIX}");
        let holder = PartialDownload::create(&scratch.0.join(&name)).unwrap();
        holder.file().write_all(b"half of a download").unwrap();
        let packages = FakePackages::declaring("0.2.2");

        let problem =
            install(&mut releases, &packages, &[signer.key()], version("0.2.0"), &scratch.0)
                .unwrap_err();

        assert_eq!(
            problem, "Something still has the last download open. Try again in a few minutes.",
            "(held download file): expected the sentence that is true whoever holds it"
        );
        assert_eq!(problem, DOWNLOAD_BUSY);
        assert_eq!(releases.fetched, ["SysPilot-0.2.2-x64.msi.sig"], "no package was fetched");
        let mut kept = String::new();
        let mut file = holder.file();
        file.seek(SeekFrom::Start(0)).unwrap();
        file.read_to_string(&mut kept).unwrap();
        assert_eq!(kept, "half of a download", "(held file): expected it untouched");
        assert_eq!(scratch.files(), [name]);
    }

    #[test]
    fn a_package_that_was_changed_is_deleted_and_never_installed() {
        let signer = TestSigner::new(1);
        let mut releases = FakeReleases::signed("v0.2.1", PACKAGE, &signer);
        releases.publish("v0.2.1", "SysPilot-0.2.1-x64.msi", b"something else entirely");
        let scratch = ScratchDirectory::new("tampered");
        let packages = FakePackages::declaring("0.2.1");

        let problem =
            install(&mut releases, &packages, &[signer.key()], version("0.2.0"), &scratch.0)
                .unwrap_err();
        assert_eq!(
            problem,
            "(signature): expected a signature that matches the file | received: one that does not"
        );
        assert!(packages.installed.borrow().is_empty(), "nothing was installed");
        assert!(scratch.files().is_empty(), "{:?}", scratch.files());
    }

    #[test]
    fn a_signed_package_of_another_version_is_not_installed() {
        let signer = TestSigner::new(1);
        // An old, genuinely signed package republished under a new tag.
        let mut releases = FakeReleases::signed("v0.2.1", PACKAGE, &signer);
        let scratch = ScratchDirectory::new("replay");
        let packages = FakePackages::declaring("0.1.0");

        let problem =
            install(&mut releases, &packages, &[signer.key()], version("0.2.0"), &scratch.0)
                .unwrap_err();
        assert_eq!(problem, "(package version): expected 0.2.1 | received: \"0.1.0\"");
        assert!(packages.installed.borrow().is_empty());
        assert!(scratch.files().is_empty(), "{:?}", scratch.files());
    }

    #[test]
    fn a_release_without_its_package_says_so() {
        let signer = TestSigner::new(1);
        let mut releases = FakeReleases::signed("v0.2.1", PACKAGE, &signer);
        releases.assets.remove(&("v0.2.1".to_owned(), "SysPilot-0.2.1-x64.msi".to_owned()));
        let scratch = ScratchDirectory::new("no-package");
        let packages = FakePackages::declaring("0.2.1");
        let problem =
            install(&mut releases, &packages, &[signer.key()], version("0.2.0"), &scratch.0)
                .unwrap_err();
        assert_eq!(
            problem,
            "(release 0.2.1): expected the file SysPilot-0.2.1-x64.msi | received: no such file"
        );
        assert!(scratch.files().is_empty());
    }

    #[test]
    fn a_download_cannot_grow_past_its_limit() {
        let mut sink = Limited { inner: Vec::new(), left: 10 };
        sink.write_all(b"12345678").unwrap();
        let error = sink.write_all(b"901").unwrap_err();
        assert_eq!(error.to_string(), "the download is larger than a release can be");
        assert_eq!(sink.inner, b"12345678");

        // A signature file that never ends is cut off the same way.
        let signer = TestSigner::new(1);
        let mut releases = FakeReleases::with_latest("v0.2.1");
        let endless = vec![b'A'; SIGNATURE_FILE_MAX as usize + 1];
        releases.publish("v0.2.1", "SysPilot-0.2.1-x64.msi.sig", &endless);
        let problem = check(&mut releases, &[signer.key()], version("0.2.0")).unwrap_err();
        assert_eq!(problem, "the download is larger than a release can be");
    }

    #[test]
    fn a_file_and_its_signature_verify_from_disk() {
        let signer = TestSigner::new(1);
        let scratch = ScratchDirectory::new("verify");
        let (file, signature) = (scratch.0.join("package.msi"), scratch.0.join("package.msi.sig"));
        fs::write(&file, PACKAGE).unwrap();
        fs::write(&signature, signer.sign(PACKAGE)).unwrap();
        assert_eq!(verify_file(&file, &signature, &[signer.key()]), Ok(()));

        fs::write(&file, b"changed").unwrap();
        assert_eq!(
            verify_file(&file, &signature, &[signer.key()]),
            Err("(signature): expected a signature that matches the file | received: one that does not"
                .to_owned())
        );
        let absent = scratch.0.join("absent.sig");
        // ERROR_FILE_NOT_FOUND, spelled by the system in its own language.
        let not_found = io::Error::from_raw_os_error(2);
        assert_eq!(
            verify_file(&file, &absent, &[signer.key()]),
            Err(format!("read {}: {not_found}", absent.display())),
            "the missing file is named"
        );
    }
}
