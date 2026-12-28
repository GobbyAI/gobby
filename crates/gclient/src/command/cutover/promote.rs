//! Cutover's workspace promotion boundary.

use gobby_core::installed_set::promotion::stamps::WorkspaceRequest;

pub(super) fn workspace(
    _request: WorkspaceRequest<'_>,
    _stop: impl FnOnce() -> Result<(), String>,
    _start: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    Err("workspace cutover promotion is unavailable".into())
}
