//! `GET /api/agents/running` against Python's `list_running_agents`
//! (src/gobby/servers/routes/agents.py:621-639): every machine's queued, pending and running
//! runs (`list_active_global`, src/gobby/storage/agents/_queries.py:433-458, 514-527), oldest
//! start first with unstarted runs last, at most 100, each projected through
//! `AgentRun.to_list_dict` (src/gobby/storage/agents/_models.py:192-247) with its stored parent
//! and its detail `sandbox` record (src/gobby/storage/agents/_sandbox_records.py:72-127).
//! Every request goes through the agents family, so its dispatch is under test too.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use axum::{
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode},
};
use chrono::{DateTime, TimeZone, Utc};
use gobby_agents::AgentsFamily;
use gobby_core::{
    admission::{Admission, AgentClaims, Caller, Confinement},
    family::{ConfigEpoch, ContextParts, FamilyContext, config_channel},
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
use tempfile::TempDir;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const OWNER: Uuid = Uuid::from_u128(1);
const MACHINE_A: Uuid = Uuid::from_u128(2);
const MACHINE_B: Uuid = Uuid::from_u128(3);
const PROJECT: Uuid = Uuid::from_u128(4);
/// A live session: the parent of `DEAD` and of most runs.
const PARENT: Uuid = Uuid::from_u128(10);
/// A deleted session under `PARENT`: `LATE`'s stored parent, listed as stored.
const DEAD: Uuid = Uuid::from_u128(11);

/// Running on machine A, started at minute 1; its id sorts before `TIED`'s.
const FIRST: Uuid = Uuid::from_u128(100);
/// Pending on machine B, started at minute 1 like `FIRST`.
const TIED: Uuid = Uuid::from_u128(101);
/// Running on machine A, started at minute 3, under `DEAD`, with every detail column set.
const LATE: Uuid = Uuid::from_u128(102);
/// Queued on machine B, never started, with stored resume metadata that is not an object.
const UNSTARTED: Uuid = Uuid::from_u128(103);
/// Terminal runs started before every active one.
const TERMINAL: [(Uuid, &str); 3] = [
    (Uuid::from_u128(200), "success"),
    (Uuid::from_u128(201), "error"),
    (Uuid::from_u128(202), "cancelled"),
];
/// One active run the fixture stores: id, machine, stored parent, status, start and resume
/// metadata.
type FixtureRun = (
    Uuid,
    Uuid,
    Uuid,
    &'static str,
    Option<DateTime<Utc>>,
    Option<Value>,
);

/// The first id of the extra running runs `Fixture::open` adds.
const EXTRA_BASE: u128 = 1_000;

fn at(minute: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 1, 12, minute, 0).unwrap()
}

/// The keys `AgentRun._projection(include_sandbox_events=False)` writes, liveness included.
const PROJECTED_KEYS: [&str; 48] = [
    "child_status",
    "wait_kind",
    "blocked_on_parent",
    "last_progress_at",
    "progress_age_seconds",
    "stall_suspected",
    "run_id",
    "id",
    "session_id",
    "parent_session_id",
    "machine_id",
    "child_session_id",
    "claimed_session_id",
    "workflow_name",
    "agent_name",
    "provider",
    "model",
    "is_local",
    "requested_reasoning_effort",
    "effective_reasoning_effort",
    "reasoning_required",
    "reasoning_status",
    "reasoning_message",
    "status",
    "prompt",
    "result",
    "error",
    "tool_calls_count",
    "turns_used",
    "started_at",
    "completed_at",
    "created_at",
    "updated_at",
    "task_id",
    "pid",
    "terminal_id",
    "worktree_id",
    "clone_id",
    "timeout_seconds",
    "continuation_prompt",
    "terminal_reason",
    "resume_metadata_json",
    "capture_id",
    "capture_revision",
    "pending_terminal_action",
    "pending_terminal_reason",
    "termination_requested_at",
    "sandbox",
];

struct Fixture {
    family: AgentsFamily,
    pool: Arc<Pool>,
    /// The daemon home the family serves under; the sandbox logs live beneath it.
    home: TempDir,
    _database: RunDatabase,
}

