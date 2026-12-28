//! Operator release of a held run whose machine is gone.

use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_sessions::mutate::StatusSink;
use gobby_terminals::repository::get_for_update;
use uuid::Uuid;

use crate::remote_stop::{
    held_stop_in, record_prompt_failure_in, release_hold_in, run_workspace_held_in,
};
use crate::runs::RunReadError;
use crate::termination::fail_run_in;

/// The hold the operator names. Every field must match the stored one.
#[derive(Debug)]
pub struct HeldRunRelease<'a> {
    pub run_id: Uuid,
    pub machine_id: Uuid,
    pub terminal_id: Uuid,
    pub attempt_generation: i32,
    pub expected_host_epoch: Option<&'a str>,
    pub by: &'a str,
    pub reason: &'a str,
}

/// Why nothing was released. Every refusal leaves the run unchanged.
#[derive(Debug, PartialEq, Eq)]
pub enum ReleaseRefusal {
    NotHeld,
    Unreadable,
    Mismatch,
    /// The executions that still have an unrevoked credential.
    CredentialsNotRevoked(Vec<Uuid>),
    MachineConnected,
}

#[derive(Debug)]
pub enum ReleaseError {
    Refused(ReleaseRefusal),
    Read(RunReadError),
}

impl From<RunReadError> for ReleaseError {
    fn from(error: RunReadError) -> Self {
        Self::Read(error)
    }
}

impl From<TransactionError> for ReleaseError {
    fn from(error: TransactionError) -> Self {
        Self::Read(error.into())
    }
}

/// Release the workspace hold of a run on a lost machine, and fail the run if it is still
/// active. It revokes nothing and keeps the exact stop pending: launch and deletion of the
/// checkout wait until that stop is proven.
pub async fn release_held_run(
    pool: &Pool,
    sessions: StatusSink,
    release: &HeldRunRelease<'_>,
    connected: impl Fn() -> bool,
) -> Result<(), ReleaseError> {
    let refuse = |refusal| Err(ReleaseError::Refused(refusal));
    let run_id = release.run_id;
    pool.fenced_transaction(None, async |tx| {
        // Credential issue takes this lock too. The bindings are read in a later statement,
        // so an issue that committed first is seen.
        tx.execute(
            "SELECT pg_advisory_xact_lock(hashtextextended($1::uuid::text, 0))",
            &[&run_id],
        )
        .await?;
        let Some(run) = tx
            .query_opt(
                "SELECT status, terminal_id FROM agent_runs WHERE id = $1 FOR UPDATE",
                &[&run_id],
            )
            .await?
        else {
            return refuse(ReleaseRefusal::NotHeld);
        };
        if !run_workspace_held_in(tx, run_id).await? {
            return refuse(ReleaseRefusal::NotHeld);
        }
        let Some(held) = held_stop_in(tx, run_id).await? else {
            return refuse(ReleaseRefusal::Unreadable);
        };
        // The replay finds the kept stop only on an errored run with this exact terminal.
        let active = matches!(run.get::<_, &str>(0), "pending" | "running");
        if held.machine_id != release.machine_id
            || held.terminal_id != release.terminal_id
            || held.attempt_generation != release.attempt_generation
            || held.expected_host_epoch.as_deref() != release.expected_host_epoch
            || !(active || run.get::<_, &str>(0) == "error")
            || run.get::<_, Option<Uuid>>(1) != Some(held.terminal_id)
        {
            return refuse(ReleaseRefusal::Mismatch);
        }
        let same_attempt = get_for_update(tx, held.terminal_id)
            .await
            .map_err(RunReadError::from)?
            .is_some_and(|terminal| {
                terminal.machine_id == held.machine_id
                    && terminal.agent_run_id == Some(run_id)
                    && terminal.attempt_generation == held.attempt_generation
                    && terminal.host_epoch == held.expected_host_epoch
            });
        if !same_attempt {
            return refuse(ReleaseRefusal::Mismatch);
        }
        let executions: Vec<Uuid> = tx
            .query(
                "SELECT DISTINCT managed_execution_id
                 FROM gobby_agent_auth.unrevoked_run_bindings($1) ORDER BY 1",
                &[&run_id],
            )
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect();
        if !executions.is_empty() {
            return refuse(ReleaseRefusal::CredentialsNotRevoked(executions));
        }
        if active {
            let error = format!("Run released by the operator: {}", release.reason);
            fail_run_in(tx, sessions, run_id, &error).await?;
        }
        record_prompt_failure_in(tx, run_id, held.machine_id).await?;
        release_hold_in(tx, run_id, release.by, release.reason).await?;
        // Last check before the commit: a machine that is back proves its own stop.
        if connected() {
            return refuse(ReleaseRefusal::MachineConnected);
        }
        Ok(())
    })
    .await
}
