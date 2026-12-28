//! One vector cleanup attempt of a project, and the obligation that outlives it.
//!
//! A store can apply a delete whose reply is lost. The attempt therefore commits an
//! obligation before its first delete: a dirty row whose reason names the attempt. The row
//! leads later passes back to the project, with or without a selector, and only an attempt
//! that confirmed every delete removes it.

use std::collections::BTreeSet;
use std::path::Path;

use gobby_core::config::QdrantConfig;
use postgres::{Client, GenericClient, Transaction};
use uuid::Uuid;

use super::reconcile::delete_selectors;
use super::{ProjectResult, PruneGuard};
use crate::vector::code_symbols::{
    delete_observed_batch, observed_batches, scroll_point_identities,
};

/// Reason prefix of an obligation; the attempt's id follows. SQL repeats the literal.
const UNCONFIRMED: &str = "vector_delete_unconfirmed:";

/// Why the registry lets a project be cleaned.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Registry {
    Unregistered,
    /// Registered, but this machine's checkout is gone.
    MissingCheckout,
    Deleted,
}

#[derive(Clone, Copy)]
pub(super) struct Target<'a> {
    pub(super) machine: Uuid,
    pub(super) project: Uuid,
    pub(super) root: &'a Path,
    pub(super) registry: Registry,
}

/// What stops a delete of the project's shared points.
pub(super) struct Protectors {
    pub(super) registry_changed: bool,
    pub(super) foreign_selector: bool,
    pub(super) source_pin: bool,
}

impl Protectors {
    pub(super) fn any(&self) -> bool {
        self.registry_changed || self.foreign_selector || self.source_pin
    }
}

/// Reads the protectors. The registry row stays locked until the caller's transaction ends,
/// so a deleted project cannot be reinstated between this check and its effect.
pub(super) fn protectors(
    conn: &mut impl GenericClient,
    target: &Target<'_>,
) -> Result<Protectors, postgres::Error> {
    let deleted: Option<bool> = conn
        .query_opt(
            "SELECT deleted_at IS NOT NULL FROM projects WHERE id = $1 FOR SHARE",
            &[&target.project],
        )?
        .map(|row| row.try_get(0))
        .transpose()?;
    let expected = match target.registry {
        Registry::Unregistered => None,
        Registry::MissingCheckout => Some(false),
        Registry::Deleted => Some(true),
    };
    let row = conn.query_one(
        "SELECT EXISTS (SELECT FROM code_indexed_project_states
                        WHERE project_id = $1 AND machine_id <> $2),
                EXISTS (SELECT FROM code_overlay_pins WHERE source_project_id = $1)",
        &[&target.project, &target.machine],
    )?;
    Ok(Protectors {
        registry_changed: deleted != expected,
        // Deleting a project withdraws every machine's selection.
        foreign_selector: target.registry != Registry::Deleted && row.try_get(0)?,
        source_pin: row.try_get(1)?,
    })
}

/// Every obligation of the project as `(machine, reason)`.
pub(super) fn obligations(
    conn: &mut impl GenericClient,
    project: Uuid,
) -> Result<Vec<(Uuid, String)>, postgres::Error> {
    conn.query(
        "SELECT machine_id, reason FROM code_index_prune_dirty_projects
         WHERE project_id = $1 AND starts_with(reason, 'vector_delete_unconfirmed:')",
        &[&project],
    )?
    .iter()
    .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
    .collect()
}

/// Whether the project's collection can hold points: a sync was attempted or finished, or a
/// delete is still unconfirmed.
pub(super) fn may_hold_points(
    conn: &mut impl GenericClient,
    project: Uuid,
) -> Result<bool, postgres::Error> {
    let attempted: bool = conn
        .query_one(
            "SELECT EXISTS (SELECT FROM code_indexed_files WHERE project_id = $1
                            AND (vectors_synced OR vector_sync_attempted_at IS NOT NULL))
                 OR EXISTS (SELECT FROM code_overlay_pins WHERE overlay_project_id = $1
                            AND (vector_projected OR vector_attempted_at IS NOT NULL))
                 OR EXISTS (SELECT FROM code_index_projection_cleanup_pending
                            WHERE project_id = $1 AND store = 'vector')",
            &[&project],
        )?
        .try_get(0)?;
    Ok(attempted || !obligations(conn, project)?.is_empty())
}

