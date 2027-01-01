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

#[path = "sessions_family/reads.rs"]
mod reads;

const CORPUS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/contracts/v3");
const API_KEY: &str = "Bearer gobby_003aUlTJC7tjlCTQj2uNU3MFagCXG9LRKRcwGkBIDlf1Yo7hP";
const USER: &str = "32000000-0000-4000-8000-000000000003";
const MACHINE: &str = "32000000-0000-4000-8000-000000000004";
const SESSION: &str = "32000000-0000-4000-8000-000000000001";
const PROJECT: &str = "32000000-0000-4000-8000-000000000002";
const FOREIGN_PROJECT: &str = "32000000-0000-4000-8000-000000000007";
const RUN: &str = "32000000-0000-4000-8000-000000000008";
const COOKIE: &str = "sessions-family-fixture-cookie";
const CAPABILITY_KEY: [u8; 32] = [0x52; 32];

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
    fn try_is_live<'a>(
        &'a self,
        claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async move { Ok(claims.session_id == SESSION && claims.project_id == PROJECT) })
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
    answer_from_peer(door, request, "127.0.0.1:4000".parse().unwrap()).await
}

async fn answer_from_peer(
    door: &FrontDoor,
    request: Request<Body>,
    peer: std::net::SocketAddr,
) -> (u16, Value) {
    let response = door.handle(request, peer, false).await;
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

fn context(home: &Path, pool: Arc<Pool>, extensions: Extensions) -> Arc<FamilyContext> {
    context_with_publisher(
        home,
        pool,
        extensions,
        Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default())),
    )
}

fn context_with_publisher(
    home: &Path,
    pool: Arc<Pool>,
    extensions: Extensions,
    publisher: Arc<dyn gobby_core::family::FramePublisher>,
) -> Arc<FamilyContext> {
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    Arc::new(FamilyContext::new(ContextParts {
        publisher,
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(pool),
        config,
        home: home.to_path_buf(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    }))
}

fn with_sessions_hub(
    test: impl AsyncFnOnce(&FrontDoor, &Arc<Pool>, &str, &str) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    with_sessions_hub_and_repair(false, async |door, pool, agent, cookie, _| {
        test(door, pool, agent, cookie).await
    })
}

#[derive(Default)]
struct SessionsHubOptions {
    extensions: Extensions,
    publisher: Option<Arc<dyn gobby_core::family::FramePublisher>>,
    repair: bool,
    machine_key: bool,
}

fn with_sessions_hub_and_repair(
    repair: bool,
    test: impl AsyncFnOnce(&FrontDoor, &Arc<Pool>, &str, &str, Option<&str>) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    with_sessions_hub_options(
        SessionsHubOptions {
            repair,
            ..Default::default()
        },
        test,
    )
}

fn with_sessions_hub_options(
    options: SessionsHubOptions,
    test: impl AsyncFnOnce(&FrontDoor, &Arc<Pool>, &str, &str, Option<&str>) -> anyhow::Result<()>,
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
            let bootstrap_path = home.path().join("bootstrap.yaml");
            if options.machine_key {
                let token = API_KEY.strip_prefix("Bearer ").expect("fixture bearer");
                std::fs::write(&bootstrap_path, format!("api_key: {token}\n"))?;
            }
            let auth = AuthState::new(
                "fixture-backend-proof".into(),
                Some(Arc::new(FixtureKey)),
                bootstrap_path,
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
            let SessionsHubOptions {
                mut extensions,
                publisher,
                repair,
                ..
            } = options;
            let credential = if repair {
                gobby_core::break_glass::ensure_credential(home.path())?;
                extensions.insert(gobby_sessions::ports::NativeTerminalRepairPort(Arc::new(
                    FixtureRepair(Arc::clone(&pool)),
                )));
                gobby_core::break_glass::credential(&gobby_core::break_glass::path(home.path()))
            } else {
                None
            };
            extensions.insert(gobby_daemon::front_door::sessions::read_services(
                &pool,
                MACHINE.parse()?,
                Arc::new(gobby_chat::resume_read::ChatResumeReader::new(None)),
            ));
            state.context = match publisher {
                Some(publisher) => {
                    context_with_publisher(home.path(), Arc::clone(&pool), extensions, publisher)
                }
                None => context(home.path(), Arc::clone(&pool), extensions),
            };
            let table = RouteTable::new(
                FAMILIES,
                &BTreeMap::from([("sessions".into(), RouteBackend::Native)]),
                &state,
            );
            let door = FrontDoor::new(state, table);
            test(&door, &pool, &agent, &confined, credential.as_deref()).await
        })?;
    run.teardown()?;
    Ok(())
}

struct FixtureRepair(Arc<Pool>);

impl gobby_sessions::ports::NativeTerminalRepair for FixtureRepair {
    fn repair(
        &self,
        session_id: uuid::Uuid,
        terminal_id: uuid::Uuid,
    ) -> gobby_core::route_family::BoxFut<'_, Result<Value, gobby_core::domain_error::DomainError>>
    {
        Box::pin(async move {
            self.0.transaction(None, async |tx| -> Result<_, gobby_core::postgres_pool::TransactionError> {
                tx.execute("UPDATE terminals SET session_id = $2 WHERE id = $1", &[&terminal_id, &session_id]).await?;
                tx.execute("UPDATE sessions SET terminal_context = $2 WHERE id = $1",
                    &[&session_id, &json!({"gobby_terminal_id": terminal_id, "gobby_host_epoch": "fixture-epoch"})]).await?;
                Ok(json!({"status": "bound", "reason": "fixture verified native pane", "terminal_id": terminal_id}))
            }).await.map_err(gobby_core::domain_error::DomainError::internal)
        })
    }
}

#[test]
fn terminal_binding_requires_local_break_glass_and_codex() -> anyhow::Result<()> {
    with_sessions_hub_and_repair(true, async |door, pool, _, _, key| {
        use uuid::Uuid;

        let key = key.expect("isolated recovery credential");
        let codex = Uuid::parse_str(SESSION)?;
        let other = Uuid::from_u128(0x32000000000040008000000000000051);
        let terminal = Uuid::from_u128(0x32000000000040008000000000000052);
        let client = pool.get().await?;
        client.execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status, session_type)
             VALUES ($1, 'repair-codex', $3::text::uuid, 'codex', $4::text::uuid, 51, 'active', 'terminal'),
                    ($2, 'repair-droid', $3::text::uuid, 'droid', $4::text::uuid, 52, 'active', 'terminal')",
            &[&codex, &other, &MACHINE, &PROJECT],
        ).await?;
        client.execute(
            "INSERT INTO terminals (id, backend, ownership, state, machine_id, project_id, host_epoch,
                spawn_key, locator, locator_key)
             VALUES ($1, 'native', 'gobby', 'live', $2::text::uuid, $3::text::uuid, 'fixture-epoch',
                'fixture-spawn', '{\"host_terminal_id\": \"fixture-pane\"}', 'native:fixture-epoch:fixture-pane')",
            &[&terminal, &MACHINE, &PROJECT],
        ).await?;
        drop(client);

        let request = |session, credential, peer, with_api_key| async move {
            let mut builder =
                Request::post(format!("/api/sessions/{session}/native-terminal-binding"))
                    .header("host", "localhost")
                    .header("content-type", "application/json")
                    .header("x-forwarded-for", "127.0.0.1");
            if let Some(candidate) = credential {
                builder = builder.header("x-gobby-break-glass", candidate);
            }
            if with_api_key {
                builder = builder.header("authorization", API_KEY);
            }
            let request = builder
                .body(Body::from(json!({"terminal_id": terminal}).to_string()))
                .expect("repair request");
            answer_from_peer(door, request, peer).await
        };
        let loopback = "127.0.0.1:4000".parse()?;
        let remote = "192.0.2.1:4000".parse()?;
        let snapshot = || async {
            let row = pool
                .get()
                .await?
                .query_one(
                    "SELECT (SELECT terminal_context FROM sessions WHERE id = $1),
                        (SELECT terminal_context FROM sessions WHERE id = $2),
                        (SELECT session_id FROM terminals WHERE id = $3)",
                    &[&codex, &other, &terminal],
                )
                .await?;
            Ok::<_, anyhow::Error>((
                row.get::<_, Option<Value>>(0),
                row.get::<_, Option<Value>>(1),
                row.get::<_, Option<Uuid>>(2),
            ))
        };
        let before = snapshot().await?;
        for (candidate, peer) in [
            (None, loopback),
            (Some("wrong"), loopback),
            (Some(""), loopback),
            (Some(key), remote),
        ] {
            assert_eq!(
                request(codex, candidate, peer, true).await,
                (
                    403,
                    json!({"detail": "Local operator recovery key required"})
                )
            );
            assert_eq!(snapshot().await?, before);
        }
        assert_eq!(
            request(other, Some(key), loopback, false).await,
            (
                400,
                json!({"detail": "Native repair requires a Codex session"})
            )
        );
        assert_eq!(snapshot().await?, before);
        assert_eq!(
            request(codex, Some(key), loopback, false).await,
            (
                200,
                json!({"session_id": codex, "terminal_binding": {
                    "status": "bound", "reason": "fixture verified native pane", "terminal_id": terminal
                }})
            )
        );
        assert_eq!(
            snapshot().await?,
            (
                Some(json!({"gobby_terminal_id": terminal, "gobby_host_epoch": "fixture-epoch"})),
                before.1,
                Some(codex)
            )
        );
        Ok(())
    })
}

#[test]
fn hook_rows_update_the_daemon_sessions_store() -> anyhow::Result<()> {
    with_sessions_hub(async |_, pool, _, _| {
        use gobby_sessions::events::StatusEffects;
        use gobby_sessions::hook_rows::HookRows;
        use gobby_sessions::mutate::StatusSink;

        let id: uuid::Uuid = SESSION.parse()?;
        let project_id: uuid::Uuid = PROJECT.parse()?;
        let machine_id: uuid::Uuid = MACHINE.parse()?;
        pool.get().await?.execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
             VALUES ($1, 'hook-row-fixture', $2, 'codex', $3, 1, 'active')",
            &[&id, &machine_id, &project_id],
        ).await?;
        let (dispatch, mut received) = mpsc::unbounded_channel::<StatusEffects>();
        let sink: StatusSink = Arc::new(move |effect| {
            let _ = dispatch.send(effect);
        });
        let rows = HookRows::new(pool, &sink, None, machine_id);
        let updated = rows.update_status(id, "idle").await?.expect("hook session");
        let persisted = pool
            .get()
            .await?
            .query_one(
                "SELECT status, project_id FROM sessions WHERE id = $1",
                &[&id],
            )
            .await?;
        assert_eq!(persisted.try_get::<_, String>(0)?, "idle");
        assert_eq!(persisted.try_get::<_, uuid::Uuid>(1)?, updated.project_id);
        let effect = received.try_recv().expect("committed session event");
        assert_eq!(effect.session_id, id);
        assert_eq!(effect.project_id, updated.project_id);
        assert_eq!(effect.event, "session_updated");
        assert_eq!(effect.transition.expect("status transition").status, "idle");
        assert!(received.try_recv().is_err());
        Ok(())
    })
}

#[test]
fn registered_handoff_tools_default_to_proxy_before_their_cuts() -> anyhow::Result<()> {
    use gobby_daemon::mcp::registry_hook::{ServeDeps, production_registry};
    use gobby_daemon::mcp::routing::{Backend, BackendTable};

    with_sessions_hub(async |_, pool, _, _| {
        let registry = production_registry(&mut ServeDeps {
            composer_release: None,
            #[cfg(unix)]
            worker_ops: gobby_daemon::lifecycle::worker_ops::WorkerOps::new(
                tokio::sync::watch::channel(None).1,
            ),
            services: &mut gobby_core::family::Extensions::new(),
            pool: Arc::clone(pool),
        })?;
        let table = BackendTable::compiled_default(&registry);
        for tool in ["get_handoff", "set_handoff"] {
            assert!(
                registry.tool("gobby-sessions", tool).is_some(),
                "missing {tool}"
            );
            assert_eq!(table.backend("gobby-sessions", tool), Backend::Proxy);
        }
        Ok(())
    })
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
    write_capability_signing_key(home, &CAPABILITY_KEY).expect("write synthetic signing key");
    fixture_token(Some(RUN))
}

