use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::Body;
use gobby_core::admission::AgentClaims;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::admission::agent::{AgentAuthority, AuthorityUnavailable};
use gobby_daemon::front_door::admission::browser::{
    BrowserTestingOwner, BrowserTestingRegistry, CapabilityLiveness,
};
use gobby_daemon::front_door::admission::cookie::{SessionCookieVerifier, token_hash};
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::lifecycle::worker_exchange::{ExchangeDriver, Request as WorkerRequest};
use gobby_daemon::lifecycle::worker_handshake::{ChannelError, WorkerChannel, WorkerSession};
use gobby_daemon::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};
use gobby_sessions::mutate::{status_effect_sink, update_status_in};
use gobby_test_support::credentials::{
    AgentTokenClaims, mint_agent_token, write_capability_signing_key,
};
use http_body_util::BodyExt;
use hyper::Request;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::stub_backend;

const CORPUS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/contracts/v3");
const API_KEY: &str = "Bearer gobby_003aUlTJC7tjlCTQj2uNU3MFagCXG9LRKRcwGkBIDlf1Yo7hP";
const USER: &str = "32000000-0000-4000-8000-000000000003";
const MACHINE: &str = "32000000-0000-4000-8000-000000000004";
const SESSION: &str = "32000000-0000-4000-8000-000000000001";
const PROJECT: &str = "32000000-0000-4000-8000-000000000002";
const FOREIGN_PROJECT: &str = "32000000-0000-4000-8000-000000000007";
const RUN: &str = "32000000-0000-4000-8000-000000000008";
const COOKIE: &str = "sessions-family-fixture-cookie";

struct FailingCommsWorker(mpsc::UnboundedSender<Value>);

impl WorkerChannel for FailingCommsWorker {
    async fn exchange(
        &mut self,
        request: &[u8],
        _reply_limit: usize,
    ) -> Result<Vec<u8>, ChannelError> {
        let frame: Value = serde_json::from_slice(request).expect("worker request frame");
        assert_eq!(frame["command"], "invoke");
        self.0
            .send(frame["body"].clone())
            .expect("test worker observer");
        Ok(serde_json::to_vec(&json!({
            "protocol_version": frame["protocol_version"],
            "generation": frame["generation"],
            "operation_id": frame["operation_id"],
            "error": {"code": "op_failed", "message": "fixture comms failure"},
        }))
        .expect("worker reply frame"))
    }
}

#[test]
fn comms_worker_receives_only_native_commits() -> anyhow::Result<()> {
    let Some(run) = crate::fixture_database::ready_database() else {
        return Ok(());
    };
    let mut seed = connect_readwrite_without_grant(run.url())?;
    seed.batch_execute(&format!(
        "INSERT INTO users (id, email, name, password_hash)
         VALUES ('{USER}', 'sessions-worker@example.test', 'Synthetic', 'synthetic');
         INSERT INTO machines (id, hostname, owner_user_id)
         VALUES ('{MACHINE}', 'sessions-worker', '{USER}');
         INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'sessions-worker');
         INSERT INTO sessions (id, machine_id, external_id, source, project_id, status, seq_num)
         VALUES ('{SESSION}', '{MACHINE}', 'worker-fixture', 'codex', '{PROJECT}', 'active', 9);"
    ))?;
    drop(seed);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Pool::build(
                run.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-test-sessions-worker".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?;
            let (frames, mut observed) = mpsc::unbounded_channel();
            let (retire, _retirements) = mpsc::unbounded_channel();
            let session = WorkerSession::new(1).expect("worker generation is nonzero");
            let (driver, exchange) =
                ExchangeDriver::spawn(FailingCommsWorker(frames), session, retire);
            let sink = status_effect_sink(Arc::new(|_| {}), move |op, params| {
                let reply = exchange
                    .try_request(WorkerRequest::Invoke {
                        op: op.into(),
                        params,
                        not_after: None,
                    })
                    .expect("the fixture worker accepts its one invocation");
                tokio::spawn(async move {
                    let _ = reply.await;
                });
            });
            let python = Command::new("uv")
                .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
                .env("DATABASE_URL", run.url())
                .env("GOBBY_TEST_PROTECT", "1")
                .env("SES2_FIXTURE_SESSION", SESSION)
                .args([
                    "run",
                    "--no-sync",
                    "python",
                    "-c",
                    r#"
import os
from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.storage.sessions import SessionManager

db = PostgresHubDatabase(os.environ["DATABASE_URL"])
try:
    db.open()
    row = SessionManager(db).update_status(os.environ["SES2_FIXTURE_SESSION"], "paused")
    assert row is not None and row.status == "paused"
finally:
    db.close()
"#,
                ])
                .output()?;
            anyhow::ensure!(
                python.status.success(),
                "Python fixture status write: {}",
                python.status
            );
            assert!(observed.try_recv().is_err());
            let id: uuid::Uuid = SESSION.parse()?;
            let timestamp = "2026-01-02T03:04:05.000678Z";
            let rolled_back = pool
                .transaction(None, async |tx| -> anyhow::Result<()> {
                    update_status_in(
                        tx,
                        id,
                        "active",
                        Some(timestamp.parse()?),
                        Arc::clone(&sink),
                    )
                    .await?;
                    assert!(observed.try_recv().is_err());
                    anyhow::bail!("fixture rollback")
                })
                .await
                .expect_err("caller rolled back");
            assert_eq!(rolled_back.to_string(), "fixture rollback");
            assert!(observed.try_recv().is_err());
            pool.transaction(None, async |tx| -> anyhow::Result<()> {
                update_status_in(tx, id, "active", Some(timestamp.parse()?), sink).await?;
                assert!(observed.try_recv().is_err());
                Ok(())
            })
            .await?;
            let frame = tokio::time::timeout(Duration::from_secs(5), observed.recv()).await?;
            assert_eq!(
                frame,
                Some(json!({
                    "op": "communications.session_status_transition",
                    "params": {
                        "session_id": SESSION, "project_id": PROJECT, "agent_run_id": null,
                        "status": "active", "transitioned_at": timestamp, "seq_num": 9,
                        "source": "codex", "session_ref": "sessions-worker#9",
                    },
                }))
            );
            driver.drain().await;
            assert!(
                observed.try_recv().is_err(),
                "worker failure triggered a second invocation"
            );
            let status: String = pool
                .get()
                .await?
                .query_one("SELECT status FROM sessions WHERE id = $1", &[&id])
                .await?
                .get(0);
            assert_eq!(status, "active");
            Ok::<_, anyhow::Error>(())
        })?;
    run.teardown()?;
    Ok(())
}

struct FixtureKey;

impl KeyResolver for FixtureKey {
    fn resolve<'a>(&'a self, _key_hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async {
            Ok(Some(KeyIdentity {
                user_id: USER.into(),
                machine_id: MACHINE.into(),
                key_id: "32000000-0000-4000-8000-000000000006".into(),
            }))
        })
    }
}

