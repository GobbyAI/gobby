use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::http::request::Parts;
use gobby_core::admission::{Admission, Caller};
use gobby_core::ai::embeddings::embed_one;
use gobby_core::config::QdrantConfig;
use gobby_core::embedding_generation::{EmbeddingServingSlot, ProjectionSourceKind};
use gobby_core::family::{ConfigEpoch, FamilyContext};
use gobby_core::loopback::dial_localhost_as_loopback;
use gobby_core::project::{find_project_root, read_project_id};
use gobby_core::qdrant::{self, SearchHit, SearchRequest};
use gobby_runtime::active_credentials::ActiveCredentials;
use serde_json::{Value, json};
use uuid::Uuid;

use super::Operation;
use crate::mcp::{registry, registry_hook::NativeToolsSlot};
use crate::serve::{SearchState, ToolEmbeddingFill};

mod models;

const NO_PROJECT: &str = "No .gobby/project.json found. Run 'gobby init' to initialize a project.";
const COLLECTION: &str = "tool_embeddings";
const QDRANT_URL: &str = "databases.qdrant.url";
const QDRANT_KEY: &str = "databases.qdrant.api_key";
const VECTOR_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_RESULTS: usize = 100;

pub(super) async fn read_for_caller(
    context: &FamilyContext,
    head: &Parts,
    operation: Operation,
    query: &str,
    body: &Value,
) -> Value {
    let Some(project) = caller_project(head, body).await else {
        return failure(operation, query, NO_PROJECT);
    };
    read(context, project, operation, query, body).await
}

pub(super) async fn embed_for_caller(context: &FamilyContext, head: &Parts, body: &Value) -> Value {
    let Some(project) = caller_project(head, body).await else {
        return json!({"success": false, "error": NO_PROJECT});
    };
    let Some(fill) = context.extension::<ToolEmbeddingFill>() else {
        return json!({"success": false, "error": "Semantic search not configured"});
    };
    match fill.fill(project).await {
        Ok(stats) => json!({"success": true, "stats": stats}),
        Err(error) => json!({"success": false, "error": error.to_string()}),
    }
}

/// The project that embed, search and recommend work in: the one of `cwd`, for an agent too.
/// Without a `cwd`, an agent works in the project of its credential.
async fn caller_project(head: &Parts, body: &Value) -> Option<Uuid> {
    let cwd = body
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|cwd| !cwd.is_empty());
    match head.extensions.get::<Admission>() {
        Some(Admission::Admitted(Caller::Agent(claims))) if cwd.is_none() => {
            Uuid::parse_str(&claims.project_id).ok()
        }
        Some(Admission::Admitted(
            Caller::Agent(_) | Caller::ApiKey { .. } | Caller::BreakGlass | Caller::Browser { .. },
        )) => project_from_cwd(cwd).await,
        _ => None,
    }
}

async fn project_from_cwd(cwd: Option<&str>) -> Option<Uuid> {
    let cwd = cwd.map(PathBuf::from);
    tokio::task::spawn_blocking(move || {
        let cwd = cwd.or_else(|| std::env::current_dir().ok())?;
        let project = find_project_root(&cwd)?;
        Uuid::parse_str(&read_project_id(&project).ok()?).ok()
    })
    .await
    .ok()
    .flatten()
}

async fn read(
    context: &FamilyContext,
    project: Uuid,
    operation: Operation,
    query: &str,
    body: &Value,
) -> Value {
    let epoch = context.config_epoch();
    if !legacy_ranking(&epoch) {
        return failure(operation, query, "Native tool reranking is unavailable");
    }
    let top_k = body
        .get("top_k")
        .and_then(Value::as_u64)
        .map_or(10, |count| count.min(MAX_RESULTS as u64) as usize);
    let min_similarity = body
        .get("min_similarity")
        .and_then(Value::as_f64)
        .unwrap_or(match operation {
            Operation::Search => 0.0,
            Operation::Recommend => 0.3,
        });
    match operation {
        Operation::Search => {
            if let Some(fill) = context.extension::<ToolEmbeddingFill>()
                && fill.for_search(project).await == SearchState::Generating
            {
                return json!({
                    "success": true,
                    "embeddings_generating": true,
                    "query": query,
                    "results": [],
                    "total_results": 0,
                    "message": "Embeddings are being generated. Please retry in a few seconds.",
                });
            }
            let server = body
                .get("server")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let rows = semantic(
                context,
                &epoch,
                project,
                query,
                top_k,
                min_similarity,
                server,
            )
            .await
            .into_iter()
            .map(|item| item.search_result())
            .collect::<Vec<_>>();
            json!({"success": true, "query": query, "total_results": rows.len(), "results": rows})
        }
        Operation::Recommend => {
            let mode = body
                .get("search_mode")
                .and_then(Value::as_str)
                .unwrap_or("llm");
            models::recommend(context, &epoch, project, query, mode, top_k, min_similarity).await
        }
    }
}

