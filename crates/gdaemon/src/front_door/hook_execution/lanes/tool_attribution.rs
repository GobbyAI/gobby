//! The tool attribution lane: event normalization, handoff scheduling, shell receipts and skill
//! metadata. The door resolves the project before a tool hook runs, so the lane resolves none.
//! Successful local edits notify the shared index trigger after attribution commits.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::Context as _;
use gobby_codeindex::jobs::trigger::EditTrigger;
use gobby_core::{
    hook_ledger::EpochScope, postgres_pool::Transaction, route_family::BoxFut,
    session_variables::SessionVariableMutation,
};
use gobby_ingress::handlers::skill_interceptor::{
    InstalledSkill, SkillInterceptionError, SkillMetadataSource,
};
use gobby_ingress::seams::HandlerError;
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_workflows::{
    event::HookEvent,
    normalize::{ShellError, applies_rewritten_input, normalize_tool_fields},
    seams::{CheckoutReads, LocalCheckout},
};
use serde_json::Value;
use uuid::Uuid;

use super::{AttributionBundle, LaneHandles, ToolAttribution, WorkerHandoff};
use crate::{
    front_door::hook_execution::node_checkout::NodeCheckout,
    hook_edit_owners::{SettledEdits, record_settled_edits},
    hook_fact_reads::ownership::{checkout_ledgers, live_held_paths, newest_owners},
    hook_handlers::{
        composer::provider_recovery::WakeBinding,
        shell_receipts::{
            OwnedPath, ShellCheckout, ShellEdits, ShellReceiptOwner, ShellWriteLedger,
        },
    },
    hook_skill_metadata::HubSkillMetadata,
};

mod delivery;
#[cfg(test)]
mod tests;

pub(super) use delivery::{ToolDelivery, settlement_cutoff};

/// The task edit ledger the lane's shell receipt owner writes through.
pub struct LaneShellLedger;

impl ShellWriteLedger for LaneShellLedger {
    async fn claimed_paths(
        &self,
        txn: &Transaction<'_>,
        checkout: ShellCheckout<'_>,
        locked_claims: Option<&BTreeSet<String>>,
    ) -> anyhow::Result<BTreeMap<String, OwnedPath>> {
        let read_claims: BTreeSet<String>;
        let claims = match locked_claims {
            Some(claims) => claims,
            None => {
                read_claims = txn
                    .query(
                        "SELECT id::text FROM tasks WHERE claimed_by_session_id = $1 AND project_id = $2
                         AND closed_at IS NULL",
                        &[&checkout.session, &checkout.scope.project_id],
                    )
                    .await?
                    .iter()
                    .map(|row| row.try_get(0))
                    .collect::<Result<_, _>>()?;
                &read_claims
            }
        };
        if claims.is_empty() {
            return Ok(BTreeMap::new());
        }
        let ledgers = checkout_ledgers(txn, root(checkout)?).await?;
        let recorded = ledgers
            .iter()
            .filter(|ledger| claims.contains(&ledger.task))
            .flat_map(|ledger| ledger.hashes.keys().cloned())
            .collect();
        let mut current = fingerprints(checkout.root, recorded, None).await?;
        Ok(newest_owners(&ledgers, &current)
            .into_iter()
            .filter(|(_, task)| claims.contains(task))
            .filter_map(|(path, task_id)| {
                let digest = current.remove(&path)?;
                Some((path, OwnedPath { task_id, digest }))
            })
            .collect())
    }

    async fn held_paths(
        &self,
        txn: &Transaction<'_>,
        checkout: ShellCheckout<'_>,
        paths: &BTreeSet<String>,
    ) -> anyhow::Result<BTreeSet<String>> {
        live_held_paths(
            txn,
            checkout.scope.machine_id,
            checkout.session,
            root(checkout)?,
            paths,
        )
        .await
    }

    async fn record(&self, txn: &Transaction<'_>, edits: ShellEdits<'_>) -> anyhow::Result<()> {
        let checkout = edits.checkout;
        // Read the contents under the lock that covers their record, so that a later writer's
        // record is never replaced by an earlier read.
        txn.acquire_lock(&SessionVariableMutation {
            session_id: checkout.session,
        })
        .await?;
        let digests = fingerprints(checkout.root, edits.paths.clone(), edits.cutoff).await?;
        record_settled_edits(
            txn,
            SettledEdits {
                session: checkout.session,
                project: checkout.scope.project_id,
                root: root(checkout)?,
                paths: edits.paths,
                digests: &digests,
                started_at: edits.task_started_at,
                edited_at: edits.edited_at,
                claim: edits.claim,
                cutoff: edits.cutoff,
            },
        )
        .await
    }
}

fn root(checkout: ShellCheckout<'_>) -> anyhow::Result<&str> {
    checkout
        .root
        .to_str()
        .context("the checkout root is not UTF-8")
}

/// The current content of each readable path under `root`; `None` is a missing path.
async fn fingerprints(
    root: &Path,
    paths: BTreeSet<String>,
    cutoff: Option<std::time::Instant>,
) -> anyhow::Result<BTreeMap<String, Option<String>>> {
    let root = root.to_path_buf();
    tokio::task::spawn_blocking(move || held_fingerprints(root, paths, cutoff)).await?
}

