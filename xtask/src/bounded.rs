//! Runs a program and waits for it, but not forever: CI's package test used
//! to wait on msiexec with no limit, so one that hung held the job until its
//! timeout and lost its logs (#136).

use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::thread;
use std::time::{Duration, Instant};

use syspilot_proto::win::windows_directory;

/// How often a running program is looked at.
const LOOK_EVERY: Duration = Duration::from_millis(20);

/// How long to wait for a stopped program to be gone, and for a stream that
/// a child which outlived its parent may hold open.
const AFTER_THE_END: Duration = Duration::from_secs(10);

/// `CREATE_NO_WINDOW`: a console program gets no window of its own.
pub const NO_WINDOW: u32 = 0x0800_0000;

/// The full path of a System32 program. A bare name would also search the
/// current directory, where another file could shadow it.
pub fn system32(name: &str) -> Result<PathBuf, String> {
    let directory = windows_directory().map_err(|error| error.to_string())?;
    Ok(directory.join("System32").join(name))
}

/// What a program that ended left.
#[derive(Debug)]
pub struct Captured {
    /// Its exit code.
    pub code: i32,
    /// What it printed.
    pub stdout: Vec<u8>,
    /// What it wrote as errors.
    pub stderr: Vec<u8>,
}

impl Captured {
    /// The lines it printed, then those it wrote as errors.
    pub fn lines(&self) -> Vec<String> {
        let mut lines = text_lines(&self.stdout);
        lines.extend(text_lines(&self.stderr));
        lines
    }
}

/// The lines of UTF-8 `bytes`, with no empty last one.
fn text_lines(bytes: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(bytes).lines().map(str::to_owned).collect()
}

/// A name for a program and the time it may take.
#[derive(Debug, Clone, Copy)]
pub struct Bounded<'a> {
    /// What the failure calls it.
    pub what: &'a str,
    /// How long it may run.
    pub limit: Duration,
}

impl Bounded<'_> {
    /// Runs `command`, which shares this console, and returns its exit code.
    ///
    /// One still running at the limit is stopped with every process it
    /// started, and the call fails naming [`Self::what`]. The children go too
    /// because one left running keeps the output of a CI step open, and the
    /// step then outlives its own time limit.
    pub fn status(&self, command: &mut Command) -> Result<i32, String> {
        let mut child = self.start(command)?;
        self.wait(&mut child, command)?.ok_or_else(|| self.stopped(command, &[]))
    }

    /// [`Self::status`], but what the program prints is returned. When it is
    /// stopped at its limit, the failure holds it instead.
    pub fn output(&self, command: &mut Command) -> Result<Captured, String> {
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = self.start(command)?;
        // Both are read from the start, so a program that fills one pipe
        // can't block on it while this waits on the other.
        let stdout = child.stdout.take().map(read_in_background);
        let stderr = child.stderr.take().map(read_in_background);
        let code = self.wait(&mut child, command)?;
        let stdout = received(stdout);
        let stderr = received(stderr);
        match code {
            Some(code) => Ok(Captured { code, stdout, stderr }),
            None => {
                let captured = Captured { code: 0, stdout, stderr };
                Err(self.stopped(command, &captured.lines()))
            }
        }
    }

    fn start(&self, command: &mut Command) -> Result<Child, String> {
        command.spawn().map_err(|error| {
            format!("({}): cannot start {}: {error}", self.what, program_name(command))
        })
    }

    /// The exit code of `child`, or `None` when it was stopped at the limit.
    fn wait(&self, child: &mut Child, command: &Command) -> Result<Option<i32>, String> {
        let code = wait_for(child, self.limit).map_err(|error| {
            format!("({}): cannot wait for {}: {error}", self.what, program_name(command))
        })?;
        if code.is_none() {
            stop_tree(child);
        }
        Ok(code)
    }

    fn stopped(&self, command: &Command, printed: &[String]) -> String {
        let before = if printed.is_empty() {
            String::new()
        } else {
            format!(", it printed: {}", printed.join(" "))
        };
        format!(
            "({}): expected {} to end within {} s | received: still running, so it was stopped{before}",
            self.what,
            program_name(command),
            self.limit.as_secs(),
        )
    }
}

