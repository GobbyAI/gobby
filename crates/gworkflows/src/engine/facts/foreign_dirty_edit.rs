//! Dirty edit ownership. The lifecycle binds this fact once the required reads are served.

use std::time::{SystemTime, UNIX_EPOCH};

use gobby_core::shell_credit::ShellCredit;
use serde_json::{Map, Value};

use super::FactReads;
use super::ownership_evidence::{
    Inspection, Paths, clean_ledger_releases, covered_by_holder, covers, digest_matches,
    digest_value, dirty_paths, fingerprints, operation_exemptions, operation_paths, overlaps,
    ownership_checkout_root, recorded_task_paths, recorded_unclaimed_paths, scope_owners,
};
use super::reads::{CleanLedgerRelease, ForeignPathOwner, OwnershipReadError};
use super::session_dirty_file_set_for_resolved_checkout;
use crate::engine::lifecycle::truthy;
use crate::engine::observers::Read;

pub(super) struct DirtyEditInput<'a> {
    pub(super) write_tool: bool,
    pub(super) shell_tool: bool,
    /// Effective tool cwd, resolved by the admitted event host.
    pub(super) cwd: Option<&'a str>,
    pub(super) session_id: &'a str,
    pub(super) project_id: &'a str,
    pub(super) execution_id: Option<&'a str>,
    pub(super) paths: &'a Map<String, Value>,
    pub(super) variables: Option<&'a Map<String, Value>>,
}

#[derive(Debug, Default, PartialEq, Eq)]
#[cfg_attr(test, derive(serde::Deserialize))]
pub(super) struct DirtyEditConflict {
    pub(super) reason: String,
    pub(super) releases: Vec<CleanLedgerRelease>,
}

pub(super) async fn foreign_dirty_edit_conflict(
    reads: &dyn FactReads,
    input: DirtyEditInput<'_>,
) -> DirtyEditConflict {
    let mut result = DirtyEditConflict::default();
    if !input.write_tool {
        return result;
    }
    result.reason = match inspect_dirty_edits(reads, &input, &mut result.releases).await {
        Ok(reason) => reason,
        Err(error) => format!(
            "Edit blocked: Gobby could not verify dirty-path ownership ({error}). Fix that cause, or retry once the daemon and repository are available."
        ),
    };
    result
}

