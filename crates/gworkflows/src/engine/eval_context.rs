//! What the lifecycle prepares for a pass besides its variables (core.py:305-349): the rule
//! config switches, the session's project, the survey flag and the facts.

use std::borrow::Cow;
use std::time::Duration;

use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::agent_tools::inner_arguments;
use super::driver::{DriverError, PassProject};
use super::facts::{OwnershipInput, target_task_has_edits};
use super::lifecycle::{is_gobby_call_tool, tool_identity, truthy};
use super::native_driver::{LifecycleContext, PassRunner};
use super::observers::target_task_id_for_ref;
use super::selection::tool_input;
use crate::event::HookEventType;
use crate::normalize::pyre::py_strip;
use crate::normalize::tool_input_error;

/// The variable the feedback survey rules read (session_feedback_survey.py).
pub(super) const SURVEY_ACTIVE: &str = "_gobby_feedback_survey_active";

/// The names Python fills in the eval context for every pass (core.py:332-348 and :396-399,
/// hooks.py:739-745). Only a fact answers for one of them. Without it the name is unknown, so a
/// blocking rule that reads it blocks, whatever variable is stored or written under the name.
const FACT_NAMES: [&str; 21] = [
    "_active_coordination_wait_count",
    "_has_active_agent_wait",
    "_has_active_coordination_wait",
    "_has_durable_stop_wait",
    "base_merge_git_step",
    "base_merge_write",
    "commit_has_reviewable_paths",
    "commit_records_only_plan_paths",
    "foreign_dirty_edit_conflict",
    "foreign_landing_merge",
    "foreign_staged_commit_conflict",
    "found_work_shirk",
    "found_work_shirk_confirmed",
    "has_dirty_files",
    "has_target_task_dirty_files",
    "session_owned_reviewable_paths",
    TARGET_TASK_EDITS,
    "terminal_validation_failure",
    "terminal_validation_failure_commands",
    "unclaimed_found_work",
    "unclaimed_found_work_tasks",
];

pub(super) fn is_fact_name(name: &str) -> bool {
    FACT_NAMES.contains(&name)
}

pub(super) const TARGET_TASK_EDITS: &str = "target_task_has_edits";
pub(super) const TARGET_TASK_COMMITS: &str = "target_task_has_commits";

/// Detached passes use these defaults when no lifecycle projection is supplied.
pub(super) const TASK_VARIABLE_DEFAULTS: [(&str, bool); 2] =
    [(TARGET_TASK_COMMITS, false), (TARGET_TASK_EDITS, true)];

#[derive(Clone, Copy)]
struct TaskCommitAnswer {
    project: Uuid,
    task: Uuid,
    linked: bool,
}

#[derive(Clone, Copy)]
pub(super) struct TaskProjection {
    edits: bool,
    commits: Option<TaskCommitAnswer>,
    /// Whether the selected task's ledger holds a path (hooks.py:742-745); None when
    /// the target is unverified.
    dirty: Option<bool>,
}

enum TaskTarget {
    Unverified,
    Selected(Option<String>),
}

impl TaskProjection {
    pub(super) fn write_facts(self, facts: &mut Map<String, Value>) {
        facts.insert(TARGET_TASK_EDITS.into(), self.edits.into());
        facts.insert(
            TARGET_TASK_COMMITS.into(),
            self.commits.is_some_and(|answer| answer.linked).into(),
        );
    }

    pub(super) fn target_dirty(self) -> Option<bool> {
        self.dirty
    }
}

/// Compute the two delivery-local task answers from the post-observer ledger.
pub(super) async fn project_target_task(
    context: &LifecycleContext<'_>,
    pass: &mut dyn PassRunner,
    data: &Map<String, Value>,
    variables: &Map<String, Value>,
    previous: Option<TaskProjection>,
) -> Result<TaskProjection, DriverError> {
    let TaskTarget::Selected(target) = target_task_id(data, variables) else {
        return Ok(TaskProjection {
            edits: true,
            commits: None,
            dirty: None,
        });
    };
    let edits = target_task_has_edits(variables, target.as_deref());
    // task_edited_files already keeps only truthy paths, so bool(task_edited_file_set(...))
    // (hooks.py:742-745) equals target_task_has_edits.
    let dirty = Some(edits);
    let commits = if edits
        && context.event.event_type == HookEventType::BeforeTool
        && let PassProject::Project(project) = context.project
        && is_task_lifecycle_tool(data)
        && let Some(task) = target.and_then(|id| Uuid::parse_str(&id).ok())
    {
        let answer = previous
            .and_then(|projection| projection.commits)
            .filter(|answer| answer.project == project && answer.task == task);
        match answer {
            Some(answer) => Some(answer),
            None => Some(TaskCommitAnswer {
                project,
                task,
                linked: pass.task_commits(task).await?.unwrap_or(false),
            }),
        }
    } else {
        None
    };
    Ok(TaskProjection {
        edits,
        commits,
        dirty,
    })
}

