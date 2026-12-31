use gobby_agents::capture::TerminalIncarnation;
use gobby_core::degradation::redact_terminal_output;
use gobby_core::postgres_pool::{PoolError, Transaction, TransactionError};
use gobby_core::session_variables::SessionVariableTransfer;
use gobby_tasks::write::claims::record_successful_claim;
use gobby_tasks::write::dispatch_mutex::clear_dispatch_mutex_by_run_in;
use gobby_tasks::write::run_claim_release::{
    ClaimKind, RunClaim, lock_run_claim_in, release_run_claim_in,
};
use gobby_terminals::repository::{self, RepositoryError};
use gobby_terminals::workspace_placement::{bind_owned, rollback_owned};
use gobby_terminals::write::Refusal as WriteRefusal;
use gobby_terminals::write::verified_submit::{
    LaunchPromptMarker, launch_prompt_marker, reserve_launch_prompt_in,
};
use serde_json::json;
use tokio_postgres::error::SqlState;
use uuid::Uuid;

use super::admission::{Attempt, Seat, TASK_ACTIONABLE};
use crate::wake_host::LaunchProof;

#[derive(Debug)]
struct PromptBindingChanged;

impl std::fmt::Display for PromptBindingChanged {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("launch prompt settlement binding changed")
    }
}

impl std::error::Error for PromptBindingChanged {}

pub(super) fn retry_prompt_settlement(error: &anyhow::Error) -> bool {
    let transaction = error.downcast_ref::<TransactionError>().or_else(|| {
        let repository = error.downcast_ref::<RepositoryError>().or_else(|| {
            match error.downcast_ref::<WriteRefusal>() {
                Some(WriteRefusal::Repository(error)) => Some(error),
                _ => None,
            }
        });
        match repository {
            Some(RepositoryError::Database(error)) => Some(error),
            _ => None,
        }
    });
    match transaction {
        Some(
            TransactionError::DeadlinePassed
            | TransactionError::IndeterminateCommit(_)
            | TransactionError::IndeterminateCommitTimeout
            | TransactionError::RollbackUnconfirmed(_),
        )
        | Some(TransactionError::Pool(PoolError::AcquireTimeout | PoolError::Unavailable { .. })) => {
            true
        }
        Some(TransactionError::Server(error)) => {
            error.is_closed()
                || error.code().is_some_and(|code| {
                    [
                        SqlState::LOCK_NOT_AVAILABLE,
                        SqlState::T_R_SERIALIZATION_FAILURE,
                        SqlState::T_R_DEADLOCK_DETECTED,
                        SqlState::ADMIN_SHUTDOWN,
                        SqlState::CRASH_SHUTDOWN,
                        SqlState::CANNOT_CONNECT_NOW,
                    ]
                    .contains(code)
                })
        }
        _ => false,
    }
}

#[cfg(test)]
#[tokio::test]
async fn prompt_settlement_retries_only_recognized_database_outcomes() -> anyhow::Result<()> {
    let url = gobby_test_support::hub_guard::database_url_for_tests()?;
    let (client, connection) = tokio_postgres::connect(&url, tokio_postgres::NoTls).await?;
    let connection = tokio::spawn(connection);
    let lock = client
        .batch_execute("DO $$ BEGIN RAISE EXCEPTION USING ERRCODE = '55P03'; END $$")
        .await
        .expect_err("the fixture raises lock_not_available");
    let stopped = client
        .batch_execute("DO $$ BEGIN RAISE EXCEPTION USING ERRCODE = '57P01'; END $$")
        .await
        .expect_err("the fixture raises admin_shutdown");
    let unobserved = client
        .batch_execute("DO $$ BEGIN RAISE EXCEPTION USING ERRCODE = '40003'; END $$")
        .await
        .expect_err("the fixture raises statement_completion_unknown");
    drop(client);
    connection.await??;

    let wrapped =
        WriteRefusal::Repository(RepositoryError::Database(TransactionError::Server(lock)));
    for error in [
        anyhow::Error::from(wrapped),
        TransactionError::Server(stopped).into(),
        TransactionError::IndeterminateCommit(unobserved).into(),
        TransactionError::IndeterminateCommitTimeout.into(),
        TransactionError::RollbackUnconfirmed(Box::new(TransactionError::Aborted)).into(),
        TransactionError::DeadlinePassed.into(),
    ] {
        assert!(retry_prompt_settlement(&error), "{error:#}");
    }
    for error in [
        anyhow::Error::from(PromptBindingChanged),
        TransactionError::Unfenced.into(),
        TransactionError::Aborted.into(),
        WriteRefusal::StaleLease.into(),
    ] {
        assert!(!retry_prompt_settlement(&error), "{error:#}");
    }
    Ok(())
}

