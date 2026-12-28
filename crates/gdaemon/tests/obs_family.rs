use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode, header::DATE};
use gobby_core::admission::{AgentClaims, InternalCall, ObjectScope};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, config_channel,
};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_core::telemetry::Telemetry;
use gobby_daemon::front_door::admission::agent::AuthorityUnavailable;
use gobby_daemon::front_door::admission::browser::{
    BrowserTestingOwner, BrowserTestingRegistry, CapabilityLiveness,
};
use gobby_daemon::front_door::admission::cookie::{SessionCookieVerifier, token_hash};
use gobby_daemon::front_door::auth::AuthState;
use gobby_daemon::front_door::compare::{CompareLog, log_path};
use gobby_daemon::front_door::cors::CorsPolicy;
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::proxy::client_for;
use gobby_daemon::front_door::registry::FAMILIES;
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::startup::StartForm;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use uuid::{Uuid, uuid};

use crate::common;
use crate::cron_browser::http::{Case, MACHINE, Reply};
use crate::cron_fixture::TestDb;

#[path = "obs_family/metrics_tools.rs"]
mod metrics_tools;
#[cfg(unix)]
#[path = "obs_family/operator_tools.rs"]
mod operator_tools;
#[path = "obs_family/prometheus.rs"]
mod prometheus;
#[path = "obs_family/usage_ledger.rs"]
mod usage_ledger;

const USER: Uuid = uuid!("21000000-0000-4000-8000-000000000001");
const SESSION: Uuid = uuid!("21000000-0000-4000-8000-000000000003");
const OWN_SESSION: Uuid = uuid!("0b5e0000-0000-4000-8000-0000000019a1");
const FOREIGN_SESSION: Uuid = uuid!("0b5e0000-0000-4000-8000-0000000019a2");
const TOKEN: &str = "obs-admin-session-fixture";
const NOW: f64 = 1_700_000_000.0;
const PEER: &str = "127.0.0.1:4000";

/// The admin reads OBS claims natively.
const CLAIMED_GETS: &[&str] = &[
    "/api/admin/status",
    "/api/admin/config",
    "/api/admin/stats",
    "/api/admin/tokens/timeseries",
    "/api/admin/usage",
    "/api/admin/usage/ledger",
];

/// The trace a confined caller owns, at the path the owed detail gap case requests.
const OWN_TRACE: &str = "0b5e0000000000000000000000000d01";

/// The metric, retained trace and unmodeled observation reads OBS claims natively.
const CLAIMED_READS: &[&str] = &[
    "/api/metrics/current",
    "/api/metrics/snapshots",
    "/api/traces",
    "/api/traces/0b5e0000000000000000000000000d01",
    "/api/observations/unmodeled",
];

/// Recorded metric and trace cases that need no rows, or no spans.
const EMPTY_WORLD_CASES: &[&str] = &[
    "obs_metrics_current_none",
    "obs_metrics_current_operator",
    "obs_metrics_snapshots_hours_zero",
    "obs_metrics_snapshots_limit_over",
    "obs_metrics_snapshots_none",
    "obs_traces_empty",
    "obs_traces_limit_zero",
    "obs_traces_none",
    "obs_trace_missing",
    "obs_trace_none",
];

/// Recorded metric and trace cases over the shared snapshot and span seeds.
const SEEDED_WORLD_CASES: &[&str] = &[
    "obs_metrics_snapshots_oldest",
    "obs_traces_list",
    "obs_traces_list_project",
    "obs_traces_by_session",
    "obs_traces_list_error_status",
    "obs_trace_detail",
];

/// Recorded v3 cases that share one database: their seeds use distinct projects.
const SHARED_DB_CASES: &[&str] = &[
    "obs_admin_config_operator",
    "obs_admin_config_none",
    "obs_admin_stats_days_out_of_range",
    "obs_admin_stats_none",
    "obs_tokens_timeseries_bad_granularity",
    "obs_tokens_timeseries_none",
    "obs_usage_fallback_malformed_project",
    "obs_usage_hours_out_of_range",
    "obs_usage_none",
    "obs_tokens_timeseries_hourly",
    "obs_tokens_timeseries_half_hour",
    "obs_usage_project",
];

const OBS_PATHS: &[&str] = &[
    "/api/admin/metrics",
    "/api/admin/status",
    "/api/admin/config",
    "/api/admin/stats",
    "/api/admin/usage",
    "/api/admin/usage/ledger",
    "/api/metrics/current",
    "/api/metrics/snapshots",
    "/api/traces",
    "/api/feedback/status",
    "/api/observations/unmodeled",
];

async fn answer(door: &FrontDoor, uri: &str) -> (StatusCode, HeaderMap, Bytes) {
    let request = Request::get(uri).body(Body::empty()).expect("OBS request");
    let peer = SocketAddr::from((Ipv4Addr::LOCALHOST, 41000));
    let (mut parts, body) = door.handle(request, peer, false).await.into_parts();
    parts.headers.remove(DATE);
    let body = to_bytes(body, 4096).await.expect("OBS response body");
    (parts.status, parts.headers, body)
}