impl Fixture {
    /// The fixture's runs plus `extra` running runs on machine A, all started at minute 30.
    async fn open(extra: usize) -> TestResult<Self> {
        let url = database_url_for_tests()?;
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
        let home = tempfile::tempdir()?;
        let late_sandbox = sandbox_files(home.path())?;
        let (database, pool) = tokio::task::spawn_blocking(move || -> TestResult<_> {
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
                 VALUES ($1, 'running-route@example.invalid', 'running route', 'fixture')",
                &[&OWNER],
            )?;
            db.execute(
                "INSERT INTO machines (id, owner_user_id) VALUES ($1, $3), ($2, $3)",
                &[&MACHINE_A, &MACHINE_B, &OWNER],
            )?;
            db.execute(
                "INSERT INTO projects (id, name) VALUES ($1, 'running-route')",
                &[&PROJECT],
            )?;
            for (id, status, parent) in [(PARENT, "active", None), (DEAD, "deleted", Some(PARENT))]
            {
                db.execute(
                    "INSERT INTO sessions (id, external_id, machine_id, source, project_id,
                                           status, parent_session_id)
                     VALUES ($1, $2, $3, 'test', $4, $5, $6)",
                    &[&id, &id.to_string(), &MACHINE_A, &PROJECT, &status, &parent],
                )?;
            }
            let insert = "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider,
                                                  prompt, status, started_at, created_at,
                                                  updated_at, resume_metadata_json)
                          VALUES ($1, $2, $3, 'fixture', 'running-prompt', $4, $5, $6, $6, $7)";
            let runs: [FixtureRun; 4] = [
                (FIRST, MACHINE_A, PARENT, "running", Some(at(1)), None),
                (TIED, MACHINE_B, PARENT, "pending", Some(at(1)), None),
                (
                    LATE,
                    MACHINE_A,
                    DEAD,
                    "running",
                    Some(at(3)),
                    Some(late_sandbox),
                ),
                (
                    UNSTARTED,
                    MACHINE_B,
                    PARENT,
                    "queued",
                    None,
                    Some(json!([1])),
                ),
            ];
            for (id, machine, parent, status, started, metadata) in runs {
                db.execute(
                    insert,
                    &[&id, &machine, &parent, &status, &started, &at(0), &metadata],
                )?;
            }
            let none: Option<Value> = None;
            for (id, status) in TERMINAL {
                db.execute(
                    insert,
                    &[
                        &id,
                        &MACHINE_A,
                        &PARENT,
                        &status,
                        &Some(at(0)),
                        &at(0),
                        &none,
                    ],
                )?;
            }
            for offset in 0..extra {
                let id = Uuid::from_u128(EXTRA_BASE + offset as u128);
                db.execute(
                    insert,
                    &[
                        &id,
                        &MACHINE_A,
                        &PARENT,
                        &"running",
                        &Some(at(30)),
                        &at(0),
                        &none,
                    ],
                )?;
            }
            db.execute(
                "UPDATE agent_runs
                 SET result = 'late-result', error = 'late-error',
                     continuation_prompt = 'late-continuation'
                 WHERE id = $1",
                &[&LATE],
            )?;
            drop(db);
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-agents-running-route-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?;
            Ok((database, pool))
        })
        .await??;
        let family = AgentsFamily::new();
        let pool = Arc::new(pool);
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let context = FamilyContext::new(ContextParts {
            publisher: FamilyContext::unconfigured().publisher(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(Arc::clone(&pool)),
            config,
            home: home.path().to_path_buf(),
            degraded: Default::default(),
            config_publisher,
            startup: None,
            extensions: Default::default(),
        });
        let started = <AgentsFamily as RouteFamily<()>>::start(&family, &context).await;
        assert!(started.is_ok(), "the agents family starts");
        Ok(Self {
            family,
            pool,
            home,
            _database: database,
        })
    }

    /// The family's answer to an admitted `GET` of `path`.
    async fn get(&self, path: &str) -> TestResult<(StatusCode, Value)> {
        self.get_as(path, Admission::Admitted(Caller::BreakGlass))
            .await
    }

    async fn get_as(&self, path: &str, admission: Admission) -> TestResult<(StatusCode, Value)> {
        let mut request = Request::builder()
            .method(Method::GET)
            .uri(path)
            .body(Body::empty())?;
        request.extensions_mut().insert(admission);
        let response = <AgentsFamily as RouteFamily<()>>::serve_claim(
            &self.family,
            &(),
            ([127, 0, 0, 1], 4100).into(),
            request,
        )
        .await
        .expect_err("the agents family answers a claimed request itself");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await?;
        Ok((status, serde_json::from_slice(&bytes)?))
    }

    async fn running(&self) -> TestResult<Value> {
        let (status, body) = self.get("/api/agents/running").await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        Ok(body)
    }
}

