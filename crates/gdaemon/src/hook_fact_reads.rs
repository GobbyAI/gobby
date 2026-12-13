//! Owner reads for dormant native hook facts.

use std::sync::Arc;
use std::time::{Duration, Instant};

use gobby_core::git_child::{GitChildError, GitOutput};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_workflows::engine::FactReads;
use gobby_workflows::engine::observers::Read;
use gobby_workflows::seams::NodeCheckoutBackend;
use uuid::Uuid;

#[cfg(test)]
#[path = "hook_fact_reads_tests.rs"]
mod tests;

/// Fact reads bound to one admitted hook delivery.
pub struct HookFactReads<B> {
    _pool: Arc<Pool>,
    _scope: EpochScope,
    _project: Uuid,
    _session: Uuid,
    _local_machine: Option<Uuid>,
    _deadline: Instant,
    _open_node: Arc<dyn Fn() -> B + Send + Sync>,
}

impl<B: NodeCheckoutBackend + Send + 'static> HookFactReads<B> {
    /// Bind verified delivery identities and the checkout reader factory.
    pub fn new(
        pool: Arc<Pool>,
        scope: EpochScope,
        project: Uuid,
        session: Uuid,
        local_machine: Option<Uuid>,
        deadline: Instant,
        open_node: impl Fn() -> B + Send + Sync + 'static,
    ) -> Self {
        Self {
            _pool: pool,
            _scope: scope,
            _project: project,
            _session: session,
            _local_machine: local_machine,
            _deadline: deadline,
            _open_node: Arc::new(open_node),
        }
    }
}

impl<B: NodeCheckoutBackend + Send + 'static> FactReads for HookFactReads<B> {
    fn checkout_root<'a>(&'a self, _raw: &'a str) -> BoxFut<'a, Read<String>> {
        Box::pin(async { Read::Unavailable })
    }

    fn worktree_branch_owner<'a>(
        &'a self,
        _project_id: &'a str,
        _branch: &'a str,
    ) -> BoxFut<'a, Read<Option<String>>> {
        Box::pin(async { Read::Unavailable })
    }

    fn clone_branch_owner<'a>(
        &'a self,
        _project_id: &'a str,
        _branch: &'a str,
    ) -> BoxFut<'a, Read<Option<String>>> {
        Box::pin(async { Read::Unavailable })
    }

    fn git<'a>(
        &'a self,
        _cwd: &'a str,
        _args: &'a [&'a str],
        _timeout: Duration,
    ) -> BoxFut<'a, Result<GitOutput, GitChildError>> {
        Box::pin(async { Err(GitChildError::SpawnFailed) })
    }

    fn main_checkout_target<'a>(
        &'a self,
        _project_id: &'a str,
    ) -> BoxFut<'a, Read<(String, String)>> {
        Box::pin(async { Read::Unavailable })
    }

    fn session_has_capability<'a>(
        &'a self,
        _session_id: &'a str,
        _capability: &'a str,
    ) -> BoxFut<'a, Read<bool>> {
        Box::pin(async { Read::Unavailable })
    }

    fn active_coordination_wait_count<'a>(&'a self, _session_id: &'a str) -> BoxFut<'a, Read<u64>> {
        Box::pin(async { Read::Unavailable })
    }

    fn has_active_agent_wait<'a>(&'a self, _session_id: &'a str) -> BoxFut<'a, Read<bool>> {
        Box::pin(async { Read::Unavailable })
    }

    fn all_tasks_have_durable_stop_wait<'a>(
        &'a self,
        _task_ids: &'a [&'a str],
    ) -> BoxFut<'a, Read<bool>> {
        Box::pin(async { Read::Unavailable })
    }
}
