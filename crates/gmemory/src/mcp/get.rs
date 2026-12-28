//! `get_memory`: one memory by id or unique prefix, counted as an access and recorded on the
//! fetching session (src/gobby/mcp_proxy/tools/memory.py:356-425).
//!
//! The caller's verified scope sets which memories it reaches and, for a session or an agent,
//! the only session a fetch is recorded on.

use gobby_core::{
    mcp::ToolContext,
    session_variables::{SessionVariableError, mutate_in},
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{
    id_resolution::{IdResolution, ambiguity_message, resolve},
    scope::ToolScope,
    surface::class,
    write_requests::parse,
    write_tools::{resolve_session, source_task},
};
use crate::store::{MemoryStore, Result};

pub(crate) const GET_MEMORY: &str = "get_memory";

const ACCESSED_MEMORY_IDS: &str = "accessed_memory_ids";
const ACCESSED_MEMORY_IDS_MAX: usize = 1000;

#[derive(Deserialize)]
struct Request {
    memory_id: String,
    session_id: String,
}

pub(crate) async fn get_memory(
    store: &MemoryStore,
    context: &ToolContext,
    arguments: Value,
) -> Value {
    let scope = match ToolScope::of(context) {
        Ok(scope) => scope,
        Err(refusal) => return refusal,
    };
    let request: Request = match parse(arguments) {
        Ok(request) => request,
        Err(message) => return refused(message),
    };
    fetch(store, &scope, &request)
        .await
        .unwrap_or_else(|error| {
            tracing::error!(error_class = class(&error), "get_memory failed");
            refused("Internal server error".to_owned())
        })
}

async fn fetch(store: &MemoryStore, scope: &ToolScope, request: &Request) -> Result<Value> {
    let reference = request.memory_id.as_str();
    let project = scope.current_project.map(|id| id.to_string());
    let id = match resolve(store, reference, project.as_deref()).await? {
        IdResolution::Found(id) => id,
        IdResolution::Missing => return Ok(not_found(reference)),
        IdResolution::Ambiguous(ids) => return Ok(refused(ambiguity_message(reference, &ids))),
    };
    let Some(memory) = store.get(&id.to_string(), project.as_deref()).await? else {
        return Ok(not_found(reference));
    };
    store.count_access(id).await?;
    record_access(store, scope, &request.session_id, id).await?;
    Ok(json!({"success": true, "memory": projected(memory)}))
}

/// Records the fetch on the session `reference` names. One that names no session, or not the
/// verified caller's own, records nothing, and the reply does not say so.
async fn record_access(
    store: &MemoryStore,
    scope: &ToolScope,
    reference: &str,
    memory: Uuid,
) -> Result<()> {
    let Some(session) = resolve_session(store, reference, scope.project()).await? else {
        return Ok(());
    };
    if scope.confined && scope.session_id != Some(session) {
        return Ok(());
    }
    // The session's newest open claim, in whichever project it is.
    let task = source_task(store, None, Some(session), scope.project()).await?;
    let record = json!({"memory_id": memory, "task_id": task});
    store
        .pool()
        .transaction(None, async |tx| {
            mutate_in(tx, session, &[ACCESSED_MEMORY_IDS], false, |variables| {
                append(variables, record);
                ((), true)
            })
            .await
        })
        .await
        .map_err(|error: SessionVariableError| error.into())
}

/// Puts `record` last in place of its equals, keeping the newest records. A stored value that
/// is no list is replaced.
fn append(variables: &mut Map<String, Value>, record: Value) {
    let mut records = match variables.remove(ACCESSED_MEMORY_IDS) {
        Some(Value::Array(records)) => records,
        _ => Vec::new(),
    };
    records.retain(|stored| {
        stored["memory_id"] != record["memory_id"] || stored["task_id"] != record["task_id"]
    });
    records.push(record);
    records.drain(..records.len().saturating_sub(ACCESSED_MEMORY_IDS_MAX));
    variables.insert(ACCESSED_MEMORY_IDS.to_owned(), Value::Array(records));
}

/// The reply's fields, as read before this fetch was counted.
fn projected(mut memory: Value) -> Value {
    let mut fields = Map::new();
    for field in [
        "id",
        "content",
        "rationale",
        "created_at",
        "updated_at",
        "project_id",
        "is_global",
        "source_type",
        "source_task_id",
        "created_by_agent",
        "access_count",
        "surfaced_count",
        "tags",
    ] {
        fields.insert(field.to_owned(), memory[field].take());
    }
    fields.insert("type".to_owned(), memory["memory_type"].take());
    Value::Object(fields)
}

fn not_found(reference: &str) -> Value {
    refused(format!("Memory {reference} not found"))
}

fn refused(error: String) -> Value {
    json!({"success": false, "error": error})
}
