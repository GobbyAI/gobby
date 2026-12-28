use std::collections::BTreeMap;
use std::fs;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use chrono::{DateTime, TimeZone, Utc};
use gobby_core::admission::AgentClaims;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, config_channel,
};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::admission::agent::AuthorityUnavailable;
use gobby_daemon::front_door::admission::browser::{
    BrowserTestingOwner, BrowserTestingRegistry, CapabilityLiveness,
};
use gobby_daemon::front_door::admission::cookie::{SessionCookieVerifier, token_hash};
use gobby_daemon::front_door::auth::AuthState;
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::registry::FAMILIES;
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_obs::feedback::http::{FeedbackHttpReview, ReviewTrigger};
use gobby_obs::feedback::{
    FeedbackError, FeedbackReviewService, Reviewer, ReviewerError, ReviewerResult,
};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use uuid::{Uuid, uuid};

use crate::cron_browser::http::{Case, MACHINE, Reply};
use crate::cron_fixture::TestDb;
use crate::obs_feedback_tools::{ACCEPTED, REVIEWER_RUN, arguments, seed_submission, service};
use crate::obs_periodic::lease_writer;

const OPERATOR: Uuid = uuid!("21000000-0000-4000-8000-000000000001");
const OPERATOR_TOKEN: &str = "obs-feedback-operator-fixture";
const OWN_PROJECT: Uuid = uuid!("0b5f0000-0000-4000-8000-000000000f00");
const OWN_SESSION: Uuid = uuid!("0b5f0000-0000-4000-8000-000000000f01");
const OTHER_PROJECT: Uuid = uuid!("0b5f0000-0000-4000-8000-000000000f02");
const OWN_RUN: &str = "0b5f0000-0000-4000-8000-000000000fa1";
const MIXED_RUN: &str = "0b5f0000-0000-4000-8000-000000000fb1";
const FOREIGN_RUN: &str = "0b5f0000-0000-4000-8000-000000000fc1";
const HISTORICAL_RUN: &str = "0b5f0000-0000-4000-8000-000000000fd1";
const UNKNOWN_RUN: &str = "0b5f0000-0000-4000-8000-000000000fe1";

const ROUTES: &[(Method, &str)] = &[
    (Method::POST, "/api/feedback/review"),
    (Method::GET, "/api/feedback/entries"),
    (Method::GET, "/api/feedback/runs"),
    (Method::GET, "/api/feedback/status"),
    (Method::GET, "/api/feedback/review/latest"),
    (
        Method::GET,
        "/api/feedback/review/0b5f0000-0000-4000-8000-000000000fa1",
    ),
    (
        Method::GET,
        "/api/feedback/review/0b5f0000-0000-4000-8000-000000000fa1/observations",
    ),
    (
        Method::GET,
        "/api/feedback/review/0b5f0000-0000-4000-8000-000000000fa1/results",
    ),
];

#[test]
fn obs_feedback_routes_register_exactly_eight_dormant_claims() {
    let owners: Vec<_> = FAMILIES
        .iter()
        .filter(|family| family.name() == "feedback")
        .collect();
    assert_eq!(owners.len(), 1, "one native owner for the feedback routes");
    let owner = owners[0];
    assert_eq!(owner.default_backend(), RouteBackend::Proxy);
    assert_eq!(owner.route_claims().len(), ROUTES.len());
    for (method, path) in ROUTES {
        assert!(
            owner
                .route_claims()
                .iter()
                .any(|claim| claim.matches(method, path, false)),
            "missing feedback claim for {method} {path}"
        );
        assert!(
            owner
                .route_claims()
                .iter()
                .all(|claim| !claim.matches(&Method::DELETE, path, false)),
            "unexpected DELETE claim for {path}"
        );
    }
}

