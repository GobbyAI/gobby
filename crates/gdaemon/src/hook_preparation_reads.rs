//! Dormant Sessions reads for hook preparation.

use gobby_core::route_family::BoxFut;
use gobby_ingress::pipeline::DispatchError;
use gobby_ingress::pipeline::project::{ProjectCheckout, ProjectReads, ProjectSession};
use gobby_ingress::sessions::lookup::BindingRow;
use gobby_ingress::sessions::preparation::{SelectedSession, Selection, SessionCandidate};
use gobby_sessions::hook_rows::{CompactSelection, HookExternalSession, HookRows};
use gobby_sessions::model::SessionRow;
use gobby_workflows::{
    engine::driver::PassProject,
    event::{HookEvent, SessionSource},
};
use serde_json::{Value, json};
use uuid::Uuid;

pub(crate) struct PreparationProjectReads<'a> {
    pub rows: &'a HookRows<'a>,
    pub remaining: &'a dyn ProjectReads,
}

impl ProjectReads for PreparationProjectReads<'_> {
    fn by_session_id<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFut<'a, Result<Option<ProjectSession>, DispatchError>> {
        self.remaining.by_session_id(session_id)
    }

    fn cached_session<'a>(
        &'a self,
        event: &'a HookEvent,
    ) -> BoxFut<'a, Result<Option<ProjectSession>, DispatchError>> {
        Box::pin(async move {
            let row = self
                .rows
                .cached_session_row(HookExternalSession {
                    external_id: &event.session_id,
                    source: event.source.as_str(),
                    project_id: None,
                    session_type: Some("terminal"),
                })
                .await
                .map_err(|error| DispatchError::ProjectUnavailable {
                    reason: error.to_string(),
                })?;
            match row {
                Some(row) => Ok(Some(ProjectSession {
                    machine_id: Some(row.machine_id.to_string()),
                    project_id: Some(row.project_id.to_string()),
                    cached_candidate: Some(session_candidate(row)),
                })),
                None => self.remaining.cached_session(event).await,
            }
        })
    }

    fn active_session<'a>(
        &'a self,
        event: &'a HookEvent,
    ) -> BoxFut<'a, Result<Option<ProjectSession>, DispatchError>> {
        self.remaining.active_session(event)
    }

    fn recover_session<'a>(
        &'a self,
        event: &'a HookEvent,
    ) -> BoxFut<'a, Result<Option<ProjectSession>, DispatchError>> {
        self.remaining.recover_session(event)
    }

    fn checkouts<'a>(
        &'a self,
        machine_id: &'a str,
    ) -> BoxFut<'a, Result<Vec<ProjectCheckout>, DispatchError>> {
        self.remaining.checkouts(machine_id)
    }

    fn current_context(&self) -> BoxFut<'_, Result<Option<String>, DispatchError>> {
        self.remaining.current_context()
    }

    fn local_project<'a>(
        &'a self,
        cwd: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<String>, DispatchError>> {
        self.remaining.local_project(cwd)
    }
}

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
    let query = HookExternalSession {
        external_id: &event.session_id,
        source: event.source.as_str(),
        project_id: Some(project),
        session_type: Some("terminal"),
    };
    let context = event
        .data
        .get("terminal_context")
        .and_then(Value::as_object);
    let row = match selection {
        Selection::PlatformId(id) => {
            let Ok(id) = Uuid::parse_str(id) else {
                return Ok(SelectedSession::Miss);
            };
            rows.get(id).await
        }
        Selection::ProjectCache(cached) => {
            return Ok(cached
                .filter(|cached| {
                    cached.project_id == project
                        && cached
                            .candidate
                            .row
                            .machine_id
                            .as_deref()
                            .and_then(|id| Uuid::parse_str(id).ok())
                            == Some(machine)
                        && cached.candidate.row.session_type == "terminal"
                })
                .map_or(SelectedSession::Miss, |cached| {
                    SelectedSession::Candidate(cached.candidate.clone())
                }));
        }
        Selection::Mapping | Selection::Exact | Selection::Recover
            if event.session_id.is_empty() =>
        {
            return Ok(SelectedSession::Miss);
        }
        Selection::Mapping => rows.cached_session_row(query).await,
        Selection::Exact => rows.find_by_external_id(query).await,
        Selection::Recover => {
            rows.recover_preparation_row(machine, project, &event.session_id)
                .await
        }
        Selection::NativeGrokChild => {
            let Some(context) = context.filter(|_| event.source == SessionSource::Grok) else {
                return Ok(SelectedSession::Miss);
            };
            rows.native_child_owner(machine, project, query, context)
                .await
        }
        Selection::Compact => {
            let Some(context) = context else {
                return Ok(SelectedSession::Miss);
            };
            match rows
                .compact_preparation_row(machine, project, query.source, context)
                .await
                .map_err(|_| DispatchError::SeamUnavailable)?
            {
                CompactSelection::Candidate(row) => Ok(Some(*row)),
                CompactSelection::Miss => return Ok(SelectedSession::Miss),
                CompactSelection::Ambiguous(ids) => {
                    return Ok(SelectedSession::CompactRefusal(json!({
                        "error": "Compact continuation matches multiple persisted sessions.",
                        "error_code": "compact_identity_ambiguous",
                        "conflicting_session_ids": ids,
                    })));
                }
            }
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
    Ok(SelectedSession::Candidate(session_candidate(row)))
}

fn session_candidate(row: SessionRow) -> SessionCandidate {
    SessionCandidate {
        row: BindingRow {
            id: row.id.to_string(),
            machine_id: Some(row.machine_id.to_string()),
            session_type: row.session_type,
            terminal_context: row.terminal_context,
        },
        expected_run_id: row.agent_run_id.map(|id| id.to_string()),
    }
}
