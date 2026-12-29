use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::SystemTime;

use anyhow::Result;
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};
use uuid::Uuid;

use super::repository;
use super::snapshot::{ReportData, Section, utc_iso};

const OPEN_TASKS: &str = "
    SELECT t.seq_num::bigint, t.title, t.labels, {state},
           t.claimed_by_session_id IS NOT NULL, claim.claimed_at,
           evidence.body, evidence.created_at
    FROM tasks t
    LEFT JOIN LATERAL (
        SELECT min(ci.claimed_at) AS claimed_at FROM task_claim_intervals ci
        WHERE ci.task_id = t.id AND ci.released_at IS NULL
    ) claim ON true
    LEFT JOIN LATERAL (
        SELECT c.body::jsonb AS body, c.created_at FROM task_comments c
        WHERE c.task_id = t.id AND c.author_type = 'task_attestation'
        AND NOT EXISTS (
            SELECT 1 FROM task_comments correction
            WHERE correction.task_id = c.task_id AND correction.author_type = 'task_attestation'
            AND correction.body::jsonb ->> 'supersedes_id' = c.body::jsonb ->> 'id'
        )
        ORDER BY (c.body::jsonb ->> 'sequence')::bigint DESC NULLS LAST LIMIT 1
    ) evidence ON true
    WHERE t.project_id = $1 AND t.closed_at IS NULL ORDER BY t.seq_num";

const CLAIM_HOLDERS: &str = "
    SELECT t.seq_num::bigint, t.title, holder.session_id::text,
           s.status, s.last_activity, ar.agent_name
    FROM tasks t
    JOIN LATERAL (
        SELECT ci.session_id FROM task_claim_intervals ci
        WHERE ci.task_id = t.id AND ci.released_at IS NULL
        ORDER BY ci.claimed_at DESC, ci.session_id LIMIT 1
    ) holder ON true
    LEFT JOIN sessions s ON s.id = holder.session_id
    LEFT JOIN LATERAL (
        SELECT r.agent_name FROM agent_runs r
        WHERE r.id = s.agent_run_id OR r.child_session_id = s.id OR r.claimed_session_id = s.id
        ORDER BY (r.id = s.agent_run_id) DESC NULLS LAST, r.created_at DESC, r.id LIMIT 1
    ) ar ON true
    WHERE t.project_id = $1 AND t.closed_at IS NULL ORDER BY t.seq_num";

const WORKTREES: &str = "
    WITH report_tasks AS NOT MATERIALIZED (
        SELECT t.*, {state} AS state FROM tasks t WHERE t.project_id = $1
    )
    SELECT w.id, COALESCE(NULLIF(w.branch_name, ''), '(detached)'),
           COALESCE(NULLIF(w.base_branch, ''), $3),
           w.worktree_path, t.seq_num::bigint, t.title, t.state, t.task_type,
           holder.session_id::text, s.status, ar.agent_name, holder.claimed_at,
           note.owner, note.next_action, note.blocker, note.eta, note.updated_at,
           evidence.body, repair.variables, fix.seq_num::bigint, fix.state,
           CASE WHEN t.task_type = 'epic' THEN leaves.count END
    FROM worktrees w
    LEFT JOIN report_tasks t ON t.id = w.task_id
    LEFT JOIN LATERAL (
        SELECT ci.session_id, ci.claimed_at FROM task_claim_intervals ci
        WHERE ci.task_id = t.id AND ci.released_at IS NULL AND t.closed_at IS NULL
        ORDER BY ci.claimed_at DESC, ci.session_id LIMIT 1
    ) holder ON true
    LEFT JOIN sessions s ON s.id = holder.session_id
    LEFT JOIN LATERAL (
        SELECT r.agent_name FROM agent_runs r
        WHERE r.id = s.agent_run_id OR r.child_session_id = s.id OR r.claimed_session_id = s.id
        ORDER BY (r.id = s.agent_run_id) DESC NULLS LAST, r.created_at DESC, r.id LIMIT 1
    ) ar ON true
    LEFT JOIN worktree_notes note ON note.worktree_id = w.id
    LEFT JOIN LATERAL (
        SELECT c.body::jsonb AS body FROM task_comments c
        WHERE c.task_id = t.id AND c.author_type = 'task_attestation'
        AND NOT EXISTS (
            SELECT 1 FROM task_comments correction
            WHERE correction.task_id = c.task_id AND correction.author_type = 'task_attestation'
            AND correction.body::jsonb ->> 'supersedes_id' = c.body::jsonb ->> 'id'
        )
        ORDER BY (c.body::jsonb ->> 'sequence')::bigint DESC NULLS LAST LIMIT 1
    ) evidence ON true
    LEFT JOIN LATERAL (
        SELECT variables FROM agent_step_instances WHERE session_id = w.agent_session_id
        ORDER BY updated_at DESC LIMIT 1
    ) repair ON t.task_type = 'epic'
    LEFT JOIN LATERAL (
        SELECT seq_num, state FROM report_tasks fix
        WHERE fix.project_id = w.project_id AND fix.parent_task_id = t.id
        AND (fix.id::text = repair.variables ->> 'integration_leaf_id'
             OR '#' || fix.seq_num::text = repair.variables ->> 'integration_leaf_id') LIMIT 1
    ) fix ON t.task_type = 'epic'
    LEFT JOIN LATERAL (
        WITH RECURSIVE descendants(id, closed_at) AS (
            SELECT child.id, child.closed_at FROM tasks child
            WHERE child.parent_task_id = t.id AND child.project_id = w.project_id AND child.id <> t.id
            UNION
            SELECT child.id, child.closed_at FROM tasks child JOIN descendants d ON d.id = child.parent_task_id
            WHERE child.project_id = w.project_id AND child.id <> t.id
        )
        SELECT count(*) FROM descendants d WHERE d.closed_at IS NULL
        AND NOT EXISTS (SELECT 1 FROM tasks child WHERE child.parent_task_id = d.id AND child.project_id = w.project_id)
    ) leaves ON t.task_type = 'epic'
    WHERE w.project_id = $1 AND w.machine_id = $2 AND w.status = 'active' AND w.task_id IS NOT NULL
      AND NOT (w.workspace_role = ANY($4))
    ORDER BY (t.task_type IS NOT DISTINCT FROM 'epic'), t.seq_num NULLS LAST, w.branch_name";