#[tokio::test]
async fn obs_feedback_route_defaults_forward_even_when_admin_obs_is_native() -> Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let target = listener.local_addr()?;
    let worker = tokio::spawn(async move {
        let app = Router::new().fallback(|request: Request<Body>| async move {
            let (parts, body) = request.into_parts();
            let body = to_bytes(body, 1024).await.expect("fixture request body");
            format!(
                "{} {} {}",
                parts.method,
                parts.uri,
                String::from_utf8_lossy(&body)
            )
        });
        axum::serve(listener, app).await.expect("fixture worker");
    });
    let auth = Arc::new(AuthState::new(
        "synthetic-feedback-route-auth".into(),
        None,
        Default::default(),
    )?);
    let state = FrontDoorState::new(target, BackendState::Down, auth);
    let routes = BTreeMap::from([("obs".to_owned(), RouteBackend::Native)]);
    let door = FrontDoor::new(state.clone(), RouteTable::new(FAMILIES, &routes, &state));
    let peer = SocketAddr::from((Ipv4Addr::LOCALHOST, 41000));
    for (method, path) in ROUTES {
        let uri = format!("{path}?trace=%20");
        let body = if *method == Method::POST {
            r#"{"dry_run":true}"#
        } else {
            ""
        };
        let request = Request::builder()
            .method(method)
            .uri(&uri)
            .header("content-type", "application/json")
            .body(Body::from(body))?;
        let answer = door.handle(request, peer, false).await;
        assert_eq!(answer.status(), StatusCode::OK, "{method} {uri}");
        let actual = to_bytes(answer.into_body(), 4096).await?;
        assert_eq!(actual, format!("{method} {uri} {body}"));
    }
    worker.abort();
    Ok(())
}

pub(super) async fn open_db() -> Result<TestDb> {
    TestDb::open()
        .await?
        .context("feedback routes require the isolated test hub")
}

pub(super) async fn seed_operator(db: &TestDb) -> Result<()> {
    db.client
        .execute(
            "INSERT INTO users (id, email, name, password_hash)
             VALUES ($1, 'feedback-test@example.invalid', 'Feedback fixture', 'fixture')",
            &[&OPERATOR],
        )
        .await?;
    db.client
        .execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
            &[&MACHINE, &OPERATOR],
        )
        .await?;
    db.client
        .execute(
            "INSERT INTO auth_sessions (id, user_id, token_hash, expires_at)
             VALUES (gen_random_uuid(), $1, $2, now() + interval '1 hour')",
            &[&OPERATOR, &token_hash(OPERATOR_TOKEN)],
        )
        .await?;
    Ok(())
}

struct FixtureLiveness;

impl CapabilityLiveness for FixtureLiveness {
    fn try_is_live<'a>(
        &'a self,
        _claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async { Ok(true) })
    }
}

fn native_door(
    pool: Arc<Pool>,
    home: &Path,
    extensions: Extensions,
) -> Result<(FrontDoor, Arc<BrowserTestingRegistry>)> {
    let (config_publisher, config) = config_channel(ConfigEpoch {
        revision: 1,
        active_values: Arc::new(serde_json::Map::from_iter([(
            "test_mode".into(),
            json!(true),
        )])),
    });
    let auth = Arc::new(AuthState::new(
        "synthetic-feedback-route-auth".into(),
        None,
        Default::default(),
    )?);
    let browser = Arc::new(BrowserTestingRegistry::with_clock(Arc::new(|| {
        1_700_000_000.0
    })));
    let mut state = FrontDoorState::new("127.0.0.1:1".parse()?, BackendState::Down, auth)
        .with_session_cookies(Arc::new(SessionCookieVerifier::new(Arc::clone(&pool))))
        .with_browser_testing(
            BrowserTestingOwner::Native,
            Arc::clone(&browser),
            Arc::new(FixtureLiveness),
        );
    state.context = Arc::new(FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(pool),
        config,
        home: home.to_path_buf(),
        degraded: DegradedServices::default(),
        config_publisher,
        startup: None,
        extensions,
    }));
    let table = RouteTable::new(
        FAMILIES,
        &BTreeMap::from([("feedback".into(), RouteBackend::Native)]),
        &state,
    );
    Ok((FrontDoor::new(state, table), browser))
}

async fn send(door: &FrontDoor, request: Request<Body>) -> Result<Reply> {
    let peer = SocketAddr::from((Ipv4Addr::LOCALHOST, 41000));
    let response = door.handle(request, peer, false).await;
    let (parts, body) = response.into_parts();
    Ok(Reply {
        status: parts.status,
        headers: parts.headers,
        bytes: to_bytes(body, 1024 * 1024).await?,
    })
}

