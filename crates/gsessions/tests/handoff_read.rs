mod support;

use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, TimeZone, Utc};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_core::session_variables::SessionVariableMutation;
use gobby_sessions::handoff_dispatch::{DeliveryClaim, settle_confirmed_compact};
use gobby_sessions::handoff_read::{CompactFailureAttention, HandoffRead, get_handoff};
use gobby_sessions::transcript_service::HubTranscripts;
use gobby_sessions::transcripts::paths::TranscriptFolders;
use serde_json::{Value, json};
use tokio::sync::oneshot;
use uuid::Uuid;

use support::{MACHINE, PROJECT, SESSION, with_session};

const ATTEMPT: &str = "32000000000040008000000000000011";
const HANDOFF: Uuid = Uuid::from_u128(0x32000000000040008000000000000012);
const CHILD: Uuid = Uuid::from_u128(0x32000000000040008000000000000013);
const SUCCESSOR: Uuid = Uuid::from_u128(0x32000000000040008000000000000014);
const RUN: Uuid = Uuid::from_u128(0x32000000000040008000000000000015);
const MARKDOWN: &str = "## Current State\n\nThe fixture is ready.\n\n## Next Steps\n\n1. Resume";
const CONTENT_HASH: &str = "36ee39ef69c4c2544e1afd80c3c24cc3f8e44434bb99b4a6d00789f7c38138b6";
const GATE: &str = "context_compact_handoff_result";
const CONTINUE: &str = "handoff_compact_continue_pending";
const PENDING: &str = "set_handoff_pending";
const FAILED: &str = "failed_handoff_attempt";
const TURN_END: &str = "_handoff_turn_end_pending";

fn authored_at() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 9, 1, 12, 0, 0)
        .single()
        .expect("fixture instant")
}

async fn record(pool: &Pool, session_id: Uuid) -> Result<()> {
    pool.get()
        .await?
        .execute(
            "INSERT INTO session_handoffs (id, session_id, current_state, next_steps_json,
             rendered_markdown, content_sha256, authored_at)
         VALUES ($1, $2, 'The fixture is ready.', '[\"Resume\"]', $3, $4, $5)",
            &[
                &HANDOFF,
                &session_id,
                &MARKDOWN,
                &CONTENT_HASH,
                &authored_at(),
            ],
        )
        .await?;
    Ok(())
}

async fn seed(pool: &Pool, variables: Value) -> Result<()> {
    pool.get()
        .await?
        .execute(
            "UPDATE session_variables SET variables = $2 WHERE session_id = $1",
            &[&SESSION, &variables],
        )
        .await?;
    Ok(())
}

async fn state(pool: &Pool) -> Result<(Value, i64)> {
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT variables, (SELECT count(*) FROM session_handoff_deliveries) AS receipts
         FROM session_variables WHERE session_id = $1",
            &[&SESSION],
        )
        .await?;
    Ok((row.get(0), row.get(1)))
}

#[test]
fn consumes_exactly_once_with_dispatch_and_turn_markers() -> Result<()> {
    with_session("active", async |pool| {
        record(&pool, SESSION).await?;
        let found_work = json!([{"finding": "Check output", "disposition": "fixed", "ref": "#22"}]);
        let mut markers = json!({
            (PENDING): {"clear_session": false, "attempt_id": ATTEMPT, "handoff_record_id": HANDOFF},
            (GATE): {"attempt_id": ATTEMPT, "readiness_unconfirmed": true},
            (CONTINUE): {"attempt_id": ATTEMPT},
            "set_handoff_found_work": found_work,
            "handoff_pull_pending": true,
            "_handoff_turn_end_pending": true,
            (FAILED): {"attempt_id": "unrelated"},
            "keep": true,
        });
        seed(&pool, markers.clone()).await?;
        let read = || get_handoff(&pool, Some(SESSION), HandoffRead::default(), None, None);
        assert_eq!(
            read().await?,
            json!({
                "success": true, "found": false, "delivery_pending": true,
                "session_id": SESSION, "handoff": "",
                "message": "set_handoff delivery is in flight; end the turn and call get_handoff after the continuation prompt"
            })
        );
        assert_eq!(state(&pool).await?, (markers.clone(), 0));
        markers
            .as_object_mut()
            .expect("markers")
            .remove("_handoff_turn_end_pending");
        seed(&pool, markers).await?;
        let (left, right) = tokio::join!(read(), read());
        let mut answers = [left?, right?];
        answers.sort_by_key(|answer| answer["found"].as_bool());
        assert_eq!(
            answers[0],
            json!({"success": true, "found": false, "session_id": null, "handoff": ""})
        );
        assert_eq!(
            answers[1],
            json!({
                "success": true, "found": true, "session_id": SESSION, "handoff": MARKDOWN,
                "found_work": found_work, "found_work_gate_armed": false
            })
        );
        assert_eq!(
            state(&pool).await?,
            (
                json!({(FAILED): {"attempt_id": "unrelated"}, "keep": true}),
                1
            )
        );
        let receipt = pool.get().await?.query_one(
            "SELECT handoff_id, attempt_id, boundary_kind, continuation_session_id FROM session_handoff_deliveries",
            &[],
        ).await?;
        assert_eq!(receipt.get::<_, Uuid>(0), HANDOFF);
        assert_eq!(receipt.get::<_, String>(1), ATTEMPT);
        assert_eq!(receipt.get::<_, String>(2), "compact");
        assert_eq!(receipt.get::<_, Uuid>(3), SESSION);
        assert_eq!(read().await?, answers[0]);
        Ok(())
    })
}

