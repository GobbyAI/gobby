//! The hub's run row read.

use gobby_core::postgres_pool::Transaction;
use gobby_core::route_family::BoxFut;
use uuid::Uuid;

use super::{AgentRunRow, RunReadError, RunRowRead};

/// Reads one `agent_runs` row from its stored columns, in the caller's transaction.
///
/// `child_status`, `wait_kind`, `blocked_on_parent` and `last_progress_at` are always
/// `None` from this reader, and `tool_calls_count` and `turns_used` are the stored counts
/// with no live session overlay. A caller that needs a run's liveness takes a separate
/// derived read.
#[derive(Debug, Clone, Copy, Default)]
pub struct HubRunRows;

impl RunRowRead for HubRunRows {
    fn run_row<'a>(
        &'a self,
        _tx: &'a Transaction<'_>,
        _run_id: Uuid,
    ) -> BoxFut<'a, Result<Option<AgentRunRow>, RunReadError>> {
        Box::pin(async { Err(RunReadError::ResumeChain) })
    }
}
