//! The durable store of the BIOS registers a channel had before SysPilot
//! first wrote to it. Compiled only with the `fan-control` cargo feature.
//!
//! The controller saves the original before its first write and clears it
//! once the restore is confirmed. This file is what a restart after a crash
//! or a power cut finds: without it the only copy of the BIOS mode would die
//! with the process and the channel would stay in manual mode at whatever
//! duty it held (docs/research/fan-control.md, rule 5).
//!
//! One TOML file in a directory the caller names, holding one entry per
//! channel. Every change is written to a temporary file, flushed to disk and
//! renamed over the old one, so a power cut leaves the old file or the new
//! one and never half of either. A file that does not parse is an error and
//! is never overwritten: the controller then takes no control of a channel it
//! cannot be sure to give back.
//!
//! Each record carries the [`BootId`] it was saved in. The registers are what
//! the BIOS had set up in that boot; the next boot has the BIOS program the
//! chip again, and the user may have changed the header's mode in its setup, so
//! handing the old registers back would overwrite the new state. A record of
//! an earlier boot is therefore not there for the store's callers: it is not
//! loaded or listed, and the next write leaves it out of the file (decision
//! 48). A record is also old when the machine slept or hibernated after it was
//! saved, which is how a Fast Startup boot and a resume from hibernation show
//! (the System process survives both): the record carries the total time asleep
//! at its save and the store compares it with the one it opens with
//! ([`BootId::is_after`]). A record with no boot, from a file an earlier build
//! wrote or from a store that could not read the boot, is kept and handed back
//! as before, and so is one with no sleep reading: an
//! old record restored by mistake gives the channel to an automatic mode,
//! which keeps the fan cooled, while one dropped by mistake leaves a channel
//! in manual mode at a duty nobody follows.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

#[cfg(test)]
use super::boot::FakeBootClocks;
use super::boot::{BootClocks, BootId, SystemBootClocks};
use super::failsafe::{ControlSnapshot, OriginalStore, StoreError};

/// The file's name inside the store's directory.
pub const STORE_FILE_NAME: &str = "fan-originals.toml";

#[derive(Debug, Default, Serialize, Deserialize)]
struct Records {
    /// Channel id to its record.
    #[serde(default)]
    channel: BTreeMap<String, Record>,
}

/// One channel's record: the registers, and the boot they were saved in.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(from = "RecordOnDisk")]
struct Record {
    /// [`BootId::raw`] of the boot the registers were saved in; `None` when
    /// that was not known.
    #[serde(skip_serializing_if = "Option::is_none")]
    boot: Option<i64>,
    /// [`BootId::asleep`] when the record was saved; `None` when that was not
    /// known, or in a file an earlier build wrote.
    #[serde(skip_serializing_if = "Option::is_none")]
    asleep: Option<i64>,
    /// The `(register address, value)` pairs, in restore order.
    registers: Vec<(u16, u8)>,
}

/// What a file may hold for a channel: a table with the boot, or, in a file
/// an earlier build wrote, the registers alone (`pwm1 = [[265, 102], ...]`).
#[derive(Deserialize)]
#[serde(untagged)]
enum RecordOnDisk {
    Bare(Vec<(u16, u8)>),
    Table {
        #[serde(default)]
        boot: Option<i64>,
        #[serde(default)]
        asleep: Option<i64>,
        registers: Vec<(u16, u8)>,
    },
}

impl From<RecordOnDisk> for Record {
    fn from(on_disk: RecordOnDisk) -> Self {
        match on_disk {
            RecordOnDisk::Bare(registers) => Self { boot: None, asleep: None, registers },
            RecordOnDisk::Table { boot, asleep, registers } => Self { boot, asleep, registers },
        }
    }
}

impl Record {
    /// Whether the record was saved before a power-on that `current` follows:
    /// in another boot, or before the machine slept. One with no boot or no
    /// sleep reading, and any record while `current` is unknown, can't be told
    /// from this boot's, so it is not from an earlier one.
    fn is_from_earlier_boot(&self, current: Option<BootId>) -> bool {
        current.is_some_and(|now| now.is_after(self.boot, self.asleep))
    }
}

/// An [`OriginalStore`] in a file.
#[derive(Debug, Clone)]
pub struct FileOriginalStore {
    path: PathBuf,
    /// Where the boot is read from, when the store opens and at each save.
    clocks: Arc<dyn BootClocks>,
    /// The boot this store keeps its records from: the one it opened in. A
    /// record this store saves is stamped with a fresh reading instead, so a
    /// sleep after the open doesn't make it look old to a later restart.
    boot: Option<BootId>,
}