/// Open found work in a consumed handoff arms the gate in the stored variables.
#[test]
fn open_found_work_in_a_handoff_stores_the_arm_time() -> Result<()> {
    with_session("active", async |pool| {
        record(&pool, SESSION).await?;
        seed(
            &pool,
            json!({
                (PENDING): {"clear_session": false, "attempt_id": ATTEMPT, "handoff_record_id": HANDOFF},
                "set_handoff_found_work":
                    [{"finding": "Check output", "disposition": "filed-task", "ref": "#22"}],
            }),
        )
        .await?;
        let answer = get_handoff(&pool, Some(SESSION), HandoffRead::default(), None, None).await?;
        assert_eq!(answer["found_work_gate_armed"], true);
        let (variables, _) = state(&pool).await?;
        let armed = variables["_found_work_gate_armed_at"]
            .as_str()
            .context("the stored arm time")?;
        DateTime::parse_from_rfc3339(armed)?;
        Ok(())
    })
}

/// Ledger writers take the session's variable lock and then its row, so a settlement that held
/// the row while it waited for the variable lock would deadlock with one.
#[test]
fn settling_a_grok_compact_never_holds_the_row_a_variable_writer_waits_for() -> Result<()> {
    with_session("active", async |pool| {
        let started = "2026-09-01T12:00:00+00:00";
        pool.get()
            .await?
            .execute("UPDATE sessions SET source = 'grok'", &[])
            .await?;
        record(&pool, SESSION).await?;
        pool.get()
            .await?
            .execute(
                "INSERT INTO session_handoff_deliveries
                     (handoff_id, attempt_id, boundary_kind, continuation_session_id)
                 VALUES ($1, $2, 'compact', $3)",
                &[&HANDOFF, &ATTEMPT, &SESSION],
            )
            .await?;
        seed(
            &pool,
            json!({
                PENDING: {"attempt_id": ATTEMPT, "handoff_record_id": HANDOFF, "clear_session": false,
                    "dispatch_owner": CHILD, "dispatch_started_at": started},
                TURN_END: true,
                "grok_pending_briefing": [{"id": "queued", "text": "synthetic context"}],
            }),
        )
        .await?;
        let claim = DeliveryClaim {
            session_id: SESSION,
            handoff_id: HANDOFF,
            attempt_id: ATTEMPT.to_owned(),
            dispatch_owner: CHILD,
            dispatch_started_at: started.parse()?,
            reclaimed_dispatch_started_at: None,
        };

        let (locked, ready) = oneshot::channel();
        let key = SessionVariableMutation {
            session_id: SESSION,
        };
        let writer = pool.transaction(Some(&key), async |tx| -> Result<()> {
            let _ = locked.send(());
            for _ in 0..1000 {
                let settlement_waits: bool = tx
                    .query_one(
                        "SELECT EXISTS (SELECT 1 FROM pg_locks
                             WHERE NOT granted AND pg_backend_pid() = ANY (pg_blocking_pids(pid)))",
                        &[],
                    )
                    .await?
                    .get(0);
                if settlement_waits {
                    tx.execute(
                        "SELECT 1 FROM sessions WHERE id = $1 FOR NO KEY UPDATE",
                        &[&SESSION],
                    )
                    .await?;
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            bail!("the settlement never waited for the variable lock")
        });
        let settle = async {
            ready.await?;
            settle_confirmed_compact(&pool, &claim).await?;
            anyhow::Ok(())
        };
        let (wrote, settled) = tokio::join!(writer, settle);
        wrote.context("the variable writer")?;
        settled.context("the settlement")?;

        let variables: Value = pool
            .get()
            .await?
            .query_one("SELECT variables FROM session_variables", &[])
            .await?
            .get(0);
        assert_eq!(variables.get(TURN_END), None);
        assert_eq!(variables["grok_pending_briefing"], json!([]));
        Ok(())
    })
}

/// A run of SESSION with child CHILD, and an agent_end receipt for it whose handoff `author`
/// wrote.
async fn run_with_receipt(pool: &Pool, author: Uuid) -> Result<()> {
    let attempt = RUN.simple().to_string();
    let client = pool.get().await?;
    client
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num,
                 status, parent_session_id)
             VALUES ($1, 'child', $4, 'codex', $5, 10, 'active', $3),
                    ($2, 'successor', $4, 'codex', $5, 11, 'active', $3)",
            &[&CHILD, &SUCCESSOR, &SESSION, &MACHINE, &PROJECT],
        )
        .await?;
    client.execute(
        "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id, provider, prompt)
             VALUES ($1, $2, $3, $4, 'codex', 'Fixture child')",
        &[&RUN, &MACHINE, &SESSION, &CHILD],
    ).await?;
    drop(client);
    record(pool, author).await?;
    pool.get().await?.execute(
        "INSERT INTO session_handoff_deliveries (handoff_id, attempt_id, boundary_kind, continuation_session_id)
             VALUES ($1, $2, 'agent_end', $3)",
        &[&HANDOFF, &attempt, &SESSION],
    ).await?;
    Ok(())
}