fn fixture_token(run_id: Option<&str>) -> (AgentClaims, String) {
    let kind = if run_id.is_some() {
        "agent_run"
    } else {
        "session"
    };
    let now = i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .unwrap();
    let agent_claims = AgentClaims {
        kind: kind.into(),
        session_id: SESSION.into(),
        project_id: PROJECT.into(),
        machine_id: MACHINE.into(),
        agent_run_id: run_id.map(str::to_owned),
        managed_execution_id: None,
        iat: now,
        exp: now + 3600,
    };
    let agent = format!(
        "Bearer {}",
        mint_agent_token(
            &CAPABILITY_KEY,
            &AgentTokenClaims {
                session_id: SESSION,
                project_id: PROJECT,
                machine_id: MACHINE,
                iat: agent_claims.iat,
                exp: agent_claims.exp,
                agent_run_id: run_id,
                managed_execution_id: None,
                kind: Some(kind),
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
        "get_sessions_usage",
        "get_sessions_session_id",
        "get_sessions_session_id_changes",
        "get_sessions_session_id_changes_diff",
        "post_sessions_find_current",
        "post_sessions_find_by_terminal_context",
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
            if case["response"]["status"] == 200 && route != "get_sessions_session_id_stop" {
                // Admitted, then refused: this door has no session store.
                assert_eq!(variant, "managed_cookie", "{name}");
                assert_eq!(
                    elected_request(&door, &case, credential).await,
                    (503, json!({"detail": "Session manager not available"})),
                    "{name}"
                );
                continue;
            }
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
                // The isolated run-binding fixture below checks admitted agent targets.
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

    // The session list, HEAD and a GET of a POST-only literal path stay with Python.
    for (method, path) in [
        ("GET", "/api/sessions"),
        ("HEAD", "/api/sessions/usage"),
        ("GET", "/api/sessions/register"),
        ("GET", "/api/sessions/find_current"),
        ("GET", "/api/sessions/find_by_terminal_context"),
        ("GET", "/api/sessions/restore-transcripts"),
    ] {
        let case = json!({
            "request": {"method": method, "path": path, "headers": {}, "body": null}
        });
        let (status, _) = elected_request(&door, &case, Some(("authorization", API_KEY))).await;
        assert_eq!(status, 418, "{method} {path}");
        let relayed = std::mem::take(&mut *seen.lock().unwrap());
        assert_eq!(relayed.len(), 1, "{method} {path}");
        assert_eq!(relayed[0].method, method);
        assert_eq!(relayed[0].target, path);
    }

    let retired = json!({
        "request": {"method": "POST", "path": "/api/sessions/statusline", "headers": {}, "body": {}}
    });
    let (status, body) = elected_request(&door, &retired, Some(("authorization", API_KEY))).await;
    assert_eq!((status, body), (404, json!({"detail": "Not Found"})));
    assert!(seen.lock().expect("fixture backend requests").is_empty());
}

#[test]
fn agent_variable_routes_use_the_current_mutual_run_binding() -> anyhow::Result<()> {
    const SUCCESSOR: &str = "32000000-0000-4000-8000-00000000000b";
    const FOREIGN: &str = "32000000-0000-4000-8000-000000000009";
    with_sessions_hub(async |door, pool, agent, _| {
        let client = pool.get().await?;
        client
            .batch_execute(&format!(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num)
                 VALUES ('{SESSION}', 'before-clear', '{MACHINE}', 'codex', '{PROJECT}', 1),
                        ('{SUCCESSOR}', 'after-clear', '{MACHINE}', 'codex', '{PROJECT}', 2),
                        ('{FOREIGN}', 'outside', '{MACHINE}', 'codex', '{FOREIGN_PROJECT}', 2);
                 INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                         provider, prompt, status)
                 VALUES ('{RUN}', '{MACHINE}', '{SESSION}', '{SUCCESSOR}', 'codex', 'fixture', 'running');
                 UPDATE sessions SET agent_run_id = '{RUN}' WHERE id = '{SUCCESSOR}';
                 INSERT INTO session_variables (session_id, variables) VALUES
                    ('{SESSION}', '{{\"synthetic_flag\":\"before\"}}'),
                    ('{SUCCESSOR}', '{{\"synthetic_flag\":\"after\"}}'),
                    ('{FOREIGN}', '{{\"synthetic_flag\":\"outside\"}}');"
            ))
            .await?;

        let mut mismatches = Vec::new();
        for action in ["get", "set"] {
            let mut case = recording(&format!(
                "sessions_http_admission_post_sessions_variables_{action}_agent_token"
            ));
            case["request"]["headers"] = json!({
                "x-gobby-caller-project-id": PROJECT,
                "x-gobby-session-id": SESSION,
                "x-gobby-agent-run-id": RUN,
            });
            case["request"]["path"] = json!(format!("/api/sessions/{FOREIGN}/variables/{action}"));
            let actual = elected_request(door, &case, Some(("authorization", agent))).await;
            let expected = (
                case["response"]["status"].as_u64().unwrap() as u16,
                case["response"]["body"].clone(),
            );
            if actual != expected {
                mismatches.push(format!(
                    "foreign variable {action}: observed {actual:?}, expected {expected:?}"
                ));
            }
        }

        let variables = client
            .query(
                "SELECT variables FROM session_variables ORDER BY session_id",
                &[],
            )
            .await?;
        let values: Vec<Value> = variables.iter().map(|row| row.get(0)).collect();
        assert_eq!(
            values,
            [
                json!({"synthetic_flag": "before"}),
                json!({"synthetic_flag": "outside"}),
                json!({"synthetic_flag": "after"}),
            ]
        );

        for target in [SESSION, "%231", SUCCESSOR, "%232"] {
            let case = json!({"request": {
                "method": "POST",
                "path": format!("/api/sessions/{target}/variables/get"),
                "headers": {
                    "x-gobby-caller-project-id": PROJECT,
                    "x-gobby-session-id": SESSION,
                    "x-gobby-agent-run-id": RUN,
                },
                "body": {"name": "synthetic_flag"},
            }});
            let actual = elected_request(door, &case, Some(("authorization", agent))).await;
            let expected = (
                200,
                json!({
                    "success": true,
                    "session_id": SUCCESSOR,
                    "variable": "synthetic_flag",
                    "value": "after",
                    "exists": true,
                    "scope": "session",
                }),
            );
            if actual != expected {
                mismatches.push(format!(
                    "reference {target}: observed {actual:?}, expected {expected:?}"
                ));
            }
        }
        // A mutually attached child in another project is outside the run's
        // binding lookup. Python falls back to the exact signed session UUID,
        // even if that row's project changed after the credential was issued.
        client
            .batch_execute(&format!(
                "UPDATE agent_runs SET child_session_id = '{FOREIGN}' WHERE id = '{RUN}';
             UPDATE sessions SET agent_run_id = '{RUN}' WHERE id = '{FOREIGN}';
             UPDATE sessions SET project_id = '{FOREIGN_PROJECT}' WHERE id = '{SESSION}';"
            ))
            .await?;
        for (target, credential, headers, value) in [
            (
                SESSION,
                agent,
                json!({
                    "x-gobby-caller-project-id": PROJECT,
                    "x-gobby-session-id": SESSION,
                    "x-gobby-agent-run-id": RUN,
                }),
                "before",
            ),
            (FOREIGN, API_KEY, json!({}), "outside"),
        ] {
            let case = json!({"request": {
                "method": "POST",
                "path": format!("/api/sessions/{target}/variables/get"),
                "headers": headers,
                "body": {"name": "synthetic_flag"},
            }});
            let actual = elected_request(door, &case, Some(("authorization", credential))).await;
            let expected = (
                200,
                json!({
                    "success": true, "session_id": target, "variable": "synthetic_flag",
                    "value": value, "exists": true, "scope": "session",
                }),
            );
            if actual != expected {
                mismatches.push(format!(
                    "cross-project read {target}: observed {actual:?}, expected {expected:?}"
                ));
            }
        }
        anyhow::ensure!(mismatches.is_empty(), "{}", mismatches.join("\n"));
        Ok(())
    })
}

/// An agent-run session `SESSION` with an enabled step instance, and the definition `role`
/// without capabilities.
async fn seed_variable_caller(client: &tokio_postgres::Client, role: &str) -> anyhow::Result<()> {
    client
        .batch_execute(&format!(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num)
             VALUES ('{SESSION}', 'variable-caller', '{MACHINE}', 'codex', '{PROJECT}', 1),
                    ('{RUN}', 'variable-parent', '{MACHINE}', 'codex', '{PROJECT}', 2);
             INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                     agent_name, provider, prompt, status)
             VALUES ('{RUN}', '{MACHINE}', '{RUN}', '{SESSION}', '{role}', 'codex', 'fixture', 'running');
             UPDATE sessions SET agent_run_id = '{RUN}' WHERE id = '{SESSION}';
             INSERT INTO session_variables (session_id, variables) VALUES ('{SESSION}', '{{}}');
             INSERT INTO agent_step_instances (id, session_id, agent_name, current_step,
                                               variables, snapshot_json)
             VALUES (gen_random_uuid(), '{SESSION}', '{role}', 'wait',
                     '{{\"phase\":\"wait\"}}', '{{\"steps\":[{{\"name\":\"wait\"}}]}}');
             INSERT INTO agent_definitions (id, project_id, name, definition_json)
             VALUES (gen_random_uuid(), '{PROJECT}', '{role}',
                     '{{\"name\":\"{role}\",\"prompts\":{{\"agent\":\"Fixture\"}},
                        \"workflows\":{{\"rule_selectors\":{{\"include\":[]}}}},
                        \"capabilities\":[]}}');"
        ))
        .await?;
    Ok(())
}

#[test]
fn operator_delete_requires_machine_bearer_on_observed_loopback() -> anyhow::Result<()> {
    for machine_key in [false, true] {
        with_sessions_hub_options(
            SessionsHubOptions {
                machine_key,
                ..Default::default()
            },
            async |door, pool, _, _, _| {
                let id = uuid::Uuid::parse_str(SESSION)?;
                let db = pool.get().await?;
                db.execute(
                    "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
                     VALUES ($1, 'delete-fixture', $2::text::uuid, 'codex', $3::text::uuid, 1, 'completed')",
                    &[&id, &MACHINE, &PROJECT],
                ).await?;
                let request = async |peer: &str| -> anyhow::Result<_> {
                    let request = Request::post("/api/sessions/operator/delete")
                        .header("host", "localhost")
                        .header("authorization", API_KEY)
                        .header("content-type", "application/json")
                        .header("x-forwarded-for", "127.0.0.1")
                        .header("x-gobby-project-id", FOREIGN_PROJECT)
                        .body(Body::from(json!({"reference": id}).to_string()))?;
                    Ok(answer_from_peer(door, request, peer.parse()?).await)
                };
                let denied_peer = if machine_key {
                    "192.0.2.1:4000"
                } else {
                    "127.0.0.1:4000"
                };
                let refusal = json!({"detail": "Local operator credential required"});
                assert_eq!(request(denied_peer).await?, (403, refusal));
                assert!(
                    db.query_opt("SELECT id FROM sessions WHERE id = $1", &[&id])
                        .await?
                        .is_some()
                );

                if machine_key {
                    assert_eq!(
                        request("127.0.0.1:4000").await?,
                        (200, json!({"session_id": id}))
                    );
                    assert!(
                        db.query_opt("SELECT id FROM sessions WHERE id = $1", &[&id])
                            .await?
                            .is_none()
                    );
                }
                Ok(())
            },
        )?;
    }
    Ok(())
}

#[test]
fn variables_set_requires_proven_machine_key_for_operator_write() -> anyhow::Result<()> {
    with_sessions_hub_options(
        SessionsHubOptions {
            machine_key: true,
            ..Default::default()
        },
        async |door, pool, _, _, _| {
            let client = pool.get().await?;
            seed_variable_caller(&client, "fixture-variable-writer").await?;
            drop(client);
            let request = async |reference: &str, verb: &str, headers: Value, body: Value| {
                let case = json!({"request": {
                    "method": "POST",
                    "path": format!("/api/sessions/{reference}/variables/{verb}"),
                    "headers": headers,
                    "body": body,
                }});
                elected_request(door, &case, Some(("authorization", API_KEY))).await
            };
            let read = async |scope: &str| {
                let (status, body) = request(
                    SESSION,
                    "get",
                    json!({}),
                    json!({"brief": false, "scope": scope}),
                )
                .await;
                assert_eq!(status, 200);
                assert_eq!(body["success"], true);
                body["variables"].clone()
            };
            let before_session = read("session").await;
            let before_step = read("step").await;
            assert_eq!(before_session, json!({}));
            assert_eq!(before_step, json!({"phase": "wait"}));

            for (name, diagnostic) in [
                ("project_policy", "reserved variable"),
                ("enforce_synthetic", "reserved variable"),
                ("_agent_workspace_dir", "agent workspace"),
            ] {
                let (status, body) = request(
                    SESSION,
                    "set",
                    json!({}),
                    json!({"name": name, "value": "refused"}),
                )
                .await;
                assert_eq!(status, 200);
                assert_eq!(body["success"], false);
                assert!(
                    body["error"]
                        .as_str()
                        .unwrap_or_default()
                        .contains(diagnostic),
                    "{name}: {body}"
                );
            }

            for (reference, expected) in [
                ("32000000-0000-4000-8000-0000000000ff", "not found"),
                ("32000000-0000", "ambiguous"),
            ] {
                let (status, body) = request(
                    reference,
                    "set",
                    json!({"x-gobby-project-id": PROJECT}),
                    json!({"name": "synthetic_flag", "value": "refused"}),
                )
                .await;
                assert_eq!(status, 200);
                assert_eq!(body["success"], false);
                assert!(
                    body["error"]
                        .as_str()
                        .unwrap_or_default()
                        .to_ascii_lowercase()
                        .contains(expected),
                    "{reference}: {body}"
                );
            }

            let (status, body) = request(
                SESSION,
                "set",
                json!({}),
                json!({"name": "phase", "scope": "step", "value": "refused"}),
            )
            .await;
            assert!(status >= 400 || body["success"] == false, "{body}");
            let (status, body) = request(
                SESSION,
                "set",
                json!({"x-gobby-mcp-wrapper-protocol-version": "1"}),
                json!({"name": "synthetic_flag", "value": "refused"}),
            )
            .await;
            assert_eq!(status, 409, "{body}");
            assert_eq!(read("session").await, before_session);
            assert_eq!(read("step").await, before_step);

            let (status, body) = request(
                SESSION,
                "set",
                json!({}),
                json!({"name": "synthetic_flag", "value": true}),
            )
            .await;
            assert_eq!(status, 200);
            assert_eq!(
                body,
                json!({"success": true, "value": true, "scope": "session"})
            );
            assert_eq!(read("session").await, json!({"synthetic_flag": true}));
            assert_eq!(read("step").await, before_step);
            Ok(())
        },
    )
}

