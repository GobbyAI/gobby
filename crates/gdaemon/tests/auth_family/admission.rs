//! Lock waits in the admission of an agent bearer and of a `gobby_session` cookie, and in the
//! hub's lookups of an API key and of a project.
//!
//! Python's gate runs `AuthService.authenticate` on the database executor with no deadline
//! (`src/gobby/servers/middleware/auth.py:106-115`, `src/gobby/app_context.py:173-177`), and so
//! does the websocket bridge (`src/gobby/servers/websocket/native_bridge.py:174`). The hub
//! bounds a statement only under an active operation deadline
//! (`src/gobby/storage/hub/postgres_pool.py:405-425`), which neither opens. So an admission read
//! that waits for a lock waits as long as the lock is held, then answers what it answers with no
//! lock held.
//!
//! The requests go through `attach`, the front door's one entry to admission, with the hub's
//! agent authority and cookie verifier. The API key and project lookups go through the node
//! endpoint's authority, with the key resolver the front door also uses. Key lookup has a
//! control database deadline. Key usage is recorded independently of admission. Each test
//! runs on its own migrated run database on the isolated test hub.

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use gobby_core::admission::{
    Admission, AgentClaims, ApiKeyIdentity, AuthorityUnavailable, Caller, NodeAdmissionAuthority,
    Refusal,
};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::front_door::FrontDoorState;
use gobby_daemon::front_door::admission::agent::HubAgentAuthority;
use gobby_daemon::front_door::admission::attach;
use gobby_daemon::front_door::admission::browser::BrowserTesting;
use gobby_daemon::front_door::admission::cookie::SessionCookieVerifier;
use gobby_daemon::front_door::auth::{AuthState, PostgresKeyResolver};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::nodes::admission_api::HubNodeAdmission;
#[cfg(unix)]
use gobby_test_support::credentials::write_capability_signing_key;
use gobby_test_support::credentials::{AgentTokenClaims, mint_agent_token};
use tempfile::TempDir;
use tokio::runtime::Runtime;

use super::liveness::PrincipalGuard;
use super::sessions::waiting_an_hour;
use super::sign_in_mint::{
    COOKIE_TOKEN, COOKIE_USER, ENDED_SESSION, EXPIRED_COOKIE_TOKEN, Fixture, LOCAL_MACHINE,
    LOCAL_USER, MANAGED_MACHINE, PROJECT, RUN, SESSION, SIGNING_KEY, runtime, sha256_hex,
};

/// A protected route an agent may call without binding its identity headers.
const ROUTE: &str = "/api/providers/models";

const SESSIONS: &str = "LOCK TABLE sessions IN ACCESS EXCLUSIVE MODE";
const AGENT_RUNS: &str = "LOCK TABLE agent_runs IN ACCESS EXCLUSIVE MODE";
const PRINCIPALS: &str = "LOCK TABLE gobby_agent_auth.principal_bindings IN ACCESS EXCLUSIVE MODE";
const COOKIES: &str = "LOCK TABLE auth_sessions IN ACCESS EXCLUSIVE MODE";
/// Leaves the lookup of an expired row free to read it, so only its delete waits.
const EXPIRED_COOKIES: &str = "SELECT id FROM auth_sessions WHERE expires_at < now() FOR UPDATE";
const API_KEYS: &str = "LOCK TABLE api_keys IN ACCESS EXCLUSIVE MODE";
/// Leaves the lookup of a key free to read its row, so only the record of its use waits.
const API_KEY_ROWS: &str = "SELECT id FROM api_keys FOR UPDATE";
const PROJECTS: &str = "LOCK TABLE projects IN ACCESS EXCLUSIVE MODE";

const API_KEY: &str = "admission-test-key";

/// The front door's admission and the hub's node admission over one run database. Fields drop
/// in order, the database last.
struct Doors {
    state: FrontDoorState,
    node: HubNodeAdmission,
    runtime: Runtime,
    _home: TempDir,
    fx: Fixture,
}

