//! Typed dispatch for the MEM-2 tools. Dormant: no default route sends a call here.

use std::sync::Arc;

use gobby_core::{
    family::FamilyContext,
    mcp::{ToolCaller, ToolContext, ToolError},
    route_family::boxed,
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::{
    graph::{Maintenance, crossrefs, maintenance_tool_fixture, reads},
    store::MemoryStore,
};

const SERVER: &str = "gobby-memory";

pub struct Mem2Tools {
    family: FamilyContext,
    maintenance: Option<Arc<Maintenance>>,
}

/// `get_related_memories` arguments, with the descriptor's defaults.
#[derive(Deserialize)]
struct Related {
    memory_id: String,
    #[serde(default = "five")]
    limit: i64,
    #[serde(default)]
    min_similarity: f64,
}

/// `search_knowledge_graph` arguments, with the descriptor's defaults.
#[derive(Deserialize)]
struct Search {
    query: String,
    #[serde(default = "ten")]
    limit: i64,
}

/// Recluster and densify arguments.
#[derive(Deserialize)]
struct Project {
    #[serde(default)]
    project_id: Option<String>,
}

/// Crossref and graph rebuild arguments, with the descriptors' defaults.
#[derive(Deserialize)]
struct ProjectBatch {
    #[serde(default)]
    project_id: Option<String>,
    #[serde(default = "five_hundred")]
    limit: i64,
}

fn five() -> i64 {
    5
}

fn ten() -> i64 {
    10
}

fn five_hundred() -> i64 {
    500
}

impl Mem2Tools {
    pub fn new(family: FamilyContext) -> Self {
        Self {
            family,
            maintenance: None,
        }
    }

    pub(crate) fn with_maintenance(mut self, maintenance: Arc<Maintenance>) -> Self {
        self.maintenance = Some(maintenance);
        self
    }

    /// Run one MEM-2 tool for a gateway-verified caller. The scope is the call's dispatch
    /// project, never one taken from the caller's token.
    pub async fn invoke(
        &self,
        tool: &str,
        context: &ToolContext,
        arguments: Value,
    ) -> Result<Value, ToolError> {
        match context.caller.as_ref() {
            Some(
                ToolCaller::ApiKey { .. }
                | ToolCaller::Browser { .. }
                | ToolCaller::Session { .. }
                | ToolCaller::Agent { .. }
                | ToolCaller::DaemonOwned { .. },
            ) => {}
            None => {
                return Err(ToolError::Failed {
                    code: "CALLER_REQUIRED".into(),
                    message: "Memory tools require a verified caller".into(),
                });
            }
        }
        // Python's `get_current_project_id()`: an unusable dispatch project is no project
        // (memory_scope.py:18-25).
        let dispatch = context
            .project_id
            .as_deref()
            .and_then(|id| Uuid::parse_str(id).ok())
            .map(|id| id.to_string());
        let result = match tool {
            "get_related_memories" => {
                let Related {
                    memory_id,
                    limit,
                    min_similarity,
                } = parse(arguments)?;
                match self.store() {
                    Some(store) => Some(
                        boxed(|| {
                            crossrefs::related_in(
                                &store,
                                dispatch.as_deref(),
                                &memory_id,
                                limit,
                                min_similarity,
                            )
                        })
                        .await,
                    ),
                    None => None,
                }
            }
            "search_knowledge_graph" => {
                let Search { query, limit } = parse(arguments)?;
                match self.store() {
                    Some(store) => Some(
                        boxed(|| reads::search_in(&store, dispatch.as_deref(), &query, limit))
                            .await,
                    ),
                    None => None,
                }
            }
            "recluster_knowledge_graph_entities" | "densify_knowledge_graph_cooccurrence" => {
                let Project { project_id } = parse(arguments)?;
                // Explicit when non-null, otherwise the dispatch project
                // (tools/memory.py:536-538,580-583).
                let project = project_id.or(dispatch);
                self.maintenance(tool, json!({"project_id": project}))
                    .await
                    .map(flatten)
            }
            "rebuild_crossrefs" | "rebuild_knowledge_graph" => {
                // Only the explicit project (tools/memory.py:606-607,643-646).
                let ProjectBatch { project_id, limit } = parse(arguments)?;
                self.maintenance(tool, json!({"project_id": project_id, "limit": limit}))
                    .await
                    .map(flatten)
            }
            "reindex_embeddings" => self.maintenance(tool, json!({})).await,
            _ => {
                return Err(ToolError::UnknownTool {
                    server: SERVER.into(),
                    tool: tool.into(),
                });
            }
        };
        result.ok_or_else(|| ToolError::Failed {
            code: "memory_unavailable".into(),
            message: "Memory tools are unavailable".into(),
        })
    }

    fn store(&self) -> Option<MemoryStore> {
        Some(MemoryStore::new(
            self.family.serve_pool()?,
            self.family.clone(),
        ))
    }

    /// Only the declared arguments reach the shared maintenance entry point.
    async fn maintenance(&self, tool: &str, arguments: Value) -> Option<Value> {
        match &self.maintenance {
            Some(service) => boxed(|| service.invoke_tool(tool, &arguments)).await,
            None => boxed(|| maintenance_tool_fixture(&self.family, tool, &arguments)).await,
        }
    }
}

fn parse<T: DeserializeOwned>(arguments: Value) -> Result<T, ToolError> {
    let arguments = match arguments {
        Value::Null => Value::Object(Map::new()),
        arguments => arguments,
    };
    serde_json::from_value(arguments)
        .map_err(|error| ToolError::InvalidArguments(error.to_string()))
}

/// Python returns densify and graph rebuild results beside `success`
/// (tools/memory.py:584,643-646); the shared maintenance entry point nests them under
/// `result`.
fn flatten(response: Value) -> Value {
    match response {
        Value::Object(mut map)
            if map.get("success") == Some(&Value::Bool(true))
                && map.get("result").is_some_and(Value::is_object) =>
        {
            if let Some(Value::Object(result)) = map.remove("result") {
                map.extend(result);
            }
            Value::Object(map)
        }
        response => response,
    }
}
