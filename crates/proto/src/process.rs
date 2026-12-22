//! Running process identities, measurements and scheduling settings.

use serde::{Deserialize, Serialize};

mod read;
pub use read::{
    Sampler, image_path, inspect, open_process, pids, power_throttling, process_list,
    process_times, read_settings,
};

/// A Windows process priority class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Priority {
    /// Low priority.
    Low,
    /// Below normal priority.
    BelowNormal,
    /// Normal priority.
    Normal,
    /// Above normal priority.
    AboveNormal,
    /// High priority.
    High,
    /// Realtime priority.
    Realtime,
}

/// How Windows applies execution speed throttling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Eco {
    /// Windows decides how to schedule the process.
    System,
    /// EcoQoS is explicitly enabled.
    On,
    /// EcoQoS is explicitly disabled.
    Off,
}

/// Independent process scheduling settings. A missing value was not read
/// or requests no change, depending on the operation.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    /// Process priority class.
    pub priority: Option<Priority>,
    /// Execution speed throttling.
    pub eco: Option<Eco>,
}

/// Identifies a running process even after Windows reuses its PID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ProcessId {
    /// Windows process ID.
    pub pid: u32,
    /// Process creation time as a Windows FILETIME.
    pub created: u64,
}

/// A process observed by an inspection. When a field cannot be read it is
/// missing, even when other fields are available.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProcessRow {
    /// Executable file name.
    pub name: String,
    /// Full executable path.
    pub path: Option<String>,
    /// Windows process ID.
    pub pid: u32,
    /// PID and creation time.
    pub id: Option<ProcessId>,
    /// CPU use as a percent of the whole machine between two samples.
    pub cpu: Option<f32>,
    /// Working set in bytes.
    pub memory: Option<u64>,
    /// Process priority and execution speed throttling.
    pub settings: Settings,
}