async fn inspect_dirty_edits(
    reads: &dyn FactReads,
    input: &DirtyEditInput<'_>,
    releases: &mut Vec<CleanLedgerRelease>,
) -> Inspection<String> {
    let variables = input.variables.ok_or(OwnershipReadError::Database)?;
    let mut checkouts: Vec<(String, Paths)> = Vec::new();
    for raw in write_paths(input.paths) {
        let Some((root, path)) = reads
            .resolve_edit_target(raw, input.cwd, input.project_id)
            .await?
        else {
            continue;
        };
        if let Some((_, paths)) = checkouts.iter_mut().find(|(known, _)| *known == root) {
            paths.insert(path);
        } else {
            checkouts.push((root, Paths::from([path])));
        }
    }

    let mut conflicts = Vec::new();
    let mut unowned = Paths::new();
    let mut overlapped = Paths::new();
    let mut credit_pending = false;
    for (root, paths) in checkouts {
        let paths = reads.git_backed_targets(&root, &paths).await?;
        if paths.is_empty() {
            continue;
        }

        let canonical_root = ownership_checkout_root(reads, &root).await?;
        let mut recorded_targets = Paths::new();
        let mut own = if let Some(canonical) = &canonical_root {
            recorded_targets =
                session_dirty_file_set_for_resolved_checkout(variables, Some(canonical));
            recorded_targets.retain(|held| paths.iter().any(|path| paths_overlap(held, path)));
            recorded_task_paths(reads, variables, canonical, &recorded_targets).await
        } else {
            Paths::new()
        };
        let owners = reads
            .live_path_owners(&root, input.session_id, Some(&paths))
            .await?;
        if let Some(canonical) = &canonical_root {
            let unclaimed =
                recorded_unclaimed_paths(reads, variables, canonical, &recorded_targets).await;
            own.extend(
                unclaimed
                    .into_iter()
                    .filter(|path| !covered_by_holder(path, &owners)),
            );
        }

        let operation = operation_paths(reads, &root).await?;
        let overlaps = overlaps(variables, &root);
        let (exempt, protected) = operation_exemptions(
            reads,
            variables,
            &root,
            &operation,
            &owners,
            overlaps.clone(),
        )
        .await?;
        own.retain(|path| !protected.iter().any(|foreign| covers(path, foreign)));
        let clearable = !input.shell_tool
            && !overlaps.is_empty()
            && matches!(
                reads.has_calls_in_flight(&root, input.execution_id).await,
                Read::Available(false)
            );

        let candidates: Paths = paths
            .into_iter()
            .filter(|path| {
                (overlaps.contains(path) || !own.iter().any(|held| covers(held, path)))
                    && !exempt.contains(path)
            })
            .collect();
        if candidates.is_empty() {
            continue;
        }
        let Ok(dirty) = dirty_paths(reads, &root, &candidates).await else {
            let listed = candidates.into_iter().collect::<Vec<_>>().join(", ");
            return Ok(format!(
                "Edit blocked: Gobby could not verify whether {listed} carries another session's uncommitted work (git status unavailable). Retry once the repository is responsive."
            ));
        };
        let scoped = scope_owners(&owners, &candidates, &own);
        releases.extend(clean_ledger_releases(&root, &scoped, &dirty));
        if dirty.is_empty() {
            continue;
        }

        let claimed = reads
            .claimed_task_carriers(input.session_id, &root, &dirty)
            .await?;
        let approved = if let Some(canonical) = &canonical_root {
            approved_paths(reads, variables, canonical).await
        } else {
            Paths::new()
        };
        for path in dirty {
            let overlapped_path = overlaps.contains(&path);
            if exempt.contains(&path)
                || (!overlapped_path && own.iter().any(|held| covers(held, &path)))
            {
                continue;
            }
            let mut has_owner = false;
            let mut has_foreign_owner = false;
            for (ledger, holders) in &scoped {
                if !paths_overlap(ledger, &path) {
                    continue;
                }
                for holder in holders {
                    has_owner = true;
                    let task_id = holder
                        .owner_task_id
                        .as_deref()
                        .filter(|id| !id.is_empty())
                        .or(holder.ledger_task_id.as_deref());
                    if !protected.contains(&path)
                        && task_id.is_some_and(|id| claimed.task_ids.contains(id))
                    {
                        continue;
                    }
                    has_foreign_owner = true;
                    let mut holder = holder.clone();
                    holder.path.clone_from(&path);
                    if !conflicts.contains(&holder) {
                        conflicts.push(holder);
                    }
                }
            }
            if has_foreign_owner || approved.contains(&path) {
                continue;
            }
            if overlapped_path {
                if !clearable {
                    overlapped.insert(path);
                }
            } else if !has_owner && !claimed.paths.iter().any(|carrier| covers(carrier, &path)) {
                unowned.insert(path);
                credit_pending |= canonical_root.as_deref().is_some_and(|canonical| {
                    earlier_call_is_unsettled(variables, canonical, input.execution_id)
                });
            }
        }
    }

    Ok(format_dirty_edit_reason(
        conflicts,
        unowned,
        overlapped,
        credit_pending,
    ))
}

/// Whether another call of this session in the checkout may still credit its files. Without the id
/// of the current call its own entries cannot be told apart, so the answer is no.
fn earlier_call_is_unsettled(
    variables: &Map<String, Value>,
    root: &str,
    execution_id: Option<&str>,
) -> bool {
    let (Some(own), Some(calls), Ok(now)) = (
        execution_id,
        variables
            .get("worktree_shell_calls")
            .and_then(Value::as_object),
        SystemTime::now().duration_since(UNIX_EPOCH),
    ) else {
        return false;
    };
    let own_edit = format!("edit:{own}:{root}");
    calls.iter().any(|(id, call)| {
        *id != own
            && *id != own_edit
            && call.get("root").and_then(Value::as_str) == Some(root)
            && ShellCredit::may_follow(call, now.as_secs_f64())
    })
}

