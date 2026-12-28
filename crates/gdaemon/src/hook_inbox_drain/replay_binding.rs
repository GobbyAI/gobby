//! The row snapshot that authorizes a detached replay attempt.

use super::{
    CheckedSession, Core, DispatchOutcome, Hub, ReplayBinding, SESSION_HEADER,
    TERMINAL_SESSION_TYPE, header, named_session, nonempty, provider_session_id, text, unrun,
};
use anyhow::Result;
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_ingress::replay_decision::named_run;
use gobby_sessions::{hook_rows::HookRows, mutate::StatusSink};
use serde_json::{Map, Value};
use std::sync::Arc;
use uuid::Uuid;

const PROJECT_HEADER: &str = "X-Gobby-Project-Id";

impl Core {
    /// A bound spool must carry the machine and project from the same locked row snapshot.
    /// A read error retains the item. A conflicting identity is terminal for this envelope.
    pub(super) async fn binding_on_hub(
        &self,
        hub: &Hub,
        envelope: &Map<String, Value>,
    ) -> Result<Result<ReplayBinding, DispatchOutcome>> {
        let session = match select_session(&self.pool, hub.id, envelope).await? {
            Ok(session) => session,
            Err(outcome) => return Ok(Err(outcome)),
        };
        let target = if let Some(session) = session {
            let before = owner_of(&self.pool, session, false).await?;
            let locked = owner_of(&self.pool, session, true).await?;
            if before != locked {
                return Ok(Err(DispatchOutcome::BindingChanged));
            }
            locked
        } else {
            None
        };
        let session = match target {
            Some(_)
                if !hub.admits(text(
                    envelope
                        .get("input_data")
                        .and_then(|data| data.get("machine_id")),
                )) =>
            {
                return Ok(Err(DispatchOutcome::MachineMismatch));
            }
            Some(target) if target.admits(hub.id, envelope) => Some(CheckedSession {
                id: target.id,
                project_id: target.project_id,
            }),
            Some(_) => return Ok(Err(DispatchOutcome::AuthRejected)),
            None => None,
        };
        Ok(Ok(ReplayBinding {
            hub_machine: hub.id,
            session,
        }))
    }
}

impl ReplayTarget {
    fn admits(&self, hub: Uuid, envelope: &Map<String, Value>) -> bool {
        let headers = envelope.get("headers").and_then(Value::as_object);
        self.machine_id == hub
            && headers
                .into_iter()
                .flatten()
                .filter(|(name, _)| name.eq_ignore_ascii_case(PROJECT_HEADER))
                .all(|(_, value)| {
                    value.as_str().and_then(|id| Uuid::try_parse(id).ok()) == Some(self.project_id)
                })
    }
}

/// The session row an envelope's replay targets, as its row stood at the read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ReplayTarget {
    pub(crate) id: Uuid,
    pub(crate) machine_id: Uuid,
    pub(crate) project_id: Uuid,
}

/// The replay fence's session for `envelope` and its row's machine and project, read by id
/// while holding a row lock for the snapshot alone. `None` when
/// no row answers; a named session with no row never falls back to its provider id, which
/// could find a different row.
pub(crate) async fn replay_target(
    pool: &Arc<Pool>,
    hub: Uuid,
    envelope: &Map<String, Value>,
) -> Result<Option<ReplayTarget>> {
    match select_session(pool, hub, envelope).await? {
        Ok(Some(session)) => owner_of(pool, session, true).await,
        Ok(None) | Err(_) => Ok(None),
    }
}

async fn select_session(
    pool: &Arc<Pool>,
    hub: Uuid,
    envelope: &Map<String, Value>,
) -> Result<Result<Option<Uuid>, DispatchOutcome>> {
    if unrun::event_type(envelope) != "session_end" {
        return Ok(Ok(target_session(pool, hub, envelope).await?));
    }
    let data = envelope.get("input_data");
    let external = provider_session_id(data);
    let context = nonempty(
        data.and_then(|data| data.get("terminal_context"))
            .and_then(|context| context.get("gobby_session_id")),
    );
    let status: StatusSink = Arc::new(|_| {});
    let rows = HookRows::new(pool, &status, None, hub);
    let stale = || Err(DispatchOutcome::Archived("superseded_hook"));
    let mut selected = None;
    for (name, provider_fallback) in [(header(envelope, SESSION_HEADER), true), (context, false)] {
        let Some(name) = name else { continue };
        if let Ok(id) = Uuid::try_parse(name)
            && rows.get(id).await?.is_some()
        {
            if selected.is_some_and(|prior| prior != id) {
                return Ok(stale());
            }
            selected = Some(id);
        } else if !provider_fallback || external != Some(name) {
            return Ok(stale());
        }
    }
    if selected.is_some() {
        return Ok(Ok(selected));
    }
    if let Some(run) = named_run(envelope)
        && let Some(run) = rows.recorded_run(run).await?
    {
        return Ok(Ok(Some(run.child)));
    }
    let (Some(external), Some(source)) = (external, text(envelope.get("source"))) else {
        return Ok(Ok(None));
    };
    Ok(Ok(rows
        .find_by_external_id_any_project(external, source, Some(TERMINAL_SESSION_TYPE), hub)
        .await?
        .map(|session| session.id)))
}

async fn target_session(
    pool: &Arc<Pool>,
    hub: Uuid,
    envelope: &Map<String, Value>,
) -> Result<Option<Uuid>> {
    let status: StatusSink = Arc::new(|_| {});
    let rows = HookRows::new(pool, &status, None, hub);
    let named = named_session(envelope).and_then(|named| Uuid::try_parse(named).ok());
    if let Some(session) = named
        && rows.get(session).await?.is_some()
    {
        return Ok(named);
    }
    // A hook that names no stored session but its run is held to that run's child, whatever it
    // reports.
    if let Some(run) = named_run(envelope)
        && let Some(run) = rows.recorded_run(run).await?
    {
        return Ok(Some(run.child));
    }
    if named.is_some() {
        return Ok(named);
    }
    let (Some(external_id), Some(source)) = (
        provider_session_id(envelope.get("input_data")),
        text(envelope.get("source")),
    ) else {
        return Ok(None);
    };
    Ok(rows
        .find_by_external_id_any_project(external_id, source, Some(TERMINAL_SESSION_TYPE), hub)
        .await?
        .map(|session| session.id))
}

/// The locked read is authoritative. The earlier read identifies a transition while
/// waiting for the lock, so admission can retain that item for a fresh pass.
async fn owner_of(pool: &Pool, session: Uuid, lock: bool) -> Result<Option<ReplayTarget>> {
    let sql = if lock {
        "SELECT machine_id, project_id FROM sessions WHERE id = $1 FOR SHARE"
    } else {
        "SELECT machine_id, project_id FROM sessions WHERE id = $1"
    };
    Ok(pool
        .transaction::<_, TransactionError, _>(None, async |tx| {
            match tx.query_opt(sql, &[&session]).await? {
                Some(row) => Ok(Some(ReplayTarget {
                    id: session,
                    machine_id: row.try_get(0)?,
                    project_id: row.try_get(1)?,
                })),
                None => Ok(None),
            }
        })
        .await?)
}
