//! The session-start response lane: the stashed startup claim commit. Unbound: it refuses as
//! unbound, as the deferred materialization's unbound step does today.

use std::sync::Arc;

use super::LaneHandles;
use crate::hook_deferred_activation::{StartupClaimCommit, UnboundStep};

pub(super) fn startup_claim_commit(_handles: &LaneHandles) -> Arc<dyn StartupClaimCommit> {
    Arc::new(UnboundStep)
}
