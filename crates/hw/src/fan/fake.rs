//! Named fakes of what a fan session is given, for the tests here and in the
//! crates that open one. Compiled only with the `fan-control` cargo feature.
//! Nothing here touches hardware.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::bus::SuperIoSlot;
use crate::chips::Detected;
use crate::chips::nct67xx::Chip;

use super::failsafe::{ControlSnapshot, OriginalStore, StoreError};

/// The hardware-monitor base address [`nuvoton_detected`] reports.
pub const FAKE_HWM_BASE: u16 = 0x0A20;

/// What detection answers for `chip` in the primary slot.
pub fn nuvoton_detected(chip: Chip) -> Detected {
    Detected::Nuvoton {
        slot: SuperIoSlot::Primary,
        chip,
        id_and_revision: 0xC562,
        base: FAKE_HWM_BASE,
        lock_register: 0,
    }
}

/// An [`OriginalStore`] in memory, shared by clones, so a "restarted" session
/// finds what a "crashed" one saved.
#[derive(Debug, Clone, Default)]
pub struct MemoryOriginalStore(Arc<Mutex<Vec<(String, ControlSnapshot)>>>);

impl MemoryOriginalStore {
    /// The records as `(channel id, original)`, also after a test thread
    /// panicked while holding them.
    pub fn records(&self) -> MutexGuard<'_, Vec<(String, ControlSnapshot)>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl OriginalStore for MemoryOriginalStore {
    fn load(&mut self, channel: &str) -> Result<Option<ControlSnapshot>, StoreError> {
        let records = self.records();
        Ok(records.iter().find(|(id, _)| id == channel).map(|(_, record)| record.clone()))
    }

    fn save(&mut self, channel: &str, original: &ControlSnapshot) -> Result<(), StoreError> {
        let mut records = self.records();
        records.retain(|(id, _)| id != channel);
        records.push((channel.to_owned(), original.clone()));
        Ok(())
    }

    fn clear(&mut self, channel: &str) -> Result<(), StoreError> {
        self.records().retain(|(id, _)| id != channel);
        Ok(())
    }

    fn channels(&mut self) -> Result<Vec<String>, StoreError> {
        Ok(self.records().iter().map(|(id, _)| id.clone()).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_memory_store_keeps_one_record_per_channel_and_is_shared_by_clones() {
        let store = MemoryOriginalStore::default();
        let original = |value| ControlSnapshot { registers: vec![(0x102, value)] };
        let mut clone = store.clone();
        clone.save("pwm1", &original(1)).unwrap();
        clone.save("pwm1", &original(2)).unwrap();
        assert_eq!(store.records().len(), 1, "(save twice): expected one record");
        assert_eq!(clone.load("pwm1"), Ok(Some(original(2))));
        assert_eq!(clone.channels(), Ok(vec!["pwm1".to_owned()]));
        clone.clear("pwm1").unwrap();
        assert!(store.records().is_empty(), "(clear): expected no record left");
    }

    #[test]
    fn the_fake_detection_names_the_chip_it_was_given() {
        assert!(matches!(
            nuvoton_detected(Chip::Nct6776F),
            Detected::Nuvoton { chip: Chip::Nct6776F, base: FAKE_HWM_BASE, .. }
        ));
    }
}