/// `LATE`'s stored resume metadata: a sandbox whose live violation log holds two violations
/// and whose retained settings file exists, both under trusted roots of `home`.
fn sandbox_files(home: &Path) -> TestResult<Value> {
    let run_root = home.join("run").join("sandbox").join(LATE.to_string());
    std::fs::create_dir_all(&run_root)?;
    let log = run_root.join("violations.jsonl");
    std::fs::write(&log, "{\"n\":1}\n{\"n\":2}\n")?;
    let retained = home.join("logs").join("sandbox-violations");
    std::fs::create_dir_all(&retained)?;
    let settings = retained.join("late-settings.json");
    std::fs::write(&settings, "{}")?;
    Ok(json!({
        "execution_mode": "fixture",
        "sandbox": {
            "backend": "fixture-backend",
            "enforced": true,
            "violation_path": text(&log),
            "retained_settings_path": text(&settings),
        },
    }))
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn canonical(path: PathBuf) -> TestResult<String> {
    Ok(text(&std::fs::canonicalize(path)?))
}

/// The listed agents' ids, in order.
fn ids(body: &Value) -> Vec<String> {
    body["agents"]
        .as_array()
        .map(|agents| {
            agents
                .iter()
                .map(|agent| agent["id"].as_str().unwrap_or_default().to_owned())
                .collect()
        })
        .unwrap_or_default()
}

fn agent(body: &Value, id: Uuid) -> Value {
    let id = id.to_string();
    body["agents"]
        .as_array()
        .and_then(|agents| agents.iter().find(|agent| agent["id"] == id.as_str()))
        .cloned()
        .unwrap_or(Value::Null)
}

#[tokio::test]
async fn running_lists_every_machines_active_runs_oldest_start_first() -> TestResult {
    let fixture = Fixture::open(0).await?;
    let body = fixture.running().await?;
    let expected: Vec<String> = [FIRST, TIED, LATE, UNSTARTED]
        .iter()
        .map(Uuid::to_string)
        .collect();
    assert_eq!(ids(&body), expected, "{body}");
    assert_eq!(body["status"], "success", "{body}");
    assert_eq!(body["count"], 4, "{body}");
    Ok(())
}

#[tokio::test]
async fn a_running_row_is_the_full_run_projection_with_its_stored_parent() -> TestResult {
    let fixture = Fixture::open(0).await?;
    let body = fixture.running().await?;
    let late = agent(&body, LATE);
    let keys: BTreeSet<&str> = late
        .as_object()
        .map(|row| row.keys().map(String::as_str).collect())
        .unwrap_or_default();
    assert_eq!(keys, BTreeSet::from(PROJECTED_KEYS), "{late}");
    assert_eq!(late["parent_session_id"], DEAD.to_string(), "{late}");
    assert_eq!(late["machine_id"], MACHINE_A.to_string(), "{late}");
    assert_eq!(late["prompt"], "running-prompt", "{late}");
    assert_eq!(late["result"], "late-result", "{late}");
    assert_eq!(late["error"], "late-error", "{late}");
    assert_eq!(late["continuation_prompt"], "late-continuation", "{late}");
    assert_eq!(
        late["resume_metadata_json"]["execution_mode"], "fixture",
        "{late}"
    );
    Ok(())
}

#[tokio::test]
async fn a_running_row_carries_the_detail_sandbox_record() -> TestResult {
    let fixture = Fixture::open(0).await?;
    let body = fixture.running().await?;
    let home = fixture.home.path();
    let expected = json!({
        "backend": "fixture-backend",
        "enforced": true,
        "runtime_version": null,
        "policy_hash": null,
        "violation_path": canonical(
            home.join("run").join("sandbox").join(LATE.to_string()).join("violations.jsonl"),
        )?,
        "retained_settings_path": canonical(
            home.join("logs").join("sandbox-violations").join("late-settings.json"),
        )?,
        "violation_count": 2,
    });
    let late = agent(&body, LATE);
    assert_eq!(late["sandbox"], expected, "{late}");
    Ok(())
}

#[tokio::test]
async fn resume_metadata_that_is_not_an_object_lists_null() -> TestResult {
    let fixture = Fixture::open(0).await?;
    let body = fixture.running().await?;
    let unstarted = agent(&body, UNSTARTED);
    assert_eq!(unstarted["status"], "queued", "{unstarted}");
    let listed = unstarted.as_object().cloned().unwrap_or_default();
    assert_eq!(
        listed.get("resume_metadata_json"),
        Some(&Value::Null),
        "{unstarted}"
    );
    assert_eq!(listed.get("sandbox"), Some(&Value::Null), "{unstarted}");
    Ok(())
}

#[tokio::test]
async fn running_lists_at_most_one_hundred_runs() -> TestResult {
    let fixture = Fixture::open(100).await?;
    let body = fixture.running().await?;
    let listed = ids(&body);
    assert_eq!(listed.len(), 100, "{body}");
    assert_eq!(body["count"], 100, "{body}");
    assert_eq!(listed.first(), Some(&FIRST.to_string()));
    assert!(!listed.contains(&UNSTARTED.to_string()), "{body}");
    Ok(())
}

/// Born passing: the run list keeps its own answer beside the running list.
#[tokio::test]
async fn the_run_list_still_answers_through_the_family() -> TestResult {
    let fixture = Fixture::open(0).await?;
    let (status, body) = fixture.get("/api/agents/runs").await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["count"], 7, "{body}");
    assert!(body["runs"].is_array(), "{body}");
    assert!(body.get("agents").is_none(), "{body}");
    Ok(())
}