impl Doors {
    /// `None` after a skip line when `DATABASE_URL` is unset.
    fn open() -> Option<Self> {
        let fx = Fixture::open()?;
        let runtime = runtime();
        let pool = Arc::new(runtime.block_on(async {
            Pool::build(
                fx.run.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-auth-admission-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )
            .expect("a run database pool")
        }));
        let home = tempfile::tempdir().expect("a Gobby home");
        #[cfg(unix)]
        write_capability_signing_key(home.path(), &SIGNING_KEY).expect("write the signing key");
        let auth = AuthState::new("admission-test-secret".to_owned(), None, PathBuf::new())
            .expect("auth state");
        // Nothing here reaches the backend.
        let backend = "127.0.0.1:9".parse().expect("an unused address");
        let state = FrontDoorState::new(backend, BackendState::Down, Arc::new(auth))
            .with_credential_home(home.path().to_path_buf())
            .with_session_cookies(Arc::new(SessionCookieVerifier::new(Arc::clone(&pool))))
            .with_agent_authority(Arc::new(HubAgentAuthority::new(Arc::clone(&pool))));
        let keys = Arc::new(PostgresKeyResolver::new(Arc::clone(&pool)));
        Some(Self {
            state,
            node: HubNodeAdmission::new(Some(keys), pool, BrowserTesting::Python),
            runtime,
            _home: home,
            fx,
        })
    }

    fn on<T>(&self, future: impl Future<Output = T>) -> T {
        self.runtime.block_on(future)
    }

    /// What the front door attaches for a request with `headers`.
    async fn admission(&self, headers: &[(&str, &str)]) -> Admission {
        let mut request = headers
            .iter()
            .fold(Request::get(ROUTE), |request, (name, value)| {
                request.header(*name, *value)
            })
            .body(Body::empty())
            .expect("a request");
        attach(&self.state, &mut request).await;
        request
            .extensions()
            .get::<Admission>()
            .expect("the front door attaches an admission")
            .clone()
    }

    /// The admission of the agent `claims` name, with `headers` beside its bearer, that waited
    /// for `lock`. The same request is admitted with no lock held first.
    #[cfg(unix)]
    fn agent_admission_after(
        &self,
        claims: &AgentClaims,
        headers: &[(&str, &str)],
        lock: &'static str,
    ) -> Admission {
        let bearer = format!("Bearer {}", token(claims));
        let mut all = vec![("authorization", bearer.as_str())];
        all.extend_from_slice(headers);
        assert_eq!(
            self.on(self.admission(&all)),
            admitted(claims),
            "no lock held"
        );
        self.on(waiting_an_hour(
            self.fx.run.url(),
            lock,
            self.admission(&all),
        ))
    }

    /// What the node endpoint's authority reads for the cookie `token`.
    async fn node_user(&self, token: &str) -> Result<Option<String>, AuthorityUnavailable> {
        self.node.class_a_session(&sha256_hex(token)).await
    }

    /// Plant the live key [`API_KEY`], which nothing has used yet.
    fn plant_key(&mut self) {
        self.fx
            .client
            .execute(
                "INSERT INTO api_keys (id, user_id, machine_id, key_hash, key_hint, label) \
                 VALUES (gen_random_uuid(), $1::text::uuid, $2::text::uuid, $3, 'abcd', 'fixture')",
                &[&LOCAL_USER, &LOCAL_MACHINE, &sha256_hex(API_KEY)],
            )
            .expect("plant an API key");
    }

    /// Whether the planted key's use is recorded.
    fn key_used(&mut self) -> bool {
        self.fx
            .client
            .query_one("SELECT last_used_at IS NOT NULL FROM api_keys", &[])
            .expect("read the key's last use")
            .get(0)
    }

