//! The auth route family through the real front door: which of Python's nine `/api/auth/` routes
//! (`src/gobby/servers/routes/auth.py:133-200`, `src/gobby/servers/routes/api_keys.py:116-187`,
//! `src/gobby/servers/routes/browser_sign_in.py:116-245`) it claims, what it answers with and
//! without a hub database, and what it does with a class B `gobby_session` cookie.
//!
//! Every request goes through `FrontDoor::handle`, so the claim phases, authentication, the class
//! B step and the family run as they do in the daemon. The family starts as the daemon starts it,
//! from the process's family context. The backend the front door proxies to records each request
//! it is sent, so a request Python would have to answer is seen, never mistaken for a native one.
//!
//! `AuthMiddleware` (`src/gobby/servers/middleware/auth.py:76-201`) and `AuthService.authenticate`
//! (`src/gobby/servers/auth_service.py:296-322`) decide a class B cookie. The answers with no hub
//! database were read from the real Python app served with `services.database` set to `None`.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderValue, Method, Request, Response};
use bytes::Bytes;
use gobby_core::admission::{AgentClaims, ObjectScope};
use gobby_core::api_key_format;
use gobby_core::bootstrap::{RouteBackend, read_hub_database_bootstrap_file};
use gobby_core::family::lifecycle::start_families;
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, config_channel,
};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::{
    BoxFut, Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim, RouteFamily,
};
use gobby_daemon::auth_family::AuthFamily;
use gobby_daemon::auth_family::liveness::HubCapabilityLiveness;
use gobby_daemon::auth_family::password::{DIGEST_LEN, PasswordKdf};
use gobby_daemon::family_start::FAMILY_STOP_BUDGET;
use gobby_daemon::front_door::admission::agent::{AuthorityUnavailable, HubAgentAuthority};
use gobby_daemon::front_door::admission::browser::{
    BrowserTestingOwner, BrowserTestingRegistry, CapabilityLiveness,
};
use gobby_daemon::front_door::admission::cookie::SessionCookieVerifier;
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::registry::{FAMILIES, activation_plan};
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
#[cfg(unix)]
use gobby_test_support::credentials::write_capability_signing_key;
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::service::service_fn;
use serde_json::{Map, Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::runtime::Runtime;

use super::login::{stand_in_digest, stand_in_hash};
use super::sign_in_consume::{INVALID_LINK, session_token};
#[cfg(unix)]
use super::sign_in_mint::write_break_glass;
use super::sign_in_mint::{
    Answer, BREAK_GLASS, Fixture, INTERNAL_ERROR_BODY, LISTENER, LOCAL_MACHINE, LOCAL_USER,
    LOOPBACK_ORIGIN, MANAGED_MACHINE, MANAGED_USER, NO_DATABASE_BODY, NO_PRINCIPAL, Outcome,
    PROJECT, RUN, SESSION, SIGNING_KEY, STAMP_KEY, TestClock, outcome, plain_answer, refused,
    run_token, runtime, sha256_hex,
};
use crate::common;

const PEER: &str = "127.0.0.1:4100";
const FRONT_DOOR_SECRET: &str = "auth-family-front-door-secret";
/// The key the front door resolves to [`LOCAL_USER`] on [`LOCAL_MACHINE`].
const API_KEY_SEED: [u8; 32] = [0x3d; 32];
/// The web UI's development origin, which Python's default CORS policy allows.
const UI_ORIGIN: &str = "http://localhost:5173";
/// A class B cookie value as the front door tells one, minted by no registry here.
const FOREIGN_CLASS_B: &str = "browser-testing.e30.00";

const KEY_PATH: &str = "/api/auth/keys/59f00000-0000-4000-8000-000000000001";
/// The nine routes, by method and path.
const ROWS: [(&str, &str); 9] = [
    ("POST", "/api/auth/login"),
    ("GET", "/api/auth/status"),
    ("POST", "/api/auth/logout"),
    ("GET", "/api/auth/keys"),
    ("POST", "/api/auth/keys"),
    ("DELETE", KEY_PATH),
    ("POST", "/api/auth/keys/bootstrap"),
    ("POST", "/api/auth/sign-in-link"),
    ("GET", "/api/auth/sign-in"),
];
/// The routes whose sessions belong to whoever owns class B cookies.
const SIGN_IN_PAIR: [(&str, &str); 2] = [
    ("POST", "/api/auth/sign-in-link"),
    ("GET", "/api/auth/sign-in"),
];

/// The email the fixture gives [`LOCAL_USER`].
const LOCAL_EMAIL: &str = "sign-in-local@example.test";
const PASSWORD: &str = "fixture-password";
/// An email `normalize_user_email` refuses (`src/gobby/identity.py:40-47`).
const REFUSED_EMAIL: &str = "not-an-email";

const FALSE_BODY: &str = r#"{"authenticated":false}"#;
const TRUE_BODY: &str = r#"{"authenticated":true}"#;
/// Login's and bootstrap's 401 (`src/gobby/servers/routes/auth.py:149-152`).
const INVALID_CREDENTIALS_BODY: &str = r#"{"ok":false,"error":"Invalid email or password"}"#;
/// `AuthMiddleware`'s 401 for a class B cookie with no live session
/// (`src/gobby/servers/middleware/auth.py:57-65`, `:183-197`).
const SESSION_INVALID_BODY: &str = r#"{"error":"Authentication required. CLI clients need an API key in bootstrap.yaml and gdaemon (run 'gobby auth login'). Browsers: log in.","code":"session_invalid"}"#;
/// Its 403 for a live one on a route `browser_route_allowed` does not name
/// (`src/gobby/servers/browser_sessions.py:81-87`).
const AUTHORITY_REFUSED_BODY: &str =
    r#"{"error":"Request rejected","code":"browser_authority_refused"}"#;

/// The sha256 stand-in for Argon2id that `login`'s fixture hashes are made with.
#[derive(Clone)]
struct StandInKdf;

impl PasswordKdf for StandInKdf {
    fn derive(&self, password: &[u8], salt: &[u8]) -> [u8; DIGEST_LEN] {
        stand_in_digest(password, salt)
    }
}

/// Resolves the one API key to this machine's owner.
struct OneKey;

impl KeyResolver for OneKey {
    fn resolve<'a>(&'a self, key_hash: &'a str) -> ResolveFuture<'a> {
        let known = key_hash == api_key_format::hash(&api_key());
        Box::pin(async move {
            Ok(known.then(|| KeyIdentity {
                user_id: LOCAL_USER.to_owned(),
                machine_id: LOCAL_MACHINE.to_owned(),
                key_id: STAMP_KEY.to_owned(),
            }))
        })
    }
}

fn api_key() -> String {
    api_key_format::encode(&API_KEY_SEED)
}

/// With no hub database Python's liveness read fails, so nothing is live
/// (`src/gobby/servers/auth_service.py:674-721`).
struct NothingLive;

impl CapabilityLiveness for NothingLive {
    fn try_is_live<'a>(
        &'a self,
        _claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async { Ok(false) })
    }
}

/// Another family that serves status and logout, after the auth family where both claim them.
struct LaterClaimant;

