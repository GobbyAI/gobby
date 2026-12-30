//! The hub's decision for one envelope a node replays from its inbox, in drain order
//! (Python `replay_decision.py:133-190`). No route calls it yet.
//!
//! Every session read is held to the caller's machine: another machine's session is
//! inapplicable and falls through, while a failed read retains the envelope.

use chrono::{DateTime, Utc};
use gobby_agents::attention::turn_started_at_in;
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_sessions::hook_rows::{HookExternalSession, HookMutationScope, HookRows};
use gobby_sessions::lineage::TERMINAL_STATUSES;
use gobby_sessions::model::SessionRow;
use gobby_sessions::mutate::StatusSink;
use serde_json::{Map, Value};
use std::sync::Arc;
use uuid::Uuid;

use crate::adapters::capabilities::{is_tool_decision, logged_event_type};
use crate::handlers::agent::grok_pending::inbox::{
    PendingInboxDecision, ScopedPendingInboxDecision, decide_pending_inbox_for_session_in_scope,
};
use crate::receipt_retirement::terminalize_for_envelope;

const RESPONSE_CAPABILITY: &str = "hook-response.v1";
const SESSION_HEADER: &str = "X-Gobby-Session-Id";
const PROJECT_HEADER: &str = "X-Gobby-Project-Id";
const RUN_HEADER: &str = "X-Gobby-Agent-Run-Id";
/// The provider's own session keys in a hook body, in Python `PROVIDER_SESSION_KEYS` order.
const PROVIDER_SESSION_KEYS: [&str; 4] = [
    "session_id",
    "sessionId",
    "conversationId",
    "conversation_id",
];
/// The session type Python's external-id lookups default to.
const TERMINAL_SESSION_TYPE: &str = "terminal";

/// What the node does with the envelope, and why.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReplayDecision {
    pub disposition: &'static str,
    pub detail: &'static str,
    pub(crate) archive_target: Option<ArchiveTarget>,
}

/// Session ownership proved by the node replay freshness read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArchiveTarget {
    pub session_id: Uuid,
    pub project_id: Uuid,
    pub machine_id: Uuid,
}

const fn decision(disposition: &'static str, detail: &'static str) -> ReplayDecision {
    ReplayDecision {
        disposition,
        detail,
        archive_target: None,
    }
}

/// The node's replay request, already validated.
pub struct ReplayRequest<'a> {
    pub envelope_id: &'a str,
    pub envelope: &'a Map<String, Value>,
    pub age_seconds: f64,
    pub processed: bool,
    pub live: bool,
}

/// Decide one replayed envelope for `machine`, a node other than the hub.
pub async fn decide_replay(
    pool: &Pool,
    hub_machine: Uuid,
    machine: Uuid,
    request: ReplayRequest<'_>,
) -> ReplayDecision {
    decide(pool, hub_machine, machine, request, Scope::Node).await
}

/// Decide an inbox item using the same session scope admitted for its detached execution.
pub async fn decide_admitted_replay(
    pool: &Pool,
    hub: Uuid,
    request: ReplayRequest<'_>,
    binding: Option<(Uuid, HookMutationScope)>,
) -> ReplayDecision {
    decide(pool, hub, hub, request, Scope::Inbox(binding)).await
}

#[derive(Clone, Copy)]
enum Scope {
    Node,
    Inbox(Option<(Uuid, HookMutationScope)>),
}

impl Scope {
    fn binding(self) -> Option<(Uuid, HookMutationScope)> {
        match self {
            Self::Node => None,
            Self::Inbox(binding) => binding,
        }
    }
}

