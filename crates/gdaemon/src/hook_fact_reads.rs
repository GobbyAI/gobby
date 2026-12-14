//! Owner reads for dormant native hook facts.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gobby_agents::checkout_reads::{clone_branch_owner, worktree_branch_owner};
use gobby_agents::run_reads::has_active_agent_wait;
use gobby_core::git_child::{GitChildError, GitExit, GitOutput};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_ingress::project_checkouts::checkouts_for_machine;
use gobby_runtime::classifier::ValidationDetectionConfig;
use gobby_sessions::model::{SessionRow, TERMINAL_OWNER_STATUSES};
use gobby_sessions::stop::count_active_waits;
use gobby_sessions::store::{RowLock, SessionSelector, session_rows};
use gobby_sessions::variables::effective_agent_role;
use gobby_sessions::{fingerprint, git_blob_sha1};
use gobby_tasks::detail::read_task_durable_stop_wait;
use gobby_tasks::session_refs::{found_work_task_links, unclaimed_found_work_candidates};
use gobby_templates::{DefinitionUnread, enabled_definition};
use gobby_workflows::engine::observers::Read;
use gobby_workflows::engine::{
    ClaimedTaskCarriers, FactReads, FoundWorkAssistantRow, FoundWorkLinkedTask, OwnershipReadError,
    PathOwners, StopSessionRow, UnclaimedFoundWorkRow,
};
use gobby_workflows::evidence::{TranscriptEvidenceReads, TranscriptScope};
use gobby_workflows::seams::{CheckoutReads, LocalCheckout, NodeCheckoutBackend, PathKind};
use serde_json::{Map, Value};
use time::OffsetDateTime;
use uuid::Uuid;

mod edit_targets;
mod scratchpad_scope;
mod stop_evidence;

use edit_targets::{local_edit_target, local_git_targets, node_edit_target, node_git_targets};
use stop_evidence::StopEvidence;

#[cfg(test)]
#[path = "hook_fact_reads_tests.rs"]
mod tests;

const MAIN_CHECKOUT_GIT_TIMEOUT: Duration = Duration::from_secs(10);
const NODE_FINGERPRINT_READ_LIMIT: usize = 8 * 1024 * 1024;

/// Fact reads bound to one admitted hook delivery.
pub struct HookFactReads<B> {
    pool: Arc<Pool>,
    scope: EpochScope,
    project: Uuid,
    session: Uuid,
    local_machine: Option<Uuid>,
    deadline: Instant,
    open_node: Arc<dyn Fn() -> B + Send + Sync>,
    stop_evidence: Option<Arc<StopEvidence>>,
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
            stop_evidence: None,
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

