//! Adapt agent read services to the native MCP descriptors. Routing stays on Proxy.

use std::{collections::HashSet, path::PathBuf, sync::Arc};

use gobby_agents::{
    run_detail_route::{read_run, with_sandbox, with_sandbox_events},
    runs::RunReadError,
};
use gobby_core::{
    family::{ConfigEpoch, Extensions},
    mcp::{ToolContext, ToolDefinition, ToolError},
    postgres_pool::{Pool, Transaction, TransactionError},
};
use gobby_sessions::{
    refs::resolve_session_ref,
    transcript_service::{TranscriptHost, activity_counts},
};
use gobby_tasks::detail::resolve_mcp_task_reference;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::mcp::registry_hook::TemplatesHome;
use crate::nodes::reported_panes::ReportedPaneStore;

use super::{execution_error, wait::TerminalRuntime};

mod read_lists;
mod read_payload;
mod result_state;
use read_lists::{COMPACT_LIMIT, LIST_LIMIT, Selection, truthy};
use read_payload::{
    CAPTURE_CHARS, capture_page, failure, live_reference, liveness, result_payload,
};

#[derive(Clone)]
pub(super) struct ReadTools {
    pool: Arc<Pool>,
    terminals: TerminalRuntime,
    reported: Option<Arc<ReportedPaneStore>>,
    transcripts: Option<Arc<TranscriptHost>>,
    config: Option<Arc<ConfigEpoch>>,
    home: PathBuf,
}

#[derive(Deserialize, JsonSchema)]
struct RunArgs {
    run_id: String,
}

#[derive(Deserialize, JsonSchema)]
struct RunningArgs {
    run_id: String,
    #[serde(default)]
    include_resume_metadata: bool,
}

#[derive(Deserialize, JsonSchema)]
struct ResultArgs {
    run_id: String,
    #[serde(default)]
    include_prompt: bool,
}

#[derive(Deserialize)]
struct CaptureArgs {
    run_id: String,
    #[serde(default)]
    offset: i64,
    #[serde(default = "capture_limit")]
    limit: i64,
}

impl JsonSchema for CaptureArgs {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "CaptureArgs".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::Schema::try_from(json!({
            "type": "object",
            "properties": {
                "run_id": {"type": "string"},
                "offset": {"type": "integer", "minimum": 0, "default": 0},
                "limit": {"type": "integer", "minimum": 1, "maximum": CAPTURE_CHARS, "default": CAPTURE_CHARS}
            },
            "required": ["run_id"]
        })).expect("capture input is an object schema")
    }
}

#[derive(Deserialize, JsonSchema)]
struct ListArgs {
    parent_session_id: Option<String>,
    status: Option<String>,
    #[serde(default = "list_limit")]
    limit: i64,
}

#[derive(Deserialize, JsonSchema)]
struct ActiveArgs {
    parent_session_id: Option<String>,
    task_id: Option<String>,
    #[serde(default = "all_scope")]
    scope: String,
    #[serde(default = "active_status")]
    status: String,
    #[serde(default = "active_limit")]
    limit: i64,
    #[serde(default = "default_view")]
    view: String,
    #[serde(default)]
    offset: i64,
}

#[derive(Deserialize, JsonSchema)]
struct StatsArgs {}

fn capture_limit() -> i64 {
    10_000
}
fn list_limit() -> i64 {
    20
}
fn all_scope() -> String {
    "all".into()
}
fn active_status() -> String {
    "active".into()
}
fn active_limit() -> i64 {
    LIST_LIMIT
}
fn default_view() -> String {
    "default".into()
}

impl ReadTools {
    pub(super) fn new(pool: Arc<Pool>, terminals: TerminalRuntime, services: &Extensions) -> Self {
        let home = services
            .get::<TemplatesHome>()
            .map(|home| home.0.clone())
            .unwrap_or_default();
        Self {
            pool,
            terminals,
            reported: services.get(),
            transcripts: services.get(),
            config: services.get(),
            home,
        }
    }

