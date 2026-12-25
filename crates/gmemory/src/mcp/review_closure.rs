//! Post-close memory review: Python's `review_task_memories` (memory_review.py:130-288).
//!
//! Only a session or agent bearer reviews, as its own session: an explicit `session_id` that
//! names another session finds no task. The task resolves through the shared task resolver
//! inside the caller's project. A task of another project is found only when a local
//! descendant of the caller owns it (`gobby_tasks::lifecycle`), else it is not found, as
//! Python's `CrossProjectTaskForbidden` answers (memory_review.py:191-200). Candidates come from
//! the task's own project. Python's operator-coordinator admission is not ported.
//! Candidates are the memories the reviewer and the closing session fetched for the task,
//! then search hits. Recording the review acknowledges the closure for every session queued
//! on it. A fault is logged by its class alone and never answered with store text.

use chrono::{DateTime, Utc};
use gobby_core::machine::read_local_machine_id;
use gobby_core::mcp::{ToolCaller, ToolContext};
use gobby_sessions::{lineage::is_ancestor, model::isoformat, variables::record_memory_review};
use gobby_tasks::lifecycle::{Caller, admit_reference, named_task};
use gobby_tasks::refs::resolve_mcp_task_reference;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{review_tools::error, surface::class, write_tools::resolve_session};
use crate::{
    graph::prompts::python_repr,
    search::{Search, search_with_metadata},
    store::{MemoryStore, StoreError},
    write::policy::py_strip,
};

pub(crate) const REVIEW_TASK_MEMORIES: &str = "review_task_memories";
/// memory_review.py:34.
const CANDIDATE_LIMIT: usize = 5;
const ACCESSED_MEMORY_IDS: &str = "accessed_memory_ids";
const PENDING_REVIEWS: &str = "_memory_pending_task_reviews";
const REVIEW_RECORDS: &str = "_memory_task_review_records";
const NO_SESSION: &str = "review_task_memories requires the calling session identity.";

pub(crate) async fn review_task_memories(
    store: &MemoryStore,
    context: &ToolContext,
    arguments: &Value,
) -> Value {
    // Python's tool signature types all three as required strings.
    let (Some(task), Some(summary), Some(session)) = (
        arguments["task_id"].as_str(),
        arguments["changes_summary"].as_str(),
        arguments["session_id"].as_str(),
    ) else {
        return error("Invalid arguments");
    };
    match review(store, context, task, summary, session).await {
        Ok(reply) => reply,
        Err(class) => {
            log::warn!("review_task_memories failed: {class}");
            error("Internal server error")
        }
    }
}

fn refuse(code: &str, message: &str) -> Value {
    json!({"success": false, "error": code, "message": message})
}

fn repr(text: &str) -> String {
    python_repr(&Value::String(text.to_owned()))
}

/// The task under review; `closure_id` is `None` while it is open.
struct Task {
    id: String,
    project: String,
    title: String,
    task_ref: String,
    closure_id: Option<String>,
    closer: Option<Uuid>,
}