static LATER_CLAIMS: [RouteClaim; 2] = [
    later_claim(Method::GET, "/api/auth/status"),
    later_claim(Method::POST, "/api/auth/logout"),
];

const fn later_claim(method: Method, path: &'static str) -> RouteClaim {
    RouteClaim {
        method: Some(method),
        path: PathMatch::Exact(path),
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    }
}

impl RouteFamily<FrontDoorState> for LaterClaimant {
    fn name(&self) -> &'static str {
        "auth_later"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    fn router(&self) -> Router<FrontDoorState> {
        Router::new()
    }

    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Native
    }

    fn route_claims(&self) -> &'static [RouteClaim] {
        &LATER_CLAIMS
    }

    fn serve_claim<'a>(
        &'a self,
        _state: &'a FrontDoorState,
        _peer: SocketAddr,
        _request: Request<Body>,
    ) -> BoxFut<'a, Result<Request<Body>, Response<Body>>> {
        Box::pin(async { Err(Response::new(Body::from("served natively"))) })
    }

    fn start_rank(&self) -> u8 {
        1
    }
}

/// Gives a request one kind of credential.
type WithCredential = fn(Call) -> Call;

/// One request to the front door, from a loopback peer to this listener.
struct Call {
    method: Method,
    target: String,
    headers: Vec<(&'static str, String)>,
    body: String,
}

impl Call {
    fn new(method: &str, target: &str) -> Self {
        Self {
            method: method.parse().expect("a method"),
            target: target.to_owned(),
            headers: vec![("host", LISTENER.to_owned())],
            body: String::new(),
        }
    }

    fn header(mut self, name: &'static str, value: &str) -> Self {
        self.headers.push((name, value.to_owned()));
        self
    }

    fn cookie(self, token: &str) -> Self {
        self.header("cookie", &format!("gobby_session={token}"))
    }

    fn api_key(self) -> Self {
        self.header("authorization", &format!("Bearer {}", api_key()))
    }

    /// A bearer that is neither an API key nor a capability.
    fn garbage_bearer(self) -> Self {
        self.header("authorization", "Bearer garbage")
    }

    fn break_glass(self) -> Self {
        self.header("x-gobby-break-glass", BREAK_GLASS)
    }

    /// The credential headers of a live managed run.
    fn managed_run(self) -> Self {
        self.header(
            "authorization",
            &format!("Bearer {}", run_token(RUN, MANAGED_MACHINE)),
        )
        .header("x-gobby-session-id", SESSION)
        .header("x-gobby-project-id", PROJECT)
        .header("x-gobby-agent-run-id", RUN)
    }

    fn json(self, body: &Value) -> Self {
        self.text(&body.to_string())
    }

    /// `body` as it stands, declared as JSON.
    fn text(mut self, body: &str) -> Self {
        self.body = body.to_owned();
        self.header("content-type", "application/json")
    }

    fn request(&self) -> Request<Body> {
        let mut request = Request::builder()
            .method(&self.method)
            .uri(&self.target)
            .body(Body::from(self.body.clone()))
            .expect("a request");
        for (name, value) in &self.headers {
            let value = HeaderValue::from_str(value).expect("a header value");
            request.headers_mut().append(*name, value);
        }
        request
    }
}

fn login(email: &str, password: &str) -> Call {
    Call::new("POST", "/api/auth/login").json(&json!({"email": email, "password": password}))
}

fn bootstrap(email: &str, password: &str) -> Call {
    Call::new("POST", "/api/auth/keys/bootstrap").json(&json!({
        "email": email,
        "password": password,
        "machine_id": LOCAL_MACHINE,
        "label": "bootstrapped",
    }))
}

fn status() -> Call {
    Call::new("GET", "/api/auth/status")
}

fn logout() -> Call {
    Call::new("POST", "/api/auth/logout")
}

fn sign_in_link() -> Call {
    Call::new("POST", "/api/auth/sign-in-link")
}

fn sign_in(token: &str) -> Call {
    Call::new("GET", &format!("/api/auth/sign-in?token={token}"))
}

/// What one request did: the family whose claim row it matches, its answer without `Vary`, `Date`
/// and `Content-Length`, and each request the backend was sent, with its cookies.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Served {
    claimed_by: Option<&'static str>,
    answer: Outcome,
    forwarded: Vec<String>,
}

/// `answer`, given by the auth family's route with nothing sent to Python.
fn native(answer: Outcome) -> Served {
    Served {
        claimed_by: Some("auth"),
        answer,
        forwarded: Vec::new(),
    }
}

/// The backend's answer to the one request `forwarded`, which the auth family claims and declines.
fn declined(forwarded: &str) -> Served {
    Served {
        claimed_by: Some("auth"),
        answer: python_answer(),
        forwarded: vec![forwarded.to_owned()],
    }
}

/// What the recording backend answers everything.
fn python_answer() -> Outcome {
    Outcome {
        status: 200,
        headers: Vec::new(),
        body: "python".to_owned(),
    }
}

/// Logout's 200 and the line that clears the cookie, with its date replaced
/// (`src/gobby/servers/routes/auth.py:190-192`).
fn logged_out() -> Outcome {
    let mut answer = plain_answer(200, r#"{"ok":true}"#);
    answer.headers.push((
        "set-cookie".to_owned(),
        r#"gobby_session=""; expires=@date; Max-Age=0; Path=/; SameSite=lax"#.to_owned(),
    ));
    answer
}

/// The shared limiter's 429 at the start of its lock (`src/gobby/servers/routes/auth.py:124-129`).
fn locked() -> Outcome {
    let mut answer = plain_answer(
        429,
        r#"{"ok":false,"error":"Too many failed login attempts"}"#,
    );
    answer
        .headers
        .push(("retry-after".to_owned(), "60".to_owned()));
    answer
}

impl Served {
    /// The JSON of a 200 the auth family answered itself.
    fn json(&self, label: &str) -> Value {
        assert_eq!(
            (
                self.claimed_by,
                self.answer.status,
                self.forwarded.as_slice()
            ),
            (Some("auth"), 200, [].as_slice()),
            "{label}: {:?}",
            self.answer
        );
        serde_json::from_str(&self.answer.body).expect("a JSON body")
    }

    /// The token of the session cookie this answer sets.
    fn cookie(&self, label: &str) -> String {
        self.answer
            .headers
            .iter()
            .find(|(name, _)| name == "set-cookie")
            .and_then(|(_, line)| line.strip_prefix("gobby_session=")?.split(';').next())
            .unwrap_or_else(|| panic!("{label}: no session cookie: {self:?}"))
            .to_owned()
    }
}

/// How a test's daemon is configured.
struct Setup<'a> {
    /// The hub database, or `None` for a daemon with none.
    hub: Option<&'a str>,
    owner: BrowserTestingOwner,
    /// The `front_door.routes` entry of the family; `None` leaves its default.
    backend: Option<RouteBackend>,
    bind_host: &'a str,
    /// Whether the door is the WebSocket port's, which serves upgrades alone.
    ws_listener: bool,
    /// Families beside the auth one.
    others: &'a [&'static dyn RouteFamily<FrontDoorState>],
}

