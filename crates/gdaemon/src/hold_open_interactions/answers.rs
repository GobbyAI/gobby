//! The web chat's decision and reconnect hosts over the pending interaction store: each wraps
//! the chat runtime's own host and adds the tools the hook lane holds.
//!
//! Dormant: nothing builds either wrapper until the web chat hosts are activated.

use std::sync::{Arc, OnceLock};

use gobby_chat::ws_decisions::{
    ChatDecision, DecisionError, DecisionHost, DecisionOutcome, DecisionRequest, ToolDecision,
};
use gobby_chat::ws_heartbeat::caller_permits;
use gobby_chat::ws_reconnect::{ReconnectHost, ReconnectSnapshot};
use gobby_chat::ws_turn::TurnIdentity;
use gobby_core::admission::Caller;
use gobby_core::route_family::BoxFut;
use serde_json::Value;
use uuid::Uuid;

use super::PendingInteractionStore;
use super::startup::WebChatStart;

/// The process's web-chat start, filled once serve has composed it. The chat runtime and its
/// hosts are built first, because the start needs the runtime as its conversation lookup.
pub type StartSlot = Arc<OnceLock<Arc<WebChatStart>>>;

/// The store the start bound. `None` until the slot is filled and the start has succeeded, and
/// again once it has stopped.
fn bound_store(slot: &StartSlot) -> Option<Arc<PendingInteractionStore>> {
    Some(Arc::clone(&slot.get()?.bound()?.store))
}

/// Answers a held tool from the web chat.
pub struct StoredDecisions {
    inner: Arc<dyn DecisionHost>,
    start: StartSlot,
}

impl StoredDecisions {
    pub fn new(inner: Arc<dyn DecisionHost>, start: StartSlot) -> Self {
        Self { inner, start }
    }

    /// Settles the pending tool `tool_call_id` names, when it is the request's own session's and
    /// the caller may answer for it. Everything else is not pending here.
    async fn resolve_stored(
        &self,
        caller: &Caller,
        request: &DecisionRequest<'_>,
        tool_call_id: &str,
        decision: ToolDecision,
    ) -> Result<DecisionOutcome, DecisionError> {
        let ids = (
            tool_call_id.parse::<Uuid>(),
            request.session_id.parse::<Uuid>(),
            request.project_id.parse::<Uuid>(),
        );
        let (Ok(id), Ok(session), Ok(project)) = ids else {
            return Ok(DecisionOutcome::NotPending);
        };
        if !caller_permits(caller, Some(request.project_id), Some(request.session_id)) {
            return Ok(DecisionOutcome::NotPending);
        }
        let Some(store) = bound_store(&self.start) else {
            return Ok(DecisionOutcome::NotPending);
        };
        let word = match decision {
            ToolDecision::Approve => "approve",
            ToolDecision::ApproveAlways => "approve_always",
            ToolDecision::Reject => "reject",
        };
        match store.resolve_tool(id, word, session, project).await {
            Ok(true) => Ok(DecisionOutcome::Quiet),
            Ok(false) => Ok(DecisionOutcome::NotPending),
            Err(_) => {
                // The error is left out: its text can name the hub's address.
                tracing::warn!(interaction_id = %id, "a held tool's answer could not be stored");
                Err(DecisionError {
                    code: "DECISION_NOT_STORED",
                    message: "The tool decision could not be stored".into(),
                })
            }
        }
    }
}

impl DecisionHost for StoredDecisions {
    fn resolve<'a>(
        &'a self,
        caller: &'a Caller,
        request: DecisionRequest<'a>,
    ) -> BoxFut<'a, Result<DecisionOutcome, DecisionError>> {
        Box::pin(async move {
            let outcome = self.inner.resolve(caller, request).await?;
            match (&outcome, request.decision) {
                (
                    DecisionOutcome::NotPending,
                    ChatDecision::Tool {
                        tool_call_id,
                        decision,
                    },
                ) => {
                    self.resolve_stored(caller, &request, tool_call_id, decision)
                        .await
                }
                _ => Ok(outcome),
            }
        })
    }
}

/// Shows what a session still holds open to a client that reconnects.
pub struct StoredReconnect {
    inner: Arc<dyn ReconnectHost>,
    start: StartSlot,
}

impl StoredReconnect {
    pub fn new(inner: Arc<dyn ReconnectHost>, start: StartSlot) -> Self {
        Self { inner, start }
    }

    /// The target session's pending rows; none while no store is bound or when the read fails.
    async fn stored(&self, target: &TurnIdentity) -> Vec<Value> {
        let (Ok(session), Ok(project)) = (
            target.session_id.parse::<Uuid>(),
            target.project_id.parse::<Uuid>(),
        ) else {
            return Vec::new();
        };
        let Some(store) = bound_store(&self.start) else {
            return Vec::new();
        };
        match store.rebroadcast(session, project).await {
            Ok(rows) => rows.into_iter().map(Value::Object).collect(),
            Err(_) => {
                // The error is left out: its text can name the hub's address.
                tracing::warn!(session_id = %session, "held interactions could not be replayed");
                Vec::new()
            }
        }
    }
}

impl ReconnectHost for StoredReconnect {
    fn pending<'a>(&'a self, target: &'a TurnIdentity) -> BoxFut<'a, Option<ReconnectSnapshot>> {
        Box::pin(async move {
            let live = self.inner.pending(target).await;
            let stored = self.stored(target).await;
            if stored.is_empty() {
                return live;
            }
            let mut snapshot = live
                .filter(|live| live.target == *target)
                .unwrap_or_else(|| ReconnectSnapshot {
                    target: target.clone(),
                    plan: None,
                    interactions: Vec::new(),
                });
            // One frame per interaction: the chat runtime's own item wins.
            for row in stored {
                let id = &row["interaction_id"];
                if !snapshot
                    .interactions
                    .iter()
                    .any(|live| live["interaction_id"] == *id)
                {
                    snapshot.interactions.push(row);
                }
            }
            Some(snapshot)
        })
    }
}