struct FixtureCapability;

impl AgentAuthority for FixtureCapability {
    fn is_live<'a>(
        &'a self,
        claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async move { Ok(claims.session_id == SESSION && claims.project_id == PROJECT) })
    }

    fn resolve_session<'a>(
        &'a self,
        reference: &'a str,
        project_id: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, AuthorityUnavailable>> {
        Box::pin(async move {
            Ok((reference == SESSION && project_id == PROJECT).then(|| SESSION.to_owned()))
        })
    }
}

impl CapabilityLiveness for FixtureCapability {
    fn is_live<'a>(&'a self, claims: &'a AgentClaims) -> BoxFut<'a, bool> {
        Box::pin(async move { claims.session_id == SESSION && claims.project_id == PROJECT })
    }
}

fn recording(name: &str) -> Value {
    let file = Path::new(CORPUS).join(format!("{name}.json"));
    serde_json::from_slice(&std::fs::read(&file).expect("read the Python session recording"))
        .expect("parse the Python session recording")
}

async fn elected_request(
    door: &FrontDoor,
    case: &Value,
    credential: Option<(&str, &str)>,
) -> (u16, Value) {
    let request = &case["request"];
    let mut builder = Request::builder()
        .method(request["method"].as_str().expect("recorded method"))
        .uri(request["path"].as_str().expect("recorded path"))
        .header("host", "localhost");
    for (name, value) in request["headers"].as_object().expect("recorded headers") {
        builder = builder.header(name, value.as_str().expect("recorded header value"));
    }
    if let Some((header, value)) = credential {
        builder = builder.header(header, value);
    }
    let body = if request["body"].is_null() {
        Body::empty()
    } else {
        builder = builder.header("content-type", "application/json");
        Body::from(serde_json::to_vec(&request["body"]).expect("encode recorded request body"))
    };
    answer(door, builder.body(body).expect("request")).await
}

/// The front door's status and body for one request.
async fn answer(door: &FrontDoor, request: Request<Body>) -> (u16, Value) {
    let response = door
        .handle(request, "127.0.0.1:4000".parse().unwrap(), false)
        .await;
    let status = response.status().as_u16();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    let body = serde_json::from_slice(&bytes).unwrap_or_else(|_| {
        if bytes.is_empty() {
            Value::Null
        } else {
            Value::String(String::from_utf8_lossy(&bytes).into_owned())
        }
    });
    (status, body)
}

fn context(home: &Path, pool: Arc<Pool>) -> Arc<FamilyContext> {
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    Arc::new(FamilyContext::new(ContextParts {
        publisher: Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default())),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(pool),
        config,
        home: home.to_path_buf(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions: Extensions::new(),
    }))
}

fn with_sessions_hub(
    test: impl AsyncFnOnce(&FrontDoor, &Arc<Pool>, &str, &str) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let Some(run) = crate::fixture_database::ready_database() else {
        return Ok(());
    };
    let home = tempfile::tempdir()?;
    std::fs::write(home.path().join("machine_id"), MACHINE)?;
    let mut seed = connect_readwrite_without_grant(run.url())?;
    seed.batch_execute(&format!(
        "INSERT INTO users (id, email, name, password_hash)
         VALUES ('{USER}', 'sessions-family@example.test', 'Synthetic', 'synthetic');
         INSERT INTO machines (id, hostname, owner_user_id)
         VALUES ('{MACHINE}', 'sessions-family', '{USER}');
         INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'sessions-family'),
            ('{FOREIGN_PROJECT}', 'sessions-family-foreign');"
    ))?;
    seed.execute(
        "INSERT INTO auth_sessions (id, user_id, token_hash, expires_at)
         VALUES (gen_random_uuid(), $1::text::uuid, $2, now() + interval '1 hour')",
        &[&USER, &token_hash(COOKIE)],
    )?;
    drop(seed);

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Arc::new(Pool::build(
                run.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-test-sessions".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?);
            let auth = AuthState::new(
                "fixture-backend-proof".into(),
                Some(Arc::new(FixtureKey)),
                home.path().join("bootstrap.yaml"),
            )?;
            let (claims, agent) = fixture_agent(home.path());
            let browser_testing = Arc::new(BrowserTestingRegistry::new());
            let confined = format!("gobby_session={}", browser_testing.mint(USER, &claims));
            let mut state =
                FrontDoorState::new("127.0.0.1:9".parse()?, BackendState::Down, Arc::new(auth))
                    .with_credential_home(home.path().to_path_buf())
                    .with_session_cookies(Arc::new(SessionCookieVerifier::new(Arc::clone(&pool))))
                    .with_agent_authority(Arc::new(FixtureCapability))
                    .with_browser_testing(
                        BrowserTestingOwner::Native,
                        browser_testing,
                        Arc::new(FixtureCapability),
                    );
            state.context = context(home.path(), Arc::clone(&pool));
            let table = RouteTable::new(
                FAMILIES,
                &BTreeMap::from([("sessions".into(), RouteBackend::Native)]),
                &state,
            );
            let door = FrontDoor::new(state, table);
            test(&door, &pool, &agent, &confined).await
        })?;
    run.teardown()?;
    Ok(())
}

#[test]
fn registration_at_the_front_door_matches_python() -> anyhow::Result<()> {
    with_sessions_hub(async |door, pool, _, _| {
        let cookie = format!("gobby_session={COOKIE}");
        for (variant, credential) in [
            ("api_key", ("authorization", API_KEY)),
            ("cookie", ("cookie", cookie.as_str())),
        ] {
            let mut case = recording(&format!(
                "sessions_http_admission_post_sessions_register_{variant}"
            ));
            case["request"]["body"]["project_id"] = json!(PROJECT);
            let (status, body) = elected_request(door, &case, Some(credential)).await;
            assert_eq!(
                json!(status),
                case["response"]["status"],
                "{variant}: {body}"
            );
            let id: uuid::Uuid = body["id"]
                .as_str()
                .expect("registered session ID")
                .parse()?;
            let mut expected = case["response"]["body"].clone();
            expected["id"] = json!(id);
            expected["machine_id"] = json!(MACHINE);
            assert_eq!(body, expected);
            let stored = pool.get().await?.query_one(
                    "SELECT external_id, project_id::text, machine_id::text, status FROM sessions WHERE id = $1", &[&id],
                ).await?;
            assert_eq!(
                stored.get::<_, String>(0),
                expected["external_id"].as_str().unwrap()
            );
            assert_eq!(stored.get::<_, String>(1), PROJECT);
            assert_eq!(stored.get::<_, String>(2), MACHINE);
            assert_eq!(stored.get::<_, String>(3), "active");
            assert_eq!(
                elected_request(door, &case, Some(credential)).await,
                (status, body)
            );
        }
        let mut missing = recording("sessions_http_register_no_external_id");
        missing["request"]["body"]["project_id"] = json!(PROJECT);
        missing["response"]["body"]["detail"][0]["input"] = missing["request"]["body"].clone();
        assert_eq!(
            elected_request(door, &missing, Some(("authorization", API_KEY))).await,
            (422, missing["response"]["body"].clone())
        );
        let unknown = recording("sessions_http_register_unknown_project");
        assert_eq!(
            elected_request(door, &unknown, Some(("authorization", API_KEY))).await,
            (500, unknown["response"]["body"].clone())
        );
        let count: i64 = pool
            .get()
            .await?
            .query_one("SELECT count(*) FROM sessions", &[])
            .await?
            .get(0);
        assert_eq!(count, 2);
        Ok::<_, anyhow::Error>(())
    })
}

