//! Replays the recorded `callers_*` front-door cases through the native front door.
//!
//! The cases load through the suite's `http_replay` pilot loader. Each case is sent through an
//! in-process front door whose only family is a probe that claims every path except the signed
//! and runtime-grant routes, and answers an admitted request with its caller class. The recorded
//! cases on those routes stay Python's at the front door and are not replayed. The hub the front
//! door reads is test doubles: a liveness table for agent and session tokens, a key resolver, the
//! class B cookie registry, and a class A cookie table in an isolated run database.
//!
//! A recorded answer is an admission refusal when Python's authentication layer wrote it: the
//! `{error, code}` refusal body, or the middleware's own `{error}` body. Refusals are compared
//! whole, status, body and CORS headers. Every other recorded answer is an admitted answer, and
//! only the caller class the admission decided is compared.
//!
//! `code_index_grant_dispatch_matches_python` replays the recorded `code_index_*` cases that carry
//! a runtime grant through the production families instead.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::fixture_database::migrated_database;
use axum::Router;
use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{HeaderName, HeaderValue, Method, Request, Response, StatusCode};
use axum::routing::any;
use gobby_core::admission::grant::{GrantRequirement, RequiredCapability, claims_row, row_matches};
use gobby_core::admission::{
    Admission, AgentClaims, BrowserScope, Caller, CallerClass, ObjectScope,
};
use gobby_core::api_key_format;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::capability_token::SESSION_TOKEN_KIND;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_daemon::front_door::admission::agent::{AgentAuthority, AuthorityUnavailable};
use gobby_daemon::front_door::admission::browser::{
    BrowserTestingOwner, BrowserTestingRegistry, CapabilityLiveness,
};
use gobby_daemon::front_door::admission::cookie::{SessionCookieVerifier, token_hash};
use gobby_daemon::front_door::admission::grant_route::{GRANT_ROUTES, match_grant_route};
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::registry::{activation_plan, selectable, surfaces};
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
#[cfg(unix)]
use gobby_test_support::credentials::write_capability_signing_key;
use gobby_test_support::credentials::{AgentTokenClaims, mint_agent_token, mint_session_token};
use gobby_test_support::database::RunDatabase;
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
use http_body_util::BodyExt;
use serde_json::{Value, json};

use crate::http_replay::body_placeholders::{contract_body_placeholders, expand_body_placeholders};
use crate::http_replay::corpus::{self, Case};

/// The code-index crate's own hub and graph fixtures.
#[cfg(unix)]
#[allow(dead_code)]
#[path = "../../gcodeindex/tests/support"]
mod code_index_support {
    mod fixture;
    pub(super) use fixture::*;
    pub(super) mod projection;
}

/// The front door's shared secret. It is not a credential any recording sends.
const FRONT_DOOR_SECRET: &str = "callers-replay-front-door-secret";
/// The break-glass value the replay writes into the Gobby home.
const BREAK_GLASS_VALUE: &str = "callers-replay-break-glass";
/// The loopback peer every recorded request arrives from.
const PEER: &str = "127.0.0.1:4100";
/// The Host header every replayed request carries.
const HOST: &str = "127.0.0.1:60887";
/// A backend address nothing listens on, for the requests the front door would proxy.
const DEAD_BACKEND: &str = "127.0.0.1:9";
/// The origin the recipes send with every cookie request, inside the default CORS list.
const ALLOWED_ORIGIN: &str = "http://localhost:5173";
/// The capability signing key the replay writes into the Gobby home.
const SIGNING_KEY: [u8; 32] = [0x5a; 32];
/// The user every cookie and browser session belongs to.
const USER: &str = "41000000-0000-4000-8000-000000000001";
/// The lifetime of a minted token, in seconds.
const TOKEN_TTL_SECONDS: i64 = 3600;

/// The project and machine every credential names.
const PROJECT: &str = "7a000000-0000-4000-8000-000000000001";
const MACHINE: &str = "7a000000-0000-4000-8000-000000000002";
/// The seeded principals, by the label a recording gives them.
const LIVE_SESSION: &str = "7b000000-0000-4000-8000-000000000001";
const CALLER_SESSION: &str = "7b000000-0000-4000-8000-000000000002";
const ENDED_SESSION: &str = "7b000000-0000-4000-8000-000000000003";
const DONE_SESSION: &str = "7b000000-0000-4000-8000-000000000004";
const LIVE_RUN: &str = "7c000000-0000-4000-8000-000000000001";
const DONE_RUN: &str = "7c000000-0000-4000-8000-000000000002";

/// The class A cookie a sign-in leaves in the run database, and one a logout removed.
const CALLER_COOKIE: &str = "callers-replay-cookie-caller";
const REVOKED_COOKIE: &str = "callers-replay-cookie-revoked";
/// A cookie no row names.
const UNKNOWN_COOKIE: &str = "callers-replay-cookie-unknown";

/// The API key the recorded minted-key case presents: a hub-minted key the resolver knows.
const MINTED_KEY_SEED: [u8; 32] = [0x2b; 32];

/// Recorded answers that Python's browser-confinement checks write as an `{error}` body with no
/// code (`src/gobby/servers/middleware/auth.py:134-151`): the session, body and project refusals.
/// The middleware can also write an error-only body for a hub-database refusal or a decision
/// with no code (`auth.py:155-158`, `184-194`); no recorded case carries one, and a case that
/// did would be read as admitted and fail the replay as a mismatch.
const MIDDLEWARE_REFUSALS: [&str; 3] = [
    "Browser session mismatch",
    "Browser body refused",
    "Browser project mismatch",
];

/// Python's signed-request routes, as `_SIGNED_ROUTES` in
/// `src/gobby/runtime_grants/signed_request.py` lists them. The native door has no table for them
/// yet, so the replay reads this copy from `tests/fixtures/signed_routes.json`, and
/// `tests/runtime_grants/test_signed_routes_fixture.py` pins that fixture to Python's table.
fn signed_routes() -> &'static [(String, String)] {
    static ROUTES: OnceLock<Vec<(String, String)>> = OnceLock::new();
    ROUTES.get_or_init(|| {
        let path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/signed_routes.json");
        let entries: Vec<Value> =
            serde_json::from_slice(&std::fs::read(&path).expect("the signed-route fixture"))
                .expect("the signed-route fixture is JSON");
        entries
            .iter()
            .map(|entry| {
                (
                    entry["method"]
                        .as_str()
                        .expect("a signed method")
                        .to_owned(),
                    entry["path"].as_str().expect("a signed path").to_owned(),
                )
            })
            .collect()
    })
}

