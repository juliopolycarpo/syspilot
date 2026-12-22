//! The worker's side of the conversation with the service.
//!
//! Two threads: one reads the service's requests from standard input and
//! passes them on, the other owns the hardware. The split lets the worker
//! step the fan curves on its own timer when the service stops asking, and
//! notice the end of its input (the service stopped or crashed) at once, so
//! the fans go back to the BIOS in both cases.

use std::fs::File;
use std::io::{Read, Write};
use std::os::windows::io::AsHandle;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use syspilot_hw::{Hub, Provider};
use syspilot_proto::frame::{FrameError, read_frame, write_frame};
use syspilot_proto::message::{DriverState, FanStatus, Feature, SystemInfo};
use syspilot_proto::worker::{
    FANS_REQUEST, FanPlan, Probed, RESUME_REQUEST, SAMPLE_REQUEST, SUSPEND_REQUEST, WorkerFrame,
};

use crate::fans::{Access, Fans, Sample};
use crate::health::ReadHealth;

/// How long the worker waits for a sample request while a curve holds a fan
/// before it reads the sensors and steps by itself. The service asks once a
/// second, so this only fires when the service stalls.
///
/// It stays above the service's one second so that a healthy service never
/// loses the race to the timer. A self-step then comes this many seconds after
/// the last one, which is what the hub is told so that its providers keep
/// their periods.
pub const STEP_INTERVAL: Duration = Duration::from_secs(STEP_SECS as u64);

/// [`STEP_INTERVAL`] in whole seconds: the hub ticks this many on a self-step.
/// A test that shortens the wait for a step does not change what one stands for.
const STEP_SECS: u32 = 2;

/// The machine as the worker sees it: the inventory plus open providers.
pub struct Machine {
    /// State of the PawnIO driver.
    pub driver: DriverState,
    /// What depends on the driver.
    pub features: Vec<Feature>,
    /// Hardware and software inventory.
    pub system: SystemInfo,
    /// Every sensor provider that works here.
    pub providers: Vec<Box<dyn Provider>>,
    /// What the board's catalog entry and the build allow for the fans.
    pub fans: FanStatus,
    /// What opens a fan session. `None` unless the build has fan control and
    /// the board is validated; a plan then opens nothing.
    pub fan_access: Option<Access>,
}

/// An unbuffered writer onto the same pipe as `output`, for the frames.
///
/// `std::io::Stdout` is line buffered: a frame holding a 0x0A byte (any
/// float or length can) would reach the pipe as two writes, which
/// [`write_frame`] promises not to do. A [`File`] over a duplicate of the
/// handle writes each frame with one `WriteFile`.
///
/// # Errors
///
/// The duplicate fails when `output` is not a valid handle, for example a
/// process started without standard output.
pub fn frame_writer(output: &impl AsHandle) -> std::io::Result<File> {
    output.as_handle().try_clone_to_owned().map(File::from)
}

/// What the reading thread passes on.
enum Request {
    Sample,
    Plan(FanPlan),
    Suspend,
    Resume,
    /// The input ended or stopped making sense.
    Closed,
}

fn read_requests(mut requests: impl Read, forward: Sender<Request>) {
    // One byte at a time on purpose: each request is handled before the next
    // is looked at.
    let mut byte = [0u8; 1];
    loop {
        let request = match requests.read(&mut byte) {
            Ok(0) | Err(_) => Request::Closed,
            Ok(_) => match byte[0] {
                SAMPLE_REQUEST => Request::Sample,
                // A plan that does not decode means the two sides disagree;
                // handing the fans back and ending is the safe answer.
                FANS_REQUEST => match read_frame::<_, FanPlan>(&mut requests) {
                    Ok(plan) => Request::Plan(plan),
                    Err(_) => Request::Closed,
                },
                SUSPEND_REQUEST => Request::Suspend,
                RESUME_REQUEST => Request::Resume,
                // Anything else is not from this version of the service.
                _ => continue,
            },
        };
        let closed = matches!(request, Request::Closed);
        if forward.send(request).is_err() || closed {
            return;
        }
    }
}

