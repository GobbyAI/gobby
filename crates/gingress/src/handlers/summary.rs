//! Provisional local SES-3B summary generation contract; no service binding.

use std::future::Future;

use uuid::Uuid;

use super::session_end::LifecycleError;

/// Consumer-owned per-session generation port, pending native signature confirmation.
pub trait SessionSummaryGenerator {
    fn generate_session_summary(
        &self,
        session_id: Uuid,
    ) -> impl Future<Output = Result<(), LifecycleError>> + Send;
}