impl<'a> Setup<'a> {
    /// The family native and class B cookies natively owned.
    fn native(hub: Option<&'a str>) -> Self {
        Self {
            hub,
            owner: BrowserTestingOwner::Native,
            backend: Some(RouteBackend::Native),
            bind_host: "127.0.0.1",
            ws_listener: false,
            others: &[],
        }
    }

    /// The family native while Python owns class B cookies, the compiled default.
    fn python_owned() -> Self {
        Self {
            owner: BrowserTestingOwner::Python,
            ..Self::native(None)
        }
    }
}

/// A front door over a started auth family and a recording backend.
struct Daemon {
    door: FrontDoor,
    table: RouteTable,
    registry: Arc<BrowserTestingRegistry>,
    context: Arc<FamilyContext>,
    forwarded: Arc<Mutex<Vec<String>>>,
    runtime: Runtime,
    _home: TempDir,
}

impl Daemon {
    fn new(setup: Setup<'_>) -> Self {
        let runtime = runtime();
        let home = tempfile::tempdir().expect("a Gobby home");
        #[cfg(unix)]
        {
            write_capability_signing_key(home.path(), &SIGNING_KEY).expect("write the signing key");
            write_break_glass(home.path());
        }
        std::fs::write(home.path().join("machine_id"), LOCAL_MACHINE).expect("write machine_id");
        let bootstrap_path = home.path().join("bootstrap.yaml");
        // Only a daemon with TLS may bind beyond loopback.
        std::fs::write(
            &bootstrap_path,
            format!(
                "daemon_port: 60887\nbind_host: {}\nfront_door:\n  tls:\n    mode: self-signed\n",
                setup.bind_host
            ),
        )
        .expect("write the bootstrap file");
        read_hub_database_bootstrap_file(&bootstrap_path).expect("a bootstrap file gdaemon reads");

        let pool = setup
            .hub
            .map(|url| runtime.block_on(async { Arc::new(pool_for(url)) }));
        let context = Arc::new(context(home.path().to_path_buf(), pool.clone()));
        let family: &'static AuthFamily<StandInKdf, TestClock> =
            Box::leak(Box::new(AuthFamily::with(StandInKdf, TestClock::new())));
        let mut families: Vec<&'static dyn RouteFamily<FrontDoorState>> = vec![family];
        families.extend(setup.others);
        let routes: BTreeMap<String, RouteBackend> = setup
            .backend
            .map(|backend| ("auth".to_owned(), backend))
            .into_iter()
            .collect();
        let report = runtime
            .block_on(start_families(
                &activation_plan(&families, &routes),
                &context,
                FAMILY_STOP_BUDGET,
            ))
            .expect("the families start");
        assert!(report.ordinary.is_empty(), "no family starts degraded");

        let (backend, forwarded) = runtime.block_on(recording_backend());
        let registry = Arc::new(BrowserTestingRegistry::new());
        let liveness: Arc<dyn CapabilityLiveness> = match &pool {
            Some(pool) => Arc::new(HubCapabilityLiveness::new(Arc::clone(pool))),
            None => Arc::new(NothingLive),
        };
        let auth = AuthState::new(
            FRONT_DOOR_SECRET.to_owned(),
            Some(Arc::new(OneKey)),
            bootstrap_path,
        )
        .expect("auth state");
        let mut state = FrontDoorState::new(backend, BackendState::Down, Arc::new(auth))
            .with_browser_testing(setup.owner, Arc::clone(&registry), liveness)
            .with_credential_home(home.path().to_path_buf());
        if let Some(pool) = &pool {
            state = state
                .with_session_cookies(Arc::new(SessionCookieVerifier::new(Arc::clone(pool))))
                .with_agent_authority(Arc::new(HubAgentAuthority::new(Arc::clone(pool))));
        }
        state.context = Arc::clone(&context);
        state.ws_listener = setup.ws_listener;
        let table = || RouteTable::new(&families, &routes, &state);
        let (lookup, served) = (table(), table());
        Self {
            door: FrontDoor::new(state, served),
            table: lookup,
            registry,
            context,
            forwarded,
            runtime,
            _home: home,
        }
    }

    fn send(&self, call: &Call) -> Served {
        self.send_over(call, false)
    }

    /// `call` over TLS when `https` is set.
    fn send_over(&self, call: &Call, https: bool) -> Served {
        let request = call.request();
        let claimed_by = self
            .table
            .claim_owner(&call.method, request.uri().path(), false);
        let peer: SocketAddr = PEER.parse().expect("the peer address");
        let mut answer = self
            .runtime
            .block_on(async { outcome(self.door.handle(request, peer, https).await).await });
        answer
            .headers
            .retain(|(name, _)| name != "vary" && name != "date");
        for (name, value) in &mut answer.headers {
            if name == "set-cookie"
                && let Some((before, rest)) = value.split_once("expires=")
                && let Some((_, after)) = rest.split_once(';')
            {
                *value = format!("{before}expires=@date;{after}");
            }
        }
        Served {
            claimed_by,
            answer,
            forwarded: std::mem::take(&mut *self.forwarded.lock().expect("the backend's record")),
        }
    }

    /// Who answers the preflight a browser sends before `method` on `path`.
    fn preflight(&self, method: &str, path: &str) -> &'static str {
        let served = self.send(
            &Call::new("OPTIONS", path)
                .header("origin", UI_ORIGIN)
                .header("access-control-request-method", method),
        );
        match (
            served.answer.status,
            served.answer.body.as_str(),
            served.forwarded.len(),
        ) {
            (200, "OK", 0) => "gdaemon",
            (200, "python", 1) => "python",
            _ => panic!("{method} {path}: {served:?}"),
        }
    }

    /// Publish `values` as the active configuration.
    fn publish(&self, values: &Value) {
        let epoch = ConfigEpoch {
            revision: self.context.config_epoch().revision + 1,
            active_values: Arc::new(values.as_object().expect("a map of values").clone()),
        };
        let published = self.runtime.block_on(
            self.context
                .config_publisher()
                .reload(|| async { Ok::<_, Infallible>(epoch) }),
        );
        assert_eq!(published, Ok(true), "the configuration is published");
    }

    /// A class B cookie of the live run, whose session this daemon's registry holds.
    fn live_class_b(&self) -> String {
        let token = self.registry.mint(MANAGED_USER, &run_claims());
        assert!(
            self.registry.get(&token).is_some(),
            "the registry holds the session"
        );
        token
    }

    /// Class B cookies whose sessions are gone: another process's and a revoked one.
    fn stale_class_b(&self) -> [(&'static str, String); 2] {
        let revoked = self.live_class_b();
        self.registry.revoke(&revoked);
        [
            (
                "another process's",
                BrowserTestingRegistry::new().mint(MANAGED_USER, &run_claims()),
            ),
            ("a revoked", revoked),
        ]
    }

    /// A sign-in link's token, minted by this daemon for `call`'s caller.
    fn link(&self, label: &str, call: &Call) -> String {
        let served = self.send(call);
        assert_eq!(
            (served.claimed_by, served.forwarded.as_slice()),
            (Some("auth"), [].as_slice()),
            "{label}"
        );
        Answer(served.answer).token(label, LOOPBACK_ORIGIN)
    }
}

