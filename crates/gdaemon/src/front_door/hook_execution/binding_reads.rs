//! The hub reads that bind a hook to its project and its session.

use gobby_core::admission::AgentClaims;
use gobby_core::domain_error::DomainError;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::{FenceCapture, Pool};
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
use std::sync::OnceLock;
use uuid::Uuid;

use super::failures::{NO_ANSWER, undecided};
use super::{PassBinding, failed, unavailable};

/// The hub reads resolution runs on. A failed session read warns and answers `None`,
/// preserving Python's fallback. The checkout read and the cwd read fail closed. In a hook that
/// decides on a tool every read ends at the hook's cutoff, and [`Self::undecided`] tells that a
/// session read failed: the fallback could name a project whose rules are not the session's.
pub(super) struct BindingReads<'a> {
    rows: &'a HookRows<'a>,
    pool: &'a Pool,
    undecided: OnceLock<AdapterExecutionError>,
}

impl<'a> BindingReads<'a> {
    pub(super) fn new(rows: &'a HookRows<'a>, pool: &'a Pool) -> Self {
        Self {
            rows,
            pool,
            undecided: OnceLock::new(),
        }
    }

    /// The refusal of a hook that must not decide on the project these reads resolved.
    pub(super) fn undecided(self) -> Result<(), AdapterExecutionError> {
        self.undecided.into_inner().map_or(Ok(()), Err)
    }

    async fn owned<E>(
        &self,
        read: impl Future<Output = Result<Option<SessionRow>, E>>,
        path: &'static str,
    ) -> Option<OwnedRow> {
        match binding_read(read, path).await {
            Ok(row) => owned(row),
            Err(refusal) => {
                // The first refusal stands for every later one.
                let _ = self.undecided.set(refusal);
                None
            }
        }
    }
}

impl HookProjectReads for BindingReads<'_> {
    fn session<'a>(&'a self, session_id: &'a str) -> BoxFut<'a, Option<OwnedRow>> {
        Box::pin(async move {
            let id = Uuid::parse_str(session_id).ok()?;
            self.owned(self.rows.get(id), "session").await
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
                .find_active_by_external_id(external_id, source, "terminal");
            self.owned(row, "active_session").await
        })
    }

    fn recover_session<'a>(
        &'a self,
        external_id: &'a str,
        source: &'a str,
    ) -> BoxFut<'a, Option<OwnedRow>> {
        Box::pin(async move {
            let row = self.rows.try_recover_session(HookExternalSession {
                external_id,
                source,
                project_id: None,
                session_type: Some("terminal"),
            });
            self.owned(row, "recover_session").await
        })
    }

    fn checkout_rows(&self, machine: Uuid) -> BoxFut<'_, Result<Vec<CheckoutRow>, ProjectError>> {
        Box::pin(async move {
            FenceCapture::cut(checkouts_for_machine(self.pool, machine))
                .await
                .map_err(|error| ProjectError::ReadUnavailable(error.to_string()))?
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

/// One session read. A failed one warns; a hook that decides on a tool is refused, and any other
/// hook goes on without the row.
async fn binding_read<T, E>(
    read: impl Future<Output = Result<Option<T>, E>>,
    path: &'static str,
) -> Result<Option<T>, AdapterExecutionError> {
    if let Ok(Ok(row)) = FenceCapture::cut(read).await {
        return Ok(row);
    }
    tracing::warn!(target: "gobby.hooks", parent: None, "hook binding read failed: {path}");
    match FenceCapture::cutoff() {
        Some(_) => Err(unavailable(NO_ANSWER)),
        None => Ok(None),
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
    let row = binding_read(rows.get(session), "trusted_row")
        .await
        .ok()??;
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
) -> Result<Option<SessionRow>, AdapterExecutionError> {
    let Some(id) = id.and_then(|id| Uuid::parse_str(id).ok()) else {
        return Ok(None);
    };
    let row = binding_read(rows.get(id), "bound_session").await?;
    Ok(row.filter(|row| {
        row.machine_id == machine && row.external_id == external_id && row.source == source.as_str()
    }))
}

/// The row of `machine` that a verified run's credential names by itself.
pub(super) async fn proven_row(
    rows: &HookRows<'_>,
    id: Option<&str>,
    machine: Uuid,
) -> Result<Option<SessionRow>, AdapterExecutionError> {
    let Some(id) = id.and_then(|id| Uuid::parse_str(id).ok()) else {
        return Ok(None);
    };
    let row = binding_read(rows.get(id), "proven_row").await?;
    Ok(row.filter(|row| row.machine_id == machine))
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
    bound_session(rows, Some(&agent.session_id), hub, external_id, source)
        .await
        .ok()?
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
    let known = FenceCapture::cut(async {
        Ok::<_, DomainError>(
            binding.rows.find_by_external_id(query).await?.is_some()
                || binding.rows.recover_session(query).await?.is_some(),
        )
    });
    let Ok(Ok(known)) = known.await else {
        return Err(undecided("could not look up hook session"));
    };
    if known {
        return Ok(());
    }
    Err(failed(format!(
        "Session {} belongs to machine {machine}, not current machine {}",
        event.session_id, binding.hub
    )))
}
