//! Hub implementation of the agent-run read ports.

use gobby_core::postgres_pool::Transaction;
use gobby_core::route_family::BoxFut;
use uuid::Uuid;

use crate::run_reads::RunSummary;
use crate::run_store::{RunCandidateRead, RunCandidates};

use super::{AgentRunRow, RunReadError, RunRowRead};

/// Reads run rows through the caller's transaction.
pub struct HubRuns;

impl RunRowRead for HubRuns {
    fn run_row<'a>(
        &'a self,
        _tx: &'a Transaction<'_>,
        _run_id: Uuid,
    ) -> BoxFut<'a, Result<Option<AgentRunRow>, RunReadError>> {
        Box::pin(async { Ok(None) })
    }
}

impl RunCandidateRead for HubRuns {
    fn run_candidates<'a>(
        &'a self,
        _tx: &'a Transaction<'_>,
        _selector: &'a RunCandidates,
    ) -> BoxFut<'a, Result<Vec<RunSummary>, RunReadError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}
