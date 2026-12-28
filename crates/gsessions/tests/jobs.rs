//! The owned expiry steps against the recorded Python cases.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow, ensure};
use chrono::{DateTime, Duration, Utc};
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::process_identity::process_birth_identity;
use gobby_core::route_family::BoxFut;
use gobby_sessions::events::StatusEffects;
use gobby_sessions::expiry::{HandoffCandidate, ReleasedTerminals};
use gobby_sessions::jobs::{ExpirySettings, ExpiryStep, run_expiry_step};
use gobby_sessions::mutate::StatusSink;
use serde_json::{Value, json};
use uuid::Uuid;

mod support;

use support::{MACHINE, MARKER, PROJECT, USER, with_session};

const CASES: &str = include_str!("../../../tests/contracts/sessions_3b/cases/jobs.json");
const REMOTE: Uuid = Uuid::from_u128(0x3200_0000_0000_4000_8000_0000_0000_0005);

type Names = BTreeMap<String, Uuid>;

/// The terminal family's answer, and every question it was asked.
#[derive(Default)]
struct Owner {
    released: Vec<Uuid>,
    /// A session that turns 45 minutes old while the owner answers.
    ages: Option<Uuid>,
    asked: Mutex<Vec<Vec<HandoffCandidate>>>,
}

impl ReleasedTerminals for Owner {
    fn released_handoff_sessions<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        candidates: &'a [HandoffCandidate],
    ) -> BoxFut<'a, Result<Vec<Uuid>, TransactionError>> {
        Box::pin(async move {
            self.asked.lock().unwrap().push(candidates.to_vec());
            if let Some(session) = self.ages {
                tx.execute(
                    "UPDATE sessions SET updated_at = NOW() - INTERVAL '45 minutes' WHERE id = $1",
                    &[&session],
                )
                .await?;
            }
            Ok(self.released.clone())
        })
    }
}

/// The effects a step sent after its commit.
#[derive(Clone, Default)]
struct Sent(Arc<Mutex<Vec<StatusEffects>>>);

impl Sent {
    fn sink(&self) -> StatusSink {
        let sent = Arc::clone(&self.0);
        Arc::new(move |effects| sent.lock().unwrap().push(effects))
    }

    fn take(&self) -> Vec<StatusEffects> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }

    /// Each transition as the recording lists them: name and status, sorted.
    fn transitions(&self, names: &Names) -> Vec<(String, String)> {
        let mut transitions: Vec<_> = self
            .take()
            .into_iter()
            .filter_map(|effects| effects.transition)
            .map(|transition| {
                let name = names
                    .iter()
                    .find(|(_, id)| **id == transition.session_id)
                    .map_or("unknown", |(name, _)| name);
                (name.to_owned(), transition.status)
            })
            .collect();
        transitions.sort();
        transitions
    }
}

fn cases() -> Result<Value> {
    Ok(serde_json::from_str(CASES)?)
}

fn settings(machine_id: Option<Uuid>) -> ExpirySettings {
    ExpirySettings {
        idle_minutes: 30.0,
        stale_hours: 24.0,
        machine_id,
    }
}

fn rows<'a>(request: &'a Value, key: &str) -> &'a [Value] {
    request[key].as_array().map_or(&[], Vec::as_slice)
}

/// Removes the previous case and adds the second machine. The pool's role may not truncate,
/// so that one statement runs as the login role.
async fn reset(pool: &Pool) -> Result<()> {
    pool.get()
        .await?
        .batch_execute(&format!(
            "RESET ROLE;
             TRUNCATE sessions, terminals, tasks, memories, agent_runs, workflow_audit_log CASCADE;
             SET ROLE gobby_daemon_runtime;
             INSERT INTO machines (id, hostname, owner_user_id)
             VALUES ('{REMOTE}', 'sessions-remote', '{USER}') ON CONFLICT DO NOTHING;"
        ))
        .await?;
    Ok(())
}

