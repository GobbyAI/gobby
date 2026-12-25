use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use gobby_core::admission::AgentClaims;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_cron::admission::ManualAdmission;
use gobby_cron::protection::ProtectedService;
use gobby_daemon::front_door::admission::agent::AuthorityUnavailable;
use gobby_daemon::front_door::admission::browser::{
    BrowserTestingOwner, BrowserTestingRegistry, CapabilityLiveness,
};
use gobby_daemon::front_door::admission::cookie::{SessionCookieVerifier, token_hash};
use gobby_daemon::front_door::auth::AuthState;
use gobby_daemon::front_door::cors::CorsPolicy;
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use uuid::{Uuid, uuid};

use crate::cron_fixture::{TestDb, fixed_now, seed_job};
use http::{Case, MACHINE, Reply, family};

#[allow(
    dead_code,
    reason = "the standalone corpus also exercises direct service entry points"
)]
#[path = "../../gcron/tests/support/http.rs"]
pub(super) mod http;

const USER: Uuid = uuid!("21000000-0000-4000-8000-000000000001");
const SESSION: Uuid = uuid!("21000000-0000-4000-8000-000000000003");
const JOB: Uuid = uuid!("21000000-0000-4000-8000-000000000004");
const FOREIGN_JOB: Uuid = uuid!("21000000-0000-4000-8000-000000000005");
const RUN: Uuid = uuid!("21000000-0000-4000-8000-000000000006");
const FOREIGN_RUN: Uuid = uuid!("21000000-0000-4000-8000-000000000007");
const TOKEN: &str = "cron-browser-session-fixture";
const NOW: f64 = 1_700_000_000.0;
const PEER: &str = "127.0.0.1:4000";
const JOBS: &str = "/api/cron/jobs";

struct Liveness(AtomicBool);

impl CapabilityLiveness for Liveness {
    fn try_is_live<'a>(
        &'a self,
        _claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async { Ok(self.0.load(Ordering::SeqCst)) })
    }
}

struct BrowserDoor {
    door: FrontDoor,
    registry: Arc<BrowserTestingRegistry>,
    liveness: Arc<Liveness>,
}

