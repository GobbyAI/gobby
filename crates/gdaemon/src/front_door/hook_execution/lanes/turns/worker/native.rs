//! Composer effects for the daemon that owns the native terminal ledger.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use gobby_agents::attention::AttentionStore;
use gobby_core::postgres_pool::Pool;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use gobby_core::route_family::BoxFut;
use gobby_terminals::composer_ledger::{BlockReason, ComposerLedger, WaitOutcome};
use gobby_terminals::repository::{self, State, session_binding};
use serde_json::Value;
use uuid::Uuid;

use super::{ComposerOp, WakeBinding};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::codex_window_code::{CodeOwner, LinkedSubmit};
use crate::wake_host::NativeComposerLedger;

/// The ledger as the printed code's linker reaches it.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(in super::super) struct LinkedLedger {
    pub(in super::super) pool: Arc<Pool>,
    pub(in super::super) native: NativeLedger,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl LinkedSubmit for LinkedLedger {
    fn settle<'a>(&'a self, _owner: &'a CodeOwner, _terminal: Uuid) -> BoxFut<'a, ()> {
        Box::pin(async {})
    }
}

pub(in super::super) struct NativeLedger {
    machine: Uuid,
    ledger: Option<Arc<NativeComposerLedger>>,
    attention: Arc<AttentionStore>,
}

impl NativeLedger {
    pub(in super::super) fn new(
        machine: Uuid,
        ledger: Option<Arc<NativeComposerLedger>>,
        attention: Arc<AttentionStore>,
    ) -> Self {
        Self {
            machine,
            ledger,
            attention,
        }
    }

    pub(super) async fn submitted(&self, pool: &Pool, binding: WakeBinding<'_>, at: DateTime<Utc>) {
        let submitted_at = seconds(at.min(Utc::now()));
        self.update(pool, binding, Some(submitted_at), |ledger, id| {
            ledger.record_late_submit(id, submitted_at);
        })
        .await;
    }

    pub(super) async fn apply(
        &self,
        pool: &Pool,
        binding: WakeBinding<'_>,
        op: ComposerOp,
        extra: Option<(&str, Value)>,
    ) -> Option<u64> {
        if op == ComposerOp::RecordSubmit {
            return None;
        }
        self.update(pool, binding, None, |ledger, id| match op {
            ComposerOp::RecordSubmit => (),
            ComposerOp::RecordQueuedSubmit => {
                if let Some(at) = extra
                    .as_ref()
                    .and_then(|(_, value)| value.as_str())
                    .and_then(|value| value.parse::<DateTime<Utc>>().ok())
                {
                    ledger.record_queued_submit(id, seconds(at));
                }
            }
            ComposerOp::OpenWait => ledger.open_wait(id),
            ComposerOp::CloseWait => {
                let outcome = match extra.as_ref().and_then(|(_, value)| value.as_str()) {
                    Some("resumed") => WaitOutcome::Resumed,
                    Some("abandoned") => WaitOutcome::Abandoned,
                    _ => WaitOutcome::Ambiguous,
                };
                ledger.close_wait(id, outcome);
            }
            ComposerOp::Block => ledger.block(id, BlockReason::ProviderLimit),
        })
        .await
    }

    async fn update(
        &self,
        pool: &Pool,
        binding: WakeBinding<'_>,
        submitted_at: Option<f64>,
        effect: impl FnOnce(&mut ComposerLedger, &str),
    ) -> Option<u64> {
        let storage = self.ledger.as_ref()?;
        if binding.scope.machine_id != self.machine {
            return None;
        }
        let fence = pool.effective_capture();
        let terminal = pool
            .read_snapshot(async |tx| -> Result<_, repository::RepositoryError> {
                let Some(id) = session_binding::live_for_session(tx, binding.session).await? else {
                    return Ok(None);
                };
                let Some(terminal) = repository::get(tx, id).await? else {
                    return Ok(None);
                };
                Ok((terminal.state == State::Live
                    && terminal.machine_id == self.machine
                    && terminal.project_id == binding.scope.project_id
                    && terminal.session_id == Some(binding.session))
                .then_some(terminal))
            })
            .await
            .ok()??;
        let id = terminal.id.to_string();
        pool.transaction(None, async |tx| -> Result<_, repository::RepositoryError> {
            if !crate::terminal_tools::target_gate::lock_hook_binding(
                tx,
                binding.session,
                &terminal,
            )
            .await?
            {
                return Ok(None);
            }
            let Some(session) = gobby_sessions::store::session_row(tx, binding.session).await?
            else {
                return Ok(None);
            };
            if session.session_type != "terminal"
                || session.source != binding.source
                || session.external_id != binding.external_id
            {
                return Ok(None);
            }
            let mut ledger = storage.0.lock().await;
            let epoch = ledger.host_cursor().map(|(epoch, _)| epoch);
            if !fence.is_current()
                || epoch.is_none()
                || epoch != terminal.host_epoch.as_deref()
                || ledger.tracked_read_for_delivery(&id).is_none()
            {
                return Ok(None);
            }
            if let Some(at) = submitted_at
                && let Some(entered_at) = ledger.human_enter_for_delivery(&id, at)
                && crate::wake_host::retire_wake_submission_in(
                    tx,
                    Some(&self.attention),
                    terminal.id,
                    binding.session,
                    Some(entered_at),
                )
                .await?
            {
                ledger.settle_human_enter_for_delivery(&id, at);
            } else {
                effect(&mut ledger, &id);
            }
            Ok(u64::try_from(terminal.attempt_generation).ok())
        })
        .await
        .ok()?
    }
}

fn seconds(at: DateTime<Utc>) -> f64 {
    at.timestamp() as f64 + f64::from(at.timestamp_subsec_nanos()) / 1_000_000_000.0
}
