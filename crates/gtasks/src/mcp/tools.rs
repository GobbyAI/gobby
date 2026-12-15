//! The `gobby-tasks` reads besides `list_tasks` (`tasks/_crud.py:435-471`,
//! `tasks/_session.py:180-239`, `tasks/_search.py:29-107`, `task_dependencies.py:156-201`,
//! `task_readiness.py:429-749`, `task_commits.py:407-463`).

use std::sync::Arc;

use gobby_core::daemon_git::DaemonGit;
use gobby_core::machine::read_local_machine_id;
use gobby_core::mcp::{ToolContext, ToolDefinition, ToolError};
use gobby_core::postgres_pool::Pool;
use gobby_core::search::keyword::SearchError;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::descriptors::*;
use super::evidence::evidence_task;
use super::listing::{self, compact_page, compact_rows, discovery_payload};
use super::{Arguments, pool_failure, raised, read_tool, recorded, scope};
use crate::detail;
use crate::diff::{self, DiffRequest};
use crate::git::CheckoutScope;
use crate::graph::{DependencyDirection, dependency_cycles, dependency_tree};
use crate::query::{QueueFilters, TaskQueue, hydrate, queue_page};
use crate::search::{SearchFilters, search_filtered};
use crate::suggest::{self, SuggestOptions};

recorded!(GetTask, GET_TASK_SCHEMA);
recorded!(ListTasks, LIST_TASKS_SCHEMA);
recorded!(GetSessionTasks, GET_SESSION_TASKS_SCHEMA);
recorded!(GetTaskSessions, GET_TASK_SESSIONS_SCHEMA);
recorded!(SearchTasks, SEARCH_TASKS_SCHEMA);
recorded!(GetDependencyTree, GET_DEPENDENCY_TREE_SCHEMA);
recorded!(CheckDependencyCycles, CHECK_DEPENDENCY_CYCLES_SCHEMA);
recorded!(ListReadyTasks, LIST_READY_TASKS_SCHEMA);
recorded!(ListBlockedTasks, LIST_BLOCKED_TASKS_SCHEMA);
recorded!(SuggestNextTask, SUGGEST_NEXT_TASK_SCHEMA);
recorded!(GetTaskDiff, GET_TASK_DIFF_SCHEMA);
recorded!(ListAttestations, LIST_ATTESTATIONS_SCHEMA);

pub(super) fn crud(pool: &Arc<Pool>) -> Vec<ToolDefinition> {
    vec![
        read_tool::<GetTask, _, _>(
            pool,
            "get_task",
            GET_TASK_DESCRIPTION,
            GET_TASK_BRIEF,
            get_task,
        ),
        read_tool::<ListTasks, _, _>(
            pool,
            "list_tasks",
            LIST_TASKS_DESCRIPTION,
            LIST_TASKS_BRIEF,
            listing::list_tasks,
        ),
    ]
}

pub(super) fn session(pool: &Arc<Pool>) -> Vec<ToolDefinition> {
    vec![
        read_tool::<GetSessionTasks, _, _>(
            pool,
            "get_session_tasks",
            GET_SESSION_TASKS_DESCRIPTION,
            GET_SESSION_TASKS_BRIEF,
            get_session_tasks,
        ),
        read_tool::<GetTaskSessions, _, _>(
            pool,
            "get_task_sessions",
            GET_TASK_SESSIONS_DESCRIPTION,
            GET_TASK_SESSIONS_BRIEF,
            get_task_sessions,
        ),
    ]
}

pub(super) fn search(pool: &Arc<Pool>) -> Vec<ToolDefinition> {
    vec![read_tool::<SearchTasks, _, _>(
        pool,
        "search_tasks",
        SEARCH_TASKS_DESCRIPTION,
        SEARCH_TASKS_BRIEF,
        search_tasks,
    )]
}

pub(super) fn dependency(pool: &Arc<Pool>) -> Vec<ToolDefinition> {
    vec![
        read_tool::<GetDependencyTree, _, _>(
            pool,
            "get_dependency_tree",
            GET_DEPENDENCY_TREE_DESCRIPTION,
            GET_DEPENDENCY_TREE_BRIEF,
            get_dependency_tree,
        ),
        read_tool::<CheckDependencyCycles, _, _>(
            pool,
            "check_dependency_cycles",
            CHECK_DEPENDENCY_CYCLES_DESCRIPTION,
            CHECK_DEPENDENCY_CYCLES_BRIEF,
            check_dependency_cycles,
        ),
    ]
}