/// Whether `route` lies at or under `prefix`, on a path segment boundary.
fn under_prefix(route: &str, prefix: &str) -> bool {
    route
        .strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// The parts of a request for `method` and `route`, carrying the admission the front door attaches
/// for an API key. A family reads that admission in `claims`.
fn admitted_parts(method: &Method, route: &str) -> Parts {
    let (mut parts, ()) = Request::builder()
        .method(method.clone())
        .uri(route)
        .body(())
        .expect("a signed request")
        .into_parts();
    parts.extensions.insert(Admission::Admitted(Caller::ApiKey {
        user_id: "callers-replay-user".to_owned(),
        machine_id: "callers-replay-machine".to_owned(),
        key_id: "callers-replay-api-key".to_owned(),
    }));
    parts
}

/// The front-door recordings whose method and path name a signed or runtime-grant route.
const SIGNED_OR_GRANT_CASES: usize = 82;

/// Whether `method` and `path` name a signed route or one of the runtime-grant routes, which
/// [`CallersProbe`] does not claim.
fn is_signed_or_grant(method: &Method, path: &str) -> bool {
    match_grant_route(method, path).is_some()
        || signed_routes().iter().any(|(signed_method, route)| {
            signed_method.eq_ignore_ascii_case(method.as_str())
                && route.trim_matches('/') == path.trim_matches('/')
        })
}

/// Whether a recorded case names a signed or runtime-grant route by its method and path.
fn is_signed_or_grant_case(case: &Case) -> bool {
    let spec = case
        .request
        .as_ref()
        .expect("an http case carries a request");
    let method =
        Method::from_bytes(spec["method"].as_str().expect("method").as_bytes()).expect("a method");
    is_signed_or_grant(&method, spec["path"].as_str().expect("path"))
}

fn v3_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/contracts/v3")
}

/// The callers cases of the v3 manifest, in manifest order.
fn callers_cases() -> Vec<Case> {
    corpus::load_manifest(&v3_dir().join("manifest.json"))
        .expect("v3 manifest")
        .into_iter()
        .filter(|case| case.family == "callers")
        .collect()
}

/// The raw recording file of a case, read for the fields the loader does not keep.
fn recording(name: &str) -> Value {
    let path = v3_dir().join(format!("{name}.json"));
    serde_json::from_slice(&std::fs::read(&path).expect("a recording file")).expect("json")
}

/// Claims every path and answers an admitted request with its caller class, so the replay can
/// read the class the admission decided. A confined caller reaches every path under the
/// selector checks alone, which is how Python confines these routes.
struct CallersProbe;

impl RouteFamily<FrontDoorState> for CallersProbe {
    fn name(&self) -> &'static str {
        "callers_probe"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &["/api"]
    }

    fn router(&self) -> Router<FrontDoorState> {
        // `Entry::new` installs the proxy as this router's fallback, so the probe answers through
        // a route that matches every path beneath its prefix.
        Router::new().route("/{*rest}", any(answer))
    }

    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Native
    }

    fn claims(&self, parts: &Parts) -> bool {
        !is_signed_or_grant(&parts.method, parts.uri.path())
    }

    fn preflight_owned(&self, method: &Method, path: &str) -> bool {
        !is_signed_or_grant(method, path)
    }

    fn browser_scope(&self) -> Option<&dyn BrowserScope> {
        Some(&SelectorScope)
    }
}

/// Serves every route to a confined caller under the selector checks alone.
struct SelectorScope;

impl BrowserScope for SelectorScope {
    fn object_scope(&self, _method: &Method, _path: &str) -> Option<ObjectScope> {
        Some(ObjectScope::ProjectSelector)
    }
}

static PROBE: CallersProbe = CallersProbe;

async fn answer(request: Request<axum::body::Body>) -> Response<Body> {
    let class = request
        .extensions()
        .get::<Admission>()
        .and_then(Admission::class)
        .map(|class| format!("{class:?}"));
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(Body::from(json!({ "admitted": class }).to_string()))
        .expect("the probe answer")
}

/// Makes `path` owner-only, as the break-glass credential file is written.
#[cfg(unix)]
fn owner_only(path: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .expect("an owner-only break-glass file");
}

#[cfg(not(unix))]
fn owner_only(_path: &Path) {}

/// The seeded API key: a well-formed key the replay's hub resolves to the replay's user.
fn seeded_api_key() -> String {
    api_key_format::encode(&[7; 32])
}

/// The API key a minted-key recording presents.
fn minted_key() -> String {
    api_key_format::encode(&MINTED_KEY_SEED)
}

/// Resolves the seeded API key's hash and the minted key's hash to their identities, and every
/// other hash to no row, as a hub holding only those keys answers. A test double: no production
/// key or environment variable.
struct ReplayKeys {
    seeded_api_key_hash: String,
    minted_hash: String,
}

impl KeyResolver for ReplayKeys {
    fn resolve<'a>(&'a self, key_hash: &'a str) -> ResolveFuture<'a> {
        let identity = if key_hash == self.seeded_api_key_hash.as_str() {
            Some(KeyIdentity {
                user_id: "callers-replay-user".to_owned(),
                machine_id: "callers-replay-machine".to_owned(),
                key_id: "callers-replay-api-key".to_owned(),
            })
        } else if key_hash == self.minted_hash.as_str() {
            Some(KeyIdentity {
                user_id: "callers-replay-user".to_owned(),
                machine_id: "callers-replay-machine".to_owned(),
                key_id: "callers-replay-minted".to_owned(),
            })
        } else {
            None
        };
        Box::pin(async move { Ok(identity) })
    }
}

/// The hub state the replay's principals are read from: which sessions and runs exist, and
/// which of them are live. It answers both the agent authority and the class B liveness, as the
/// hub answers both from one set of rows.
struct Hub {
    sessions: HashSet<&'static str>,
    live_sessions: HashSet<&'static str>,
    live_runs: HashSet<&'static str>,
}

impl Hub {
    /// The seeded hub: the live principals are the live session and run, and the caller's
    /// session. The ended session and the finished run are known but not live.
    fn seeded() -> Self {
        Self {
            sessions: [LIVE_SESSION, CALLER_SESSION, ENDED_SESSION, DONE_SESSION]
                .into_iter()
                .collect(),
            live_sessions: [LIVE_SESSION, CALLER_SESSION].into_iter().collect(),
            live_runs: [LIVE_RUN].into_iter().collect(),
        }
    }

    /// Whether the session, or the agent run a claim names, is live. A session-kind claim with
    /// no run is live while its session is.
    fn live(&self, claims: &AgentClaims) -> bool {
        match claims.agent_run_id.as_deref() {
            Some(run) => self.live_runs.contains(run),
            None => self.live_sessions.contains(claims.session_id.as_str()),
        }
    }
}

impl AgentAuthority for Hub {
    fn is_live<'a>(
        &'a self,
        claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async move { Ok(self.live(claims)) })
    }

    fn resolve_session<'a>(
        &'a self,
        reference: &'a str,
        _project_id: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, AuthorityUnavailable>> {
        Box::pin(async move {
            Ok(self
                .sessions
                .contains(reference)
                .then(|| reference.to_owned()))
        })
    }
}

impl CapabilityLiveness for Hub {
    fn try_is_live<'a>(
        &'a self,
        claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async move { Ok(self.live(claims)) })
    }
}

/// A front door over the probe family alone, with the replay's Gobby home, the run database's
/// class A verifier, the hub's agent authority and the native class B registry.
fn door(
    home: &Path,
    run_url: &str,
    hub: &Arc<Hub>,
    registry: &Arc<BrowserTestingRegistry>,
) -> FrontDoor {
    door_over(&PROBE, home, run_url, hub, registry)
}

