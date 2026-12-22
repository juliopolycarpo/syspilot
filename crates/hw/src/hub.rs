//! Sensor providers and the hub that samples them.

use std::collections::HashSet;

use syspilot_proto::sensor::{DeviceClass, DeviceInfo, Sample, SensorInfo, SensorKind, SensorList};

/// Description of one sensor, as declared by its provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SensorSpec {
    /// Name of the hardware the sensor belongs to, e.g. the CPU brand
    /// string. Sensors with the same device name and class are grouped.
    pub device: String,
    /// Kind of hardware.
    pub class: DeviceClass,
    /// Stable, unique key, e.g. `cpu0.core3.temp`. Lowercase, dot-separated.
    pub key: String,
    /// Display label within the device, e.g. `Core 3`.
    pub label: String,
    /// Quantity and unit.
    pub kind: SensorKind,
}

/// One source of sensor values.
///
/// A provider is constructed by probing; a probe that finds nothing returns
/// no provider rather than a provider without sensors.
pub trait Provider: Send {
    /// The sensors this provider reads. Fixed for the provider's lifetime.
    fn sensors(&self) -> Vec<SensorSpec>;

    /// Reads every sensor and appends exactly one value per sensor to
    /// `out`, in the order of [`Provider::sensors`]. `None` means the read
    /// failed or the value is implausible.
    fn sample(&mut self, out: &mut Vec<Option<f64>>);

    /// Seconds between reads. Slow buses return more than 1; the hub then
    /// repeats the last values on the ticks in between.
    fn period_secs(&self) -> u32 {
        1
    }

    /// Whether the readings need the PawnIO driver.
    fn needs_driver(&self) -> bool {
        false
    }

    /// Whether the sensor at `index` of [`Provider::sensors`] needs the
    /// driver. Only a provider that mixes both kinds overrides this.
    fn sensor_needs_driver(&self, _index: usize) -> bool {
        self.needs_driver()
    }

    /// Why the most recent [`Provider::sample`] produced no values, or `None`
    /// when it did or the provider does not track failures. A bus held by
    /// another program counts as a reason.
    ///
    /// The text is built here, when asked, and not on each failing sample: a
    /// provider keeps the error value and formats it on request.
    fn last_problem(&self) -> Option<String> {
        None
    }

    /// The key of the driver feature this provider reads for, while its reads
    /// keep failing ([`crate::backoff::LASTING_FAILED_READS`]). Then
    /// [`Provider::last_problem`] says why.
    fn failing_feature(&self) -> Option<&'static str> {
        None
    }
}

struct Slot {
    provider: Box<dyn Provider>,
    /// Index of the provider's first sensor in the hub's value array.
    first: usize,
    count: usize,
}

/// A set of providers sampled together.
pub struct Hub {
    slots: Vec<Slot>,
    list: SensorList,
    values: Vec<Option<f64>>,
    scratch: Vec<Option<f64>>,
    tick: u64,
}

impl Hub {
    /// Builds a hub. `generation` identifies this sensor set to clients.
    ///
    /// A sensor whose key was already declared by an earlier provider is a
    /// provider bug; the later one is renamed with a numeric suffix so that
    /// keys stay unique for profiles and logs.
    pub fn new(providers: Vec<Box<dyn Provider>>, generation: u32) -> Self {
        let mut list = SensorList { generation, ..SensorList::default() };
        let mut slots = Vec::with_capacity(providers.len());
        let mut keys = HashSet::new();
        for provider in providers {
            let first = list.sensors.len();
            for (index, spec) in provider.sensors().into_iter().enumerate() {
                let driver = provider.sensor_needs_driver(index);
                let device = device_index(&mut list.devices, &spec.device, spec.class);
                let key = unique_key(&mut keys, spec.key);
                let id = list.sensors.len() as u32;
                list.sensors.push(SensorInfo {
                    id,
                    device,
                    key,
                    label: spec.label,
                    kind: spec.kind,
                    driver,
                });
            }
            slots.push(Slot { provider, first, count: list.sensors.len() - first });
        }
        let values = vec![None; list.sensors.len()];
        Self { slots, list, values, scratch: Vec::new(), tick: 0 }
    }

    /// Metadata for every sensor.
    pub fn list(&self) -> &SensorList {
        &self.list
    }

    /// The providers whose reads keep failing, each with the key of its
    /// feature ([`Provider::failing_feature`]).
    pub fn failing(&self) -> impl Iterator<Item = (&'static str, &dyn Provider)> + Clone {
        self.slots.iter().filter_map(|slot| -> Option<(&'static str, &dyn Provider)> {
            Some((slot.provider.failing_feature()?, slot.provider.as_ref()))
        })
    }

    /// Reads the providers that are due on this tick (one tick per second)
    /// and returns the current value of every sensor, indexed by sensor ID.
    ///
    /// The caller is expected to call this once a second; one that calls
    /// later says by how much with [`Hub::sample_after`].
    pub fn sample(&mut self) -> &[Option<f64>] {
        self.sample_after(1)
    }