impl FileOriginalStore {
    /// A store that keeps its file in `directory`, which must exist, and
    /// records of the boot this machine is in ([`BootId::current`]). The
    /// directory is not created: the service creates its data directory with
    /// the owner and permissions the security model requires.
    pub fn in_directory(directory: &Path) -> Result<Self, StoreError> {
        Self::in_directory_with_clocks(directory, Arc::new(SystemBootClocks))
    }

    /// [`FileOriginalStore::in_directory`] for a store that reads the boot from
    /// `clocks`. A record saved before a power-on that came after it is not
    /// handed out, and a record with no boot always is.
    pub fn in_directory_with_clocks(
        directory: &Path,
        clocks: Arc<dyn BootClocks>,
    ) -> Result<Self, StoreError> {
        let boot = BootId::read(&*clocks);
        if !directory.is_dir() {
            // `StoreError` already says what was expected: a record that can
            // be read and written.
            return Err(StoreError(format!(
                "the directory {} does not exist",
                directory.display()
            )));
        }
        Ok(Self { path: directory.join(STORE_FILE_NAME), clocks, boot })
    }

    fn failure(&self, what: &str, error: impl std::fmt::Display) -> StoreError {
        StoreError(format!("{what} {}: {error}", self.path.display()))
    }

    /// The records of this boot (and those of no known boot). A record of an
    /// earlier one is left out, so the write that follows a read drops it
    /// from the file.
    fn read(&self) -> Result<Records, StoreError> {
        let mut records = match fs::read_to_string(&self.path) {
            Ok(text) => {
                toml::from_str(&text).map_err(|error| self.failure("could not parse", error))?
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Records::default(),
            Err(error) => return Err(self.failure("could not read", error)),
        };
        records.channel.retain(|_, record| !record.is_from_earlier_boot(self.boot));
        Ok(records)
    }

    fn write(&self, records: &Records) -> Result<(), StoreError> {
        if records.channel.is_empty() {
            // Nothing saved is the same as no file.
            return match fs::remove_file(&self.path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(self.failure("could not remove", error)),
            };
        }
        let text =
            toml::to_string(records).map_err(|error| self.failure("could not encode", error))?;
        let temporary = self.path.with_extension("toml.tmp");
        let written = (|| {
            let mut file = File::create(&temporary)?;
            file.write_all(text.as_bytes())?;
            // Durable before the rename: the rename must never expose a file
            // whose contents are still in the cache.
            file.sync_all()?;
            drop(file);
            fs::rename(&temporary, &self.path)
        })();
        written.map_err(|error| {
            let _ = fs::remove_file(&temporary);
            self.failure("could not write", error)
        })
    }
}

impl OriginalStore for FileOriginalStore {
    fn load(&mut self, channel: &str) -> Result<Option<ControlSnapshot>, StoreError> {
        Ok(self
            .read()?
            .channel
            .remove(channel)
            .map(|record| ControlSnapshot { registers: record.registers }))
    }

    fn save(&mut self, channel: &str, original: &ControlSnapshot) -> Result<(), StoreError> {
        let mut records = self.read()?;
        // A fresh reading, so that a machine that slept since the open saves
        // with the time asleep it has now. One that can't be read falls back to
        // the boot of the open.
        let stamp = BootId::read(&*self.clocks).or(self.boot);
        records.channel.insert(
            channel.to_owned(),
            Record {
                boot: stamp.map(BootId::raw),
                asleep: stamp.and_then(BootId::asleep),
                registers: original.registers.clone(),
            },
        );
        self.write(&records)
    }

    fn clear(&mut self, channel: &str) -> Result<(), StoreError> {
        let mut records = self.read()?;
        if records.channel.remove(channel).is_none() {
            return Ok(());
        }
        self.write(&records)
    }