/// Commit the launch receipt, state and claim together. Only the admission's
/// owner can transfer a claim, and a task changed since admission is left alone.
pub(super) async fn started(
    tx: &Transaction<'_>,
    attempt: &Attempt,
    claim: bool,
    pid: Option<i64>,
    recovered_terminal: Option<&TerminalIncarnation>,
    prompt_pending: bool,
) -> anyhow::Result<bool> {
    let id = &attempt.identity;
    let child = id.child_session_id;
    let parent = id.parent_session_id;
    let run = id.run_id;
    let receipt = start_receipt(parent, run);
    if let Some(task) = attempt.claimed_task {
        // Ordinary task claims lock this row before taking session-variable locks.
        tx.query_opt("SELECT id FROM tasks WHERE id = $1 FOR UPDATE", &[&task])
            .await?;
    }
    let seats = SessionVariableTransfer::new([attempt.actor, parent, child]);
    tx.acquire_lock(&seats).await?;
    if tx
        .query_opt(
            "SELECT id FROM inter_session_messages WHERE id = $1",
            &[&receipt],
        )
        .await?
        .is_some()
    {
        return Ok(false);
    }
    if let Some(recovered) = recovered_terminal
        && !lock_recovered_terminal(tx, attempt, recovered, Some(repository::State::Live)).await?
    {
        return Ok(false);
    }
    let pid = pid.and_then(|value| i32::try_from(value).ok());
    if tx
        .execute(
            "UPDATE agent_runs SET status = 'running', started_at = COALESCE(started_at, now()),
         updated_at = now(), pid = COALESCE($4, pid),
         resume_metadata_json = resume_metadata_json
             - 'native_spawn_phase' - 'native_spawn_claim_requested' - 'native_spawn_last_probe'
         WHERE id = $1 AND child_session_id = $2 AND machine_id = $3
         AND status IN ('pending', 'running')
         AND COALESCE(resume_metadata_json ->> 'native_spawn_phase', '') <> 'prompt'",
            &[&run, &child, &id.machine_id, &pid],
        )
        .await?
        != 1
    {
        return Ok(false);
    }
    if let Some(placement) = attempt.placement {
        let terminal = repository::get(tx, placement.terminal_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("launch placement terminal is missing"))?;
        anyhow::ensure!(
            bind_owned(tx, placement, &terminal).await?,
            "launch placement is no longer owned"
        );
    }
    if prompt_pending {
        let terminal_id = id
            .terminal_id
            .ok_or_else(|| anyhow::anyhow!("launch terminal missing"))?;
        let row = repository::get_for_update(tx, terminal_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("launch terminal missing"))?;
        anyhow::ensure!(
            row.agent_run_id == Some(run)
                && row.session_id == Some(child)
                && row.machine_id == id.machine_id
                && row.project_id == id.project_id,
            "launch terminal changed owner"
        );
        reserve_launch_prompt_in(tx, &row, &format!("launch:{}", id.attempt_id)).await?;
        let phase = json!({"native_spawn_phase": "prompt",
            "native_spawn_prompt_terminal_generation": row.attempt_generation});
        tx.execute(
            "UPDATE agent_runs SET resume_metadata_json =
            COALESCE(resume_metadata_json, '{}'::jsonb) || $2 WHERE id = $1",
            &[&run, &phase],
        )
        .await?;
    }
    // Match SessionEnd: the run and any terminal lock precede the seat rows.
    tx.query(
        "SELECT id FROM sessions WHERE id = ANY($1) ORDER BY id FOR UPDATE",
        &[&seats.session_ids()],
    )
    .await?;
    let updated = tx
        .execute(
            "UPDATE sessions SET status = 'active', updated_at = now()
         WHERE id = $1 AND agent_run_id = $2",
            &[&child, &run],
        )
        .await?;
    anyhow::ensure!(updated == 1, "launch seat is no longer owned");
    if let Some(task) = attempt.claimed_task {
        transfer_claim(tx, attempt, task).await?;
    }
    // The run keeps its task lease until it ends.
    if !prompt_pending {
        report_started(tx, attempt, claim, None).await?;
    }
    Ok(true)
}

