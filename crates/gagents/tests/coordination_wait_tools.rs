use std::time::Duration;

use anyhow::Result;
use chrono::{DateTime, TimeZone, Utc};
use gobby_agents::coordination_wait::tools::{
    WaitArguments, WaitCaller, cancel_coordination_wait, coordination_wait_payload,
    wait_for_coordination,
};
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
const CHILD: Uuid = Uuid::from_u128(6);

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

fn caller(session: Uuid) -> WaitCaller<'static> {
    WaitCaller {
        session,
        project: Some(PROJECT),
        headless_provider: None,
    }
}

fn on_owner() -> WaitArguments {
    WaitArguments {
        owner_session: Some(OWNER.to_string()),
        ..WaitArguments::default()
    }
}

fn key(key: &str) -> Option<String> {
    Some(key.to_owned())
}

async fn wait(pool: &Pool, session: Uuid, arguments: WaitArguments) -> Result<Value> {
    Ok(wait_for_coordination(pool, Some(caller(session)), arguments).await?)
}

fn keys(value: &Value) -> Vec<&str> {
    let mut keys: Vec<&str> = value
        .as_object()
        .map(|object| object.keys().map(String::as_str).collect())
        .unwrap_or_default();
    keys.sort_unstable();
    keys
}

#[test]
fn wait_refuses_without_a_session_and_for_a_headless_run_first() -> Result<()> {
    with_db(async |pool| {
        assert_eq!(
            wait_for_coordination(pool, None, on_owner()).await?,
            refusal("Coordination waits require active session services")
        );
        let headless = WaitCaller {
            headless_provider: Some("codex"),
            ..caller(WAITER)
        };
        // No condition is given: the headless refusal comes before argument checks.
        assert_eq!(
            wait_for_coordination(pool, Some(headless), on_owner()).await?,
            json!({
                "success": false,
                "error": "wait_for_coordination ends the turn to wait, and this codex agent run \
                          is headless: the CLI exits when the turn yields, so the wake payload \
                          would have no process to resume.",
                "error_code": "headless_agent_run",
                "retry_guidance": "Do not call a wait_for_* tool again in this run. Send the \
                                   other session a durable message with \
                                   gobby-agents:send_message, keep working in this turn, and \
                                   read any reply from a later tool result.",
            })
        );
        Ok(())
    })
}

#[test]
fn wait_returns_the_brief_projection_or_the_full_payload() -> Result<()> {
    with_db(async |pool| {
        let keyed = || WaitArguments {
            coordination_key: key("brief-key"),
            ..on_owner()
        };
        let brief = wait(pool, WAITER, keyed()).await?;
        assert_eq!(keys(&brief), ["expires_at", "outcome", "wait_id"]);
        assert_eq!(brief["outcome"], "waiting");
        let full = wait(
            pool,
            WAITER,
            WaitArguments {
                brief: false,
                ..keyed()
            },
        )
        .await?;
        assert_eq!(
            full,
            json!({
                "success": true,
                "wait_id": brief["wait_id"],
                "owner_session_id": OWNER.to_string(),
                "outcome": "waiting",
                "completed": false,
                "notification_registered": true,
                "expires_at": brief["expires_at"],
                "matched_status": null,
                "message_id": null,
            })
        );
        let matched = wait(
            pool,
            WAITER,
            WaitArguments {
                statuses: Some(vec!["active".into()]),
                ..on_owner()
            },
        )
        .await?;
        assert_eq!(
            keys(&matched),
            ["expires_at", "matched_status", "outcome", "wait_id"]
        );
        assert_eq!(
            (&matched["outcome"], &matched["matched_status"]),
            (&json!("status_matched"), &json!("active"))
        );
        Ok(())
    })
}

