//! Optional recording of sensor values to CSV.
//!
//! Rows are buffered in memory and written out once a minute, so logging
//! does not turn into a disk write per sample. Files rotate by size and old
//! ones are pruned.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use syspilot_proto::profile::LoggingConfig;
use syspilot_proto::sensor::SensorList;

/// Seconds between flushes of the in-memory buffer.
const FLUSH_INTERVAL_SECS: u64 = 60;
const BUFFER_BYTES: usize = 64 * 1024;
const FILE_PREFIX: &str = "sensors-";
const FILE_SUFFIX: &str = ".csv";
/// Logs of one second the service keeps apart before it gives up.
const MAX_SAME_SECOND_LOGS: u32 = 1000;

/// An open log file.
struct OpenLog {
    writer: BufWriter<File>,
    bytes: u64,
    /// Sensor IDs of the columns, in order.
    columns: Vec<u32>,
    /// Sensor set the columns belong to.
    generation: u32,
    last_flush_unix: u64,
}

/// Writes sensor rows according to a [`LoggingConfig`].
pub struct SensorLogger {
    config: LoggingConfig,
    directory: PathBuf,
    log: Option<OpenLog>,
    /// When the last row's sample was scheduled, on the monotonic clock.
    last_row_at: Option<Instant>,
}

/// Converts seconds since the Unix epoch to a UTC calendar date and time.
/// (Howard Hinnant's `civil_from_days`.)
fn civil(unix_secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (unix_secs / 86_400) as i64;
    let seconds = (unix_secs % 86_400) as u32;
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_index + 2) / 5 + 1) as u32;
    let month = (if month_index < 10 { month_index + 3 } else { month_index - 9 }) as u32;
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day, seconds / 3600, seconds / 60 % 60, seconds % 60)
}

/// ISO 8601 UTC timestamp, e.g. `2026-11-23T14:39:05Z`.
pub fn iso_timestamp(unix_secs: u64) -> String {
    let (year, month, day, hour, minute, second) = civil(unix_secs);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// The name of the log started at `unix_secs`. `copy` is 0 for the plain
/// name and counts up when a file of that name exists already.
fn file_name(unix_secs: u64, copy: u32) -> String {
    let (year, month, day, hour, minute, second) = civil(unix_secs);
    let stamp = format!("{year:04}{month:02}{day:02}-{hour:02}{minute:02}{second:02}");
    match copy {
        0 => format!("{FILE_PREFIX}{stamp}{FILE_SUFFIX}"),
        copy => format!("{FILE_PREFIX}{stamp}-{copy}{FILE_SUFFIX}"),
    }
}

/// Creates a new log file for `unix_secs` in `directory` and returns it with
/// its path. A name is one second wide and the service steps the clock back
/// when it corrects the time, so the plain name can belong to an older log:
/// that one is never opened for writing, the next free `-<copy>` name is used.
fn create_log(directory: &Path, unix_secs: u64) -> io::Result<(File, PathBuf)> {
    for copy in 0..MAX_SAME_SECOND_LOGS {
        let path = directory.join(file_name(unix_secs, copy));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            created => return created.map(|file| (file, path)),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!(
            "(sensor log name): expected a free name for second {unix_secs} | received: {MAX_SAME_SECOND_LOGS} files of that second"
        ),
    ))
}

/// Whether `interval` seconds have passed since `last`, both wall-clock
/// times. A clock set back, as the service itself does when it corrects
/// the time, counts as passed: waiting for the clock to catch up with
/// `last` again would leave the buffered rows unwritten for as long as the
/// correction was.
fn has_passed(now: u64, last: u64, interval: u64) -> bool {
    now < last || now >= last.saturating_add(interval)
}

/// Appends a value to `out` compactly: integers without a fraction,
/// everything else with up to three decimals. A value that is not finite
/// appends nothing. Only what this call wrote is trimmed.
fn format_value(value: f64, out: &mut String) {
    use std::fmt::Write as _;
    if !value.is_finite() {
        return;
    }
    let start = out.len();
    let _ = write!(out, "{value:.3}");
    if out[start..].contains('.') {
        let trimmed = start + out[start..].trim_end_matches('0').trim_end_matches('.').len();
        out.truncate(trimmed);
    }
}