/// The claims of a capability on the fixture's live run.
fn run_claims() -> AgentClaims {
    AgentClaims {
        kind: "agent_run".to_owned(),
        session_id: SESSION.to_owned(),
        project_id: PROJECT.to_owned(),
        machine_id: MANAGED_MACHINE.to_owned(),
        agent_run_id: Some(RUN.to_owned()),
        managed_execution_id: None,
        iat: 0,
        exp: 0,
    }
}

fn pool_for(url: &str) -> Pool {
    Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-auth-family-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )
    .expect("a pool")
}

/// The process's family context over `pool`, with no configuration published yet.
fn context(home: PathBuf, pool: Option<Arc<Pool>>) -> FamilyContext {
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: pool,
        config,
        home,
        degraded: DegradedServices::default(),
        config_publisher,
        startup: None,
        extensions: Extensions::new(),
    })
}

/// A backend that answers everything with [`python_answer`] and records each request's method,
/// raw target and cookies.
async fn recording_backend() -> (SocketAddr, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind the backend");
    let address = listener.local_addr().expect("the backend's address");
    let forwarded = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&forwarded);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let record = Arc::clone(&record);
            tokio::spawn(common::serve_http1(
                stream,
                service_fn(move |request: Request<Incoming>| {
                    let mut line = format!("{} {}", request.method(), request.uri());
                    if let Some(cookie) = request.headers().get("cookie") {
                        line.push(' ');
                        line.push_str(cookie.to_str().expect("an ASCII cookie"));
                    }
                    record.lock().expect("the backend's record").push(line);
                    async {
                        Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(b"python"))))
                    }
                }),
            ));
        }
    });
    (address, forwarded)
}

/// The registry holds the family, which claims nothing until `front_door.routes` makes it native,
/// so by default every one of the nine routes is Python's. Native, it claims all nine.
#[test]
fn nine_claims_dormant_under_proxy() {
    let state = FrontDoorState::new(
        PEER.parse().expect("an address"),
        BackendState::Down,
        Arc::new(
            AuthState::new(FRONT_DOOR_SECRET.to_owned(), None, PathBuf::new()).expect("auth state"),
        ),
    );
    let owners = |routes: &BTreeMap<String, RouteBackend>| {
        let table = RouteTable::new(FAMILIES, routes, &state);
        ROWS.map(|(method, path)| {
            table.claim_owner(&method.parse().expect("a method"), path, false)
        })
    };
    let registered: Vec<RouteBackend> = FAMILIES
        .iter()
        .filter(|family| family.name() == "auth")
        .map(|family| family.default_backend())
        .collect();
    let daemon = Daemon::new(Setup {
        backend: None,
        ..Setup::native(None)
    });
    let forwarded = ROWS.map(|(method, path)| daemon.send(&Call::new(method, path)).forwarded);
    assert_eq!(
        (
            registered,
            owners(&BTreeMap::new()),
            owners(&BTreeMap::from([("auth".to_owned(), RouteBackend::Native)])),
            forwarded,
        ),
        (
            vec![RouteBackend::Proxy],
            [None; 9],
            [Some("auth"); 9],
            ROWS.map(|(method, path)| vec![format!("{method} {path}")]),
        )
    );
}

/// A native family serves its own nine routes alone. Python answers every other method and path
/// beside them itself: 405 with its own `Allow`, the trailing-slash redirect, and 404 for a key
/// path of two segments. A `DELETE` of one segment under `keys/` is the revoke route whatever the
/// segment says, `bootstrap` included (`src/gobby/servers/routes/api_keys.py:179`).
#[test]
fn requests_beside_the_nine_routes_reach_python() {
    let daemon = Daemon::new(Setup::native(None));
    let served = |method: &str, target: &str| {
        let served = daemon.send(&Call::new(method, target));
        (served.answer, served.forwarded)
    };
    let beside = [
        ("HEAD", "/api/auth/status"),
        ("GET", "/api/auth/status/"),
        ("GET", "/api/auth/login"),
        ("PUT", "/api/auth/login"),
        ("DELETE", "/api/auth/keys"),
        ("DELETE", "/api/auth/keys/"),
        ("DELETE", "/api/auth/keys/a/b"),
        ("GET", "/api/auth/keys/a"),
        ("GET", "/api/auth/keysx"),
        ("GET", "/api/auth/keys/bootstrap"),
        ("GET", "/api/auth"),
    ];
    let mut observed = vec![served("DELETE", "/api/auth/keys/bootstrap")];
    let mut expected = vec![(plain_answer(503, NO_DATABASE_BODY), Vec::new())];
    for (method, target) in beside {
        observed.push(served(method, target));
        let mut answer = python_answer();
        if method == "HEAD" {
            answer.body.clear();
        }
        expected.push((answer, vec![format!("{method} {target}")]));
    }
    assert_eq!(observed, expected);
}

/// No auth route is a WebSocket, so an upgrade to one reaches the backend. The WebSocket port's
/// door serves upgrades alone, so there no route is claimed and a plain request is told to upgrade.
#[test]
fn upgrades_and_the_websocket_port_stay_outside_the_family() {
    let daemon = Daemon::new(Setup::native(None));
    let upgrade = status()
        .header("connection", "upgrade")
        .header("upgrade", "websocket");
    assert_eq!(
        daemon.send(&upgrade).forwarded,
        ["GET /api/auth/status"],
        "an upgrade"
    );

    let websocket_port = Daemon::new(Setup {
        ws_listener: true,
        ..Setup::native(None)
    });
    for (method, path) in ROWS {
        let served = websocket_port.send(&Call::new(method, path));
        assert_eq!(
            (served.answer.status, served.forwarded),
            (426, Vec::new()),
            "{method} {path}"
        );
    }
}

/// The front door answers the preflight of a request the native family serves, and Python answers
/// every other: one for a method no row names, and all nine while the family is proxied. The
/// sign-in pair is native here only with class B cookies natively owned.
#[test]
fn preflights_stay_with_owners() {
    let answered = |setup: Setup<'_>, rows: &[(&'static str, &'static str)]| {
        let daemon = Daemon::new(setup);
        rows.iter()
            .map(|(method, path)| (*method, *path, daemon.preflight(method, path)))
            .collect::<Vec<_>>()
    };
    let all = |rows: &[(&'static str, &'static str)], by: &'static str| {
        rows.iter()
            .map(|(method, path)| (*method, *path, by))
            .collect::<Vec<_>>()
    };
    let seven: Vec<_> = ROWS
        .into_iter()
        .filter(|row| !SIGN_IN_PAIR.contains(row))
        .collect();
    let beside = [
        ("PUT", "/api/auth/login"),
        ("GET", "/api/auth/logout"),
        ("PATCH", "/api/auth/keys"),
        ("DELETE", "/api/auth/sign-in"),
    ];
    let proxied = Setup {
        backend: None,
        ..Setup::native(None)
    };
    assert_eq!(
        [
            answered(Setup::native(None), &ROWS),
            answered(Setup::python_owned(), &seven),
            answered(Setup::native(None), &beside),
            answered(proxied, &ROWS),
        ],
        [
            all(&ROWS, "gdaemon"),
            all(&seven, "gdaemon"),
            all(&beside, "python"),
            all(&ROWS, "python"),
        ]
    );
}

