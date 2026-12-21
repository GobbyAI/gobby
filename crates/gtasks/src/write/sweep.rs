//! The stale claim sweep (src/gobby/storage/tasks/_automation.py:40-148): release each open,
//! unescalated claim whose owner session is no longer live and may not resume. The periodic
//! step that runs it stays on Python until its cut binds the native one.

use std::collections::HashSet;

use chrono::{DateTime, Duration, SecondsFormat, Timelike, Utc};
use gobby_core::postgres_pool::Pool;
use tokio_postgres::types::ToSql;
use uuid::Uuid;

use super::run_claim_release::runs_of_session;
use super::{WriteError, column, isoformat};

/// `LIVE_SESSION_STATUS_ORDER` (src/gobby/storage/sessions/_constants.py:43-52).
pub const LIVE_STATUSES: &[&str] = &[
    "active",
    "paused",
    "waiting",
    "idle",
    "interrupted",
    "awaiting_input",
    "awaiting_approval",
    "awaiting_handoff",
];

/// `CONTESTED_EXPIRY_CAUSES` (src/gobby/sessions/contested_expiry.py:39-44), sorted.
const CONTESTED_CAUSES: &[&str] = &["context_reuse", "parent_registration", "terminal_drain"];

/// `CONTESTED_EXPIRY_STAMP_PATTERN` (src/gobby/sessions/contested_expiry.py:55-58).
const STAMP_PATTERN: &str =
    r"^\d{4}-(0[1-9]|1[0-2])-(0[1-9]|[12]\d|3[01])T([01]\d|2[0-3]):[0-5]\d:[0-5]\d\.\d{6}\+00:00$";

/// `HANDOFF_COMPACT_CONTINUE_FRESH_SECONDS` (src/gobby/sessions/compact_markers.py:6).
const COMPACT_FRESH_SECONDS: i64 = 600;

/// `SESSION_REVIVAL_HORIZON_HOURS` (src/gobby/storage/sessions/_constants.py:82).
const REVIVAL_HORIZON_HOURS: i64 = 24;

/// The candidate read of `sweep_stale_claims` (_automation.py:107-125).
const CANDIDATES: &str = "SELECT tasks.id, tasks.claimed_by_session_id, owner.status
     FROM tasks
     LEFT JOIN sessions owner ON owner.id = tasks.claimed_by_session_id
     WHERE tasks.closed_at IS NULL
       AND tasks.escalated_at IS NULL
       AND COALESCE(tasks.is_escalated, FALSE) IS FALSE
       AND tasks.claimed_by_session_id IS NOT NULL
       AND NOT COALESCE((tasks.labels @> '[\"live-session\"]'::jsonb), FALSE)
       AND NOT EXISTS (SELECT 1 FROM sessions s
                       WHERE s.id = tasks.claimed_by_session_id AND s.status = ANY($1))";