/// `Err` names a fault's class for the log.
async fn review(
    store: &MemoryStore,
    context: &ToolContext,
    reference: &str,
    summary: &str,
    session: &str,
) -> Result<Value, &'static str> {
    let summary = py_strip(summary);
    if summary.is_empty() {
        return Ok(refuse(
            "blank_changes_summary",
            "changes_summary must describe the completed work before reviewing memories.",
        ));
    }
    if py_strip(session).is_empty() {
        return Ok(refuse("missing_session_identity", NO_SESSION));
    }
    let caller = match &context.caller {
        Some(
            ToolCaller::Session {
                session_id,
                project_id,
                ..
            }
            | ToolCaller::Agent {
                session_id,
                project_id,
                ..
            },
        ) => Uuid::parse_str(session_id)
            .ok()
            .zip(Uuid::parse_str(project_id).ok()),
        _ => None,
    };
    let Some((caller, caller_project)) = caller else {
        return Ok(refuse("missing_session_identity", NO_SESSION));
    };
    let resolved = resolve_session(store, session, caller_project)
        .await
        .map_err(|fault| class(&fault))?;
    let Some(resolved) = resolved else {
        return Ok(refuse(
            "missing_session_identity",
            &format!("Could not resolve calling session {}.", repr(session)),
        ));
    };
    if resolved != caller {
        return Ok(refuse(
            "task_not_found",
            &format!("Could not resolve task {}.", repr(reference)),
        ));
    }
    let Some(project) = session_project(store, caller)
        .await
        .map_err(|fault| class(&fault))?
    else {
        return Ok(refuse(
            "missing_project_identity",
            "The calling session has no project identity.",
        ));
    };
    // This machine: the gateway's, else the local id; without one nothing foreign is admitted.
    let machine = match context.machine_id.as_deref().filter(|id| !id.is_empty()) {
        Some(machine) => Some(machine.to_owned()),
        None => read_local_machine_id().ok(),
    }
    .and_then(|machine| Uuid::parse_str(&machine).ok());
    let admission = machine.map(|machine| Caller {
        session: caller,
        project: caller_project,
        machine,
    });
    let Some(task) = task_in(store, reference, &project, admission)
        .await
        .map_err(|fault| class(&fault))?
    else {
        return Ok(refuse(
            "task_not_found",
            &format!(
                "Could not resolve task {} in the calling session's project.",
                repr(reference)
            ),
        ));
    };
    let Some(closure_id) = task.closure_id.clone() else {
        return Ok(refuse(
            "task_not_closed",
            &format!("Task {} is not closed.", task.task_ref),
        ));
    };
    if !closed_by_lineage(store, caller, task.closer).await? {
        return Ok(refuse(
            "foreign_session_closure",
            &format!(
                "Task {} was not closed by the calling session or one of its spawned \
                 descendants.",
                task.task_ref
            ),
        ));
    }

    // What the agent fetched while working leads; the closing worker's fetches count when a
    // parent reviews its descendant's closure.
    let mut sessions = vec![caller];
    sessions.extend(task.closer.filter(|closer| *closer != caller));
    let mut candidates = Vec::new();
    for id in accessed_ids(store, &sessions, &task.id)
        .await
        .map_err(|fault| class(&fault))?
    {
        if let Some(memory) = store
            .get(&id, Some(&task.project))
            .await
            .map_err(|fault| class(&fault))?
        {
            candidates.push(candidate(&memory, Value::Null, "accessed"));
        }
    }

    let query = format!("{}\n\n{summary}", task.title);
    let hits = match search_with_metadata(
        store,
        &Search {
            query: &query,
            embed_text: None,
            project_id: Some(&task.project),
            include_global: true,
            memory_type: None,
            limit: CANDIDATE_LIMIT,
            min_score: 0.0,
            tags_all: &[],
            tags_any: &[],
            tags_none: &[],
        },
    )
    .await
    {
        Ok(hits) => hits,
        Err(fault) => {
            log::warn!(
                "review_task_memories search failed for task {}: {}",
                task.task_ref,
                class(&fault)
            );
            return Ok(refuse(
                "memory_search_failed",
                &format!(
                    "Memory search failed for task {}: Internal server error",
                    task.task_ref
                ),
            ));
        }
    };
    let listed: Vec<Value> = candidates.iter().map(|row| row["id"].clone()).collect();
    candidates.extend(
        hits.iter()
            .filter(|hit| !listed.contains(&hit["id"]))
            .map(|hit| candidate(hit, hit["similarity"].clone(), "search")),
    );

    let record = json!({
        "closure_id": closure_id,
        "task_id": task.id,
        "task_ref": task.task_ref,
        "candidate_ids": candidates.iter().map(|row| row["id"].clone()).collect::<Vec<_>>(),
        "reviewed_at": isoformat(&Utc::now()),
        "reviewed_by_session_id": caller.to_string(),
    });
    let variables = record_memory_review(store.pool(), caller, record)
        .await
        .map_err(|_| "Session")?;
    let pending = pending_reviews(&variables);
    Ok(json!({
        "success": true,
        "task_id": task.id,
        "task_ref": task.task_ref,
        "source_task_id": task.id,
        "candidate_count": candidates.len(),
        "candidates": candidates,
        "pending_reviews_complete": pending.is_empty(),
        "pending_reviews": pending,
    }))
}

/// memory_review.py:67-76: `_serialize`.
fn candidate(memory: &Value, similarity: Value, source: &str) -> Value {
    json!({
        "id": memory["id"],
        "content": memory["content"],
        "rationale": memory["rationale"],
        "type": memory["memory_type"],
        "tags": memory["tags"],
        "similarity": similarity,
        "source": source,
    })
}

/// The session row's non-empty project.
async fn session_project(store: &MemoryStore, session: Uuid) -> Result<Option<String>, StoreError> {
    let connection = store.pool().get().await?;
    let row = connection
        .query_opt(
            "SELECT project_id::text FROM sessions WHERE id = $1",
            &[&session],
        )
        .await?;
    let project: Option<String> = row.map(|row| row.try_get(0)).transpose()?.flatten();
    Ok(project.filter(|project| !project.is_empty()))
}

