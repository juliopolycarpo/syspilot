//! Smoke tests of the driverless providers against the machine running the
//! tests. They check contracts (unique keys, one value per sensor, plausible
//! ranges), not exact readings, so they pass on any Windows 11 machine.
//!
//! Providers are called directly instead of through `Hub`: the hub pads
//! missing values and renames duplicate keys, which would hide exactly the
//! bugs these tests look for.

use std::collections::HashSet;
use std::time::Duration;

use syspilot_hw::os;
use syspilot_hw::{Provider, SensorSpec};
use syspilot_proto::sensor::{DeviceClass, SensorKind};

/// Samples taken per provider, and the wait between them. Rates need two
/// reads at least `MIN_INTERVAL` (50 ms) apart, and performance counters need
/// two collections, so the wait cannot be skipped; 3 x 500 ms keeps the whole
/// file near one second because all providers share the same waits.
const SAMPLES: usize = 3;
const SAMPLE_GAP: Duration = Duration::from_millis(500);

fn is_lowercase_dotted_key(key: &str) -> bool {
    let mut segments = key.split('.');
    let first = segments.next().unwrap_or_default();
    let rest: Vec<_> = segments.collect();
    let valid_segment = |segment: &str| {
        !segment.is_empty()
            && segment.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    };
    valid_segment(first) && !rest.is_empty() && rest.iter().all(|segment| valid_segment(segment))
}

/// The range a reading of this kind may take on a working machine.
fn plausible_range(kind: SensorKind) -> std::ops::RangeInclusive<f64> {
    match kind {
        SensorKind::Load | SensorKind::Duty | SensorKind::Level => 0.0..=100.0,
        SensorKind::Temperature => -20.0..=125.0,
        SensorKind::Frequency => 1.0..=10_000.0,
        SensorKind::Fan => 0.0..=30_000.0,
        SensorKind::Voltage => 0.0..=100.0,
        SensorKind::Power => 0.0..=5_000.0,
        SensorKind::Data => 0.0..=(1u64 << 50) as f64,
        SensorKind::Throughput => 0.0..=(1u64 << 40) as f64,
    }
}

struct Probed {
    name: &'static str,
    provider: Box<dyn Provider>,
    specs: Vec<SensorSpec>,
}

fn probe_everything() -> Vec<Probed> {
    let mut probed = Vec::new();
    // By module name, so a failure says which provider broke.
    for &(name, probe) in os::PROBES {
        if let Some(provider) = probe() {
            let specs = provider.sensors();
            probed.push(Probed { name, provider, specs });
        }
    }
    probed
}

#[test]
fn probing_twice_gives_the_same_sensor_set() {
    // Dropping a provider must release its handles, and a second probe must
    // see the same hardware.
    let keys = |providers: &[Probed]| -> Vec<String> {
        providers.iter().flat_map(|p| p.specs.iter().map(|s| s.key.clone())).collect()
    };
    let first = probe_everything();
    let first_keys = keys(&first);
    drop(first);
    assert_eq!(keys(&probe_everything()), first_keys);
}

#[test]
fn os_probe_builds_every_module_provider() {
    let keys_of = |specs: Vec<SensorSpec>| -> Vec<String> {
        let mut keys: Vec<String> = specs.into_iter().map(|spec| spec.key).collect();
        keys.sort();
        keys
    };
    let all: Vec<SensorSpec> = os::probe().iter().flat_map(|provider| provider.sensors()).collect();
    for expected in [DeviceClass::Cpu, DeviceClass::Memory] {
        assert!(
            all.iter().any(|spec| spec.class == expected),
            "(os::probe device class {expected:?}): expected a sensor on every Windows machine | received none of {} sensors",
            all.len()
        );
    }
    let per_module: Vec<SensorSpec> =
        probe_everything().into_iter().flat_map(|probed| probed.specs).collect();
    assert_eq!(
        keys_of(all),
        keys_of(per_module),
        "(os::probe sensor keys): expected the union of the module probes"
    );
}

#[test]
fn memory_and_cpu_are_always_present() {
    let probed = probe_everything();
    for expected in [DeviceClass::Cpu, DeviceClass::Memory] {
        assert!(
            probed.iter().any(|p| p.specs.iter().any(|s| s.class == expected)),
            "device class {expected:?}: expected a provider on every Windows machine | received none"
        );
    }
}

