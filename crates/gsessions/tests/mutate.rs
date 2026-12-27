use std::collections::BTreeSet;
use std::process::Command;
use std::sync::{Arc, Mutex};

use anyhow::{Result, anyhow, ensure};
use chrono::{DateTime, Utc};
use gobby_core::admission::{Caller, Confinement};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_sessions::events::StatusEffects;
use gobby_sessions::mutate::{
    BulkMoveResult, RunSessionOutcome, SessionDeleteOutcome, StatusSink, bulk_move_sessions,
    delete_session_for_lifecycle_in, delete_session_in, transition_run_sessions_in,
    update_status_in,
};
use gobby_sessions::status_line::{TranscriptFlush, set_status_line};
use gobby_sessions::terminal_kill::{ExpiryTerminal, expire_session};
use serde_json::{Map, Value, json};
use uuid::Uuid;

mod support;

use support::{MACHINE, MARKER, PROJECT, SESSION, USER, with_fixture, with_session};

const UNRELATED: Uuid = Uuid::from_u128(0x32000000000040008000000000000005);
const DEPENDENT: Uuid = Uuid::from_u128(0x32000000000040008000000000000006);
const CASCADE_SESSION_COLUMNS: &[(&str, &str)] = &[
    ("agent_step_instances", "session_id"),
    ("checkpoints", "session_id"),
    ("inter_session_messages", "from_session"),
    ("inter_session_messages", "to_session"),
    ("loop_progress", "session_id"),
    ("pending_interactions", "session_id"),
    ("plan_review_evidence", "session_id"),
    ("session_agent_definition_bindings", "session_id"),
    ("session_feedback", "session_id"),
    ("session_handoffs", "session_id"),
    ("session_reported_usage", "session_id"),
    ("session_skills", "session_id"),
    ("session_stop_signals", "session_id"),
    ("session_tasks", "session_id"),
    ("session_variables", "session_id"),
    ("task_claim_intervals", "session_id"),
    ("task_selection_history", "session_id"),
    ("token_event_retention_totals", "session_id"),
    ("token_events", "session_id"),
];
const SET_NULL_SESSION_COLUMNS: &[(&str, &str)] = &[
    ("chat_attachments", "target_session_id"),
    ("clones", "agent_session_id"),
    ("comms_identities", "session_id"),
    ("comms_messages", "session_id"),
    ("expansion_runs", "triggering_session_id"),
    ("memories", "source_session_id"),
    ("pipeline_executions", "session_id"),
    ("tasks", "delegated_by_session_id"),
    ("tasks", "delegated_to_session_id"),
    ("terminals", "session_id"),
    ("worktrees", "agent_session_id"),
];

fn record_status_effects() -> (Arc<Mutex<Vec<StatusEffects>>>, StatusSink) {
    let effects = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&effects);
    let sink: StatusSink = Arc::new(move |effect| recorded.lock().unwrap().push(effect));
    (effects, sink)
}

async fn status_and_marker(pool: &Pool) -> Result<(String, bool, bool)> {
    let client = pool.get().await?;
    let row = client
        .query_one(
            "SELECT status, variables ? $2, variables ? 'keep'
             FROM sessions JOIN session_variables ON session_id = id WHERE id = $1",
            &[&SESSION, &MARKER],
        )
        .await?;
    Ok((row.get(0), row.get(1), row.get(2)))
}

const FINISHED_RUN: Uuid = Uuid::from_u128(0x32000000000040008000000000000020);
const OTHER_RUN: Uuid = Uuid::from_u128(0x32000000000040008000000000000021);

async fn finished_run_fixture(
    pool: &Pool,
    at: DateTime<Utc>,
) -> Result<Vec<(Uuid, &'static str, Uuid)>> {
    let client = pool.get().await?;
    client
        .execute(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt)
             VALUES ($1, $3, $4, 'codex', 'finished-run fixture'),
                    ($2, $3, $4, 'codex', 'other-run fixture')",
            &[&FINISHED_RUN, &OTHER_RUN, &MACHINE, &SESSION],
        )
        .await?;
    client
        .execute(
            "UPDATE sessions SET agent_run_id = $2, updated_at = $3 WHERE id = $1",
            &[&SESSION, &FINISHED_RUN, &at],
        )
        .await?;
    let mut rows = vec![(SESSION, "active", FINISHED_RUN)];
    for (offset, (status, run)) in [
        ("paused", FINISHED_RUN),
        ("waiting", FINISHED_RUN),
        ("idle", FINISHED_RUN),
        ("interrupted", FINISHED_RUN),
        ("awaiting_input", FINISHED_RUN),
        ("awaiting_approval", FINISHED_RUN),
        ("awaiting_handoff", FINISHED_RUN),
        ("expired", FINISHED_RUN),
        ("active", OTHER_RUN),
    ]
    .into_iter()
    .enumerate()
    {
        let id = Uuid::from_u128(0x32000000000040008000000000000030 + offset as u128);
        let seq_num = i32::try_from(offset)? + 10;
        client
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id,
                                       seq_num, status, agent_run_id, updated_at)
                 VALUES ($1, $2, $3, 'codex', $4, $5, $6, $7, $8)",
                &[
                    &id,
                    &id.to_string(),
                    &MACHINE,
                    &PROJECT,
                    &seq_num,
                    &status,
                    &run,
                    &at,
                ],
            )
            .await?;
        rows.push((id, status, run));
    }
    Ok(rows)
}

async fn finished_run_session_state(pool: &Pool, id: Uuid) -> Result<(String, DateTime<Utc>)> {
    let client = pool.get().await?;
    let row = client
        .query_one(
            "SELECT status, updated_at FROM sessions WHERE id = $1",
            &[&id],
        )
        .await?;
    Ok((row.get(0), row.get(1)))
}

#[test]
fn finished_run_session_expiry_uses_the_callers_commit() -> Result<()> {
    with_session("active", async |pool| {
        let at = "2026-01-01T00:05:00Z".parse()?;
        let rows = finished_run_fixture(&pool, at).await?;
        let (effects, sink) = record_status_effects();

        let rollback = pool
            .transaction(None, async |tx| -> Result<()> {
                let updated = transition_run_sessions_in(
                    tx,
                    FINISHED_RUN,
                    RunSessionOutcome::Expired,
                    Arc::clone(&sink),
                )
                .await?;
                ensure!(
                    updated == 8,
                    "expected 8 expiry updates inside caller, got {updated}"
                );
                assert!(effects.lock().unwrap().is_empty());
                Err(anyhow!("explicit caller rollback"))
            })
            .await;
        assert_eq!(
            rollback.unwrap_err().to_string(),
            "explicit caller rollback"
        );
        assert!(effects.lock().unwrap().is_empty());
        for &(id, previous, _) in &rows {
            assert_eq!(
                finished_run_session_state(&pool, id).await?,
                (previous.into(), at)
            );
        }

        let updated = pool
            .transaction(None, async |tx| -> Result<u64> {
                tx.query_one(
                    "SELECT id FROM sessions WHERE id = $1 FOR UPDATE",
                    &[&SESSION],
                )
                .await?;
                let updated =
                    transition_run_sessions_in(tx, FINISHED_RUN, RunSessionOutcome::Expired, sink)
                        .await?;
                assert!(effects.lock().unwrap().is_empty());
                Ok(updated)
            })
            .await?;
        assert_eq!(updated, 8);
        assert_eq!(
            status_and_marker(&pool).await?,
            ("expired".into(), true, true)
        );
        let recorded = effects.lock().unwrap().clone();
        assert_eq!(recorded.len(), 8);
        for (id, previous, run) in rows {
            let (status, updated_at) = finished_run_session_state(&pool, id).await?;
            if run == FINISHED_RUN && previous != "expired" {
                assert_eq!(status, "expired");
                assert!(updated_at > at);
                let effect = recorded
                    .iter()
                    .find(|effect| effect.session_id == id)
                    .unwrap();
                assert_eq!(effect.event, "");
                let transition = effect.transition.as_ref().unwrap();
                assert_eq!(transition.agent_run_id, Some(FINISHED_RUN));
                assert_eq!(transition.status, "expired");
                assert_eq!(
                    transition.transitioned_at.timestamp_micros(),
                    updated_at.timestamp_micros()
                );
            } else {
                assert_eq!((status.as_str(), updated_at), (previous, at));
            }
        }
        Ok(())
    })
}

