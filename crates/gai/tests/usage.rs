//! Ordinary capacity snapshots replayed against the recorded Python oracle, on the
//! isolated test hub.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::response::Response;
use gobby_ai::providers::health::{ProviderHealth, WebChatHealth};
use gobby_ai::providers::usage::{
    Clock, ComponentState, Instant, QuotaComponent, QuotaObservation, SupportRecord,
    SupportResolver, TransientFailure, UsageError, UsageReport, UsageReporter, UsageService,
    UsageWindow, component_key,
};
use gobby_ai::{AiState, LocalStore, ProvidersFamily};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::{BoxFut, RouteFamily};
use serde_json::{Map, Value, json};
use tower_service::Service;

use super::config::isolated_database;
use super::quota_signals::{codex_rate_limits, transcript_signal};
use super::registry::{FixtureHost, state_with_store};

pub(super) const MACHINE_ID: &str = "dddddddd-dddd-4ddd-8ddd-00000000a1a1";
pub(super) const SEED: &str = "
    INSERT INTO users (id, email, name, password_hash)
    VALUES ('eeeeeeee-eeee-4eee-8eee-00000000a1a1', 'capacity@test.local', 'capacity-test', 'x');
    INSERT INTO machines (id, hostname, owner_user_id)
    VALUES ('dddddddd-dddd-4ddd-8ddd-00000000a1a1', 'capacity-test',
            'eeeeeeee-eeee-4eee-8eee-00000000a1a1');
";

struct UsageRouteHealth;

impl WebChatHealth for UsageRouteHealth {
    fn health(&self, _: &str) -> ProviderHealth {
        ProviderHealth {
            available: true,
            startup_error: None,
        }
    }
}

async fn usage_route_response(family: &ProvidersFamily, path: &str) -> (bool, Response) {
    let mut router = <ProvidersFamily as RouteFamily<()>>::router(family);
    let request = Request::get(path)
        .body(Body::empty())
        .expect("usage request");
    let (parts, body) = request.into_parts();
    let claimed = <ProvidersFamily as RouteFamily<()>>::claims(family, &parts);
    let response = router
        .call(Request::from_parts(parts, body))
        .await
        .expect("usage response");
    (claimed, response)
}

pub(super) async fn usage_route_body(ai: Arc<AiState>, path: &str) -> Value {
    let family = ProvidersFamily::with_services(Arc::new(UsageRouteHealth), ai);
    let (claimed, response) = usage_route_response(&family, path).await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "native usage status for {path}"
    );
    assert!(claimed, "native family claims {path}");
    let bytes = to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("usage response bytes");
    serde_json::from_slice(&bytes).expect("usage response JSON")
}

async fn assert_generic_usage_error((claimed, response): (bool, Response)) {
    assert!(claimed, "native family claims this usage request");
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let bytes = to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("usage error bytes");
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).ok(),
        Some(json!({
            "status": "error",
            "message": "Internal server error",
            "error_logged": true,
        })),
        "generic usage error JSON",
    );
}

#[tokio::test]
async fn usage_route_invalid_provider_keeps_python_generic_500() {
    let ai = state_with_store(json!({}), Arc::new(FixtureHost::default()), None);
    let family = ProvidersFamily::with_services(Arc::new(UsageRouteHealth), ai);
    for path in ["/api/providers/%20/usage", "/api/providers/%1C/usage"] {
        assert_generic_usage_error(usage_route_response(&family, path).await).await;
    }
}

#[cfg(feature = "test-seams")]
#[tokio::test]
async fn usage_contention_keeps_python_generic_500() {
    let Some(database) = tokio::task::spawn_blocking(|| {
        let database = isolated_database()?;
        let mut client = connect_readwrite_without_grant(database.url())
            .expect("isolated contention seed connection");
        client
            .batch_execute(SEED)
            .expect("seed the fixture machine");
        // Make each compare-and-set affect zero rows, while counting the attempts.
        client
            .batch_execute(
                "CREATE SEQUENCE usage_route_write_attempts;
                 CREATE FUNCTION skip_usage_route_write() RETURNS trigger
                 LANGUAGE plpgsql AS $$
                 BEGIN
                   PERFORM nextval('usage_route_write_attempts');
                   RETURN NULL;
                 END;
                 $$;
                 CREATE TRIGGER skip_usage_route_write BEFORE INSERT
                 ON provider_capacity_snapshots FOR EACH ROW
                 EXECUTE FUNCTION skip_usage_route_write();",
            )
            .expect("install isolated zero-row write fixture");
        Some(database)
    })
    .await
    .expect("usage contention seed task") else {
        return;
    };
    let pool = Arc::new(
        Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-ai-usage-contention-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("build the isolated contention pool"),
    );
    let clock = Arc::new(StepClock(Mutex::new(instant("2026-01-01T00:00:00+00:00"))));
    let reporter = Arc::new(ScriptedReporter {
        provider: "agy".into(),
        clock,
        calls: AtomicUsize::new(0),
        readings: vec![json!({"windows": [{"label": "daily", "used": 100.0}]})],
    });
    let sink = Arc::new(RecordingSink {
        pool: Arc::clone(&pool),
        delivered: Mutex::default(),
    });
    let usage = Arc::new(
        UsageService::new(Arc::clone(&pool), MACHINE_ID)
            .with_reporter("agy", reporter.clone())
            .with_alert_sink(sink.clone()),
    );
    let ai = state_with_store(json!({}), Arc::new(FixtureHost::default()), None);
    let family =
        ProvidersFamily::with_test_usage_service(Arc::new(UsageRouteHealth), ai, usage.clone());
    let response = usage_route_response(&family, "/api/providers/agy/usage").await;
    assert_eq!(reporter.calls.load(Ordering::SeqCst), 1);
    usage.alerts_delivered().await;
    assert!(sink.delivered.lock().unwrap().is_empty());
    let row = pool
        .get()
        .await
        .expect("read contention fixture outcome")
        .query_one(
            "SELECT last_value, (SELECT count(*) FROM provider_capacity_snapshots)
             FROM usage_route_write_attempts",
            &[],
        )
        .await
        .expect("read contention attempt and row counts");
    assert_eq!(row.get::<_, i64>(0), 5, "five total write attempts");
    assert_eq!(row.get::<_, i64>(1), 0, "no persisted write");
    assert_generic_usage_error(response).await;
}

