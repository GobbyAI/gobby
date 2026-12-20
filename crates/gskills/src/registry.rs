//! Skill registry operations: one transaction each, events only after commit.

use std::sync::Arc;
use std::time::SystemTime;

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::presence::Presence;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::model::{
    RegistryEvent, SkillDetails, SkillMetadata, SkillStats, SkillSummary, SkillUpdate,
};
use crate::parser::validate_runtime_metadata;
use crate::repo::{self, Changes};
use crate::search::is_internal;

pub(crate) mod http;
pub(crate) mod mutations;

/// PostgreSQL `unique_violation`, raised by migration 499's live-name slot.
const UNIQUE_VIOLATION: &str = "23505";

/// Purge one oldest-first batch of expired soft-deleted skills. Companions
/// cascade with the owner; name-based session history is independent.
pub async fn purge_soft_deleted_before(
    pool: &Pool,
    cutoff: SystemTime,
) -> Result<u64, DomainError> {
    const BATCH_LIMIT: i64 = 500;
    let deleted = pool
        .fenced_transaction(None, async |tx| -> Result<_, Failure> {
            // Lock the selected owners so a concurrent restore cannot be lost.
            Ok(tx
                .execute(
                    "WITH expired AS (
                         SELECT id FROM skills WHERE deleted_at < $1
                         ORDER BY deleted_at, id LIMIT $2 FOR UPDATE SKIP LOCKED
                     )
                     DELETE FROM skills WHERE id IN (SELECT id FROM expired)",
                    &[&cutoff, &BATCH_LIMIT],
                )
                .await?)
        })
        .await?;
    Ok(deleted)
}

/// The dormant registry surface used by the storage contract tests.
pub struct Registry {
    pool: Arc<Pool>,
    publish: Box<dyn Fn(RegistryEvent) + Send + Sync>,
}

/// A transaction closure's failure: a domain refusal it chose, or a database error.
pub(crate) enum Failure {
    Domain(DomainError),
    Database(TransactionError),
}

impl From<TransactionError> for Failure {
    fn from(error: TransactionError) -> Self {
        Self::Database(error)
    }
}

impl From<DomainError> for Failure {
    fn from(error: DomainError) -> Self {
        Self::Domain(error)
    }
}

impl From<Failure> for DomainError {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::Domain(error) => error,
            Failure::Database(TransactionError::Server(error))
                if error.code().map(|state| state.code()) == Some(UNIQUE_VIOLATION) =>
            {
                DomainError::new(
                    DomainErrorClass::Conflict,
                    "a live skill already holds this name in this scope",
                )
            }
            Failure::Database(TransactionError::Pool(_) | TransactionError::Stale(_)) => {
                DomainError::new(
                    DomainErrorClass::Unavailable,
                    "the skill registry is unavailable",
                )
            }
            Failure::Database(error) => DomainError::internal(error),
        }
    }
}

fn missing(id: Uuid) -> Failure {
    // Python's ValueError text: `Skill {skill_id} not found`.
    Failure::Domain(DomainError::new(
        DomainErrorClass::Missing,
        format!("Skill {id} not found"),
    ))
}

impl Registry {
    pub fn new(pool: Pool, publish: impl Fn(RegistryEvent) + Send + Sync + 'static) -> Self {
        Self::with_shared_pool(Arc::new(pool), publish)
    }

    /// Use a pool shared by the registry's host without opening another connection pool.
    pub fn with_shared_pool(
        pool: Arc<Pool>,
        publish: impl Fn(RegistryEvent) + Send + Sync + 'static,
    ) -> Self {
        Self {
            pool,
            publish: Box::new(publish),
        }
    }

    /// The registry's pool, for the sibling projection and search modules.
    pub(crate) fn pool(&self) -> &Pool {
        &self.pool
    }

    /// Python `list_skills` with its default page.
    pub async fn list(&self, project: Option<Uuid>) -> Result<Vec<SkillSummary>, DomainError> {
        let rows = self
            .pool
            .transaction(None, async |tx| -> Result<_, Failure> {
                Ok(repo::list(tx, project, repo::LIST_LIMIT).await?)
            })
            .await?;
        Ok(rows)
    }

    /// Python `count_skills` for the scope, as `/api/skills/stats` reports `total`.
    pub async fn stats(&self, project: Option<Uuid>) -> Result<SkillStats, DomainError> {
        let total = self
            .pool
            .transaction(None, async |tx| -> Result<_, Failure> {
                Ok(repo::count(tx, project).await?)
            })
            .await?;
        Ok(SkillStats {
            total: u64::try_from(total).map_err(DomainError::internal)?,
        })
    }

    /// Soft-delete a live skill and its files in one transaction, then publish one
    /// `Deleted` event.
    pub async fn delete(&self, id: Uuid) -> Result<(), DomainError> {
        self.pool
            .transaction(None, async |tx| -> Result<_, Failure> {
                if repo::soft_delete(tx, id).await? {
                    Ok(())
                } else {
                    Err(missing(id))
                }
            })
            .await?;
        (self.publish)(RegistryEvent::Deleted { skill_id: id });
        Ok(())
    }

    /// Clear a skill's deletion and its files' deletions. A live row holding the name
    /// in the same scope refuses with `Conflict` and nothing changes.
    pub async fn restore(&self, id: Uuid) -> Result<(), DomainError> {
        self.pool
            .transaction(None, async |tx| -> Result<_, Failure> {
                if repo::restore(tx, id).await? {
                    Ok(())
                } else {
                    Err(missing(id))
                }
            })
            .await?;
        Ok(())
    }

