//! Exercise the bridge claims through the production front door and its write fence.

use std::net::SocketAddr;
use std::time::Duration;

use axum::extract::State;
use axum::routing::post;
use axum::{Json, Router};
use gobby_core::admission::AgentClaims;
use gobby_core::api_key_format;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::FrontDoor;
use gobby_daemon::front_door::admission::agent::{
    AgentAuthority, AuthorityUnavailable, HubAgentAuthority,
};
use gobby_daemon::front_door::admission::browser::{
    BrowserTestingOwner, BrowserTestingRegistry, CapabilityLiveness,
};
use gobby_daemon::front_door::admission::cookie::{SessionCookieVerifier, token_hash};
use gobby_daemon::front_door::auth::{KeyIdentity, KeyResolver, ResolveFuture};
use gobby_test_support::credentials::{
    AgentTokenClaims, mint_agent_token, write_capability_signing_key,
};
use gobby_test_support::database::RunDatabase;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use uuid::Uuid;

use super::{
    Arc, AuthState, BRIDGE, BTreeMap, Body, Context, FAMILIES, Map, Method, READY, Request, Result,
    RouteBackend, RouteTable, StatusCode, TIMEOUTS, Value, json, json_body, published, state_with,
};

const SIGNING_KEY: [u8; 32] = [63; 32];
const READY_VARIABLE: &str = "_mcp_proxy_ready";
const WRAPPER: &str = "x-gobby-mcp-wrapper-protocol-version";
const SESSION: &str = "x-gobby-session-id";
const PROJECT: &str = "x-gobby-caller-project-id";
const RUN: &str = "x-gobby-agent-run-id";
const TERMINAL: &str = "x-gobby-terminal-context";

struct ReadyWorker {
    address: SocketAddr,
    requests: mpsc::UnboundedReceiver<()>,
    task: JoinHandle<std::io::Result<()>>,
}

impl ReadyWorker {
    async fn listen() -> Result<Self> {
        let (sender, requests) = mpsc::unbounded_channel();
        let app = Router::new()
            .route(READY, post(worker_ready))
            .with_state(sender);
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let task = tokio::spawn(async move { axum::serve(listener, app).await });
        Ok(Self {
            address,
            requests,
            task,
        })
    }
}

impl Drop for ReadyWorker {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn worker_ready(State(receipts): State<mpsc::UnboundedSender<()>>) -> Json<Value> {
    receipts
        .send(())
        .unwrap_or_else(|_| panic!("worker receipt channel is closed"));
    Json(json!({"success": true, "session_id": "worker-resolved"}))
}

struct TestKey(KeyIdentity);

impl KeyResolver for TestKey {
    fn resolve<'a>(&'a self, _key_hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async {
            Ok(Some(KeyIdentity {
                user_id: self.0.user_id.clone(),
                machine_id: self.0.machine_id.clone(),
                key_id: self.0.key_id.clone(),
            }))
        })
    }
}

struct LiveSession(String, HubAgentAuthority);

impl AgentAuthority for LiveSession {
    fn is_live<'a>(
        &'a self,
        claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        if claims.kind == "session" {
            Box::pin(async { Ok(claims.session_id == self.0) })
        } else {
            AgentAuthority::is_live(&self.1, claims)
        }
    }

    fn resolve_session<'a>(
        &'a self,
        reference: &'a str,
        _project_id: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, AuthorityUnavailable>> {
        Box::pin(async move { Ok((reference == self.0).then(|| self.0.clone())) })
    }
}

impl CapabilityLiveness for LiveSession {
    fn try_is_live<'a>(
        &'a self,
        claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        AgentAuthority::is_live(self, claims)
    }
}

struct World {
    door: FrontDoor,
    pool: Arc<Pool>,
    lease_owner: tokio_postgres::Client,
    own: Uuid,
    foreign: Uuid,
    project: Uuid,
    other_project: Uuid,
    machine: Uuid,
    agent: String,
    key: String,
    cookie: String,
    confined: String,
    _home: tempfile::TempDir,
    _database: RunDatabase,
}

