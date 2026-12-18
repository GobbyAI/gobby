//! Registry projections and mutations used by the HTTP adapter.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{
    DomainError, DomainErrorClass, Failure, Registry, RegistryEvent, Uuid, changes, missing, repo,
};
use crate::files::like_escape;
use crate::model::SkillUpdate;
use crate::parser::validate_runtime_metadata;

#[derive(Deserialize)]
pub(crate) struct CreateSkill {
    name: String,
    description: String,
    content: String,
    version: Option<String>,
    license: Option<String>,
    compatibility: Option<String>,
    allowed_tools: Option<Vec<String>>,
    metadata: Option<Map<String, Value>>,
    enabled: Option<bool>,
    always_apply: Option<bool>,
    injection_format: Option<String>,
    pub(crate) project_id: Option<Uuid>,
}

pub(crate) struct ListSkills<'a> {
    pub(crate) project: Option<Uuid>,
    pub(crate) enabled: Option<bool>,
    pub(crate) category: Option<&'a str>,
    pub(crate) include_deleted: bool,
    pub(crate) limit: i64,
    pub(crate) offset: i64,
}

const LIST: &str = "SELECT to_jsonb(s)::text FROM (
    SELECT DISTINCT ON (name, CASE WHEN $1::uuid IS NULL THEN id END) *
      FROM skills
     WHERE (project_id IS NULL OR project_id = $1)
       AND ($2::bool IS NULL OR enabled = $2)
       AND ($3::text IS NULL OR metadata->>'category' = $3 OR metadata #>> '{skillport,category}' = $3)
       AND ($4 OR deleted_at IS NULL)
     ORDER BY name, CASE WHEN $1::uuid IS NULL THEN id END, (project_id IS NOT NULL) DESC
) AS s ORDER BY s.name LIMIT $5::bigint OFFSET $6::bigint";

impl Registry {
    pub(crate) async fn http_get(&self, id: Uuid) -> Result<Option<Value>, DomainError> {
        self.pool
            .transaction(None, async |tx| -> Result<_, Failure> {
                let row = tx
                    .query_opt(
                        "SELECT to_jsonb(s)::text FROM skills s WHERE id = $1 AND deleted_at IS NULL",
                        &[&id],
                    )
                    .await?;
                row.map(|row| wire(row.get(0))).transpose()
            })
            .await
            .map_err(Into::into)
    }