pub(super) fn readiness(pool: &Arc<Pool>) -> Vec<ToolDefinition> {
    vec![
        read_tool::<ListReadyTasks, _, _>(
            pool,
            "list_ready_tasks",
            LIST_READY_TASKS_DESCRIPTION,
            LIST_READY_TASKS_BRIEF,
            list_ready_tasks,
        ),
        read_tool::<ListBlockedTasks, _, _>(
            pool,
            "list_blocked_tasks",
            LIST_BLOCKED_TASKS_DESCRIPTION,
            LIST_BLOCKED_TASKS_BRIEF,
            list_blocked_tasks,
        ),
        // Python scopes by the named session's variables and records the selection.
        read_tool::<SuggestNextTask, _, _>(
            pool,
            "suggest_next_task",
            SUGGEST_NEXT_TASK_DESCRIPTION,
            SUGGEST_NEXT_TASK_BRIEF,
            suggest_next_task,
        )
        .relay_with("session_id"),
    ]
}

pub(super) fn commits(pool: &Arc<Pool>) -> Vec<ToolDefinition> {
    vec![read_tool::<GetTaskDiff, _, _>(
        pool,
        "get_task_diff",
        GET_TASK_DIFF_DESCRIPTION,
        GET_TASK_DIFF_BRIEF,
        get_task_diff,
    )]
}

pub(super) fn attestations(pool: &Arc<Pool>) -> Vec<ToolDefinition> {
    vec![read_tool::<ListAttestations, _, _>(
        pool,
        "list_attestations",
        LIST_ATTESTATIONS_DESCRIPTION,
        LIST_ATTESTATIONS_BRIEF,
        list_attestations,
    )]
}

async fn list_attestations(
    pool: Arc<Pool>,
    context: ToolContext,
    arguments: Arguments<ListAttestations>,
) -> Result<Value, ToolError> {
    let client = pool.get().await.map_err(pool_failure)?;
    let reference = arguments.str("task_id").unwrap_or_default();
    let task_id = match evidence_task(&client, &context, reference).await? {
        Ok(task_id) => task_id,
        Err(error) => return Ok(json!({"error": error})),
    };
    let mut attestations = detail::attestations(&client, &task_id)
        .await
        .map_err(raised)?;
    for record in &mut attestations {
        // Python's JSON serialization spells the UTC offset of a timestamp as `Z`.
        if let Some(timestamp) = record.get_mut("created_at")
            && let Some(utc) = timestamp
                .as_str()
                .and_then(|text| text.strip_suffix("+00:00"))
        {
            *timestamp = Value::String(format!("{utc}Z"));
        }
    }
    Ok(json!({"attestations": attestations}))
}

/// The refusal of a listing: Python's `{"error", "tasks": [], "count": 0}`.
pub(super) fn refused(error: impl Into<String>) -> Value {
    json!({"error": error.into(), "tasks": [], "count": 0})
}

async fn get_task(
    pool: Arc<Pool>,
    context: ToolContext,
    arguments: Arguments<GetTask>,
) -> Result<Value, ToolError> {
    let client = pool.get().await.map_err(pool_failure)?;
    let reference = arguments.str("task_id").unwrap_or_default();
    let project = scope::context_project(&context).unwrap_or_default();
    let brief = arguments.bool("brief").unwrap_or(true);
    detail::get_task(&client, reference, project, brief)
        .await
        .map_err(raised)
}

async fn get_session_tasks(
    pool: Arc<Pool>,
    context: ToolContext,
    arguments: Arguments<GetSessionTasks>,
) -> Result<Value, ToolError> {
    let client = pool.get().await.map_err(pool_failure)?;
    let explicit = arguments.str("session_id").filter(|id| !id.is_empty());
    let current = context.session_id.as_deref().filter(|id| !id.is_empty());
    let session = match explicit.or(current) {
        None => None,
        Some(reference) => match scope::session_id(&client, &context, reference).await? {
            Ok(id) => Some(id),
            Err(error) => {
                return Ok(json!({"error": format!("Invalid session_id '{reference}': {error}")}));
            }
        },
    };
    detail::get_session_tasks(&client, session.as_deref(), None)
        .await
        .map_err(raised)
}

