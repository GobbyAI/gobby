//! Shared Codex lifecycle annotation.

use gobby_workflows::event::HookEvent;
use serde_json::{Map, Value};

pub fn annotate_codex_app_event(
    _event: &mut HookEvent,
    _method: &str,
    _params: &Map<String, Value>,
) {
}
