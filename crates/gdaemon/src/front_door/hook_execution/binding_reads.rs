//! The hub reads that bind a hook to its project and its session.

use gobby_core::admission::AgentClaims;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_ingress::adapter_execution::AdapterExecutionError;
use gobby_ingress::cwd_marker_checkout::CwdMarker;
use gobby_ingress::project::{HookProjectReads, OwnedRow, ProjectError};
use gobby_ingress::project_checkouts::{CheckoutRow, checkouts_for_machine};
use gobby_sessions::hook_rows::{HookExternalSession, HookRows};
use gobby_sessions::model::SessionRow;
use gobby_workflows::event::{HookEvent, HookEventType, SessionSource};
use serde_json::Value;
use std::path::Path;
use uuid::Uuid;

use super::{PassBinding, failed};

/// The hub reads resolution runs on. A failed session read warns and answers `None`,
/// preserving Python's fallback. The checkout read and the cwd read fail closed.
pub(super) struct BindingReads<'a> {
    pub(super) rows: &'a HookRows<'a>,
    pub(super) pool: &'a Pool,
}

impl HookProjectReads for BindingReads<'_> {
    fn session<'a>(&'a self, session_id: &'a str) -> BoxFut<'a, Option<OwnedRow>> {
        Box::pin(async move {
            let id = Uuid::parse_str(session_id).ok()?;
            owned(binding_read(self.rows.get(id).await, "session"))
        })
    }

    /// Documented difference: Python's process-wide registration cache has no binding
    /// here, so the cached read answers nothing and the hub reads below decide.
    fn cached_session<'a>(
        &'a self,
        _external_id: &'a str,
        _source: &'a str,
    ) -> BoxFut<'a, Option<OwnedRow>> {
        Box::pin(async { None })
    }

    /// Python's `find_active_by_external_id`: an ended session names no project here.
    fn active_session<'a>(
        &'a self,
        external_id: &'a str,
        source: &'a str,
    ) -> BoxFut<'a, Option<OwnedRow>> {
        Box::pin(async move {
            let row = self
                .rows
                .find_active_by_external_id(external_id, source, "terminal")
                .await;
            owned(binding_read(row, "active_session"))
        })
    }

    fn recover_session<'a>(
        &'a self,
        external_id: &'a str,
        source: &'a str,
    ) -> BoxFut<'a, Option<OwnedRow>> {
        Box::pin(async move {
            let row = self
                .rows
                .try_recover_session(HookExternalSession {
                    external_id,
                    source,
                    project_id: None,
                    session_type: Some("terminal"),
                })
                .await;
            owned(binding_read(row, "recover_session"))
        })
    }

    fn checkout_rows(&self, machine: Uuid) -> BoxFut<'_, Result<Vec<CheckoutRow>, ProjectError>> {
        Box::pin(async move {
            checkouts_for_machine(self.pool, machine)
                .await
                .map_err(|error| ProjectError::ReadUnavailable(error.to_string()))
        })
    }

    /// Documented difference (ruling e764e5f9): no current project context binds here.
    fn current_context(&self) -> Option<String> {
        None
    }

    fn cwd_project(&self, cwd: &str) -> Result<CwdMarker, ProjectError> {
        project_json_marker(Path::new(cwd))
            .ok_or_else(|| ProjectError::NoProjectJson(cwd.to_owned()))
    }
}

fn binding_read<T, E>(result: Result<Option<T>, E>, path: &'static str) -> Option<T> {
    match result {
        Ok(row) => row,
        Err(_) => {
            tracing::warn!(target: "gobby.hooks", parent: None, "hook binding read failed: {path}");
            None
        }
    }
}

fn owned(row: Option<SessionRow>) -> Option<OwnedRow> {
    row.map(|row| OwnedRow {
        project_id: Some(row.project_id.to_string()),
        machine_id: Some(row.machine_id.to_string()),
    })
}