    pub(crate) async fn http_files(
        &self,
        id: Uuid,
        path_prefix: Option<&str>,
    ) -> Result<Option<Value>, DomainError> {
        let pattern = path_prefix.map(|prefix| format!("{}%", like_escape(prefix)));
        self.pool
            .transaction(None, async |tx| -> Result<_, Failure> {
                let row = tx
                    .query_opt(
                        "SELECT json_build_object('files', COALESCE((
                            SELECT json_agg(json_build_object(
                                'path', sf.path, 'file_type', sf.file_type,
                                'size_bytes', sf.size_bytes, 'content_hash', sf.content_hash
                            ) ORDER BY sf.path)
                            FROM skill_files sf
                            WHERE sf.skill_id = s.id AND sf.deleted_at IS NULL
                              AND sf.file_type <> 'license' AND octet_length(sf.path) <= 1024
                              AND ($2::text IS NULL OR sf.path LIKE $2)
                        ), '[]'::json))::text
                        FROM skills s WHERE s.id = $1 AND s.deleted_at IS NULL",
                        &[&id, &pattern],
                    )
                    .await?;
                row.map(|row| wire(row.get(0))).transpose()
            })
            .await
            .map_err(Into::into)
    }

    pub(crate) async fn http_read_file(
        &self,
        id: Uuid,
        path: &str,
    ) -> Result<Option<Value>, DomainError> {
        self.pool
            .transaction(None, async |tx| -> Result<_, Failure> {
                let row = tx
                    .query_opt(
                        "SELECT json_build_object(
                            'path', path, 'file_type', file_type, 'size_bytes', size_bytes,
                            'content_hash', content_hash, 'content', content
                        )::text
                        FROM skill_files
                        WHERE skill_id = $1 AND path = $2 AND deleted_at IS NULL",
                        &[&id, &path],
                    )
                    .await?;
                row.map(|row| wire(row.get(0))).transpose()
            })
            .await
            .map_err(Into::into)
    }

    pub(crate) async fn http_list(&self, list: ListSkills<'_>) -> Result<Vec<Value>, DomainError> {
        let limit = (list.limit >= 0).then_some(list.limit);
        let offset = if limit.is_none() {
            list.offset.max(0)
        } else {
            list.offset
        };
        self.pool
            .transaction(None, async |tx| -> Result<_, Failure> {
                tx.query(
                    LIST,
                    &[
                        &list.project,
                        &list.enabled,
                        &list.category,
                        &list.include_deleted,
                        &limit,
                        &offset,
                    ],
                )
                .await?
                .into_iter()
                .map(|row| wire(row.get(0)))
                .collect()
            })
            .await
            .map_err(Into::into)
    }

    pub(crate) async fn http_stats(&self, project: Option<Uuid>) -> Result<Value, DomainError> {
        self.pool
            .transaction(None, async |tx| -> Result<_, Failure> {
                let counts = tx.query_one(
                    "SELECT count(DISTINCT CASE WHEN $1::uuid IS NULL THEN id::text ELSE name END),
                            count(DISTINCT CASE WHEN $1 IS NULL THEN id::text ELSE name END) FILTER (WHERE enabled),
                            count(DISTINCT CASE WHEN $1 IS NULL THEN id::text ELSE name END) FILTER (WHERE NOT enabled),
                            count(DISTINCT CASE WHEN $1 IS NULL THEN id::text ELSE name END) FILTER (WHERE source = 'installed')
                       FROM skills WHERE deleted_at IS NULL AND (project_id IS NULL OR project_id = $1)",
                    &[&project],
                ).await?;
                let rows = tx.query(LIST, &[&project, &None::<bool>, &None::<&str>, &false, &1000_i64, &0_i64]).await?;
                let mut by_category = BTreeMap::new();
                let mut by_source_type = BTreeMap::new();
                let mut bundled = 0;
                let mut from_hubs = 0;
                for row in rows {
                    let skill = wire(row.get(0))?;
                    let category = skill["metadata"]["category"].as_str()
                        .filter(|value| !value.is_empty())
                        .or_else(|| skill["metadata"]["skillport"]["category"].as_str().filter(|value| !value.is_empty()))
                        .unwrap_or("uncategorized");
                    let source = skill["source_type"].as_str().filter(|value| !value.is_empty()).unwrap_or("unknown");
                    *by_category.entry(category.to_owned()).or_insert(0) += 1;
                    *by_source_type.entry(source.to_owned()).or_insert(0) += 1;
                    bundled += i32::from(source == "filesystem");
                    from_hubs += i32::from(skill["hub_name"].as_str().is_some_and(|name| !name.is_empty()));
                }
                Ok(json!({
                    "total": counts.get::<_, i64>(0), "enabled": counts.get::<_, i64>(1),
                    "disabled": counts.get::<_, i64>(2), "installed_count": counts.get::<_, i64>(3),
                    "bundled": bundled, "from_hubs": from_hubs, "templates": 0,
                    "by_category": by_category, "by_source_type": by_source_type,
                }))
            })
            .await
            .map_err(Into::into)
    }

    pub(crate) async fn http_search(
        &self,
        text: &str,
        project: Option<Uuid>,
        limit: i64,
    ) -> Result<Vec<Value>, DomainError> {
        let pattern = format!("%{}%", like_escape(text));
        self.pool
            .transaction(None, async |tx| -> Result<_, Failure> {
                tx.query(
                    r"SELECT to_jsonb(s)::text FROM skills s
                       WHERE (name LIKE $1 ESCAPE '\' OR description LIKE $1 ESCAPE '\')
                         AND deleted_at IS NULL
                         AND ($2::uuid IS NULL OR project_id IS NULL OR project_id = $2)
                       ORDER BY name LIMIT $3::bigint",
                    &[&pattern, &project, &limit],
                )
                .await?
                .into_iter()
                .map(|row| wire(row.get(0)))
                .collect()
            })
            .await
            .map_err(Into::into)
    }

    pub(crate) async fn http_create(
        &self,
        request: CreateSkill,
        project: Option<Uuid>,
    ) -> Result<Value, DomainError> {
        if let Some(metadata) = &request.metadata {
            validate_runtime_metadata(metadata).map_err(|err| validation(err.to_string()))?;
        }
        let allowed_tools = request
            .allowed_tools
            .as_ref()
            .filter(|tools| !tools.is_empty())
            .map(serde_json::to_string)
            .transpose()
            .map_err(DomainError::internal)?;
        let metadata = request
            .metadata
            .as_ref()
            .filter(|metadata| !metadata.is_empty())
            .map(serde_json::to_string)
            .transpose()
            .map_err(DomainError::internal)?;
        let source = if project.is_some() {
            "project"
        } else {
            "installed"
        };
        let project_name = project.map_or_else(|| "global".into(), |project| project.to_string());
        let namespace = Uuid::new_v5(&Uuid::NAMESPACE_URL, b"gobby:skills");
        let canonical = Uuid::new_v5(
            &namespace,
            format!("{}:{project_name}:{source}", request.name).as_bytes(),
        );
        let (id, skill) = self.pool.transaction(None, async |tx| -> Result<_, Failure> {
            let occupied = tx.query_opt("SELECT id FROM skills WHERE id = $1", &[&canonical]).await?.is_some();
            let id = if occupied { Uuid::new_v4() } else { canonical };
            let row = tx.query_one(
                "INSERT INTO skills (id,name,description,content,version,license,compatibility,allowed_tools,metadata,
                                      source_type,enabled,always_apply,injection_format,project_id,source)
                VALUES ($1,$2,$3,$4,$5,$6,$7,$8::text::jsonb,$9::text::jsonb,'local',$10,$11,$12,$13,$14)
                RETURNING to_jsonb(skills)::text",
                &[&id, &request.name, &request.description, &request.content, &request.version, &request.license,
                  &request.compatibility, &allowed_tools, &metadata, &request.enabled.unwrap_or(true),
                  &request.always_apply.unwrap_or(false), &request.injection_format.as_deref().unwrap_or("summary"),
                  &project, &source],
            ).await?;
            Ok((id, wire(row.get(0))?))
        }).await.map_err(|err| {
            let error = DomainError::from(err);
            if error.class() == DomainErrorClass::Conflict {
                let scope = match project {
                    Some(project) => format!("in project {project}"),
                    None => "globally".to_owned(),
                };
                DomainError::new(DomainErrorClass::Conflict, format!("Skill '{}' (source={source}) already exists {scope}", request.name))
            } else { error }
        })?;
        (self.publish)(RegistryEvent::Created { skill_id: id });
        Ok(skill)
    }

    pub(crate) async fn http_update(
        &self,
        id: Uuid,
        request: SkillUpdate,
    ) -> Result<Value, DomainError> {
        let mut changes = changes(request)?;
        // The Python HTTP model passes None for omitted nullable fields.
        changes.version.get_or_insert(None);
        changes.license.get_or_insert(None);
        changes.compatibility.get_or_insert(None);
        changes.allowed_tools.get_or_insert(None);
        changes.metadata.get_or_insert(None);
        let skill = self.pool.transaction(None, async |tx| -> Result<_, Failure> {
            if !repo::update(tx, id, &changes).await? {
                return Err(missing(id));
            }
            let row = tx.query_opt(
                "SELECT to_jsonb(s)::text FROM skills s WHERE id = $1 AND deleted_at IS NULL", &[&id]
            ).await?.ok_or_else(|| missing(id))?;
            wire(row.get(0))
        }).await?;
        self.http_updated(id);
        Ok(skill)
    }

    pub(crate) async fn http_delete(&self, id: Uuid) -> Result<bool, DomainError> {
        let purged = self
            .pool
            .transaction(None, async |tx| -> Result<_, Failure> {
                let row = tx
                    .query_opt(
                        "SELECT deleted_at IS NOT NULL FROM skills WHERE id = $1 FOR UPDATE",
                        &[&id],
                    )
                    .await?
                    .ok_or_else(|| missing(id))?;
                let purged = row.get(0);
                if purged {
                    tx.execute("DELETE FROM skills WHERE id = $1", &[&id])
                        .await?;
                } else if !repo::soft_delete(tx, id).await? {
                    return Err(missing(id));
                }
                Ok(purged)
            })
            .await?;
        (self.publish)(RegistryEvent::Deleted { skill_id: id });
        Ok(purged)
    }

    pub(crate) async fn http_restore(&self, id: Uuid) -> Result<Value, DomainError> {
        let skill = self
            .pool
            .transaction(None, async |tx| -> Result<_, Failure> {
                if !repo::restore(tx, id).await? {
                    return Err(missing(id));
                }
                let row = tx
                    .query_one(
                        "SELECT to_jsonb(s)::text FROM skills s WHERE id = $1",
                        &[&id],
                    )
                    .await?;
                wire(row.get(0))
            })
            .await?;
        self.http_updated(id);
        Ok(skill)
    }

    pub(crate) async fn http_move(
        &self,
        id: Uuid,
        project: Option<Uuid>,
    ) -> Result<Value, DomainError> {
        let skill = self.pool.transaction(None, async |tx| -> Result<_, Failure> {
            let owner = tx.query_opt("SELECT name, source_path FROM skills WHERE id = $1 AND deleted_at IS NULL FOR UPDATE", &[&id])
                .await?.ok_or_else(|| missing(id))?;
            let name: String = owner.get(0);
            let path: Option<String> = owner.get(1);
            if project.is_some() && repo::bundled_template_path(path.as_deref()) {
                return Err(validation(format!("Skill '{name}': bundled template skills cannot be project-scoped")).into());
            }
            let source = if project.is_some() { "project" } else { "installed" };
            let row = tx.query_one(
                "UPDATE skills SET project_id = $2, source = $3, updated_at = now() WHERE id = $1 RETURNING to_jsonb(skills)::text",
                &[&id, &project, &source],
            ).await.map_err(|err| {
                let domain = DomainError::from(Failure::from(err));
                if domain.class() == DomainErrorClass::Conflict {
                    let scope = match project {
                        Some(project) => format!("in project {project}"),
                        None => "globally".to_owned(),
                    };
                    DomainError::new(DomainErrorClass::Conflict, format!("Skill '{name}' already exists {scope}"))
                } else { domain }
            })?;
            wire(row.get(0))
        }).await?;
        self.http_updated(id);
        Ok(skill)
    }

    pub(crate) fn http_updated(&self, id: Uuid) {
        (self.publish)(RegistryEvent::Updated { skill_id: id });
    }

    /// Announce one committed bundled synchronization.
    pub(crate) fn bulk_changed(&self) {
        (self.publish)(RegistryEvent::BulkChanged);
    }
}

fn wire(text: String) -> Result<Value, Failure> {
    serde_json::from_str(&text).map_err(|err| DomainError::internal(err).into())
}

fn validation(message: String) -> DomainError {
    DomainError::new(DomainErrorClass::Validation, message)
}