#[test]
fn variable_gate_refuses_each_python_branch() -> anyhow::Result<()> {
    const ROLE: &str = "fixture-variable-writer";
    const PREFIX: &str = "Rule enforced by Gobby: [native-variable-authority]\n";
    const PHASE_ONLY: &str = "write_own_step_phase";
    const FULL: &str = "write_session_variables";
    const SNAPSHOT: &str = "SELECT (SELECT jsonb_agg(to_jsonb(v) ORDER BY session_id)
                                   FROM session_variables v),
                                  (SELECT jsonb_agg(to_jsonb(s) ORDER BY session_id)
                                   FROM agent_step_instances s)";
    with_sessions_hub(async |door, pool, agent, _| {
        let client = pool.get().await?;
        seed_variable_caller(&client, ROLE).await?;

        let no_caller = recording("sessions_http_admission_post_sessions_variables_set_api_key");
        let no_grant = recording("callers_post_sessions_x_variables_set_agent_run_live");
        let no_grant_path = no_grant["request"]["path"].as_str().unwrap();
        let no_grant_message = no_grant["response"]["body"]["error"]
            .as_str()
            .unwrap()
            .replace(no_grant_path.split('/').nth(3).unwrap(), SESSION);
        let phase_only_message = format!(
            "{PREFIX}The calling definition for session {SESSION} may write only its own step variable 'phase', at scope 'step'."
        );
        let missing_role =
            format!("{PREFIX}The calling seat has no protected active agent definition.");
        let mut refusals = vec![
            (
                "unbound API key",
                json!({"_agent_type": ROLE}),
                "",
                "synthetic_flag",
                "session",
                no_caller["response"]["body"]["error"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
            ),
            (
                "empty role",
                json!({"_agent_type": ""}),
                "",
                "_agent_workspace_dir",
                "session",
                format!("{PREFIX}Native set_variable is blocked for agent definition ''."),
            ),
            (
                "non-string role",
                json!({"_agent_type": true}),
                "",
                "synthetic_flag",
                "session",
                format!("{PREFIX}Native set_variable is blocked for agent definition True."),
            ),
            (
                "active run without a role",
                json!({}),
                "",
                "synthetic_flag",
                "session",
                missing_role.clone(),
            ),
            (
                "enabled step without a role",
                json!({}),
                "",
                "synthetic_flag",
                "session",
                missing_role,
            ),
            (
                "no capability",
                json!({"_agent_type": ROLE}),
                "",
                "synthetic_flag",
                "session",
                no_grant_message,
            ),
            (
                "phase grant wrong key",
                json!({"_agent_type": ROLE}),
                PHASE_ONLY,
                "synthetic_flag",
                "step",
                phase_only_message.clone(),
            ),
            (
                "phase grant wrong scope",
                json!({"_agent_type": ROLE}),
                PHASE_ONLY,
                "phase",
                "session",
                phase_only_message,
            ),
        ];
        for name in [
            "_agent_workspace_dir",
            "_agent_workspace_epic_dir",
            "_agent_workspace_persistent",
            "_agent_workspace_definition",
        ] {
            refusals.push((
                name,
                json!({"_agent_type": ROLE}),
                FULL,
                name,
                "session",
                format!("{PREFIX}Native set_variable may not rebind the agent workspace '{name}'."),
            ));
        }
        for name in [
            "project_policy",
            "_agent_srt_socket_root",
            "_agent_workspace_synthetic",
            "_last_blocked_synthetic",
            "edit_write_synthetic",
            "enforce_synthetic",
        ] {
            refusals.push((
                name, json!({"_agent_type": ROLE}), FULL, name, "session",
                format!("{PREFIX}Native set_variable may not change the reserved variable '{name}'. set_variable remains available for other permitted variables."),
            ));
        }

        let headers = json!({
            "x-gobby-caller-project-id": PROJECT,
            "x-gobby-session-id": SESSION,
            "x-gobby-agent-run-id": RUN,
        });
        let (_, session_token) = fixture_token(None);
        let session_headers = json!({
            "x-gobby-caller-project-id": PROJECT,
            "x-gobby-session-id": SESSION,
        });
        let path = format!("/api/sessions/{SESSION}/variables/set");
        let mut mismatches = Vec::new();
        for (label, authority, capability, name, scope, error) in refusals {
            let capabilities = if capability.is_empty() {
                json!([])
            } else {
                json!([capability])
            };
            client
                .execute("UPDATE session_variables SET variables = $1", &[&authority])
                .await?;
            client
                .execute(
                    "UPDATE agent_definitions SET definition_json =
                 jsonb_set(definition_json, '{capabilities}', $1)",
                    &[&capabilities],
                )
                .await?;
            client.execute(
                "UPDATE agent_step_instances SET variables = '{\"phase\":\"wait\"}', enabled = $1",
                &[&(label != "active run without a role")],
            ).await?;
            let step_only = label == "enabled step without a role";
            let child = (!step_only).then_some(SESSION);
            client
                .execute(
                    "UPDATE agent_runs SET child_session_id = $1::text::uuid",
                    &[&child],
                )
                .await?;
            let run_id = (!step_only).then_some(RUN);
            client
                .execute(
                    "UPDATE sessions SET agent_run_id = $1::text::uuid WHERE id = $2::text::uuid",
                    &[&run_id, &SESSION],
                )
                .await?;
            let before = client.query_one(SNAPSHOT, &[]).await?;
            let (request_headers, credential) = match label {
                "unbound API key" => (json!({}), API_KEY),
                "enabled step without a role" => (session_headers.clone(), session_token.as_str()),
                _ => (headers.clone(), agent),
            };
            let request = json!({"request": {
                "method": "POST", "path": path,
                "headers": request_headers,
                "body": {"name": name, "value": "next", "scope": scope},
            }});
            let result = elected_request(door, &request, Some(("authorization", credential))).await;
            let expected = (200, json!({"success": false, "error": error}));
            if result != expected {
                mismatches.push(format!(
                    "{label}: observed {result:?}, expected {expected:?}"
                ));
            }
            let after = client.query_one(SNAPSHOT, &[]).await?;
            for (column, layer) in [(0, "session"), (1, "step")] {
                if before.get::<_, Option<Value>>(column) != after.get::<_, Option<Value>>(column) {
                    mismatches.push(format!("{label}: changed {layer} rows"));
                }
            }
        }

        for (capability, name, scope) in [
            (PHASE_ONLY, "phase", "step"),
            (FULL, "synthetic_flag", "session"),
        ] {
            client
                .execute(
                    "UPDATE agent_definitions SET definition_json =
                 jsonb_set(definition_json, '{capabilities}', $1)",
                    &[&json!([capability])],
                )
                .await?;
            let request = json!({"request": {
                "method": "POST", "path": path, "headers": headers,
                "body": {"name": name, "value": "next", "scope": scope},
            }});
            let result = elected_request(door, &request, Some(("authorization", agent))).await;
            let expected = (
                200,
                json!({"success": true, "value": "next", "scope": scope}),
            );
            if result != expected {
                mismatches.push(format!(
                    "{capability}: observed {result:?}, expected {expected:?}"
                ));
            }
        }
        let stored = client
            .query_one(
                "SELECT (SELECT variables->'synthetic_flag' FROM session_variables),
                    (SELECT variables->'phase' FROM agent_step_instances)",
                &[],
            )
            .await?;
        for (column, layer) in [(0, "session"), (1, "step")] {
            if stored.get::<_, Option<Value>>(column) != Some(json!("next")) {
                mismatches.push(format!("permitted {layer} write did not persist"));
            }
        }
        anyhow::ensure!(mismatches.is_empty(), "{}", mismatches.join("\n"));
        Ok(())
    })
}

const HOLDER: &str = "fixture-definition-holder";
const HOLDER_DEFINITION: &str = "33000000-0000-4000-8000-000000000001";

/// A spawned session on step `wait` whose role is [`HOLDER`], with no definition installed.
async fn seed_holder(client: &tokio_postgres::Client) -> anyhow::Result<()> {
    client
        .batch_execute(&format!(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num)
             VALUES ('{SESSION}', 'definition-holder', '{MACHINE}', 'codex', '{PROJECT}', 1),
                    ('{RUN}', 'definition-parent', '{MACHINE}', 'codex', '{PROJECT}', 2);
             INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                     agent_name, provider, prompt, status)
             VALUES ('{RUN}', '{MACHINE}', '{RUN}', '{SESSION}', '{HOLDER}', 'codex', 'fixture', 'running');
             UPDATE sessions SET agent_run_id = '{RUN}' WHERE id = '{SESSION}';
             INSERT INTO session_variables (session_id, variables)
             VALUES ('{SESSION}', '{{\"_agent_type\":\"{HOLDER}\"}}');
             INSERT INTO agent_step_instances (id, session_id, agent_name, current_step,
                                               variables, snapshot_json)
             VALUES (gen_random_uuid(), '{SESSION}', '{HOLDER}', 'wait',
                     '{{\"phase\":\"wait\"}}', '{{\"steps\":[{{\"name\":\"wait\"}}]}}');"
        ))
        .await?;
    Ok(())
}

/// Installs one project definition for [`HOLDER`] in place of every other one. A null change
/// removes the key.
async fn install_holder(
    client: &tokio_postgres::Client,
    capability: &str,
    changes: Value,
    steps: Option<Value>,
) -> anyhow::Result<()> {
    let mut definition = json!({
        "name": HOLDER,
        "prompts": {"agent": "Fixture"},
        "workflows": {"rule_selectors": {"include": []}},
        "capabilities": [capability],
    });
    let fields = definition.as_object_mut().expect("a definition object");
    for (key, value) in changes.as_object().expect("changed keys") {
        if value.is_null() {
            fields.remove(key);
        } else {
            fields.insert(key.clone(), value.clone());
        }
    }
    client
        .batch_execute("DELETE FROM agent_step_workflows; DELETE FROM agent_definitions;")
        .await?;
    client
        .execute(
            "INSERT INTO agent_definitions (id, project_id, name, definition_json)
             VALUES ($1::text::uuid, $2::text::uuid, $3, $4)",
            &[&HOLDER_DEFINITION, &PROJECT, &HOLDER, &definition],
        )
        .await?;
    if let Some(steps) = steps {
        client
            .execute(
                "INSERT INTO agent_step_workflows (id, agent_definition_id, steps_json)
                 VALUES (gen_random_uuid(), $1::text::uuid, $2)",
                &[&HOLDER_DEFINITION, &steps],
            )
            .await?;
    }
    Ok(())
}

/// Python's `session_has_capability` answer for each stored definition
/// (`agent_resolver.py:22-51`, over the row `AgentDefinitionRow.from_row` reads).
#[test]
fn only_a_valid_definition_holds_its_capabilities() -> anyhow::Result<()> {
    use gobby_sessions::SessionsHost;

    const GRANT: &str = "write_session_variables";
    with_sessions_hub(async |_, pool, _, _| {
        let client = pool.get().await?;
        seed_holder(&client).await?;
        let home = tempfile::tempdir()?;
        let auth = AuthState::new(
            "fixture-backend-proof".into(),
            Some(Arc::new(FixtureKey)),
            home.path().join("bootstrap.yaml"),
        )?;
        let mut state =
            FrontDoorState::new("127.0.0.1:9".parse()?, BackendState::Down, Arc::new(auth));
        state.context = context(home.path(), Arc::clone(pool), Extensions::default());
        let definitions = state.definitions().expect("the installed definitions");

        let mut held = Vec::new();
        let mut expected = Vec::new();
        for (label, changes, steps, holds) in [
            ("valid", json!({}), None, true),
            ("wildcard", json!({"capabilities": ["*"]}), None, true),
            ("no name", json!({"name": null}), None, true),
            ("other name", json!({"name": "fixture-other"}), None, true),
            ("number name", json!({"name": 1}), None, true),
            ("empty provider", json!({"provider": ""}), None, true),
            ("top-level steps", json!({"steps": []}), None, true),
            ("empty skills", json!({"skills": {}}), None, true),
            ("unknown key", json!({"fixture": true}), None, true),
            (
                "terminal backend",
                json!({"terminal_backend": "fixture"}),
                None,
                true,
            ),
            (
                "valid step",
                json!({}),
                Some(json!([{"name": "wait"}])),
                true,
            ),
            ("no prompts", json!({"prompts": null}), None, false),
            (
                "no agent prompt",
                json!({"prompts": {"persona": "Fixture"}}),
                None,
                false,
            ),
            ("no workflows", json!({"workflows": null}), None, false),
            ("number version", json!({"version": 1}), None, false),
            ("number description", json!({"description": 1}), None, false),
            ("isolation", json!({"isolation": "none"}), None, false),
            ("goal", json!({"goal": "Fixture"}), None, false),
            (
                "filled skills",
                json!({"skills": {"fixture": true}}),
                None,
                false,
            ),
            ("idle limit", json!({"idle_ttl_seconds": 60}), None, false),
            (
                "number capability",
                json!({"capabilities": [GRANT, 1]}),
                None,
                false,
            ),
            (
                "wildcard and name",
                json!({"capabilities": ["*", GRANT]}),
                None,
                false,
            ),
            (
                "invalid wildcard",
                json!({"capabilities": ["*"], "version": 1}),
                None,
                false,
            ),
            ("unnamed step", json!({}), Some(json!([{}])), false),
            ("no steps", json!({}), Some(json!([])), false),
        ] {
            install_holder(&client, GRANT, changes, steps).await?;
            if definitions.holds(SESSION.parse()?, GRANT).await? {
                held.push(label);
            }
            if holds {
                expected.push(label);
            }
        }

        // An invalid or disabled project definition still hides a valid global one.
        install_holder(&client, GRANT, json!({"version": 1}), None).await?;
        client
            .execute(
                "INSERT INTO agent_definitions (id, name, definition_json)
                 SELECT gen_random_uuid(), name, definition_json - 'version'
                 FROM agent_definitions",
                &[],
            )
            .await?;
        if definitions.holds(SESSION.parse()?, GRANT).await? {
            held.push("global definition behind an invalid one");
        }
        client
            .batch_execute(
                "UPDATE agent_definitions
                 SET enabled = false, definition_json = definition_json - 'version'
                 WHERE project_id IS NOT NULL;",
            )
            .await?;
        if definitions.holds(SESSION.parse()?, GRANT).await? {
            held.push("global definition behind a disabled one");
        }
        client
            .batch_execute("DELETE FROM agent_definitions WHERE project_id IS NOT NULL;")
            .await?;
        if definitions.holds(SESSION.parse()?, GRANT).await? {
            held.push("global definition");
        }
        expected.push("global definition");
        client
            .batch_execute("UPDATE agent_definitions SET enabled = false;")
            .await?;
        if definitions.holds(SESSION.parse()?, GRANT).await? {
            held.push("disabled definition");
        }

        assert_eq!(held, expected);
        Ok(())
    })
}