async fn read_run(pool: &Pool, caller: Uuid) -> Result<Value, DomainError> {
    let run = RUN.to_string();
    let read = HandoffRead {
        agent_run_id: Some(&run),
        ..HandoffRead::default()
    };
    get_handoff(pool, Some(caller), read, None, None).await
}

#[test]
fn agent_end_requires_stored_parent() -> Result<()> {
    with_session("active", async |pool| {
        run_with_receipt(&pool, CHILD).await?;
        let read = |caller| read_run(&pool, caller);
        let accepted = json!({
            "success": true, "found": true, "handoff_id": HANDOFF, "agent_run_id": RUN,
            "session_id": CHILD, "boundary_kind": "agent_end", "handoff": MARKDOWN
        });
        let denied = json!({
            "success": false, "error": "Agent handoff is available only to the parent session",
            "error_code": "access_denied"
        });
        assert_eq!(read(SESSION).await?, accepted);
        assert_eq!(read(SESSION).await?, accepted);
        assert_eq!(read(SUCCESSOR).await?, denied);
        pool.get()
            .await?
            .execute(
                "UPDATE agent_runs SET parent_session_id = $2 WHERE id = $1",
                &[&RUN, &SUCCESSOR],
            )
            .await?;
        assert_eq!(read(SESSION).await?, denied);
        assert_eq!(read(SUCCESSOR).await?, accepted);
        pool.get()
            .await?
            .execute(
                "UPDATE session_handoffs SET content_sha256 = repeat('a', 64) WHERE id = $1",
                &[&HANDOFF],
            )
            .await?;
        assert_eq!(
            read(SUCCESSOR).await?,
            json!({"success": true, "found": false, "handoff_id": null, "agent_run_id": RUN,
                "session_id": null, "boundary_kind": "agent_end", "handoff": ""})
        );
        assert_eq!(state(&pool).await?.1, 1);
        Ok(())
    })
}

#[test]
fn agent_end_reads_only_the_run_childs_handoff() -> Result<()> {
    with_session("active", async |pool| {
        // The receipt names the run, yet its handoff is another session's.
        run_with_receipt(&pool, SUCCESSOR).await?;
        assert_eq!(
            read_run(&pool, SESSION).await?,
            json!({"success": true, "found": false, "handoff_id": null, "agent_run_id": RUN,
                "session_id": null, "boundary_kind": "agent_end", "handoff": ""})
        );
        pool.get()
            .await?
            .execute(
                "UPDATE agent_runs SET child_session_id = $2 WHERE id = $1",
                &[&RUN, &SUCCESSOR],
            )
            .await?;
        assert_eq!(
            read_run(&pool, SESSION).await?,
            json!({"success": true, "found": true, "handoff_id": HANDOFF, "agent_run_id": RUN,
                "session_id": SUCCESSOR, "boundary_kind": "agent_end", "handoff": MARKDOWN})
        );
        Ok(())
    })
}