#[test]
fn reregistration_revives_only_the_resolved_http_caller() -> anyhow::Result<()> {
    const OTHER: &str = "32000000-0000-4000-8000-000000000009";
    with_sessions_hub(async |door, pool, _, _| {
        let client = pool.get().await?;
        client.batch_execute(&format!(
            "INSERT INTO sessions
                 (id, external_id, machine_id, source, project_id, seq_num, session_type, status, transcript_processed)
             VALUES ('{SESSION}', 'expired-terminal', '{MACHINE}', 'codex', '{PROJECT}', 1, 'terminal', 'expired', true),
                    ('{OTHER}', 'other-terminal', '{MACHINE}', 'codex', '{PROJECT}', 2, 'terminal', 'active', false);"
        )).await?;
        drop(client);
        // An API key is not bound to a session, so admission refuses one that names a caller.
        let cookie = format!("gobby_session={COOKIE}");
        for (caller, expected_status, processed) in [
            (None, "expired", true),
            (Some("missing-project#999"), "expired", true),
            (Some(OTHER), "expired", true),
            (Some("sessions-family#1"), "active", false),
        ] {
            let mut case = json!({
                "request": {
                    "method": "POST",
                    "path": "/api/sessions/register",
                    "headers": {},
                    "body": {"external_id": "expired-terminal", "source": "codex", "project_id": PROJECT}
                }
            });
            if let Some(caller) = caller {
                case["request"]["headers"]["X-Gobby-Session-Id"] = json!(caller);
            }
            assert_eq!(
                elected_request(door, &case, Some(("cookie", cookie.as_str()))).await,
                (
                    200,
                    json!({
                        "status": "registered",
                        "external_id": "expired-terminal",
                        "id": SESSION,
                        "machine_id": MACHINE,
                        "session_status": expected_status,
                    })
                ),
                "caller {caller:?}",
            );
            let row = pool
                .get()
                .await?
                .query_one(
                    "SELECT status, transcript_processed FROM sessions WHERE id = $1::text::uuid",
                    &[&SESSION],
                )
                .await?;
            assert_eq!(row.get::<_, String>(0), expected_status);
            assert_eq!(row.get::<_, bool>(1), processed);
        }
        Ok(())
    })
}

#[test]
fn http_status_update_serves_cross_project_api_keys_and_cookies() -> anyhow::Result<()> {
    with_sessions_hub(async |door, pool, _, _| {
        let cookie = format!("gobby_session={COOKIE}");
        for (seq, variant, credential) in [
            (1_i32, "api_key", ("authorization", API_KEY)),
            (2_i32, "cookie", ("cookie", cookie.as_str())),
        ] {
            let mut case = recording(&format!(
                "sessions_http_admission_post_sessions_update_status_{variant}"
            ));
            let expected = &mut case["response"]["body"]["session"];
            let external_id = expected["external_id"].as_str().unwrap().to_owned();
            let id: uuid::Uuid = expected["id"].as_str().unwrap().parse()?;
            expected["project_id"] = json!(FOREIGN_PROJECT);
            expected["machine_id"] = json!(MACHINE);
            expected["seq_num"] = json!(seq);
            expected["ref"] = json!(format!("sessions-family-foreign#{seq}"));
            pool.get().await?.execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num,
                                       status, transcript_processed, created_at, updated_at, last_activity)
                 VALUES ($1, $2, $3::text::uuid, 'claude', $4::text::uuid, $5, 'active', true,
                         '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00',
                         '2100-01-01T00:00:00+00:00')",
                &[&id, &external_id, &MACHINE, &FOREIGN_PROJECT, &seq],
            ).await?;

            let (status, mut body) = elected_request(door, &case, Some(credential)).await;
            assert_eq!(
                json!(status),
                case["response"]["status"],
                "{variant}: {body}"
            );
            let updated_at = body["session"]["updated_at"]
                .as_str()
                .expect("session timestamp");
            let row = pool
                .get()
                .await?
                .query_one(
                    "SELECT status, project_id::text, seq_num,
                        updated_at = $2::text::timestamptz AND updated_at > created_at
                 FROM sessions WHERE id = $1",
                    &[&id, &updated_at],
                )
                .await?;
            assert_eq!(row.get::<_, String>(0), "paused");
            assert_eq!(row.get::<_, String>(1), FOREIGN_PROJECT);
            assert_eq!(row.get::<_, i32>(2), seq);
            assert!(
                row.get::<_, bool>(3),
                "response timestamp matches the stored update"
            );
            body["session"]["updated_at"] = json!("@mask@");
            assert_eq!(body, case["response"]["body"], "{variant}");
        }
        Ok(())
    })
}

async fn session_row_snapshot(pool: &Pool, id: uuid::Uuid) -> anyhow::Result<String> {
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT to_jsonb(s)::text FROM sessions AS s WHERE id = $1",
            &[&id],
        )
        .await?;
    Ok(row.get(0))
}

#[test]
fn http_status_update_errors_match_python_and_preserve_the_row() -> anyhow::Result<()> {
    with_sessions_hub(async |door, pool, _, _| {
        let invalid = recording("sessions_http_update_status_invalid_transition");
        let id: uuid::Uuid = invalid["request"]["body"]["session_id"]
            .as_str()
            .unwrap()
            .parse()?;
        pool.get()
            .await?
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
             VALUES ($1, 'expired-status', $2::text::uuid, 'claude', $3::text::uuid, 'expired')",
                &[&id, &MACHINE, &FOREIGN_PROJECT],
            )
            .await?;
        let before = session_row_snapshot(pool, id).await?;
        let mut terminal_transition = invalid.clone();
        terminal_transition["request"]["body"]["status"] = json!("paused");
        for case in [
            recording("sessions_http_update_status_missing_fields"),
            recording("sessions_http_update_status_unknown"),
            invalid,
            terminal_transition,
        ] {
            let (status, body) =
                elected_request(door, &case, Some(("authorization", API_KEY))).await;
            assert_eq!(
                json!(status),
                case["response"]["status"],
                "{}: {body}",
                case["name"]
            );
            assert_eq!(body, case["response"]["body"]);
            assert_eq!(session_row_snapshot(pool, id).await?, before);
        }
        let count: i64 = pool
            .get()
            .await?
            .query_one("SELECT count(*) FROM sessions", &[])
            .await?
            .get(0);
        assert_eq!(count, 1);
        Ok(())
    })
}