    pub(super) fn definitions(&self) -> Vec<ToolDefinition> {
        let result = self.clone();
        let capture = self.clone();
        let live = self.clone();
        let get = self.clone();
        let list = self.clone();
        let active = self.clone();
        let stats = Arc::clone(&self.pool);
        vec![
            ToolDefinition::new("get_agent_result", "Look up an agent run's current status and result. Safe for explicit polling; creates no completion subscription. The run's prompt is static metadata the caller already holds, so it is omitted unless include_prompt=true. Active terminal-backed runs advertise the separate bounded get_agent_live_output path.",
                move |ctx, args: ResultArgs| { let service = result.clone(); async move { service.result(&ctx, args).await } }).read_only(true),
            ToolDefinition::new("get_agent_capture", "Read one Unicode-character page from a terminal capture referenced by get_agent_result or wait_for_agent capture metadata.",
                move |_, args: CaptureArgs| { let service = capture.clone(); async move { service.capture(args).await } }).read_only(true),
            ToolDefinition::new("get_agent_live_output", "Read up to 200 lines and 4,096 Unicode characters from an active agent's terminal snapshot in oldest-to-newest order. This diagnostic tail is separate from the authoritative final report and from persisted get_agent_capture output.",
                move |ctx, args: RunArgs| { let service = live.clone(); async move { service.live_output(&ctx, args).await } }).read_only(true),
            ToolDefinition::new("get_running_agent", "Get process state for a running agent.",
                move |_, args: RunningArgs| { let service = get.clone(); async move { service.running(args).await } }).read_only(true),
            ToolDefinition::new("list_agent_runs", "List agent runs for a session. Defaults to current session. Accepts #N, N, UUID, or prefix for session_id.",
                move |ctx, args: ListArgs| { let service = list.clone(); async move { service.list(&ctx, args).await } }).read_only(true),
            ToolDefinition::new("list_running_agents", "List active agent runs. Defaults to build-wide scope. Pass scope='parent' or parent_session_id to filter by parent session; pass task_id to filter by task, including its close-review runs; pass status='running' to match `gobby agents runs list --status running`.",
                move |ctx, args: ActiveArgs| { let service = active.clone(); async move { service.active(&ctx, args).await } }).read_only(true),
            ToolDefinition::new("running_agent_stats", "Get statistics about running agents.", move |_, _: StatsArgs| {
                let pool = Arc::clone(&stats);
                async move { pool.read_snapshot(async |tx| read_lists::stats(tx).await).await.map_err(read_failure) }
            }).read_only(true),
        ]
    }

    async fn capture(&self, args: CaptureArgs) -> Result<Value, ToolError> {
        let Ok(offset) = usize::try_from(args.offset) else {
            return Ok(invalid("offset must be a non-negative integer"));
        };
        let Ok(limit) = usize::try_from(args.limit) else {
            return Ok(invalid("limit must be an integer between 1 and 10000"));
        };
        if !(1..=CAPTURE_CHARS).contains(&limit) {
            return Ok(invalid("limit must be an integer between 1 and 10000"));
        }
        let run = self
            .pool
            .read_snapshot(async |tx| exact(tx, &args.run_id).await)
            .await
            .map_err(read_failure)?;
        Ok(run.map_or_else(
            || missing(&args.run_id),
            |run| capture_page(&run, &args.run_id, offset, limit),
        ))
    }

    async fn result(&self, ctx: &ToolContext, args: ResultArgs) -> Result<Value, ToolError> {
        let (mut run, recovery_pending) = match self.followed(&args.run_id).await? {
            Ok(value) => value,
            Err(answer) => return Ok(answer),
        };
        let Some(run_id) = uuid_of(&run["run_id"]) else {
            return Ok(missing(&args.run_id));
        };
        self.overlay_counts(&mut run).await;
        let handoff = result_state::final_handoff(&self.pool, run_id).await;
        let machine = ctx
            .machine_id
            .as_deref()
            .and_then(|id| Uuid::parse_str(id).ok());
        let dirty = result_state::dirty_paths(&self.pool, &run, machine).await;
        let home = self.home.clone();
        tokio::task::spawn_blocking(move || {
            let sandbox = with_sandbox(&run, &home);
            result_payload(
                &run,
                args.include_prompt,
                dirty,
                handoff.as_deref(),
                sandbox,
                recovery_pending,
            )
        })
        .await
        .map_err(read_failure)
    }

    async fn live_output(&self, ctx: &ToolContext, args: RunArgs) -> Result<Value, ToolError> {
        let (run, recovery_pending) = match self.followed(&args.run_id).await? {
            Ok(value) => value,
            Err(answer) => return Ok(answer),
        };
        let mut live = live_reference(&run);
        if live["available"] == true {
            self.snapshot(ctx, &run, &mut live).await;
        }
        let mut response = liveness(&run);
        response.extend([
            ("success".into(), json!(true)),
            ("run_id".into(), run["run_id"].clone()),
            ("status".into(), run["status"].clone()),
            ("recovery_pending".into(), json!(recovery_pending)),
            ("live_output".into(), live),
        ]);
        Ok(Value::Object(response))
    }

