use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::Context as _;
use postgres::{Client, Transaction};

use crate::communities;
use crate::config::Context;
use crate::db::id_param;
use crate::index::api;
use crate::models::IndexedProject;
use crate::projection::sync::{self, ProjectionSyncRequest, ProjectionTarget};

use super::selector_blob::{self, HeadBlobs};
use super::types::{IndexDegradation, IndexOutcome, IndexRequest, IndexTarget};
use super::util::{epoch_secs_str, relative_path};

pub(super) fn attach_projection_sync(outcome: &mut IndexOutcome, request: &IndexRequest) {
    if !request.sync_projections {
        return;
    }

    outcome.projection_sync = Some(sync::pending_after_code_fact_write(ProjectionSyncRequest {
        project_id: outcome.project_id.clone(),
        graph_file_paths: outcome.graph_file_paths.clone(),
        vector_file_paths: outcome.vector_file_paths.clone(),
        targets: vec![ProjectionTarget::Graph, ProjectionTarget::Vectors],
    }));
}

/// Invalidate a checkout's local index state and its overlay pins and gaps.
pub fn invalidate(conn: &mut Client, machine_id: &str, project_id: &str) -> anyhow::Result<u64> {
    let machine_uuid = id_param(machine_id)?;
    let project_uuid = id_param(project_id)?;
    let mut tx = conn.transaction()?;
    tx.execute(
        "DELETE FROM code_overlay_pins
         WHERE machine_id = $1 AND overlay_project_id = $2",
        &[&machine_uuid, &project_uuid],
    )?;
    tx.execute(
        "DELETE FROM code_overlay_pin_gaps
         WHERE machine_id = $1 AND overlay_project_id = $2",
        &[&machine_uuid, &project_uuid],
    )?;
    let deleted = delete_machine_selectors(&mut tx, machine_uuid, project_uuid)?;
    tx.commit()?;
    eprintln!("Invalidated local code index state for project {project_id}");

    Ok(deleted)
}

/// Clear HTTP-visible state without removing the checkout's overlay pins or gaps.
pub(crate) fn invalidate_machine_selection(
    conn: &mut Client,
    machine_id: uuid::Uuid,
    project_id: uuid::Uuid,
) -> anyhow::Result<u64> {
    let mut tx = conn.transaction()?;
    let deleted = delete_machine_selectors(&mut tx, machine_id, project_id)?;
    tx.commit()?;
    Ok(deleted)
}

fn delete_machine_selectors(
    tx: &mut Transaction<'_>,
    machine_id: uuid::Uuid,
    project_id: uuid::Uuid,
) -> anyhow::Result<u64> {
    tx.execute(
        "DELETE FROM code_communities WHERE machine_id = $1 AND project_id = $2",
        &[&machine_id, &project_id],
    )?;
    // File selectors cascade with the machine's project selector.
    Ok(tx.execute(
        "DELETE FROM code_indexed_project_states WHERE machine_id = $1 AND project_id = $2",
        &[&machine_id, &project_id],
    )?)
}

pub(crate) fn refresh_communities(conn: &mut Client, ctx: &Context, outcome: &mut IndexOutcome) {
    match communities::refresh_project_communities(conn, ctx) {
        Ok(report) => outcome.communities = Some(Box::new(report)),
        Err(error) => outcome
            .degraded
            .push(IndexDegradation::CommunityRefreshFailed {
                message: format!("{error:#}"),
            }),
    }
}

pub(super) fn refresh_project_stats(
    conn: &mut Client,
    machine_id: &str,
    target: IndexTarget<'_>,
    elapsed_ms: u64,
    total_eligible_files: Option<usize>,
    indexer_version: Option<&str>,
    advance_last_indexed_at: bool,
) -> anyhow::Result<()> {
    let total_files = count_machine_rows(conn, machine_id, target.project_id, false);
    let total_symbols = count_machine_rows(conn, machine_id, target.project_id, true);

    // A failed checkout fence here means the checkout moved under a running
    // index; the run must fail instead of reporting stale stats as success.
    api::upsert_project_stats(
        conn,
        machine_id,
        &IndexedProject {
            id: target.project_id.to_string(),
            root_path: target.root_path.to_string_lossy().to_string(),
            total_files,
            total_symbols,
            last_indexed_at: epoch_secs_str(),
            index_duration_ms: elapsed_ms,
            total_eligible_files,
            indexer_version: indexer_version.map(ToOwned::to_owned),
        },
        target.mode,
        advance_last_indexed_at,
    )
    .with_context(|| {
        format!(
            "failed to refresh project stats for project {} at {}",
            target.project_id,
            target.root_path.display()
        )
    })
}