#[test]
fn http_bulk_move_serves_cross_project_api_keys_and_cookies() -> anyhow::Result<()> {
    with_sessions_hub(async |door, pool, _, _| {
        let cookie = format!("gobby_session={COOKIE}");
        for (seq, name, credential) in [
            (
                1_i32,
                "sessions_http_admission_post_sessions_bulk_move_api_key",
                ("authorization", API_KEY),
            ),
            (
                2_i32,
                "sessions_http_admission_post_sessions_bulk_move_cookie",
                ("cookie", cookie.as_str()),
            ),
            (
                3_i32,
                "sessions_http_bulk_move_row_errors",
                ("authorization", API_KEY),
            ),
        ] {
            let mut case = recording(name);
            case["request"]["body"]["target_project_id"] = json!(PROJECT);
            let id: uuid::Uuid = case["request"]["body"]["session_ids"][0]
                .as_str()
                .unwrap()
                .parse()?;
            pool.get().await?.execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
                 VALUES ($1, $2, $3::text::uuid, 'claude', $4::text::uuid, $5, 'active')",
                &[&id, &name, &MACHINE, &FOREIGN_PROJECT, &seq],
            ).await?;
            let (status, body) = elected_request(door, &case, Some(credential)).await;
            assert_eq!(json!(status), case["response"]["status"], "{name}: {body}");
            assert_eq!(body, case["response"]["body"], "{name}");
            let row = pool
                .get()
                .await?
                .query_one(
                    "SELECT project_id::text, seq_num, status FROM sessions WHERE id = $1",
                    &[&id],
                )
                .await?;
            assert_eq!(
                (
                    row.get::<_, String>(0),
                    row.get::<_, i32>(1),
                    row.get::<_, String>(2)
                ),
                (PROJECT.to_owned(), seq, "active".to_owned())
            );
        }
        Ok(())
    })
}

#[test]
fn http_bulk_move_errors_match_python_and_preserve_the_row() -> anyhow::Result<()> {
    with_sessions_hub(async |door, pool, _, _| {
        let unknown = recording("sessions_http_bulk_move_unknown_target");
        let id: uuid::Uuid = unknown["request"]["body"]["session_ids"][0]
            .as_str()
            .unwrap()
            .parse()?;
        pool.get().await?.execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
             VALUES ($1, 'unmoved', $2::text::uuid, 'claude', $3::text::uuid, 1, 'active')",
            &[&id, &MACHINE, &FOREIGN_PROJECT],
        ).await?;
        let before = session_row_snapshot(pool, id).await?;
        let (status, body) =
            elected_request(door, &unknown, Some(("authorization", API_KEY))).await;
        assert_eq!(json!(status), unknown["response"]["status"], "{body}");
        assert_eq!(body, unknown["response"]["body"]);
        assert_eq!(session_row_snapshot(pool, id).await?, before);

        let mut missing = unknown;
        for fields in [
            json!({"session_ids": [id]}),
            json!({"target_project_id": PROJECT}),
        ] {
            missing["request"]["body"] = fields;
            assert_eq!(
                elected_request(door, &missing, Some(("authorization", API_KEY))).await,
                (
                    400,
                    json!({"detail": "Required: session_ids (list) and target_project_id"})
                ),
            );
            assert_eq!(session_row_snapshot(pool, id).await?, before);
        }
        Ok(())
    })
}

#[test]
fn expire_at_the_front_door_preserves_cross_project_admission_and_effects() -> anyhow::Result<()> {
    with_sessions_hub(async |door, pool, agent, confined| {
        let browser = format!("gobby_session={COOKIE}");
        let credentials = [
            ("agent_token", ("authorization", agent), "active"),
            ("managed_cookie", ("cookie", confined), "active"),
            ("api_key", ("authorization", API_KEY), "expired"),
            ("cookie", ("cookie", browser.as_str()), "expired"),
        ];
        for (variant, credential, expected_status) in credentials {
            let id = uuid::Uuid::new_v4();
            pool.get()
                .await?
                .execute(
                    "INSERT INTO sessions (id, machine_id, external_id, source, project_id, status)
                 VALUES ($1, $2::text::uuid, $3, 'codex', $4::text::uuid, 'active')",
                    &[&id, &MACHINE, &variant, &FOREIGN_PROJECT],
                )
                .await?;
            let mut case = recording(&format!(
                "sessions_http_admission_post_sessions_session_id_expire_{variant}"
            ));
            case["request"]["path"] = json!(format!("/api/sessions/{id}/expire"));
            if expected_status == "expired" {
                case["response"]["body"]["session_id"] = json!(id);
            }
            let (status, body) = elected_request(door, &case, Some(credential)).await;
            assert_eq!(
                json!(status),
                case["response"]["status"],
                "{variant}: {body}"
            );
            assert_eq!(body, case["response"]["body"], "{variant}");
            let actual: String = pool
                .get()
                .await?
                .query_one("SELECT status FROM sessions WHERE id = $1", &[&id])
                .await?
                .get(0);
            assert_eq!(actual, expected_status, "{variant}");
        }
        Ok(())
    })
}

fn fixture_agent(home: &Path) -> (AgentClaims, String) {
    let sign_key = [0x52; 32];
    write_capability_signing_key(home, &sign_key).expect("write synthetic signing key");
    let now = i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .unwrap();
    let agent_claims = AgentClaims {
        kind: "agent_run".into(),
        session_id: SESSION.into(),
        project_id: PROJECT.into(),
        machine_id: MACHINE.into(),
        agent_run_id: Some(RUN.into()),
        managed_execution_id: None,
        iat: now,
        exp: now + 3600,
    };
    let agent = format!(
        "Bearer {}",
        mint_agent_token(
            &sign_key,
            &AgentTokenClaims {
                session_id: SESSION,
                project_id: PROJECT,
                machine_id: MACHINE,
                iat: agent_claims.iat,
                exp: agent_claims.exp,
                agent_run_id: Some(RUN),
                managed_execution_id: None,
                kind: Some("agent_run"),
            }
        ),
    );
    (agent_claims, agent)
}