async fn get_task_sessions(
    pool: Arc<Pool>,
    context: ToolContext,
    arguments: Arguments<GetTaskSessions>,
) -> Result<Value, ToolError> {
    let client = pool.get().await.map_err(pool_failure)?;
    let reference = arguments.str("task_id").unwrap_or_default();
    match scope::task_id(&client, &context, reference, None).await? {
        Ok(id) => detail::get_task_sessions(&client, &id)
            .await
            .map_err(raised),
        Err(error) => Ok(json!({"error": error})),
    }
}

async fn search_tasks(
    pool: Arc<Pool>,
    context: ToolContext,
    arguments: Arguments<SearchTasks>,
) -> Result<Value, ToolError> {
    let query = arguments.str("query").unwrap_or_default().trim();
    if query.is_empty() {
        return Ok(refused("Query is required"));
    }
    let mut client = pool.get().await.map_err(pool_failure)?;
    let project = match scope::project_filter(&client, &context, &arguments).await? {
        Ok(project) => project,
        Err(error) => return Ok(refused(error)),
    };
    let parent = scope::parent_id(&client, &context, &arguments, project.as_deref()).await?;
    let Ok(parent) = parent else {
        // Python names the reference here, never the resolver's text.
        let reference = arguments.str("parent_task_id").unwrap_or_default();
        return Ok(refused(format!("Invalid parent_task_id: {reference}")));
    };
    let filters = SearchFilters {
        project: project.as_deref(),
        task_type: arguments.str("task_type"),
        priority: priority(&arguments),
        parent: parent.as_deref(),
        category: arguments.str("category"),
    };
    // Python hands a negative limit to SQL, which refuses it with this text.
    let limit = usize::try_from(arguments.int("limit").unwrap_or(20))
        .map_err(|_| raised("LIMIT must not be negative"))?;
    let min_score = arguments
        .value("min_score")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let hits = match search_filtered(&mut client, &filters, query, limit, min_score).await {
        Ok(hits) => hits,
        Err(error @ SearchError::Syntax { .. }) => {
            return Ok(json!({
                "error": error.to_string(),
                "error_code": "SEARCH_QUERY_SYNTAX_ERROR",
                "tasks": [],
                "count": 0,
                "query": query,
            }));
        }
        Err(error) => return Err(raised(error)),
    };
    let ids = hits
        .iter()
        .map(|(id, _)| Uuid::parse_str(id))
        .collect::<Result<Vec<_>, _>>()
        .map_err(raised)?;
    let rows = hydrate(&**client, &ids).await.map_err(raised)?;
    let tasks: Vec<Value> = hits
        .iter()
        .filter_map(|(id, score)| {
            let (full, _) = rows.iter().find(|(full, _)| full["id"] == id.as_str())?;
            let mut payload = discovery_payload(full);
            // `round(score, 4)`: both round the exact binary value, ties to even.
            payload["score"] = json!(format!("{score:.4}").parse::<f64>().unwrap_or(*score));
            payload["match_preview"] = json!(match_preview(full["description"].as_str()));
            Some(payload)
        })
        .collect();
    Ok(json!({"tasks": tasks, "count": tasks.len(), "query": query}))
}

/// `match_preview` (`tasks/_formatters.py:105-114`).
fn match_preview(description: Option<&str>) -> String {
    let words: Vec<&str> = description.unwrap_or_default().split_whitespace().collect();
    let preview = words.join(" ");
    if preview.chars().count() <= 160 {
        return preview;
    }
    let head: String = preview.chars().take(157).collect();
    format!("{}...", head.trim_end())
}

/// The `priority` filter. One past the column's range matches no task, as in Python, so it
/// becomes the least integer, which no task has.
pub(super) fn priority<R>(arguments: &Arguments<R>) -> Option<i32> {
    let priority = arguments.int("priority")?;
    Some(i32::try_from(priority).unwrap_or(i32::MIN))
}

