//! Dormant summary scheduling at the admitted hook handler boundary.

use gobby_sessions::{
    SessionServices, hook_rows::HookMutationScope, hook_summary::HookSummaryOutcome,
};
use gobby_workflows::event::{HookEvent, HookEventType};
use serde_json::Value;
use tokio::task::JoinHandle;
use uuid::Uuid;

/// Schedule a boundary summary without delaying the hook response.
///
/// The caller supplies the session ID after binding and derives the scope
/// from the admitted delivery. Sessions revalidates that scope before reading
/// the transcript, calling the model, or writing the summary.
pub fn schedule_hook_summary(
    sessions: &SessionServices,
    event: &HookEvent,
    verified_session_id: Uuid,
    scope: HookMutationScope,
) -> Option<JoinHandle<HookSummaryOutcome>> {
    let should_summarize = match event.event_type {
        HookEventType::PreCompact => true,
        HookEventType::BeforeAgent => event
            .data
            .get("prompt")
            .and_then(Value::as_str)
            .is_some_and(|prompt| {
                let command = prompt.trim();
                command.eq_ignore_ascii_case("/clear") || command.eq_ignore_ascii_case("/exit")
            }),
        _ => false,
    };
    if !should_summarize {
        return None;
    }
    let sessions = sessions.clone();
    Some(tokio::spawn(async move {
        sessions
            .generate_hook_summary(verified_session_id, scope)
            .await
    }))
}
