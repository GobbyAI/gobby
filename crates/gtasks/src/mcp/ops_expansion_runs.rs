//! The dormant tools that start, resume and cancel expansion runs
//! (`mcp_proxy/tools/tasks/_expansion_registry.py:279-398` and `:518-617`).
//!
//! The daemon owns the workers, so the tools reach them through [`ExpansionRuns`]. A caller of
//! another project is served, as in Python (ruling 50). A caller the gateway did not verify is
//! refused before anything is read.

use std::path::Path;
use std::sync::Arc;

use gobby_core::mcp::{
    LauncherScope, ToolCaller, ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer,
};
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_plans::expansion_runs::{ExpansionRun, ExpansionStatus};
use gobby_plans::registry::{PlanRecord, list_plans};
use serde_json::{Value, json};
use uuid::Uuid;

use super::ops_expansion::{missing_run, parse_run_id, transaction_failure};
use super::update::{caller, stored_session};
use super::{
    Arguments, Fragment, OPS_DESCRIPTION, OPS_SERVER, Slot, pool_failure, raised, recorded, scope,
    tool,
};
use crate::git::lexical_normal;
use crate::targets::primary_root;

const START_SCHEMA: &str = r#"{"type":"object","properties":{"task_id":{"type":"string","description":"Task reference to expand"},"plan_file":{"type":["string","null"],"description":"Optional plan file path relative to the project root","default":null},"auto_apply":{"type":"boolean","description":"When true, apply the compiled spec after compile succeeds","default":true},"subscribe_caller":{"type":"boolean","description":"When true, notify the calling session lineage when the run finishes","default":true},"force_new":{"type":"boolean","description":"When true, create a new run even if another run is active","default":false},"reset_output":{"type":"boolean","description":"Delete existing generated output before starting the run; required to audit an explicit override of an active registered plan","default":false},"provider":{"type":["string","null"],"description":"Optional provider override","default":null},"model":{"type":["string","null"],"description":"Optional model override","default":null},"project":{"type":["string","null"],"description":"Optional project ref for task resolution","default":null}},"required":["task_id"]}"#;
const RUN_SCHEMA: &str = r#"{"type":"object","properties":{"run_id":{"type":"string","description":"Expansion run ID"}},"required":["run_id"]}"#;

const NO_SESSION: &str = "No session context available. Ensure session_id is set.";

recorded!(StartExpansionRun, START_SCHEMA);
recorded!(ResumeExpansionRun, RUN_SCHEMA);
recorded!(CancelExpansionRun, RUN_SCHEMA);

/// A start the tool has resolved and bound to its plan.
#[derive(Debug, Clone)]
pub struct StartRun {
    pub session: Uuid,
    /// The project the task was resolved in; a task that has left it gets no run.
    pub project: Uuid,
    pub task: Uuid,
    pub plan_file: Option<String>,
    pub auto_apply: bool,
    pub subscribe_caller: bool,
    pub force_new: bool,
    pub reset_output: bool,
    pub provider: Option<String>,
    pub model: Option<String>,
}

/// An accepted start. `reused` says that an active run was answered instead of a new one.
#[derive(Debug, Clone)]
pub struct Started {
    pub run: ExpansionRun,
    pub reused: bool,
}

