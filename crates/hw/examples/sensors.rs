//! Manual check of the driverless providers: probes the machine, samples
//! twice one second apart (rates need two reads) and prints every sensor,
//! then the system information.
//!
//! Run with `cargo run -p syspilot-hw --release --example sensors`.

mod support;

use std::time::{Duration, Instant};

use support::{print_sections, print_sensors, private_bytes};
use syspilot_hw::Hub;
use syspilot_hw::os;
use syspilot_hw::sysinfo;

fn main() {
    println!("private memory at start: {} KiB", private_bytes() / 1024);

    // Probe each provider on its own to see where the time goes.
    let mut providers = Vec::new();
    let started = Instant::now();
    for &(name, probe) in os::PROBES {
        let provider_started = Instant::now();
        let found = probe();
        println!(
            "probe {name}: {:?} ({}), private memory {} KiB",
            provider_started.elapsed(),
            if found.is_some() { "found" } else { "nothing" },
            private_bytes() / 1024
        );
        providers.extend(found);
    }
    let probe_time = started.elapsed();

    let mut hub = Hub::new(providers, 1);
    let started = Instant::now();
    hub.sample();
    let first_sample_time = started.elapsed();

    std::thread::sleep(Duration::from_secs(1));
    let started = Instant::now();
    hub.sample();
    let second_sample_time = started.elapsed();

    print_sensors(&hub);

    println!("\nprobe (all): {probe_time:?}");
    println!("first sample: {first_sample_time:?}");
    println!("second sample: {second_sample_time:?}");
    println!("private memory at end: {} KiB", private_bytes() / 1024);
    // The service drops its hub when the last subscriber leaves; check that
    // the providers give their memory back.
    drop(hub);
    println!("private memory after dropping the hub: {} KiB", private_bytes() / 1024);

    let started = Instant::now();
    let info = sysinfo::collect();
    let collect_time = started.elapsed();
    let summary = &info.summary;
    println!("\n=== system information ===");
    println!("computer: {}", summary.computer);
    println!("model:    {}", summary.model);
    println!("cpu:      {}", summary.cpu);
    println!("gpus:     {}", summary.gpus.join("; "));
    println!("memory:   {} bytes", summary.memory_bytes);
    println!("os:       {}", summary.os);
    println!("bios:     {}", summary.bios);
    print_sections(&info.sections);
    println!("\nsysinfo::collect: {collect_time:?}, private memory {} KiB", private_bytes() / 1024);
}
