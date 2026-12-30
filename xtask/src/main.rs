//! Developer tasks for the SysPilot workspace, run as `cargo xtask <task>`.

mod authenticode;
mod bounded;
mod checksum;
mod diagnostics;
mod drive;
mod elevation;
mod flags;
mod gdiplus;
mod icon;
mod leftovers;
mod modules;
mod msi;
mod overhead;
mod package;
mod package_test;
mod processes;
mod registry;
mod release;
mod scratch;
mod services;
mod sha256;
mod shots;
mod utf16;
mod window;
mod wix;
mod workflows;

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use flags::{Flags, Kind};

/// One task.
struct Task {
    name: &'static str,
    /// Its flags, as the usage shows them.
    usage: &'static str,
    help: &'static str,
    flags: &'static [(&'static str, Kind)],
    run: fn(&Flags) -> Result<(), String>,
}

const TASKS: &[Task] = &[
    Task {
        name: "fetch-modules",
        usage: "[--dir <path>] [--force]",
        help: "\
Download the pinned PawnIO.Modules release, verify its SHA-256 and that
of every module used, and place them in <repo>/pawnio-modules/
(or <path>). Does nothing when the files are already correct, unless
--force is given. Other *.bin, LICENSE-*.txt and *.part files in the
directory are removed; anything else there is left alone.",
        flags: &[("--dir", Kind::Value), ("--force", Kind::Switch)],
        run: fetch_modules,
    },
    Task {
        name: "package",
        usage: "[--skip-build] [--instance <name>] [--package-version <X.Y.Z>]
          [--signing-thumbprint <hex>] [--timestamp-server <url>]",
        help: "\
Build SysPilot and its installer into dist/. --skip-build uses the
existing release build. An instance named SysPilot-Test... installs next
to an installed SysPilot, and only it can declare another version.
With a thumbprint, SysPilot's files are signed with that Authenticode
certificate; an empty timestamp server means no timestamp.",
        flags: &[
            ("--skip-build", Kind::Switch),
            ("--instance", Kind::Value),
            ("--package-version", Kind::Value),
            ("--signing-thumbprint", Kind::Value),
            ("--timestamp-server", Kind::Value),
        ],
        run: package,
    },
    Task {
        name: "test-package",
        usage: "[--seconds <limit>] [--unbounded]",
        help: "\
Install, update and remove a SysPilot-Test.msi instance on this machine
and fail on anything left behind. Needs an elevated terminal, a release
build and the fetched modules. Stopped after 600 seconds, or never with
--unbounded. Its logs are in target/package-test.",
        flags: &[("--seconds", Kind::Value), ("--unbounded", Kind::Switch)],
        run: test_package,
    },
    Task {
        name: "check-size",
        usage: "",
        help: "Check the release build of the service against its size budget.",
        flags: &[],
        run: |_| package::check_size(&repository_root()),
    },
    Task {
        name: "check-workflows",
        usage: "[--path <file>]",
        help: "\
Check the permissions and action pins of .github/workflows, and that the
PR title check accepts the types cliff.toml groups. With --path, check
the permissions and pins of that one file.",
        flags: &[("--path", Kind::Value)],
        run: |flags| workflows::check(&repository_root(), flags.value("--path").map(Path::new)),
    },
    Task {
        name: "check-tag",
        usage: "--tag <vX.Y.Z>",
        help: "Check that a release tag is the workspace's version.",
        flags: &[("--tag", Kind::Value)],
        run: |flags| release::check_tag(flags.required("--tag")?),
    },
    Task {
        name: "check-changelog",
        usage: "--tag <vX.Y.Z>",
        help: "Check that CHANGELOG.md is what git-cliff writes at a release tag.",
        flags: &[("--tag", Kind::Value)],
        run: |flags| release::check_changelog(&repository_root(), flags.required("--tag")?),
    },
    Task {
        name: "stage-release",
        usage: "--tag <vX.Y.Z> --notes <file> --out <folder>",
        help: "Copy a release's package, checksum and notes into a new folder.",
        flags: &[("--tag", Kind::Value), ("--notes", Kind::Value), ("--out", Kind::Value)],
        run: |flags| {
            release::stage_release(
                &repository_root(),
                flags.required("--tag")?,
                Path::new(flags.required("--notes")?),
                Path::new(flags.required("--out")?),
            )
        },
    },
    Task {
        name: "sign-release",
        usage: "(--package <file> | --tag <vX.Y.Z> [--publish]) [--signer <name>]",
        help: "\
Sign an installer with the release key in the SSH agent, so that
installed copies accept it as an update. With --tag, the package is
downloaded from that release (a draft counts), checked and signed, and
the signature is uploaded; --publish then takes it out of draft.",
        flags: &[
            ("--package", Kind::Value),
            ("--tag", Kind::Value),
            ("--publish", Kind::Switch),
            ("--signer", Kind::Value),
        ],
        run: sign_release,
    },
    Task {
        name: "capture-pages",
        usage: "[--pages <a,b>] [--levels <a,b>] [--themes <a,b>]
          [--scenario <name>] [--language <tag>] [--profile <debug|release>]
          [--settle-seconds <n>]",
        help: "\
Save a picture of every page of the app in demo mode to target/ui-shots,
or of those given, for the review in docs/ui-review.md. Needs a desktop
and a built app. Values are lower case.",
        flags: &[
            ("--pages", Kind::Value),
            ("--levels", Kind::Value),
            ("--themes", Kind::Value),
            ("--scenario", Kind::Value),
            ("--language", Kind::Value),
            ("--profile", Kind::Value),
            ("--settle-seconds", Kind::Value),
        ],
        run: capture_pages,
    },
    Task {
        name: "capture-window",
        usage: "--process-id <id> --path <file> [--timeout-seconds <n>]",
        help: "Save a picture of the SysPilot window of a process.",
        flags: &[
            ("--process-id", Kind::Value),
            ("--path", Kind::Value),
            ("--timeout-seconds", Kind::Value),
        ],
        run: |flags| {
            shots::capture_window(
                process_id(flags)?,
                Path::new(flags.required("--path")?),
                window_limit(flags)?,
            )
        },
    },
    Task {
        name: "drive-app",
        usage: "--process-id <id> (--name <name> [--action <action>] | --list | --unnamed)
          [--timeout-seconds <n>]",
        help: "\
Toggle, invoke (the default), select or expand a control of a SysPilot
window by its accessible name. --list prints the named controls;
--unnamed prints those the keyboard can reach that have no name.",
        flags: &[
            ("--process-id", Kind::Value),
            ("--name", Kind::Value),
            ("--action", Kind::Value),
            ("--list", Kind::Switch),
            ("--unnamed", Kind::Switch),
            ("--timeout-seconds", Kind::Value),
        ],
        run: drive_app,
    },
    Task {
        name: "make-icon",
        usage: "[--path <file>]",
        help: "Draw the app's icon into crates/ui/assets/syspilot.ico, or <file>.",
        flags: &[("--path", Kind::Value)],
        run: |flags| {
            let committed = repository_root().join(r"crates\ui\assets\syspilot.ico");
            icon::make_icon(&flags.value("--path").map_or(committed, PathBuf::from))
        },
    },
    Task {
        name: "measure-overhead",
        usage: "[--instance <name>] [--seconds <n>]",
        help: "\
Measure what a running, idle service costs, for the budget in
docs/architecture/overhead.md. Needs an elevated terminal.",
        flags: &[("--instance", Kind::Value), ("--seconds", Kind::Value)],
        run: |flags| {
            overhead::measure(
                flags.value("--instance").unwrap_or(package::PRODUCT),
                flags.number("--seconds")?.unwrap_or(60),
            )
        },
    },
    Task {
        name: "dump-process",
        usage: "--process-id <id> --path <file>",
        help: "Write a minidump of a process: its threads, their stacks and its modules.",
        flags: &[("--process-id", Kind::Value), ("--path", Kind::Value)],
        run: |flags| {
            diagnostics::write_dump(process_id(flags)?, Path::new(flags.required("--path")?))
        },
    },
];

