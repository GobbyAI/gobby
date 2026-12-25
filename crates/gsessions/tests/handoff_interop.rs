#[path = "support/handoff_python.rs"]
mod handoff_python;
#[path = "handoff_interop/receipt_locks.rs"]
mod receipt_locks;
mod support;

use anyhow::Result;
use gobby_core::postgres_pool::Pool;
use gobby_sessions::handoff_read::{HandoffRead, get_handoff};
use gobby_sessions::handoff_state::{
    clear_turn_end_pending, restore_staged_handoff, retire_legacy_clear_handoff,
};
use serde_json::{Value, json};
use uuid::Uuid;

use support::{MACHINE, PROJECT, SESSION, with_fixture, with_session};

const CONSUME: &str = "32000000000040008000000000000061";
const RESTORE: &str = "32000000000040008000000000000062";
const RETIRE: &str = "32000000000040008000000000000063";
const OTHER: Uuid = Uuid::from_u128(0x32000000000040008000000000000064);
const PENDING: &str = "set_handoff_pending";
const FAILED: &str = "failed_handoff_attempt";
const GATE: &str = "context_compact_handoff_result";
const TURN_END: &str = "_handoff_turn_end_pending";
const PULL: &str = "handoff_pull_pending";

const PYTHON_STAGE: &str = r#"
import json
import os
import sys

from gobby.sessions.handoff import stage_handoff_attempt
from gobby.sessions.handoff_records import build_handoff_payload
from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.workflows.state_manager import SessionVariableManager

attempt, legacy = json.loads(sys.argv[1])
session = os.environ["SES2_FIXTURE_SESSION"]
db = PostgresHubDatabase(os.environ["DATABASE_URL"])
try:
    db.open()
    payload = build_handoff_payload(current_state=f"Python fixture {attempt}", next_steps=["Continue"])
    state = stage_handoff_attempt(db, session, attempt_id=attempt, handoff=payload)
    if legacy:
        manager = SessionVariableManager(db)
        variables = manager.get_variables(session)
        marker = variables["set_handoff_pending"]
        manager.set_variable(session, "set_handoff_pending", {**marker, "clear_session": True})
        manager.set_variable(session, "context_compact_handoff_result", {"clear_session": True, "attempt_id": attempt})
        manager.set_variable(session, "clear_attempt", {"attempt_id": attempt})
    print(json.dumps({"id": state.handoff_record_id, "markdown": payload.rendered_markdown}))
finally:
    db.close()
"#;

async fn row(pool: &Pool, session: Uuid) -> Result<Value> {
    Ok(pool.get().await?.query_one(
        "SELECT jsonb_build_object(
             'markdown', s.handoff_markdown, 'status', s.status, 'variables', v.variables,
             'records', (SELECT count(*) FROM session_handoffs WHERE session_id = s.id),
             'receipts', (SELECT count(*) FROM session_handoff_deliveries WHERE continuation_session_id = s.id))
         FROM sessions s LEFT JOIN session_variables v ON v.session_id = s.id WHERE s.id = $1",
        &[&session],
    ).await?.get(0))
}

