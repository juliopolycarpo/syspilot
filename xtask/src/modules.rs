//! `cargo xtask fetch-modules`: downloads the pinned PawnIO.Modules release
//! and places the modules SysPilot uses next to their licence text.
//!
//! The blobs are LGPL-2.1 files signed by the PawnIO author. They are
//! never committed and never embedded in an executable, so the service
//! reads them from a directory at run time.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::scratch::ScratchDir;
use crate::sha256::sha256_file_hex;

/// One file taken out of the release archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedFile {
    /// Name of the member inside the archive.
    pub member: &'static str,
    /// Name it gets in the destination directory.
    pub target: &'static str,
    /// Expected SHA-256, lowercase hex.
    pub sha256: &'static str,
}

/// A release archive and the files used from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pins {
    /// Download URL of the zip.
    pub archive_url: &'static str,
    /// Expected SHA-256 of the zip, lowercase hex.
    pub archive_sha256: &'static str,
    /// Files to extract.
    pub files: &'static [PinnedFile],
}

/// PawnIO.Modules 0.2.12 (see `docs/research/pawnio.md`).
pub const PINNED_RELEASE: Pins = Pins {
    archive_url: "https://github.com/namazso/PawnIO.Modules/releases/download/0.2.12/release_0_2_12.zip",
    archive_sha256: "09698897ce19b92f1043a2e322cfcf0b1fe823e0b576971b178a65244fb0af9d",
    files: &[
        PinnedFile {
            member: "IntelMSR.bin",
            target: "IntelMSR.bin",
            sha256: "30a5a302283de1e080dfee99e686eca91d7e53e911095cb91a320fb961f1ce12",
        },
        PinnedFile {
            member: "AMDFamily17.bin",
            target: "AMDFamily17.bin",
            sha256: "dae74615761b78bdf064dfb3e136252ddcc6fc727d88f14738d0e5800d427a91",
        },
        PinnedFile {
            member: "LpcIO.bin",
            target: "LpcIO.bin",
            sha256: "b3896a1cab0d808fca31fe2ebcae045d59dac690da87b17c858bb8da357eb45e",
        },
        PinnedFile {
            member: "SmbusI801.bin",
            target: "SmbusI801.bin",
            sha256: "a0f7d066e7efda28c0e754c1f52dbd8dc280d388ba8575b514a80cb67490530c",
        },
        PinnedFile {
            member: "IntelPCHThermal.bin",
            target: "IntelPCHThermal.bin",
            sha256: "478500ae78aebef3ae7a0b5fe4848d2d5737e8f7c5d51200c284a61c21d7865d",
        },
        PinnedFile {
            member: "COPYING",
            target: "LICENSE-LGPL-2.1.txt",
            sha256: "1e7e6bae5a5bde32f1ae5a7c37a082d1ab03cf89354f7f936ac40be9e39a6531",
        },
    ],
};

/// What a run did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Every file was already present with the pinned hash.
    UpToDate,
    /// The archive was downloaded and these targets were written.
    Fetched(Vec<&'static str>),
}

/// Downloads and unpacks; replaced in tests by a fake.
pub trait Transport {
    /// Downloads `url` to the file `destination`.
    fn download(&self, url: &str, destination: &Path) -> Result<(), String>;
    /// Extracts the named `members` of `archive` into the directory `into`.
    fn extract(&self, archive: &Path, members: &[&str], into: &Path) -> Result<(), String>;
}

/// Seconds `curl` may take to connect. A host that doesn't answer would
/// otherwise hold the release job until its own timeout.
const CURL_CONNECT_TIMEOUT_SECONDS: &str = "30";

/// Seconds one `curl` attempt may take in all. The archive is about 80 KB;
/// a transfer that stalls part-way would otherwise never end.
const CURL_MAX_TIME_SECONDS: &str = "300";

/// The command line of `curl.exe` that saves `url` to `destination`.
fn curl_arguments(url: &str, destination: &Path) -> Vec<OsString> {
    let mut arguments: Vec<OsString> = [
        "--fail",
        "--silent",
        "--show-error",
        "--location",
        "--retry",
        "3",
        "--connect-timeout",
        CURL_CONNECT_TIMEOUT_SECONDS,
        "--max-time",
        CURL_MAX_TIME_SECONDS,
        "--proto",
        "=https",
        "--output",
    ]
    .into_iter()
    .map(OsString::from)
    .collect();
    arguments.push(destination.into());
    arguments.push(url.into());
    arguments
}

