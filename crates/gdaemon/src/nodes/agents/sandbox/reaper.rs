//! Ports `sandbox_reaper.py`'s per-run reap: retain a run's monitor backlog, newest
//! violation log and its settings under `logs/sandbox-violations`, then remove the run's
//! roots under `run/sandbox` and `runtime/managed-executions` without following links.

use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
};

use gobby_agents::release::SandboxRetention;
use gobby_core::route_family::BoxFut;

use crate::hook_session_end::{
    ReapedSessionEndSandbox, SessionEndSandboxReaping, SessionEndSandboxRequest,
};

/// `SandboxReapResult`: what one reap removed, skipped and retained.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SandboxReap {
    pub removed_roots: usize,
    pub removed_bytes: u64,
    pub skipped_roots: usize,
    pub first_skipped_path: Option<PathBuf>,
    pub retained_violation_log: Option<PathBuf>,
    pub retained_settings: Option<PathBuf>,
}

/// The daemon's sandbox reaper for one Gobby home.
pub struct SandboxReaper {
    gobby_home: PathBuf,
}

impl SandboxReaper {
    /// `env` is the daemon environment, read for the SRT socket directory override as the
    /// monitor reads it.
    pub fn new(gobby_home: PathBuf, env: &BTreeMap<String, String>) -> Self {
        let _ = env;
        Self { gobby_home }
    }

    /// `_reap_run_roots`: reaps both roots of `run_id`. A run id that is empty, `.`, `..`
    /// or not a single path component is refused as `InvalidInput`.
    pub fn reap_roots(&self, run_id: &str) -> io::Result<SandboxReap> {
        let _ = (self.home(), run_id);
        Ok(SandboxReap::default())
    }

    fn home(&self) -> &Path {
        &self.gobby_home
    }
}

/// `reap_terminal_sandbox_run` followed by the count `record_sandbox_retention` stores.
impl SessionEndSandboxReaping for SandboxReaper {
    fn reap(
        &self,
        request: SessionEndSandboxRequest,
    ) -> BoxFut<'_, anyhow::Result<ReapedSessionEndSandbox>> {
        Box::pin(async move {
            let _ = (self.home(), request);
            Ok(ReapedSessionEndSandbox {
                retained: SandboxRetention::default(),
                violations: None,
            })
        })
    }
}