#[tokio::test]
async fn usage_route_without_capacity_service_matches_python() {
    let ai = state_with_store(json!({}), Arc::new(FixtureHost::default()), None);
    assert_eq!(
        usage_route_body(ai, "/api/providers/CoDeX/usage").await,
        json!({
            "provider": "codex",
            "supported": false,
            "state": "unknown",
            "observed_at": null,
            "windows": [],
            "reason": "provider capacity service unavailable",
            "source_version": null,
            "details": {},
        }),
    );
}

#[tokio::test]
async fn usage_route_without_reporter_matches_python() {
    const AT: &str = "2026-01-01T00:00:00+00:00";
    let Some(database) = tokio::task::spawn_blocking(|| {
        let database = isolated_database()?;
        let mut client = connect_readwrite_without_grant(database.url())
            .expect("isolated usage route seed connection");
        client
            .batch_execute(SEED)
            .expect("seed the fixture machine");
        let persisted = include_str!(
            "../../../tests/contracts/v3/seeds/catalog_ai_providers_usage_no_reporter_persisted.sql"
        )
        .replace("21000000-0000-4000-8000-000000000002", MACHINE_ID)
        .replace("now() - interval '2 hours'", &format!("TIMESTAMPTZ '{AT}'"));
        client
            .batch_execute(&persisted)
            .expect("seed the recorded capacity row");
        Some(database)
    })
    .await
    .expect("usage route seed task") else {
        return;
    };
    let pool = Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-ai-usage-route-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )
    .expect("build the isolated fixture pool");
    let store = LocalStore {
        pool: Arc::new(pool),
        machine_id: MACHINE_ID.into(),
    };
    let ai = state_with_store(json!({}), Arc::new(FixtureHost::default()), Some(store));
    let empty: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/catalog_ai_providers_usage_no_reporter_empty.json"
    ))
    .expect("recorded empty usage response");
    let mut persisted: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/catalog_ai_providers_usage_no_reporter_persisted.json"
    ))
    .expect("recorded persisted usage response");
    let expected = &mut persisted["response"]["body"];
    assert_eq!(expected["observed_at"], "@mask@");
    expected["observed_at"] = json!(AT);
    let source =
        &mut expected["details"]["components"]["codex:synthetic-daily"]["source_observed_at"];
    assert_eq!(*source, "@mask@");
    *source = json!(AT);
    assert_eq!(
        usage_route_body(ai.clone(), "/api/providers/CoDeX/usage").await,
        *expected
    );
    let path = empty["request"]["path"]
        .as_str()
        .expect("recorded empty usage path");
    assert_eq!(usage_route_body(ai, path).await, empty["response"]["body"]);
}

/// The service clock; steps move it.
struct StepClock(Mutex<Instant>);

impl Clock for StepClock {
    fn now(&self) -> Instant {
        *self.0.lock().unwrap()
    }
}

fn instant(text: &str) -> Instant {
    Instant::parse(text).expect("recorded instant")
}