#[test]
fn finished_run_session_idle_matches_python_refresh_and_exemptions() -> Result<()> {
    with_session("active", async |pool| {
        let at = "2026-01-01T00:05:00Z".parse()?;
        let rows = finished_run_fixture(&pool, at).await?;
        let (effects, sink) = record_status_effects();
        pool.transaction(None, async |tx| -> Result<()> {
            let missing = transition_run_sessions_in(
                tx,
                Uuid::nil(),
                RunSessionOutcome::Idle,
                Arc::clone(&sink),
            )
            .await?;
            assert_eq!(missing, 0);
            let updated =
                transition_run_sessions_in(tx, FINISHED_RUN, RunSessionOutcome::Idle, sink).await?;
            assert_eq!(
                updated, 6,
                "idle includes the already-idle timestamp refresh"
            );
            assert!(effects.lock().unwrap().is_empty());
            Ok(())
        })
        .await?;
        let recorded = effects.lock().unwrap().clone();
        assert_eq!(recorded.len(), 5);
        for (id, previous, run) in rows {
            let (status, updated_at) = finished_run_session_state(&pool, id).await?;
            let effect = recorded.iter().find(|effect| effect.session_id == id);
            if run == FINISHED_RUN && !matches!(previous, "paused" | "interrupted" | "expired") {
                assert_eq!(status, "idle");
                assert!(updated_at > at);
                if previous == "idle" {
                    assert!(effect.is_none());
                } else {
                    let effect = effect.expect("changed status emits one effect");
                    assert_eq!(effect.event, "");
                    assert_eq!(effect.transition.as_ref().unwrap().status, "idle");
                }
            } else {
                assert_eq!((status.as_str(), updated_at), (previous, at));
                assert!(effect.is_none());
            }
        }
        assert_eq!(status_and_marker(&pool).await?, ("idle".into(), true, true));
        Ok(())
    })
}

#[test]
fn status_effects_wait_for_outer_commit() -> Result<()> {
    with_session("active", async |pool| {
        let (effects, sink) = record_status_effects();
        let at: DateTime<Utc> = "2026-01-01T00:05:00Z".parse()?;
        let rollback = pool
            .transaction(None, async |tx| -> Result<()> {
                update_status_in(tx, SESSION, "expired", Some(at), Arc::clone(&sink))
                    .await?
                    .expect("the session row was reloaded");
                assert!(effects.lock().unwrap().is_empty());
                Err(anyhow!("explicit caller rollback"))
            })
            .await;
        assert_eq!(
            rollback.unwrap_err().to_string(),
            "explicit caller rollback"
        );
        assert!(effects.lock().unwrap().is_empty());
        assert_eq!(
            status_and_marker(&pool).await?,
            ("active".into(), true, true)
        );

        pool.transaction(None, async |tx| -> Result<()> {
            update_status_in(tx, SESSION, "expired", Some(at), Arc::clone(&sink))
                .await?
                .expect("the session row was reloaded");
            assert!(effects.lock().unwrap().is_empty());
            Ok(())
        })
        .await?;
        assert_eq!(
            status_and_marker(&pool).await?,
            ("expired".into(), false, true)
        );
        let recorded = effects.lock().unwrap();
        let [effect] = recorded.as_slice() else {
            panic!("expected one committed session effect, got {recorded:?}");
        };
        assert_eq!(
            (effect.session_id, effect.project_id, effect.event),
            (SESSION, PROJECT, "session_expired")
        );
        assert_eq!(
            serde_json::to_value(
                effect
                    .transition
                    .as_ref()
                    .expect("changed status emits a transition")
            )?,
            json!({
                "session_id": SESSION,
                "project_id": PROJECT,
                "agent_run_id": null,
                "status": "expired",
                "transitioned_at": at,
                "seq_num": 9,
                "source": "codex",
                "session_ref": "fixture-project#9",
            })
        );
        Ok(())
    })
}

#[test]
fn same_expired_status_keeps_marker_and_emits_no_transition() -> Result<()> {
    with_session("expired", async |pool| {
        let (effects, sink) = record_status_effects();
        pool.transaction(None, async |tx| -> Result<()> {
            update_status_in(tx, SESSION, "expired", None, sink)
                .await?
                .expect("the session row was reloaded");
            assert!(effects.lock().unwrap().is_empty());
            Ok(())
        })
        .await?;
        assert_eq!(
            status_and_marker(&pool).await?,
            ("expired".into(), true, true)
        );
        assert_eq!(
            *effects.lock().unwrap(),
            [StatusEffects {
                session_id: SESSION,
                project_id: PROJECT,
                event: "session_expired",
                transition: None,
            }],
        );
        Ok(())
    })
}

#[test]
fn refused_status_transition_keeps_row_marker_and_effects() -> Result<()> {
    with_session("expired", async |pool| {
        let (effects, sink) = record_status_effects();
        pool.transaction(None, async |tx| -> Result<()> {
            let error = update_status_in(tx, SESSION, "active", None, sink)
                .await
                .expect_err("direct revival of the expired session is invalid");
            assert_eq!(error.class(), DomainErrorClass::Internal);
            Ok(())
        })
        .await?;
        assert_eq!(
            status_and_marker(&pool).await?,
            ("expired".into(), true, true)
        );
        assert!(effects.lock().unwrap().is_empty());
        Ok(())
    })
}

#[test]
fn native_transition_without_explicit_time_uses_persisted_updated_at() -> Result<()> {
    with_session("active", async |pool| {
        let (effects, sink) = record_status_effects();
        let updated = pool
            .transaction(None, async |tx| -> Result<_> {
                tx.execute(
                    "UPDATE sessions SET seq_num = NULL WHERE id = $1",
                    &[&SESSION],
                )
                .await?;
                let updated = update_status_in(tx, SESSION, "paused", None, sink)
                    .await?
                    .expect("the session row was reloaded");
                assert!(effects.lock().unwrap().is_empty());
                Ok(updated)
            })
            .await?;
        let recorded = effects.lock().unwrap();
        let [effect] = recorded.as_slice() else {
            panic!("expected one committed session effect, got {recorded:?}");
        };
        assert_eq!(effect.event, "session_updated");
        let transition = effect.transition.as_ref().expect("status changed");
        assert_eq!(transition.transitioned_at, updated.updated_at);
        assert_eq!(transition.seq_num, None);
        assert_eq!(transition.session_ref, Some(SESSION.to_string()));
        Ok(())
    })
}