    async fn found_work_session(&self, id: Uuid) -> Result<Option<SessionRow>, TransactionError> {
        self.pool
            .transaction(None, async |txn| {
                let rows =
                    session_rows(txn, SessionSelector::SessionIds(&[id]), RowLock::None).await?;
                Ok(rows.into_iter().next())
            })
            .await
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

    fn active_coordination_wait_count<'a>(&'a self, session_id: &'a str) -> BoxFut<'a, Read<u64>> {
        Box::pin(async move {
            if session_id.parse::<Uuid>().ok() != Some(self.session) {
                return Read::Unavailable;
            }
            let Ok(client) = self.pool.get().await else {
                return Read::Unavailable;
            };
            count_active_waits(&client, self.session)
                .await
                .map_or(Read::Unavailable, Read::Available)
        })
    }

    fn has_active_agent_wait<'a>(&'a self, session_id: &'a str) -> BoxFut<'a, Read<bool>> {
        Box::pin(async move {
            if session_id.parse::<Uuid>().ok() != Some(self.session) {
                return Read::Unavailable;
            }
            let Ok(client) = self.pool.get().await else {
                return Read::Unavailable;
            };
            has_active_agent_wait(&client, self.session)
                .await
                .map_or(Read::Unavailable, Read::Available)
        })
    }

    fn all_tasks_have_durable_stop_wait<'a>(
        &'a self,
        task_ids: &'a [&'a str],
    ) -> BoxFut<'a, Read<bool>> {
        Box::pin(async move {
            if task_ids.is_empty() {
                return Read::Available(false);
            }
            let Ok(client) = self.pool.get().await else {
                return Read::Unavailable;
            };
            for reference in task_ids {
                match read_task_durable_stop_wait(&client, reference, self.project).await {
                    Ok(Some(true)) => {}
                    Ok(_) => return Read::Available(false),
                    Err(_) => return Read::Unavailable,
                }
            }
            Read::Available(true)
        })
    }

    fn path_kinds<'a>(
        &'a self,
        cwd: Option<&'a str>,
        paths: &'a [&'a str],
    ) -> BoxFut<'a, Result<Vec<PathKind>, OwnershipReadError>> {
        Box::pin(async move {
            if paths.is_empty() {
                return Ok(Vec::new());
            }
            let scope = self.scope;
            let project = self.project;
            let origin = cwd.unwrap_or(paths[0]);
            if !Path::new(origin).is_absolute() {
                return Err(ownership_unavailable(
                    "path inspection needs an absolute origin",
                ));
            }
            let has_cwd = cwd.is_some();
            let paths: Vec<_> = paths.iter().map(|path| (*path).to_owned()).collect();
            self.with_checkout(origin.to_owned(), self.deadline, move |checkout, origin| {
                if matches!(scope, EpochScope::Remote(_)) {
                    if !has_cwd && paths.iter().any(|path| !Path::new(path).is_absolute()) {
                        return Err(ownership_unavailable("relative path without a checkout"));
                    }
                    let facts =
                        checkout
                            .path_facts(Some(origin), &paths, None)
                            .map_err(|error| {
                                ownership_unavailable(format!("node path inspection: {error:?}"))
                            })?;
                    if facts.project_id.parse::<Uuid>() != Ok(project) {
                        return Err(ownership_unavailable("node returned another project"));
                    }
                    return Ok(facts.files.into_iter().map(|fact| fact.kind).collect());
                }
                let root = has_cwd
                    .then(|| resolve_ownership_path(checkout, origin, None))
                    .transpose()?;
                paths
                    .iter()
                    .map(|path| local_path_kind(checkout, path, root.as_deref()))
                    .collect()
            })
            .await
            .map_err(|error| ownership_unavailable(error.to_string()))?
        })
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
        root: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, OwnershipReadError>> {
        Box::pin(async move {
            if !matches!(self.scope, EpochScope::Local) {
                return Err(ownership_unavailable(
                    "operation metadata is unavailable from the node",
                ));
            }
            let output = self
                .git(
                    root,
                    &["rev-parse", "--absolute-git-dir"],
                    MAIN_CHECKOUT_GIT_TIMEOUT,
                )
                .await
                .map_err(|error| ownership_unavailable(error.to_string()))?;
            if output.status != GitExit::Code(0) {
                return Err(ownership_unavailable(
                    "git could not locate the operation directory",
                ));
            }
            let git_dir = std::str::from_utf8(&output.stdout)
                .map_err(|error| ownership_unavailable(error.to_string()))?
                .trim();
            if !Path::new(git_dir).is_absolute() {
                return Err(ownership_unavailable(
                    "git returned a non-absolute operation directory",
                ));
            }
            self.with_checkout(git_dir.to_owned(), self.deadline, |_, git_dir| {
                local_operation_identity(Path::new(git_dir))
            })
            .await
            .map_err(|error| ownership_unavailable(error.to_string()))?
        })
    }

    fn file_fingerprints<'a>(
        &'a self,
        root: &'a str,
        paths: &'a BTreeSet<String>,
    ) -> BoxFut<'a, BTreeMap<String, Read<Option<String>>>> {
        Box::pin(async move {
            let scope = self.scope;
            let project = self.project;
            let operands = paths
                .iter()
                .filter(|path| is_checkout_relative(path))
                .cloned()
                .collect::<Vec<_>>();
            let mut reads = if Path::new(root).is_absolute() && !operands.is_empty() {
                self.with_checkout(root.to_owned(), self.deadline, move |checkout, root| {
                    if matches!(scope, EpochScope::Remote(_)) {
                        node_fingerprints(checkout, project, root, &operands)
                    } else {
                        local_fingerprints(checkout, root, operands)
                    }
                })
                .await
                .unwrap_or_default()
            } else {
                BTreeMap::new()
            };
            paths
                .iter()
                .map(|path| {
                    (
                        path.clone(),
                        reads.remove(path).unwrap_or(Read::Unavailable),
                    )
                })
                .collect()
        })
    }

    fn resolve_edit_target<'a>(
        &'a self,
        raw: &'a str,
        cwd: Option<&'a str>,
        project_id: &'a str,
    ) -> BoxFut<'a, Result<Option<(String, String)>, OwnershipReadError>> {
        Box::pin(async move {
            let project = self.project;
            if project_id.parse::<Uuid>() != Ok(project) {
                return Err(ownership_unavailable(
                    "edit project is not the admitted project",
                ));
            }
            let Some(origin) = cwd.or_else(|| Path::new(raw).is_absolute().then_some(raw)) else {
                return Err(ownership_unavailable("edit target has no absolute origin"));
            };
            if !Path::new(origin).is_absolute() {
                return Err(ownership_unavailable(
                    "edit inspection needs an absolute origin",
                ));
            }
            let scope = self.scope;
            let has_cwd = cwd.is_some();
            let operand = raw.to_owned();
            self.with_checkout(
                origin.to_owned(),
                self.deadline,
                move |checkout, origin| match scope {
                    EpochScope::Local => local_edit_target(
                        checkout,
                        &operand,
                        has_cwd.then(|| Path::new(origin)),
                        project,
                    ),
                    EpochScope::Remote(_) => node_edit_target(checkout, origin, operand, project),
                },
            )
            .await
            .map_err(|error| ownership_unavailable(error.to_string()))?
        })
    }

    fn git_backed_targets<'a>(
        &'a self,
        root: &'a str,
        paths: &'a BTreeSet<String>,
    ) -> BoxFut<'a, Result<BTreeSet<String>, OwnershipReadError>> {
        Box::pin(async move {
            if paths.is_empty() {
                return Ok(BTreeSet::new());
            }
            if !Path::new(root).is_absolute()
                || paths
                    .iter()
                    .any(|path| path != "." && !is_checkout_relative(path))
            {
                return Err(ownership_unavailable(
                    "invalid checkout-relative Git targets",
                ));
            }
            let scope = self.scope;
            let project = self.project;
            let deadline = self.deadline;
            let operands = paths.clone();
            Ok(self
                .with_checkout(
                    root.to_owned(),
                    deadline,
                    move |checkout, root| match scope {
                        EpochScope::Local => local_git_targets(checkout, root, operands, deadline),
                        EpochScope::Remote(_) => {
                            node_git_targets(checkout, root, operands, project)
                        }
                    },
                )
                .await
                .unwrap_or_else(|_| paths.clone()))
        })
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
        root: &'a str,
        current_execution_id: Option<&'a str>,
    ) -> BoxFut<'a, Read<bool>> {
        Box::pin(async move {
            let available = async {
                let client = self.pool.get().await.ok()?;
                let rows = client
                    .query(
                        "SELECT call.entry FROM session_variables AS vars
                         CROSS JOIN LATERAL jsonb_each(CASE
                             WHEN jsonb_typeof(vars.variables -> 'worktree_shell_calls') = 'object'
                             THEN vars.variables -> 'worktree_shell_calls' ELSE '{}'::jsonb END
                         ) AS call(id, entry)
                         WHERE call.entry -> 'root' = to_jsonb($1::text)
                           AND ($2::text IS NULL OR (call.id <> $2 AND NOT starts_with(call.id, 'edit:' || $2 || ':')))",
                        &[&root, &current_execution_id],
                    )
                    .await
                    .ok()?;
                let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
                for row in rows {
                    let entry: Value = row.try_get(0).ok()?;
                    if entry["pending_receipt"] == true || entry["output_path"].is_string() {
                        return Some(true);
                    }
                    let started_at = match entry.get("started_at") {
                        None => Some(0.0),
                        Some(Value::Bool(flag)) => Some(f64::from(u8::from(*flag))),
                        Some(Value::String(text)) => text.trim().parse().ok(),
                        Some(value) => value.as_f64(),
                    }
                    .filter(|at| at.is_finite())?;
                    if now - started_at < 600.0 {
                        return Some(true);
                    }
                }
                Some(false)
            }.await;
            available.map_or(Read::Unavailable, Read::Available)
        })
    }

    fn unclaimed_found_work_candidates<'a>(
        &'a self,
        session_id: &'a str,
        armed_after: OffsetDateTime,
    ) -> BoxFut<'a, Read<Vec<UnclaimedFoundWorkRow>>> {
        Box::pin(async move {
            if session_id.parse::<Uuid>() != Ok(self.session) {
                return Read::Unavailable;
            }
            let Some(cutoff) = chrono::DateTime::from_timestamp(
                armed_after.unix_timestamp(),
                armed_after.nanosecond(),
            ) else {
                return Read::Unavailable;
            };
            let Ok(client) = self.pool.get().await else {
                return Read::Unavailable;
            };
            match unclaimed_found_work_candidates(
                &**client,
                self.session,
                cutoff,
                &TERMINAL_OWNER_STATUSES,
            )
            .await
            {
                Ok(rows) => Read::Available(
                    rows.into_iter()
                        .map(|row| UnclaimedFoundWorkRow {
                            seq_num: row.seq_num,
                            labels: row.labels,
                        })
                        .collect(),
                ),
                Err(_) => Read::Unavailable,
            }
        })
    }

    fn found_work_assistant_row<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFut<'a, Read<FoundWorkAssistantRow>> {
        Box::pin(async move {
            if session_id.parse::<Uuid>() != Ok(self.session) {
                return Read::Unavailable;
            }
            match self.found_work_session(self.session).await {
                Ok(Some(row)) => Read::Available(FoundWorkAssistantRow {
                    last_assistant_content: row.last_assistant_content,
                    handoff_markdown: row.handoff_markdown,
                }),
                Ok(None) => Read::Missing,
                Err(_) => Read::Unavailable,
            }
        })
    }

    fn found_work_linked_tasks<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFut<'a, Read<Vec<FoundWorkLinkedTask>>> {
        Box::pin(async move {
            if session_id.parse::<Uuid>() != Ok(self.session) {
                return Read::Unavailable;
            }
            let Ok(client) = self.pool.get().await else {
                return Read::Unavailable;
            };
            let Ok(rows) = found_work_task_links(&**client, self.session).await else {
                return Read::Unavailable;
            };
            let linked = rows
                .into_iter()
                .map(|row| {
                    Ok(FoundWorkLinkedTask {
                        created_in_session_id: row.created_in_session_id.map(|id| id.to_string()),
                        closed_in_session_id: row.closed_in_session_id.map(|id| id.to_string()),
                        closed_at: row.closed_at.map(found_work_timestamp).transpose()?,
                        labels: row.labels,
                        action: row.action,
                        link_created_at: Some(found_work_timestamp(row.link_created_at)?),
                        created_at: Some(found_work_timestamp(row.created_at)?),
                        title: row.title,
                        description: row.description,
                        delegated_to_session_id: row
                            .delegated_to_session_id
                            .map(|id| id.to_string()),
                    })
                })
                .collect::<Result<Vec<_>, time::error::ComponentRange>>();
            match linked {
                Ok(rows) => Read::Available(rows),
                Err(_) => Read::Unavailable,
            }
        })
    }

    fn found_work_stop_session<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFut<'a, Read<StopSessionRow>> {
        Box::pin(self.read_stop_session(session_id))
    }

    fn found_work_validation_settings(&self) -> BoxFut<'_, Read<ValidationDetectionConfig>> {
        Box::pin(async { self.read_validation_settings() })
    }

    fn found_work_project_metadata<'a>(
        &'a self,
        project_path: &'a str,
    ) -> BoxFut<'a, Read<Map<String, Value>>> {
        Box::pin(self.read_project_metadata(project_path))
    }

    fn found_work_transcript<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFut<'a, Read<(TranscriptScope, Box<dyn TranscriptEvidenceReads + Send>)>> {
        Box::pin(self.read_stop_transcript(session_id))
    }

    fn confirm_found_work_shirk<'a>(
        &'a self,
        _message: &'a str,
        _user_prompt: &'a str,
    ) -> BoxFut<'a, Read<bool>> {
        Box::pin(async { Read::Unavailable })
    }

    fn found_work_session_live<'a>(&'a self, session_id: &'a str) -> BoxFut<'a, Read<bool>> {
        Box::pin(async move {
            let Ok(id) = session_id.parse::<Uuid>() else {
                return Read::Unavailable;
            };
            match self.found_work_session(id).await {
                Ok(Some(row)) => Read::Available(
                    row.status
                        .as_deref()
                        .is_some_and(|status| TERMINAL_OWNER_STATUSES.contains(&status)),
                ),
                Ok(None) => Read::Missing,
                Err(_) => Read::Unavailable,
            }
        })
    }

    fn found_work_scratchpad_scope<'a>(
        &'a self,
        project_path: Option<&'a str>,
        paths: &'a [&'a str],
    ) -> BoxFut<'a, Read<bool>> {
        Box::pin(async move {
            if !matches!(self.scope, EpochScope::Local) {
                return Read::Unavailable;
            }
            let Some(first) = paths.first() else {
                return Read::Available(false);
            };
            let origin = project_path.unwrap_or(first).to_owned();
            let project_path = project_path.map(str::to_owned);
            let paths: Vec<_> = paths.iter().map(|path| (*path).to_owned()).collect();
            match self
                .with_checkout(origin, self.deadline, move |checkout, _| {
                    scratchpad_scope::read_local(checkout, project_path.as_deref(), &paths)
                })
                .await
            {
                Ok(Ok(scratchpad)) => Read::Available(scratchpad),
                Ok(Err(_)) | Err(_) => Read::Unavailable,
            }
        })
    }
}