#[tokio::test]
async fn transcript_quota_persists_one_folded_revision() {
    let Some(database) = tokio::task::spawn_blocking(|| {
        let database = isolated_database()?;
        let mut client = connect_readwrite_without_grant(database.url()).unwrap();
        client.batch_execute(SEED).unwrap();
        Some(database)
    })
    .await
    .unwrap() else {
        return;
    };
    let pool = Arc::new(
        Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-ai-transcript-quota-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .unwrap(),
    );
    let time = "2026-12-01T12:00:00Z";
    let observed_at = instant(time);
    let service = UsageService::new(Arc::clone(&pool), MACHINE_ID)
        .with_clock(Arc::new(StepClock(Mutex::new(observed_at))));
    let initial = codex_rate_limits(json!({
        "primary": {"used_percent": 100, "window_minutes": 300}
    }));
    let later = codex_rate_limits(json!({
        "primary": {"used_percent": 25, "window_minutes": 300},
        "secondary": {"used_percent": 40, "window_minutes": 10080}
    }));

    service
        .observe_transcript_quota(
            "codex",
            "session:8",
            &[
                transcript_signal(&initial, time, 100),
                transcript_signal(&later, time, 200),
            ],
        )
        .await
        .unwrap();

    let row = pool
        .get()
        .await
        .unwrap()
        .query_opt(
            "SELECT (extract(epoch FROM observed_at) * 1000000)::bigint, windows::text
             FROM provider_capacity_snapshots
             WHERE machine_id = $1::text::uuid AND provider = 'codex'",
            &[&MACHINE_ID],
        )
        .await
        .unwrap()
        .expect("one folded quota observation was written");
    assert_eq!(row.get::<_, i64>(0), observed_at.micros());
    let windows: Value = serde_json::from_str(&row.get::<_, String>(1)).unwrap();
    let mut used: Vec<_> = windows
        .as_array()
        .unwrap()
        .iter()
        .map(|window| window["used"].as_f64().unwrap())
        .collect();
    used.sort_by(f64::total_cmp);
    assert_eq!(used, [25.0, 40.0]);
}

/// Python's harness `_window`.
fn window(spec: &Value, label: &str) -> UsageWindow {
    UsageWindow {
        label: label.to_owned(),
        used: spec["used"].as_f64().expect("recorded used"),
        limit: spec
            .get("limit")
            .map_or(100.0, |limit| limit.as_f64().unwrap()),
        unit: spec
            .get("unit")
            .map_or("percent", |unit| unit.as_str().unwrap())
            .to_owned(),
        resets_at: spec["resets_at"].as_str().map(str::to_owned),
    }
}

/// Answers each report from the case's readings in turn; the last one repeats.
struct ScriptedReporter {
    provider: String,
    readings: Vec<Value>,
    clock: Arc<StepClock>,
    calls: AtomicUsize,
}

impl UsageReporter for ScriptedReporter {
    fn report(&self) -> BoxFut<'_, Result<UsageReport, TransientFailure>> {
        let calls = self.calls.fetch_add(1, Ordering::SeqCst);
        let reading = &self.readings[calls.min(self.readings.len() - 1)];
        let answer = match reading.get("transient") {
            Some(failure) => Err(TransientFailure {
                code: failure["code"].as_str().unwrap().to_owned(),
                reason: failure["reason"].as_str().unwrap().to_owned(),
            }),
            None => Ok(UsageReport {
                provider: self.provider.clone(),
                observed_at: self.clock.now(),
                supported: true,
                windows: reading["windows"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|spec| window(spec, spec["label"].as_str().unwrap()))
                    .collect(),
            }),
        };
        Box::pin(async move { answer })
    }
}

struct ScriptedSupport(SupportRecord);

impl SupportResolver for ScriptedSupport {
    fn resolve(&self) -> BoxFut<'_, SupportRecord> {
        let record = self.0.clone();
        Box::pin(async move { record })
    }
}

/// Python's harness `_observation`: one provider-wide percent component per window.
fn observation(step: &Value, at: Instant) -> QuotaObservation {
    let provider = step["provider"].as_str().unwrap();
    let components = step["windows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|spec| {
            let limit_id = spec["limit_id"].as_str().unwrap();
            let window = window(spec, limit_id);
            QuotaComponent {
                key: component_key(provider, "provider", limit_id, "window:percent"),
                provider: provider.to_owned(),
                limit_id: limit_id.to_owned(),
                scope: "provider".to_owned(),
                scope_known: true,
                state: if window.used >= window.limit {
                    ComponentState::Exhausted
                } else {
                    ComponentState::Available
                },
                source_observed_at: at,
                occurrence: format!("{limit_id}@{at}:{}", window.used),
                resets_at: Some(instant(spec["resets_at"].as_str().unwrap())),
                window: Some(window),
                verified_recovery: false,
                metadata: Map::new(),
            }
        })
        .collect();
    QuotaObservation {
        provider: provider.to_owned(),
        components,
        source_version: step
            .get("source_version")
            .map_or("1.0.0", |version| version.as_str().unwrap())
            .to_owned(),
    }
}