/// Runs `command` with no time limit and fails unless it exits with 0.
pub fn run_checked(what: &str, command: &mut Command) -> Result<(), String> {
    let status = command
        .status()
        .map_err(|error| format!("({what}): cannot start {}: {error}", program_name(command)))?;
    match status.code() {
        Some(0) => Ok(()),
        code => Err(format!(
            "({what}): expected {} to exit with 0 | received: {}",
            program_name(command),
            code.unwrap_or(-1)
        )),
    }
}

/// The exit code of `child` once it ends, or `None` when it still runs after
/// `limit`.
pub fn wait_for(child: &mut Child, limit: Duration) -> std::io::Result<Option<i32>> {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status.code().unwrap_or(-1)));
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        thread::sleep(LOOK_EVERY);
    }
}

/// Ends `child` and every process it started, and waits until it is gone, so
/// that nothing the caller does next races it. Best effort: a child of it
/// that ended by itself in the meantime is no failure.
pub fn stop_tree(child: &mut Child) {
    // taskkill and not `Child::kill`: /T ends the children as well.
    if let Ok(taskkill) = system32("taskkill.exe") {
        let _ = Command::new(taskkill)
            .args(["/PID", &child.id().to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(NO_WINDOW)
            .status();
    }
    let _ = child.kill();
    let _ = wait_for(child, AFTER_THE_END);
}

/// The file name of the program `command` starts.
fn program_name(command: &Command) -> String {
    let program = Path::new(command.get_program());
    program.file_name().unwrap_or(program.as_os_str()).to_string_lossy().into_owned()
}

fn read_in_background(mut stream: impl Read + Send + 'static) -> Receiver<Vec<u8>> {
    let (sender, receiver) = channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stream.read_to_end(&mut bytes);
        // The receiver may have stopped waiting.
        let _ = sender.send(bytes);
    });
    receiver
}

fn received(stream: Option<Receiver<Vec<u8>>>) -> Vec<u8> {
    stream.and_then(|stream| stream.recv_timeout(AFTER_THE_END).ok()).unwrap_or_default()
}

/// Programs for the tests: this test binary, started again to run one of its
/// `#[ignore]`d tests.
#[cfg(test)]
pub mod fixture {
    use super::*;

    const MARK: &str = "XTASK_TEST_FIXTURE";

    /// The command that runs the ignored test `path` as a program.
    pub fn command(path: &str) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([path, "--exact", "--ignored", "--nocapture"])
            .env(MARK, "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(NO_WINDOW);
        command
    }

    /// Whether this process was started by [`command`]. A fixture returns at
    /// once otherwise, as under `cargo test -- --ignored`.
    pub fn is_running() -> bool {
        std::env::var_os(MARK).is_some()
    }

    /// `cmd.exe /d /c <line>`, with the line as it is.
    pub fn cmd(line: &str) -> Command {
        let mut command = Command::new(system32("cmd.exe").unwrap());
        command.raw_arg("/d /c").raw_arg(line).stdin(Stdio::null()).creation_flags(NO_WINDOW);
        command
    }