pub(super) async fn collect_tasks(
    pool: &Pool,
    project: Uuid,
    now: SystemTime,
    since: SystemTime,
    idle_age: f64,
    data: &mut ReportData,
) -> Result<()> {
    let db = pool.get().await?;
    let sql = OPEN_TASKS.replace("{state}", &gobby_tasks::query::projected_state());
    for row in db.query(sql.as_str(), &[&project]).await? {
        let seq: Option<i64> = row.try_get(0)?;
        let title: String = row.try_get(1)?;
        let labels: Option<Value> = row.try_get(2)?;
        let state: String = row.try_get(3)?;
        let claimed: bool = row.try_get(4)?;
        let claimed_at: Option<SystemTime> = row.try_get(5)?;
        let attestation: Option<Value> = row.try_get(6)?;
        let evidence_at: Option<SystemTime> = row.try_get(7)?;
        if claimed || claimed_at.is_some() || attestation.is_some() {
            let stage = attestation.map(attestation_stage);
            data.push(
                Section::InFlight,
                json!({
                    "seq": seq, "title": title, "stage": stage,
                    "evidence_at": evidence_at.map(utc_iso), "claimed_at": claimed_at.map(utc_iso),
                }),
            );
        }
        if matches!(
            state.as_str(),
            "blocked" | "escalated" | "needs_human" | "deferred"
        ) {
            data.push(
                Section::Attention,
                json!({"seq": seq, "title": title, "state": state}),
            );
        }
        if labels
            .as_ref()
            .and_then(Value::as_array)
            .is_some_and(|labels| labels.iter().any(|label| label == "needs-decision"))
        {
            data.push(
                Section::Decisions,
                json!({"seq": seq, "title": title, "state": "needs_decision"}),
            );
        }
    }
    for row in db
        .query(
            "SELECT t.seq_num::bigint, t.title, t.closed_at, min(ci.claimed_at)
         FROM tasks t LEFT JOIN task_claim_intervals ci ON ci.task_id = t.id
         WHERE t.project_id = $1 AND t.closed_at >= $2 GROUP BY t.id ORDER BY t.closed_at",
            &[&project, &since],
        )
        .await?
    {
        let closed: SystemTime = row.try_get(2)?;
        let claimed: Option<SystemTime> = row.try_get(3)?;
        data.push(Section::Closed, json!({
            "seq": row.try_get::<_, Option<i64>>(0)?, "title": row.try_get::<_, String>(1)?,
            "closed_at": utc_iso(closed), "claim_to_close": claimed.map(|claim| elapsed(closed, claim)),
        }));
    }
    for row in db
        .query(
            "SELECT seq_num::bigint, title, escalated_at, escalation_reason FROM tasks
         WHERE project_id = $1 AND escalated_at >= $2 ORDER BY escalated_at",
            &[&project, &since],
        )
        .await?
    {
        data.push(Section::Escalated, json!({
            "seq": row.try_get::<_, Option<i64>>(0)?, "title": row.try_get::<_, String>(1)?,
            "escalated_at": utc_iso(row.try_get(2)?), "reason": row.try_get::<_, Option<String>>(3)?,
        }));
    }
    for row in db.query(CLAIM_HOLDERS, &[&project]).await? {
        let status: Option<String> = row.try_get(3)?;
        let last_activity: Option<SystemTime> = row.try_get(4)?;
        let age = last_activity.map(|activity| elapsed(now, activity).max(0.0));
        if status.as_deref() != Some("active") || age.is_none_or(|age| age >= idle_age) {
            data.push(Section::IdleHolders, json!({
                "task_seq": row.try_get::<_, Option<i64>>(0)?, "task_title": row.try_get::<_, String>(1)?,
                "session_id": row.try_get::<_, String>(2)?, "agent": row.try_get::<_, Option<String>>(5)?,
                "status": status, "idle_seconds": age,
            }));
        }
    }
    Ok(())
}

