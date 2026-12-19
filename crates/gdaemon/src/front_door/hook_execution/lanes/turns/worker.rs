//! The worker turn composer: each turn transition through the native reducer, and the composer
//! ledger's half through the Python worker's composer ops (event_handlers/_base.py:118-261).
//!
//! The ledger is Python's while it runs, so no write here touches a native ledger. A reducer
//! failure is logged and swallowed and the composer half still runs, as Python does. A failed op,
//! a refused op and a missing worker each log one fixed warning and succeed: the hook never
//! fails on the composer. A close refused because no dialog is open is the usual case and logs
//! nothing, as in Python.
//!
//! Every op carries only the admitted binding's five facts and its one declared extra, and makes
//! no database call here; the worker resolves the terminal itself. Differences from Python:
//! - `submitted` and `clear_submit` send the same `composer.record_submit`, as Python's A2 and
//!   SM9 both call `_record_composer_submit`. On a native seat that op waits up to about 1 s
//!   for the Enter to reach the ledger. Python never waits there under a row lock, but a caller
//!   that holds `FOR UPDATE` on the session and terminal rows across `clear_submit` blocks
//!   their other writers for up to that long.
//! - Python's host event reader is serial. A terminal exit queued ahead of the Enter writes
//!   that terminal's row. Under such a caller's lock, the Enter is then observed only after the
//!   wait ends, and the ledger can keep the consumed input as a draft.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use gobby_agents::turn::end_turn::end_turn;
use gobby_agents::turn::{
    QueuedPromptObservation, ResumedTool, TurnEvidence, TurnTransition, begin_turn, current_turn,
    enter_wait, resolve_wait, resumed_work, resumed_work_with_queued_prompt,
};
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_sessions::mutate::StatusSink;
use gobby_sessions::tail_cursor::TailCursor;
use gobby_terminals::composer_ledger::BlockReason;
use gobby_workflows::event::{TurnDisposition, WaitKind, WaitResolution};
use serde_json::{Value, json};
use tokio::time::Instant;

use super::super::TurnComposer;
use crate::hook_handlers::composer::provider_recovery::WakeBinding;
use crate::lifecycle::worker_handshake::WorkerChannel;
use crate::lifecycle::worker_ops::{ComposerOp, OpError, WorkerOps};

/// How long one composer op may take; it covers the ledger's 1 s input wait.
const OP_DEADLINE: Duration = Duration::from_secs(5);

/// The turn composer over the serve pool, the worker's op client and the session status sink.
pub(super) struct WorkerTurnComposer<C> {
    pool: Arc<Pool>,
    ops: WorkerOps<C>,
    status: StatusSink,
}