/// The family serves a confined class B caller status and logout, the two routes
/// `browser_route_allowed` names under `/api/auth/`
/// (`src/gobby/servers/browser_sessions.py:81-84`), and no other method or row.
#[test]
fn browser_scope_names_status_and_logout_alone() {
    let family = AuthFamily::new();
    let scope = |method: &str, path: &str| {
        family.browser_scope().and_then(|scope| {
            let method = method.parse().expect("a method");
            scope.object_scope(&method, path)
        })
    };
    let served: Vec<(&str, &str, ObjectScope)> = ROWS
        .into_iter()
        .chain([
            ("HEAD", "/api/auth/status"),
            ("POST", "/api/auth/status"),
            ("GET", "/api/auth/logout"),
            ("GET", "/api/auth/status/x"),
        ])
        .filter_map(|(method, path)| Some((method, path, scope(method, path)?)))
        .collect();
    assert_eq!(
        served,
        [
            ("GET", "/api/auth/status", ObjectScope::ProjectSelector),
            ("POST", "/api/auth/logout", ObjectScope::ProjectSelector),
        ]
    );
}

/// While Python owns class B cookies the sign-in pair is claimed and declined, so both requests
/// reach Python with their raw target: a managed link's session is one only its owner can verify.
/// The other seven routes answer natively.
#[test]
fn sign_in_pair_declined_under_python_owner() {
    let daemon = Daemon::new(Setup::python_owned());
    let observed = [
        daemon.send(&sign_in_link().api_key()),
        daemon.send(&Call::new("GET", "/api/auth/sign-in?token=%61b&token=c")),
        daemon.send(&status()),
        daemon.send(&logout()),
        daemon.send(&Call::new("GET", "/api/auth/keys")),
        daemon.send(&Call::new("POST", "/api/auth/keys").json(&json!({"label": "x"}))),
        daemon.send(&Call::new("DELETE", KEY_PATH)),
        daemon.send(&login(REFUSED_EMAIL, PASSWORD)),
        daemon.send(&bootstrap(REFUSED_EMAIL, PASSWORD)),
    ];
    let no_database = || native(plain_answer(503, NO_DATABASE_BODY));
    let invalid = || native(plain_answer(401, INVALID_CREDENTIALS_BODY));
    assert_eq!(
        observed,
        [
            declined("POST /api/auth/sign-in-link"),
            declined("GET /api/auth/sign-in?token=%61b&token=c"),
            native(plain_answer(200, FALSE_BODY)),
            native(logged_out()),
            no_database(),
            no_database(),
            no_database(),
            invalid(),
            invalid(),
        ]
    );
}

/// While Python owns class B cookies, a status or logout that carries one reaches Python with the
/// cookie, whatever native family claims the row: Python alone can verify it. The same requests
/// without one are served natively.
///
/// This passes before the auth family claims a row, because another family claims both here. The
/// mutation that fails it is in `front_door/browser_testing.rs`: let `step` answer
/// `Step::Proceed(request)` where the Python owner declines.
#[test]
fn python_owner_class_b_status_logout_reach_python() {
    let daemon = Daemon::new(Setup {
        others: &[&LaterClaimant],
        ..Setup::python_owned()
    });
    let line = |row: &str| vec![format!("{row} gobby_session={FOREIGN_CLASS_B}")];
    let python = |call: Call| {
        let served = daemon.send(&call.cookie(FOREIGN_CLASS_B));
        (served.answer, served.forwarded)
    };
    assert_eq!(
        (python(status()), python(logout())),
        (
            (python_answer(), line("GET /api/auth/status")),
            (python_answer(), line("POST /api/auth/logout")),
        )
    );
    assert_eq!(
        [
            daemon.send(&status()).forwarded,
            daemon.send(&logout()).forwarded
        ],
        [Vec::<String>::new(), Vec::new()],
        "without a class B cookie"
    );
}

/// A live class B cookie reads `{"authenticated": true}` from status, with no selector on the
/// request and no session row (`src/gobby/servers/routes/auth.py:194-198`).
#[test]
fn native_owner_live_class_b_status_true() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    let daemon = Daemon::new(Setup::native(Some(fx.run.url())));
    let token = daemon.live_class_b();
    let served = daemon.send(&status().cookie(&token));
    assert_eq!(
        (served, daemon.registry.get(&token).is_some(), fx.cookies()),
        (native(plain_answer(200, TRUE_BODY)), true, Vec::new())
    );
}

/// Logout with a live class B cookie ends its registry session, answers 200 and clears the cookie
/// (`src/gobby/servers/routes/auth.py:181-192`). Every other class B session lives on.
#[test]
fn native_owner_live_class_b_logout_revokes() {
    let Some(fx) = Fixture::open() else {
        return;
    };
    let daemon = Daemon::new(Setup::native(Some(fx.run.url())));
    let (token, other) = (daemon.live_class_b(), daemon.live_class_b());
    let served = daemon.send(&logout().cookie(&token));
    assert_eq!(
        (
            served,
            daemon.registry.get(&token).is_some(),
            daemon.registry.get(&other).is_some(),
            daemon.send(&status().cookie(&token)),
        ),
        (
            native(logged_out()),
            false,
            true,
            native(plain_answer(200, FALSE_BODY)),
        )
    );
}

/// A class B cookie whose session is gone, or whose run has ended, reads `{"authenticated": false}`
/// from status, never a 401 (`src/gobby/servers/middleware/auth.py:180-181`).
#[test]
fn native_owner_stale_class_b_status_false() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    let daemon = Daemon::new(Setup::native(Some(fx.run.url())));
    let ended = daemon.live_class_b();
    fx.execute(&format!(
        "UPDATE agent_runs SET status = 'success' WHERE id = '{RUN}'"
    ));
    for (label, token) in daemon
        .stale_class_b()
        .into_iter()
        .chain([("an ended run's", ended)])
    {
        assert_eq!(
            daemon.send(&status().cookie(&token)),
            native(plain_answer(200, FALSE_BODY)),
            "{label} cookie"
        );
    }
}

/// Logout with a class B cookie whose session is gone still answers 200 and clears the cookie
/// (`src/gobby/servers/middleware/auth.py:172-179`), and leaves the live sessions alone.
#[test]
fn native_owner_stale_class_b_logout_200() {
    let Some(fx) = Fixture::open() else {
        return;
    };
    let daemon = Daemon::new(Setup::native(Some(fx.run.url())));
    let live = daemon.live_class_b();
    for (label, token) in daemon.stale_class_b() {
        assert_eq!(
            daemon.send(&logout().cookie(&token)),
            native(logged_out()),
            "{label} cookie"
        );
    }
    assert!(
        daemon.registry.get(&live).is_some(),
        "the live session is kept"
    );
}

/// What one request with a class B cookie did, for a live session, another process's and a revoked
/// one, and what it left behind.
#[derive(Debug, PartialEq, Eq)]
struct ClassBRefusal {
    answers: [Served; 3],
    live_session_kept: bool,
    session_rows: Vec<String>,
    api_keys: i64,
}

