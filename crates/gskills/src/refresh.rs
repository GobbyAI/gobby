//! Dormant publication of a prepared skill refresh.

use std::{collections::BTreeMap, sync::LazyLock};

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::{Pool, Transaction};
use uuid::Uuid;

use crate::files::{file_type, sha256_hex};
use crate::parser::{ParsedSkill, parse_skill};
use crate::registry::Failure;
use crate::repo::{self, Changes, RefreshFile, RefreshRevision};
use crate::scanner::{ScanFile, Scanner};

static SCANNER: LazyLock<Scanner> = LazyLock::new(Scanner::embedded);

/// Acquired document and optional authoritative companion inventory.
pub struct RefreshSource {
    pub document: Vec<u8>,
    /// An absent inventory preserves existing files. An empty inventory clears them.
    pub files: Option<BTreeMap<String, String>>,
}

/// Persisted origin supplied to a trusted refresh acquirer after admission.
pub struct RefreshOrigin {
    pub id: Uuid,
    pub project: Option<Uuid>,
    pub path: Option<String>,
    pub source_type: Option<String>,
    pub reference: Option<String>,
}

struct Prepared<'a> {
    name: String,
    changes: Changes,
    files: Option<Vec<RefreshFile<'a>>>,
}

/// Prepare a replacement outside the write transaction and publish it only if
/// the skill and its companion inventory still match their read revisions.
pub async fn refresh(
    pool: &Pool,
    id: Uuid,
    acquire: impl AsyncFnOnce() -> Result<RefreshSource, DomainError>,
    published: impl FnOnce(Uuid),
) -> Result<(), DomainError> {
    let revision = pool
        .transaction(None, async |tx| -> Result<_, Failure> {
            Ok(repo::refresh_revision(tx, id, false).await?)
        })
        .await?
        .ok_or_else(|| DomainError::new(DomainErrorClass::Missing, "Skill not found"))?;
    let source = acquire().await?;
    let prepared = prepare(&source)?;
    scan(&source, &prepared)?;
    publish(pool, id, &revision, &prepared).await?;
    published(id);
    Ok(())
}

pub(crate) async fn refresh_if_changed(
    pool: &Pool,
    id: Uuid,
    revision: RefreshRevision,
    source: RefreshSource,
) -> Result<bool, DomainError> {
    let prepared = prepare(&source)?;
    let unchanged = pool
        .transaction(None, async |tx| -> Result<_, Failure> {
            check_revision(tx, id, &revision).await?;
            matches_storage(tx, id, &prepared).await
        })
        .await?;
    if unchanged {
        return Ok(false);
    }
    scan(&source, &prepared)?;
    publish(pool, id, &revision, &prepared).await?;
    Ok(true)
}

async fn publish(
    pool: &Pool,
    id: Uuid,
    revision: &RefreshRevision,
    prepared: &Prepared<'_>,
) -> Result<(), DomainError> {
    pool.transaction(None, async |tx| -> Result<_, Failure> {
        check_revision(tx, id, revision).await?;
        if !repo::update(tx, id, &prepared.changes).await? {
            return Err(changed());
        }
        if let Some(files) = &prepared.files {
            repo::replace_refresh_files(tx, id, files).await?;
        }
        Ok(())
    })
    .await
    .map_err(DomainError::from)
}

async fn check_revision(
    tx: &Transaction<'_>,
    id: Uuid,
    revision: &RefreshRevision,
) -> Result<(), Failure> {
    if repo::refresh_revision(tx, id, true).await?.as_ref() != Some(revision) {
        return Err(changed());
    }
    Ok(())
}

fn changed() -> Failure {
    DomainError::new(DomainErrorClass::Conflict, "Skill changed during refresh").into()
}

async fn matches_storage(
    tx: &Transaction<'_>,
    id: Uuid,
    prepared: &Prepared<'_>,
) -> Result<bool, Failure> {
    let changes = &prepared.changes;
    let matches: bool = tx
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM skills WHERE id = $1
            AND description IS NOT DISTINCT FROM $2
            AND content IS NOT DISTINCT FROM $3
            AND version IS NOT DISTINCT FROM $4
            AND license IS NOT DISTINCT FROM $5
            AND compatibility IS NOT DISTINCT FROM $6
            AND allowed_tools IS NOT DISTINCT FROM $7::text::jsonb
            AND metadata IS NOT DISTINCT FROM $8::text::jsonb)",
            &[
                &id,
                &changes.description,
                &changes.content,
                &changes.version.as_ref().and_then(Option::as_deref),
                &changes.license.as_ref().and_then(Option::as_deref),
                &changes.compatibility.as_ref().and_then(Option::as_deref),
                &changes.allowed_tools.as_ref().and_then(Option::as_deref),
                &changes.metadata.as_ref().and_then(Option::as_deref),
            ],
        )
        .await?
        .get(0);
    if !matches {
        return Ok(false);
    }
    let Some(files) = &prepared.files else {
        return Ok(true);
    };
    let stored = tx
        .query(
            "SELECT path, content_hash FROM skill_files WHERE skill_id = $1 AND deleted_at IS NULL
         ORDER BY path COLLATE \"C\"",
            &[&id],
        )
        .await?;
    Ok(stored
        .iter()
        .map(|row| (row.get::<_, &str>(0), row.get::<_, &str>(1)))
        .eq(files.iter().map(|file| (file.path, file.hash.as_str()))))
}

fn prepare(source: &RefreshSource) -> Result<Prepared<'_>, DomainError> {
    let ParsedSkill {
        name,
        description,
        body,
        version,
        license,
        compatibility,
        allowed_tools,
        metadata,
        ..
    } = parse_skill(&source.document).map_err(|_| {
        DomainError::new(
            DomainErrorClass::Validation,
            "Invalid skill refresh document",
        )
    })?;
    let files = source
        .files
        .as_ref()
        .map(|files| {
            files
                .iter()
                .map(|(path, content)| {
                    Ok(RefreshFile {
                        path,
                        content,
                        kind: file_type(path),
                        hash: sha256_hex(content),
                        size: i32::try_from(content.len()).map_err(DomainError::internal)?,
                    })
                })
                .collect::<Result<Vec<_>, DomainError>>()
        })
        .transpose()?;
    let changes = Changes {
        description: Some(description),
        content: Some(body),
        version: Some(version),
        license: Some(license),
        compatibility: Some(compatibility),
        allowed_tools: Some(
            allowed_tools
                .as_ref()
                .map(serde_json::to_string)
                .transpose()
                .map_err(DomainError::internal)?,
        ),
        metadata: Some(
            metadata
                .as_ref()
                .map(serde_json::to_string)
                .transpose()
                .map_err(DomainError::internal)?,
        ),
        ..Changes::default()
    };
    Ok(Prepared {
        name,
        changes,
        files,
    })
}

fn scan(source: &RefreshSource, prepared: &Prepared<'_>) -> Result<(), DomainError> {
    let scan_files: Vec<_> = source
        .files
        .iter()
        .flatten()
        .map(|(path, content)| ScanFile { path, content })
        .collect();
    SCANNER
        .scan_for_publish(
            &prepared.name,
            prepared.changes.content.as_deref().unwrap_or_default(),
            &scan_files,
        )
        .map_err(|_| {
            DomainError::new(
                DomainErrorClass::Validation,
                "Skill refresh failed scanning",
            )
        })?;
    Ok(())
}