    /// Insert an installed (global) skill. A live global row with the name refuses with
    /// `Conflict`.
    pub async fn create_installed(&self, id: Uuid, name: &str) -> Result<(), DomainError> {
        self.pool
            .transaction(None, async |tx| -> Result<_, Failure> {
                Ok(repo::insert_installed(tx, id, name).await?)
            })
            .await?;
        Ok(())
    }

    /// Python `update_skill` from the HTTP body. Metadata is validated before any write.
    pub async fn update(
        &self,
        id: Uuid,
        request: SkillUpdate,
    ) -> Result<SkillDetails, DomainError> {
        let changes = changes(request)?;
        let details = self
            .pool
            .transaction(None, async |tx| -> Result<_, Failure> {
                if !changes.is_empty() && !repo::update(tx, id, &changes).await? {
                    return Err(missing(id));
                }
                let (description, metadata) =
                    repo::details(tx, id).await?.ok_or_else(|| missing(id))?;
                let metadata = metadata
                    .map(|text| serde_json::from_str::<Value>(&text))
                    .transpose()
                    .map_err(DomainError::internal)?;
                Ok(SkillDetails {
                    description,
                    metadata,
                })
            })
            .await?;
        Ok(details)
    }
}

/// Read metadata for each installed, enabled skill visible to the admitted project.
pub async fn installed_trigger_metadata(
    pool: &Pool,
    project: Option<Uuid>,
) -> Result<Vec<(String, Option<Value>)>, DomainError> {
    let rows = pool
        .transaction(None, async |tx| -> Result<_, Failure> {
            Ok(repo::list_trigger_metadata(tx, project).await?)
        })
        .await?;
    rows.into_iter()
        .map(|(name, metadata)| {
            let metadata = metadata
                .as_deref()
                .map(serde_json::from_str)
                .transpose()
                .map_err(DomainError::internal)?;
            Ok((name, metadata))
        })
        .collect()
}

/// Read one row per skill name visible to `project`, its own row ahead of a global one,
/// without skill bodies. Python's exclusion selectors also see disabled skills.
pub async fn visible_skill_metadata(
    pool: &Pool,
    project: Option<Uuid>,
    enabled_only: bool,
) -> Result<Vec<SkillMetadata>, DomainError> {
    let rows = pool
        .transaction(None, async |tx| -> Result<_, Failure> {
            Ok(repo::list_metadata(tx, project, enabled_only).await?)
        })
        .await?;
    rows.into_iter()
        .map(|(name, description, source_type, metadata)| {
            let metadata: Option<Value> = metadata
                .as_deref()
                .map(serde_json::from_str)
                .transpose()
                .map_err(DomainError::internal)?;
            Ok(SkillMetadata {
                name,
                description,
                internal: metadata.as_ref().is_some_and(is_internal),
                source_type,
                metadata,
            })
        })
        .collect()
}

/// The body of the live installed skill that bundled sync wrote from `source_path`.
pub async fn installed_bundled_body(
    pool: &Pool,
    source_path: &str,
) -> Result<Option<String>, DomainError> {
    let body = pool
        .transaction(None, async |tx| -> Result<_, Failure> {
            Ok(repo::installed_bundled_body(tx, source_path).await?)
        })
        .await?;
    Ok(body)
}

/// The content of `file` in the live installed skill that bundled sync wrote from
/// `source_path`. More than one such skill is ambiguous and an error.
pub async fn installed_bundled_file(
    pool: &Pool,
    source_path: &str,
    file: &str,
) -> Result<Option<String>, DomainError> {
    let content = pool
        .read_snapshot(async |tx| -> Result<_, Failure> {
            Ok(repo::installed_bundled_file(tx, source_path, file).await?)
        })
        .await?;
    Ok(content)
}

/// Resolve presence into column changes. Python stores an empty `allowed_tools` list or
/// an empty `metadata` mapping as NULL, and so does this.
fn changes(request: SkillUpdate) -> Result<Changes, DomainError> {
    if let Presence::Value(metadata) = &request.metadata {
        validate_runtime_metadata(metadata)
            .map_err(|error| DomainError::new(DomainErrorClass::Validation, error.to_string()))?;
    }
    let allowed_tools = nullable(request.allowed_tools, |tools| {
        (!tools.is_empty()).then(|| Value::from(tools).to_string())
    });
    let metadata = nullable(request.metadata, |metadata: Map<String, Value>| {
        (!metadata.is_empty()).then(|| Value::Object(metadata).to_string())
    });
    Ok(Changes {
        name: request.name,
        description: request.description,
        content: request.content,
        version: nullable(request.version, Some),
        license: nullable(request.license, Some),
        compatibility: nullable(request.compatibility, Some),
        allowed_tools,
        metadata,
        enabled: request.enabled,
        always_apply: request.always_apply,
        injection_format: request.injection_format,
    })
}

/// Absent keeps the column, null clears it, a value sets what `store` makes of it.
fn nullable<T>(
    field: Presence<T>,
    store: impl FnOnce(T) -> Option<String>,
) -> Option<Option<String>> {
    match field {
        Presence::Absent => None,
        Presence::Null => Some(None),
        Presence::Value(value) => Some(store(value)),
    }
}
