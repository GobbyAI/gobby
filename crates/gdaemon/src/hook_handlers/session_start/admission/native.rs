//! Dormant bridge to the native SessionStart read and startup-mark owners.

use chrono::Utc;
use gobby_agents::spawned_clear::{ClearedSession, SpawnedClear, schedule_spawned_clear};
use gobby_core::{domain_error::DomainError, postgres_pool::Pool};
use gobby_ingress::{
    pipeline::project::{ProjectReads, resolve_project},
    sessions::startup_deferral::{StartupMarkWriter, record_deferred_startup},
};
use gobby_sessions::{
    hook_rows::{CompactSelection, HookExternalSession, HookRows},
    model::SessionRow,
    register::past_revival_horizon,
    variables::stored_variables,
};
use gobby_workflows::engine::driver::PassProject;

use super::{
    BoxFut, ClearSeat, CompactMatch, EpochScope, HandlerError, HookEvent, Map, SessionSource,
    StartAdmissionPorts, StartLookup, StartMode, StartRow, StartRowKind, StartTerminal, Uuid,
    Value,
};

/// Request-local ownership services supplied by the hook composition.
pub trait StartAuthority: Sync {
    /// Resolve clear origin through the native seat owner. Payload hints supply no proof.
    fn search_clear_seat<'a>(
        &'a self,
        event: &'a HookEvent,
    ) -> BoxFut<'a, Result<ClearSeat, HandlerError>>;

    /// Return terminal context with ownership fields derived from verified authority.
    fn enrich_terminal<'a>(
        &'a self,
        event: &'a HookEvent,
        clear_seat: Option<&'a ClearSeat>,
    ) -> BoxFut<'a, StartTerminal>;
}

pub trait LaunchBinding: Sync {
    /// Compare the persisted identity and current ownership under the row lock.
    fn bind_launch<'a>(
        &'a self,
        row: &'a StartRow,
        observed_external_id: &'a str,
    ) -> BoxFut<'a, Result<bool, DomainError>>;
}

pub struct NativeStartAdmission<'a> {
    pub scope: EpochScope,
    pub hub_machine: Uuid,
    pub resolved_project: Option<Uuid>,
    pub pool: &'a Pool,
    pub rows: &'a HookRows<'a>,
    pub projects: &'a dyn ProjectReads,
    pub marks: &'a dyn StartupMarkWriter,
    pub authority: &'a dyn StartAuthority,
    pub launch_binding: Option<&'a dyn LaunchBinding>,
}