#[test]
fn bulk_move_matches_python_strings_and_publishes_successes_in_order() -> Result<()> {
    const DESTINATION: Uuid = Uuid::from_u128(0x32000000000040008000000000000007);
    const CONFLICTING: Uuid = Uuid::from_u128(0x32000000000040008000000000000009);
    const DESTINATION_ROW: Uuid = Uuid::from_u128(0x32000000000040008000000000000010);
    let seed = format!(
        "INSERT INTO projects (id, name) VALUES ('{DESTINATION}', 'fixture-destination');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num)
             VALUES ('{UNRELATED}', 'second', '{MACHINE}', 'codex', '{PROJECT}', 10),
                    ('{CONFLICTING}', 'collision', '{MACHINE}', 'codex', '{PROJECT}', 11),
                    ('{DESTINATION_ROW}', 'collision', '{MACHINE}', 'codex', '{DESTINATION}', NULL);"
    );
    let python_conflict = with_fixture("active", async |pool, url| {
        pool.get().await?.batch_execute(&seed).await?;
        let result = Command::new("uv")
            .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
            .env("DATABASE_URL", url)
            .env("GOBBY_TEST_PROTECT", "1")
            .args([
                "run",
                "--no-sync",
                "python",
                "-c",
                r#"
import json
import os
import sys
from psycopg.errors import UniqueViolation
from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.storage.sessions import SessionManager

session_id, destination, already_there = sys.argv[1:]
db = PostgresHubDatabase(os.environ["DATABASE_URL"])
try:
    db.open()
    manager = SessionManager(db)
    original = manager.get(already_there)
    assert original is not None
    assert manager.move_to_project(already_there, destination) == original
    try:
        manager.move_to_project(session_id, destination)
    except UniqueViolation as error:
        print(json.dumps(f"Failed to move {session_id}: {error}"))
    else:
        raise AssertionError("Expected a duplicate session identity")
finally:
    db.close()
"#,
            ])
            .arg(CONFLICTING.to_string())
            .arg(DESTINATION.to_string())
            .arg(DESTINATION_ROW.to_string())
            .output()?;
        ensure!(
            result.status.success(),
            "Python bulk-move oracle exited with {}",
            result.status
        );
        Ok::<String, anyhow::Error>(serde_json::from_slice(&result.stdout)?)
    })?;
    with_session("active", async |pool| {
        let client = pool.get().await?;
        client.batch_execute(&seed).await?;
        let original: String = client
            .query_one(
                "SELECT to_jsonb(s)::text FROM sessions AS s WHERE id = $1",
                &[&DESTINATION_ROW],
            )
            .await?
            .get(0);
        let (effects, sink) = record_status_effects();
        let targets = [
            SESSION.to_string(),
            DEPENDENT.to_string(),
            CONFLICTING.to_string(),
            DESTINATION_ROW.to_string(),
            "synthetic-not-a-uuid".to_owned(),
            UNRELATED.to_string(),
        ];
        let result = bulk_move_sessions(&pool, DESTINATION, &targets, sink).await?;
        assert_eq!(
            result,
            BulkMoveResult {
                moved_ids: vec![SESSION, DESTINATION_ROW, UNRELATED],
                errors: vec![
                    format!("Session {DEPENDENT} not found"),
                    python_conflict,
                    "Session synthetic-not-a-uuid not found".into(),
                ],
            },
        );
        let moved = client
            .query(
                "SELECT id, seq_num FROM sessions WHERE project_id = $1 AND id <> $2 ORDER BY seq_num",
                &[&DESTINATION, &DESTINATION_ROW],
            )
            .await?;
        let allocated: Vec<(Uuid, i32)> =
            moved.iter().map(|row| (row.get(0), row.get(1))).collect();
        assert_eq!(allocated, [(SESSION, 1), (UNRELATED, 2)]);
        let conflict: Uuid = client
            .query_one(
                "SELECT project_id FROM sessions WHERE id = $1",
                &[&CONFLICTING],
            )
            .await?
            .get(0);
        assert_eq!(conflict, PROJECT);
        let unchanged: String = client
            .query_one(
                "SELECT to_jsonb(s)::text FROM sessions AS s WHERE id = $1",
                &[&DESTINATION_ROW],
            )
            .await?
            .get(0);
        assert_eq!(unchanged, original);
        assert_eq!(
            *effects.lock().unwrap(),
            [SESSION, DESTINATION_ROW, UNRELATED].map(|session_id| StatusEffects {
                session_id,
                project_id: DESTINATION,
                event: "session_updated",
                transition: None,
            }),
        );
        Ok(())
    })
}

#[test]
fn set_status_line_normalizes_checks_caller_and_leaves_updated_at_alone() -> Result<()> {
    const FOREIGN_PROJECT: Uuid = Uuid::from_u128(0x32000000000040008000000000000007);
    with_session("active", async |pool| {
        let client = pool.get().await?;
        client
            .batch_execute(&format!(
                "INSERT INTO projects (id, name) VALUES ('{FOREIGN_PROJECT}', 'fixture-away');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num)
             VALUES ('{UNRELATED}', 'foreign', '{MACHINE}', 'codex', '{FOREIGN_PROJECT}', 9);"
            ))
            .await?;
        let original_updated_at: String = client
            .query_one(
                "SELECT updated_at::text FROM sessions WHERE id = $1",
                &[&SESSION],
            )
            .await?
            .get(0);
        let (effects, sink) = record_status_effects();
        let normalized = set_status_line(
            &pool,
            Some(SESSION),
            Some("fixture-project#9"),
            Some("  Building\r\n  carefully\u{7} "),
            None,
            Arc::clone(&sink),
        )
        .await?;
        assert_eq!(
            normalized,
            json!({"success": true, "session_id": SESSION, "status_line": "Building carefully"})
        );
        let max = "é".repeat(120);
        let maximum = set_status_line(
            &pool,
            Some(SESSION),
            None,
            Some(&max),
            None,
            Arc::clone(&sink),
        )
        .await?;
        assert_eq!(
            maximum,
            json!({"success": true, "session_id": SESSION, "status_line": max})
        );
        let too_long = "é".repeat(121);
        let foreign = UNRELATED.to_string();
        let missing = DEPENDENT.to_string();
        for (caller, target, value, code, error) in [
            (
                None,
                None,
                "test",
                "status_line_caller_unknown",
                "set_status_line needs a session context; no calling session resolved.",
            ),
            (
                Some(SESSION),
                Some(foreign.as_str()),
                "test",
                "status_line_target_forbidden",
                "set_status_line can set only the calling session's own line.",
            ),
            (
                Some(SESSION),
                Some(missing.as_str()),
                "test",
                "status_line_target_forbidden",
                "set_status_line can set only the calling session's own line.",
            ),
            (
                Some(SESSION),
                None,
                too_long.as_str(),
                "status_line_too_long",
                "status_line must be at most 120 characters",
            ),
        ] {
            let response =
                set_status_line(&pool, caller, target, Some(value), None, Arc::clone(&sink))
                    .await?;
            assert_eq!(
                response,
                json!({"success": false, "error_code": code, "error": error})
            );
        }
        let after_refusals = client
            .query_one(
                "SELECT status_line, updated_at::text FROM sessions WHERE id = $1",
                &[&SESSION],
            )
            .await?;
        assert_eq!(after_refusals.get::<_, String>(0), max);
        assert_eq!(after_refusals.get::<_, String>(1), original_updated_at);
        assert_eq!(effects.lock().unwrap().len(), 2);

        for blank in [Some(" \t\n"), None] {
            let response =
                set_status_line(&pool, Some(SESSION), None, blank, None, Arc::clone(&sink)).await?;
            assert_eq!(
                response,
                json!({"success": true, "session_id": SESSION, "status_line": null})
            );
        }
        let cleared = client
            .query_one(
                "SELECT status_line, updated_at::text FROM sessions WHERE id = $1",
                &[&SESSION],
            )
            .await?;
        assert_eq!(cleared.get::<_, Option<String>>(0), None);
        assert_eq!(cleared.get::<_, String>(1), original_updated_at);
        let foreign_status = client
            .query_one(
                "SELECT status_line FROM sessions WHERE id = $1",
                &[&UNRELATED],
            )
            .await?;
        assert_eq!(foreign_status.get::<_, Option<String>>(0), None);
        let recorded = effects.lock().unwrap();
        assert_eq!(recorded.len(), 4);
        assert!(recorded.iter().all(|event| event.session_id == SESSION
            && event.event == "session_updated"
            && event.transition.is_none()));
        Ok(())
    })
}