fn process_id(flags: &Flags) -> Result<u32, String> {
    flags.required("--process-id")?;
    Ok(flags.number("--process-id")?.unwrap_or_default())
}

fn window_limit(flags: &Flags) -> Result<Duration, String> {
    Ok(flags.number("--timeout-seconds")?.map_or(shots::WINDOW_LIMIT, Duration::from_secs))
}

fn fetch_modules(flags: &Flags) -> Result<(), String> {
    let directory = flags
        .value("--dir")
        .map_or_else(|| repository_root().join("pawnio-modules"), PathBuf::from);
    let outcome = modules::fetch_modules(
        &modules::PINNED_RELEASE,
        &directory,
        flags.has("--force"),
        &modules::WindowsTools,
    )?;
    match outcome {
        modules::Outcome::UpToDate => {
            println!("pawnio-modules: already up to date in {}", directory.display());
        }
        modules::Outcome::Fetched(targets) => {
            println!("pawnio-modules: verified and placed in {}", directory.display());
            for target in targets {
                println!("  {target}");
            }
        }
    }
    Ok(())
}

fn package_options(flags: &Flags) -> package::Options {
    let given = |name: &str| flags.value(name).filter(|value| !value.is_empty()).map(str::to_owned);
    package::Options {
        skip_build: flags.has("--skip-build"),
        instance: given("--instance").unwrap_or_else(|| package::PRODUCT.to_owned()),
        package_version: given("--package-version"),
        signing_thumbprint: given("--signing-thumbprint"),
        timestamp_server: if flags.has("--timestamp-server") {
            given("--timestamp-server")
        } else {
            Some("http://timestamp.digicert.com".to_owned())
        },
    }
}