impl<C: WorkerChannel + Send + Sync + 'static> WorkerTurnComposer<C> {
    pub(super) fn new(pool: Arc<Pool>, ops: WorkerOps<C>, status: StatusSink) -> Self {
        Self { pool, ops, status }
    }

    /// Sends `op` with the binding's five facts and `extra`. Anything but a true reply logs one
    /// fixed warning and succeeds, except a false `composer.close_wait`: no dialog was open.
    async fn op(&self, binding: WakeBinding<'_>, op: ComposerOp, extra: Option<(&str, Value)>) {
        let mut params = json!({
            "session_id": binding.session.to_string(),
            "machine_id": binding.scope.machine_id.to_string(),
            "project_id": binding.scope.project_id.to_string(),
            "source": binding.source,
            "external_id": binding.external_id,
        });
        if let Some((key, value)) = extra {
            params[key] = value;
        }
        let deadline = Instant::now() + OP_DEADLINE;
        let reply = match self.ops.current() {
            Some(client) => client.invoke_composer(op, params, deadline).await,
            None => Err(OpError::NotServing),
        };
        let expected = match reply {
            Ok(Value::Bool(applied)) => applied || op == ComposerOp::CloseWait,
            _ => false,
        };
        if !expected {
            tracing::warn!("Turn composer op failed");
        }
    }

    async fn close(&self, binding: WakeBinding<'_>, resolution: WaitResolution) {
        let outcome = match resolution {
            WaitResolution::Resumed => "resumed",
            WaitResolution::Abandoned => "abandoned",
            WaitResolution::Ambiguous => "ambiguous",
        };
        self.op(
            binding,
            ComposerOp::CloseWait,
            Some(("outcome", json!(outcome))),
        )
        .await;
    }

    async fn queued(&self, binding: WakeBinding<'_>, consumed_at: DateTime<Utc>) {
        self.op(
            binding,
            ComposerOp::RecordQueuedSubmit,
            Some(("consumed_at", json!(consumed_at.to_rfc3339()))),
        )
        .await;
    }

    /// The reducer's transition, or `None` after one fixed warning.
    fn reduced(result: Result<TurnTransition, DomainError>) -> Option<TurnTransition> {
        result
            .inspect_err(|_| tracing::warn!("Turn reducer write failed"))
            .ok()
    }

    /// The latest queued prompt in the bound session's transcript, read only for keyed Claude
    /// evidence. An unreadable transcript has none, as in Python.
    async fn queued_prompt(
        &self,
        binding: WakeBinding<'_>,
        evidence: &TurnEvidence,
    ) -> Option<QueuedPromptObservation> {
        if evidence.source != "claude" || evidence.provider_turn_key.is_none() {
            return None;
        }
        let path = self.transcript_path(binding).await?;
        let (provider_turn_key, submitted_at) = tokio::task::spawn_blocking(move || {
            TailCursor::at_eof(Some(&path))
                .ok()?
                .latest_queued_prompt()
                .ok()?
        })
        .await
        .ok()??;
        Some(QueuedPromptObservation {
            provider_turn_key,
            submitted_at,
        })
    }

    /// The bound session's transcript path, read under the whole binding.
    async fn transcript_path(&self, binding: WakeBinding<'_>) -> Option<PathBuf> {
        let source = binding.source;
        let external_id = binding.external_id;
        self.pool
            .read_snapshot(async |tx| -> Result<_, TransactionError> {
                let row = tx
                    .query_opt(
                        "SELECT transcript_path FROM sessions
                         WHERE id = $1 AND machine_id = $2 AND project_id = $3
                           AND source = $4 AND external_id = $5",
                        &[
                            &binding.session,
                            &binding.scope.machine_id,
                            &binding.scope.project_id,
                            &source,
                            &external_id,
                        ],
                    )
                    .await?;
                Ok(row.and_then(|row| row.try_get::<_, Option<String>>(0).ok().flatten()))
            })
            .await
            .ok()
            .flatten()
            .map(PathBuf::from)
    }
}

