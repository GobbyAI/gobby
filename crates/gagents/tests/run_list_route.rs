//! `GET /api/agents/runs` against Python's `list_agent_runs` and `load_agent_runs`
//! (src/gobby/servers/routes/agents.py:641-711) and its list query
//! (src/gobby/storage/agents/_selectors.py:30-165, 209-226). These tests pin only the keys
//! they name; tests/run_list_parent.rs pins the listed nearest live parent.

use std::time::Duration;

use axum::{
    body::{Body, to_bytes},
    http::{Method, Request, Response, StatusCode},
};
use chrono::{DateTime, TimeZone, Utc};
use gobby_agents::{AGENTS, AgentsFamily, run_list_route::list_runs};
use gobby_core::{
    admission::Admission,
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    route_family::RouteFamily,
    schema::{SchemaRunner, schema_identity},
};
use gobby_test_support::{
    database::{RunDatabase, start_migrated_run_database},
    hub_guard::{check_test_hub, database_url_for_tests},
};
use serde_json::{Value, json};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const MACHINE: Uuid = Uuid::from_u128(1);
const OWNER: Uuid = Uuid::from_u128(2);
const PROJECT_P: Uuid = Uuid::from_u128(3);
const PROJECT_Q: Uuid = Uuid::from_u128(4);
/// The parent of `LIVE` and `DONE`, in `PROJECT_P`, with no counts of its own.
const PARENT_P: Uuid = Uuid::from_u128(10);
/// The parent of `QUEUED`, in `PROJECT_Q`, with 9 tool calls and 3 turns.
const PARENT_Q: Uuid = Uuid::from_u128(11);
/// `LIVE`'s child, with 7 tool calls, 4 turns, token usage and a branch.
const CHILD: Uuid = Uuid::from_u128(12);
/// Running with a child row, created last.
const LIVE: Uuid = Uuid::from_u128(100);
/// Succeeded with every listed column set, created second.
const DONE: Uuid = Uuid::from_u128(101);
/// Pending with no child and no stored counts, created first.
const QUEUED: Uuid = Uuid::from_u128(102);