#[path = "running_route/mutation_corpus.rs"]
mod mutation_corpus;

const OPERATOR_RUNS: &str = "/api/agents/operator/runs";
const OPERATOR_RUN_DETAIL: &str = "/api/agents/operator/run-detail";
const OPERATOR_RUN_STATS: &str = "/api/agents/operator/run-stats";
const OPERATOR_STEPS: &str = "/api/agents/operator/steps";
const OPERATOR_CHECK: &str = "/api/agents/operator/check";
const OPERATOR_CLEANUP_PREVIEW: &str = "/api/agents/operator/cleanup-preview";

#[test]
fn the_cli_projection_has_an_exact_get_claim() {
    let family = AgentsFamily::new();
    let claims = <AgentsFamily as RouteFamily<()>>::route_claims(&family);
    let claimed = |method: &Method, path: &str| {
        claims
            .iter()
            .any(|claim| claim.matches(method, path, false))
    };
    assert!(claimed(&Method::GET, OPERATOR_RUNS));
    assert!(!claimed(&Method::POST, OPERATOR_RUNS));
    assert!(!claimed(&Method::GET, "/api/agents/operator/runs/"));
}

#[tokio::test]
async fn cli_run_rows_refuse_nonoperators_before_interpreting_the_query() -> TestResult {
    let fixture = Fixture::open(0).await?;
    // Managed Python CLI uses a grant without SELECT on agent_runs. The native
    // client presents managed or agent-run credentials before a local API key.
    let session = AgentClaims {
        kind: "session".into(),
        session_id: PARENT.to_string(),
        project_id: PROJECT.to_string(),
        machine_id: MACHINE_A.to_string(),
        agent_run_id: None,
        managed_execution_id: None,
        iat: 0,
        exp: 0,
    };
    let run = AgentClaims {
        kind: "agent_run".into(),
        agent_run_id: Some(FIRST.to_string()),
        ..session.clone()
    };
    let browser = Caller::Browser {
        user_id: OWNER.to_string(),
    };
    let confined = Caller::BrowserConfined(Confinement {
        user_id: OWNER.to_string(),
        project_id: PROJECT.to_string(),
        session_id: Some(PARENT.to_string()),
        run_id: Some(FIRST.to_string()),
        expires_at: i64::MAX,
    });
    let cases = [
        (
            Admission::Unauthenticated,
            StatusCode::UNAUTHORIZED,
            "missing_auth",
        ),
        (
            Admission::Admitted(Caller::Agent(session)),
            StatusCode::UNAUTHORIZED,
            "route_not_permitted",
        ),
        (
            Admission::Admitted(Caller::Agent(run)),
            StatusCode::UNAUTHORIZED,
            "route_not_permitted",
        ),
        (
            Admission::Admitted(browser),
            StatusCode::FORBIDDEN,
            "operator_required",
        ),
        (
            Admission::Admitted(confined),
            StatusCode::FORBIDDEN,
            "operator_required",
        ),
    ];

    for (admission, expected, code) in cases {
        for query in ["limit=1", "limit=invalid"] {
            let (status, body) = fixture
                .get_as(&format!("{OPERATOR_RUNS}?{query}"), admission.clone())
                .await?;
            assert_eq!(status, expected, "{body}");
            assert_eq!(body["code"], code, "{body}");
            assert!(body.get("runs").is_none(), "{body}");
            assert!(!body.to_string().contains("running-prompt"), "{body}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn cli_run_rows_keep_full_fields_with_the_stored_parent_for_operator_callers() -> TestResult {
    let fixture = Fixture::open(0).await?;
    let path = format!("{OPERATOR_RUNS}?session_id={DEAD}&status=running&limit=1");
    for caller in [
        Caller::ApiKey {
            user_id: OWNER.to_string(),
            machine_id: MACHINE_A.to_string(),
            key_id: "fixture-key".into(),
        },
        Caller::BreakGlass,
    ] {
        let (status, body) = fixture.get_as(&path, Admission::Admitted(caller)).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["count"], 1, "{body}");
        let row = &body["runs"][0];
        assert_eq!(row["run_id"], LATE.to_string());
        assert_eq!(row["parent_session_id"], DEAD.to_string());
        assert_eq!(row["prompt"], "running-prompt");
        assert_eq!(row["result"], "late-result");
        assert_eq!(row["error"], "late-error");
        assert_eq!(row["continuation_prompt"], "late-continuation");
        assert_eq!(row["resume_metadata_json"]["execution_mode"], "fixture");
        assert_eq!(row["sandbox"]["violation_count"], 2);
        assert!(row["sandbox"].get("violations").is_none());
    }
    let mismatched_status = format!("{OPERATOR_RUNS}?session_id={DEAD}&status=success&limit=1");
    let (status, body) = fixture.get(&mismatched_status).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["runs"], json!([]), "{body}");
    Ok(())
}

#[tokio::test]
async fn cli_running_rows_honor_the_cli_limit_and_order() -> TestResult {
    let fixture = Fixture::open(205).await?;
    let (status, body) = fixture
        .get(&format!("{OPERATOR_RUNS}?status=running&limit=201"))
        .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = body["runs"].as_array().expect("run list");
    assert_eq!(rows.len(), 201);
    assert_eq!(rows[0]["run_id"], FIRST.to_string());
    assert!(rows.iter().all(|row| row["status"] == "running"));

    let (status, body) = fixture.get(&format!("{OPERATOR_RUNS}?limit=0")).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["runs"], json!([]));

    let (status, body) = fixture.get(&format!("{OPERATOR_RUNS}?limit=-1")).await?;
    assert!(status.is_server_error(), "{status}: {body}");
    assert!(body.get("runs").is_none(), "{body}");
    Ok(())
}