pub(super) async fn collect_landings(
    pool: &Pool,
    project: Uuid,
    checkout: &Path,
    branch: &str,
    since: SystemTime,
    data: &mut ReportData,
) -> Result<()> {
    let rows = pool.get().await?.query(
        "SELECT t.seq_num::bigint, t.title, c.body, c.created_at FROM task_comments c
         JOIN tasks t ON t.id = c.task_id WHERE t.project_id = $1 AND c.author_type = 'close_receipt'
           AND c.created_at >= $2 ORDER BY c.created_at",
        &[&project, &since],
    ).await?;
    for row in rows {
        let seq: Option<i64> = row.try_get(0)?;
        let body: String = row.try_get(2)?;
        let Ok(receipt @ Value::Object(_)) = serde_json::from_str::<Value>(&body) else {
            data.gaps.push(format!(
                "receipt for #{} - malformed receipt; skipped",
                seq.map_or_else(|| "None".to_owned(), |seq| seq.to_string())
            ));
            continue;
        };
        let Some(sha) = receipt["commit_sha"]
            .as_str()
            .filter(|_| receipt["kind"] == "landing")
        else {
            continue;
        };
        if !repository::is_object_name(sha) {
            data.gaps.push(format!(
                "receipt for #{} - commit_sha is not a hex object name; skipped",
                seq.map_or_else(|| "None".to_owned(), |seq| seq.to_string())
            ));
            continue;
        }
        let input = (checkout.to_owned(), sha.to_owned(), branch.to_owned());
        let verified = tokio::task::spawn_blocking(move || {
            repository::on_branch(&input.0, &input.1, &input.2)
        })
        .await?
        .ok();
        if verified.is_none() {
            data.gaps.push(format!(
                "landing {} - integration check unavailable",
                sha.get(..7).unwrap_or(sha)
            ));
        }
        data.push(
            Section::Landings,
            json!({"seq": seq, "title": row.try_get::<_, String>(1)?,
            "commit_sha": sha, "recorded_at": utc_iso(row.try_get(3)?), "verified": verified}),
        );
    }
    Ok(())
}