#[cfg(unix)]
fn held_fingerprints(
    root: PathBuf,
    paths: BTreeSet<String>,
    cutoff: Option<std::time::Instant>,
) -> anyhow::Result<BTreeMap<String, Option<String>>> {
    use gobby_core::held_directory;

    use crate::hook_handlers::shell_receipts::{check_settlement_cutoff, held_fingerprint};

    check_settlement_cutoff(cutoff)?;
    let Ok(held) = held_directory::open(&root) else {
        return Ok(BTreeMap::new());
    };
    if root.canonicalize().ok().as_ref() != Some(&root)
        || !held_directory::still_names(&root, &held)
    {
        return Ok(BTreeMap::new());
    }
    let held = std::os::fd::OwnedFd::from(held);
    let mut digests = BTreeMap::new();
    for path in paths {
        check_settlement_cutoff(cutoff)?;
        if let Some(digest) = held_fingerprint(&held, &path) {
            digests.insert(path, digest);
        }
    }
    Ok(digests)
}

#[cfg(not(unix))]
fn held_fingerprints(
    _root: PathBuf,
    _paths: BTreeSet<String>,
    cutoff: Option<std::time::Instant>,
) -> anyhow::Result<BTreeMap<String, Option<String>>> {
    crate::hook_handlers::shell_receipts::check_settlement_cutoff(cutoff)?;
    Ok(BTreeMap::new())
}

/// Handoffs are scheduled through `worker_handoff`.
pub(super) fn services(
    handles: &LaneHandles,
    worker_handoff: Arc<dyn WorkerHandoff>,
) -> Arc<dyn ToolAttribution + Send> {
    Arc::new(LaneAttribution {
        skills: HubSkillMetadata::new(Arc::clone(&handles.pool)),
        worker_handoff,
    })
}

/// The trigger canonicalizes paths and takes a lock. Neither belongs on the hook response path.
fn index_notifier(trigger: &Arc<EditTrigger>) -> impl Fn(Uuid, &str, &str) + Sync + '_ {
    move |_, root, path| {
        let trigger = Arc::clone(trigger);
        let root = PathBuf::from(root);
        let path = PathBuf::from(path);
        // Detach the notification. The worker owns batching and retries.
        drop(tokio::task::spawn_blocking(move || {
            trigger.notify_file_changed(&root, &path);
        }));
    }
}

/// The owners for one delivery; `scope` is that delivery's, never cached.
pub(super) fn bundle<'a>(
    handles: &'a LaneHandles,
    services: &'a dyn ToolAttribution,
    scope: HookMutationScope,
) -> AttributionBundle<'a> {
    AttributionBundle {
        services,
        receipts: ShellReceiptOwner::new(
            Arc::clone(&handles.pool),
            LaneShellLedger,
            scope,
            handles.hub,
        ),
        skills: services,
    }
}

struct LaneAttribution {
    skills: HubSkillMetadata,
    worker_handoff: Arc<dyn WorkerHandoff>,
}

impl ToolAttribution for LaneAttribution {
    fn resolve_project<'a>(
        &'a self,
        _cwd: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<Uuid>, HandlerError>> {
        Box::pin(async { Ok(None) })
    }

    /// `scope` is the admitted one. The event's own machine never selects the checkout.
    fn normalize<'a>(
        &'a self,
        scope: EpochScope,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move {
            let mut data = event.data.clone();
            let cwd = event.cwd.clone().unwrap_or_default();
            let can_rewrite = applies_rewritten_input(Some(event.source));
            // The daemon's own stamp, for the log alone.
            let session = event
                .metadata
                .get("_platform_session_id")
                .and_then(Value::as_str)
                .and_then(|id| Uuid::parse_str(id).ok());
            let mut backend = NodeCheckout::current();
            // Shell metadata can read the disk and run Git.
            event.data = tokio::task::spawn_blocking(move || {
                let local = LocalCheckout::default();
                let mut reads = CheckoutReads::new(scope, &cwd, &local, &mut backend);
                normalize_tool_fields(&mut reads, &mut data, can_rewrite).map(|()| data)
            })
            .await
            .map_err(|_| normalization_failed(session, "blocking task lost"))?
            .map_err(|error| {
                let reason = match error {
                    ShellError::Read(_) => "checkout read failed",
                    ShellError::Parse(_) => "shell parse failed",
                };
                normalization_failed(session, reason)
            })?;
            Ok(())
        })
    }

    fn schedule_handoff<'a>(
        &'a self,
        owner: WakeBinding<'a>,
        event: &'a HookEvent,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move {
            self.worker_handoff.after_tool(owner, event).await;
            Ok(())
        })
    }
}

/// The cause can quote the tool's input, so only its fixed `reason` is logged.
fn normalization_failed(session: Option<Uuid>, reason: &'static str) -> HandlerError {
    tracing::warn!(
        session_id = session.map(tracing::field::display),
        %reason,
        "Tool event normalization failed"
    );
    HandlerError::Handler {
        message: "tool event normalization failed".into(),
    }
}

impl SkillMetadataSource for LaneAttribution {
    fn installed(
        &self,
        project: Option<Uuid>,
        require_complete: bool,
    ) -> BoxFut<'_, Result<Vec<InstalledSkill>, SkillInterceptionError>> {
        self.skills.installed(project, require_complete)
    }

    fn exclusions(
        &self,
        session: Uuid,
        project: Option<Uuid>,
    ) -> BoxFut<'_, Result<Vec<String>, HandlerError>> {
        self.skills.exclusions(session, project)
    }
}
