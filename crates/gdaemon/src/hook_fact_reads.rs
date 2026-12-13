//! Owner reads for dormant native hook facts.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gobby_agents::checkout_reads::{clone_branch_owner, worktree_branch_owner};
use gobby_core::git_child::{GitChildError, GitExit, GitOutput};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_ingress::project_checkouts::checkouts_for_machine;
use gobby_sessions::variables::effective_agent_role;
use gobby_templates::{DefinitionUnread, enabled_definition};
use gobby_workflows::engine::observers::Read;
use gobby_workflows::engine::{
    ClaimedTaskCarriers, FactReads, FoundWorkAssistantRow, FoundWorkLinkedTask, OwnershipReadError,
    PathOwners, UnclaimedFoundWorkRow,
};
use gobby_workflows::seams::{CheckoutReads, LocalCheckout, NodeCheckoutBackend, PathKind};
use time::OffsetDateTime;
use uuid::Uuid;

#[cfg(test)]
#[path = "hook_fact_reads_tests.rs"]
mod tests;

const MAIN_CHECKOUT_GIT_TIMEOUT: Duration = Duration::from_secs(10);

/// Fact reads bound to one admitted hook delivery.
pub struct HookFactReads<B> {
    pool: Arc<Pool>,
    scope: EpochScope,
    project: Uuid,
    session: Uuid,
    local_machine: Option<Uuid>,
    deadline: Instant,
    open_node: Arc<dyn Fn() -> B + Send + Sync>,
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
            pool,
            scope,
            project,
            session,
            local_machine,
            deadline,
            open_node: Arc::new(open_node),
        }
    }

    fn admitted_machine(&self, project: &str) -> Option<Uuid> {
        if project.parse::<Uuid>().ok() != Some(self.project) {
            return None;
        }
        match self.scope {
            EpochScope::Local => self.local_machine,
            EpochScope::Remote(machine) => Some(machine),
        }
    }

    async fn with_checkout<T: Send + 'static>(
        &self,
        cwd: String,
        deadline: Instant,
        read: impl FnOnce(&mut CheckoutReads<'_, B>, &str) -> T + Send + 'static,
    ) -> Result<T, GitChildError> {
        if deadline <= Instant::now() {
            return Err(GitChildError::TimedOut);
        }
        let scope = self.scope;
        let open_node = Arc::clone(&self.open_node);
        let work = tokio::task::spawn_blocking(move || {
            if deadline <= Instant::now() {
                return Err(GitChildError::TimedOut);
            }
            let local = LocalCheckout::default();
            let mut node = open_node();
            let mut checkout = CheckoutReads::new(scope, &cwd, &local, &mut node);
            Ok(read(&mut checkout, &cwd))
        });
        tokio::time::timeout_at(deadline.into(), work)
            .await
            .map_err(|_| GitChildError::TimedOut)?
            .map_err(|_| GitChildError::SpawnFailed)?
    }
}