impl ClassBRefusal {
    /// `call` with each cookie beside its own credentials, which its handler would accept.
    /// `None` without a test hub.
    fn of(call: impl Fn() -> Call) -> Option<Self> {
        let mut fx = Fixture::open()?;
        fx.execute(&format!(
            "UPDATE users SET password_hash = '{}' WHERE id = '{LOCAL_USER}'",
            stand_in_hash(PASSWORD)
        ));
        let daemon = Daemon::new(Setup::native(Some(fx.run.url())));
        let live = daemon.live_class_b();
        let [(_, foreign), (_, revoked)] = daemon.stale_class_b();
        let answers = [&live, &foreign, &revoked].map(|token| daemon.send(&call().cookie(token)));
        let api_keys = fx
            .client
            .query_one("SELECT count(*) FROM api_keys", &[])
            .expect("count the API keys")
            .get(0);
        Some(Self {
            answers,
            live_session_kept: daemon.registry.get(&live).is_some(),
            session_rows: fx.cookies(),
            api_keys,
        })
    }

    /// The refusal of every route but status, logout and the exchange, before the handler runs:
    /// 403 for a live cookie and 401 for one whose session is gone
    /// (`src/gobby/servers/auth_service.py:299-316`,
    /// `src/gobby/servers/middleware/auth.py:183-197`). It ends no session and writes no row.
    fn expected() -> Self {
        let stale = || native(plain_answer(401, SESSION_INVALID_BODY));
        Self {
            answers: [
                native(plain_answer(403, AUTHORITY_REFUSED_BODY)),
                stale(),
                stale(),
            ],
            live_session_kept: true,
            session_rows: Vec::new(),
            api_keys: 0,
        }
    }
}

#[test]
fn native_owner_class_b_refused_on_login() {
    let Some(refusal) = ClassBRefusal::of(|| login(LOCAL_EMAIL, PASSWORD)) else {
        return;
    };
    assert_eq!(refusal, ClassBRefusal::expected());
}

#[test]
fn native_owner_class_b_refused_on_keys_get() {
    let call = || Call::new("GET", "/api/auth/keys").api_key();
    let Some(refusal) = ClassBRefusal::of(call) else {
        return;
    };
    assert_eq!(refusal, ClassBRefusal::expected());
}

#[test]
fn native_owner_class_b_refused_on_keys_post() {
    let call = || {
        Call::new("POST", "/api/auth/keys")
            .api_key()
            .json(&json!({"label": "refused"}))
    };
    let Some(refusal) = ClassBRefusal::of(call) else {
        return;
    };
    assert_eq!(refusal, ClassBRefusal::expected());
}

#[test]
fn native_owner_class_b_refused_on_keys_delete() {
    let call = || Call::new("DELETE", KEY_PATH).api_key();
    let Some(refusal) = ClassBRefusal::of(call) else {
        return;
    };
    assert_eq!(refusal, ClassBRefusal::expected());
}

#[test]
fn native_owner_class_b_refused_on_bootstrap() {
    let Some(refusal) = ClassBRefusal::of(|| bootstrap(LOCAL_EMAIL, PASSWORD)) else {
        return;
    };
    assert_eq!(refusal, ClassBRefusal::expected());
}

#[test]
fn native_owner_class_b_refused_on_sign_in_link() {
    let Some(refusal) = ClassBRefusal::of(|| sign_in_link().api_key()) else {
        return;
    };
    assert_eq!(refusal, ClassBRefusal::expected());
}

/// Links minted and opened through one daemon share one authority. A managed run's link gives a
/// class B cookie this daemon's registry holds, which status accepts and logout ends, and writes no
/// row. An operator's link gives a session row that status accepts and logout deletes
/// (`src/gobby/servers/routes/browser_sign_in.py:194-243`).
#[test]
fn native_mint_and_consume_one_authority() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    let daemon = Daemon::new(Setup::native(Some(fx.run.url())));
    for (label, mint, class_b) in [
        #[cfg(unix)]
        ("managed", sign_in_link().managed_run(), true),
        ("operator", sign_in_link().api_key(), false),
        #[cfg(unix)]
        ("break-glass", sign_in_link().break_glass(), false),
    ] {
        let link = daemon.link(label, &mint);
        let opened = daemon.send(&sign_in(&link));
        let cookie = session_token(label, &opened.answer, false);
        assert_eq!(opened, native(opened.answer.clone()), "{label}");
        let rows = if class_b {
            Vec::new()
        } else {
            vec![sha256_hex(&cookie)]
        };
        assert_eq!(
            (
                cookie.starts_with("browser-testing."),
                daemon
                    .registry
                    .get(&cookie)
                    .map(|session| session.user_id.clone()),
                fx.cookies(),
            ),
            (class_b, class_b.then(|| MANAGED_USER.to_owned()), rows),
            "{label}"
        );
        let observed = [
            daemon.send(&sign_in(&link)),
            daemon.send(&status().cookie(&cookie)),
            daemon.send(&logout().cookie(&cookie)),
            daemon.send(&status().cookie(&cookie)),
        ];
        assert_eq!(
            observed,
            [
                native(refused(401, INVALID_LINK)),
                native(plain_answer(200, TRUE_BODY)),
                native(logged_out()),
                native(plain_answer(200, FALSE_BODY)),
            ],
            "{label}"
        );
        assert_eq!(
            (
                daemon.registry.get(&cookie).is_some(),
                fx.cookies().is_empty()
            ),
            (false, true),
            "{label} after logout"
        );
    }
}

/// Over TLS a link names an https origin and the session cookie it sets is `Secure`
/// (`src/gobby/servers/routes/browser_sign_in.py:63`, `:240`), whatever `X-Forwarded-Proto` the
/// client sent.
#[test]
fn sign_in_over_tls_sets_a_secure_cookie() {
    let Some(fx) = Fixture::open() else {
        return;
    };
    let daemon = Daemon::new(Setup::native(Some(fx.run.url())));
    for (https, claimed) in [(true, "http"), (false, "https")] {
        let label = format!("https {https}");
        let origin = if https {
            LOOPBACK_ORIGIN.replacen("http://", "https://", 1)
        } else {
            LOOPBACK_ORIGIN.to_owned()
        };
        let over = |call: Call| daemon.send_over(&call.header("x-forwarded-proto", claimed), https);
        let link = Answer(over(sign_in_link().api_key()).answer).token(&label, &origin);
        let opened = over(sign_in(&link));
        let cookie = session_token(&label, &opened.answer, https);
        assert_eq!(
            (opened.forwarded, over(status().cookie(&cookie))),
            (Vec::new(), native(plain_answer(200, TRUE_BODY))),
            "{label}"
        );
    }
}