/// Seeds a recorded request. Every age counts back from the transaction's own `now()`.
async fn seed(tx: &Transaction<'_>, request: &Value) -> Result<Names> {
    let mut names = Names::new();
    for row in rows(request, "sessions") {
        let name = row["name"].as_str().context("a session name")?;
        let id = Uuid::new_v4();
        let machine = if row["machine"] == "remote" {
            REMOTE
        } else {
            MACHINE
        };
        let number = |key: &str| {
            row[key]
                .as_i64()
                .and_then(|number| i32::try_from(number).ok())
        };
        let age = |key: &str| row[key].as_f64().unwrap_or(0.0);
        tx.execute(
            "INSERT INTO sessions (id, external_id, machine_id, project_id, status, source,
                 session_type, message_count, seq_num, transcript_path, terminal_context,
                 updated_at, last_activity)
             VALUES ($1, $2, $3, $4, $5, $6, $7, COALESCE($8::int, 0), $9::int, $10, $11::jsonb,
                 now() - $12::float8 * interval '1 minute',
                 now() - $13::float8 * interval '1 minute')",
            &[
                &id,
                &name,
                &machine,
                &PROJECT,
                &row["status"].as_str(),
                &row["source"].as_str().unwrap_or("claude"),
                &row["session_type"].as_str().unwrap_or("terminal"),
                &number("message_count"),
                &number("seq_num"),
                &row["transcript_path"].as_str(),
                &row.get("terminal_context"),
                &age("updated_minutes_ago"),
                &age("last_activity_minutes_ago"),
            ],
        )
        .await?;
        names.insert(name.to_owned(), id);
    }
    for row in rows(request, "sessions") {
        if let Some(parent) = row["parent"].as_str() {
            tx.execute(
                "UPDATE sessions SET parent_session_id = $1 WHERE external_id = $2",
                &[&names[parent], &row["name"].as_str()],
            )
            .await?;
        }
    }
    for row in rows(request, "session_variables") {
        let mut variables = row
            .get("variables")
            .cloned()
            .unwrap_or_else(|| json!({"synthetic_flag": true}));
        if let Some(hold) = row.get("operator_hold") {
            let placed = hold["placed_minutes_before_clock"]
                .as_i64()
                .context("a hold's age")?;
            let placed = Utc::now() - Duration::minutes(placed);
            variables["operator_claim_hold"] = json!({
                "actor_session_id": names[hold["actor"].as_str().context("an actor")?],
                "reason": hold["reason"],
                "created_at": placed.format("%Y-%m-%dT%H:%M:%S%.6f+00:00").to_string(),
            });
        }
        let session = row["session"].as_str().context("a variables owner")?;
        tx.execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
            &[&names[session], &variables],
        )
        .await?;
    }
    Ok(names)
}

async fn commit_seed(pool: &Pool, request: &Value) -> Result<Names> {
    reset(pool).await?;
    pool.transaction(None, async |tx| seed(tx, request).await)
        .await
}

async fn run(
    pool: &Pool,
    step: ExpiryStep,
    settings: &ExpirySettings,
    owner: &dyn ReleasedTerminals,
    sent: &Sent,
) -> Result<u64> {
    Ok(pool
        .transaction(None, async |tx| -> Result<u64, TransactionError> {
            run_expiry_step(tx, step, None, settings, owner, &sent.sink()).await
        })
        .await?)
}

/// Each seeded session's status, or `absent`.
async fn statuses(pool: &Pool, names: &Names) -> Result<BTreeMap<String, String>> {
    let client = pool.get().await?;
    let mut statuses = BTreeMap::new();
    for (name, id) in names {
        let row = client
            .query_opt("SELECT status FROM sessions WHERE id = $1", &[id])
            .await?;
        let status = row.map_or_else(|| "absent".to_owned(), |row| row.get(0));
        statuses.insert(name.clone(), status);
    }
    Ok(statuses)
}

fn expected(statuses: &[(&str, &str)]) -> BTreeMap<String, String> {
    statuses
        .iter()
        .map(|(name, status)| ((*name).to_owned(), (*status).to_owned()))
        .collect()
}

