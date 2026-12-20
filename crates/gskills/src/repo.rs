//! Skills SQL over one open transaction. Every statement mirrors Python's
//! `storage/skills/_metadata.py` and `_files.py`; the registry owns transaction
//! boundaries and events.

use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{Transaction, TransactionError};
use uuid::Uuid;

use crate::delivery::DeliveryDocument;
use crate::model::SkillSummary;
use crate::registry::Failure;

/// Python `list_skills`'s default page (`limit: int = 50`).
pub const LIST_LIMIT: i64 = 50;

/// Live rows a scope sees: its own project's rows and global rows for a project,
/// global rows only without one (Python `list_skills` and `count_skills`).
const VISIBLE: &str = "deleted_at IS NULL
    AND (project_id IS NULL OR ($1::uuid IS NOT NULL AND project_id = $1::uuid))";

/// Python `list_skills`: with a project, one row per name, the project row ahead of a
/// global one; ordered by name.
pub async fn list(
    tx: &Transaction<'_>,
    project: Option<Uuid>,
    limit: i64,
) -> Result<Vec<SkillSummary>, TransactionError> {
    let sql = format!(
        "SELECT id, name FROM (
             SELECT DISTINCT ON (name) id, name FROM skills
              WHERE {VISIBLE}
              ORDER BY name, (project_id IS NOT NULL) DESC
         ) AS visible ORDER BY name ASC LIMIT $2"
    );
    let rows = tx.query(&sql, &[&project, &limit]).await?;
    Ok(rows
        .into_iter()
        .map(|row| SkillSummary {
            id: row.get(0),
            name: row.get(1),
        })
        .collect())
}

/// Enabled trigger metadata, with the same project precedence as the registry list.
pub(crate) async fn list_trigger_metadata(
    tx: &Transaction<'_>,
    project: Option<Uuid>,
) -> Result<Vec<(String, Option<String>)>, TransactionError> {
    let sql = format!(
        "SELECT DISTINCT ON (name) name, metadata::text FROM skills
           WHERE {VISIBLE} AND enabled = TRUE
           ORDER BY name ASC, (project_id IS NOT NULL) DESC"
    );
    let rows = tx.query(&sql, &[&project]).await?;
    Ok(rows
        .into_iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect())
}

/// One visible skill's name, description, source type and metadata text.
pub(crate) type MetadataRow = (String, String, Option<String>, Option<String>);

/// Skill columns without the body, with the same project precedence as the registry list.
pub(crate) async fn list_metadata(
    tx: &Transaction<'_>,
    project: Option<Uuid>,
    enabled_only: bool,
) -> Result<Vec<MetadataRow>, TransactionError> {
    let sql = format!(
        "SELECT DISTINCT ON (name) name, description, source_type, metadata::text FROM skills
           WHERE {VISIBLE} AND (NOT $2 OR enabled = TRUE)
           ORDER BY name ASC, (project_id IS NOT NULL) DESC"
    );
    let rows = tx.query(&sql, &[&project, &enabled_only]).await?;
    Ok(rows
        .into_iter()
        .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3)))
        .collect())
}

/// Python `count_skills`: distinct names with a project, every row without one.
/// Without a project, global names are unique among live rows (migration 499), so the
/// distinct count equals Python's `COUNT(*)`.
pub async fn count(tx: &Transaction<'_>, project: Option<Uuid>) -> Result<i64, TransactionError> {
    let sql = format!(
        "SELECT CASE WHEN $1::uuid IS NULL THEN COUNT(*) ELSE COUNT(DISTINCT name) END
           FROM skills WHERE {VISIBLE}"
    );
    Ok(tx.query_one(&sql, &[&project]).await?.get(0))
}

/// Python `delete_skill` and `delete_skill_files`: soft-delete a live row and its live
/// files. Returns false when no live row has `id`.
pub async fn soft_delete(tx: &Transaction<'_>, id: Uuid) -> Result<bool, TransactionError> {
    let deleted = tx
        .execute(
            "UPDATE skills SET deleted_at = now(), updated_at = now()
              WHERE id = $1 AND deleted_at IS NULL",
            &[&id],
        )
        .await?;
    if deleted == 0 {
        return Ok(false);
    }
    tx.execute(
        "UPDATE skill_files SET deleted_at = now(), updated_at = now()
          WHERE skill_id = $1 AND deleted_at IS NULL",
        &[&id],
    )
    .await?;
    Ok(true)
}