async fn replay_http(name: String) -> Result<()> {
    let case = Case::load(name)?;
    let db = open_db().await?;
    seed_operator(&db).await?;
    if let Some(seeds) = case.fixture["seed"].as_array() {
        if seeds.iter().any(|seed| seed.get("project").is_some()) {
            let name = case.fixture["name"].as_str().context("case name")?;
            db.client
                .execute(
                    "INSERT INTO projects (id, name) VALUES ($1, $2)",
                    &[&case.project, &name],
                )
                .await?;
        }
        case.seed_rows(&db).await?;
    }
    let home = tempfile::tempdir()?;
    let pool = Arc::new(lease_writer(&db.client, db.url()).await);
    let (door, _) = native_door(pool, home.path(), Extensions::new())?;
    let mut request = case.request()?;
    request.extensions_mut().clear();
    match case.fixture["credential"].as_str() {
        Some("operator") => {
            request.headers_mut().insert(
                header::COOKIE,
                format!("gobby_session={OPERATOR_TOKEN}").parse()?,
            );
        }
        Some("none") => {}
        other => anyhow::bail!("unexpected feedback HTTP credential {other:?}"),
    }
    let reply = send(&door, request).await?;
    case.assert_status(&reply);
    case.assert_body(&case.fixture["response"]["body"], &reply.json()?);
    Ok(())
}

#[tokio::test]
async fn feedback_http_matches_recorded_python() -> Result<()> {
    let corpus = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/contracts/v3");
    let mut names = Vec::new();
    for entry in corpus.read_dir()? {
        let path = entry?.path();
        let Some(name) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        if name.starts_with("obs_mcp_feedback_")
            && !name.starts_with("obs_mcp_feedback_tool_")
            && path
                .extension()
                .is_some_and(|extension| extension == "json")
        {
            names.push(name.to_owned());
        }
    }
    names.sort_unstable();
    assert_eq!(names.len(), 32);
    for name in names {
        let label = name.clone();
        replay_http(name).await.with_context(|| label)?;
    }
    Ok(())
}

async fn seed_scope_matrix(db: &TestDb) -> Result<()> {
    Case::load("obs_mcp_feedback_runs_seeded".into())?
        .seed_rows(db)
        .await?;
    db.client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'feedback-foreign-project')",
            &[&OTHER_PROJECT],
        )
        .await?;
    db.client
        .batch_execute(
            r#"INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num)
             VALUES ('0b5f0000-0000-4000-8000-000000000f03', 'feedback-foreign',
                     '21000000-0000-4000-8000-000000000002', 'claude',
                     '0b5f0000-0000-4000-8000-000000000f02', 'active', 1);
             INSERT INTO session_feedback (id, session_id, source, kind, evidence, impact, frequency, reviewed)
             VALUES ('0b5f0000-0000-4000-8000-000000000f15',
                     '0b5f0000-0000-4000-8000-000000000f03', 'survey', 'friction',
                     'foreign-feedback-marker', 'synthetic impact', 'once', false);
             UPDATE feedback_review_runs
             SET observations = '[{"id":"0b5f0000-0000-4000-8000-000000000f15",
                                  "session_id":"0b5f0000-0000-4000-8000-000000000f03"}]'::jsonb
             WHERE id = '0b5f0000-0000-4000-8000-000000000fc1';
             UPDATE feedback_review_runs
             SET observations = observations || (SELECT observations FROM feedback_review_runs
                 WHERE id = '0b5f0000-0000-4000-8000-000000000fc1'), rows_considered = 2
             WHERE id = '0b5f0000-0000-4000-8000-000000000fb1';
             INSERT INTO feedback_review_runs (id, status, dry_run, rows_considered, observations)
             VALUES ('0b5f0000-0000-4000-8000-000000000fd1', 'completed', false, 1,
                     '[{"id":"0b5f0000-0000-4000-8000-000000000f90"}]'::jsonb);"#,
        )
        .await?;
    Ok(())
}