#[test]
fn providers_declare_valid_keys_and_report_plausible_values_over_three_samples() {
    let mut probed = probe_everything();

    let mut seen_keys = HashSet::new();
    for p in &probed {
        assert!(
            !p.specs.is_empty(),
            "{}: a probe that finds nothing must return no provider",
            p.name
        );
        for spec in &p.specs {
            assert!(
                is_lowercase_dotted_key(&spec.key),
                "{}: expected a lowercase dot-separated key | received: {:?}",
                p.name,
                spec.key
            );
            assert!(seen_keys.insert(spec.key.clone()), "{}: duplicate key {:?}", p.name, spec.key);
            assert!(
                !spec.device.is_empty(),
                "{}: sensor {:?} has an empty device name",
                p.name,
                spec.key
            );
            assert!(!spec.label.is_empty(), "{}: sensor {:?} has an empty label", p.name, spec.key);
        }
    }

    // samples[provider][round] = values
    let mut samples: Vec<Vec<Vec<Option<f64>>>> = vec![Vec::new(); probed.len()];
    for round in 0..SAMPLES {
        if round > 0 {
            std::thread::sleep(SAMPLE_GAP);
        }
        for (index, p) in probed.iter_mut().enumerate() {
            let mut out = Vec::new();
            p.provider.sample(&mut out);
            samples[index].push(out);
        }
    }

    for (p, rounds) in probed.iter().zip(&samples) {
        for (round, values) in rounds.iter().enumerate() {
            assert_eq!(
                values.len(),
                p.specs.len(),
                "{} sample {round}: expected one value per sensor | received {} values for {} sensors",
                p.name,
                values.len(),
                p.specs.len()
            );
            for (spec, value) in p.specs.iter().zip(values) {
                let Some(value) = value else { continue };
                let range = plausible_range(spec.kind);
                assert!(
                    value.is_finite() && range.contains(value),
                    "{} sample {round}, {}: expected a value in {range:?} | received: {value}",
                    p.name,
                    spec.key
                );
            }
        }
        // Rates have no value on the first sample and must have one on the
        // second and third.
        for (index, spec) in p.specs.iter().enumerate() {
            if is_declared_rate(&spec.key) {
                assert_eq!(
                    rounds[0][index], None,
                    "{}: first sample of a rate must be None",
                    spec.key
                );
                for (round, values) in rounds.iter().enumerate().skip(1) {
                    assert!(
                        values[index].is_some(),
                        "{} sample {round}: expected a value | received: None",
                        spec.key
                    );
                }
            }
            // A sensor that is declared because it answered at probe time
            // answers from the first sample on.
            if is_declared_instant(&spec.key) {
                for (round, values) in rounds.iter().enumerate() {
                    assert!(
                        values[index].is_some(),
                        "{} sample {round}: expected a value | received: None",
                        spec.key
                    );
                }
            }
        }
    }
}

/// `<prefix><N>.<suffix>` with a numeric `N`, e.g. `disk0.read`.
fn is_numbered_key(key: &str, prefix: &str, suffixes: &[&str]) -> bool {
    let Some(rest) = key.strip_prefix(prefix) else { return false };
    let Some((number, suffix)) = rest.split_once('.') else { return false };
    !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()) && suffixes.contains(&suffix)
}

fn is_disk_key(key: &str, suffixes: &[&str]) -> bool {
    is_numbered_key(key, "disk", suffixes)
}

/// Rate sensors that are computed from the second sample on once declared.
fn is_declared_rate(key: &str) -> bool {
    key == "cpu.load"
        || is_disk_key(key, &["read", "write"])
        || is_numbered_key(key, "net", &["down", "up"])
}

/// Sensors with a value on every sample once declared: disk health is read
/// at probe time, and a volume is only declared if it could be read.
fn is_declared_instant(key: &str) -> bool {
    key.starts_with("memory.") || key.starts_with("volume.") || is_disk_key(key, &["temp", "life"])
}

#[test]
fn numbered_key_matchers_accept_only_their_own_keys() {
    assert!(is_disk_key("disk0.read", &["read"]));
    assert!(is_disk_key("disk12.life", &["temp", "life"]));
    assert!(!is_disk_key("disk.read", &["read"]), "missing drive number");
    assert!(!is_disk_key("disk1.write", &["read"]), "other suffix");
    assert!(!is_disk_key("diskx.read", &["read"]), "non-numeric drive number");
    assert!(!is_disk_key("net0.down", &["down"]));
    assert!(is_declared_rate("net3.up"));
    assert!(!is_declared_rate("net.up"));
    assert!(!is_declared_rate("battery.power"), "battery power may be absent or zero");
}
