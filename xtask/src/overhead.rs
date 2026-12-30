//! Measures what a running SysPilot service costs while idle: the numbers of
//! the budget in docs/architecture/overhead.md. It starts and stops nothing.

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::thread;
use std::time::Duration;

use crate::elevation::require_elevation;
use crate::package::PRODUCT;
use crate::processes::{self, ProcessInfo};

const SERVICE: &str = "syspilot-svc.exe";
const SENSOR_WORKER: &str = "syspilot-sensors.exe";

/// Whether `command_line` is that of the service process of `instance`: it
/// names the instance (the product's names none when run in a console), and
/// is a console run or the service itself rather than a client command.
fn runs_instance(command_line: &str, instance: &str) -> bool {
    let words: Vec<&str> =
        command_line.split_whitespace().map(|word| word.trim_matches('"')).collect();
    let named = words.iter().position(|word| *word == "--instance").map(|at| words.get(at + 1));
    let is_instance = match named {
        Some(name) => name == Some(&instance),
        None => instance == PRODUCT,
    };
    is_instance && words.iter().any(|word| *word == "run" || *word == "service")
}

/// How often the threads of `after` were switched to since `before`. Per
/// thread, so that one that ended meanwhile doesn't subtract its whole life
/// from the total; a new one counts from zero.
fn context_switches(before: &ProcessInfo, after: &ProcessInfo) -> u64 {
    let known: HashMap<usize, u32> =
        before.threads.iter().map(|thread| (thread.id, thread.context_switches)).collect();
    after
        .threads
        .iter()
        .map(|thread| {
            let earlier = known.get(&thread.id).copied().unwrap_or(0);
            u64::from(thread.context_switches.wrapping_sub(earlier))
        })
        .sum()
}

/// What was measured.
struct Report {
    instance: String,
    seconds: u64,
    before: ProcessInfo,
    after: ProcessInfo,
    executable_bytes: u64,
    sensor_workers: usize,
}

impl fmt::Display for Report {
    fn fmt(&self, out: &mut fmt::Formatter) -> fmt::Result {
        let megabytes = |bytes: u64| bytes as f64 / (1024.0 * 1024.0);
        let milliseconds =
            (self.after.processor_time - self.before.processor_time) as f64 / 10_000.0;
        writeln!(out, "Instance         {}", self.instance)?;
        writeln!(out, "Seconds          {}", self.seconds)?;
        writeln!(out, "Private MB       {:.2}", megabytes(self.after.private_bytes as u64))?;
        writeln!(out, "Threads          {}", self.after.threads.len())?;
        writeln!(out, "CPU ms           {milliseconds:.1}")?;
        writeln!(out, "Context switches {}", context_switches(&self.before, &self.after))?;
        writeln!(out, "Executable MB    {:.2}", megabytes(self.executable_bytes))?;
        write!(out, "Sensor workers   {}", self.sensor_workers)
    }
}

/// Watches the service process of `instance` for `seconds` and prints what
/// it cost. Run it with no app open and logging off.
pub fn measure(instance: &str, seconds: u64) -> Result<(), String> {
    require_elevation("the task reads the command line of a LocalSystem process")?;
    let service = processes::snapshot()?
        .into_iter()
        .filter(|process| process.name.eq_ignore_ascii_case(SERVICE))
        .find(|process| {
            processes::command_line(process.id).is_some_and(|line| runs_instance(&line, instance))
        })
        .ok_or_else(|| {
            format!("(service): expected a running syspilot-svc for instance {instance} | received: none")
        })?;
    // Read again: the search above took a while.
    let gone = || {
        format!("(service): expected process {} to keep running | received: it ended", service.id)
    };
    let before = processes::find(service.id)?.ok_or_else(gone)?;
    thread::sleep(Duration::from_secs(seconds));
    let all = processes::snapshot()?;
    let after = all
        .iter()
        .find(|process| process.id == service.id && process.created == before.created)
        .ok_or_else(gone)?;
    let executable = processes::executable(service.id).ok_or_else(gone)?;
    let report = Report {
        instance: instance.to_owned(),
        seconds,
        before,
        after: after.clone(),
        executable_bytes: fs::metadata(executable).map(|file| file.len()).unwrap_or_default(),
        sensor_workers: all
            .iter()
            .filter(|process| process.name.eq_ignore_ascii_case(SENSOR_WORKER))
            .count(),
    };
    println!("{report}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::processes::ThreadInfo;

    #[test]
    fn the_service_process_is_told_by_its_command_line() {
        let test = r#""C:\a b\syspilot-svc.exe" --instance SysPilot-Test.dev run"#;
        let quoted = r#"syspilot-svc.exe --instance "SysPilot-Test.dev" service"#;
        for line in [test, quoted] {
            assert!(runs_instance(line, "SysPilot-Test.dev"), "{line}");
            assert!(!runs_instance(line, "SysPilot-Test"), "{line}");
            assert!(!runs_instance(line, "SysPilot"), "{line}");
        }
        assert!(runs_instance("syspilot-svc.exe run", "SysPilot"));
        assert!(runs_instance("syspilot-svc.exe --instance SysPilot service", "SysPilot"));
        assert!(!runs_instance("syspilot-svc.exe run", "SysPilot-Test.dev"));
        assert!(!runs_instance("syspilot-svc.exe status", "SysPilot"), "a client command");
        assert!(!runs_instance("syspilot-svc.exe --instance", "SysPilot"));
    }

    fn process(threads: &[(usize, u32)], processor_time: i64) -> ProcessInfo {
        ProcessInfo {
            id: 8,
            name: SERVICE.to_owned(),
            created: 1,
            processor_time,
            private_bytes: 1_572_864,
            threads: threads
                .iter()
                .map(|(id, context_switches)| ThreadInfo {
                    id: *id,
                    context_switches: *context_switches,
                    state: 5,
                    wait_reason: 6,
                })
                .collect(),
        }
    }

    #[test]
    fn switches_are_counted_per_thread() {
        // Thread 1 went on, 2 ended, 3 is new, and 4's counter wrapped.
        let before = process(&[(1, 100), (2, 5000), (4, u32::MAX)], 0);
        let after = process(&[(1, 107), (3, 4), (4, 1)], 0);
        assert_eq!(context_switches(&before, &after), 7 + 4 + 2);
    }

    #[test]
    fn the_report_has_a_line_for_each_number() {
        let report = Report {
            instance: "SysPilot-Test.dev".to_owned(),
            seconds: 60,
            before: process(&[(1, 10)], 20_000),
            after: process(&[(1, 12)], 45_000),
            executable_bytes: 1_048_576,
            sensor_workers: 0,
        };
        assert_eq!(
            report.to_string(),
            "Instance         SysPilot-Test.dev\n\
             Seconds          60\n\
             Private MB       1.50\n\
             Threads          1\n\
             CPU ms           2.5\n\
             Context switches 2\n\
             Executable MB    1.00\n\
             Sensor workers   0"
        );
    }
}