/// One file version or pin that can claim points. `xmin` changes with every update of the
/// row, so an equal value rules out a newer sync attempt, whatever its timestamp.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Claim {
    path: String,
    pin: bool,
    /// The file version's id, or the machine that owns the pin.
    key: Uuid,
    xmin: String,
}

fn claims(
    conn: &mut impl GenericClient,
    project: Uuid,
    lock: &str,
) -> Result<BTreeSet<Claim>, postgres::Error> {
    let mut claims = BTreeSet::new();
    for (pin, select) in [
        (
            false,
            "SELECT file_path, id, xmin::text FROM code_indexed_files WHERE project_id = $1",
        ),
        (
            true,
            "SELECT file_path, machine_id, xmin::text FROM code_overlay_pins
             WHERE overlay_project_id = $1",
        ),
    ] {
        for row in conn.query(&format!("{select} {lock}"), &[&project])? {
            claims.insert(Claim {
                path: row.try_get(0)?,
                pin,
                key: row.try_get(1)?,
                xmin: row.try_get(2)?,
            });
        }
    }
    Ok(claims)
}

/// Makes the claims on every unchanged path stop claiming points, and records the attempt.
/// Returns the paths that changed since `before`: a newer sync owns their points.
fn open(
    tx: &mut Transaction<'_>,
    target: &Target<'_>,
    before: &BTreeSet<Claim>,
    reason: &str,
) -> Result<BTreeSet<String>, postgres::Error> {
    let now = claims(tx, target.project, "FOR NO KEY UPDATE")?;
    let changed: BTreeSet<String> = before
        .symmetric_difference(&now)
        .map(|claim| claim.path.clone())
        .collect();
    let (pins, files): (Vec<_>, Vec<_>) = now
        .iter()
        .filter(|claim| !changed.contains(&claim.path))
        .partition(|claim| claim.pin);
    let files: Vec<Uuid> = files.iter().map(|claim| claim.key).collect();
    tx.execute(
        "UPDATE code_indexed_files SET vectors_synced = false, vector_sync_attempted_at = NULL
         WHERE id = ANY($1)",
        &[&files],
    )?;
    let machines: Vec<Uuid> = pins.iter().map(|claim| claim.key).collect();
    let paths: Vec<&str> = pins.iter().map(|claim| claim.path.as_str()).collect();
    tx.execute(
        "UPDATE code_overlay_pins p SET vector_projected = false, vector_attempted_at = NULL
         FROM unnest($2::uuid[], $3::text[]) AS unchanged (machine_id, file_path)
         WHERE p.overlay_project_id = $1
           AND (p.machine_id, p.file_path) = (unchanged.machine_id, unchanged.file_path)",
        &[&target.project, &machines, &paths],
    )?;
    tx.execute(
        "INSERT INTO code_index_prune_dirty_projects (machine_id, project_id, root_path, reason)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (machine_id, project_id) DO UPDATE
         SET root_path = excluded.root_path, reason = excluded.reason, updated_at = now()",
        &[
            &target.machine,
            &target.project,
            &target.root.to_string_lossy(),
            &reason,
        ],
    )?;
    Ok(changed)
}

/// Whether `reason` still names this machine's latest attempt. Locks the row if it does.
fn is_current(
    tx: &mut Transaction<'_>,
    target: &Target<'_>,
    reason: &str,
) -> Result<bool, postgres::Error> {
    Ok(tx
        .query_opt(
            "SELECT 1 FROM code_index_prune_dirty_projects
             WHERE machine_id = $1 AND project_id = $2 AND reason = $3 FOR UPDATE",
            &[&target.machine, &target.project, &reason],
        )?
        .is_some())
}