    async fn snapshot(&self, ctx: &ToolContext, run: &Value, live: &mut Value) {
        let remote = ctx
            .machine_id
            .as_deref()
            .zip(run["machine_id"].as_str())
            .is_some_and(|(local, owner)| local != owner);
        if !self.terminals.available() && !(remote && self.reported.is_some()) {
            read_payload::unavailable(live, "terminal_services_unavailable");
            return;
        }
        let (Some(run_id), Some(terminal_id), Some(machine)) = (
            uuid_of(&run["run_id"]),
            uuid_of(&run["terminal_id"]),
            uuid_of(&run["machine_id"]),
        ) else {
            read_payload::unavailable(live, "terminal_unavailable");
            return;
        };
        let child = uuid_of(&run["child_session_id"]);
        let terminal = self
            .pool
            .read_snapshot(async |tx| -> Result<_, RunReadError> {
                Ok(gobby_terminals::repository::get(tx, terminal_id)
                    .await?
                    .filter(|pane| {
                        pane.machine_id == machine
                            && (pane.agent_run_id == Some(run_id)
                                || (pane.agent_run_id.is_none()
                                    && child.is_some()
                                    && pane.session_id == child))
                    }))
            })
            .await;
        match terminal {
            Ok(Some(_)) if remote => {
                let reported = self
                    .reported
                    .as_ref()
                    .and_then(|store| store.get(&terminal_id.to_string(), &machine.to_string()));
                let tail = reported
                    .filter(|entry| !entry.stopped && Uuid::parse_str(&entry.run_id) == Ok(run_id))
                    .and_then(|entry| entry.pane)
                    .map_or_else(String::new, |pane| pane.tail);
                read_payload::reported_tail(live, &tail);
            }
            Ok(Some(terminal)) => match self
                .terminals
                .read_tail(run_id, &terminal, read_payload::LIVE_LINES + 1)
                .await
            {
                Ok(Some(output)) => read_payload::live_tail(live, &output.text, output.truncated),
                Ok(None) => read_payload::unavailable(live, "terminal_unavailable"),
                Err(()) => read_payload::unavailable(live, "capture_failed"),
            },
            Ok(None) => read_payload::unavailable(live, "terminal_unavailable"),
            Err(_) => read_payload::unavailable(live, "capture_failed"),
        }
    }

    async fn running(&self, args: RunningArgs) -> Result<Value, ToolError> {
        let Some(key) = run_reference(&args.run_id) else {
            let mut answer = invalid_run(
                "run_id must be a UUID or a hexadecimal prefix of at least 8 characters",
            );
            answer["run_id"] = json!(args.run_id);
            return Ok(answer);
        };
        let lookup = self
            .pool
            .read_snapshot(async |tx| lookup(tx, key, &args.run_id).await)
            .await
            .map_err(read_failure)?;
        let mut run = match lookup {
            Err(answer) => return Ok(answer),
            Ok(Some(run)) if matches!(run["status"].as_str(), Some("pending" | "running")) => run,
            _ => {
                return Ok(failure(format!(
                    "No running agent found with ID {}",
                    args.run_id
                )));
            }
        };
        self.overlay_counts(&mut run).await;
        let home = self.home.clone();
        tokio::task::spawn_blocking(move || {
            run["sandbox"] = with_sandbox_events(&run, &home);
            if !args.include_resume_metadata
                && let Some(run) = run.as_object_mut()
            {
                run.remove("resume_metadata_json");
            }
            json!({"success": true, "agent": run})
        })
        .await
        .map_err(read_failure)
    }

    async fn overlay_counts(&self, run: &mut Value) {
        let Some(transcripts) = self.transcripts.as_deref() else {
            return;
        };
        let Some(session) =
            uuid_of(&run["child_session_id"]).or_else(|| uuid_of(&run["parent_session_id"]))
        else {
            return;
        };
        let Ok(Some([tool_calls, turns])) =
            activity_counts(transcripts, self.config.as_deref(), session).await
        else {
            return;
        };
        for (key, counted) in [("tool_calls_count", tool_calls), ("turns_used", turns)] {
            let stored = run[key].as_i64().unwrap_or_default();
            run[key] = json!(stored.max(counted));
        }
    }

    async fn followed(&self, reference: &str) -> Result<Result<(Value, bool), Value>, ToolError> {
        self.pool
            .read_snapshot(async |tx| {
                let initial = match run_reference(reference) {
                    Some(key) => lookup(tx, key, reference).await?,
                    None => Ok(exact(tx, reference).await?),
                };
                let run = match initial {
                    Ok(Some(run)) => run,
                    Ok(None) => return Ok(Err(missing(reference))),
                    Err(answer) => return Ok(Err(answer)),
                };
                follow(tx, run).await
            })
            .await
            .map_err(read_failure)
    }

