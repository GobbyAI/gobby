//! Recover: release the claims of this machine's ended runs once the run's agent is proven gone,
//! by the host's answer and the recorded process group, or by a restart of this machine since
//! every attempt of the run started. Each claim is released in its own transaction that
//! rechecks, under its locks, everything the proof rested on.

use std::collections::HashMap;
use std::time::Duration;

use chrono::Utc;
use gobby_core::postgres_pool::TransactionError;
use gobby_tasks::write::WriteError;
use gobby_tasks::write::run_claim_release::{
    ClaimKind, RunClaim, lock_run_claim_in, release_run_claim_in, runs_of_session,
};
use tokio_postgres::error::SqlState;
use uuid::Uuid;

use super::host::{Answer, Host};
use super::{ENDED, PassOutcome, col, settled_row};
use crate::capture::TerminalIncarnation;
use crate::run_recovery::{GroupState, RecoveryPair};

/// The claims of this machine's ended runs' sessions, after the cursor `$4`: each open,
/// unescalated task a session of the run owns, and each task a cancelled run's session still
/// names in its claim variables that it does not own. With them, what proves the run's agent
/// gone: its terminal's attempt and recorded group, its pid, every terminal of the run, and
/// whether this machine booted more than a minute after every attempt of the run started, from
/// the uptime `$3` in seconds.
const CANDIDATES: &str = "WITH pairs AS (
         SELECT r.id AS run_id, t.id AS task_id, s.id AS session_id, FALSE AS leftover
         FROM agent_runs r
         JOIN sessions s ON s.id = r.child_session_id OR s.agent_run_id = r.id
         JOIN tasks t ON t.claimed_by_session_id = s.id
         WHERE r.machine_id = $1 AND r.status = ANY($2)
           AND t.closed_at IS NULL AND t.escalated_at IS NULL
           AND COALESCE(t.is_escalated, FALSE) IS FALSE
         UNION
         SELECT r.id, t.id, s.id, TRUE
         FROM agent_runs r
         JOIN sessions s ON s.id = r.child_session_id OR s.agent_run_id = r.id
         JOIN session_variables sv ON sv.session_id = s.id
         JOIN tasks t ON jsonb_typeof(sv.variables -> 'claimed_tasks') = 'object'
                     AND sv.variables -> 'claimed_tasks' ? t.id::text
         WHERE r.machine_id = $1 AND r.status = 'cancelled'
           AND t.claimed_by_session_id IS DISTINCT FROM s.id
     )
     SELECT p.run_id, p.task_id, p.session_id, p.leftover, r.status,
            r.claimed_session_id, r.child_session_id, r.terminal_id, r.pid,
            term.id, term.attempt_generation, term.host_epoch,
            CASE WHEN jsonb_typeof(term.process -> 'pgid') = 'number'
                 THEN term.process ->> 'pgid' END,
            $3::float8 IS NOT NULL AND GREATEST(
                (SELECT max(a.attempt_started_at) FROM terminals a
                 WHERE a.agent_run_id = r.id OR a.id = r.terminal_id),
                r.created_at) < now() - $3::float8 * interval '1 second' - interval '60 seconds',
            ARRAY(SELECT a.id FROM terminals a WHERE a.agent_run_id = r.id OR a.id = r.terminal_id)
     FROM pairs p
     JOIN agent_runs r ON r.id = p.run_id
     LEFT JOIN terminals term ON term.id = r.terminal_id
     WHERE $4::uuid IS NULL OR p.run_id > $4::uuid
     ORDER BY p.run_id, p.task_id, p.leftover";

/// A claim and what its proof rests on, as read.
struct Candidate {
    run_id: Uuid,
    task_id: Uuid,
    session_id: Uuid,
    leftover: bool,
    success: bool,
    claimer: Option<Uuid>,
    child: Option<Uuid>,
    terminal_id: Option<Uuid>,
    pid: Option<i32>,
    /// The run's terminal row, when it exists.
    terminal: Option<TerminalIncarnation>,
    pgid: Option<String>,
    restarted: bool,
    run_terminals: Vec<Uuid>,
}

enum Proof {
    /// The budget ran out before a question the proof needs.
    Unasked,
    Decided(bool),
}