/// Quotes a CSV field when it contains a separator, quote or line break.
fn csv_field(text: &str) -> String {
    if text.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text.to_owned()
    }
}

impl SensorLogger {
    /// A logger writing to `directory`.
    pub fn new(directory: PathBuf, config: LoggingConfig) -> Self {
        Self { config, directory, log: None, last_row_at: None }
    }

    /// Replaces the settings. The current file is closed so that a changed
    /// sensor selection starts a file with a matching header.
    pub fn configure(&mut self, config: LoggingConfig) {
        if config != self.config {
            self.close();
            self.config = config;
        }
    }

    /// Whether logging is on. While it is, the logger counts as a
    /// subscriber: the service keeps sampling.
    pub fn is_enabled(&self) -> bool {
        self.config.enabled
    }

    /// The time between two rows, while logging is on.
    pub fn interval(&self) -> Option<Duration> {
        self.config.enabled.then(|| Duration::from_secs(u64::from(self.config.interval_secs)))
    }

    /// Offers the latest sample. Writes a row when one is due.
    ///
    /// `at` is the instant the service scheduled the sample for, on its own
    /// monotonic clock, and decides whether a row is due; `unix_secs` is the
    /// wall-clock time the row is stamped with and decides nothing about
    /// rows. The service may sample once per interval, so the time a read
    /// took, or a step of the wall clock, must not decide which sample
    /// brings the row: it would be missed and the next row would come a whole
    /// interval later. Samples on the grid are exactly one period apart.
    pub fn record(
        &mut self,
        at: Instant,
        unix_secs: u64,
        sensors: &SensorList,
        values: &[Option<f64>],
    ) -> io::Result<()> {
        if !self.config.enabled {
            return Ok(());
        }
        let interval = Duration::from_secs(u64::from(self.config.interval_secs));
        let due =
            self.last_row_at.is_none_or(|last| at.saturating_duration_since(last) >= interval);
        if !due {
            return Ok(());
        }
        let limit = u64::from(self.config.max_file_kib) * 1024;
        let reusable = self
            .log
            .as_ref()
            .is_some_and(|log| log.generation == sensors.generation && log.bytes < limit);
        if !reusable {
            self.close();
            self.log = Some(self.open(unix_secs, sensors)?);
        }
        let Some(log) = self.log.as_mut() else { return Ok(()) };

        let mut row = iso_timestamp(unix_secs);
        for id in &log.columns {
            row.push(',');
            if let Some(Some(value)) = values.get(*id as usize) {
                format_value(*value, &mut row);
            }
        }
        row.push('\n');
        log.writer.write_all(row.as_bytes())?;
        log.bytes += row.len() as u64;
        self.last_row_at = Some(at);
        if has_passed(unix_secs, log.last_flush_unix, FLUSH_INTERVAL_SECS) {
            log.writer.flush()?;
            log.last_flush_unix = unix_secs;
        }
        Ok(())
    }

    /// Flushes and closes the current file.
    pub fn close(&mut self) {
        if let Some(mut log) = self.log.take() {
            let _ = log.writer.flush();
        }
    }

    fn open(&self, unix_secs: u64, sensors: &SensorList) -> io::Result<OpenLog> {
        let selected: Vec<_> = sensors
            .sensors
            .iter()
            .filter(|sensor| {
                self.config.sensors.is_empty() || self.config.sensors.contains(&sensor.key)
            })
            .collect();
        let (file, path) = create_log(&self.directory, unix_secs)?;
        let mut writer = BufWriter::with_capacity(BUFFER_BYTES, file);
        let mut header = String::from("time");
        for sensor in &selected {
            header.push(',');
            header.push_str(&csv_field(&sensor.key));
        }
        header.push('\n');
        writer.write_all(header.as_bytes())?;
        prune(&self.directory, self.config.keep_files as usize, &path);
        Ok(OpenLog {
            writer,
            bytes: header.len() as u64,
            columns: selected.iter().map(|sensor| sensor.id).collect(),
            generation: sensors.generation,
            last_flush_unix: unix_secs,
        })
    }
}

impl Drop for SensorLogger {
    fn drop(&mut self) {
        self.close();
    }
}