/// The worker's whole life: probe, report, then answer requests until
/// `requests` ends. Every fan is back with the BIOS when this returns.
pub fn run(
    probe: impl FnOnce() -> Machine,
    requests: impl Read + Send + 'static,
    frames: impl Write,
) -> Result<(), FrameError> {
    run_every(probe, requests, frames, STEP_INTERVAL)
}

/// [`run`] with the self-step interval given, so a test need not wait seconds.
pub fn run_every(
    probe: impl FnOnce() -> Machine,
    requests: impl Read + Send + 'static,
    frames: impl Write,
    step_interval: Duration,
) -> Result<(), FrameError> {
    run_clocked(probe, requests, frames, step_interval, Instant::now)
}

/// [`run_every`] with the clock the hub's seconds are counted on given, so a
/// test can make requests come seconds apart without waiting.
fn run_clocked(
    probe: impl FnOnce() -> Machine,
    requests: impl Read + Send + 'static,
    mut frames: impl Write,
    step_interval: Duration,
    clock: impl Fn() -> Instant,
) -> Result<(), FrameError> {
    let machine = probe();
    let mut hub = Hub::new(machine.providers, 0);
    let keys: Vec<String> = hub.list().sensors.iter().map(|sensor| sensor.key.clone()).collect();
    let mut fans = Fans::new(machine.fan_access, keys);
    let mut health = ReadHealth::new(machine.features.clone());
    let probed = Probed {
        driver: machine.driver,
        features: machine.features,
        system: machine.system,
        sensors: hub.list().clone(),
        fans: machine.fans,
    };
    write_frame(&mut frames, &WorkerFrame::Probed(Box::new(probed)))?;

    let (forward, incoming) = mpsc::channel();
    // Detached on purpose: it ends when the input does, and nothing waits
    // for it, because the input may stay open while a write has failed.
    std::thread::spawn(move || read_requests(requests, forward));

    let outcome =
        serve(&mut hub, &mut fans, &mut health, &mut frames, &incoming, step_interval, &clock);
    // Whatever ended the loop, the fans go back first.
    fans.stop();
    outcome
}