impl World {
    async fn open() -> Result<Self> {
        Self::with_worker(None).await
    }

    async fn with_worker(worker: Option<SocketAddr>) -> Result<Self> {
        let database = tokio::task::spawn_blocking(crate::fixture_database::ready_database)
            .await?
            .context("bridge admission requires an isolated hub")?;
        let pool = Arc::new(Pool::build(
            database.url(),
            PoolSettings {
                max_size: 4,
                application_name: "gobby-gdaemon-bridge-admission-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?);
        let lease_owner = crate::ag4_checkouts_fence::arm(&database, &pool).await?;
        let (user, machine, project, other_project, own, foreign) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        let session_cookie = format!("bridge-fixture-{}", Uuid::new_v4());
        let client = pool.get().await?;
        client
            .execute(
                "INSERT INTO users (id, email, name, password_hash)
                 VALUES ($1, $2, 'Bridge fixture', 'unused')",
                &[&user, &format!("{user}@example.invalid")],
            )
            .await?;
        client
            .execute(
                "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
                &[&machine, &user],
            )
            .await?;
        for (project, session) in [(project, own), (other_project, foreign)] {
            client
                .execute(
                    "INSERT INTO projects (id, name) VALUES ($1, $2)",
                    &[&project, &format!("bridge-{project}")],
                )
                .await?;
            client
                .execute(
                    "INSERT INTO sessions
                     (id, external_id, machine_id, source, project_id, seq_num, status)
                     VALUES ($1, $2, $3, 'codex', $4, 1, 'active')",
                    &[&session, &session.to_string(), &machine, &project],
                )
                .await?;
        }
        client
            .execute(
                "INSERT INTO auth_sessions (id, user_id, token_hash, expires_at)
                 VALUES ($1, $2, $3, now() + interval '1 hour')",
                &[&Uuid::new_v4(), &user, &token_hash(&session_cookie)],
            )
            .await?;
        drop(client);

        let now = chrono::Utc::now().timestamp();
        let own_id = own.to_string();
        let machine_id = machine.to_string();
        let project_id = project.to_string();
        let agent = mint_agent_token(
            &SIGNING_KEY,
            &AgentTokenClaims {
                session_id: &own_id,
                project_id: &project_id,
                machine_id: &machine_id,
                iat: now - 60,
                exp: now + 3600,
                agent_run_id: None,
                managed_execution_id: None,
                kind: Some("session"),
            },
        );
        let home = tempfile::tempdir()?;
        write_capability_signing_key(home.path(), &SIGNING_KEY)?;
        let auth = Arc::new(AuthState::new(
            "bridge-fixture-bootstrap".into(),
            Some(Arc::new(TestKey(KeyIdentity {
                user_id: user.to_string(),
                machine_id: machine_id.clone(),
                key_id: Uuid::new_v4().to_string(),
            }))),
            Default::default(),
        )?);
        let authority = Arc::new(LiveSession(
            own_id.clone(),
            HubAgentAuthority::new(Arc::clone(&pool)),
        ));
        let browser = Arc::new(BrowserTestingRegistry::new());
        let confined = browser.mint(
            &user.to_string(),
            &AgentClaims {
                kind: "session".into(),
                session_id: own_id,
                project_id,
                machine_id,
                agent_run_id: None,
                managed_execution_id: None,
                iat: now - 60,
                exp: now + 3600,
            },
        );
        let mut state = state_with(published(Map::new()), auth, Some(Arc::clone(&pool)))?
            .with_credential_home(home.path().to_owned())
            .with_agent_authority(authority.clone())
            .with_session_cookies(Arc::new(SessionCookieVerifier::new(Arc::clone(&pool))))
            .with_browser_testing(BrowserTestingOwner::Native, browser, authority);
        if let Some(worker) = worker {
            state.target = worker;
        }
        let table = RouteTable::new(
            FAMILIES,
            &BTreeMap::from([(BRIDGE.into(), RouteBackend::Native)]),
            &state,
        );
        Ok(Self {
            door: FrontDoor::new(state, table),
            pool,
            lease_owner,
            own,
            foreign,
            project,
            other_project,
            machine,
            agent: format!("Bearer {agent}"),
            key: format!("Bearer {}", api_key_format::generate()),
            cookie: format!("gobby_session={session_cookie}"),
            confined: format!("gobby_session={confined}"),
            _home: home,
            _database: database,
        })
    }

    async fn send_agent(
        &self,
        method: Method,
        path: &str,
        selector: Uuid,
        body: Value,
    ) -> Result<axum::response::Response> {
        self.send(
            method,
            path,
            &[
                ("authorization", &self.agent),
                (SESSION, &selector.to_string()),
                (PROJECT, &self.project.to_string()),
            ],
            body,
        )
        .await
    }

    async fn managed_run(
        &self,
        foreign: bool,
        has_successor: bool,
    ) -> Result<(Uuid, Option<Uuid>)> {
        let run = Uuid::new_v4();
        let (project, parent) = if foreign {
            (self.other_project, self.foreign)
        } else {
            (self.project, self.own)
        };
        let successor = has_successor.then(Uuid::new_v4);
        let client = self.pool.get().await?;
        if let Some(child) = successor {
            client
                .execute(
                    "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num)
                 VALUES ($1, $2, $3, 'codex', $4, 2)",
                    &[&child, &child.to_string(), &self.machine, &project],
                )
                .await?;
        }
        client
            .execute(
                "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                    provider, prompt, status)
             VALUES ($1, $2, $3, $4, 'codex', 'bridge fixture', 'running')",
                &[&run, &self.machine, &parent, &successor],
            )
            .await?;
        client
            .execute(
                "UPDATE sessions SET agent_run_id = $1 WHERE id = $2",
                &[&run, &parent],
            )
            .await?;
        if let Some(child) = successor {
            client
                .execute(
                    "UPDATE sessions SET agent_run_id = $1 WHERE id = $2",
                    &[&run, &child],
                )
                .await?;
        }
        Ok((run, successor))
    }

    async fn send_managed_ready(&self, run: Uuid) -> Result<axum::response::Response> {
        let now = chrono::Utc::now().timestamp();
        let (session, project, machine, run) = (
            self.own.to_string(),
            self.project.to_string(),
            self.machine.to_string(),
            run.to_string(),
        );
        let agent = mint_agent_token(
            &SIGNING_KEY,
            &AgentTokenClaims {
                session_id: &session,
                project_id: &project,
                machine_id: &machine,
                iat: now - 60,
                exp: now + 3600,
                agent_run_id: Some(&run),
                managed_execution_id: None,
                kind: Some("agent_run"),
            },
        );
        self.send(
            Method::POST,
            READY,
            &[
                ("authorization", &format!("Bearer {agent}")),
                (SESSION, &session),
                (PROJECT, &project),
                (RUN, &run),
                (WRAPPER, "1"),
            ],
            json!({}),
        )
        .await
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        headers: &[(&str, &str)],
        body: Value,
    ) -> Result<axum::response::Response> {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "127.0.0.1:60887")
            .header("content-type", "application/json");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let request = request.body(if body.is_null() {
            Body::empty()
        } else {
            Body::from(serde_json::to_vec(&body)?)
        })?;
        Ok(self
            .door
            .handle(request, "127.0.0.1:4100".parse()?, false)
            .await)
    }

    async fn ready(&self, session: Uuid) -> Result<Option<bool>> {
        let client = self.pool.get().await?;
        let row = client
            .query_opt(
                "SELECT (variables ->> $1)::boolean FROM session_variables WHERE session_id = $2",
                &[&READY_VARIABLE, &session],
            )
            .await?;
        Ok(row.and_then(|row| row.get(0)))
    }
}

#[tokio::test]
async fn credentials_gate_both_bridge_routes_before_a_write() -> Result<()> {
    let world = World::open().await?;
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (method, path) in [(Method::GET, TIMEOUTS), (Method::POST, READY)] {
        let (body, authorized) = if method == Method::POST {
            (
                json!({}),
                json!({"success": false, "error": "No session resolved for bridge report"}),
            )
        } else {
            (Value::Null, json!({"success": true, "tool_timeouts": {}}))
        };
        for (credential, headers, status) in [
            ("anonymous", vec![], StatusCode::UNAUTHORIZED),
            (
                "API key",
                vec![("authorization", world.key.as_str())],
                StatusCode::OK,
            ),
            (
                "web cookie",
                vec![("cookie", world.cookie.as_str())],
                StatusCode::OK,
            ),
            (
                "confined web cookie",
                vec![("cookie", world.confined.as_str())],
                StatusCode::FORBIDDEN,
            ),
        ] {
            let response = world
                .send(method.clone(), path, &headers, body.clone())
                .await?;
            let label = format!("{credential} {method} {path}");
            let actual_status = response.status();
            let actual_body = if actual_status == StatusCode::OK {
                json_body(response).await?
            } else {
                Value::Null
            };
            let expected_body = if status == StatusCode::OK {
                authorized.clone()
            } else {
                Value::Null
            };
            observed.push((label.clone(), actual_status, actual_body));
            expected.push((label, status, expected_body));
        }
    }
    assert_eq!(observed, expected);
    assert_eq!(world.ready(world.own).await?, None);
    assert_eq!(world.ready(world.foreign).await?, None);
    Ok(())
}

#[tokio::test]
async fn bridge_ready_refuses_the_credential_of_a_different_session() -> Result<()> {
    let world = World::open().await?;
    let rejected = world
        .send_agent(Method::POST, READY, world.foreign, json!({}))
        .await?;
    assert_eq!(rejected.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(json_body(rejected).await?["code"], "identity_mismatch");
    assert_eq!(world.ready(world.own).await?, None);
    assert_eq!(world.ready(world.foreign).await?, None);
    Ok(())
}

#[tokio::test]
async fn agent_reads_timeouts_and_can_only_mark_its_credential_session() -> Result<()> {
    let world = World::open().await?;
    let timeouts = world
        .send_agent(Method::GET, TIMEOUTS, world.own, Value::Null)
        .await?;
    let ready = world
        .send_agent(
            Method::POST,
            READY,
            world.own,
            json!({"session_id": world.foreign}),
        )
        .await?;
    assert_eq!(
        (timeouts.status(), ready.status()),
        (StatusCode::OK, StatusCode::OK)
    );
    assert_eq!(
        json_body(timeouts).await?,
        json!({"success": true, "tool_timeouts": {}})
    );
    assert_eq!(
        json_body(ready).await?,
        json!({"success": true, "session_id": world.own})
    );
    assert_eq!(world.ready(world.own).await?, Some(true));
    assert_eq!(world.ready(world.foreign).await?, None);
    Ok(())
}

#[tokio::test]
async fn unresolved_wrapper_returns_session_required_and_writes_nothing() -> Result<()> {
    let world = World::open().await?;
    let response = world
        .send(
            Method::POST,
            READY,
            &[("authorization", &world.key), (WRAPPER, "1")],
            json!({"session_id": world.own}),
        )
        .await?;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(
        json_body(response).await?["detail"]["error_code"],
        "SESSION_REQUIRED"
    );
    assert_eq!(world.ready(world.own).await?, None);
    Ok(())
}

#[tokio::test]
async fn bridge_ready_refuses_unbound_context_without_forwarding_to_the_worker() -> Result<()> {
    let worker = ReadyWorker::listen().await?;
    let world = World::with_worker(Some(worker.address)).await?;
    let selector = world.own.to_string();
    let terminal = r#"{"parent_pid":12345}"#;
    let body = json!({"session_id": world.foreign, "marker": "bridge-fixture"});
    for (header, value) in [(SESSION, selector.as_str()), (TERMINAL, terminal)] {
        let response = world
            .send(
                Method::POST,
                READY,
                &[
                    ("authorization", &world.key),
                    (WRAPPER, "1"),
                    (header, value),
                ],
                body.clone(),
            )
            .await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            json_body(response).await?["code"],
            "session_requires_bound_credential"
        );
        assert!(
            worker.requests.is_empty(),
            "key selector reached the worker"
        );
        assert_eq!(world.ready(world.own).await?, None);
        assert_eq!(world.ready(world.foreign).await?, None);
    }
    let cookie = world
        .send(
            Method::POST,
            READY,
            &[
                ("cookie", &world.cookie),
                (WRAPPER, "1"),
                (SESSION, &selector),
            ],
            body,
        )
        .await?;
    assert_eq!(cookie.status(), StatusCode::CONFLICT);
    assert_eq!(
        json_body(cookie).await?["detail"]["error_code"],
        "SESSION_REQUIRED"
    );
    assert!(
        worker.requests.is_empty(),
        "cookie selector reached the worker"
    );
    assert_eq!(world.ready(world.own).await?, None);
    assert_eq!(world.ready(world.foreign).await?, None);

    let rejected = world
        .send_agent(Method::POST, READY, world.foreign, json!({}))
        .await?;
    assert!(
        worker.requests.is_empty(),
        "foreign selector reached the worker"
    );
    assert_eq!(world.ready(world.own).await?, None);
    assert_eq!(world.ready(world.foreign).await?, None);
    let now = chrono::Utc::now().timestamp();
    let expired = mint_agent_token(
        &SIGNING_KEY,
        &AgentTokenClaims {
            session_id: &selector,
            project_id: &world.project.to_string(),
            machine_id: &world.machine.to_string(),
            iat: now - 3600,
            exp: now - 60,
            agent_run_id: None,
            managed_execution_id: None,
            kind: Some("session"),
        },
    );
    let expired = world
        .send(
            Method::POST,
            READY,
            &[
                ("authorization", &format!("Bearer {expired}")),
                (SESSION, &selector),
                (TERMINAL, terminal),
                (WRAPPER, "1"),
            ],
            json!({}),
        )
        .await?;
    assert!(
        worker.requests.is_empty(),
        "expired credential reached the worker"
    );
    assert_eq!(world.ready(world.own).await?, None);
    assert_eq!(world.ready(world.foreign).await?, None);
    let wrong_signature = mint_agent_token(
        &[64; 32],
        &AgentTokenClaims {
            session_id: &selector,
            project_id: &world.project.to_string(),
            machine_id: &world.machine.to_string(),
            iat: now - 60,
            exp: now + 3600,
            agent_run_id: None,
            managed_execution_id: None,
            kind: Some("session"),
        },
    );
    let wrong_signature = format!("Bearer {wrong_signature}");
    let mut statuses = vec![rejected.status(), expired.status()];
    for credential in [
        Some(("authorization", wrong_signature.as_str())),
        Some(("cookie", world.confined.as_str())),
        None,
    ] {
        let mut headers = vec![
            (SESSION, selector.as_str()),
            (TERMINAL, terminal),
            (WRAPPER, "1"),
        ];
        headers.extend(credential);
        let denied = world.send(Method::POST, READY, &headers, json!({})).await?;
        statuses.push(denied.status());
        assert!(
            worker.requests.is_empty(),
            "refused caller reached the worker"
        );
        assert_eq!(world.ready(world.own).await?, None);
        assert_eq!(world.ready(world.foreign).await?, None);
    }
    assert_eq!(world.ready(world.own).await?, None);
    let unbound_agent = world
        .send(
            Method::POST,
            READY,
            &[
                ("authorization", &world.agent),
                (PROJECT, &world.project.to_string()),
                (TERMINAL, terminal),
                (WRAPPER, "1"),
            ],
            json!({}),
        )
        .await?;
    assert_eq!(world.ready(world.foreign).await?, None);
    assert!(
        worker.requests.is_empty(),
        "non-operator request reached the worker"
    );
    assert_eq!(
        statuses,
        [
            StatusCode::UNAUTHORIZED,
            StatusCode::UNAUTHORIZED,
            StatusCode::UNAUTHORIZED,
            StatusCode::FORBIDDEN,
            StatusCode::UNAUTHORIZED,
        ]
    );
    match unbound_agent.status() {
        StatusCode::OK => assert_eq!(world.ready(world.own).await?, Some(true)),
        status => {
            assert_eq!(status, StatusCode::UNAUTHORIZED);
            assert_eq!(world.ready(world.own).await?, None);
        }
    }
    let bound_ready = world
        .send(
            Method::POST,
            READY,
            &[
                ("authorization", &world.agent),
                (SESSION, &selector),
                (PROJECT, &world.project.to_string()),
                (TERMINAL, terminal),
                (WRAPPER, "1"),
            ],
            json!({}),
        )
        .await?;
    assert!(worker.requests.is_empty(), "bound agent reached the worker");
    assert_eq!(bound_ready.status(), StatusCode::OK);
    assert_eq!(world.ready(world.own).await?, Some(true));
    assert_eq!(world.ready(world.foreign).await?, None);
    Ok(())
}

#[tokio::test]
async fn bridge_ready_refuses_key_selectors_without_a_worker() -> Result<()> {
    let world = World::open().await?;
    let selector = world.own.to_string();
    for (header, value) in [
        (SESSION, selector.as_str()),
        (TERMINAL, r#"{"parent_pid":12345}"#),
    ] {
        let response = world
            .send(
                Method::POST,
                READY,
                &[
                    ("authorization", &world.key),
                    (WRAPPER, "1"),
                    (header, value),
                ],
                json!({}),
            )
            .await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            json_body(response).await?["code"],
            "session_requires_bound_credential"
        );
        assert_eq!(world.ready(world.own).await?, None);
        assert_eq!(world.ready(world.foreign).await?, None);
    }
    Ok(())
}

#[tokio::test]
async fn bridge_ready_waits_for_a_session_row_lock() -> Result<()> {
    let world = World::open().await?;
    let mut locker = world.pool.get().await?;
    let held = locker.transaction().await?;
    let blocker: i32 = held
        .query_one(
            "SELECT pg_backend_pid() FROM sessions WHERE id = $1 FOR NO KEY UPDATE",
            &[&world.own],
        )
        .await?
        .get(0);
    let observer = world.pool.get().await?;
    let waiting = async {
        loop {
            let blocked: bool = observer
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                     WHERE datname = current_database() AND $1 = ANY(pg_blocking_pids(pid)))",
                    &[&blocker],
                )
                .await?
                .get(0);
            if blocked {
                return Ok::<(), anyhow::Error>(());
            }
            tokio::task::yield_now().await;
        }
    };
    let ready = world.send_agent(Method::POST, READY, world.own, json!({}));
    tokio::pin!(ready);
    tokio::select! {
        response = &mut ready => anyhow::bail!("ready answered {} before the session lock was released", response?.status()),
        observed = tokio::time::timeout(Duration::from_secs(3), waiting) => {
            observed.context("readiness did not wait for the session lock")??;
        }
    }
    drop(observer);
    assert_eq!(world.ready(world.own).await?, None);
    held.rollback().await?;
    let response = tokio::time::timeout(Duration::from_secs(3), ready).await??;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(world.ready(world.own).await?, Some(true));
    assert_eq!(world.ready(world.foreign).await?, None);
    Ok(())
}

