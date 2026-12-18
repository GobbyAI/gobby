use std::collections::{HashMap, HashSet};

use gobby_core::postgres_pool::{Transaction, TransactionError};
use serde_json::Value;
use uuid::Uuid;

use crate::registry::Failure;
use crate::repo;

use super::{PROJECT_SYNC, Snapshot};

pub(super) struct ScopeRow {
    id: Uuid,
    name: String,
    revision: String,
    live: bool,
    owned: bool,
}

impl ScopeRow {
    pub(super) fn shadows(&self, name: &str) -> bool {
        self.live && self.owned && self.name == name
    }
}

pub(super) async fn scope_rows(
    tx: &Transaction<'_>,
    project: Option<Uuid>,
    lock: bool,
) -> Result<Vec<ScopeRow>, TransactionError> {
    let source = if project.is_some() {
        "project"
    } else {
        "installed"
    };
    let select = "SELECT id, name, xmin::text AS revision, deleted_at IS NULL AS live,
                         metadata, source_type, source_path
                    FROM skills
                   WHERE project_id IS NOT DISTINCT FROM $1 AND source = $2
                   ORDER BY deleted_at NULLS FIRST, id";
    let query = if lock {
        format!("{select} FOR UPDATE")
    } else {
        select.to_owned()
    };
    let rows = tx.query(&query, &[&project, &source]).await?;
    rows.iter()
        .map(|row| {
            let name: String = row.try_get("name")?;
            let owned = if project.is_some() {
                let metadata: Option<Value> = row.try_get("metadata")?;
                metadata
                    .as_ref()
                    .and_then(Value::as_object)
                    .is_some_and(|value| value.contains_key(PROJECT_SYNC))
            } else {
                // Only bundled sync writes 'filesystem' at the exact relative path; move,
                // refresh and update leave both columns alone. Metadata is user-editable,
                // so it neither grants nor removes ownership.
                let source_type: Option<&str> = row.try_get("source_type")?;
                let source_path: Option<&str> = row.try_get("source_path")?;
                source_type == Some("filesystem") && bundled_path(source_path, &name)
            };
            Ok(ScopeRow {
                id: row.try_get("id")?,
                name,
                revision: row.try_get("revision")?,
                live: row.try_get("live")?,
                owned,
            })
        })
        .collect()
}

/// The exact path bundled reconciliation records for `name`; no other prefix counts.
fn bundled_path(path: Option<&str>, name: &str) -> bool {
    if matches!(name, "" | "." | "..") || name.contains(['/', '\\']) {
        return false;
    }
    path == Some(format!("gobby/install/shared/skills/{name}/SKILL.md").as_str())
}

/// What one publication did. A live row owned by the user counts as `Unchanged`.
pub(super) enum Outcome {
    Created,
    Updated,
    Unchanged,
}

