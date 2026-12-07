//! Isolated resource-monitor iteration and its reported effects.

#[cfg(unix)]
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::time::Duration;

#[cfg(unix)]
type FileIdentity = (u64, u64);

#[cfg(unix)]
#[derive(Debug)]
struct LogSize {
    name: OsString,
    bytes: u64,
    order: usize,
}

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

#[derive(Debug)]
#[cfg_attr(not(unix), derive(Default))]
pub enum LogSizes {
    #[cfg(unix)]
    Sampled(LogSample),
    #[cfg_attr(not(unix), default)]
    Unsupported,
}

#[cfg(unix)]
#[derive(Debug, Default)]
pub struct LogSample {
    files: HashMap<FileIdentity, LogSize>,
}

#[cfg(unix)]
impl Default for LogSizes {
    fn default() -> Self {
        Self::Sampled(LogSample::default())
    }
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
    logs_dir: &Path,
    runtime_log: &Path,
    previous: Option<&LogSizes>,
    policy: ResourcePolicy,
    sample_process: impl FnOnce() -> ProcessUsage,
) -> ResourceOutcome {
    let sizes = sample_log_sizes(logs_dir);
    let growth = log_growth(&sizes, previous, policy.growth_warn_bytes, sample_process);
    let runtime_output = match fs::metadata(runtime_log) {
        Ok(metadata) if metadata.len() > policy.runtime_max_bytes => RuntimeOutput::OverLimit,
        Ok(_) => RuntimeOutput::WithinLimit,
        Err(error) if error.kind() == ErrorKind::NotFound => RuntimeOutput::WithinLimit,
        Err(_) => RuntimeOutput::Unchanged,
    };
    ResourceOutcome {
        sizes,
        growth,
        runtime_output,
    }
}

#[cfg(unix)]
fn log_growth(
    sizes: &LogSizes,
    previous: Option<&LogSizes>,
    growth_warn_bytes: u64,
    sample_process: impl FnOnce() -> ProcessUsage,
) -> Option<LogGrowth> {
    if let (LogSizes::Sampled(sizes), Some(LogSizes::Sampled(previous))) = (sizes, previous) {
        let mut deltas = Vec::new();
        let mut total_bytes = 0_u64;
        for (identity, size) in &sizes.files {
            let previous_size = previous.files.get(identity).map_or(0, |size| size.bytes);
            if size.bytes > previous_size {
                let delta = size.bytes - previous_size;
                total_bytes = total_bytes.saturating_add(delta);
                deltas.push((size, delta));
            }
        }
        if total_bytes < growth_warn_bytes {
            return None;
        }
        deltas.sort_unstable_by_key(|(size, delta)| (std::cmp::Reverse(*delta), size.order));
        Some(LogGrowth {
            total_bytes,
            largest: deltas
                .into_iter()
                .take(RESOURCE_GROWTH_TOP)
                .map(|(size, delta)| (size.name.clone(), delta))
                .collect(),
            process: sample_process(),
        })
    } else {
        None
    }
}

#[cfg(unix)]
fn sample_log_sizes(logs_dir: &Path) -> LogSizes {
    use std::os::unix::fs::MetadataExt;

    let mut sizes = LogSample::default();
    let Ok(entries) = fs::read_dir(logs_dir) else {
        return LogSizes::Sampled(sizes);
    };
    for (index, entry) in entries.flatten().enumerate() {
        let Ok(metadata) = fs::metadata(entry.path()) else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let identity = (metadata.dev(), metadata.ino());
        let order = sizes.files.get(&identity).map_or(index, |size| size.order);
        sizes.files.insert(
            identity,
            LogSize {
                name: entry.file_name(),
                bytes: metadata.len(),
                order,
            },
        );
    }
    LogSizes::Sampled(sizes)
}

#[cfg(not(unix))]
fn sample_log_sizes(_logs_dir: &Path) -> LogSizes {
    LogSizes::Unsupported
}

#[cfg(not(unix))]
fn log_growth(
    _sizes: &LogSizes,
    _previous: Option<&LogSizes>,
    _growth_warn_bytes: u64,
    _sample_process: impl FnOnce() -> ProcessUsage,
) -> Option<LogGrowth> {
    None
}