#[tokio::test]
async fn cli_run_detail_resolves_exact_literal_missing_and_ambiguous_references() -> TestResult {
    let fixture = Fixture::open(1).await?;
    let uri = format!("{OPERATOR_RUN_DETAIL}?run_ref=%20{LATE}%20");
    let (status, body) = fixture.get(&uri).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["run"]["id"], LATE.to_string());
    assert_eq!(body["run"]["parent_session_id"], DEAD.to_string());
    assert_eq!(body["run"]["prompt"], "running-prompt");
    assert_eq!(
        body["run"]["sandbox"]["violations"]
            .as_array()
            .map(Vec::len),
        Some(2)
    );

    let id = Uuid::from_u128(EXTRA_BASE).to_string();
    let prefix = id.strip_suffix('8').expect("fixture run ends in 8");
    let (status, body) = fixture
        .get(&format!("{OPERATOR_RUN_DETAIL}?run_ref={prefix}"))
        .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["run"]["id"], id);
    let uppercase = id.to_ascii_uppercase();
    assert_ne!(uppercase, id);
    let (status, body) = fixture
        .get(&format!("{OPERATOR_RUN_DETAIL}?run_ref={uppercase}"))
        .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["run"]["id"], id);

    for (reference, expected) in [
        ("%20", StatusCode::BAD_REQUEST),
        ("nonexistent", StatusCode::NOT_FOUND),
        ("%25", StatusCode::NOT_FOUND),
        ("%5F", StatusCode::NOT_FOUND),
        ("%5C", StatusCode::NOT_FOUND),
    ] {
        let (status, body) = fixture
            .get(&format!("{OPERATOR_RUN_DETAIL}?run_ref={reference}"))
            .await?;
        assert_eq!(status, expected, "{reference}: {body}");
        assert!(body.get("run").is_none(), "{body}");
        assert!(body.get("matches").is_none(), "{body}");
    }

    let (status, body) = fixture
        .get(&format!("{OPERATOR_RUN_DETAIL}?run_ref=00000000"))
        .await?;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let matches = body["matches"].as_array().expect("bounded matches");
    assert_eq!(matches.len(), 5);
    assert!(
        matches
            .iter()
            .all(|value| value.as_str().is_some_and(|id| Uuid::parse_str(id).is_ok()))
    );
    assert!(body.get("run").is_none(), "{body}");
    assert!(!body.to_string().contains("running-prompt"));
    Ok(())
}

#[tokio::test]
async fn cli_run_stats_count_unenumerated_statuses_and_use_the_stored_parent() -> TestResult {
    let fixture = Fixture::open(0).await?;
    let (status, body) = fixture.get(OPERATOR_RUN_STATS).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 7);
    assert_eq!(body["running"], 2);
    assert_eq!(body["pending"], 1);
    assert_eq!(body["success"], 1);
    assert_eq!(body["error"], 1);
    assert_eq!(body["timeout"], 0);
    assert_eq!(body["cancelled"], 1);

    let uri = format!("{OPERATOR_RUN_STATS}?session_id={PARENT}");
    let (status, body) = fixture.get(&uri).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 6);
    Ok(())
}