fn is_task_lifecycle_tool(data: &Map<String, Value>) -> bool {
    matches!(
        tool_identity(data).as_str(),
        "gobby-tasks:close_task" | "gobby-tasks:de_escalate_task"
    )
}

fn wrapper_identity_matches(data: &Map<String, Value>, input: &Map<String, Value>) -> bool {
    // A rewrite can replace the inner target while the normalized outer identity still
    // describes the original call. Both must agree before the target can carry authority.
    [("server_name", "mcp_server"), ("tool_name", "mcp_tool")]
        .into_iter()
        .all(|(inner, outer)| {
            let value = input
                .get(inner)
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty());
            value.is_some() && value == data.get(outer).and_then(Value::as_str)
        })
}

fn target_task_id(data: &Map<String, Value>, variables: &Map<String, Value>) -> TaskTarget {
    let name = data
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let wrapped = is_gobby_call_tool(name);
    let input = tool_input(data).filter(|_| tool_input_error(data).is_none());
    let Some(input) = input else {
        return if wrapped {
            TaskTarget::Unverified
        } else {
            TaskTarget::Selected(None)
        };
    };
    let arguments = if wrapped {
        if !wrapper_identity_matches(data, input) {
            return TaskTarget::Unverified;
        }
        let Ok(Some(arguments)) = inner_arguments(input) else {
            return TaskTarget::Unverified;
        };
        arguments
    } else {
        Cow::Borrowed(input)
    };
    let task_ref = arguments.get("task_id");
    if wrapped
        && is_task_lifecycle_tool(data)
        && !task_ref.is_some_and(|reference| {
            reference.is_u64()
                || reference
                    .as_str()
                    .is_some_and(|text| !text.trim().is_empty())
        })
    {
        return TaskTarget::Unverified;
    }
    TaskTarget::Selected(
        task_ref.and_then(|reference| target_task_id_for_ref(variables, reference)),
    )
}

/// Which sessions get the session feedback survey (session_feedback_survey.py:15-35).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SurveyScope {
    /// Only the project named `gobby`.
    #[default]
    Gobby,
    All,
    Off,
}

impl SurveyScope {
    fn from_value(value: &Value) -> Self {
        let Some(scope) = value.as_str() else {
            return Self::Off;
        };
        match py_strip(scope).to_lowercase().as_str() {
            "" | "gobby" => Self::Gobby,
            "all" => Self::All,
            _ => Self::Off,
        }
    }

    pub(super) fn is_active(self, project: Option<&Value>) -> bool {
        match self {
            Self::All => true,
            Self::Off => false,
            Self::Gobby => {
                project
                    .and_then(|project| project.get("name"))
                    .and_then(Value::as_str)
                    == Some("gobby")
            }
        }
    }
}

/// The config values one event reads. The default is the engine's own (core.py:100-108).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuleConfig {
    pub enforcement_enabled: bool,
    pub aggregate_blocks: bool,
    pub survey: SurveyScope,
    pub release_bounds: ReleaseBounds,
    /// How many worktree roots the driver keeps (`workflow.checkout_root_cache_max_entries`).
    pub checkout_root_cache_max_entries: usize,
    /// Time the hook door keeps free at the end of the hook's budget so a required rule call
    /// that runs out of time still blocks (`hooks.blocking_call_reserve`). Python declares
    /// the key (hooks.py:83) and never reads it.
    pub blocking_call_reserve: Duration,
}

/// `hooks.blocking_call_reserve`'s default: chosen, not measured.
pub const DEFAULT_BLOCKING_CALL_RESERVE: Duration = Duration::from_secs(2);

impl Default for RuleConfig {
    fn default() -> Self {
        Self {
            enforcement_enabled: true,
            aggregate_blocks: true,
            survey: SurveyScope::default(),
            release_bounds: ReleaseBounds::default(),
            checkout_root_cache_max_entries: 1024,
            blocking_call_reserve: DEFAULT_BLOCKING_CALL_RESERVE,
        }
    }
}

