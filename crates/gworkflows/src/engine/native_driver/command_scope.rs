//! The configured command host and per-delivery command scope.

use std::sync::Arc;
use std::time::Instant;

use uuid::Uuid;

use super::NativeRuleDriver;
use crate::engine::external_commands::{BackgroundCommands, RunCommandHost, RunCommandScope};
use crate::event::HookEvent;

pub(super) struct CommandHost {
    host: Arc<dyn RunCommandHost>,
    background: Arc<BackgroundCommands>,
}

impl<S, T> NativeRuleDriver<S, T> {
    /// Bind the command runner for admitted native hook deliveries.
    pub fn with_run_commands(mut self, host: Arc<dyn RunCommandHost>) -> Self {
        self.command_host = Some(CommandHost {
            host,
            background: Arc::default(),
        });
        self
    }
}

impl CommandHost {
    pub(super) fn scope(
        &self,
        event: &HookEvent,
        session_id: Option<Uuid>,
        deadline: Instant,
        checkout: String,
    ) -> RunCommandScope {
        RunCommandScope {
            host: Arc::clone(&self.host),
            background: Arc::clone(&self.background),
            session_id: event.session_id.clone(),
            platform_session_id: session_id,
            blocking_deadline: Some(deadline),
            checkout: Some(checkout),
        }
    }
}
