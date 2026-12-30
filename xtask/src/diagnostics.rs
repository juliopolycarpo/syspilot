//! Says what an app that shows no window was doing.
//!
//! The package test starts the installed app and waits for its window. When
//! none comes, a bare "no window" tells nothing about whether the app hung,
//! was busy, never loaded its UI toolkit or was waiting on the service
//! (#251). [`describe`] collects what separates those cases, once, at the
//! moment of the failure. It is best effort and bounded, and never fails:
//! each part says `unavailable (reason)` when it can't answer.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::Duration;

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Diagnostics::Debug::{
    MINIDUMP_TYPE, MiniDumpWithProcessThreadData, MiniDumpWithThreadInfo,
    MiniDumpWithUnloadedModules, MiniDumpWriteDump,
};
use windows::Win32::System::Threading::{PROCESS_QUERY_INFORMATION, PROCESS_VM_READ};

use crate::bounded::{Bounded, NO_WINDOW, system32};
use crate::processes::{self, ProcessInfo, ThreadInfo};
use crate::utf16::decode_utf16_le;
use crate::{services, window};

/// The CI artifact a dump is uploaded in has to stay small enough to
/// download. A minidump with stacks is about 0.6 MB; one larger than this is
/// not what was asked for, and is deleted.
const DUMP_LIMIT_BYTES: u64 = 100 * 1024 * 1024;

/// How long the dump may take: a target that hung can hold its dumper too.
const DUMP_LIMIT: Duration = Duration::from_secs(60);

/// How long the event log may take to answer.
const EVENTS_LIMIT: Duration = Duration::from_secs(15);

/// A process that used less processor time than this over one second, in
/// 100 ns units, isn't doing anything.
const IDLE_TIME: i64 = 500_000;

/// How much of a message goes into the report.
const TEXT_LIMIT: usize = 200;

/// `text` on one line and not too long: event messages run over many lines.
fn one_line(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(TEXT_LIMIT) {
        Some((end, _)) => format!("{}...", &line[..end]),
        None => line,
    }
}

fn megabytes(bytes: u64) -> String {
    format!("{:.2}", bytes as f64 / (1024.0 * 1024.0))
}

/// What the threads are doing, as `state xN` with the most common first. A
/// thread that waits says what for (`Wait/WrLpcReply`), which is what tells a
/// hang on a reply from one on a lock or on nothing at all.
fn thread_states(threads: &[ThreadInfo]) -> String {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for thread in threads {
        *counts.entry(thread.state_name()).or_default() += 1;
    }
    let mut counts: Vec<(String, usize)> = counts.into_iter().collect();
    // Stable, so states with the same count stay in the order of their names.
    counts.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
    if counts.is_empty() {
        return "none".to_owned();
    }
    let shown: Vec<String> =
        counts.iter().map(|(state, count)| format!("{state} x{count}")).collect();
    shown.join(", ")
}

/// What the names of the Windows App Runtime's modules start with. Besides
/// its own it loads `Microsoft.Internal.*` ones (WarpPal, FrameworkUdk, ...),
/// which a start that stops early would show first.
const RUNTIME_PREFIXES: [&str; 4] =
    ["Microsoft.WindowsAppRuntime", "Microsoft.UI.", "Microsoft.Windows.", "Microsoft.Internal."];

fn is_runtime_module(name: &str) -> bool {
    RUNTIME_PREFIXES.iter().any(|prefix| {
        name.get(..prefix.len()).is_some_and(|start| start.eq_ignore_ascii_case(prefix))
    })
}

/// The last `count` of `names`. Modules come in the order they were loaded,
/// so these say how far a start got.
fn last_loaded(names: &[String], count: usize) -> String {
    names[names.len().saturating_sub(count)..].join(", ")
}

/// The module count and the last few loaded of a start that went well, to
/// compare a failing one with. A passing run isn't worth failing for a line
/// of context, so it never does.
pub fn module_summary(process_id: u32) -> String {
    match processes::module_names(process_id) {
        Ok(names) => format!("{} modules, last loaded: {}", names.len(), last_loaded(&names, 3)),
        Err(error) => format!("modules unavailable ({})", one_line(&error)),
    }
}