#[tokio::test]
async fn managed_bridge_ready_marks_the_successor_after_clear() -> Result<()> {
    let world = World::open().await?;
    let (run, successor) = world.managed_run(false, true).await?;
    let successor = successor.context("fixture successor")?;
    world
        .pool
        .get()
        .await?
        .execute(
            "UPDATE sessions SET status = 'expired' WHERE id = $1",
            &[&world.own],
        )
        .await?;
    let response = world.send_managed_ready(run).await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        json_body(response).await?,
        json!({"success": true, "session_id": successor})
    );
    assert_eq!(world.ready(successor).await?, Some(true));
    assert_eq!(world.ready(world.own).await?, None);
    Ok(())
}

#[tokio::test]
async fn managed_bridge_ready_refuses_a_foreign_run_without_writing() -> Result<()> {
    let world = World::open().await?;
    let (run, successor) = world.managed_run(true, true).await?;
    let successor = successor.context("foreign fixture successor")?;
    let response = world.send_managed_ready(run).await?;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(world.ready(successor).await?, None);
    assert_eq!(world.ready(world.own).await?, None);
    assert_eq!(world.ready(world.foreign).await?, None);
    Ok(())
}

#[tokio::test]
async fn managed_bridge_ready_without_a_successor_marks_the_bound_session() -> Result<()> {
    let world = World::open().await?;
    let (run, _) = world.managed_run(false, false).await?;
    let response = world.send_managed_ready(run).await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        json_body(response).await?,
        json!({"success": true, "session_id": world.own})
    );
    assert_eq!(world.ready(world.own).await?, Some(true));
    assert_eq!(world.ready(world.foreign).await?, None);
    Ok(())
}