fn step_of(operation: &Value) -> Result<ExpiryStep> {
    Ok(match operation.as_str() {
        Some("idle") => ExpiryStep::IdleInactive,
        Some("orphaned_handoff") => ExpiryStep::OrphanedHandoffs,
        Some("stale") => ExpiryStep::StaleSessions,
        Some("empty_expire") => ExpiryStep::EmptySessions,
        Some("empty_prune") => ExpiryStep::PruneEmpty,
        other => return Err(anyhow!("unexpected operation {other:?}")),
    })
}

#[test]
fn expiry_cycle_matches_python() -> Result<()> {
    let cases = cases()?;
    let recorded: Vec<&str> = rows(&cases["expiry.owned_step_order"], "effects")
        .iter()
        .filter_map(|effect| effect["step"].as_str())
        .map(|step| match step {
            "expired-session-state" => "expired-session-variables",
            step => step,
        })
        .filter(|step| ExpiryStep::ALL.iter().any(|owned| owned.name() == *step))
        .collect();
    assert_eq!(recorded, ExpiryStep::ALL.map(ExpiryStep::name));

    with_session("active", async |pool| {
        for name in [
            "expiry.idle_threshold_equality",
            "expiry.orphan_handoff_threshold_equality",
            "expiry.stale_threshold_equality",
            "expiry.empty_expiry_threshold_equality",
            "expiry.empty_prune_threshold_equality",
            "expiry.prune_unreferenced_control",
        ] {
            reset(&pool).await?;
            let case = &cases[name];
            let step = step_of(&case["request"]["operation"])?;
            let sent = Sent::default();
            // One transaction, so a row aged to exactly the threshold meets the same clock.
            let (names, returned) = pool
                .transaction(None, async |tx| -> Result<_> {
                    let names = seed(tx, &case["request"]).await?;
                    let returned = run_expiry_step(
                        tx,
                        step,
                        None,
                        &settings(Some(MACHINE)),
                        &Owner::default(),
                        &sent.sink(),
                    )
                    .await?;
                    ensure!(sent.take().is_empty(), "{name} sent effects before commit");
                    Ok((names, returned))
                })
                .await?;

            let body = &case["response"]["body"];
            let transitions = match body.get("transitions") {
                Some(transitions) => transitions,
                None => &case["effects"][0]["transitions"],
            };
            assert_eq!(json!(returned), body["returned"], "{name}");
            assert_eq!(
                json!(statuses(&pool, &names).await?),
                body["state"]["sessions"],
                "{name}"
            );
            assert_eq!(json!(sent.transitions(&names)), *transitions, "{name}");
        }

        // Idling keeps the row's clock and its expiry marker, and a rolled back step is silent.
        let request = json!({
            "sessions": [
                {"name": "quiet", "status": "active", "seq_num": 9, "message_count": 1,
                 "updated_minutes_ago": 5, "last_activity_minutes_ago": 31},
                {"name": "system", "status": "active", "source": "system",
                 "last_activity_minutes_ago": 31},
            ],
            "session_variables": [{"session": "quiet", "variables": {MARKER: {"cause": "drain"}}}],
        });
        let names = commit_seed(&pool, &request).await?;
        let quiet = names["quiet"];
        let updated_at = async || -> Result<DateTime<Utc>> {
            let client = pool.get().await?;
            let row = client
                .query_one("SELECT updated_at FROM sessions WHERE id = $1", &[&quiet])
                .await?;
            Ok(row.get(0))
        };
        let before = updated_at().await?;
        let sent = Sent::default();
        let idle = ExpiryStep::IdleInactive;
        let undone = pool
            .transaction(None, async |tx| -> Result<()> {
                run_expiry_step(
                    tx,
                    idle,
                    None,
                    &settings(None),
                    &Owner::default(),
                    &sent.sink(),
                )
                .await?;
                Err(anyhow!("roll back"))
            })
            .await;
        assert!(undone.is_err());
        assert!(sent.take().is_empty());
        assert_eq!(statuses(&pool, &names).await?["quiet"], "active");

        let count = run(&pool, idle, &settings(None), &Owner::default(), &sent).await?;
        assert_eq!(count, 1);
        assert_eq!(
            statuses(&pool, &names).await?,
            expected(&[("quiet", "idle"), ("system", "active")])
        );
        assert_eq!(updated_at().await?, before);
        let client = pool.get().await?;
        let marked: bool = client
            .query_one(
                "SELECT variables ? $2 FROM session_variables WHERE session_id = $1",
                &[&quiet, &MARKER],
            )
            .await?
            .get(0);
        assert!(marked);
        drop(client);

        let effects = sent.take();
        let [effect] = effects.as_slice() else {
            return Err(anyhow!("expected one effect, got {effects:?}"));
        };
        assert_eq!(
            (effect.session_id, effect.project_id, effect.event),
            (quiet, PROJECT, "")
        );
        let transition = effect.transition.as_ref().context("a transition")?;
        assert_eq!(
            (transition.session_id, transition.project_id),
            (quiet, PROJECT)
        );
        assert_eq!(
            (transition.status.as_str(), transition.source.as_str()),
            ("idle", "claude")
        );
        assert_eq!(
            (transition.agent_run_id, transition.seq_num),
            (None, Some(9))
        );
        assert_eq!(transition.session_ref.as_deref(), Some("fixture-project#9"));
        assert!(transition.transitioned_at > before);
        Ok(())
    })
}