/// Python's harness `capacity_scenario`, answering each step that returned a snapshot.
async fn usage_scenario(pool: &Arc<Pool>, inputs: &Value) -> Vec<Value> {
    let clock = Arc::new(StepClock(Mutex::new(instant(
        inputs["start"].as_str().unwrap(),
    ))));
    let mut service =
        UsageService::new(Arc::clone(pool), MACHINE_ID).with_clock(Arc::<StepClock>::clone(&clock));
    let empty = Map::new();
    for (provider, readings) in inputs["reporters"].as_object().unwrap_or(&empty) {
        let reporter = ScriptedReporter {
            provider: provider.clone(),
            readings: readings.as_array().unwrap().clone(),
            clock: Arc::clone(&clock),
            calls: AtomicUsize::new(0),
        };
        service = service.with_reporter(provider, Arc::new(reporter));
    }
    for (provider, spec) in inputs["support"].as_object().unwrap_or(&empty) {
        let record = SupportRecord {
            installed_version: spec["installed_version"].as_str().map(str::to_owned),
            supported: spec["supported"].as_bool().unwrap_or(true),
            reason: spec
                .get("reason")
                .map_or("supported", |reason| reason.as_str().unwrap())
                .to_owned(),
        };
        service = service.with_support(provider, Arc::new(ScriptedSupport(record)));
    }
    let service = Arc::new(service);
    let mut answers = Vec::new();
    for step in inputs["steps"].as_array().unwrap() {
        if let Some(at) = step["at"].as_str() {
            *clock.0.lock().unwrap() = instant(at);
        }
        let provider = step["provider"].as_str().unwrap();
        let result = match step["op"].as_str().unwrap() {
            "get" => service.get(provider).await,
            "refresh" => service.refresh(provider).await,
            "observe" => service.observe(&observation(step, clock.now())).await,
            op => panic!("unknown step op {op:?}"),
        };
        match result {
            Ok(snapshot) => answers.push(json!({"step": step, "answer": snapshot.to_json()})),
            // The recorded Python step raised; the replay compares answers only.
            Err(UsageError::EmptyProvider) => {}
            Err(error) => panic!("step {step} failed: {error:?}"),
        }
    }
    answers
}

#[tokio::test]
async fn usage_matches_python() {
    let corpus: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/fixtures/ai_1c/quota.json"
    ))
    .expect("recorded quota corpus");
    let Some(database) = tokio::task::spawn_blocking(|| {
        let database = isolated_database()?;
        let mut client =
            connect_readwrite_without_grant(database.url()).expect("connect to seed the machine");
        client
            .batch_execute(SEED)
            .expect("seed the fixture machine");
        Some(database)
    })
    .await
    .unwrap() else {
        return;
    };
    let pool = Arc::new(
        Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-ai-usage-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("build the isolated fixture pool"),
    );
    let cases = corpus["cases"].as_array().expect("quota cases");
    let mut expected = Vec::new();
    let mut actual = Vec::new();
    for id in [
        "capacity_get_fresh",
        "capacity_get_no_reporter_persisted",
        "capacity_get_no_reporter_empty",
        "capacity_refresh_transient_stale",
    ] {
        let case = cases
            .iter()
            .find(|case| case["id"] == id)
            .expect("required recorded case");
        let answers: Vec<_> = case["expect"]["result"]["steps"]
            .as_array()
            .expect("recorded results")
            .iter()
            .filter(|step| step.get("answer").is_some())
            .cloned()
            .collect();
        assert!(!answers.is_empty(), "positive results for {id}");
        expected.push((id, answers));
        // Each case starts with no rows, as the Python harness's fresh storage does.
        pool.get()
            .await
            .expect("acquire the fixture pool")
            .execute("DELETE FROM provider_capacity_snapshots", &[])
            .await
            .expect("clear the capacity rows");
        actual.push((id, usage_scenario(&pool, &case["kwargs"]).await));
    }
    assert_eq!(actual, expected, "ordinary capacity snapshot replay");
}

#[test]
fn usage_instants_match_python_isoformat() {
    // Python writes UTC isoformat, accepts legacy naive timestamps, and normalizes
    // the AGY reporter's Z suffix and other aware timestamps to UTC.
    for (input, expected) in [
        ("2026-08-30T12:00:00+00:00", "2026-08-30T12:00:00+00:00"),
        ("2026-08-27T08:53:33Z", "2026-08-27T08:53:33+00:00"),
        ("2026-08-30T12:00:00", "2026-08-30T12:00:00+00:00"),
        ("2026-08-30 12:00:00", "2026-08-30T12:00:00+00:00"),
        ("2026-08-30T14:30:00+02:30", "2026-08-30T12:00:00+00:00"),
        ("2026-08-30T09:30:00-02:30", "2026-08-30T12:00:00+00:00"),
        (
            "2026-08-30T12:00:00.123456+00:00",
            "2026-08-30T12:00:00.123456+00:00",
        ),
        ("2026-08-30T12:00:00.1Z", "2026-08-30T12:00:00.100000+00:00"),
        (
            "2026-08-30T12:00:00.123456789Z",
            "2026-08-30T12:00:00.123456+00:00",
        ),
        (
            "2026-08-30T12:00:00,123456+00:00",
            "2026-08-30T12:00:00.123456+00:00",
        ),
    ] {
        assert_eq!(
            Instant::parse(input).map(|instant| instant.to_string()),
            Some(expected.to_owned()),
            "UTC microsecond projection of {input}"
        );
    }
}

