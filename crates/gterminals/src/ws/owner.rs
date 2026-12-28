//! Operator input of the WebSocket family on the daemon that owns the terminal host.

use tokio::sync::OwnedMutexGuard;

use super::OperatorWrite;
use crate::repository::Terminal;
use crate::turn_observer::OperatorWriteOutcome;
use crate::write::Coordinator;

/// Writes admitted operator input under the terminal lock `held` proves. Only a write that
/// reached no byte is reported as refused.
pub async fn owner_write(
    _coordinator: &Coordinator,
    _held: &OwnedMutexGuard<()>,
    _terminal: &Terminal,
    _write: &OperatorWrite,
) -> OperatorWriteOutcome {
    // Not implemented yet.
    OperatorWriteOutcome::Refused {
        reason: "not_implemented".into(),
    }
}
