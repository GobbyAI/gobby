//! The liveness keys of `GET /api/agents/runs` against Python's `liveness_from_row`
//! (src/gobby/storage/agents/_liveness.py:29-73), which `AgentRunListRow.from_row` spreads
//! into every listed run (src/gobby/storage/agents/_models.py:283-291), over the list
//! query's child, attention, coordination and subscription joins
//! (src/gobby/storage/agents/_selectors.py:130-157).

use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Response, StatusCode};
use chrono::{DateTime, SecondsFormat, TimeZone, Utc};
use gobby_agents::run_list_route::list_runs;
use gobby_core::{
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    schema::{SchemaRunner, schema_identity},
};
use gobby_test_support::{
    database::{RunDatabase, start_migrated_run_database},
    hub_guard::{check_test_hub, database_url_for_tests},
};
use serde_json::{Value, json};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
/// A fixture run: id, parent, child, status and completion time.
type RunRow = (
    Uuid,
    Uuid,
    Option<Uuid>,
    &'static str,
    Option<DateTime<Utc>>,
);

const MACHINE: Uuid = Uuid::from_u128(1);
const OWNER: Uuid = Uuid::from_u128(2);
const PROJECT: Uuid = Uuid::from_u128(3);
/// The parent session of every asserted run.
const PARENT: Uuid = Uuid::from_u128(10);
/// The parent of `AWAITED`, whose child is `PARENT`.
const GRANDPARENT: Uuid = Uuid::from_u128(11);
/// A completed session that still owns a waiting coordination row.
const ENDED_OWNER: Uuid = Uuid::from_u128(12);
const CHILD_INPUT: Uuid = Uuid::from_u128(20);
const CHILD_ENDED_WAIT: Uuid = Uuid::from_u128(21);
const CHILD_AGENT: Uuid = Uuid::from_u128(22);
const CHILD_CLAMP: Uuid = Uuid::from_u128(23);
const CHILD_TOOL: Uuid = Uuid::from_u128(24);
const CHILD_STALE_TOOL: Uuid = Uuid::from_u128(25);
const CHILD_COORDINATION: Uuid = Uuid::from_u128(26);

/// Running with no child session, started long ago.
const NO_CHILD: Uuid = Uuid::from_u128(100);
/// Running; its child holds an input wait and a live coordination wait on the parent.
const INPUT: Uuid = Uuid::from_u128(101);
/// Running; its child's only coordination wait is owned by an ended session.
const ENDED_WAIT: Uuid = Uuid::from_u128(102);
/// Running; its child subscribes to `AWAITED`, the active run whose child is the parent.
const AGENT: Uuid = Uuid::from_u128(103);
/// Succeeded at minute 20; its child was active again at minute 30.
const CLAMP: Uuid = Uuid::from_u128(104);
/// Running; its child has a tool open since a minute ago.
const TOOL: Uuid = Uuid::from_u128(105);
/// Running; its child has a tool open since minute 5, past the open-tool trust window.
const STALE_TOOL: Uuid = Uuid::from_u128(106);
/// Running under `GRANDPARENT` with `PARENT` as its child.
const AWAITED: Uuid = Uuid::from_u128(107);
/// Running; its child's only wait is a live coordination wait owned by `GRANDPARENT`.
const COORDINATION: Uuid = Uuid::from_u128(108);

/// Python's stall threshold (_liveness.py:14).
const STALL_SECONDS: f64 = 600.0;

fn at(minute: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 1, 12, minute, 0).unwrap()
}

/// A stored turn lifecycle payload as the attention row carries it.
fn lifecycle(waits: Value, open_tools: Value) -> Value {
    json!({
        "turn_lifecycle": {
            "generation": 1,
            "turn_state": "open",
            "outstanding_wait_tokens": waits,
            "open_tools": open_tools,
        }
    })
}

struct Fixture {
    pool: Pool,
    _database: RunDatabase,
}

