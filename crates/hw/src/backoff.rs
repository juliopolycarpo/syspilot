//! The pause a provider takes after its bus fails.
//!
//! A bus that just returned an error (a timeout, a busy host controller, a
//! stuck transaction) is not helped by another request a second later. After
//! each consecutive failure the provider skips twice as many samples as after
//! the one before, up to a cap, and starts again from nothing on the first
//! success. A bus another program holds is not a failure: that is routine and
//! says nothing about the device, so the next sample tries again.

use crate::bus::BusError;

/// How many reads in a row must fail before a provider counts as failing. A
/// skipped sample is not a read. With the pauses below, a device that keeps
/// failing gets there on its first, third and sixth sample, so one timeout or
/// a short hold of the bus, followed by a good read, never counts.
pub const LASTING_FAILED_READS: u32 = 3;

/// Skip counter shared by the providers that touch a shared bus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Backoff {
    cap_samples: u32,
    failures: u32,
    skip: u32,
    /// Reads in a row without a value, contention included.
    failed_reads: u32,
    last_problem: Option<BusError>,
}

impl Backoff {
    /// A backoff that never skips more than `cap_samples` samples in a row.
    pub fn new(cap_samples: u32) -> Self {
        Self {
            cap_samples: cap_samples.max(1),
            failures: 0,
            skip: 0,
            failed_reads: 0,
            last_problem: None,
        }
    }

    /// Whether this sample must be skipped. Consumes one skipped sample.
    pub fn skip_this_sample(&mut self) -> bool {
        if self.skip == 0 {
            return false;
        }
        self.skip -= 1;
        true
    }

    /// Records how a sample that was not skipped went and returns what it
    /// read, if anything. A failure other than contention backs off.
    pub fn record<T>(&mut self, result: Result<T, BusError>) -> Option<T> {
        match result {
            Ok(value) => {
                self.record_success();
                self.failed_reads = 0;
                self.last_problem = None;
                Some(value)
            }
            Err(error) => {
                self.failed_reads = self.failed_reads.saturating_add(1);
                if !error.is_contended() {
                    self.record_failure();
                }
                self.last_problem = Some(error);
                None
            }
        }
    }

    /// Whether the last [`LASTING_FAILED_READS`] reads all failed.
    pub fn is_failing(&self) -> bool {
        self.failed_reads >= LASTING_FAILED_READS
    }

    /// Why the most recent recorded sample failed, if it did.
    pub fn last_problem(&self) -> Option<String> {
        self.last_problem.as_ref().map(ToString::to_string)
    }

    /// Records a failed sample: the next 1, 2, 4, ... samples are skipped,
    /// never more than the cap. For a caller whose failure isn't a
    /// [`BusError`]; see [`Backoff::record`] for one that is.
    pub fn record_failure(&mut self) {
        self.failures = self.failures.saturating_add(1);
        let doubling = 1u32.checked_shl(self.failures - 1).unwrap_or(u32::MAX);
        self.skip = doubling.min(self.cap_samples);
    }

    /// Records a successful sample.
    fn record_success(&mut self) {
        self.failures = 0;
        self.skip = 0;
    }

    /// Consecutive failed samples.
    pub fn failures(&self) -> u32 {
        self.failures
    }

    /// Samples still to skip.
    pub fn pending_skips(&self) -> u32 {
        self.skip
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::BusKind;

    fn fault() -> BusError {
        BusError::rejected("test read", "a value", "none")
    }

    #[test]
    fn a_recorded_value_is_returned_and_clears_the_problem() {
        let mut backoff = Backoff::new(8);
        assert_eq!(backoff.record::<u8>(Err(fault())), None);
        assert_eq!(backoff.record(Ok(7)), Some(7));
        assert_eq!((backoff.failures(), backoff.pending_skips()), (0, 0));
        assert_eq!(backoff.last_problem(), None);
    }

    #[test]
    fn a_recorded_fault_backs_off_and_is_kept() {
        let mut backoff = Backoff::new(8);
        assert_eq!(backoff.record::<u8>(Err(fault())), None);
        assert_eq!((backoff.failures(), backoff.pending_skips()), (1, 1));
        assert_eq!(backoff.last_problem(), Some(fault().to_string()));
    }

    #[test]
    fn recorded_contention_is_kept_without_backing_off() {
        let mut backoff = Backoff::new(8);
        let held = BusError::Contended(BusKind::Isa);
        assert_eq!(backoff.record::<u8>(Err(held.clone())), None);
        assert_eq!((backoff.failures(), backoff.pending_skips()), (0, 0));
        assert_eq!(backoff.last_problem(), Some(held.to_string()));
    }

    #[test]
    fn only_reads_that_keep_failing_count_and_one_good_read_clears_it() {
        let mut backoff = Backoff::new(8);
        let held = BusError::Contended(BusKind::Isa);
        let mut failing = Vec::new();
        for result in [Err(held.clone()), Err(fault()), Err(held), Ok(())] {
            backoff.record(result);
            failing.push(backoff.is_failing());
        }
        assert_eq!(
            failing,
            [false, false, true, false],
            "(failing after held, fault, held, good): expected only the third | received: {failing:?}"
        );
    }

    #[test]
    fn a_fresh_backoff_skips_nothing() {
        let mut backoff = Backoff::new(8);
        assert!(!backoff.skip_this_sample());
        assert_eq!((backoff.failures(), backoff.pending_skips()), (0, 0));
    }

    #[test]
    fn the_pause_doubles_after_each_failure_up_to_the_cap() {
        let mut backoff = Backoff::new(8);
        let mut pauses = Vec::new();
        for _ in 0..6 {
            backoff.record_failure();
            pauses.push(backoff.pending_skips());
            while backoff.skip_this_sample() {}
        }
        assert_eq!(pauses, [1, 2, 4, 8, 8, 8]);
    }

    #[test]
    fn skipped_samples_are_counted_down_one_at_a_time() {
        let mut backoff = Backoff::new(8);
        backoff.record_failure();
        backoff.record_failure();
        backoff.record_failure();
        let skipped = (0..10).filter(|_| backoff.skip_this_sample()).count();
        assert_eq!(skipped, 4, "(backoff after 3 failures): expected 4 skipped samples");
    }

    #[test]
    fn a_success_starts_the_sequence_again() {
        let mut backoff = Backoff::new(8);
        backoff.record_failure();
        backoff.record_failure();
        backoff.record_success();
        assert_eq!((backoff.failures(), backoff.pending_skips()), (0, 0));
        backoff.record_failure();
        assert_eq!(backoff.pending_skips(), 1);
    }

    #[test]
    fn a_cap_of_zero_still_pauses_one_sample() {
        let mut backoff = Backoff::new(0);
        backoff.record_failure();
        assert_eq!(backoff.pending_skips(), 1);
    }

    #[test]
    fn the_failure_count_saturates_without_overflowing_the_shift() {
        let mut backoff = Backoff::new(8);
        for _ in 0..100 {
            backoff.record_failure();
        }
        assert_eq!(backoff.pending_skips(), 8);
        assert_eq!(backoff.failures(), 100);
    }
}