async fn browser_request(
    door: &FrontDoor,
    cookie: &str,
    method: Method,
    path: &str,
    body: axum::body::Body,
) -> Result<Reply> {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, "127.0.0.1:60887")
        .header(header::COOKIE, cookie)
        .header(header::CONTENT_TYPE, "application/json")
        .body(body)?;
    send(door, request).await
}

fn confined_cookie(browser: &BrowserTestingRegistry) -> String {
    format!(
        "gobby_session={}",
        browser.mint(
            &OPERATOR.to_string(),
            &AgentClaims {
                kind: "agent_run".into(),
                session_id: OWN_SESSION.to_string(),
                project_id: OWN_PROJECT.to_string(),
                machine_id: MACHINE.to_string(),
                agent_run_id: Some(Uuid::from_u128(9).to_string()),
                managed_execution_id: None,
                iat: 1_700_000_000,
                exp: 1_700_003_600,
            },
        ),
    )
}

#[tokio::test]
async fn feedback_tab_shows_only_whole_project_runs_and_backlog() -> Result<()> {
    let db = open_db().await?;
    seed_operator(&db).await?;
    seed_scope_matrix(&db).await?;
    let home = tempfile::tempdir()?;
    let pool = Arc::new(lease_writer(&db.client, db.url()).await);
    let (door, browser) = native_door(pool, home.path(), Extensions::new())?;
    let cookie = confined_cookie(&browser);
    let get = |path| browser_request(&door, &cookie, Method::GET, path, Body::empty());

    let status = get("/api/feedback/status").await?;
    assert_eq!(status.status, StatusCode::OK);
    let status = status.json()?;
    assert_eq!(status["backlog"], 3);
    assert_eq!(status["latest_run"]["id"], OWN_RUN);
    assert!(status["schedule"].is_null());

    let runs = get("/api/feedback/runs").await?;
    assert_eq!(runs.status, StatusCode::OK);
    let runs = runs.json()?;
    let ids: Vec<_> = runs["runs"]
        .as_array()
        .context("feedback run array")?
        .iter()
        .map(|run| run["id"].as_str().context("feedback run id"))
        .collect::<Result<_>>()?;
    assert_eq!(ids, [OWN_RUN]);

    let spoofed_path = format!("/api/feedback/runs?project_id={OTHER_PROJECT}");
    let spoofed =
        browser_request(&door, &cookie, Method::GET, &spoofed_path, Body::empty()).await?;
    assert_eq!(spoofed.status, StatusCode::FORBIDDEN);
    assert!(!spoofed.json()?.to_string().contains(FOREIGN_RUN));
    for suffix in ["", "/observations", "/results"] {
        let own = format!("/api/feedback/review/{OWN_RUN}{suffix}");
        let own = browser_request(&door, &cookie, Method::GET, &own, Body::empty()).await?;
        assert_eq!(own.status, StatusCode::OK, "own {suffix}");
        let missing = format!("/api/feedback/review/{UNKNOWN_RUN}{suffix}");
        let missing = browser_request(&door, &cookie, Method::GET, &missing, Body::empty()).await?;
        assert!(missing.status.is_client_error(), "unknown {suffix}");
        for run in [MIXED_RUN, FOREIGN_RUN, HISTORICAL_RUN] {
            let path = format!("/api/feedback/review/{run}{suffix}");
            let refused =
                browser_request(&door, &cookie, Method::GET, &path, Body::empty()).await?;
            assert_eq!(refused.status, missing.status, "{path}");
            assert_eq!(refused.json()?, missing.json()?, "{path}");
        }
    }
    for path in ["/api/feedback/entries", "/api/feedback/review/latest"] {
        let refused = get(path).await?;
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{path}");
    }
    let body = json!({"project_id": OTHER_PROJECT, "session_id": OWN_SESSION});
    let write = browser_request(
        &door,
        &cookie,
        Method::POST,
        "/api/feedback/review",
        Body::from(serde_json::to_vec(&body)?),
    )
    .await?;
    assert_eq!(write.status, StatusCode::FORBIDDEN);
    Ok(())
}