/// The task `reference` names in `project`, or another project's task `admission` is
/// admitted to; `None` when it names neither.
async fn task_in(
    store: &MemoryStore,
    reference: &str,
    project: &str,
    admission: Option<Caller>,
) -> Result<Option<Task>, StoreError> {
    const TASK: &str = "SELECT id::text, project_id::text, title, seq_num, closed_at,
                closed_in_session_id
         FROM tasks WHERE id = $1 AND ($2::text IS NULL OR project_id = $2::text::uuid)";
    let connection = store.pool().get().await?;
    let id = match resolve_mcp_task_reference(&connection, reference, Some(project)).await? {
        Ok(id) => Uuid::parse_str(&id).ok(),
        Err(_) => None,
    };
    // A bare UUID resolves in any project: the caller's project is checked here, as native
    // close checks it after the same resolver.
    let mut row = match id {
        Some(id) => connection.query_opt(TASK, &[&id, &Some(project)]).await?,
        None => None,
    };
    // `<project-uuid>#N`, which the shared resolver refuses, in the caller's own project: it
    // needs no admission (lifecycle_access.py:109-126).
    if row.is_none()
        && let Some(id) = named_task(&connection, reference).await?
    {
        row = connection.query_opt(TASK, &[&id, &Some(project)]).await?;
    }
    // Another project's task, when the caller is admitted to it (memory_review.py:191-200).
    if row.is_none()
        && let Some(caller) = admission
        && let Some(id) = admit_reference(&connection, reference, &caller).await?
    {
        row = connection.query_opt(TASK, &[&id, &None::<&str>]).await?;
    }
    let Some(row) = row else {
        return Ok(None);
    };
    let id: String = row.try_get(0)?;
    let sequence: Option<i32> = row.try_get(3)?;
    let closed_at: Option<DateTime<Utc>> = row.try_get(4)?;
    Ok(Some(Task {
        task_ref: task_ref(&id, sequence),
        closure_id: closed_at.map(|closed_at| format!("{id}:{}", isoformat(&closed_at))),
        project: row.try_get(1)?,
        title: row.try_get(2)?,
        closer: row.try_get(5)?,
        id,
    }))
}

/// memory_review.py:41-42: `#N`, or the id when the task has no number.
fn task_ref(id: &str, sequence: Option<i32>) -> String {
    sequence
        .filter(|sequence| *sequence != 0)
        .map_or_else(|| id.to_owned(), |sequence| format!("#{sequence}"))
}

/// Whether the caller or one of its spawned descendants closed the task.
async fn closed_by_lineage(
    store: &MemoryStore,
    caller: Uuid,
    closer: Option<Uuid>,
) -> Result<bool, &'static str> {
    match closer {
        None => Ok(false),
        Some(closer) if closer == caller => Ok(true),
        Some(closer) => store
            .pool()
            .transaction(None, async |tx| is_ancestor(tx, caller, closer).await)
            .await
            .map_err(|_| "Transaction"),
    }
}

/// memory_review.py:79-97: ids fetched under the task or no task, in first-access order
/// across `sessions`. Every value is bound.
async fn accessed_ids(
    store: &MemoryStore,
    sessions: &[Uuid],
    task: &str,
) -> Result<Vec<String>, StoreError> {
    let connection = store.pool().get().await?;
    let mut ids: Vec<String> = Vec::new();
    for session in sessions {
        let row = connection
            .query_opt(
                "SELECT (variables -> $2::text)::text FROM session_variables
                 WHERE session_id = $1 AND jsonb_typeof(variables) = 'object'",
                &[session, &ACCESSED_MEMORY_IDS],
            )
            .await?;
        let text: Option<String> = row.map(|row| row.try_get(0)).transpose()?.flatten();
        let Some(Value::Array(records)) = text.as_deref().map(serde_json::from_str).transpose()?
        else {
            continue;
        };
        for record in records.iter().filter_map(Value::as_object) {
            let task_id = record.get("task_id").unwrap_or(&Value::Null);
            if !task_id.is_null() && task_id.as_str() != Some(task) {
                continue;
            }
            // A stored id that is no UUID names no memory.
            if let Some(id) = record.get("memory_id").and_then(Value::as_str)
                && Uuid::parse_str(id).is_ok()
                && !ids.iter().any(|known| known == id)
            {
                ids.push(id.to_owned());
            }
        }
    }
    Ok(ids)
}

/// memory_review_conditions.py:78-113: unique unreviewed task references in queue order.
fn pending_reviews(variables: &Value) -> Vec<Value> {
    let Some(Value::Array(pending)) = variables.get(PENDING_REVIEWS) else {
        return Vec::new();
    };
    let reviewed: Vec<&str> = match variables.get(REVIEW_RECORDS) {
        Some(Value::Array(records)) => records
            .iter()
            .filter_map(|record| record.get("closure_id")?.as_str())
            .collect(),
        _ => Vec::new(),
    };
    let mut remaining = Vec::new();
    let mut seen: Vec<(&str, &str)> = Vec::new();
    for item in pending.iter().filter_map(Value::as_object) {
        if item
            .get("closure_id")
            .and_then(Value::as_str)
            .is_some_and(|closure| reviewed.contains(&closure))
        {
            continue;
        }
        let field = |key: &str| {
            item.get(key)
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
        };
        let (Some(task_id), Some(task_ref)) = (field("task_id"), field("task_ref")) else {
            continue;
        };
        if seen.contains(&(task_id, task_ref)) {
            continue;
        }
        seen.push((task_id, task_ref));
        let mut entry = Map::new();
        entry.insert("task_id".into(), task_id.into());
        entry.insert("task_ref".into(), task_ref.into());
        remaining.push(Value::Object(entry));
    }
    remaining
}