fn legacy_ranking(epoch: &ConfigEpoch) -> bool {
    match epoch.active_values.get("ai.decisions.tool_rerank.mode") {
        None | Some(Value::Null) => true,
        Some(Value::String(mode)) => mode == "off",
        Some(_) => false,
    }
}

pub(super) async fn fallback(
    context: &FamilyContext,
    project: Uuid,
    server: &str,
    tool: &str,
    description: Option<&str>,
) -> Value {
    let epoch = context.config_epoch();
    if !legacy_ranking(&epoch) {
        return json!([]);
    }
    let mut query = format!("Tool similar to: {tool}");
    if let Some(description) = description.filter(|text| !text.is_empty()) {
        query.push_str("\nDescription: ");
        query.push_str(description);
    }
    query.push_str("\nContext: Tool call failed");
    let rows = semantic(context, &epoch, project, &query, 6, 0.3, None)
        .await
        .into_iter()
        .filter(|item| item.server != server || item.tool != tool)
        .take(3)
        .collect::<Vec<_>>();
    let rates = success_rates(context, project, &rows).await;
    let mut scores: Vec<_> = rows
        .into_iter()
        .map(|item| {
            let rate = rates
                .get(&(item.server.clone(), item.tool.clone()))
                .copied();
            let score = 0.7 * item.similarity + 0.3 * rate.unwrap_or(0.5);
            (
                score,
                json!({
                    "server_name": item.server,
                    "tool_name": item.tool,
                    "description": item.description,
                    "similarity": round_score(item.similarity),
                    "success_rate": rate.map(round_score),
                    "score": round_score(score),
                }),
            )
        })
        .collect();
    scores.sort_by(|a, b| b.0.total_cmp(&a.0));
    Value::Array(scores.into_iter().map(|(_, row)| row).collect())
}

async fn success_rates(
    context: &FamilyContext,
    project: Uuid,
    rows: &[Match],
) -> BTreeMap<(String, String), f64> {
    let servers: Vec<_> = rows.iter().map(|item| item.server.as_str()).collect();
    let read = async {
        if servers.is_empty() {
            return None;
        }
        let pool = context.serve_pool()?;
        let client = pool.get().await.ok()?;
        client
            .query(
                "SELECT server_name, tool_name, success_count::double precision / call_count
             FROM tool_metrics WHERE project_id = $1 AND server_name = ANY($2) AND call_count > 0",
                &[&project, &servers],
            )
            .await
            .ok()
    };
    read.await
        .unwrap_or_default()
        .into_iter()
        .filter_map(|row| {
            Some((
                (row.try_get(0).ok()?, row.try_get(1).ok()?),
                row.try_get(2).ok()?,
            ))
        })
        .collect()
}

fn round_score(score: f64) -> f64 {
    (score * 10_000.0).round() / 10_000.0
}

fn failure(operation: Operation, query: &str, reason: &str) -> Value {
    let key = match operation {
        Operation::Search => "query",
        Operation::Recommend => "task",
    };
    json!({"success": false, "error": reason, (key): query})
}

pub(super) struct Match {
    pub id: String,
    pub server: String,
    pub tool: String,
    pub description: String,
    pub similarity: f64,
}

impl Match {
    fn search_result(self) -> Value {
        json!({
            "tool_id": self.id,
            "server_name": self.server,
            "tool_name": self.tool,
            "description": self.description,
            "similarity": round_score(self.similarity),
        })
    }
}

async fn qdrant_config(context: &FamilyContext, epoch: &ConfigEpoch) -> Option<QdrantConfig> {
    let url = epoch.active_values.get(QDRANT_URL)?.as_str()?.to_owned();
    let api_key = match epoch.active_values.get(QDRANT_KEY) {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if value.is_empty() => None,
        Some(Value::String(_)) => Some(
            context
                .extension::<ActiveCredentials>()?
                .resolve(epoch.revision, &[QDRANT_KEY])
                .await
                .ok()?
                .remove(QDRANT_KEY)
                .flatten()
                .filter(|key| !key.is_empty())?,
        ),
        Some(_) => return None,
    };
    Some(QdrantConfig {
        url: Some(url),
        api_key,
    })
}