#[tokio::test]
async fn routes_match_session_admission_for_unbound_credentials() {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let home = tempfile::tempdir().unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(home.path().join("break_glass"))
        .expect("private synthetic break-glass credential")
        .write_all(b"fixture-break-glass")
        .unwrap();
    let tripwire = json!({
        "response": {"status": 418, "headers": {"content-type": "application/json"}, "body": {"unexpected_proxy": true}}
    });
    let (backend, seen) = stub_backend(&tripwire).await;
    let (agent_claims, agent) = fixture_agent(home.path());
    let browser_testing = Arc::new(BrowserTestingRegistry::new());
    let confined_cookie = format!(
        "gobby_session={}",
        browser_testing.mint(USER, &agent_claims)
    );
    let auth = AuthState::new(
        "fixture-backend-proof".into(),
        Some(Arc::new(FixtureKey)),
        home.path().join("bootstrap.yaml"),
    )
    .expect("fixture auth state");
    let state = FrontDoorState::new(backend, BackendState::Down, Arc::new(auth))
        .with_credential_home(home.path().to_owned())
        .with_agent_authority(Arc::new(FixtureCapability))
        .with_browser_testing(
            BrowserTestingOwner::Native,
            browser_testing,
            Arc::new(FixtureCapability),
        );
    let table = RouteTable::new(
        FAMILIES,
        &BTreeMap::from([("sessions".into(), RouteBackend::Native)]),
        &state,
    );
    let door = FrontDoor::new(state, table);
    let routes = [
        "post_sessions_register",
        "post_sessions_update_status",
        "post_sessions_bulk_move",
        "post_sessions_session_id_expire",
        "post_sessions_session_id_release_composer",
        "post_sessions_variables_get",
        "post_sessions_variables_set",
        "post_sessions_session_ref_dirty_path_approvals",
        "post_sessions_session_ref_native_terminal_binding",
        "post_sessions_session_id_stop",
        "get_sessions_session_id_stop",
        "delete_sessions_session_id_stop",
    ];
    let credentials = [
        ("none", None),
        ("api_key_selector", Some(("authorization", API_KEY))),
        (
            "break_glass_selector",
            Some(("x-gobby-break-glass", "fixture-break-glass")),
        ),
        ("agent_token", Some(("authorization", agent.as_str()))),
        ("managed_cookie", Some(("cookie", confined_cookie.as_str()))),
    ];
    for route in routes {
        for (variant, credential) in credentials {
            let name = format!("sessions_http_admission_{route}_{variant}");
            let mut case = recording(&name);
            if case["response"]["status"] == 200 {
                // Python still answers a confined browser's GET of the stop signal.
                assert_eq!(
                    name,
                    "sessions_http_admission_get_sessions_session_id_stop_managed_cookie"
                );
                assert_eq!(
                    elected_request(&door, &case, credential).await,
                    (418, json!({"unexpected_proxy": true})),
                    "{name}"
                );
                let relayed = std::mem::take(&mut *seen.lock().unwrap());
                assert_eq!(relayed.len(), 1, "{name}");
                assert_eq!(relayed[0].method, "GET");
                assert_eq!(json!(relayed[0].target), case["request"]["path"]);
                assert_eq!(
                    relayed[0].headers.get("cookie").unwrap(),
                    confined_cookie.as_str()
                );
                assert!(relayed[0].body.is_empty());
                continue;
            }
            if variant == "agent_token" {
                // The recordings omit the identity headers every agent request carries.
                case["request"]["headers"] = json!({
                    "x-gobby-caller-project-id": PROJECT,
                    "x-gobby-session-id": SESSION,
                    "x-gobby-agent-run-id": RUN,
                });
            }
            if variant == "agent_token" && route.starts_with("post_sessions_variables_") {
                // Python decides which session an agent's reference names, so its own ID,
                // its own number, its `/clear` successor and a foreign session all reach it.
                let recorded = case["request"]["path"].as_str().unwrap().to_owned();
                let action = recorded.rsplit('/').next().unwrap();
                for target in [
                    SESSION,
                    "%231",
                    "32000000-0000-4000-8000-00000000000b",
                    recorded.split('/').nth(3).unwrap(),
                ] {
                    let path = format!("/api/sessions/{target}/variables/{action}");
                    case["request"]["path"] = json!(path);
                    assert_eq!(
                        elected_request(&door, &case, credential).await,
                        (418, json!({"unexpected_proxy": true})),
                        "{path}"
                    );
                    let relayed = std::mem::take(&mut *seen.lock().unwrap());
                    assert_eq!(relayed.len(), 1, "{path}");
                    assert_eq!(relayed[0].method, "POST");
                    assert_eq!(relayed[0].target, path);
                    assert_eq!(
                        relayed[0].headers.get("authorization").unwrap(),
                        agent.as_str()
                    );
                    assert_eq!(
                        relayed[0].body,
                        serde_json::to_vec(&case["request"]["body"]).unwrap()
                    );
                }
                continue;
            }
            let (status, body) = elected_request(&door, &case, credential).await;
            assert_eq!(json!(status), case["response"]["status"], "{name}: {body}");
            assert_eq!(body, case["response"]["body"], "{name}");
        }
    }
    let wrong = recording(
        "sessions_http_admission_post_sessions_session_ref_native_terminal_binding_wrong_break_glass",
    );
    let (status, body) = elected_request(
        &door,
        &wrong,
        Some(("x-gobby-break-glass", "wrong-fixture-value")),
    )
    .await;
    assert_eq!(json!(status), wrong["response"]["status"]);
    assert_eq!(body, wrong["response"]["body"]);

    let retired = json!({
        "request": {"method": "POST", "path": "/api/sessions/statusline", "headers": {}, "body": {}}
    });
    let (status, body) = elected_request(&door, &retired, Some(("authorization", API_KEY))).await;
    assert_eq!((status, body), (404, json!({"detail": "Not Found"})));
    assert!(seen.lock().expect("fixture backend requests").is_empty());
}
#[test]
fn mcp_registration_preserves_ambient_identity_and_revival() -> anyhow::Result<()> {
    use gobby_core::mcp::ToolContext;
    use gobby_daemon::mcp::registry_hook::{ServeDeps, production_registry};

    with_sessions_hub(async |_, pool, _, _| {
        let client = pool.get().await?;
        client.batch_execute(&format!(
            "INSERT INTO sessions
                 (id, external_id, machine_id, source, project_id, seq_num, session_type, status, transcript_processed)
             VALUES ('{SESSION}', 'expired-terminal', '{MACHINE}', 'codex', '{PROJECT}', 1, 'terminal', 'expired', true);"
        )).await?;
        let registry = production_registry(&ServeDeps {
            pool: Arc::clone(pool),
        })?;
        let canonical_ref = "sessions-family#1";
        let caller_mismatch = |observed| {
            json!({
                "error": "Registration identity does not match the current MCP session.",
                "error_code": "identity_mismatch",
                "session_id": SESSION,
                "session_ref": canonical_ref,
                "canonical_external_id": "expired-terminal",
                "observed_external_id": observed,
            })
        };
        let registered = |status, terminal_binding: Value| {
            json!({
                "session_id": SESSION,
                "session_ref": canonical_ref,
                "external_id": "expired-terminal",
                "status": status,
                "source": "codex",
                "project_id": PROJECT,
                "terminal_binding": terminal_binding,
            })
        };

        for (caller, external_id, project_id, expected, revived) in [
            (
                Some("missing-project#999"),
                "expired-terminal",
                PROJECT,
                json!({
                    "error": "Current MCP session could not be resolved.",
                    "error_code": "ambient_session_not_found",
                }),
                false,
            ),
            (
                Some(SESSION),
                "different-id",
                PROJECT,
                caller_mismatch("different-id"),
                false,
            ),
            (
                Some(SESSION),
                "expired-terminal",
                FOREIGN_PROJECT,
                caller_mismatch("expired-terminal"),
                false,
            ),
            (
                None,
                "expired-terminal",
                PROJECT,
                registered(
                    "expired",
                    json!({
                        "status": "unbound",
                        "reason": "Repair requires the current MCP session.",
                    }),
                ),
                false,
            ),
            (
                Some(SESSION),
                "expired-terminal",
                PROJECT,
                registered(
                    "active",
                    json!({
                        "status": "unbound",
                        "reason": "No unique verified native seat; operator terminal registration is required.",
                        "terminal_id": null,
                    }),
                ),
                true,
            ),
        ] {
            let result = registry
                .call(
                    "gobby-sessions",
                    "register_session",
                    ToolContext {
                        session_id: caller.map(str::to_owned),
                        project_id: Some(PROJECT.into()),
                        principal: Some(USER.into()),
                        machine_id: Some(MACHINE.into()),
                        ..ToolContext::default()
                    },
                    json!({
                        "external_id": external_id,
                        "source": "codex",
                        "machine_id": MACHINE,
                        "project_id": project_id,
                    }),
                )
                .await;
            assert_eq!(
                result.as_ref().ok(),
                Some(&expected),
                "caller={caller:?} external_id={external_id} project={project_id}: {result:?}"
            );
            let row = client
                .query_one(
                    "SELECT id::text, project_id::text, status, transcript_processed FROM sessions",
                    &[],
                )
                .await?;
            assert_eq!(row.get::<_, String>(0), SESSION);
            assert_eq!(row.get::<_, String>(1), PROJECT);
            assert_eq!(
                row.get::<_, String>(2),
                if revived { "active" } else { "expired" }
            );
            assert_eq!(row.get::<_, bool>(3), !revived);
        }
        Ok(())
    })
}