struct HeldTimeoutReporter {
    entered: tokio::sync::Semaphore,
    release: tokio::sync::Semaphore,
}

impl UsageReporter for HeldTimeoutReporter {
    fn report(&self) -> BoxFut<'_, Result<UsageReport, TransientFailure>> {
        Box::pin(async move {
            self.entered.add_permits(1);
            self.release.acquire().await.unwrap().forget();
            Err(TransientFailure {
                code: "timeout".into(),
                reason: "timed out after 15 seconds".into(),
            })
        })
    }
}

#[tokio::test]
async fn usage_transient_fallback_keeps_preprobe_snapshot() {
    let corpus: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/fixtures/ai_1c/quota.json"
    ))
    .unwrap();
    let case = corpus["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["id"] == "capacity_refresh_transient_stale")
        .expect("recorded fallback case");
    let old_at = instant(case["kwargs"]["start"].as_str().unwrap());
    let refresh_at = instant(case["kwargs"]["steps"][1]["at"].as_str().unwrap());
    let Some(database) = tokio::task::spawn_blocking(|| {
        let database = isolated_database()?;
        let mut client = connect_readwrite_without_grant(database.url()).unwrap();
        client.batch_execute(SEED).unwrap();
        Some(database)
    })
    .await
    .unwrap() else {
        return;
    };
    let build_pool = |name: &str| {
        Arc::new(
            Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: name.into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )
            .unwrap(),
        )
    };
    let clock = Arc::new(StepClock(Mutex::new(old_at)));
    let peer = Arc::new(
        UsageService::new(
            build_pool("gobby-gdaemon-ai-usage-fallback-peer"),
            MACHINE_ID,
        )
        .with_clock(Arc::<StepClock>::clone(&clock)),
    );
    let mut reading = json!({
        "op": "observe",
        "provider": "agy",
        "source_version": "1.1.20",
        "windows": [{
            "limit_id": "weekly",
            "used": 30,
            "resets_at": "2026-09-06T12:00:00+00:00"
        }]
    });
    peer.observe(&observation(&reading, old_at)).await.unwrap();
    *clock.0.lock().unwrap() = refresh_at;
    let reporter = Arc::new(HeldTimeoutReporter {
        entered: tokio::sync::Semaphore::new(0),
        release: tokio::sync::Semaphore::new(0),
    });
    let reader = Arc::new(
        UsageService::new(
            build_pool("gobby-gdaemon-ai-usage-fallback-reader"),
            MACHINE_ID,
        )
        .with_clock(Arc::<StepClock>::clone(&clock))
        .with_reporter("agy", Arc::<HeldTimeoutReporter>::clone(&reporter))
        .with_support(
            "agy",
            Arc::new(ScriptedSupport(SupportRecord {
                installed_version: Some("1.1.20".into()),
                supported: true,
                reason: "supported".into(),
            })),
        ),
    );
    let refresh = tokio::spawn(async move { reader.refresh("agy").await });
    tokio::time::timeout(Duration::from_secs(5), reporter.entered.acquire())
        .await
        .expect("refresh reaches the held reporter after loading the original row")
        .unwrap()
        .forget();
    reading["windows"][0]["used"] = json!(75);
    let committed = peer
        .observe(&observation(&reading, refresh_at))
        .await
        .unwrap();
    assert_eq!(committed.windows[0].used, 75.0);
    reporter.release.add_permits(1);
    let fallback = tokio::time::timeout(Duration::from_secs(5), refresh)
        .await
        .expect("held fallback completes")
        .unwrap()
        .unwrap();
    assert_eq!(
        fallback.to_json(),
        case["expect"]["result"]["steps"][1]["answer"],
        "transient failure preserves the pre-probe snapshot"
    );
    assert_eq!(
        peer.get("agy").await.unwrap().to_json(),
        committed.to_json()
    );
}

struct HeldReporter {
    calls: AtomicUsize,
    entered: tokio::sync::Semaphore,
    release: tokio::sync::Semaphore,
    report: UsageReport,
}

impl UsageReporter for HeldReporter {
    fn report(&self) -> BoxFut<'_, Result<UsageReport, TransientFailure>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.entered.add_permits(1);
            self.release.acquire().await.unwrap().forget();
            Ok(self.report.clone())
        })
    }
}