impl StartAdmissionPorts for NativeStartAdmission<'_> {
    fn scope(&self) -> EpochScope {
        self.scope
    }

    fn hub_machine(&self) -> Uuid {
        self.hub_machine
    }

    fn resolved_project(&self) -> Option<Uuid> {
        self.resolved_project
    }

    fn search_clear_seat<'a>(
        &'a self,
        event: &'a HookEvent,
    ) -> BoxFut<'a, Result<ClearSeat, HandlerError>> {
        self.authority.search_clear_seat(event)
    }

    fn enrich_terminal<'a>(
        &'a self,
        event: &'a HookEvent,
        clear_seat: Option<&'a ClearSeat>,
    ) -> BoxFut<'a, StartTerminal> {
        self.authority.enrich_terminal(event, clear_seat)
    }

    fn lookup<'a>(
        &'a self,
        event: &'a HookEvent,
        query: StartLookup<'a>,
    ) -> BoxFut<'a, Result<Option<StartRow>, HandlerError>> {
        Box::pin(async move {
            let source = event.source.as_str();
            let row = match query {
                StartLookup::Id(id) => self.rows.get(id).await,
                StartLookup::Exact {
                    project,
                    external_id,
                    kind,
                } => {
                    self.rows
                        .find_by_external_id(HookExternalSession {
                            project_id: Some(project),
                            source,
                            external_id,
                            session_type: Some(match kind {
                                StartRowKind::Terminal => "terminal",
                                StartRowKind::WebChat => "web_chat",
                            }),
                        })
                        .await
                }
                StartLookup::AcrossProjects {
                    external_id,
                    machine,
                } => {
                    self.rows
                        .find_by_external_id_any_project(
                            external_id,
                            source,
                            Some("terminal"),
                            machine,
                        )
                        .await
                }
            }
            .map_err(|_| unavailable("SessionStart session lookup failed"))?;
            Ok(row.and_then(start_row))
        })
    }

    fn bind_launch<'a>(
        &'a self,
        event: &'a HookEvent,
        row: &'a StartRow,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move {
            let binding = self
                .launch_binding
                .ok_or_else(|| unavailable("SessionStart launch binding is unavailable"))?;
            if binding
                .bind_launch(row, event.session_id.trim())
                .await
                .map_err(|_| unavailable("SessionStart launch binding failed"))?
            {
                Ok(())
            } else {
                Err(unavailable("SessionStart launch binding changed"))
            }
        })
    }

    fn resolve_project<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<Option<Uuid>, HandlerError>> {
        Box::pin(async move {
            let machine = self.hub_machine.to_string();
            // The fallback may use verified terminal ownership and project reads.
            // A platform hint belongs to the outer admitted dispatch, not this fallback.
            let platform = event.metadata.remove("_platform_session_id");
            let resolved = resolve_project(event, self.scope, &machine, self.projects).await;
            if let Some(platform) = platform {
                event
                    .metadata
                    .insert("_platform_session_id".into(), platform);
            }
            let resolved =
                resolved.map_err(|_| unavailable("SessionStart project resolution failed"))?;
            Ok(match resolved.project {
                PassProject::Project(project) => Some(project),
                PassProject::GlobalOnly => None,
            })
        })
    }

    fn match_compact<'a>(
        &'a self,
        event: &'a HookEvent,
        selected: Option<&'a StartRow>,
    ) -> BoxFut<'a, Result<CompactMatch, HandlerError>> {
        Box::pin(async move {
            let Some(project) = self.resolved_project.or_else(|| {
                event
                    .project_id
                    .as_deref()
                    .and_then(|id| Uuid::parse_str(id).ok())
            }) else {
                return Ok(CompactMatch::None);
            };
            let context = event
                .data
                .get("terminal_context")
                .and_then(Value::as_object);
            if let Some(context) = context {
                match self
                    .rows
                    .compact_preparation_row(
                        self.hub_machine,
                        project,
                        event.source.as_str(),
                        context,
                    )
                    .await
                    .map_err(|_| unavailable("SessionStart compact lookup failed"))?
                {
                    CompactSelection::Candidate(row) => {
                        return Ok(
                            start_row(*row).map_or(CompactMatch::None, CompactMatch::Canonical)
                        );
                    }
                    CompactSelection::Ambiguous(_) => {
                        return Ok(CompactMatch::Refuse("Compact restart terminal identity matches multiple persisted sessions.".into()));
                    }
                    CompactSelection::Miss => {}
                }
            }
            self.classify_selected_compact(event, selected, project, context)
                .await
        })
    }

    fn stop_spawned_clear<'a>(
        &'a self,
        row: &'a StartRow,
    ) -> BoxFut<'a, Result<bool, HandlerError>> {
        Box::pin(async move {
            let owner = self
                .rows
                .get(row.id)
                .await
                .map_err(|_| unavailable("SessionStart clear owner lookup failed"))?
                .filter(|owner| {
                    owner.machine_id == row.machine_id
                        && owner.project_id == row.project_id
                        && owner.source == row.source.as_str()
                        && owner.external_id == row.external_id
                })
                .ok_or_else(|| unavailable("SessionStart clear ownership changed"))?;
            if owner.agent_run_id.is_some()
                || owner.agent_depth.is_some_and(|depth| depth > 0)
                || owner
                    .spawned_by_agent_id
                    .as_deref()
                    .is_some_and(|id| !id.is_empty())
            {
                let clear = ClearedSession {
                    id: owner.id,
                    machine_id: owner.machine_id,
                    project_id: owner.project_id,
                    source: &owner.source,
                    external_id: &owner.external_id,
                    session_type: &owner.session_type,
                    status: owner.status.as_deref(),
                };
                return match schedule_spawned_clear(self.pool, &clear).await {
                    Ok(SpawnedClear::Scheduled { .. } | SpawnedClear::RunNotActive { .. }) => {
                        Ok(true)
                    }
                    _ => Err(unavailable(
                        "SessionStart spawned-clear cancellation is unavailable",
                    )),
                };
            }
            Ok(false)
        })
    }

    fn record_deferral<'a>(
        &'a self,
        event: &'a HookEvent,
        reported: &'a StartMode,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move {
            record_deferred_startup(
                self.marks,
                event,
                self.scope,
                &self.hub_machine.to_string(),
                Some(reported.as_str()),
            )
            .await;
            Ok(())
        })
    }
}

