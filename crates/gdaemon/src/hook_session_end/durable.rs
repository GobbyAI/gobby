//! Session expiry, run settlement and the outstanding releases share one fenced commit.

use std::{
    collections::HashSet,
    sync::{Mutex, PoisonError},
    time::SystemTime,
};

use chrono::{DateTime, Utc};
use gobby_agents::capture::{Held, TerminalIncarnation};
use gobby_agents::remote_termination::resume_in_progress;
use gobby_agents::runs::RunReadError;
use gobby_agents::termination::{
    EndedRunOutcome, EndedSessionRun, RunAttempt, settle_ended_session_attempt_in,
};
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::session_variables::SessionVariableMutation;
use gobby_sessions::end_status::{
    EndDisposition, EndStatusError, EndStatusOutcome, end_session_status_locked_in,
};
use gobby_sessions::mutate::StatusSink;
use gobby_terminals::repository::{self, Terminal};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::hook_handlers::composer::provider_recovery::WakeBinding;
use crate::periodic::unhealthy_agents::SweepHost;
use crate::startup::progress::StartupProgress;

/// Serialize live SessionEnd and debt recovery for one internal session.
#[derive(Default)]
pub(crate) struct Admissions(Mutex<HashSet<Uuid>>);

pub(crate) struct Admission<'a>(&'a Admissions, Uuid);

impl Admissions {
    pub(crate) fn acquire(&self, id: Uuid) -> Option<Admission<'_>> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id)
            .then(|| Admission(self, id))
    }
}

impl Drop for Admission<'_> {
    fn drop(&mut self) {
        self.0
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.1);
    }
}

#[derive(Clone)]
pub(crate) struct EndProof {
    pub(crate) progress: Option<std::sync::Arc<StartupProgress>>,
    pub(crate) host: Option<std::sync::Arc<SweepHost>>,
}

tokio::task_local! {
    pub(crate) static END_PROOF: EndProof;
    pub(crate) static END_DEBT: DebtFence;
}

pub(crate) struct DebtFence {
    pub(crate) key: String,
    pub(crate) run_id: Option<Uuid>,
    pub(crate) source: String,
    pub(crate) external_id: String,
}

impl DebtFence {
    pub(crate) fn new(owner: WakeBinding<'_>, key: &str, run_id: Option<Uuid>) -> Self {
        Self {
            key: key.to_owned(),
            run_id,
            source: owner.source.to_owned(),
            external_id: owner.external_id.to_owned(),
        }
    }
}

pub(crate) async fn guard_run(
    tx: &Transaction<'_>,
    request: super::SessionEndSandboxRequest,
) -> Result<bool, EndError> {
    let Ok((source, external_id)) =
        END_DEBT.try_with(|fence| (fence.source.clone(), fence.external_id.clone()))
    else {
        return Ok(false);
    };
    let owner = WakeBinding {
        session: request.session_id,
        scope: gobby_sessions::hook_rows::HookMutationScope {
            machine_id: request.scope.machine_id,
            project_id: request.scope.project_id,
        },
        source: &source,
        external_id: &external_id,
    };
    guard(tx, owner).await
}

pub(crate) async fn guard(tx: &Transaction<'_>, owner: WakeBinding<'_>) -> Result<bool, EndError> {
    guard_with_terminal(tx, owner, None).await
}

pub(crate) async fn guard_with_terminal(
    tx: &Transaction<'_>,
    owner: WakeBinding<'_>,
    terminal: Option<Uuid>,
) -> Result<bool, EndError> {
    let Ok((key, run_id)) = END_DEBT.try_with(|fence| (fence.key.clone(), fence.run_id)) else {
        return Ok(false);
    };
    tx.acquire_lock(&SessionVariableMutation {
        session_id: owner.session,
    })
    .await?;
    let state = state_in(tx, owner, run_id, true, terminal).await?;
    if !state.owns_debt(owner, &key) || state.run.as_ref().is_some_and(|run| !run.terminal_status) {
        return Err(EndError::Changed);
    }
    Ok(true)
}

pub(crate) async fn clear(pool: &Pool, owner: WakeBinding<'_>) -> Result<(), EndError> {
    pool.fenced_transaction(None, async |tx| {
        if !guard(tx, owner).await? {
            return Err(EndError::Changed);
        }
        tx.execute(
            "UPDATE sessions SET pending_session_end =
                 CASE WHEN pending_session_end ? 'superseded_keys'
                      THEN jsonb_build_object('superseded_keys', pending_session_end -> 'superseded_keys')
                 END WHERE id = $1",
            &[&owner.session],
        ).await?;
        Ok(())
    }).await
}

