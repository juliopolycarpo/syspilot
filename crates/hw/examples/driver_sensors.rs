//! Manual check of the PawnIO-backed providers: probes the driver, prints the
//! state, the features and the memory module sections, samples the hub three
//! times one second apart (power needs two reads of its provider, which the
//! hub makes every second tick) and prints every sensor, then the probe time
//! and the process's private memory.
//!
//! It only reads. Run it from an elevated shell, with the modules fetched by
//! `cargo xtask fetch-modules`:
//! `cargo run -p syspilot-hw --release --example driver_sensors [modules-dir]`.
//! Do not build it with the `spd-paging` feature on a machine that has memory
//! modules: that feature adds an SMBus write.

mod support;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use support::{print_sections, print_sensors, private_bytes};
use syspilot_hw::Hub;
use syspilot_hw::driver;

fn main() {
    let modules_dir = std::env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../pawnio-modules"));
    println!("private memory at start: {} KiB", private_bytes() / 1024);

    let started = Instant::now();
    let probed = driver::probe(&modules_dir);
    let probe_time = started.elapsed();

    println!("\ndriver: {:?}", probed.state);
    for feature in &probed.features {
        println!(
            "  {:<15} {:<12} {}\n  {:<15} {}",
            feature.key,
            if feature.available { "available" } else { "unavailable" },
            feature.title,
            "",
            feature.detail
        );
    }
    print_sections(&probed.info);

    let mut hub = Hub::new(probed.providers, 1);
    // The processor and the Super I/O are read every second tick, so three
    // ticks give power its two reads.
    for tick in 0..3 {
        if tick > 0 {
            std::thread::sleep(Duration::from_secs(1));
        }
        hub.sample();
    }

    print_sensors(&hub);

    println!("\nprobe time: {probe_time:?}");
    println!("private memory with the hub: {} KiB", private_bytes() / 1024);
    drop(hub);
    println!("private memory after dropping the hub: {} KiB", private_bytes() / 1024);
}
