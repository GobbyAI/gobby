//! Identity and disposition of an admitted SessionStart before lifecycle effects.

use gobby_core::{hook_ledger::EpochScope, route_family::BoxFut};
use gobby_ingress::seams::HandlerError;
use gobby_workflows::event::{HookEvent, SessionSource};
use serde_json::{Map, Value};
use uuid::Uuid;

pub mod native;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StartRow {
    pub id: Uuid,
    pub external_id: String,
    pub machine_id: Uuid,
    pub project_id: Uuid,
    pub source: SessionSource,
    pub kind: StartRowKind,
    pub status: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StartRowKind {
    Terminal,
    WebChat,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StartLookup<'a> {
    Id(Uuid),
    Exact {
        project: Uuid,
        external_id: &'a str,
        kind: StartRowKind,
    },
    AcrossProjects {
        external_id: &'a str,
        machine: Uuid,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StartMode {
    Startup,
    New,
    Resume,
    Clear,
    Compact,
    Other(String),
}

impl StartMode {
    pub(super) fn from_reported(source: &str) -> Self {
        match source {
            "startup" => Self::Startup,
            "new" => Self::New,
            "resume" => Self::Resume,
            "clear" => Self::Clear,
            "compact" => Self::Compact,
            other => Self::Other(other.to_owned()),
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Startup => "startup",
            Self::New => "new",
            Self::Resume => "resume",
            Self::Clear => "clear",
            Self::Compact => "compact",
            Self::Other(source) => source,
        }
    }

    fn is_startup(&self) -> bool {
        gobby_ingress::sessions::startup_deferral::STARTUP_SOURCES.contains(&self.as_str())
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum StartDisposition {
    Skip,
    Refuse(String),
    Defer,
    PreCreated(StartRow),
    Materialize {
        mode: StartMode,
        row: Option<StartRow>,
        clear_owner: Option<StartRow>,
    },
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ClearSeat {
    pub thread_id: Option<String>,
    pub owner: Option<Uuid>,
    pub origin: Option<String>,
}

pub struct StartTerminal {
    pub context: Map<String, Value>,
    /// Session proven by the admitted caller or native terminal ownership service.
    pub verified_owner: Option<Uuid>,
}

#[derive(Debug, Eq, PartialEq)]
pub enum CompactMatch {
    None,
    Canonical(StartRow),
    Refuse(String),
}

pub trait StartAdmissionPorts: Sync {
    fn scope(&self) -> EpochScope;
    fn hub_machine(&self) -> Uuid;
    /// Project already resolved by admitted dispatch, if available.
    fn resolved_project(&self) -> Option<Uuid>;

    fn search_clear_seat<'a>(
        &'a self,
        event: &'a HookEvent,
    ) -> BoxFut<'a, Result<ClearSeat, HandlerError>>;

    fn enrich_terminal<'a>(
        &'a self,
        event: &'a HookEvent,
        clear_seat: Option<&'a ClearSeat>,
    ) -> BoxFut<'a, StartTerminal>;

    fn lookup<'a>(
        &'a self,
        event: &'a HookEvent,
        query: StartLookup<'a>,
    ) -> BoxFut<'a, Result<Option<StartRow>, HandlerError>>;

    fn bind_launch<'a>(
        &'a self,
        event: &'a HookEvent,
        row: &'a StartRow,
    ) -> BoxFut<'a, Result<(), HandlerError>>;

    fn resolve_project<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<Option<Uuid>, HandlerError>>;

    fn match_compact<'a>(
        &'a self,
        event: &'a HookEvent,
        selected: Option<&'a StartRow>,
    ) -> BoxFut<'a, Result<CompactMatch, HandlerError>>;

    fn stop_spawned_clear<'a>(
        &'a self,
        row: &'a StartRow,
    ) -> BoxFut<'a, Result<bool, HandlerError>>;

    fn record_deferral<'a>(
        &'a self,
        event: &'a HookEvent,
        reported: &'a StartMode,
    ) -> BoxFut<'a, Result<(), HandlerError>>;
}

#[cfg(test)]
pub async fn admit_session_start_with_compact_witness(
    event: &mut HookEvent,
    ports: &impl StartAdmissionPorts,
) -> Result<(StartDisposition, bool), HandlerError> {
    admit_session_start_verified(event, ports)
        .await
        .map(|(disposition, witness)| (disposition, witness.is_some()))
}

pub async fn admit_session_start(
    event: &mut HookEvent,
    ports: &impl StartAdmissionPorts,
) -> Result<StartDisposition, HandlerError> {
    admit_session_start_verified(event, ports)
        .await
        .map(|(disposition, _)| disposition)
}

