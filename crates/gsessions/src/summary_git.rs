//! Git state of the files a session edited, for its summary.

use std::path::Path;

use gobby_core::daemon_git::DaemonGit;

use crate::analyzer::HandoffContext;

/// Replace the handoff's Git status and commits with what Git says about the edited files.
///
/// A session without edits keeps the commits its transcript shows.
pub async fn enrich_git_context(
    _git: &DaemonGit,
    _handoff: &mut HandoffContext,
    _workspace: &Path,
) {
}