/// The replay's front door over `family` alone.
fn door_over(
    family: &'static dyn RouteFamily<FrontDoorState>,
    home: &Path,
    run_url: &str,
    hub: &Arc<Hub>,
    registry: &Arc<BrowserTestingRegistry>,
) -> FrontDoor {
    let resolver: Arc<dyn KeyResolver> = Arc::new(ReplayKeys {
        seeded_api_key_hash: api_key_format::hash(&seeded_api_key()),
        minted_hash: api_key_format::hash(&minted_key()),
    });
    let auth = Arc::new(
        AuthState::new(FRONT_DOOR_SECRET.to_owned(), Some(resolver), PathBuf::new())
            .expect("auth state"),
    );
    let backend: SocketAddr = DEAD_BACKEND.parse().expect("the dead backend address");
    let pool = Pool::build(
        run_url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-callers-replay-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )
    .expect("a run database pool");
    let verifier = Arc::new(SessionCookieVerifier::new(Arc::new(pool)));
    let liveness: Arc<dyn CapabilityLiveness> = hub.clone();
    let state = FrontDoorState::new(backend, BackendState::Down, auth)
        .with_credential_home(home.to_path_buf())
        .with_session_cookies(verifier)
        .with_agent_authority(hub.clone())
        .with_browser_testing(BrowserTestingOwner::Native, registry.clone(), liveness);
    let table = RouteTable::new(&[family], &BTreeMap::new(), &state);
    FrontDoor::new(state, table)
}

fn bearer(value: &str) -> (String, String) {
    ("Authorization".to_owned(), format!("Bearer {value}"))
}

fn header(name: &str, value: &str) -> (String, String) {
    (name.to_owned(), value.to_owned())
}

fn cookie_header(token: &str) -> Vec<(String, String)> {
    vec![
        header("Cookie", &format!("gobby_session={token}")),
        header("Origin", ALLOWED_ORIGIN),
    ]
}

fn now_seconds() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("the clock is after the epoch")
            .as_secs(),
    )
    .expect("the clock fits in an i64")
}

/// The seeded principal a label names: its session and, for a run, its agent run.
fn seat(label: &str) -> Option<(&'static str, Option<&'static str>)> {
    match label {
        "live" => Some((LIVE_SESSION, Some(LIVE_RUN))),
        "done" => Some((DONE_SESSION, Some(DONE_RUN))),
        "ended" => Some((ENDED_SESSION, None)),
        "caller" => Some((CALLER_SESSION, None)),
        _ => None,
    }
}

/// A session-kind token for `session_id`, as Python's `issue_session_api_token` mints it.
fn session_token(session_id: &str, ttl_seconds: i64) -> String {
    mint_session_token(
        &SIGNING_KEY,
        session_id,
        PROJECT,
        MACHINE,
        now_seconds(),
        ttl_seconds,
    )
}

/// A run-kind token for `run_id` in `session_id`, as Python's `issue_agent_api_token` mints it.
fn run_token(run_id: &str, session_id: &str) -> String {
    let now = now_seconds();
    mint_agent_token(
        &SIGNING_KEY,
        &AgentTokenClaims {
            session_id,
            project_id: PROJECT,
            machine_id: MACHINE,
            iat: now,
            exp: now + TOKEN_TTL_SECONDS,
            agent_run_id: Some(run_id),
            managed_execution_id: None,
            kind: Some("agent_run"),
        },
    )
}

/// The headers a bound agent or session credential sends: the bearer, the identity headers and
/// the caller project. The unbound form sends the same identity without the project.
fn identity_headers(
    token: String,
    session_id: &str,
    run_id: Option<&str>,
    bound: bool,
) -> Vec<(String, String)> {
    let mut headers = vec![bearer(&token), header("X-Gobby-Session-Id", session_id)];
    if let Some(run_id) = run_id {
        headers.push(header("X-Gobby-Agent-Run-Id", run_id));
    }
    if bound {
        headers.push(header("X-Gobby-Project-Id", PROJECT));
    }
    headers
}

/// The headers the credential's recipe sends, or the reason the replay cannot build it
/// in-process. A cookie credential must already have its row in the run database, which
/// [`hub_run_database`] seeds.
fn credential_headers(
    credential: &str,
    home: &Path,
    registry: &BrowserTestingRegistry,
) -> Result<Vec<(String, String)>, String> {
    let (kind, label) = credential.split_once(':').unwrap_or((credential, ""));
    match (kind, label) {
        ("none", _) => Ok(vec![]),
        // "operator" is the label the recordings give the seeded API key. It is matched as recorded
        // data, not as a name the front door knows.
        ("operator", _) => Ok(vec![bearer(&seeded_api_key())]),
        ("break_glass", _) => {
            let value = std::fs::read_to_string(home.join("break_glass"))
                .expect("the replay wrote the break-glass file");
            Ok(vec![header("X-Gobby-Break-Glass", value.trim())])
        }
        ("api_key", "minted") => Ok(vec![bearer(&minted_key())]),
        ("cookie", "caller") => Ok(cookie_header(CALLER_COOKIE)),
        ("cookie_revoked", "caller") => Ok(cookie_header(REVOKED_COOKIE)),
        ("browser", "caller") => {
            let claims = AgentClaims {
                kind: SESSION_TOKEN_KIND.to_owned(),
                session_id: CALLER_SESSION.to_owned(),
                project_id: PROJECT.to_owned(),
                machine_id: MACHINE.to_owned(),
                agent_run_id: None,
                managed_execution_id: None,
                iat: now_seconds(),
                exp: now_seconds() + TOKEN_TTL_SECONDS,
            };
            Ok(cookie_header(&registry.mint(USER, &claims)))
        }
        ("session", label) => {
            let (session, _) = seat(label).ok_or_else(|| format!("no seeded seat {label}"))?;
            Ok(identity_headers(
                session_token(session, TOKEN_TTL_SECONDS),
                session,
                None,
                true,
            ))
        }
        ("agent_run", label) => {
            let (session, run) = seat(label).ok_or_else(|| format!("no seeded seat {label}"))?;
            let run = run.ok_or_else(|| format!("seat {label} has no agent run"))?;
            Ok(identity_headers(
                run_token(run, session),
                session,
                Some(run),
                true,
            ))
        }
        ("agent_run_unbound", label) => {
            let (session, run) = seat(label).ok_or_else(|| format!("no seeded seat {label}"))?;
            let run = run.ok_or_else(|| format!("seat {label} has no agent run"))?;
            Ok(identity_headers(
                run_token(run, session),
                session,
                Some(run),
                false,
            ))
        }
        ("invalid", "bearer_empty") => Ok(vec![header("Authorization", "Bearer")]),
        ("invalid", "bearer_garbage") => Ok(vec![bearer("callers-replay-garbage")]),
        ("invalid", "basic") => Ok(vec![header(
            "Authorization",
            &format!("Basic {}", base64_of("corpus:callers-replay-garbage")),
        )]),
        // The prefix and an unsigned random body with no further separator, as the recipe sends.
        ("invalid", "agent_bad_mac") => Ok(vec![bearer(
            "gobby-agent-v1.callers-replay-unsigned-token-body-0000000000000000000000",
        )]),
        ("invalid", "agent_expired") => {
            // The recording seeds a project, so the token names a real one and the refusal is
            // the expiry check's.
            let session = uuid::Uuid::new_v4().to_string();
            let token =
                mint_session_token(&SIGNING_KEY, &session, PROJECT, MACHINE, now_seconds(), -60);
            Ok(vec![bearer(&token)])
        }
        ("invalid", "cookie_unknown") => Ok(vec![header(
            "Cookie",
            &format!("gobby_session={UNKNOWN_COOKIE}"),
        )]),
        ("invalid", "api_key_unknown") => Ok(vec![bearer(&api_key_format::encode(&[9; 32]))]),
        ("invalid", "front_door_forged") => {
            Ok(vec![header("X-Gobby-Front-Door", "callers-replay-forged")])
        }
        ("invalid", "break_glass_wrong") => {
            Ok(vec![header("X-Gobby-Break-Glass", "callers-replay-wrong")])
        }
        _ => Err(format!("no native recipe for credential {credential}")),
    }
}