/// An accepted resume. `busy` says that a worker already had the run.
#[derive(Debug, Clone)]
pub struct Resumed {
    pub run: ExpansionRun,
    pub busy: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunRefusal {
    /// No such run.
    Missing,
    /// Refused with this text.
    Refused(String),
}

/// The daemon's expansion workers.
pub trait ExpansionRuns: Send + Sync {
    fn start(&self, request: StartRun) -> BoxFut<'_, Result<Started, RunRefusal>>;
    fn resume(&self, session: Uuid, run: Uuid) -> BoxFut<'_, Result<Resumed, RunRefusal>>;
    fn cancel(&self, run: Uuid) -> BoxFut<'_, Result<ExpansionRun, RunRefusal>>;
}

/// The three tools for explicit candidate composition. `machine` is this daemon's machine, whose
/// checkout a named plan file is compared in.
pub fn expansion_run_fragment(
    pool: Arc<Pool>,
    runs: Arc<dyn ExpansionRuns>,
    machine: Uuid,
) -> Fragment {
    Fragment {
        slot: Slot::OpsExpansion,
        family: Box::new(RunFamily {
            pool,
            runs,
            machine,
        }),
    }
}

struct RunFamily {
    pool: Arc<Pool>,
    runs: Arc<dyn ExpansionRuns>,
    machine: Uuid,
}

impl ToolFamily for RunFamily {
    fn server(&self) -> ToolServer {
        let machine = self.machine;
        let runs = Arc::clone(&self.runs);
        let start = tool::<StartExpansionRun, _, _>(
            &self.pool,
            "start_expansion_run",
            "Start a background expansion run for a task. Compiles a spec and optionally applies \
             it.",
            "Start a background expansion run for a task. Requires: task_id",
            move |pool, context, arguments| {
                let runs = Arc::clone(&runs);
                async move { start(&pool, runs.as_ref(), machine, &context, &arguments).await }
            },
        );
        let runs = Arc::clone(&self.runs);
        let resume = tool::<ResumeExpansionRun, _, _>(
            &self.pool,
            "resume_expansion_run",
            "Resume a failed or interrupted expansion run.",
            "Resume a failed or interrupted expansion run. Requires: run_id",
            move |pool, context, arguments| {
                let runs = Arc::clone(&runs);
                async move { resume(&pool, runs.as_ref(), &context, &arguments).await }
            },
        );
        let runs = Arc::clone(&self.runs);
        let cancel = tool::<CancelExpansionRun, _, _>(
            &self.pool,
            "cancel_expansion_run",
            "Cancel an active expansion run.",
            "Cancel an active expansion run. Requires: run_id",
            move |pool, context, arguments| {
                let runs = Arc::clone(&runs);
                async move { cancel(&pool, runs.as_ref(), &context, &arguments).await }
            },
        );
        ToolServer::new(OPS_SERVER, OPS_DESCRIPTION, vec![start, resume, cancel])
    }
}

fn refused(error: impl std::fmt::Display) -> Value {
    json!({"error": error.to_string()})
}

fn refusal(refusal: RunRefusal, run_id: &str) -> Value {
    match refusal {
        RunRefusal::Missing => missing_run(run_id),
        RunRefusal::Refused(text) => refused(text),
    }
}

/// The session a verified caller speaks for, if any. Work the daemon owns is verified by the run
/// it was invoked from or by the user its launcher bound; its session is the one its run names.
async fn verified_session(
    pool: &Pool,
    context: &ToolContext,
    tool: &str,
) -> Result<Option<Uuid>, ToolError> {
    let launcher = match &context.caller {
        Some(ToolCaller::DaemonOwned { launcher }) => Some(launcher),
        Some(_) => return caller(pool, context, tool).await,
        None => None,
    };
    let verified = launcher.is_some_and(|launcher| {
        launcher.run_fact().is_some()
            || matches!(
                launcher,
                LauncherScope::Bound {
                    user_id: Some(_),
                    ..
                }
            )
    });
    if !verified {
        return Err(ToolError::Failed {
            code: "PERMISSION_DENIED".into(),
            message: format!("{tool} requires a verified caller"),
        });
    }
    match context.session_id.as_deref() {
        Some(named) => stored_session(pool, named).await,
        None => Ok(None),
    }
}

async fn start(
    pool: &Pool,
    runs: &dyn ExpansionRuns,
    machine: Uuid,
    context: &ToolContext,
    arguments: &Arguments<StartExpansionRun>,
) -> Result<Value, ToolError> {
    let Some(session) = verified_session(pool, context, "start_expansion_run").await? else {
        return Ok(refused(NO_SESSION));
    };
    let requested = {
        let client = pool.get().await.map_err(pool_failure)?;
        let project = match scope::project_filter(&client, context, arguments).await? {
            Ok(project) => project,
            Err(error) => return Ok(refused(error)),
        };
        let reference = arguments.str("task_id").unwrap_or_default();
        match scope::task_id(&client, context, reference, project.as_deref()).await? {
            Ok(id) => Uuid::parse_str(&id).map_err(raised)?,
            Err(error) => return Ok(refused(format!("Task not found: {error}"))),
        }
    };
    let flag = |name, default| arguments.bool(name).unwrap_or(default);
    let text = |name| arguments.str(name).map(str::to_owned);
    let reset_output = flag("reset_output", false);
    let caller = PlanCaller {
        session,
        machine,
        plan_file: arguments.str("plan_file"),
        reset_output,
    };
    let bound = pool
        .transaction(None, async |tx| bind_plan(tx, requested, &caller).await)
        .await
        .map_err(transaction_failure)?;
    let bound = match bound {
        Ok(bound) => bound,
        Err(answer) => return Ok(answer),
    };
    let request = StartRun {
        session,
        project: bound.project,
        task: bound.task,
        plan_file: bound.plan_file,
        auto_apply: flag("auto_apply", true),
        subscribe_caller: flag("subscribe_caller", true),
        force_new: flag("force_new", false),
        reset_output,
        provider: text("provider"),
        model: text("model"),
    };
    Ok(match runs.start(request).await {
        Ok(Started { run, reused }) => json!({
            "run_id": run.id,
            // The worker of a new run is scheduled, whatever its row says yet.
            "status": if reused { json!(run.status) } else { json!("running") },
            "reused": reused,
            "run": run.summarize(),
        }),
        Err(error) => refusal(error, ""),
    })
}

async fn resume(
    pool: &Pool,
    runs: &dyn ExpansionRuns,
    context: &ToolContext,
    arguments: &Arguments<ResumeExpansionRun>,
) -> Result<Value, ToolError> {
    let Some(session) = verified_session(pool, context, "resume_expansion_run").await? else {
        return Ok(refused(NO_SESSION));
    };
    let run_id = arguments.str("run_id").unwrap_or_default();
    let Resumed { run, busy } = match runs.resume(session, parse_run_id(run_id)?).await {
        Ok(resumed) => resumed,
        Err(error) => return Ok(refusal(error, run_id)),
    };
    let message = if busy {
        Some(format!("Expansion run {run_id} is already active."))
    } else if run.status == ExpansionStatus::Completed {
        Some(format!("Expansion run {run_id} is already completed."))
    } else {
        None
    };
    // A run whose worker was scheduled is running, whatever its row says yet.
    let settled = matches!(
        run.status,
        ExpansionStatus::Completed | ExpansionStatus::Cancelled | ExpansionStatus::Failed
    );
    let status = if busy || settled {
        json!(run.status)
    } else {
        json!("running")
    };
    let mut answer = json!({"run_id": run_id, "status": status});
    if let Some(message) = message {
        answer["message"] = message.into();
    }
    Ok(answer)
}

async fn cancel(
    pool: &Pool,
    runs: &dyn ExpansionRuns,
    context: &ToolContext,
    arguments: &Arguments<CancelExpansionRun>,
) -> Result<Value, ToolError> {
    // Any verified caller may cancel, with or without a session.
    verified_session(pool, context, "cancel_expansion_run").await?;
    let run_id = arguments.str("run_id").unwrap_or_default();
    Ok(match runs.cancel(parse_run_id(run_id)?).await {
        Ok(run) => json!({"run": run.summarize()}),
        Err(error) => refusal(error, run_id),
    })
}

struct PlanCaller<'a> {
    session: Uuid,
    machine: Uuid,
    plan_file: Option<&'a str>,
    reset_output: bool,
}