#[test]
fn set_status_line_flushes_nonblank_updates_and_skips_clears() -> Result<()> {
    with_session("active", async |pool| {
        let client = pool.get().await?;
        client
            .execute(
                "UPDATE sessions SET status_line = 'Previous line' WHERE id = $1",
                &[&SESSION],
            )
            .await?;
        let (effects, sink) = record_status_effects();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let flush_calls = Arc::clone(&calls);
        let unavailable = move |id| -> BoxFut<'static, TranscriptFlush> {
            flush_calls.lock().unwrap().push(id);
            Box::pin(async { TranscriptFlush::Unavailable })
        };
        let refused = set_status_line(
            &pool,
            Some(SESSION),
            None,
            Some("New line"),
            Some(&unavailable),
            Arc::clone(&sink),
        )
        .await?;
        assert_eq!(
            refused,
            json!({
                "success": false,
                "error_code": "status_line_transcript_unavailable",
                "error": "Could not catch up the session transcript before setting its status line.",
            })
        );
        assert_eq!(*calls.lock().unwrap(), [SESSION]);
        assert!(effects.lock().unwrap().is_empty());
        let retained: String = client
            .query_one(
                "SELECT status_line FROM sessions WHERE id = $1",
                &[&SESSION],
            )
            .await?
            .get(0);
        assert_eq!(retained, "Previous line");

        for clear in [Some(" \t"), None] {
            let cleared = set_status_line(
                &pool,
                Some(SESSION),
                None,
                clear,
                Some(&unavailable),
                Arc::clone(&sink),
            )
            .await?;
            assert_eq!(
                cleared,
                json!({"success": true, "session_id": SESSION, "status_line": null})
            );
        }
        assert_eq!(*calls.lock().unwrap(), [SESSION]);

        for (value, result) in [
            ("Unregistered line", TranscriptFlush::Unregistered),
            ("Flushed line", TranscriptFlush::Flushed),
        ] {
            let result = Mutex::new(Some(result));
            let flush = move |id| -> BoxFut<'static, TranscriptFlush> {
                assert_eq!(id, SESSION);
                let result = result.lock().unwrap().take().expect("one flush per call");
                Box::pin(async move { result })
            };
            let updated = set_status_line(
                &pool,
                Some(SESSION),
                None,
                Some(value),
                Some(&flush),
                Arc::clone(&sink),
            )
            .await?;
            assert_eq!(
                updated,
                json!({"success": true, "session_id": SESSION, "status_line": value})
            );
        }
        let final_line: String = client
            .query_one(
                "SELECT status_line FROM sessions WHERE id = $1",
                &[&SESSION],
            )
            .await?
            .get(0);
        assert_eq!(final_line, "Flushed line");
        Ok(())
    })
}

#[derive(Clone, Copy)]
enum TerminalCase {
    TrackedKilled,
    TrackedFailed,
    UntrackedMatched,
    UntrackedRejected,
}

struct TerminalFixture<'a> {
    pool: &'a Pool,
    case: TerminalCase,
    actions: Arc<Mutex<Vec<&'static str>>>,
}

impl ExpiryTerminal for TerminalFixture<'_> {
    fn find_tracked(&self, session_id: Uuid) -> BoxFut<'_, Result<Option<Uuid>, DomainError>> {
        Box::pin(async move {
            assert_eq!(session_id, SESSION);
            assert_eq!(status_and_marker(self.pool).await.unwrap().0, "active");
            self.actions.lock().unwrap().push("find tracked");
            let tracked = matches!(
                self.case,
                TerminalCase::TrackedKilled | TerminalCase::TrackedFailed
            );
            Ok(tracked.then_some(DEPENDENT))
        })
    }

    fn terminate_tracked(
        &self,
        session_id: Uuid,
        terminal_id: Uuid,
    ) -> BoxFut<'_, Result<bool, DomainError>> {
        Box::pin(async move {
            assert_eq!(
                session_id, SESSION,
                "the expiring session is the expected holder"
            );
            assert_eq!(terminal_id, DEPENDENT);
            assert_eq!(status_and_marker(self.pool).await.unwrap().0, "active");
            self.actions.lock().unwrap().push("terminate tracked");
            match self.case {
                TerminalCase::TrackedKilled => Ok(true),
                TerminalCase::TrackedFailed => Err(DomainError::new(
                    DomainErrorClass::Unavailable,
                    "fixture terminal failure",
                )),
                _ => panic!("no tracked terminal in the fallback fixture"),
            }
        })
    }

    fn verify_and_terminate_untracked<'a>(
        &'a self,
        context: &'a Map<String, Value>,
    ) -> BoxFut<'a, bool> {
        Box::pin(async move {
            assert_eq!(status_and_marker(self.pool).await.unwrap().0, "active");
            assert_eq!(context["parent_pid"], 4242);
            assert_eq!(context["parent_create_time"], 1_767_225_600);
            assert_eq!(context["parent_name"], "fixture-cli");
            self.actions.lock().unwrap().push("verify untracked");
            match self.case {
                TerminalCase::UntrackedMatched => {
                    self.actions.lock().unwrap().push("terminate untracked");
                    true
                }
                TerminalCase::UntrackedRejected => false,
                _ => panic!("a tracked terminal must never fall back to the PID"),
            }
        })
    }

    fn clear_trackers(&self, session_id: Uuid) {
        assert_eq!(session_id, SESSION);
        self.actions.lock().unwrap().push("clear trackers");
    }
}