#[tokio::test]
async fn managed_bridge_ready_refuses_a_finished_run_without_writing() -> Result<()> {
    let world = World::open().await?;
    let (run, successor) = world.managed_run(false, true).await?;
    let successor = successor.context("finished run fixture successor")?;
    world
        .pool
        .get()
        .await?
        .execute(
            "UPDATE agent_runs SET status = 'completed', completed_at = now() WHERE id = $1",
            &[&run],
        )
        .await?;
    let response = world.send_managed_ready(run).await?;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(world.ready(successor).await?, None);
    assert_eq!(world.ready(world.own).await?, None);
    Ok(())
}

#[tokio::test]
async fn managed_bridge_ready_refuses_a_run_on_another_machine() -> Result<()> {
    let world = World::open().await?;
    let (run, successor) = world.managed_run(false, true).await?;
    let successor = successor.context("foreign machine fixture successor")?;
    let machine = Uuid::new_v4();
    let client = world.pool.get().await?;
    client
        .execute(
            "INSERT INTO machines (id, owner_user_id)
             SELECT $1, owner_user_id FROM machines WHERE id = $2",
            &[&machine, &world.machine],
        )
        .await?;
    client
        .execute(
            "UPDATE agent_runs SET machine_id = $1 WHERE id = $2",
            &[&machine, &run],
        )
        .await?;
    client
        .execute(
            "UPDATE sessions SET machine_id = $1 WHERE id = $2",
            &[&machine, &successor],
        )
        .await?;
    drop(client);
    let response = world.send_managed_ready(run).await?;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(world.ready(successor).await?, None);
    assert_eq!(world.ready(world.own).await?, None);
    Ok(())
}

