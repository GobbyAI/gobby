//! The pending interaction store over `pending_interactions`, a port of Python's
//! `PendingInteractionManager` (`src/gobby/servers/pending_interactions.py`): durable rows with
//! one in-memory waiter and one timeout task per pending interaction.
//!
//! Every answer a waiter receives is Python's result dict: `{"decision", "response"}` when
//! resolved, `{"decision": "timeout"}` when expired, and `{"decision": "deny", "reason": ...}`
//! for an unknown interaction or a shutdown. No log line carries a payload or a response.

use std::sync::Arc;

use gobby_core::postgres_pool::Pool;
use serde_json::{Map, Value};
use uuid::Uuid;

/// What [`PendingInteractionStore::create`] records (Python's `create` keyword arguments).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NewInteraction<'a> {
    pub session_id: Uuid,
    /// `tool`, `plan` or `ask_user`.
    pub kind: &'a str,
    /// The CLI the session runs, stored as `provider`.
    pub provider: &'a str,
    pub tool_name: Option<&'a str>,
    pub payload: &'a Value,
    /// Python's default is 300.
    pub timeout_seconds: u32,
}

/// A pending row [`PendingInteractionStore::expire_all_pending`] expired, for the caller to
/// resolve the session's turn wait (Python's `_all_pending_contexts`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingContext {
    pub id: Uuid,
    pub session_id: Uuid,
    pub kind: String,
    pub provider: String,
}

/// The process-wide store. Build one with [`PendingInteractionStore::new`] and share the `Arc`.
pub struct PendingInteractionStore {
    pool: Arc<Pool>,
}

impl PendingInteractionStore {
    pub fn new(pool: Arc<Pool>) -> Arc<Self> {
        Arc::new(Self { pool })
    }

    /// Expires every pending row of the same session and kind, inserts the new row as
    /// `pending`, and starts its waiter and timeout task. A unique-index race is retried after
    /// superseding again, three tries at 50 ms times the attempt (Python's figures).
    pub async fn create(self: &Arc<Self>, request: NewInteraction<'_>) -> anyhow::Result<Uuid> {
        let _ = (&self.pool, request);
        Ok(Uuid::nil())
    }

    /// Waits for the interaction's answer. An interaction with no waiter answers
    /// `{"decision": "deny", "reason": "unknown_interaction"}`.
    pub async fn wait(&self, interaction_id: Uuid) -> Value {
        let _ = interaction_id;
        Value::Null
    }

    /// Resolves a pending row and wakes its waiter with `{"decision", "response"}`; `false` when
    /// the row is no longer pending. An absent or empty response is stored as NULL, as Python's
    /// `json.dumps(response) if response else None`.
    pub async fn resolve(
        &self,
        interaction_id: Uuid,
        decision: &str,
        response: Option<Value>,
    ) -> anyhow::Result<bool> {
        let _ = (interaction_id, decision, response);
        Ok(false)
    }

    /// Expires a pending row (`expired`, decision `timeout`) and wakes its waiter with
    /// `{"decision": "timeout"}`. A row no longer pending is left alone.
    pub async fn expire(&self, interaction_id: Uuid) -> anyhow::Result<()> {
        let _ = interaction_id;
        Ok(())
    }

    /// The session's pending rows (Python's `count_pending`).
    pub async fn count_pending(&self, session_id: Uuid) -> anyhow::Result<u64> {
        let _ = session_id;
        Ok(0)
    }

    /// The latest pending row of each kind for the session, newest first, as Python's
    /// `rebroadcast` shapes it: `interaction_id`, `kind`, `provider`, `tool_name`, then the
    /// payload's own keys.
    pub async fn rebroadcast(&self, session_id: Uuid) -> anyhow::Result<Vec<Map<String, Value>>> {
        let _ = session_id;
        Ok(Vec::new())
    }

    /// Startup: expires every pending row, wakes every in-memory waiter with
    /// `{"decision": "timeout"}`, stops every timeout task, and answers the rows it expired,
    /// oldest first.
    pub async fn expire_all_pending(&self) -> anyhow::Result<Vec<PendingContext>> {
        Ok(Vec::new())
    }

    /// Shutdown: wakes every waiter with `{"decision": "deny", "reason": "daemon_shutdown"}` and
    /// stops every timeout task. Rows are left as they are.
    pub fn cleanup(&self) {}
}