/// Python's `find_project_root` and `get_project_context` for a hook cwd
/// (src/gobby/utils/project_context.py:67-146): resolve the cwd, walk up to the first
/// `.gobby/project.json`, and read its `id`, stripped and non-empty (`_as_nonempty_str`),
/// its root (`project_path`) and its string `name`. Only `project.json` counts.
fn project_json_marker(cwd: &Path) -> Option<CwdMarker> {
    let resolved = std::fs::canonicalize(cwd)
        .or_else(|_| std::path::absolute(cwd))
        .ok()?;
    let root = resolved
        .ancestors()
        .find(|dir| dir.join(".gobby").join("project.json").exists())?;
    let text = std::fs::read_to_string(root.join(".gobby").join("project.json")).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    let id = value
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())?;
    Some(CwdMarker {
        id: id.to_owned(),
        root: root.to_string_lossy().into_owned(),
        name: value.get("name").and_then(Value::as_str).map(str::to_owned),
    })
}

/// The row of the web-chat runtime's trusted `session`, for the in-process lifecycle route
/// alone: only on the hub's own scope, owned by `machine` and served by `source`. No CLI
/// session id is compared, because the trusted runtime names the row itself, and nothing the
/// payload names binds it.
pub(super) async fn trusted_row(
    rows: &HookRows<'_>,
    scope: EpochScope,
    session: Uuid,
    machine: Uuid,
    source: SessionSource,
) -> Option<SessionRow> {
    if scope != EpochScope::Local {
        return None;
    }
    let row = binding_read(rows.get(session).await, "trusted_row")?;
    (row.machine_id == machine && row.source == source.as_str()).then_some(row)
}

/// The row of the session `id` names, only when it belongs to `machine` and carries this
/// hook's CLI session id and source.
pub(super) async fn bound_session(
    rows: &HookRows<'_>,
    id: Option<&str>,
    machine: Uuid,
    external_id: &str,
    source: SessionSource,
) -> Option<SessionRow> {
    let id = Uuid::parse_str(id?).ok()?;
    let row = binding_read(rows.get(id).await, "bound_session")?;
    (row.machine_id == machine && row.external_id == external_id && row.source == source.as_str())
        .then_some(row)
}

/// The row of `machine` that a verified run's credential names by itself.
pub(super) async fn proven_row(
    rows: &HookRows<'_>,
    id: Option<&str>,
    machine: Uuid,
) -> Option<SessionRow> {
    let id = Uuid::parse_str(id?).ok()?;
    let row = binding_read(rows.get(id).await, "proven_row")?;
    (row.machine_id == machine).then_some(row)
}

/// The hub's row of the CLI session `external_id`, which a token minted on the hub proves.
pub(super) async fn proven_session(
    rows: &HookRows<'_>,
    hub: Uuid,
    agent: Option<&AgentClaims>,
    external_id: &str,
    source: SessionSource,
) -> Option<SessionRow> {
    let agent =
        agent.filter(|agent| Uuid::parse_str(&agent.machine_id).is_ok_and(|id| id == hub))?;
    bound_session(rows, Some(&agent.session_id), hub, external_id, source).await
}

/// Claude's node pre-tool delivery cannot auto-register a missing session on the hub.
pub(super) async fn refuse_missing_claude_node_session(
    binding: &PassBinding<'_>,
    event: &HookEvent,
    project: Uuid,
) -> Result<(), AdapterExecutionError> {
    let EpochScope::Remote(machine) = binding.scope else {
        return Ok(());
    };
    if machine == binding.hub
        || event.source != SessionSource::Claude
        || event.event_type != HookEventType::BeforeTool
        || event.session_id.is_empty()
        || event
            .data
            .get("terminal_context")
            .and_then(|context| context.get("gobby_acp_child"))
            .and_then(Value::as_str)
            == Some("1")
    {
        return Ok(());
    }
    let query = HookExternalSession {
        external_id: &event.session_id,
        source: event.source.as_str(),
        project_id: Some(project),
        session_type: Some("terminal"),
    };
    let lookup_error = |_| failed("could not look up hook session");
    if binding
        .rows
        .find_by_external_id(query)
        .await
        .map_err(lookup_error)?
        .is_some()
        || binding
            .rows
            .recover_session(query)
            .await
            .map_err(lookup_error)?
            .is_some()
    {
        return Ok(());
    }
    Err(failed(format!(
        "Session {} belongs to machine {machine}, not current machine {}",
        event.session_id, binding.hub
    )))
}
