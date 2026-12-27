//! Logs the event type and age for queued hooks that leave the inbox without running.
//! A below-floor SessionEnd also names its checked internal session, when available.

use gobby_ingress::{adapters::capabilities::logged_event_type, replay_decision::ReplayDecision};
use serde_json::{Map, Value};

use super::{CheckedSession, text};

pub(super) fn event_type(envelope: &Map<String, Value>) -> &'static str {
    let field = |key| text(envelope.get(key)).unwrap_or_default();
    logged_event_type(field("source"), field("hook_type"))
}

/// Logs a hook that left the inbox unrun: its session has gone past it, its tool decision came
/// too late, or its client is below the response floor.
pub(super) fn log_unrun(
    decision: &ReplayDecision,
    envelope: &Map<String, Value>,
    age: f64,
    session: Option<CheckedSession>,
) {
    let (event_type, age_s) = (event_type(envelope), age as u64);
    match (decision.disposition, decision.detail) {
        ("archived", _) => {
            tracing::warn!(target: "gobby.hooks", event_type, age_s, "queued hook archived as superseded");
        }
        ("unlink", "expired_tool_decision") => {
            tracing::warn!(target: "gobby.hooks", event_type, age_s, "queued tool decision dropped as expired");
        }
        ("below_floor", _) => {
            let session_id = session
                .filter(|_| event_type == "session_end")
                .map(|session| tracing::field::display(session.id));
            tracing::warn!(target: "gobby.hooks", event_type, age_s, session_id, "queued hook quarantined below the response floor");
        }
        _ => {}
    }
}

/// Logs one failed try to close the call of a superseded hook. The hook stays queued.
pub(super) fn log_unclosed(envelope: &Map<String, Value>, age: f64) {
    let (event_type, age_s) = (event_type(envelope), age as u64);
    tracing::warn!(target: "gobby.hooks", event_type, age_s, "archived hook could not close its call");
}
