//! Sensor providers that read the operating system directly and need no
//! kernel driver.
//!
//! Each provider module has a `probe()` that returns its provider, or
//! nothing when the machine has no such hardware. [`probe`] runs them all.
//! Probing may open handles and performance counter queries. It starts no
//! timer, and only [`storage`] starts a thread: `syspilot-drive-health`, which
//! reads drive health so that a slow drive doesn't hold up a sample (decision
//! 85). Every other read happens inside [`Provider::sample`].

pub mod battery;
pub(crate) mod bytes;
pub mod cpu;
pub mod gpu;
pub mod memory;
pub mod network;
#[cfg(test)]
pub(crate) mod pdh_reference;
pub(crate) mod perf;
pub(crate) mod processor_records;
pub(crate) mod rate;
pub(crate) mod registry;
#[cfg(test)]
pub(crate) mod script;
pub mod storage;
pub(crate) mod text;
pub mod thermal;
pub mod volumes;

use crate::hub::Provider;

/// A module's probe: its provider, or none if the machine lacks the hardware.
pub type ProbeFn = fn() -> Option<Box<dyn Provider>>;

/// Every module's probe by module name, in the order [`probe`] runs them.
/// Exposed so tools can time or test one module at a time.
pub const PROBES: &[(&str, ProbeFn)] = &[
    ("cpu", cpu::probe),
    ("memory", memory::probe),
    ("gpu", gpu::probe),
    ("storage", storage::probe),
    ("volumes", volumes::probe),
    ("network", network::probe),
    ("battery", battery::probe),
    ("thermal", thermal::probe),
];

/// A provider as a probe returns it, for `Option::map`.
fn boxed(provider: impl Provider + 'static) -> Box<dyn Provider> {
    Box::new(provider)
}

/// Constructs every provider that finds hardware on this machine.
pub fn probe() -> Vec<Box<dyn Provider>> {
    PROBES.iter().filter_map(|(_, probe)| probe()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::SensorSpec;

    struct Silent;

    impl Provider for Silent {
        fn sensors(&self) -> Vec<SensorSpec> {
            Vec::new()
        }

        fn sample(&mut self, _: &mut Vec<Option<f64>>) {}

        fn period_secs(&self) -> u32 {
            7
        }
    }

    #[test]
    fn boxed_keeps_the_provider_it_was_given() {
        assert_eq!(boxed(Silent).period_secs(), 7);
    }
}