/// Recover after `cursor`, and answer where the next pass starts.
pub(super) async fn recover(
    host: &Host<'_, '_>,
    cursor: Option<Uuid>,
    uptime: Option<Duration>,
    outcome: &mut PassOutcome,
) -> Option<Uuid> {
    let candidates = match read(host, cursor, uptime).await {
        Ok(candidates) => candidates,
        Err(error) => {
            outcome.fail(error);
            return cursor;
        }
    };
    let mut proofs: HashMap<Uuid, bool> = HashMap::new();
    // By session: every run of the session when all are ended and none is parked.
    let mut run_sets: HashMap<Uuid, Option<Vec<Uuid>>> = HashMap::new();
    // Every question first, so a release's lock wait never spends the host budget.
    let mut proven_pairs = Vec::new();
    let mut last = cursor;
    let mut next = None;
    for candidate in candidates {
        let runs = match run_sets.get(&candidate.session_id) {
            Some(runs) => runs.clone(),
            None => match settled_runs(host, candidate.session_id).await {
                Ok(runs) => {
                    run_sets.insert(candidate.session_id, runs.clone());
                    runs
                }
                Err(error) => {
                    outcome.fail(error);
                    continue;
                }
            },
        };
        let Some(runs) = runs else { continue };
        let proven = match proofs.get(&candidate.run_id) {
            Some(proven) => *proven,
            None => match prove(host, &candidate, outcome).await {
                Proof::Unasked => {
                    next = last;
                    break;
                }
                Proof::Decided(proven) => {
                    proofs.insert(candidate.run_id, proven);
                    proven
                }
            },
        };
        last = Some(candidate.run_id);
        if proven {
            proven_pairs.push((candidate, runs));
        }
    }
    for (candidate, runs) in proven_pairs {
        host.pass
            .ports
            .after_read(&RecoveryPair {
                run_id: candidate.run_id,
                task_id: candidate.task_id,
                session_id: candidate.session_id,
            })
            .await;
        match release(host, &candidate, &runs).await {
            Ok(true) if !candidate.leftover => {
                outcome.released.push((candidate.run_id, candidate.task_id));
            }
            Ok(_) => {}
            Err(error) if lock_refused(&error) => {}
            Err(error) => outcome.fail(error),
        }
    }
    next
}

async fn read(
    host: &Host<'_, '_>,
    cursor: Option<Uuid>,
    uptime: Option<Duration>,
) -> Result<Vec<Candidate>, WriteError> {
    let pass = host.pass;
    let uptime = uptime.map(|uptime| uptime.as_secs_f64());
    pass.pool
        .transaction(None, async |tx| {
            let rows = tx
                .query(CANDIDATES, &[&pass.machine_id, &ENDED, &uptime, &cursor])
                .await?;
            let mut candidates = Vec::with_capacity(rows.len());
            for row in rows {
                let status: String = col(&row, 4)?;
                let terminal_row: Option<Uuid> = col(&row, 9)?;
                let terminal = match terminal_row {
                    Some(terminal_id) => Some(TerminalIncarnation {
                        terminal_id,
                        attempt_generation: col(&row, 10)?,
                        host_epoch: col(&row, 11)?,
                    }),
                    None => None,
                };
                candidates.push(Candidate {
                    run_id: col(&row, 0)?,
                    task_id: col(&row, 1)?,
                    session_id: col(&row, 2)?,
                    leftover: col(&row, 3)?,
                    success: status == "success",
                    claimer: col(&row, 5)?,
                    child: col(&row, 6)?,
                    terminal_id: col(&row, 7)?,
                    pid: col(&row, 8)?,
                    terminal,
                    pgid: col(&row, 12)?,
                    restarted: col(&row, 13)?,
                    run_terminals: col(&row, 14)?,
                });
            }
            Ok(candidates)
        })
        .await
}

/// The runs of `session`, as [`runs_of_session`] defines them, with their stored ending.
fn session_runs_sql(lock: &str) -> String {
    format!(
        "SELECT a.id, a.status, a.terminal_reason, a.resume_metadata_json,
                a.child_session_id, a.claimed_session_id, a.terminal_id
         FROM agent_runs a
         WHERE a.id IN (SELECT x.id FROM ({}) x)
         ORDER BY a.id{lock}",
        runs_of_session("$1")
    )
}

/// Every run of `session` in id order when all are ended and none is parked, else `None`.
async fn settled_runs(host: &Host<'_, '_>, session: Uuid) -> Result<Option<Vec<Uuid>>, WriteError> {
    let statement = session_runs_sql("");
    host.pass
        .pool
        .transaction(None, async |tx| {
            let mut runs = Vec::new();
            for row in tx.query(&statement, &[&session]).await? {
                if !settled_row(&row, 1)? {
                    return Ok(None);
                }
                runs.push(col(&row, 0)?);
            }
            Ok(Some(runs))
        })
        .await
}