pub(super) async fn collect_seats_and_worktrees(
    pool: &Pool,
    project: Uuid,
    machine: Uuid,
    branch: &str,
    excluded_roles: &[String],
    now: SystemTime,
    data: &mut ReportData,
) -> Result<()> {
    const RUN_LIMIT: i64 = 500;
    let runs = gobby_agents::running_route::report_runs(pool, now.into(), RUN_LIMIT).await?;
    if runs.len() == RUN_LIMIT as usize {
        data.gaps.push(format!("live runs - listing reached the {RUN_LIMIT}-run cap; runs beyond it are not checked for stalled seats"));
    }
    let project_stalls = || {
        runs.iter()
            .filter(|run| run.stalled && run.project_id == Some(project))
    };
    let stalled_tasks: Vec<_> = project_stalls().filter_map(|run| run.task_id).collect();
    let db = pool.get().await?;
    let refs = db
        .query(
            "SELECT id, seq_num::bigint, title FROM tasks WHERE project_id = $1 AND id = ANY($2)",
            &[&project, &stalled_tasks],
        )
        .await?
        .iter()
        .map(|row| {
            Ok((
                row.try_get::<_, Uuid>(0)?,
                (
                    row.try_get::<_, Option<i64>>(1)?,
                    row.try_get::<_, String>(2)?,
                ),
            ))
        })
        .collect::<Result<HashMap<_, _>>>()?;
    let live_worktrees = runs
        .iter()
        .filter_map(|run| run.worktree_id)
        .collect::<HashSet<_>>();
    for run in project_stalls() {
        let task = run.task_id.and_then(|id| refs.get(&id));
        let id = run.child_session_id.unwrap_or(run.id).simple().to_string();
        data.push(
            Section::Stalled,
            json!({"session_ref": &id[..8],
            "task_seq": task.and_then(|task| task.0), "task_title": task.map(|task| &task.1)}),
        );
    }
    let sql = WORKTREES.replace("{state}", &gobby_tasks::query::projected_state());
    let rows = db
        .query(
            sql.as_str(),
            &[&project, &machine, &branch, &excluded_roles],
        )
        .await?;
    drop(db);
    for row in rows {
        let id: Uuid = row.try_get(0)?;
        let worktree_branch: String = row.try_get(1)?;
        let base: String = row.try_get(2)?;
        let path: String = row.try_get(3)?;
        let metrics =
            tokio::task::spawn_blocking(move || repository::metrics(Path::new(&path), &base))
                .await?
                .ok();
        let git_error = metrics.is_none().then_some("Git status read failed");
        if git_error.is_some() {
            data.gaps
                .push(format!("worktrees {worktree_branch} - git unavailable"));
        }
        let note_at: Option<SystemTime> = row.try_get(16)?;
        let note_current = metrics
            .as_ref()
            .zip(note_at)
            .is_some_and(|(metrics, note_at)| note_at >= metrics.changed_at);
        let note = if note_current {
            json!({
                "owner": row.try_get::<_, Option<String>>(12)?, "next_action": row.try_get::<_, Option<String>>(13)?,
                "blocker": row.try_get::<_, Option<String>>(14)?, "eta": row.try_get::<_, Option<String>>(15)?,
            })
        } else {
            Value::Null
        };
        let kind: Option<String> = row.try_get(7)?;
        let repair = if kind.as_deref() == Some("epic") {
            let vars: Option<Value> = row.try_get(18)?;
            let seq: Option<i64> = row.try_get(19)?;
            let state: Option<String> = row.try_get(20)?;
            Some(match (vars, seq.zip(state)) {
                (_, Some((seq, state))) => format!("#{seq} {state}"),
                (Some(vars), None) if vars["integration_leaf_id"].is_null() => {
                    "none recorded".into()
                }
                _ => "unknown".into(),
            })
        } else {
            None
        };
        data.push(Section::Worktrees, json!({
            "branch": worktree_branch, "task_seq": row.try_get::<_, Option<i64>>(4)?,
            "task_title": row.try_get::<_, Option<String>>(5)?, "task_state": row.try_get::<_, Option<String>>(6)?,
            "task_type": kind, "holder_session_id": row.try_get::<_, Option<String>>(8)?,
            "holder_status": row.try_get::<_, Option<String>>(9)?, "holder_agent": row.try_get::<_, Option<String>>(10)?,
            "claimed_at": row.try_get::<_, Option<SystemTime>>(11)?.map(utc_iso),
            "stage": row.try_get::<_, Option<Value>>(17)?.map(attestation_stage),
            "behind": metrics.as_ref().map(|m| m.behind), "ahead": metrics.as_ref().map(|m| m.ahead),
            "dirty": metrics.as_ref().map(|m| m.dirty), "last_commit_at": metrics.as_ref().map(|m| utc_iso(m.last_commit)),
            "change_at": metrics.as_ref().map(|m| utc_iso(m.changed_at)), "git_error": git_error,
            "live_seat": live_worktrees.contains(&id), "note": note, "landing_target": branch,
            "open_leaf_count": row.try_get::<_, Option<i64>>(21)?, "integration_leaf": repair,
        }));
    }
    Ok(())
}

fn attestation_stage(evidence: Value) -> String {
    format!(
        "{}/{}",
        python_text(&evidence["kind"]),
        python_text(&evidence["result"])
    )
}

fn elapsed(later: SystemTime, earlier: SystemTime) -> f64 {
    match later.duration_since(earlier) {
        Ok(duration) => duration.as_secs_f64(),
        Err(error) => -error.duration().as_secs_f64(),
    }
}

fn python_text(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

#[cfg(unix)]
pub(super) fn load_average() -> Option<f64> {
    let mut loads = [0.0_f64; 3];
    // SAFETY: the pointer addresses space for all three requested doubles.
    let count = unsafe { libc::getloadavg(loads.as_mut_ptr(), 3) };
    (count >= 2 && loads[1].is_finite()).then_some(loads[1])
}

#[cfg(not(unix))]
pub(super) fn load_average() -> Option<f64> {
    None
}