#[tokio::test]
async fn cli_run_detail_and_stats_refuse_browser_callers_before_reading_parameters() -> TestResult {
    let fixture = Fixture::open(0).await?;
    let browser = Admission::Admitted(Caller::Browser {
        user_id: OWNER.to_string(),
    });
    for path in [
        format!("{OPERATOR_RUN_DETAIL}?run_ref=00000000"),
        format!("{OPERATOR_RUN_STATS}?session_id=invalid"),
    ] {
        let (status, body) = fixture.get_as(&path, browser.clone()).await?;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["code"], "operator_required");
        assert!(body.get("matches").is_none());
        assert!(body.get("run").is_none());
        assert!(body.get("total").is_none());
    }
    Ok(())
}

#[tokio::test]
async fn cli_steps_select_active_sessions_and_distinguish_a_missing_instance() -> TestResult {
    let fixture = Fixture::open(0).await?;
    let db = fixture.pool.get().await?;
    db.execute(
        "INSERT INTO sessions (id, external_id, machine_id, source, project_id, updated_at)
         VALUES (gen_random_uuid(), 'newer-system-fixture', $1, 'system', $2,
                 now() + interval '1 minute')",
        &[&MACHINE_A, &PROJECT],
    )
    .await?;
    drop(db);
    for path in [
        OPERATOR_STEPS.to_owned(),
        format!("{OPERATOR_STEPS}?project_id={PROJECT}"),
    ] {
        let (status, body) = fixture.get_as(&path, inspection_api_key()).await?;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        assert_eq!(body, json!({"session_id": PARENT, "has_instance": false}));
    }
    let path = format!("{OPERATOR_STEPS}?project_id={PROJECT}&session_id={DEAD}");
    let (status, body) = fixture
        .get_as(&path, Admission::Admitted(Caller::BreakGlass))
        .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"session_id": DEAD, "has_instance": false}));

    let path = format!("{OPERATOR_STEPS}?project_id={}", Uuid::nil());
    let (status, body) = fixture.get(&path).await?;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert!(body.get("session_id").is_none());
    Ok(())
}

#[tokio::test]
async fn cli_steps_and_check_refuse_nonoperators_before_parsing_the_query() -> TestResult {
    let fixture = Fixture::open(0).await?;
    let session = AgentClaims {
        kind: "session".into(),
        session_id: PARENT.to_string(),
        project_id: PROJECT.to_string(),
        machine_id: MACHINE_A.to_string(),
        agent_run_id: None,
        managed_execution_id: None,
        iat: 0,
        exp: 0,
    };
    let run = AgentClaims {
        kind: "agent_run".into(),
        agent_run_id: Some(FIRST.to_string()),
        ..session.clone()
    };
    let cases = [
        (
            Admission::Unauthenticated,
            StatusCode::UNAUTHORIZED,
            "missing_auth",
        ),
        (
            Admission::Admitted(Caller::Agent(session)),
            StatusCode::UNAUTHORIZED,
            "route_not_permitted",
        ),
        (
            Admission::Admitted(Caller::Agent(run)),
            StatusCode::UNAUTHORIZED,
            "route_not_permitted",
        ),
        (
            Admission::Admitted(Caller::Browser {
                user_id: OWNER.to_string(),
            }),
            StatusCode::FORBIDDEN,
            "operator_required",
        ),
        (
            Admission::Admitted(Caller::BrowserConfined(Confinement {
                user_id: OWNER.to_string(),
                project_id: PROJECT.to_string(),
                session_id: Some(PARENT.to_string()),
                run_id: Some(FIRST.to_string()),
                expires_at: i64::MAX,
            })),
            StatusCode::FORBIDDEN,
            "operator_required",
        ),
    ];
    for (admission, expected, code) in cases {
        for (route, query) in [
            (OPERATOR_STEPS, "session_id=invalid"),
            (
                OPERATOR_CHECK,
                "name=synthetic-inspector&project_id=invalid",
            ),
        ] {
            let (status, body) = fixture
                .get_as(&format!("{route}?{query}"), admission.clone())
                .await?;
            assert_eq!(status, expected, "{route}: {body}");
            assert_eq!(body["code"], code, "{route}: {body}");
            assert!(body.get("variables").is_none(), "{route}: {body}");
            assert!(body.get("items").is_none(), "{route}: {body}");
        }
    }
    Ok(())
}

const INSPECTOR: &str = "synthetic-operator-inspector";

fn inspection_api_key() -> Admission {
    Admission::Admitted(Caller::ApiKey {
        user_id: OWNER.to_string(),
        machine_id: MACHINE_A.to_string(),
        key_id: "fixture-key".into(),
    })
}

