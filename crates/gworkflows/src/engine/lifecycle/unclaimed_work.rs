//! Pending found work for an admitted turn end (workflows/hooks.py:774-795).

use std::collections::BTreeSet;

use serde_json::{Map, Value, json};

use super::{HookEventType, LifecycleContext, PassRunner, State};
use crate::engine::facts::unclaimed_found_work::{USER_DEFERRAL, unclaimed_found_work};

const ARMED_AT: &str = "_found_work_gate_armed_at";
const DEFERRED: &str = "_found_work_deferred_tasks";
const PROMPT: &str = "_current_user_prompt";

/// Read the open refs from the post-observer state and latch them when the active prompt
/// defers them. Python does this before the rule pass, so it holds when no pass runs. `None`
/// on an unbound or unlent turn end leaves both facts unknown; other events keep their
/// defaults and read nothing.
pub(super) async fn observe(
    context: &LifecycleContext<'_>,
    pass: &mut dyn PassRunner,
    state: &mut State,
) -> Option<Vec<String>> {
    if !matches!(
        context.event.event_type,
        HookEventType::AfterAgent | HookEventType::Stop
    ) {
        return None;
    }
    let (Some(session_id), Some(host)) = (context.session_id, pass.stop_analysis_host()) else {
        return None;
    };
    let mut deferred: BTreeSet<String> = state
        .get(DEFERRED)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    let armed_at = state.get(ARMED_AT).cloned().unwrap_or(Value::Null);
    // hooks.py reads without the prompt, then latches on it below.
    let mut tasks = unclaimed_found_work(
        host.reads,
        &session_id.to_string(),
        &armed_at,
        "",
        &deferred,
    )
    .await;
    let prompt = state.get(PROMPT).and_then(Value::as_str).unwrap_or("");
    if !tasks.is_empty() && USER_DEFERRAL.is_match(prompt) {
        // The latch keeps the refs open at the deferral; a later prompt cannot revoke it.
        deferred.extend(tasks.drain(..));
        state.set(DEFERRED, json!(deferred));
    }
    Some(tasks)
}

pub(super) fn write_facts(tasks: Option<Vec<String>>, facts: &mut Map<String, Value>) {
    if let Some(tasks) = tasks {
        facts.insert("unclaimed_found_work".into(), json!(!tasks.is_empty()));
        facts.insert("unclaimed_found_work_tasks".into(), json!(tasks));
    }
}
