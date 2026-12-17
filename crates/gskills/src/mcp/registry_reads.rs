use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::mcp::{ToolContext, ToolDefinition, ToolError};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::delivery::delivery_project;
use crate::registry::{Failure, Registry};
use crate::search::{SearchMode, SearchQuery, is_internal};

use super::{domain_error, require_caller};

/// Resolve explicit skill exclusions from the admitted session's current definition.
pub trait DiscoveryExclusions: Send + Sync {
    fn excluded_names(
        &self,
        project: Option<Uuid>,
        session: Uuid,
    ) -> Pin<Box<dyn Future<Output = Result<BTreeSet<String>, DomainError>> + Send + '_>>;
}

pub(super) fn tools(
    registry: &Arc<Registry>,
    exclusions: Option<Arc<dyn DiscoveryExclusions>>,
) -> [ToolDefinition; 2] {
    let list = Arc::clone(registry);
    let search = Arc::clone(registry);
    [
        ToolDefinition::from_input_schema(
            "list_skills",
            "List all skills with lightweight metadata. Supports filtering by category and enabled status. Internal methodology skills (frontmatter `internal: true`) are hidden by default; pass include_internal=true to surface them.",
            json!({
                "type": "object",
                "properties": {
                    "category": {"type": "string"},
                    "enabled": {"type": "boolean"},
                    "limit": {"type": "integer", "default": 50},
                    "session_id": {"type": "string"},
                    "include_internal": {"type": "boolean", "default": false},
                },
                "required": [],
            }),
            move |context, request| {
                let registry = Arc::clone(&list);
                let exclusions = exclusions.clone();
                async move { list_skills(&registry, exclusions.as_deref(), context, request).await }
            },
        )
        .read_only(true),
        ToolDefinition::from_input_schema(
            "search_skills",
            "Search for skills by query. Returns ranked results with relevance scores. Supports filtering by category and tags. Internal methodology skills (frontmatter `internal: true`) are hidden by default; pass include_internal=true to include them.",
            json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string"},
                    "category": {"type": "string"},
                    "tags_any": {"type": "array"},
                    "tags_all": {"type": "array"},
                    "top_k": {"type": "integer", "default": 10},
                    "session_id": {"type": "string"},
                    "include_internal": {"type": "boolean", "default": false},
                },
                "required": ["query"],
            }),
            move |context, request| {
                let registry = Arc::clone(&search);
                async move { search_skills(&registry, context, request).await }
            },
        ),
    ]
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListRequest {
    category: Option<String>,
    enabled: Option<bool>,
    limit: Option<i64>,
    #[serde(rename = "session_id")]
    _session_id: Option<String>,
    include_internal: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchRequest {
    query: String,
    category: Option<String>,
    tags_any: Option<Vec<String>>,
    tags_all: Option<Vec<String>>,
    top_k: Option<i64>,
    #[serde(rename = "session_id")]
    _session_id: Option<String>,
    include_internal: Option<bool>,
}

fn admitted_session(context: &ToolContext) -> Result<Option<Uuid>, ToolError> {
    // The legacy argument is accepted for schema parity. Only gateway context
    // identifies the session whose discovery state may be read.
    context
        .session_id
        .as_deref()
        .map(Uuid::parse_str)
        .transpose()
        .map_err(|_| {
            domain_error(DomainError::new(
                DomainErrorClass::Validation,
                "Invalid session ID",
            ))
        })
}

async fn list_skills(
    registry: &Registry,
    exclusions: Option<&dyn DiscoveryExclusions>,
    context: ToolContext,
    request: Value,
) -> Result<Value, ToolError> {
    let request = ListRequest::deserialize(request)
        .map_err(|error| ToolError::InvalidArguments(error.to_string()))?;
    require_caller(&context)?;
    let project = delivery_project(&context).map_err(domain_error)?;
    let session = admitted_session(&context)?;
    let excluded = match (exclusions, session) {
        (Some(binding), Some(session)) => binding
            .excluded_names(project, session)
            .await
            .map_err(domain_error)?,
        _ => BTreeSet::new(),
    };
    let skills = list_visible(registry, project, &request, &excluded)
        .await
        .map_err(domain_error)?;
    Ok(json!({"success": true, "result": {"count": skills.len(), "skills": skills}}))
}

const LIST_PAGE_SIZE: i64 = 100;

const LIST_PAGE: &str = "SELECT id, name, description, metadata, enabled, source FROM (
    SELECT DISTINCT ON (name) id, name, description, COALESCE(metadata::text, 'null') AS metadata,
           enabled, source
      FROM skills
     WHERE deleted_at IS NULL
       AND (project_id IS NULL OR project_id = $1::uuid)
       AND ($2::text IS NULL OR metadata ->> 'category' = $2
                            OR metadata #>> '{skillport,category}' = $2)
       AND ($3::boolean IS NULL OR enabled = $3)
       AND ($4::text IS NULL OR name > $4)
     ORDER BY name, (project_id IS NOT NULL) DESC
) AS visible ORDER BY name LIMIT $5";

const USAGE: &str = r#"SELECT skill_name, COUNT(*),
    regexp_replace(to_char(MAX(created_at) AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US'),
                   '[.]000000$', '') || '+00:00'
  FROM session_skills WHERE skill_name = ANY($1) GROUP BY skill_name"#;

struct ListedSkill {
    id: Uuid,
    name: String,
    description: String,
    skillport: Value,
    enabled: bool,
    source: String,
}

async fn list_visible(
    registry: &Registry,
    project: Option<Uuid>,
    request: &ListRequest,
    excluded: &BTreeSet<String>,
) -> Result<Vec<Value>, DomainError> {
    let category = request
        .category
        .as_deref()
        .filter(|category| !category.is_empty());
    let limit = request.limit.unwrap_or(50);
    let wanted = usize::try_from(limit).ok();
    let include_internal = request.include_internal.unwrap_or(false);
    let skills = registry
        .pool()
        .read_snapshot(async |tx| -> Result<_, Failure> {
            let mut skills = Vec::new();
            let mut after: Option<String> = None;
            while wanted.is_none_or(|limit| skills.len() < limit) {
                let rows = tx
                    .query(
                        LIST_PAGE,
                        &[
                            &project,
                            &category,
                            &request.enabled,
                            &after,
                            &LIST_PAGE_SIZE,
                        ],
                    )
                    .await?;
                let last = rows.len() < LIST_PAGE_SIZE as usize;
                for row in rows {
                    let name: String = row.get(1);
                    let metadata = serde_json::from_str::<Value>(&row.get::<_, String>(3))
                        .map_err(DomainError::internal)?;
                    after = Some(name.clone());
                    if excluded.contains(&name) || (!include_internal && is_internal(&metadata)) {
                        continue;
                    }
                    skills.push(ListedSkill {
                        id: row.get(0),
                        name,
                        description: row.get(2),
                        skillport: metadata["skillport"].clone(),
                        enabled: row.get(4),
                        source: row.get(5),
                    });
                    if wanted == Some(skills.len()) {
                        break;
                    }
                }
                if last {
                    break;
                }
            }
            if limit < 0 {
                let tail = usize::try_from(limit.unsigned_abs()).unwrap_or(usize::MAX);
                skills.truncate(skills.len().saturating_sub(tail));
            }
            if skills.is_empty() {
                return Ok(Vec::new());
            }
            // Usage is the legacy same-name aggregate, restricted to names already
            // selected for this reply. It carries no skill content or session IDs.
            let names: Vec<_> = skills.iter().map(|skill| skill.name.as_str()).collect();
            let usage: HashMap<String, (i64, Option<String>)> = tx
                .query(USAGE, &[&names])
                .await?
                .into_iter()
                .map(|row| (row.get(0), (row.get(1), row.get(2))))
                .collect();
            Ok(skills
                .into_iter()
                .map(|skill| {
                    let (loads, last_used) = usage.get(&skill.name).cloned().unwrap_or_default();
                    let (category, tags) = skillport_fields(&skill.skillport);
                    json!({"id": skill.id, "name": skill.name, "description": skill.description,
                "category": category, "tags": tags, "enabled": skill.enabled,
                "source": skill.source, "loads": loads, "last_used": last_used})
                })
                .collect())
        })
        .await?;
    Ok(skills)
}

async fn search_skills(
    registry: &Registry,
    context: ToolContext,
    request: Value,
) -> Result<Value, ToolError> {
    let request = SearchRequest::deserialize(request)
        .map_err(|error| ToolError::InvalidArguments(error.to_string()))?;
    require_caller(&context)?;
    if request.query.trim().is_empty() {
        return Ok(json!({"success": false, "error": "Query is required and cannot be empty"}));
    }
    let project = delivery_project(&context).map_err(domain_error)?;
    let active_names = match admitted_session(&context)? {
        Some(session) => active_skill_names(registry, session)
            .await
            .map_err(domain_error)?,
        None => None,
    };
    let allowed = name_refs(active_names.as_deref());
    let tags_any = name_refs(request.tags_any.as_deref()).filter(|tags| !tags.is_empty());
    let tags_all = name_refs(request.tags_all.as_deref()).filter(|tags| !tags.is_empty());
    let query = SearchQuery {
        query: &request.query,
        top_k: usize::try_from(request.top_k.unwrap_or(10)).unwrap_or_default(),
        // Dormant search uses the existing keyword backend and local fallback.
        mode: SearchMode::EmbeddingPreferred,
        include_internal: request.include_internal.unwrap_or(false),
        category: request
            .category
            .as_deref()
            .filter(|category| !category.is_empty()),
        tags_any: tags_any.as_deref(),
        tags_all: tags_all.as_deref(),
        allowed_names: allowed.as_deref(),
    };
    let hits = registry
        .search_discovery(project, query)
        .await
        .map_err(domain_error)?;
    let results: Vec<_> = hits
        .into_iter()
        .map(|result| {
            let (category, tags) = skillport_fields(&result.skillport);
            json!({"skill_id": result.hit.skill_id, "skill_name": result.hit.skill_name,
            "score": result.hit.score, "description": result.description, "category": category,
            "tags": tags})
        })
        .collect();
    Ok(json!({"success": true, "result": {"count": results.len(), "results": results}}))
}

async fn active_skill_names(
    registry: &Registry,
    session: Uuid,
) -> Result<Option<Vec<String>>, DomainError> {
    let raw = registry.pool().read_snapshot(async |tx| -> Result<_, Failure> {
        Ok(tx.query_opt("SELECT (variables -> '_active_skill_names')::text FROM session_variables WHERE session_id = $1", &[&session]).await?
            .and_then(|row| row.get::<_, Option<String>>(0)))
    }).await?;
    Ok(raw.and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok()))
}

fn name_refs(values: Option<&[String]>) -> Option<Vec<&str>> {
    values.map(|values| values.iter().map(String::as_str).collect())
}

fn skillport_fields(skillport: &Value) -> (&Value, Value) {
    (
        &skillport["category"],
        skillport.get("tags").cloned().unwrap_or_else(|| json!([])),
    )
}
