//! SessionStart row materialization and lifecycle before response composition.

use gobby_core::route_family::BoxFut;
use gobby_ingress::seams::HandlerError;
use gobby_sessions::hook_rows::resume::ResumeOwner;
use gobby_workflows::event::{HookEvent, SessionSource};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::admission::{
    StartDisposition, StartMode, StartRow, StartRowKind, strip_inherited_launch,
};

pub mod native;

/// The admitted target and owner proofs established by the request composer.
pub struct LifecycleScope {
    pub machine: Uuid,
    pub project: Uuid,
    pub verified_precreated: Option<Uuid>,
    pub verified_resume: Option<VerifiedResume>,
    pub verified_compact: Option<CompactWitness>,
}

/// A resume proof: the row it verified and the stored owner it saw there.
#[derive(Clone, Copy)]
pub struct VerifiedResume {
    pub session_id: Uuid,
    pub owner: ResumeOwner,
}

impl LifecycleScope {
    fn resumes(&self, row: Uuid) -> bool {
        self.verified_resume
            .is_some_and(|resume| resume.session_id == row)
    }
}

pub struct CompactWitness {
    pub session_id: Uuid,
    pub previous_external_id: String,
    pub rotated_external_id: Option<String>,
}

#[derive(Debug, Eq, PartialEq)]
pub struct LifecycleRow {
    pub identity: StartRow,
    pub parent_id: Option<Uuid>,
    pub agent_run_id: Option<Uuid>,
    pub transcript_path: Option<String>,
    pub terminal_context: Option<Map<String, Value>>,
    pub admission: RowAdmission,
}

/// How the start holds its row. Only [`materialize_session_start`] sets `OwnExpired`, never
/// a payload, event metadata or a row read.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RowAdmission {
    /// The row reads back active; every effect takes its ordinary path.
    Live,
    /// A registration over the start's own row, already expired when admission selected it
    /// and still expired when read back. The row stays expired; its effects use the entry
    /// points that require `expired` under their own locks (Python's
    /// `activate_materialized_session` runs on it without a status check).
    OwnExpired,
}

#[derive(Debug, Eq, PartialEq)]
pub enum MaterializedStart {
    Skip,
    Refuse(String),
    Defer,
    WithoutRow,
    Ready {
        row: Box<LifecycleRow>,
        mode: StartMode,
        pre_created: bool,
    },
}

pub enum SessionStartWrite<'a> {
    Refresh(&'a StartRow),
    Register {
        prior: Option<&'a StartRow>,
        predecessor: Option<&'a StartRow>,
    },
    Resume(&'a StartRow),
    Compact {
        row: &'a StartRow,
        rotated_external_id: Option<&'a str>,
    },
}

/// What a lifecycle write did.
#[derive(Debug, Eq, PartialEq)]
pub enum StartWrite {
    Row(Uuid),
    /// The write found no row to answer with.
    Unavailable,
    /// The owner refused the write with its own text.
    Refused(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TerminalBinding {
    Settled,
    RetryAfterExpiry,
    NoCandidate,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LifecycleEffect {
    ResetFreshIdentity,
    PrepareIndex,
    SeedParentTurn,
    RetireClearPredecessor,
    BindWorkspace,
    RestoreFoundWorkGate,
    ExpireStaleTerminal,
    RecordClearSubmit,
    RegisterTranscript,
    /// Expire the parent a registration names (flow.py:418-425).
    ExpireRegisteredParent,
    /// Record the provider's own session id on the spawned run (flow.py:617-618).
    RecordRunNativeSession,
}

pub trait StartLifecyclePorts: Sync {
    fn derive_transcript<'a>(
        &'a self,
        event: &'a HookEvent,
        row: Option<&'a StartRow>,
        external_id: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, HandlerError>>;

    fn write<'a>(
        &'a self,
        event: &'a HookEvent,
        scope: &'a LifecycleScope,
        write: SessionStartWrite<'a>,
        transcript: Option<&'a str>,
    ) -> BoxFut<'a, Result<StartWrite, HandlerError>>;

    fn read<'a>(&'a self, id: Uuid) -> BoxFut<'a, Result<Option<LifecycleRow>, HandlerError>>;

    fn bind_terminal<'a>(
        &'a self,
        event: &'a HookEvent,
        row: &'a LifecycleRow,
        retry: bool,
    ) -> BoxFut<'a, Result<TerminalBinding, HandlerError>>;

    fn expire_terminal<'a>(
        &'a self,
        event: &'a HookEvent,
        row: &'a LifecycleRow,
        _initial: TerminalBinding,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        self.effect(event, row, LifecycleEffect::ExpireStaleTerminal)
    }

    fn effect<'a>(
        &'a self,
        event: &'a HookEvent,
        row: &'a LifecycleRow,
        effect: LifecycleEffect,
    ) -> BoxFut<'a, Result<(), HandlerError>>;
}