async fn decide(
    pool: &Pool,
    hub_machine: Uuid,
    machine: Uuid,
    request: ReplayRequest<'_>,
    scope: Scope,
) -> ReplayDecision {
    let envelope = request.envelope;
    let source = text(envelope.get("source"));
    let hook_type = text(envelope.get("hook_type"));
    // Transcripts own model and usage reporting, so there is no work to replay.
    if source == Some("codex") && matches!(hook_type, Some("PreModelRequest" | "PostModelRequest"))
    {
        return decision("unlink", "transcript_owned");
    }
    let capable = text(envelope.get("response_capability")) == Some(RESPONSE_CAPABILITY);
    let status: StatusSink = Arc::new(|_| {});
    let rows = HookRows::new(pool, &status, None, hub_machine);
    if capable && !request.envelope_id.is_empty() {
        match pending_delivery(pool, &rows, machine, &request, scope).await {
            Pending::Inapplicable => {}
            Pending::Decided(PendingInboxDecision::Retain) => {
                return decision("retain", "grok_pending_delivery");
            }
            Pending::Decided(PendingInboxDecision::Requeued) => {
                return decision("requeued", "grok_pending_delivery");
            }
            Pending::Failed => return decision("retain", "pending_delivery_lookup_failed"),
        }
    }
    if request.processed {
        return decision("unlink", "");
    }
    if capable && request.live {
        return decision("retain", "live");
    }
    let may_close_archive = matches!(scope, Scope::Node)
        && logged_event_type(source.unwrap_or_default(), hook_type.unwrap_or_default())
            == "after_tool";
    match fence(pool, &rows, machine, envelope, may_close_archive).await {
        Fence::Admissible => {}
        Fence::Archived(detail, archive_target) => {
            return ReplayDecision {
                archive_target,
                ..decision("archived", detail)
            };
        }
        Fence::Unproven => return decision("retain", ""),
    }
    if !capable {
        if !request.envelope_id.is_empty() && !matches!(scope, Scope::Inbox(None)) {
            match terminalize_for_envelope(pool, request.envelope_id, machine, scope.binding())
                .await
            {
                Ok(Some(_)) => {}
                Ok(None) => return decision("retain", "receipt_scope_changed"),
                Err(_) => {
                    tracing::warn!("failed to terminalize below-floor receipts");
                    if matches!(scope, Scope::Inbox(_)) {
                        return decision("retain", "receipt_retirement_failed");
                    }
                }
            }
        }
        return decision(
            "below_floor",
            "request-carried response_capability is below hook-response.v1",
        );
    }
    // Once the host has stopped waiting, an authorization can produce only stale effects.
    if is_tool_decision(source.unwrap_or_default(), hook_type.unwrap_or_default()) {
        return decision("unlink", "expired_tool_decision");
    }
    decision("execute", "")
}

enum Pending {
    /// No session of the caller's carries this envelope; the ordinary decisions apply.
    Inapplicable,
    Decided(PendingInboxDecision),
    /// The carrier could not be established; nothing else may decide the envelope.
    Failed,
}

/// Python `decide_pending_inbox_envelope`, with the carrier rechecked under the matched scope.
async fn pending_delivery(
    pool: &Pool,
    rows: &HookRows<'_>,
    machine: Uuid,
    request: &ReplayRequest<'_>,
    admission: Scope,
) -> Pending {
    let (session, scope) = match admission {
        Scope::Inbox(Some(binding)) => binding,
        Scope::Inbox(None) => return Pending::Inapplicable,
        Scope::Node => match pending_session(rows, machine, request.envelope).await {
            Ok(Some(session)) => (
                session.id,
                HookMutationScope {
                    machine_id: machine,
                    project_id: session.project_id,
                },
            ),
            Ok(None) => return Pending::Inapplicable,
            Err(_) => {
                tracing::warn!("cannot establish pending hook delivery");
                return Pending::Failed;
            }
        },
    };
    match decide_pending_inbox_for_session_in_scope(
        pool,
        session,
        scope,
        request.envelope_id,
        request.age_seconds,
    )
    .await
    {
        Ok(ScopedPendingInboxDecision::MissingCarrier) => Pending::Inapplicable,
        Ok(ScopedPendingInboxDecision::Decision(decided)) => Pending::Decided(decided),
        // The session left the caller's scope between the match and the carrier read.
        Ok(ScopedPendingInboxDecision::ScopeChanged) => Pending::Failed,
        Err(_) => {
            tracing::warn!("cannot establish pending hook delivery");
            Pending::Failed
        }
    }
}