fn package(flags: &Flags) -> Result<(), String> {
    package::build(&repository_root(), &package_options(flags)).map(|_| ())
}

fn test_package(flags: &Flags) -> Result<(), String> {
    if flags.has("--unbounded") {
        package_test::run_unbounded(&repository_root())
    } else {
        package_test::run(flags.number("--seconds")?.unwrap_or(package_test::TEST_SECONDS))
    }
}

fn release_subject(flags: &Flags) -> Result<release::Subject, String> {
    let publish = flags.has("--publish");
    match (flags.value("--package"), flags.value("--tag")) {
        (Some(package), None) if !publish => Ok(release::Subject::Package(package.into())),
        (None, Some(tag)) => Ok(release::Subject::Release { tag: tag.to_owned(), publish }),
        _ => Err(
            "(sign-release): expected --package <file>, or --tag <vX.Y.Z> with or without --publish | received: another combination"
                .to_owned(),
        ),
    }
}

fn sign_release(flags: &Flags) -> Result<(), String> {
    let repository = repository_root();
    release::sign_release(
        &repository,
        &release_subject(flags)?,
        flags.value("--signer").unwrap_or("syspilot"),
        &release::InstalledTools { repository: &repository },
    )
}

fn capture_pages(flags: &Flags) -> Result<(), String> {
    let options = shots::Options {
        pages: flags.list("--pages", &shots::PAGES),
        levels: flags.list("--levels", &["simple", "advanced"]),
        themes: flags.list("--themes", &["dark", "light"]),
        scenario: flags.value("--scenario").unwrap_or("healthy").to_owned(),
        language: flags.value("--language").map(str::to_owned),
        profile: flags.value("--profile").unwrap_or("debug").to_owned(),
        settle: Duration::from_secs(flags.number("--settle-seconds")?.unwrap_or(5)),
    };
    shots::capture_pages(&repository_root(), &options)
}

fn drive_app(flags: &Flags) -> Result<(), String> {
    let request = drive::Request::from_flags(
        flags.has("--list"),
        flags.has("--unnamed"),
        flags.value("--name"),
        flags.value("--action"),
    )?;
    drive::drive_app(process_id(flags)?, window_limit(flags)?, &request)
}

/// The workspace root: the parent of this crate's directory.
fn repository_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().map(Path::to_path_buf).unwrap_or_default()
}

/// What `cargo xtask help` prints.
fn usage() -> String {
    let mut text = "usage: cargo xtask <task>\n\ntasks:".to_owned();
    for task in TASKS {
        text += format!("\n  {} {}", task.name, task.usage).trim_end();
        for line in task.help.lines() {
            text += &format!("\n      {line}");
        }
    }
    text
}