struct BoundTask {
    project: Uuid,
    task: Uuid,
    plan_file: Option<String>,
}

struct Ancestor {
    id: Uuid,
    project: Uuid,
    seq: Option<i32>,
    path_cache: Option<String>,
    parent: Option<Uuid>,
}

impl Ancestor {
    /// `_task_ref`.
    fn reference(&self) -> String {
        self.seq
            .map_or_else(|| self.id.to_string(), |seq| format!("#{seq}"))
    }

    /// `_plan_root_matches_task`.
    fn is_root_of(&self, plan: &PlanRecord) -> bool {
        let root = plan.root_task_ref.trim();
        root == self.id.to_string()
            || self
                .seq
                .is_some_and(|seq| root.strip_prefix('#').unwrap_or(root) == seq.to_string())
            || self
                .path_cache
                .as_deref()
                .is_some_and(|path| !path.is_empty() && path == root)
    }
}

/// `_task_ancestry`: the task and then its parents. The inner error is Python's text.
async fn ancestry(
    tx: &Transaction<'_>,
    task: Uuid,
) -> Result<Result<Vec<Ancestor>, String>, TransactionError> {
    let mut found: Vec<Ancestor> = Vec::new();
    let mut next = Some(task);
    while let Some(id) = next {
        if let Some(seen) = found.iter().find(|seen| seen.id == id) {
            return Ok(Err(format!(
                "Task hierarchy cycle detected at {}",
                seen.reference()
            )));
        }
        let Some(row) = tx
            .query_opt(
                "SELECT project_id, seq_num, path_cache, parent_task_id FROM tasks WHERE id = $1",
                &[&id],
            )
            .await?
        else {
            return Ok(Err(format!("Task {id} not found")));
        };
        let ancestor = Ancestor {
            id,
            project: row.try_get(0)?,
            seq: row.try_get(1)?,
            path_cache: row.try_get(2)?,
            parent: row.try_get(3)?,
        };
        next = ancestor.parent;
        found.push(ancestor);
    }
    Ok(Ok(found))
}