#[test]
fn an_invalid_definition_permits_no_variable_write() -> anyhow::Result<()> {
    const ROWS: &str = "SELECT (SELECT variables FROM session_variables),
                               (SELECT variables FROM agent_step_instances)";
    with_sessions_hub(async |door, pool, agent, _| {
        let client = pool.get().await?;
        seed_holder(&client).await?;
        let refusal = json!({
            "success": false,
            "error": format!(
                "Rule enforced by Gobby: [native-variable-authority]\nThe calling definition for \
                 session {SESSION} does not grant write_session_variables."
            ),
        });
        let mut answers = Vec::new();
        let mut expected = Vec::new();
        for (capability, name, scope) in [
            ("write_session_variables", "synthetic_flag", "session"),
            ("write_own_step_phase", "phase", "step"),
        ] {
            install_holder(&client, capability, json!({"version": 1}), None).await?;
            let before = client.query_one(ROWS, &[]).await?;
            let request = json!({"request": {
                "method": "POST",
                "path": format!("/api/sessions/{SESSION}/variables/set"),
                "headers": {
                    "x-gobby-caller-project-id": PROJECT,
                    "x-gobby-session-id": SESSION,
                    "x-gobby-agent-run-id": RUN,
                },
                "body": {"name": name, "value": "next", "scope": scope},
            }});
            let answer = elected_request(door, &request, Some(("authorization", agent))).await;
            let after = client.query_one(ROWS, &[]).await?;
            let unchanged = (0..2)
                .all(|column| before.get::<_, Value>(column) == after.get::<_, Value>(column));
            answers.push((capability, answer, unchanged));
            expected.push((capability, (200, refusal.clone()), true));
        }
        assert_eq!(answers, expected);
        Ok(())
    })
}

#[test]
fn variables_match_coercion_defaults_and_task_refs() -> anyhow::Result<()> {
    const ROLE: &str = "fixture-variable-defaults";
    const TASK: &str = "32000000-0000-4000-8000-000000000020";
    const MISSING: &str = "32000000-0000-4000-8000-000000000021";
    with_sessions_hub(async |door, pool, agent, _| {
        let mut client = pool.get().await?;
        client.batch_execute(&format!(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num)
             VALUES ('{SESSION}', 'variable-layers', '{MACHINE}', 'codex', '{PROJECT}', 1),
                    ('{RUN}', 'variable-parent', '{MACHINE}', 'codex', '{PROJECT}', 2);
             INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                     agent_name, provider, prompt, status)
             VALUES ('{RUN}', '{MACHINE}', '{RUN}', '{SESSION}', '{ROLE}', 'codex', 'fixture', 'running');
             UPDATE sessions SET agent_run_id = '{RUN}' WHERE id = '{SESSION}';
             INSERT INTO session_variables (session_id, variables)
             VALUES ('{SESSION}', '{{\"_agent_type\":\"{ROLE}\",\"layered\":\"session\"}}');
             INSERT INTO agent_definitions (id, project_id, name, definition_json)
             VALUES (gen_random_uuid(), '{PROJECT}', '{ROLE}',
                     '{{\"name\":\"{ROLE}\",\"prompts\":{{\"agent\":\"Fixture\"}},
                        \"workflows\":{{\"rule_selectors\":{{\"include\":[]}}}},
                        \"capabilities\":[\"write_session_variables\"]}}');
             INSERT INTO agent_step_instances (id, session_id, agent_name, current_step,
                                               variables, snapshot_json)
             VALUES (gen_random_uuid(), '{SESSION}', '{ROLE}', 'wait',
                     '{{\"layered\":\"step\"}}', '{{\"steps\":[{{\"name\":\"wait\"}}]}}');
             INSERT INTO session_variable_defaults (id, project_id, name, default_value)
             VALUES (gen_random_uuid(), NULL, 'layered', '\"global\"'),
                    (gen_random_uuid(), '{PROJECT}', 'layered', '\"project\"'),
                    (gen_random_uuid(), NULL, 'only_global', 'true'),
                    (gen_random_uuid(), NULL, 'project_wins', '\"global\"'),
                    (gen_random_uuid(), '{PROJECT}', 'project_wins', '{{\"setting\":\"project\"}}'),
                    (gen_random_uuid(), '{FOREIGN_PROJECT}', 'only_foreign', 'true');
             INSERT INTO tasks (id, project_id, title, seq_num)
             VALUES ('{TASK}', '{PROJECT}', 'Variable reference fixture', 1);"
        )).await?;
        let request = async |action: &str, body: Value| {
            elected_request(
                door,
                &json!({"request": {
                    "method": "POST",
                    "path": format!("/api/sessions/{SESSION}/variables/{action}"),
                    "headers": {
                        "x-gobby-caller-project-id": PROJECT,
                        "x-gobby-session-id": SESSION,
                        "x-gobby-agent-run-id": RUN,
                    },
                    "body": body,
                }}),
                Some(("authorization", agent)),
            )
            .await
        };
        let mut mismatches = Vec::new();
        for (name, scope, found, value) in [
            ("only_global", "session", true, json!(true)),
            ("project_wins.setting", "session", true, json!("project")),
            ("only_foreign", "session", false, Value::Null),
            ("layered", "session", true, json!("session")),
            ("layered", "step", true, json!("step")),
            ("project_wins", "step", false, Value::Null),
        ] {
            let actual = request("get", json!({"name": name, "scope": scope})).await;
            let expected = (
                200,
                json!({
                    "success": true, "session_id": SESSION, "variable": name, "value": value,
                    "exists": found, "scope": scope,
                }),
            );
            if actual != expected {
                mismatches.push(format!(
                    "get {scope}.{name}: observed {actual:?}, expected {expected:?}"
                ));
            }
        }
        let rejected = request("set", json!({"name": "required_skills", "value": [" "]})).await;
        let expected = (
            200,
            json!({
                "success": false, "error": "Variable 'required_skills' requires a JSON array of non-empty skill names.",
            }),
        );
        if rejected != expected {
            mismatches.push(format!(
                "invalid skill list: observed {rejected:?}, expected {expected:?}"
            ));
        }
        let invalid_present: bool = client
            .query_one(
                "SELECT variables ? 'required_skills' FROM session_variables",
                &[],
            )
            .await?
            .get(0);
        assert!(!invalid_present);
        for (name, scope, sent, value) in [
            ("bool_value", "session", json!(" FaLsE "), json!(false)),
            ("null_value", "session", json!(" None "), Value::Null),
            ("int_value", "session", json!("1_024"), json!(1024)),
            ("float_value", "session", json!("1.25e2"), json!(125.0)),
            (
                "array_value",
                "session",
                json!(["false", {"numeric": "12"}]),
                json!(["false", {"numeric": "12"}]),
            ),
            (
                "layered",
                "step",
                json!("updated step"),
                json!("updated step"),
            ),
            ("session_task", "session", json!("#1"), json!(TASK)),
            ("session_task", "session", json!("#99"), json!("#99")),
        ] {
            let actual = request("set", json!({"name": name, "scope": scope, "value": sent})).await;
            let expected = (
                200,
                json!({"success": true, "scope": scope, "value": value}),
            );
            if actual != expected {
                mismatches.push(format!(
                    "set {scope}.{name}: observed {actual:?}, expected {expected:?}"
                ));
            }
            let row = client
                .query_one(
                    "SELECT (SELECT variables FROM session_variables),
                        (SELECT variables FROM agent_step_instances)",
                    &[],
                )
                .await?;
            let stored = row.get::<_, Value>(usize::from(scope == "step"));
            if stored.get(name) != Some(&value) {
                mismatches.push(format!(
                    "stored {scope}.{name}: observed {:?}, expected {value}",
                    stored.get(name)
                ));
            }
        }
        let stored: Value = client
            .query_one("SELECT variables FROM session_variables", &[])
            .await?
            .get(0);
        assert_eq!(stored["layered"], "session");

        // Take Python's advisory lock and write an unrelated key while the native route waits.
        let lock_key = format!("session_variable:{SESSION}");
        let txn = client.transaction().await?;
        txn.execute("SELECT pg_advisory_xact_lock(hashtext($1))", &[&lock_key])
            .await?;
        txn.execute(
            "UPDATE session_variables SET variables = variables || '{\"python_writer\":\"kept\"}'",
            &[],
        )
        .await?;
        let write = request("set", json!({"name": "native_writer", "value": "kept"}));
        tokio::pin!(write);
        let early = tokio::select! {
            response = &mut write => Some(response),
            observed = wait_for_variable_lock(&txn) => {
                observed?;
                None
            }
        };
        txn.commit().await?;
        let expected_write = (
            200,
            json!({"success": true, "value": "kept", "scope": "session"}),
        );
        if let Some(response) = early {
            mismatches.push(format!(
                "native write completed while Python held the advisory lock: {response:?}"
            ));
        } else {
            let response = write.await;
            assert_eq!(response, expected_write);
        }
        let stored: Value = client
            .query_one("SELECT variables FROM session_variables", &[])
            .await?
            .get(0);
        assert_eq!(stored["python_writer"], "kept");
        if stored["native_writer"] != "kept" {
            mismatches.push("native write missing from committed JSON".to_owned());
        }

        // The unbound key is admitted, so resolution must fail before write authority.
        let no_target = (
            200,
            json!({
                "success": false, "error": format!("Session '{MISSING}' not found"),
            }),
        );
        for (action, body) in [
            ("get", json!({"name": "layered"})),
            ("set", json!({"name": "layered", "value": "changed"})),
        ] {
            let case = json!({"request": {
                "method": "POST", "path": format!("/api/sessions/{MISSING}/variables/{action}"),
                "headers": {}, "body": body,
            }});
            let actual = elected_request(door, &case, Some(("authorization", API_KEY))).await;
            if actual != no_target {
                mismatches.push(format!(
                    "unknown {action} target: observed {actual:?}, expected {no_target:?}"
                ));
            }
        }
        let mut invalid_scope = recording("sessions_http_variables_get_invalid_scope");
        invalid_scope["request"]["path"] = json!(format!("/api/sessions/{SESSION}/variables/get"));
        let invalid_scope_result =
            elected_request(door, &invalid_scope, Some(("authorization", API_KEY))).await;
        let expected_scope = (
            invalid_scope["response"]["status"].as_u64().unwrap() as u16,
            invalid_scope["response"]["body"].clone(),
        );
        if invalid_scope_result != expected_scope {
            mismatches.push(format!(
                "invalid scope: observed {invalid_scope_result:?}, expected {expected_scope:?}"
            ));
        }

        client
            .execute("DELETE FROM agent_step_instances", &[])
            .await?;
        let no_step = (
            200,
            json!({
                "success": false, "error": "No agent-step instance found for session",
            }),
        );
        for (action, body) in [
            ("get", json!({"name": "layered", "scope": "step"})),
            (
                "set",
                json!({"name": "layered", "value": "changed", "scope": "step"}),
            ),
        ] {
            let actual = request(action, body).await;
            if actual != no_step {
                mismatches.push(format!(
                    "missing instance {action}: observed {actual:?}, expected {no_step:?}"
                ));
            }
        }
        let rows = client
            .query_one(
                "SELECT (SELECT jsonb_agg(variables) FROM session_variables),
                    (SELECT count(*) FROM agent_step_instances)",
                &[],
            )
            .await?;
        assert_eq!(rows.get::<_, Value>(0), json!([stored]));
        assert_eq!(rows.get::<_, i64>(1), 0);
        anyhow::ensure!(mismatches.is_empty(), "{}", mismatches.join("\n"));
        Ok(())
    })
}

#[test]
fn variables_full_layered_map_preserves_literal_key_and_null() -> anyhow::Result<()> {
    with_sessions_hub(async |door, pool, _, _| {
        let client = pool.get().await?;
        client.batch_execute(&format!(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num)
             VALUES ('{SESSION}', 'full-variable-map', '{MACHINE}', 'codex', '{PROJECT}', 1);
             INSERT INTO session_variable_defaults (id, project_id, name, default_value)
             VALUES (gen_random_uuid(), NULL, 'global_only', 'true'),
                    (gen_random_uuid(), '{PROJECT}', 'project_only', '42'),
                    (gen_random_uuid(), NULL, 'project_wins', '\"global\"'),
                    (gen_random_uuid(), '{PROJECT}', 'project_wins', '\"project\"'),
                    (gen_random_uuid(), NULL, 'stored_null', '\"default\"'),
                    (gen_random_uuid(), '{FOREIGN_PROJECT}', 'foreign_only', 'true');
             INSERT INTO session_variables (session_id, variables)
             VALUES ('{SESSION}', '{{\"stored_null\":null,\"literal.dot\":\"literal\",\"literal\":{{\"dot\":\"nested\"}}}}');"
        )).await?;
        drop(client);
        let expected = json!({
            "global_only": true,
            "project_only": 42,
            "project_wins": "project",
            "stored_null": null,
            "literal.dot": "literal",
            "literal": {"dot": "nested"},
        });
        let actual = elected_request(
            door,
            &json!({"request": {
                "method": "POST",
                "path": format!("/api/sessions/{SESSION}/variables/get"),
                "headers": {},
                "body": {"brief": false},
            }}),
            Some(("authorization", API_KEY)),
        )
        .await;
        assert_eq!(
            actual,
            (
                200,
                json!({
                    "success": true, "session_id": SESSION, "variables": expected, "scope": "session",
                })
            )
        );

        let id = uuid::Uuid::parse_str(SESSION)?;
        let full = pool
            .transaction(None, async |txn| {
                gobby_sessions::variables::full_layered_variables(txn, id).await
            })
            .await?;
        assert_eq!(Value::Object(full), expected);
        Ok(())
    })
}