fn start_receipt(parent: Uuid, run: Uuid) -> Uuid {
    Uuid::new_v5(
        &Uuid::NAMESPACE_URL,
        format!("gobby:agent-started:{parent}:{run}").as_bytes(),
    )
}

pub(super) async fn finish_prompt(
    tx: &Transaction<'_>,
    attempt: &Attempt,
    claim: bool,
    bound: &TerminalIncarnation,
    proof: Option<&LaunchProof>,
) -> anyhow::Result<bool> {
    let id = &attempt.identity;
    let reason = proof.is_none().then_some(super::LAUNCH_PROMPT_DRAFT);
    let updated = tx
        .execute(
            "UPDATE agent_runs SET error = COALESCE($5, error), updated_at = now(),
           resume_metadata_json = CASE WHEN $5::text IS NULL THEN resume_metadata_json
             - 'native_spawn_phase' - 'native_spawn_prompt_terminal_generation'
             ELSE resume_metadata_json || '{\"native_spawn_phase\":\"prompt_attention\"}'::jsonb END
         WHERE id = $1 AND child_session_id = $2 AND machine_id = $3 AND terminal_id = $4
           AND status = 'running' AND resume_metadata_json ->> 'native_spawn_phase' = 'prompt'
           AND resume_metadata_json -> 'native_spawn_prompt_terminal_generation' = to_jsonb($6::int)",
            &[
                &id.run_id,
                &id.child_session_id,
                &id.machine_id,
                &id.terminal_id,
                &reason,
                &bound.attempt_generation,
            ],
        )
        .await?;
    if updated == 0 {
        let receipt = start_receipt(id.parent_session_id, id.run_id);
        return Ok(tx.query_opt(
            "SELECT id FROM inter_session_messages WHERE id = $1 AND from_session = $2
               AND to_session = $3 AND metadata_json ->> 'error_code' IS NOT DISTINCT FROM $4::text",
            &[&receipt, &id.child_session_id, &id.parent_session_id, &reason],
        ).await?.is_some());
    }
    anyhow::ensure!(
        id.terminal_id == Some(bound.terminal_id),
        PromptBindingChanged
    );
    if let Some(proof) = proof {
        anyhow::ensure!(proof.confirm_in(tx).await?, PromptBindingChanged);
    } else {
        anyhow::ensure!(
            lock_recovered_terminal(tx, attempt, bound, Some(repository::State::Live)).await?,
            PromptBindingChanged
        );
        let row = repository::get_for_update(tx, bound.terminal_id)
            .await?
            .ok_or(PromptBindingChanged)?;
        anyhow::ensure!(
            launch_prompt_marker(&row, &format!("launch:{}", id.attempt_id))
                == Some(LaunchPromptMarker::Reserved),
            PromptBindingChanged
        );
    }
    report_started(tx, attempt, claim, reason).await?;
    Ok(true)
}

async fn report_started(
    tx: &Transaction<'_>,
    attempt: &Attempt,
    claim: bool,
    reason: Option<&str>,
) -> anyhow::Result<()> {
    let id = &attempt.identity;
    report_start(
        tx,
        id.run_id,
        id.child_session_id,
        id.parent_session_id,
        claim,
        reason,
    )
    .await
}

pub(super) async fn report_start(
    tx: &Transaction<'_>,
    run: Uuid,
    child: Uuid,
    parent: Uuid,
    claim: bool,
    reason: Option<&str>,
) -> anyhow::Result<()> {
    let receipt = start_receipt(parent, run);
    let mut metadata = json!({"run_id": run, "child_session_id": child, "claim": claim});
    let (kind, content) = if let Some(reason) = reason {
        metadata["error_code"] = json!(reason);
        let content = if reason == super::LAUNCH_PROMPT_DRAFT {
            format!(
                "Agent is running without its launch prompt because the pane held an operator draft. Run {run}, session {child}."
            )
        } else {
            format!("Agent launch failed with {reason}. Run {run}, session {child}.")
        };
        ("agent_launch_prompt_failed", content)
    } else {
        (
            "agent_started",
            format!(
                "Agent started: run {run}, session {child}. This receipt survives an interrupted spawn response. Use stop_agent(run_id=\"{run}\") if this run is no longer wanted."
            ),
        )
    };
    tx.execute(
        "INSERT INTO inter_session_messages
         (id, from_session, to_session, content, sent_at, message_type, metadata_json)
         VALUES ($1, $2, $3, $4, now(), $5, $6) ON CONFLICT (id) DO NOTHING",
        &[&receipt, &child, &parent, &content, &kind, &metadata],
    )
    .await?;
    Ok(())
}