    fn wait_for_key_use(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !self.key_used() {
            assert!(Instant::now() < deadline, "the key use was not recorded");
            self.on(async { tokio::time::sleep(Duration::from_millis(5)).await });
        }
    }

    /// What the node endpoint's authority reads for [`API_KEY`].
    async fn node_key(&self) -> Result<Option<ApiKeyIdentity>, AuthorityUnavailable> {
        self.node.resolve_api_key(&sha256_hex(API_KEY)).await
    }
}

/// Whose key [`Doors::plant_key`] plants.
fn key_owner() -> ApiKeyIdentity {
    ApiKeyIdentity {
        user_id: LOCAL_USER.to_owned(),
        machine_id: LOCAL_MACHINE.to_owned(),
    }
}

/// The claims of a live token of `kind` for `session`, owned by `run` or `execution`.
fn claims(kind: &str, session: &str, run: Option<&str>, execution: Option<&str>) -> AgentClaims {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is after the epoch");
    let iat = i64::try_from(now.as_secs()).expect("the clock fits in an i64");
    AgentClaims {
        kind: kind.to_owned(),
        session_id: session.to_owned(),
        project_id: PROJECT.to_owned(),
        machine_id: MANAGED_MACHINE.to_owned(),
        agent_run_id: run.map(str::to_owned),
        managed_execution_id: execution.map(str::to_owned),
        iat,
        exp: iat + 3600,
    }
}

fn token(claims: &AgentClaims) -> String {
    mint_agent_token(
        &SIGNING_KEY,
        &AgentTokenClaims {
            session_id: &claims.session_id,
            project_id: &claims.project_id,
            machine_id: &claims.machine_id,
            iat: claims.iat,
            exp: claims.exp,
            agent_run_id: claims.agent_run_id.as_deref(),
            managed_execution_id: claims.managed_execution_id.as_deref(),
            kind: Some(&claims.kind),
        },
    )
}

fn admitted(claims: &AgentClaims) -> Admission {
    Admission::Admitted(Caller::Agent(claims.clone()))
}

fn cookie(token: &str) -> String {
    format!("gobby_session={token}")
}

fn session_invalid() -> Admission {
    Admission::Rejected(Refusal::new(
        StatusCode::UNAUTHORIZED,
        Some("session_invalid"),
    ))
}

/// `_session_is_live` (`src/gobby/servers/auth_service.py:694-704`) is a plain `fetchone`.
#[cfg(unix)]
#[test]
fn a_session_tokens_liveness_waits_for_its_lock() {
    let Some(doors) = Doors::open() else {
        return;
    };
    let claims = claims("session", SESSION, None, None);
    assert_eq!(
        doors.agent_admission_after(&claims, &[], SESSIONS),
        admitted(&claims)
    );
}

/// `_agent_run_is_live` (`src/gobby/servers/auth_service.py:706-721`) is a plain `fetchone`. The
/// token's session has ended, so only its run admits it.
#[cfg(unix)]
#[test]
fn a_run_tokens_liveness_waits_for_its_lock() {
    let Some(doors) = Doors::open() else {
        return;
    };
    let claims = claims("agent_run", ENDED_SESSION, Some(RUN), None);
    assert_eq!(
        doors.agent_admission_after(&claims, &[], AGENT_RUNS),
        admitted(&claims)
    );
}