fn found_work_timestamp(
    timestamp: chrono::DateTime<chrono::Utc>,
) -> Result<OffsetDateTime, time::error::ComponentRange> {
    OffsetDateTime::from_unix_timestamp(timestamp.timestamp())?
        .replace_nanosecond(timestamp.timestamp_subsec_nanos())
}

fn ownership_unserved() -> OwnershipReadError {
    OwnershipReadError::Unavailable("ownership reads are not served".into())
}

fn ownership_unavailable(detail: impl Into<String>) -> OwnershipReadError {
    OwnershipReadError::Unavailable(detail.into())
}

fn resolve_ownership_path<B: NodeCheckoutBackend>(
    checkout: &mut CheckoutReads<'_, B>,
    path: &str,
    root: Option<&Path>,
) -> Result<PathBuf, OwnershipReadError> {
    checkout
        .resolve_tool_path(path, root)
        .map_err(|error| ownership_unavailable(format!("path resolution: {error:?}")))?
        .ok_or_else(|| ownership_unavailable("path inspection could not resolve the operand"))
}

fn local_path_kind<B: NodeCheckoutBackend>(
    checkout: &mut CheckoutReads<'_, B>,
    path: &str,
    root: Option<&Path>,
) -> Result<PathKind, OwnershipReadError> {
    let resolved = resolve_ownership_path(checkout, path, root)?;
    if root.is_some_and(|root| !resolved.starts_with(root)) {
        return Ok(PathKind::Outside);
    }
    match resolved.metadata() {
        Ok(metadata) if metadata.is_file() => Ok(PathKind::File),
        Ok(metadata) if metadata.is_dir() => Ok(PathKind::Dir),
        Ok(_) => Ok(PathKind::Other),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            // Resolving the target of a dangling link loses evidence of its existing leaf.
            let operand = root.map_or_else(|| Path::new(path).to_owned(), |root| root.join(path));
            match operand.symlink_metadata() {
                Ok(metadata) if metadata.is_symlink() => Ok(PathKind::Other),
                Err(error) if error.kind() == ErrorKind::NotFound => Ok(PathKind::Missing),
                Err(error) => Err(ownership_unavailable(error.to_string())),
                Ok(_) => Err(ownership_unavailable("path changed during inspection")),
            }
        }
        Err(error) => Err(ownership_unavailable(error.to_string())),
    }
}