#[test]
fn handoff_state_exports_round_trip_records_and_markers() -> Result<()> {
    with_fixture("active", async |pool, url| {
        let client = pool.get().await?;
        client.execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
             VALUES ($1, 'unrelated', $2, 'codex', $3, 12, 'active')",
            &[&OTHER, &MACHINE, &PROJECT],
        ).await?;
        client
            .execute(
                "INSERT INTO session_variables (session_id, variables) VALUES
            ($1, '{\"set_handoff_pending\": {\"clear_session\": true}, \"keep\": true}')",
                &[&OTHER],
            )
            .await?;
        drop(client);
        let unrelated = row(&pool, OTHER).await?;
        let staged = handoff_python::run(url, PYTHON_STAGE, &json!([CONSUME, false]))?;
        let before = row(&pool, SESSION).await?;
        assert_eq!(
            before["variables"][PENDING]["handoff_record_id"],
            staged["id"]
        );
        assert!(
            !clear_turn_end_pending(&pool, SESSION, RESTORE)
                .await
                .expect("wrong attempt")
        );
        assert_eq!(row(&pool, SESSION).await?, before);
        assert!(clear_turn_end_pending(&pool, SESSION, CONSUME).await?);
        assert!(!clear_turn_end_pending(&pool, SESSION, CONSUME).await?);
        assert_eq!(
            get_handoff(&pool, Some(SESSION), HandoffRead::default(), None, None).await?,
            json!({"success": true, "found": true, "session_id": SESSION, "handoff": staged["markdown"],
                "found_work": [], "found_work_gate_armed": false})
        );
        let consumed = row(&pool, SESSION).await?;
        assert_eq!(consumed["receipts"], 1);
        assert!(consumed["variables"][PENDING].is_null());
        assert!(consumed["variables"][PULL].is_null());

        let staged = handoff_python::run(url, PYTHON_STAGE, &json!([RESTORE, false]))?;
        let failure =
            json!({"attempt_id": RESTORE, "delivery_failed": true, "clear_session": false});
        assert!(restore_staged_handoff(&pool, SESSION, RESTORE, Some(failure.clone())).await?);
        let restored = row(&pool, SESSION).await?;
        assert_eq!(restored["markdown"], consumed["markdown"]);
        assert_eq!(restored["records"], 2);
        assert_eq!(restored["receipts"], 1);
        assert_eq!(restored["variables"][GATE], failure);
        assert_eq!(
            restored["variables"][FAILED],
            json!({"attempt_id": RESTORE,
            "handoff_record_id": staged["id"], "delivery_state": "failed_not_deliverable", "found_work": []})
        );
        assert!(restored["variables"][PENDING].is_null());
        assert!(restored["variables"][TURN_END].is_null());
        assert!(!restore_staged_handoff(&pool, SESSION, RESTORE, None).await?);
        assert_eq!(row(&pool, SESSION).await?, restored);

        let staged = handoff_python::run(url, PYTHON_STAGE, &json!([RETIRE, true]))?;
        pool.get()
            .await?
            .execute(
                "UPDATE sessions SET status = 'awaiting_handoff' WHERE id = $1",
                &[&SESSION],
            )
            .await?;
        assert!(retire_legacy_clear_handoff(&pool, SESSION).await?);
        let retired = row(&pool, SESSION).await?;
        assert_eq!(retired["status"], "active");
        assert_eq!(retired["records"], 3);
        assert_eq!(retired["receipts"], 1);
        assert_eq!(
            retired["variables"][FAILED]["handoff_record_id"],
            staged["id"]
        );
        assert_eq!(
            retired["variables"][FAILED]["delivery_state"],
            "failed_not_deliverable"
        );
        for marker in [PENDING, GATE, TURN_END, PULL, "clear_attempt"] {
            assert!(
                retired["variables"][marker].is_null(),
                "retired marker {marker}"
            );
        }
        assert!(!retire_legacy_clear_handoff(&pool, SESSION).await?);
        assert_eq!(row(&pool, SESSION).await?, retired);
        assert_eq!(row(&pool, OTHER).await?, unrelated);
        Ok(())
    })
}

#[test]
fn marker_transitions_leave_absent_state_absent() -> Result<()> {
    with_session("active", async |pool| {
        pool.get()
            .await?
            .execute(
                "DELETE FROM session_variables WHERE session_id = $1",
                &[&SESSION],
            )
            .await?;
        let before = row(&pool, SESSION).await?;
        assert!(!clear_turn_end_pending(&pool, SESSION, CONSUME).await?);
        assert!(!restore_staged_handoff(&pool, SESSION, RESTORE, None).await?);
        assert!(!retire_legacy_clear_handoff(&pool, SESSION).await?);
        assert_eq!(row(&pool, SESSION).await?, before);
        Ok(())
    })
}