/// Python `restore` and `_restore_skill_files`: clear `deleted_at` on the row, in any
/// state, and on its deleted files. Returns false when no row has `id`.
pub async fn restore(tx: &Transaction<'_>, id: Uuid) -> Result<bool, TransactionError> {
    let restored = tx
        .execute(
            "UPDATE skills SET deleted_at = NULL, updated_at = now() WHERE id = $1",
            &[&id],
        )
        .await?;
    if restored == 0 {
        return Ok(false);
    }
    tx.execute(
        "UPDATE skill_files SET deleted_at = NULL, updated_at = now()
          WHERE skill_id = $1 AND deleted_at IS NOT NULL",
        &[&id],
    )
    .await?;
    Ok(true)
}

/// An installed (global) row with empty description and content.
pub async fn insert_installed(
    tx: &Transaction<'_>,
    id: Uuid,
    name: &str,
) -> Result<(), TransactionError> {
    tx.execute(
        "INSERT INTO skills (id, name, description, content, source)
         VALUES ($1, $2, '', '', 'installed')",
        &[&id, &name],
    )
    .await?;
    Ok(())
}

/// The columns one update sets, after the registry resolved presence. `None` keeps a
/// column; for a nullable column `Some(None)` clears it. JSON columns carry their text.
#[derive(Debug, Default)]
pub struct Changes {
    pub name: Option<String>,
    pub description: Option<String>,
    pub content: Option<String>,
    pub version: Option<Option<String>>,
    pub license: Option<Option<String>>,
    pub compatibility: Option<Option<String>>,
    pub allowed_tools: Option<Option<String>>,
    pub metadata: Option<Option<String>>,
    pub enabled: Option<bool>,
    pub always_apply: Option<bool>,
    pub injection_format: Option<String>,
}

impl Changes {
    /// Python's `update_skill` returns the row untouched when nothing is set.
    pub fn is_empty(&self) -> bool {
        self.name.is_none()
            && self.description.is_none()
            && self.content.is_none()
            && self.version.is_none()
            && self.license.is_none()
            && self.compatibility.is_none()
            && self.allowed_tools.is_none()
            && self.metadata.is_none()
            && self.enabled.is_none()
            && self.always_apply.is_none()
            && self.injection_format.is_none()
    }
}

/// Python `update_skill` on a live row: set `changes` and stamp `updated_at`. Returns
/// false when no live row has `id`.
pub async fn update(
    tx: &Transaction<'_>,
    id: Uuid,
    changes: &Changes,
) -> Result<bool, TransactionError> {
    let updated = tx
        .execute(
            "UPDATE skills SET
                 name = COALESCE($2::text, name),
                 description = COALESCE($3::text, description),
                 content = COALESCE($4::text, content),
                 version = CASE WHEN $5::bool THEN $6::text ELSE version END,
                 license = CASE WHEN $7::bool THEN $8::text ELSE license END,
                 compatibility = CASE WHEN $9::bool THEN $10::text ELSE compatibility END,
                 allowed_tools =
                     CASE WHEN $11::bool THEN $12::text::jsonb ELSE allowed_tools END,
                 metadata = CASE WHEN $13::bool THEN $14::text::jsonb ELSE metadata END,
                 enabled = COALESCE($15::bool, enabled),
                 always_apply = COALESCE($16::bool, always_apply),
                 injection_format = COALESCE($17::text, injection_format),
                 updated_at = now()
              WHERE id = $1 AND deleted_at IS NULL",
            &[
                &id,
                &changes.name,
                &changes.description,
                &changes.content,
                &changes.version.is_some(),
                &changes.version.as_ref().and_then(Option::as_deref),
                &changes.license.is_some(),
                &changes.license.as_ref().and_then(Option::as_deref),
                &changes.compatibility.is_some(),
                &changes.compatibility.as_ref().and_then(Option::as_deref),
                &changes.allowed_tools.is_some(),
                &changes.allowed_tools.as_ref().and_then(Option::as_deref),
                &changes.metadata.is_some(),
                &changes.metadata.as_ref().and_then(Option::as_deref),
                &changes.enabled,
                &changes.always_apply,
                &changes.injection_format,
            ],
        )
        .await?;
    Ok(updated == 1)
}