    /// A program that ends by itself after about a minute.
    pub fn sleeper() -> Command {
        let mut command = Command::new(system32("ping.exe").unwrap());
        command
            .args(["-n", "60", "127.0.0.1"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(NO_WINDOW);
        command
    }

    /// A child that is stopped, with what it started, when a test ends.
    pub struct Stopped(pub Child);

    impl Drop for Stopped {
        fn drop(&mut self) {
            stop_tree(&mut self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::processes;
    use crate::scratch::ScratchDir;
    use std::fs::{self, File};

    fn within(what: &str, seconds: u64) -> Bounded<'_> {
        Bounded { what, limit: Duration::from_secs(seconds) }
    }

    #[test]
    fn a_program_that_ends_in_time_gives_its_exit_code() {
        assert_eq!(within("quick program", 60).status(&mut fixture::cmd("exit 3")), Ok(3));
        let mut bare = Command::new(system32("whoami.exe").unwrap());
        assert_eq!(within("no arguments", 60).status(bare.stdout(Stdio::null())), Ok(0));
    }

    #[test]
    fn captured_lines_come_output_first() {
        let mut printer =
            fixture::cmd("(echo an error line)1>&2& (echo a line)& (echo another line)& exit 4");
        let captured = within("printing program", 60).output(&mut printer).unwrap();
        assert_eq!(captured.code, 4);
        assert_eq!(captured.lines(), ["a line", "another line", "an error line"]);
        let silent = within("silent program", 60).output(&mut fixture::cmd("exit 0")).unwrap();
        assert_eq!(silent.lines(), Vec::<String>::new());
    }

    #[test]
    fn a_program_past_its_limit_is_stopped_and_says_what_it_printed() {
        let mut hanging = fixture::cmd("(echo before the hang)& ping -n 60 127.0.0.1 >nul");
        let started = Instant::now();
        assert_eq!(
            within("hanging program", 2).output(&mut hanging).unwrap_err(),
            "(hanging program): expected cmd.exe to end within 2 s | received: still running, so it was stopped, it printed: before the hang"
        );
        assert!(started.elapsed() < Duration::from_secs(20), "{:?}", started.elapsed());
    }

    #[test]
    #[ignore = "a program another test starts"]
    fn fixture_with_a_child() {
        if !fixture::is_running() {
            return;
        }
        let child = fixture::Stopped(fixture::sleeper().spawn().unwrap());
        fs::write(std::env::var_os("CHILD_FILE").unwrap(), child.0.id().to_string()).unwrap();
        thread::sleep(Duration::from_secs(60));
    }

    #[test]
    fn the_children_of_a_stopped_program_are_stopped_too() {
        let scratch = ScratchDir::create("bounded-test").unwrap();
        let child_file = scratch.path().join("child.txt");
        let mut parent = fixture::command("bounded::tests::fixture_with_a_child");
        parent.env("CHILD_FILE", &child_file);
        let message = within("slow program", 5).status(&mut parent).unwrap_err();
        assert!(message.ends_with("received: still running, so it was stopped"), "{message}");
        let child: u32 = fs::read_to_string(&child_file).unwrap().parse().unwrap();
        // An id can be reused, but not by another ping within moments.
        let left = processes::snapshot().unwrap().into_iter().find(|process| process.id == child);
        assert!(
            left.as_ref().is_none_or(|process| process.name != "PING.EXE"),
            "(child of a stopped program): expected none | received: {left:?}"
        );
    }

    #[test]
    #[ignore = "a program another test starts"]
    fn fixture_that_copies_its_input() {
        if !fixture::is_running() {
            return;
        }
        let mut read = Vec::new();
        std::io::stdin().read_to_end(&mut read).unwrap();
        fs::write(std::env::var_os("COPY_FILE").unwrap(), read).unwrap();
    }

    /// sign-release once checked a signature over a byte order mark and the
    /// package (#441): a file given as the input must arrive as it is.
    #[test]
    fn a_file_as_the_input_arrives_byte_for_byte() {
        let scratch = ScratchDir::create("bounded-input [1]").unwrap();
        let input = scratch.path().join("all-bytes.bin");
        let copy = scratch.path().join("copy.bin");
        let bytes: Vec<u8> = (0..=255).collect();
        fs::write(&input, &bytes).unwrap();
        let mut reader = fixture::command("bounded::tests::fixture_that_copies_its_input");
        reader.env("COPY_FILE", &copy).stdin(File::open(&input).unwrap());
        assert_eq!(within("reading program", 60).status(&mut reader), Ok(0));
        assert_eq!(fs::read(&copy).unwrap(), bytes);
    }

    #[test]
    fn a_checked_program_must_exit_with_0() {
        assert_eq!(run_checked("good", &mut fixture::cmd("exit 0")), Ok(()));
        assert_eq!(
            run_checked("bad", &mut fixture::cmd("exit 7")).unwrap_err(),
            "(bad): expected cmd.exe to exit with 0 | received: 7"
        );
        let missing = run_checked("missing", &mut Command::new("no-such-program-here.exe"));
        let message = missing.unwrap_err();
        assert!(
            message.starts_with("(missing): cannot start no-such-program-here.exe: "),
            "{message}"
        );
    }
}
