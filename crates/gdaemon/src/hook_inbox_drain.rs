//! The hub's startup inbox drain: one pass over its own local hook inbox
//! (Python `src/gobby/hooks/inbox.py:496-730`), returned to the recovery barrier as
//! [`DrainFields`].
//!
//! Dormant: nothing registers it for `RecoverySlot::HookInboxDrain` until the flip.
//! The machine is the hub's own, given at construction and never read from an envelope.
//! Hook envelopes run through an injected [`ReplayDispatch`] and delivery receipts through
//! the injected [`ReceiptAck`]; this module makes no HTTP call.

use crate::hook_receipt_ack::ReceiptAck;
use gobby_core::{
    family::{FamilyContext, lifecycle::HookError},
    postgres_pool::Pool,
    recovery_step::{DrainFields, NativeRecoveryStep, StepInput, StepOutput},
    route_family::BoxFut,
};
use serde_json::Value;
use std::{path::PathBuf, sync::Arc};
use uuid::Uuid;

/// The answer of one admitted hook dispatch, in the terms of Python's replay statuses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchOutcome {
    /// 2xx: the hook ran.
    Settled,
    /// 409: another owner holds the envelope's processing claim.
    Duplicate,
    /// 401.
    AuthRejected,
    /// 403 `hook_machine_mismatch`.
    MachineMismatch,
    /// The session's admission timed out; its later envelopes wait for the next pass.
    AdapterTimeout,
    /// Any other failure. The envelope stays.
    Failed,
}

/// Runs one admitted hook envelope. The flip binds the admitted dispatcher.
pub trait ReplayDispatch: Send + Sync {
    fn dispatch<'a>(
        &'a self,
        envelope_id: &'a str,
        envelope: &'a Value,
    ) -> BoxFut<'a, DispatchOutcome>;
}

/// The native step for `RecoverySlot::HookInboxDrain`.
pub struct HubInboxDrain {
    pool: Arc<Pool>,
    hub_machine: Uuid,
    inbox: PathBuf,
    dispatch: Arc<dyn ReplayDispatch>,
    receipts: Arc<dyn ReceiptAck>,
}

impl HubInboxDrain {
    pub fn new(
        pool: Arc<Pool>,
        hub_machine: Uuid,
        inbox: PathBuf,
        dispatch: Arc<dyn ReplayDispatch>,
        receipts: Arc<dyn ReceiptAck>,
    ) -> Self {
        Self {
            pool,
            hub_machine,
            inbox,
            dispatch,
            receipts,
        }
    }

    /// One pass. Envelopes whose filename timestamp is at or after `restart_horizon_ms`
    /// are live and left to the periodic drain.
    pub async fn drain_once(&self, restart_horizon_ms: i64) -> Result<DrainFields, HookError> {
        let _ = (
            &self.pool,
            self.hub_machine,
            &self.inbox,
            &self.dispatch,
            &self.receipts,
            restart_horizon_ms,
        );
        Err(HookError::Ordinary {
            message: "hub inbox drain is not implemented".into(),
        })
    }
}

impl NativeRecoveryStep for HubInboxDrain {
    fn run<'a>(
        &'a self,
        _ctx: &'a FamilyContext,
        input: StepInput<'a>,
    ) -> BoxFut<'a, Result<StepOutput, HookError>> {
        Box::pin(async move {
            self.drain_once(input.restart_horizon_ms)
                .await
                .map(StepOutput::Drain)
        })
    }
}