impl RuleConfig {
    /// Read the switches from the active config values. Only a literal `false` turns one off.
    /// A release bound or the root cache bound that is not a positive integer keeps its default.
    pub fn from_values(values: &Map<String, Value>) -> Self {
        let on = |key: &str| values.get(key) != Some(&Value::Bool(false));
        let positive = |key: &str| {
            values
                .get(key)
                .and_then(Value::as_u64)
                .filter(|value| *value > 0)
        };
        let defaults = Self::default();
        let bounds = defaults.release_bounds;
        Self {
            enforcement_enabled: on("rules.enforcement_enabled"),
            aggregate_blocks: on("rules.aggregate_blocks"),
            survey: values
                .get("session_feedback.survey")
                .map_or_else(SurveyScope::default, SurveyScope::from_value),
            release_bounds: ReleaseBounds {
                lock_ms: positive("workflow.ownership_release_lock_timeout_ms")
                    .unwrap_or(bounds.lock_ms),
                statement_ms: positive("workflow.ownership_release_statement_timeout_ms")
                    .unwrap_or(bounds.statement_ms),
            },
            checkout_root_cache_max_entries: positive("workflow.checkout_root_cache_max_entries")
                .map_or(defaults.checkout_root_cache_max_entries, |entries| {
                    usize::try_from(entries).unwrap_or(usize::MAX)
                }),
            blocking_call_reserve: blocking_call_reserve(values),
        }
    }
}

/// The reserve in seconds. Config validation refuses a negative or non-number value at write
/// (the candidate schema's `ge=0`); one that reaches here anyway keeps the default and is
/// logged, so the reserve is never negative and never a panic. A valid reserve too large for a
/// `Duration` saturates, so it leaves no time and no effect starts: it fails closed.
fn blocking_call_reserve(values: &Map<String, Value>) -> Duration {
    const KEY: &str = "hooks.blocking_call_reserve";
    let Some(value) = values.get(KEY) else {
        return DEFAULT_BLOCKING_CALL_RESERVE;
    };
    let read = value
        .as_f64()
        .ok_or_else(|| "not a number".to_string())
        .and_then(|seconds| match Duration::try_from_secs_f64(seconds) {
            Err(_) if seconds > 0.0 => Ok(Duration::MAX),
            read => read.map_err(|e| e.to_string()),
        });
    read.unwrap_or_else(|reason| {
        tracing::warn!("{KEY} {value} is refused ({reason}); the 2 s default stands");
        DEFAULT_BLOCKING_CALL_RESERVE
    })
}

/// The lock and statement timeouts of one clean-ledger release transaction, in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReleaseBounds {
    pub lock_ms: u64,
    pub statement_ms: u64,
}

impl Default for ReleaseBounds {
    fn default() -> Self {
        Self {
            lock_ms: 1000,
            statement_ms: 5000,
        }
    }
}

/// A project row and this machine's checkout root, when it has one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectRecord {
    pub name: String,
    pub root: Option<String>,
}

/// The `project` value to store, or none when the stored one stands (templating.py:105-113,
/// :146-211). Only an admitted project is read. A read past the deadline ends the event; any
/// other failed read leaves the project as it was.
pub(super) async fn resolve_project(
    context: &LifecycleContext<'_>,
    pass: &mut dyn PassRunner,
    data: &Map<String, Value>,
    stored: Option<&Value>,
) -> Result<Option<Value>, DriverError> {
    let PassProject::Project(project_id) = context.project else {
        return Ok(None);
    };
    let stored = stored.and_then(Value::as_object);
    if stored.is_some_and(|project| {
        truthy(project.get("path")) && project.get("id").and_then(Value::as_str) != Some("unknown")
    }) {
        return Ok(None);
    }
    let mut project = stored.cloned().unwrap_or_default();
    for (key, default) in [("name", "Unknown"), ("id", "unknown"), ("path", "")] {
        project.entry(key).or_insert_with(|| default.into());
    }
    match pass.project().await {
        Ok(Some(record)) => {
            project.insert("name".into(), record.name.into());
            project.insert("id".into(), project_id.to_string().into());
            if let Some(root) = record.root {
                project.insert("path".into(), root.into());
            }
        }
        Ok(None) => {}
        Err(DriverError::DeadlineExceeded) => return Err(DriverError::DeadlineExceeded),
        Err(error) => tracing::warn!("Storage failure resolving the event's project: {error:?}"),
    }
    if !truthy(project.get("path")) {
        let cwd = match context.event.cwd.as_deref() {
            Some(cwd) if !cwd.is_empty() => Some(Value::from(cwd)),
            _ => data.get("cwd").filter(|cwd| truthy(Some(cwd))).cloned(),
        };
        if let Some(cwd) = cwd {
            project.insert("path".into(), cwd);
        }
    }
    Ok(Some(Value::Object(project)))
}

