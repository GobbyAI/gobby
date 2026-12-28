//! Operator input of the WebSocket family on the daemon that owns the terminal host.

use tokio::sync::OwnedMutexGuard;

use super::OperatorWrite;
use crate::repository::Terminal;
use crate::turn_observer::OperatorWriteOutcome;
use crate::write::{
    Coordinator, Origin, Outcome, Refusal, Stage, Step, WriteFailure, WriteRequest,
};

/// Writes admitted operator input under the terminal lock `held` proves. Only a write that
/// reached no byte is reported as refused.
pub async fn owner_write(
    coordinator: &Coordinator,
    held: &OwnedMutexGuard<()>,
    terminal: &Terminal,
    write: &OperatorWrite,
) -> OperatorWriteOutcome {
    let request = WriteRequest {
        terminal_id: terminal.id,
        action_key: write.action_key.clone(),
        origin: Origin::Operator,
        step: Step {
            kind: write.kind,
            payload: write.payload.clone(),
            submit: false,
        },
        lease: Some(write.lease),
        idempotency_key: None,
        fence: None,
    };
    let reason = match coordinator.write_held(held, request).await {
        Ok(Outcome::Delivered) => return OperatorWriteOutcome::Delivered,
        // The bytes may have landed, so nothing may type them again.
        Ok(Outcome::Uncertain { .. })
        | Err(Refusal::Write(WriteFailure {
            stage: Stage::Partial,
            ..
        })) => {
            return OperatorWriteOutcome::Indeterminate {
                reason: "indeterminate_backend".into(),
            };
        }
        Err(Refusal::StaleLease) => "lease_lost",
        Err(Refusal::RuntimeUnavailable(_)) => "runtime_unavailable",
        // The backend detail can quote the input, so it goes nowhere.
        Ok(Outcome::Suppressed | Outcome::Quarantined) | Err(_) => "backend_refused",
    };
    OperatorWriteOutcome::Refused {
        reason: reason.into(),
    }
}