async fn visible_servers(
    context: &FamilyContext,
    project: Uuid,
) -> Option<BTreeMap<String, String>> {
    let pool = context.serve_pool()?;
    let mut visible: BTreeMap<String, String> = registry::list_runtime(&pool, project, false)
        .await
        .ok()?
        .into_iter()
        .map(|server| (server.id.to_string(), server.name))
        .collect();
    if let Some(tools) = context
        .extension::<NativeToolsSlot>()
        .and_then(|slot| slot.get())
    {
        for (server, _) in tools.registry().servers() {
            visible.insert(server.to_owned(), server.to_owned());
        }
    }
    Some(visible)
}

pub(super) async fn semantic(
    context: &FamilyContext,
    epoch: &ConfigEpoch,
    project: Uuid,
    query: &str,
    top_k: usize,
    min_similarity: f64,
    server: Option<&str>,
) -> Vec<Match> {
    if top_k == 0 {
        return Vec::new();
    }
    let Some(visible) = visible_servers(context, project).await else {
        return Vec::new();
    };
    if visible.is_empty() {
        return Vec::new();
    }
    let Some(slot) = context.extension::<EmbeddingServingSlot>() else {
        return Vec::new();
    };
    let Some(serving) = slot
        .current()
        .filter(|serving| serving.binding.revision == epoch.revision)
    else {
        return Vec::new();
    };
    let Some(qdrant) = qdrant_config(context, epoch).await else {
        return Vec::new();
    };
    if context.config_epoch() != *epoch {
        return Vec::new();
    }
    let mut must =
        vec![json!({"key": "server_id", "match": {"any": visible.keys().collect::<Vec<_>>()}})];
    if let Some(server) = server {
        must.push(json!({"key": "server_name", "match": {"value": server}}));
    }
    let filter = json!({"must": must});
    let retained = Arc::clone(&serving);
    let text = format!(
        "{}{query}",
        serving
            .binding
            .config
            .query_prefix
            .as_deref()
            .unwrap_or_default()
    );
    let hits = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<SearchHit>> {
        let timeout = retained.lease.remaining()?.min(VECTOR_TIMEOUT);
        let client = dial_localhost_as_loopback(reqwest::blocking::Client::builder())
            .timeout(timeout)
            .build()?;
        let binding = &retained.binding;
        let vector = embed_one(&client, &binding.config, &text)?;
        anyhow::ensure!(
            vector.len() == binding.dim as usize,
            "unexpected embedding dimension"
        );
        let timeout = retained.lease.remaining()?.min(VECTOR_TIMEOUT);
        let collection = binding.collection(ProjectionSourceKind::Tool, COLLECTION)?;
        let request = SearchRequest {
            vector,
            limit: top_k * 4,
            filter: Some(filter),
        };
        let hits = qdrant::search_with_timeout(&qdrant, collection, request, timeout)?;
        retained.lease.assert_serving()?;
        Ok(hits)
    })
    .await
    .ok()
    .and_then(Result::ok);
    if context.config_epoch() != *epoch
        || slot
            .current()
            .is_none_or(|current| !Arc::ptr_eq(&current, &serving))
    {
        return Vec::new();
    }
    hits.into_iter()
        .flatten()
        .filter_map(|hit| visible_match(hit, &visible, server, min_similarity))
        .take(top_k)
        .collect()
}

fn visible_match(
    hit: SearchHit,
    visible: &BTreeMap<String, String>,
    server: Option<&str>,
    min_similarity: f64,
) -> Option<Match> {
    let server_id = hit.payload.get("server_id")?.as_str()?;
    let name = hit.payload.get("server_name")?.as_str()?;
    let score = f64::from(hit.score);
    if !score.is_finite()
        || score < min_similarity
        || visible
            .get(server_id)
            .is_none_or(|registered| registered != name)
        || server.is_some_and(|server| server != name)
    {
        return None;
    }
    Some(Match {
        id: hit.id,
        server: name.to_owned(),
        tool: hit.payload.get("tool_name")?.as_str()?.to_owned(),
        description: gobby_core::invisible_unicode::strip_invisible_unicode(
            hit.payload
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        )
        .0,
        similarity: score,
    })
}