    async fn list(&self, ctx: &ToolContext, args: ListArgs) -> Result<Value, ToolError> {
        let parent = match parent_ref(ctx, args.parent_session_id.as_deref()) {
            Some(reference) => reference,
            None => {
                return Ok(failure(
                    "No parent_session_id provided and no context available",
                ));
            }
        };
        self.pool
            .read_snapshot(async |tx| {
                let parent = match resolve_parent(tx, ctx, parent).await? {
                    Ok(parent) => parent,
                    Err(error) => return Ok(failure(error)),
                };
                let runs = read_lists::runs(
                    tx,
                    Selection {
                        parent: Some(parent),
                        task: None,
                        status: args.status.as_deref().filter(|s| !s.is_empty()),
                        active_only: false,
                        oldest_start_first: false,
                        limit: args.limit.clamp(1, LIST_LIMIT),
                    },
                )
                .await?;
                let rows: Vec<_> = runs.iter().map(read_lists::row).collect();
                Ok::<_, RunReadError>(json!({"success": true, "count": rows.len(), "runs": rows}))
            })
            .await
            .map_err(read_failure)
    }

    async fn active(&self, ctx: &ToolContext, args: ActiveArgs) -> Result<Value, ToolError> {
        if !matches!(args.view.as_str(), "default" | "compact") || args.offset < 0 {
            return Ok(failure("Use view=default|compact and offset >= 0"));
        }
        let mut scope = args.scope.trim().to_ascii_lowercase().replace('_', "-");
        if matches!(scope.as_str(), "build" | "build-wide") {
            scope = "all".into();
        }
        if args.parent_session_id.is_some() || scope == "current" {
            scope = "parent".into();
        }
        if !matches!(scope.as_str(), "all" | "parent") {
            return Ok(failure(
                "scope must be one of: all, build, build-wide, parent, current",
            ));
        }
        let status = args.status.trim().to_ascii_lowercase();
        if !matches!(status.as_str(), "active" | "pending" | "running") {
            return Ok(failure("status must be one of: active, pending, running"));
        }
        let compact = args.view == "compact";
        let limit = args
            .limit
            .clamp(1, if compact { COMPACT_LIMIT } else { LIST_LIMIT });
        let task = if let Some(reference) = args.task_id.as_deref() {
            let client = self.pool.get().await.map_err(read_failure)?;
            match resolve_mcp_task_reference(&client, reference, ctx.project_id.as_deref())
                .await
                .map_err(read_failure)?
            {
                Ok(task) => Some(Uuid::parse_str(&task).map_err(read_failure)?),
                Err(error) => return Ok(failure(format!("Invalid task_id: {error}"))),
            }
        } else {
            None
        };
        let selected = self
            .pool
            .read_snapshot(async |tx| {
                let parent = if scope == "parent" {
                    let Some(reference) = parent_ref(ctx, args.parent_session_id.as_deref()) else {
                        return Ok(Err(failure(
                            "No parent_session_id or session context available",
                        )));
                    };
                    match resolve_parent(tx, ctx, reference).await? {
                        Ok(parent) => Some(parent),
                        Err(error) => return Ok(Err(failure(error))),
                    }
                } else {
                    None
                };
                let runs = read_lists::runs(
                    tx,
                    Selection {
                        parent,
                        task,
                        status: (status != "active").then_some(status.as_str()),
                        active_only: status == "active",
                        oldest_start_first: parent.is_some()
                            || status == "active"
                            || (status == "running" && task.is_none()),
                        limit,
                    },
                )
                .await?;
                Ok::<_, RunReadError>(Ok((parent, runs)))
            })
            .await
            .map_err(read_failure)?;
        let (parent, mut runs) = match selected {
            Ok(selected) => selected,
            Err(answer) => return Ok(answer),
        };
        futures_util::future::join_all(runs.iter_mut().map(|run| self.overlay_counts(run))).await;
        if compact {
            let full = runs.len() as i64 == limit;
            let mut answer = self
                .pool
                .read_snapshot(async |tx| read_lists::compact(tx, runs, args.offset).await)
                .await
                .map_err(read_failure)?;
            answer["query_limit_reached"] = json!(full);
            return Ok(answer);
        }
        let rows: Vec<_> = runs.iter().map(read_lists::row).collect();
        Ok(json!({"success": true, "agents": rows, "count": rows.len(),
            "scope": scope, "status": status, "parent_session_id": parent, "task_id": task}))
    }
}