    fn channels(&mut self) -> Result<Vec<String>, StoreError> {
        Ok(self.read()?.channel.into_keys().collect())
    }
}

/// A scratch directory removed when the test ends, for the tests of the store
/// and of a controller over it.
#[cfg(test)]
pub(crate) struct Scratch(PathBuf);

#[cfg(test)]
impl Scratch {
    pub(crate) fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("syspilot-fan-store-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    /// A store over this directory, in the boot this machine is in.
    pub(crate) fn store(&self) -> FileOriginalStore {
        FileOriginalStore::in_directory(&self.0).unwrap()
    }

    /// A store over this directory that says it is in boot `boot`, with no
    /// reading of the time asleep.
    pub(crate) fn store_at_boot(&self, boot: i64) -> FileOriginalStore {
        self.store_with_clocks(Arc::new(FakeBootClocks::started_at(boot)))
    }

    /// A store over this directory that reads the boot from `clocks`.
    pub(crate) fn store_with_clocks(&self, clocks: Arc<FakeBootClocks>) -> FileOriginalStore {
        FileOriginalStore::in_directory_with_clocks(&self.0, clocks).unwrap()
    }

    pub(crate) fn file(&self) -> PathBuf {
        self.0.join(STORE_FILE_NAME)
    }
}

#[cfg(test)]
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(duty: u8, mode: u8) -> ControlSnapshot {
        ControlSnapshot { registers: vec![(0x109, duty), (0x102, mode)] }
    }

    #[test]
    fn an_original_survives_a_new_store_over_the_same_file_in_restore_order() {
        let scratch = Scratch::new("survives");
        scratch.store().save("pwm1", &snapshot(0x66, 0x45)).unwrap();
        // A restart builds a new store; nothing is held in memory.
        let loaded = scratch.store().load("pwm1").unwrap();
        assert_eq!(loaded, Some(snapshot(0x66, 0x45)));
    }

    #[test]
    fn nothing_saved_loads_as_none_and_creates_no_file() {
        let scratch = Scratch::new("absent");
        assert_eq!(scratch.store().load("pwm1").unwrap(), None);
        assert!(!scratch.file().exists());
    }

    #[test]
    fn channels_are_kept_apart_and_clearing_one_keeps_the_other() {
        let scratch = Scratch::new("apart");
        let mut store = scratch.store();
        store.save("pwm1", &snapshot(1, 2)).unwrap();
        store.save("pwm3", &snapshot(3, 4)).unwrap();
        store.clear("pwm1").unwrap();
        assert_eq!(store.load("pwm1").unwrap(), None);
        assert_eq!(store.load("pwm3").unwrap(), Some(snapshot(3, 4)));
    }

    #[test]
    fn clearing_the_last_original_removes_the_file_and_clearing_nothing_is_fine() {
        let scratch = Scratch::new("clear");
        let mut store = scratch.store();
        store.clear("pwm1").unwrap();
        store.save("pwm1", &snapshot(1, 2)).unwrap();
        assert!(scratch.file().exists());
        store.clear("pwm1").unwrap();
        assert!(!scratch.file().exists());
        store.clear("pwm1").unwrap();
    }

    #[test]
    fn saving_twice_replaces_the_record_and_leaves_no_temporary_file() {
        let scratch = Scratch::new("replace");
        let mut store = scratch.store();
        store.save("pwm1", &snapshot(1, 2)).unwrap();
        store.save("pwm1", &snapshot(5, 6)).unwrap();
        assert_eq!(store.load("pwm1").unwrap(), Some(snapshot(5, 6)));
        let names: Vec<_> = fs::read_dir(&scratch.0)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, [STORE_FILE_NAME]);
    }

    #[test]
    fn a_file_that_does_not_parse_is_an_error_and_is_not_overwritten() {
        let scratch = Scratch::new("corrupt");
        fs::write(scratch.file(), "channel = 5 this is not toml").unwrap();
        let mut store = scratch.store();
        let load = store.load("pwm1").unwrap_err().to_string();
        assert!(load.contains("could not parse") && load.contains(STORE_FILE_NAME), "{load}");
        // Both writers read the file first, so they refuse with the parse
        // failure `load` reported and not with some other store error.
        assert_eq!(
            store.save("pwm1", &snapshot(1, 2)).unwrap_err().to_string(),
            load,
            "(save over an unparsable file): expected the parse failure of load"
        );
        assert_eq!(
            store.clear("pwm1").unwrap_err().to_string(),
            load,
            "(clear over an unparsable file): expected the parse failure of load"
        );
        assert_eq!(
            fs::read_to_string(scratch.file()).unwrap(),
            "channel = 5 this is not toml",
            "(original store): expected the unreadable file to be left for inspection"
        );
    }

    #[test]
    fn every_channel_with_a_record_is_listed_and_a_cleared_one_is_not() {
        let scratch = Scratch::new("listed");
        let mut store = scratch.store();
        assert_eq!(store.channels().unwrap(), Vec::<String>::new(), "no file, no channels");
        store.save("pwm3", &snapshot(3, 4)).unwrap();
        store.save("pwm1", &snapshot(1, 2)).unwrap();
        assert_eq!(store.channels().unwrap(), ["pwm1", "pwm3"]);
        store.clear("pwm1").unwrap();
        assert_eq!(store.channels().unwrap(), ["pwm3"]);
    }

