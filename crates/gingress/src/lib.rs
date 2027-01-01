pub mod adapter_execution;
pub mod adapters;
pub mod cwd_marker_checkout;
pub mod envelope;
mod execute;
pub use execute::{AdmissionCutoff, SessionAdmission, SessionSlot, adapter_timeout};
pub mod family;
pub mod handlers;
mod hook_responses;
pub mod inbox;
pub mod integrations;
pub mod maintenance;
pub mod node_hooks;
pub mod pending_tool_context;
pub mod pipeline;
pub mod project;
pub mod project_checkouts;
pub mod receipt_delivery;
mod receipt_retirement;
pub mod receipt_settlement;
pub mod receipt_store;
pub mod replay_decision;
pub mod seams;
pub mod sessions;
pub mod thread_credential;
pub mod webhooks;

pub use execute::{Door, REPLAYED_HOLD_REASON, Replay, ReplayOutcome};
pub use hook_responses::encodes_denial;
pub use thread_credential::{ExchangeThreadCredential, ThreadCredentialExchange};

/// Keep a request identifier useful in logs without copying an entire hook field.
fn log_identifier(value: &str) -> &str {
    const MAX_CHARS: usize = 128;
    match value.char_indices().nth(MAX_CHARS) {
        Some((end, _)) => &value[..end],
        None => value,
    }
}