async fn transfer_claim(tx: &Transaction<'_>, attempt: &Attempt, task: Uuid) -> anyhow::Result<()> {
    let run = attempt.identity.run_id;
    let child = attempt.identity.child_session_id;
    let query = format!(
        "SELECT claimed_by_session_id FROM tasks
             WHERE id = $1 AND ({TASK_ACTIONABLE})
               AND (claimed_by_session_id IS NULL OR claimed_by_session_id IN ($2, $4))
               AND EXISTS (SELECT 1 FROM task_dispatch_mutex WHERE task_id = $1 AND run_id = $3)
             FOR UPDATE"
    );
    let row = tx
        .query_opt(&query, &[&task, &attempt.actor, &run, &child])
        .await?;
    let Some(row) = row else {
        tx.execute(
            "UPDATE agent_runs SET claimed_session_id = NULL WHERE id = $1",
            &[&run],
        )
        .await?;
        tracing::info!(run_id = %run, task_id = %task, "Skipped task claim transfer at agent startup");
        return Ok(());
    };
    let prior: Option<Uuid> = row.try_get(0)?;
    if prior == Some(child) {
        return Ok(());
    }
    tx.execute(
        "UPDATE tasks SET claimed_by_session_id = $1, updated_at = now()
         WHERE id = $2",
        &[&child, &task],
    )
    .await?;
    record_successful_claim(tx, &task.to_string(), child, prior, prior.is_some()).await?;
    Ok(())
}

/// Store the model that the agent's own machine looked up, for this attempt alone.
pub(super) async fn found_model(
    tx: &Transaction<'_>,
    attempt: &Attempt,
    model: &str,
) -> Result<u64, TransactionError> {
    let id = &attempt.identity;
    tx.execute(
        "UPDATE agent_runs SET model = $5, updated_at = now()
         WHERE id = $1 AND child_session_id = $2 AND machine_id = $3
           AND terminal_id IS NOT DISTINCT FROM $4
           AND status IN ('pending', 'running') AND model = 'auto'",
        &[
            &id.run_id,
            &id.child_session_id,
            &id.machine_id,
            &id.terminal_id,
            &model,
        ],
    )
    .await
}

pub(super) async fn failed(
    tx: &Transaction<'_>,
    attempt: &Attempt,
    status: &'static str,
    error: &str,
    retire_grant: bool,
    recovered_terminal: Option<&TerminalIncarnation>,
) -> anyhow::Result<bool> {
    let id = &attempt.identity;
    let run = id.run_id;
    let child = id.child_session_id;
    tx.acquire_lock(&SessionVariableTransfer::new([child]))
        .await?;
    if let Some(recovered) = recovered_terminal
        && !lock_recovered_terminal(tx, attempt, recovered, None).await?
    {
        return Ok(false);
    }
    let changed = tx
        .query_opt(
            "UPDATE agent_runs SET status = $4, error = $5, completed_at = now(), updated_at = now(),
             resume_metadata_json = CASE WHEN $6 THEN COALESCE(resume_metadata_json, '{}'::jsonb)
                 || '{\"native_spawn_phase\":\"retire\",\"native_spawn_stop_completion\":true}'::jsonb
                 ELSE resume_metadata_json END
         WHERE id = $1 AND child_session_id = $2 AND machine_id = $3
           AND terminal_id IS NOT DISTINCT FROM $7
           AND status IN ('pending', 'running') AND ($4 <> 'cancelled' OR status = 'pending')
         RETURNING started_at IS NOT NULL",
            &[&run, &child, &id.machine_id, &status, &error, &retire_grant, &id.terminal_id],
        )
        .await?;
    let Some(changed) = changed else {
        return Ok(false);
    };
    let started: bool = changed.try_get(0)?;
    if let Some(terminal) = id.terminal_id {
        repository::exit_run_terminal_in(tx, terminal, &[]).await?;
        if let Some(placement) = attempt.placement
            && let Some(terminal) = repository::get(tx, terminal).await?
        {
            rollback_owned(tx, placement, &terminal).await?;
        }
    }
    tx.query_opt(
        "SELECT id FROM sessions WHERE id = $1 FOR UPDATE",
        &[&child],
    )
    .await?;
    release_failed_seat(tx, attempt, started).await?;
    if !retire_grant {
        clear_dispatch_mutex_by_run_in(tx, run).await?;
    }
    Ok(true)
}