#[test]
fn wait_resolves_the_owner_like_python() -> Result<()> {
    with_db(async |pool| {
        pool.get()
            .await?
            .batch_execute(&format!(
                "INSERT INTO sessions
                   (id, external_id, machine_id, source, project_id, status, parent_session_id)
                 VALUES ('{CHILD}', 'child', '{MACHINE}', 'codex', '{PROJECT}', 'active',
                         '{OWNER}');"
            ))
            .await?;
        let keyed = WaitArguments {
            coordination_key: key("owner-key"),
            ..WaitArguments::default()
        };
        assert_eq!(
            wait(pool, WAITER, keyed.clone()).await?,
            refusal("owner_session is required")
        );
        assert_eq!(
            wait(
                pool,
                WAITER,
                WaitArguments {
                    owner_session: key("nope"),
                    ..keyed.clone()
                }
            )
            .await?,
            refusal("Session 'nope' not found")
        );
        let reply = WaitArguments {
            reply: true,
            brief: false,
            ..WaitArguments::default()
        };
        assert_eq!(
            wait(pool, WAITER, reply.clone()).await?,
            refusal("This session has no parent to reply; name owner_session instead")
        );
        let replied = wait(pool, CHILD, reply).await?;
        assert_eq!(
            (&replied["owner_session_id"], &replied["outcome"]),
            (&json!(OWNER.to_string()), &json!("waiting"))
        );
        let background = WaitArguments {
            background_task_id: key("provider-task-1"),
            brief: false,
            ..WaitArguments::default()
        };
        assert_eq!(
            wait(
                pool,
                WAITER,
                WaitArguments {
                    owner_session: Some(OWNER.to_string()),
                    ..background.clone()
                }
            )
            .await?,
            refusal("Omit owner_session with background_task_id: you own it")
        );
        let own = wait(pool, WAITER, background).await?;
        assert_eq!(
            (&own["owner_session_id"], &own["outcome"]),
            (&json!(WAITER.to_string()), &json!("waiting"))
        );
        Ok(())
    })
}

#[test]
fn wait_refuses_conditions_with_python_texts_in_python_order() -> Result<()> {
    with_db(async |pool| {
        let exactly_one = refusal(
            "Provide exactly one of coordination_key, statuses, reply, or background_task_id",
        );
        let statuses = refusal("statuses must be a nonempty set of canonical session statuses");
        let key_text = refusal("coordination_key must contain 1–256 characters");
        let timeout = refusal("timeout must be greater than zero and at most 3600 seconds");
        let cases = [
            (on_owner(), exactly_one.clone()),
            (
                WaitArguments {
                    coordination_key: key("both"),
                    reply: true,
                    ..on_owner()
                },
                exactly_one,
            ),
            (
                WaitArguments {
                    statuses: Some(Vec::new()),
                    ..on_owner()
                },
                statuses.clone(),
            ),
            (
                WaitArguments {
                    statuses: Some(vec!["bogus".into()]),
                    ..on_owner()
                },
                statuses,
            ),
            // The condition is checked before the timeout, as Python does.
            (
                WaitArguments {
                    coordination_key: key("   "),
                    timeout: 0.0,
                    ..on_owner()
                },
                key_text.clone(),
            ),
            (
                WaitArguments {
                    coordination_key: Some("k".repeat(257)),
                    ..on_owner()
                },
                key_text.clone(),
            ),
            (
                WaitArguments {
                    background_task_id: key("  "),
                    ..WaitArguments::default()
                },
                refusal("background_task_id must contain 1–256 characters"),
            ),
            (
                WaitArguments {
                    coordination_key: key("late"),
                    timeout: 0.0,
                    ..on_owner()
                },
                timeout.clone(),
            ),
            (
                WaitArguments {
                    coordination_key: key("late"),
                    timeout: 3600.5,
                    ..on_owner()
                },
                timeout,
            ),
            (
                WaitArguments {
                    owner_session: Some(WAITER.to_string()),
                    coordination_key: key("self"),
                    ..WaitArguments::default()
                },
                refusal("The coordination owner must be another session"),
            ),
            // The condition is checked before the owner, as Python does.
            (
                WaitArguments {
                    owner_session: Some(WAITER.to_string()),
                    coordination_key: key(""),
                    ..WaitArguments::default()
                },
                key_text,
            ),
        ];
        for (arguments, expected) in cases {
            let label = format!("{arguments:?}");
            assert_eq!(wait(pool, WAITER, arguments).await?, expected, "{label}");
        }
        Ok(())
    })
}