/// The value of `<start>...<end>` in `xml`, with its entities read.
fn between(xml: &str, start: &str, end: &str) -> Option<String> {
    let (_, rest) = xml.split_once(start)?;
    let (value, _) = rest.split_once(end)?;
    let read = [("&lt;", "<"), ("&gt;", ">"), ("&quot;", "\""), ("&apos;", "'"), ("&amp;", "&")];
    Some(read.iter().fold(value.to_owned(), |text, (entity, unit)| text.replace(entity, unit)))
}

/// `time message` for each event in what `wevtutil` printed.
fn parse_events(xml: &str) -> Vec<String> {
    xml.split("<Event ")
        .skip(1)
        .map(|event| {
            let time = between(event, "SystemTime='", "'").unwrap_or_default();
            // `2026-12-24T07:49:22.0921234Z`: the seconds are enough.
            let time = time.split_once('T').map_or("", |(_, time)| time);
            let time = time.get(..8).unwrap_or(time);
            let message = between(event, "<Message>", "</Message>")
                .or_else(|| between(event, "<Data>", "</Data>"))
                .unwrap_or_else(|| "no message".to_owned());
            one_line(&format!("{time}Z {message}"))
        })
        .collect()
}

/// The last five Application event log entries `source` wrote.
fn recent_events(source: &str) -> Result<Vec<String>, String> {
    let query = format!("/q:*[System[Provider[@Name='{source}']]]");
    let mut command = Command::new(system32("wevtutil.exe")?);
    command
        .args(["qe", "Application", &query, "/c:5", "/rd:true", "/f:RenderedXml", "/uni:true"])
        .stdin(Stdio::null())
        .creation_flags(NO_WINDOW);
    let captured = Bounded { what: "event log", limit: EVENTS_LIMIT }.output(&mut command)?;
    if captured.code != 0 {
        return Err(format!("wevtutil exited with {}", captured.code));
    }
    Ok(parse_events(&decode_utf16_le(&captured.stdout)))
}

/// Writes a minidump of the process `process_id` to `path`: its threads and
/// their stacks, its loaded and unloaded modules and the state of each
/// thread, without the rest of its memory. A failure names the call and the
/// error, and leaves no file.
///
/// `MiniDumpWriteDump` suspends the target and reads it, so a target that
/// hung can hold the caller too, and nothing can end the call from inside:
/// [`describe`] runs this as a process of its own (`cargo xtask
/// dump-process`), which can be stopped.
pub fn write_dump(process_id: u32, path: &Path) -> Result<(), String> {
    let failed = |call: &str, error: windows::core::Error| {
        format!(
            "{call} failed with error 0x{:08x}: {}",
            error.code().0,
            error.message().trim_end_matches(['.', ' ', '\r', '\n'])
        )
    };
    // The access documented for a dump without handle data.
    let process = processes::open(process_id, PROCESS_QUERY_INFORMATION | PROCESS_VM_READ)
        .map_err(|error| failed("OpenProcess", error))?;
    let file = File::create(path)
        .map_err(|error| format!("creating {} failed: {error}", path.display()))?;
    let kind = MINIDUMP_TYPE(
        MiniDumpWithUnloadedModules.0 | MiniDumpWithProcessThreadData.0 | MiniDumpWithThreadInfo.0,
    );
    // SAFETY: both handles are open for the call, and nothing optional is
    // passed.
    let written = unsafe {
        MiniDumpWriteDump(
            *process,
            process_id,
            HANDLE(file.as_raw_handle()),
            kind,
            None,
            None,
            None,
        )
    };
    written.map_err(|error| {
        drop(file);
        // A dump that stopped half way isn't one.
        let _ = fs::remove_file(path);
        failed("MiniDumpWriteDump", error)
    })
}

/// How [`describe`] takes a dump.
struct Dumper<'a> {
    /// The command that writes the dump of a process to a file.
    command: &'a dyn Fn(u32, &Path) -> Command,
    limit: Duration,
    limit_bytes: u64,
}

/// This program's own `dump-process` task.
fn dump_command(process_id: u32, path: &Path) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap_or_else(|_| "xtask.exe".into()));
    command.args(["dump-process", "--process-id", &process_id.to_string(), "--path"]).arg(path);
    command.stdin(Stdio::null()).creation_flags(NO_WINDOW);
    command
}

