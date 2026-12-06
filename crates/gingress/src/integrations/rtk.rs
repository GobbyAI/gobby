//! RTK executable discovery and compatibility checks.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const RTK_MINIMUM_VERSION: (u64, u64, u64) = (0, 45, 0);
pub const REWRITE_CONTRACT_MARKER: &str = "Raw command to rewrite";
pub const PROBE_OUTPUT_LIMIT: usize = 32 * 1024;
pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RtkProbe {
    pub path: PathBuf,
    pub version: Option<String>,
    pub compatible: bool,
    pub error: Option<String>,
}

pub struct ProbeOutput {
    pub status: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

pub trait ProbeRunner {
    /// Run literal argv. Return `None` on timeout or process failure.
    fn run(&self, argv: &[OsString], timeout: Duration) -> Option<ProbeOutput>;
}

pub fn managed_rtk_path(_: &Path) -> PathBuf {
    PathBuf::new()
}

pub fn rtk_candidates(_: &HashMap<OsString, OsString>, _: &Path) -> Vec<PathBuf> {
    Vec::new()
}

pub fn probe_rtk(_: &impl ProbeRunner, path: &Path, _: Duration) -> RtkProbe {
    RtkProbe {
        path: path.to_path_buf(),
        version: None,
        compatible: false,
        error: None,
    }
}

#[derive(Default)]
pub struct RtkProbeCache;

impl RtkProbeCache {
    pub fn probe(
        &self,
        runner: &impl ProbeRunner,
        candidate: &Path,
        timeout: Duration,
    ) -> RtkProbe {
        probe_rtk(runner, candidate, timeout)
    }

    pub fn clear(&self) {}
}

pub fn resolve_rtk(
    _: &RtkProbeCache,
    _: &impl ProbeRunner,
    _: &HashMap<OsString, OsString>,
    _: &Path,
    _: Duration,
) -> Option<RtkProbe> {
    None
}