/// Points the recorded column of a new row at `target`, or of the child for a parent link.
async fn insert_reference(
    tx: &Transaction<'_>,
    table: &str,
    column: &str,
    names: &Names,
) -> Result<()> {
    let target = names["synthetic-reference-target"];
    let child = names["synthetic-child"];
    let id = Uuid::new_v4();
    let statement = match (table, column) {
        ("sessions", "parent_session_id") => {
            format!("UPDATE sessions SET {column} = '{target}' WHERE id = '{child}'")
        }
        ("tasks", _) => format!(
            "INSERT INTO tasks (id, project_id, title, {column})
             VALUES ('{id}', '{PROJECT}', 'Synthetic history', '{target}')"
        ),
        ("memories", _) => format!(
            "INSERT INTO memories (id, project_id, memory_type, content, {column})
             VALUES ('{id}', '{PROJECT}', 'context', 'Synthetic retained memory', '{target}')"
        ),
        ("agent_runs", "parent_session_id") => format!(
            "INSERT INTO agent_runs (id, machine_id, provider, prompt, status, {column})
             VALUES ('{id}', '{MACHINE}', 'claude', 'Synthetic prompt', 'success', '{target}')"
        ),
        ("agent_runs", _) => format!(
            "INSERT INTO agent_runs
                 (id, machine_id, provider, prompt, status, parent_session_id, {column})
             VALUES ('{id}', '{MACHINE}', 'claude', 'Synthetic prompt', 'success', '{child}',
                     '{target}')"
        ),
        ("workflow_audit_log", _) => format!(
            "INSERT INTO workflow_audit_log ({column}, event_type, step, result)
             VALUES ('{target}', 'synthetic-event', 'synthetic-step', 'completed')"
        ),
        other => return Err(anyhow!("unexpected reference {other:?}")),
    };
    tx.execute(&statement, &[]).await?;
    Ok(())
}