#[test]
fn exact_dispatch_claim_rejects_duplicates_and_receipt_fences_restore() -> Result<()> {
    use std::time::Duration;

    use gobby_sessions::handoff_dispatch::{
        ClaimSite, claim_staged_compact, fail_staged_compact, receipt_staged_compact,
    };

    with_fixture("active", async |pool, url| {
        let staged = handoff_python::run(url, PYTHON_STAGE, &json!([CONSUME, false]))?;
        let handoff_id: Uuid = serde_json::from_value(staged["id"].clone())?;
        let owner = Uuid::new_v4();
        let next_owner = Uuid::new_v4();
        assert!(
            claim_staged_compact(&pool, SESSION, RESTORE, owner, ClaimSite::Stop)
                .await?
                .is_none(),
            "Stop cannot pick up a different attempt"
        );
        assert!(
            claim_staged_compact(&pool, SESSION, CONSUME, owner, ClaimSite::AfterTool)
                .await?
                .is_none(),
            "AfterTool cannot claim a marker without an armed dispatch gate"
        );
        let (first_stop, second_stop) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                claim_staged_compact(&pool, SESSION, CONSUME, owner, ClaimSite::Stop),
                claim_staged_compact(&pool, SESSION, CONSUME, owner, ClaimSite::Stop),
            )
        })
        .await?;
        let (first_stop, second_stop) = (first_stop?, second_stop?);
        assert_ne!(
            first_stop.is_some(),
            second_stop.is_some(),
            "exactly one hook can claim the staged attempt"
        );
        let original = first_stop.or(second_stop).expect("one claim");
        assert_eq!(original.handoff_id, handoff_id);
        assert_eq!(original.attempt_id, CONSUME);
        assert_eq!(original.reclaimed_dispatch_started_at, None);
        let recovered = claim_staged_compact(&pool, SESSION, CONSUME, next_owner, ClaimSite::Stop)
            .await?
            .expect("restart can reclaim an abandoned dispatch");
        assert_eq!(
            recovered.reclaimed_dispatch_started_at,
            Some(original.dispatch_started_at)
        );
        assert!(!receipt_staged_compact(&pool, &original, SESSION).await?);
        assert!(
            !fail_staged_compact(&pool, &original, "compact_unconfirmed", "stale worker").await?
        );
        assert_eq!(row(&pool, SESSION).await?["receipts"], 0);
        assert!(receipt_staged_compact(&pool, &recovered, SESSION).await?);
        assert!(receipt_staged_compact(&pool, &recovered, SESSION).await?);
        assert_eq!(row(&pool, SESSION).await?["receipts"], 1);
        assert!(
            !fail_staged_compact(&pool, &recovered, "compact_unconfirmed", "late timeout").await?
        );
        assert!(!restore_staged_handoff(&pool, SESSION, CONSUME, None).await?);
        Ok(())
    })
}

#[test]
fn unconfirmed_expiry_releases_only_the_retry_gate_and_preserves_the_payload() -> Result<()> {
    use chrono::{TimeDelta, Utc};
    use gobby_sessions::handoff_dispatch::{
        ClaimSite, CompactExpiry, claim_staged_compact, expire_unconfirmed_compact,
        fail_staged_compact, prepare_compact_continuation,
    };

    with_fixture("active", async |pool, url| {
        let staged = handoff_python::run(url, PYTHON_STAGE, &json!([CONSUME, false]))?;
        let claim = claim_staged_compact(&pool, SESSION, CONSUME, Uuid::new_v4(), ClaimSite::Stop)
            .await?
            .expect("staged attempt is claimed");
        assert!(prepare_compact_continuation(&pool, &claim).await?);
        assert!(fail_staged_compact(&pool, &claim, "compact_unconfirmed", "no boundary").await?);
        let now = Utc::now();
        assert!(matches!(
            expire_unconfirmed_compact(&pool, SESSION, CONSUME, now, None).await?,
            CompactExpiry::DueAt(_),
        ));
        assert!(matches!(
            expire_unconfirmed_compact(&pool, SESSION, RESTORE, now + TimeDelta::minutes(21), None)
                .await?,
            CompactExpiry::Unchanged,
        ));
        let notification = "compact_notification_started_at";
        pool.transaction(None, async |tx| {
            tx.execute(
                "UPDATE session_variables SET variables = variables || $2 WHERE session_id = $1",
                &[&SESSION, &json!({(notification): now})],
            )
            .await
        })
        .await?;
        assert!(matches!(
            expire_unconfirmed_compact(&pool, SESSION, CONSUME, now + TimeDelta::minutes(21), None)
                .await?,
            CompactExpiry::Unchanged,
        ));
        pool.transaction(None, async |tx| {
            tx.execute(
                "UPDATE session_variables SET variables = variables - $2 WHERE session_id = $1",
                &[&SESSION, &notification],
            )
            .await
        })
        .await?;
        assert!(matches!(
            expire_unconfirmed_compact(&pool, SESSION, CONSUME, now + TimeDelta::minutes(21), None)
                .await?,
            CompactExpiry::Released,
        ));
        let state = row(&pool, SESSION).await?;
        assert_eq!(state["receipts"], 0);
        assert!(state["variables"].get(GATE).is_none());
        assert!(
            state["variables"]
                .get("handoff_compact_continue_pending")
                .is_none()
        );
        assert_eq!(
            state["variables"][FAILED]["handoff_record_id"],
            staged["id"]
        );
        Ok(())
    })
}