#[derive(PartialEq, Eq)]
pub(crate) struct RefreshRevision {
    skill: String,
    files: Vec<(Uuid, String)>,
}

/// Compare the live skill and all companions, including soft-deleted files a
/// refresh may restore. Lock the parent first to fence foreign-key inserts,
/// then lock existing files in stable order for the publish transaction.
pub(crate) async fn refresh_revision(
    tx: &Transaction<'_>,
    id: Uuid,
    lock: bool,
) -> Result<Option<RefreshRevision>, TransactionError> {
    let suffix = if lock { " FOR UPDATE" } else { "" };
    let skill =
        format!("SELECT xmin::text FROM skills WHERE id = $1 AND deleted_at IS NULL{suffix}");
    let Some(skill) = tx.query_opt(&skill, &[&id]).await? else {
        return Ok(None);
    };
    let files =
        format!("SELECT id, xmin::text FROM skill_files WHERE skill_id = $1 ORDER BY id{suffix}");
    let files = tx
        .query(&files, &[&id])
        .await?
        .iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
        .collect::<Result<_, TransactionError>>()?;
    Ok(Some(RefreshRevision {
        skill: skill.try_get(0)?,
        files,
    }))
}

pub(crate) struct RefreshFile<'a> {
    pub path: &'a str,
    pub content: &'a str,
    pub kind: &'static str,
    pub hash: String,
    pub size: i32,
}