/// `_managed_capability_is_live` reads `managed_execution_is_login_capable` with a plain
/// `fetchone` (`src/gobby/servers/auth_service.py:681-692`). The function reads
/// `principal_bindings`.
#[cfg(unix)]
#[test]
fn an_execution_tokens_liveness_waits_for_its_lock() {
    let Some(mut doors) = Doors::open() else {
        return;
    };
    // A fresh execution id per run, so its login role never collides with a leftover.
    let execution_id = uuid::Uuid::new_v4().to_string();
    let password = format!("gobby-admission-test-{}", uuid::Uuid::new_v4().simple());
    doors
        .fx
        .client
        .query_one(
            "SELECT role_name FROM gobby_agent_auth.issue_tool_principal( \
                 $1::text::uuid, $2::text::uuid, $3::text::uuid, \
                 clock_timestamp() + INTERVAL '10 minutes', $4)",
            &[&execution_id, &SESSION, &MANAGED_MACHINE, &password],
        )
        .expect("issue the managed execution's principal");
    let _guard = PrincipalGuard {
        client: connect_readwrite_without_grant(doors.fx.run.url()).expect("a cleanup connection"),
        execution_id: execution_id.clone(),
    };
    let claims = claims("tool_chat", SESSION, None, Some(&execution_id));
    assert_eq!(
        doors.agent_admission_after(&claims, &[], PRINCIPALS),
        admitted(&claims)
    );
}

/// `_resolve_agent_session_ref` (`src/gobby/servers/auth_service.py:723-729`) resolves the
/// session header with plain reads. The caller is a run's, whose liveness does not read
/// `sessions`, so only the reference waits.
#[cfg(unix)]
#[test]
fn a_session_reference_waits_for_its_lock() {
    let Some(doors) = Doors::open() else {
        return;
    };
    let claims = claims("agent_run", SESSION, Some(RUN), None);
    assert_eq!(
        doors.agent_admission_after(&claims, &[("x-gobby-session-id", "#1")], SESSIONS),
        admitted(&claims)
    );
}

/// `validate_session`'s lookup (`src/gobby/storage/auth.py:60-63`) is a plain `fetchone`.
#[test]
fn a_cookies_lookup_waits_for_its_lock() {
    let Some(mut doors) = Doors::open() else {
        return;
    };
    doors.fx.plant_cookie(COOKIE_TOKEN, 3600.0);
    let cookie = cookie(COOKIE_TOKEN);
    let headers = [("cookie", cookie.as_str())];
    let admitted = Admission::Admitted(Caller::Browser {
        user_id: COOKIE_USER.to_owned(),
    });
    assert_eq!(
        doors.on(doors.admission(&headers)),
        admitted,
        "no lock held"
    );
    assert_eq!(
        doors.on(waiting_an_hour(
            doors.fx.run.url(),
            COOKIES,
            doors.admission(&headers)
        )),
        admitted,
        "after the lookup waited"
    );
}

/// `validate_session` deletes an expired row with a plain `execute`
/// (`src/gobby/storage/auth.py:67-70`, `:86-91`) and only then refuses its token.
#[test]
fn an_expired_cookies_delete_waits_for_its_lock() {
    let Some(mut doors) = Doors::open() else {
        return;
    };
    let cookie = cookie(EXPIRED_COOKIE_TOKEN);
    let headers = [("cookie", cookie.as_str())];
    doors.fx.plant_cookie(EXPIRED_COOKIE_TOKEN, -60.0);
    assert_eq!(
        doors.on(doors.admission(&headers)),
        session_invalid(),
        "no lock held"
    );
    assert!(doors.fx.cookies().is_empty(), "deleted with no lock held");

    doors.fx.plant_cookie(EXPIRED_COOKIE_TOKEN, -60.0);
    assert_eq!(
        doors.on(waiting_an_hour(
            doors.fx.run.url(),
            EXPIRED_COOKIES,
            doors.admission(&headers)
        )),
        session_invalid(),
        "after the delete waited"
    );
    assert!(doors.fx.cookies().is_empty(), "deleted after the wait");
}

/// The node endpoint's authority looks a class A session up through the same verifier, so its
/// lookup waits as the front door's does. Python has no such route.
#[test]
fn a_node_questions_cookie_lookup_waits_for_its_lock() {
    let Some(mut doors) = Doors::open() else {
        return;
    };
    doors.fx.plant_cookie(COOKIE_TOKEN, 3600.0);
    let user = Ok(Some(COOKIE_USER.to_owned()));
    assert_eq!(
        doors.on(doors.node_user(COOKIE_TOKEN)),
        user,
        "no lock held"
    );
    assert_eq!(
        doors.on(waiting_an_hour(
            doors.fx.run.url(),
            COOKIES,
            doors.node_user(COOKIE_TOKEN)
        )),
        user,
        "after the lookup waited"
    );
}

