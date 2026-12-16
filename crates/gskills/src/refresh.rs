//! Dormant publication of a prepared skill refresh.

use std::{collections::BTreeMap, sync::LazyLock};

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

use crate::files::{file_type, sha256_hex};
use crate::parser::{ParsedSkill, parse_skill};
use crate::registry::Failure;
use crate::repo::{self, Changes, RefreshFile};
use crate::scanner::{ScanFile, Scanner};

static SCANNER: LazyLock<Scanner> = LazyLock::new(Scanner::embedded);

/// Acquired document and optional authoritative companion inventory.
pub struct RefreshSource {
    pub document: Vec<u8>,
    /// An absent inventory preserves existing files. An empty inventory clears them.
    pub files: Option<BTreeMap<String, String>>,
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
    let (changes, files) = prepare(&source)?;
    pool.transaction(None, async |tx| -> Result<_, Failure> {
        if repo::refresh_revision(tx, id, true).await?.as_ref() != Some(&revision)
            || !repo::update(tx, id, &changes).await?
        {
            return Err(DomainError::new(
                DomainErrorClass::Conflict,
                "Skill changed during refresh",
            )
            .into());
        }
        if let Some(files) = files {
            repo::replace_refresh_files(tx, id, &files).await?;
        }
        Ok(())
    })
    .await?;
    published(id);
    Ok(())
}

fn prepare(source: &RefreshSource) -> Result<(Changes, Option<Vec<RefreshFile<'_>>>), DomainError> {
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
    let scan_files: Vec<_> = source
        .files
        .iter()
        .flatten()
        .map(|(path, content)| ScanFile { path, content })
        .collect();
    SCANNER
        .scan_for_publish(&name, &body, &scan_files)
        .map_err(|_| {
            DomainError::new(
                DomainErrorClass::Validation,
                "Skill refresh failed scanning",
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
    Ok((changes, files))
}