#[tokio::test]
async fn obs_claims_only_its_native_reads_with_their_browser_scope() {
    let obs = FAMILIES
        .iter()
        .find(|family| family.name() == "obs")
        .expect("OBS family is registered");
    let scope = obs
        .browser_scope()
        .expect("OBS serves its claimed reads to confined browsers");
    let trace_detail = format!("/api/traces/{OWN_TRACE}");
    for path in OBS_PATHS
        .iter()
        .copied()
        .chain(["/api/admin/tokens/timeseries", trace_detail.as_str()])
    {
        let claimed = obs
            .route_claims()
            .iter()
            .any(|claim| claim.matches(&Method::GET, path, false));
        assert_eq!(
            claimed,
            CLAIMED_GETS.contains(&path)
                || CLAIMED_READS.contains(&path)
                || path == "/api/admin/metrics",
            "GET {path} claim"
        );
        if claimed {
            // Unmodeled observations carry no project, so a confined browser is refused
            // there (coordinator ruling 3a6863d1); the status serves the whole daemon,
            // so it is refused too (ruling 3067013c). Every other read is project-scoped.
            let expected = if matches!(path, UNMODELED | "/api/admin/status" | "/api/admin/metrics")
            {
                ObjectScope::Refuse
            } else {
                ObjectScope::ProjectSelector
            };
            assert_eq!(
                scope.object_scope(&Method::GET, path),
                Some(expected),
                "GET {path} scope"
            );
            for method in [Method::POST, Method::PUT, Method::DELETE] {
                assert!(
                    !obs.route_claims()
                        .iter()
                        .any(|claim| claim.matches(&method, path, false)),
                    "{method} {path} stays with Python"
                );
            }
        }
    }
}

#[tokio::test]
async fn obs_dormant_has_exact_inventory_and_single_health_owner() {
    let mut obs_families = FAMILIES.iter().filter(|family| family.name() == "obs");
    let obs = obs_families.next().expect("OBS family is registered");
    assert!(obs_families.next().is_none(), "OBS registration is unique");
    assert_eq!(obs.default_backend(), RouteBackend::Proxy);
    assert!(obs.prefixes().is_empty());
    assert!(!obs.router().has_routes());
    let health_owners: Vec<_> = FAMILIES
        .iter()
        .filter(|family| {
            family.prefixes().contains(&"/api/health")
                || family
                    .route_claims()
                    .iter()
                    .any(|claim| claim.matches(&Method::GET, "/api/health", false))
        })
        .map(|family| family.name())
        .collect();
    assert_eq!(health_owners, ["health"]);

    let without_obs: Vec<&dyn RouteFamily<FrontDoorState>> = FAMILIES
        .iter()
        .copied()
        .filter(|family| family.name() != "obs")
        .collect();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind OBS test worker");
    let upstream = listener.local_addr().expect("OBS test worker address");
    let worker = tokio::spawn(async move {
        let app = Router::new().fallback(|request: Request<Body>| async move {
            format!("{} {}", request.method(), request.uri())
        });
        axum::serve(listener, app)
            .await
            .expect("serve OBS test worker");
    });

    let home = tempfile::tempdir().expect("isolated compare home");
    let auth = Arc::new(
        AuthState::new("synthetic-obs-auth".into(), None, Default::default()).expect("OBS auth"),
    );
    for (forwards, target) in [(true, upstream), (false, common::refused_addr().await)] {
        let mut state = FrontDoorState::new(target, BackendState::Down, Arc::clone(&auth));
        if !forwards {
            state.client = client_for(StartForm::NoWorker);
        }
        state.compare_log = Some(Arc::new(
            CompareLog::open(home.path()).expect("compare log"),
        ));
        let defaults = BTreeMap::new();
        let baseline = FrontDoor::new(
            state.clone(),
            RouteTable::new(&without_obs, &defaults, &state),
        );
        for (routes, claims_active) in [
            (defaults, false),
            (
                BTreeMap::from([("obs".to_owned(), RouteBackend::Native)]),
                true,
            ),
            (
                BTreeMap::from([("obs".to_owned(), RouteBackend::Compare)]),
                true,
            ),
        ] {
            let door = FrontDoor::new(state.clone(), RouteTable::new(FAMILIES, &routes, &state));
            // The claimed reads leave the Compare leg until ruling S5.
            for path in OBS_PATHS.iter().filter(|path| {
                !(claims_active
                    && (CLAIMED_GETS.contains(*path)
                        || CLAIMED_READS.contains(*path)
                        || **path == "/api/admin/metrics"))
            }) {
                let uri = format!("{path}?limit=1&tag=%20");
                let expected = answer(&baseline, &uri).await;
                let expected_status = match (forwards, *path) {
                    (true, _) => StatusCode::OK,
                    (false, "/api/feedback/status") => StatusCode::SERVICE_UNAVAILABLE,
                    (false, _) => StatusCode::NOT_FOUND,
                };
                assert_eq!(expected.0, expected_status, "baseline GET {uri}");
                if forwards {
                    assert_eq!(expected.2, Bytes::from(format!("GET {uri}")));
                }
                assert_eq!(answer(&door, &uri).await, expected, "GET {uri}, {routes:?}");
            }
        }
    }
    assert!(
        std::fs::read(log_path(home.path()))
            .expect("read compare log")
            .is_empty(),
        "dormant OBS requests never enter compare dispatch"
    );
    worker.abort();
}

struct Liveness(AtomicBool);

impl CapabilityLiveness for Liveness {
    fn try_is_live<'a>(
        &'a self,
        _claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async { Ok(self.0.load(Ordering::SeqCst)) })
    }
}

/// A front door with OBS native over one isolated database. OBS keeps its pool once per
/// process, so each test function opens exactly one database.
struct ObsDoor {
    door: FrontDoor,
    registry: Arc<BrowserTestingRegistry>,
}

impl ObsDoor {
    async fn new(db: &TestDb) -> Result<Self> {
        Self::with_metrics(db, true, true, None).await
    }

    async fn with_metrics(
        db: &TestDb,
        metrics_enabled: bool,
        prometheus_enabled: bool,
        python: Option<Arc<dyn InternalCall>>,
    ) -> Result<Self> {
        Self::with_metrics_owner(db, metrics_enabled, prometheus_enabled, python, None).await
    }