/// Python `_envelope_session_id`: the exact session header first, then a Grok provider id.
async fn pending_session(
    rows: &HookRows<'_>,
    machine: Uuid,
    envelope: &Map<String, Value>,
) -> Result<Option<SessionRow>, DomainError> {
    let headers = envelope.get("headers").and_then(Value::as_object);
    if let Some(candidate) = headers.and_then(|headers| nonempty(headers.get(SESSION_HEADER)))
        && let Some(session) = session_by_id(rows, candidate).await?
    {
        return Ok((session.machine_id == machine).then_some(session));
    }
    let Some(external_id) = provider_session_id(envelope.get("input_data")) else {
        return Ok(None);
    };
    if text(envelope.get("source")) != Some("grok") {
        return Ok(None);
    }
    // Python hands a non-UUID project to the uuid column, which fails the lookup.
    let project_id = match headers.and_then(|headers| nonempty(headers.get(PROJECT_HEADER))) {
        Some(project) => Some(Uuid::try_parse(project).map_err(DomainError::internal)?),
        None => None,
    };
    let session = rows
        .find_by_external_id(HookExternalSession {
            external_id,
            source: "grok",
            project_id,
            session_type: Some(TERMINAL_SESSION_TYPE),
        })
        .await?;
    Ok(session.filter(|session| session.machine_id == machine))
}

/// The session whose state decides whether a delayed envelope is still fresh.
enum FencedSession {
    Row(Box<SessionRow>),
    /// The envelope is held to the child of a run that has ended.
    RunEnded,
    Unknown,
}

