use postgres::{Client, Transaction};
use uuid::Uuid;

use crate::commands::graph::clear_project_graph;
use crate::config::Context;
use crate::db;
use crate::vector::code_symbols::clear_project_points;

pub(super) fn registered(
    conn: &mut Client,
    machine: Uuid,
    project: Uuid,
    ctx: &Context,
    deleted: bool,
) -> anyhow::Result<()> {
    if deleted || !has_foreign_selector(conn, machine, project)? {
        clear_projections(conn, project, ctx, true)?;
    }
    let mut tx = conn.transaction()?;
    delete_selectors(&mut tx, (!deleted).then_some(machine), project)?;
    tx.commit()?;
    Ok(())
}

pub(super) fn unregistered(
    conn: &mut Client,
    machine: Uuid,
    project: Uuid,
    ctx: &Context,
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
        clear_projections(conn, project, ctx, false)?;
    }
    let mut tx = conn.transaction()?;
    delete_selectors(&mut tx, Some(machine), project)?;
    if !preserve {
        tx.execute(
            "DELETE FROM code_indexed_projects p WHERE id = $1
             AND NOT EXISTS (SELECT FROM projects r WHERE r.id = p.id)
             AND NOT EXISTS (SELECT FROM code_indexed_project_states s WHERE s.project_id = p.id)
             AND NOT EXISTS (SELECT FROM code_overlay_pins s WHERE s.source_project_id = p.id)",
            &[&project],
        )?;
    }
    tx.commit()?;
    Ok(())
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
) -> anyhow::Result<()> {
    let row = conn.query_one(
        "SELECT coalesce(bool_or(graph_synced), false), coalesce(bool_or(vectors_synced), false)
         FROM code_indexed_files WHERE project_id = $1",
        &[&project],
    )?;
    let has_graph: bool = row.try_get(0)?;
    let has_vectors: bool = row.try_get(1)?;
    if registered || has_graph || ctx.falkordb.is_some() {
        record_cleanup(conn, project, "graph", clear_project_graph(ctx).map(|_| ()))?;
    }
    let vector_result = match &ctx.qdrant {
        Some(config) => clear_project_points(config, &ctx.project_id)
            .map_err(anyhow::Error::from)
            .and_then(|_| db::reset_vectors_sync_for_project(conn, &ctx.project_id).map(|_| ())),
        None if has_vectors => Err(anyhow::anyhow!("vector projection store unavailable")),
        None => return Ok(()),
    };
    record_cleanup(conn, project, "vector", vector_result)
}

fn record_cleanup(
    conn: &mut Client,
    project: Uuid,
    store: &str,
    result: anyhow::Result<()>,
) -> anyhow::Result<()> {
    if result.is_err() {
        conn.execute(
            "INSERT INTO code_index_projection_cleanup_pending
                (project_id, store, attempts, last_error)
             VALUES ($1, $2, 1, 'prune reconciliation failed')
             ON CONFLICT (project_id, store) DO UPDATE
             SET attempts = code_index_projection_cleanup_pending.attempts + 1,
                 last_error = excluded.last_error, updated_at = now()",
            &[&project, &store],
        )?;
    } else {
        conn.execute(
            "DELETE FROM code_index_projection_cleanup_pending WHERE project_id = $1 AND store = $2",
            &[&project, &store],
        )?;
    }
    result
}

fn delete_selectors(
    tx: &mut Transaction<'_>,
    machine: Option<Uuid>,
    project: Uuid,
) -> anyhow::Result<()> {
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
