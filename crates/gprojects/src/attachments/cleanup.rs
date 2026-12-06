//! Owner-side removal of a single attachment selected by chat cleanup.

use std::path::Path;

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

use super::namespace::AttachmentNamespace;

/// Local attachment storage and its namespace, supplied by the admitted owner.
pub struct AttachmentOwner<'a> {
    pub pool: &'a Pool,
    pub files_home: Option<&'a Path>,
    pub namespace: AttachmentNamespace,
}

/// The binding or stale-upload predicate the row must satisfy when it is claimed.
pub enum CleanupScope<'a> {
    Conversation {
        conversation_id: &'a str,
    },
    Clear {
        conversation_id: &'a str,
        target_session_id: Option<Uuid>,
    },
    StaleUpload {
        cutoff: DateTime<Utc>,
    },
}

/// The result of trying to remove one attachment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CleanupOutcome {
    Removed,
    Missing,
    Ineligible,
    Refused,
}

/// An owner cleanup operation failed.
#[derive(Debug)]
pub enum CleanupError {}

/// Attempts a single removal on the owner after the caller has admitted the cleanup.
pub async fn remove_owned_attachment(
    _service: &AttachmentOwner<'_>,
    _id: Uuid,
    _project_id: Uuid,
    _scope: CleanupScope<'_>,
) -> Result<CleanupOutcome, CleanupError> {
    Ok(CleanupOutcome::Ineligible)
}