/// The node endpoint's authority deletes an expired row through the same verifier, so its
/// delete waits as the front door's does.
#[test]
fn a_node_questions_expired_cookie_delete_waits_for_its_lock() {
    let Some(mut doors) = Doors::open() else {
        return;
    };
    doors.fx.plant_cookie(EXPIRED_COOKIE_TOKEN, -60.0);
    assert_eq!(
        doors.on(doors.node_user(EXPIRED_COOKIE_TOKEN)),
        Ok(None),
        "no lock held"
    );
    assert!(doors.fx.cookies().is_empty(), "deleted with no lock held");

    doors.fx.plant_cookie(EXPIRED_COOKIE_TOKEN, -60.0);
    assert_eq!(
        doors.on(waiting_an_hour(
            doors.fx.run.url(),
            EXPIRED_COOKIES,
            doors.node_user(EXPIRED_COOKIE_TOKEN)
        )),
        Ok(None),
        "after the delete waited"
    );
    assert!(doors.fx.cookies().is_empty(), "deleted after the wait");
}

#[test]
fn a_locked_api_key_lookup_reports_unavailable_at_its_deadline() {
    let Some(mut doors) = Doors::open() else {
        return;
    };
    doors.plant_key();
    let owner = Ok(Some(key_owner()));
    assert_eq!(doors.on(doors.node_key()), owner, "no lock held");
    doors.wait_for_key_use();

    let mut holder = connect_readwrite_without_grant(doors.fx.run.url()).expect("lock holder");
    let mut lock = holder.transaction().expect("begin");
    lock.batch_execute(API_KEYS).expect("hold the lookup lock");
    let elapsed = Instant::now();
    let result = doors.on(async {
        tokio::time::timeout(Duration::from_secs(5), doors.node_key())
            .await
            .expect("lookup ends within the test bound with the lock still held")
    });
    assert_eq!(result, Err(AuthorityUnavailable));
    assert!(elapsed.elapsed() >= Duration::from_secs(2));

    lock.commit().expect("release the lookup lock");
    assert_eq!(
        doors.on(doors.node_key()),
        owner,
        "after the lock is released"
    );
}

#[test]
fn a_usage_row_lock_does_not_delay_admission_and_the_use_is_recorded_on_release() {
    let Some(mut doors) = Doors::open() else {
        return;
    };
    doors.plant_key();
    let mut holder = connect_readwrite_without_grant(doors.fx.run.url()).expect("lock holder");
    let mut lock = holder.transaction().expect("begin");
    lock.batch_execute(API_KEY_ROWS)
        .expect("hold the usage row lock");
    let result = doors.on(async {
        tokio::time::timeout(Duration::from_secs(1), doors.node_key())
            .await
            .expect("lookup answers while the usage row stays locked")
    });
    assert_eq!(result, Ok(Some(key_owner())));
    assert!(
        !doors.key_used(),
        "the usage update cannot commit under the lock"
    );

    lock.commit().expect("release the usage row lock");
    doors.wait_for_key_use();
}

/// The node endpoint's authority reads whether a project is live with one statement.
#[test]
fn a_projects_lookup_waits_for_its_lock() {
    let Some(doors) = Doors::open() else {
        return;
    };
    assert_eq!(
        doors.on(doors.node.project_live(PROJECT)),
        Ok(true),
        "no lock held"
    );
    assert_eq!(
        doors.on(waiting_an_hour(
            doors.fx.run.url(),
            PROJECTS,
            doors.node.project_live(PROJECT)
        )),
        Ok(true),
        "after the lookup waited"
    );
}