#[cfg(unix)]
fn local_operation_identity(git_dir: &Path) -> Result<Option<String>, OwnershipReadError> {
    use std::fs::OpenOptions;
    use std::io::Read as _;
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};

    for name in [
        "rebase-merge",
        "rebase-apply",
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
    ] {
        let path = git_dir.join(name);
        let metadata = match path.symlink_metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(ownership_unavailable(error.to_string())),
        };
        let (metadata, content) = if metadata.is_dir() {
            (metadata, String::new())
        } else {
            let mut file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(&path)
                .map_err(|error| ownership_unavailable(error.to_string()))?;
            let metadata = file
                .metadata()
                .map_err(|error| ownership_unavailable(error.to_string()))?;
            if !metadata.is_file() {
                return Err(ownership_unavailable(
                    "operation marker is not a regular file",
                ));
            }
            let mut content = String::new();
            file.read_to_string(&mut content)
                .map_err(|error| ownership_unavailable(error.to_string()))?;
            (metadata, content.replace("\r\n", "\n").replace('\r', "\n"))
        };
        let ctime_ns =
            i128::from(metadata.ctime()) * 1_000_000_000 + i128::from(metadata.ctime_nsec());
        let ctime_ns =
            i64::try_from(ctime_ns).map_err(|error| ownership_unavailable(error.to_string()))?;
        return serde_json::to_string(&(path, metadata.dev(), metadata.ino(), ctime_ns, content))
            .map(Some)
            .map_err(|error| ownership_unavailable(error.to_string()));
    }
    Ok(None)
}

