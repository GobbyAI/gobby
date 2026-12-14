//! Turn-prompt capture (workflows/found_work_gate.py:172-183).

use serde_json::{Map, Value};

use super::ObserverResult;
use crate::event::{HookEvent, HookEventType};
use crate::normalize::pyre::py_strip;

/// The keys tried in order for the turn's prompt (:178).
const PROMPT_KEYS: [&str; 3] = ["prompt_text", "prompt", "user_prompt"];

/// Writes the first non-blank prompt string, stripped, and resets the found-work turn flags.
/// The dispatcher runs the capture on the turn start only (observer_dispatch.py:24-26, :168-169).
pub(super) fn observe(event: &HookEvent) -> ObserverResult {
    if event.event_type != HookEventType::BeforeAgent {
        return ObserverResult::Unchanged;
    }
    let prompt = PROMPT_KEYS
        .iter()
        .filter_map(|key| event.data.get(*key).and_then(Value::as_str))
        .map(py_strip)
        .find(|prompt| !prompt.is_empty())
        .unwrap_or_default();
    ObserverResult::Changed(Map::from_iter([
        ("_current_user_prompt".into(), Value::from(prompt)),
        ("_found_work_owner_handoff_turn".into(), Value::Bool(false)),
        ("_found_work_fix_commit_turn".into(), Value::Bool(false)),
    ]))
}