/// Uses `curl.exe` and `tar.exe`, both part of Windows 10 and later.
pub struct WindowsTools;

impl WindowsTools {
    /// Full path of a System32 tool. A bare name would also search the
    /// current directory, where a downloaded file could shadow it.
    fn system_tool(name: &str) -> Result<PathBuf, String> {
        Self::tool_under(std::env::var_os("SystemRoot"), name)
    }

    /// [`Self::system_tool`] for a given `SystemRoot`, so that a test can
    /// reach the unset case without changing the process's environment.
    fn tool_under(system_root: Option<OsString>, name: &str) -> Result<PathBuf, String> {
        let root = system_root.ok_or(
            "(fetch-modules): expected the SystemRoot environment variable | received: unset",
        )?;
        let path = Path::new(&root).join("System32").join(name);
        if path.is_file() {
            Ok(path)
        } else {
            Err(format!(
                "(fetch-modules): expected {name} in System32 | received: {} does not exist",
                path.display()
            ))
        }
    }

    fn run(mut command: Command, what: &str) -> Result<(), String> {
        let output = command
            .output()
            .map_err(|error| format!("(fetch-modules): {what} could not start: {error}"))?;
        if output.status.success() {
            return Ok(());
        }
        Err(format!(
            "(fetch-modules): expected {what} to succeed | received: {} {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

impl Transport for WindowsTools {
    fn download(&self, url: &str, destination: &Path) -> Result<(), String> {
        let mut command = Command::new(Self::system_tool("curl.exe")?);
        command.args(curl_arguments(url, destination));
        Self::run(command, &format!("download of {url}"))
    }

    fn extract(&self, archive: &Path, members: &[&str], into: &Path) -> Result<(), String> {
        let mut command = Command::new(Self::system_tool("tar.exe")?);
        command.arg("-xf").arg(archive).arg("-C").arg(into).args(members);
        Self::run(command, "tar extraction")
    }
}

/// Compares two hashes, naming both on mismatch.
pub fn check_hash(what: &str, expected: &str, received: &str) -> Result<(), String> {
    if expected.eq_ignore_ascii_case(received) {
        Ok(())
    } else {
        Err(format!("({what}): expected sha256 {expected} | received: {received}"))
    }
}

/// Whether `name` is a kind of file a fetch writes or leaves behind: a
/// module, a licence text or an unfinished copy. `--dir` may be any folder,
/// so only these are ever counted or removed, and the package takes exactly
/// these.
fn is_fetch_file(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.ends_with(".bin")
        || name.ends_with(UNFINISHED_SUFFIX)
        || (name.starts_with("license-") && name.ends_with(".txt"))
}

/// What `fetch_modules` copies to before it renames into place.
const UNFINISHED_SUFFIX: &str = ".part";

/// The files of `directory` (not folders) whose names `keep` accepts, sorted.
/// Empty when the directory can't be read.
fn files_in(directory: &Path, keep: impl Fn(&str) -> bool) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .filter(|entry| keep(&entry.file_name().to_string_lossy()))
        .map(|entry| entry.path())
        .collect();
    files.sort();
    files
}

/// Modules, licence texts and unfinished copies in `directory` that `pins`
/// doesn't list. Names compare without regard to case, as the file system
/// does, so a pinned file is never taken for a stray one.
fn unpinned_files(pins: &Pins, directory: &Path) -> Vec<PathBuf> {
    files_in(directory, |name| {
        is_fetch_file(name) && !pins.files.iter().any(|file| file.target.eq_ignore_ascii_case(name))
    })
}

/// The unfinished copies in `directory`.
fn unfinished_files(directory: &Path) -> Vec<PathBuf> {
    files_in(directory, |name| name.to_ascii_lowercase().ends_with(UNFINISHED_SUFFIX))
}

/// Removes `files`, naming the first one that can't be.
fn remove_files(files: &[PathBuf]) -> Result<(), String> {
    for file in files {
        fs::remove_file(file).map_err(|error| {
            format!("(fetch-modules): cannot remove {}: {error}", file.display())
        })?;
    }
    Ok(())
}

/// Whether every target in `pins` already exists in `directory` with the
/// pinned hash, and nothing a fetch writes is there besides: a module an
/// older release pinned would be packaged along with the rest, and an
/// unfinished copy says the last run broke off.
pub fn is_up_to_date(pins: &Pins, directory: &Path) -> bool {
    pins.files.iter().all(|file| {
        sha256_file_hex(&directory.join(file.target))
            .is_ok_and(|hash| check_hash(file.target, file.sha256, &hash).is_ok())
    }) && unpinned_files(pins, directory).is_empty()
}

/// Copies the verified files from `extracted` into `directory`.
fn place_files(pins: &Pins, extracted: &Path, directory: &Path) -> Result<(), String> {
    for file in pins.files {
        // Copy beside the destination and rename, so an interrupted run
        // never leaves a truncated module under its final name.
        let part = directory.join(format!("{}{UNFINISHED_SUFFIX}", file.target));
        fs::copy(extracted.join(file.member), &part).map_err(|error| {
            format!("(fetch-modules): cannot write {}: {error}", part.display())
        })?;
        fs::rename(&part, directory.join(file.target))
            .map_err(|error| format!("(fetch-modules): cannot place {}: {error}", file.target))?;
    }
    Ok(())
}

/// Fetches and verifies the files of `pins` into `directory`.
///
/// Does nothing when `force` is false and every file is already correct and
/// the directory holds no other module, licence text or unfinished copy.
/// Those others are removed once the new files are verified; files of other
/// kinds are never touched. The archive hash is checked before extraction and each extracted file's
/// hash before it is moved into place, so a tampered archive or a changed
/// member never reaches `directory`.
pub fn fetch_modules(
    pins: &Pins,
    directory: &Path,
    force: bool,
    transport: &dyn Transport,
) -> Result<Outcome, String> {
    if !force && is_up_to_date(pins, directory) {
        return Ok(Outcome::UpToDate);
    }

    // An unfinished copy from an earlier run is garbage whatever happens next.
    remove_files(&unfinished_files(directory))?;

    let scratch = ScratchDir::create("fetch-modules")?;
    let archive = scratch.path().join("release.zip");
    transport.download(pins.archive_url, &archive)?;
    let archive_hash = sha256_file_hex(&archive)
        .map_err(|error| format!("(fetch-modules): cannot read {}: {error}", archive.display()))?;
    check_hash("release archive", pins.archive_sha256, &archive_hash)?;

    let extracted = scratch.path().join("extracted");
    fs::create_dir(&extracted).map_err(|error| {
        format!("(fetch-modules): cannot create {}: {error}", extracted.display())
    })?;
    let members: Vec<&str> = pins.files.iter().map(|file| file.member).collect();
    transport.extract(&archive, &members, &extracted)?;

    for file in pins.files {
        let source = extracted.join(file.member);
        let hash = sha256_file_hex(&source).map_err(|error| {
            format!("(fetch-modules): {} missing from the archive: {error}", file.member)
        })?;
        check_hash(file.member, file.sha256, &hash)?;
    }

    fs::create_dir_all(directory).map_err(|error| {
        format!("(fetch-modules): cannot create {}: {error}", directory.display())
    })?;
    // What the pins don't list goes now that its replacement is verified,
    // so that a bad archive leaves the directory as it was.
    remove_files(&unpinned_files(pins, directory))?;
    if let Err(message) = place_files(pins, &extracted, directory) {
        // The copy that broke off is of no use, and the next run would
        // take it for a sign that something is wrong.
        let _ = remove_files(&unfinished_files(directory));
        return Err(message);
    }
    Ok(Outcome::Fetched(pins.files.iter().map(|file| file.target).collect()))
}

/// Copies the modules and licence texts of `source` into `destination`, which
/// is created, and returns the names it copied.
///
/// The installer harvests everything it is given, so what is copied is what
/// ships: any other file in `source` is a leftover of something tried by hand
/// and stays out. An unfinished copy is an interrupted fetch, which may have
/// left a module truncated or missing, so it stops the package.
pub fn copy_modules(source: &Path, destination: &Path) -> Result<Vec<String>, String> {
    let name_of =
        |path: &PathBuf| path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let unfinished = unfinished_files(source);
    if !unfinished.is_empty() {
        let names: Vec<String> = unfinished.iter().map(name_of).collect();
        return Err(format!(
            "(pawnio-modules): expected no unfinished downloads in {} | received: {}. Delete them and run cargo xtask fetch-modules --force",
            source.display(),
            names.join(", ")
        ));
    }
    fs::create_dir_all(destination).map_err(|error| {
        format!("(pawnio-modules): cannot create {}: {error}", destination.display())
    })?;
    let mut copied = Vec::new();
    for file in files_in(source, is_fetch_file) {
        let name = name_of(&file);
        fs::copy(&file, destination.join(&name)).map_err(|error| {
            format!("(pawnio-modules): cannot copy {}: {error}", file.display())
        })?;
        copied.push(name);
    }
    Ok(copied)
}

/// Builds pins for test data: hashes computed from the given contents.
#[cfg(test)]
pub fn pins_for_test(archive: &[u8], files: &[(&'static str, &'static str, &[u8])]) -> Pins {
    use crate::sha256::sha256_hex;
    let files: Vec<PinnedFile> = files
        .iter()
        .map(|(member, target, content)| PinnedFile {
            member,
            target,
            sha256: Box::leak(sha256_hex(content).into_boxed_str()),
        })
        .collect();
    Pins {
        archive_url: "https://example.invalid/release.zip",
        archive_sha256: Box::leak(sha256_hex(archive).into_boxed_str()),
        files: Box::leak(files.into_boxed_slice()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sha256::sha256_hex;
    use std::cell::Cell;

    /// Serves a fixed archive and fixed member contents, and counts calls.
    struct FakeTransport {
        archive: Vec<u8>,
        members: Vec<(&'static str, Vec<u8>)>,
        downloads: Cell<u32>,
    }

    impl Transport for FakeTransport {
        fn download(&self, _url: &str, destination: &Path) -> Result<(), String> {
            self.downloads.set(self.downloads.get() + 1);
            fs::write(destination, &self.archive).map_err(|e| e.to_string())
        }

        fn extract(&self, _archive: &Path, members: &[&str], into: &Path) -> Result<(), String> {
            for (name, content) in &self.members {
                if members.contains(name) {
                    fs::write(into.join(name), content).map_err(|e| e.to_string())?;
                }
            }
            Ok(())
        }
    }

    struct Fixture {
        pins: Pins,
        transport: FakeTransport,
        directory: PathBuf,
    }

    impl Fixture {
        fn new(tag: &str) -> Self {
            let directory =
                std::env::temp_dir().join(format!("xtask-modules-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&directory);
            let archive = b"pretend zip".to_vec();
            let pins = pins_for_test(
                &archive,
                &[("A.bin", "A.bin", b"module a"), ("COPYING", "LICENSE.txt", b"licence text")],
            );
            let transport = FakeTransport {
                archive,
                members: vec![
                    ("A.bin", b"module a".to_vec()),
                    ("COPYING", b"licence text".to_vec()),
                ],
                downloads: Cell::new(0),
            };
            Self { pins, transport, directory }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.directory);
        }
    }

    #[test]
    fn check_hash_names_expected_and_received() {
        let error = check_hash("IntelMSR.bin", "aa", "bb").unwrap_err();
        assert_eq!(error, "(IntelMSR.bin): expected sha256 aa | received: bb");
        assert_eq!(check_hash("x", "AB", "ab"), Ok(()), "(hex case): expected it to be irrelevant");
    }

    #[test]
    fn fetch_places_files_under_their_target_names() {
        let fx = Fixture::new("place");
        let outcome = fetch_modules(&fx.pins, &fx.directory, false, &fx.transport).unwrap();
        assert_eq!(outcome, Outcome::Fetched(vec!["A.bin", "LICENSE.txt"]));
        assert_eq!(fs::read(fx.directory.join("A.bin")).unwrap(), b"module a");
        assert_eq!(fs::read(fx.directory.join("LICENSE.txt")).unwrap(), b"licence text");
        assert!(!fx.directory.join("A.bin.part").exists(), "no temporary file is left");
    }

    #[test]
    fn second_run_downloads_nothing() {
        let fx = Fixture::new("idempotent");
        fetch_modules(&fx.pins, &fx.directory, false, &fx.transport).unwrap();
        let again = fetch_modules(&fx.pins, &fx.directory, false, &fx.transport).unwrap();
        assert_eq!(again, Outcome::UpToDate);
        assert_eq!(fx.transport.downloads.get(), 1);
    }

    #[test]
    fn force_downloads_again() {
        let fx = Fixture::new("force");
        fetch_modules(&fx.pins, &fx.directory, false, &fx.transport).unwrap();
        fetch_modules(&fx.pins, &fx.directory, true, &fx.transport).unwrap();
        assert_eq!(fx.transport.downloads.get(), 2);
    }

    #[test]
    fn a_modified_local_file_is_replaced() {
        let fx = Fixture::new("repair");
        fetch_modules(&fx.pins, &fx.directory, false, &fx.transport).unwrap();
        fs::write(fx.directory.join("A.bin"), b"tampered").unwrap();
        let outcome = fetch_modules(&fx.pins, &fx.directory, false, &fx.transport).unwrap();
        assert!(matches!(outcome, Outcome::Fetched(_)));
        assert_eq!(fs::read(fx.directory.join("A.bin")).unwrap(), b"module a");
    }

    #[test]
    fn a_wrong_archive_is_refused_before_anything_is_placed() {
        let mut fx = Fixture::new("bad-archive");
        fx.transport.archive = b"substituted archive".to_vec();
        let error = fetch_modules(&fx.pins, &fx.directory, false, &fx.transport).unwrap_err();
        assert!(error.starts_with("(release archive): expected sha256 "), "{error}");
        assert!(error.contains(&sha256_hex(b"substituted archive")), "{error}");
        assert!(!fx.directory.exists(), "nothing may be written for a bad archive");
    }

    #[test]
    fn a_wrong_member_is_refused_before_anything_is_placed() {
        let mut fx = Fixture::new("bad-member");
        fx.transport.members[0].1 = b"module a, patched".to_vec();
        let error = fetch_modules(&fx.pins, &fx.directory, false, &fx.transport).unwrap_err();
        assert!(error.starts_with("(A.bin): expected sha256 "), "{error}");
        assert!(!fx.directory.exists(), "nothing may be written for a bad member");
    }

    #[test]
    fn scratch_directories_made_at_the_same_moment_are_different_ones() {
        // Tests run as threads of one process and used to collide here.
        let made: Vec<Result<ScratchDir, String>> = std::thread::scope(|scope| {
            let makers: Vec<_> =
                (0..32).map(|_| scope.spawn(|| ScratchDir::create("fetch-modules"))).collect();
            makers.into_iter().map(|maker| maker.join().expect("the maker ran")).collect()
        });
        let mut paths: Vec<PathBuf> = made
            .iter()
            .map(|scratch| match scratch {
                Ok(scratch) => scratch.path().to_path_buf(),
                Err(problem) => {
                    panic!("(scratch directory): expected one each | received: {problem}")
                }
            })
            .collect();
        paths.sort();
        paths.dedup();
        assert_eq!(paths.len(), 32, "(scratch directories): expected 32 different paths");
        assert!(paths.iter().all(|path| path.is_dir()));
    }

    /// The names in `directory`, sorted.
    fn names_in(directory: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(directory)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    #[test]
    fn nothing_is_up_to_date_in_a_missing_directory() {
        let fx = Fixture::new("up-to-date-missing");
        assert!(!is_up_to_date(&fx.pins, &fx.directory));
    }

    #[test]
    fn pinned_files_alone_are_up_to_date() {
        let fx = Fixture::new("up-to-date-pinned");
        fetch_modules(&fx.pins, &fx.directory, false, &fx.transport).unwrap();
        assert!(is_up_to_date(&fx.pins, &fx.directory));
    }

    #[test]
    fn a_wrong_or_missing_pinned_file_is_not_up_to_date() {
        let fx = Fixture::new("up-to-date-wrong");
        fetch_modules(&fx.pins, &fx.directory, false, &fx.transport).unwrap();
        fs::write(fx.directory.join("A.bin"), b"tampered").unwrap();
        assert!(
            !is_up_to_date(&fx.pins, &fx.directory),
            "(A.bin): expected a changed file to count"
        );
        fs::remove_file(fx.directory.join("A.bin")).unwrap();
        assert!(
            !is_up_to_date(&fx.pins, &fx.directory),
            "(A.bin): expected a missing file to count"
        );
    }

    #[test]
    fn a_file_the_pins_do_not_list_is_not_up_to_date_and_is_removed_by_the_next_fetch() {
        // A module an older pin set listed would otherwise be packaged for good.
        for stray in ["Old.bin", "LICENSE-Old.txt", "A.bin.part", "Z.PART"] {
            let fx = Fixture::new(&format!("stray-{stray}"));
            fetch_modules(&fx.pins, &fx.directory, false, &fx.transport).unwrap();
            fs::write(fx.directory.join(stray), b"left over").unwrap();
            assert!(
                !is_up_to_date(&fx.pins, &fx.directory),
                "(up to date): expected {stray} to count as a leftover"
            );

            let outcome = fetch_modules(&fx.pins, &fx.directory, false, &fx.transport).unwrap();
            assert!(matches!(outcome, Outcome::Fetched(_)), "(fetch of {stray}): {outcome:?}");
            assert_eq!(names_in(&fx.directory), ["A.bin", "LICENSE.txt"], "(after {stray})");
            assert!(is_up_to_date(&fx.pins, &fx.directory), "(after {stray})");
        }
    }

    #[test]
    fn files_that_are_not_modules_are_left_alone() {
        // --dir may be any folder: only what a fetch writes counts.
        let fx = Fixture::new("not-modules");
        fetch_modules(&fx.pins, &fx.directory, false, &fx.transport).unwrap();
        fs::write(fx.directory.join("notes.txt"), b"mine").unwrap();
        fs::create_dir(fx.directory.join("folder.bin")).unwrap();
        assert!(is_up_to_date(&fx.pins, &fx.directory));
        fetch_modules(&fx.pins, &fx.directory, true, &fx.transport).unwrap();
        assert_eq!(names_in(&fx.directory), ["A.bin", "LICENSE.txt", "folder.bin", "notes.txt"]);
    }

    #[test]
    fn unfinished_copies_are_removed_before_a_fetch_that_fails() {
        let mut fx = Fixture::new("part-at-start");
        fs::create_dir_all(&fx.directory).unwrap();
        fs::write(fx.directory.join("A.bin.part"), b"half").unwrap();
        fs::write(fx.directory.join("Old.bin"), b"older module").unwrap();
        fx.transport.archive = b"substituted archive".to_vec();
        fetch_modules(&fx.pins, &fx.directory, false, &fx.transport).unwrap_err();
        // The unfinished copy is garbage. The older module stays: nothing
        // verified has replaced it.
        assert_eq!(names_in(&fx.directory), ["Old.bin"]);
    }

    #[test]
    fn a_failure_while_placing_leaves_no_unfinished_copy() {
        let fx = Fixture::new("part-on-error");
        // A folder where the second module goes: copying beside it works,
        // renaming onto it doesn't.
        fs::create_dir_all(fx.directory.join("LICENSE.txt")).unwrap();
        let error = fetch_modules(&fx.pins, &fx.directory, false, &fx.transport).unwrap_err();
        assert!(error.starts_with("(fetch-modules): cannot place LICENSE.txt: "), "{error}");
        assert_eq!(names_in(&fx.directory), ["A.bin", "LICENSE.txt"], "(after the failure)");
        assert!(fx.directory.join("LICENSE.txt").is_dir());
    }

    #[test]
    fn a_member_missing_from_the_archive_is_named() {
        let mut fx = Fixture::new("missing-member");
        fx.transport.members.remove(1);
        let error = fetch_modules(&fx.pins, &fx.directory, false, &fx.transport).unwrap_err();
        assert!(error.contains("COPYING missing from the archive"), "{error}");
    }

    /// The argument that follows `flag` in `arguments`.
    fn value_after<'a>(arguments: &'a [OsString], flag: &str) -> Option<&'a OsString> {
        let at = arguments.iter().position(|argument| argument == flag)?;
        arguments.get(at + 1)
    }

    #[test]
    fn curl_gives_up_on_a_host_that_does_not_answer_or_a_stalled_transfer() {
        let arguments = curl_arguments("https://example.invalid/a.zip", Path::new("a.zip"));
        assert_eq!(value_after(&arguments, "--connect-timeout"), Some(&OsString::from("30")));
        assert_eq!(value_after(&arguments, "--max-time"), Some(&OsString::from("300")));
    }

    #[test]
    fn curl_saves_to_the_destination_and_takes_https_only() {
        let arguments = curl_arguments("https://example.invalid/a.zip", Path::new("out dir/a.zip"));
        assert_eq!(value_after(&arguments, "--output"), Some(&OsString::from("out dir/a.zip")));
        assert_eq!(value_after(&arguments, "--proto"), Some(&OsString::from("=https")));
        assert_eq!(arguments.last(), Some(&OsString::from("https://example.invalid/a.zip")));
        assert!(arguments.contains(&OsString::from("--fail")), "{arguments:?}");
    }

    #[test]
    fn a_system_tool_resolves_under_system32() {
        let root = std::env::var_os("SystemRoot").expect("Windows sets SystemRoot");
        let tar = WindowsTools::system_tool("tar.exe").unwrap();
        assert_eq!(tar, Path::new(&root).join("System32").join("tar.exe"));
        assert!(tar.is_file(), "(tar.exe): expected a file | received: {}", tar.display());
    }

    #[test]
    fn an_unknown_system_tool_is_named_with_its_path() {
        let error = WindowsTools::system_tool("no-such-tool.exe").unwrap_err();
        assert!(
            error
                .starts_with("(fetch-modules): expected no-such-tool.exe in System32 | received: "),
            "{error}"
        );
        assert!(error.contains(r"System32\no-such-tool.exe does not exist"), "{error}");
    }

    #[test]
    fn an_unset_system_root_is_named() {
        let error = WindowsTools::tool_under(None, "tar.exe").unwrap_err();
        assert_eq!(
            error,
            "(fetch-modules): expected the SystemRoot environment variable | received: unset"
        );
    }

    #[test]
    fn a_failing_program_reports_its_stderr() {
        // tar.exe on a file that doesn't exist: fails and says why on stderr.
        let missing =
            std::env::temp_dir().join(format!("xtask-no-such-{}.tar", std::process::id()));
        let mut command = Command::new(WindowsTools::system_tool("tar.exe").unwrap());
        command.arg("-tf").arg(&missing);
        let error = WindowsTools::run(command, "listing").unwrap_err();
        assert!(
            error.starts_with("(fetch-modules): expected listing to succeed | received: "),
            "{error}"
        );
        assert!(error.contains("exit code: 1"), "(exit status) {error}");
        assert!(
            error.contains(&missing.display().to_string()),
            "(stderr): expected the missing file named | received: {error}"
        );
    }

    #[test]
    fn a_program_that_cannot_start_is_named() {
        let command = Command::new(std::env::temp_dir().join("xtask-no-such-program.exe"));
        let error = WindowsTools::run(command, "starting").unwrap_err();
        assert!(error.starts_with("(fetch-modules): starting could not start: "), "{error}");
    }

    #[test]
    fn a_succeeding_program_is_ok() {
        let mut command = Command::new(WindowsTools::system_tool("whoami.exe").unwrap());
        command.arg("/?");
        assert_eq!(WindowsTools::run(command, "whoami"), Ok(()));
    }

    #[test]
    fn pinned_release_lists_the_modules_syspilot_uses() {
        let targets: Vec<_> = PINNED_RELEASE.files.iter().map(|f| f.target).collect();
        assert_eq!(
            targets,
            [
                "IntelMSR.bin",
                "AMDFamily17.bin",
                "LpcIO.bin",
                "SmbusI801.bin",
                "IntelPCHThermal.bin",
                "LICENSE-LGPL-2.1.txt"
            ]
        );
        for file in PINNED_RELEASE.files {
            assert_eq!(file.sha256.len(), 64, "{}: expected a 64-digit hash", file.target);
            assert!(file.sha256.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        }
    }

    #[test]
    fn only_modules_and_licence_texts_are_packaged() {
        let scratch = ScratchDir::create("modules-test").unwrap();
        let source = scratch.path().join("source");
        fs::create_dir_all(source.join("nested")).unwrap();
        for name in [
            "AMDFamily17.bin",
            "LpcIO.bin",
            "LICENSE-LGPL-2.1.txt",
            "old-module.bin.bak",
            "notes.txt",
            r"nested\Deep.bin",
        ] {
            fs::write(source.join(name), name).unwrap();
        }
        let copy = scratch.path().join("copy");
        let expected = ["AMDFamily17.bin", "LICENSE-LGPL-2.1.txt", "LpcIO.bin"];
        assert_eq!(copy_modules(&source, &copy).unwrap(), expected);
        assert_eq!(crate::leftovers::leftover_names(&copy), expected);
        assert_eq!(fs::read(copy.join("LpcIO.bin")).unwrap(), b"LpcIO.bin");

        fs::write(source.join("IntelMSR.bin.part"), "half a module").unwrap();
        let refused = scratch.path().join("refused");
        assert_eq!(
            copy_modules(&source, &refused).unwrap_err(),
            format!(
                "(pawnio-modules): expected no unfinished downloads in {} | received: IntelMSR.bin.part. Delete them and run cargo xtask fetch-modules --force",
                source.display()
            )
        );
        assert!(!refused.exists());
    }
}