enum Fence {
    Admissible,
    Archived(&'static str, Option<ArchiveTarget>),
    /// A failed read cannot prove admission; the node retains for its next pass.
    Unproven,
}

/// Python `archive_superseded_hook`: a delayed envelope never reopens a terminal session or
/// replays into a newer turn of the caller's session.
async fn fence(
    pool: &Pool,
    rows: &HookRows<'_>,
    machine: Uuid,
    envelope: &Map<String, Value>,
    may_close_archive: bool,
) -> Fence {
    let session = match fence_session(rows, machine, envelope).await {
        Ok(FencedSession::Row(session)) if session.machine_id == machine => session,
        Ok(FencedSession::RunEnded) => {
            return Fence::Archived("the run of the delayed envelope has ended", None);
        }
        Ok(FencedSession::Row(_) | FencedSession::Unknown) => return Fence::Admissible,
        Err(_) => {
            tracing::warn!("cannot establish hook replay freshness");
            return Fence::Unproven;
        }
    };
    // Python's malformed event time skips the turn read and leaves both times unknown.
    let (enqueued_at, malformed) = match envelope.get("enqueued_at") {
        Some(Value::String(raw)) => match crate::adapters::parse_enqueued_at(raw) {
            Some(at) => (Some(at.to_utc()), false),
            None => (None, true),
        },
        _ => (None, false),
    };
    let prove_archive = may_close_archive && enqueued_at.is_some();
    // The owner, status and turn start come from one snapshot, so the turn read is the
    // caller's session's.
    let owned = pool
        .read_snapshot::<_, TransactionError, _>(async |tx| {
            let Some(row) = tx
                .query_opt(
                    "SELECT s.status, s.project_id, s.source, s.external_id,
                            CASE WHEN $3 THEN NOT EXISTS (
                                SELECT 1 FROM sessions AS other
                                WHERE other.machine_id = s.machine_id AND other.source = s.source
                                  AND other.external_id = s.external_id AND other.id <> s.id
                            ) ELSE FALSE END
                     FROM sessions AS s WHERE s.id = $1 AND s.machine_id = $2",
                    &[&session.id, &machine, &prove_archive],
                )
                .await?
            else {
                return Ok(None);
            };
            let status: Option<String> = row.try_get(0)?;
            let project_id: Uuid = row.try_get(1)?;
            let source: String = row.try_get(2)?;
            let external_id: String = row.try_get(3)?;
            let unique_conversation: bool = row.try_get(4)?;
            let started_at: Option<DateTime<Utc>> = if malformed {
                None
            } else {
                turn_started_at_in(tx, session.id).await?
            };
            let archive_target = (unique_conversation
                && text(envelope.get("source")) == Some(source.as_str())
                && provider_session_id(envelope.get("input_data")) == Some(external_id.as_str()))
            .then_some(ArchiveTarget {
                session_id: session.id,
                project_id,
                machine_id: machine,
            });
            Ok(Some((status, started_at, archive_target)))
        })
        .await;
    let (status, started_at, archive_target) = match owned {
        Ok(Some(owned)) => owned,
        // The session left the caller's machine since the lookup.
        Ok(None) => return Fence::Admissible,
        Err(_) => {
            tracing::warn!("cannot establish turn replay freshness");
            return Fence::Unproven;
        }
    };
    if status
        .as_deref()
        .is_some_and(|status| TERMINAL_STATUSES.contains(&status))
    {
        return Fence::Archived(
            "session is terminal; delayed replay cannot revive it",
            archive_target,
        );
    }
    let Some(enqueued_at) = enqueued_at else {
        return Fence::Archived(
            "known session but no valid envelope event time to establish freshness",
            None,
        );
    };
    match started_at {
        Some(started_at) if started_at > enqueued_at => Fence::Archived(
            "envelope predates the latest turn-start event",
            archive_target,
        ),
        _ => Fence::Admissible,
    }
}

/// The fence's session: any-case session header, then the terminal context, then the
/// provider id in any project.
async fn fence_session(
    rows: &HookRows<'_>,
    machine: Uuid,
    envelope: &Map<String, Value>,
) -> Result<FencedSession, DomainError> {
    let data = envelope.get("input_data");
    let header = envelope
        .get("headers")
        .and_then(Value::as_object)
        .and_then(|headers| {
            headers.iter().find_map(|(key, value)| {
                key.eq_ignore_ascii_case(SESSION_HEADER)
                    .then(|| nonempty(Some(value)))
                    .flatten()
            })
        });
    let named = header.or_else(|| {
        nonempty(
            data.and_then(|data| data.get("terminal_context"))
                .and_then(|context| context.get("gobby_session_id")),
        )
    });
    if let Some(named) = named
        && let Some(session) = session_by_id(rows, named).await?
    {
        return Ok(FencedSession::Row(Box::new(session)));
    }
    let found = match (provider_session_id(data), text(envelope.get("source"))) {
        (Some(external_id), Some(source)) => {
            rows.find_by_external_id_any_project(
                external_id,
                source,
                Some(TERMINAL_SESSION_TYPE),
                machine,
            )
            .await?
        }
        _ => None,
    };
    // A hook that names only its run is held to that run's child. While the child has another
    // conversation the hook can only wait, so it goes once the run has ended.
    if let Some(run) = named_run(envelope)
        && let Some(run) = rows.recorded_run(run).await?
        && found.as_ref().map(|row| row.id) != Some(run.child)
    {
        let child = rows.get(run.child).await?;
        return Ok(match child {
            Some(row) if !run.active && row.machine_id == machine => FencedSession::RunEnded,
            Some(row) => FencedSession::Row(Box::new(row)),
            None => FencedSession::Unknown,
        });
    }
    Ok(found.map_or(FencedSession::Unknown, |row| {
        FencedSession::Row(Box::new(row))
    }))
}

/// The run a queued hook names, in its header or its terminal context. Nothing proves it.
pub fn named_run(envelope: &Map<String, Value>) -> Option<Uuid> {
    let header = envelope
        .get("headers")
        .and_then(Value::as_object)
        .and_then(|headers| {
            headers.iter().find_map(|(key, value)| {
                key.eq_ignore_ascii_case(RUN_HEADER)
                    .then(|| nonempty(Some(value)))
                    .flatten()
            })
        });
    let named = header.or_else(|| {
        nonempty(
            envelope
                .get("input_data")
                .and_then(|data| data.get("terminal_context"))
                .and_then(|context| context.get("gobby_agent_run_id")),
        )
    });
    Uuid::try_parse(named?).ok()
}

/// A session named by a reference that is not a UUID is unknown, as in Python.
async fn session_by_id(
    rows: &HookRows<'_>,
    reference: &str,
) -> Result<Option<SessionRow>, DomainError> {
    match Uuid::try_parse(reference) {
        Ok(session_id) => rows.get(session_id).await,
        Err(_) => Ok(None),
    }
}

fn provider_session_id(input_data: Option<&Value>) -> Option<&str> {
    let data = input_data?.as_object()?;
    PROVIDER_SESSION_KEYS
        .iter()
        .find_map(|key| nonempty(data.get(*key)))
}

fn text(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str)
}

fn nonempty(value: Option<&Value>) -> Option<&str> {
    text(value).filter(|text| !text.is_empty())
}