#[test]
fn expiry_prune_keeps_a_pending_end_until_its_mark_is_cleared() -> Result<()> {
    with_session("active", async |pool| {
        let old =
            |name: &str| json!({"name": name, "status": "expired", "updated_minutes_ago": 120});
        let names = commit_seed(
            &pool,
            &json!({"sessions": [
                old("pending-end"), old("keyless-end"), old("superseded"), old("empty-control")
            ]}),
        )
        .await?;
        let session = names["pending-end"];
        let mark = json!({
            "spool_key": "n-1767225600001-current-end",
            "machine_id": MACHINE,
            "project_id": null,
            "run_id": null,
            "attempt": null,
            "superseded_keys": ["n-1767225600000-earlier-end"]
        });
        let client = pool.get().await?;
        for (session, mark) in [
            (session, &mark),
            (names["keyless-end"], &json!({"run_id": null})),
            (
                names["superseded"],
                &json!({"superseded_keys": ["n-1767225600000-earlier-end"]}),
            ),
        ] {
            client
                .execute(
                    "UPDATE sessions SET pending_session_end = $2 WHERE id = $1",
                    &[&session, mark],
                )
                .await?;
        }
        drop(client);

        let sent = Sent::default();
        let step = ExpiryStep::PruneEmpty;
        let settings = settings(None);
        let owner = Owner::default();
        let count = run(&pool, step, &settings, &owner, &sent).await?;
        assert_eq!(
            statuses(&pool, &names).await?,
            expected(&[
                ("empty-control", "absent"),
                ("keyless-end", "expired"),
                ("pending-end", "expired"),
                ("superseded", "absent")
            ])
        );
        assert_eq!(count, 2);
        let client = pool.get().await?;
        let kept: Value = client
            .query_one(
                "SELECT pending_session_end FROM sessions WHERE id = $1",
                &[&session],
            )
            .await?
            .get(0);
        assert_eq!(kept, mark);
        client
            .execute(
                "UPDATE sessions SET pending_session_end = NULL WHERE id = $1",
                &[&session],
            )
            .await?;
        drop(client);

        assert_eq!(run(&pool, step, &settings, &owner, &sent).await?, 1);
        assert_eq!(
            statuses(&pool, &names).await?,
            expected(&[
                ("empty-control", "absent"),
                ("keyless-end", "expired"),
                ("pending-end", "absent"),
                ("superseded", "absent")
            ])
        );
        Ok(())
    })
}