impl Dumper<'_> {
    /// Dumps `child` into `folder` and says what came of it in one line,
    /// whichever way it went.
    fn dump(&self, child: &mut Child, folder: &Path) -> String {
        let file = folder.join(format!("syspilot-no-window-{}.dmp", child.id()));
        match self.try_dump(child, folder, &file) {
            Ok(size) => format!("written {} ({} MB)", file.display(), megabytes(size)),
            Err(reason) => {
                let _ = fs::remove_file(&file);
                format!("not written: {reason}")
            }
        }
    }

    fn try_dump(&self, child: &mut Child, folder: &Path, file: &Path) -> Result<u64, String> {
        fs::create_dir_all(folder).map_err(|error| error.to_string())?;
        let mut command = (self.command)(child.id(), file);
        let captured = Bounded { what: "minidump", limit: self.limit }.output(&mut command)?;
        if captured.code != 0 {
            let said = one_line(&String::from_utf8_lossy(&captured.stderr));
            let mut reason = if said.is_empty() {
                format!("the dumper exited with {} and said nothing", captured.code)
            } else {
                said
            };
            // The usual cause of a dump that can't be read: the app went away
            // while the rest of the report was being collected.
            if let Ok(Some(status)) = child.try_wait() {
                reason += &format!(
                    "; the process ended (exit code {}) before it was dumped",
                    status.code().unwrap_or(-1)
                );
            }
            return Err(reason);
        }
        let size = fs::metadata(file)
            .map_err(|_| "the dumper exited with 0 and left no file".to_owned())?
            .len();
        if size > self.limit_bytes {
            return Err(format!(
                "the dump came out at {} MB, more than the {} MB allowed, so it was deleted",
                megabytes(size),
                megabytes(self.limit_bytes)
            ));
        }
        Ok(size)
    }
}

/// The process at two moments a second apart.
fn look_twice(process_id: u32) -> Result<(ProcessInfo, ProcessInfo), String> {
    let look = || processes::find(process_id)?.ok_or_else(|| "it is gone".to_owned());
    let before = look()?;
    thread::sleep(Duration::from_secs(1));
    Ok((before, look()?))
}

/// What `child`, an app that has shown no window, is doing, as lines of
/// `name: value`. `instance` names the service and the event log source to
/// look at; a minidump goes to `dump_folder`.
pub fn describe(child: &mut Child, instance: &str, dump_folder: &Path) -> Vec<String> {
    let dumper =
        Dumper { command: &dump_command, limit: DUMP_LIMIT, limit_bytes: DUMP_LIMIT_BYTES };
    describe_with(child, instance, dump_folder, &dumper)
}

