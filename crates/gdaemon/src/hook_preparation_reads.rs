//! Dormant Sessions reads for hook preparation.

use gobby_ingress::pipeline::DispatchError;
use gobby_ingress::sessions::preparation::{SelectedSession, Selection};
use gobby_sessions::hook_rows::HookRows;
use gobby_workflows::{engine::driver::PassProject, event::HookEvent};
use uuid::Uuid;

/// Select an existing row using the admitted dispatch machine and rule-pass project.
pub async fn read_preparation_selection(
    _rows: &HookRows<'_>,
    _machine: Uuid,
    _project: PassProject,
    _event: &HookEvent,
    _selection: Selection<'_>,
) -> Result<SelectedSession, DispatchError> {
    Err(DispatchError::SeamUnavailable)
}