#[test]
fn expiry_keeps_guarded_and_retained_sessions() -> Result<()> {
    let cases = cases()?;
    with_session("active", async |pool| {
        // Variables: a live operator hold, a system session, a revivable session and a live
        // session keep theirs. Pending interactions and step instances stay with Python.
        let case = &cases["expiry.guarded_variable_deletion"];
        let mut request = case["request"].clone();
        let sessions = request["sessions"].as_array_mut().context("sessions")?;
        sessions.extend([
            json!({"name": "system", "status": "expired", "source": "system",
                   "updated_minutes_ago": 1560}),
            json!({"name": "revivable", "status": "expired", "updated_minutes_ago": 1430}),
            json!({"name": "live", "status": "paused", "updated_minutes_ago": 1560}),
        ]);
        let variables = request["session_variables"]
            .as_array_mut()
            .context("variables")?;
        variables.extend(["system", "revivable", "live"].map(|name| json!({"session": name})));
        let names = commit_seed(&pool, &request).await?;
        let unheld = names["synthetic-unheld-seat"];
        pool.get()
            .await?
            .batch_execute(&format!(
                "INSERT INTO pending_interactions (id, session_id, kind, provider, payload_json)
                 VALUES (gen_random_uuid(), '{unheld}', 'synthetic', 'claude', '{{}}');
                 INSERT INTO agent_step_instances (id, session_id, agent_name, snapshot_json)
                 VALUES (gen_random_uuid(), '{unheld}', 'synthetic-agent', '{{}}');"
            ))
            .await?;
        let sent = Sent::default();
        let step = ExpiryStep::ExpiredVariables;
        let count = run(&pool, step, &settings(None), &Owner::default(), &sent).await?;
        assert_eq!(
            json!(count),
            case["response"]["body"]["returned"]["session_variables"]
        );
        let client = pool.get().await?;
        let kept: Vec<String> = client
            .query(
                "SELECT s.external_id FROM session_variables sv
                 JOIN sessions s ON s.id = sv.session_id ORDER BY 1",
                &[],
            )
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect();
        assert_eq!(kept, ["live", "revivable", "synthetic-held-seat", "system"]);
        let foreign = client
            .query_one(
                "SELECT (SELECT count(*) FROM pending_interactions WHERE status = 'pending'),
                        (SELECT count(*) FROM agent_step_instances)",
                &[],
            )
            .await?;
        assert_eq!((foreign.get::<_, i64>(0), foreign.get::<_, i64>(1)), (1, 1));
        drop(client);
        assert!(sent.take().is_empty());

        // Pruning: every reference keeps its session, and the unreferenced control goes.
        let mut references = 0;
        for (name, case) in cases.as_object().context("cases")? {
            if !name.starts_with("expiry.keep_") {
                continue;
            }
            references += 1;
            let request = &case["request"];
            let effect = &case["effects"][0];
            let (table, column) = (
                request["table"].as_str().context("a table")?,
                request["column"].as_str().context("a column")?,
            );
            let names = commit_seed(&pool, request).await?;
            if effect["column_present"] == true {
                pool.transaction(None, async |tx| {
                    insert_reference(tx, table, column, &names).await
                })
                .await?;
            }
            let step = ExpiryStep::PruneEmpty;
            let count = run(&pool, step, &settings(None), &Owner::default(), &sent).await?;
            assert_eq!(
                json!(count),
                case["response"]["body"]["deleted_count"],
                "{name}"
            );
            let statuses = statuses(&pool, &names).await?;
            let kept = |session: &str| json!(statuses[session] != "absent");
            assert_eq!(kept("synthetic-control"), effect["control_kept"], "{name}");
            assert_eq!(
                kept("synthetic-reference-target"),
                effect["target_kept"],
                "{name}"
            );
            if effect["column_present"] == true {
                let target = names["synthetic-reference-target"];
                let links: i64 = pool
                    .get()
                    .await?
                    .query_one(
                        &format!("SELECT count(*) FROM {table} WHERE {column} = $1"),
                        &[&target],
                    )
                    .await?
                    .get(0);
                assert_eq!(json!(links == 1), effect["reference_preserved"], "{name}");
            }
            let effects = sent.take();
            assert!(
                effects
                    .iter()
                    .all(|effect| effect.event == "session_deleted")
            );
            assert_eq!(json!(effects.len()), json!(count), "{name}");
        }
        assert_eq!(references, 10);

        // Stale expiry spares the one session of a CLI that still runs on this machine.
        let pid = std::process::id();
        let started = process_birth_identity(pid)
            .context("this process's birth")?
            .created_at;
        let stale = |name: &str, context: Value| {
            json!({"name": name, "status": "paused", "message_count": 1,
                   "last_activity_minutes_ago": 1500, "terminal_context": context})
        };
        let running = json!({"parent_pid": pid, "parent_create_time": started});
        let mut elsewhere = stale("elsewhere", running.clone());
        elsewhere["machine"] = json!("remote");
        let request = json!({"sessions": [
            stale("running", running.clone()),
            stale("reused-pid", json!({"parent_pid": pid, "parent_create_time": started - 5000.0})),
            stale("no-start-time", json!({"parent_pid": pid})),
            stale("no-pid", json!({"parent_create_time": started})),
            elsewhere,
        ]});
        let names = commit_seed(&pool, &request).await?;
        let step = ExpiryStep::StaleSessions;
        let count = run(
            &pool,
            step,
            &settings(Some(MACHINE)),
            &Owner::default(),
            &sent,
        )
        .await?;
        assert_eq!(count, 4);
        assert_eq!(
            statuses(&pool, &names).await?,
            expected(&[
                ("elsewhere", "expired"),
                ("no-pid", "expired"),
                ("no-start-time", "expired"),
                ("reused-pid", "expired"),
                ("running", "paused"),
            ])
        );

        // Without a machine identity nothing vouches for the process.
        let count = run(&pool, step, &settings(None), &Owner::default(), &sent).await?;
        assert_eq!(count, 1);
        assert_eq!(statuses(&pool, &names).await?["running"], "expired");

        // Two live sessions that name one process: the stale one is not spared, although the
        // other is too young to expire.
        let mut young = stale("young", running.clone());
        young["last_activity_minutes_ago"] = json!(5);
        let request = json!({"sessions": [stale("old", running), young]});
        let names = commit_seed(&pool, &request).await?;
        let count = run(
            &pool,
            step,
            &settings(Some(MACHINE)),
            &Owner::default(),
            &sent,
        )
        .await?;
        assert_eq!(count, 1);
        assert_eq!(
            statuses(&pool, &names).await?,
            expected(&[("old", "expired"), ("young", "paused")])
        );

        // The pinned schema has no pending_approvals table. Where one exists, its sessions stay.
        let request = &cases["expiry.keep_pending_approvals_when_present"]["request"];
        let names = commit_seed(&pool, request).await?;
        let target = names["synthetic-reference-target"];
        pool.get()
            .await?
            .batch_execute(&format!(
                "RESET ROLE;
                 CREATE TABLE pending_approvals (session_id uuid NOT NULL);
                 INSERT INTO pending_approvals (session_id) VALUES ('{target}');
                 GRANT SELECT ON pending_approvals TO gobby_daemon_runtime;
                 SET ROLE gobby_daemon_runtime;"
            ))
            .await?;
        let step = ExpiryStep::PruneEmpty;
        let count = run(&pool, step, &settings(None), &Owner::default(), &sent).await?;
        assert_eq!(count, 1);
        assert_eq!(
            statuses(&pool, &names).await?,
            expected(&[
                ("synthetic-child", "active"),
                ("synthetic-control", "absent"),
                ("synthetic-reference-target", "expired"),
            ])
        );
        Ok(())
    })
}