pub(super) async fn admit_session_start_verified(
    event: &mut HookEvent,
    ports: &impl StartAdmissionPorts,
) -> Result<(StartDisposition, Option<super::materialize::CompactWitness>), HandlerError> {
    let scope = ports.scope();
    let machine = match scope {
        EpochScope::Local => ports.hub_machine(),
        EpochScope::Remote(machine) => machine,
    };
    if event
        .machine_id
        .as_deref()
        .and_then(|id| Uuid::parse_str(id).ok())
        != Some(machine)
    {
        return Err(HandlerError::Ingress {
            reason: "SessionStart machine does not match the admitted scope".into(),
        });
    }
    let external = event.session_id.trim();
    if matches!(scope, EpochScope::Remote(_))
        || event
            .metadata
            .get("_native_subagent_binding")
            .is_some_and(python_truthy)
        || external.is_empty()
    {
        return Ok((StartDisposition::Skip, None));
    }
    let external = external.to_owned();
    let resolved = ports.resolved_project();
    event.project_id = resolved.map(|project| project.to_string());
    event.data.remove("project_id");
    let reported = StartMode::from_reported(
        event
            .data
            .get("source")
            .and_then(Value::as_str)
            .unwrap_or("startup"),
    );
    let clear = reported == StartMode::Clear;
    let clear_seat = if clear && event.source == SessionSource::Codex {
        Some(ports.search_clear_seat(event).await?)
    } else {
        None
    };
    let StartTerminal {
        mut context,
        verified_owner,
    } = ports.enrich_terminal(event, clear_seat.as_ref()).await;
    let acp_child = context.get("gobby_acp_child").and_then(Value::as_str) == Some("1");
    context.remove("gobby_session_id");
    if let Some(owner) = verified_owner {
        context.insert("gobby_session_id".into(), Value::String(owner.to_string()));
    }
    event
        .data
        .insert("terminal_context".into(), Value::Object(context));
    if acp_child {
        return Ok((StartDisposition::Skip, None));
    }

    if !clear {
        let direct = if let Ok(id) = Uuid::parse_str(&external) {
            best_effort_lookup(ports, event, StartLookup::Id(id), machine, resolved).await
        } else {
            None
        };
        if let Some(row) = direct
            .filter(|row| verified_owner == Some(row.id) && is_current_or_unbound(row, &external))
        {
            if let Some(disposition) = precreated_disposition(row, &reported) {
                return Ok((disposition, None));
            }
        } else if let Some(id) = verified_owner
            && let Some(row) =
                best_effort_lookup(ports, event, StartLookup::Id(id), machine, resolved).await
            && is_current_or_unbound(&row, &external)
            && let Some(disposition) = precreated_disposition(row, &reported)
        {
            match disposition {
                StartDisposition::PreCreated(mut row) => {
                    if ports.bind_launch(event, &row).await.is_ok() {
                        row.external_id.clone_from(&external);
                        return Ok((StartDisposition::PreCreated(row), None));
                    }
                    tracing::debug!("SessionStart launch binding failed");
                }
                other => return Ok((other, None)),
            }
        }
    }

    let project = match resolved {
        Some(project) => project,
        None => match ports.resolve_project(event).await? {
            Some(project) => project,
            None => return Ok((StartDisposition::Skip, None)),
        },
    };
    let project_text = project.to_string();
    event.project_id = Some(project_text.clone());
    event
        .data
        .insert("project_id".into(), Value::String(project_text));
    let exact = |kind| StartLookup::Exact {
        project,
        external_id: &external,
        kind,
    };
    if !clear
        && let Some(row) = best_effort_lookup(
            ports,
            event,
            exact(StartRowKind::WebChat),
            machine,
            Some(project),
        )
        .await
        && verified_owner == Some(row.id)
    {
        return Ok((StartDisposition::PreCreated(row), None));
    }
    let (mut row, lookup_failed) = if clear {
        (None, false)
    } else {
        let result = match scoped_lookup(
            ports,
            event,
            exact(StartRowKind::Terminal),
            machine,
            Some(project),
        )
        .await
        {
            Ok(None) => scoped_lookup(
                ports,
                event,
                StartLookup::AcrossProjects {
                    external_id: &external,
                    machine,
                },
                machine,
                None,
            )
            .await
            .map(|candidate| candidate.filter(|row| verified_owner == Some(row.id))),
            result => result,
        };
        match result {
            Ok(row) => (row, false),
            Err(_) => {
                tracing::debug!("SessionStart terminal lookup failed");
                (None, true)
            }
        }
    };
    let mut mode = reported.clone();
    let mut compact = None;
    if !clear
        && !lookup_failed
        && !mode.is_startup()
        && (mode != StartMode::Resume || row.is_some())
    {
        match ports.match_compact(event, row.as_ref()).await {
            Ok(CompactMatch::Refuse(reason)) => {
                return Ok((StartDisposition::Refuse(reason), None));
            }
            Ok(CompactMatch::Canonical(candidate))
                if owns_row(&candidate, machine, event.source, Some(project))
                    && candidate.kind == StartRowKind::Terminal =>
            {
                // Droid names the conversation it compacted; the row follows only from its own
                // (_session_start/flow.py:315-318).
                let rotated = event.source == SessionSource::Droid
                    && external != candidate.external_id
                    && event
                        .data
                        .get("previous_session_id")
                        .and_then(Value::as_str)
                        == Some(candidate.external_id.as_str());
                compact = Some(super::materialize::CompactWitness {
                    session_id: candidate.id,
                    previous_external_id: candidate.external_id.clone(),
                    rotated_external_id: rotated.then(|| external.clone()),
                });
                row = Some(candidate);
                mode = StartMode::Compact;
                event
                    .data
                    .insert("source".into(), Value::String("compact".into()));
            }
            Ok(_) if mode == StartMode::Compact && row.is_none() => {
                tracing::warn!(
                    target: "gobby.hooks",
                    session_id = %event.session_id,
                    "Compact restart found no persisted session"
                );
                mode = StartMode::Startup;
                event
                    .data
                    .insert("source".into(), Value::String("startup".into()));
            }
            Ok(_) => {}
            Err(_) => tracing::debug!("SessionStart compact lookup failed"),
        }
    }

    let fresh = row.is_none()
        && (mode.is_startup() || matches!(mode, StartMode::Clear | StartMode::Resume));
    let clear_owner = if fresh && let Some(id) = verified_owner {
        scoped_lookup(ports, event, StartLookup::Id(id), machine, Some(project))
            .await?
            .filter(|owner| clear || !is_current_or_unbound(owner, &external))
    } else {
        None
    };
    if let Some(owner) = &clear_owner
        && ports.stop_spawned_clear(owner).await?
    {
        return Ok((
            StartDisposition::Refuse("Clear ends this spawned agent run.".into()),
            None,
        ));
    }
    if fresh {
        strip_inherited_launch(event);
        if mode.is_startup() {
            if gobby_ingress::sessions::startup_deferral::is_cli_startup(
                event,
                Some(reported.as_str()),
            ) && ports.record_deferral(event, &reported).await.is_err()
            {
                tracing::warn!("Could not record the SessionStart startup mark");
            }
            return Ok((StartDisposition::Defer, None));
        }
    }
    Ok((
        StartDisposition::Materialize {
            mode,
            row,
            clear_owner,
        },
        compact,
    ))
}