pub async fn materialize_session_start(
    event: &mut HookEvent,
    scope: &LifecycleScope,
    start: StartDisposition,
    ports: &impl StartLifecyclePorts,
) -> Result<MaterializedStart, HandlerError> {
    let (mode, selected, predecessor, pre_created) = match start {
        StartDisposition::Skip => return Ok(MaterializedStart::Skip),
        StartDisposition::Refuse(reason) => return Ok(MaterializedStart::Refuse(reason)),
        StartDisposition::Defer => return Ok(MaterializedStart::Defer),
        StartDisposition::PreCreated(row) => {
            let reported = event
                .data
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or("startup");
            (StartMode::from_reported(reported), Some(row), None, true)
        }
        StartDisposition::Materialize {
            mode,
            row,
            clear_owner,
        } => (mode, row, clear_owner, false),
    };
    let project = selected
        .as_ref()
        .filter(|row| pre_created && scope.verified_precreated == Some(row.id))
        .map_or(scope.project, |row| row.project_id);
    let fresh_resume = !pre_created && mode == StartMode::Resume && selected.is_none();
    if fresh_resume {
        strip_inherited_launch(event);
    }
    let observed = event.session_id.trim();
    if observed.is_empty()
        || selected.as_ref().is_some_and(|row| {
            let row_project = if scope.resumes(row.id) && mode == StartMode::Resume {
                row.project_id
            } else {
                project
            };
            !owns_row(row, scope.machine, row_project, event.source)
                || (!pre_created && row.kind != StartRowKind::Terminal)
        })
        || predecessor.as_ref().is_some_and(|row| {
            !owns_row(row, scope.machine, scope.project, event.source)
                || row.kind != StartRowKind::Terminal
        })
    {
        return Ok(refuse("SessionStart lifecycle scope changed"));
    }

    let Some((write, external, transcript_row)) = select_write(
        event.source,
        observed,
        scope,
        &mode,
        selected.as_ref(),
        predecessor.as_ref(),
        pre_created,
    ) else {
        // Python rebinds any resolved resume row and refuses one it cannot (handoff.py:248).
        if let (false, StartMode::Resume, Some(row)) = (pre_created, &mode, &selected) {
            return Ok(ineligible_resume(row));
        }
        return Ok(refuse("SessionStart identity is unverified"));
    };
    let external = external.to_owned();
    let own_expired = match &write {
        SessionStartWrite::Register {
            prior: Some(prior), ..
        } => prior.status.as_deref() == Some("expired"),
        _ => false,
    };
    let target = match &write {
        SessionStartWrite::Refresh(row)
        | SessionStartWrite::Resume(row)
        | SessionStartWrite::Compact { row, .. } => Some(row.id),
        SessionStartWrite::Register { .. } => None,
    };
    // Python's texts when the write returns no row: a rebind that finds the row ineligible
    // (handoff.py:248) and a compact start left without a session id (flow.py:412-416).
    let absent = match &write {
        SessionStartWrite::Resume(row) => Some(ineligible_resume(row)),
        SessionStartWrite::Refresh(_) => Some(refuse("SessionStart verified row is unavailable")),
        SessionStartWrite::Compact { .. } => {
            Some(refuse("Compact reactivation did not return a session ID."))
        }
        SessionStartWrite::Register { .. } if mode == StartMode::Compact => {
            Some(refuse("Compact reactivation did not return a session ID."))
        }
        SessionStartWrite::Register { .. } => None,
    };
    let transcript = ports
        .derive_transcript(event, transcript_row, &external)
        .await?;
    let id = match ports
        .write(event, scope, write, transcript.as_deref())
        .await?
    {
        StartWrite::Row(id) => id,
        StartWrite::Unavailable => return Ok(absent.unwrap_or(MaterializedStart::WithoutRow)),
        StartWrite::Refused(reason) => return Ok(MaterializedStart::Refuse(reason)),
    };
    if target.is_some_and(|target| target != id)
        || predecessor.as_ref().is_some_and(|row| row.id == id)
    {
        return Ok(refuse("SessionStart lifecycle target changed"));
    }
    let Some(mut row) = ports.read(id).await? else {
        return Ok(refuse("SessionStart materialized row is unavailable"));
    };
    if !owns_row(&row.identity, scope.machine, project, event.source)
        || row.identity.id != id
        || row.identity.external_id != external
        || row.identity.kind
            != selected
                .as_ref()
                .map_or(StartRowKind::Terminal, |row| row.kind)
    {
        return Ok(refuse("SessionStart materialized row changed"));
    }
    // Python returns the start's own expired row untouched and activates it
    // (_upsert.py:65-66, materialize.py). Native accepts only that row: the one admission
    // selected, already expired then, and still expired now. Any other status refuses.
    row.admission = match row.identity.status.as_deref() {
        Some("active") => RowAdmission::Live,
        Some("expired") if own_expired && selected.as_ref().is_some_and(|prior| prior.id == id) => {
            RowAdmission::OwnExpired
        }
        _ => return Ok(refuse("SessionStart materialized row changed")),
    };
    // flow.py:418-425: a start written under a named parent expires that parent.
    if !pre_created && mode != StartMode::Compact && row.parent_id.is_some() {
        ports
            .effect(event, &row, LifecycleEffect::ExpireRegisteredParent)
            .await?;
    }

    if row.transcript_path != transcript {
        row.transcript_path = None;
    }
    if mode == StartMode::Compact && observed != external {
        event.metadata.insert(
            "_observed_external_id".into(),
            Value::String(observed.to_owned()),
        );
    }
    event.session_id = external;
    event.project_id = Some(project.to_string());
    let fresh = matches!(mode, StartMode::New | StartMode::Clear)
        || fresh_resume
        || (mode == StartMode::Startup && selected.is_none());
    if pre_created {
        activate_precreated(event, &mut row, ports).await?;
    } else {
        if fresh && row.agent_run_id.is_none() {
            strip_inherited_launch(event);
        }
        activate_materialized(event, &mut row, &mode, fresh, ports).await?;
    }
    Ok(MaterializedStart::Ready {
        row: Box::new(row),
        mode,
        pre_created,
    })
}