#[test]
fn empty_prune_preserves_memory_source_provenance() -> Result<()> {
    with_session("active", async |pool| {
        let request = json!({"sessions": [
            {"name": "synthetic-reference-target", "status": "expired", "updated_minutes_ago": 120},
            {"name": "synthetic-control", "status": "expired", "updated_minutes_ago": 120},
            {"name": "synthetic-child", "status": "active"},
        ]});
        let names = commit_seed(&pool, &request).await?;
        pool.transaction(None, async |tx| {
            insert_reference(tx, "memories", "source_session_id", &names).await
        })
        .await?;
        let step = ExpiryStep::PruneEmpty;
        let sent = Sent::default();
        let count = run(&pool, step, &settings(None), &Owner::default(), &sent).await?;

        assert_eq!(count, 1);
        assert_eq!(
            statuses(&pool, &names).await?,
            expected(&[
                ("synthetic-child", "active"),
                ("synthetic-control", "absent"),
                ("synthetic-reference-target", "expired"),
            ])
        );
        let source: Option<Uuid> = pool
            .get()
            .await?
            .query_one("SELECT source_session_id FROM memories", &[])
            .await?
            .get(0);
        assert_eq!(source, Some(names["synthetic-reference-target"]));
        Ok(())
    })
}

#[test]
fn orphaned_handoff_reads_terminals_only_through_owner_api() -> Result<()> {
    with_session("active", async |pool| {
        // The terminal rows contradict the owner's answer, so a step that read them itself
        // would expire the wrong sessions.
        let exited = Uuid::new_v4();
        let live = Uuid::new_v4();
        let waiting = |name: &str, terminal: Option<Uuid>| {
            let mut row = json!({"name": name, "status": "awaiting_handoff",
                                 "updated_minutes_ago": 45});
            if let Some(terminal) = terminal {
                row["terminal_context"] = json!({"gobby_terminal_id": terminal});
            }
            row
        };
        let mut web = waiting("web", Some(live));
        web["session_type"] = json!("web_chat");
        let mut recent = waiting("recent", Some(live));
        recent["updated_minutes_ago"] = json!(10);
        let mut system = waiting("system", Some(live));
        system["source"] = json!("system");
        let request = json!({"sessions": [
            waiting("untracked", None),
            waiting("kept", Some(exited)),
            waiting("released", Some(live)),
            web, recent, system,
        ]});
        let names = commit_seed(&pool, &request).await?;
        let released = names["released"];
        pool.get()
            .await?
            .batch_execute(&format!(
                "INSERT INTO terminals (id, backend, ownership, state, machine_id, project_id,
                     spawn_key, session_id)
                 VALUES ('{exited}', 'native', 'gobby', 'exited', '{MACHINE}', '{PROJECT}',
                         'synthetic-exited', NULL),
                        ('{live}', 'native', 'gobby', 'pending', '{MACHINE}', '{PROJECT}',
                         'synthetic-live', '{released}');"
            ))
            .await?;
        let candidate = |name: &str, terminal: Uuid| HandoffCandidate {
            session_id: names[name],
            terminal_id: terminal.to_string(),
            project_id: PROJECT,
            machine_id: MACHINE,
        };
        let mut candidates = vec![candidate("kept", exited), candidate("released", live)];
        candidates.sort_by_key(|candidate| candidate.session_id);
        let asked = |owner: Owner| -> Vec<Vec<HandoffCandidate>> {
            let mut asked = owner.asked.into_inner().unwrap();
            for question in &mut asked {
                question.sort_by_key(|candidate| candidate.session_id);
            }
            asked
        };
        let step = ExpiryStep::OrphanedHandoffs;
        let sent = Sent::default();

        // The owner releases nothing: only the sessions that name no tracked terminal expire.
        let owner = Owner::default();
        let count = run(&pool, step, &settings(None), &owner, &sent).await?;
        assert_eq!(asked(owner), [candidates.clone()]);
        assert_eq!(count, 2);
        let unreleased = expected(&[
            ("kept", "awaiting_handoff"),
            ("recent", "awaiting_handoff"),
            ("released", "awaiting_handoff"),
            ("system", "awaiting_handoff"),
            ("untracked", "expired"),
            ("web", "expired"),
        ]);
        assert_eq!(statuses(&pool, &names).await?, unreleased);
        let pair = |name: &str| (name.to_owned(), "expired".to_owned());
        assert_eq!(sent.transitions(&names), [pair("untracked"), pair("web")]);

        // An answer also cannot reach a session that was never eligible.
        let owner = Owner {
            released: vec![released, names["recent"]],
            ..Owner::default()
        };
        let count = run(&pool, step, &settings(None), &owner, &sent).await?;
        assert_eq!(asked(owner), [candidates]);
        assert_eq!(count, 1);
        let mut after = unreleased;
        after.insert("released".to_owned(), "expired".to_owned());
        assert_eq!(statuses(&pool, &names).await?, after);
        assert_eq!(sent.transitions(&names), [pair("released")]);

        // Nor one that becomes eligible only after the owner was asked.
        let owner = Owner {
            released: vec![names["recent"]],
            ages: Some(names["recent"]),
            ..Owner::default()
        };
        let count = run(&pool, step, &settings(None), &owner, &sent).await?;
        assert_eq!(asked(owner), [[candidate("kept", exited)]]);
        assert_eq!(count, 0);
        assert_eq!(statuses(&pool, &names).await?, after);
        assert_eq!(sent.transitions(&names), []);
        Ok(())
    })
}

