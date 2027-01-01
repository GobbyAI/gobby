//! Plain memory reads, before gateway binding.

use gobby_core::route_family::boxed;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use super::read_requests::{ListRequest, ReadTool, SearchRequest};
use crate::{
    search::{Search, search_with_metadata},
    store::{ListFilter, MemoryStore, StoreError, Visibility},
};

pub(crate) async fn invoke(
    store: &MemoryStore,
    tool: ReadTool,
    project_id: Option<&str>,
    arguments: Value,
) -> Option<Value> {
    // Python's `get_current_project_id()` reads an empty context id as no project. List and
    // search then fall back to `PERSONAL_PROJECT_ID`; stats keeps no project.
    let project_id = project_id.filter(|id| !id.is_empty());
    let current = project_id.unwrap_or(gobby_core::project::PERSONAL_PROJECT_ID);
    let result = match tool {
        ReadTool::List => boxed(|| list(store, current, arguments)).await,
        ReadTool::Search => boxed(|| search(store, current, arguments)).await,
        ReadTool::Stats => store
            .stats_for_mcp(project_id)
            .await
            .map(|stats| json!({"success":true,"stats":stats}))
            .map_err(ReadError::Store),
    };
    Some(match result {
        Ok(body) => body,
        Err(ReadError::Invalid(message)) => json!({"success":false,"error":message}),
        Err(ReadError::Store(error)) => {
            tracing::warn!(
                error_class = super::surface::class(&error),
                "Memory MCP read failed"
            );
            json!({"success":false,"error":"Internal server error"})
        }
    })
}

enum ReadError {
    Invalid(String),
    Store(StoreError),
}

impl From<StoreError> for ReadError {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

type Reply = Result<Value, ReadError>;

fn request<T: DeserializeOwned>(arguments: Value) -> Result<T, ReadError> {
    serde_json::from_value(arguments).map_err(|_| ReadError::Invalid("Invalid arguments".into()))
}

async fn list(store: &MemoryStore, project: &str, arguments: Value) -> Reply {
    let request: ListRequest = request(arguments)?;
    let memory_type = request.filters.memory_type().map_err(ReadError::Invalid)?;
    let mut listed = store
        .list_with_tags(
            ListFilter {
                project_id: Some(project),
                memory_type,
                limit: request.limit,
                offset: 0,
                visibility: Visibility::Active,
            },
            request.filters.all(),
            request.filters.any(),
            request.filters.none(),
        )
        .await?;
    let rows: Vec<Value> =
        serde_json::from_value(listed["memories"].take()).map_err(StoreError::from)?;
    let memories: Vec<Value> = rows
        .into_iter()
        .map(|row| project_row(row, false))
        .collect();
    Ok(json!({"success":true,"memories":memories,"count":memories.len()}))
}

async fn search(store: &MemoryStore, project: &str, arguments: Value) -> Reply {
    let request: SearchRequest = request(arguments)?;
    let memory_type = request.filters.memory_type().map_err(ReadError::Invalid)?;
    let floor = request.min_score.max(0.0);
    let limit = usize::try_from(request.limit.max(0)).unwrap_or(usize::MAX);
    let candidates = search_with_metadata(
        store,
        &Search {
            query: request.query.as_deref().unwrap_or_default(),
            embed_text: None,
            project_id: Some(project),
            include_global: true,
            memory_type,
            limit,
            min_score: floor,
            tags_all: request.filters.all(),
            tags_any: request.filters.any(),
            tags_none: request.filters.none(),
        },
    )
    .await?;
    Ok(search_body(candidates, project, limit, floor))
}

fn search_body(candidates: Vec<Value>, project: &str, limit: usize, floor: f64) -> Value {
    let count = candidates.len();
    let mut low = f64::INFINITY;
    let mut high = f64::NEG_INFINITY;
    let mut memories = Vec::with_capacity(count.min(limit));
    for row in candidates {
        if let Some(score) = row["undecayed_similarity"].as_f64() {
            low = low.min(score);
            high = high.max(score);
            if floor > 0.0 && score < floor {
                continue;
            }
        }
        if memories.len() < limit {
            memories.push(project_row(row, true));
        }
    }
    let score_range = if low.is_finite() {
        json!([round_score(low), round_score(high)])
    } else {
        Value::Null
    };
    json!({"success":true,"memories":memories,"project_id":project,"diagnostics":{
        "candidates_considered":count,"returned":memories.len(),"threshold":floor,
        "threshold_axis":"undecayed_similarity","score_range":score_range
    }})
}

fn round_score(score: f64) -> f64 {
    // Decimal formatting rounds at four places without shifting binary tie boundaries.
    format!("{score:.4}").parse().unwrap_or(score)
}

fn project_row(mut row: Value, search: bool) -> Value {
    let mut projected = Map::new();
    for field in [
        "id",
        "content",
        "rationale",
        "type",
        "created_at",
        "updated_at",
        "tags",
        "project_id",
        "is_global",
        "source_task_id",
    ] {
        let key = if field == "type" {
            "memory_type"
        } else {
            field
        };
        projected.insert(field.into(), row[key].take());
    }
    if search {
        for field in [
            "created_by_agent",
            "similarity",
            "undecayed_similarity",
            "search_via",
            "ranking_score",
            "raw_semantic_score",
            "temporal_decay_factor",
            "graph_confidence",
            "ranking_mode",
            "collapsed_duplicates",
        ] {
            projected.insert(field.into(), row[field].take());
        }
    }
    Value::Object(projected)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostics_measure_candidates_before_tool_floor_and_limit() {
        let candidates = vec![
            json!({"id":"graph", "undecayed_similarity":0.721234, "graph_confidence":0.8}),
            json!({"id":"semantic", "undecayed_similarity":0.956789,
                   "collapsed_duplicates":["alternate"]}),
            json!({"id":"keyword", "ranking_score":1.0}),
        ];
        let response = search_body(candidates, "synthetic-project", 1, 0.8);
        assert_eq!(
            response["diagnostics"],
            json!({
                "candidates_considered":3,"returned":1,"threshold":0.8,
                "threshold_axis":"undecayed_similarity","score_range":[0.7212,0.9568]
            })
        );
        assert_eq!(response["memories"][0]["id"], "semantic");
        assert_eq!(
            response["memories"][0]["collapsed_duplicates"],
            json!(["alternate"])
        );
    }
}
