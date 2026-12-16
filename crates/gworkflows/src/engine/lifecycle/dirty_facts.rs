//! The two ledger dirty facts (hooks.py:738-745). They read the flat ledgers after the observers
//! and the after-tool reconcile, so a path recorded under another checkout stays dirty, as in
//! Python. Only a delivery whose caller lent trusted reads over an admitted checkout answers
//! them; any other leaves both unknown.

use serde_json::{Map, Value};

use super::{HookEventType, LifecycleContext, PassProject, PassRunner, tool_identity};
use crate::engine::eval_context::TaskProjection;
use crate::engine::facts::session_dirty_file_set;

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
    if !anchored {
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