fn failed_markers() -> Value {
    json!({
        (FAILED): {"attempt_id": ATTEMPT, "handoff_record_id": HANDOFF, "delivery_state": "failed_not_deliverable", "found_work": []},
        (GATE): {"attempt_id": ATTEMPT, "delivery_failed": true, "clear_session": false, "error_code": "compact_unconfirmed"},
        (CONTINUE): {"attempt_id": ATTEMPT},
        "context_compact_handoff_delivery_failures": 1,
        "keep": true,
    })
}

fn select_attempt(reconcile_late_compact: bool) -> HandoffRead<'static> {
    HandoffRead {
        failed_attempt_id: Some(ATTEMPT),
        reconcile_late_compact,
        ..HandoffRead::default()
    }
}

fn reconciled() -> Value {
    json!({
        "success": true, "found": true, "session_id": SESSION, "attempt_id": ATTEMPT,
        "delivery_state": "reconciled_late_compact", "handoff": MARKDOWN,
        "found_work": [], "found_work_gate_armed": false
    })
}

#[test]
fn failed_and_late_compacts_match_python_evidence() -> Result<()> {
    with_session("active", async |pool| {
        record(&pool, SESSION).await?;
        let markers = failed_markers();
        seed(&pool, markers.clone()).await?;
        assert_eq!(
            get_handoff(&pool, Some(SESSION), select_attempt(false), None, None).await?,
            json!({"success": true, "found": true, "session_id": SESSION, "attempt_id": ATTEMPT,
                "delivery_state": "failed_not_deliverable", "handoff": MARKDOWN})
        );
        assert_eq!(state(&pool).await?, (markers.clone(), 0));

        let missing = json!({"success": true, "found": false, "session_id": SESSION,
            "attempt_id": ATTEMPT, "handoff": ""});
        let home = tempfile::tempdir()?;
        let root = home.path().join(".codex/sessions");
        std::fs::create_dir_all(&root)?;
        let rollout = root.join("recorded-rollout.jsonl");
        let hub = hub_at(MACHINE, home.path());
        let read = || get_handoff(&pool, Some(SESSION), select_attempt(true), None, Some(&hub));
        for (path, external, timestamp) in [
            (&rollout, "other-session", "2026-09-01T12:01:00+00:00"),
            (&rollout, "fixture-session", "2026-09-01T11:59:59+00:00"),
            (&rollout, "fixture-session", "2026-09-01T12:20:01+00:00"),
            (&root, "fixture-session", "2026-09-01T12:01:00+00:00"),
            (
                &root.join("missing"),
                "fixture-session",
                "2026-09-01T12:01:00+00:00",
            ),
        ] {
            write_rollout(&rollout, external, timestamp)?;
            transcript(&pool, path).await?;
            assert_eq!(
                read().await?,
                missing,
                "path {path:?}, session {external}, time {timestamp}"
            );
            assert_eq!(state(&pool).await?, (markers.clone(), 0));
        }
        // The legacy failure may use the stored Codex rollout, but not the notification.
        let mut legacy = markers;
        legacy[GATE]
            .as_object_mut()
            .expect("gate")
            .remove("error_code");
        legacy[GATE]["reason"] = json!(
            "terminal key write failed (fixture): enter (session fixture while submitting /compact)"
        );
        legacy["compact_notification_started_at"] = json!("2026-09-01T12:01:00+00:00");
        seed(&pool, legacy.clone()).await?;
        assert_eq!(read().await?, missing);
        assert_eq!(state(&pool).await?, (legacy, 0));
        write_rollout(&rollout, "fixture-session", "2026-09-01T12:01:00+00:00")?;
        transcript(&pool, &rollout).await?;
        let observed = read().await;
        std::fs::remove_dir_all(&root)?;
        assert_eq!(observed?, reconciled());
        assert_eq!(read().await?, missing);
        assert_eq!(
            state(&pool).await?,
            (
                json!({
                    "compact_notification_started_at": "2026-09-01T12:01:00+00:00",
                    "context_compact_handoff_delivery_failures": 0,
                    "keep": true
                }),
                1
            )
        );
        Ok(())
    })
}

async fn transcript(pool: &Pool, path: &std::path::Path) -> Result<()> {
    let path = path.to_str().expect("fixture path is UTF-8");
    pool.get()
        .await?
        .execute(
            "UPDATE sessions SET transcript_path = $2 WHERE id = $1",
            &[&SESSION, &path],
        )
        .await?;
    Ok(())
}

fn write_rollout(path: &std::path::Path, external: &str, timestamp: &str) -> Result<()> {
    let metadata = json!({"type": "session_meta", "payload": {"id": external}});
    let boundary = json!({"type": "compacted", "timestamp": timestamp, "payload": {}});
    std::fs::write(path, format!("{metadata}\n{boundary}\n"))?;
    Ok(())
}

