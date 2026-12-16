//! The two ledger dirty facts (hooks.py:716-745). They read the flat post-observer ledgers, so a
//! path recorded under another checkout stays dirty, as in Python. Only a delivery whose caller
//! lent trusted reads over an admitted checkout answers them; any other leaves both unknown.

use serde_json::{Map, Value};

use super::{HookEventType, LifecycleContext, PassProject, PassRunner, tool_identity};
use crate::engine::eval_context::TaskProjection;
use crate::engine::facts::session_dirty_file_set;
use crate::engine::observers::shell_command;

const DIRTY: &str = "has_dirty_files";
const TARGET_DIRTY: &str = "has_target_task_dirty_files";

/// A session, an admitted project and lent reads over a nonempty checkout path. Reads nothing.
pub(super) fn anchored(context: &LifecycleContext<'_>, pass: &dyn PassRunner) -> bool {
    context.session_id.is_some()
        && matches!(context.project, PassProject::Project(_))
        && pass.fact_reads().is_some_and(|(_, path)| path.is_some())
}

/// Write both facts for `data`, replacing any earlier answer.
pub(super) fn write(
    context: &LifecycleContext<'_>,
    anchored: bool,
    data: &Map<String, Value>,
    variables: &Map<String, Value>,
    target: TaskProjection,
    facts: &mut Map<String, Value>,
) {
    facts.remove(DIRTY);
    facts.remove(TARGET_DIRTY);
    let event = context.event.event_type;
    if !anchored || (event == HookEventType::AfterTool && may_reconcile(data)) {
        return;
    }
    // hooks.py:517-521: close_task verifies its own paths inside the close.
    if event == HookEventType::BeforeTool
        && matches!(
            tool_identity(data).as_str(),
            "close_task" | "gobby-tasks:close_task"
        )
    {
        facts.insert(DIRTY.into(), false.into());
        facts.insert(TARGET_DIRTY.into(), false.into());
        return;
    }
    facts.insert(
        DIRTY.into(),
        (!session_dirty_file_set(variables).is_empty()).into(),
    );
    if let Some(dirty) = target.target_dirty() {
        facts.insert(TARGET_DIRTY.into(), dirty.into());
    }
}

/// A superset of `git_activity_detected` (ledger_reconcile.py:51-58), after which Python
/// releases clean ledger paths through git (hooks.py:716-737). Native has no such reconcile yet,
/// so those events keep both names unknown. The stash and outcome checks only narrow Python's
/// detector, so they are left out.
fn may_reconcile(data: &Map<String, Value>) -> bool {
    has_git_invocation(shell_command(data))
        || (data.get("mcp_server").and_then(Value::as_str) == Some("gobby-tasks")
            && matches!(
                data.get("mcp_tool").and_then(Value::as_str),
                Some("close_task" | "link_commit" | "auto_link_commits")
            ))
}

/// `(?:^|[\s;&|(`])git\b`, widened to any non-word character before `git` and to any non-ASCII
/// word character after it, so it matches wherever Python's pattern does.
fn has_git_invocation(command: &str) -> bool {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    command.match_indices("git").any(|(at, _)| {
        command[..at].chars().next_back().is_none_or(|c| !word(c))
            && command[at + 3..].chars().next().is_none_or(|c| !word(c))
    })
}
