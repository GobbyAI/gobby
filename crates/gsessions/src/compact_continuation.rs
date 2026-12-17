//! Storage for the one-shot handoff compact continuation marker.

use gobby_core::{
    postgres_pool::{Pool, TransactionError},
    route_family::BoxFut,
};
use serde_json::Value;
use uuid::Uuid;

use crate::hook_rows::HookMutationScope;

/// Request-local proof from the admitted live CLI. The implementation verifies
/// the process's PID, birth identity, and OS tty against the locked stored row.
pub trait SameTerminal: Send + Sync {
    fn pid(&self) -> u32;

    fn verifies<'a>(&'a self, stored: &'a Value) -> BoxFut<'a, bool>;
}

pub struct TakenMarker {
    pub session_id: Uuid,
    pub payload: Value,
}

pub async fn take_marker(
    _pool: &Pool,
    _scope: HookMutationScope,
    _session_id: Uuid,
    _proof: Option<&dyn SameTerminal>,
) -> Result<Option<TakenMarker>, TransactionError> {
    Ok(None)
}

pub async fn restore_marker(
    _pool: &Pool,
    _scope: HookMutationScope,
    _marker: &TakenMarker,
) -> Result<(), TransactionError> {
    Ok(())
}