async fn get_dependency_tree(
    pool: Arc<Pool>,
    context: ToolContext,
    arguments: Arguments<GetDependencyTree>,
) -> Result<Value, ToolError> {
    let client = pool.get().await.map_err(pool_failure)?;
    let reference = arguments.str("task_id").unwrap_or_default();
    let id = match scope::task_id(&client, &context, reference, None).await? {
        Ok(id) => id,
        Err(error) => return Ok(json!({"error": format!("Invalid task_id: {error}")})),
    };
    let (direction, only) = match arguments.str("direction") {
        Some("blockers") => (DependencyDirection::Blockers, Some("blockers")),
        Some("blocking") => (DependencyDirection::Blocking, Some("blocking")),
        _ => (DependencyDirection::Both, None),
    };
    // Ten levels, storage's default (`storage/task_dependencies.py:161`).
    let tree = dependency_tree(&client, &id, direction, 10)
        .await
        .map_err(raised)?;
    Ok(match only {
        None => tree,
        Some(key) => {
            let branch = tree.get(key).cloned().unwrap_or_else(|| json!([]));
            Value::Object(Map::from_iter([(key.to_owned(), branch)]))
        }
    })
}

async fn check_dependency_cycles(
    pool: Arc<Pool>,
    _context: ToolContext,
    _arguments: Arguments<CheckDependencyCycles>,
) -> Result<Value, ToolError> {
    let client = pool.get().await.map_err(pool_failure)?;
    let cycles = dependency_cycles(&client).await.map_err(raised)?;
    Ok(if cycles.is_empty() {
        json!({"has_cycles": false})
    } else {
        json!({"has_cycles": true, "cycles": cycles})
    })
}

async fn list_ready_tasks(
    pool: Arc<Pool>,
    context: ToolContext,
    arguments: Arguments<ListReadyTasks>,
) -> Result<Value, ToolError> {
    let mut client = pool.get().await.map_err(pool_failure)?;
    let project = match scope::project_filter(&client, &context, &arguments).await? {
        Ok(project) => project,
        Err(error) => return Ok(refused(error)),
    };
    let parent = match scope::parent_id(&client, &context, &arguments, project.as_deref()).await? {
        Ok(parent) => parent,
        Err(error) => return Ok(refused(format!("Invalid parent_task_id: {error}"))),
    };
    let filters = QueueFilters {
        project: project.as_deref(),
        parent: parent.as_deref(),
        priority: priority(&arguments),
        task_type: arguments.str("task_type"),
    };
    let limit = arguments.int("limit").unwrap_or(10);
    let page = queue_page(&mut client, TaskQueue::Ready, &filters, limit, 0)
        .await
        .map_err(raised)?;
    let tasks: Vec<Value> = page.rows.into_iter().map(|(_, brief)| brief).collect();
    Ok(json!({"tasks": tasks, "count": tasks.len()}))
}

async fn list_blocked_tasks(
    pool: Arc<Pool>,
    context: ToolContext,
    arguments: Arguments<ListBlockedTasks>,
) -> Result<Value, ToolError> {
    // Python checks the view and paging before it resolves the project.
    let (compact, limit, offset) = match listing::paging(&arguments, 20) {
        Ok(paging) => paging,
        Err(error) => return Ok(error),
    };
    let mut client = pool.get().await.map_err(pool_failure)?;
    let project = match scope::project_filter(&client, &context, &arguments).await? {
        Ok(project) => project,
        Err(error) => return Ok(refused(error)),
    };
    let parent = match scope::parent_id(&client, &context, &arguments, project.as_deref()).await? {
        Ok(parent) => parent,
        Err(error) => return Ok(refused(format!("Invalid parent_task_id: {error}"))),
    };
    let filters = QueueFilters {
        project: project.as_deref(),
        parent: parent.as_deref(),
        ..QueueFilters::default()
    };
    let page = queue_page(&mut client, TaskQueue::Blocked, &filters, limit, offset)
        .await
        .map_err(raised)?;
    let (shown, total) = (page.rows.len(), page.total);
    let mut result = if compact {
        let rows = compact_rows(&client, &page.rows).await.map_err(raised)?;
        compact_page(rows, offset, None, Some(total))
    } else {
        let tasks: Vec<Value> = page.rows.into_iter().map(|(_, brief)| brief).collect();
        json!({"tasks": tasks, "count": shown, "total": total, "next_offset": null})
    };
    listing::continue_page(&mut result, shown, offset, total);
    Ok(result)
}