/// A rollout is evidence only for a row of this hub's own machine.
#[test]
fn another_machines_rollout_neither_recovers_nor_holds_an_attempt() -> Result<()> {
    use chrono::{TimeDelta, Utc};
    use gobby_sessions::handoff_dispatch::{
        ClaimSite, CompactExpiry, RecoveredCompact, claim_staged_compact,
        expire_unconfirmed_compact, fail_staged_compact, inspect_reclaimed_compact,
        prepare_compact_continuation,
    };
    use gobby_sessions::transcript_service::HubTranscripts;
    use gobby_sessions::transcripts::paths::TranscriptFolders;

    with_fixture("active", async |pool, url| {
        handoff_python::run(url, PYTHON_STAGE, &json!([CONSUME, false]))?;
        let claim = claim_staged_compact(&pool, SESSION, CONSUME, Uuid::new_v4(), ClaimSite::Stop)
            .await?
            .expect("staged attempt is claimed");
        assert!(prepare_compact_continuation(&pool, &claim).await?);
        let now = Utc::now();
        let home = tempfile::tempdir()?;
        let rollout = home.path().join(".codex/sessions/rollout.jsonl");
        std::fs::create_dir_all(rollout.parent().expect("rollout folder"))?;
        let metadata = json!({"type": "session_meta", "payload": {"id": "fixture-session"}});
        let boundary = json!({"type": "compacted", "timestamp": now.to_rfc3339(), "payload": {}});
        std::fs::write(&rollout, format!("{metadata}\n{boundary}\n"))?;
        pool.get()
            .await?
            .execute(
                "UPDATE sessions SET transcript_path = $2 WHERE id = $1",
                &[&SESSION, &rollout.to_str().expect("fixture path is UTF-8")],
            )
            .await?;
        let transcripts = |hub| HubTranscripts {
            hub,
            folders: TranscriptFolders::new(home.path(), None),
        };
        let (own, another) = (transcripts(MACHINE), transcripts(OTHER));

        let recovered = [
            inspect_reclaimed_compact(&pool, &claim, now, Some(&own)).await?,
            inspect_reclaimed_compact(&pool, &claim, now, Some(&another)).await?,
        ]
        .map(|outcome| matches!(outcome, RecoveredCompact::Boundary));
        assert!(fail_staged_compact(&pool, &claim, "compact_unconfirmed", "no boundary").await?);
        let late = now + TimeDelta::minutes(21);
        let released = [
            expire_unconfirmed_compact(&pool, SESSION, CONSUME, late, Some(&own)).await?,
            expire_unconfirmed_compact(&pool, SESSION, CONSUME, late, Some(&another)).await?,
        ]
        .map(|outcome| matches!(outcome, CompactExpiry::Released));
        assert_eq!(
            (recovered, released),
            ([true, false], [false, true]),
            "own hub, then another, for the recovered boundary and the released gate"
        );
        Ok(())
    })
}
