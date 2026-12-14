//! Whether a session is parked on a completion it subscribed to.

use gobby_core::postgres_pool::{Pool, TransactionError};
use uuid::Uuid;

/// Not built yet: no session is parked.
///
/// # Errors
///
/// None yet.
pub async fn has_active_agent_wait(
    _pool: &Pool,
    _session_id: Uuid,
) -> Result<bool, TransactionError> {
    Ok(false)
}