/// The transcripts of machine `hub`, in the default folders of `home`.
fn hub_at(hub: Uuid, home: &std::path::Path) -> HubTranscripts {
    HubTranscripts {
        hub,
        folders: TranscriptFolders::new(home, None),
    }
}

/// Stores the rollout `place` puts in a home, which records a timely compact of the caller's,
/// and asserts that it delivers nothing.
fn confirms_nothing(
    transcripts: impl FnOnce(&std::path::Path) -> Option<HubTranscripts>,
    place: impl FnOnce(&std::path::Path) -> Result<std::path::PathBuf>,
) -> Result<()> {
    with_session("active", async |pool| {
        record(&pool, SESSION).await?;
        seed(&pool, failed_markers()).await?;
        let home = tempfile::tempdir()?;
        std::fs::create_dir_all(home.path().join(".codex/sessions"))?;
        std::fs::create_dir(home.path().join("elsewhere"))?;
        let rollout = place(home.path())?;
        assert!(rollout.is_file(), "the stored path leads to a rollout");
        transcript(&pool, &rollout).await?;
        let transcripts = transcripts(home.path());
        let answer = get_handoff(
            &pool,
            Some(SESSION),
            select_attempt(true),
            None,
            transcripts.as_ref(),
        )
        .await?;
        assert_eq!(
            (answer, state(&pool).await?),
            (
                json!({"success": true, "found": false, "session_id": SESSION,
                    "attempt_id": ATTEMPT, "handoff": ""}),
                (failed_markers(), 0)
            )
        );
        Ok(())
    })
}

fn timely_rollout(home: &std::path::Path, folder: &str) -> Result<std::path::PathBuf> {
    let rollout = home.join(folder).join("rollout.jsonl");
    write_rollout(&rollout, "fixture-session", "2026-09-01T12:01:00+00:00")?;
    Ok(rollout)
}

#[cfg(unix)]
#[test]
fn a_linked_rollout_confirms_no_compact() -> Result<()> {
    confirms_nothing(
        |home| Some(hub_at(MACHINE, home)),
        |home| {
            let link = home.join(".codex/sessions/rollout.jsonl");
            std::os::unix::fs::symlink(timely_rollout(home, "elsewhere")?, &link)?;
            Ok(link)
        },
    )
}

#[cfg(unix)]
#[test]
fn a_rollout_folder_linked_out_of_the_root_confirms_no_compact() -> Result<()> {
    confirms_nothing(
        |home| Some(hub_at(MACHINE, home)),
        |home| {
            timely_rollout(home, "elsewhere")?;
            let link = home.join(".codex/sessions/day");
            std::os::unix::fs::symlink(home.join("elsewhere"), &link)?;
            Ok(link.join("rollout.jsonl"))
        },
    )
}

#[test]
fn another_machines_rollout_path_confirms_no_compact() -> Result<()> {
    confirms_nothing(
        |home| Some(hub_at(PROJECT, home)),
        |home| timely_rollout(home, ".codex/sessions"),
    )
}

#[test]
fn a_rollout_confirms_no_compact_without_the_hubs_transcripts() -> Result<()> {
    confirms_nothing(|_| None, |home| timely_rollout(home, ".codex/sessions"))
}

#[derive(Default)]
struct FailingAttention(Mutex<Vec<(Uuid, String)>>);

impl CompactFailureAttention for FailingAttention {
    fn clear<'a>(
        &'a self,
        session_id: Uuid,
        reason: &'a str,
    ) -> BoxFut<'a, Result<(), DomainError>> {
        Box::pin(async move {
            self.0
                .lock()
                .expect("attention calls")
                .push((session_id, reason.to_owned()));
            Err(DomainError::new(
                DomainErrorClass::Unavailable,
                "fixture attention unavailable",
            ))
        })
    }
}

#[test]
fn attention_clear_failure_is_nonfatal() -> Result<()> {
    with_session("active", async |pool| {
        record(&pool, SESSION).await?;
        let mut markers = failed_markers();
        markers["compact_notification_started_at"] = json!("2026-09-01T12:01:00+00:00");
        seed(&pool, markers).await?;
        let attention = FailingAttention::default();
        assert_eq!(
            get_handoff(
                &pool,
                Some(SESSION),
                select_attempt(true),
                Some(&attention),
                None
            )
            .await?,
            reconciled()
        );
        assert_eq!(
            *attention.0.lock().expect("attention calls"),
            [(SESSION, "handoff_delivery_failed".to_owned())]
        );
        assert_eq!(state(&pool).await?.1, 1);
        Ok(())
    })
}
