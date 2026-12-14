//! Git-derived paths for the linked commit set and its delivery candidate.

use std::collections::BTreeSet;
use std::path::Path;

use gobby_core::daemon_git::DaemonGit;

use super::DiffError;

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct NetCommitPaths {
    pub(crate) changed: BTreeSet<String>,
    pub(crate) deleted: BTreeSet<String>,
    pub(crate) undelivered: Vec<String>,
}

pub(crate) async fn collect_net_commit_paths(
    _git: &DaemonGit,
    _root: &Path,
    _linked: &[String],
    _candidate: Option<&str>,
) -> Result<NetCommitPaths, DiffError> {
    Ok(NetCommitPaths::default())
}
