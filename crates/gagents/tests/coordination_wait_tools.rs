use std::time::Duration;

use anyhow::Result;
use chrono::{DateTime, TimeZone, Utc};
use gobby_agents::coordination_wait::tools::{cancel_coordination_wait, coordination_wait_payload};
use gobby_agents::coordination_wait::{
    CoordinationWait, CoordinationWaits, WaitCondition, WaitOutcome, WaitRequest,
};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Value, json};
use uuid::Uuid;

const WAITER: Uuid = Uuid::from_u128(1);
const OWNER: Uuid = Uuid::from_u128(2);
const MACHINE: Uuid = Uuid::from_u128(3);
const USER: Uuid = Uuid::from_u128(4);
const PROJECT: Uuid = Uuid::from_u128(5);

fn with_db(test: impl AsyncFnOnce(&Pool) -> Result<()>) -> Result<()> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let identity = schema_identity();
    let database = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?;
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-coordination-wait-tools-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?;
            pool.get()
                .await?
                .batch_execute(&format!(
                    "INSERT INTO users (id, email, name, password_hash)
                       VALUES ('{USER}', 'wait-tools@example.test', 'Fixture', 'fixture');
                     INSERT INTO machines (id, owner_user_id) VALUES ('{MACHINE}', '{USER}');
                     INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'wait-tools-fixture');
                     INSERT INTO sessions (id, external_id, machine_id, source, project_id, status) VALUES
                       ('{WAITER}', 'waiter', '{MACHINE}', 'codex', '{PROJECT}', 'active'),
                       ('{OWNER}', 'owner', '{MACHINE}', 'codex', '{PROJECT}', 'active');"
                ))
                .await?;
            test(&pool).await
        });
    database.teardown()?;
    result
}

fn keyed(key: &str) -> WaitRequest<'_> {
    WaitRequest {
        waiter: WAITER,
        owner: OWNER,
        condition: WaitCondition::Key(key),
        timeout_seconds: 900.0,
    }
}

fn at(micros: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 17, 10, 0, 0).unwrap()
        + chrono::Duration::microseconds(i64::from(micros))
}

fn refusal(error: &str) -> Value {
    json!({"success": false, "error": error})
}

#[test]
fn waiting_payload_matches_python_fields() {
    let wait = CoordinationWait {
        id: "wait-1".into(),
        outcome: WaitOutcome::Waiting,
        expires_at: at(120_000),
        matched_status: None,
        message_id: None,
        completed_at: None,
    };
    assert_eq!(
        coordination_wait_payload(OWNER, &wait),
        json!({
            "success": true,
            "wait_id": "wait-1",
            "owner_session_id": OWNER.to_string(),
            "outcome": "waiting",
            "completed": false,
            "notification_registered": true,
            "expires_at": "2026-12-17T10:00:00.120000+00:00",
            "matched_status": null,
            "message_id": null,
        })
    );
}

#[test]
fn terminal_payload_names_each_outcome_and_its_match() {
    let cases = [
        (WaitOutcome::Released, "released", None, Some("message-1")),
        (WaitOutcome::Replied, "replied", None, Some("message-2")),
        (
            WaitOutcome::StatusMatched,
            "status_matched",
            Some("idle"),
            None,
        ),
        (WaitOutcome::OwnerEnded, "owner_ended", None, None),
        (WaitOutcome::Cancelled, "cancelled", None, None),
        (WaitOutcome::Timeout, "timeout", None, None),
    ];
    for (outcome, name, matched_status, message_id) in cases {
        let wait = CoordinationWait {
            id: format!("wait-{name}"),
            outcome,
            expires_at: at(0),
            matched_status: matched_status.map(str::to_owned),
            message_id: message_id.map(str::to_owned),
            completed_at: Some(at(5)),
        };
        assert_eq!(
            coordination_wait_payload(OWNER, &wait),
            json!({
                "success": true,
                "wait_id": format!("wait-{name}"),
                "owner_session_id": OWNER.to_string(),
                "outcome": name,
                "completed": true,
                "notification_registered": false,
                "expires_at": "2026-12-17T10:00:00+00:00",
                "matched_status": matched_status,
                "message_id": message_id,
            }),
            "{name}"
        );
    }
}

#[test]
fn cancel_returns_the_payload_and_keeps_a_terminal_outcome() -> Result<()> {
    with_db(async |pool| {
        let registered = CoordinationWaits(pool).register(keyed("cancel-me")).await?;
        let expected = json!({
            "success": true,
            "wait_id": registered.id,
            "owner_session_id": OWNER.to_string(),
            "outcome": "cancelled",
            "completed": true,
            "notification_registered": false,
            "expires_at": coordination_wait_payload(OWNER, &registered)["expires_at"],
            "matched_status": null,
            "message_id": null,
        });
        let first = cancel_coordination_wait(pool, Some(WAITER), &registered.id).await?;
        assert_eq!(first, expected);
        let again = cancel_coordination_wait(pool, Some(WAITER), &registered.id).await?;
        assert_eq!(again, expected);
        Ok(())
    })
}

#[test]
fn cancel_refuses_without_a_session_or_ownership() -> Result<()> {
    with_db(async |pool| {
        let registered = CoordinationWaits(pool).register(keyed("not-yours")).await?;
        assert_eq!(
            cancel_coordination_wait(pool, None, &registered.id).await?,
            refusal("Cancellation requires an active session")
        );
        let not_owned = refusal("Coordination wait does not belong to this session");
        assert_eq!(
            cancel_coordination_wait(pool, Some(OWNER), &registered.id).await?,
            not_owned
        );
        assert_eq!(
            cancel_coordination_wait(pool, Some(WAITER), "unknown-wait").await?,
            not_owned
        );
        let still_waiting = CoordinationWaits(pool).register(keyed("not-yours")).await?;
        assert_eq!(
            (still_waiting.id, still_waiting.outcome),
            (registered.id, WaitOutcome::Waiting)
        );
        Ok(())
    })
}