#[test]
fn a_caller_revives_only_a_session_its_process_still_owns() -> anyhow::Result<()> {
    use gobby_core::mcp::ToolContext;
    use gobby_core::process_identity::process_birth_identity;
    use gobby_daemon::mcp::registry_hook::{ServeDeps, production_registry};

    const CHILD: &str = "32000000-0000-4000-8000-00000000000a";
    let pid = std::process::id();
    let started = process_birth_identity(pid)
        .expect("this test's own process")
        .created_at;
    let running = json!({"parent_pid": pid, "parent_create_time": started});
    let exited = json!({"parent_pid": pid, "parent_create_time": 1.0});
    let none = Value::Null;
    with_sessions_hub(async |_, pool, _, _| {
        let client = pool.get().await?;
        let registry = production_registry(&ServeDeps {
            pool: Arc::clone(pool),
        })?;
        // (case, variables, the session's process, its child's status and process, revived)
        for (case, variables, context, child, revived) in [
            ("no markers", json!({}), &none, None, true),
            ("its process still runs", json!({}), &running, None, true),
            (
                "replaced by a fresh session",
                json!({"fresh_session_retired": true}),
                &running,
                None,
                false,
            ),
            (
                "cleared into another session",
                json!({"clear_attempt": {"consumed_by": CHILD}}),
                &running,
                None,
                false,
            ),
            (
                "clear consumed by itself",
                json!({"clear_attempt": {"consumed_by": SESSION}}),
                &running,
                None,
                true,
            ),
            (
                "a live child in the same process",
                json!({}),
                &running,
                Some(("active", &running)),
                false,
            ),
            (
                "an expired child in the same process",
                json!({}),
                &running,
                Some(("expired", &running)),
                true,
            ),
            (
                "a live child in another process",
                json!({}),
                &running,
                Some(("active", &exited)),
                true,
            ),
            ("its process exited", json!({}), &exited, None, false),
        ] {
            client.batch_execute("DELETE FROM sessions").await?;
            client
                .execute(
                    "INSERT INTO sessions
                         (id, external_id, machine_id, source, project_id, seq_num, session_type,
                          status, transcript_processed, terminal_context)
                     VALUES ($1::text::uuid, 'expired-terminal', $2::text::uuid, 'codex',
                             $3::text::uuid, 1, 'terminal', 'expired', true, $4)",
                    &[&SESSION, &MACHINE, &PROJECT, &context],
                )
                .await?;
            client
                .execute(
                    "INSERT INTO session_variables (session_id, variables)
                     VALUES ($1::text::uuid, $2)",
                    &[&SESSION, &variables],
                )
                .await?;
            if let Some((status, context)) = child {
                client
                    .execute(
                        "INSERT INTO sessions
                             (id, external_id, machine_id, source, project_id, seq_num,
                              session_type, status, parent_session_id, terminal_context)
                         VALUES ($1::text::uuid, 'child-terminal', $2::text::uuid, 'codex',
                                 $3::text::uuid, 2, 'terminal', $4, $5::text::uuid, $6)",
                        &[&CHILD, &MACHINE, &PROJECT, &status, &SESSION, &context],
                    )
                    .await?;
            }
            let result = registry
                .call(
                    "gobby-sessions",
                    "register_session",
                    ToolContext {
                        session_id: Some(SESSION.into()),
                        project_id: Some(PROJECT.into()),
                        principal: Some(USER.into()),
                        machine_id: Some(MACHINE.into()),
                        ..ToolContext::default()
                    },
                    json!({"external_id": "expired-terminal", "source": "codex"}),
                )
                .await;
            let expected = if revived { "active" } else { "expired" };
            assert_eq!(
                result.as_ref().ok().map(|reply| &reply["status"]),
                Some(&json!(expected)),
                "{case}: {result:?}"
            );
            let status: String = client
                .query_one(
                    "SELECT status FROM sessions WHERE id = $1::text::uuid",
                    &[&SESSION],
                )
                .await?
                .get(0);
            assert_eq!(status, expected, "{case}");
        }
        Ok(())
    })
}