async fn suggest_next_task(
    pool: Arc<Pool>,
    context: ToolContext,
    arguments: Arguments<SuggestNextTask>,
) -> Result<Value, ToolError> {
    // The gateway relays a call with a `session_id`: Python scopes by the session's
    // variables and records the selection. A policy rewrite can still add one, so refuse.
    if arguments.value("session_id").is_some() {
        return Err(raised(
            "suggest_next_task with a session_id is not served natively",
        ));
    }
    let client = pool.get().await.map_err(pool_failure)?;
    let count = arguments.int("count").unwrap_or(1);
    let project = match scope::project_filter(&client, &context, &arguments).await? {
        Ok(project) => project,
        Err(error) if count > 1 => return Ok(json!({"error": error, "suggestions": []})),
        Err(error) => return Ok(json!({"error": error, "suggestion": null})),
    };
    let options = SuggestOptions {
        task_type: arguments.str("task_type"),
        prefer_subtasks: arguments.bool("prefer_subtasks").unwrap_or(true),
        parent_task_id: arguments.str("parent_task_id"),
        count,
    };
    suggest::suggest_next_task(&client, project.as_deref(), &options)
        .await
        .map_err(raised)
}

async fn get_task_diff(
    pool: Arc<Pool>,
    context: ToolContext,
    arguments: Arguments<GetTaskDiff>,
) -> Result<Value, ToolError> {
    let client = pool.get().await.map_err(pool_failure)?;
    let reference = arguments.str("task_id").unwrap_or_default();
    let id = match scope::task_id(&client, &context, reference, None).await? {
        Ok(id) => id,
        Err(error) => return Ok(json!({"error": format!("Invalid task_id: {error}")})),
    };
    // The gateway names no machine, so this daemon's own is read. Fail closed without one.
    let machine = match context.machine_id.as_deref().filter(|id| !id.is_empty()) {
        Some(machine) => machine.to_owned(),
        None => read_local_machine_id().map_err(raised)?,
    };
    // `session_machine_id` (`task_commits.py:56-76`): the calling session's own machine,
    // asked only when the caller has a project.
    let mut caller = None;
    if scope::context_project(&context).is_some()
        && let Some(session) = context.session_id.as_deref().filter(|id| !id.is_empty())
    {
        let found = match scope::session_id(&client, &context, session).await? {
            Ok(resolved) => client
                .query_opt(
                    "SELECT machine_id::text FROM sessions WHERE id = $1::text::uuid",
                    &[&resolved],
                )
                .await
                .map_err(raised)?
                .map(|row| row.try_get::<_, Option<String>>(0))
                .transpose()
                .map_err(raised)?
                .flatten(),
            Err(_) => None,
        };
        let Some(found) = found else {
            return Ok(json!({
                "error": format!("session {session} has no machine_id for project checkout")
            }));
        };
        caller = Some(found);
    }
    let defaults = DiffRequest::default();
    let text = |key: &str| arguments.str(key).map(str::to_owned);
    let request = DiffRequest {
        include_uncommitted: arguments.bool("include_uncommitted").unwrap_or(false),
        commit: text("commit"),
        path_selector: text("path_selector"),
        offset_bytes: arguments.int("offset_bytes").unwrap_or(0),
        limit_bytes: arguments.int("limit_bytes").unwrap_or(defaults.limit_bytes),
        commits_offset: arguments.int("commits_offset").unwrap_or(0),
        commits_limit: arguments
            .int("commits_limit")
            .unwrap_or(defaults.commits_limit),
        manifest_offset: arguments.int("manifest_offset").unwrap_or(0),
        manifest_limit: arguments
            .int("manifest_limit")
            .unwrap_or(defaults.manifest_limit),
        snapshot_hash: text("snapshot_hash"),
        view_hash: text("view_hash"),
        git_timeout: defaults.git_timeout,
    };
    let checkout = CheckoutScope {
        task_id: &id,
        project_id: scope::context_project(&context).unwrap_or_default(),
        current_machine: &machine,
        caller_machine: caller.as_deref(),
        project_path: arguments.str("project_path"),
    };
    diff::get_task_diff(&client, &DaemonGit::new(), &checkout, &request)
        .await
        .map_err(raised)
}