async fn wait_for_variable_lock(txn: &deadpool_postgres::Transaction<'_>) -> anyhow::Result<i32> {
    loop {
        let waiter = txn
            .query_opt(
                "SELECT waiting.pid FROM pg_locks held JOIN pg_locks waiting
               ON (held.database, held.classid, held.objid, held.objsubid) =
                  (waiting.database, waiting.classid, waiting.objid, waiting.objsubid)
            WHERE held.pid = pg_backend_pid() AND held.locktype = 'advisory'
              AND held.granted AND waiting.locktype = 'advisory' AND NOT waiting.granted",
                &[],
            )
            .await?;
        if let Some(waiter) = waiter {
            return Ok(waiter.get(0));
        }
        tokio::task::yield_now().await;
    }
}

#[test]
fn dirty_path_approval_requires_verified_operator() -> anyhow::Result<()> {
    with_sessions_hub(async |door, pool, agent, confined| {
        let client = pool.get().await?;
        client
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id)
             VALUES ($1::text::uuid, 'dirty-approval', $2::text::uuid, 'codex', $3::text::uuid)",
                &[&SESSION, &MACHINE, &PROJECT],
            )
            .await?;
        let checkout = tempfile::tempdir()?;
        let checkout = checkout.path().canonicalize()?;
        std::fs::write(checkout.join("README.md"), b"synthetic approved content\n")?;
        let cookie = format!("gobby_session={COOKIE}");
        let mut mismatches = Vec::new();
        for (variant, credential) in [
            ("forged_identity", None),
            ("none", None),
            ("cookie", Some(("cookie", cookie.as_str()))),
            ("managed_cookie", Some(("cookie", confined))),
            ("agent_token", Some(("authorization", agent))),
        ] {
            let mut case = recording(&format!(
                "sessions_http_admission_post_sessions_session_ref_dirty_path_approvals_{variant}"
            ));
            case["request"]["path"] =
                json!(format!("/api/sessions/{SESSION}/dirty-path-approvals"));
            case["request"]["body"]["checkout_root"] = json!(checkout);
            if variant == "forged_identity" {
                case["request"]["headers"] = json!({
                    "x-gobby-front-door": "fixture-backend-proof",
                    "x-gobby-user-id": USER,
                    "x-gobby-key-id": "32000000-0000-4000-8000-000000000006",
                    "x-gobby-machine-id": MACHINE,
                });
            }
            let expected = (
                case["response"]["status"].as_u64().unwrap() as u16,
                case["response"]["body"].clone(),
            );
            let actual = elected_request(door, &case, credential).await;
            if actual != expected {
                mismatches.push(format!(
                    "{variant}: observed {actual:?}, expected {expected:?}"
                ));
            }
        }
        let count: i64 = client
            .query_one("SELECT count(*) FROM session_variables", &[])
            .await?
            .get(0);
        assert_eq!(count, 0, "refused callers persisted an approval");
        anyhow::ensure!(mismatches.is_empty(), "{}", mismatches.join("\n"));
        Ok(())
    })
}

#[test]
fn dirty_path_approval_applies_only_scoped_side_effects() -> anyhow::Result<()> {
    const ENDED: &str = "32000000-0000-4000-8000-000000000011";
    const ACTIVE: &str = "32000000-0000-4000-8000-000000000012";
    const REMOTE: &str = "32000000-0000-4000-8000-000000000013";
    const OTHER_MACHINE: &str = "32000000-0000-4000-8000-000000000014";
    const DIGEST: &str = "6de27598a4a7b2ecbd1851ae87d4232997b7872e";
    with_sessions_hub(async |door, pool, _, _| {
        let temp = tempfile::tempdir()?;
        let checkout = temp.path().canonicalize()?;
        let root = checkout.to_str().unwrap();
        std::fs::write(checkout.join("README.md"), b"synthetic approved content\n")?;
        std::fs::create_dir(checkout.join("directory"))?;
        let client = pool.get().await?;
        client
            .batch_execute(&format!(
                "INSERT INTO machines (id, hostname, owner_user_id)
             VALUES ('{OTHER_MACHINE}', 'remote-test', '{USER}');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
             VALUES ('{SESSION}', 'recipient', '{MACHINE}', 'codex', '{PROJECT}', 'active'),
                    ('{ENDED}', 'ended', '{MACHINE}', 'codex', '{PROJECT}', 'completed'),
                    ('{ACTIVE}', 'active', '{MACHINE}', 'codex', '{PROJECT}', 'active'),
                    ('{REMOTE}', 'remote', '{OTHER_MACHINE}', 'codex', '{PROJECT}', 'completed');"
            ))
            .await?;
        let overlaps = json!({"worktree_shell_overlaps": {root: ["README.md", "unmatched.md"]}});
        let calls = json!({"worktree_shell_calls": {
            "matched": {"root": root, "dirty": {"README.md": DIGEST}},
            "unmatched": {"root": root, "dirty": {"unmatched.md": DIGEST}},
            "another-checkout": {"root": "/synthetic/other-checkout", "dirty": {"README.md": DIGEST}},
            "clean-start": {"root": root, "dirty": {}},
        }});
        for (id, seed) in [
            (SESSION, &overlaps),
            (ENDED, &calls),
            (ACTIVE, &calls),
            (REMOTE, &calls),
        ] {
            client.execute(
                "INSERT INTO session_variables (session_id, variables) VALUES ($1::text::uuid, $2)",
                &[&id, seed],
            ).await?;
        }
        let mut case = recording("sessions_http_dirty_path_approve");
        case["request"]["path"] = json!(format!("/api/sessions/{SESSION}/dirty-path-approvals"));
        case["request"]["body"]["checkout_root"] = json!(root);
        let valid = case["request"]["body"].clone();
        let mut mismatches = Vec::new();
        for (field, value, detail) in [
            (
                "reason",
                json!("  "),
                "Give the reason for releasing these paths.",
            ),
            (
                "checkout_root",
                json!("relative"),
                "Checkout 'relative' is not an absolute path.",
            ),
            ("paths", json!([]), "Name at least one path to approve."),
            ("paths", json!(["directory"]), "directory is not a file:"),
        ] {
            case["request"]["body"] = valid.clone();
            case["request"]["body"][field] = value;
            let (status, body) =
                elected_request(door, &case, Some(("authorization", API_KEY))).await;
            if status != 400
                || !body["detail"]
                    .as_str()
                    .is_some_and(|text| text.starts_with(detail))
            {
                mismatches.push(format!(
                    "{field}: expected 400 {detail}, observed {status} {body}"
                ));
            }
            let stored = client
                .query(
                    "SELECT variables FROM session_variables ORDER BY session_id",
                    &[],
                )
                .await?;
            let intact = stored
                .iter()
                .zip([&overlaps, &calls, &calls, &calls])
                .all(|(row, expected)| &row.get::<_, Value>(0) == expected);
            assert!(
                stored.len() == 4 && intact,
                "invalid approval mutated variables: {field}"
            );
        }
        case["request"]["body"] = valid;
        let (status, body) = elected_request(door, &case, Some(("authorization", API_KEY))).await;
        let expected = json!({
            "session_id": SESSION,
            "approvals": {"README.md": DIGEST},
            "cleared_overlaps": ["README.md"],
            "released_calls": {ENDED: ["matched"]},
        });
        if status != 200 || body != expected {
            mismatches.push(format!(
                "approval: observed {status} {body}, expected 200 {expected}"
            ));
        }
        let stored = client
            .query(
                "SELECT variables FROM session_variables ORDER BY session_id",
                &[],
            )
            .await?;
        assert_eq!(stored.len(), 4);
        let recipient: Value = stored[0].get(0);
        let record = &recipient["operator_dirty_path_approvals"][root];
        let approved = json!({
            "paths": expected["approvals"],
            "approved_by": format!("{USER}/32000000-0000-4000-8000-000000000006"),
            "reason": "Synthetic approval.",
            "cleared_overlaps": expected["cleared_overlaps"],
            "released_calls": expected["released_calls"],
        });
        for (key, value) in approved.as_object().unwrap() {
            if &record[key] != value {
                mismatches.push(format!(
                    "approval row {key}: observed {}, expected {value}",
                    record[key]
                ));
            }
        }
        if recipient["worktree_shell_overlaps"][root] != json!(["unmatched.md"]) {
            mismatches.push("approval did not clear only the named overlap".to_owned());
        }
        let mut remaining = calls.clone();
        remaining["worktree_shell_calls"]
            .as_object_mut()
            .unwrap()
            .remove("matched");
        for (row, expected) in stored[1..].iter().zip([&remaining, &calls, &calls]) {
            let actual: Value = row.get(0);
            if &actual != expected {
                mismatches.push(format!(
                    "call ledger: observed {actual}, expected {expected}"
                ));
            }
        }
        anyhow::ensure!(mismatches.is_empty(), "{}", mismatches.join("\n"));
        Ok(())
    })
}