    async fn with_metrics_owner(
        db: &TestDb,
        metrics_enabled: bool,
        prometheus_enabled: bool,
        python: Option<Arc<dyn InternalCall>>,
        owner: Option<gobby_obs::MetricsOwner>,
    ) -> Result<Self> {
        let pool = Arc::new(Pool::build(
            db.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-obs-admin-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?);
        // The recording daemon ran with test_mode set.
        let (config_publisher, config) = config_channel(ConfigEpoch {
            revision: 1,
            active_values: Arc::new(serde_json::Map::from_iter([
                ("test_mode".to_owned(), json!(true)),
                (
                    "telemetry.metrics_enabled".to_owned(),
                    json!(metrics_enabled),
                ),
                (
                    "telemetry.exporter.prometheus_enabled".to_owned(),
                    json!(prometheus_enabled),
                ),
            ])),
        });
        let mut extensions = Extensions::new();
        if let Some(python) = python {
            extensions.insert(python);
        }
        if let Some(owner) = owner {
            extensions.insert(owner);
        }
        extensions.insert(gobby_obs::MetricsStarted(
            Instant::now() - Duration::from_secs(45),
        ));
        let ctx = FamilyContext::new(ContextParts {
            publisher: FamilyContext::unconfigured().publisher(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(Arc::clone(&pool)),
            config,
            home: Default::default(),
            degraded: DegradedServices::default(),
            config_publisher,
            startup: None,
            extensions,
        });
        RouteFamily::<FrontDoorState>::start(&gobby_obs::OBS, &ctx)
            .await
            .map_err(|error| anyhow::anyhow!("OBS start: {error:?}"))?;
        let registry = Arc::new(BrowserTestingRegistry::with_clock(Arc::new(|| NOW)));
        let auth = Arc::new(AuthState::new(
            "fixture-secret".into(),
            None,
            Default::default(),
        )?);
        let mut state = FrontDoorState::new("127.0.0.1:1".parse()?, BackendState::Down, auth)
            .with_session_cookies(Arc::new(SessionCookieVerifier::new(pool)))
            .with_browser_testing(
                BrowserTestingOwner::Native,
                Arc::clone(&registry),
                Arc::new(Liveness(AtomicBool::new(true))),
            )
            .with_cors(CorsPolicy::default());
        state.context = Arc::new(ctx);
        let table = RouteTable::new(
            FAMILIES,
            &BTreeMap::from([("obs".into(), RouteBackend::Native)]),
            &state,
        );
        Ok(Self {
            door: FrontDoor::new(state, table),
            registry,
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

    async fn get(&self, uri: &str, cookie: Option<&str>) -> Result<Reply> {
        let mut request = Request::get(uri).header("host", "127.0.0.1:60887");
        if let Some(cookie) = cookie {
            request = request.header("cookie", cookie);
        }
        self.request(request.body(Body::empty())?).await
    }

    async fn request(&self, request: Request<Body>) -> Result<Reply> {
        let (parts, body) = self
            .door
            .handle(request, PEER.parse()?, false)
            .await
            .into_parts();
        Ok(Reply {
            status: parts.status,
            headers: parts.headers,
            bytes: to_bytes(body, 1 << 20).await?,
        })
    }
}

async fn open_db() -> Result<TestDb> {
    TestDb::open()
        .await?
        .context("OBS admin projections need DATABASE_URL on the isolated test hub")
}

/// The corpus identity rows and the operator's class A browser session, which reads every
/// project as Python serves it. Seeded once per database.
async fn seed_operator(db: &TestDb) -> Result<()> {
    db.client
        .execute(
            "INSERT INTO users (id, email, name, password_hash)
             VALUES ($1, 'obs-test@example.invalid', 'OBS fixture', 'fixture')",
            &[&USER],
        )
        .await?;
    db.client
        .execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
            &[&MACHINE, &USER],
        )
        .await?;
    seed_operator_session(db).await
}

async fn seed_operator_session(db: &TestDb) -> Result<()> {
    db.client
        .execute(
            "INSERT INTO auth_sessions (id, user_id, token_hash, expires_at)
             VALUES (gen_random_uuid(), $1, $2, now() + interval '1 hour')",
            &[&USER, &token_hash(TOKEN)],
        )
        .await?;
    Ok(())
}

/// Seeds the case's own project and rows; the identity rows are seeded once per database.
async fn seed_case(db: &TestDb, case: &Case) -> Result<()> {
    let Some(seeds) = case.fixture["seed"].as_array() else {
        return Ok(());
    };
    if seeds.iter().any(|seed| seed.get("project").is_some()) {
        let name = case.fixture["name"].as_str().context("case name")?;
        db.client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1, $2)",
                &[&case.project, &name],
            )
            .await?;
    }
    case.seed_rows(db).await
}

fn case_uri(case: &Case) -> Result<String> {
    let request = case.request()?;
    Ok(request.uri().to_string())
}

async fn assert_case(door: &ObsDoor, case: &Case) -> Result<()> {
    let cookie = format!("gobby_session={TOKEN}");
    let cookie = match case.fixture["credential"].as_str() {
        Some("operator") => Some(cookie.as_str()),
        Some("none") => None,
        other => anyhow::bail!("unexpected credential {other:?}"),
    };
    let reply = door.get(&case_uri(case)?, cookie).await?;
    case.assert_status(&reply);
    case.assert_body(&case.fixture["response"]["body"], &reply.json()?);
    Ok(())
}

#[tokio::test]
async fn admin_rule_stats_count_a_block_once_across_ingress_replay() -> Result<()> {
    let db = open_db().await?;
    seed_operator(&db).await?;
    crate::hooks_ingress::run_block_and_replay(db.url()).await;
    let door = ObsDoor::new(&db).await?;
    let cookie = format!("gobby_session={TOKEN}");
    let reply = door.get("/api/admin/stats", Some(&cookie)).await?;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        reply.json()?["metrics"]["rules"],
        json!({
            "block_count": 1,
            "top_5": [{"name": "synthetic-ingress-deny-recursive-remove", "blocks": 1}],
        })
    );
    Ok(())
}

#[tokio::test]
async fn admin_projections_match_python() -> Result<()> {
    let db = open_db().await?;
    let mut cases = Vec::new();
    for name in SHARED_DB_CASES {
        cases.push(Case::load((*name).to_owned())?);
    }
    seed_operator(&db).await?;
    for case in &cases {
        seed_case(&db, case).await?;
    }
    let door = ObsDoor::new(&db).await?;
    for case in &cases {
        assert_case(&door, case).await?;
    }
    Ok(())
}

#[tokio::test]
async fn admin_stats_project_matches_python() -> Result<()> {
    // Its memory and metric sections count every project, so it owns its database.
    let db = open_db().await?;
    let case = Case::load("obs_admin_stats_project".to_owned())?;
    seed_operator(&db).await?;
    seed_case(&db, &case).await?;
    let door = ObsDoor::new(&db).await?;
    assert_case(&door, &case).await
}

async fn seed_project_keyed_rows(db: &TestDb) -> Result<()> {
    seed_operator(db).await?;
    for (session, project, seq) in [
        (OWN_SESSION, db.project, 1_i32),
        (FOREIGN_SESSION, db.other_project, 1_i32),
    ] {
        db.client
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status,
                     seq_num, created_at, updated_at)
                 VALUES ($1, $2, $3, 'claude', $4, 'active', $5, now(), now())",
                &[&session, &session.to_string(), &MACHINE, &project, &seq],
            )
            .await?;
    }
    // Own 10, global 5 (no project), foreign 2000.
    for (session, project, message, input, output, at) in [
        (
            OWN_SESSION,
            Some(db.project),
            "own",
            10_i32,
            0_i32,
            "2026-08-01T12:00:00Z",
        ),
        (OWN_SESSION, None, "global", 0, 5, "2026-08-01T12:30:00Z"),
        (
            FOREIGN_SESSION,
            Some(db.other_project),
            "foreign",
            1000,
            1000,
            "2026-08-01T12:00:00Z",
        ),
    ] {
        db.client
            .execute(
                "INSERT INTO token_events (session_id, project_id, message_id, source, origin,
                     model, input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens,
                     api_calls, event_at)
                 VALUES ($1, $2, $3, 'claude', 'transcript', 'synthetic-model-alpha', $4, $5,
                     0, 0, 1, $6::text::timestamptz)",
                &[&session, &project, &message, &input, &output, &at],
            )
            .await?;
    }
    Ok(())
}