fn precreated_disposition(row: StartRow, reported: &StartMode) -> Option<StartDisposition> {
    if matches!(row.status.as_deref(), Some("expired" | "deleted")) {
        return (!matches!(reported, StartMode::Resume | StartMode::Compact))
            .then_some(StartDisposition::Skip);
    }
    Some(StartDisposition::PreCreated(row))
}

fn is_current_or_unbound(row: &StartRow, external: &str) -> bool {
    row.external_id == external || Uuid::parse_str(&row.external_id).ok() == Some(row.id)
}

fn owns_row(row: &StartRow, machine: Uuid, source: SessionSource, project: Option<Uuid>) -> bool {
    row.machine_id == machine
        && row.source == source
        && project.is_none_or(|project| row.project_id == project)
}

async fn scoped_lookup(
    ports: &impl StartAdmissionPorts,
    event: &HookEvent,
    query: StartLookup<'_>,
    machine: Uuid,
    project: Option<Uuid>,
) -> Result<Option<StartRow>, HandlerError> {
    Ok(ports.lookup(event, query).await?.filter(|row| {
        owns_row(row, machine, event.source, project)
            && match query {
                StartLookup::Id(id) => row.id == id,
                StartLookup::Exact {
                    external_id, kind, ..
                } => row.external_id == external_id && row.kind == kind,
                StartLookup::AcrossProjects { external_id, .. } => {
                    row.external_id == external_id && row.kind == StartRowKind::Terminal
                }
            }
    }))
}

async fn best_effort_lookup(
    ports: &impl StartAdmissionPorts,
    event: &HookEvent,
    query: StartLookup<'_>,
    machine: Uuid,
    project: Option<Uuid>,
) -> Option<StartRow> {
    match scoped_lookup(ports, event, query, machine, project).await {
        Ok(row) => row,
        Err(_) => {
            tracing::debug!("SessionStart pre-created row lookup failed");
            None
        }
    }
}

fn python_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

pub(super) fn strip_inherited_launch(event: &mut HookEvent) {
    for key in [
        "parent_session_id",
        "workflow_name",
        "agent_depth",
        "agent_name_override",
        "skip_default_agent_activation",
    ] {
        event.data.remove(key);
    }
    event.task_id = None;
    event.metadata.remove("_task_title");
    event.metadata.remove("_parent_session_id");
}

#[cfg(test)]
#[path = "admission/tests.rs"]
mod tests;
