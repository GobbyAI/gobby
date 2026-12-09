//! Auto-link service on an already-admitted checkout and project.

use gobby_core::daemon_git::DaemonGit;
use gobby_core::postgres_pool::Pool;

use super::authority::AuthorizedAutoLink;
use super::{AutoLinkResult, CommitError};

pub(super) async fn auto_link_authorized(
    _pool: &Pool,
    _admitted: &AuthorizedAutoLink,
    _since: Option<&str>,
    _git: &DaemonGit,
) -> Result<AutoLinkResult, CommitError> {
    Ok(AutoLinkResult::default())
}

#[cfg(test)]
#[path = "service/tests.rs"]
mod tests;