/// The facts of one event. The two base-merge values are the driver's own answers. Every other
/// value is Python's default (core.py:332-348), supplied only where it is the stricter answer or
/// Python computes nothing on this event. The rest stay absent until their producers are ported.
pub(super) fn facts(context: &LifecycleContext<'_>) -> Map<String, Value> {
    let event = context.event.event_type;
    let mut facts = Map::from_iter(
        [
            ("base_merge_git_step", json!(context.base_merge_git_step)),
            ("base_merge_write", json!(context.base_merge_write)),
            ("commit_has_reviewable_paths", json!(true)),
            ("commit_records_only_plan_paths", json!(false)),
            ("foreign_landing_merge", json!(false)),
            ("session_owned_reviewable_paths", Value::Null),
        ]
        .map(|(name, value)| (name.to_owned(), value)),
    );
    // hooks.py:605-620.
    if event != HookEventType::BeforeTool {
        for name in [
            "foreign_dirty_edit_conflict",
            "foreign_staged_commit_conflict",
        ] {
            facts.insert(name.into(), json!(""));
        }
    }
    // A Stop with a bound session leaves these facts to its analyzers.
    if event != HookEventType::Stop || context.session_id.is_none() {
        for (name, value) in [
            ("found_work_shirk", json!(false)),
            ("found_work_shirk_confirmed", json!(false)),
            ("terminal_validation_failure", json!(false)),
            ("terminal_validation_failure_commands", json!([])),
            ("unclaimed_found_work", json!(false)),
            ("unclaimed_found_work_tasks", json!([])),
        ] {
            facts.insert(name.into(), value);
        }
    }
    facts
}

const DIRTY_EDIT: &str = "foreign_dirty_edit_conflict";
const STAGED_COMMIT: &str = "foreign_staged_commit_conflict";

/// hooks.py:581-620: the two before-tool ownership facts, which Python builds before the
/// observers run (hooks.py:687) and before any rule matching or enforcement. Python's gates
/// (session, project, project path) answer "" first; with them open and no host lent, both
/// names stay unknown. The clean-ledger releases both inspections found are applied in one call
/// here, and a failed release is logged and passed over (commit_guard.py:731-754).
pub(super) async fn ownership_facts(
    context: &LifecycleContext<'_>,
    pass: &mut dyn PassRunner,
    data: &Map<String, Value>,
) -> Map<String, Value> {
    let mut facts = Map::new();
    if context.event.event_type != HookEventType::BeforeTool {
        return facts;
    }
    let blank =
        || Map::from_iter([DIRTY_EDIT, STAGED_COMMIT].map(|name| (name.to_owned(), json!(""))));
    let (Some(session_id), PassProject::Project(project_id)) =
        (context.session_id, context.project)
    else {
        return blank();
    };
    let Some(host) = pass.ownership().await else {
        // Inapplicable checks have no conflict. Applicable checks need checkout evidence.
        if !super::facts::is_named_write(data) {
            facts.insert(DIRTY_EDIT.into(), json!(""));
        }
        if !super::facts::is_shell_call(data) {
            facts.insert(STAGED_COMMIT.into(), json!(""));
        }
        return facts;
    };
    let Some(project_path) = host.project_path.as_deref().filter(|path| !path.is_empty()) else {
        return blank();
    };
    let (session_id, project_id) = (session_id.to_string(), project_id.to_string());
    let execution_id = match data.get("verification_execution_id") {
        Some(Value::String(id)) if !id.is_empty() => Some(id.as_str()),
        _ => context.event.lifecycle.request_id.as_deref(),
    };
    let found = super::facts::ownership_facts(
        host.reads,
        OwnershipInput {
            session_id: &session_id,
            project_id: &project_id,
            project_path,
            cwd: host.tool_cwd.as_deref(),
            execution_id,
            data,
            variables: context.variables,
        },
    )
    .await;
    facts.insert(DIRTY_EDIT.into(), found.dirty_edit.into());
    facts.insert(STAGED_COMMIT.into(), found.staged_commit.into());
    if !found.releases.is_empty()
        && let Err(error) = pass.release_clean_ledger(&found.releases).await
    {
        // commit_guard.py:750-754 logs the same failure at warning level.
        tracing::warn!("Could not release stale clean ledger entries: {error:?}");
    }
    facts
}