#[cfg(not(unix))]
fn local_operation_identity(_: &Path) -> Result<Option<String>, OwnershipReadError> {
    Err(ownership_unavailable(
        "operation metadata is unavailable on this platform",
    ))
}

fn is_checkout_relative(path: &str) -> bool {
    let mut components = Path::new(path).components().peekable();
    components.peek().is_some() && components.all(|part| matches!(part, Component::Normal(_)))
}

fn local_fingerprints<B: NodeCheckoutBackend>(
    checkout: &mut CheckoutReads<'_, B>,
    root: &str,
    paths: Vec<String>,
) -> BTreeMap<String, Read<Option<String>>> {
    let Ok(root) = resolve_ownership_path(checkout, root, None) else {
        return BTreeMap::new();
    };
    if !matches!(checkout.checkout_root(&root), Ok(Some(checkout_root)) if checkout_root == root) {
        return BTreeMap::new();
    }
    paths
        .into_iter()
        .map(|path| {
            let operand = Path::new(&path);
            // Resolve the parents for confinement but leave the leaf to fingerprint, which hashes
            // a symlink's target bytes rather than opening the file it refers to.
            let read = match (operand.parent().and_then(Path::to_str), operand.file_name()) {
                (Some(""), Some(name)) => fingerprint(&root.join(name)).ok(),
                (Some(parent), Some(name)) => resolve_ownership_path(checkout, parent, Some(&root))
                    .ok()
                    .filter(|parent| parent.starts_with(&root))
                    .and_then(|parent| fingerprint(&parent.join(name)).ok()),
                _ => None,
            };
            (path, read.map_or(Read::Unavailable, Read::Available))
        })
        .collect()
}

fn node_fingerprints<B: NodeCheckoutBackend>(
    checkout: &mut CheckoutReads<'_, B>,
    project: Uuid,
    root: &str,
    paths: &[String],
) -> BTreeMap<String, Read<Option<String>>> {
    let Ok(facts) = checkout.path_facts(Some(root), paths, Some(NODE_FINGERPRINT_READ_LIMIT))
    else {
        return BTreeMap::new();
    };
    if facts.project_id.parse::<Uuid>() != Ok(project) {
        return BTreeMap::new();
    }
    let root = Path::new(root);
    facts
        .files
        .into_iter()
        .map(|fact| {
            // The node returns resolved file bytes. A changed path cannot prove what was stored
            // in the checkout's original entry, which may be a symlink.
            let read = if fact.truncated
                || fact.checkout_root.as_deref().map(Path::new) != Some(root)
                || Path::new(&fact.resolved) != root.join(&fact.path)
            {
                Read::Unavailable
            } else {
                match (fact.kind, fact.data) {
                    (PathKind::Missing, None) => Read::Available(None),
                    (PathKind::File, Some(data)) => Read::Available(Some(git_blob_sha1(&data))),
                    _ => Read::Unavailable,
                }
            };
            (fact.path, read)
        })
        .collect()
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
