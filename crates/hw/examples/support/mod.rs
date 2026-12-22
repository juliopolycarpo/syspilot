//! What the `sensors` and `driver_sensors` examples both print.

use syspilot_hw::Hub;
use syspilot_proto::message::InfoSection;
use windows_sys::Win32::System::ProcessStatus::{
    K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

/// Private (committed, not shared) bytes of this process.
pub fn private_bytes() -> usize {
    let mut counters = PROCESS_MEMORY_COUNTERS_EX {
        cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        PageFaultCount: 0,
        PeakWorkingSetSize: 0,
        WorkingSetSize: 0,
        QuotaPeakPagedPoolUsage: 0,
        QuotaPagedPoolUsage: 0,
        QuotaPeakNonPagedPoolUsage: 0,
        QuotaNonPagedPoolUsage: 0,
        PagefileUsage: 0,
        PeakPagefileUsage: 0,
        PrivateUsage: 0,
    };
    // SAFETY: `GetCurrentProcess` has no preconditions; it returns a pseudo
    // handle for this process, which needs no closing.
    let process = unsafe { GetCurrentProcess() };
    // SAFETY: `process` is that always-valid pseudo handle; `counters` is a
    // valid `PROCESS_MEMORY_COUNTERS_EX` whose size is passed in `cb`, which
    // the API accepts through the base `PROCESS_MEMORY_COUNTERS` pointer.
    let ok = unsafe {
        K32GetProcessMemoryInfo(
            process,
            std::ptr::from_mut(&mut counters).cast::<PROCESS_MEMORY_COUNTERS>(),
            counters.cb,
        )
    };
    if ok == 0 { 0 } else { counters.PrivateUsage }
}

/// Prints every sensor of `hub` with its latest value, grouped by device.
pub fn print_sensors(hub: &Hub) {
    let list = hub.list();
    println!("\n{} sensors on {} devices", list.sensors.len(), list.devices.len());
    for (index, device) in list.devices.iter().enumerate() {
        println!("\n[{:?}] {}", device.class, device.name);
        for sensor in list.sensors.iter().filter(|sensor| sensor.device as usize == index) {
            let value = match hub.values()[sensor.id as usize] {
                Some(value) => format!("{value:.2} {}", sensor.kind.unit()),
                None => "n/a".to_owned(),
            };
            println!("  {:<24} {:<28} {value}", sensor.key, sensor.label);
        }
    }
}

/// Prints the rows of each information section under its title.
pub fn print_sections(sections: &[InfoSection]) {
    for section in sections {
        println!("\n[{}]", section.title);
        for (label, value) in &section.rows {
            println!("  {label:<22} {value}");
        }
    }
}
