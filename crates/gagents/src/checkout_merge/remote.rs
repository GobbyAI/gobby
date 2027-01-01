//! Resolve and settle hub requests for merges on the owning node.

use super::{Kind, checkout_root, flag, route_refusal, text_argument};
use crate::effects::{
    DeliveryStage, EffectFailure, MachineEffects, MergeOutcome, WorkspaceMerge, WorkspaceMode,
};
use gobby_core::{
    domain_error::DomainError,
    postgres_pool::{FenceCapture, Pool, TransactionError},
};
use serde_json::{Value, json};
use tokio_postgres::Row;
use uuid::Uuid;

pub(super) async fn merge(
    pool: &Pool,
    fence: FenceCapture,
    effects: &dyn MachineEffects,
    kind: Kind,
    row: &Row,
    arguments: &Value,
) -> Result<Value, DomainError> {
    for key in ["push", "prefer_remote"] {
        match flag(arguments, key) {
            Ok(true) => return Ok(unsupported(key)),
            Err(reply) => return Ok(reply),
            Ok(false) => {}
        }
    }
    let branch: Option<String> = row.get("branch_name");
    match text_argument(arguments, "source_branch", None) {
        Ok(Some(source)) if Some(source) != branch.as_deref() => {
            return Ok(unsupported("source_branch"));
        }
        Err(reply) => return Ok(reply),
        _ => {}
    }
    let base: Option<String> = row.get("base_branch");
    let target = match text_argument(arguments, "target_branch", None) {
        Ok(target) => target.filter(|name| !name.is_empty()).or(base.as_deref()),
        Err(reply) => return Ok(reply),
    };
    let Some(target) = target.filter(|name| !name.is_empty()) else {
        return Ok(refused("target_branch_required"));
    };
    let Some(branch) = branch else {
        return Ok(refused("branch_required"));
    };
    if !valid_branch(&branch) || !valid_branch(target) {
        return Ok(route_refusal("invalid_request"));
    }
    if row.get::<_, Option<&str>>("status") == Some("deleting") {
        return Ok(refused("workspace_busy"));
    }
    if fence.with_current_binding(pool, || ()).is_err() {
        return Ok(route_refusal("write_authority_lost"));
    }
    let project: Uuid = row.get("project_id");
    let machine: Uuid = row.get("machine_id");
    let Some(source_root) = checkout_root(pool, machine, project).await? else {
        return Ok(refused("checkout_unresolved"));
    };
    let Some(source_root) = source_root.to_str().filter(|path| !path.is_empty()) else {
        return Ok(refused("checkout_unresolved"));
    };
    let request = WorkspaceMerge {
        project_id: project.to_string(),
        mode: match kind {
            Kind::Worktree => WorkspaceMode::Worktree,
            Kind::Clone => WorkspaceMode::Clone,
        },
        path: row.get("checkout_path"),
        branch_name: branch,
        target_branch: target.to_owned(),
        source_root: source_root.to_owned(),
    };
    let result = fence
        .clone()
        .scope(effects.workspace_merge(machine, request))
        .await;
    let (merge_sha, target_head_sha) = match result {
        Err(failure) => return Ok(effect_failure(&failure)),
        Ok(MergeOutcome::Merged {
            merge_sha,
            target_head_sha,
        }) => (Some(merge_sha), target_head_sha),
        Ok(MergeOutcome::AlreadyMerged { target_head_sha }) => (None, target_head_sha),
        Ok(MergeOutcome::Conflict { conflicted_files }) => {
            return Ok(json!({
                "success": false, "error_code": "conflict", "merged": false,
                "has_conflicts": true, "conflicted_files": conflicted_files,
            }));
        }
        Ok(MergeOutcome::TargetDirty { dirty_paths }) => {
            return Ok(json!({
                "success": false, "error_code": "target_dirty", "dirty_paths": dirty_paths,
            }));
        }
        Ok(MergeOutcome::Busy) => return Ok(refused("workspace_busy")),
    };
    match settle(pool, fence, kind, row, source_root).await {
        Ok(1) => Ok(json!({
            "success": true, "merged": true, "target_branch": target, "merge_sha": merge_sha,
            "target_head_sha": target_head_sha, "pushed": false, "machine_id": machine,
        })),
        Ok(_) => Ok(partial("workspace_changed")),
        Err(TransactionError::Stale(_) | TransactionError::Unfenced) => {
            Ok(partial("write_authority_lost"))
        }
        Err(error) => {
            tracing::error!(
                target: "gobby.agents",
                %error,
                "Hub settlement failed after a confirmed remote merge"
            );
            Ok(partial("workspace_settlement_failed"))
        }
    }
}

async fn settle(
    pool: &Pool,
    fence: FenceCapture,
    kind: Kind,
    row: &Row,
    source_root: &str,
) -> Result<u64, TransactionError> {
    let id: Uuid = row.get("id");
    let project: Uuid = row.get("project_id");
    let machine: Uuid = row.get("machine_id");
    let owner: Option<Uuid> = row.get("owner_user_id");
    let version: &str = row.get("checkout_version");
    let update = match kind {
        Kind::Worktree => {
            "UPDATE worktrees SET status='merged', merged_at=now(), \
            cleanup_after=now(), updated_at=now() WHERE id=$1 AND project_id=$2 AND machine_id=$3 \
            AND xmin::text=$4 AND status IS DISTINCT FROM 'deleting'"
        }
        Kind::Clone => {
            "UPDATE clones SET status='merged', cleanup_after=now()+interval '7 days', \
            updated_at=now() WHERE id=$1 AND project_id=$2 AND machine_id=$3 \
            AND xmin::text=$4 AND status IS DISTINCT FROM 'deleting'"
        }
    };
    fence.with_current_binding(pool, || ())?;
    fence
        .scope(pool.transaction(None, async |tx| {
            let authority = tx
                .query_opt(
                    "SELECT 1 FROM machines m JOIN project_checkouts p ON p.machine_id=m.id \
                 WHERE m.id=$1 AND m.owner_user_id IS NOT DISTINCT FROM $2 \
                 AND p.project_id=$3 AND p.root_path=$4 FOR SHARE OF m, p",
                    &[&machine, &owner, &project, &source_root],
                )
                .await?;
            if authority.is_none() {
                return Ok(0);
            }
            tx.execute(update, &[&id, &project, &machine, &version])
                .await
        }))
        .await
}

fn valid_branch(name: &str) -> bool {
    !name.starts_with('-')
        && !name.ends_with('.')
        && name != "@"
        && !name.contains("..")
        && !name.contains("@{")
        && !name
            .chars()
            .any(|ch| ch.is_control() || " ~^:?*[\\".contains(ch))
        && name
            .split('/')
            .all(|part| !part.is_empty() && !part.starts_with('.') && !part.ends_with(".lock"))
}

fn effect_failure(failure: &EffectFailure) -> Value {
    match failure.stage {
        Some(DeliveryStage::None) => route_refusal(&failure.code),
        Some(DeliveryStage::Partial) => partial(&failure.code),
        None => json!({"success": false, "error_code": failure.code, "error": failure.code}),
    }
}

fn refused(code: &str) -> Value {
    json!({"success": false, "error_code": code})
}

fn unsupported(option: &str) -> Value {
    json!({"success": false, "error_code": "remote_merge_option_unsupported", "option": option})
}

fn partial(code: &str) -> Value {
    json!({"success": false, "error_code": code, "error": code, "stage": "partial"})
}