fn write_paths(data: &Map<String, Value>) -> Vec<&str> {
    let raw = data.get("canonical_write_file_paths").or_else(|| {
        data.get("canonical_file_paths")
            .filter(|value| truthy(Some(value)))
            .or_else(|| data.get("canonical_file_path"))
    });
    match raw {
        Some(Value::String(path)) => vec![path],
        Some(Value::Array(paths)) => paths.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    }
}

fn paths_overlap(a: &str, b: &str) -> bool {
    covers(a, b) || covers(b, a)
}

async fn approved_paths(
    reads: &dyn FactReads,
    variables: &Map<String, Value>,
    root: &str,
) -> Paths {
    let Some(approvals) = variables
        .get("operator_dirty_path_approvals")
        .and_then(|by_root| by_root.get(root))
        .and_then(|approval| approval.get("paths"))
        .and_then(Value::as_object)
    else {
        return Paths::new();
    };
    let candidates = approvals
        .iter()
        .filter(|(_, digest)| digest_value(digest).is_some())
        .map(|(path, _)| path.clone())
        .collect();
    let current = fingerprints(reads, root, &candidates).await;
    candidates
        .into_iter()
        .filter(|path| {
            digest_matches(
                current.get(path),
                approvals.get(path).and_then(digest_value),
            )
        })
        .collect()
}

fn format_dirty_edit_reason(
    mut conflicts: Vec<ForeignPathOwner>,
    unowned: Paths,
    overlapped: Paths,
    credit_pending: bool,
) -> String {
    if conflicts.is_empty() && unowned.is_empty() && overlapped.is_empty() {
        return String::new();
    }
    conflicts.sort_by(|a, b| {
        (&a.path, &a.session_ref, &a.task_ref).cmp(&(&b.path, &b.session_ref, &b.task_ref))
    });
    let mut lines = vec!["Edit blocked: dirty path(s) are not attributed to this session (rule 3: you may not mutate files that are dirty):".into()];
    lines.extend(conflicts.iter().map(|owner| {
        let task = if owner
            .owner_task_id
            .as_deref()
            .is_some_and(|id| !id.is_empty())
        {
            format!("task {}", owner.task_ref)
        } else {
            "no claimed task".into()
        };
        format!("- {} — session {}, {task}", owner.path, owner.session_ref)
    }));
    lines.extend(
        unowned
            .iter()
            .map(|path| format!("- {path} — no live session owns it")),
    );
    lines.extend(overlapped.iter().map(|path| format!("- {path} — overlapped with another session's Bash call in this worktree; it stays foreign while that call is in flight")));
    if !conflicts.is_empty() {
        lines.push("Ask each owner with `gobby-agents:send_message` to commit its work.".into());
    }
    if credit_pending {
        lines.push("An earlier call from this session is still unsettled in this checkout. Edit credit may be pending. Retry once after that call settles. If the edit is still blocked, report the path.".into());
    }
    if !unowned.is_empty() {
        lines.push("Unowned paths may come from an opaque write, such as an interpreter script run outside a task worktree. Do not revert or approve them: send to your report target the path and the command that wrote it.".into());
    }
    if !overlapped.is_empty() {
        lines.push("Overlapped paths were changed while another session's Bash call ran in this worktree. Once no Bash call here is still in flight, edit each path with the native Edit or Write tool: that edit reclaims the path for this session. If that call is still in flight after its session ended, send the path to your report target; the operator releases it.".into());
    }
    if unowned.is_empty() && overlapped.is_empty() {
        lines.push("Then retry.".into());
    }
    lines.join("\n")
}

#[cfg(test)]
#[path = "foreign_dirty_edit_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "ownership_oracle_tests.rs"]
pub(super) mod ownership_oracle_tests;