#[test]
fn expire_precedes_status_and_preserves_errors() -> Result<()> {
    let cases: &[(TerminalCase, bool, &[&str])] = &[
        (
            TerminalCase::TrackedKilled,
            true,
            &["find tracked", "terminate tracked"],
        ),
        (
            TerminalCase::TrackedFailed,
            false,
            &["find tracked", "terminate tracked"],
        ),
        (
            TerminalCase::UntrackedMatched,
            true,
            &["find tracked", "verify untracked", "terminate untracked"],
        ),
        (
            TerminalCase::UntrackedRejected,
            false,
            &["find tracked", "verify untracked"],
        ),
    ];
    for &(case, terminal_killed, terminal_actions) in cases {
        with_session("active", async |pool| {
            let actions = Arc::new(Mutex::new(Vec::new()));
            let terminal = TerminalFixture {
                pool: &pool,
                case,
                actions: Arc::clone(&actions),
            };
            let recorded = Arc::clone(&actions);
            let sink: StatusSink = Arc::new(move |effect| {
                assert_eq!(effect.event, "session_expired");
                recorded.lock().unwrap().push("dispatch status");
            });
            let client = pool.get().await?;
            client
                .execute(
                    r#"UPDATE sessions SET terminal_context =
                   '{"parent_pid":4242,"parent_create_time":1767225600,"parent_name":"fixture-cli"}'
                   WHERE id = $1"#,
                    &[&SESSION],
                )
                .await?;
            drop(client);
            let api_key = Caller::ApiKey {
                user_id: USER.to_string(),
                machine_id: UNRELATED.to_string(),
                key_id: DEPENDENT.to_string(),
            };
            let foreign = Caller::BrowserConfined(Confinement {
                user_id: USER.to_string(),
                project_id: UNRELATED.to_string(),
                session_id: None,
                run_id: None,
                expires_at: i64::MAX,
            });
            let missing_pool =
                expire_session(None, &api_key, SESSION, &terminal, Arc::clone(&sink))
                    .await
                    .unwrap_err();
            assert_eq!(missing_pool.class(), DomainErrorClass::Unavailable);
            assert_eq!(missing_pool.message(), "Session manager not available");
            for (caller, id) in [(&api_key, DEPENDENT), (&foreign, SESSION)] {
                let error = expire_session(Some(&pool), caller, id, &terminal, Arc::clone(&sink))
                    .await
                    .unwrap_err();
                assert_eq!(error.class(), DomainErrorClass::Missing);
                assert_eq!(error.message(), "Session not found");
            }
            assert!(actions.lock().unwrap().is_empty());
            assert_eq!(status_and_marker(&pool).await?.0, "active");

            let result =
                expire_session(Some(&pool), &api_key, SESSION, &terminal, Arc::clone(&sink))
                    .await?;
            assert_eq!(
                result,
                json!({"status": "expired", "session_id": SESSION, "terminal_killed": terminal_killed})
            );
            assert_eq!(status_and_marker(&pool).await?.0, "expired");
            let repeated = expire_session(Some(&pool), &api_key, SESSION, &terminal, sink).await?;
            assert_eq!(
                repeated,
                json!({"status": "already_expired", "session_id": SESSION})
            );
            let expected = terminal_actions
                .iter()
                .copied()
                .chain(["dispatch status", "clear trackers"])
                .collect::<Vec<_>>();
            assert_eq!(*actions.lock().unwrap(), expected);
            Ok(())
        })?;
    }
    Ok(())
}

async fn seed_delete_dependents(pool: &Pool) -> Result<()> {
    let client = pool.get().await?;
    client.batch_execute(&format!(
        "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num)
         VALUES ('{UNRELATED}', 'unrelated', '{MACHINE}', 'codex', '{PROJECT}', 10);
         INSERT INTO tasks (id, project_id, title, seq_num, delegated_by_session_id, delegated_to_session_id)
         VALUES ('{DEPENDENT}', '{PROJECT}', 'Delegating task', 1, '{SESSION}', NULL),
                ('{UNRELATED}', '{PROJECT}', 'Delegated task', 2, NULL, '{SESSION}');
         INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt)
         VALUES ('{DEPENDENT}', '{MACHINE}', '{UNRELATED}', 'codex', 'fixture');
         INSERT INTO comms_channels (id, channel_type, name)
         VALUES ('{DEPENDENT}', 'fixture', 'fixture');
         INSERT INTO agent_step_instances (id, session_id, agent_name, snapshot_json)
         VALUES ('{DEPENDENT}', '{SESSION}', 'synthetic-fixture', '{{}}');
         INSERT INTO checkpoints (id, task_id, session_id, run_id, ref_name, commit_sha, parent_sha)
         VALUES ('{DEPENDENT}', '{DEPENDENT}', '{SESSION}', '{DEPENDENT}', 'fixture', 'a', 'b');
         INSERT INTO inter_session_messages (id, from_session, to_session, content, sent_at)
         VALUES ('{DEPENDENT}', '{SESSION}', '{UNRELATED}', 'outgoing', now()),
                ('{UNRELATED}', '{UNRELATED}', '{SESSION}', 'incoming', now());
         INSERT INTO loop_progress (session_id, progress_type, recorded_at)
         VALUES ('{SESSION}', 'fixture', now());
         INSERT INTO pending_interactions (id, session_id, kind, provider, payload_json)
         VALUES ('{DEPENDENT}', '{SESSION}', 'fixture', 'codex', '{{}}');
         INSERT INTO plan_review_evidence (evidence_id, project_id, plan_path, plan_hash,
                                           section_manifest, snapshot, round_number, session_id)
         VALUES ('{DEPENDENT}', '{PROJECT}', '/fixture/plan.md', 'fixture', '[]', 'fixture', 1, '{SESSION}');
         INSERT INTO agent_definitions (id, name, definition_json)
         VALUES ('{DEPENDENT}', 'synthetic-fixture', '{{}}');
         INSERT INTO session_agent_definition_bindings (session_id, session_project_id, definition_id)
         VALUES ('{SESSION}', '{PROJECT}', '{DEPENDENT}');
         INSERT INTO session_feedback (id, session_id, source, kind, evidence, impact, frequency)
         VALUES ('{DEPENDENT}', '{SESSION}', 'fixture', 'bug', 'evidence', 'impact', 'once');
         INSERT INTO session_handoffs (id, session_id, current_state, next_steps_json,
                                       rendered_markdown, content_sha256, authored_at)
         VALUES ('{DEPENDENT}', '{SESSION}', 'fixture', '[1]',
                 'fixture', repeat('a', 64), now());
         INSERT INTO session_reported_usage (session_id, run_key, source, started_at, observed_at)
         VALUES ('{SESSION}', 'fixture', 'codex', now(), now());
         INSERT INTO session_skills (session_id, skill_name)
         VALUES ('{SESSION}', 'synthetic-fixture');
         INSERT INTO session_stop_signals (session_id, source, requested_at)
         VALUES ('{SESSION}', 'fixture', now());
         INSERT INTO session_tasks (session_id, task_id, action)
         VALUES ('{SESSION}', '{DEPENDENT}', 'worked_on');
         INSERT INTO task_claim_intervals (task_id, session_id, claimed_at, released_at)
         VALUES ('{DEPENDENT}', '{SESSION}', now(), now());
         INSERT INTO task_selection_history (session_id, task_id, selected_at)
         VALUES ('{SESSION}', '{DEPENDENT}', now());
         INSERT INTO token_event_retention_totals (session_id, message_key)
         VALUES ('{SESSION}', 'synthetic-message');
         INSERT INTO token_events (session_id, source, origin, event_at)
         VALUES ('{SESSION}', 'codex', 'fixture', now());
         INSERT INTO chat_attachments (id, machine_id, project_id, filename, mime_type,
                                       size_bytes, local_path, target_session_id)
         VALUES ('{DEPENDENT}', '{MACHINE}', '{PROJECT}', 'text.txt', 'text/plain',
                 1, '/fixture/text.txt', '{SESSION}');
         INSERT INTO comms_identities (id, channel_id, external_user_id, session_id)
         VALUES ('{DEPENDENT}', '{DEPENDENT}', 'fixture-user', '{SESSION}');
         INSERT INTO comms_messages (id, channel_id, direction, content, session_id)
         VALUES ('{DEPENDENT}', '{DEPENDENT}', 'inbound', 'fixture', '{SESSION}');
         INSERT INTO expansion_runs (id, parent_task_id, project_id, input_source, triggering_session_id)
         VALUES ('{DEPENDENT}', '{DEPENDENT}', '{PROJECT}', 'task', '{SESSION}');
         INSERT INTO pipeline_executions (id, pipeline_name, project_id, session_id)
         VALUES ('{DEPENDENT}', 'synthetic-fixture', '{PROJECT}', '{SESSION}');
         INSERT INTO terminals (id, backend, ownership, state, machine_id, project_id, spawn_key, session_id)
         VALUES ('{DEPENDENT}', 'native', 'gobby', 'pending', '{MACHINE}', '{PROJECT}', 'fixture', '{SESSION}');
         INSERT INTO memories (id, project_id, content, source_session_id, rationale)
             VALUES ('{DEPENDENT}', '{PROJECT}', 'retained content', '{SESSION}', 'retained rationale');
         INSERT INTO worktrees (id, project_id, machine_id, worktree_path, agent_session_id)
             VALUES ('{DEPENDENT}', '{PROJECT}', '{MACHINE}', '/fixture/worktree', '{SESSION}');
         INSERT INTO clones (id, project_id, machine_id, clone_path, agent_session_id)
             VALUES ('{DEPENDENT}', '{PROJECT}', '{MACHINE}', '/fixture/clone', '{SESSION}');"
    )).await?;
    Ok(())
}

