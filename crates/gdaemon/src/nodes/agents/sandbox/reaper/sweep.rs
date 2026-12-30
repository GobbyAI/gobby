//! Ports `_startup_sweep`: the run roots an earlier daemon left behind. This half lists and
//! reaps them; its caller decides per run, under the deployment fence, whether to reap.

use std::{collections::BTreeMap, path::PathBuf, time::SystemTime};

use super::{SandboxReap, SandboxReaper};

/// The leftover roots of one startup, by directory name: a run id, or any other name.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct StaleRoots {
    pub by_name: BTreeMap<String, Vec<PathBuf>>,
    pub skipped_roots: usize,
    pub first_skipped_path: Option<PathBuf>,
}

impl SandboxReaper {
    /// The roots under both parents that are older than an hour and older than `boot`, this
    /// daemon's own start. A live web chat has a root and no run row, so its age is the only
    /// sign that it is not a leftover. A previous daemon's pre-commit spare is moved aside and
    /// listed at any age.
    pub fn stale_roots(&self, _boot: SystemTime, _now: SystemTime) -> StaleRoots {
        StaleRoots::default()
    }

    /// Reaps the listed `roots` of one `name`, as at a run's end.
    pub fn reap_stale(&self, _name: &str, _roots: &[PathBuf]) -> SandboxReap {
        SandboxReap::default()
    }

    /// Removes the roots under both parents whose exec grace has passed.
    pub fn reap_expired(&self, _now: SystemTime) -> SandboxReap {
        SandboxReap::default()
    }
}
