//! Provisional local SES-3B processor lifecycle contract; no service binding.

use std::path::Path;

use uuid::Uuid;

use super::session_end::LifecycleError;

/// Consumer-owned registration port. Native signatures remain to be confirmed.
pub trait SessionProcessor {
    fn register_session(
        &self,
        session_id: Uuid,
        transcript_path: &Path,
        source: &str,
    ) -> Result<(), LifecycleError>;

    fn unregister_session(&self, session_id: Uuid) -> Result<(), LifecycleError>;
}