/// A session whose inherited pane was refused names no terminal. While its recorded CLI runs it
/// still waits for its handoff; a reused pid with another start time does not hold it.
#[test]
fn orphaned_handoff_spares_a_running_cli_without_a_terminal() -> Result<()> {
    with_session("active", async |pool| {
        let pid = std::process::id();
        let birth = process_birth_identity(pid)
            .context("the test process has a birth")?
            .created_at;
        let waiting = |name: &str, birth: f64| {
            json!({"name": name, "status": "awaiting_handoff", "updated_minutes_ago": 45,
                   "terminal_context": {"parent_pid": pid, "parent_create_time": birth}})
        };
        let request = json!({"sessions": [
            waiting("running", birth),
            waiting("reused_pid", birth - 100.0),
        ]});
        let names = commit_seed(&pool, &request).await?;
        let sent = Sent::default();

        let count = run(
            &pool,
            ExpiryStep::OrphanedHandoffs,
            &settings(Some(MACHINE)),
            &Owner::default(),
            &sent,
        )
        .await?;

        assert_eq!(
            statuses(&pool, &names).await?,
            expected(&[("reused_pid", "expired"), ("running", "awaiting_handoff")])
        );
        assert_eq!(count, 1);
        assert_eq!(
            sent.transitions(&names),
            [("reused_pid".to_owned(), "expired".to_owned())]
        );
        Ok(())
    })
}