pub(super) async fn lock_recovered_terminal(
    tx: &Transaction<'_>,
    attempt: &Attempt,
    observed: &TerminalIncarnation,
    state: Option<repository::State>,
) -> anyhow::Result<bool> {
    let id = &attempt.identity;
    if tx
        .query_opt(
            "SELECT id FROM agent_runs WHERE id = $1 AND child_session_id = $2
             AND machine_id = $3 AND terminal_id = $4 FOR UPDATE",
            &[
                &id.run_id,
                &id.child_session_id,
                &id.machine_id,
                &observed.terminal_id,
            ],
        )
        .await?
        .is_none()
    {
        return Ok(false);
    }
    Ok(repository::get_for_update(tx, observed.terminal_id)
        .await?
        .is_some_and(|row| {
            state.is_none_or(|state| row.state == state)
                && row.agent_run_id == Some(id.run_id)
                && row.session_id == Some(id.child_session_id)
                && row.machine_id == id.machine_id
                && row.attempt_generation == observed.attempt_generation
        }))
}

pub(super) async fn release_failed_seat(
    tx: &Transaction<'_>,
    attempt: &Attempt,
    started: bool,
) -> anyhow::Result<()> {
    let child = attempt.identity.child_session_id;
    let run = attempt.identity.run_id;
    if let Seat::Resumed { previous_run } = &attempt.seat
        && !started
    {
        tx.execute(
            "UPDATE sessions SET agent_run_id = $3, updated_at = now()
             WHERE id = $1 AND agent_run_id = $2",
            &[&child, &run, previous_run],
        )
        .await?;
    } else {
        tx.execute(
            "UPDATE sessions SET status = 'expired', updated_at = now()
             WHERE id = $1 AND agent_run_id = $2",
            &[&child, &run],
        )
        .await?;
    }
    Ok(())
}

pub(super) async fn release_retired_run_claim(
    tx: &Transaction<'_>,
    run: Uuid,
    machine: Uuid,
) -> anyhow::Result<()> {
    if let Some(row) = tx
        .query_opt(
            "SELECT task_id, child_session_id, claimed_session_id FROM agent_runs
             WHERE id = $1 AND machine_id = $2 AND started_at IS NOT NULL
             AND task_id IS NOT NULL AND child_session_id = claimed_session_id
             AND resume_metadata_json ->> 'native_spawn_phase' = 'retire'",
            &[&run, &machine],
        )
        .await?
    {
        let claim = RunClaim {
            run_id: run,
            task_id: row.try_get(0)?,
            session_id: row.try_get(1)?,
            claimer: row.try_get(2)?,
            kind: ClaimKind::Owned {
                owner_may_resume: false,
            },
        };
        if lock_run_claim_in(tx, &claim).await?.is_none()
            && release_run_claim_in(tx, &claim, chrono::Utc::now()).await?
        {
            return Ok(());
        }
    }
    clear_dispatch_mutex_by_run_in(tx, run).await?;
    Ok(())
}

pub(super) fn health_error(snapshot: Option<&str>, prompt: &str) -> String {
    let mut error = String::from("Agent terminal exited during startup");
    if let Some(snapshot) = snapshot.filter(|snapshot| !snapshot.is_empty()) {
        let safe = if prompt.is_empty() {
            redact_terminal_output(snapshot)
        } else {
            redact_terminal_output(&snapshot.replace(prompt, "[redacted prompt]"))
        };
        const LIMIT: usize = 1024;
        const MARKER: &str = "[truncated]\n";
        error.push_str("\nPane output:\n");
        if safe.chars().count() > LIMIT {
            error.push_str(MARKER);
            if let Some((start, _)) = safe.char_indices().rev().nth(LIMIT - MARKER.len() - 1) {
                error.push_str(&safe[start..]);
            }
        } else {
            error.push_str(&safe);
        }
    }
    error
}