async fn cascade_counts(pool: &Pool) -> Result<Vec<i64>> {
    let client = pool.get().await?;
    let mut counts = Vec::new();
    for &(table, column) in CASCADE_SESSION_COLUMNS {
        let sql = format!("SELECT count(*) FROM {table} WHERE {column} = $1");
        counts.push(client.query_one(&sql, &[&SESSION]).await?.get(0));
    }
    Ok(counts)
}

async fn retained_rows(pool: &Pool) -> Result<Vec<(String, Option<Uuid>)>> {
    let client = pool.get().await?;
    let mut rows = Vec::new();
    for &(table, column) in SET_NULL_SESSION_COLUMNS {
        // The attachment touch trigger advances updated_at on the FK update.
        let row_json = match table {
            "chat_attachments" => "to_jsonb(r) - $2::text - 'updated_at'",
            _ => "to_jsonb(r) - $2::text",
        };
        let sql = format!("SELECT ({row_json})::text, {column} FROM {table} r WHERE id = $1");
        let row_id = match column {
            "delegated_to_session_id" => UNRELATED,
            _ => DEPENDENT,
        };
        let row = client.query_one(&sql, &[&row_id, &column]).await?;
        rows.push((row.get(0), row.get(1)));
    }
    Ok(rows)
}

async fn assert_delete_catalog_covered(pool: &Pool) -> Result<()> {
    let client = pool.get().await?;
    let rows = client
        .query(
            "SELECT relation.relname, attribute.attname, fk.confdeltype::text
             FROM pg_constraint fk
             JOIN pg_class relation ON relation.oid = fk.conrelid
             JOIN pg_attribute attribute
               ON attribute.attrelid = fk.conrelid AND attribute.attnum = fk.conkey[1]
             WHERE fk.contype = 'f' AND fk.confrelid = 'sessions'::regclass",
            &[],
        )
        .await?;
    let catalog: BTreeSet<(String, String, String)> = rows
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect();
    let expected: BTreeSet<_> = CASCADE_SESSION_COLUMNS
        .iter()
        .map(|&(table, column)| (table, column, "c"))
        .chain(
            SET_NULL_SESSION_COLUMNS
                .iter()
                .map(|&(table, column)| (table, column, "n")),
        )
        .chain([
            ("agent_runs", "child_session_id", "a"),
            ("agent_runs", "claimed_session_id", "a"),
            ("agent_runs", "parent_session_id", "a"),
            ("sessions", "parent_session_id", "a"),
            ("tasks", "created_in_session_id", "a"),
            ("tasks", "closed_in_session_id", "a"),
            ("tasks", "claimed_by_session_id", "r"),
            ("workflow_audit_log", "session_id", "a"),
        ])
        .map(|(table, column, action)| (table.to_owned(), column.to_owned(), action.to_owned()))
        .collect();
    assert_eq!(catalog, expected);
    Ok(())
}

fn python_delete_events(database_url: &str) -> Result<Value> {
    let result = Command::new("uv")
        .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
        .env("DATABASE_URL", database_url)
        .env("GOBBY_TEST_PROTECT", "1")
        .env("SES2_FIXTURE_SESSION", SESSION.to_string())
        .args([
            "run",
            "--no-sync",
            "python",
            "-c",
            r#"
import json
import os

from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.storage.sessions import SessionManager

db = PostgresHubDatabase(os.environ["DATABASE_URL"])
try:
    db.open()
    manager = SessionManager(db)
    events = []
    transitions = []
    manager.register_session_change_listener(
        lambda event, session_id: events.append([event, session_id])
    )
    manager.register_status_transition_listener(
        lambda item: transitions.append([item.status, item.session_id])
    )
    session = os.environ["SES2_FIXTURE_SESSION"]
    deleted = manager.delete(session)
    deleted_again = manager.delete(session)
    print(json.dumps([deleted, deleted_again, events, transitions]))
finally:
    db.close()
"#,
        ])
        .output()?;
    ensure!(
        result.status.success(),
        "Python session-delete oracle exited with {}",
        result.status
    );
    Ok(serde_json::from_slice(&result.stdout)?)
}

async fn assert_delete_deltas(
    pool: &Pool,
    retained_before: Vec<(String, Option<Uuid>)>,
) -> Result<()> {
    assert_eq!(
        cascade_counts(pool).await?,
        vec![0; CASCADE_SESSION_COLUMNS.len()]
    );
    let retained_after = retained_rows(pool).await?;
    assert_eq!(
        retained_after,
        retained_before
            .into_iter()
            .map(|(fields, _)| (fields, None))
            .collect::<Vec<_>>(),
    );
    let attachment_touched: bool = pool
        .get()
        .await?
        .query_one(
            "SELECT updated_at > created_at FROM chat_attachments WHERE id = $1",
            &[&DEPENDENT],
        )
        .await?
        .get(0);
    assert!(attachment_touched);
    Ok(())
}

#[test]
fn delete_reference_effects_match_python() -> Result<()> {
    let python = with_fixture("active", async |pool, url| {
        assert_delete_catalog_covered(&pool).await?;
        seed_delete_dependents(&pool).await?;
        assert_eq!(
            cascade_counts(&pool).await?,
            vec![1; CASCADE_SESSION_COLUMNS.len()]
        );
        let retained_before = retained_rows(&pool).await?;
        assert!(
            retained_before
                .iter()
                .all(|(_, session)| *session == Some(SESSION))
        );
        let python = python_delete_events(url)?;
        assert_delete_deltas(&pool, retained_before).await?;
        Ok(python)
    })?;
    assert_eq!(
        python,
        json!([
            true,
            false,
            [["session_deleted", SESSION]],
            [["deleted", SESSION]]
        ]),
    );
    with_session("active", async |pool| {
        seed_delete_dependents(&pool).await?;
        assert_eq!(
            cascade_counts(&pool).await?,
            vec![1; CASCADE_SESSION_COLUMNS.len()]
        );
        let retained_before = retained_rows(&pool).await?;
        assert!(
            retained_before
                .iter()
                .all(|(_, session)| *session == Some(SESSION))
        );
        let client = pool.get().await?;
        let before: String = client
            .query_one(
                "SELECT (to_jsonb(m) - 'source_session_id')::text FROM memories m WHERE id = $1",
                &[&DEPENDENT],
            )
            .await?
            .get(0);
        let (effects, sink) = record_status_effects();
        let deleted = pool
            .transaction(None, async |tx| -> Result<_> {
                let deleted = delete_session_in(tx, SESSION, Arc::clone(&sink)).await?;
                assert!(effects.lock().unwrap().is_empty());
                Ok(deleted)
            })
            .await?;
        assert!(deleted);
        assert_delete_deltas(&pool, retained_before).await?;
        let after = client
            .query_one("SELECT (to_jsonb(m) - 'source_session_id')::text, source_session_id FROM memories m WHERE id = $1", &[&DEPENDENT])
            .await?;
        assert_eq!(after.get::<_, String>(0), before);
        assert_eq!(after.get::<_, Option<Uuid>>(1), None);
        for query in [
            "SELECT agent_session_id, machine_id FROM worktrees WHERE id = $1",
            "SELECT agent_session_id, machine_id FROM clones WHERE id = $1",
        ] {
            let workspace = client.query_one(query, &[&DEPENDENT]).await?;
            assert_eq!(workspace.get::<_, Option<Uuid>>(0), None);
            assert_eq!(workspace.get::<_, Uuid>(1), MACHINE);
        }
        assert!(
            client
                .query_opt(
                    "SELECT 1 FROM session_variables WHERE session_id = $1",
                    &[&SESSION]
                )
                .await?
                .is_none()
        );
        assert!(
            client
                .query_opt("SELECT 1 FROM sessions WHERE id = $1", &[&UNRELATED])
                .await?
                .is_some()
        );
        let deleted_again = pool
            .transaction(None, async |tx| -> Result<_> {
                Ok(delete_session_in(tx, SESSION, sink).await?)
            })
            .await?;
        assert!(!deleted_again);
        let recorded = effects.lock().unwrap();
        let [effect] = recorded.as_slice() else {
            panic!("expected one deletion effect, got {recorded:?}");
        };
        let transition = effect.transition.as_ref().expect("deletion transition");
        assert_eq!(
            json!([
                deleted,
                deleted_again,
                [[effect.event, effect.session_id]],
                [[transition.status, transition.session_id]],
            ]),
            python,
        );
        Ok(())
    })
}