    #[test]
    fn listing_a_file_that_does_not_parse_is_an_error() {
        let scratch = Scratch::new("list-corrupt");
        fs::write(scratch.file(), "channel = 5 this is not toml").unwrap();
        let error = scratch.store().channels().unwrap_err().to_string();
        assert!(error.contains("could not parse"), "{error}");
    }

    #[test]
    fn a_missing_directory_is_refused_and_named() {
        let absent = std::env::temp_dir().join("syspilot-fan-store-absent-directory");
        let error = FileOriginalStore::in_directory(&absent).unwrap_err().to_string();
        assert!(error.contains("does not exist") && error.contains("absent-directory"), "{error}");
    }

    // -- A record belongs to the boot it was saved in (decision 48) -----------

    #[test]
    fn a_record_of_another_boot_is_dropped_and_one_of_this_boot_is_kept() {
        let scratch = Scratch::new("boots");
        scratch.store_at_boot(1).save("pwm1", &snapshot(0x66, 0x45)).unwrap();

        // A restart in the same boot finds the record.
        let mut same_boot = scratch.store_at_boot(1);
        assert_eq!(same_boot.load("pwm1").unwrap(), Some(snapshot(0x66, 0x45)));
        assert_eq!(same_boot.channels().unwrap(), ["pwm1"]);

        // After a reboot the BIOS has programmed the chip again: the record is
        // not loaded and its channel is not listed.
        let mut next_boot = scratch.store_at_boot(2);
        assert_eq!(
            next_boot.load("pwm1").unwrap(),
            None,
            "(record of boot 1 read in boot 2): expected it dropped"
        );
        assert_eq!(
            next_boot.channels().unwrap(),
            Vec::<String>::new(),
            "(channels listed in boot 2): expected none"
        );
    }

    #[test]
    fn the_next_write_leaves_a_record_of_an_earlier_boot_out_of_the_file() {
        let scratch = Scratch::new("boots-pruned");
        scratch.store_at_boot(1).save("pwm1", &snapshot(1, 2)).unwrap();

        let mut next_boot = scratch.store_at_boot(2);
        next_boot.save("pwm3", &snapshot(3, 4)).unwrap();

        let text = fs::read_to_string(scratch.file()).unwrap();
        assert!(
            text.contains("pwm3") && text.contains("boot = 2") && !text.contains("pwm1"),
            "(file after a save in boot 2): expected only pwm3, saved in boot 2 | received: {text}"
        );
        assert_eq!(next_boot.channels().unwrap(), ["pwm3"]);
    }

    #[test]
    fn a_save_replaces_a_stale_record_of_the_same_channel_with_one_of_this_boot() {
        let scratch = Scratch::new("boots-replaced");
        scratch.store_at_boot(1).save("pwm1", &snapshot(1, 2)).unwrap();
        let mut next_boot = scratch.store_at_boot(2);
        next_boot.save("pwm1", &snapshot(5, 6)).unwrap();
        assert_eq!(next_boot.load("pwm1").unwrap(), Some(snapshot(5, 6)));
    }

    #[test]
    fn clearing_the_last_record_of_this_boot_also_removes_the_file_of_an_earlier_one() {
        let scratch = Scratch::new("boots-cleared");
        scratch.store_at_boot(1).save("pwm1", &snapshot(1, 2)).unwrap();
        let mut next_boot = scratch.store_at_boot(2);
        next_boot.save("pwm3", &snapshot(3, 4)).unwrap();
        next_boot.clear("pwm3").unwrap();
        assert!(!scratch.file().exists(), "(file with nothing of this boot left): expected none");
    }