pub(super) async fn publish(
    tx: &Transaction<'_>,
    project: Option<Uuid>,
    rows: &[ScopeRow],
    snapshot: &Snapshot,
) -> Result<Outcome, Failure> {
    let document = &snapshot.document;
    let mut matching = rows.iter().filter(|row| row.name == document.name);
    let live = matching.clone().find(|row| row.live);
    if live.is_some_and(|row| !row.owned) {
        return Ok(Outcome::Unchanged);
    }
    let existing = live.or_else(|| matching.find(|row| row.owned));
    let id = existing.map_or_else(Uuid::new_v4, |row| row.id);
    let source = if project.is_some() {
        "project"
    } else {
        "installed"
    };
    let row_changed = tx.execute(
        "INSERT INTO skills (id, name, description, content, version, license, compatibility,
                             allowed_tools, metadata, source_path, source_type, always_apply,
                             injection_format, project_id, source)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,'filesystem',$11,$12,$13,$14)
         ON CONFLICT (id) DO UPDATE SET description = EXCLUDED.description, content = EXCLUDED.content,
             version = EXCLUDED.version, license = EXCLUDED.license, compatibility = EXCLUDED.compatibility,
             allowed_tools = EXCLUDED.allowed_tools, metadata = EXCLUDED.metadata,
             source_path = EXCLUDED.source_path, source_type = EXCLUDED.source_type, source_ref = NULL,
             always_apply = EXCLUDED.always_apply, injection_format = EXCLUDED.injection_format,
             enabled = CASE WHEN skills.deleted_at IS NOT NULL THEN TRUE ELSE skills.enabled END,
             deleted_at = NULL, updated_at = now()
         WHERE (skills.description, skills.content, skills.version, skills.license, skills.compatibility,
                skills.allowed_tools, skills.metadata, skills.source_path, skills.source_type, skills.source_ref,
                skills.always_apply, skills.injection_format)
            IS DISTINCT FROM
               (EXCLUDED.description, EXCLUDED.content, EXCLUDED.version, EXCLUDED.license, EXCLUDED.compatibility,
                EXCLUDED.allowed_tools, EXCLUDED.metadata, EXCLUDED.source_path, EXCLUDED.source_type, EXCLUDED.source_ref,
                EXCLUDED.always_apply, EXCLUDED.injection_format)
            OR skills.deleted_at IS NOT NULL",
        &[&id, &document.name, &document.description, &document.body, &document.version,
          &document.license, &document.compatibility,
          &document.allowed_tools.as_ref().map(|tools| serde_json::json!(tools)),
          &document.metadata.as_ref().map(|metadata| serde_json::json!(metadata)),
          &snapshot.source_path, &document.always_apply, &document.injection_format, &project, &source],
    ).await? != 0;

    let mut files_changed = false;
    for file in &snapshot.files {
        files_changed |= tx.execute(
            "INSERT INTO skill_files (id, skill_id, path, file_type, content, content_hash, size_bytes)
             VALUES ($1,$2,$3,$4,$5,$6,$7)
             ON CONFLICT (skill_id, path) DO UPDATE SET file_type = EXCLUDED.file_type,
                 content = EXCLUDED.content, content_hash = EXCLUDED.content_hash,
                 size_bytes = EXCLUDED.size_bytes, deleted_at = NULL, updated_at = now()
             WHERE (skill_files.file_type, skill_files.content_hash, skill_files.size_bytes)
                IS DISTINCT FROM (EXCLUDED.file_type, EXCLUDED.content_hash, EXCLUDED.size_bytes)
                OR skill_files.deleted_at IS NOT NULL",
            &[&Uuid::new_v4(), &id, &file.path, &file.kind, &file.content, &file.hash, &file.size],
        ).await? != 0;
    }
    let paths: Vec<&str> = snapshot
        .files
        .iter()
        .map(|file| file.path.as_str())
        .collect();
    files_changed |= tx
        .execute(
            "UPDATE skill_files SET deleted_at = now(), updated_at = now()
          WHERE skill_id = $1 AND deleted_at IS NULL AND path <> ALL($2::text[])",
            &[&id, &paths],
        )
        .await?
        != 0;
    if files_changed {
        tx.execute("UPDATE skills SET updated_at = now() WHERE id = $1", &[&id])
            .await?;
    }
    Ok(if existing.is_none() {
        Outcome::Created
    } else if row_changed || files_changed {
        Outcome::Updated
    } else {
        Outcome::Unchanged
    })
}

pub(super) async fn retire_missing(
    tx: &Transaction<'_>,
    preceding: &[ScopeRow],
    current: &[ScopeRow],
    snapshots: &[Snapshot],
) -> Result<usize, TransactionError> {
    let on_disk: HashSet<_> = snapshots
        .iter()
        .map(|snapshot| snapshot.document.name.as_str())
        .collect();
    let prior: HashMap<_, _> = preceding
        .iter()
        .filter(|row| row.live && row.owned)
        .map(|row| (row.id, row.revision.as_str()))
        .collect();
    let mut retired = 0;
    for row in current {
        if row.live
            && row.owned
            && !on_disk.contains(row.name.as_str())
            && prior.get(&row.id) == Some(&row.revision.as_str())
        {
            repo::soft_delete(tx, row.id).await?;
            retired += 1;
        }
    }
    Ok(retired)
}