/// A distinct live end can replace an unmanaged end's cleanup after admission has ended.
pub(crate) async fn supersede_unmanaged(
    pool: &Pool,
    owner: WakeBinding<'_>,
    previous: &EndState,
) -> Result<(), EndError> {
    let old = previous.spool_key().ok_or(EndError::Changed)?;
    pool.fenced_transaction(None, async |tx| {
        let current = lock_state(tx, owner, None).await?;
        if current.mark != previous.mark || !current.owns_debt(owner, old) {
            return Err(EndError::Changed);
        }
        let mut keys = superseded_keys(current.mark.as_ref());
        keys.push(json!(old));
        tx.execute(
            "UPDATE sessions SET pending_session_end = $2 WHERE id = $1",
            &[&owner.session, &json!({ "superseded_keys": keys })],
        )
        .await?;
        Ok(())
    })
    .await
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Presence {
    Absent,
    Live,
    Unknown,
}

impl EndProof {
    pub(crate) fn ready(&self) -> bool {
        self.progress
            .as_ref()
            .is_some_and(|progress| progress.health_snapshot().recovery_ready)
    }

    pub(crate) async fn presence(&self, run: &RunSnapshot, owner: WakeBinding<'_>) -> Presence {
        let (Some(host), Some(incarnation)) = (&self.host, run.incarnation(owner)) else {
            return Presence::Unknown;
        };
        match host
            .ports
            .terminal(run.id, incarnation.terminal_id)
            .present(Some(&incarnation))
            .await
        {
            Ok(Held::Attempt(false)) => Presence::Absent,
            Ok(Held::Attempt(true) | Held::OtherAttempt) => Presence::Live,
            Err(_) => Presence::Unknown,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum EndError {
    #[error(transparent)]
    Transaction(#[from] TransactionError),
    #[error(transparent)]
    Run(#[from] RunReadError),
    #[error(transparent)]
    Terminal(#[from] repository::RepositoryError),
    #[error(transparent)]
    Status(#[from] EndStatusError),
    #[error("the ended session or run changed")]
    Changed,
    #[error("the queued end no longer proves the terminal is absent")]
    Superseded,
}

impl EndError {
    fn retryable(&self) -> bool {
        let error = match self {
            Self::Transaction(error)
            | Self::Run(RunReadError::Transaction(error))
            | Self::Status(EndStatusError::Transaction(error)) => error,
            Self::Terminal(repository::RepositoryError::Database(error)) => error,
            _ => return false,
        };
        error.refusal() == Some("40P01")
    }
}

pub(crate) struct RunSnapshot {
    pub(crate) id: Uuid,
    pub(crate) attempt: RunAttempt,
    pub(crate) resume_in_progress: bool,
    pub(crate) terminal: Option<Terminal>,
    pub(crate) terminal_status: bool,
}

impl RunSnapshot {
    fn identity(&self) -> Value {
        json!({
            "terminal_id": self.attempt.terminal_id,
            "started_at": self.attempt.started_at.map(DateTime::<Utc>::from),
            "terminal": self.terminal.as_ref().map(|row| json!({
                "generation": row.attempt_generation,
                "host_epoch": row.host_epoch,
                "machine_id": row.machine_id,
                "project_id": row.project_id,
                "session_id": row.session_id,
                "run_id": row.agent_run_id,
            })),
        })
    }

    pub(crate) fn incarnation(&self, owner: WakeBinding<'_>) -> Option<TerminalIncarnation> {
        let row = self.terminal.as_ref()?;
        (row.machine_id == owner.scope.machine_id
            && row.project_id == owner.scope.project_id
            && row.agent_run_id == Some(self.id)
            && row.session_id.is_none_or(|id| id == owner.session))
        .then(|| TerminalIncarnation::from(row))
    }
}

pub(crate) struct EndState {
    pub(crate) status: String,
    pub(crate) run: Option<RunSnapshot>,
    pub(crate) mark: Option<Value>,
}

impl EndState {
    pub(crate) fn spool_key(&self) -> Option<&str> {
        self.mark.as_ref()?.get("spool_key")?.as_str()
    }

    pub(crate) fn superseded(&self, key: &str) -> bool {
        superseded_keys(self.mark.as_ref()).contains(&json!(key))
    }

    pub(crate) fn owns_debt(&self, owner: WakeBinding<'_>, key: &str) -> bool {
        self.status == "expired"
            && self.mark.as_ref().is_some_and(|mark| {
                let actual = debt(
                    owner,
                    self.run.as_ref(),
                    key,
                    superseded_keys(Some(mark)),
                    self.owns_run_releases(),
                );
                *mark == actual
            })
    }

    pub(crate) fn owns_run_releases(&self) -> bool {
        self.mark
            .as_ref()
            .and_then(|mark| mark["attempt"]["settled_by_end"].as_bool())
            == Some(true)
    }
}

pub(crate) fn superseded_keys(mark: Option<&Value>) -> Vec<Value> {
    mark.and_then(|mark| mark.get("superseded_keys"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn debt(
    owner: WakeBinding<'_>,
    run: Option<&RunSnapshot>,
    key: &str,
    keys: Vec<Value>,
    owns_run_releases: bool,
) -> Value {
    let attempt = run.map(|run| {
        let mut identity = run.identity();
        identity["settled_by_end"] = json!(owns_run_releases);
        identity
    });
    let mut mark = json!({
        "spool_key": key,
        "machine_id": owner.scope.machine_id,
        "project_id": owner.scope.project_id,
        "run_id": run.map(|run| run.id),
        "attempt": attempt,
    });
    if !keys.is_empty() {
        mark["superseded_keys"] = json!(keys);
    }
    mark
}

pub(crate) async fn inspect(
    pool: &Pool,
    owner: WakeBinding<'_>,
    run_id: Option<Uuid>,
) -> Result<EndState, EndError> {
    pool.transaction(None, async |tx| {
        state_in(tx, owner, run_id, false, None).await
    })
    .await
}

pub(crate) async fn lock_state(
    tx: &Transaction<'_>,
    owner: WakeBinding<'_>,
    run_id: Option<Uuid>,
) -> Result<EndState, EndError> {
    tx.acquire_lock(&SessionVariableMutation {
        session_id: owner.session,
    })
    .await?;
    state_in(tx, owner, run_id, true, None).await
}

async fn state_in(
    tx: &Transaction<'_>,
    owner: WakeBinding<'_>,
    run_id: Option<Uuid>,
    lock: bool,
    extra_terminal: Option<Uuid>,
) -> Result<EndState, EndError> {
    let extra_owner = if let Some(id) = extra_terminal {
        repository::get(tx, id).await?.map(|pane| pane.agent_run_id)
    } else {
        None
    };
    // Run-owned panes, even those owned by another run, precede sessions to match run
    // settlement. Start binds take the session first and only lock panes without a run.
    let early_extra = extra_terminal.filter(|_| extra_owner.flatten().is_some());
    let run = if let Some(id) = run_id {
        let sql = "SELECT terminal_id, started_at, status, resume_metadata_json FROM agent_runs
            WHERE id = $1 AND machine_id = $2 AND (child_session_id IS NULL OR child_session_id = $3)";
        let statement = if lock {
            format!("{sql} FOR UPDATE")
        } else {
            sql.to_owned()
        };
        let row = tx
            .query_opt(&statement, &[&id, &owner.scope.machine_id, &owner.session])
            .await?
            .ok_or(EndError::Changed)?;
        let terminal_id = row
            .try_get::<_, Option<Uuid>>(0)
            .map_err(TransactionError::from)?;
        if let Some(extra) = early_extra.filter(|extra| Some(*extra) != terminal_id) {
            tx.query(
                "SELECT id FROM terminals WHERE id = $1 OR id = $2 ORDER BY id FOR UPDATE",
                &[&extra, &terminal_id],
            )
            .await?;
        }
        let terminal = if let Some(id) = terminal_id {
            if lock {
                repository::get_for_update(tx, id).await?
            } else {
                repository::get(tx, id).await?
            }
        } else {
            None
        };
        let status: String = row.try_get(2).map_err(TransactionError::from)?;
        let metadata: Option<Value> = row.try_get(3).map_err(TransactionError::from)?;
        Some(RunSnapshot {
            id,
            attempt: RunAttempt {
                terminal_id,
                started_at: row
                    .try_get::<_, Option<SystemTime>>(1)
                    .map_err(TransactionError::from)?,
            },
            terminal_status: matches!(
                status.as_str(),
                "success" | "error" | "timeout" | "cancelled"
            ),
            resume_in_progress: resume_in_progress(metadata.as_ref()),
            terminal,
        })
    } else {
        if let Some(terminal) = early_extra {
            repository::get_for_update(tx, terminal).await?;
        }
        None
    };
    if lock {
        // Termination also visits live aliases of the run. Lock all of its session rows
        // together in ID order before either the expiry or the run transition.
        tx.query(
            "SELECT id FROM sessions WHERE id = $1 OR agent_run_id = $2 ORDER BY id FOR UPDATE",
            &[&owner.session, &run_id],
        )
        .await?;
    }
    if let Some(id) = extra_terminal {
        let pane = if early_extra.is_some() {
            repository::get(tx, id).await?
        } else {
            repository::get_for_update(tx, id).await?
        };
        if pane.map(|pane| pane.agent_run_id) != extra_owner {
            return Err(EndError::Changed);
        }
    }
    let row = tx
        .query_opt(
            "SELECT status, pending_session_end FROM sessions
         WHERE id = $1 AND machine_id = $2 AND project_id = $3 AND source = $4
           AND external_id = $5 AND agent_run_id IS NOT DISTINCT FROM $6",
            &[
                &owner.session,
                &owner.scope.machine_id,
                &owner.scope.project_id,
                &owner.source,
                &owner.external_id,
                &run_id,
            ],
        )
        .await?
        .ok_or(EndError::Changed)?;
    Ok(EndState {
        status: row.try_get(0).map_err(TransactionError::from)?,
        mark: row.try_get(1).map_err(TransactionError::from)?,
        run,
    })
}

pub(crate) struct CommitEnd<'a> {
    pub(crate) owner: WakeBinding<'a>,
    pub(crate) previous: &'a EndState,
    pub(crate) status: &'a StatusSink,
    pub(crate) disposition: EndDisposition,
    pub(crate) key: Option<&'a str>,
    pub(crate) verdict: Option<EndedSessionRun<'a>>,
    pub(crate) proof: Option<&'a EndProof>,
}

pub(crate) struct CommittedEnd {
    pub(crate) expired: bool,
    pub(crate) run: Option<EndedRunOutcome>,
}

impl CommitEnd<'_> {
    pub(crate) async fn write(&self, pool: &Pool) -> Result<CommittedEnd, EndError> {
        let mut result = self.write_once(pool).await;
        if result.as_ref().is_err_and(EndError::retryable) {
            result = self.write_once(pool).await;
        }
        result
    }

    /// Only serial inbox replay rechecks host presence under the row locks. The
    /// 2.5-second host deadline covers the listing after a separate, nonlocking
    /// pool read. The five-second replay barrier bounds the whole attempt.
    async fn write_once(&self, pool: &Pool) -> Result<CommittedEnd, EndError> {
        let owner = self.owner;
        let run_id = self.previous.run.as_ref().map(|run| run.id);
        pool.fenced_transaction(None, async |tx| {
            let current = lock_state(tx, owner, run_id).await?;
            if current.status != self.previous.status
                || current.mark != self.previous.mark
                || current.run.as_ref().map(RunSnapshot::identity)
                    != self.previous.run.as_ref().map(RunSnapshot::identity)
                || self.proof.is_some()
                    && current.run.as_ref().is_some_and(|run| {
                        run.resume_in_progress
                            || run.incarnation(owner)
                                != self
                                    .previous
                                    .run
                                    .as_ref()
                                    .and_then(|run| run.incarnation(owner))
                    })
            {
                return Err(EndError::Changed);
            }
            if let (Some(proof), Some(run)) = (self.proof, &current.run) {
                if !proof.ready() {
                    return Err(EndError::Changed);
                }
                match proof.presence(run, owner).await {
                    Presence::Absent => {}
                    Presence::Live => return Err(EndError::Changed),
                    Presence::Unknown => return Err(EndError::Superseded),
                }
            }
            let written = end_session_status_locked_in(
                tx,
                owner.session,
                owner.scope,
                self.disposition,
                self.status.clone(),
            )
            .await?;
            let expired = matches!(written, EndStatusOutcome::Applied(row)
                if row.status.as_deref() == Some("expired"));
            if !expired {
                return Ok(CommittedEnd { expired, run: None });
            }
            let run = if let (Some(verdict), Some(run)) = (&self.verdict, &current.run) {
                let outcome =
                    settle_ended_session_attempt_in(tx, self.status.clone(), verdict, run.attempt)
                        .await?;
                if matches!(
                    outcome,
                    EndedRunOutcome::NotFound
                        | EndedRunOutcome::SessionNotBound
                        | EndedRunOutcome::AttemptChanged
                ) {
                    return Err(EndError::Changed);
                }
                Some(outcome)
            } else {
                None
            };
            if let Some(key) = self.key {
                let mark = debt(
                    owner,
                    current.run.as_ref(),
                    key,
                    superseded_keys(current.mark.as_ref()),
                    matches!(run, Some(EndedRunOutcome::Terminated { .. })),
                );
                tx.execute(
                    "UPDATE sessions SET pending_session_end = $2 WHERE id = $1",
                    &[&owner.session, &mark],
                )
                .await?;
            }
            Ok(CommittedEnd { expired, run })
        })
        .await
    }
}