#[test]
fn mcp_status_line_checks_the_target_against_the_caller() -> anyhow::Result<()> {
    use gobby_core::mcp::{ToolContext, ToolRegistry};
    use gobby_daemon::front_door::sessions::tools;
    use gobby_sessions::status_line::TranscriptFlush;

    const FOREIGN: &str = "32000000-0000-4000-8000-000000000009";
    with_sessions_hub(async |_, pool, _, _| {
        let client = pool.get().await?;
        client.batch_execute(&format!(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status_line)
             VALUES ('{SESSION}', 'home-status', '{MACHINE}', 'codex', '{PROJECT}', 1, NULL),
                    ('{FOREIGN}', 'away-status', '{MACHINE}', 'codex', '{FOREIGN_PROJECT}', 1, 'Untouched');"
        )).await?;
        let registry = ToolRegistry::new(vec![Box::new(tools(pool).with_transcript_flusher(
            Arc::new(|_| Box::pin(async { TranscriptFlush::Flushed })),
        ))])?;
        let refusal = &recording("sessions_mcp_status_line_other_session")["response"];
        for (credential, principal, agent_run_id) in [
            ("agent", None, Some(RUN.into())),
            ("API key", Some(USER.into()), None),
        ] {
            let caller = ToolContext {
                session_id: Some(SESSION.into()),
                project_id: Some(PROJECT.into()),
                machine_id: Some(MACHINE.into()),
                principal,
                agent_run_id,
                ..ToolContext::default()
            };
            for (target, expected) in [
                (FOREIGN, refusal.clone()),
                (
                    SESSION,
                    json!({"success": true, "session_id": SESSION, "status_line": credential}),
                ),
            ] {
                let result = registry
                    .call(
                        "gobby-sessions",
                        "set_status_line",
                        caller.clone(),
                        json!({"session_id": target, "status_line": credential}),
                    )
                    .await;
                assert_eq!(
                    result.as_ref().ok(),
                    Some(&expected),
                    "{credential} target={target}: {result:?}"
                );
            }
            let foreign: String = client
                .query_one(
                    "SELECT status_line FROM sessions WHERE id = $1::text::uuid",
                    &[&FOREIGN],
                )
                .await?
                .get(0);
            assert_eq!(foreign, "Untouched");
            let home: String = client
                .query_one(
                    "SELECT status_line FROM sessions WHERE id = $1::text::uuid",
                    &[&SESSION],
                )
                .await?
                .get(0);
            assert_eq!(home, credential);
        }
        Ok(())
    })
}

#[test]
fn mcp_status_line_catches_up_the_transcript_before_it_writes() -> anyhow::Result<()> {
    use std::sync::Mutex;

    use gobby_core::mcp::{ToolContext, ToolRegistry};
    use gobby_daemon::front_door::sessions::tools;
    use gobby_daemon::mcp::registry_hook::{ServeDeps, production_registry};
    use gobby_sessions::status_line::TranscriptFlush;

    with_sessions_hub(async |_, pool, _, _| {
        let id: uuid::Uuid = SESSION.parse()?;
        let client = pool.get().await?;
        client
            .batch_execute(&format!(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num)
                 VALUES ('{SESSION}', 'home-status', '{MACHINE}', 'codex', '{PROJECT}', 1);"
            ))
            .await?;
        let refusal = json!({
            "success": false,
            "error_code": "status_line_transcript_unavailable",
            "error": "Could not catch up the session transcript before setting its status line.",
        });
        let flushed: Arc<Mutex<Vec<uuid::Uuid>>> = Arc::default();
        let with_owner = |outcome: fn() -> TranscriptFlush| {
            let flushed = Arc::clone(&flushed);
            ToolRegistry::new(vec![Box::new(tools(pool).with_transcript_flusher(
                Arc::new(move |session| {
                    flushed.lock().unwrap().push(session);
                    Box::pin(async move { outcome() })
                }),
            ))])
        };
        // No production owner is bound yet, so the production registry refuses as a failed
        // flush does.
        let unbound = production_registry(&ServeDeps {
            pool: Arc::clone(pool),
        })?;
        for (case, registry, owned, accepted) in [
            (
                "flushed",
                with_owner(|| TranscriptFlush::Flushed)?,
                true,
                true,
            ),
            (
                "unregistered",
                with_owner(|| TranscriptFlush::Unregistered)?,
                true,
                true,
            ),
            (
                "failed",
                with_owner(|| TranscriptFlush::Unavailable)?,
                true,
                false,
            ),
            ("unbound", unbound, false, false),
        ] {
            client
                .execute(
                    "UPDATE sessions SET status_line = 'Before' WHERE id = $1",
                    &[&id],
                )
                .await?;
            let before = session_row_snapshot(pool, id).await?;
            let call = async |line: &str| {
                registry
                    .call(
                        "gobby-sessions",
                        "set_status_line",
                        ToolContext {
                            session_id: Some(SESSION.into()),
                            project_id: Some(PROJECT.into()),
                            machine_id: Some(MACHINE.into()),
                            principal: Some(USER.into()),
                            ..ToolContext::default()
                        },
                        json!({"status_line": line}),
                    )
                    .await
            };
            let reply = call(case).await;
            if accepted {
                let expected = json!({"success": true, "session_id": SESSION, "status_line": case});
                assert_eq!(reply.as_ref().ok(), Some(&expected), "{case}: {reply:?}");
            } else {
                assert_eq!(reply.as_ref().ok(), Some(&refusal), "{case}: {reply:?}");
                assert_eq!(session_row_snapshot(pool, id).await?, before, "{case}");
            }
            let expected_flushes = if owned { vec![id] } else { vec![] };
            assert_eq!(
                std::mem::take(&mut *flushed.lock().unwrap()),
                expected_flushes
            );

            // A blank line clears the override and needs no transcript.
            let cleared = call("  ").await;
            assert_eq!(
                cleared.as_ref().ok(),
                Some(&json!({"success": true, "session_id": SESSION, "status_line": null})),
                "{case}: {cleared:?}"
            );
            assert!(flushed.lock().unwrap().is_empty(), "{case}");
            let stored: Option<String> = client
                .query_one("SELECT status_line FROM sessions WHERE id = $1", &[&id])
                .await?
                .get(0);
            assert_eq!(stored, None, "{case}");
        }
        Ok(())
    })
}

#[test]
fn mcp_registration_refuses_an_explicit_foreign_machine() -> anyhow::Result<()> {
    use gobby_core::mcp::ToolContext;
    use gobby_daemon::mcp::registry_hook::{ServeDeps, production_registry};

    const AWAY: &str = "32000000-0000-4000-8000-00000000000c";
    with_sessions_hub(async |_, pool, _, _| {
        let client = pool.get().await?;
        client
            .batch_execute(&format!(
                "INSERT INTO machines (id, hostname, owner_user_id)
                 VALUES ('{AWAY}', 'sessions-away', '{USER}');
                 UPDATE machines SET last_seen = '2026-01-01T00:00:00+00:00';"
            ))
            .await?;
        let registry = production_registry(&ServeDeps {
            pool: Arc::clone(pool),
        })?;
        // Python compares the texts, so a value that is no machine ID is refused the same way.
        for machine in [AWAY, "not-a-machine", &MACHINE.replace('-', "")] {
            let result = registry
                .call(
                    "gobby-sessions",
                    "register_session",
                    ToolContext {
                        project_id: Some(PROJECT.into()),
                        principal: Some(USER.into()),
                        machine_id: Some(MACHINE.into()),
                        ..ToolContext::default()
                    },
                    json!({"external_id": "away", "source": "codex", "machine_id": machine}),
                )
                .await;
            let expected = json!({
                "success": false,
                "error": format!(
                    "Session away belongs to machine {machine}, not current machine {MACHINE}"
                ),
                "error_code": "machine_ownership_mismatch",
                "resource_kind": "session",
                "resource_id": "away",
                "owner_machine_id": machine,
                "current_machine_id": MACHINE,
            });
            assert_eq!(result.as_ref().ok(), Some(&expected), "{result:?}");
            let effects = client
                .query_one(
                    "SELECT (SELECT count(*) FROM sessions),
                            (SELECT count(*) FROM machines
                             WHERE last_seen <> '2026-01-01T00:00:00+00:00')",
                    &[],
                )
                .await?;
            assert_eq!(effects.get::<_, i64>(0), 0, "{machine}");
            assert_eq!(effects.get::<_, i64>(1), 0, "{machine}");
        }
        Ok(())
    })
}