/// The caller class a recorded credential is admitted as on a route that answers the admitted
/// caller. A credential with no class here is never admitted by an admitted expectation.
fn expected_class(credential: &str) -> Option<CallerClass> {
    let kind = credential
        .split_once(':')
        .map_or(credential, |(kind, _)| kind);
    match kind {
        // "operator" is the recordings' label for a seeded API key, matched as recorded data.
        "operator" | "api_key" => Some(CallerClass::ApiKey),
        "break_glass" => Some(CallerClass::BreakGlass),
        "cookie" => Some(CallerClass::Browser),
        "browser" => Some(CallerClass::BrowserConfined),
        "agent_run" | "agent_run_unbound" | "session" => Some(CallerClass::Agent),
        _ => None,
    }
}

/// Whether Python's `AuthMiddleware` passes `path` on without authenticating it when the request
/// carries no browser cookie (`middleware/auth.py:34-56`, `88-92`). Such a request has no caller
/// class, whatever credential it sends; the recorded answer comes from the handler.
fn middleware_public(path: &str) -> bool {
    const PUBLIC_PATHS: [&str; 7] = [
        "/",
        "/api/health",
        "/api/admin/startup-progress",
        "/api/runtime/handshake/challenge",
        "/api/runtime/signed-request/nonce",
        "/favicon.ico",
        "/logo.png",
    ];
    const PUBLIC_PREFIXES: [&str; 3] = ["/api/auth", "/api/comms/webhooks", "/assets"];
    PUBLIC_PATHS.contains(&path)
        || PUBLIC_PREFIXES.iter().any(|prefix| {
            path == *prefix
                || path
                    .strip_prefix(prefix)
                    .is_some_and(|rest| rest.starts_with('/'))
        })
}

fn base64_of(text: &str) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bytes = text.as_bytes();
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for index in 0..4 {
            if index <= chunk.len() {
                let shift = 18 - 6 * index;
                out.push(ALPHABET[((n >> shift) & 0x3f) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// What the recording expects of a case.
#[derive(Debug, PartialEq, Eq)]
enum Expect {
    /// A CORS preflight: its status, text body and `access-control-` headers are compared.
    Preflight,
    /// An admission refusal, as Python's authentication layer wrote it: status, body and CORS
    /// headers are compared.
    Refusal,
    /// Admitted at the admission layer, with the answer that followed: the caller class is
    /// compared.
    Admitted,
}

/// Whether a recorded answer is one Python's authentication layer wrote. Its refusals render
/// `{error, code}`, with the code omitted when there is none; of its error-only bodies, only the
/// confinement refusals in `MIDDLEWARE_REFUSALS` are recorded. A route handler writes the other
/// shapes: a `detail` body, or a body with more keys, such as the handshake's claims mismatch.
fn is_admission_refusal(response: &Value) -> bool {
    let Some(body) = response.get("body").and_then(Value::as_object) else {
        return false;
    };
    if body.contains_key("code") {
        return body.contains_key("error")
            && body.keys().all(|key| key == "error" || key == "code");
    }
    body.len() == 1
        && body
            .get("error")
            .and_then(Value::as_str)
            .is_some_and(|text| MIDDLEWARE_REFUSALS.contains(&text))
}

fn expectation(case: &Case) -> Expect {
    let method = case
        .request
        .as_ref()
        .and_then(|request| request["method"].as_str());
    let response = case.response.clone().unwrap_or(Value::Null);
    if method == Some("OPTIONS") && case.cors_headers {
        Expect::Preflight
    } else if is_admission_refusal(&response) {
        Expect::Refusal
    } else {
        Expect::Admitted
    }
}

/// The `access-control-` headers as sorted name and value pairs.
fn cors_of<'a>(pairs: impl Iterator<Item = (&'a str, &'a str)>) -> Vec<(String, String)> {
    let mut cors: Vec<(String, String)> = pairs
        .filter(|(name, _)| name.starts_with("access-control-"))
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect();
    cors.sort();
    cors
}

/// A replayed case as the front door answered it.
struct Observed {
    status: u16,
    body: Value,
    cors: Vec<(String, String)>,
    /// Whether the probe family answered, so the class it names is the admission's.
    answered: bool,
    class: Option<String>,
}

/// The percent-encoded target of a recorded request: its path and query.
fn target(path: &str, query: &Value) -> String {
    let mut pairs = Vec::new();
    for (name, value) in query.as_object().into_iter().flatten() {
        let values: Vec<Value> = match value {
            Value::Array(items) => items.clone(),
            other => vec![other.clone()],
        };
        for item in values {
            let text = item
                .as_str()
                .map_or_else(|| item.to_string(), str::to_owned);
            pairs.push(format!("{}={}", percent(name), percent(&text)));
        }
    }
    if pairs.is_empty() {
        path.to_owned()
    } else {
        format!("{path}?{}", pairs.join("&"))
    }
}

fn percent(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                char::from(byte).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

/// The request a recorded case puts on the wire, every body placeholder expanded, and the
/// large-body sizes its answer is contracted with. The Host is the replay's, the credential's
/// headers come next, and the recorded request's own headers come last, as Python's template
/// headers do.
fn wire_request(spec: &Value, credential: &[(String, String)]) -> (Request<Body>, BTreeSet<usize>) {
    // The probe serves no recording, so only the request's placeholders expand.
    let (spec, _, lengths) =
        expand_body_placeholders(spec, Value::Null).expect("the request's placeholders expand");
    let method =
        Method::from_bytes(spec["method"].as_str().expect("method").as_bytes()).expect("a method");
    let uri = target(
        spec["path"].as_str().expect("path"),
        spec.get("query").unwrap_or(&Value::Null),
    );
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .body(match &spec["body"] {
            Value::Null => Body::empty(),
            Value::String(text) => Body::from(text.clone()),
            other => Body::from(other.to_string()),
        })
        .expect("a request");
    let map = request.headers_mut();
    map.insert("host", HeaderValue::from_static(HOST));
    for (name, value) in credential {
        map.insert(
            HeaderName::from_bytes(name.as_bytes()).expect("a header name"),
            HeaderValue::from_str(value).expect("a header value"),
        );
    }
    for (name, value) in spec["headers"].as_object().into_iter().flatten() {
        let value = value.as_str().expect("a recorded header value is text");
        map.insert(
            HeaderName::from_bytes(name.as_bytes()).expect("a header name"),
            HeaderValue::from_str(value).expect("a header value"),
        );
    }
    (request, lengths)
}

/// Sends one recorded case and contracts its answer, through the pair every replay leg uses.
async fn send(door: &FrontDoor, case: &Case, credential: &[(String, String)]) -> Observed {
    let spec = case
        .request
        .as_ref()
        .expect("an http case carries a request");
    let (request, lengths) = wire_request(spec, credential);
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let response = door.handle(request, peer, false).await;
    let status = response.status().as_u16();
    let cors_pairs: Vec<(String, String)> = response
        .headers()
        .iter()
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|value| (name.as_str().to_owned(), value.to_owned()))
        })
        .collect();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("a response body")
        .to_bytes();
    let body: Value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    let answered = body.get("admitted").is_some();
    let class = body
        .get("admitted")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let cors = cors_of(
        cors_pairs
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str())),
    );
    // A declared answer pointer addresses the body inside the response.
    let body = contract_body_placeholders(json!({ "body": body }), &lengths, &case.b64json_answers)
        ["body"]
        .take();
    Observed {
        status,
        body,
        cors,
        answered,
        class,
    }
}