#[test]
fn claim_hold_and_release_require_owner() -> anyhow::Result<()> {
    use gobby_core::mcp::ToolContext;
    use gobby_daemon::mcp::registry_hook::{ServeDeps, production_registry};

    const TARGET: &str = "32000000-0000-4000-8000-000000000015";
    const OTHER: &str = "32000000-0000-4000-8000-000000000016";
    const CHILD: &str = "32000000-0000-4000-8000-000000000017";
    const NON_TERMINAL: &str = "32000000-0000-4000-8000-000000000018";
    const RUN_BOUND: &str = "32000000-0000-4000-8000-000000000019";
    const REMOTE: &str = "32000000-0000-4000-8000-00000000001a";
    const REMOTE_MACHINE: &str = "32000000-0000-4000-8000-00000000001b";
    const MISSING: &str = "32000000-0000-4000-8000-00000000001c";
    with_sessions_hub(async |_, pool, _, _| {
        let client = pool.get().await?;
        client.batch_execute(&format!(
            "INSERT INTO machines (id, hostname, owner_user_id)
             VALUES ('{REMOTE_MACHINE}', 'remote-hold-fixture', '{USER}');
             INSERT INTO sessions
                (id, external_id, machine_id, source, project_id, seq_num, session_type, agent_depth)
             VALUES ('{SESSION}', 'holder', '{MACHINE}', 'codex', '{PROJECT}', 1, 'terminal', 0),
                    ('{TARGET}', 'target', '{MACHINE}', 'codex', '{PROJECT}', 2, 'terminal', 0),
                    ('{OTHER}', 'other-root', '{MACHINE}', 'codex', '{PROJECT}', 3, 'terminal', 0),
                    ('{CHILD}', 'spawned', '{MACHINE}', 'codex', '{PROJECT}', 4, 'terminal', 1),
                    ('{NON_TERMINAL}', 'non-terminal', '{MACHINE}', 'codex', '{PROJECT}', 5, 'autonomous', 0),
                    ('{RUN_BOUND}', 'run-bound', '{MACHINE}', 'codex', '{PROJECT}', 6, 'terminal', 0),
                    ('{REMOTE}', 'remote-target', '{REMOTE_MACHINE}', 'codex', '{PROJECT}', 7, 'terminal', 0);
             INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                     provider, prompt, status)
             VALUES ('{RUN}', '{MACHINE}', '{OTHER}', '{RUN_BOUND}', 'codex', 'fixture', 'running');
             UPDATE sessions SET agent_run_id = '{RUN}' WHERE id = '{RUN_BOUND}';"
        )).await?;
        let registry = production_registry(&mut ServeDeps {
            composer_release: None,
            #[cfg(unix)]
            worker_ops: gobby_daemon::lifecycle::worker_ops::WorkerOps::new(
                tokio::sync::watch::channel(None).1,
            ),
            services: &mut gobby_core::family::Extensions::new(),
            pool: Arc::clone(pool),
        })?;
        let call = async |actor: Option<&str>, tool: &str, args: Value| {
            registry
                .call(
                    "gobby-sessions",
                    tool,
                    ToolContext {
                        session_id: actor.map(str::to_owned),
                        project_id: Some(PROJECT.into()),
                        machine_id: Some(MACHINE.into()),
                        principal: Some(USER.into()),
                        ..ToolContext::default()
                    },
                    args,
                )
                .await
        };
        let blank = recording("sessions_mcp_hold_claims_blank_reason");
        let denied = json!({
            "success": false, "error": "Claim holds require a root interactive terminal caller.",
            "error_code": "claim_hold_caller_forbidden",
        });
        let mut failures = Vec::new();
        for (actor, args, expected) in [
            (
                None,
                blank["invocation"]["arguments"].clone(),
                blank["response"].clone(),
            ),
            (
                None,
                json!({"session_id": TARGET, "reason": "fixture"}),
                denied.clone(),
            ),
            (
                Some(CHILD),
                json!({"session_id": TARGET, "reason": "fixture"}),
                denied.clone(),
            ),
            (
                Some(NON_TERMINAL),
                json!({"session_id": TARGET, "reason": "fixture"}),
                denied.clone(),
            ),
            (
                Some(RUN_BOUND),
                json!({"session_id": TARGET, "reason": "fixture"}),
                denied,
            ),
        ] {
            let result = call(actor, "hold_session_claims", args).await;
            if result.as_ref().ok() != Some(&expected) {
                failures.push(format!(
                    "invalid hold for {actor:?}: observed {result:?}, expected {expected}"
                ));
            }
        }
        for (target, expected) in [
            (
                REMOTE,
                json!({
                    "success": false,
                    "error": "Claim holds are limited to sessions on the caller's machine.",
                    "error_code": "claim_hold_target_forbidden",
                    "target_session_id": REMOTE,
                }),
            ),
            (
                MISSING,
                json!({
                    "success": false,
                    "error": format!("Session {MISSING} not found"),
                    "error_code": "claim_hold_target_not_found",
                }),
            ),
        ] {
            for (tool, args) in [
                (
                    "hold_session_claims",
                    json!({"session_id": target, "reason": "fixture"}),
                ),
                ("release_session_claims_hold", json!({"session_id": target})),
            ] {
                let result = call(Some(SESSION), tool, args).await;
                if result.as_ref().ok() != Some(&expected) {
                    failures.push(format!(
                        "{tool} for target {target}: observed {result:?}, expected {expected}"
                    ));
                }
            }
        }
        let markers: i64 = client
            .query_one(
                "SELECT count(*) FROM session_variables WHERE variables ? 'operator_claim_hold'",
                &[],
            )
            .await?
            .get(0);
        assert_eq!(markers, 0, "unauthorized operations left a hold marker");
        let snapshot = "SELECT variables->'operator_claim_hold' FROM session_variables
                        WHERE session_id = $1::text::uuid";
        let marker = async || -> anyhow::Result<Option<Value>> {
            Ok(client
                .query_opt(snapshot, &[&TARGET])
                .await?
                .and_then(|row| row.get(0)))
        };
        assert_eq!(marker().await?, None);
        let placed = call(
            Some(SESSION),
            "hold_session_claims",
            json!({"session_id": "#2", "reason": "  synthetic operator hold  "}),
        )
        .await;
        let expected = json!({"success": true, "session_id": TARGET, "actor_session_id": SESSION});
        let hold = marker().await?;
        if let (Ok(result), Some(marker)) = (&placed, &hold) {
            for key in ["success", "session_id", "actor_session_id"] {
                assert_eq!(result[key], expected[key], "placed hold identity");
            }
            assert_eq!(marker["reason"], "synthetic operator hold");
            assert_eq!(marker["actor_session_id"], SESSION);
            let held = result["held_at"].as_str().unwrap();
            let expires = result["expires_at"].as_str().unwrap();
            let stored_at = marker["created_at"].as_str().unwrap();
            let seconds: f64 = client.query_one(
                "SELECT extract(epoch FROM ($2::text::timestamptz - $1::text::timestamptz))::float8",
                &[&held, &expires],
            ).await?.get(0);
            assert_eq!(seconds, 86_400.0);
            let same_stamp: bool = client
                .query_one(
                    "SELECT $1::text::timestamptz = $2::text::timestamptz",
                    &[&held, &stored_at],
                )
                .await?
                .get(0);
            assert!(
                same_stamp,
                "stored hold and response need the same timestamp"
            );
        } else {
            failures.push(format!(
                "placing hold: observed {placed:?}, stored {hold:?}"
            ));
        }
        let held_by_other = json!({
            "success": false,
            "error": "Only the session that placed this live hold may renew or release it.",
            "error_code": "claim_hold_held_by_other", "actor_session_id": SESSION,
        });
        for (tool, args) in [
            (
                "hold_session_claims",
                json!({"session_id": TARGET, "reason": "another actor"}),
            ),
            ("release_session_claims_hold", json!({"session_id": TARGET})),
        ] {
            let result = call(Some(OTHER), tool, args).await;
            if result.as_ref().ok() != Some(&held_by_other) {
                failures.push(format!(
                    "{tool} by another root: observed {result:?}, expected {held_by_other}"
                ));
            }
            assert_eq!(
                marker().await?,
                hold,
                "foreign operation changed hold ownership"
            );
        }
        let result = call(
            Some(SESSION),
            "release_session_claims_hold",
            json!({"session_id": TARGET}),
        )
        .await;
        let expected = json!({"success": true, "session_id": TARGET, "released": true});
        if result.as_ref().ok() != Some(&expected) {
            failures.push(format!(
                "owner release: observed {result:?}, expected {expected}"
            ));
        }
        assert_eq!(marker().await?, None);

        let lapsed = json!({"operator_claim_hold": {
            "actor_session_id": SESSION,
            "reason": "old hold",
            "created_at": "2000-01-01T00:00:00.000000+00:00",
        }});
        let seed_lapsed = async || {
            client.execute(
                "INSERT INTO session_variables (session_id, variables) VALUES ($1::text::uuid, $2)
                 ON CONFLICT (session_id) DO UPDATE SET variables = EXCLUDED.variables",
                &[&TARGET, &lapsed],
            ).await
        };
        seed_lapsed().await?;
        let renewed = call(
            Some(OTHER),
            "hold_session_claims",
            json!({"session_id": TARGET, "reason": "renewed hold"}),
        )
        .await;
        let renewed_marker = marker().await?;
        if renewed.as_ref().ok().is_none_or(|body| {
            body["success"] != true
                || body["session_id"] != TARGET
                || body["actor_session_id"] != OTHER
        }) || renewed_marker.as_ref().is_none_or(|entry| {
            entry["actor_session_id"] != OTHER || entry["reason"] != "renewed hold"
        }) {
            failures.push(format!("renewal of a lapsed hold by another root: observed {renewed:?}, stored {renewed_marker:?}"));
        }

        seed_lapsed().await?;
        let released = call(
            Some(OTHER),
            "release_session_claims_hold",
            json!({"session_id": TARGET}),
        )
        .await;
        let expected = json!({"success": true, "session_id": TARGET, "released": true});
        let remaining = marker().await?;
        if released.as_ref().ok() != Some(&expected) || remaining.is_some() {
            failures.push(format!("release of a lapsed hold by another root: observed {released:?}, stored {remaining:?}"));
        }
        anyhow::ensure!(failures.is_empty(), "{}", failures.join("\n"));
        Ok(())
    })
}