fn serve(
    hub: &mut Hub,
    fans: &mut Fans,
    health: &mut ReadHealth,
    frames: &mut impl Write,
    incoming: &Receiver<Request>,
    step_interval: Duration,
    clock: &impl Fn() -> Instant,
) -> Result<(), FrameError> {
    // When the hub was last read, for the seconds it is told have passed.
    let mut last_read: Option<Instant> = None;
    loop {
        let request = if fans.needs_steps() {
            match incoming.recv_timeout(step_interval) {
                Ok(request) => request,
                Err(RecvTimeoutError::Timeout) => {
                    // The fans read the hub's own values: no copy is needed.
                    // The hub counts a second per call, so this one says it
                    // comes a whole step after the last.
                    let values = hub.sample_after(STEP_SECS);
                    last_read = Some(clock());
                    fans.tick(&Sample { values, at: Instant::now() });
                    send_changes(fans, frames)?;
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            }
        } else {
            match incoming.recv() {
                Ok(request) => request,
                Err(_) => return Ok(()),
            }
        };
        match request {
            Request::Closed => return Ok(()),
            Request::Sample => {
                // The service asks once a second while someone watches, and
                // once per log interval while only the log reads: the hub
                // keeps a provider that is read every few seconds in phase
                // when told how many have passed.
                let now = clock();
                hub.sample_after(seconds_between(last_read, now));
                last_read = Some(now);
                // Before the sample, which ends the service's wait.
                if let Some(features) = health.changed(hub.failing()) {
                    write_frame(frames, &WorkerFrame::Features(features))?;
                }
                let values = hub.values();
                // The frame owns its values, so this is the one copy; the
                // fans then read the hub's slice. The frame goes out before
                // the fans step, as it always has.
                write_frame(frames, &WorkerFrame::Sample(values.to_vec()))?;
                fans.tick(&Sample { values, at: Instant::now() });
                send_changes(fans, frames)?;
            }
            Request::Plan(plan) => {
                fans.set_plan(plan);
                send_changes(fans, frames)?;
            }
            Request::Suspend => {
                fans.suspend();
                send_changes(fans, frames)?;
            }
            Request::Resume => fans.resume(),
        }
    }
}

/// The whole seconds, at least one, from `last` to `now`, which is what the
/// hub counts as passed between two reads. `None` is the first read.
fn seconds_between(last: Option<Instant>, now: Instant) -> u32 {
    let Some(last) = last else { return 1 };
    let elapsed = now.saturating_duration_since(last);
    // Rounded: a request that comes a few milliseconds early or late is on
    // its second all the same.
    let seconds = elapsed.as_secs() + u64::from(elapsed.subsec_millis() >= 500);
    u32::try_from(seconds).unwrap_or(u32::MAX).max(1)
}

fn send_changes(fans: &mut Fans, frames: &mut impl Write) -> Result<(), FrameError> {
    match fans.take_changes() {
        Some(runtime) => write_frame(frames, &WorkerFrame::Fans(runtime)),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use syspilot_hw::FakeProvider;
    use syspilot_proto::message::SystemSummary;

    /// Asserts that `frames` holds nothing more: the worker closed its output
    /// instead of sending another frame or failing.
    #[track_caller]
    fn assert_no_more_frames(frames: &mut Cursor<Vec<u8>>, context: &str) {
        match read_frame::<_, WorkerFrame>(frames) {
            Err(FrameError::Closed) => {}
            other => panic!("({context}): expected Err(Closed) | received: {other:?}"),
        }
    }

    fn fake_machine() -> Machine {
        Machine {
            driver: DriverState::Ready { version: "2.2.0".into() },
            features: Vec::new(),
            system: SystemInfo {
                summary: SystemSummary { computer: "FAKE-PC".into(), ..SystemSummary::default() },
                sections: Vec::new(),
            },
            providers: vec![Box::new(FakeProvider::temperatures(&[
                ("cpu.temp", Some(41.0)),
                ("board.temp", None),
            ]))],
            fans: FanStatus::default(),
            fan_access: None,
        }
    }

    #[test]
    fn worker_reports_first_then_answers_each_request_with_a_sample() {
        let requests = Cursor::new(vec![SAMPLE_REQUEST, b'?', SAMPLE_REQUEST]);
        let mut output = Vec::new();
        run(fake_machine, requests, &mut output).unwrap();

        let mut frames = Cursor::new(output);
        let WorkerFrame::Probed(probed) = read_frame(&mut frames).unwrap() else {
            panic!("(worker): expected the report as the first frame");
        };
        assert_eq!(probed.driver, DriverState::Ready { version: "2.2.0".into() });
        assert_eq!(probed.sensors.sensors.len(), 2);
        assert_eq!(probed.system.summary.computer, "FAKE-PC");
        for _ in 0..2 {
            let sample: WorkerFrame = read_frame(&mut frames).unwrap();
            assert_eq!(sample, WorkerFrame::Sample(vec![Some(41.0), None]));
        }
        let end = read_frame::<_, WorkerFrame>(&mut frames).unwrap_err();
        assert!(matches!(end, FrameError::Closed), "an unknown request gets no answer: {end:?}");
    }

    /// Counts the `write` calls that reach it and keeps their bytes.
    #[derive(Default)]
    struct CountingWriter {
        writes: usize,
        bytes: Vec<u8>,
    }

    impl Write for CountingWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.writes += 1;
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A sample whose frame holds 0x0A bytes: the value is eight of them.
    fn sample_with_newline_bytes() -> WorkerFrame {
        WorkerFrame::Sample(vec![Some(f64::from_le_bytes([0x0A; 8])), None])
    }

    #[test]
    fn a_frame_with_newline_bytes_is_one_write_on_an_unbuffered_writer() {
        let mut writer = CountingWriter::default();
        write_frame(&mut writer, &sample_with_newline_bytes()).unwrap();
        assert!(writer.bytes.contains(&0x0A), "setup: the frame must hold a 0x0A byte");
        assert_eq!(
            writer.writes, 1,
            "(frame with 0x0A bytes): expected 1 write | received: {} writes",
            writer.writes
        );
    }

    #[test]
    fn a_line_buffered_writer_splits_that_frame_which_is_why_stdout_is_not_used() {
        let mut writer = std::io::LineWriter::new(CountingWriter::default());
        write_frame(&mut writer, &sample_with_newline_bytes()).unwrap();
        let Ok(counting) = writer.into_inner() else {
            panic!("(line writer): expected the buffer to flush into the counting writer");
        };
        assert!(
            counting.writes > 1,
            "(line buffered frame with 0x0A bytes): expected more than 1 write | received: {}",
            counting.writes
        );
    }

    /// A file in the temp directory, removed on drop.
    struct ScratchFile(std::path::PathBuf);

    impl Drop for ScratchFile {
        fn drop(&mut self) {
            // Best effort: a leftover file in the temp directory is harmless.
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn the_frame_writer_writes_through_a_duplicate_of_the_handle() {
        let path = std::env::temp_dir()
            .join(format!("syspilot-sensors-frame-writer-{}.bin", std::process::id()));
        let scratch = ScratchFile(path);
        let output = File::create(&scratch.0).unwrap();
        let mut writer = frame_writer(&output).unwrap();
        let frame = sample_with_newline_bytes();
        write_frame(&mut writer, &frame).unwrap();
        drop(writer);
        drop(output);

        let written: WorkerFrame = read_frame(&mut File::open(&scratch.0).unwrap()).unwrap();
        assert_eq!(written, frame);
    }

    /// A provider that reads nothing and already counts as failing.
    struct FakeDeadProvider;

    impl Provider for FakeDeadProvider {
        fn sensors(&self) -> Vec<syspilot_hw::SensorSpec> {
            Vec::new()
        }
        fn sample(&mut self, _out: &mut Vec<Option<f64>>) {}
        fn last_problem(&self) -> Option<String> {
            Some("the chip is silent".into())
        }
        fn failing_feature(&self) -> Option<&'static str> {
            Some("board-sensors")
        }
    }

    #[test]
    fn a_failing_provider_is_told_once_and_ahead_of_the_sample() {
        let mut machine = fake_machine();
        machine.features = vec![Feature {
            key: "board-sensors".into(),
            title: "Motherboard fans and temperatures".into(),
            available: true,
            detail: "Fake chip".into(),
            problem: None,
        }];
        machine.providers = vec![Box::new(FakeDeadProvider)];
        let requests = Cursor::new(vec![SAMPLE_REQUEST; 2]);
        let mut output = Vec::new();
        run(move || machine, requests, &mut output).unwrap();

        let mut frames = Cursor::new(output);
        assert!(matches!(read_frame(&mut frames).unwrap(), WorkerFrame::Probed(_)));
        let told = read_frame::<_, WorkerFrame>(&mut frames).unwrap();
        let WorkerFrame::Features(features) = &told else {
            panic!("(failing provider): expected the features first | received: {told:?}");
        };
        assert_eq!(
            (features[0].available, features[0].detail.as_str()),
            (false, "the chip is silent"),
            "(failing board): expected unavailable with the reason | received: {features:?}"
        );
        for _ in 0..2 {
            let sample: WorkerFrame = read_frame(&mut frames).unwrap();
            assert_eq!(sample, WorkerFrame::Sample(Vec::new()));
        }
        assert_no_more_frames(&mut frames, "worker with an unchanged failing provider");
    }

    #[test]
    fn worker_without_requests_reports_and_ends() {
        let mut output = Vec::new();
        run(fake_machine, std::io::empty(), &mut output).unwrap();
        let mut frames = Cursor::new(output);
        assert!(matches!(read_frame(&mut frames).unwrap(), WorkerFrame::Probed(_)));
        assert_no_more_frames(&mut frames, "worker without requests");
    }

    #[test]
    fn the_probe_report_carries_the_fan_status_the_machine_decided() {
        let mut machine = fake_machine();
        machine.fans = FanStatus { board: "ACME BOARD".into(), ..FanStatus::default() };
        let mut output = Vec::new();
        run(move || machine, std::io::empty(), &mut output).unwrap();
        let WorkerFrame::Probed(probed) = read_frame(&mut Cursor::new(output)).unwrap() else {
            panic!("(worker): expected the report as the first frame");
        };
        assert_eq!(probed.fans.board, "ACME BOARD");
    }

    #[test]
    fn a_plan_the_build_cannot_run_is_ignored_and_the_samples_still_flow() {
        // Without a fan access (read-only board, or a build without the
        // feature) a plan opens nothing and sends no fan frame.
        let curve = syspilot_proto::profile::FanCurve {
            channel: "board.pwm1".into(),
            enabled: true,
            sources: vec!["cpu.temp".into()],
            points: vec![
                syspilot_proto::profile::CurvePoint(30, 20),
                syspilot_proto::profile::CurvePoint(60, 60),
            ],
            hysteresis_c: 0,
            min_duty_pct: 0,
            ramp_pct_per_sec: 100,
        };
        let mut wire = vec![FANS_REQUEST];
        write_frame(&mut wire, &FanPlan { store_directory: "unused".into(), curves: vec![curve] })
            .unwrap();
        wire.extend([SUSPEND_REQUEST, RESUME_REQUEST, SAMPLE_REQUEST]);
        let mut output = Vec::new();
        run(fake_machine, Cursor::new(wire), &mut output).unwrap();

        let mut frames = Cursor::new(output);
        assert!(matches!(read_frame(&mut frames).unwrap(), WorkerFrame::Probed(_)));
        assert_eq!(
            read_frame::<_, WorkerFrame>(&mut frames).unwrap(),
            WorkerFrame::Sample(vec![Some(41.0), None])
        );
        assert_no_more_frames(&mut frames, "worker after a plan, suspend, resume and sample");
    }

    /// The worker on a validated, replayed board: fan control, end to end.
    #[cfg(feature = "fan-control")]
    mod fan_control {
        use super::*;
        use crate::fan_fakes::{
            BIOS_MODE, CPU, ReplayHandles, crashed_replay_access, curve, replay_access,
        };
        use std::collections::VecDeque;
        use std::sync::atomic::Ordering;
        use std::sync::{Arc, Mutex, PoisonError};
        use syspilot_proto::message::{FanPhase, FanRuntime};

        fn replay_machine(temperature: f64) -> (Machine, ReplayHandles) {
            let (access, handles) = replay_access();
            let mut machine = fake_machine();
            machine.providers =
                vec![Box::new(FakeProvider::temperatures(&[(CPU, Some(temperature))]))];
            machine.fan_access = Some(access);
            (machine, handles)
        }

        fn plan_bytes(enabled: bool) -> Vec<u8> {
            let mut wire = vec![FANS_REQUEST];
            let plan = FanPlan { store_directory: "unused".into(), curves: vec![curve(enabled)] };
            write_frame(&mut wire, &plan).unwrap();
            wire
        }

        fn fan_frames(output: Vec<u8>) -> Vec<Vec<FanRuntime>> {
            let mut frames = Cursor::new(output);
            let mut reports = Vec::new();
            while let Ok(frame) = read_frame::<_, WorkerFrame>(&mut frames) {
                if let WorkerFrame::Fans(runtime) = frame {
                    reports.push(runtime);
                }
            }
            reports
        }

        #[test]
        fn a_plan_then_samples_take_the_fan_and_the_end_of_input_gives_it_back() {
            let (machine, handles) = replay_machine(45.0);
            let mut wire = plan_bytes(true);
            wire.extend([SAMPLE_REQUEST; 3]);
            let mut output = Vec::new();
            run(move || machine, Cursor::new(wire), &mut output).unwrap();

            let reports = fan_frames(output);
            assert_eq!(reports.len(), 2, "(fan frames): expected opened, then manual: {reports:?}");
            assert_eq!(reports[0][0].phase, FanPhase::Bios);
            assert_eq!(
                (reports[1][0].phase, reports[1][0].target_duty_pct),
                (FanPhase::Manual, Some(40))
            );
            let writes = handles.fan_writes();
            assert!(writes.contains(&(0x109, 102)), "40 % of 255 was written: {writes:?}");
            // The input ended: the mode register is back with the BIOS.
            assert_eq!(writes.last(), Some(&(0x102, BIOS_MODE)), "{writes:?}");
        }

        #[test]
        fn suspend_hands_the_fan_back_and_says_so() {
            let (machine, handles) = replay_machine(45.0);
            let mut wire = plan_bytes(true);
            wire.extend([SAMPLE_REQUEST; 3]);
            wire.push(SUSPEND_REQUEST);
            wire.extend([SAMPLE_REQUEST; 2]);
            let mut output = Vec::new();
            run(move || machine, Cursor::new(wire), &mut output).unwrap();

            let reports = fan_frames(output);
            let last = reports.last().unwrap();
            assert_eq!(last[0].phase, FanPhase::Bios, "{reports:?}");
            let writes = handles.fan_writes();
            let restores = writes.iter().filter(|write| **write == (0x102, BIOS_MODE)).count();
            assert_eq!(restores, 1, "restored once, not again at the end: {writes:?}");
            assert!(!writes.contains(&(0x109, 0xFF)), "no full speed after a suspend: {writes:?}");
        }

        #[test]
        fn a_plan_without_curves_after_a_running_one_restores_the_registers() {
            let (machine, handles) = replay_machine(45.0);
            let mut wire = plan_bytes(true);
            wire.extend([SAMPLE_REQUEST; 3]);
            wire.extend(plan_bytes(false));
            let mut output = Vec::new();
            run(move || machine, Cursor::new(wire), &mut output).unwrap();
            let reports = fan_frames(output);
            assert_eq!(reports.last().unwrap(), &Vec::<FanRuntime>::new());
            assert_eq!(handles.fan_writes().last(), Some(&(0x102, BIOS_MODE)));
        }

        #[test]
        fn a_plan_without_enabled_curves_still_hands_back_what_a_crashed_worker_left() {
            let (access, handles) = crashed_replay_access();
            let mut machine = fake_machine();
            machine.fan_access = Some(access);
            let mut output = Vec::new();
            run(move || machine, Cursor::new(plan_bytes(false)), &mut output).unwrap();

            let writes = handles.fan_writes();
            assert_eq!(
                writes.last(),
                Some(&(0x102, BIOS_MODE)),
                "(recovery): expected the stored BIOS mode written back | received: {writes:?}"
            );
            assert_eq!(handles.stored_channels(), Vec::<String>::new());
            let reports = fan_frames(output);
            assert_eq!(reports.len(), 1, "{reports:?}");
            assert_eq!(reports[0][0].channel, "board.pwm1");
            assert_eq!(reports[0][0].phase, FanPhase::Bios);
        }

        /// A request stream the test feeds while the worker runs.
        struct FedReader {
            chunks: std::sync::mpsc::Receiver<Vec<u8>>,
            pending: VecDeque<u8>,
        }

        impl Read for FedReader {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                if self.pending.is_empty() {
                    match self.chunks.recv() {
                        Ok(chunk) => self.pending.extend(chunk),
                        // The sender is gone: the input ended.
                        Err(_) => return Ok(0),
                    }
                }
                match (self.pending.pop_front(), buffer.first_mut()) {
                    (Some(byte), Some(slot)) => {
                        *slot = byte;
                        Ok(1)
                    }
                    _ => Ok(0),
                }
            }
        }

        /// Frames the worker wrote, readable while it still runs. Each frame
        /// is one write, and each write is announced on a channel so that a
        /// test waits for a frame instead of polling for it.
        #[derive(Clone)]
        struct SharedFrames {
            bytes: Arc<Mutex<Vec<u8>>>,
            written: Sender<()>,
        }

        impl SharedFrames {
            fn new() -> (Self, Receiver<()>) {
                let (written, announced) = mpsc::channel();
                (Self { bytes: Arc::default(), written }, announced)
            }

            fn bytes(&self) -> Vec<u8> {
                // A poisoned lock only means another thread panicked; the
                // buffer is a plain byte vector and stays usable.
                self.bytes.lock().unwrap_or_else(PoisonError::into_inner).clone()
            }
        }

        impl Write for SharedFrames {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.bytes.lock().unwrap_or_else(PoisonError::into_inner).extend_from_slice(bytes);
                // The test may have stopped listening; the bytes are kept.
                let _ = self.written.send(());
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        /// How long a test waits for something the worker does within
        /// milliseconds before it calls it lost.
        const PATIENCE: Duration = Duration::from_secs(10);

        #[test]
        fn a_stalled_service_does_not_stall_the_curve_and_a_closed_pipe_restores() {
            let (machine, handles) = replay_machine(45.0);
            let (feed, chunks) = mpsc::channel();
            let (frames, written) = SharedFrames::new();
            let worker = {
                let frames = frames.clone();
                std::thread::spawn(move || {
                    run_every(
                        move || machine,
                        FedReader { chunks, pending: VecDeque::new() },
                        frames,
                        Duration::from_millis(10),
                    )
                })
            };
            // One plan and then silence: the worker steps by itself, and the
            // frame that says the fan is under control is the proof.
            feed.send(plan_bytes(true)).unwrap();
            while !fan_frames(frames.bytes())
                .iter()
                .any(|report| report[0].phase == FanPhase::Manual)
            {
                if let Err(error) = written.recv_timeout(PATIENCE) {
                    panic!(
                        "(self step): expected a frame with the manual phase without a sample \
                         request | received: {error} after {PATIENCE:?}, fan writes {:?}",
                        handles.fan_writes()
                    );
                }
            }
            // The write to the fan came before the frame that reports it.
            assert!(
                handles.fan_writes().contains(&(0x109, 102)),
                "(self step): expected 40 % of 255 written | received: {:?}",
                handles.fan_writes()
            );
            // The service dies: its end of the pipe closes.
            drop(feed);
            worker.join().unwrap().unwrap();
            let writes = handles.fan_writes();
            assert_eq!(writes.last(), Some(&(0x102, BIOS_MODE)), "{writes:?}");
        }

        /// A provider that tells the test each time it was read: the hub's
        /// calls, counted without polling.
        struct ReadNotifyingProvider {
            inner: FakeProvider,
            read: Sender<()>,
        }

        impl Provider for ReadNotifyingProvider {
            fn sensors(&self) -> Vec<syspilot_hw::SensorSpec> {
                self.inner.sensors()
            }

            fn sample(&mut self, out: &mut Vec<Option<f64>>) {
                self.inner.sample(out);
                // The test may have stopped listening.
                let _ = self.read.send(());
            }

            fn period_secs(&self) -> u32 {
                self.inner.period_secs()
            }
        }

        #[test]
        fn a_stalled_service_does_not_halve_how_often_the_two_second_providers_are_read() {
            let (mut machine, _handles) = replay_machine(45.0);
            let (read, reads) = mpsc::channel();
            let every_second = FakeProvider::temperatures(&[(CPU, Some(45.0))]);
            let every_second_taken = every_second.samples_taken.clone();
            let mut every_two = FakeProvider::temperatures(&[("board.temp2", Some(30.0))]);
            every_two.period_secs = 2;
            let every_two_taken = every_two.samples_taken.clone();
            machine.providers = vec![
                Box::new(ReadNotifyingProvider { inner: every_second, read }),
                Box::new(every_two),
            ];
            let (feed, chunks) = mpsc::channel();
            let worker = std::thread::spawn(move || {
                run_every(
                    move || machine,
                    FedReader { chunks, pending: VecDeque::new() },
                    SharedFrames::new().0,
                    Duration::from_millis(5),
                )
            });
            // A plan and then silence: every read of the hub is a self-step.
            feed.send(plan_bytes(true)).unwrap();
            for step in 1..=6 {
                if let Err(error) = reads.recv_timeout(PATIENCE) {
                    panic!(
                        "(self step {step}): expected the hub to be read without a sample \
                         request | received: {error} after {PATIENCE:?}"
                    );
                }
            }
            drop(feed);
            worker.join().unwrap().unwrap();

            // Both providers are read inside one `sample_after`, so the counts
            // are settled once the worker has ended.
            let steps = every_second_taken.load(Ordering::Relaxed);
            let taken = every_two_taken.load(Ordering::Relaxed);
            assert!(steps >= 6, "(self steps): expected at least 6 | received: {steps}");
            assert_eq!(
                taken, steps,
                "(reads of a 2 s provider over {steps} self steps of 2 s): expected one per step \
                 | received: {taken}"
            );
        }
    }

    #[test]
    fn the_seconds_between_two_reads_are_whole_and_at_least_one() {
        let start = Instant::now();
        let cases = [
            (None, Duration::ZERO, 1, "the first read"),
            (Some(start), Duration::from_millis(20), 1, "a request that came at once"),
            (Some(start), Duration::from_millis(990), 1, "a second less a little"),
            (Some(start), Duration::from_millis(1_400), 1, "a second and a little"),
            (Some(start), Duration::from_millis(1_500), 2, "a second and a half"),
            (Some(start), Duration::from_millis(5_010), 5, "a log interval of 5 s"),
            (Some(start), Duration::from_secs(3_600), 3_600, "an hour, the sleep of a machine"),
        ];
        for (last, after, expected, what) in cases {
            assert_eq!(
                seconds_between(last, start + after),
                expected,
                "(seconds for {what}, {after:?} after the last read): expected {expected}"
            );
        }
        let earlier = start - Duration::from_secs(1);
        assert_eq!(
            seconds_between(Some(start), earlier),
            1,
            "(a clock that reads before the last read): expected the least, 1"
        );
    }

    /// The service samples once per log interval when only the log reads. A
    /// worker that counted a tick per request read a 2 s provider on every
    /// other request, which at that pace is a reading every 4 s.
    #[test]
    fn requests_further_apart_than_a_second_do_not_slow_the_slower_providers() {
        let mut every_two = FakeProvider::temperatures(&[("board.temp2", Some(30.0))]);
        every_two.period_secs = 2;
        let taken = every_two.samples_taken.clone();
        let machine = Machine { providers: vec![Box::new(every_two)], ..fake_machine() };
        // Each request is read 1.6 s after the one before, which is 2 s of
        // the hub's ticks: the clock says so without a wait.
        let start = Instant::now();
        let calls = std::sync::atomic::AtomicU32::new(0);
        let clock = || {
            let call = calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            start + Duration::from_millis(1_600) * call
        };
        let requests = Cursor::new(vec![SAMPLE_REQUEST; 3]);
        run_clocked(move || machine, requests, Vec::new(), STEP_INTERVAL, clock).unwrap();
        assert_eq!(
            taken.load(std::sync::atomic::Ordering::Relaxed),
            3,
            "(reads of a 2 s provider for 3 requests 1.6 s apart): expected one per request"
        );
    }

    #[test]
    fn a_plan_that_does_not_decode_ends_the_worker_instead_of_guessing() {
        let mut wire = vec![FANS_REQUEST];
        wire.extend(3u32.to_le_bytes());
        wire.extend([0xFF, 0xFF, 0xFF]);
        wire.push(SAMPLE_REQUEST);
        let mut output = Vec::new();
        run(fake_machine, Cursor::new(wire), &mut output).unwrap();
        let mut frames = Cursor::new(output);
        assert!(matches!(read_frame(&mut frames).unwrap(), WorkerFrame::Probed(_)));
        assert_no_more_frames(&mut frames, "worker after a plan that did not decode");
    }
}
