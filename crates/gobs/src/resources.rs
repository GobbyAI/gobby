//! Isolated resource-monitor iteration and its reported effects.

use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

pub const RESOURCE_MONITOR_INTERVAL: Duration = Duration::from_secs(300);
pub const RESOURCE_GROWTH_TOP: usize = 10;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ResourcePolicy {
    pub growth_warn_bytes: u64,
    pub runtime_max_bytes: u64,
}

impl Default for ResourcePolicy {
    fn default() -> Self {
        Self {
            growth_warn_bytes: 100 * 1024 * 1024,
            runtime_max_bytes: 50 * 1024 * 1024,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ProcessUsage {
    pub rss_bytes: Option<u64>,
    pub open_fds: Option<u64>,
}

#[derive(Debug, Default)]
pub struct LogSizes {
    _sample: (),
}

#[derive(Debug, Eq, PartialEq)]
pub struct LogGrowth {
    pub total_bytes: u64,
    pub largest: Vec<(OsString, u64)>,
    pub process: ProcessUsage,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RuntimeOutput {
    Unchanged,
    WithinLimit,
    OverLimit,
}

#[derive(Debug)]
pub struct ResourceOutcome {
    pub sizes: LogSizes,
    pub growth: Option<LogGrowth>,
    pub runtime_output: RuntimeOutput,
}

pub fn resource_monitor(
    _logs_dir: &Path,
    _runtime_log: &Path,
    _previous: Option<&LogSizes>,
    _policy: ResourcePolicy,
    _sample_process: impl FnOnce() -> ProcessUsage,
) -> ResourceOutcome {
    ResourceOutcome {
        sizes: LogSizes::default(),
        growth: None,
        runtime_output: RuntimeOutput::Unchanged,
    }
}