fn at(minute: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 1, 12, minute, 0).unwrap()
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
                 VALUES ($1, 'run-list@example.invalid', 'run list', 'fixture')",
                &[&OWNER],
            )?;
            db.execute(
                "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
                &[&MACHINE, &OWNER],
            )?;
            db.execute(
                "INSERT INTO projects (id, name) VALUES ($1, 'run-list-p'), ($2, 'run-list-q')",
                &[&PROJECT_P, &PROJECT_Q],
            )?;
            let sessions: [(Uuid, Uuid, i32, i32); 3] = [
                (PARENT_P, PROJECT_P, 0, 0),
                (PARENT_Q, PROJECT_Q, 9, 3),
                (CHILD, PROJECT_P, 7, 4),
            ];
            for (id, project, tool_calls, turns) in sessions {
                db.execute(
                    "INSERT INTO sessions (id, external_id, machine_id, source, project_id,
                                           tool_call_count, turn_count)
                     VALUES ($1, $2, $3, 'test', $4, $5, $6)",
                    &[
                        &id,
                        &id.to_string(),
                        &MACHINE,
                        &project,
                        &tool_calls,
                        &turns,
                    ],
                )?;
            }
            db.execute(
                "UPDATE sessions SET usage_input_tokens = 11, usage_output_tokens = 12,
                        usage_cache_creation_tokens = 13, usage_cache_read_tokens = 14,
                        git_branch = 'feature/runs'
                 WHERE id = $1",
                &[&CHILD],
            )?;
            db.execute(
                "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                         provider, prompt, status, tool_calls_count, turns_used,
                                         created_at, updated_at)
                 VALUES ($1, $2, $3, $4, 'fixture', 'live-prompt', 'running', 1, 1, $5, $5)",
                &[&LIVE, &MACHINE, &PARENT_P, &CHILD, &at(3)],
            )?;
            db.execute(
                "INSERT INTO agent_runs (id, machine_id, parent_session_id, claimed_session_id,
                                         workflow_name, agent_name, provider, model, is_local,
                                         requested_reasoning_effort, effective_reasoning_effort,
                                         reasoning_required, reasoning_status, reasoning_message,
                                         status, prompt, result, error, tool_calls_count,
                                         turns_used, started_at, completed_at, created_at,
                                         updated_at, pid, timeout_seconds, terminal_reason,
                                         resume_metadata_json, capture_id, capture_revision,
                                         pending_terminal_action, pending_terminal_reason,
                                         termination_requested_at)
                 VALUES ($1, $2, $3, $3, 'done-workflow', 'done-agent', 'fixture',
                         'fixture-model', TRUE, 'high', 'medium', TRUE, 'applied', 'applied high',
                         'success', 'done-prompt', 'done-result', 'done-error', 5, 2, $4, $5, $4,
                         $5, 4242, 90.5, 'done', '{\"kept\": 1}'::jsonb, 'cap-1', 3, 'complete',
                         'wrap up', $6)",
                &[&DONE, &MACHINE, &PARENT_P, &at(2), &at(4), &at(3)],
            )?;
            db.execute(
                "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt,
                                         status, tool_calls_count, turns_used, created_at,
                                         updated_at)
                 VALUES ($1, $2, $3, 'fixture', 'queued-prompt', 'pending', NULL, NULL, $4, $4)",
                &[&QUEUED, &MACHINE, &PARENT_Q, &at(1)],
            )?;
            drop(db);
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-agents-run-list-test".into(),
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

    async fn get(&self, query: Option<&str>) -> TestResult<(StatusCode, Value)> {
        let home = tempfile::tempdir()?;
        read(list_runs(&self.pool, home.path(), query).await).await
    }

    /// The listed runs of a 200 answer, in order.
    async fn runs(&self, query: Option<&str>) -> TestResult<Vec<Value>> {
        let (status, body) = self.get(query).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        Ok(body["runs"].as_array().cloned().unwrap_or_default())
    }
}

async fn read(response: Response<Body>) -> TestResult<(StatusCode, Value)> {
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await?;
    Ok((status, serde_json::from_slice(&bytes)?))
}

fn ids(runs: &[Value]) -> Vec<String> {
    runs.iter()
        .map(|run| run["id"].as_str().unwrap_or_default().to_owned())
        .collect()
}

fn listed(runs: &[Uuid]) -> Vec<String> {
    runs.iter().map(Uuid::to_string).collect()
}

fn run(runs: &[Value], id: Uuid) -> &Value {
    let id = id.to_string();
    runs.iter()
        .find(|run| run["id"] == json!(id))
        .unwrap_or_else(|| panic!("run {id} is listed"))
}

#[tokio::test]
async fn the_list_answers_pythons_envelope_newest_first() -> TestResult {
    let fixture = Fixture::open().await?;
    let (status, body) = fixture.get(None).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], json!("success"));
    assert_eq!(body["count"], json!(3));
    let runs = body["runs"].as_array().cloned().unwrap_or_default();
    assert_eq!(ids(&runs), listed(&[LIVE, DONE, QUEUED]));
    Ok(())
}

