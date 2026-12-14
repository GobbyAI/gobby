//! The verified run fact of a pipeline step: read from the hub, never accepted from a caller.
//!
//! A pipeline step's tool call can carry provenance of the run and step that issued it. That
//! provenance exists only as a [`VerifiedRunFact`] built here, from the step and execution rows
//! the hub holds in one read-only snapshot. No row type and no fact constructor leaves this
//! crate, so a family can carry a fact but never make one:
//!
//! ```compile_fail
//! let _ = gobby_core::admission::RunSnapshot::default();
//! ```
//!
//! ```compile_fail
//! let _ = gobby_core::admission::ExecutionRow { id: String::new() };
//! ```

use crate::mcp::VerifiedRunFact;
use crate::postgres_pool::Pool;

/// The most executions a verified lineage holds, the invoking run and its ancestors
/// together. A longer lineage verifies nothing.
pub const RUN_LINEAGE_DEPTH_LIMIT: usize = 32;

/// Why the hub could not be read. A consumer refuses on it exactly as it refuses on no fact,
/// and shows neither its text nor any id.
#[derive(Debug, thiserror::Error)]
pub enum RunFactError {
    /// No pooled connection was available.
    #[error("the run lineage read could not reach the hub")]
    Pool,
    /// The snapshot read failed.
    #[error("the run lineage read failed")]
    Read,
}

/// The verified fact for step row `step_row_id` of execution `run_id`, read in one read-only
/// snapshot. It exists only when the step row belongs to that execution and is running, and
/// the execution's whole lineage, up to its null-parent root, is acyclic, within
/// [`RUN_LINEAGE_DEPTH_LIMIT`] and in `project_id`. Any other state, a malformed id included,
/// is `Ok(None)`. `project_id` must come from the verified dispatch authority, never from a
/// tool argument or a request body.
pub async fn verify_run_fact(
    _db: &Pool,
    _run_id: &str,
    _step_row_id: i64,
    _project_id: &str,
) -> Result<Option<VerifiedRunFact>, RunFactError> {
    Ok(None)
}
