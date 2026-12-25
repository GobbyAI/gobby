use postgres::{Client, Transaction};
use uuid::Uuid;

use super::PruneGuard;
use crate::commands::graph::clear_prune_graph;
use crate::config::Context;
use crate::db;
use crate::vector::code_symbols::clear_project_points;

pub(super) fn registered(
    conn: &mut Client,
    machine: Uuid,
    project: Uuid,
    ctx: &Context,
    deleted: bool,
    guard: &mut PruneGuard<'_>,
) -> anyhow::Result<()> {
    if deleted || !has_foreign_selector(conn, machine, project)? {
        clear_projections(conn, project, ctx, true, guard)?;
    }
    guard.write(conn, |tx| {
        delete_selectors(tx, (!deleted).then_some(machine), project)
    })
}

pub(super) fn unregistered(
    conn: &mut Client,
    machine: Uuid,
    project: Uuid,
    ctx: &Context,
    guard: &mut PruneGuard<'_>,
) -> anyhow::Result<()> {
    // A different machine's selector or an overlay source pin protects the shared content.
    let preserve = has_foreign_selector(conn, machine, project)?
        || conn
            .query_one(
                "SELECT EXISTS (SELECT FROM code_overlay_pins WHERE source_project_id = $1)",
                &[&project],
            )?
            .try_get(0)?;
    if !preserve {
        clear_projections(conn, project, ctx, false, guard)?;
    }
    guard.write(conn, |tx| {
        delete_selectors(tx, Some(machine), project)?;
        if !preserve {
            tx.execute(
                "DELETE FROM code_indexed_projects p WHERE id = $1
             AND NOT EXISTS (SELECT FROM projects r WHERE r.id = p.id)
             AND NOT EXISTS (SELECT FROM code_indexed_project_states s WHERE s.project_id = p.id)
             AND NOT EXISTS (SELECT FROM code_overlay_pins s WHERE s.source_project_id = p.id)",
                &[&project],
            )?;
        }
        Ok(())
    })
}

fn has_foreign_selector(conn: &mut Client, machine: Uuid, project: Uuid) -> anyhow::Result<bool> {
    Ok(conn
        .query_one(
            "SELECT EXISTS (SELECT FROM code_indexed_project_states
         WHERE project_id = $1 AND machine_id <> $2)",
            &[&project, &machine],
        )?
        .try_get(0)?)
}

fn clear_projections(
    conn: &mut Client,
    project: Uuid,
    ctx: &Context,
    registered: bool,
    guard: &mut PruneGuard<'_>,
) -> anyhow::Result<()> {
    let row = conn.query_one(
        "SELECT coalesce(bool_or(graph_synced), false), coalesce(bool_or(vectors_synced), false)
         FROM code_indexed_files WHERE project_id = $1",
        &[&project],
    )?;
    let has_graph: bool = row.try_get(0)?;
    let has_vectors: bool = row.try_get(1)?;
    if registered || has_graph || ctx.falkordb.is_some() {
        let result = clear_prune_graph(ctx, conn, guard).map(|_| ());
        record_cleanup(conn, project, "graph", result, guard)?;
    }
    let vector_result = match &ctx.qdrant {
        Some(config) => {
            guard.before_remote(conn)?;
            clear_project_points(config, &ctx.project_id)
                .map_err(anyhow::Error::from)
                .and_then(|_| {
                    guard
                        .write(conn, |tx| db::reset_vectors_sync_by_id(tx, project))
                        .map(|_| ())
                })
        }
        None if has_vectors => Err(anyhow::anyhow!("vector projection store unavailable")),
        None => return Ok(()),
    };
    record_cleanup(conn, project, "vector", vector_result, guard)
}

fn record_cleanup(
    conn: &mut Client,
    project: Uuid,
    store: &str,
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
             VALUES ($1, $2, 1, 'prune reconciliation failed')
             ON CONFLICT (project_id, store) DO UPDATE
             SET attempts = code_index_projection_cleanup_pending.attempts + 1,
                 last_error = excluded.last_error, updated_at = now()",
            &[&project, &store],
            )?;
        } else {
            tx.execute(
            "DELETE FROM code_index_projection_cleanup_pending WHERE project_id = $1 AND store = $2",
            &[&project, &store],
            )?;
        }
        Ok(())
    })?;
    result
}

fn delete_selectors(
    tx: &mut Transaction<'_>,
    machine: Option<Uuid>,
    project: Uuid,
) -> Result<(), postgres::Error> {
    for statement in [
        "DELETE FROM code_overlay_pins WHERE overlay_project_id = $1 AND ($2::uuid IS NULL OR machine_id = $2)",
        "DELETE FROM code_overlay_pin_gaps WHERE overlay_project_id = $1 AND ($2::uuid IS NULL OR machine_id = $2)",
        "DELETE FROM code_index_prune_dirty_projects WHERE project_id = $1 AND ($2::uuid IS NULL OR machine_id = $2)",
        "DELETE FROM code_communities WHERE project_id = $1 AND ($2::uuid IS NULL OR machine_id = $2)",
        "DELETE FROM code_indexed_project_states WHERE project_id = $1 AND ($2::uuid IS NULL OR machine_id = $2)",
    ] {
        tx.execute(statement, &[&project, &machine])?;
    }
    Ok(())
}