fn read_failure(error: impl std::fmt::Display) -> ToolError {
    tracing::warn!(%error, "agent read failed");
    execution_error("Agent read failed".into())
}

fn missing(reference: &str) -> Value {
    failure(format!("Agent run {reference} not found"))
}

fn invalid(message: &str) -> Value {
    let mut answer = failure(message);
    answer["error_code"] = json!("invalid_arguments");
    answer
}

fn invalid_run(message: &str) -> Value {
    json!({"success": false, "status": "error", "error": message, "error_code": "INVALID_ARGUMENTS"})
}

fn uuid_of(value: &Value) -> Option<Uuid> {
    Uuid::parse_str(value.as_str()?).ok()
}

fn parent_ref<'a>(ctx: &'a ToolContext, requested: Option<&'a str>) -> Option<&'a str> {
    requested.filter(|ref_text| !ref_text.is_empty()).or(ctx
        .session_id
        .as_deref()
        .filter(|ref_text| !ref_text.is_empty()))
}

async fn resolve_parent(
    tx: &Transaction<'_>,
    ctx: &ToolContext,
    reference: &str,
) -> Result<Result<Uuid, String>, TransactionError> {
    let project = ctx
        .project_id
        .as_deref()
        .and_then(|project| Uuid::parse_str(project).ok());
    Ok(resolve_session_ref(tx, reference, project)
        .await?
        .or_python_error(reference, project))
}

enum RunReference {
    Id(Uuid),
    Prefix(String),
}

fn run_reference(reference: &str) -> Option<RunReference> {
    let key = reference.trim().to_ascii_lowercase();
    if let Ok(id) = Uuid::parse_str(&key)
        && id.to_string() == key
    {
        return Some(RunReference::Id(id));
    }
    if (8..=32).contains(&key.len()) && key.bytes().all(|ch| ch.is_ascii_hexdigit()) {
        return Some(RunReference::Prefix(key));
    }
    None
}

async fn exact(tx: &Transaction<'_>, reference: &str) -> Result<Option<Value>, RunReadError> {
    let Ok(id) = Uuid::parse_str(reference) else {
        return Ok(None);
    };
    Ok(read_run(tx, id).await?.map(|(run, _)| run))
}

async fn lookup(
    tx: &Transaction<'_>,
    key: RunReference,
    original: &str,
) -> Result<Result<Option<Value>, Value>, RunReadError> {
    let id = match key {
        RunReference::Id(id) => id,
        RunReference::Prefix(prefix) => {
            let pattern = format!("{prefix}%");
            let ids: Vec<Uuid> = tx.query("SELECT id FROM agent_runs WHERE id::text LIKE $1 ORDER BY created_at DESC LIMIT 2", &[&pattern])
                .await?.iter().map(|row| row.try_get(0)).collect::<Result<_, _>>().map_err(TransactionError::from)?;
            match ids.as_slice() {
                [] => return Ok(Ok(None)),
                [id] => *id,
                _ => {
                    let mut answer =
                        invalid_run(&format!("Ambiguous agent run ID prefix: {prefix}"));
                    answer["run_id"] = json!(original);
                    answer["matches"] = json!(ids);
                    return Ok(Err(answer));
                }
            }
        }
    };
    Ok(Ok(read_run(tx, id).await?.map(|(run, _)| run)))
}

async fn follow(
    tx: &Transaction<'_>,
    mut run: Value,
) -> Result<Result<(Value, bool), Value>, RunReadError> {
    let mut visited = HashSet::new();
    loop {
        if !visited.insert(uuid_of(&run["run_id"])) {
            let mut answer = failure("Daemon resume successor chain contains a cycle");
            answer["error_code"] = json!("daemon_resume_chain_corrupt");
            return Ok(Err(answer));
        }
        let metadata = &run["resume_metadata_json"];
        let Some(successor) = metadata["daemon_stop_resume_consumed_by_run_id"]
            .as_str()
            .filter(|value| !value.is_empty())
        else {
            let pending = run["status"] == "cancelled"
                && run["terminal_reason"] == "daemon_stop"
                && !truthy(&metadata["daemon_stop_resume_consumed_at"])
                && !truthy(&metadata["daemon_stop_orphan_reap_started_at"])
                && !truthy(&metadata["daemon_stop_orphan_reaped_at"]);
            return Ok(Ok((run, pending)));
        };
        let Some(next) = exact(tx, successor).await? else {
            return Ok(Ok((run, true)));
        };
        run = next;
    }
}