/// Deletes the points that one scan observed, then removes the selectors and every obligation
/// that was open before the scan. Points that a newer sync owns or that cannot be told from a
/// rewrite stay, and with them the obligation and the selectors.
pub(super) fn clear(
    conn: &mut Client,
    target: &Target<'_>,
    config: &QdrantConfig,
    guard: &mut PruneGuard<'_>,
) -> anyhow::Result<ProjectResult> {
    let project_id = target.project.to_string();
    let mut confirmed = obligations(conn, target.project)?;
    // Python records its own failed clears here. A confirmed attempt settles the one it saw.
    let pending: Option<String> = conn
        .query_opt(
            "SELECT xmin::text FROM code_index_projection_cleanup_pending
             WHERE project_id = $1 AND store = 'vector'",
            &[&target.project],
        )?
        .map(|row| row.try_get(0))
        .transpose()?;
    let before = claims(conn, target.project, "")?;
    let points = scroll_point_identities(config, &project_id, None)?;

    let reason = format!("{UNCONFIRMED}{}", Uuid::new_v4());
    let opened = guard.write(conn, |tx| {
        if protectors(tx, target)?.any() {
            return Ok(None);
        }
        open(tx, target, &before, &reason).map(Some)
    })?;
    let Some(changed) = opened else {
        return Ok(ProjectResult::Skipped("deferred_protected"));
    };

    // An older gcode's rewrite has no stamp either, so a delete could not tell them apart.
    let mut unowned = false;
    let mut unstamped = false;
    let stale = points
        .into_iter()
        .filter(|point| {
            if point.project_id.as_deref() != Some(project_id.as_str()) {
                unowned = true;
                return false;
            }
            if point.file_path.is_none() || point.write_id.is_none() {
                unstamped = true;
                return false;
            }
            point
                .file_path
                .as_ref()
                .is_some_and(|path| !changed.contains(path))
        })
        .collect();
    for batch in observed_batches(&project_id, stale) {
        let allowed = guard.write(conn, |tx| {
            Ok(!protectors(tx, target)?.any() && is_current(tx, target, &reason)?)
        })?;
        if !allowed {
            return Ok(ProjectResult::Skipped("deferred_protected"));
        }
        delete_observed_batch(config, &project_id, &batch)?;
    }
    if unowned {
        return Ok(ProjectResult::Skipped("deferred_unowned_vectors"));
    }
    if unstamped {
        return Ok(ProjectResult::Skipped("deferred_unstamped_vectors"));
    }
    if !changed.is_empty() {
        return Ok(ProjectResult::Skipped("deferred_newer_sync"));
    }

    confirmed.push((target.machine, reason.clone()));
    let settled = guard.write(conn, |tx| {
        // The points are gone, so a machine that selects the project now writes its own.
        let protectors = protectors(tx, target)?;
        if protectors.registry_changed || protectors.source_pin || !is_current(tx, target, &reason)?
        {
            return Ok(false);
        }
        for (machine, reason) in &confirmed {
            tx.execute(
                "DELETE FROM code_index_prune_dirty_projects
                 WHERE machine_id = $1 AND project_id = $2 AND reason = $3",
                &[machine, &target.project, reason],
            )?;
        }
        tx.execute(
            "DELETE FROM code_index_projection_cleanup_pending
             WHERE project_id = $1 AND store = 'vector' AND xmin::text = $2",
            &[&target.project, &pending],
        )?;
        delete_selectors(tx, target)?;
        Ok(true)
    })?;
    Ok(if settled {
        ProjectResult::Completed("reconciled")
    } else {
        ProjectResult::Skipped("deferred_unsettled")
    })
}