/// Deletes the oldest log files so that at most `keep` remain, `newest`
/// among them. Names sort by the wall-clock second a log was started in, so
/// after a step back of the clock the order is only as good as the clock;
/// the file just opened is kept whatever its name sorts as.
fn prune(directory: &Path, keep: usize, newest: &Path) {
    let Ok(entries) = fs::read_dir(directory) else { return };
    let mut logs: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path != newest)
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(FILE_PREFIX) && name.ends_with(FILE_SUFFIX))
        })
        .collect();
    logs.sort();
    let excess = (logs.len() + 1).saturating_sub(keep).min(logs.len());
    for path in &logs[..excess] {
        let _ = fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;
    use syspilot_proto::sensor::{DeviceClass, DeviceInfo, SensorInfo, SensorKind};

    /// 2026-11-23T14:39:05Z.
    const T0: u64 = 1_795_444_745;

    /// A log directory of a test, with the reads the tests make of it.
    struct LogDir(TempDir);

    impl LogDir {
        fn new(tag: &str) -> Self {
            Self(TempDir::created("logger", tag))
        }

        fn path(&self) -> &Path {
            self.0.path()
        }

        fn files(&self) -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(self.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }

        fn read(&self, name: &str) -> String {
            fs::read_to_string(self.path().join(name)).unwrap()
        }
    }

    fn sensors(generation: u32, keys: &[&str]) -> SensorList {
        SensorList {
            generation,
            devices: vec![DeviceInfo { name: "Fake".into(), class: DeviceClass::Cpu }],
            sensors: keys
                .iter()
                .enumerate()
                .map(|(id, key)| SensorInfo {
                    id: id as u32,
                    device: 0,
                    key: (*key).into(),
                    label: (*key).into(),
                    kind: SensorKind::Temperature,
                    driver: false,
                })
                .collect(),
        }
    }

    fn enabled(interval_secs: u32) -> LoggingConfig {
        LoggingConfig { enabled: true, interval_secs, ..LoggingConfig::default() }
    }

    /// The instant a test measures its samples from.
    static START: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);

    /// `secs` seconds after [`START`], on the service's own clock.
    fn at(secs: u64) -> Instant {
        *START + Duration::from_secs(secs)
    }

    #[test]
    fn the_interval_is_known_only_while_logging_is_on() {
        let dir = LogDir::new("interval");
        let mut logger = SensorLogger::new(dir.path().to_owned(), LoggingConfig::default());
        assert_eq!(logger.interval(), None, "(interval while logging is off)");
        logger.configure(enabled(30));
        assert_eq!(
            logger.interval(),
            Some(Duration::from_secs(30)),
            "(interval while logging is on): expected the configured 30 s"
        );
    }

    /// How many rows a logger at `interval_secs` writes for samples that the
    /// service took on its own clock `.0` ms after the first, and that the wall
    /// clock read `.1` ms after it. The two differ by the time a read takes
    /// and by clock steps.
    fn rows_written(interval_secs: u32, samples: &[(u64, u64)]) -> usize {
        let dir = LogDir::new("jitter");
        let mut logger = SensorLogger::new(dir.path().to_owned(), enabled(interval_secs));
        let list = sensors(1, &["cpu.temp"]);
        for &(monotonic_ms, wall_ms) in samples {
            let at = *START + Duration::from_millis(monotonic_ms);
            logger.record(at, (T0 * 1000 + wall_ms) / 1000, &list, &[Some(1.0)]).unwrap();
        }
        logger.close();
        dir.read(&dir.files()[0]).lines().count() - 1
    }

    /// Logging alone at 5 s: the service samples on a grid 5 s apart, and a
    /// read of 400 ms followed by one of 50 ms puts the wall times 4.65 s
    /// apart. The row waited another 5 s.
    #[test]
    fn a_sample_whose_read_was_400_ms_faster_than_the_last_still_writes_its_row() {
        let rows = rows_written(5, &[(0, 400), (5_000, 5_050), (10_000, 10_100)]);
        assert_eq!(
            rows, 3,
            "(rows for 3 samples on a 5 s grid, one read 350 ms faster): expected 3"
        );
    }

    /// The service corrects the clock itself: a step back of 300 ms between
    /// two samples must not cost a row.
    #[test]
    fn a_wall_clock_stepped_back_300_ms_between_samples_keeps_the_row() {
        let rows = rows_written(5, &[(0, 0), (5_000, 4_700), (10_000, 9_700)]);
        assert_eq!(
            rows, 3,
            "(rows for 3 samples on a 5 s grid, clock stepped back 300 ms): expected 3"
        );
    }

    #[test]
    fn at_a_second_of_pace_a_wall_clock_that_jitters_still_gives_a_row_per_second() {
        let samples: Vec<(u64, u64)> =
            (0..6).map(|n| (n * 1_000, n * 1_000 + if n % 2 == 1 { 300 } else { 0 })).collect();
        assert_eq!(
            rows_written(1, &samples),
            6,
            "(rows for 6 samples a second apart at a 1 s interval, wall times 700 and 1300 ms apart): expected 6"
        );
    }

    /// Samples every second at a 5 s interval, whose wall clock runs 0.8 s
    /// ahead at the fifth and the tenth: no row comes before 5 s of the
    /// service's own time.
    #[test]
    fn a_wall_clock_that_runs_ahead_never_gives_two_rows_in_one_interval() {
        let ahead = |n: u64| if n == 4 || n == 9 { 800 } else { 0 };
        let samples: Vec<(u64, u64)> = (0..10).map(|n| (n * 1_000, n * 1_000 + ahead(n))).collect();
        assert_eq!(
            rows_written(5, &samples),
            2,
            "(rows for 10 samples a second apart at a 5 s interval, two wall times 800 ms ahead): expected rows at 0 and 5 s"
        );
    }

    #[test]
    fn timestamps_are_utc_iso_8601() {
        assert_eq!(iso_timestamp(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso_timestamp(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(iso_timestamp(T0), "2026-11-23T14:39:05Z");
        assert_eq!(file_name(T0, 0), "sensors-20261123-143905.csv");
        assert_eq!(file_name(T0, 2), "sensors-20261123-143905-2.csv");
    }

    /// The service steps the clock back when it corrects the time, so a new
    /// log can be started in a second that has a log already. That log is an
    /// older recording and stays as it is.
    #[test]
    fn a_new_log_in_the_second_of_an_older_one_leaves_the_older_one_intact() {
        let dir = LogDir::new("same-second");
        let older = "time,cpu.temp\n2026-11-23T14:39:05Z,40\n";
        fs::write(dir.path().join(file_name(T0, 0)), older).unwrap();
        let mut logger = SensorLogger::new(dir.path().to_owned(), enabled(1));
        logger.record(at(0), T0, &sensors(1, &["cpu.temp"]), &[Some(41.0)]).unwrap();
        logger.close();
        assert_eq!(
            dir.read(&file_name(T0, 0)),
            older,
            "(log of an earlier run in the same second): expected its content untouched"
        );
        assert_eq!(
            dir.read(&file_name(T0, 1)),
            "time,cpu.temp\n2026-11-23T14:39:05Z,41\n",
            "(new log in the same second): expected the next free name, `-1`"
        );
    }

    /// A clock stepped back gives the new log a name that sorts before the
    /// older logs: pruning must still drop an old one and keep the new one.
    #[test]
    fn pruning_keeps_the_log_just_opened_when_its_name_sorts_first() {
        let dir = LogDir::new("prune-newest");
        for later in [100, 200] {
            fs::write(dir.path().join(file_name(T0 + later, 0)), "time\n").unwrap();
        }
        let config = LoggingConfig { keep_files: 2, ..enabled(1) };
        let mut logger = SensorLogger::new(dir.path().to_owned(), config);
        logger.record(at(0), T0, &sensors(1, &["a"]), &[Some(1.0)]).unwrap();
        logger.close();
        assert_eq!(
            dir.files(),
            [file_name(T0, 0), file_name(T0 + 200, 0)],
            "(logs after a start with the clock behind two kept logs, keep 2): expected the new one and the later of the old"
        );
    }

    #[test]
    fn a_second_with_every_name_taken_is_an_error_naming_the_second() {
        let dir = LogDir::new("names-taken");
        for copy in 0..MAX_SAME_SECOND_LOGS {
            fs::write(dir.path().join(file_name(T0, copy)), "time\n").unwrap();
        }
        let error = create_log(dir.path(), T0).unwrap_err();
        assert!(
            error.to_string().contains("(sensor log name): expected a free name"),
            "(error with every name of a second taken): expected the named error | received: {error}"
        );
    }

    #[test]
    fn values_are_written_compactly() {
        let format = |value: f64| {
            let mut out = String::new();
            format_value(value, &mut out);
            out
        };
        assert_eq!(format(42.0), "42");
        assert_eq!(format(41.5), "41.5");
        assert_eq!(format(0.1234567), "0.123");
        assert_eq!(format(1200.0), "1200");
        assert_eq!(format(f64::NAN), "");
    }

    #[test]
    fn a_value_is_appended_and_only_what_it_wrote_is_trimmed() {
        let mut row = String::from("0.50,");
        format_value(10.0, &mut row);
        assert_eq!(row, "0.50,10", "(10.0 after text with a fraction): expected the text kept");
        format_value(f64::INFINITY, &mut row);
        assert_eq!(row, "0.50,10", "(infinity): expected nothing appended");
    }

    #[test]
    fn fields_with_separators_are_quoted() {
        assert_eq!(csv_field("cpu.temp"), "cpu.temp");
        assert_eq!(csv_field("a,b"), "\"a,b\"");
        assert_eq!(csv_field("say \"hi\""), "\"say \"\"hi\"\"\"");
    }

    #[test]
    fn an_interval_has_passed_at_its_end_or_when_the_clock_went_back() {
        assert!(!has_passed(T0, T0, 5), "(same second)");
        assert!(!has_passed(T0 + 4, T0, 5), "(one second short)");
        assert!(has_passed(T0 + 5, T0, 5), "(at the end)");
        assert!(has_passed(T0 - 1, T0, 5), "(clock set back)");
        assert!(has_passed(T0, T0, 0), "(no interval)");
        assert!(!has_passed(u64::MAX - 1, u64::MAX - 1, 5), "(end past the largest time)");
    }

    /// A clock corrected backwards by an hour left the log without rows,
    /// and what was buffered unwritten, until it had caught up.
    #[test]
    fn rows_go_on_and_reach_the_file_after_the_clock_is_set_back() {
        let dir = LogDir::new("clock-back");
        let mut logger = SensorLogger::new(dir.path().to_owned(), enabled(5));
        let list = sensors(1, &["cpu.temp"]);
        logger.record(at(0), T0, &list, &[Some(40.0)]).unwrap();
        logger.record(at(5), T0 - 3600, &list, &[Some(41.0)]).unwrap();
        logger.record(at(6), T0 - 3599, &list, &[Some(42.0)]).unwrap();
        // Not closed: the row after the correction was flushed with it.
        assert_eq!(
            dir.read("sensors-20261123-143905.csv"),
            "time,cpu.temp
2026-11-23T14:39:05Z,40
2026-11-23T13:39:05Z,41
",
            "(clock set back an hour): expected the row of the next interval, flushed, and none a second later"
        );
    }

    #[test]
    fn disabled_logger_writes_nothing() {
        let dir = LogDir::new("disabled");
        let mut logger = SensorLogger::new(dir.path().to_owned(), LoggingConfig::default());
        logger.record(at(0), T0, &sensors(1, &["a"]), &[Some(1.0)]).unwrap();
        assert!(dir.files().is_empty());
        assert!(!logger.is_enabled());
    }

    #[test]
    fn rows_follow_the_interval_and_missing_readings_stay_empty() {
        let dir = LogDir::new("rows");
        let mut logger = SensorLogger::new(dir.path().to_owned(), enabled(5));
        let list = sensors(1, &["cpu.temp", "gpu.temp"]);
        for second in 0..11 {
            let values = [Some(40.0 + second as f64), (second != 5).then_some(60.5)];
            logger.record(at(second), T0 + second, &list, &values).unwrap();
        }
        logger.close();
        assert_eq!(dir.files(), ["sensors-20261123-143905.csv"]);
        assert_eq!(
            dir.read("sensors-20261123-143905.csv"),
            "time,cpu.temp,gpu.temp\n\
             2026-11-23T14:39:05Z,40,60.5\n\
             2026-11-23T14:39:10Z,45,\n\
             2026-11-23T14:39:15Z,50,60.5\n"
        );
    }

    /// Each value is trimmed on its own, also when it follows one with a
    /// fraction in the same row, and a value that is not finite is empty.
    #[test]
    fn a_row_trims_each_value_alone_and_leaves_non_finite_ones_empty() {
        let dir = LogDir::new("trimming");
        let mut logger = SensorLogger::new(dir.path().to_owned(), enabled(1));
        let list = sensors(1, &["a", "b", "c", "d", "e", "f", "g"]);
        let values = [
            Some(41.5),
            Some(42.0),
            Some(f64::NAN),
            Some(f64::INFINITY),
            Some(-0.0004),
            Some(1200.0),
            Some(0.1234567),
        ];
        logger.record(at(0), T0, &list, &values).unwrap();
        logger.close();
        assert_eq!(
            dir.read(&dir.files()[0]),
            "time,a,b,c,d,e,f,g\n2026-11-23T14:39:05Z,41.5,42,,,-0,1200,0.123\n",
            "(row of fractional, whole, non-finite and tiny values): expected each trimmed alone"
        );
    }

    #[test]
    fn only_selected_sensors_are_logged() {
        let dir = LogDir::new("selection");
        let config = LoggingConfig { sensors: vec!["b".into()], ..enabled(1) };
        let mut logger = SensorLogger::new(dir.path().to_owned(), config);
        logger
            .record(at(0), T0, &sensors(1, &["a", "b", "c"]), &[Some(1.0), Some(2.0), Some(3.0)])
            .unwrap();
        logger.close();
        assert_eq!(dir.read(&dir.files()[0]), "time,b\n2026-11-23T14:39:05Z,2\n");
    }

    #[test]
    fn a_new_sensor_set_starts_a_new_file() {
        let dir = LogDir::new("generation");
        let mut logger = SensorLogger::new(dir.path().to_owned(), enabled(1));
        logger.record(at(0), T0, &sensors(1, &["a"]), &[Some(1.0)]).unwrap();
        logger.record(at(1), T0 + 1, &sensors(2, &["a", "b"]), &[Some(1.0), Some(2.0)]).unwrap();
        logger.close();
        let files = dir.files();
        assert_eq!(files.len(), 2);
        assert!(dir.read(&files[1]).starts_with("time,a,b\n"));
    }

    #[test]
    fn files_rotate_by_size_and_old_ones_are_pruned() {
        let dir = LogDir::new("rotation");
        // The smallest allowed size, and room for two files.
        let config = LoggingConfig { max_file_kib: 64, keep_files: 2, ..enabled(1) };
        let mut logger = SensorLogger::new(dir.path().to_owned(), config);
        let keys: Vec<String> = (0..200).map(|index| format!("sensor{index}.temp")).collect();
        let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
        let list = sensors(1, &keys);
        let values = vec![Some(123.456); 200];
        // Each row is about 1.6 KiB, so 64 KiB fills in about 40 rows.
        for second in 0..200 {
            logger.record(at(second), T0 + second, &list, &values).unwrap();
        }
        logger.close();
        let files = dir.files();
        assert_eq!(files.len(), 2, "expected the newest two files | received: {files:?}");
        for name in &files {
            let size = fs::metadata(dir.path().join(name)).unwrap().len();
            assert!(size < 70 * 1024, "{name} grew to {size} bytes");
        }
    }

    #[test]
    fn reconfiguring_closes_the_file_and_applies_the_new_settings() {
        let dir = LogDir::new("reconfigure");
        let mut logger = SensorLogger::new(dir.path().to_owned(), enabled(1));
        logger.record(at(0), T0, &sensors(1, &["a"]), &[Some(1.0)]).unwrap();
        logger.configure(LoggingConfig::default());
        assert!(!logger.is_enabled());
        logger.record(at(1), T0 + 1, &sensors(1, &["a"]), &[Some(1.0)]).unwrap();
        assert_eq!(dir.read(&dir.files()[0]).lines().count(), 2, "header and one row, flushed");
    }
}