/// A shared base64url-JSON vector (`tests/contracts/b64json_vectors.json`): its placeholder and
/// the value it encodes to.
fn b64json_vector(id: &str) -> (Value, String) {
    let path = v3_dir().join("../b64json_vectors.json");
    let file: Value =
        serde_json::from_slice(&std::fs::read(&path).expect("read vectors")).expect("json");
    let vector = file["vectors"]
        .as_array()
        .expect("vectors")
        .iter()
        .find(|vector| vector["id"] == id)
        .expect("the vector is present");
    (
        vector["placeholder"].clone(),
        vector["encoded"].as_str().expect("encoded").to_owned(),
    )
}

/// The generated text a `@large_body:40@` placeholder stands for.
const LARGE_40: &str = "synthetic large body text. synthetic lar";

#[tokio::test]
async fn a_callers_case_sends_its_body_placeholders_expanded() {
    let (placeholder, encoded) = b64json_vector("RT_PREFIX");
    let spec = json!({
        "method": "POST",
        "path": "/api/synthetic",
        "query": {"cursor": placeholder.clone(), "text": "@large_body:40@"},
        "headers": {},
        "body": {"cursor": placeholder, "text": "@large_body:40@"},
    });

    let (request, lengths) = wire_request(&spec, &[]);

    assert_eq!(lengths, BTreeSet::from([40]));

    let uri = request.uri().to_string();
    let sent = request.into_body().collect().await.expect("a body");
    let sent = String::from_utf8(sent.to_bytes().to_vec()).expect("utf-8");
    assert_eq!(
        sent,
        format!(r#"{{"cursor":"{encoded}","text":"{LARGE_40}"}}"#)
    );
    assert_eq!(
        uri,
        format!(
            "/api/synthetic?cursor={encoded}&text={}",
            LARGE_40.replace(' ', "%20")
        )
    );
}

/// Claims every path and answers an admitted request with the body it received.
struct EchoProbe;

impl RouteFamily<FrontDoorState> for EchoProbe {
    fn name(&self) -> &'static str {
        "callers_echo_probe"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &["/api"]
    }

    fn router(&self) -> Router<FrontDoorState> {
        Router::new().route(
            "/{*rest}",
            any(|request: Request<Body>| async { Response::new(request.into_body()) }),
        )
    }

    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Native
    }
}

static ECHO: EchoProbe = EchoProbe;

/// What [`send`] observes of a placeholder case that declares `answers`, through a door that
/// echoes the body it received. No database is reached.
async fn echoed(body: &Value, answers: &[&str]) -> Observed {
    let home = tempfile::tempdir().expect("a Gobby home");
    let door = door_over(
        &ECHO,
        home.path(),
        "postgresql://test@127.0.0.1:1/test",
        &Arc::new(Hub::seeded()),
        &Arc::new(BrowserTestingRegistry::new()),
    );
    let mut case = callers_cases().swap_remove(0);
    case.request = Some(json!({
        "method": "POST",
        "path": "/api/synthetic",
        "query": {},
        "headers": {"content-type": "application/json"},
        "body": body,
    }));
    case.b64json_answers = answers.iter().map(|&pointer| pointer.to_owned()).collect();
    send(&door, &case, &[bearer(&seeded_api_key())]).await
}

#[tokio::test]
async fn a_callers_answer_contracts_as_the_case_declares() {
    let (placeholder, encoded) = b64json_vector("RT_PREFIX");
    let body = json!({"cursor": placeholder, "text": "@large_body:40@"});

    let declared = echoed(&body, &["/response/body/cursor"]).await;
    let undeclared = echoed(&body, &[]).await;

    assert_eq!(
        (undeclared.status, &undeclared.body["cursor"]),
        (200, &Value::String(encoded)),
        "the door received the expanded value"
    );
    assert_eq!(undeclared.body["text"], "@large_body:40@");
    assert_eq!((declared.status, declared.body), (200, body));
}

/// The recorded `access-control-` headers, as sorted pairs.
fn recorded_cors(case: &Case) -> Vec<(String, String)> {
    let headers = case
        .response
        .as_ref()
        .and_then(|response| response.get("headers"))
        .and_then(Value::as_object);
    let pairs: Vec<(String, String)> = headers
        .into_iter()
        .flatten()
        .filter_map(|(name, value)| Some((name.to_ascii_lowercase(), value.as_str()?.to_owned())))
        .collect();
    cors_of(
        pairs
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str())),
    )
}

/// The credential a recording names. The loader's `Case` keeps the recorded request and response
/// but not the credential, so the recording file is read for that one key.
fn credential_of(case: &Case) -> String {
    recording(&case.name)["credential"]
        .as_str()
        .expect("a recorded credential")
        .to_owned()
}

/// The mismatch lines for one replayed case against an expected status and body, empty when
/// they agree. The CORS headers are compared too when the recording carries them.
fn compare_refusal(
    name: &str,
    expected: (u16, &Value),
    cors: Option<&[(String, String)]>,
    observed: &Observed,
) -> Vec<String> {
    let mut lines = Vec::new();
    if observed.status != expected.0 {
        lines.push(format!(
            "{name}: status recorded {} native {}",
            expected.0, observed.status
        ));
    }
    if &observed.body != expected.1 {
        lines.push(format!(
            "{name}: body recorded {} native {}",
            expected.1, observed.body
        ));
    }
    if let Some(cors) = cors
        && observed.cors != cors
    {
        lines.push(format!(
            "{name}: cors recorded {cors:?} native {:?}",
            observed.cors
        ));
    }
    lines
}