fn at(body: &Value, path: &[&str]) -> Value {
    path.iter().fold(body, |value, key| &value[*key]).clone()
}

#[tokio::test]
async fn project_keyed_surfaces_filter_before_projection() -> Result<()> {
    let db = open_db().await?;
    seed_project_keyed_rows(&db).await?;
    let door = ObsDoor::new(&db).await?;
    let confined = door.confined_cookie(db.project);
    let operator = format!("gobby_session={TOKEN}");
    let fixtures = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/contracts/fixtures/obs/caller_cases.jsonl"),
    )?;
    let mut checked = 0;
    for line in fixtures.lines() {
        let fixture: Value = serde_json::from_str(line)?;
        if fixture["classification"] != "d84_confined_filter" {
            continue;
        }
        if !CLAIMED_GETS.contains(&fixture["request"]["path"].as_str().unwrap_or_default()) {
            continue;
        }
        let name = fixture["name"].as_str().context("gap case name")?;
        let mut uri = fixture["request"]["path"]
            .as_str()
            .context("gap case path")?
            .to_owned();
        let query = fixture["query"].as_object().context("gap case query")?;
        for (index, (key, value)) in query.iter().enumerate() {
            let separator = if index == 0 { '?' } else { '&' };
            let value = match value.as_str() {
                Some(value) => value.to_owned(),
                None => value.to_string(),
            };
            uri.push_str(&format!("{separator}{key}={value}"));
        }
        let path: Vec<&str> = fixture["response"]["projection"]["path"]
            .as_array()
            .context("gap case projection")?
            .iter()
            .filter_map(Value::as_str)
            .collect();
        let reply = door.get(&uri, Some(&confined)).await?;
        assert_eq!(reply.status, StatusCode::OK, "{name}: confined status");
        let body = reply.json()?;
        assert_eq!(
            at(&body, &path),
            fixture["response"]["projection"]["value"],
            "{name}: confined projection counts only own and global rows"
        );
        let control = door.get(&uri, Some(&operator)).await?;
        assert_eq!(control.status, StatusCode::OK, "{name}: operator status");
        let all_projects = match name {
            "obs_gap_admin_stats" => json!(2),
            "obs_gap_tokens_timeseries" => {
                json!([{"timestamp": "2026-08-01T12:00:00Z", "tokens_spent": 2015}])
            }
            "obs_gap_usage" => json!(1010),
            _ => anyhow::bail!("missing operator expectation for {name}"),
        };
        assert_eq!(
            at(&control.json()?, &path),
            all_projects,
            "{name}: the operator projection includes the seeded foreign rows"
        );
        checked += 1;
    }
    assert_eq!(checked, 3, "stats, tokens timeseries and usage gap cases");

    let config = door.get("/api/admin/config", Some(&confined)).await?;
    assert_eq!(config.status, StatusCode::OK, "confined config");
    assert_eq!(config.json()?["status"], json!("success"));

    for path in CLAIMED_GETS {
        let foreign = door
            .get(
                &format!("{path}?project_id={}", db.other_project),
                Some(&confined),
            )
            .await?;
        assert_eq!(
            foreign.status,
            StatusCode::FORBIDDEN,
            "GET {path}: a foreign selector is refused"
        );
    }
    Ok(())
}

