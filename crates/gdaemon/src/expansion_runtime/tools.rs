//! The dormant tools that start, resume and cancel expansion runs over [`ExpansionRuntime`]
//! (`mcp_proxy/tools/tasks/_expansion_registry.py`).

use std::sync::Arc;

use gobby_core::postgres_pool::Pool;
use gobby_tasks::closure::ClosureEvaluator;
use gobby_tasks::mcp::Fragment;
use uuid::Uuid;

use super::ExpansionRuntime;

/// The candidate's fragments, separate from the production registry until activation.
/// `evaluator` closes the parents a reset leaves without children, and `machine` is the
/// machine whose checkout a registered plan is compared in.
pub fn candidate_fragments(
    _pool: Arc<Pool>,
    _runtime: ExpansionRuntime,
    _evaluator: Arc<dyn ClosureEvaluator>,
    _machine: Uuid,
) -> Vec<Fragment> {
    Vec::new()
}