#[test]
fn delete_unreferenced_session_matches_python() -> Result<()> {
    let (native, python) = minimal_delete_snapshots(false)?;
    assert_eq!(native, python);
    Ok(())
}

#[test]
fn delete_session_referenced_only_by_memory_matches_python() -> Result<()> {
    let (native, python) = minimal_delete_snapshots(true)?;
    assert_eq!(native, python);
    Ok(())
}

async fn memory_delete_snapshot(pool: &Pool, seed: bool) -> Result<(String, Option<Uuid>)> {
    let client = pool.get().await?;
    if seed {
        client
            .execute(
                "INSERT INTO memories (id, project_id, content, source_session_id)
             VALUES ($1, $2, 'fixture memory', $3)",
                &[&DEPENDENT, &PROJECT, &SESSION],
            )
            .await?;
    }
    let row = client
        .query_one(
            "SELECT (to_jsonb(m) - 'source_session_id')::text, source_session_id
         FROM memories m WHERE id = $1",
            &[&DEPENDENT],
        )
        .await?;
    Ok((row.get(0), row.get(1)))
}

fn minimal_delete_snapshots(memory_only: bool) -> Result<(Value, Value)> {
    let python = with_fixture("active", async |pool, url| {
        let before = if memory_only {
            Some(memory_delete_snapshot(&pool, true).await?)
        } else {
            None
        };
        let outcome = python_delete_events(url)?;
        if let Some((fields, source)) = before {
            assert_eq!(source, Some(SESSION));
            assert_eq!(memory_delete_snapshot(&pool, false).await?, (fields, None));
        }
        Ok(outcome)
    })?;
    let native = with_session("active", async |pool| {
        let before = if memory_only {
            Some(memory_delete_snapshot(&pool, true).await?)
        } else {
            None
        };
        let (effects, sink) = record_status_effects();
        let mut results = Vec::new();
        for _ in 0..2 {
            let sink = Arc::clone(&sink);
            results.push(
                pool.transaction(None, async |tx| -> Result<_> {
                    Ok(delete_session_in(tx, SESSION, sink).await?)
                })
                .await?,
            );
        }
        if let Some((fields, source)) = before {
            assert_eq!(source, Some(SESSION));
            assert_eq!(memory_delete_snapshot(&pool, false).await?, (fields, None));
        }
        let recorded = effects.lock().unwrap();
        let [effect] = recorded.as_slice() else {
            panic!("expected one deletion effect, got {recorded:?}");
        };
        let transition = effect.transition.as_ref().expect("deletion transition");
        Ok(json!([
            results[0],
            results[1],
            [[effect.event, effect.session_id]],
            [[transition.status, transition.session_id]],
        ]))
    })?;
    Ok((native, python))
}

#[test]
fn lifecycle_delete_retains_a_preflight_reference_for_expiry() -> Result<()> {
    with_session("active", async |pool| {
        pool.get()
            .await?
            .execute(
                "INSERT INTO tasks (id, project_id, title, seq_num, claimed_by_session_id)
                 VALUES ($1, $2, 'Retained task', 1, $3)",
                &[&DEPENDENT, &PROJECT, &SESSION],
            )
            .await?;
        assert_lifecycle_delete_expires_referenced_session(&pool).await
    })
}

#[test]
fn lifecycle_delete_retains_an_unlisted_foreign_key_for_expiry() -> Result<()> {
    with_session("active", async |pool| {
        let client = pool.get().await?;
        client
            .batch_execute(
                "RESET ROLE;
                 CREATE TABLE lifecycle_delete_reference (
                     session_id UUID NOT NULL REFERENCES sessions(id)
                 );
                 GRANT INSERT, SELECT ON lifecycle_delete_reference TO gobby_daemon_runtime;
                 SET ROLE gobby_daemon_runtime;",
            )
            .await?;
        client
            .execute(
                "INSERT INTO lifecycle_delete_reference (session_id) VALUES ($1)",
                &[&SESSION],
            )
            .await?;
        assert_lifecycle_delete_expires_referenced_session(&pool).await?;
        let retained: Uuid = client
            .query_one("SELECT session_id FROM lifecycle_delete_reference", &[])
            .await?
            .get(0);
        assert_eq!(retained, SESSION);
        Ok(())
    })
}

async fn assert_lifecycle_delete_expires_referenced_session(pool: &Pool) -> Result<()> {
    let (effects, sink) = record_status_effects();
    pool.transaction_with_savepoints(None, async |transaction| -> Result<_> {
        let outcome = delete_session_for_lifecycle_in(transaction, SESSION, sink.clone()).await;
        assert!(
            matches!(outcome, Ok(SessionDeleteOutcome::Referenced)),
            "lifecycle delete must classify the retained reference: {outcome:?}"
        );
        let expired = update_status_in(transaction, SESSION, "expired", None, sink).await?;
        assert!(
            expired.is_some(),
            "the retained session must still be present"
        );
        assert!(effects.lock().unwrap().is_empty());
        Ok(())
    })
    .await?;
    let (status, _, _) = status_and_marker(pool).await?;
    assert_eq!(status, "expired");
    let effects = effects.lock().unwrap();
    assert_eq!(effects.len(), 1);
    assert_eq!(effects[0].session_id, SESSION);
    assert_ne!(effects[0].event, "session_deleted");
    Ok(())
}

