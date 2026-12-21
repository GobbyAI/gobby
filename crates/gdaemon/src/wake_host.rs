//! The daemon's native attention host for `LiveWakeDispatcher`: wake state from the hub rows,
//! the wake record, node composer reports and the web chat answer.
//! Dormant: serve builds it once, and no lane dispatches through it until activation.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use gobby_agents::host::{AttentionHost, NodeComposer, WakeEffect, WakeState, WakeTerminal};
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use uuid::Uuid;

mod node;
mod record;
mod state;
mod web_chat;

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
}

impl NativeAttentionHost {
    pub fn new(pool: Arc<Pool>, machine_id: Uuid) -> Self {
        Self { pool, machine_id }
    }
}

impl AttentionHost for NativeAttentionHost {
    fn wake_state(&self, session: Uuid) -> BoxFut<'_, Result<Option<WakeState>, DomainError>> {
        Box::pin(state::wake_state(&self.pool, self.machine_id, session))
    }

    /// Local terminal writes join with the terminal host; until then no terminal is locked.
    fn lock_terminal<'a>(
        &'a self,
        _terminal_id: &'a str,
    ) -> BoxFut<'a, Option<Box<dyn WakeTerminal + 'a>>> {
        Box::pin(async { None })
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