    #[test]
    fn a_record_with_no_boot_is_kept_and_stays_without_one_when_the_file_is_rewritten() {
        // What a build before the boot was recorded wrote: the registers alone.
        let scratch = Scratch::new("boots-bare");
        fs::write(scratch.file(), "[channel]\npwm1 = [[265, 102], [258, 69]]\n").unwrap();

        let mut store = scratch.store_at_boot(7);
        assert_eq!(
            store.load("pwm1").unwrap(),
            Some(snapshot(0x66, 0x45)),
            "(record with no boot): expected it kept and read in its restore order"
        );
        assert_eq!(store.channels().unwrap(), ["pwm1"]);

        store.save("pwm3", &snapshot(3, 4)).unwrap();
        let mut later_boot = scratch.store_at_boot(8);
        assert_eq!(
            later_boot.load("pwm1").unwrap(),
            Some(snapshot(0x66, 0x45)),
            "(record with no boot, after a rewrite and a later boot): expected it still kept, not stamped with boot 7"
        );
        assert_eq!(
            later_boot.load("pwm3").unwrap(),
            None,
            "(pwm3 saved in boot 7, read in boot 8)"
        );
    }

    #[test]
    fn a_store_that_cannot_tell_the_boot_keeps_every_record_and_saves_none_with_one() {
        let scratch = Scratch::new("boots-unknown");
        scratch.store_at_boot(1).save("pwm1", &snapshot(1, 2)).unwrap();

        let mut unknown = scratch.store_with_clocks(Arc::new(FakeBootClocks::unreadable()));
        assert_eq!(
            unknown.load("pwm1").unwrap(),
            Some(snapshot(1, 2)),
            "(record of boot 1 read where the boot is unknown): expected it kept"
        );
        unknown.save("pwm3", &snapshot(3, 4)).unwrap();
        let text = fs::read_to_string(scratch.file()).unwrap();
        assert!(
            text.contains("boot = 1") && text.matches("boot").count() == 1,
            "(file after a save where the boot is unknown): expected pwm3 without a boot | received: {text}"
        );
    }

    // -- A record belongs to the power-on it was saved after (issue 277) ------

    const SECOND: u64 = 10_000_000;
    const HOUR: u64 = 3_600 * SECOND;

    /// A machine in a kernel session that started at a `FILETIME` of 1000, with
    /// the clocks every store of the test reads.
    fn machine() -> Arc<FakeBootClocks> {
        Arc::new(FakeBootClocks::booted_at(1000))
    }

    #[test]
    fn a_record_survives_a_restart_in_the_same_session_that_never_slept() {
        let scratch = Scratch::new("power-same");
        let clocks = machine();
        scratch.store_with_clocks(clocks.clone()).save("pwm1", &snapshot(0x66, 0x45)).unwrap();
        clocks.run_for(2 * HOUR);

        let mut restarted = scratch.store_with_clocks(clocks);
        assert_eq!(
            restarted.load("pwm1").unwrap(),
            Some(snapshot(0x66, 0x45)),
            "(record read after 2 hours awake in the same session): expected it kept"
        );
    }

    #[test]
    fn a_record_does_not_survive_a_cold_boot() {
        let scratch = Scratch::new("power-cold");
        let clocks = machine();
        scratch.store_with_clocks(clocks.clone()).save("pwm1", &snapshot(0x66, 0x45)).unwrap();
        clocks.cold_boot_at(2000);

        let mut restarted = scratch.store_with_clocks(clocks);
        assert_eq!(
            restarted.load("pwm1").unwrap(),
            None,
            "(record read after a cold boot): expected it dropped"
        );
    }

    #[test]
    fn a_record_does_not_survive_a_fast_startup_boot_or_a_resume_from_hibernation() {
        // Both keep the System process and so the start; what they add is the
        // time powered off to the biased count. A night off is one, a short
        // hibernation the other.
        for (name, off) in [("fast-startup", 9 * HOUR), ("hibernation", 40 * SECOND)] {
            let scratch = Scratch::new(&format!("power-{name}"));
            let clocks = machine();
            scratch.store_with_clocks(clocks.clone()).save("pwm1", &snapshot(0x66, 0x45)).unwrap();
            clocks.resume_after(off);

            let mut restarted = scratch.store_with_clocks(clocks);
            assert_eq!(
                restarted.load("pwm1").unwrap(),
                None,
                "(record read after {name}): expected it dropped"
            );
            assert_eq!(restarted.channels().unwrap(), Vec::<String>::new(), "({name}: channels)");
            restarted.save("pwm3", &snapshot(3, 4)).unwrap();
            let text = fs::read_to_string(scratch.file()).unwrap();
            assert!(
                text.contains("pwm3") && !text.contains("pwm1"),
                "(file after a save following {name}): expected only pwm3 | received: {text}"
            );
        }
    }