    /// [`Hub::sample`] for a call that comes `seconds` after the previous one
    /// (at least 1). A provider is read when one of its due ticks fell in the
    /// seconds since, so a 2 s provider is still read on every call made 2 s
    /// apart instead of on every other one.
    pub fn sample_after(&mut self, seconds: u32) -> &[Option<f64>] {
        let span = u64::from(seconds.max(1));
        for slot in &mut self.slots {
            let period = u64::from(slot.provider.period_secs().max(1));
            // The first due tick at or after this one; for a span of one
            // second it is this tick only when the tick is a multiple.
            if self.tick.next_multiple_of(period) >= self.tick + span {
                continue;
            }
            self.scratch.clear();
            slot.provider.sample(&mut self.scratch);
            // A provider that returns the wrong number of values would shift
            // every later reading onto the wrong sensor; pad or cut instead.
            self.scratch.resize(slot.count, None);
            self.values[slot.first..slot.first + slot.count].copy_from_slice(&self.scratch);
        }
        self.tick += span;
        &self.values
    }

    /// The values of the last [`Hub::sample`], indexed by sensor ID.
    pub fn values(&self) -> &[Option<f64>] {
        &self.values
    }

    /// The last values as section samples.
    pub fn samples(&self) -> impl Iterator<Item = Sample> + '_ {
        self.values.iter().enumerate().map(|(id, value)| Sample { id: id as u32, value: *value })
    }
}

fn device_index(devices: &mut Vec<DeviceInfo>, name: &str, class: DeviceClass) -> u32 {
    let position = devices.iter().position(|d| d.class == class && d.name == name);
    let index = position.unwrap_or_else(|| {
        devices.push(DeviceInfo { name: name.to_owned(), class });
        devices.len() - 1
    });
    index as u32
}

fn unique_key(keys: &mut HashSet<String>, key: String) -> String {
    if keys.insert(key.clone()) {
        return key;
    }
    let mut suffix = 2;
    loop {
        let candidate = format!("{key}.{suffix}");
        if keys.insert(candidate.clone()) {
            return candidate;
        }
        suffix += 1;
    }
}

/// A provider with scripted values, for tests in this and dependent crates.
#[derive(Debug, Clone)]
pub struct FakeProvider {
    /// Sensors to declare.
    pub specs: Vec<SensorSpec>,
    /// Values returned by every sample.
    pub values: Vec<Option<f64>>,
    /// Sampling period.
    pub period_secs: u32,
    /// Number of times [`Provider::sample`] ran.
    pub samples_taken: std::sync::Arc<std::sync::atomic::AtomicU32>,
}

impl FakeProvider {
    /// A provider with one temperature sensor per `(key, value)` pair on a
    /// device called `Fake`.
    pub fn temperatures(readings: &[(&str, Option<f64>)]) -> Self {
        Self {
            specs: readings
                .iter()
                .map(|(key, _)| SensorSpec {
                    device: "Fake".into(),
                    class: DeviceClass::Cpu,
                    key: (*key).to_owned(),
                    label: (*key).to_owned(),
                    kind: SensorKind::Temperature,
                })
                .collect(),
            values: readings.iter().map(|(_, value)| *value).collect(),
            period_secs: 1,
            samples_taken: Default::default(),
        }
    }
}

impl Provider for FakeProvider {
    fn sensors(&self) -> Vec<SensorSpec> {
        self.specs.clone()
    }

    fn sample(&mut self, out: &mut Vec<Option<f64>>) {
        self.samples_taken.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        out.extend_from_slice(&self.values);
    }

    fn period_secs(&self) -> u32 {
        self.period_secs
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    #[test]
    fn a_provider_that_does_not_track_failures_reports_no_problem() {
        let provider: Box<dyn Provider> = Box::new(FakeProvider::temperatures(&[("a.temp", None)]));
        assert_eq!(provider.last_problem(), None);
        assert_eq!(provider.failing_feature(), None);
    }

    /// A provider whose reads always count as failing.
    struct FailingFakeProvider(FakeProvider);

    impl Provider for FailingFakeProvider {
        fn sensors(&self) -> Vec<SensorSpec> {
            self.0.sensors()
        }
        fn sample(&mut self, out: &mut Vec<Option<f64>>) {
            self.0.sample(out);
        }
        fn failing_feature(&self) -> Option<&'static str> {
            Some("board-sensors")
        }
    }

    #[test]
    fn the_hub_lists_only_the_providers_that_keep_failing() {
        let failing = FailingFakeProvider(FakeProvider::temperatures(&[("a.temp", None)]));
        let working = FakeProvider::temperatures(&[("b.temp", Some(1.0))]);
        let hub = Hub::new(vec![Box::new(failing), Box::new(working)], 1);
        let keys: Vec<_> = hub.failing().map(|(key, _)| key).collect();
        assert_eq!(
            keys,
            ["board-sensors"],
            "(failing providers): expected board-sensors alone | received: {keys:?}"
        );
    }