#[tokio::test]
async fn a_listed_run_carries_its_stored_columns_and_never_its_detail_fields() -> TestResult {
    let fixture = Fixture::open().await?;
    let runs = fixture.runs(None).await?;
    let done = run(&runs, DONE);
    let expected = json!({
        "run_id": DONE,
        "id": DONE,
        "session_id": null,
        "machine_id": MACHINE,
        "child_session_id": null,
        "claimed_session_id": PARENT_P,
        "workflow_name": "done-workflow",
        "agent_name": "done-agent",
        "provider": "fixture",
        "model": "fixture-model",
        "is_local": true,
        "requested_reasoning_effort": "high",
        "effective_reasoning_effort": "medium",
        "reasoning_required": true,
        "reasoning_status": "applied",
        "reasoning_message": "applied high",
        "status": "success",
        "tool_calls_count": 5,
        "turns_used": 2,
        "started_at": "2026-01-01T12:02:00Z",
        "completed_at": "2026-01-01T12:04:00Z",
        "created_at": "2026-01-01T12:02:00Z",
        "updated_at": "2026-01-01T12:04:00Z",
        "task_id": null,
        "pid": 4242,
        "terminal_id": null,
        "worktree_id": null,
        "clone_id": null,
        "timeout_seconds": 90.5,
        "terminal_reason": "done",
        "capture_id": "cap-1",
        "capture_revision": 3,
        "pending_terminal_action": "complete",
        "pending_terminal_reason": "wrap up",
        "termination_requested_at": "2026-01-01T12:03:00Z",
    });
    for (key, value) in expected.as_object().into_iter().flatten() {
        assert_eq!(done.get(key), Some(value), "key {key}");
    }
    for key in ["prompt", "result", "error", "resume_metadata_json"] {
        assert_eq!(done.get(key), None, "key {key}");
    }
    // A REAL with no exact binary form lists as its stored decimal, as the run detail does.
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE agent_runs SET timeout_seconds = 0.1 WHERE id = $1",
            &[&DONE],
        )
        .await?;
    let runs = fixture.runs(None).await?;
    assert_eq!(run(&runs, DONE)["timeout_seconds"], json!(0.1));
    Ok(())
}

#[tokio::test]
async fn active_runs_count_live_from_the_child_then_the_parent() -> TestResult {
    let fixture = Fixture::open().await?;
    let runs = fixture.runs(None).await?;
    let counts = |id| {
        let listed = run(&runs, id);
        (
            listed["tool_calls_count"].clone(),
            listed["turns_used"].clone(),
        )
    };
    assert_eq!(counts(LIVE), (json!(7), json!(4)));
    assert_eq!(counts(QUEUED), (json!(9), json!(3)));
    assert_eq!(counts(DONE), (json!(5), json!(2)));
    Ok(())
}

#[tokio::test]
async fn a_run_with_a_child_row_carries_its_usage_and_branch() -> TestResult {
    let fixture = Fixture::open().await?;
    let runs = fixture.runs(None).await?;
    let live = run(&runs, LIVE);
    assert_eq!(live["session_id"], json!(CHILD));
    assert_eq!(live["usage_input_tokens"], json!(11));
    assert_eq!(live["usage_output_tokens"], json!(12));
    assert_eq!(live["usage_cache_creation_tokens"], json!(13));
    assert_eq!(live["usage_cache_read_tokens"], json!(14));
    assert_eq!(live["git_branch"], json!("feature/runs"));
    let done = run(&runs, DONE);
    for key in [
        "usage_input_tokens",
        "usage_output_tokens",
        "usage_cache_creation_tokens",
        "usage_cache_read_tokens",
        "git_branch",
    ] {
        assert_eq!(done.get(key), None, "key {key}");
    }
    Ok(())
}

#[tokio::test]
async fn the_status_filter_matches_stored_text_and_an_unknown_status_lists_nothing() -> TestResult {
    let fixture = Fixture::open().await?;
    assert_eq!(
        ids(&fixture.runs(Some("status=success")).await?),
        listed(&[DONE])
    );
    assert_eq!(
        ids(&fixture.runs(Some("status=")).await?),
        listed(&[LIVE, DONE, QUEUED])
    );
    let (status, body) = fixture.get(Some("status=no-such-status")).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"status": "success", "runs": [], "count": 0}));
    Ok(())
}

#[tokio::test]
async fn the_project_filter_follows_the_parent_session() -> TestResult {
    let fixture = Fixture::open().await?;
    let query = format!("project_id={PROJECT_Q}");
    assert_eq!(ids(&fixture.runs(Some(&query)).await?), listed(&[QUEUED]));
    let query = format!("project_id={PROJECT_P}");
    assert_eq!(
        ids(&fixture.runs(Some(&query)).await?),
        listed(&[LIVE, DONE])
    );
    assert_eq!(
        ids(&fixture.runs(Some("project_id=")).await?),
        listed(&[LIVE, DONE, QUEUED])
    );
    Ok(())
}