    #[test]
    fn a_record_saved_after_the_resume_survives_the_restart_that_follows() {
        let scratch = Scratch::new("power-after-resume");
        let clocks = machine();
        clocks.resume_after(9 * HOUR);
        scratch.store_with_clocks(clocks.clone()).save("pwm1", &snapshot(0x66, 0x45)).unwrap();
        clocks.run_for(HOUR);

        let mut restarted = scratch.store_with_clocks(clocks);
        assert_eq!(
            restarted.load("pwm1").unwrap(),
            Some(snapshot(0x66, 0x45)),
            "(record saved after the last resume): expected it kept at a restart with no sleep between"
        );
    }

    #[test]
    fn a_store_open_across_a_sleep_keeps_its_own_records_and_stamps_new_ones_afresh() {
        let scratch = Scratch::new("power-open-across");
        let clocks = machine();
        let mut open = scratch.store_with_clocks(clocks.clone());
        open.save("pwm1", &snapshot(1, 2)).unwrap();

        // The machine sleeps with the store open, as a worker does, and the
        // restore at the suspend failed, so the record stays.
        clocks.resume_after(8 * HOUR);
        assert_eq!(
            open.load("pwm1").unwrap(),
            Some(snapshot(1, 2)),
            "(record of a store that has been open since before the sleep): expected it kept"
        );
        // A second channel saved after the wake, then the worker crashes.
        open.save("pwm3", &snapshot(3, 4)).unwrap();
        assert_eq!(
            open.channels().unwrap(),
            ["pwm1", "pwm3"],
            "(channels after a save in a store open across a sleep): expected the earlier record kept"
        );

        let mut restarted = scratch.store_with_clocks(clocks);
        assert_eq!(
            restarted.channels().unwrap(),
            ["pwm3"],
            "(restart after the sleep): expected the record saved after the wake kept and the one before it dropped"
        );
    }

    #[test]
    fn a_record_with_no_sleep_reading_is_kept_after_a_resume() {
        // What the build of decision 48 wrote: a boot and no time asleep.
        let scratch = Scratch::new("power-no-reading");
        fs::write(scratch.file(), "[channel.pwm1]\nboot = 1000\nregisters = [[265, 102]]\n")
            .unwrap();
        let clocks = machine();
        clocks.resume_after(9 * HOUR);

        let mut store = scratch.store_with_clocks(clocks);
        assert_eq!(
            store.channels().unwrap(),
            ["pwm1"],
            "(record with a boot and no sleep reading, after a resume): expected it kept, as before"
        );
    }

    #[test]
    fn a_save_stores_the_time_asleep_beside_the_boot() {
        let scratch = Scratch::new("power-stamp");
        let clocks = machine();
        clocks.resume_after(HOUR);
        scratch.store_with_clocks(clocks).save("pwm1", &snapshot(1, 2)).unwrap();

        let text = fs::read_to_string(scratch.file()).unwrap();
        assert!(
            text.contains("boot = 1000") && text.contains(&format!("asleep = {HOUR}")),
            "(file after a save an hour after a resume): expected boot = 1000 and asleep = {HOUR} | received: {text}"
        );
    }

    #[test]
    fn counts_that_cannot_be_read_save_a_boot_without_a_sleep_reading() {
        let scratch = Scratch::new("power-no-counts");
        scratch.store_at_boot(5).save("pwm1", &snapshot(1, 2)).unwrap();
        let text = fs::read_to_string(scratch.file()).unwrap();
        assert!(
            text.contains("boot = 5") && !text.contains("asleep"),
            "(file saved where only the start is readable): expected no asleep key | received: {text}"
        );
        // The same boot, now with counts that say it slept: the record has
        // nothing to compare, so it stays.
        let clocks = Arc::new(FakeBootClocks::booted_at(5));
        clocks.resume_after(9 * HOUR);
        assert_eq!(scratch.store_with_clocks(clocks).channels().unwrap(), ["pwm1"]);
    }

    #[test]
    fn a_record_that_is_neither_registers_nor_a_table_is_an_error_and_is_not_overwritten() {
        let scratch = Scratch::new("boots-bad-shape");
        let text = "[channel]\npwm1 = \"not registers\"\n";
        fs::write(scratch.file(), text).unwrap();
        let mut store = scratch.store();
        let error = store.load("pwm1").unwrap_err().to_string();
        assert!(error.contains("could not parse"), "{error}");
        assert_eq!(
            store.save("pwm3", &snapshot(3, 4)).unwrap_err().to_string(),
            error,
            "(save over a record of the wrong shape): expected the parse failure of load"
        );
        assert_eq!(fs::read_to_string(scratch.file()).unwrap(), text);
    }
}
