//! Registry operations used by explicitly composed MCP mutation tools.

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::{Transaction, TransactionError};
use uuid::Uuid;

use crate::model::{RegistryEvent, SkillSummary};
use crate::refresh::RefreshOrigin;
use crate::repo::{self, RefreshRevision};

use super::{Failure, Registry, missing};

pub(crate) struct Selection<'a> {
    pub(crate) id: Option<&'a str>,
    pub(crate) name: Option<&'a str>,
    pub(crate) project: Option<Uuid>,
}

struct Selected {
    skill: SkillSummary,
    deleted: bool,
    project: Option<Uuid>,
    path: Option<String>,
    source_type: Option<String>,
    reference: Option<String>,
}

const BY_ID: &str = "SELECT id, name, deleted_at IS NOT NULL, project_id, source_path,
    source_type, source_ref FROM skills
    WHERE id = $1 AND ($2 OR deleted_at IS NULL) FOR UPDATE";
const BY_NAME: &str = "SELECT id, name, deleted_at IS NOT NULL, project_id, source_path,
    source_type, source_ref FROM skills
    WHERE name = $1 AND project_id IS NOT DISTINCT FROM $2 AND ($3 OR deleted_at IS NULL)
    LIMIT 1 FOR UPDATE";

impl Registry {
    pub(crate) async fn remove_selected(
        &self,
        selection: Selection<'_>,
    ) -> Result<SkillSummary, DomainError> {
        let skill = self
            .pool
            .transaction(None, async |tx| -> Result<_, Failure> {
                let Selected { skill, .. } = select(tx, &selection, false).await?;
                if !repo::soft_delete(tx, skill.id).await? {
                    return Err(missing(skill.id));
                }
                Ok(skill)
            })
            .await?;
        (self.publish)(RegistryEvent::Deleted { skill_id: skill.id });
        Ok(skill)
    }

    pub(crate) async fn restore_selected(
        &self,
        selection: Selection<'_>,
    ) -> Result<SkillSummary, DomainError> {
        let skill = self
            .pool
            .transaction(None, async |tx| -> Result<_, Failure> {
                let Selected { skill, deleted, .. } = select(tx, &selection, true).await?;
                if !deleted {
                    return Err(DomainError::new(
                        DomainErrorClass::Validation,
                        format!("Skill '{}' is not deleted", skill.name),
                    )
                    .into());
                }
                if !repo::restore(tx, skill.id).await.map_err(restore_error)? {
                    return Err(missing(skill.id));
                }
                Ok(skill)
            })
            .await?;
        self.http_updated(skill.id);
        Ok(skill)
    }

    pub(crate) async fn refresh_selected(
        &self,
        selection: Selection<'_>,
    ) -> Result<(RefreshOrigin, RefreshRevision), DomainError> {
        self.pool
            .transaction(None, async |tx| -> Result<_, Failure> {
                let target = select(tx, &selection, false).await?;
                let id = target.skill.id;
                let revision = repo::refresh_revision(tx, id, false)
                    .await?
                    .ok_or_else(|| missing(id))?;
                Ok((
                    RefreshOrigin {
                        id,
                        project: target.project,
                        path: target.path,
                        source_type: target.source_type,
                        reference: target.reference,
                    },
                    revision,
                ))
            })
            .await
            .map_err(DomainError::from)
    }
}

async fn select(
    tx: &Transaction<'_>,
    selection: &Selection<'_>,
    include_deleted: bool,
) -> Result<Selected, Failure> {
    let id = selection.id.filter(|id| !id.is_empty());
    let name = selection.name.filter(|name| !name.is_empty());
    let Some(identifier) = id.or(name) else {
        return Err(DomainError::new(
            DomainErrorClass::Validation,
            "Either name or skill_id is required",
        )
        .into());
    };
    let row = 'lookup: {
        if let Some(id) = id.and_then(|id| Uuid::parse_str(id).ok())
            && let Some(row) = tx.query_opt(BY_ID, &[&id, &include_deleted]).await?
        {
            break 'lookup Some(row);
        }
        if let Some(name) = name {
            if let Some(project) = selection.project
                && let Some(row) = tx
                    .query_opt(BY_NAME, &[&name, &Some(project), &include_deleted])
                    .await?
                && (include_deleted
                    || !repo::bundled_template_path(
                        row.try_get(4).map_err(TransactionError::from)?,
                    ))
            {
                break 'lookup Some(row);
            }
            let global: Option<Uuid> = None;
            break 'lookup tx
                .query_opt(BY_NAME, &[&name, &global, &include_deleted])
                .await?;
        }
        None
    }
    .ok_or_else(|| {
        DomainError::new(
            DomainErrorClass::Missing,
            format!("Skill not found: {identifier}"),
        )
    })?;
    Ok(Selected {
        skill: SkillSummary {
            id: row.try_get(0).map_err(TransactionError::from)?,
            name: row.try_get(1).map_err(TransactionError::from)?,
        },
        deleted: row.try_get(2).map_err(TransactionError::from)?,
        project: row.try_get(3).map_err(TransactionError::from)?,
        path: row.try_get(4).map_err(TransactionError::from)?,
        source_type: row.try_get(5).map_err(TransactionError::from)?,
        reference: row.try_get(6).map_err(TransactionError::from)?,
    })
}

fn restore_error(error: TransactionError) -> Failure {
    if let TransactionError::Server(ref error) = error
        && let Some(db) = error.as_db_error()
        && db.constraint() == Some("idx_skills_name_project_source")
    {
        // The MCP surface preserves the legacy restore collision message.
        let mut message = db.message().to_owned();
        if let Some(detail) = db.detail() {
            message.push_str("\nDETAIL:  ");
            message.push_str(detail);
        }
        return DomainError::new(DomainErrorClass::Conflict, message).into();
    }
    error.into()
}