fn owns_row(row: &StartRow, machine: Uuid, project: Uuid, source: SessionSource) -> bool {
    row.machine_id == machine && row.project_id == project && row.source == source
}

fn refuse(reason: &'static str) -> MaterializedStart {
    MaterializedStart::Refuse(reason.into())
}

fn ineligible_resume(row: &StartRow) -> MaterializedStart {
    MaterializedStart::Refuse(format!(
        "Session {} is ineligible for explicit resume",
        row.id
    ))
}

fn select_write<'a>(
    source: SessionSource,
    observed: &'a str,
    scope: &'a LifecycleScope,
    mode: &StartMode,
    selected: Option<&'a StartRow>,
    predecessor: Option<&'a StartRow>,
    pre_created: bool,
) -> Option<(SessionStartWrite<'a>, &'a str, Option<&'a StartRow>)> {
    if pre_created {
        let row = selected?;
        return (row.external_id == observed
            || Uuid::parse_str(&row.external_id).ok() == Some(row.id))
        .then_some((SessionStartWrite::Refresh(row), observed, Some(row)));
    }
    match mode {
        StartMode::Resume if selected.is_some() => {
            let row =
                selected.filter(|row| scope.resumes(row.id) && row.external_id == observed)?;
            Some((SessionStartWrite::Resume(row), observed, Some(row)))
        }
        // Admission keeps compact with no row only when its identity or compact lookup
        // failed; Python then registers a new session (handoff.py:89-90, :113-119).
        StartMode::Compact if selected.is_none() => Some((
            SessionStartWrite::Register {
                prior: None,
                predecessor,
            },
            observed,
            None,
        )),
        StartMode::Compact => {
            let witness = scope.verified_compact.as_ref()?;
            let row = selected.filter(|row| {
                witness.session_id == row.id
                    && witness.previous_external_id == row.external_id
                    && !row.external_id.is_empty()
            })?;
            let rotated = witness.rotated_external_id.as_deref();
            match rotated {
                Some(external)
                    if source == SessionSource::Droid
                        && external == observed
                        && external != row.external_id =>
                {
                    Some((
                        SessionStartWrite::Compact {
                            row,
                            rotated_external_id: Some(external),
                        },
                        external,
                        None,
                    ))
                }
                Some(_) => None,
                None => Some((
                    SessionStartWrite::Compact {
                        row,
                        rotated_external_id: None,
                    },
                    &row.external_id,
                    Some(row),
                )),
            }
        }
        _ if selected.is_some_and(|row| row.external_id != observed) => None,
        _ => Some((
            SessionStartWrite::Register {
                prior: selected,
                predecessor,
            },
            observed,
            None,
        )),
    }
}

