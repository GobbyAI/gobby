//! Dormant Sessions reads for hook preparation.

use gobby_ingress::pipeline::DispatchError;
use gobby_ingress::sessions::lookup::BindingRow;
use gobby_ingress::sessions::preparation::{SelectedSession, Selection, SessionCandidate};
use gobby_sessions::hook_rows::{HookExternalSession, HookRows};
use gobby_workflows::{
    engine::driver::PassProject,
    event::{HookEvent, SessionSource},
};
use uuid::Uuid;

/// Select an existing row using the admitted dispatch machine and rule-pass project.
/// The caller supplies both identities from admission, before any owner binding.
pub async fn read_preparation_selection(
    rows: &HookRows<'_>,
    machine: Uuid,
    project: PassProject,
    event: &HookEvent,
    selection: Selection<'_>,
) -> Result<SelectedSession, DispatchError> {
    let PassProject::Project(project) = project else {
        return Err(DispatchError::CallerScopeRefused);
    };
    let row = match selection {
        Selection::PlatformId(id) => {
            let Ok(id) = Uuid::parse_str(id) else {
                return Ok(SelectedSession::Miss);
            };
            rows.get(id).await
        }
        Selection::Exact if event.session_id.is_empty() => return Ok(SelectedSession::Miss),
        Selection::Exact => {
            rows.find_by_external_id(HookExternalSession {
                external_id: &event.session_id,
                source: event.source.as_str(),
                project_id: Some(project),
                session_type: Some("terminal"),
            })
            .await
        }
        _ => return Err(DispatchError::SeamUnavailable),
    }
    .map_err(|_| DispatchError::SeamUnavailable)?;
    let Some(row) = row.filter(|row| row.machine_id == machine && row.project_id == project) else {
        return Ok(SelectedSession::Miss);
    };
    // Exact lookup follows Sessions' registration-cache eligibility. Explicit IDs
    // may name a retired row because the preparation owner can later revive it.
    if selection == Selection::Exact && matches!(row.status.as_deref(), Some("expired" | "deleted"))
    {
        return Ok(SelectedSession::Miss);
    }
    // A mismatched Grok hint is inherited and requires the separate native-child proof.
    if matches!(selection, Selection::PlatformId(_))
        && event.source == SessionSource::Grok
        && !event.session_id.is_empty()
        && event.session_id != row.external_id
    {
        return Ok(SelectedSession::Miss);
    }
    Ok(SelectedSession::Candidate(SessionCandidate {
        row: BindingRow {
            id: row.id.to_string(),
            machine_id: Some(row.machine_id.to_string()),
            session_type: row.session_type,
            terminal_context: row.terminal_context,
        },
        expected_run_id: row.agent_run_id.map(|id| id.to_string()),
    }))
}