impl BrowserDoor {
    fn new(db: &TestDb) -> Result<Self> {
        let pool = Arc::new(Pool::build(
            db.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-cron-browser-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?);
        let registry = Arc::new(BrowserTestingRegistry::with_clock(Arc::new(|| NOW)));
        let liveness = Arc::new(Liveness(AtomicBool::new(true)));
        let auth = Arc::new(AuthState::new(
            "fixture-secret".into(),
            None,
            Default::default(),
        )?);
        let state = FrontDoorState::new("127.0.0.1:1".parse()?, BackendState::Down, auth)
            .with_session_cookies(Arc::new(SessionCookieVerifier::new(pool)))
            .with_browser_testing(
                BrowserTestingOwner::Native,
                registry.clone(),
                liveness.clone(),
            )
            .with_cors(CorsPolicy::default());
        let cron = Box::leak(Box::new(
            family(db)?
                .with_manual(Arc::new(|_, _| {
                    Box::pin(async { Ok(ManualAdmission::Missing) })
                }))
                .with_protected(ProtectedService(Arc::new(|| {
                    Box::pin(async { Ok(vec![]) })
                }))),
        ));
        let table = RouteTable::new(
            &[cron],
            &BTreeMap::from([("cron".into(), RouteBackend::Native)]),
            &state,
        );
        Ok(Self {
            door: FrontDoor::new(state, table),
            registry,
            liveness,
        })
    }

    fn confined_cookie(&self, project: Uuid) -> String {
        let claims = AgentClaims {
            kind: "agent_run".into(),
            session_id: SESSION.to_string(),
            project_id: project.to_string(),
            machine_id: MACHINE.to_string(),
            agent_run_id: Some(Uuid::from_u128(9).to_string()),
            managed_execution_id: None,
            iat: 1_700_000_000,
            exp: 1_700_003_600,
        };
        format!(
            "gobby_session={}",
            self.registry.mint(&USER.to_string(), &claims)
        )
    }

    async fn send(&self, request: Request<Body>, peer: SocketAddr) -> Result<Reply> {
        let (parts, body) = self.door.handle(request, peer, false).await.into_parts();
        Ok(Reply {
            status: parts.status,
            headers: parts.headers,
            bytes: to_bytes(body, 1 << 20).await?,
        })
    }
}

async fn insert_session(db: &TestDb, token: &str, lifetime: &str) -> Result<()> {
    db.client
        .execute(
            "INSERT INTO auth_sessions (id, user_id, token_hash, expires_at)
         VALUES (gen_random_uuid(), $1, $2, now() + $3::text::interval)",
            &[&USER, &token_hash(token), &lifetime],
        )
        .await?;
    Ok(())
}

fn request(method: Method, path: &str, cookie: &str) -> axum::http::request::Builder {
    Request::builder()
        .method(method)
        .uri(path)
        .header("host", "127.0.0.1:60887")
        .header("cookie", cookie)
}

#[tokio::test]
async fn cookie_get_and_mutations_match_python() -> Result<()> {
    let peer = PEER.parse()?;
    for name in [
        "list_enabled_filter",
        "get_existing",
        "runs_list",
        "run_get_existing",
        "create_interval_agent_spawn",
        "update_name",
        "delete_existing",
        "toggle_disable",
        "run_missing",
    ] {
        let Some(db) = TestDb::open().await? else {
            return Ok(());
        };
        let case = Case::http(name)?;
        case.seed(&db).await?;
        insert_session(&db, TOKEN, "1 hour").await?;
        let door = BrowserDoor::new(&db)?;
        let mut request = case.request()?;
        let method = request.method().clone();
        request.extensions_mut().clear();
        request
            .headers_mut()
            .insert("cookie", format!("gobby_session={TOKEN}").parse()?);
        request
            .headers_mut()
            .insert("host", "127.0.0.1:60887".parse()?);
        let reply = door.send(request, peer).await?;
        case.assert_status(&reply);
        let mut expected = case.fixture["response"]["body"].clone();
        if name == "list_enabled_filter" {
            // The native list uses bounded pages. This recording fits on one page.
            expected["next_cursor"] = serde_json::Value::Null;
        }
        let actual = reply.json()?;
        case.assert_body(&expected, &actual);
        if method == Method::DELETE {
            let row = db
                .client
                .query_one("SELECT count(*) FROM cron_jobs", &[])
                .await?;
            assert_eq!(row.get::<_, i64>(0), 0, "{name}: deleted job remains");
        } else if name == "run_missing" {
            let row = db
                .client
                .query_one("SELECT count(*) FROM cron_runs", &[])
                .await?;
            assert_eq!(row.get::<_, i64>(0), 0, "{name}: missing job created a run");
        } else if method != Method::GET {
            let job = &actual["job"];
            let id: Uuid = job["id"]
                .as_str()
                .context("job ID in mutation response")?
                .parse()?;
            let row = db
                .client
                .query_one("SELECT to_jsonb(j) FROM cron_jobs j WHERE id = $1", &[&id])
                .await?;
            let stored: serde_json::Value = row.get(0);
            for key in ["name", "enabled", "action_config"] {
                assert_eq!(stored[key], job[key], "{name}: stored {key}");
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn browser_authority_is_route_and_class_bounded() -> Result<()> {
    let Some(db) = TestDb::open().await? else {
        return Ok(());
    };
    Case::http("list_all")?.seed_identity(&db).await?;
    seed_job(&db.client, JOB, db.project, "local", false, fixed_now()).await?;
    seed_job(
        &db.client,
        FOREIGN_JOB,
        db.other_project,
        "foreign",
        false,
        fixed_now(),
    )
    .await?;
    db.client.execute(
        "INSERT INTO cron_runs (id, cron_job_id, machine_id, triggered_at, started_at, status, scheduler_owner)
         VALUES ($1, $2, $5, now(), now(), 'running', 'fixture-owner'),
                ($3, $4, $5, now(), now(), 'running', 'fixture-owner')",
        &[&RUN, &JOB, &FOREIGN_RUN, &FOREIGN_JOB, &MACHINE],
    ).await?;
    let door = BrowserDoor::new(&db)?;
    let cookie = door.confined_cookie(db.project);
    let peer = PEER.parse()?;
    let foreign_job = format!("{JOBS}/{FOREIGN_JOB}");
    let foreign_runs = format!("{foreign_job}/runs");
    let reply = door
        .send(
            request(Method::GET, &foreign_runs, &cookie).body(Body::empty())?,
            peer,
        )
        .await?;
    assert_eq!(
        reply.status,
        StatusCode::NOT_FOUND,
        "GET {foreign_runs}: {:?}",
        reply.bytes
    );

    let reply = door
        .send(
            request(Method::GET, JOBS, &cookie).body(Body::empty())?,
            peer,
        )
        .await?;
    assert_eq!(
        reply.status,
        StatusCode::OK,
        "confined Cron list: {:?}",
        reply.bytes
    );
    let body = reply.json()?;
    let jobs = body["jobs"].as_array().expect("Cron job list");
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0]["id"], JOB.to_string());

    let job = format!("{JOBS}/{JOB}");
    let toggle = format!("{job}/toggle");
    let run = format!("{job}/run");
    let runs = format!("{job}/runs");
    let run_detail = format!("/api/cron/runs/{RUN}");
    let foreign_run = format!("/api/cron/runs/{FOREIGN_RUN}");
    let output = format!("{run_detail}/output");
    let foreign_output = format!("{foreign_run}/output");
    for (method, path, status) in [
        (Method::GET, job.as_str(), StatusCode::OK),
        (Method::GET, foreign_job.as_str(), StatusCode::NOT_FOUND),
        (Method::GET, runs.as_str(), StatusCode::OK),
        (Method::GET, run_detail.as_str(), StatusCode::OK),
        (Method::GET, foreign_run.as_str(), StatusCode::NOT_FOUND),
        (Method::GET, output.as_str(), StatusCode::CONFLICT),
        (Method::GET, foreign_output.as_str(), StatusCode::NOT_FOUND),
        (
            Method::GET,
            "/api/admin/cron/protected-runs",
            StatusCode::FORBIDDEN,
        ),
        (Method::POST, JOBS, StatusCode::FORBIDDEN),
        (Method::PATCH, job.as_str(), StatusCode::FORBIDDEN),
        (Method::DELETE, job.as_str(), StatusCode::FORBIDDEN),
        (Method::POST, toggle.as_str(), StatusCode::FORBIDDEN),
        (Method::POST, run.as_str(), StatusCode::FORBIDDEN),
    ] {
        let label = format!("{method} {path}");
        let reply = door
            .send(request(method, path, &cookie).body(Body::empty())?, peer)
            .await?;
        assert_eq!(reply.status, status, "{label}: {:?}", reply.bytes);
    }

    let req = request(Method::GET, JOBS, &cookie)
        .header("x-gobby-project-id", db.other_project.to_string())
        .body(Body::empty())?;
    assert_eq!(door.send(req, peer).await?.status, StatusCode::FORBIDDEN);
    let req = request(Method::GET, JOBS, &cookie).body(Body::empty())?;
    assert_eq!(
        door.send(req, "192.0.2.1:4000".parse()?).await?.status,
        StatusCode::FORBIDDEN
    );
    let unknown = format!("{cookie}x");
    let req = request(Method::GET, JOBS, &unknown).body(Body::empty())?;
    assert_eq!(door.send(req, peer).await?.status, StatusCode::UNAUTHORIZED);
    door.liveness.0.store(false, Ordering::SeqCst);
    let req = request(Method::GET, JOBS, &cookie).body(Body::empty())?;
    assert_eq!(door.send(req, peer).await?.status, StatusCode::UNAUTHORIZED);
    let rows = db
        .client
        .query("SELECT name, enabled FROM cron_jobs ORDER BY name", &[])
        .await?;
    let jobs: Vec<(String, bool)> = rows.iter().map(|row| (row.get(0), row.get(1))).collect();
    assert_eq!(
        jobs,
        [("foreign".to_owned(), true), ("local".to_owned(), true)]
    );
    Ok(())
}

#[tokio::test]
async fn ordinary_cookie_expiry_revocation_and_bearer_precedence() -> Result<()> {
    let Some(db) = TestDb::open().await? else {
        return Ok(());
    };
    Case::http("list_all")?.seed_identity(&db).await?;
    insert_session(&db, TOKEN, "1 hour").await?;
    insert_session(&db, "expired-cron-fixture", "-1 hour").await?;
    let door = BrowserDoor::new(&db)?;
    let cookie = format!("gobby_session={TOKEN}");
    let peer = PEER.parse()?;

    let reply = door
        .send(
            request(Method::GET, JOBS, &cookie).body(Body::empty())?,
            peer,
        )
        .await?;
    assert_eq!(reply.status, StatusCode::OK);
    let bearer = request(Method::GET, JOBS, &cookie)
        .header("authorization", "Bearer rejected-fixture")
        .body(Body::empty())?;
    assert_eq!(
        door.send(bearer, peer).await?.status,
        StatusCode::UNAUTHORIZED
    );
    let expired =
        request(Method::GET, JOBS, "gobby_session=expired-cron-fixture").body(Body::empty())?;
    assert_eq!(
        door.send(expired, peer).await?.status,
        StatusCode::UNAUTHORIZED
    );

    let revoked = db
        .client
        .execute(
            "DELETE FROM auth_sessions WHERE token_hash = $1",
            &[&token_hash(TOKEN)],
        )
        .await?;
    assert_eq!(revoked, 1);
    let reply = door
        .send(
            request(Method::GET, JOBS, &cookie).body(Body::empty())?,
            peer,
        )
        .await?;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    let row = db
        .client
        .query_one("SELECT count(*) FROM auth_sessions", &[])
        .await?;
    assert_eq!(
        row.get::<_, i64>(0),
        0,
        "the expired session was removed at admission"
    );
    Ok(())
}

#[tokio::test]
async fn origin_and_preflight_match_python() -> Result<()> {
    let Some(db) = TestDb::open().await? else {
        return Ok(());
    };
    let create = Case::http("create_interval_agent_spawn")?;
    create.seed_identity(&db).await?;
    insert_session(&db, TOKEN, "1 hour").await?;
    let door = BrowserDoor::new(&db)?;
    let cookie = format!("gobby_session={TOKEN}");
    let peer = PEER.parse()?;
    for (origin, allowed) in [
        ("http://localhost:5173", true),
        ("https://foreign.example.invalid", false),
    ] {
        let reply = door
            .send(
                request(Method::GET, JOBS, &cookie)
                    .header("origin", origin)
                    .body(Body::empty())?,
                peer,
            )
            .await?;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(
            reply
                .headers
                .get("access-control-allow-origin")
                .map(|value| value.to_str())
                .transpose()?,
            allowed.then_some(origin)
        );
        let preflight = Request::builder()
            .method(Method::OPTIONS)
            .uri(JOBS)
            .header("origin", origin)
            .header("access-control-request-method", "POST")
            .header("access-control-request-headers", "content-type")
            .body(Body::empty())?;
        let reply = door.send(preflight, peer).await?;
        let status = if allowed {
            StatusCode::OK
        } else {
            StatusCode::BAD_REQUEST
        };
        assert_eq!(reply.status, status, "preflight for {origin}");
        assert_eq!(
            reply
                .headers
                .get("access-control-allow-origin")
                .map(|value| value.to_str())
                .transpose()?,
            allowed.then_some(origin)
        );
        assert_eq!(reply.headers["access-control-allow-credentials"], "true");
    }
    let mut mutation = create.request()?;
    mutation.extensions_mut().clear();
    mutation.headers_mut().insert("cookie", cookie.parse()?);
    mutation
        .headers_mut()
        .insert("origin", "https://foreign.example.invalid".parse()?);
    let reply = door.send(mutation, peer).await?;
    create.assert_status(&reply);
    create.assert_body(&create.fixture["response"]["body"], &reply.json()?);
    assert!(reply.headers.get("access-control-allow-origin").is_none());

    let denied = Request::builder()
        .uri(JOBS)
        .header("origin", "http://localhost:5173")
        .body(Body::empty())?;
    let reply = door.send(denied, peer).await?;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        reply.headers["access-control-allow-origin"],
        "http://localhost:5173"
    );
    assert_eq!(reply.headers["access-control-allow-credentials"], "true");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn cookie_cron_survives_python_backend_loss_through_hub_and_node() -> Result<()> {
    use axum::Router;
    use axum::extract::ConnectInfo;
    use gobby_core::bootstrap::parse_hub_database_bootstrap;
    use gobby_daemon::state::NodeServices;
    use tokio::net::TcpListener;
    use tokio::task::JoinSet;

    let Some(db) = TestDb::open().await? else {
        return Ok(());
    };
    Case::http("list_all")?.seed_identity(&db).await?;
    insert_session(&db, TOKEN, "1 hour").await?;
    seed_job(
        &db.client,
        JOB,
        db.project,
        "node-relay-fixture",
        false,
        fixed_now(),
    )
    .await?;
    let hub = BrowserDoor::new(&db)?;
    let cookies = [
        format!("gobby_session={TOKEN}"),
        hub.confined_cookie(db.project),
    ];
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let address = listener.local_addr()?;
    let hub = Arc::new(hub.door);
    let app = Router::new().fallback({
        let hub = hub.clone();
        move |ConnectInfo(peer): ConnectInfo<SocketAddr>, request: Request<Body>| {
            let hub = hub.clone();
            async move { hub.handle(request, peer, false).await }
        }
    });
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
    });
    let bootstrap = parse_hub_database_bootstrap(&format!(
        "datastore_mode: remote\nhub_daemon_url: http://{address}\napi_key: synthetic-key\n"
    ))?
    .context("fixture bootstrap")?;
    let home = tempfile::tempdir()?;
    let (node, _claim) =
        NodeServices::prepare(&bootstrap, &home.path().join("bootstrap.yaml"), home.path())?
            .context("isolated node owner")?;
    let node = FrontDoor::node(node, false);
    let path = format!("{JOBS}/{JOB}");
    for cookie in &cookies {
        for door in [hub.as_ref(), &node] {
            let req = request(Method::GET, &path, cookie).body(Body::empty())?;
            let reply = door.handle(req, address, false).await;
            let status = reply.status();
            let bytes = to_bytes(reply.into_body(), 64 << 10).await?;
            assert_eq!(status, StatusCode::OK, "{path}: {bytes:?}");
            let body: serde_json::Value = serde_json::from_slice(&bytes)?;
            assert_eq!(body["job"]["id"], JOB.to_string());
        }
    }
    tasks.shutdown().await;
    Ok(())
}