    #[test]
    fn hub_assigns_sequential_ids_and_groups_devices() {
        let first = FakeProvider::temperatures(&[("a.temp", Some(40.0)), ("b.temp", Some(50.0))]);
        let second = FakeProvider::temperatures(&[("c.temp", None)]);
        let mut hub = Hub::new(vec![Box::new(first), Box::new(second)], 7);

        let list = hub.list();
        assert_eq!(list.generation, 7);
        assert_eq!(list.devices.len(), 1, "same device name and class is one device");
        assert_eq!(list.sensors.iter().map(|s| s.id).collect::<Vec<_>>(), [0, 1, 2]);

        assert_eq!(hub.sample(), [Some(40.0), Some(50.0), None]);
    }

    #[test]
    fn duplicate_keys_are_made_unique() {
        let first = FakeProvider::temperatures(&[("x.temp", Some(1.0))]);
        let second = FakeProvider::temperatures(&[("x.temp", Some(2.0)), ("x.temp", Some(3.0))]);
        let hub = Hub::new(vec![Box::new(first), Box::new(second)], 1);
        let keys: Vec<_> = hub.list().sensors.iter().map(|s| s.key.as_str()).collect();
        assert_eq!(keys, ["x.temp", "x.temp.2", "x.temp.3"]);
    }

    #[test]
    fn slow_provider_is_read_only_when_due() {
        let mut slow = FakeProvider::temperatures(&[("dimm.temp", Some(33.0))]);
        slow.period_secs = 5;
        let samples_taken = slow.samples_taken.clone();
        let mut hub = Hub::new(vec![Box::new(slow)], 1);

        for _ in 0..10 {
            assert_eq!(hub.sample(), [Some(33.0)], "the last value is repeated between reads");
        }
        assert_eq!(samples_taken.load(Ordering::Relaxed), 2, "ticks 0 and 5");
    }

    #[test]
    fn calls_two_seconds_apart_still_read_a_two_second_provider_every_time() {
        let mut every_second = FakeProvider::temperatures(&[("a.temp", Some(1.0))]);
        every_second.period_secs = 1;
        let mut every_two = FakeProvider::temperatures(&[("b.temp", Some(2.0))]);
        every_two.period_secs = 2;
        let mut every_five = FakeProvider::temperatures(&[("c.temp", Some(3.0))]);
        every_five.period_secs = 5;
        let counts = [&every_second, &every_two, &every_five].map(|p| p.samples_taken.clone());
        let mut hub =
            Hub::new(vec![Box::new(every_second), Box::new(every_two), Box::new(every_five)], 1);

        // Ticks 0, 2, 4, ... 10: six calls, each covering two seconds.
        for _ in 0..6 {
            hub.sample_after(2);
        }
        let taken = counts.map(|count| count.load(Ordering::Relaxed));
        assert_eq!(
            taken,
            [6, 6, 3],
            "(reads in six calls 2 s apart): expected every call for the 1 s and 2 s providers, \
             and the 5 s one in the calls covering ticks 0, 5 and 10 | received: {taken:?}"
        );
    }

    #[test]
    fn sample_is_one_tick_and_so_is_a_call_after_less_than_a_second() {
        let mut slow = FakeProvider::temperatures(&[("dimm.temp", Some(33.0))]);
        slow.period_secs = 3;
        let samples_taken = slow.samples_taken.clone();
        let mut hub = Hub::new(vec![Box::new(slow)], 1);
        for _ in 0..7 {
            hub.sample();
        }
        assert_eq!(samples_taken.load(Ordering::Relaxed), 3, "ticks 0, 3 and 6");
        hub.sample_after(0);
        assert_eq!(
            samples_taken.load(Ordering::Relaxed),
            3,
            "(zero seconds): expected one tick, which is tick 7 and not due"
        );
    }

    #[test]
    fn provider_returning_too_few_values_cannot_shift_later_sensors() {
        let mut short = FakeProvider::temperatures(&[("a.temp", Some(1.0)), ("b.temp", Some(2.0))]);
        short.values.pop();
        let after = FakeProvider::temperatures(&[("c.temp", Some(3.0))]);
        let mut hub = Hub::new(vec![Box::new(short), Box::new(after)], 1);
        assert_eq!(hub.sample(), [Some(1.0), None, Some(3.0)]);
    }

    #[test]
    fn samples_carry_sensor_ids() {
        let provider = FakeProvider::temperatures(&[("a.temp", Some(1.5)), ("b.temp", None)]);
        let mut hub = Hub::new(vec![Box::new(provider)], 1);
        hub.sample();
        let samples: Vec<_> = hub.samples().collect();
        assert_eq!(samples, [Sample { id: 0, value: Some(1.5) }, Sample { id: 1, value: None }]);
    }
}