pub(super) fn get_stale_files(
    conn: &mut Client,
    machine_id: &str,
    project_id: &str,
    current_hashes: &HashMap<String, String>,
) -> anyhow::Result<HashSet<String>> {
    let mut stale = HashSet::new();
    let mut indexed = HashMap::new();
    let project_uuid = id_param(project_id)
        .with_context(|| format!("stale detection requires a uuid project id, got {project_id}"))?;
    let machine_uuid = id_param(machine_id)
        .with_context(|| format!("stale detection requires a uuid machine id, got {machine_id}"))?;
    let rows = conn
        .query(
            "SELECT file_path, content_hash
             FROM code_indexed_file_states
             WHERE machine_id = $1 AND project_id = $2",
            &[&machine_uuid, &project_uuid],
        )
        .map_err(|error| {
            log::error!(
                "failed to query indexed files for stale detection for project {project_id}: {error}"
            );
            error
        })?;
    for row in rows {
        let file_path = match row.try_get::<_, String>("file_path") {
            Ok(file_path) => file_path,
            Err(error) => {
                log::warn!(
                    "skipping malformed indexed-file stale-detection row for project {project_id}: file_path: {error}"
                );
                continue;
            }
        };
        let content_hash = match row.try_get::<_, String>("content_hash") {
            Ok(content_hash) => content_hash,
            Err(error) => {
                log::warn!(
                    "skipping malformed indexed-file stale-detection row for project {project_id}, file {file_path}: content_hash: {error}"
                );
                continue;
            }
        };
        indexed.insert(file_path, content_hash);
    }

    for (path, hash) in current_hashes {
        if indexed.get(path) != Some(hash) {
            stale.insert(path.clone());
        }
    }
    Ok(stale)
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct CurrentFileState {
    pub(super) hashes: HashMap<String, String>,
    pub(super) clean_blobs: HashMap<String, String>,
    pub(super) present_paths: HashSet<String>,
}

pub(super) fn current_file_state(
    root_path: &Path,
    candidates: &[std::path::PathBuf],
    content_only: &[std::path::PathBuf],
    head_blobs: &HeadBlobs,
) -> CurrentFileState {
    let mut state = CurrentFileState::default();
    for path in candidates.iter().chain(content_only.iter()) {
        if let Ok(rel) = relative_path(path, root_path) {
            state.present_paths.insert(rel.clone());
            match selector_blob::read_snapshot(path, &rel, head_blobs) {
                Ok(snapshot) => {
                    if let Some(clean_blob) = snapshot.clean_blob {
                        state.clean_blobs.insert(rel.clone(), clean_blob);
                    }
                    state.hashes.insert(rel, snapshot.content_hash);
                }
                Err(error) => {
                    eprintln!(
                        "Warning: failed to hash {} for incremental index detection: {error}",
                        path.display()
                    );
                }
            }
        }
    }
    state
}

pub(super) fn get_orphan_files(
    conn: &mut Client,
    machine_id: &str,
    project_id: &str,
    present_paths: &HashSet<String>,
) -> anyhow::Result<Vec<String>> {
    let mut orphans = Vec::new();
    let project_uuid = id_param(project_id).with_context(|| {
        format!("orphan detection requires a uuid project id, got {project_id}")
    })?;
    let machine_uuid = id_param(machine_id).with_context(|| {
        format!("orphan detection requires a uuid machine id, got {machine_id}")
    })?;
    let rows = conn
        .query(
            "SELECT file_path FROM code_indexed_file_states
             WHERE machine_id = $1 AND project_id = $2",
            &[&machine_uuid, &project_uuid],
        )
        .map_err(|error| {
            log::error!(
                "failed to query indexed files for orphan detection for project {project_id}: {error}"
            );
            error
        })?;
    for row in rows {
        let file_path = match row.try_get::<_, String>("file_path") {
            Ok(file_path) => file_path,
            Err(error) => {
                log::warn!(
                    "skipping malformed indexed-file orphan-detection row for project {project_id}: file_path: {error}"
                );
                continue;
            }
        };
        if !present_paths.contains(&file_path) {
            orphans.push(file_path);
        }
    }
    Ok(orphans)
}

fn count_machine_rows(
    conn: &mut Client,
    machine_id: &str,
    project_id: &str,
    symbols: bool,
) -> usize {
    // A non-uuid project id cannot exist in the uuid column; report zero rows,
    // matching this helper's existing swallow-to-zero error handling.
    let Ok(project_id) = id_param(project_id) else {
        return 0;
    };
    let Ok(machine_id) = id_param(machine_id) else {
        return 0;
    };
    let sql = if symbols {
        "SELECT COUNT(*)::BIGINT AS count
         FROM code_symbols cs
         JOIN code_indexed_file_states cifs
           ON cifs.project_id = cs.project_id
          AND cifs.file_path = cs.file_path
          AND cifs.content_hash = cs.file_content_hash
         WHERE cifs.machine_id = $1 AND cifs.project_id = $2"
    } else {
        "SELECT COUNT(*)::BIGINT AS count
         FROM code_indexed_file_states
         WHERE machine_id = $1 AND project_id = $2"
    };
    conn.query_one(sql, &[&machine_id, &project_id])
        .ok()
        .and_then(|row| row.try_get::<_, i64>("count").ok())
        .unwrap_or(0) as usize
}