#[tokio::test]
async fn feedback_project_reads_hide_cumulative_digest() -> Result<()> {
    const FOREIGN_DIGEST: &str = "# Cumulative digest\nForeign project digest marker";
    let db = open_db().await?;
    seed_operator(&db).await?;
    seed_scope_matrix(&db).await?;
    let own: Uuid = OWN_RUN.parse()?;
    let foreign: Uuid = FOREIGN_RUN.parse()?;
    db.client
        .execute(
            "UPDATE feedback_review_runs SET
                 actions = coalesce(actions, '{}'::jsonb)
                     || jsonb_build_object('report_path', '.gobby/reports/feedback/gobby-feedback-20990101.md'),
                 created_at = CASE WHEN id = $1 THEN '2099-01-01 02:00:00+00'::timestamptz
                                   ELSE '2099-01-01 01:00:00+00'::timestamptz END,
                 digest_md = $3
             WHERE id IN ($1, $2)",
            &[&own, &foreign, &FOREIGN_DIGEST],
        )
        .await?;
    let home = tempfile::tempdir()?;
    let pool = Arc::new(lease_writer(&db.client, db.url()).await);
    let (door, browser) = native_door(pool, home.path(), Extensions::new())?;
    let cookie = confined_cookie(&browser);
    let operator = format!("gobby_session={OPERATOR_TOKEN}");
    let detail = format!("/api/feedback/review/{OWN_RUN}");
    let mut project_digests = Vec::new();
    for (path, pointer) in [
        ("/api/feedback/status", "/latest_run"),
        ("/api/feedback/runs", "/runs/0"),
        (detail.as_str(), "/run"),
    ] {
        for (auth, is_operator) in [(&operator, true), (&cookie, false)] {
            let reply = browser_request(&door, auth, Method::GET, path, Body::empty()).await?;
            assert_eq!(reply.status, StatusCode::OK, "{path}");
            let body = reply.json()?;
            let run = body.pointer(pointer).context("feedback run projection")?;
            assert_eq!(run["id"], OWN_RUN, "{path}");
            if is_operator {
                assert_eq!(run["digest_md"], FOREIGN_DIGEST, "{path}");
            } else {
                project_digests.push(run["digest_md"].clone());
            }
        }
    }
    assert_eq!(project_digests, [Value::Null, Value::Null, Value::Null]);
    Ok(())
}

const COMPLETED: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/contracts/feedback_inprocess/feedback_review_post_completed.json"
));

struct ReviewFixture {
    service: FeedbackReviewService,
    calls: AtomicUsize,
    reached: Notify,
    resume: Option<Notify>,
    answer: ReviewerResult,
    time: DateTime<Utc>,
}

impl Reviewer for ReviewFixture {
    async fn review(
        &self,
        _prompt: &str,
        _run: Uuid,
        _timeout: Duration,
    ) -> Result<ReviewerResult, ReviewerError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.reached.notify_one();
        if let Some(resume) = &self.resume {
            resume.notified().await;
        }
        Ok(ReviewerResult {
            agent_run_id: self.answer.agent_run_id,
            findings: self.answer.findings.clone(),
            summary_md: self.answer.summary_md.clone(),
        })
    }
}

impl ReviewTrigger for ReviewFixture {
    fn run(&self, run: Uuid, dry_run: bool) -> BoxFut<'_, Result<Value, FeedbackError>> {
        Box::pin(self.service.run_review(self, run, dry_run, self.time))
    }
}

async fn review_fixture(
    db: &TestDb,
    root: &tempfile::TempDir,
    pause: bool,
) -> Result<(FrontDoor, Arc<Pool>, Arc<ReviewFixture>)> {
    seed_submission(db).await?;
    db.client
        .execute(
            "INSERT INTO prompts (id, name, content) VALUES
                (gen_random_uuid(), 'fixture-review-prompt', 'Synthetic prompt.')",
            &[],
        )
        .await?;
    let pool = Arc::new(lease_writer(&db.client, db.url()).await);
    let recorded = serde_json::from_str(ACCEPTED)?;
    let arguments = arguments(&recorded)?;
    let reviewer = Arc::new(ReviewFixture {
        service: service(Arc::clone(&pool), root),
        calls: AtomicUsize::new(0),
        reached: Notify::new(),
        resume: pause.then(Notify::new),
        answer: ReviewerResult {
            agent_run_id: Some(REVIEWER_RUN),
            findings: arguments["findings"].clone(),
            summary_md: arguments["summary_md"].as_str().map(str::to_owned),
        },
        time: Utc
            .with_ymd_and_hms(2026, 8, 1, 13, 0, 0)
            .single()
            .context("review fixture timestamp")?,
    });
    let mut extensions = Extensions::new();
    extensions.insert(FeedbackHttpReview(
        Arc::clone(&reviewer) as Arc<dyn ReviewTrigger>
    ));
    let (door, _) = native_door(Arc::clone(&pool), root.path(), extensions)?;
    Ok((door, pool, reviewer))
}

