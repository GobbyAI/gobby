//! Exercise the bridge claims through the production front door and its write fence.

use std::time::Duration;

use gobby_core::admission::AgentClaims;
use gobby_core::api_key_format;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::FrontDoor;
use gobby_daemon::front_door::admission::agent::{AgentAuthority, AuthorityUnavailable};
use gobby_daemon::front_door::admission::browser::{
    BrowserTestingOwner, BrowserTestingRegistry, CapabilityLiveness,
};
use gobby_daemon::front_door::admission::cookie::{SessionCookieVerifier, token_hash};
use gobby_daemon::front_door::auth::{KeyIdentity, KeyResolver, ResolveFuture};
use gobby_test_support::credentials::{
    AgentTokenClaims, mint_agent_token, write_capability_signing_key,
};
use gobby_test_support::database::RunDatabase;
use uuid::Uuid;

use super::{
    Arc, AuthState, BRIDGE, BTreeMap, Body, Context, FAMILIES, Map, Method, READY, Request, Result,
    RouteBackend, RouteTable, StatusCode, TIMEOUTS, Value, json, json_body, published, state_with,
};

const SIGNING_KEY: [u8; 32] = [63; 32];
const READY_VARIABLE: &str = "_mcp_proxy_ready";
const WRAPPER: &str = "x-gobby-mcp-wrapper-protocol-version";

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

struct LiveSession(String);

impl AgentAuthority for LiveSession {
    fn is_live<'a>(
        &'a self,
        claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async { Ok(claims.session_id == self.0) })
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
    agent: String,
    key: String,
    cookie: String,
    confined: String,
    _home: tempfile::TempDir,
    _database: RunDatabase,
}

impl World {
    async fn open() -> Result<Self> {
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
        let authority = Arc::new(LiveSession(own_id.clone()));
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
        let state = state_with(published(Map::new()), auth, Some(Arc::clone(&pool)))?
            .with_credential_home(home.path().to_owned())
            .with_agent_authority(authority.clone())
            .with_session_cookies(Arc::new(SessionCookieVerifier::new(Arc::clone(&pool))))
            .with_browser_testing(BrowserTestingOwner::Native, browser, authority);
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
            agent: format!("Bearer {agent}"),
            key: format!("Bearer {}", api_key_format::generate()),
            cookie: format!("gobby_session={session_cookie}"),
            confined: format!("gobby_session={confined}"),
            _home: home,
            _database: database,
        })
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
    let auth = [("authorization", world.agent.as_str())];
    let rejected = world
        .send(
            Method::POST,
            READY,
            &[auth[0], ("x-gobby-session-id", &world.foreign.to_string())],
            json!({}),
        )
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
    let auth = [("authorization", world.agent.as_str())];
    let timeouts = world
        .send(Method::GET, TIMEOUTS, &auth, Value::Null)
        .await?;
    let ready = world
        .send(
            Method::POST,
            READY,
            &auth,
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
            .send(
                Method::POST,
                READY,
                &[("authorization", &world.agent)],
                json!({}),
            )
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