#[tokio::test]
async fn usage_refresh_is_single_flight() {
    let corpus: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/fixtures/ai_1c/quota.json"
    ))
    .unwrap();
    let case = corpus["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["id"] == "capacity_single_flight")
        .expect("recorded single-flight case");
    let inputs = &case["kwargs"];
    let expected = &case["expect"]["result"]["steps"][0]["answer"];
    let now = instant(inputs["start"].as_str().unwrap());
    let Some(database) = tokio::task::spawn_blocking(|| {
        let database = isolated_database()?;
        let mut client = connect_readwrite_without_grant(database.url()).unwrap();
        client.batch_execute(SEED).unwrap();
        Some(database)
    })
    .await
    .unwrap() else {
        return;
    };
    let pool = Arc::new(
        Pool::build(
            database.url(),
            PoolSettings {
                max_size: 3,
                application_name: "gobby-gdaemon-ai-single-flight-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .unwrap(),
    );
    let reporter = Arc::new(HeldReporter {
        calls: AtomicUsize::new(0),
        entered: tokio::sync::Semaphore::new(0),
        release: tokio::sync::Semaphore::new(0),
        report: UsageReport {
            provider: "agy".into(),
            observed_at: now,
            supported: true,
            windows: inputs["reporters"]["agy"][0]["windows"]
                .as_array()
                .unwrap()
                .iter()
                .map(|spec| window(spec, spec["label"].as_str().unwrap()))
                .collect(),
        },
    });
    let service = Arc::new(
        UsageService::new(pool, MACHINE_ID)
            .with_clock(Arc::new(StepClock(Mutex::new(now))))
            .with_reporter("agy", Arc::<HeldReporter>::clone(&reporter))
            .with_support(
                "agy",
                Arc::new(ScriptedSupport(SupportRecord {
                    installed_version: Some("1.1.20".into()),
                    supported: true,
                    reason: "supported".into(),
                })),
            ),
    );
    let first_service = Arc::clone(&service);
    let first = tokio::spawn(async move { first_service.get("agy").await });
    tokio::time::timeout(Duration::from_secs(5), reporter.entered.acquire())
        .await
        .expect("first reporter starts")
        .unwrap()
        .forget();

    let ready = Arc::new(tokio::sync::Barrier::new(3));
    let peers: Vec<_> = (0..2)
        .map(|_| {
            let service = Arc::clone(&service);
            let ready = Arc::clone(&ready);
            tokio::spawn(async move {
                ready.wait().await;
                service.get("agy").await
            })
        })
        .collect();
    ready.wait().await;
    // Keep the first report held until either duplicate reporters enter or a
    // bounded interval gives the two peers time to join the same refresh.
    if let Ok(permit) =
        tokio::time::timeout(Duration::from_secs(2), reporter.entered.acquire_many(2)).await
    {
        permit.unwrap().forget();
    }
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());
    reporter.release.add_permits(3);
    let mut results = Vec::new();
    for peer in peers {
        results.push(
            tokio::time::timeout(Duration::from_secs(5), peer)
                .await
                .expect("peer completes after the first waiter is cancelled")
                .unwrap()
                .unwrap()
                .to_json(),
        );
    }
    assert_eq!(
        reporter.calls.load(Ordering::SeqCst),
        expected["reporter_calls_while_waiting"].as_u64().unwrap() as usize,
        "concurrent gets share one reporter invocation"
    );
    assert_eq!(results, expected["results"].as_array().unwrap()[1..]);
}

#[tokio::test]
async fn opaque_details_survive_native_cas() {
    let Some(database) = tokio::task::spawn_blocking(|| {
        let database = isolated_database()?;
        let mut client = connect_readwrite_without_grant(database.url()).unwrap();
        client.batch_execute(SEED).unwrap();
        Some(database)
    })
    .await
    .unwrap() else {
        return;
    };
    let pool = Arc::new(
        Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-ai-usage-opaque-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .unwrap(),
    );
    let now = instant("2026-08-30T12:00:00+00:00");
    let clock = Arc::new(StepClock(Mutex::new(now)));
    let service = UsageService::new(Arc::clone(&pool), MACHINE_ID).with_clock(clock);
    let mut reading = json!({
        "op": "observe",
        "provider": "codex",
        "source_version": "0.150.0",
        "windows": [{
            "limit_id": "weekly",
            "used": 55,
            "resets_at": "2026-09-06T12:00:00+00:00"
        }]
    });
    service.observe(&observation(&reading, now)).await.unwrap();

    // A peer writer adds a future details section that the current native reducer
    // does not own, and advances the row revision before the next native write.
    let opaque = json!({
        "fixture_future_section": {"items": [1, null, {"label": "ordinary data"}]},
        "fixture_future_flag": true
    });
    let peer_revision: i64 = pool
        .get()
        .await
        .unwrap()
        .query_one(
            "UPDATE provider_capacity_snapshots
             SET details = details || $1::text::jsonb,
                 observed_at = observed_at + interval '1 microsecond'
             WHERE machine_id = $2::text::uuid AND provider = 'codex'
             RETURNING (extract(epoch FROM observed_at) * 1000000)::bigint",
            &[&opaque.to_string(), &MACHINE_ID],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(peer_revision, now.next().micros());

    reading["windows"][0]["used"] = json!(65);
    let updated = service
        .observe(&observation(&reading, now.next()))
        .await
        .unwrap();
    assert_eq!(updated.windows[0].used, 65.0);
    let row = pool
        .get()
        .await
        .unwrap()
        .query_one(
            "SELECT details::text, (extract(epoch FROM observed_at) * 1000000)::bigint
             FROM provider_capacity_snapshots
             WHERE machine_id = $1::text::uuid AND provider = 'codex'",
            &[&MACHINE_ID],
        )
        .await
        .unwrap();
    let details: Value = serde_json::from_str(&row.get::<_, String>(0)).unwrap();
    assert_eq!(
        details["fixture_future_section"],
        opaque["fixture_future_section"]
    );
    assert_eq!(
        details["fixture_future_flag"],
        opaque["fixture_future_flag"]
    );
    assert_eq!(
        details["quota_components"]["codex|provider|weekly|window:percent"]["window"]["used"]
            .as_f64(),
        Some(65.0)
    );
    assert_eq!(row.get::<_, i64>(1), peer_revision + 1);
}

/// The first native clock read occurs after its initial row read and merge,
/// but before CAS. Coordinate exactly one competing ordinary peer write there.
struct CasRendezvousClock {
    at: Instant,
    calls: AtomicUsize,
    entered: std::sync::mpsc::Sender<()>,
    peer_committed: Mutex<std::sync::mpsc::Receiver<()>>,
}

impl Clock for CasRendezvousClock {
    fn now(&self) -> Instant {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            self.entered.send(()).unwrap();
            self.peer_committed
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(15))
                .expect("peer commits between native read and compare-and-set");
        }
        self.at
    }
}