async fn post_review(door: &FrontDoor) -> Result<Reply> {
    browser_request(
        door,
        &format!("gobby_session={OPERATOR_TOKEN}"),
        Method::POST,
        "/api/feedback/review",
        Body::from(r#"{"dry_run":false}"#),
    )
    .await
}

async fn review_effects(db: &TestDb) -> Result<Value> {
    let snapshot = db
        .client
        .query_one(
            "SELECT jsonb_build_object(
                 'runs', (SELECT coalesce(jsonb_agg(to_jsonb(r) ORDER BY id), '[]')
                          FROM feedback_review_runs r),
                 'feedback', (SELECT jsonb_agg(to_jsonb(f) ORDER BY id) FROM session_feedback f),
                 'tasks', (SELECT count(*) FROM tasks))",
            &[],
        )
        .await?;
    Ok(snapshot.get(0))
}

#[tokio::test]
async fn feedback_http_review_completes_via_a_fake_reviewer() -> Result<()> {
    let db = open_db().await?;
    let root = tempfile::tempdir()?;
    let (door, _, reviewer) = review_fixture(&db, &root, false).await?;
    let expected: Value = serde_json::from_str(COMPLETED)?;
    let reply = post_review(&door).await?;
    assert_eq!(
        u64::from(reply.status.as_u16()),
        expected["response"]["status"].as_u64().context("status")?
    );
    let actual = reply.json()?;
    for field in [
        "success",
        "status",
        "dry_run",
        "rows_considered",
        "deduplicated",
    ] {
        assert_eq!(
            actual[field], expected["response"]["body"][field],
            "{field}"
        );
    }
    let report = Path::new(actual["report_path"].as_str().context("report path")?);
    assert!(report.starts_with(root.path()));
    let report = fs::read_to_string(report)?;
    let snapshot = review_effects(&db).await?;
    assert_eq!(
        snapshot["runs"][0]["status"],
        expected["db"]["run"]["status"]
    );
    let task_ref = snapshot["runs"][0]["actions"]["filed"][0]["task_ref"]
        .as_str()
        .context("one filed feedback fix")?;
    assert_eq!(
        report.replace(task_ref, "task-2"),
        expected["side_effects"]["report"]
    );
    assert_eq!(snapshot["tasks"], 2);
    assert_eq!(reviewer.calls.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn feedback_http_review_fences_writes_before_and_after_review() -> Result<()> {
    for pause in [false, true] {
        let db = open_db().await?;
        let root = tempfile::tempdir()?;
        let (door, pool, reviewer) = review_fixture(&db, &root, pause).await?;
        let snapshot = if pause {
            None
        } else {
            pool.revoke_fence();
            Some(review_effects(&db).await?)
        };
        let request = tokio::spawn(async move { post_review(&door).await });
        let before = if let Some(before) = snapshot {
            before
        } else {
            tokio::time::timeout(Duration::from_secs(4), reviewer.reached.notified())
                .await
                .context("HTTP request never reached the fake reviewer")?;
            let before = review_effects(&db).await?;
            assert_eq!(before["runs"][0]["status"], "running");
            assert!(before["runs"][0]["findings"].is_null());
            pool.revoke_fence();
            reviewer
                .resume
                .as_ref()
                .context("paused reviewer")?
                .notify_one();
            before
        };
        let reply = request.await??;
        assert!(!reply.status.is_success(), "pause={pause}");
        assert_eq!(review_effects(&db).await?, before, "pause={pause}");
        assert_eq!(reviewer.calls.load(Ordering::SeqCst), usize::from(pause));
        assert!(!root.path().join(".gobby/reports/feedback").exists());
    }
    Ok(())
}