#[test]
fn feedback_batch_and_epoch_are_atomic() -> anyhow::Result<()> {
    use gobby_core::mcp::{ToolContext, ToolError};
    use gobby_daemon::mcp::registry_hook::{ServeDeps, production_registry};

    const FOREIGN: &str = "32000000-0000-4000-8000-000000000019";
    const STATE: &str = "SELECT (SELECT count(*) FROM session_feedback),
        (SELECT variables->'_gobby_feedback_epoch_submitted' FROM session_variables
         WHERE session_id = $1::text::uuid)";
    with_sessions_hub(async |_, pool, _, _| {
        let mut client = pool.get().await?;
        client
            .batch_execute(&format!(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num)
             VALUES ('{SESSION}', 'feedback-caller', '{MACHINE}', 'codex', '{PROJECT}', 1),
                    ('{FOREIGN}', 'other-claimant', '{MACHINE}', 'codex', '{PROJECT}', 2);
             INSERT INTO tasks (id, project_id, title, seq_num, claimed_by_session_id)
             VALUES (gen_random_uuid(), '{PROJECT}', 'Feedback fixture', 1, '{FOREIGN}');"
            ))
            .await?;
        let registry = production_registry(&mut ServeDeps {
            composer_release: None,
            #[cfg(unix)]
            worker_ops: gobby_daemon::lifecycle::worker_ops::WorkerOps::new(
                tokio::sync::watch::channel(None).1,
            ),
            services: &mut gobby_core::family::Extensions::new(),
            pool: Arc::clone(pool),
        })?;
        let call = async |observations: Value| {
            registry
                .call(
                    "gobby-sessions",
                    "feedback",
                    ToolContext {
                        session_id: Some(SESSION.into()),
                        project_id: Some(PROJECT.into()),
                        machine_id: Some(MACHINE.into()),
                        principal: Some(USER.into()),
                        ..ToolContext::default()
                    },
                    json!({"observations": observations}),
                )
                .await
        };
        let state =
            |row: tokio_postgres::Row| (row.get::<_, i64>(0), row.get::<_, Option<Value>>(1));
        let recorded = recording("sessions_mcp_feedback");
        let simple = &recorded["invocation"]["arguments"]["observations"][0];
        let fixed = json!({
            "source": " gobby-sessions:feedback ",
            "kind": "useful",
            "evidence": " Verified the fix in #1. ",
            "impact": " Fixed the fixture. ",
            "frequency": "once",
            "disposition": "fixed",
        });
        let batch = json!([simple, fixed]);
        let mut mismatches = Vec::new();
        let rejected = call(batch.clone()).await;
        let error = rejected
            .as_ref()
            .ok()
            .and_then(|body| body["error"].as_str());
        if rejected
            .as_ref()
            .ok()
            .is_none_or(|body| body["error_code"] != "invalid_feedback")
            || error.is_none_or(|error| {
                !error.contains("'fixed' requires a task claimed or closed by this session")
            })
        {
            mismatches.push(format!(
                "foreign claimant: expected invalid_feedback, observed {rejected:?}"
            ));
        }
        assert_eq!(
            state(client.query_one(STATE, &[&SESSION]).await?),
            (0, None),
            "the refused batch changed feedback or epoch"
        );
        client
            .execute(
                "UPDATE tasks SET claimed_by_session_id = $1::text::uuid",
                &[&SESSION],
            )
            .await?;
        // The published schema lists these values, so the registry refuses a padded one.
        for field in ["kind", "frequency", "disposition"] {
            let mut padded = fixed.clone();
            padded[field] = json!(format!(
                " {} ",
                fixed[field].as_str().expect("listed value")
            ));
            let refused = call(json!([simple, padded])).await;
            assert!(
                matches!(refused, Err(ToolError::InvalidArguments(_))),
                "padded {field}: {refused:?}"
            );
            assert_eq!(
                state(client.query_one(STATE, &[&SESSION]).await?),
                (0, None),
                "padded {field} changed feedback or epoch"
            );
        }
        let lock_key = format!("session_variable:{SESSION}");
        let txn = client.transaction().await?;
        txn.execute("SELECT pg_advisory_xact_lock(hashtext($1))", &[&lock_key])
            .await?;
        let submission = call(batch.clone());
        tokio::pin!(submission);
        let failure = tokio::select! {
            result = &mut submission => {
                mismatches.push(format!("feedback completed before the epoch lock was released: {result:?}"));
                result
            }
            waiter = wait_for_variable_lock(&txn) => {
                let waiter = waiter?;
                assert_eq!(state(txn.query_one(STATE, &[&SESSION]).await?), (0, None),
                    "feedback rows were visible before the epoch write");
                // The pool's runtime role may not cancel a connection that logged in as a superuser.
                txn.execute("SET LOCAL ROLE NONE", &[]).await?;
                let cancelled: bool = txn.query_one("SELECT pg_cancel_backend($1)", &[&waiter]).await?.get(0);
                assert!(cancelled, "cancel the isolated submission waiting to write its epoch");
                submission.await
            }
        };
        assert!(
            failure
                .as_ref()
                .ok()
                .is_none_or(|result| result["success"] == false),
            "an epoch write rejected by PostgreSQL cannot succeed"
        );
        assert_eq!(
            state(txn.query_one(STATE, &[&SESSION]).await?),
            (0, None),
            "epoch failure must roll back both feedback rows"
        );
        txn.commit().await?;
        let success = call(batch).await;
        if success.as_ref().ok().is_none_or(|result| {
            result["success"] != true
                || result["created"] != 2
                || result["feedback_ids"]
                    .as_array()
                    .is_none_or(|ids| ids.len() != 2)
        }) {
            mismatches.push(format!(
                "owned claimant: expected two feedback IDs, observed {success:?}"
            ));
        }
        let expected_state = (2, Some(json!(true)));
        let actual_state = state(client.query_one(STATE, &[&SESSION]).await?);
        if actual_state != expected_state {
            mismatches.push(format!(
                "feedback and epoch: observed {actual_state:?}, expected {expected_state:?}"
            ));
        }
        let fixed_record = client.query_opt(
            "SELECT source, kind, evidence, impact, frequency, disposition FROM session_feedback
             WHERE session_id = $1::text::uuid AND disposition = 'fixed'",
            &[&SESSION],
        ).await?;
        if let Some(row) = fixed_record {
            let values: Vec<String> = (0..6).map(|column| row.get(column)).collect();
            assert_eq!(
                values,
                [
                    "gobby-sessions:feedback",
                    "useful",
                    "Verified the fix in #1.",
                    "Fixed the fixture.",
                    "once",
                    "fixed",
                ]
            );
        } else {
            mismatches.push("normalized feedback row was not stored".to_owned());
        }
        anyhow::ensure!(mismatches.is_empty(), "{}", mismatches.join("\n"));
        Ok(())
    })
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
        let registry = production_registry(&mut ServeDeps {
            composer_release: None,
            #[cfg(unix)]
            worker_ops: gobby_daemon::lifecycle::worker_ops::WorkerOps::new(
                tokio::sync::watch::channel(None).1,
            ),
            services: &mut gobby_core::family::Extensions::new(),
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
        let registry = production_registry(&mut ServeDeps {
            composer_release: None,
            #[cfg(unix)]
            worker_ops: gobby_daemon::lifecycle::worker_ops::WorkerOps::new(
                tokio::sync::watch::channel(None).1,
            ),
            services: &mut gobby_core::family::Extensions::new(),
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
        let unbound = production_registry(&mut ServeDeps {
            composer_release: None,
            #[cfg(unix)]
            worker_ops: gobby_daemon::lifecycle::worker_ops::WorkerOps::new(
                tokio::sync::watch::channel(None).1,
            ),
            services: &mut gobby_core::family::Extensions::new(),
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
        let registry = production_registry(&mut ServeDeps {
            composer_release: None,
            #[cfg(unix)]
            worker_ops: gobby_daemon::lifecycle::worker_ops::WorkerOps::new(
                tokio::sync::watch::channel(None).1,
            ),
            services: &mut gobby_core::family::Extensions::new(),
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

#[test]
fn defaults_leave_sessions_python_owned() -> anyhow::Result<()> {
    use gobby_daemon::front_door::registry::{activation_plan, selectable};
    use gobby_daemon::mcp::registry_hook::{ServeDeps, production_registry};
    use gobby_daemon::mcp::routing::{Backend, BackendTable};

    with_sessions_hub(async |_, pool, _, _| {
        let families = selectable(Some(pool), Path::new("/nonexistent/gobby-home"));
        let plan = activation_plan(&families, &BTreeMap::new());
        let owners: Vec<_> = plan
            .iter()
            .filter(|entry| entry.family.name() == "sessions")
            .map(|entry| entry.backend)
            .collect();
        assert_eq!(owners, [RouteBackend::Proxy]);

        let registry = production_registry(&mut ServeDeps {
            composer_release: None,
            #[cfg(unix)]
            worker_ops: gobby_daemon::lifecycle::worker_ops::WorkerOps::new(
                tokio::sync::watch::channel(None).1,
            ),
            services: &mut gobby_core::family::Extensions::new(),
            pool: Arc::clone(pool),
        })?;
        let table = BackendTable::compiled_default(&registry);
        for tool in ["release_composer", "mark_loop_complete"] {
            assert_eq!(table.backend("gobby-sessions", tool), Backend::Proxy);
        }
        Ok(())
    })
}

#[test]
fn stop_http_routes_match_python_recordings() -> anyhow::Result<()> {
    use gobby_core::family::{FramePublisher, PublishRefused};

    struct EventRecorder(mpsc::UnboundedSender<Vec<String>>);

    impl FramePublisher for EventRecorder {
        fn publish_frames(
            &self,
            _filter: &Value,
            frames: Vec<String>,
        ) -> Result<(), PublishRefused> {
            self.0.send(frames).map_err(|_| PublishRefused)
        }
    }

    let (published, mut events) = mpsc::unbounded_channel();
    let options = SessionsHubOptions {
        publisher: Some(Arc::new(EventRecorder(published))),
        ..Default::default()
    };
    with_sessions_hub_options(options, async |door, pool, _, _, _| {
        let auth = Some(("authorization", API_KEY));
        for name in [
            "sessions_http_stop_get_prefix_ref",
            "sessions_http_stop_delete_prefix_ref",
            "sessions_http_stop_post_prefix_ref",
            "sessions_http_stop_get_absent",
        ] {
            let case = recording(name);
            let (status, body) = elected_request(door, &case, auth).await;
            assert_eq!(json!(status), case["response"]["status"], "{name}: {body}");
            assert_eq!(body, case["response"]["body"], "{name}");
        }

        let mut signal = recording("sessions_http_stop_post");
        let target = signal["response"]["body"]["session_id"]
            .as_str()
            .expect("recorded session ID")
            .to_owned();
        pool.get()
            .await?
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
                 VALUES ($1::text::uuid, 'stop-fixture', $2::text::uuid, 'codex', $3::text::uuid, 'active')",
                &[&target, &MACHINE, &PROJECT],
            )
            .await?;
        let (status, response) = elected_request(door, &signal, auth).await;
        assert_eq!(json!(status), signal["response"]["status"], "{response}");
        let time = response["signaled_at"].as_str().expect("stop timestamp");
        assert_eq!(
            chrono::DateTime::parse_from_rfc3339(time)?
                .offset()
                .local_minus_utc(),
            0
        );
        assert!(
            time.ends_with("+00:00"),
            "Python sends an explicit UTC offset"
        );
        signal["response"]["body"]["signaled_at"] = json!(time);
        assert_eq!(response, signal["response"]["body"]);

        let mut pending = recording("sessions_http_stop_get_pending");
        pending["request"]["path"] = json!(format!("/api/sessions/{target}/stop"));
        pending["response"]["body"]["session_id"] = json!(target);
        pending["response"]["body"]["signaled_at"] = json!(time);
        assert_eq!(
            elected_request(door, &pending, auth).await,
            (200, pending["response"]["body"].clone())
        );

        let acknowledged_at =
            chrono::DateTime::parse_from_rfc3339(time)?.to_utc() + chrono::TimeDelta::seconds(5);
        assert!(gobby_sessions::stop::acknowledge(pool, &target, acknowledged_at).await?);
        let mut acknowledged = recording("sessions_http_stop_get_acknowledged");
        acknowledged["request"]["path"] = pending["request"]["path"].clone();
        acknowledged["response"]["body"]["session_id"] = json!(target);
        acknowledged["response"]["body"]["signaled_at"] = json!(time);
        acknowledged["response"]["body"]["acknowledged_at"] = json!(acknowledged_at.to_rfc3339());
        signal["request"]["body"] = json!({"reason": "second attempt", "source": "retry"});
        assert_eq!(
            elected_request(door, &signal, auth).await,
            (200, response),
            "the retry returns the original signal"
        );
        assert_eq!(
            elected_request(door, &acknowledged, auth).await,
            (200, acknowledged["response"]["body"].clone())
        );

        let mut clear = recording("sessions_http_stop_delete");
        clear["request"]["path"] = pending["request"]["path"].clone();
        clear["response"]["body"]["session_id"] = json!(target);
        assert_eq!(
            elected_request(door, &clear, auth).await,
            (200, clear["response"]["body"].clone())
        );
        clear["response"]["body"]["status"] = json!("no_signal");
        clear["response"]["body"]["was_present"] = json!(false);
        assert_eq!(
            elected_request(door, &clear, auth).await,
            (200, clear["response"]["body"].clone())
        );

        let absent = recording("sessions_http_stop_get_absent");
        signal["request"]["path"] = absent["request"]["path"].clone();
        assert_eq!(
            elected_request(door, &signal, auth).await,
            (500, json!({"detail": "Internal server error"}))
        );
        clear["request"]["path"] = absent["request"]["path"].clone();
        clear["response"]["body"]["session_id"] = absent["response"]["body"]["session_id"].clone();
        assert_eq!(
            elected_request(door, &clear, auth).await,
            (200, clear["response"]["body"].clone())
        );
        for name in [
            "session_stop_signaled",
            "session_stop_signaled",
            "session_stop_cleared",
        ] {
            let frames = events.try_recv()?;
            assert_eq!(frames.len(), 1);
            let event: Value = serde_json::from_str(&frames[0])?;
            let timestamp = event["timestamp"]
                .as_str()
                .expect("session event timestamp");
            chrono::DateTime::parse_from_rfc3339(timestamp)?;
            assert_eq!(
                event,
                json!({
                    "type": "session_event", "event": name, "session_id": target,
                    "project_id": PROJECT, "timestamp": timestamp,
                })
            );
        }
        assert!(
            events.try_recv().is_err(),
            "only successful signals and clears publish events"
        );
        Ok(())
    })
}

#[test]
fn elected_websocket_stop_replies_before_broadcasting() -> anyhow::Result<()> {
    use gobby_core::admission::Caller;
    use gobby_core::family::websocket::{
        WsConnection, WsConnectionId, WsFrame, WsSendRefused, WsSender,
    };
    use gobby_core::family::{FramePublisher, PublishRefused};
    use gobby_daemon::websocket::registry::ClaimMatch;

    enum Delivery {
        Reply(String),
        Published { filter: Value, frames: Vec<String> },
    }

    struct Recorder(mpsc::UnboundedSender<Delivery>);

    impl WsSender for Recorder {
        fn send(&self, frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
            let result = match frame {
                WsFrame::Text(text) => self
                    .0
                    .send(Delivery::Reply(text))
                    .map_err(|_| WsSendRefused),
                WsFrame::Binary(_) => Err(WsSendRefused),
            };
            Box::pin(std::future::ready(result))
        }

        fn close(&self, _code: u16, _reason: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
            Box::pin(std::future::ready(Err(WsSendRefused)))
        }
    }

    impl FramePublisher for Recorder {
        fn publish_frames(
            &self,
            filter: &Value,
            frames: Vec<String>,
        ) -> Result<(), PublishRefused> {
            self.0
                .send(Delivery::Published {
                    filter: filter.clone(),
                    frames,
                })
                .map_err(|_| PublishRefused)
        }
    }

    with_sessions_hub(async |_, pool, _, _| {
        pool.get()
            .await?
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
                 VALUES ($1::text::uuid, 'ws-stop-fixture', $2::text::uuid, 'codex', $3::text::uuid, 'active')",
                &[&SESSION, &MACHINE, &PROJECT],
            )
            .await?;
        let home = tempfile::tempdir()?;
        let auth = AuthState::new(
            "ws-stop-fixture".into(),
            None,
            home.path().join("bootstrap.yaml"),
        )?;
        let mut state =
            FrontDoorState::new("127.0.0.1:9".parse()?, BackendState::Down, Arc::new(auth));
        let (deliver, mut deliveries) = mpsc::unbounded_channel();
        let recorder = Arc::new(Recorder(deliver));
        state.context = context_with_publisher(
            home.path(),
            Arc::clone(pool),
            Extensions::new(),
            recorder.clone(),
        );
        let table = RouteTable::new(
            FAMILIES,
            &BTreeMap::from([("sessions".into(), RouteBackend::Native)]),
            &state,
        );
        let ClaimMatch::Claimed(claim) = table.websocket().lookup("stop_request") else {
            panic!("elected Sessions must have exactly one stop_request claim");
        };
        assert_eq!(claim.family, "sessions");
        let connection = WsConnection {
            id: WsConnectionId::new(1),
            caller: Caller::Browser {
                user_id: USER.into(),
            },
            sender: recorder,
        };
        claim
            .port
            .handle(
                &connection,
                "stop_request",
                json!({
                    "type": "stop_request", "session_id": SESSION, "reason": "fixture stop",
                }),
            )
            .await
            .map_err(|error| anyhow::anyhow!("native stop handler failed: {error:?}"))?;
        let Delivery::Reply(reply) = deliveries.try_recv()? else {
            panic!("the stop reply must precede broadcast");
        };
        let reply: Value = serde_json::from_str(&reply)?;
        let signaled_at = reply["signaled_at"].as_str().expect("stop timestamp");
        assert!(signaled_at.ends_with("+00:00"));
        assert_eq!(
            reply,
            json!({
                "type": "stop_response", "session_id": SESSION, "success": true,
                "signaled_at": signaled_at,
            })
        );
        let Delivery::Published { filter, frames } = deliveries.try_recv()? else {
            panic!("expected the autonomous event after the reply");
        };
        assert_eq!(frames.len(), 1);
        let event: Value = serde_json::from_str(&frames[0])?;
        let timestamp = event["timestamp"].as_str().expect("event timestamp");
        assert!(timestamp.ends_with("+00:00"));
        assert_eq!(
            event,
            json!({
                "type": "autonomous_event", "event": "stop_requested", "session_id": SESSION,
                "reason": "fixture stop", "source": "websocket", "timestamp": timestamp,
            })
        );
        let foreign = gobby_daemon::websocket::subscriptions::SubscriptionState::Initialized(
            [format!("autonomous_event:project_id={FOREIGN_PROJECT}")].into(),
        );
        assert!(!foreign.matches_confined(&filter));
        assert!(
            deliveries.try_recv().is_err(),
            "only one publication is allowed"
        );
        Ok(())
    })
}

#[test]
fn leg_free_stop_request_signals_the_native_session() -> anyhow::Result<()> {
    use crate::native_ws_transport::SeamBridge;
    use tokio_tungstenite::tungstenite::Message;

    with_sessions_hub(async |_, pool, _, _| {
        pool.get()
            .await?
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
                 VALUES ($1::text::uuid, 'ws-stop-fixture', $2::text::uuid, 'codex', $3::text::uuid, 'active')",
                &[&SESSION, &MACHINE, &PROJECT],
            )
            .await?;
        let home = tempfile::tempdir()?;
        let context = context(home.path(), Arc::clone(pool), Extensions::new());
        let auth = Arc::new(AuthState::new(
            "ws-stop-fixture".into(),
            Some(Arc::new(FixtureKey)),
            home.path().join("bootstrap.yaml"),
        )?);
        let mut door = SeamBridge::start(|native, backend| {
            let mut state = FrontDoorState::new(backend, BackendState::Down, auth);
            state.context = context;
            state.native_ws = native.with_leg_free(Some(
                serde_json::from_value(json!({
                    "max_message_size": 64 * 1024,
                    "ping_interval": 30,
                    "ping_timeout": 10,
                }))
                .expect("WebSocket settings"),
            ));
            let table = RouteTable::new(
                FAMILIES,
                &BTreeMap::from([("sessions".into(), RouteBackend::Native)]),
                &state,
            );
            FrontDoor::new(state, table)
        })
        .await;
        let mut socket = door.open_leg_free(&[("authorization", API_KEY)]).await;
        let welcome: Value = serde_json::from_str(&socket.text("session socket welcome").await)?;
        assert_eq!(welcome["type"], "connection_established");
        socket
            .send(Message::text(
                json!({
                    "type":"stop_request","session_id":SESSION,"reason":"fixture stop",
                })
                .to_string(),
            ))
            .await;
        let reply: Value = serde_json::from_str(&socket.text("native stop acknowledgement").await)?;
        assert_eq!(reply["type"], "stop_response", "{reply}");
        assert_eq!(reply["session_id"], SESSION, "{reply}");
        assert_eq!(reply["success"], true, "{reply}");
        assert!(
            reply["signaled_at"]
                .as_str()
                .is_some_and(|value| value.ends_with("+00:00"))
        );
        door.assert_no_leg("native session stop");
        door.shutdown(1).await;
        Ok(())
    })
}

#[test]
fn elected_loop_progress_prune_has_one_immediate_daily_registration() {
    use gobby_daemon::periodic::natives::NATIVE_STEPS;
    use gobby_daemon::periodic::steps::groups;

    const GROUP: &str = "loop-progress-cleanup";
    let groups = groups();
    let mut cleanup = groups.iter().filter(|group| group.group == GROUP);
    let group = cleanup.next().expect("loop progress cleanup group");
    assert!(cleanup.next().is_none(), "cleanup must have one schedule");
    assert_eq!(group.cadence.first_run, Duration::ZERO);
    assert_eq!(group.cadence.next, Duration::from_secs(86_400));

    let mut entries = NATIVE_STEPS.iter().filter(|entry| entry.group == GROUP);
    let entry = entries.next().expect("native cleanup registration");
    assert_eq!(entry.family, Some("sessions"));
    assert!(
        entries.next().is_none(),
        "cleanup must have one elected native step"
    );
}

#[test]
fn release_composer_reports_missing_live_terminal() -> anyhow::Result<()> {
    use gobby_core::domain_error::{DomainError, DomainErrorClass};
    use gobby_sessions::composer::{ComposerRelease, ComposerReleasePort};

    struct AvailableOwnerWithoutLiveTerminal;

    impl ComposerRelease for AvailableOwnerWithoutLiveTerminal {
        fn release<'a>(
            &'a self,
            session_id: &'a str,
            _caller_session_id: Option<&'a str>,
        ) -> BoxFut<'a, Result<String, DomainError>> {
            Box::pin(std::future::ready(Err(DomainError::new(
                DomainErrorClass::Missing,
                format!("Session {session_id} has no live terminal"),
            ))))
        }
    }

    let mut extensions = Extensions::new();
    extensions.insert(ComposerReleasePort(Arc::new(
        AvailableOwnerWithoutLiveTerminal,
    )));
    with_sessions_hub_options(
        SessionsHubOptions {
            extensions,
            ..Default::default()
        },
        async |door, _, _, _, _| {
            let case = recording("sessions_http_release_composer_no_terminal");
            let (status, body) =
                elected_request(door, &case, Some(("authorization", API_KEY))).await;
            assert_eq!(json!(status), case["response"]["status"], "{body}");
            assert_eq!(body, case["response"]["body"]);
            Ok(())
        },
    )
}

#[derive(Default)]
struct ComposerCallProbe(std::sync::atomic::AtomicUsize);

impl ComposerCallProbe {
    fn invocations(&self) -> usize {
        self.0.load(std::sync::atomic::Ordering::Relaxed)
    }
}

impl gobby_sessions::composer::ComposerRelease for ComposerCallProbe {
    fn release<'a>(
        &'a self,
        _session_id: &'a str,
        _caller_session_id: Option<&'a str>,
    ) -> BoxFut<'a, Result<String, gobby_core::domain_error::DomainError>> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        panic!("self-release must be refused before calling the available composer owner");
    }
}

#[test]
fn release_composer_refuses_the_target_session_on_http() -> anyhow::Result<()> {
    use gobby_core::admission::{Admission, Caller};
    use gobby_core::route_family::RouteFamily;
    use gobby_sessions::SESSIONS;
    use gobby_sessions::composer::ComposerReleasePort;
    use tower_service::Service;

    with_sessions_hub(async |door, pool, _, _| {
        let mut http = recording(
            "sessions_http_admission_post_sessions_session_id_release_composer_api_key_selector",
        );
        let path = format!("/api/sessions/{SESSION}/release-composer");
        http["request"]["path"] = json!(path);
        http["request"]["headers"]["x-gobby-session-id"] = json!(SESSION);
        assert_eq!(
            elected_request(door, &http, Some(("authorization", API_KEY))).await,
            (403, http["response"]["body"].clone()),
            "the public gateway keeps its selector refusal"
        );

        // Compare the handler's legacy response at its already-admitted boundary.
        let home = tempfile::tempdir()?;
        let auth = AuthState::new(
            "composer-http-fixture".into(),
            None,
            home.path().join("bootstrap.yaml"),
        )?;
        let mut state =
            FrontDoorState::new("127.0.0.1:9".parse()?, BackendState::Down, Arc::new(auth));
        let owner = Arc::new(ComposerCallProbe::default());
        let mut extensions = Extensions::new();
        extensions.insert(ComposerReleasePort(owner.clone()));
        state.context = context(home.path(), Arc::clone(pool), extensions);
        let mut router = RouteFamily::<FrontDoorState>::router(&SESSIONS).with_state::<()>(state);
        let mut request = Request::post(path)
            .header("x-gobby-session-id", SESSION)
            .body(Body::empty())?;
        request
            .extensions_mut()
            .insert(Admission::Admitted(Caller::Browser {
                user_id: USER.into(),
            }));
        let response = router.call(request).await?;
        let status = response.status().as_u16();
        let body: Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        let oracle = recording("sessions_mcp_release_composer_own");
        assert_eq!(
            (status, body),
            (403, json!({"detail": oracle["response"]["error"]}))
        );
        assert_eq!(owner.invocations(), 0);
        Ok(())
    })
}

#[test]
fn release_composer_refuses_the_target_session_on_mcp() -> anyhow::Result<()> {
    use gobby_core::mcp::{ToolContext, ToolRegistry};
    use gobby_daemon::front_door::sessions::tools;
    use gobby_sessions::composer::ComposerReleasePort;

    with_sessions_hub(async |_, pool, _, _| {
        pool.get()
            .await?
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
                 VALUES ($1::text::uuid, 'composer-fixture', $2::text::uuid, 'codex', $3::text::uuid, 'active')",
                &[&SESSION, &MACHINE, &PROJECT],
            )
            .await?;
        let oracle = recording("sessions_mcp_release_composer_own");
        let owner = Arc::new(ComposerCallProbe::default());
        let family = tools(pool).with_composer_release(ComposerReleasePort(owner.clone()));
        let registry = ToolRegistry::new(vec![Box::new(family)])?;
        let result = registry
            .call(
                "gobby-sessions",
                "release_composer",
                ToolContext {
                    project_id: Some(PROJECT.into()),
                    session_id: Some(SESSION.into()),
                    ..ToolContext::default()
                },
                json!({"session_id": SESSION}),
            )
            .await?;
        assert_eq!(result, oracle["response"]);
        assert_eq!(owner.invocations(), 0);
        Ok(())
    })
}