#[tokio::test]
async fn metric_trace_projections_match_python() -> Result<()> {
    let db = open_db().await?;
    seed_operator(&db).await?;
    let door = ObsDoor::new(&db).await?;
    let cookie = format!("gobby_session={TOKEN}");
    let current = door.get("/api/metrics/current", Some(&cookie)).await?;
    assert_eq!(current.status, StatusCode::OK);
    assert!(
        current.json()?["uptime_seconds"]
            .as_f64()
            .is_some_and(|uptime| uptime >= 45.0),
        "current metrics must use the process clock shared with snapshots"
    );
    // These run before any snapshot or span exists.
    for name in EMPTY_WORLD_CASES {
        assert_case(&door, &Case::load((*name).to_owned())?).await?;
    }
    let mut cases = Vec::new();
    for name in SEEDED_WORLD_CASES {
        cases.push(Case::load((*name).to_owned())?);
    }
    for case in &cases {
        seed_case(&db, case).await?;
    }
    for case in &cases {
        assert_case(&door, case).await?;
    }
    Ok(())
}

#[tokio::test]
async fn current_metrics_overlays_the_newest_python_snapshot_with_the_backend_down() -> Result<()> {
    let db = open_db().await?;
    seed_operator(&db).await?;
    let door = ObsDoor::new(&db).await?;
    let telemetry = Telemetry::global();
    telemetry.inc_counter(
        "obs_fixture_live_total",
        &[("project", "private-observability-fixture")],
        7,
    );
    let older = json!({
        "counters": {"obs_fixture_old_total": {"value": 12, "labels": {}}},
        "gauges": {},
        "histograms": {},
        "uptime_seconds": 120,
    });
    let newest = json!({
        "counters": {
            "obs_fixture_live_total": {"value": 90, "labels": {}},
            "obs_fixture_python_total": {"value": 3, "labels": {}},
        },
        "gauges": {"obs_fixture_python_gauge": {"value": 9, "labels": {}}},
        "histograms": {
            "obs_fixture_python_seconds": {"count": 2, "sum": 1.5, "buckets": {}, "labels": {}},
        },
        "uptime_seconds": 10_000,
    });
    db.client
        .execute(
            "INSERT INTO metric_snapshots (timestamp, metrics_json) VALUES
             (now() - interval '2 minutes', $1), (now() - interval '1 minute', $2)",
            &[&older, &newest],
        )
        .await?;

    let cookie = format!("gobby_session={TOKEN}");
    let case = Case::load("obs_metrics_current_operator".to_owned())?;
    let reply = door.get(&case_uri(&case)?, Some(&cookie)).await?;
    case.assert_status(&reply);
    let metrics = reply.json()?;
    assert_eq!(
        metrics["counters"]["obs_fixture_live_total"],
        json!({"value": 7, "labels": {}})
    );
    assert_eq!(
        metrics["counters"]["obs_fixture_python_total"],
        newest["counters"]["obs_fixture_python_total"]
    );
    assert_eq!(
        metrics["gauges"]["obs_fixture_python_gauge"],
        newest["gauges"]["obs_fixture_python_gauge"]
    );
    assert_eq!(
        metrics["histograms"]["obs_fixture_python_seconds"],
        newest["histograms"]["obs_fixture_python_seconds"]
    );
    assert!(metrics["counters"].get("obs_fixture_old_total").is_none());
    assert!(
        metrics["uptime_seconds"]
            .as_f64()
            .is_some_and(|n| (0.0..10_000.0).contains(&n))
    );
    assert!(
        !metrics
            .to_string()
            .contains("private-observability-fixture")
    );
    Ok(())
}

#[tokio::test]
async fn prometheus_retains_documented_native_dimensions_with_the_backend_down() -> Result<()> {
    let db = open_db().await?;
    seed_operator(&db).await?;
    let door = ObsDoor::new(&db).await?;
    let telemetry = Telemetry::global();
    telemetry.inc_counter(
        "automation_events_total",
        &[
            ("component", "cron"),
            ("outcome", "fired"),
            ("project", "private-observability-fixture"),
        ],
        7,
    );

    let cookie = format!("gobby_session={TOKEN}");
    let case = Case::load("obs_admin_metrics_operator".to_owned())?;
    let reply = door.get(&case_uri(&case)?, Some(&cookie)).await?;
    prometheus::assert_recorded_response(&case, &reply);
    let body = std::str::from_utf8(&reply.bytes)?;
    assert_eq!(
        body.lines()
            .filter(|line| *line == "# TYPE automation_events_total counter")
            .count(),
        1
    );
    let label_set = "automation_events_total{component=\"cron\",outcome=\"fired\"} ";
    let value = body
        .lines()
        .find_map(|line| line.strip_prefix(label_set))
        .ok_or_else(|| anyhow::anyhow!("missing cron fired series"))?;
    assert_eq!(value.parse::<f64>()?, 7.0);
    assert!(!body.contains("private-observability-fixture"));
    Ok(())
}

const SPAN_SESSION: &str = "0b5e0000-0000-4000-8000-0000000021a5";
const FOREIGN_ROOT_TRACE: &str = "0b5e0000000000000000000000002102";
const ORPHAN_TRACE: &str = "0b5e0000000000000000000000002103";
const FOREIGN_SESSION_TRACE: &str = "0b5e0000000000000000000000002105";
const SPAN_EPOCH_NS: i64 = 1_763_629_200_000_000_000;