async fn seed_inspection_definitions(fixture: &Fixture) -> TestResult {
    let db = fixture.pool.get().await?;
    for (project, step, defaults) in [
        (None, "global-step", json!({"global_only": true})),
        (
            Some(PROJECT),
            "project-step",
            json!({"project_only": true, "priority": "default"}),
        ),
    ] {
        let definition = json!({
            "name": INSPECTOR,
            "enabled": false,
            "prompts": {"agent": "Inspect the synthetic fixture."},
            "workflows": {"rule_selectors": {}},
        });
        let id = Uuid::new_v4();
        db.execute(
            "INSERT INTO agent_definitions (id, project_id, name, enabled, definition_json)
             VALUES ($1, $2, $3, false, $4)",
            &[&id, &project, &INSPECTOR, &definition],
        )
        .await?;
        db.execute(
            "INSERT INTO agent_step_workflows
                (id, agent_definition_id, steps_json, variables_json, exit_condition)
             VALUES (gen_random_uuid(), $1, $2, $3, $4)",
            &[
                &id,
                &json!([{"name": step}]),
                &defaults,
                &format!("current_step == '{step}'"),
            ],
        )
        .await?;
    }
    Ok(())
}

#[tokio::test]
async fn cli_steps_use_the_sessions_definition_and_keep_the_stored_state() -> TestResult {
    let fixture = Fixture::open(0).await?;
    seed_inspection_definitions(&fixture).await?;
    let stored = json!({"priority": "instance", "stored_only": true});
    let snapshot = json!({"steps": [{"name": "old-step"}], "variables": {}});
    let db = fixture.pool.get().await?;
    db.execute(
        "INSERT INTO agent_step_instances
            (id, session_id, agent_name, current_step, variables, snapshot_json)
         VALUES (gen_random_uuid(), $1, $2, 'old-step', $3, $4)",
        &[&PARENT, &INSPECTOR, &stored, &snapshot],
    )
    .await?;
    let path = format!(
        "{OPERATOR_STEPS}?session_id={PARENT}&project_id={}",
        Uuid::nil()
    );
    let (status, body) = fixture.get(&path).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["current_step"], "old-step");
    assert_eq!(body["steps"], json!(["project-step"]));
    assert_eq!(body["exit_condition"], "current_step == 'project-step'");
    assert_eq!(
        body["variables"],
        json!({"project_only": true, "priority": "instance", "stored_only": true})
    );
    let row = db
        .query_one(
            "SELECT variables, snapshot_json FROM agent_step_instances WHERE session_id = $1",
            &[&PARENT],
        )
        .await?;
    assert_eq!(row.get::<_, Value>(0), stored);
    assert_eq!(row.get::<_, Value>(1), snapshot);
    db.execute(
        "UPDATE agent_step_instances SET enabled = false WHERE session_id = $1",
        &[&PARENT],
    )
    .await?;
    let (status, body) = fixture.get(&path).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["steps"], json!(["old-step"]));
    assert_eq!(body["variables"], stored);
    Ok(())
}

#[tokio::test]
async fn cli_check_reads_definitions_in_scope_without_launching_them() -> TestResult {
    let fixture = Fixture::open(0).await?;
    seed_inspection_definitions(&fixture).await?;
    let global_path = format!("{OPERATOR_CHECK}?name={INSPECTOR}");
    let project_path = format!("{global_path}&project_id={PROJECT}");
    let (status, body) = fixture.get_as(&global_path, inspection_api_key()).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["valid"], true, "{body}");
    assert_eq!(body["step_trace"][0]["name"], "global-step");
    assert_eq!(body["items"][0]["code"], "SEMANTIC_CHECKS_SKIPPED");

    let (status, body) = fixture
        .get_as(&project_path, Admission::Admitted(Caller::BreakGlass))
        .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["valid"], true, "{body}");
    assert_eq!(body["step_trace"][0]["name"], "project-step");

    let (status, body) = fixture
        .get(&format!("{OPERATOR_CHECK}?name=default"))
        .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["valid"], true, "{body}");
    assert_eq!(body["items"][0]["code"], "NO_STEP_WORKFLOW");

    let db = fixture.pool.get().await?;
    db.execute(
        "UPDATE agent_definitions SET definition_json = '{\"name\": []}'::jsonb
         WHERE name = $1 AND project_id = $2",
        &[&INSPECTOR, &PROJECT],
    )
    .await?;
    let (status, body) = fixture.get(&project_path).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["valid"], false, "{body}");
    assert_eq!(body["step_trace"], json!([]));
    assert_eq!(body["items"][0]["level"], "error");
    Ok(())
}