impl<C: WorkerChannel + Send + Sync + 'static> TurnComposer for WorkerTurnComposer<C> {
    fn submitted<'a>(&'a self, binding: WakeBinding<'a>) -> BoxFut<'a, anyhow::Result<()>> {
        Box::pin(async move {
            self.op(binding, ComposerOp::RecordSubmit, None).await;
            Ok(())
        })
    }

    fn queued_submitted<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        consumed_at: DateTime<Utc>,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        Box::pin(async move {
            self.queued(binding, consumed_at).await;
            Ok(())
        })
    }

    fn clear_submit<'a>(&'a self, binding: WakeBinding<'a>) -> BoxFut<'a, anyhow::Result<()>> {
        self.submitted(binding)
    }

    fn open_wait<'a>(&'a self, binding: WakeBinding<'a>) -> BoxFut<'a, anyhow::Result<()>> {
        Box::pin(async move {
            self.op(binding, ComposerOp::OpenWait, None).await;
            Ok(())
        })
    }

    fn close_wait<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        resolution: WaitResolution,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        Box::pin(async move {
            self.close(binding, resolution).await;
            Ok(())
        })
    }

    fn hold<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        reason: BlockReason,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        Box::pin(async move {
            // The worker blocks a composer only for a provider limit.
            if reason == BlockReason::ProviderLimit {
                let reason = Some(("reason", json!("provider_limit")));
                self.op(binding, ComposerOp::Block, reason).await;
            }
            Ok(())
        })
    }

    fn begin<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        evidence: TurnEvidence,
    ) -> BoxFut<'a, anyhow::Result<Option<TurnTransition>>> {
        Box::pin(async move {
            let status = Arc::clone(&self.status);
            let result = begin_turn(&self.pool, binding.session, evidence, status).await;
            Ok(Self::reduced(result))
        })
    }

    fn resume<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        evidence: TurnEvidence,
        tool: Option<ResumedTool>,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        Box::pin(async move {
            let status = Arc::clone(&self.status);
            let queued = self.queued_prompt(binding, &evidence).await;
            let session = binding.session;
            let result = match queued.clone() {
                Some(prompt) => {
                    resumed_work_with_queued_prompt(
                        &self.pool, session, evidence, tool, prompt, status,
                    )
                    .await
                }
                None => resumed_work(&self.pool, session, evidence, tool, status).await,
            };
            if let (Some(transition), Some(prompt)) = (Self::reduced(result), queued)
                && transition.queued_prompt_adopted
            {
                self.queued(binding, prompt.submitted_at).await;
            }
            self.close(binding, WaitResolution::Resumed).await;
            Ok(())
        })
    }

    fn end<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        disposition: TurnDisposition,
        evidence: TurnEvidence,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        Box::pin(async move {
            let status = Arc::clone(&self.status);
            // turn_lifecycle.py:490: an unknown end observes no queued prompt.
            let queued = match disposition {
                TurnDisposition::Unknown => None,
                _ => self.queued_prompt(binding, &evidence).await,
            };
            let session = binding.session;
            let result = end_turn(
                &self.pool,
                session,
                disposition,
                evidence,
                queued.clone(),
                status,
            )
            .await;
            if let (Some(transition), Some(prompt)) = (Self::reduced(result), queued)
                && transition.queued_prompt_adopted
                && disposition != TurnDisposition::UserInterrupted
            {
                self.queued(binding, prompt.submitted_at).await;
            }
            let outcome = match disposition {
                TurnDisposition::Completed => Some(WaitResolution::Resumed),
                TurnDisposition::UserInterrupted => Some(WaitResolution::Abandoned),
                TurnDisposition::EndedNonUser => Some(WaitResolution::Ambiguous),
                TurnDisposition::Unknown => None,
            };
            if let Some(outcome) = outcome {
                self.close(binding, outcome).await;
            }
            Ok(())
        })
    }

    fn enter<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        kind: WaitKind,
        token: &'a str,
        evidence: TurnEvidence,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        Box::pin(async move {
            // A hook without a wait token touches neither half.
            if token.is_empty() {
                return Ok(());
            }
            let status = Arc::clone(&self.status);
            let session = binding.session;
            Self::reduced(enter_wait(&self.pool, session, kind, token, evidence, status).await);
            self.op(binding, ComposerOp::OpenWait, None).await;
            Ok(())
        })
    }

    fn resolve<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        token: &'a str,
        resolution: WaitResolution,
        evidence: TurnEvidence,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        Box::pin(async move {
            if token.is_empty() {
                return Ok(());
            }
            let status = Arc::clone(&self.status);
            let session = binding.session;
            let result =
                resolve_wait(&self.pool, session, token, resolution, evidence, status).await;
            Self::reduced(result);
            self.close(binding, resolution).await;
            Ok(())
        })
    }

    fn generation<'a>(
        &'a self,
        binding: WakeBinding<'a>,
    ) -> BoxFut<'a, anyhow::Result<Option<i64>>> {
        Box::pin(async move {
            let turn = current_turn(&self.pool, binding.session)
                .await
                .map_err(|_| anyhow::anyhow!("turn generation read failed"))?;
            Ok(turn.map(|turn| turn.generation))
        })
    }
}
