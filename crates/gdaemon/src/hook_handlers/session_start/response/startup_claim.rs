use gobby_core::postgres_pool::Pool;
use gobby_ingress::seams::HandlerError;

use super::super::admission::{StartMode, StartRow};
use super::{ContextMode, StartupClaim};

pub enum ClaimOwner<'a> {
    Unproven,
    New(&'a str),
    Preflight(&'a StartupClaim),
}

pub struct ContextEvidence {
    pub pending_context_reset: bool,
    pub agent_context_injected: bool,
    pub startup_claim_committed: bool,
    pub help_deferred_activation: bool,
    pub message_count: i64,
    pub turn_count: i64,
}

pub async fn decide_context(
    _mode: &StartMode,
    _evidence: &ContextEvidence,
    _claim: impl AsyncFnOnce() -> Result<ContextMode, HandlerError>,
) -> Result<ContextMode, HandlerError> {
    Ok(ContextMode::Live)
}

pub async fn claim_context(
    _pool: &Pool,
    _row: &StartRow,
    _owner: ClaimOwner<'_>,
) -> Result<ContextMode, HandlerError> {
    Ok(ContextMode::Live)
}

pub async fn commit_context(
    _pool: &Pool,
    _row: &StartRow,
    _claim: &StartupClaim,
) -> Result<bool, HandlerError> {
    Ok(false)
}