/// The exchange alone never meets the class B decision: the middleware passes
/// `/api/auth/sign-in` before it reads a cookie (`src/gobby/servers/middleware/auth.py:79-81`). So
/// a browser that still holds a class B cookie, live or stale, opens a link as any other does, and
/// a bad link gets the route's own 401. The old session is not ended.
#[test]
fn sign_in_opens_whatever_class_b_cookie_the_browser_holds() {
    let Some(fx) = Fixture::open() else {
        return;
    };
    let daemon = Daemon::new(Setup::native(Some(fx.run.url())));
    let live = daemon.live_class_b();
    let mut held = vec![("a live", live.clone())];
    held.extend(daemon.stale_class_b());
    for (label, token) in held {
        assert_eq!(
            daemon.send(&sign_in(&"a".repeat(43)).cookie(&token)),
            native(refused(401, INVALID_LINK)),
            "{label} cookie, no such link"
        );
        let link = daemon.link(label, &sign_in_link().api_key());
        let opened = daemon.send(&sign_in(&link).cookie(&token));
        let cookie = session_token(label, &opened.answer, false);
        assert_eq!(
            (
                opened.forwarded.as_slice(),
                daemon.send(&status().cookie(&cookie))
            ),
            ([].as_slice(), native(plain_answer(200, TRUE_BODY))),
            "{label} cookie"
        );
    }
    assert!(
        daemon.registry.get(&live).is_some(),
        "the old session is kept"
    );
}

/// The three recordings a live class B cookie made (`tests/contracts/v3/auth_*_browser.json`)
/// replay natively: status answers true, and a key revoke and a link mint are refused.
#[test]
fn recorded_class_b_cases_replay_natively() {
    let corpus = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/contracts/v3");
    let Some(fx) = Fixture::open() else {
        return;
    };
    let daemon = Daemon::new(Setup::native(Some(fx.run.url())));
    let token = daemon.live_class_b();
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for name in [
        "auth_status_browser",
        "auth_keys_revoke_browser",
        "auth_sign_in_link_browser",
    ] {
        let text = std::fs::read_to_string(corpus.join(format!("{name}.json"))).expect("a case");
        let case: Value = serde_json::from_str(&text).expect("a JSON case");
        let request = &case["request"];
        assert_eq!(
            (
                &case["credential"],
                &request["headers"],
                &request["query"],
                &request["body"]
            ),
            (
                &json!("browser:holder"),
                &json!({}),
                &json!({}),
                &Value::Null
            ),
            "{name}: the request is its method, path and cookie"
        );
        let text = |field: &str| request[field].as_str().expect("recorded text").to_owned();
        let served = daemon.send(&Call::new(&text("method"), &text("path")).cookie(&token));
        let headers: Map<String, Value> = served
            .answer
            .headers
            .iter()
            .map(|(name, value)| (name.clone(), json!(value)))
            .chain([(
                "content-length".to_owned(),
                json!(served.answer.body.len().to_string()),
            )])
            .collect();
        observed.push((
            name,
            served.claimed_by,
            served.forwarded,
            json!({
                "status": served.answer.status,
                "headers": headers,
                "body": serde_json::from_str::<Value>(&served.answer.body)
                    .unwrap_or_else(|_| json!(served.answer.body)),
            }),
        ));
        expected.push((
            name,
            Some("auth"),
            Vec::<String>::new(),
            case["response"].clone(),
        ));
    }
    assert_eq!(observed, expected);
}

