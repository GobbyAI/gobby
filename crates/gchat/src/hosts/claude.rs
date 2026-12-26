//! Runs Claude Code as the provider of a web chat.
use std::sync::Arc;

use gobby_core::route_family::BoxFut;
use uuid::Uuid;

use super::launch::ProviderLaunch;
use super::state::Callbacks;
use super::{ProviderHost, StopOutcome};
use crate::turn_output::TurnStreamError;
use crate::ws_config::LiveConfig;
use crate::ws_turn::{TurnCompletion, TurnIdentity, TurnOutput, TurnRequest, TurnSession};

mod context;
mod delivery;
mod events;
pub mod ports;
#[cfg(all(test, unix))]
mod tests;

use ports::ClaudePort;

/// Stands in for `Host` where the daemon has no Claude port yet.
pub(super) struct Unavailable;
impl ProviderHost for Unavailable {}

pub struct Host {
    _port: Arc<dyn ClaudePort>,
}

impl Host {
    pub fn new(port: Arc<dyn ClaudePort>) -> Self {
        Self { _port: port }
    }
}

impl ProviderHost for Host {
    fn start<'a>(
        &'a self,
        request: &'a TurnRequest,
        launch: ProviderLaunch,
    ) -> BoxFut<'a, Result<TurnSession, String>> {
        Box::pin(async move {
            Ok(TurnSession {
                config: LiveConfig {
                    mode: launch.permission_mode,
                    provider: Some("claude".into()),
                    workspace_generation: launch.workspace_generation,
                    ..request.live_config.clone().unwrap_or_default()
                },
                message_id: request
                    .message_id
                    .clone()
                    .unwrap_or_else(|| Uuid::new_v4().to_string()),
                session_ref: launch.session_ref.unwrap_or_default(),
                current_branch: None,
                worktree_path: None,
                plan_auto_switch: true,
                available_commands: None,
            })
        })
    }

    fn stream<'a>(
        &'a self,
        _request: &'a TurnRequest,
        _output: &'a mut TurnOutput<'_>,
        _callbacks: Callbacks,
    ) -> BoxFut<'a, Result<TurnCompletion, TurnStreamError>> {
        Box::pin(async {
            Ok(TurnCompletion {
                sdk_session_id: String::new(),
                tool_calls_count: 0,
                usage: None,
                context_window: None,
                duration_ms: None,
            })
        })
    }

    fn interrupt<'a>(&'a self, _target: &'a TurnIdentity) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    fn switch_model<'a>(
        &'a self,
        _target: &'a TurnIdentity,
        _model: &'a str,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    fn stop<'a>(&'a self, _target: &'a TurnIdentity) -> BoxFut<'a, Result<StopOutcome, String>> {
        Box::pin(async { Ok(StopOutcome::AlreadyGone) })
    }
}