fn cas_reading(label: &str, used: u32, at: Instant) -> QuotaObservation {
    observation(
        &json!({
            "op": "observe",
            "provider": "codex",
            "source_version": "0.150.0",
            "windows": [{
                "limit_id": label,
                "used": used,
                "resets_at": "2026-09-06T12:00:00+00:00"
            }]
        }),
        at,
    )
}

#[tokio::test]
async fn quota_cas_retries_and_preserves_peer_writes() {
    let Some(database) = tokio::task::spawn_blocking(|| {
        let database = isolated_database()?;
        let mut client = connect_readwrite_without_grant(database.url()).unwrap();
        client.batch_execute(SEED).unwrap();
        Some(database)
    })
    .await
    .unwrap() else {
        return;
    };
    let pool = Arc::new(
        Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-ai-usage-cas-native".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .unwrap(),
    );
    let at = instant("2026-08-30T12:00:00+00:00");
    let mut expected_windows = std::collections::BTreeMap::new();
    // First iteration races the insert of an absent row. Second iteration
    // races an update with a prior row; each pair contributes independent limits.
    for (native_label, native_used, peer_label, peer_used, expected_revision) in [
        ("weekly", 55, "five_hour", 20, at.micros() + 1),
        ("daily", 30, "monthly", 45, at.micros() + 3),
    ] {
        let (entered, entered_rx) = std::sync::mpsc::channel();
        let (peer_committed, committed_rx) = std::sync::mpsc::channel();
        let clock = Arc::new(CasRendezvousClock {
            at,
            calls: AtomicUsize::new(0),
            entered,
            peer_committed: Mutex::new(committed_rx),
        });
        let native =
            UsageService::new(Arc::clone(&pool), MACHINE_ID)
                .with_clock(Arc::<CasRendezvousClock>::clone(&clock));
        let url = database.url().to_owned();
        let peer_reading = cas_reading(peer_label, peer_used, at);
        // A separate fixture runtime lets the synchronous test clock hold the
        // native operation without blocking the peer's database I/O.
        let peer = std::thread::spawn(move || {
            entered_rx
                .recv_timeout(Duration::from_secs(15))
                .expect("native reaches its CAS rendezvous");
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    let pool = Arc::new(
                        Pool::build(
                            &url,
                            PoolSettings {
                                max_size: 2,
                                application_name: "gobby-gdaemon-ai-usage-cas-peer".into(),
                                acquire_timeout: Duration::from_secs(5),
                            },
                        )
                        .unwrap(),
                    );
                    let service = UsageService::new(pool, MACHINE_ID)
                        .with_clock(Arc::new(StepClock(Mutex::new(at))));
                    service.observe(&peer_reading).await.unwrap();
                });
            peer_committed.send(()).unwrap();
        });
        let snapshot = native
            .observe(&cas_reading(native_label, native_used, at))
            .await
            .unwrap();
        peer.join().unwrap();
        assert_eq!(
            clock.calls.load(Ordering::SeqCst),
            2,
            "one lost CAS and one retry"
        );
        expected_windows.insert(peer_label.to_owned(), f64::from(peer_used));
        expected_windows.insert(native_label.to_owned(), f64::from(native_used));
        let actual_windows: std::collections::BTreeMap<_, _> = snapshot
            .windows
            .into_iter()
            .map(|window| (window.label, window.used))
            .collect();
        assert_eq!(
            actual_windows, expected_windows,
            "both writers' readings survive"
        );
        let revision: i64 = pool
            .get()
            .await
            .unwrap()
            .query_one(
                "SELECT (extract(epoch FROM observed_at) * 1000000)::bigint
                 FROM provider_capacity_snapshots
                 WHERE machine_id = $1::text::uuid AND provider = 'codex'",
                &[&MACHINE_ID],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(revision, expected_revision);
    }
}