/// Own, foreign and global spans for the confined trace reads:
/// - the own trace has an own root and a foreign child with the same start time and session;
/// - the foreign-root trace has a foreign root whose own child starts earlier;
/// - the orphan trace has no root span (each span names a parent) and no attributes;
/// - the foreign-session trace is a foreign root in the own trace's session.
async fn seed_confined_spans(db: &TestDb) -> Result<()> {
    let own = json!({"project_id": db.project.to_string(), "session_id": SPAN_SESSION});
    let foreign = json!({"project_id": db.other_project.to_string(), "session_id": SPAN_SESSION});
    let own_only = json!({"project_id": db.project.to_string()});
    let foreign_only = json!({"project_id": db.other_project.to_string()});
    let spans = [
        (
            "0b5e0000000021a1",
            OWN_TRACE,
            None,
            "synthetic.own.root",
            0,
            Some(&own),
        ),
        (
            "0b5e0000000021a2",
            OWN_TRACE,
            Some("0b5e0000000021a1"),
            "synthetic.foreign.child",
            0,
            Some(&foreign),
        ),
        (
            "0b5e0000000021b1",
            FOREIGN_ROOT_TRACE,
            None,
            "synthetic.foreign.root",
            1_000,
            Some(&foreign_only),
        ),
        (
            "0b5e0000000021b2",
            FOREIGN_ROOT_TRACE,
            Some("0b5e0000000021b1"),
            "synthetic.own.child",
            900,
            Some(&own_only),
        ),
        (
            "0b5e0000000021c1",
            ORPHAN_TRACE,
            Some("0b5e0000000021cf"),
            "synthetic.orphan.first",
            2_000,
            None,
        ),
        (
            "0b5e0000000021c2",
            ORPHAN_TRACE,
            Some("0b5e0000000021c1"),
            "synthetic.orphan.second",
            2_100,
            None,
        ),
        (
            "0b5e0000000021e1",
            FOREIGN_SESSION_TRACE,
            None,
            "synthetic.foreign.session",
            3_000,
            Some(&foreign),
        ),
    ];
    for (span_id, trace_id, parent, name, offset, attributes) in spans {
        let start = SPAN_EPOCH_NS + offset * 1_000_000;
        let attributes = attributes.map(Value::to_string);
        db.client
            .execute(
                "INSERT INTO spans (span_id, trace_id, parent_span_id, name, kind, start_time_ns, \
                 end_time_ns, status, attributes_json, events_json) \
                 VALUES ($1, $2, $3, $4, 'INTERNAL', $5, $6, 'OK', ($7::text)::jsonb, '[]')",
                &[
                    &span_id,
                    &trace_id,
                    &parent,
                    &name,
                    &start,
                    &(start + 15_000),
                    &attributes,
                ],
            )
            .await?;
    }
    db.client
        .execute(
            "INSERT INTO metric_snapshots (metrics_json) VALUES \
             ('{\"counters\": {}, \"gauges\": {}, \"histograms\": {}, \"uptime_seconds\": 1.0}')",
            &[],
        )
        .await?;
    Ok(())
}

fn trace_ids(body: &Value) -> Vec<&str> {
    body["traces"]
        .as_array()
        .map(|traces| {
            traces
                .iter()
                .filter_map(|trace| trace["trace_id"].as_str())
                .collect()
        })
        .unwrap_or_default()
}