/// `OWNER_MAY_RESUME_GUARD_SQL` (src/gobby/storage/tasks/_owner_shield.py:27-77) and its stamp
/// conditions (src/gobby/storage/sessions/_operator_claim_hold.py:32-44), predicates verbatim:
/// a fresh compaction handoff, the revival window of a contested end and an operator hold on
/// the session that owns `tasks`. It names the table `tasks` without an alias. The arguments are
/// the placeholders of [`ResumeBinds::params`], in order. The closed, escalated, `live-session`
/// label and live-session tests stay written out in each statement that uses it.
macro_rules! owner_may_resume {
    ($compact_from:literal, $compact_to:literal, $causes:literal, $pattern:literal,
     $earliest:literal, $latest:literal) => {
        concat!(
            "
       AND NOT EXISTS (
           SELECT 1 FROM session_variables sv
           WHERE sv.session_id = tasks.claimed_by_session_id
             AND jsonb_typeof(sv.variables -> 'handoff_compact_continue_pending') = 'object'
             AND jsonb_typeof(sv.variables -> 'handoff_compact_continue_pending' -> 'created_at') = 'string'
             AND sv.variables -> 'handoff_compact_continue_pending' ->> 'created_at' >= ",
            $compact_from,
            "
             AND sv.variables -> 'handoff_compact_continue_pending' ->> 'created_at' <= ",
            $compact_to,
            ")
       AND NOT EXISTS (
           SELECT 1 FROM sessions s JOIN session_variables sv ON sv.session_id = s.id
           WHERE s.id = tasks.claimed_by_session_id
             AND s.session_type = 'terminal' AND s.status = 'expired'
             AND jsonb_typeof(sv.variables -> 'contested_terminal_expiry') = 'object'
             AND sv.variables -> 'contested_terminal_expiry' ->> 'cause' = ANY(",
            $causes,
            ")
             AND sv.variables -> 'contested_terminal_expiry' ->> 'created_at' ~ ",
            $pattern,
            "
             AND pg_input_is_valid(sv.variables -> 'contested_terminal_expiry' ->> 'created_at', 'timestamptz')
             AND sv.variables -> 'contested_terminal_expiry' ->> 'created_at' >= ",
            $earliest,
            "
             AND sv.variables -> 'contested_terminal_expiry' ->> 'created_at' <= ",
            $latest,
            ")
       AND NOT EXISTS (
           SELECT 1 FROM session_variables sv
           WHERE sv.session_id = tasks.claimed_by_session_id
             AND jsonb_typeof(sv.variables -> 'operator_claim_hold') = 'object'
             AND jsonb_typeof(sv.variables -> 'operator_claim_hold' -> 'actor_session_id') = 'string'
             AND sv.variables -> 'operator_claim_hold' ->> 'actor_session_id' <> ''
             AND jsonb_typeof(sv.variables -> 'operator_claim_hold' -> 'reason') = 'string'
             AND sv.variables -> 'operator_claim_hold' ->> 'reason' <> ''
             AND sv.variables -> 'operator_claim_hold' ->> 'created_at' ~ ",
            $pattern,
            "
             AND pg_input_is_valid(sv.variables -> 'operator_claim_hold' ->> 'created_at', 'timestamptz')
             AND sv.variables -> 'operator_claim_hold' ->> 'created_at' >= ",
            $earliest,
            "
             AND sv.variables -> 'operator_claim_hold' ->> 'created_at' <= ",
            $latest,
            ")"
        )
    };
}
pub(super) use owner_may_resume;

/// `release_task_claim` (_automation.py:59-75) with [`owner_may_resume`]. Run recovery releases
/// a successful run's claim with this same statement.
pub(super) const RELEASE: &str = concat!(
    "UPDATE tasks SET claimed_by_session_id = NULL, updated_at = $1
     WHERE id = $2 AND claimed_by_session_id = $3
       AND closed_at IS NULL AND escalated_at IS NULL
       AND COALESCE(is_escalated, FALSE) IS FALSE
       AND NOT COALESCE((tasks.labels @> '[\"live-session\"]'::jsonb), FALSE)
       AND NOT EXISTS (SELECT 1 FROM sessions s
                       WHERE s.id = tasks.claimed_by_session_id AND s.status = ANY($4))",
    owner_may_resume!("$5", "$6", "$7", "$8", "$9", "$10")
);

/// The bind values of [`owner_may_resume`], all computed from one `now`.
pub(super) struct ResumeBinds {
    compact_from: String,
    compact_to: String,
    earliest: String,
    latest: String,
}

impl ResumeBinds {
    /// `now` at Python's microsecond precision, as [`python_now`] gives it.
    pub(super) fn new(now: DateTime<Utc>) -> Self {
        Self {
            compact_from: isoformat(now - Duration::seconds(COMPACT_FRESH_SECONDS)),
            compact_to: isoformat(now),
            earliest: stamp(now - Duration::hours(REVIVAL_HORIZON_HOURS)),
            latest: stamp(now),
        }
    }

    /// The values for [`owner_may_resume`]'s placeholders, in its argument order.
    pub(super) fn params(&self) -> [&(dyn ToSql + Sync); 6] {
        [
            &self.compact_from,
            &self.compact_to,
            &CONTESTED_CAUSES,
            &STAMP_PATTERN,
            &self.earliest,
            &self.latest,
        ]
    }
}

/// `now` at Python's microsecond precision; isoformat drops a zero fraction.
pub(super) fn python_now(now: DateTime<Utc>) -> DateTime<Utc> {
    now.with_nanosecond(now.timestamp_subsec_micros() * 1_000)
        .unwrap_or(now)
}

/// How long after its session stopped being live a claim the guard keeps is warned about.
const HELD_WARNING_HOURS: i64 = 1;

/// The filter of the held-claim read: open, unescalated claims without the `live-session` label
/// whose session is not live and was last updated before `$2`.
const HELD_WHERE: &str = "WHERE tasks.closed_at IS NULL
       AND tasks.escalated_at IS NULL
       AND COALESCE(tasks.is_escalated, FALSE) IS FALSE
       AND NOT COALESCE((tasks.labels @> '[\"live-session\"]'::jsonb), FALSE)
       AND NOT COALESCE(owner.status = ANY($1), FALSE)
       AND owner.updated_at < $2
     ORDER BY tasks.id";

/// The guarded release's first statement: wait for the task row while it still has this owner.
const LOCK_TASK: &str =
    "SELECT 1 FROM tasks WHERE id = $1 AND claimed_by_session_id = $2 FOR UPDATE";

/// The guarded release reads with a snapshot taken after its lock wait, which only READ
/// COMMITTED gives; the pool sets it only on an armed pool, so the release sets it itself.
const READ_COMMITTED: &str = "SET LOCAL transaction_isolation = 'read committed'";

/// `contested_expiry_stamp` (src/gobby/sessions/contested_expiry.py:60-66).
fn stamp(moment: DateTime<Utc>) -> String {
    moment.to_rfc3339_opts(SecondsFormat::Micros, false)
}

/// Whether the sweep leaves the claims of an agent run's sessions to run recovery, which
/// releases them only once the agent is proven gone. Off is Python's sweep.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunSessionGuard {
    Off,
    On,
}

/// A claim the guard kept although its session stopped being live more than an hour ago.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeldClaim {
    pub task_id: Uuid,
    pub session_id: Uuid,
    /// The latest run the session belongs to.
    pub run_id: Uuid,
    pub run_status: String,
}

/// What one sweep did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SweepOutcome {
    pub released: u64,
    pub held: Vec<HeldClaim>,
}

/// The claims already warned about in this daemon's lifetime.
#[derive(Debug, Default)]
pub struct HeldClaimWarnings {
    warned: HashSet<(Uuid, Uuid)>,
}

impl HeldClaimWarnings {
    /// Log one warning for each held claim not warned about before, naming its run, task and
    /// reason, and return those claims.
    pub fn warn(&mut self, held: &[HeldClaim]) -> Vec<HeldClaim> {
        let mut warned = Vec::new();
        for claim in held {
            if !self.warned.insert((claim.task_id, claim.session_id)) {
                continue;
            }
            tracing::warn!(
                target: "gobby.tasks",
                "Task claim held until its agent is proven gone task_id={} session_id={} \
                 run_id={} run_status={} reason=owner session belongs to an agent run; \
                 release it by hand if the agent is gone",
                claim.task_id,
                claim.session_id,
                claim.run_id,
                claim.run_status
            );
            warned.push(claim.clone());
        }
        warned
    }
}

/// Release every stale claim as of `now` and report how many were released. Each release is
/// its own guarded transaction that clears only the task's claim: no session projection,
/// session link or lifecycle event changes, as in Python.
pub async fn sweep_stale_claims(
    pool: &Pool,
    now: DateTime<Utc>,
    guard: RunSessionGuard,
) -> Result<SweepOutcome, WriteError> {
    let now = python_now(now);
    let guarded = guard == RunSessionGuard::On;
    let (candidates_sql, release_sql) = if guarded {
        let clause = format!(
            "\n       AND NOT EXISTS ({})",
            runs_of_session("tasks.claimed_by_session_id")
        );
        (
            format!("{CANDIDATES}{clause}"),
            format!("{RELEASE}{clause}"),
        )
    } else {
        (CANDIDATES.to_owned(), RELEASE.to_owned())
    };
    // Each held claim names the latest run of its session.
    let held_sql = format!(
        "SELECT tasks.id, owner.id, run.id, run.status
     FROM tasks
     JOIN sessions owner ON owner.id = tasks.claimed_by_session_id
     CROSS JOIN LATERAL ({} ORDER BY r.created_at DESC, r.id DESC LIMIT 1) run
     {HELD_WHERE}",
        runs_of_session("owner.id")
    );
    let held_before = now - Duration::hours(HELD_WARNING_HOURS);
    let (candidates, held) = pool
        .transaction(None, async |tx| {
            let candidates = tx
                .query(&candidates_sql, &[&LIVE_STATUSES])
                .await?
                .iter()
                .map(|row| {
                    Ok((
                        column::<Uuid>(row, 0)?,
                        column::<Uuid>(row, 1)?,
                        column::<Option<String>>(row, 2)?,
                    ))
                })
                .collect::<Result<Vec<_>, WriteError>>()?;
            if !guarded {
                return Ok((candidates, Vec::new()));
            }
            let held = tx
                .query(&held_sql, &[&LIVE_STATUSES, &held_before])
                .await?
                .iter()
                .map(|row| {
                    Ok(HeldClaim {
                        task_id: column(row, 0)?,
                        session_id: column(row, 1)?,
                        run_id: column(row, 2)?,
                        run_status: column(row, 3)?,
                    })
                })
                .collect::<Result<Vec<_>, WriteError>>()?;
            Ok::<_, WriteError>((candidates, held))
        })
        .await?;
    let binds = ResumeBinds::new(now);
    let local = guarded.then_some(READ_COMMITTED);
    let mut released = 0;
    for (task_id, owner, status) in candidates {
        let updated = pool
            .transaction_with_local(local, None, async |tx| {
                // Under the guard, wait for the task row first: the release then reads with a
                // snapshot taken after the wait, so a run binding or an operator hold committed
                // meanwhile is seen. One statement would keep the snapshot from before it.
                if guarded && tx.query(LOCK_TASK, &[&task_id, &owner]).await?.is_empty() {
                    return Ok(0);
                }
                let mut params: Vec<&(dyn ToSql + Sync)> =
                    vec![&now, &task_id, &owner, &LIVE_STATUSES];
                params.extend(binds.params());
                Ok::<_, WriteError>(tx.execute(&release_sql, &params).await?)
            })
            .await?;
        if updated != 1 {
            continue;
        }
        released += 1;
        let reason = match status {
            None => "owner session is missing".to_owned(),
            Some(status) => format!("owner session status is {status}"),
        };
        tracing::info!(
            target: "gobby.tasks",
            "Released task claim task_id={task_id} owner_session_id={owner} \
             actor=sweep_stale_claims reason={reason}"
        );
    }
    Ok(SweepOutcome { released, held })
}

#[cfg(test)]
mod release_text {
    /// The sweep's release statement as it stood before its exceptions were shared with run
    /// recovery (#27014). Sharing them must leave the statement byte for byte as it was.
    const BEFORE_SHARING: &str = "UPDATE tasks SET claimed_by_session_id = NULL, updated_at = $1
     WHERE id = $2 AND claimed_by_session_id = $3
       AND closed_at IS NULL AND escalated_at IS NULL
       AND COALESCE(is_escalated, FALSE) IS FALSE
       AND NOT COALESCE((tasks.labels @> '[\"live-session\"]'::jsonb), FALSE)
       AND NOT EXISTS (SELECT 1 FROM sessions s
                       WHERE s.id = tasks.claimed_by_session_id AND s.status = ANY($4))
       AND NOT EXISTS (
           SELECT 1 FROM session_variables sv
           WHERE sv.session_id = tasks.claimed_by_session_id
             AND jsonb_typeof(sv.variables -> 'handoff_compact_continue_pending') = 'object'
             AND jsonb_typeof(sv.variables -> 'handoff_compact_continue_pending' -> 'created_at') = 'string'
             AND sv.variables -> 'handoff_compact_continue_pending' ->> 'created_at' >= $5
             AND sv.variables -> 'handoff_compact_continue_pending' ->> 'created_at' <= $6)
       AND NOT EXISTS (
           SELECT 1 FROM sessions s JOIN session_variables sv ON sv.session_id = s.id
           WHERE s.id = tasks.claimed_by_session_id
             AND s.session_type = 'terminal' AND s.status = 'expired'
             AND jsonb_typeof(sv.variables -> 'contested_terminal_expiry') = 'object'
             AND sv.variables -> 'contested_terminal_expiry' ->> 'cause' = ANY($7)
             AND sv.variables -> 'contested_terminal_expiry' ->> 'created_at' ~ $8
             AND pg_input_is_valid(sv.variables -> 'contested_terminal_expiry' ->> 'created_at', 'timestamptz')
             AND sv.variables -> 'contested_terminal_expiry' ->> 'created_at' >= $9
             AND sv.variables -> 'contested_terminal_expiry' ->> 'created_at' <= $10)
       AND NOT EXISTS (
           SELECT 1 FROM session_variables sv
           WHERE sv.session_id = tasks.claimed_by_session_id
             AND jsonb_typeof(sv.variables -> 'operator_claim_hold') = 'object'
             AND jsonb_typeof(sv.variables -> 'operator_claim_hold' -> 'actor_session_id') = 'string'
             AND sv.variables -> 'operator_claim_hold' ->> 'actor_session_id' <> ''
             AND jsonb_typeof(sv.variables -> 'operator_claim_hold' -> 'reason') = 'string'
             AND sv.variables -> 'operator_claim_hold' ->> 'reason' <> ''
             AND sv.variables -> 'operator_claim_hold' ->> 'created_at' ~ $8
             AND pg_input_is_valid(sv.variables -> 'operator_claim_hold' ->> 'created_at', 'timestamptz')
             AND sv.variables -> 'operator_claim_hold' ->> 'created_at' >= $9
             AND sv.variables -> 'operator_claim_hold' ->> 'created_at' <= $10)";

    #[test]
    fn r53_the_release_statement_is_byte_identical_after_sharing_its_exceptions() {
        assert_eq!(super::RELEASE, BEFORE_SHARING);
    }
}
