//! The chat runtime's calls into the hook pipeline's lifecycle port, at the web-chat lifecycle
//! moments Python fires through `_fire_lifecycle`. Each call runs under the runtime's trusted
//! session identity, only for an event web chat owns for that session's provider.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Map, Value};
use uuid::Uuid;

use crate::lifecycle::{
    LifecycleDecision, LifecycleEvent, LifecyclePass, LifecyclePort, LifecycleSession,
};
use crate::ws_config::{ChatMode, LiveConfig};
use crate::ws_heartbeat::ChatRuntime;
use crate::ws_turn::TurnIdentity;

/// How long one lifecycle evaluation may take before the port answers for the deadline. It is the
/// bound a CLI hook gets for the same door pass (ghook transport.rs `POST_TIMEOUT`), so a web-chat
/// hook never waits longer than the CLI's. ghook's longer permission-request bound covers an
/// answer hold, and a lifecycle evaluation holds for no answer. Python sets none
/// (_lifecycle.py:119-494; python-differences row 141).
pub(crate) const LIFECYCLE_DEADLINE: Duration = Duration::from_secs(30);
/// The block reason when a blocking BeforeAgent gives none (Python acp_session.py:115).
const BLOCKED_PROMPT: &str = "Prompt blocked by workflow";

/// The provider a live conversation runs; Claude when none is set.
pub(crate) fn live_provider(config: &LiveConfig) -> &str {
    config.provider.as_deref().unwrap_or("claude")
}

/// The runtime's lifecycle port bound to one live session.
pub(crate) struct LifecycleCall {
    port: Arc<dyn LifecyclePort>,
    session: LifecycleSession,
}

impl LifecycleCall {
    /// The call for `target` under its live `config`; `None` without a port or when the
    /// session id is not a UUID.
    pub(crate) fn new(
        port: Option<&Arc<dyn LifecyclePort>>,
        target: &TurnIdentity,
        config: &LiveConfig,
    ) -> Option<Self> {
        Self::for_mode(port?, target, live_provider(config), Some(config.mode))
    }

    /// The call for `target` in `mode`; `None` when the session id is not a UUID.
    pub(crate) fn for_mode(
        port: &Arc<dyn LifecyclePort>,
        target: &TurnIdentity,
        provider: &str,
        mode: Option<ChatMode>,
    ) -> Option<Self> {
        Some(Self {
            port: Arc::clone(port),
            session: LifecycleSession {
                session_id: Uuid::parse_str(&target.session_id).ok()?,
                project_id: Uuid::parse_str(&target.project_id).ok(),
                project_path: None,
                provider: provider.to_owned(),
                chat_mode: mode.map(|mode| mode.as_str().into()),
            },
        })
    }

    /// Evaluates `event` with `data`; `None` when web chat does not own the event for this
    /// session's provider.
    pub(crate) async fn evaluate(
        &self,
        event: LifecycleEvent,
        data: Value,
    ) -> Option<LifecyclePass> {
        if !event.is_owned_by_web_chat(&self.session) {
            return None;
        }
        let data = match data {
            Value::Object(data) => data,
            _ => Map::new(),
        };
        let deadline = Instant::now() + LIFECYCLE_DEADLINE;
        Some(
            self.port
                .evaluate(&self.session, event, data, deadline)
                .await,
        )
    }

    /// The provider label BeforeAgent reports as its source (Python `_web_chat_source`).
    pub(crate) fn source(&self) -> String {
        match self.session.provider.as_str() {
            provider @ ("droid" | "agy") => provider.to_owned(),
            provider => format!("{provider}_web_chat"),
        }
    }
}

/// The reason a pass blocks the prompt, if it does: a `Blocked` decision, or a response whose
/// decision is `block` or `deny` (Python acp_session.py:114-115).
pub(crate) fn blocked_reason(decision: &LifecycleDecision) -> Option<String> {
    match decision {
        LifecycleDecision::Blocked { reason } => Some((*reason).to_owned()),
        LifecycleDecision::Response(response)
            if matches!(
                response.get("decision").and_then(Value::as_str),
                Some("block" | "deny")
            ) =>
        {
            Some(
                response
                    .get("reason")
                    .and_then(Value::as_str)
                    .filter(|reason| !reason.is_empty())
                    .unwrap_or(BLOCKED_PROMPT)
                    .to_owned(),
            )
        }
        _ => None,
    }
}

impl ChatRuntime {
    /// The lifecycle port stored for this runtime.
    pub fn with_lifecycle(mut self, lifecycle: Arc<dyn LifecyclePort>) -> Self {
        self.lifecycle = Some(lifecycle);
        self
    }

    /// The call for `target` under `config`, when the runtime has a port.
    pub(crate) fn lifecycle_call(
        &self,
        target: &TurnIdentity,
        config: &LiveConfig,
    ) -> Option<LifecycleCall> {
        LifecycleCall::new(self.lifecycle.as_ref(), target, config)
    }

    /// Evaluates `event` for the conversation's live session and discards the pass. Nothing
    /// is evaluated when the conversation has no live session (Python fires only for a
    /// session it holds).
    pub(crate) async fn notify_lifecycle(
        &self,
        target: &TurnIdentity,
        event: LifecycleEvent,
        data: Value,
    ) {
        let Some(config) = self.live_configuration(&target.conversation_id) else {
            return;
        };
        if let Some(call) = self.lifecycle_call(target, &config) {
            call.evaluate(event, data).await;
        }
    }
}