fn span_ids(body: &Value) -> Vec<&str> {
    body["spans"]
        .as_array()
        .map(|spans| {
            spans
                .iter()
                .filter_map(|span| span["span_id"].as_str())
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::test]
async fn metric_trace_reads_serve_confined_callers() -> Result<()> {
    let db = open_db().await?;
    seed_operator(&db).await?;
    seed_confined_spans(&db).await?;
    let door = ObsDoor::new(&db).await?;
    let confined = door.confined_cookie(db.project);
    let operator = format!("gobby_session={TOKEN}");
    let confined = Some(confined.as_str());
    let operator = Some(operator.as_str());

    // Snapshots and current carry no project: a confined caller reads what the operator reads.
    let snapshots = "/api/metrics/snapshots?hours=24";
    let own = door.get(snapshots, confined).await?;
    assert_eq!(
        own.status,
        StatusCode::OK,
        "obs_gap_snapshots: confined status"
    );
    let own = own.json()?;
    assert_eq!(
        own["count"],
        json!(1),
        "obs_gap_snapshots: the seeded snapshot"
    );
    assert_eq!(
        own,
        door.get(snapshots, operator).await?.json()?,
        "obs_gap_snapshots: parity"
    );
    let telemetry = Telemetry::global();
    telemetry.inc_counter("synthetic_sample", &[("project_id", "own")], 1);
    telemetry.inc_counter("synthetic_sample", &[("project_id", "foreign")], 3);
    let current = door.get("/api/metrics/current", confined).await?;
    assert_eq!(
        current.status,
        StatusCode::OK,
        "obs_gap_current: confined status"
    );
    let keys = |body: &Value| -> Vec<String> {
        body.as_object()
            .map(|body| body.keys().cloned().collect())
            .unwrap_or_default()
    };
    let current = current.json()?;
    assert_eq!(
        keys(&current),
        ["counters", "gauges", "histograms", "uptime_seconds"],
        "obs_gap_current: Python's top-level shape"
    );
    let operator_current = door.get("/api/metrics/current", operator).await?;
    assert_eq!(operator_current.status, StatusCode::OK);
    let operator_current = operator_current.json()?;
    assert_eq!(
        keys(&current),
        keys(&operator_current),
        "obs_gap_current: parity"
    );
    let sample = json!({"value": 4, "labels": {}});
    assert_eq!(current["counters"]["synthetic_sample"], sample);
    assert_eq!(operator_current["counters"]["synthetic_sample"], sample);

    // A trace is the confined caller's when its root span is own or global; every span a
    // detail returns passes the same test, and totals count only those spans.
    let list = door.get("/api/traces", confined).await?;
    assert_eq!(
        list.status,
        StatusCode::OK,
        "obs_gap_traces_list: confined status"
    );
    let list = list.json()?;
    assert_eq!(
        trace_ids(&list),
        [ORPHAN_TRACE, OWN_TRACE],
        "confined trace list"
    );
    assert_eq!(
        list["total"],
        json!(3),
        "confined total counts the visible spans"
    );
    let own_root = &list["traces"][1];
    assert_eq!(own_root["id"], json!("0b5e0000000021a1"));
    assert_eq!(own_root["project_id"], json!(db.project.to_string()));
    assert_eq!(own_root["duration_ms"], json!(0.01));
    assert_eq!(
        list["traces"][0]["id"],
        json!("0b5e0000000021c1"),
        "an orphan lists its first span"
    );

    let page = door
        .get("/api/traces?limit=1&offset=1", confined)
        .await?
        .json()?;
    assert_eq!(trace_ids(&page), [OWN_TRACE], "the page follows the filter");
    assert_eq!(page["total"], json!(3));
    assert_eq!(
        (page["limit"].clone(), page["offset"].clone()),
        (json!(1), json!(1))
    );

    let by_session = format!("/api/traces?session_id={SPAN_SESSION}");
    let session = door.get(&by_session, confined).await?.json()?;
    assert_eq!(
        trace_ids(&session),
        [OWN_TRACE],
        "a foreign trace in the same session is hidden"
    );
    assert_eq!(
        session["total"],
        json!(1),
        "the session total follows the filter"
    );

    let own_selector = format!("/api/traces?project_id={}", db.project);
    let selected = door.get(&own_selector, confined).await?.json()?;
    assert_eq!(
        trace_ids(&selected),
        [ORPHAN_TRACE, OWN_TRACE],
        "the own selector narrows nothing more"
    );

    let detail = door
        .get(&format!("/api/traces/{OWN_TRACE}"), confined)
        .await?;
    assert_eq!(
        detail.status,
        StatusCode::OK,
        "obs_gap_traces_detail: confined status"
    );
    let detail = detail.json()?;
    assert_eq!(
        span_ids(&detail),
        ["0b5e0000000021a1"],
        "the foreign child span is withheld"
    );
    assert_eq!(detail["root_span"]["span_id"], json!("0b5e0000000021a1"));
    let orphan = door
        .get(&format!("/api/traces/{ORPHAN_TRACE}"), confined)
        .await?
        .json()?;
    assert_eq!(span_ids(&orphan), ["0b5e0000000021c1", "0b5e0000000021c2"]);
    assert_eq!(
        orphan["root_span"]["span_id"],
        json!("0b5e0000000021c1"),
        "the first span stands as root"
    );
    for trace in [FOREIGN_ROOT_TRACE, FOREIGN_SESSION_TRACE] {
        let hidden = door.get(&format!("/api/traces/{trace}"), confined).await?;
        assert_eq!(
            hidden.status,
            StatusCode::NOT_FOUND,
            "trace {trace}: confined status"
        );
        assert_eq!(
            hidden.json()?,
            json!({"detail": format!("Trace {trace} not found")})
        );
    }

    // The operator keeps Python's unfiltered answers.
    let all = door.get("/api/traces", operator).await?.json()?;
    assert_eq!(
        trace_ids(&all),
        [
            FOREIGN_SESSION_TRACE,
            ORPHAN_TRACE,
            FOREIGN_ROOT_TRACE,
            OWN_TRACE
        ],
        "operator trace list"
    );
    assert_eq!(all["total"], json!(7), "Python's total counts every span");
    let session = door.get(&by_session, operator).await?.json()?;
    assert_eq!(trace_ids(&session), [FOREIGN_SESSION_TRACE, OWN_TRACE]);
    assert_eq!(session["total"], json!(2));
    let detail = door
        .get(&format!("/api/traces/{OWN_TRACE}"), operator)
        .await?
        .json()?;
    assert_eq!(span_ids(&detail), ["0b5e0000000021a1", "0b5e0000000021a2"]);
    let foreign = door
        .get(&format!("/api/traces/{FOREIGN_ROOT_TRACE}"), operator)
        .await?;
    assert_eq!(
        foreign.status,
        StatusCode::OK,
        "the operator reads the foreign-root trace"
    );

    for path in CLAIMED_READS {
        let foreign = door
            .get(&format!("{path}?project_id={}", db.other_project), confined)
            .await?;
        assert_eq!(
            foreign.status,
            StatusCode::FORBIDDEN,
            "GET {path}: a foreign selector is refused"
        );
    }
    let spans: i64 = db
        .client
        .query_one("SELECT COUNT(*) FROM spans", &[])
        .await?
        .get(0);
    assert_eq!(spans, 7, "the reads write no span");
    Ok(())
}

/// The recorded unmodeled observation cases; their seeds use distinct sources.
const OBSERVATION_CASES: &[&str] = &[
    "obs_observations_none",
    "obs_observations_limit_zero",
    "obs_observations_source",
    "obs_observations_source_kind",
];

const UNMODELED: &str = "/api/observations/unmodeled";

/// Two observations under a source of this test only, at fixed instants: one last seen with
/// microseconds and one on a whole second, so both `isoformat()` shapes are pinned.
async fn seed_native_observations(db: &TestDb) -> Result<()> {
    db.client
        .batch_execute(
            r#"INSERT INTO unmodeled_observations (source, kind, name, server_name, tool_type,
                 count, first_seen_at, last_seen_at, example_session_id, sample_keys,
                 sample_hash)
             VALUES
               ('obs-unmodeled-native', 'payload_key', 'synthetic_key_delta', '', '', 9,
                '2026-08-01 10:00:00+00', '2026-08-01 12:00:00.123456+00',
                '0b5e0000-0000-4000-8000-000000000e02', '["delta"]', 'synthetic-hash-delta'),
               ('obs-unmodeled-native', 'tool_field', 'synthetic_field_epsilon',
                'synthetic-server', 'mcp', 3, '2026-08-01 08:00:00+00',
                '2026-08-01 09:30:00+00', NULL, '[]', 'synthetic-hash-epsilon');"#,
        )
        .await?;
    Ok(())
}

/// The single item of Python's 422 for one failed query parameter.
fn one_detail(reply: &Reply, label: &str) -> Result<Value> {
    assert_eq!(
        reply.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{label}: status"
    );
    let body = reply.json()?;
    let detail = body["detail"].as_array().context("422 detail list")?;
    assert_eq!(detail.len(), 1, "{label}: one failed parameter");
    Ok(detail[0].clone())
}

#[tokio::test]
async fn unmodeled_observations_match_python() -> Result<()> {
    let db = open_db().await?;
    seed_operator(&db).await?;
    let mut cases = Vec::new();
    for name in OBSERVATION_CASES {
        cases.push(Case::load((*name).to_owned())?);
    }
    for case in &cases {
        seed_case(&db, case).await?;
    }
    seed_native_observations(&db).await?;
    let door = ObsDoor::new(&db).await?;
    for case in &cases {
        assert_case(&door, case).await?;
    }

    let operator = format!("gobby_session={TOKEN}");
    let operator = Some(operator.as_str());
    let native = format!("{UNMODELED}?source=obs-unmodeled-native");
    let reply = door.get(&native, operator).await?;
    assert_eq!(reply.status, StatusCode::OK, "native source: status");
    assert_eq!(
        reply
            .headers
            .get("content-type")
            .map(|value| value.as_bytes()),
        Some(&b"application/json"[..]),
        "native source: content type"
    );
    let delta = json!({
        "source": "obs-unmodeled-native",
        "kind": "payload_key",
        "name": "synthetic_key_delta",
        "server_name": "",
        "tool_type": "",
        "count": 9,
        "first_seen_at": "2026-08-01T10:00:00+00:00",
        "last_seen_at": "2026-08-01T12:00:00.123456+00:00",
        "example_session_id": "0b5e0000-0000-4000-8000-000000000e02",
        "sample_keys": ["delta"],
        "sample_hash": "synthetic-hash-delta",
    });
    let epsilon = json!({
        "source": "obs-unmodeled-native",
        "kind": "tool_field",
        "name": "synthetic_field_epsilon",
        "server_name": "synthetic-server",
        "tool_type": "mcp",
        "count": 3,
        "first_seen_at": "2026-08-01T08:00:00+00:00",
        "last_seen_at": "2026-08-01T09:30:00+00:00",
        "example_session_id": null,
        "sample_keys": [],
        "sample_hash": "synthetic-hash-epsilon",
    });
    assert_eq!(
        reply.json()?,
        json!({
            "count_semantics": gobby_obs::observations::COUNT_SEMANTICS,
            "observations": [delta, epsilon],
        }),
        "native source: Python's row projection, highest count first"
    );

    // The limit truncates the ordered worklist.
    let first = door.get(&format!("{native}&limit=1"), operator).await?;
    assert_eq!(first.status, StatusCode::OK, "limit=1: status");
    assert_eq!(
        first.json()?["observations"],
        json!([delta]),
        "limit=1: the highest count only"
    );

    // FastAPI bounds the limit to 1..=500 and refuses a non-integer.
    let over = door
        .get(&format!("{UNMODELED}?limit=501"), operator)
        .await?;
    assert_eq!(
        one_detail(&over, "limit=501")?,
        json!({
            "type": "less_than_equal",
            "loc": ["query", "limit"],
            "msg": "Input should be less than or equal to 500",
            "input": "501",
            "ctx": {"le": 500},
        }),
        "limit=501"
    );
    let word = door
        .get(&format!("{UNMODELED}?limit=abc"), operator)
        .await?;
    assert_eq!(
        one_detail(&word, "limit=abc")?,
        json!({
            "type": "int_parsing",
            "loc": ["query", "limit"],
            "msg": "Input should be a valid integer, unable to parse string as an integer",
            "input": "abc",
        }),
        "limit=abc"
    );
    let edge = door.get(&format!("{native}&limit=500"), operator).await?;
    assert_eq!(edge.status, StatusCode::OK, "limit=500 is admitted");

    // Python reads an empty filter as no filter.
    let absent = door
        .get(&format!("{UNMODELED}?kind=payload_key&limit=500"), operator)
        .await?;
    assert_eq!(absent.status, StatusCode::OK, "kind only: status");
    let absent = absent.json()?;
    let sources: std::collections::BTreeSet<&str> = absent["observations"]
        .as_array()
        .context("observations list")?
        .iter()
        .filter_map(|row| row["source"].as_str())
        .collect();
    assert!(
        sources.contains("obs-unmodeled-native") && sources.contains("obs-observations-source"),
        "a kind filter alone spans sources: {sources:?}"
    );
    let empty = door
        .get(
            &format!("{UNMODELED}?source=&kind=payload_key&limit=500"),
            operator,
        )
        .await?;
    assert_eq!(empty.status, StatusCode::OK, "empty source: status");
    assert_eq!(
        empty.json()?,
        absent,
        "an empty source equals an absent one"
    );

    // Documented difference (coordinator ruling 3a6863d1, under ruling 50): Python serves a
    // confined browser every observation, because the rows carry no project and its
    // middleware checks only the request's selectors. Natively a confined browser is
    // refused, with or without its own project selector.
    let cookie = door.confined_cookie(db.project);
    let own_selector = format!("{native}&project_id={}", db.project);
    for uri in [native.as_str(), own_selector.as_str()] {
        let confined = door.get(uri, Some(cookie.as_str())).await?;
        assert_eq!(
            confined.status,
            StatusCode::FORBIDDEN,
            "confined {uri}: status"
        );
        assert_eq!(
            confined.json()?,
            json!({"error": "Request rejected", "code": "browser_route_forbidden"}),
            "confined {uri}: Python's refusal body"
        );
    }
    Ok(())
}