/// The mismatch lines for one replayed case, empty when the native answer agrees.
fn compare(case: &Case, credential: &str, observed: &Observed) -> Vec<String> {
    let response = case.response.as_ref().expect("a recorded response");
    let recorded_status = response["status"].as_u64().expect("a recorded status") as u16;
    let recorded_body = response.get("body").cloned().unwrap_or(Value::Null);
    match expectation(case) {
        Expect::Preflight | Expect::Refusal => {
            let cors = case.cors_headers.then(|| recorded_cors(case));
            compare_refusal(
                &case.name,
                (recorded_status, &recorded_body),
                cors.as_deref(),
                observed,
            )
        }
        Expect::Admitted => {
            let path = case
                .request
                .as_ref()
                .and_then(|request| request["path"].as_str())
                .unwrap_or_default();
            let class = if middleware_public(path) {
                None
            } else {
                expected_class(credential)
            };
            let expected = class.map(|class| format!("{class:?}"));
            if !observed.answered {
                vec![format!(
                    "{}: not admitted to the probe, native status {} body {}",
                    case.name, observed.status, observed.body
                )]
            } else if observed.class != expected {
                vec![format!(
                    "{}: class recorded {expected:?} native {:?} (status {}, body {})",
                    case.name, observed.class, observed.status, observed.body
                )]
            } else {
                Vec::new()
            }
        }
    }
}

/// The run database the class A verifier reads, with the schema applied and the user and the
/// cookie rows the callers recordings need. A logged-out cookie's row is removed again.
fn hub_run_database() -> (RunDatabase, postgres::Client) {
    let url = match database_url_for_tests() {
        Ok(url) => url,
        Err(DbUrlError::Unset) => panic!("DATABASE_URL must name the isolated test hub"),
        Err(error) => panic!("{error}"),
    };
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
        .expect("DATABASE_URL names the isolated test hub");
    let run = migrated_database(&guard).expect("start a migrated run database");
    let mut client = connect_readwrite_without_grant(run.url()).expect("connect the run database");
    client
        .execute(
            "INSERT INTO users (id, email, name, password_hash) \
             VALUES ($1::text::uuid, 'callers@example.test', 'Fixture', 'fixture')",
            &[&USER],
        )
        .expect("insert the user");
    insert_session(&mut client, CALLER_COOKIE);
    insert_session(&mut client, REVOKED_COOKIE);
    client
        .execute(
            "DELETE FROM auth_sessions WHERE token_hash = $1",
            &[&token_hash(REVOKED_COOKIE)],
        )
        .expect("log the revoked cookie out");
    (run, client)
}

/// Insert a live session row for `token`, as sign-in stores it.
fn insert_session(client: &mut postgres::Client, token: &str) {
    client
        .execute(
            "INSERT INTO auth_sessions (id, user_id, token_hash, expires_at) \
             VALUES (gen_random_uuid(), $1::text::uuid, $2, now() + interval '1 hour')",
            &[&USER, &token_hash(token)],
        )
        .expect("insert the session row");
}

/// The whole replay: every front-door callers case, its outcome and the cases it could not
/// build. A case is replayed once and compared once.
struct Replayed {
    replayed: usize,
    unbuilt: Vec<String>,
    mismatches: Vec<String>,
}

async fn replay_cases(
    cases: &[Case],
    door: &FrontDoor,
    home: &Path,
    registry: &BrowserTestingRegistry,
) -> Replayed {
    let mut outcome = Replayed {
        replayed: 0,
        unbuilt: Vec::new(),
        mismatches: Vec::new(),
    };
    for case in cases {
        let credential = credential_of(case);
        let headers = match credential_headers(&credential, home, registry) {
            Ok(headers) => headers,
            Err(reason) => {
                outcome
                    .unbuilt
                    .push(format!("{} ({credential}): {reason}", case.name));
                continue;
            }
        };
        let observed = send(door, case, &headers).await;
        outcome
            .mismatches
            .extend(compare(case, &credential, &observed));
        outcome.replayed += 1;
    }
    outcome
}

#[test]
fn recorded_callers_corpus_loads_through_the_pilot_loader() {
    let cases = callers_cases();
    assert!(!cases.is_empty(), "the loader found zero callers cases");
    let backend = cases.iter().filter(|case| case.target == "backend").count();
    assert_eq!(cases.len(), 302, "callers cases in the v3 manifest");
    assert_eq!(backend, 43, "callers cases with target backend");
}

/// The claims on the runtime-grant routes are tested in `admission_local/units.rs`, by
/// `only_code_index_claims_a_grant_route_and_for_every_admission`, so this test covers the signed
/// routes only.
#[test]
fn recorded_callers_signed_routes_are_claimed_by_no_family() {
    let home = Path::new("/nonexistent/gobby-home");
    let pool = Arc::new(
        Pool::build(
            "postgresql://test@127.0.0.1:1/test",
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-callers-replay-test".into(),
                acquire_timeout: Duration::from_secs(1),
            },
        )
        .expect("a lazy pool"),
    );
    let families = selectable(Some(&pool), home);
    let names: Vec<&str> = families.iter().map(|family| family.name()).collect();
    assert!(names.contains(&"runtime"), "the pool selects every family");
    let surfaces = surfaces();

    let mut claimed = Vec::new();
    let mut verified = Vec::new();
    let mut proxied = Vec::new();
    for (method, route) in signed_routes() {
        let method = Method::from_bytes(method.as_bytes()).expect("a signed method");
        let route = route.as_str();
        let start = claimed.len();
        for family in &families {
            for prefix in family.prefixes() {
                if under_prefix(route, prefix) {
                    claimed.push((family.name(), route, "prefix"));
                }
            }
        }
        for family in families.iter().chain(&surfaces) {
            if family.preflight_owned(&method, route) {
                claimed.push((family.name(), route, "preflight"));
            }
            // A route-table family's `claims` is consulted only for requests under its prefixes,
            // so it is asked there, with the admission an API key carries.
            if family
                .prefixes()
                .iter()
                .any(|prefix| under_prefix(route, prefix))
                && family.claims(&admitted_parts(&method, route))
            {
                claimed.push((family.name(), route, "claims"));
            }
            for claim in family.route_claims() {
                // An upgrade row that names no path takes every WebSocket upgrade; a signed route
                // is never one, so only a row naming a path is read for upgrades.
                let names_path = claim.path.names_path();
                if claim.matches(&method, route, false)
                    || (names_path && claim.matches(&method, route, true))
                {
                    claimed.push((family.name(), route, "claim row"));
                }
            }
        }
        let (excepted, rest): (Vec<_>, Vec<_>) =
            claimed.drain(start..).partition(|(name, _, _)| {
                NATIVELY_VERIFIED_SIGNED_ROUTES.contains(&(*name, method.as_str(), route))
            });
        let (held, rest): (Vec<_>, Vec<_>) = rest.into_iter().partition(|(name, _, _)| {
            PROXY_SERVED_SIGNED_ROUTES.contains(&(*name, method.as_str(), route))
        });
        claimed.extend(rest);
        proxied.extend(
            held.into_iter()
                .map(|(name, route, how)| (name, method.to_string(), route.to_owned(), how)),
        );
        verified.extend(
            excepted
                .into_iter()
                .map(|(name, route, how)| (name, method.to_string(), route.to_owned(), how)),
        );
    }

    assert_eq!(claimed, Vec::new());
    // Each exception must still be claimed, so a stale entry fails here too.
    assert_eq!(
        verified,
        [(
            "admin_lifecycle",
            "POST".to_owned(),
            "/api/admin/restart".to_owned(),
            "claim row"
        )]
    );
    // Each held route must still be claimed, and its family must still be served by the proxy
    // under the production backend selection, so the flip to Native fails here until the route
    // moves to the verified list.
    assert_eq!(
        proxied,
        [(
            "cron",
            "GET".to_owned(),
            "/api/admin/cron/protected-runs".to_owned(),
            "prefix"
        )]
    );
    let plan = activation_plan(&families, &BTreeMap::new());
    for (name, method, route) in PROXY_SERVED_SIGNED_ROUTES {
        let entry = plan
            .iter()
            .find(|entry| entry.family.name() == name)
            .expect("a held route's family is selected");
        assert_eq!(
            entry.backend,
            RouteBackend::Proxy,
            "{name} claims signed {method} {route} without verifying it natively"
        );
    }
}