impl NativeStartAdmission<'_> {
    async fn classify_selected_compact(
        &self,
        event: &HookEvent,
        selected: Option<&StartRow>,
        project: Uuid,
        context: Option<&Map<String, Value>>,
    ) -> Result<CompactMatch, HandlerError> {
        let Some(selected) = selected.filter(|row| row.project_id == project) else {
            return Ok(CompactMatch::None);
        };
        let Some(row) = self
            .rows
            .get(selected.id)
            .await
            .map_err(|_| unavailable("SessionStart compact row read failed"))?
            .filter(|row| {
                row.machine_id == self.hub_machine
                    && row.project_id == project
                    && row.source == event.source.as_str()
                    && row.external_id == selected.external_id
                    && row.session_type == "terminal"
            })
        else {
            return Ok(CompactMatch::None);
        };
        let explicit = event.data.get("source").and_then(Value::as_str) == Some("compact");
        let marked = row.status.as_deref() == Some("expired")
            && !past_revival_horizon(&row, Utc::now())
            && self.has_compact_marker(row.id).await;
        if !explicit && !marked && row.status.as_deref() != Some("awaiting_handoff") {
            return Ok(CompactMatch::None);
        }
        if context
            .zip(row.terminal_context.as_ref().and_then(Value::as_object))
            .is_some_and(|(current, stored)| conflicting_terminal(row.id, current, stored))
        {
            return Ok(CompactMatch::Refuse(
                "Compact restart terminal identity does not match the persisted session.".into(),
            ));
        }
        Ok(start_row(row).map_or(CompactMatch::None, CompactMatch::Canonical))
    }

    async fn has_compact_marker(&self, id: Uuid) -> bool {
        match self
            .pool
            .read_snapshot(async |txn| stored_variables(txn, id).await)
            .await
        {
            Ok(variables) => {
                variables.get("handoff_source").and_then(Value::as_str) == Some("compact")
            }
            Err(_) => {
                tracing::debug!("SessionStart compact marker read failed");
                false
            }
        }
    }
}

pub(in crate::hook_handlers) fn start_row(row: SessionRow) -> Option<StartRow> {
    Some(StartRow {
        id: row.id,
        external_id: row.external_id,
        machine_id: row.machine_id,
        project_id: row.project_id,
        source: SessionSource::from_wire(&row.source)?,
        kind: match row.session_type.as_str() {
            "terminal" => StartRowKind::Terminal,
            "web_chat" => StartRowKind::WebChat,
            _ => return None,
        },
        status: row.status,
    })
}

fn conflicting_terminal(
    id: Uuid,
    current: &Map<String, Value>,
    stored: &Map<String, Value>,
) -> bool {
    if current
        .get("gobby_session_id")
        .and_then(Value::as_str)
        .and_then(|hint| Uuid::parse_str(hint).ok())
        == Some(id)
    {
        return false;
    }
    let terminal_text = |key| {
        let left = current
            .get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty());
        let right = stored
            .get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty());
        left.zip(right)
    };
    let terminal = terminal_text("gobby_terminal_id");
    let tty = terminal_text("tty");
    let pid = positive_number(current, "parent_pid").zip(positive_number(stored, "parent_pid"));
    let birth = positive_number(current, "parent_create_time")
        .zip(positive_number(stored, "parent_create_time"));
    let same_process = pid.is_some_and(|(left, right)| left == right)
        && birth.is_some_and(|(left, right)| left == right);
    (terminal.is_some() || tty.is_some() || pid.is_some())
        && !terminal.is_some_and(|(left, right)| left == right)
        && !tty.is_some_and(|(left, right)| left == right)
        && !same_process
}

fn positive_number(context: &Map<String, Value>, key: &str) -> Option<f64> {
    let value = context.get(key)?;
    value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse().ok())
        .filter(|number| number.is_finite() && *number > 0.0)
}

fn unavailable(message: &'static str) -> HandlerError {
    HandlerError::SeamUnavailable {
        message: message.into(),
    }
}