pub(crate) async fn replace_refresh_files(
    tx: &Transaction<'_>,
    id: Uuid,
    files: &[RefreshFile<'_>],
) -> Result<(), TransactionError> {
    for file in files {
        tx.execute(
            "INSERT INTO skill_files (id, skill_id, path, file_type, content, content_hash, size_bytes)
             VALUES ($1,$2,$3,$4,$5,$6,$7)
             ON CONFLICT (skill_id, path) DO UPDATE SET file_type = EXCLUDED.file_type,
                 content = EXCLUDED.content, content_hash = EXCLUDED.content_hash,
                 size_bytes = EXCLUDED.size_bytes, deleted_at = NULL, updated_at = now()
             WHERE (skill_files.file_type, skill_files.content, skill_files.content_hash,
                    skill_files.size_bytes)
                IS DISTINCT FROM (EXCLUDED.file_type, EXCLUDED.content, EXCLUDED.content_hash,
                                  EXCLUDED.size_bytes)
                OR skill_files.deleted_at IS NOT NULL",
            &[&Uuid::new_v4(), &id, &file.path, &file.kind, &file.content, &file.hash, &file.size],
        )
        .await?;
    }
    let paths: Vec<_> = files.iter().map(|file| file.path).collect();
    tx.execute(
        "UPDATE skill_files SET deleted_at = now(), updated_at = now()
          WHERE skill_id = $1 AND deleted_at IS NULL AND path <> ALL($2::text[])",
        &[&id, &paths],
    )
    .await?;
    Ok(())
}

/// A live row's description and metadata text, as Python's `get_skill` serves them.
pub async fn details(
    tx: &Transaction<'_>,
    id: Uuid,
) -> Result<Option<(String, Option<String>)>, TransactionError> {
    let row = tx
        .query_opt(
            "SELECT description, metadata::text FROM skills
              WHERE id = $1 AND deleted_at IS NULL",
            &[&id],
        )
        .await?;
    Ok(row.map(|row| (row.get(0), row.get(1))))
}

/// Python `get_by_name` (`storage/skills/_metadata.py:293-362`): with a project,
/// its live row precedes the live global row of the same name, unless that
/// project row was registered from a bundled template tree; without one, only
/// the global row.
pub async fn by_name(
    tx: &Transaction<'_>,
    project: Option<Uuid>,
    name: &str,
) -> Result<Option<SkillSummary>, TransactionError> {
    if let Some(project) = project {
        let row = tx
            .query_opt(
                "SELECT id, name, source_path FROM skills
                  WHERE name = $1 AND deleted_at IS NULL AND project_id = $2 LIMIT 1",
                &[&name, &project],
            )
            .await?;
        if let Some(row) = row {
            let source: Option<String> = row.get(2);
            if !bundled_template_path(source.as_deref()) {
                return Ok(Some(SkillSummary {
                    id: row.get(0),
                    name: row.get(1),
                }));
            }
        }
    }
    let row = tx
        .query_opt(
            "SELECT id, name FROM skills
              WHERE name = $1 AND deleted_at IS NULL AND project_id IS NULL LIMIT 1",
            &[&name],
        )
        .await?;
    Ok(row.map(|row| SkillSummary {
        id: row.get(0),
        name: row.get(1),
    }))
}

/// The live global skill body that bundled sync wrote from exactly `source_path`.
pub(crate) async fn installed_bundled_body(
    tx: &Transaction<'_>,
    source_path: &str,
) -> Result<Option<String>, TransactionError> {
    let row = tx
        .query_opt(
            "SELECT content FROM skills
              WHERE source_path = $1 AND source_type = 'filesystem'
                AND project_id IS NULL AND deleted_at IS NULL",
            &[&source_path],
        )
        .await?;
    Ok(row.map(|row| row.get(0)))
}

/// The live content of `file` in the skill [`installed_bundled_body`] selects. The skill is
/// resolved first, so more than one live row at `source_path` is an error whatever files the
/// rows hold.
pub(crate) async fn installed_bundled_file(
    tx: &Transaction<'_>,
    source_path: &str,
    file: &str,
) -> Result<Option<String>, TransactionError> {
    let Some(skill) = tx
        .query_opt(
            "SELECT id FROM skills
              WHERE source_path = $1 AND source_type = 'filesystem'
                AND project_id IS NULL AND deleted_at IS NULL",
            &[&source_path],
        )
        .await?
    else {
        return Ok(None);
    };
    let skill: Uuid = skill.get(0);
    let row = tx
        .query_opt(
            "SELECT content FROM skill_files
              WHERE skill_id = $1 AND path = $2 AND deleted_at IS NULL",
            &[&skill, &file],
        )
        .await?;
    Ok(row.map(|row| row.get(0)))
}

/// Project a live owner by exact ID inside the caller's read snapshot.
pub(crate) async fn delivery_owner(
    tx: &Transaction<'_>,
    id: Uuid,
) -> Result<Option<DeliveryDocument>, Failure> {
    let Some(row) = tx
        .query_opt(
            "SELECT name, content, description, version, license, compatibility,
                    COALESCE(NULLIF(allowed_tools, 'null'::jsonb), '[]'::jsonb)::text AS tools,
                    COALESCE(metadata, 'null'::jsonb)::text AS metadata,
                    enabled IS TRUE AS enabled,
                    CASE WHEN source = 'project' THEN 'project' ELSE 'installed' END AS scope,
                    source_type, source_path, source_ref
               FROM skills WHERE id = $1 AND deleted_at IS NULL",
            &[&id],
        )
        .await?
    else {
        return Ok(None);
    };
    let tools: &str = row.get("tools");
    let metadata: &str = row.get("metadata");
    Ok(Some(DeliveryDocument {
        id,
        name: row.get("name"),
        path: None,
        content: row.get("content"),
        description: row.get("description"),
        version: row.get("version"),
        license: row.get("license"),
        compatibility: row.get("compatibility"),
        allowed_tools: serde_json::from_str(tools).map_err(DomainError::internal)?,
        metadata: serde_json::from_str(metadata).map_err(DomainError::internal)?,
        enabled: row.get("enabled"),
        source_scope: row.get("scope"),
        source_type: row.get("source_type"),
        source_path: row.get("source_path"),
        source_ref: row.get("source_ref"),
    }))
}

/// Python `is_bundled_template_path` (`storage/skills/_bundled.py:25-38`): the
/// path's components hold the template tree's four components in sequence.
pub(crate) fn bundled_template_path(source: Option<&str>) -> bool {
    const TREE: [&str; 4] = ["gobby", "install", "shared", "skills"];
    let Some(source) = source.filter(|source| !source.is_empty()) else {
        return false;
    };
    let parts: Vec<&str> = source
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    parts.windows(TREE.len()).any(|window| window == TREE)
}