#[tokio::test]
async fn the_parent_session_filter_applies_before_the_limit() -> TestResult {
    let fixture = Fixture::open().await?;
    let query = format!("session_id={PARENT_Q}&status=pending&limit=1");
    assert_eq!(ids(&fixture.runs(Some(&query)).await?), listed(&[QUEUED]));

    // The other project's pending run is older than both runs in this project.
    // Select it even without a status filter to prove filtering happens before the limit.
    let query = format!("session_id={PARENT_Q}&limit=1");
    assert_eq!(ids(&fixture.runs(Some(&query)).await?), listed(&[QUEUED]));
    let query = format!("session_id={PARENT_Q}&status=running&limit=1");
    assert!(fixture.runs(Some(&query)).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn the_parent_session_filter_preserves_project_scope_and_ignores_child_links() -> TestResult {
    let fixture = Fixture::open().await?;
    let query = format!("project_id={PROJECT_P}&session_id={PARENT_Q}");
    assert!(fixture.runs(Some(&query)).await?.is_empty());
    let query = format!("project_id={PROJECT_P}&session_id={CHILD}");
    assert!(fixture.runs(Some(&query)).await?.is_empty());
    let query = format!("project_id={PROJECT_P}&session_id={PARENT_P}");
    assert_eq!(
        ids(&fixture.runs(Some(&query)).await?),
        listed(&[LIVE, DONE])
    );
    Ok(())
}

#[tokio::test]
async fn the_limit_caps_the_list() -> TestResult {
    let fixture = Fixture::open().await?;
    assert_eq!(
        ids(&fixture.runs(Some("limit=2")).await?),
        listed(&[LIVE, DONE])
    );
    assert_eq!(
        ids(&fixture.runs(Some("limit=200")).await?),
        listed(&[LIVE, DONE, QUEUED])
    );
    Ok(())
}

/// Python's FastAPI answers 422; native routes answer `Validation` as 400 under the waiver
/// in docs/contracts/parity-waivers.json.
#[tokio::test]
async fn a_limit_outside_one_to_two_hundred_is_refused() -> TestResult {
    let fixture = Fixture::open().await?;
    for query in ["limit=0", "limit=201", "limit=-1", "limit=two"] {
        let (status, body) = fixture.get(Some(query)).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {body}");
        assert!(body["detail"].is_string(), "{query}: {body}");
    }
    Ok(())
}

#[tokio::test]
async fn a_project_id_that_is_not_a_uuid_is_refused() -> TestResult {
    let fixture = Fixture::open().await?;
    let (status, body) = fixture.get(Some("project_id=not-a-project")).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["detail"].is_string(), "{body}");
    Ok(())
}

#[test]
fn the_agents_family_claims_get_on_the_run_and_running_lists_only() {
    let claims = <AgentsFamily as RouteFamily<()>>::route_claims(&AGENTS);
    let claimed = |method: &Method, path: &str| {
        claims
            .iter()
            .any(|claim| claim.matches(method, path, false))
    };
    assert!(claimed(&Method::GET, "/api/agents/runs"));
    assert!(!claimed(&Method::POST, "/api/agents/runs"));
    assert!(!claimed(&Method::GET, "/api/agents/runs/one"));
    assert!(claimed(&Method::GET, "/api/agents/running"));
    assert!(!claimed(&Method::POST, "/api/agents/running"));
    assert!(!claimed(&Method::GET, "/api/agents/running/one"));
}

#[tokio::test]
async fn an_unauthenticated_list_request_is_refused() -> TestResult {
    let mut request = Request::builder()
        .method(Method::GET)
        .uri("/api/agents/runs")
        .body(Body::empty())?;
    request.extensions_mut().insert(Admission::Unauthenticated);
    let response = <AgentsFamily as RouteFamily<()>>::serve_claim(
        &AGENTS,
        &(),
        ([127, 0, 0, 1], 4100).into(),
        request,
    )
    .await
    .expect_err("the native run list answers directly");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    Ok(())
}