impl Fixture {
    async fn open() -> TestResult<Self> {
        let url = database_url_for_tests()?;
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
        tokio::task::spawn_blocking(move || -> TestResult<Self> {
            let identity = schema_identity();
            let database = start_migrated_run_database(
                &guard,
                identity.runner_protocol_version,
                &identity.root_hash,
                |url| {
                    let mut db = connect_readwrite_without_grant(url)?;
                    SchemaRunner::new(&mut db, "public")?.apply()?;
                    Ok(())
                },
            )?;
            let mut db = connect_readwrite_without_grant(database.url())?;
            db.execute(
                "INSERT INTO users (id, email, name, password_hash)
                 VALUES ($1, 'run-liveness@example.invalid', 'run liveness', 'fixture')",
                &[&OWNER],
            )?;
            db.execute(
                "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
                &[&MACHINE, &OWNER],
            )?;
            db.execute(
                "INSERT INTO projects (id, name) VALUES ($1, 'run-liveness')",
                &[&PROJECT],
            )?;
            let sessions: [(Uuid, &str, DateTime<Utc>); 10] = [
                (PARENT, "active", at(5)),
                (GRANDPARENT, "active", at(5)),
                (ENDED_OWNER, "completed", at(5)),
                (CHILD_INPUT, "active", at(5)),
                (CHILD_ENDED_WAIT, "active", at(5)),
                (CHILD_AGENT, "active", at(5)),
                (CHILD_CLAMP, "active", at(30)),
                (CHILD_TOOL, "active", at(5)),
                (CHILD_STALE_TOOL, "active", at(5)),
                (CHILD_COORDINATION, "active", at(5)),
            ];
            for (id, status, activity) in sessions {
                db.execute(
                    "INSERT INTO sessions (id, external_id, machine_id, source, project_id,
                                           status, last_activity)
                     VALUES ($1, $2, $3, 'test', $4, $5, $6)",
                    &[&id, &id.to_string(), &MACHINE, &PROJECT, &status, &activity],
                )?;
            }
            let runs: [RunRow; 9] = [
                (NO_CHILD, PARENT, None, "running", None),
                (INPUT, PARENT, Some(CHILD_INPUT), "running", None),
                (ENDED_WAIT, PARENT, Some(CHILD_ENDED_WAIT), "running", None),
                (AGENT, PARENT, Some(CHILD_AGENT), "running", None),
                (CLAMP, PARENT, Some(CHILD_CLAMP), "success", Some(at(20))),
                (TOOL, PARENT, Some(CHILD_TOOL), "running", None),
                (STALE_TOOL, PARENT, Some(CHILD_STALE_TOOL), "running", None),
                (AWAITED, GRANDPARENT, Some(PARENT), "running", None),
                (
                    COORDINATION,
                    PARENT,
                    Some(CHILD_COORDINATION),
                    "running",
                    None,
                ),
            ];
            for (id, parent, child, status, completed) in runs {
                db.execute(
                    "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                             provider, prompt, status, started_at, completed_at,
                                             created_at, updated_at)
                     VALUES ($1, $2, $3, $4, 'fixture', 'liveness-prompt', $5, $6, $7, $6, $6)",
                    &[&id, &MACHINE, &parent, &child, &status, &at(0), &completed],
                )?;
            }
            let recent = (Utc::now() - chrono::Duration::seconds(60))
                .to_rfc3339_opts(SecondsFormat::Micros, false);
            let stale = at(5).to_rfc3339_opts(SecondsFormat::Micros, false);
            let payloads: [(Uuid, Value); 3] = [
                (
                    CHILD_INPUT,
                    lifecycle(json!([{"token": "input-1", "kind": "input"}]), json!([])),
                ),
                (
                    CHILD_TOOL,
                    lifecycle(json!([]), json!([["tool-1", recent]])),
                ),
                (
                    CHILD_STALE_TOOL,
                    lifecycle(json!([]), json!([["tool-1", stale]])),
                ),
            ];
            for (session, payload) in payloads {
                db.execute(
                    "INSERT INTO attention_states (entry_id, session_id, attention_id, payload)
                     VALUES ('session:' || $1::text, $1::text, 'fixture', $2::text::jsonb)",
                    &[&session.to_string(), &payload.to_string()],
                )?;
            }
            let waits: [(&str, Uuid, Uuid); 3] = [
                ("wait-input", CHILD_INPUT, PARENT),
                ("wait-ended", CHILD_ENDED_WAIT, ENDED_OWNER),
                ("wait-coordination", CHILD_COORDINATION, GRANDPARENT),
            ];
            for (id, waiter, owner) in waits {
                db.execute(
                    "INSERT INTO coordination_waits (id, waiter_session_id, owner_session_id,
                                                     condition_key, coordination_key, expires_at)
                     VALUES ($1, $2, $3, 'key', 'key', clock_timestamp() + interval '1 hour')",
                    &[&id, &waiter, &owner],
                )?;
            }
            db.execute(
                "INSERT INTO completion_subscribers (completion_id, session_id) VALUES ($1, $2)",
                &[&AWAITED, &CHILD_AGENT],
            )?;
            drop(db);
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-agents-run-liveness-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?;
            Ok(Self {
                pool,
                _database: database,
            })
        })
        .await?
    }

    /// The listed run `id`, from a 200 answer.
    async fn run(&self, id: Uuid) -> TestResult<Value> {
        let home = tempfile::tempdir()?;
        let (status, body) = read(list_runs(&self.pool, home.path(), None).await).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        let id = id.to_string();
        let runs = body["runs"].as_array().cloned().unwrap_or_default();
        Ok(runs
            .into_iter()
            .find(|run| run["id"] == json!(id))
            .unwrap_or_else(|| panic!("run {id} is listed")))
    }
}

