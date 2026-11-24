//! The `unlocked_tools` lease write shared with the Python daemon (D19, R14).
//!
//! Python's schema gate reads `session_variables.variables["unlocked_tools"]`
//! on every call, so the native write takes the same transaction-scoped
//! advisory lock as Python's `SessionVariableMutation`
//! (src/gobby/storage/hub/postgres_pool.py, `advisory_lock_keys`) and stores
//! the row delta of `SessionVariableManager.append_to_set_variable` with
//! `preserve_order=True` (src/gobby/workflows/state_manager.py).

use uuid::Uuid;

use crate::postgres_pool::{LockTarget, Pool, TransactionError};

/// The session variable that holds the schema leases, as `"server:tool"` entries.
pub const UNLOCKED_TOOLS: &str = "unlocked_tools";

/// Python's `SessionVariableMutation` lock target: one session's variable row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionVariableMutation {
    pub session_id: Uuid,
}

/// The advisory lock keys Python's `advisory_lock_keys` gives this target.
pub fn advisory_lock_keys(lock: &SessionVariableMutation) -> Vec<String> {
    // Red stub: plan commit 8 ports the key.
    let _ = lock;
    Vec::new()
}

impl LockTarget for SessionVariableMutation {
    fn priority(&self) -> i32 {
        // Red stub: plan commit 8 ports Python's priority.
        0
    }

    fn keys(&self) -> Vec<String> {
        advisory_lock_keys(self)
    }
}

/// A lease write that did not commit.
#[derive(Debug, thiserror::Error)]
pub enum SessionVariableError {
    #[error(transparent)]
    Transaction(#[from] TransactionError),
}

/// Appends `entry` to the session's `unlocked_tools` in first-seen order
/// without duplicates, writing Python's row delta under Python's lock.
pub async fn append_unlocked_tool(
    pool: &Pool,
    session_id: Uuid,
    entry: &str,
) -> Result<(), SessionVariableError> {
    // Red stub: plan commit 8 implements the write.
    let _ = (pool, session_id, entry);
    Ok(())
}
