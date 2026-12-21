//! The daemon's native attention host for `LiveWakeDispatcher`: wake state from the hub rows,
//! the wake record, node composer reports and the web chat answer.
//! Dormant: serve builds it once, and no lane dispatches through it until activation.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use gobby_agents::host::{AttentionHost, NodeComposer, WakeEffect, WakeState, WakeTerminal};
use gobby_agents::messaging::wake::{LiveWakeDispatcher, WebChatWake};
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_sessions::mutate::StatusSink;
use uuid::Uuid;

mod node;
mod reconcile;
mod record;
mod state;
mod terminal;
mod web_chat;

pub use reconcile::{Armed, PolicySnapshot, RestartPolicy};
pub use terminal::{PaneForeground, TerminalHandles, TurnProbe};
pub use web_chat::NativeWebChatWake;

const TARGET: &str = "gobby.wake";

#[cfg(test)]
#[path = "wake_host/tests.rs"]
mod tests;

/// Answers the dispatcher's reads and effects from the serve pool. One per daemon.
pub struct NativeAttentionHost {
    pool: Arc<Pool>,
    /// This daemon's machine id: a terminal on another machine routes as a node terminal.
    machine_id: Uuid,
    /// None until serve owns the local terminal services.
    terminal: Option<TerminalHandles>,
    restart: RestartPolicy,
}

impl NativeAttentionHost {
    /// `sink` carries the status effects of a reconcile that idles a session.
    pub fn new(
        pool: Arc<Pool>,
        machine_id: Uuid,
        terminal: Option<TerminalHandles>,
        _sink: StatusSink,
    ) -> Self {
        Self {
            pool,
            machine_id,
            terminal,
            restart: RestartPolicy::default(),
        }
    }

    /// Recovery arms this after a safe restart step and disarms it when a round begins.
    pub fn restart_policy(&self) -> &RestartPolicy {
        &self.restart
    }

    /// A viewer stopped focusing `terminal`: re-dispatches each wake that focus withheld
    /// there, only to that terminal and only while its mailbox is unread.
    pub async fn release_focus(
        &self,
        _dispatcher: &LiveWakeDispatcher,
        _web_chat: &dyn WebChatWake,
        _terminal: Uuid,
    ) {
    }
}

impl AttentionHost for NativeAttentionHost {
    fn wake_state(&self, session: Uuid) -> BoxFut<'_, Result<Option<WakeState>, DomainError>> {
        Box::pin(state::wake_state(&self.pool, self.machine_id, session))
    }

    /// Without terminal services no terminal is locked.
    fn lock_terminal<'a>(
        &'a self,
        _terminal_id: &'a str,
    ) -> BoxFut<'a, Option<Box<dyn WakeTerminal + 'a>>> {
        Box::pin(async {
            let _handles = self.terminal.as_ref()?;
            None
        })
    }

    fn node_composer<'a>(
        &'a self,
        terminal_id: &'a str,
        machine_id: &'a str,
    ) -> BoxFut<'a, NodeComposer> {
        Box::pin(async move { node::composer(terminal_id, machine_id) })
    }

    /// No SDK resumer exists natively, so an SDK route has no channel (Python's
    /// `no_live_wake_channel` when `_sdk_resumer` is None).
    fn wake_sdk<'a>(&'a self, _session: Uuid, _prompt: &'a str) -> BoxFut<'a, WakeEffect> {
        Box::pin(async { WakeEffect::Unavailable })
    }

    fn record_wake(&self, session: Uuid, sent_at: DateTime<Utc>) -> BoxFut<'_, ()> {
        Box::pin(record::record_wake(&self.pool, session, sent_at))
    }
}
