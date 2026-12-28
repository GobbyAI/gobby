//! The record of a submit that arrived while no worker served. It waits in its own task, outside
//! the hook, and reaches the next worker with the time of the submit, so that the ledger settles
//! nothing typed after it. Each session keeps one: a newer submit covers an older one.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::FenceCapture;
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_terminals::repository::{RepositoryError, session_binding};
use serde_json::json;
use tokio::time::Instant;
use uuid::Uuid;

use super::{Attempt, NO_WORKER, RETRY_EVERY, Sender, lock, op_failed};
use crate::hook_handlers::composer::provider_recovery::WakeBinding;
use crate::lifecycle::worker_handshake::WorkerChannel;
use crate::lifecycle::worker_ops::{ComposerOp, WorkerOps};

/// The newest waiting submit of each session.
#[derive(Default)]
pub(super) struct Waiting {
    tokens: u64,
    seats: HashMap<Uuid, (DateTime<Utc>, u64)>,
}

impl Waiting {
    /// Whether the entry of `session` is still the one `token` made.
    fn holds(&self, session: Uuid, token: u64) -> bool {
        self.seats
            .get(&session)
            .is_some_and(|(_, newest)| *newest == token)
    }
}

/// Whether the attached worker takes calls; one that is stopping is still attached.
pub(super) fn serving<C: WorkerChannel + Send + 'static>(ops: &WorkerOps<C>) -> bool {
    ops.current()
        .is_some_and(|client| ops.serves_generation(client.generation()))
}

/// Keeps the submit `binding` raised `at` until a worker serves or `limit` passes. `ops` holds the
/// lease of the submit's own hook. A session's newer waiting submit is left alone.
pub(super) fn keep<C: WorkerChannel + Send + Sync + 'static>(
    sender: &Arc<Sender<C>>,
    waiting: &Arc<Mutex<Waiting>>,
    ops: WorkerOps<C>,
    binding: WakeBinding<'_>,
    at: DateTime<Utc>,
    limit: Instant,
) {
    let token = {
        let mut waiting = lock(waiting);
        if let Some((newest, _)) = waiting.seats.get(&binding.session)
            && *newest >= at
        {
            return;
        }
        waiting.tokens += 1;
        let token = waiting.tokens;
        waiting.seats.insert(binding.session, (at, token));
        token
    };
    let submit = Submit {
        sender: Arc::clone(sender),
        waiting: Arc::clone(waiting),
        ops,
        session: binding.session,
        scope: binding.scope,
        source: binding.source.to_owned(),
        external_id: binding.external_id.to_owned(),
        at,
        token,
        limit,
    };
    tokio::spawn(FenceCapture::carry(async move { submit.run().await }));
}

/// One waiting submit. Its entry goes with it, unless a newer one replaced the entry.
struct Submit<C> {
    sender: Arc<Sender<C>>,
    waiting: Arc<Mutex<Waiting>>,
    ops: WorkerOps<C>,
    session: Uuid,
    scope: HookMutationScope,
    source: String,
    external_id: String,
    at: DateTime<Utc>,
    token: u64,
    limit: Instant,
}

impl<C> Submit<C> {
    fn is_newest(&self) -> bool {
        lock(&self.waiting).holds(self.session, self.token)
    }
}

impl<C> Drop for Submit<C> {
    fn drop(&mut self) {
        // One lock for both steps, so a newer submit never loses its entry here.
        let mut waiting = lock(&self.waiting);
        if waiting.holds(self.session, self.token) {
            waiting.seats.remove(&self.session);
        }
    }
}

impl<C: WorkerChannel + Send + Sync + 'static> Submit<C> {
    /// Sends the record to the first worker that serves, unless the session's terminal changed,
    /// a newer submit replaced it or the hook's lease was lost. It closes no wait: a dialog may
    /// have opened after the submit.
    async fn run(&self) {
        let Some(terminal) = self.terminal().await else {
            return;
        };
        while !serving(&self.ops) {
            if !self.is_newest() || self.ops.lease_lost() {
                return;
            }
            if Instant::now() >= self.limit {
                op_failed(ComposerOp::RecordSubmit, self.session, NO_WORKER);
                return;
            }
            tokio::time::sleep(RETRY_EVERY).await;
        }
        if self.terminal().await != Some(terminal) || !self.is_newest() || self.ops.lease_lost() {
            return;
        }
        let binding = WakeBinding {
            session: self.session,
            scope: self.scope,
            source: &self.source,
            external_id: &self.external_id,
        };
        let submitted_at = Some(("submitted_at", json!(self.at.to_rfc3339())));
        self.sender
            .send(
                &self.ops,
                binding,
                ComposerOp::RecordSubmit,
                submitted_at,
                Attempt::new(),
            )
            .await;
    }

    /// The session's terminal now, or `None` when it has none. A failed read logs one warning.
    async fn terminal(&self) -> Option<Uuid> {
        let read = self
            .sender
            .pool
            .read_snapshot(async |tx| -> Result<_, RepositoryError> {
                session_binding::live_for_session(tx, self.session).await
            })
            .await;
        read.unwrap_or_else(|_| {
            op_failed(ComposerOp::RecordSubmit, self.session, "terminal_unread");
            None
        })
    }
}