/// One signed-in user goes through every row that takes a class A session: login, status, mint,
/// list, revoke and logout, each over the state the last one left. A cookie's key is on this
/// daemon's own machine (`src/gobby/servers/routes/api_keys.py:76-80`), and a stamped API key
/// reads the same user's keys.
#[test]
fn class_a_session_reaches_every_row() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    fx.execute(&format!(
        "UPDATE users SET password_hash = '{}' WHERE id = '{LOCAL_USER}'",
        stand_in_hash(PASSWORD)
    ));
    let daemon = Daemon::new(Setup::native(Some(fx.run.url())));
    let signed_in = daemon.send(&login(LOCAL_EMAIL, PASSWORD));
    assert_eq!(signed_in.json("login"), json!({"ok": true}));
    let cookie = signed_in.cookie("login");
    assert_eq!(
        daemon.send(&status().cookie(&cookie)),
        native(plain_answer(200, TRUE_BODY))
    );

    let mint = Call::new("POST", "/api/auth/keys")
        .cookie(&cookie)
        .json(&json!({"label": "by cookie"}));
    let minted = daemon.send(&mint).json("mint");
    let bootstrapped = daemon
        .send(&bootstrap(LOCAL_EMAIL, PASSWORD))
        .json("bootstrap");
    for (label, issued) in [("mint", &minted), ("bootstrap", &bootstrapped)] {
        assert_eq!(
            (&issued["user_id"], &issued["machine_id"]),
            (&json!(LOCAL_USER), &json!(LOCAL_MACHINE)),
            "{label}"
        );
    }
    let keys = |call: Call| {
        let listed = daemon.send(&call).json("list");
        let keys = listed["keys"].as_array().expect("a key list");
        keys.iter()
            .map(|key| {
                (
                    key["id"].clone(),
                    key["label"].clone(),
                    key["revoked_at"].is_null(),
                )
            })
            .collect::<Vec<_>>()
    };
    let expected = |live: bool| {
        vec![
            (minted["key_id"].clone(), json!("by cookie"), live),
            (bootstrapped["key_id"].clone(), json!("bootstrapped"), true),
        ]
    };
    let list = || Call::new("GET", "/api/auth/keys");
    assert_eq!(keys(list().cookie(&cookie)), expected(true), "by cookie");
    let path = format!(
        "/api/auth/keys/{}",
        minted["key_id"].as_str().expect("an id")
    );
    assert_eq!(
        daemon.send(&Call::new("DELETE", &path).cookie(&cookie)),
        native(plain_answer(200, r#"{"ok":true}"#))
    );
    assert_eq!(keys(list().api_key()), expected(false), "by API key");

    assert_eq!(
        [
            daemon.send(&logout().cookie(&cookie)),
            daemon.send(&status().cookie(&cookie))
        ],
        [native(logged_out()), native(plain_answer(200, FALSE_BODY))]
    );
    assert!(fx.cookies().is_empty(), "logout deleted the session's row");
}

/// Failed logins are keyed as Python keys them under the configuration active at each request
/// (`src/gobby/servers/routes/auth.py:99-121`): by peer until tailnet exposure is published, then
/// by the Tailscale login a loopback proxy relays. A daemon bound to the LAN has a LAN UI, so
/// there the header never counts.
#[test]
fn failed_logins_are_keyed_by_the_active_configuration() {
    let attempt = |daemon: &Daemon, login_name: &str| {
        let call = login(REFUSED_EMAIL, PASSWORD).header("tailscale-user-login", login_name);
        daemon.send(&call)
    };
    let invalid = || native(plain_answer(401, INVALID_CREDENTIALS_BODY));
    for (bind_host, after_exposure) in [("127.0.0.1", invalid()), ("0.0.0.0", native(locked()))] {
        let daemon = Daemon::new(Setup {
            bind_host,
            ..Setup::native(None)
        });
        let failures: Vec<Served> = (0..5).map(|_| attempt(&daemon, "alice@tailnet")).collect();
        let by_peer = attempt(&daemon, "bob@tailnet");
        daemon.publish(&json!({"ui_exposure.mode": "tailnet"}));
        let by_login = attempt(&daemon, "bob@tailnet");
        assert_eq!(
            (failures, by_peer, by_login),
            (vec![invalid(); 5], native(locked()), after_exposure),
            "bound to {bind_host}"
        );
    }
}

/// With no hub database login and bootstrap answer in the same order as with one. An invalid body
/// is the 422, a locked client the 429, and an email `normalize_user_email` refuses the counted
/// 401. An email it accepts fails at the user lookup, so it is the global handler's 500 and counts
/// nothing (`src/gobby/storage/users.py:114-119`, `src/gobby/servers/exception_handlers.py:123-145`).
/// Neither ever answers `Database not available`. They share one limiter, so either locks both.
#[test]
fn login_and_bootstrap_without_a_hub() {
    type Attempt = fn(&str, &str) -> Call;
    let missing = |fields: &[&str]| {
        let detail: Vec<String> = fields
            .iter()
            .map(|field| {
                format!(
                    r#"{{"type":"missing","loc":["body","{field}"],"msg":"Field required","input":{{}}}}"#
                )
            })
            .collect();
        native(plain_answer(
            422,
            &format!(r#"{{"detail":[{}]}}"#, detail.join(",")),
        ))
    };
    let rows: [(&str, Attempt, Attempt, &[&str]); 2] = [
        ("/api/auth/login", login, bootstrap, &["email", "password"]),
        (
            "/api/auth/keys/bootstrap",
            bootstrap,
            login,
            &["email", "password", "machine_id", "label"],
        ),
    ];
    for (path, attempt, other, fields) in rows {
        let daemon = Daemon::new(Setup::native(None));
        let empty = || daemon.send(&Call::new("POST", path).json(&json!({})));
        let mut observed = vec![empty(), daemon.send(&attempt(LOCAL_EMAIL, PASSWORD))];
        observed.extend((0..6).map(|_| daemon.send(&attempt(REFUSED_EMAIL, PASSWORD))));
        observed.extend([
            empty(),
            daemon.send(&attempt(LOCAL_EMAIL, PASSWORD)),
            daemon.send(&other(LOCAL_EMAIL, PASSWORD)),
        ]);
        let mut expected = vec![
            missing(fields),
            native(plain_answer(500, INTERNAL_ERROR_BODY)),
        ];
        expected.extend(vec![native(plain_answer(401, INVALID_CREDENTIALS_BODY)); 5]);
        expected.extend([
            native(locked()),
            missing(fields),
            native(locked()),
            native(locked()),
        ]);
        assert_eq!(observed, expected, "{path}");
    }
}

/// With no hub database the three key routes answer 503 `Database not available` whatever the
/// credentials (`src/gobby/servers/routes/_database.py:20-26`). Only a body that is no JSON, which
/// FastAPI reads before any dependency runs, answers first.
#[test]
fn key_routes_without_a_hub() {
    let daemon = Daemon::new(Setup::native(None));
    let credentials: [(&str, WithCredential); 5] = [
        ("no credential", |call| call),
        ("a cookie", |call| call.cookie("unknown")),
        ("a garbage bearer", Call::garbage_bearer),
        ("a stamped key", Call::api_key),
        ("break-glass", Call::break_glass),
    ];
    let mint = || Call::new("POST", "/api/auth/keys");
    for (label, with) in credentials {
        let send = |call: Call| daemon.send(&with(call));
        let observed = [
            send(Call::new("GET", "/api/auth/keys")),
            send(mint().json(&json!({"label": "x"}))),
            send(mint().json(&json!({}))),
            send(Call::new("DELETE", KEY_PATH)),
            send(Call::new("DELETE", "/api/auth/keys/not-a-uuid")),
            send(mint().text("{")),
        ];
        let no_database = || native(plain_answer(503, NO_DATABASE_BODY));
        let malformed = native(plain_answer(
            422,
            r#"{"detail":[{"type":"json_invalid","loc":["body",1],"msg":"JSON decode error","input":{},"ctx":{"error":"Expecting property name enclosed in double quotes"}}]}"#,
        ));
        assert_eq!(
            observed,
            [
                no_database(),
                no_database(),
                no_database(),
                no_database(),
                no_database(),
                malformed
            ],
            "{label}"
        );
    }
}

/// With no hub database status and logout fail only where they need one: a cookie's lookup is
/// status's 500 and logout's 503, which clears nothing, and an empty cookie is no cookie
/// (`src/gobby/servers/routes/auth.py:181-198`, `:93-95`,
/// `src/gobby/servers/auth_service.py:461-480`).
#[test]
fn status_and_logout_without_a_hub() {
    let daemon = Daemon::new(Setup::native(None));
    let answer = |authenticated: &str| native(plain_answer(200, authenticated));
    let failed = || native(plain_answer(500, INTERNAL_ERROR_BODY));
    let no_database = || native(plain_answer(503, NO_DATABASE_BODY));
    let cleared = || native(logged_out());
    let rows: [(&str, WithCredential, Served, Served); 7] = [
        ("no credential", |call| call, answer(FALSE_BODY), cleared()),
        (
            "a cookie",
            |call| call.cookie("unknown"),
            failed(),
            no_database(),
        ),
        (
            "an empty cookie",
            |call| call.cookie(""),
            answer(FALSE_BODY),
            cleared(),
        ),
        (
            "a garbage bearer",
            Call::garbage_bearer,
            answer(FALSE_BODY),
            cleared(),
        ),
        (
            "a garbage bearer and a cookie",
            |call| call.garbage_bearer().cookie("unknown"),
            answer(FALSE_BODY),
            no_database(),
        ),
        ("a stamped key", Call::api_key, answer(TRUE_BODY), cleared()),
        (
            "break-glass",
            Call::break_glass,
            answer(TRUE_BODY),
            cleared(),
        ),
    ];
    for (label, with, status_answer, logout_answer) in rows {
        assert_eq!(
            [daemon.send(&with(status())), daemon.send(&with(logout()))],
            [status_answer, logout_answer],
            "{label}"
        );
    }
}

/// With no hub database a stamped key still mints a link, since the stamp names its user, and
/// opening it fails at the session row and burns it. Break-glass fails at the machine's owner. No
/// other caller has a principal, and a bad link is the generic 401
/// (`src/gobby/servers/routes/browser_sign_in.py:74-99`, `:167-233`).
#[test]
fn sign_in_without_a_hub() {
    let daemon = Daemon::new(Setup::native(None));
    let link = daemon.link("a stamped key", &sign_in_link().api_key());
    let observed = [
        daemon.send(&sign_in(&link)),
        daemon.send(&sign_in(&link)),
        daemon.send(&sign_in(&"a".repeat(43))),
        daemon.send(&sign_in_link()),
        daemon.send(&sign_in_link().cookie("unknown")),
        #[cfg(unix)]
        daemon.send(&sign_in_link().managed_run()),
        #[cfg(unix)]
        daemon.send(&sign_in_link().break_glass()),
    ];
    let no_database = || native(plain_answer(503, NO_DATABASE_BODY));
    let invalid_link = || native(refused(401, INVALID_LINK));
    let no_principal = || native(refused(401, NO_PRINCIPAL));
    assert_eq!(
        observed,
        [
            no_database(),
            invalid_link(),
            invalid_link(),
            no_principal(),
            no_principal(),
            #[cfg(unix)]
            no_principal(),
            #[cfg(unix)]
            no_database(),
        ]
    );
}