#[tokio::test]
async fn managed_bridge_ready_keeps_bound_session_if_child_omits_run() -> Result<()> {
    let world = World::open().await?;
    let (run, successor) = world.managed_run(false, true).await?;
    let successor = successor.context("fixture child without a backlink")?;
    world
        .pool
        .get()
        .await?
        .execute(
            "UPDATE sessions SET agent_run_id = NULL WHERE id = $1",
            &[&successor],
        )
        .await?;
    let response = world.send_managed_ready(run).await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        json_body(response).await?,
        json!({"success": true, "session_id": world.own})
    );
    assert_eq!(world.ready(world.own).await?, Some(true));
    assert_eq!(world.ready(successor).await?, None);
    Ok(())
}

#[tokio::test]
async fn bridge_ready_refuses_lost_or_replaced_lease_without_writing() -> Result<()> {
    let mut observed = Vec::new();
    for replaced in [false, true] {
        let world = World::open().await?;
        if replaced {
            crate::ag4_checkouts_fence::rotate(&world.lease_owner).await?;
        } else {
            world.pool.revoke_fence();
        }
        let response = world
            .send_agent(Method::POST, READY, world.own, json!({}))
            .await?;
        let status = response.status();
        observed.push((replaced, status, json_body(response).await?));
        assert_eq!(world.ready(world.own).await?, None);
    }
    let unavailable = json!({"detail": "Bridge ready write unavailable"});
    assert_eq!(
        observed,
        [
            (false, StatusCode::SERVICE_UNAVAILABLE, unavailable.clone()),
            (true, StatusCode::SERVICE_UNAVAILABLE, unavailable),
        ]
    );
    Ok(())
}