/// Every expected answer was recorded from the route's model and Gobby's exception handlers on
/// the pinned FastAPI, except where a comment gives what Python does instead.
#[test]
fn register_refuses_unreadable_bodies_as_fastapi_does() -> anyhow::Result<()> {
    const JSON: Option<&str> = Some("application/json");
    const NAMED: &[u8] = br#"{"external_id": "raw-body"}"#;
    let refused = |kind: &str, message: &str, input: Value| json!({"detail": [{"type": kind, "loc": ["body"], "msg": message, "input": input}]});
    let invalid = |position: usize, error: &str| {
        json!({"detail": [{
            "type": "json_invalid",
            "loc": ["body", position],
            "msg": "JSON decode error",
            "input": {},
            "ctx": {"error": error},
        }]})
    };
    let not_an_object = |input: &str| {
        refused(
            "model_attributes_type",
            "Input should be a valid dictionary or object to extract fields from",
            json!(input),
        )
    };
    let unreadable = json!({"detail": "There was an error parsing the body"});
    let missing = refused("missing", "Field required", Value::Null);
    let named = std::str::from_utf8(NAMED)?;
    let unclosed = "[".repeat(200_000);
    with_sessions_hub(async |door, pool, _, _| {
        for (content_type, body, status, expected) in [
            (JSON, &b""[..], 422, missing.clone()),
            (JSON, b"null", 422, missing.clone()),
            (
                JSON,
                b"{\"external_id\": \"a\",\n  \"source\": }",
                422,
                invalid(33, "Expecting value"),
            ),
            (
                JSON,
                "{\"é\": \"é\", x}".as_bytes(),
                422,
                invalid(11, "Expecting property name enclosed in double quotes"),
            ),
            (JSON, b"{} x", 422, invalid(3, "Extra data")),
            (
                Some("application/problem+json; charset=utf-8"),
                b"{",
                422,
                invalid(1, "Expecting property name enclosed in double quotes"),
            ),
            (JSON, b"{\xff}", 400, unreadable),
            // Python reads `NaN` and `Infinity`.
            (
                JSON,
                br#"{"external_id": NaN}"#,
                422,
                invalid(16, "Expecting value"),
            ),
            (
                JSON,
                br#"{"external_id": "a", "x": Infinity}"#,
                422,
                invalid(26, "Expecting value"),
            ),
            // Python's decoder runs out of recursion here, and FastAPI answers 400.
            (
                JSON,
                unclosed.as_bytes(),
                422,
                invalid(200_000, "Expecting value"),
            ),
            (None, NAMED, 422, not_an_object(named)),
            (Some("text/plain"), NAMED, 422, not_an_object(named)),
            (Some("text/plain"), b"{", 422, not_an_object("{")),
            (
                Some("text/plain"),
                b"\xff\xfe",
                500,
                json!({
                    "status": "error",
                    "message": "Internal server error",
                    "error_logged": true,
                }),
            ),
        ] {
            let mut request = Request::builder()
                .method("POST")
                .uri("/api/sessions/register")
                .header("host", "localhost")
                .header("authorization", API_KEY);
            if let Some(content_type) = content_type {
                request = request.header("content-type", content_type);
            }
            let request = request.body(Body::from(body.to_vec()))?;
            assert_eq!(
                answer(door, request).await,
                (status, expected),
                "{content_type:?} {}",
                String::from_utf8_lossy(body)
            );
        }
        // Python's decoder reads these and serde_json cannot hold them, so no position is known.
        let deep = format!(
            "{{\"external_id\": \"a\", \"x\": {}{}}}",
            "[".repeat(200),
            "]".repeat(200)
        );
        // Python refuses an integer this long, and FastAPI answers 400.
        let long = format!("{{\"external_id\": \"a\", \"x\": {}}}", "9".repeat(5_000));
        for body in [
            r#"{"external_id": "a", "x": 1e999}"#,
            r#"{"external_id": "\ud800"}"#,
            deep.as_str(),
            long.as_str(),
        ] {
            let request = Request::builder()
                .method("POST")
                .uri("/api/sessions/register")
                .header("host", "localhost")
                .header("authorization", API_KEY)
                .header("content-type", "application/json")
                .body(Body::from(body.to_owned()))?;
            let (status, reply) = answer(door, request).await;
            assert_eq!(status, 422, "{body}: {reply}");
            assert_eq!(reply["detail"][0]["type"], "json_invalid", "{body}");
            assert_eq!(reply["detail"][0]["loc"], json!(["body", 0]), "{body}");
        }
        let count: i64 = pool
            .get()
            .await?
            .query_one("SELECT count(*) FROM sessions", &[])
            .await?
            .get(0);
        assert_eq!(count, 0);
        Ok(())
    })
}

/// The browser-testing gate runs before Sessions and admits a confined browser to reads only,
/// its own project included.
#[test]
fn a_confined_browser_cannot_write_sessions_in_its_own_project() -> anyhow::Result<()> {
    with_sessions_hub(async |door, pool, _, confined| {
        let id: uuid::Uuid = SESSION.parse()?;
        pool.get()
            .await?
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
                 VALUES ($1, 'own-project', $2::text::uuid, 'codex', $3::text::uuid, 'active')",
                &[&id, &MACHINE, &PROJECT],
            )
            .await?;
        let before = session_row_snapshot(pool, id).await?;
        for (name, path) in [
            ("register", "/api/sessions/register".to_owned()),
            (
                "session_id_expire",
                format!("/api/sessions/{SESSION}/expire"),
            ),
        ] {
            let mut case = recording(&format!(
                "sessions_http_admission_post_sessions_{name}_managed_cookie"
            ));
            case["request"]["path"] = json!(path);
            if name == "register" {
                case["request"]["body"] = json!({
                    "external_id": "own-project", "source": "codex", "project_id": PROJECT,
                });
            }
            let (status, body) = elected_request(door, &case, Some(("cookie", confined))).await;
            assert_eq!(json!(status), case["response"]["status"], "{name}: {body}");
            assert_eq!(body, case["response"]["body"], "{name}");
            assert_eq!(session_row_snapshot(pool, id).await?, before, "{name}");
        }
        let count: i64 = pool
            .get()
            .await?
            .query_one("SELECT count(*) FROM sessions", &[])
            .await?
            .get(0);
        assert_eq!(count, 1);
        Ok(())
    })
}