/// The signed routes a native family may claim, because its admission hands the signature (MAC,
/// nonce freshness and replay) to a verifier and refuses before any handler runs. Every entry
/// needs a ruling: the R6 admin lifecycle family sends a signed restart through its
/// managed-activation port. GET `/api/admin/cron/protected-runs`, which no family verifies yet,
/// is held in [`PROXY_SERVED_SIGNED_ROUTES`].
const NATIVELY_VERIFIED_SIGNED_ROUTES: [(&str, &str, &str); 1] =
    [("admin_lifecycle", "POST", "/api/admin/restart")];

/// The signed routes a family claims while its production backend is still the proxy, so the
/// proxy forwards each signed request to Python, which verifies it. The Cron family claims
/// GET `/api/admin/cron/protected-runs` for its native handler; when its native signed arm lands,
/// the entry moves to [`NATIVELY_VERIFIED_SIGNED_ROUTES`] with the backend flip.
const PROXY_SERVED_SIGNED_ROUTES: [(&str, &str, &str); 1] =
    [("cron", "GET", "/api/admin/cron/protected-runs")];

/// The grant routes a family of `families` or `surfaces` claims without binding them: its
/// `claims` takes the route under one of its prefixes, a claim row answers it, or it owns the
/// preflight, while none of its `grant_requirements` names the route.
fn unbound_grant_claims(
    families: &[&'static dyn RouteFamily<FrontDoorState>],
    surfaces: &[&'static dyn RouteFamily<FrontDoorState>],
) -> Vec<(&'static str, &'static str, &'static str)> {
    let mut claimed = Vec::new();
    for route in GRANT_ROUTES {
        let method = Method::from_bytes(route.method.as_bytes()).expect("a grant method");
        let path = route.route;
        for family in families.iter().chain(surfaces) {
            let binds = family
                .grant_requirements()
                .iter()
                .any(|row| row_matches(row, &method, path));
            if binds {
                continue;
            }
            if family
                .prefixes()
                .iter()
                .any(|prefix| under_prefix(path, prefix))
                && family.claims(&admitted_parts(&method, path))
            {
                claimed.push((family.name(), path, "claims"));
            }
            if family.preflight_owned(&method, path) {
                claimed.push((family.name(), path, "preflight"));
            }
            for claim in family.route_claims() {
                let names_path = claim.path.names_path();
                if claim.matches(&method, path, false)
                    || (names_path && claim.matches(&method, path, true))
                {
                    claimed.push((family.name(), path, "claim row"));
                }
            }
        }
    }
    claimed
}

/// The runtime-grant row a synthetic family binds.
static BOUND_GRANT_ROW: [GrantRequirement; 1] = [GrantRequirement {
    method: Method::POST,
    path: "/api/embeddings",
    effectful: true,
    required: RequiredCapability {
        name: "embed",
        mode: Some("daemon"),
        operation: None,
    },
}];

/// A synthetic family under the embeddings prefix: it binds its rows and claims only them,
/// or binds none and claims everything.
struct GrantBinder {
    name: &'static str,
    rows: &'static [GrantRequirement],
}

impl RouteFamily<FrontDoorState> for GrantBinder {
    fn name(&self) -> &'static str {
        self.name
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/embeddings"]
    }

    fn router(&self) -> Router<FrontDoorState> {
        Router::new()
    }

    fn claims(&self, parts: &Parts) -> bool {
        self.rows.is_empty() || claims_row(parts, self.rows)
    }

    fn grant_requirements(&self) -> &'static [GrantRequirement] {
        self.rows
    }
}

/// R7: no family claims a grant route unless it binds the runtime-grant class for that route.
/// In production only the code-index family binds it. A family claims a grant route only on the
/// rows it binds.
#[test]
fn grant_routes_unclaimed_unless_runtime_grant_bound() {
    let home = Path::new("/nonexistent/gobby-home");
    let pool = Arc::new(
        Pool::build(
            "postgresql://test@127.0.0.1:1/test",
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-callers-replay-test".into(),
                acquire_timeout: Duration::from_secs(1),
            },
        )
        .expect("a lazy pool"),
    );
    let families = selectable(Some(&pool), home);
    assert!(families.iter().any(|family| family.name() == "runtime"));
    assert_eq!(unbound_grant_claims(&families, &surfaces()), Vec::new());

    static BINDER: GrantBinder = GrantBinder {
        name: "grant_binder",
        rows: &BOUND_GRANT_ROW,
    };
    static GREEDY: GrantBinder = GrantBinder {
        name: "grant_greedy",
        rows: &[],
    };
    assert_eq!(unbound_grant_claims(&[&BINDER], &[]), Vec::new());
    assert_eq!(
        unbound_grant_claims(&[&GREEDY], &[]),
        vec![
            ("grant_greedy", "/api/embeddings", "claims"),
            ("grant_greedy", "/api/embeddings/status", "claims"),
            ("grant_greedy", "/api/embeddings/doctor", "claims"),
        ]
    );
}

/// The code-index recordings on the runtime-grant routes, and whether each needs the graph
/// store. The invalidation is last, because it ends the project's selection.
#[cfg(unix)]
const CODE_INDEX_GRANT_CASES: [(&str, bool); 6] = [
    ("code_index_graph_clear_missing_project", false),
    ("code_index_graph_rebuild_unknown_project", false),
    ("code_index_invalidate_missing_project", false),
    ("code_index_graph_clear_ok", true),
    ("code_index_graph_rebuild_ok", true),
    ("code_index_invalidate_ok", false),
];

/// The front door's answer in the form a recording holds it.
#[cfg(unix)]
async fn recorded_form(door: &FrontDoor, request: Request<Body>) -> Value {
    let (status, headers, body) = crate::front_door::door_answer(door, request).await;
    let content_type = headers
        .get("content-type")
        .map(|value| value.to_str().expect("a text content type"));
    let body = serde_json::from_slice(&body)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&body).into_owned()));
    json!({
        "status": status.as_u16(),
        "headers": {"content-type": content_type},
        "body": body,
    })
}

