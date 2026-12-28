use postgres::Client;
use uuid::Uuid;

use super::{Registry, Target, delete_selectors};
use crate::commands::graph::clear_project_graph;
use crate::config::Context;
use crate::db;
use crate::vector::code_symbols::clear_project_points;

/// Keep the manual route's cleanup protocol independent of the scheduled lease and obligations.
pub(crate) fn project(conn: &mut Client, target: &Target<'_>, ctx: &Context) -> anyhow::Result<()> {
    let foreign_selector: bool = conn
        .query_one(
            "SELECT EXISTS (SELECT FROM code_indexed_project_states
             WHERE project_id = $1 AND machine_id <> $2)",
            &[&target.project, &target.machine],
        )?
        .try_get(0)?;
    let unregistered = target.registry == Registry::Unregistered;
    let preserve = match target.registry {
        Registry::Deleted => false,
        Registry::MissingCheckout => foreign_selector,
        Registry::Unregistered => foreign_selector
            || conn
                .query_one(
                    "SELECT EXISTS (SELECT FROM code_overlay_pins WHERE source_project_id = $1)",
                    &[&target.project],
                )?
                .try_get(0)?,
    };
    if !preserve {
        clear_projections(conn, target.project, ctx, !unregistered)?;
    }
    let mut tx = conn.transaction()?;
    delete_selectors(&mut tx, target)?;
    if unregistered && !preserve {
        tx.execute(
            "DELETE FROM code_indexed_projects p WHERE id = $1
             AND NOT EXISTS (SELECT FROM projects r WHERE r.id = p.id)
             AND NOT EXISTS (SELECT FROM code_indexed_project_states s WHERE s.project_id = p.id)
             AND NOT EXISTS (SELECT FROM code_overlay_pins s WHERE s.source_project_id = p.id)",
            &[&target.project],
        )?;
    }
    tx.commit()?;
    Ok(())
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