#[test]
fn release_composer_calls_only_the_owned_target() -> anyhow::Result<()> {
    use gobby_core::domain_error::DomainError;
    use gobby_sessions::composer::{ComposerRelease, ComposerReleasePort};

    const TARGET_TERMINAL: &str = "32000000-0000-4000-8000-00000000004a";
    const OTHER: &str = "32000000-0000-4000-8000-00000000004b";
    const OTHER_TERMINAL: &str = "32000000-0000-4000-8000-00000000004c";

    struct FixtureComposer(mpsc::UnboundedSender<(String, Option<String>)>);

    impl ComposerRelease for FixtureComposer {
        fn release<'a>(
            &'a self,
            session_id: &'a str,
            caller_session_id: Option<&'a str>,
        ) -> BoxFut<'a, Result<String, DomainError>> {
            let terminal_id = match session_id {
                SESSION => TARGET_TERMINAL,
                OTHER => OTHER_TERMINAL,
                _ => panic!("unexpected fixture session {session_id}"),
            };
            self.0
                .send((terminal_id.to_owned(), caller_session_id.map(str::to_owned)))
                .expect("fixture must observe the owner invocation");
            Box::pin(std::future::ready(Ok(terminal_id.to_owned())))
        }
    }

    let (invocations, mut observed) = mpsc::unbounded_channel();
    let mut extensions = Extensions::new();
    extensions.insert(ComposerReleasePort(Arc::new(FixtureComposer(invocations))));
    with_sessions_hub_options(
        SessionsHubOptions {
            extensions,
            ..Default::default()
        },
        async |door, pool, _, _, _| {
            pool.get()
                .await?
                .batch_execute(&format!(
                    "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
             VALUES ('{SESSION}', 'composer-target', '{MACHINE}', 'codex', '{PROJECT}', 'active'),
                    ('{OTHER}', 'composer-other', '{MACHINE}', 'codex', '{PROJECT}', 'active');"
                ))
                .await?;
            let mut http = recording("sessions_http_release_composer_no_terminal");
            http["request"]["path"] = json!(format!("/api/sessions/{SESSION}/release-composer"));
            assert_eq!(
                elected_request(door, &http, Some(("authorization", API_KEY))).await,
                (
                    200,
                    json!({"status": "released", "session_id": SESSION, "terminal_id": TARGET_TERMINAL})
                )
            );
            assert_eq!(observed.try_recv()?, (TARGET_TERMINAL.into(), None));
            assert!(
                observed.try_recv().is_err(),
                "only the target composer was released"
            );
            Ok(())
        },
    )
}

#[test]
fn mark_loop_complete_writes_the_recorded_stop_reason() -> anyhow::Result<()> {
    use gobby_core::mcp::ToolContext;
    use gobby_daemon::mcp::registry_hook::{ServeDeps, production_registry};

    with_sessions_hub(async |_, pool, _, _| {
        pool.get()
            .await?
            .batch_execute(&format!(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num)
                 VALUES ('{SESSION}', 'loop-fixture', '{MACHINE}', 'codex', '{PROJECT}', 1);
                 INSERT INTO session_variables (session_id, variables)
                 VALUES ('{SESSION}', '{{\"keep\":true}}');"
            ))
            .await?;
        let registry = production_registry(&mut ServeDeps {
            composer_release: None,
            #[cfg(unix)]
            worker_ops: gobby_daemon::lifecycle::worker_ops::WorkerOps::new(
                tokio::sync::watch::channel(None).1,
            ),
            services: &mut gobby_core::family::Extensions::new(),
            pool: Arc::clone(pool),
        })?;
        let case = recording("sessions_mcp_mark_loop_complete");
        let result = registry
            .call(
                "gobby-sessions",
                "mark_loop_complete",
                ToolContext {
                    project_id: Some(PROJECT.into()),
                    session_id: Some(SESSION.into()),
                    ..ToolContext::default()
                },
                json!({"session_id": "#1"}),
            )
            .await?;
        let mut expected = case["response"]["result"].clone();
        expected["success"] = json!(true);
        expected["session_id"] = json!(SESSION);
        assert_eq!(result, expected);
        let variables: Value = pool
            .get()
            .await?
            .query_one(
                "SELECT variables FROM session_variables WHERE session_id = $1::text::uuid",
                &[&SESSION],
            )
            .await?
            .get(0);
        assert_eq!(variables, json!({"keep": true, "stop_reason": "completed"}));
        Ok(())
    })
}

/// The HTTP variable route refuses the prompt and found-work state at both scopes, for a caller
/// that may write other variables. The row needs the test hub and fails without it.
#[test]
fn variable_route_refuses_turn_end_state() -> anyhow::Result<()> {
    const ROLE: &str = "fixture-variable-writer";
    const SNAPSHOT: &str = "SELECT (SELECT variables FROM session_variables),
                                   (SELECT variables FROM agent_step_instances)";
    gobby_test_support::hub_guard::database_url_for_tests()?;
    with_sessions_hub(async |door, pool, agent, _| {
        let client = pool.get().await?;
        seed_variable_caller(&client, ROLE).await?;
        client
            .execute(
                "UPDATE session_variables SET variables = $1",
                &[&json!({"_agent_type": ROLE})],
            )
            .await?;
        client
            .execute(
                "UPDATE agent_definitions SET definition_json =
                 jsonb_set(definition_json, '{capabilities}', $1)",
                &[&json!(["write_session_variables"])],
            )
            .await?;
        let write = async |name: &str, scope: &str| {
            let request = json!({"request": {
                "method": "POST",
                "path": format!("/api/sessions/{SESSION}/variables/set"),
                "headers": {
                    "x-gobby-caller-project-id": PROJECT,
                    "x-gobby-session-id": SESSION,
                    "x-gobby-agent-run-id": RUN,
                },
                "body": {"name": name, "value": "next", "scope": scope},
            }});
            elected_request(door, &request, Some(("authorization", agent))).await
        };
        // The caller may write variables, so a refusal below comes from the name.
        anyhow::ensure!(
            write("synthetic_flag", "session").await
                == (
                    200,
                    json!({"success": true, "value": "next", "scope": "session"})
                )
        );
        let before = client.query_one(SNAPSHOT, &[]).await?;

        let mut mismatches = Vec::new();
        for name in [
            "_current_user_prompt",
            "_found_work_deferred_tasks",
            "_found_work_gate_armed_at",
            "task_edited_checkout_hashes",
            "task_edited_checkout_times",
            "task_live_edit_starts",
            "task_edited_file_times",
            "task_edited_file_checkouts_history",
            "task_edited_file_checkouts_history_started_at",
            "session_edited_files",
            "task_edited_files",
        ] {
            let expected = (
                200,
                json!({"success": false, "error": format!(
                    "Rule enforced by Gobby: [native-variable-authority]\n\
                     Native set_variable may not change the reserved variable '{name}'. \
                     set_variable remains available for other permitted variables."
                )}),
            );
            for scope in ["session", "step"] {
                let result = write(name, scope).await;
                if result != expected {
                    mismatches.push(format!(
                        "{name} at {scope}: observed {result:?}, expected {expected:?}"
                    ));
                }
            }
        }
        let after = client.query_one(SNAPSHOT, &[]).await?;
        for (column, layer) in [(0, "session"), (1, "step")] {
            if before.get::<_, Value>(column) != after.get::<_, Value>(column) {
                mismatches.push(format!("changed {layer} variables"));
            }
        }
        anyhow::ensure!(mismatches.is_empty(), "{}", mismatches.join("\n"));
        Ok(())
    })
}

/// `gobby sessions restore --all` (#26880): the batch route admits no agent bearer and no
/// confined browser, so neither gets a restore list.
#[test]
fn restore_all_admits_no_agent_or_confined_browser() -> anyhow::Result<()> {
    with_sessions_hub(async |door, _pool, agent, confined| {
        for (header, value) in [("authorization", agent), ("cookie", confined)] {
            let request = Request::builder()
                .method("POST")
                .uri("/api/sessions/restore-transcripts")
                .header("host", "localhost")
                .header(header, value)
                .body(Body::empty())?;
            let (status, body) = answer(door, request).await;
            assert_ne!(status, 200, "{header}: {body}");
            assert!(!body.is_array(), "{header}: {body}");
        }
        Ok(())
    })
}