fn describe_with(
    child: &mut Child,
    instance: &str,
    dump_folder: &Path,
    dumper: &Dumper,
) -> Vec<String> {
    let id = child.id();
    let mut lines = Vec::new();
    let mut record = |name: &str, value: Result<String, String>| {
        let value = value.unwrap_or_else(|error| format!("unavailable ({})", one_line(&error)));
        lines.push(format!("{name}: {value}"));
    };
    let ended = child.try_wait().ok().flatten();
    const NOT_READ: &str = "not read, the process ended";

    record(
        "process",
        Ok(match ended {
            Some(status) => format!("ended with exit code {}", status.code().unwrap_or(-1)),
            None => "running".to_owned(),
        }),
    );
    if ended.is_some() {
        record("processor time", Ok(NOT_READ.to_owned()));
        record("threads", Ok(NOT_READ.to_owned()));
        record("modules", Ok(NOT_READ.to_owned()));
    } else {
        // Two looks a second apart: a process that used no processor time is
        // waiting on something, one that did is busy, and either is a
        // different place to look. What the threads wait for is in the report
        // and not only in the dump, which can fail or never end.
        let looks = look_twice(id);
        record(
            "processor time",
            looks.clone().map(|(before, after)| {
                let seconds = |time: i64| time as f64 / 1e7;
                let used = after.processor_time - before.processor_time;
                format!(
                    "{:.2} s, then {:.2} s after 1 s ({})",
                    seconds(before.processor_time),
                    seconds(after.processor_time),
                    if used > IDLE_TIME { "busy" } else { "idle" }
                )
            }),
        );
        record(
            "threads",
            looks.map(|(before, after)| {
                format!(
                    "{} then {}; {}",
                    before.threads.len(),
                    after.threads.len(),
                    thread_states(&after.threads)
                )
            }),
        );
        record(
            "modules",
            processes::module_names(id).map(|names| {
                let xaml =
                    names.iter().any(|name| name.eq_ignore_ascii_case("Microsoft.UI.Xaml.dll"));
                let runtime = names.iter().filter(|name| is_runtime_module(name)).count();
                format!(
                    "Microsoft.UI.Xaml.dll loaded: {xaml}; Windows App Runtime modules ({}*): {runtime} of {}; last loaded: {}",
                    RUNTIME_PREFIXES.join("*, "),
                    names.len(),
                    last_loaded(&names, 5)
                )
            }),
        );
    }
    let windows = window::describe_windows(id);
    record("windows", Ok(if windows.is_empty() { "none".to_owned() } else { windows.join(" | ") }));
    record(
        "service",
        services::query(instance).map(|service| match service {
            Some(service) => format!("{instance} is {}", service.state),
            None => format!("{instance} is not installed"),
        }),
    );
    record(
        "events",
        recent_events(instance).map(|events| {
            if events.is_empty() { format!("none from {instance}") } else { events.join(" / ") }
        }),
    );
    record(
        "dump",
        Ok(if ended.is_some() {
            "not written: the process ended".to_owned()
        } else {
            dumper.dump(child, dump_folder)
        }),
    );
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bounded::fixture::{self, Stopped};
    use crate::scratch::ScratchDir;
    use std::os::windows::ffi::OsStrExt;
    use std::path::PathBuf;
    use std::time::Instant;
    use windows::Win32::System::LibraryLoader::LoadLibraryW;
    use windows::core::HSTRING;

    const INSTANCE: &str = "SysPilot-Test.diagnostics";
    const NAMES: [&str; 8] =
        ["process", "processor time", "threads", "modules", "windows", "service", "events", "dump"];
    /// Named the way the Windows App Runtime names its own.
    const PROBE: &str = "Microsoft.Internal.DiagnosticsProbe.dll";

    /// The task `dump-process`, as a program of the tests.
    #[test]
    #[ignore = "a program another test starts"]
    fn fixture_dumper() {
        if !fixture::is_running() {
            return;
        }
        let id = std::env::var("DUMP_PROCESS").unwrap().parse().unwrap();
        let path = PathBuf::from(std::env::var_os("DUMP_PATH").unwrap());
        if let Err(reason) = write_dump(id, &path) {
            eprintln!("{reason}");
            std::process::exit(1);
        }
    }

    fn dumper_fixture(process_id: u32, path: &Path) -> Command {
        let mut command = fixture::command("diagnostics::tests::fixture_dumper");
        command.env("DUMP_PROCESS", process_id.to_string()).env("DUMP_PATH", path);
        command
    }

    const DUMPER: Dumper =
        Dumper { command: &dumper_fixture, limit: DUMP_LIMIT, limit_bytes: DUMP_LIMIT_BYTES };

    /// Loads a library named like one of the runtime's and hangs.
    #[test]
    #[ignore = "a program another test starts"]
    fn fixture_that_hangs() {
        if !fixture::is_running() {
            return;
        }
        let probe = HSTRING::from(PathBuf::from(std::env::var_os("PROBE").unwrap()).as_path());
        // SAFETY: a copy of a library of Windows with nothing special in its
        // start-up.
        unsafe { LoadLibraryW(&probe) }.unwrap();
        thread::sleep(Duration::from_secs(100));
    }

    /// A hung process whose probe library is among its modules, so what is
    /// read of it next is no race with the load.
    fn hanging(scratch: &ScratchDir) -> Stopped {
        let probe = scratch.path().join(PROBE);
        fs::copy(system32("version.dll").unwrap(), &probe).unwrap();
        let mut command = fixture::command("diagnostics::tests::fixture_that_hangs");
        let mut child = Stopped(command.env("PROBE", &probe).spawn().unwrap());
        let started = Instant::now();
        loop {
            // A process that is still starting can refuse to list them.
            let names = processes::module_names(child.0.id()).unwrap_or_default();
            if names.iter().any(|name| name == PROBE) {
                return child;
            }
            assert_eq!(child.0.try_wait().unwrap(), None, "the fixture ended");
            assert!(started.elapsed() < Duration::from_secs(60), "the probe was not loaded");
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn field<'a>(lines: &'a [String], name: &str) -> &'a str {
        lines
            .iter()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(": "))
            .unwrap_or_else(|| panic!("(report): expected a field {name} | received: {lines:?}"))
    }

    fn names(lines: &[String]) -> Vec<&str> {
        lines.iter().filter_map(|line| line.split_once(": ")).map(|(name, _)| name).collect()
    }

    /// The types of the streams of the minidump `bytes`: 3 is the list of
    /// threads, with their stacks, and 4 the modules.
    fn dump_streams(bytes: &[u8]) -> Vec<u32> {
        assert_eq!(bytes[..4], *b"MDMP");
        let number = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        let directory = number(12) as usize;
        (0..number(8) as usize).map(|entry| number(directory + 12 * entry)).collect()
    }

    #[test]
    fn a_hung_process_is_described_and_dumped() {
        let scratch = ScratchDir::create("diagnostics [1]").unwrap();
        let mut child = hanging(&scratch);
        let id = child.0.id();
        let logs = scratch.path().join("logs");
        let report = describe_with(&mut child.0, INSTANCE, &logs, &DUMPER);
        assert_eq!(names(&report), NAMES);
        assert_eq!(field(&report, "process"), "running");
        let time = field(&report, "processor time");
        assert!(time.contains(" s, then ") && time.ends_with(" s after 1 s (idle)"), "{time}");
        let threads = field(&report, "threads");
        assert!(threads.contains("; ") && threads.contains("Wait/"), "{threads}");
        let modules = field(&report, "modules");
        assert!(
            modules.starts_with("Microsoft.UI.Xaml.dll loaded: false; Windows App Runtime modules (Microsoft.WindowsAppRuntime*, Microsoft.UI.*, Microsoft.Windows.*, Microsoft.Internal.*): 1 of "),
            "{modules}"
        );
        assert_eq!(field(&report, "service"), format!("{INSTANCE} is not installed"));
        assert_eq!(field(&report, "events"), format!("none from {INSTANCE}"));

        let file = logs.join(format!("syspilot-no-window-{id}.dmp"));
        let dump = field(&report, "dump");
        assert!(dump.starts_with(&format!("written {} (", file.display())), "{dump}");
        let bytes = fs::read(&file).unwrap();
        let streams = dump_streams(&bytes);
        assert!(streams.contains(&3) && streams.contains(&4), "{streams:?}");
        let probe: Vec<u8> =
            Path::new(PROBE).as_os_str().encode_wide().flat_map(u16::to_le_bytes).collect();
        assert!(bytes.windows(probe.len()).any(|part| part == probe), "no {PROBE} in the dump");
        assert_eq!(child.0.try_wait().unwrap(), None, "still running after the report");

        let summary = module_summary(id);
        assert!(summary.contains(" modules, last loaded: "), "{summary}");
    }

    #[test]
    fn a_process_that_ended_is_described_without_a_dump() {
        let scratch = ScratchDir::create("diagnostics-test").unwrap();
        let mut child = fixture::cmd("exit 3").spawn().unwrap();
        child.wait().unwrap();
        let report = describe_with(&mut child, INSTANCE, scratch.path(), &DUMPER);
        assert_eq!(names(&report), NAMES);
        assert_eq!(field(&report, "process"), "ended with exit code 3");
        for name in ["processor time", "threads", "modules"] {
            assert_eq!(field(&report, name), "not read, the process ended");
        }
        assert_eq!(field(&report, "windows"), "none");
        assert_eq!(field(&report, "dump"), "not written: the process ended");

        // One that ends between the look and the dump: Windows decides which
        // call fails, and words the error in the system's language.
        let late = DUMPER.dump(&mut child, scratch.path());
        assert!(late.starts_with("not written: "), "{late}");
        assert!(late.contains(" failed with error 0x"), "{late}");
        assert!(late.ends_with("; the process ended (exit code 3) before it was dumped"), "{late}");
        assert_eq!(crate::leftovers::leftover_names(scratch.path()), Vec::<String>::new());
    }

    #[test]
    fn a_dumper_that_hangs_or_writes_too_much_leaves_no_dump() {
        let scratch = ScratchDir::create("diagnostics-test").unwrap();
        let mut child = Stopped(fixture::sleeper().spawn().unwrap());
        let hung = Dumper {
            command: &|_, _| fixture::cmd("ping -n 60 127.0.0.1 >nul"),
            limit: Duration::from_secs(1),
            ..DUMPER
        };
        assert_eq!(
            hung.dump(&mut child.0, scratch.path()),
            "not written: (minidump): expected cmd.exe to end within 1 s | received: still running, so it was stopped"
        );
        let small = Dumper { limit_bytes: 1, ..DUMPER };
        let refused = small.dump(&mut child.0, scratch.path());
        assert!(refused.starts_with("not written: the dump came out at "), "{refused}");
        assert!(
            refused.ends_with(" MB, more than the 0.00 MB allowed, so it was deleted"),
            "{refused}"
        );
        let silent = Dumper { command: &|_, _| fixture::cmd("exit 4"), ..DUMPER };
        assert_eq!(
            silent.dump(&mut child.0, scratch.path()),
            "not written: the dumper exited with 4 and said nothing"
        );
        let empty = Dumper { command: &|_, _| fixture::cmd("exit 0"), ..DUMPER };
        assert_eq!(
            empty.dump(&mut child.0, scratch.path()),
            "not written: the dumper exited with 0 and left no file"
        );
        assert_eq!(crate::leftovers::leftover_names(scratch.path()), Vec::<String>::new());
    }

    #[test]
    fn a_dump_that_cannot_be_written_says_which_call_failed() {
        let scratch = ScratchDir::create("diagnostics-test").unwrap();
        let missing = scratch.path().join("missing.dmp");
        // Ids are multiples of 4, so this one can't exist.
        let reason = write_dump(4_194_301, &missing).unwrap_err();
        assert!(reason.starts_with("OpenProcess failed with error 0x80070057: "), "{reason}");
        assert!(!missing.exists());
        let nowhere = scratch.path().join("no-such-folder").join("a.dmp");
        let reason = write_dump(std::process::id(), &nowhere).unwrap_err();
        let expected = format!("creating {} failed: ", nowhere.display());
        assert!(reason.starts_with(&expected), "{reason}");
    }

    #[test]
    fn threads_are_counted_by_state() {
        let thread =
            |state, wait_reason| ThreadInfo { id: 4, context_switches: 0, state, wait_reason };
        assert_eq!(
            thread_states(&[thread(2, 0), thread(5, 17), thread(42, 0), thread(5, 17)]),
            "Wait/WrLpcReply x2, Running x1, Unknown x1"
        );
        assert_eq!(thread_states(&[]), "none");
    }

    #[test]
    fn runtime_modules_are_told_by_their_name() {
        for name in [
            "Microsoft.UI.Xaml.dll",
            "microsoft.windowsappruntime.dll",
            "Microsoft.Windows.ApplicationModel.dll",
            "Microsoft.Internal.WarpPal.dll",
        ] {
            assert!(is_runtime_module(name), "{name}");
        }
        for name in ["app.exe", "ntdll.dll", "Microsoft.Web.dll", "Internal.dll", ""] {
            assert!(!is_runtime_module(name), "{name}");
        }
        let names: Vec<String> = ["a.exe", "b.dll", "c.dll"].map(str::to_owned).to_vec();
        assert_eq!(last_loaded(&names, 2), "b.dll, c.dll");
        assert_eq!(last_loaded(&names, 5), "a.exe, b.dll, c.dll");
        assert_eq!(last_loaded(&[], 3), "");
        assert!(module_summary(4_194_301).starts_with("modules unavailable ("));
    }

    #[test]
    fn events_are_read_from_what_wevtutil_prints() {
        let xml = "<Event xmlns='x'><System><TimeCreated SystemTime='2026-12-24T07:49:22.0921234Z'/></System><RenderingInfo Culture='en-US'><Message>It can&apos;t\r\nstart: a &lt;b&gt; &amp;lt;</Message></RenderingInfo></Event><Event xmlns='x'><System><TimeCreated SystemTime='2026-12-24T07:49:21.5Z'/></System><EventData><Data>only data</Data></EventData></Event>";
        assert_eq!(
            parse_events(xml),
            ["07:49:22Z It can't start: a <b> &lt;", "07:49:21Z only data"]
        );
        assert_eq!(parse_events(""), Vec::<String>::new());
    }

    #[test]
    fn long_text_is_cut_to_one_line() {
        assert_eq!(one_line("  a\r\n b\t c "), "a b c");
        let long = one_line(&"é".repeat(TEXT_LIMIT + 1));
        assert_eq!(long, format!("{}...", "é".repeat(TEXT_LIMIT)));
    }
}