/// Replays the recorded code-index requests that carry a runtime grant through the production
/// families and the grant table built from them.
///
/// Compare goes first on the same hub. It passes each request to the backend once and logs that
/// no native handler ran, and the recorded invalidation still finds its project afterwards.
/// Native then gives the recorded answers with no call to the backend. The request whose body is
/// a 422 is a 401 without its grant, so admission comes before the body.
#[cfg(unix)]
#[test]
fn code_index_grant_dispatch_matches_python() {
    use std::sync::atomic::Ordering;

    use code_index_support::projection::Projection;
    use code_index_support::{Fixture, PROJECT, runtime};
    use gobby_core::family::Extensions;
    use gobby_daemon::front_door::admission::grant::GrantService;
    use gobby_daemon::front_door::compare::{CompareLog, log_path};
    use gobby_test_support::falkor_store::isolated_falkor;

    use crate::common::recording_listener;
    use crate::front_door::code_index::{self, Callers, Grants, Presenter, signed};

    let fixture = Fixture::new();
    let home = fixture.home(true);
    let falkor = isolated_falkor().expect("the graph store's settings");
    let graph = falkor.is_some();
    if !graph {
        eprintln!("the recorded graph successes require GOBBY_TEST_FALKOR_PASSWORD");
    }
    let project = falkor.as_ref().map_or_else(
        || PROJECT.to_owned(),
        |falkor| fixture.projected_checkout(falkor),
    );
    let _projection = falkor.map(|falkor| Projection::new(&project, falkor));
    let cases: Vec<Value> = CODE_INDEX_GRANT_CASES
        .iter()
        .filter(|(_, needs_graph)| graph || !needs_graph)
        .map(|(name, _)| {
            let case = recording(name).to_string().replace(PROJECT, &project);
            serde_json::from_str(&case).expect("a recording of the fixture's project")
        })
        .collect();

    // The recorder sent an operator key beside the grant.
    let [caller, _] = Presenter::operators();
    let request = |case: &Value, granted: bool| {
        let spec = &case["request"];
        let route = code_index::GRANT_ROUTES
            .iter()
            .find(|route| spec["path"] == route.path)
            .expect("a recorded grant route");
        let grant = signed(&caller.grant(route.store, route.operation()));
        let mut headers = caller.headers(granted.then_some(grant.as_str()));
        if !spec["body"].is_null() {
            headers.push(header("content-type", "application/json"));
        }
        wire_request(spec, &headers).0
    };
    let callers = Callers::new();
    let door = |backend: SocketAddr, mode: RouteBackend| {
        callers.door(backend, &[("code_index", mode)], |mut state| {
            let grants: Arc<dyn GrantService> = Arc::new(Grants::Valid);
            let mut extensions = Extensions::new();
            extensions.insert(grants);
            state.context = Arc::new(fixture.context(home, extensions));
            state.compare_log = Some(Arc::new(CompareLog::open(home).expect("the compare log")));
            state
        })
    };

    let observed = runtime().block_on(async {
        let (backend, dials) = recording_listener(SocketAddr::from(([127, 0, 0, 1], 0))).await;
        let compare = door(backend, RouteBackend::Compare);
        let mut proxied = Vec::new();
        for case in &cases {
            proxied.push(recorded_form(&compare, request(case, true)).await);
        }
        let compare_dials = dials.load(Ordering::SeqCst);

        let door = door(backend, RouteBackend::Native);
        let invalid = cases
            .iter()
            .find(|case| case["response"]["status"] == 422)
            .expect("a recorded 422");
        let refused = recorded_form(&door, request(invalid, false)).await;
        let mut native = Vec::new();
        for case in &cases {
            native.push(recorded_form(&door, request(case, true)).await);
        }
        json!({
            "compare": proxied,
            "compare_dials": compare_dials,
            "without_grant": [refused["status"], refused["body"]["code"]],
            "native": native,
            "native_dials": dials.load(Ordering::SeqCst) - compare_dials,
        })
    });
    let log = std::fs::read_to_string(log_path(home)).expect("the compare log");
    let logged: Vec<Value> = log
        .lines()
        .map(|line| {
            let mut record: Value = serde_json::from_str(line).expect("a compare record");
            record
                .as_object_mut()
                .expect("a compare record is an object")
                .remove("ts");
            record
        })
        .collect();

    let expected = json!({
        "compare": vec![
            json!({
                "status": 200,
                "headers": {"content-type": "text/plain"},
                "body": "recorded",
            });
            cases.len()
        ],
        "compare_dials": cases.len(),
        "without_grant": [401, "missing_grant"],
        "native": cases.iter().map(|case| &case["response"]).collect::<Vec<_>>(),
        "native_dials": 0,
    });
    let skipped: Vec<Value> = cases
        .iter()
        .map(|case| {
            json!({
                "family": "code_index",
                "method": "POST",
                "path": case["request"]["path"],
                "outcome": "skipped",
                "native_status": null,
                "proxied_status": 200,
                "detail": null,
            })
        })
        .collect();
    assert_eq!((observed, logged), (expected, skipped));
}

#[cfg(unix)]
#[test]
fn recorded_callers_cases_replay_through_the_native_front_door() {
    let (run, client) = hub_run_database();
    drop(client);
    let home = tempfile::tempdir().expect("a Gobby home");
    let file = home.path().join("break_glass");
    std::fs::write(&file, BREAK_GLASS_VALUE).expect("break glass");
    owner_only(&file);
    write_capability_signing_key(home.path(), &SIGNING_KEY).expect("the signing key");
    let hub = Arc::new(Hub::seeded());
    let registry = Arc::new(BrowserTestingRegistry::new());
    let front: Vec<Case> = callers_cases()
        .into_iter()
        .filter(|case| case.target != "backend")
        .collect();
    assert_eq!(front.len(), 259, "front-door callers cases");
    let (excluded, cases): (Vec<Case>, Vec<Case>) =
        front.into_iter().partition(is_signed_or_grant_case);
    assert_eq!(
        excluded.len(),
        SIGNED_OR_GRANT_CASES,
        "front-door cases on a signed or runtime-grant route"
    );
    let url = run.url().to_owned();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a tokio runtime");
    let outcome = runtime.block_on(async {
        let door = door(home.path(), &url, &hub, &registry);
        replay_cases(&cases, &door, home.path(), &registry).await
    });
    run.teardown().expect("tear down the run database");
    eprintln!(
        "replayed {} of {} front-door callers cases; excluded {} on a signed or grant route",
        outcome.replayed,
        cases.len(),
        excluded.len()
    );
    eprintln!("not built: {}", outcome.unbuilt.len());
    for line in &outcome.unbuilt {
        eprintln!("not built: {line}");
    }
    eprintln!("mismatches: {}", outcome.mismatches.len());
    for line in &outcome.mismatches {
        eprintln!("{line}");
    }
    assert_eq!(
        outcome.replayed + outcome.unbuilt.len(),
        cases.len(),
        "every front-door case is replayed or named as not built"
    );
    assert!(
        outcome.unbuilt.is_empty(),
        "{} cases could not be built in-process: {:?}",
        outcome.unbuilt.len(),
        outcome.unbuilt
    );
    assert!(
        outcome.mismatches.is_empty(),
        "{} native disagreements: {:?}",
        outcome.mismatches.len(),
        outcome.mismatches
    );
}