/// A command line that was understood.
enum Invocation {
    Help,
    Run(&'static Task, Flags),
}

fn parse_args(args: impl IntoIterator<Item = String>) -> Result<Invocation, String> {
    let mut args = args.into_iter();
    let name = args.next().unwrap_or_else(|| "help".to_owned());
    if ["help", "--help", "-h"].contains(&name.as_str()) {
        return Ok(Invocation::Help);
    }
    let task = TASKS.iter().find(|task| task.name == name).ok_or_else(|| {
        format!("(xtask): expected a task name | received: {name:?}\n\n{}", usage())
    })?;
    Ok(Invocation::Run(task, Flags::parse(task.name, task.flags, args)?))
}

fn main() -> ExitCode {
    let (task, flags) = match parse_args(std::env::args().skip(1)) {
        Ok(Invocation::Help) => {
            println!("{}", usage());
            return ExitCode::SUCCESS;
        }
        Ok(Invocation::Run(task, flags)) => (task, flags),
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(2);
        }
    };
    match (task.run)(&flags) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<(&'static str, Flags), String> {
        match parse_args(args.iter().map(|arg| (*arg).to_owned()))? {
            Invocation::Help => Err("help".to_owned()),
            Invocation::Run(task, flags) => Ok((task.name, flags)),
        }
    }

    fn flags(args: &[&str]) -> Flags {
        parse(args).unwrap().1
    }

    #[test]
    fn no_arguments_print_help() {
        for args in [&[][..], &["help"], &["--help"], &["-h"]] {
            assert_eq!(parse(args).unwrap_err(), "help");
        }
    }

    #[test]
    fn unknown_tasks_and_flags_are_named() {
        assert_eq!(
            parse(&["build"]).unwrap_err(),
            format!("(xtask): expected a task name | received: \"build\"\n\n{}", usage())
        );
        assert_eq!(
            parse(&["fetch-modules", "--fast"]).unwrap_err(),
            "(fetch-modules): expected one of --dir, --force | received: \"--fast\""
        );
    }

    #[test]
    fn the_usage_shows_every_task_and_flag() {
        for task in TASKS {
            assert!(!task.help.is_empty(), "{}", task.name);
            for (flag, kind) in task.flags {
                let shown = match kind {
                    Kind::Value => format!("{flag} <"),
                    Kind::Switch => (*flag).to_owned(),
                };
                assert!(task.usage.contains(&shown), "{} doesn't show {shown}", task.name);
            }
        }
        let widest = usage().lines().map(str::len).max();
        assert!(widest <= Some(86), "{widest:?} columns");
    }

    #[test]
    fn a_package_is_the_products_with_a_timestamp_unless_told_otherwise() {
        let plain = package_options(&flags(&["package"]));
        assert_eq!(plain.instance, "SysPilot");
        assert!(!plain.skip_build);
        assert_eq!(plain.package_version, None);
        assert_eq!(plain.signing_thumbprint, None);
        assert_eq!(plain.timestamp_server.as_deref(), Some("http://timestamp.digicert.com"));
        let test = package_options(&flags(&[
            "package",
            "--skip-build",
            "--instance",
            "SysPilot-Test.x",
            "--timestamp-server",
            "",
        ]));
        assert!(test.skip_build);
        assert_eq!(test.instance, "SysPilot-Test.x");
        assert_eq!(test.timestamp_server, None);
    }

    #[test]
    fn a_release_is_signed_by_package_or_by_tag() {
        let subject = |args: &[&str]| release_subject(&flags(&[&["sign-release"], args].concat()));
        assert_eq!(
            subject(&["--package", "a.msi"]),
            Ok(release::Subject::Package(PathBuf::from("a.msi")))
        );
        assert_eq!(
            subject(&["--tag", "v1.2.3", "--publish"]),
            Ok(release::Subject::Release { tag: "v1.2.3".to_owned(), publish: true })
        );
        for wrong in [
            &[][..],
            &["--package", "a.msi", "--tag", "v1.2.3"],
            &["--package", "a.msi", "--publish"],
        ] {
            assert!(subject(wrong).unwrap_err().starts_with("(sign-release): expected "));
        }
    }

    #[test]
    fn a_process_and_a_wait_are_numbers() {
        let given = flags(&["drive-app", "--process-id", "12", "--timeout-seconds", "3"]);
        assert_eq!(process_id(&given), Ok(12));
        assert_eq!(window_limit(&given), Ok(Duration::from_secs(3)));
        let none = flags(&["drive-app"]);
        assert_eq!(
            process_id(&none).unwrap_err(),
            "(drive-app): expected --process-id with a value | received: none"
        );
        assert_eq!(window_limit(&none), Ok(shots::WINDOW_LIMIT));
    }

    #[test]
    fn repository_root_holds_the_workspace_manifest() {
        assert!(repository_root().join("Cargo.toml").is_file());
    }
}
