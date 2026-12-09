//! Local contract for ordinary, already-resolved edit notification.

use std::path::Path;

use super::session_end::LifecycleError;

/// Resolved edit metadata; no discovery, attribution or file access occurs here.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EditIndexNotification<'a> {
    pub repo_root: &'a Path,
    pub repo_relative_path: &'a str,
    pub project_id: &'a str,
}

/// Consumer-owned notification port, pending the native index-service binding.
pub trait EditIndexTrigger {
    fn notify_file_changed(&self, edit: EditIndexNotification<'_>) -> Result<(), LifecycleError>;
}

/// Keep an already-composed response unchanged, with a separate notification diagnostic.
pub fn notify_resolved_edit<R>(
    response: R,
    trigger: &impl EditIndexTrigger,
    edit: EditIndexNotification<'_>,
) -> (R, Result<(), LifecycleError>) {
    (response, trigger.notify_file_changed(edit))
}