#[tokio::test]
async fn cli_check_falls_back_for_invalid_default_but_refuses_a_retired_backend() -> TestResult {
    let fixture = Fixture::open(0).await?;
    let db = fixture.pool.get().await?;
    let id = Uuid::new_v4();
    db.execute(
        "INSERT INTO agent_definitions (id, project_id, name, enabled, definition_json)
         VALUES ($1, $2, 'default', true, $3)",
        &[&id, &PROJECT, &json!({"workflows": 5})],
    )
    .await?;

    let path = format!("{OPERATOR_CHECK}?name=default&project_id={PROJECT}");
    let (status, body) = fixture.get(&path).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["valid"], true, "{body}");
    assert_eq!(body["items"][0]["code"], "NO_STEP_WORKFLOW");

    db.execute(
        "UPDATE agent_definitions SET definition_json = $1 WHERE id = $2",
        &[&json!({"terminal_backend": "fixture", "workflows": 5}), &id],
    )
    .await?;
    let (status, body) = fixture.get(&path).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["valid"], false, "{body}");
    assert_eq!(body["items"][0]["code"], "INVALID_AGENT_DEFINITION");
    Ok(())
}

#[tokio::test]
async fn cli_cleanup_preview_counts_all_machines_without_writes() -> TestResult {
    let fixture = Fixture::open(6).await?;
    let db = fixture.pool.get().await?;
    let older_pending = Uuid::from_u128(2_000);
    db.execute(
        "UPDATE agent_runs SET started_at = now() - interval '1 minute' WHERE id = $1",
        &[&FIRST],
    )
    .await?;
    db.execute(
        "UPDATE agent_runs SET created_at = now() - interval '30 minutes' WHERE id = $1",
        &[&TIED],
    )
    .await?;
    db.execute(
        "UPDATE agent_runs SET machine_id = $2 WHERE id = $1",
        &[&LATE, &MACHINE_B],
    )
    .await?;
    db.execute(
        "UPDATE agent_runs SET status = 'running' WHERE id = $1",
        &[&UNSTARTED],
    )
    .await?;
    db.execute(
        "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt, status, created_at)
         VALUES ($1, $2, $3, 'fixture', 'fixture prompt', 'pending', now() - interval '2 hours')",
        &[&older_pending, &MACHINE_B, &PARENT],
    )
    .await?;
    let read_rows = "SELECT jsonb_agg(to_jsonb(agent_runs) ORDER BY id) FROM agent_runs";
    let before: Value = db.query_one(read_rows, &[]).await?.get(0);
    for caller in [
        inspection_api_key(),
        Admission::Admitted(Caller::BreakGlass),
    ] {
        let path = format!("{OPERATOR_CLEANUP_PREVIEW}?timeout_minutes=17");
        let (status, body) = fixture.get_as(&path, caller).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["running_count"], 7, "{body}");
        assert_eq!(body["pending_count"], 1, "{body}");
        let running = body["running"].as_array().expect("running samples");
        assert_eq!(running.len(), 5);
        assert_eq!(running[0]["id"], LATE.to_string());
        assert_eq!(running[0]["started_at"], "2026-01-01 12:03:00+00:00");
        let pending = body["pending"].as_array().expect("pending samples");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0]["id"], older_pending.to_string());
        assert!(pending[0]["created_at"].as_str().is_some());
    }
    let path = format!("{OPERATOR_CLEANUP_PREVIEW}?timeout_minutes=-1");
    let (status, body) = fixture.get(&path).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["running_count"], 8, "{body}");
    assert_eq!(body["pending_count"], 1, "{body}");
    let after: Value = db.query_one(read_rows, &[]).await?.get(0);
    assert_eq!(after, before);
    Ok(())
}

#[tokio::test]
async fn cli_cleanup_preview_refuses_before_parsing_timeout() -> TestResult {
    let fixture = Fixture::open(0).await?;
    let path = format!("{OPERATOR_CLEANUP_PREVIEW}?timeout_minutes=invalid");
    let agent = Caller::Agent(AgentClaims {
        kind: "agent_run".into(),
        session_id: PARENT.to_string(),
        project_id: PROJECT.to_string(),
        machine_id: MACHINE_A.to_string(),
        agent_run_id: Some(FIRST.to_string()),
        managed_execution_id: None,
        iat: 0,
        exp: 0,
    });
    let browser = Caller::Browser {
        user_id: OWNER.to_string(),
    };
    for (caller, expected, code) in [
        (agent, StatusCode::UNAUTHORIZED, "route_not_permitted"),
        (browser, StatusCode::FORBIDDEN, "operator_required"),
    ] {
        let (status, body) = fixture.get_as(&path, Admission::Admitted(caller)).await?;
        assert_eq!(status, expected, "{body}");
        assert_eq!(body["code"], code);
        assert!(body.get("running").is_none());
        assert!(body.get("pending").is_none());
    }
    Ok(())
}