/// Whether the run's agent is proven gone. A restart of this machine since every attempt
/// started proves it without a question, unless a recorded group is still alive. Otherwise the
/// host is asked about the run's terminal, unless a terminal of the run is in doubt, and an
/// absent attempt needs its recorded group dead; a run without a terminal needs its pid's group
/// dead.
async fn prove(host: &Host<'_, '_>, candidate: &Candidate, outcome: &mut PassOutcome) -> Proof {
    let ports = host.pass.ports;
    let pgid = candidate
        .pgid
        .as_deref()
        .and_then(|pgid| pgid.parse::<i32>().ok())
        .filter(|pgid| *pgid > 1);
    let pid = candidate.pid.filter(|pid| *pid > 1);
    let known = pgid.or(pid);
    if candidate.restarted && known.is_none_or(|group| ports.group(group) != GroupState::Alive) {
        return Proof::Decided(true);
    }
    let in_doubt = candidate
        .run_terminals
        .iter()
        .any(|terminal| host.pass.held_terminals.contains(terminal));
    match &candidate.terminal {
        Some(_) if in_doubt => Proof::Decided(false),
        Some(terminal) => {
            match host
                .settle(candidate.run_id, candidate.success, terminal, outcome)
                .await
            {
                Answer::Unasked => Proof::Unasked,
                Answer::Held => Proof::Decided(false),
                Answer::Absent => {
                    Proof::Decided(pgid.is_some_and(|group| ports.group(group) == GroupState::Dead))
                }
            }
        }
        None => Proof::Decided(pid.is_some_and(|group| ports.group(group) == GroupState::Dead)),
    }
}

/// Release `candidate` in its own fenced transaction, after rechecking under its locks that
/// the claim, the session's runs, the run's sessions and terminal, and the attempt asked about
/// are as read. A lock wait longer than two seconds, or a run or terminal row locked elsewhere,
/// refuses with `lock_not_available`.
async fn release(
    host: &Host<'_, '_>,
    candidate: &Candidate,
    runs: &[Uuid],
) -> Result<bool, WriteError> {
    let claim = RunClaim {
        run_id: candidate.run_id,
        task_id: candidate.task_id,
        session_id: candidate.session_id,
        claimer: candidate.claimer,
        kind: if candidate.leftover {
            ClaimKind::Leftover
        } else {
            ClaimKind::Owned {
                owner_may_resume: candidate.success,
            }
        },
    };
    let statement = session_runs_sql(" FOR SHARE OF a NOWAIT");
    host.pass
        .pool
        .fenced_transaction(None, async |tx| {
            tx.execute("SET LOCAL lock_timeout = '2s'", &[]).await?;
            if lock_run_claim_in(tx, &claim).await?.is_some() {
                return Ok(false);
            }
            let rows = tx.query(&statement, &[&candidate.session_id]).await?;
            if rows.len() != runs.len() {
                return Ok(false);
            }
            for (row, expected) in rows.iter().zip(runs) {
                let id: Uuid = col(row, 0)?;
                if id != *expected || !settled_row(row, 1)? {
                    return Ok(false);
                }
                if id == candidate.run_id
                    && (col::<Option<Uuid>>(row, 4)? != candidate.child
                        || col::<Option<Uuid>>(row, 5)? != candidate.claimer
                        || col::<Option<Uuid>>(row, 6)? != candidate.terminal_id)
                {
                    return Ok(false);
                }
            }
            if let Some(terminal) = &candidate.terminal {
                let row = tx
                    .query_opt(
                        "SELECT attempt_generation, host_epoch FROM terminals
                         WHERE id = $1 FOR SHARE NOWAIT",
                        &[&terminal.terminal_id],
                    )
                    .await?;
                let Some(row) = row else { return Ok(false) };
                if col::<i32>(&row, 0)? != terminal.attempt_generation
                    || col::<Option<String>>(&row, 1)? != terminal.host_epoch
                {
                    return Ok(false);
                }
            }
            release_run_claim_in(tx, &claim, Utc::now()).await
        })
        .await
}

/// A lock wait that ran out or a row locked elsewhere: the claim is left for a later pass.
fn lock_refused(error: &WriteError) -> bool {
    matches!(
        error,
        WriteError::Transaction(TransactionError::Server(error))
            if error.code() == Some(&SqlState::LOCK_NOT_AVAILABLE)
    )
}