impl<B: NodeCheckoutBackend + Send + 'static> FactReads for HookFactReads<B> {
    fn checkout_root<'a>(&'a self, raw: &'a str) -> BoxFut<'a, Read<String>> {
        Box::pin(async move {
            if !Path::new(raw).is_absolute() {
                return Read::Missing;
            }
            match self
                .with_checkout(raw.to_owned(), self.deadline, |checkout, path| {
                    checkout.checkout_root(Path::new(path))
                })
                .await
            {
                Ok(Ok(Some(root))) if root.is_absolute() => root
                    .into_os_string()
                    .into_string()
                    .map_or(Read::Unavailable, Read::Available),
                Ok(Ok(None)) => Read::Missing,
                _ => Read::Unavailable,
            }
        })
    }

    fn worktree_branch_owner<'a>(
        &'a self,
        project_id: &'a str,
        branch: &'a str,
    ) -> BoxFut<'a, Read<Option<String>>> {
        Box::pin(async move {
            let Some(machine) = self.admitted_machine(project_id) else {
                return Read::Unavailable;
            };
            let Ok(client) = self.pool.get().await else {
                return Read::Unavailable;
            };
            branch_owner(worktree_branch_owner(&client, self.project, machine, branch).await)
        })
    }

    fn clone_branch_owner<'a>(
        &'a self,
        project_id: &'a str,
        branch: &'a str,
    ) -> BoxFut<'a, Read<Option<String>>> {
        Box::pin(async move {
            let Some(machine) = self.admitted_machine(project_id) else {
                return Read::Unavailable;
            };
            let Ok(client) = self.pool.get().await else {
                return Read::Unavailable;
            };
            branch_owner(clone_branch_owner(&client, self.project, machine, branch).await)
        })
    }

    fn git<'a>(
        &'a self,
        cwd: &'a str,
        args: &'a [&'a str],
        timeout: Duration,
    ) -> BoxFut<'a, Result<GitOutput, GitChildError>> {
        Box::pin(async move {
            if !Path::new(cwd).is_absolute() {
                return Err(GitChildError::SpawnFailed);
            }
            let deadline = Instant::now()
                .checked_add(timeout)
                .map_or(self.deadline, |requested| self.deadline.min(requested));
            let args: Vec<_> = args.iter().copied().map(OsString::from).collect();
            self.with_checkout(cwd.to_owned(), deadline, move |checkout, cwd| {
                let path = Path::new(cwd);
                if !matches!(checkout.is_dir(path), Ok(true)) {
                    return Err(GitChildError::SpawnFailed);
                }
                let timeout = deadline.saturating_duration_since(Instant::now());
                if timeout.is_zero() {
                    return Err(GitChildError::TimedOut);
                }
                checkout
                    .run_git(path, &args, None, timeout)
                    .map_err(|_| GitChildError::SpawnFailed)?
            })
            .await?
        })
    }

    fn main_checkout_target<'a>(
        &'a self,
        project_id: &'a str,
    ) -> BoxFut<'a, Read<(String, String)>> {
        Box::pin(async move {
            let Some(machine) = self.admitted_machine(project_id) else {
                return Read::Unavailable;
            };
            let Ok(rows) = checkouts_for_machine(&self.pool, machine).await else {
                return Read::Unavailable;
            };
            let project = self.project.to_string();
            let Some(row) = rows.into_iter().find(|row| row.project_id == project) else {
                return Read::Missing;
            };
            let Ok(common) = self
                .git(
                    &row.root_path,
                    &["rev-parse", "--path-format=absolute", "--git-common-dir"],
                    MAIN_CHECKOUT_GIT_TIMEOUT,
                )
                .await
            else {
                return Read::Unavailable;
            };
            if common.status != GitExit::Code(0) {
                return Read::Unavailable;
            }
            let Ok(common) = std::str::from_utf8(&common.stdout) else {
                return Read::Unavailable;
            };
            let common = Path::new(common.trim_end_matches(['\r', '\n']));
            let Some(primary) = common
                .parent()
                .and_then(Path::to_str)
                .filter(|_| common.is_absolute())
            else {
                return Read::Unavailable;
            };
            let Ok(head) = self
                .git(
                    primary,
                    &["symbolic-ref", "--quiet", "HEAD"],
                    MAIN_CHECKOUT_GIT_TIMEOUT,
                )
                .await
            else {
                return Read::Unavailable;
            };
            match head.status {
                GitExit::Code(1) => Read::Missing,
                GitExit::Code(0) => match std::str::from_utf8(&head.stdout) {
                    Ok(reference) => reference
                        .trim()
                        .strip_prefix("refs/heads/")
                        .map_or(Read::Missing, |branch| {
                            Read::Available((primary.to_owned(), branch.to_owned()))
                        }),
                    Err(_) => Read::Unavailable,
                },
                _ => Read::Unavailable,
            }
        })
    }

    fn session_has_capability<'a>(
        &'a self,
        session_id: &'a str,
        capability: &'a str,
    ) -> BoxFut<'a, Read<bool>> {
        Box::pin(async move {
            if session_id.parse::<Uuid>().ok() != Some(self.session) {
                return Read::Unavailable;
            }
            let role =
                match effective_agent_role(&self.pool, self.session, Some(self.project)).await {
                    Ok(Some(Some(role))) => role,
                    Ok(_) => return Read::Missing,
                    Err(_) => return Read::Unavailable,
                };
            let Some(role) = role.as_str().filter(|role| !role.is_empty()) else {
                return Read::Missing;
            };
            match enabled_definition(&self.pool, role, self.project).await {
                Ok(Some(definition)) => Read::Available(definition.holds(capability)),
                Ok(None) => Read::Missing,
                Err(DefinitionUnread::Invalid) => {
                    tracing::warn!(session_id = %self.session, "invalid active agent definition");
                    Read::Missing
                }
                Err(DefinitionUnread::Failed) => Read::Unavailable,
            }
        })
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

    fn path_kinds<'a>(
        &'a self,
        _cwd: Option<&'a str>,
        _paths: &'a [&'a str],
    ) -> BoxFut<'a, Result<Vec<PathKind>, OwnershipReadError>> {
        Box::pin(async { Err(ownership_unserved()) })
    }

    fn live_path_owners<'a>(
        &'a self,
        _root: &'a str,
        _exclude_session_id: &'a str,
        _paths: Option<&'a BTreeSet<String>>,
    ) -> BoxFut<'a, Result<PathOwners, OwnershipReadError>> {
        Box::pin(async { Err(ownership_unserved()) })
    }

    fn operation_identity<'a>(
        &'a self,
        _root: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, OwnershipReadError>> {
        Box::pin(async { Err(ownership_unserved()) })
    }

    fn file_fingerprints<'a>(
        &'a self,
        _root: &'a str,
        paths: &'a BTreeSet<String>,
    ) -> BoxFut<'a, BTreeMap<String, Read<Option<String>>>> {
        Box::pin(async move {
            paths
                .iter()
                .map(|path| (path.clone(), Read::Unavailable))
                .collect()
        })
    }

    fn resolve_edit_target<'a>(
        &'a self,
        _raw: &'a str,
        _cwd: Option<&'a str>,
        _project_id: &'a str,
    ) -> BoxFut<'a, Result<Option<(String, String)>, OwnershipReadError>> {
        Box::pin(async { Err(ownership_unserved()) })
    }

    fn git_backed_targets<'a>(
        &'a self,
        _root: &'a str,
        _paths: &'a BTreeSet<String>,
    ) -> BoxFut<'a, Result<BTreeSet<String>, OwnershipReadError>> {
        Box::pin(async { Err(ownership_unserved()) })
    }

    fn claimed_task_carriers<'a>(
        &'a self,
        _session_id: &'a str,
        _root: &'a str,
        _paths: &'a BTreeSet<String>,
    ) -> BoxFut<'a, Result<ClaimedTaskCarriers, OwnershipReadError>> {
        Box::pin(async { Err(ownership_unserved()) })
    }

    fn has_calls_in_flight<'a>(
        &'a self,
        _root: &'a str,
        _current_execution_id: Option<&'a str>,
    ) -> BoxFut<'a, Read<bool>> {
        Box::pin(async { Read::Unavailable })
    }

    fn unclaimed_found_work_candidates<'a>(
        &'a self,
        _session_id: &'a str,
        _armed_after: OffsetDateTime,
    ) -> BoxFut<'a, Read<Vec<UnclaimedFoundWorkRow>>> {
        Box::pin(async { Read::Unavailable })
    }

    fn found_work_assistant_row<'a>(
        &'a self,
        _session_id: &'a str,
    ) -> BoxFut<'a, Read<FoundWorkAssistantRow>> {
        Box::pin(async { Read::Unavailable })
    }

    fn found_work_linked_tasks<'a>(
        &'a self,
        _session_id: &'a str,
    ) -> BoxFut<'a, Read<Vec<FoundWorkLinkedTask>>> {
        Box::pin(async { Read::Unavailable })
    }

    fn confirm_found_work_shirk<'a>(
        &'a self,
        _message: &'a str,
        _user_prompt: &'a str,
    ) -> BoxFut<'a, Read<bool>> {
        Box::pin(async { Read::Unavailable })
    }

    fn found_work_session_live<'a>(&'a self, _session_id: &'a str) -> BoxFut<'a, Read<bool>> {
        Box::pin(async { Read::Unavailable })
    }

    fn found_work_scratchpad_scope<'a>(
        &'a self,
        _project_path: Option<&'a str>,
        _paths: &'a [&'a str],
    ) -> BoxFut<'a, Read<bool>> {
        Box::pin(async { Read::Unavailable })
    }
}

fn ownership_unserved() -> OwnershipReadError {
    OwnershipReadError::Unavailable("ownership reads are not served".into())
}

fn branch_owner(
    result: Result<Option<Option<Uuid>>, tokio_postgres::Error>,
) -> Read<Option<String>> {
    match result {
        Ok(Some(owner)) => Read::Available(owner.map(|owner| owner.to_string())),
        Ok(None) => Read::Missing,
        Err(_) => Read::Unavailable,
    }
}