/// A synthetic alert sink: records each edge with the row revision visible when the
/// edge is delivered, as the Python harness's recording sink does.
struct RecordingSink {
    pool: Arc<Pool>,
    delivered: Mutex<Vec<Value>>,
}

impl gobby_ai::providers::usage::AlertSink for RecordingSink {
    fn send(&self, edge: gobby_ai::providers::usage::AlertEdge) -> BoxFut<'_, ()> {
        Box::pin(async move {
            let row = self
                .pool
                .get()
                .await
                .unwrap()
                .query_opt(
                    "SELECT (extract(epoch FROM observed_at) * 1000000)::bigint
                     FROM provider_capacity_snapshots
                     WHERE machine_id = $1::text::uuid AND provider = $2::text",
                    &[&MACHINE_ID, &edge.provider],
                )
                .await
                .unwrap();
            let row_observed_at =
                row.map(|row| Instant::from_micros(row.get::<_, i64>(0)).to_string());
            self.delivered.lock().unwrap().push(json!({
                "edge": edge.to_json(),
                "row_observed_at": row_observed_at,
            }));
        })
    }
}

/// The native service with its recording sink attached.
struct AlertedService {
    service: UsageService,
    sink: Arc<RecordingSink>,
}

/// Without the `test-seams` feature the delivery wait does not exist, so fail loudly.
#[cfg(not(feature = "test-seams"))]
async fn observe_with_alerts(
    alerted: &AlertedService,
    _reading: &QuotaObservation,
) -> (Value, Vec<Value>) {
    let _ = (&alerted.service, &alerted.sink);
    panic!("quota alert delivery tests need `--features gobby-ai/test-seams`");
}

/// Observe one step, then wait for its scheduled deliveries and take them.
#[cfg(feature = "test-seams")]
async fn observe_with_alerts(
    alerted: &AlertedService,
    reading: &QuotaObservation,
) -> (Value, Vec<Value>) {
    let answer = alerted.service.observe(reading).await.unwrap().to_json();
    alerted.service.alerts_delivered().await;
    let delivered = std::mem::take(&mut *alerted.sink.delivered.lock().unwrap());
    (answer, delivered)
}

#[tokio::test]
async fn quota_alert_edges_follow_commit() {
    let corpus: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/fixtures/ai_1c/quota.json"
    ))
    .unwrap();
    let case = corpus["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["id"] == "quota_alerts_after_commit")
        .expect("recorded quota alert case");
    let inputs = &case["kwargs"];
    let expected = case["expect"]["result"]["steps"].as_array().unwrap();
    let Some(database) = tokio::task::spawn_blocking(|| {
        let database = isolated_database()?;
        let mut client = connect_readwrite_without_grant(database.url()).unwrap();
        client.batch_execute(SEED).unwrap();
        Some(database)
    })
    .await
    .unwrap() else {
        return;
    };
    let pool = Arc::new(
        Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-ai-usage-alert-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .unwrap(),
    );
    let clock = Arc::new(StepClock(Mutex::new(instant(
        inputs["start"].as_str().unwrap(),
    ))));
    let sink = Arc::new(RecordingSink {
        pool: Arc::clone(&pool),
        delivered: Mutex::new(Vec::new()),
    });
    let service = AlertedService {
        service: UsageService::new(Arc::clone(&pool), MACHINE_ID)
            .with_clock(Arc::<StepClock>::clone(&clock))
            .with_alert_sink(Arc::<RecordingSink>::clone(&sink)),
        sink,
    };
    let steps = inputs["steps"].as_array().unwrap();
    assert_eq!(steps.len(), expected.len());
    let mut deliveries = Vec::new();
    for (step, expected_step) in steps.iter().zip(expected) {
        let at = instant(step["at"].as_str().unwrap());
        *clock.0.lock().unwrap() = at;
        let (answer, delivered) = observe_with_alerts(&service, &observation(step, at)).await;
        assert_eq!(
            answer, expected_step["answer"],
            "observation snapshot at {at}"
        );
        let revision: i64 = pool
            .get()
            .await
            .unwrap()
            .query_one(
                "SELECT (extract(epoch FROM observed_at) * 1000000)::bigint
                 FROM provider_capacity_snapshots
                 WHERE machine_id = $1::text::uuid AND provider = 'agy'",
                &[&MACHINE_ID],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(
            Instant::from_micros(revision).to_string(),
            expected_step["row_observed_at_after_observe"]
                .as_str()
                .unwrap()
        );
        deliveries.push(json!(delivered));
    }
    let expected_deliveries: Vec<_> = expected
        .iter()
        .map(|step| step["delivered"].clone())
        .collect();
    assert_eq!(
        deliveries, expected_deliveries,
        "committed quota alert edges"
    );
}
