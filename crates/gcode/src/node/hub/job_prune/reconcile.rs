use postgres::{Client, Transaction};
use uuid::Uuid;

use super::vectors::{self, Protectors, Registry, Target};
use super::{ProjectResult, PruneGuard};
use crate::commands::graph::clear_prune_graph;
use crate::config::Context;

mod operator;

pub(super) use operator::project as operator_project;

/// Removes a project that this machine cannot sync any more. The project row stays: it leads
/// the orphan sweep to points that a delayed write adds later.
pub(super) fn project(
    conn: &mut Client,
    target: &Target<'_>,
    ctx: &Context,
    guard: &mut PruneGuard<'_>,
) -> anyhow::Result<ProjectResult> {
    let protectors = vectors::protectors(conn, target)?;
    if protectors.registry_changed {
        return Ok(ProjectResult::Skipped("registry_changed"));
    }
    // Overlays read a pinned source's points. A registered source keeps its selector, so the
    // cleanup stays due until the pin goes.
    if protectors.source_pin && !retire_protected_selector(target, &protectors) {
        return Ok(ProjectResult::Skipped("source_pinned"));
    }
    if protectors.source_pin || protectors.foreign_selector {
        let settled = guard.write(conn, |tx| {
            // Without its protector the project needs the full cleanup, which the selector leads to.
            let protectors = vectors::protectors(tx, target)?;
            if !retire_protected_selector(target, &protectors) {
                return Ok(false);
            }
            delete_selectors(tx, target)?;
            Ok(vectors::obligations(tx, target.project)?.is_empty())
        })?;
        return Ok(if settled {
            ProjectResult::Completed("reconciled")
        } else {
            ProjectResult::Skipped("deferred_protected")
        });
    }
    let has_graph: bool = conn
        .query_one(
            "SELECT EXISTS (SELECT FROM code_indexed_files WHERE project_id = $1 AND graph_synced)",
            &[&target.project],
        )?
        .try_get(0)?;
    if target.registry != Registry::Unregistered || has_graph || ctx.falkordb.is_some() {
        let result = clear_prune_graph(ctx, conn, guard).map(|_| ());
        record_graph_cleanup(conn, target.project, result, guard)?;
    }
    if let Some(config) = &ctx.qdrant {
        return vectors::clear(conn, target, config, guard);
    }
    anyhow::ensure!(
        !vectors::may_hold_points(conn, target.project)?,
        "vector projection store unavailable"
    );
    let settled = guard.write(conn, |tx| {
        if vectors::protectors(tx, target)?.any() || vectors::may_hold_points(tx, target.project)? {
            return Ok(false);
        }
        delete_selectors(tx, target)?;
        Ok(true)
    })?;
    Ok(if settled {
        ProjectResult::Completed("reconciled")
    } else {
        ProjectResult::Skipped("deferred_unsettled")
    })
}

fn retire_protected_selector(target: &Target<'_>, protectors: &Protectors) -> bool {
    !protectors.registry_changed
        && (protectors.foreign_selector
            || (protectors.source_pin && target.registry == Registry::Unregistered))
}

fn record_graph_cleanup(
    conn: &mut Client,
    project: Uuid,
    result: anyhow::Result<()>,
    guard: &mut PruneGuard<'_>,
) -> anyhow::Result<()> {
    if result.as_ref().is_err_and(PruneGuard::interrupted) {
        return result;
    }
    guard.write(conn, |tx| {
        if result.is_err() {
            tx.execute(
            "INSERT INTO code_index_projection_cleanup_pending
                (project_id, store, attempts, last_error)
             VALUES ($1, 'graph', 1, 'prune reconciliation failed')
             ON CONFLICT (project_id, store) DO UPDATE
             SET attempts = code_index_projection_cleanup_pending.attempts + 1,
                 last_error = excluded.last_error, updated_at = now()",
            &[&project],
            )?;
        } else {
            tx.execute(
            "DELETE FROM code_index_projection_cleanup_pending WHERE project_id = $1 AND store = 'graph'",
            &[&project],
            )?;
        }
        Ok(())
    })?;
    result
}

/// Deletes this machine's selectors, or every machine's when the project is deleted. An
/// obligation stays: only a confirmed vector cleanup removes it.
pub(super) fn delete_selectors(
    tx: &mut Transaction<'_>,
    target: &Target<'_>,
) -> Result<(), postgres::Error> {
    let machine = (target.registry != Registry::Deleted).then_some(target.machine);
    for statement in [
        "DELETE FROM code_overlay_pins WHERE overlay_project_id = $1 AND ($2::uuid IS NULL OR machine_id = $2)",
        "DELETE FROM code_overlay_pin_gaps WHERE overlay_project_id = $1 AND ($2::uuid IS NULL OR machine_id = $2)",
        "DELETE FROM code_index_prune_dirty_projects WHERE project_id = $1 AND ($2::uuid IS NULL OR machine_id = $2)
             AND NOT starts_with(reason, 'vector_delete_unconfirmed:')",
        "DELETE FROM code_communities WHERE project_id = $1 AND ($2::uuid IS NULL OR machine_id = $2)",
        "DELETE FROM code_indexed_project_states WHERE project_id = $1 AND ($2::uuid IS NULL OR machine_id = $2)",
    ] {
        tx.execute(statement, &[&target.project, &machine])?;
    }
    Ok(())
}