#[test]
fn lifecycle_delete_leaves_unrelated_statement_failures_as_errors() -> Result<()> {
    with_session("active", async |pool| {
        pool.get()
            .await?
            .batch_execute(
                "RESET ROLE;
                 CREATE FUNCTION reject_fixture_session_delete() RETURNS trigger
                 LANGUAGE plpgsql AS $$
                 BEGIN
                     RAISE EXCEPTION USING ERRCODE = '23514';
                 END;
                 $$;
                 CREATE TRIGGER reject_fixture_session_delete BEFORE DELETE ON sessions
                     FOR EACH ROW EXECUTE FUNCTION reject_fixture_session_delete();
                 SET ROLE gobby_daemon_runtime;",
            )
            .await?;
        let (effects, sink) = record_status_effects();
        pool.transaction_with_savepoints(None, async |transaction| -> Result<_> {
            let error = delete_session_for_lifecycle_in(transaction, SESSION, sink)
                .await
                .expect_err("a check violation must remain a delete error");
            assert_eq!(error.class(), DomainErrorClass::Internal);
            let row = transaction
                .query_one("SELECT status FROM sessions WHERE id = $1", &[&SESSION])
                .await?;
            assert_eq!(row.get::<_, &str>(0), "active");
            Ok(())
        })
        .await?;
        let (status, _, _) = status_and_marker(&pool).await?;
        assert_eq!(status, "active");
        assert!(effects.lock().unwrap().is_empty());
        Ok(())
    })
}

#[test]
fn lifecycle_delete_reports_deleted_then_missing() -> Result<()> {
    with_session("active", async |pool| {
        let (effects, sink) = record_status_effects();
        pool.transaction_with_savepoints(None, async |transaction| -> Result<_> {
            let deleted =
                delete_session_for_lifecycle_in(transaction, SESSION, sink.clone()).await?;
            assert_eq!(deleted, SessionDeleteOutcome::Deleted);
            let missing = delete_session_for_lifecycle_in(transaction, SESSION, sink).await?;
            assert_eq!(missing, SessionDeleteOutcome::Missing);
            assert!(effects.lock().unwrap().is_empty());
            Ok(())
        })
        .await?;
        let effects = effects.lock().unwrap();
        assert_eq!(effects.len(), 1);
        assert_eq!(effects[0].session_id, SESSION);
        assert_eq!(effects[0].event, "session_deleted");
        Ok(())
    })
}

#[test]
fn delete_refuses_a_live_task_claim_without_mutating_either_row() -> Result<()> {
    with_session("active", async |pool| {
        let client = pool.get().await?;
        client
            .execute(
                "INSERT INTO tasks (id, project_id, title, seq_num, claimed_by_session_id)
             VALUES ($1, $2, 'Retained task', 1, $3)",
                &[&DEPENDENT, &PROJECT, &SESSION],
            )
            .await?;
        let before = client
            .query_one(
                "SELECT to_jsonb(t)::text, to_jsonb(s)::text FROM tasks t
             JOIN sessions s ON s.id = t.claimed_by_session_id WHERE t.id = $1",
                &[&DEPENDENT],
            )
            .await?;
        let (effects, sink) = record_status_effects();
        let result = pool
            .transaction(None, async |tx| -> Result<_> {
                Ok(delete_session_in(tx, SESSION, sink).await?)
            })
            .await;
        let error = result.expect_err("the task is protected by its session reference");
        let domain = error.downcast_ref::<gobby_core::domain_error::DomainError>();
        assert_eq!(
            domain.map(|error| error.class()),
            Some(DomainErrorClass::Conflict)
        );
        let after = client
            .query_one(
                "SELECT to_jsonb(t)::text, to_jsonb(s)::text FROM tasks t
             JOIN sessions s ON s.id = t.claimed_by_session_id WHERE t.id = $1",
                &[&DEPENDENT],
            )
            .await?;
        assert_eq!(after.get::<_, &str>(0), before.get::<_, &str>(0));
        assert_eq!(after.get::<_, &str>(1), before.get::<_, &str>(1));
        assert!(effects.lock().unwrap().is_empty());
        Ok(())
    })
}

#[test]
fn delete_retained_references_are_refused_individually() -> Result<()> {
    let task_snapshot =
        format!("SELECT to_jsonb(row)::text FROM tasks row WHERE id = '{DEPENDENT}'");
    let run_snapshot =
        format!("SELECT to_jsonb(row)::text FROM agent_runs row WHERE id = '{DEPENDENT}'");
    let mut cases = vec![
        (
            "child sessions",
            format!(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, parent_session_id)
                 VALUES ('{DEPENDENT}', 'child', '{MACHINE}', 'codex', '{PROJECT}', '{SESSION}')"
            ),
            format!("SELECT to_jsonb(row)::text FROM sessions row WHERE id = '{DEPENDENT}'"),
        ),
        (
            "workflow audit entries",
            format!(
                "INSERT INTO workflow_audit_log (session_id, step, event_type, result)
                 VALUES ('{SESSION}', 'synthetic-step', 'fixture', 'fixture')"
            ),
            format!("SELECT to_jsonb(row)::text FROM workflow_audit_log row WHERE session_id = '{SESSION}'"),
        ),
    ];
    for (label, column) in [
        ("created tasks #1", "created_in_session_id"),
        ("closed tasks #1", "closed_in_session_id"),
    ] {
        cases.push((
            label,
            format!(
                "INSERT INTO tasks (id, project_id, title, seq_num, {column})
             VALUES ('{DEPENDENT}', '{PROJECT}', 'Retained task', 1, '{SESSION}')"
            ),
            task_snapshot.clone(),
        ));
    }
    cases.push((
        "agent runs",
        format!(
            "INSERT INTO agent_runs (id, machine_id, provider, prompt, parent_session_id)
             VALUES ('{DEPENDENT}', '{MACHINE}', 'codex', 'fixture', '{SESSION}')"
        ),
        run_snapshot.clone(),
    ));
    for column in ["child_session_id", "claimed_session_id"] {
        cases.push((
            "agent runs",
            format!(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id)
                 VALUES ('{UNRELATED}', 'run-parent', '{MACHINE}', 'codex', '{PROJECT}');
                 INSERT INTO agent_runs (id, machine_id, provider, prompt, parent_session_id, {column})
                 VALUES ('{DEPENDENT}', '{MACHINE}', 'codex', 'fixture', '{UNRELATED}', '{SESSION}')"
            ),
            run_snapshot.clone(),
        ));
    }
    let mut actual_errors = Vec::new();
    let mut expected_errors = Vec::new();
    for (label, insert, snapshot) in cases {
        let actual = with_fixture("active", async |pool, _| {
            let client = pool.get().await?;
            client.batch_execute(&insert).await?;
            let before: String = client.query_one(&snapshot, &[]).await?.get(0);
            let session_snapshot = "SELECT to_jsonb(row)::text FROM sessions row WHERE id = $1";
            let session_before: String = client
                .query_one(session_snapshot, &[&SESSION])
                .await?
                .get(0);
            let (effects, sink) = record_status_effects();
            let result = pool
                .transaction(None, async |tx| -> Result<_> {
                    Ok(delete_session_in(tx, SESSION, sink).await?)
                })
                .await;
            let error = result.expect_err("the retained reference must prevent deletion");
            let after: String = client.query_one(&snapshot, &[]).await?.get(0);
            assert_eq!(before, after, "retained dependent for {label}");
            let session_after: String = client
                .query_one(session_snapshot, &[&SESSION])
                .await?
                .get(0);
            assert_eq!(session_before, session_after, "target session for {label}");
            assert_eq!(
                status_and_marker(&pool).await?,
                ("active".into(), true, true)
            );
            assert!(effects.lock().unwrap().is_empty());
            Ok(error.to_string())
        })?;
        actual_errors.push(actual);
        expected_errors.push(format!(
            "Cannot delete session {SESSION}: retained references: {label}. Release or reassign them before deleting the session."
        ));
    }
    assert_eq!(actual_errors, expected_errors);
    Ok(())
}