async fn activate_precreated(
    event: &HookEvent,
    row: &mut LifecycleRow,
    ports: &impl StartLifecyclePorts,
) -> Result<(), HandlerError> {
    use LifecycleEffect::*;
    let binding = ports.bind_terminal(event, row, false).await?;
    expire_and_retry(event, row, binding, ports).await?;
    register_transcript(event, row, ports).await;
    if row.agent_run_id.is_some() {
        best_effort(event, row, RecordRunNativeSession, ports).await;
    }
    best_effort(event, row, PrepareIndex, ports).await;
    for effect in [BindWorkspace, RestoreFoundWorkGate, SeedParentTurn] {
        best_effort(event, row, effect, ports).await;
    }
    Ok(())
}

async fn activate_materialized(
    event: &HookEvent,
    row: &mut LifecycleRow,
    mode: &StartMode,
    fresh: bool,
    ports: &impl StartLifecyclePorts,
) -> Result<(), HandlerError> {
    use LifecycleEffect::*;
    if fresh && row.agent_run_id.is_none() {
        ports.effect(event, row, ResetFreshIdentity).await?;
    }
    let binding = ports.bind_terminal(event, row, false).await?;
    best_effort(event, row, PrepareIndex, ports).await;
    best_effort(event, row, SeedParentTurn, ports).await;
    if fresh {
        best_effort(event, row, RetireClearPredecessor, ports).await;
    }
    for effect in [BindWorkspace, RestoreFoundWorkGate] {
        best_effort(event, row, effect, ports).await;
    }
    expire_and_retry(event, row, binding, ports).await?;
    if *mode == StartMode::Clear {
        ports.effect(event, row, RecordClearSubmit).await?;
    }
    register_transcript(event, row, ports).await;
    Ok(())
}

async fn expire_and_retry(
    event: &HookEvent,
    row: &mut LifecycleRow,
    binding: TerminalBinding,
    ports: &impl StartLifecyclePorts,
) -> Result<(), HandlerError> {
    ports.expire_terminal(event, row, binding).await?;
    let final_binding = if binding == TerminalBinding::RetryAfterExpiry {
        ports.bind_terminal(event, row, true).await?
    } else {
        binding
    };
    if final_binding == TerminalBinding::NoCandidate
        && current_terminal_context(event)
            .is_some_and(|context| context.contains_key("gobby_terminal_id"))
        && let Some(context) = row.terminal_context.as_mut()
    {
        context.remove("gobby_terminal_id");
        context.remove("gobby_pane_ref");
    }
    Ok(())
}

fn current_terminal_context(event: &HookEvent) -> Option<&Map<String, Value>> {
    event
        .data
        .get("terminal_context")
        .and_then(Value::as_object)
}

async fn register_transcript(
    event: &HookEvent,
    row: &LifecycleRow,
    ports: &impl StartLifecyclePorts,
) {
    if row
        .transcript_path
        .as_deref()
        .is_some_and(|path| !path.is_empty())
    {
        best_effort(event, row, LifecycleEffect::RegisterTranscript, ports).await;
    }
}

async fn best_effort(
    event: &HookEvent,
    row: &LifecycleRow,
    effect: LifecycleEffect,
    ports: &impl StartLifecyclePorts,
) {
    if ports.effect(event, row, effect).await.is_err() {
        tracing::warn!(?effect, "SessionStart lifecycle effect failed");
    }
}

#[cfg(test)]
#[path = "materialize/terminal_contract_tests.rs"]
mod terminal_contract_tests;
#[cfg(test)]
#[path = "materialize/tests.rs"]
mod tests;