async fn read(response: Response<Body>) -> TestResult<(StatusCode, Value)> {
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await?;
    Ok((status, serde_json::from_slice(&bytes)?))
}

/// The run's liveness keys other than the progress age, which follows the wall clock.
/// Python renders `last_progress_at` with `isoformat()` before the response encoder runs
/// (_models.py:290), so it carries `+00:00` where the row's stored timestamps carry `Z`.
fn liveness(run: &Value) -> Value {
    json!({
        "child_status": run["child_status"],
        "wait_kind": run["wait_kind"],
        "blocked_on_parent": run["blocked_on_parent"],
        "last_progress_at": run["last_progress_at"],
        "stall_suspected": run["stall_suspected"],
    })
}

fn age(run: &Value) -> f64 {
    run["progress_age_seconds"]
        .as_f64()
        .unwrap_or_else(|| panic!("progress_age_seconds is a number: {run}"))
}

#[tokio::test]
async fn a_run_without_a_child_reports_progress_from_its_start_and_stalls_when_idle() -> TestResult
{
    let run = Fixture::open().await?.run(NO_CHILD).await?;
    assert_eq!(
        liveness(&run),
        json!({
            "child_status": null,
            "wait_kind": null,
            "blocked_on_parent": null,
            "last_progress_at": "2026-01-01T12:00:00+00:00",
            "stall_suspected": true,
        })
    );
    assert!(age(&run) >= STALL_SECONDS, "{run}");
    Ok(())
}

#[tokio::test]
async fn an_input_wait_outranks_a_coordination_wait_that_still_blocks_on_the_parent() -> TestResult
{
    let run = Fixture::open().await?.run(INPUT).await?;
    assert_eq!(
        liveness(&run),
        json!({
            "child_status": "active",
            "wait_kind": "input",
            "blocked_on_parent": true,
            "last_progress_at": "2026-01-01T12:05:00+00:00",
            "stall_suspected": false,
        })
    );
    assert!(age(&run) >= STALL_SECONDS, "{run}");
    Ok(())
}

#[tokio::test]
async fn a_wait_on_an_ended_owner_neither_blocks_nor_hides_a_stall() -> TestResult {
    let run = Fixture::open().await?.run(ENDED_WAIT).await?;
    assert_eq!(
        liveness(&run),
        json!({
            "child_status": "active",
            "wait_kind": null,
            "blocked_on_parent": false,
            "last_progress_at": "2026-01-01T12:05:00+00:00",
            "stall_suspected": true,
        })
    );
    Ok(())
}

#[tokio::test]
async fn a_live_coordination_wait_on_another_owner_is_a_coordination_wait_off_the_parent()
-> TestResult {
    let run = Fixture::open().await?.run(COORDINATION).await?;
    assert_eq!(
        liveness(&run),
        json!({
            "child_status": "active",
            "wait_kind": "coordination",
            "blocked_on_parent": false,
            "last_progress_at": "2026-01-01T12:05:00+00:00",
            "stall_suspected": false,
        })
    );
    Ok(())
}

#[tokio::test]
async fn a_subscription_to_the_parents_active_run_is_an_agent_wait_on_the_parent() -> TestResult {
    let run = Fixture::open().await?.run(AGENT).await?;
    assert_eq!(
        liveness(&run),
        json!({
            "child_status": "active",
            "wait_kind": "agent",
            "blocked_on_parent": true,
            "last_progress_at": "2026-01-01T12:05:00+00:00",
            "stall_suspected": false,
        })
    );
    Ok(())
}

#[tokio::test]
async fn a_finished_runs_progress_stops_at_its_completion() -> TestResult {
    let run = Fixture::open().await?.run(CLAMP).await?;
    assert_eq!(
        liveness(&run),
        json!({
            "child_status": "active",
            "wait_kind": null,
            "blocked_on_parent": false,
            "last_progress_at": "2026-01-01T12:20:00+00:00",
            "stall_suspected": false,
        })
    );
    Ok(())
}

#[tokio::test]
async fn a_recent_open_tool_hides_a_stall_and_a_stale_one_does_not() -> TestResult {
    let fixture = Fixture::open().await?;
    let recent = fixture.run(TOOL).await?;
    let stale = fixture.run(STALE_TOOL).await?;
    assert_eq!(recent["wait_kind"], Value::Null, "{recent}");
    assert_eq!(recent["stall_suspected"], json!(false), "{recent}");
    assert!(age(&recent) >= STALL_SECONDS, "{recent}");
    assert_eq!(stale["stall_suspected"], json!(true), "{stale}");
    Ok(())
}