/// `_bind_registered_plan`: the task and plan a start is for. An active registered plan on the
/// task or an ancestor moves the start to that root. The inner error is the tool's answer.
async fn bind_plan(
    tx: &Transaction<'_>,
    task: Uuid,
    caller: &PlanCaller<'_>,
) -> Result<Result<BoundTask, Value>, TransactionError> {
    let ancestry = match ancestry(tx, task).await? {
        Ok(ancestry) => ancestry,
        Err(error) => return Ok(Err(refused(error))),
    };
    let requested = &ancestry[0];
    let project = requested.project;
    let bound = |task, plan_file: Option<&str>| {
        Ok(Ok(BoundTask {
            project,
            task,
            plan_file: plan_file.map(str::to_owned),
        }))
    };
    let plans = list_plans(tx, Some("active"), None, Some(project)).await?;
    let covering = |ancestor: &Ancestor| -> Vec<&PlanRecord> {
        plans
            .iter()
            .filter(|plan| ancestor.is_root_of(plan))
            .collect()
    };
    let ambiguous = |plans: &[&PlanRecord]| {
        let paths: Vec<String> = plans
            .iter()
            .map(|plan| format!("'{}'", plan.plan_path))
            .collect();
        Ok(Err(refused(format!(
            "Task {} is covered by multiple active registered plans: {}. Archive the conflicting \
             registration before expansion.",
            requested.reference(),
            paths.join(", ")
        ))))
    };

    if let Some(given) = caller.plan_file {
        let session = caller.session.to_string();
        let root = primary_root(tx, &project.to_string(), Some(&session), caller.machine).await?;
        let root = match root {
            Ok(root) => root,
            Err(refusal) => return Ok(Err(refusal.answer())),
        };
        let normal = |path: &str| lexical_normal(&root.join(Path::new(path)));
        let same: Vec<(&PlanRecord, &Ancestor)> = plans
            .iter()
            .filter(|plan| normal(given) == normal(&plan.plan_path))
            .flat_map(|plan| {
                ancestry
                    .iter()
                    .filter(move |ancestor| ancestor.is_root_of(plan))
                    .map(move |ancestor| (plan, ancestor))
            })
            .collect();
        match same.as_slice() {
            [] => {}
            [(plan, root)] => return bound(root.id, Some(&plan.plan_path)),
            several => {
                let plans: Vec<_> = several.iter().map(|(plan, _)| *plan).collect();
                return ambiguous(&plans);
            }
        }
    }

    for ancestor in &ancestry {
        let covering = covering(ancestor);
        let plan = match covering.as_slice() {
            [] => continue,
            [plan] => *plan,
            several => return ambiguous(several),
        };
        // A named plan file that is this plan was answered above.
        let Some(given) = caller.plan_file else {
            return bound(ancestor.id, Some(&plan.plan_path));
        };
        if caller.reset_output {
            tracing::warn!(
                plan_id = %plan.plan_id,
                plan_path = %plan.plan_path,
                root = %ancestor.reference(),
                "Overriding a registered expansion plan via audited reset"
            );
            return bound(ancestor.id, Some(given));
        }
        return Ok(Err(refused(format!(
            "Task {} is bound to registered plan '{}' at '{}' on root {}; received conflicting \
             plan path '{given}'. Pass reset_output=true to reset the registered root output and \
             audit the override.",
            requested.reference(),
            plan.plan_id,
            plan.plan_path,
            ancestor.reference(),
        ))));
    }
    bound(requested.id, caller.plan_file)
}
