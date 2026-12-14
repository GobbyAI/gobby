//! What the lifecycle prepares for a pass besides its variables (core.py:305-349): the rule
//! config switches, the session's project, the survey flag and the facts.

use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::driver::{DriverError, PassProject};
use super::facts::target_task_has_edits;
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

/// Detached and replay passes use these defaults until supplied with a target proof.
pub(super) const TASK_VARIABLE_DEFAULTS: [(&str, bool); 2] =
    [(TARGET_TASK_COMMITS, false), (TARGET_TASK_EDITS, true)];

/// Compute the two delivery-local task answers from the post-observer ledger.
pub(super) async fn project_target_task(
    context: &LifecycleContext<'_>,
    pass: &mut dyn PassRunner,
    data: &Map<String, Value>,
    variables: &Map<String, Value>,
    facts: &mut Map<String, Value>,
) -> Result<(), DriverError> {
    let target = task_ref(data).and_then(|task_ref| target_task_id_for_ref(variables, task_ref));
    let edits = target_task_has_edits(variables, target.as_deref());
    let commits = if edits
        && context.event.event_type == HookEventType::BeforeTool
        && matches!(context.project, PassProject::Project(_))
        && matches!(
            tool_identity(data).as_str(),
            "gobby-tasks:close_task" | "gobby-tasks:de_escalate_task"
        )
        && let Some(task) = target.and_then(|id| Uuid::parse_str(&id).ok())
    {
        pass.task_commits(task).await?.unwrap_or(false)
    } else {
        false
    };
    facts.insert(TARGET_TASK_EDITS.into(), edits.into());
    facts.insert(TARGET_TASK_COMMITS.into(), commits.into());
    Ok(())
}

fn task_ref(data: &Map<String, Value>) -> Option<&Value> {
    if tool_input_error(data).is_some() {
        return None;
    }
    let input = tool_input(data)?;
    let name = data
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let arguments = if is_gobby_call_tool(name) {
        input.get("arguments")?.as_object()?
    } else {
        input
    };
    arguments.get("task_id")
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
}

impl Default for RuleConfig {
    fn default() -> Self {
        Self {
            enforcement_enabled: true,
            aggregate_blocks: true,
            survey: SurveyScope::default(),
        }
    }
}

impl RuleConfig {
    /// Read the switches from the active config values. Only a literal `false` turns one off.
    pub fn from_values(values: &Map<String, Value>) -> Self {
        let on = |key: &str| values.get(key) != Some(&Value::Bool(false));
        Self {
            enforcement_enabled: on("rules.enforcement_enabled"),
            aggregate_blocks: on("rules.aggregate_blocks"),
            survey: values
                .get("session_feedback.survey")
                .map_or_else(SurveyScope::default, SurveyScope::from_value),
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
    // hooks.py:75-77 and :745-811.
    if !matches!(event, HookEventType::AfterAgent | HookEventType::Stop) {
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
