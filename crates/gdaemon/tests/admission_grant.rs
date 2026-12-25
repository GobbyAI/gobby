//! The runtime-grant caller class against Python's `AuthService.authenticate` grant branch
//! (auth_service.py:362-411), `present_or_reject`, `bearer_matches_grant` and
//! `identity_headers_match` (grant_auth.py:199-292), with the precedence, authority classes
//! and refusal ownership of rulings R14, R26 and R36.
//!
//! Every case runs through `FrontDoor::handle` with the backend down and a recording stub at
//! the proxy target, so a native answer is proven by an empty forward record. The test
//! claimant binds a synthetic copy of three `_GRANT_ROUTES` rows. In production only the
//! code-index family binds the class.

#[path = "support/grant_claimant.rs"]
pub(crate) mod grant_claimant;

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::anyhow;
use axum::Router;
use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode};
use axum::routing::any;
use bytes::Bytes;
use gobby_ai::AiFamily;
use gobby_ai::llm::status::{VoiceAudioStatus, VoiceStatusSource, VoiceStatusUnavailable};
use gobby_core::admission::grant::{
    BrokerOperation, GrantBearer, GrantRequirement, RequiredCapability, RuntimeGrantCaller,
    capability_matches, claims_row,
};
use gobby_core::admission::{self, Admission, AgentClaims, Caller, CallerClass, Refusal};
use gobby_core::api_key_format;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::lifecycle::{
    ActivationEntry, StopMode, activate_families, deactivate_families,
};
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions as ContextExtensions, FamilyContext,
    config_channel,
};
use gobby_core::grant::presentation::sign_grant;
use gobby_core::grant::{
    AiCapability, BrokerOperation as OfferedOperation, EXPECTED_API_CONTRACT, FalkorCapability,
    GRANT_VERSION, GrantBundle, GrantCapabilities, GrantDeployment, GrantPrincipal,
    PostgresCapability, PrincipalKind, QdrantCapability, encode_grant_header,
    expected_schema_identity,
};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::{
    BoxFut, Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim, RouteFamily,
};
use gobby_daemon::front_door::admission::agent::{
    AgentAuthority, AuthorityUnavailable, HubAgentAuthority, LookupError,
};
use gobby_daemon::front_door::admission::browser::{
    BrowserTestingOwner, BrowserTestingRegistry, CapabilityLiveness,
};
use gobby_daemon::front_door::admission::grant::{
    FamilyGrantService, GrantContext, GrantService, GrantTable, GrantTableError,
    bearer_matches_grant, identity_headers_match,
};
use gobby_daemon::front_door::admission::grant_route::GRANT_ROUTES;
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::internal_call::VerifiedCredential;
use gobby_daemon::front_door::registry::{FAMILIES, selectable, surfaces};
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::ui_serving::UI;
use gobby_daemon::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};
use gobby_test_support::credentials::{
    AgentTokenClaims, mint_agent_token, write_capability_signing_key,
};
use grant_claimant::{EMBED, EMBED_STATUS, GrantClaimant, INVALIDATE, INVALIDATE_OPERATION, ROWS};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use serde_json::{Value, json};
use tokio::net::TcpListener;

use crate::admission_local::{BREAK_GLASS, CredentialHome};
use crate::ai_family_shells::catalog_state;

const HOST: &str = "127.0.0.1:60887";
const LOOPBACK_PEER: &str = "127.0.0.1:4100";
const BACKEND: &str = "backend";

const KEY: [u8; 32] = [7; 32];
const SECRET: &str = "grant-signing-secret-for-admission-tests";
const TOKEN: &str = "deploytoken00001";
const EPOCH: i64 = 3;

const PROJECT: &str = "4b000000-0000-4000-8000-000000000001";
const OTHER_PROJECT: &str = "4b000000-0000-4000-8000-000000000002";
const SESSION: &str = "4a000000-0000-4000-8000-000000000001";
const OTHER_SESSION: &str = "4a000000-0000-4000-8000-000000000002";
const MACHINE: &str = "4c000000-0000-4000-8000-000000000001";
const LOCAL_MACHINE: &str = "4c000000-0000-4000-8000-000000000009";
const RUN: &str = "4d000000-0000-4000-8000-000000000001";
const OTHER_RUN: &str = "4d000000-0000-4000-8000-000000000002";
const EXECUTION: &str = "4e000000-0000-4000-8000-000000000001";

/// The identity every well-formed API key resolves to.
const KEY_USER: &str = "user-1";
const KEY_MACHINE: &str = "machine-1";
const KEY_ID: &str = "key-1";

/// A legacy (unbound) matrix route a native family claims.
const LEGACY: &str = "/api/mcp/tools/call";
/// A grant route no family binds.
const UNBOUND_GRANT: &str = "/api/llm/status";

fn now() -> i64 {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is after the epoch");
    i64::try_from(elapsed.as_secs()).expect("seconds fit in i64")
}

// ---------------------------------------------------------------------------------------------
// Fakes
// ---------------------------------------------------------------------------------------------

/// An agent authority answering one liveness and one session-resolution outcome. Its legacy
/// methods read a failed query as Python does: not live, and unresolved.
#[derive(Clone, Copy)]
struct Agents {
    live: Result<bool, LookupError>,
    resolve: Result<Option<&'static str>, LookupError>,
}

impl Agents {
    fn live() -> Self {
        Self {
            live: Ok(true),
            resolve: Ok(Some(SESSION)),
        }
    }
}

impl AgentAuthority for Agents {
    fn is_live<'a>(
        &'a self,
        _claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        let live = match self.live {
            Ok(live) => Ok(live),
            Err(LookupError::Query) => Ok(false),
            Err(LookupError::Pool) => Err(AuthorityUnavailable),
        };
        Box::pin(async move { live })
    }

    fn resolve_session<'a>(
        &'a self,
        _reference: &'a str,
        _project_id: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, AuthorityUnavailable>> {
        let resolved = match self.resolve {
            Ok(resolved) => Ok(resolved.map(str::to_owned)),
            Err(LookupError::Query) => Ok(None),
            Err(LookupError::Pool) => Err(AuthorityUnavailable),
        };
        Box::pin(async move { resolved })
    }

    fn liveness<'a>(&'a self, _claims: &'a AgentClaims) -> BoxFut<'a, Result<bool, LookupError>> {
        let live = self.live;
        Box::pin(async move { live })
    }

    fn resolve_session_checked<'a>(
        &'a self,
        _reference: &'a str,
        _project_id: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, LookupError>> {
        let resolved = self.resolve.map(|resolved| resolved.map(str::to_owned));
        Box::pin(async move { resolved })
    }
}

/// A grant service with the test signing context and one revocation outcome.
#[derive(Clone, Copy)]
struct Grants {
    context: bool,
    revoked: Result<bool, LookupError>,
}

impl Grants {
    fn ready() -> Self {
        Self {
            context: true,
            revoked: Ok(false),
        }
    }
}

impl GrantService for Grants {
    fn context(&self) -> BoxFut<'_, Result<Option<GrantContext>, LookupError>> {
        Box::pin(async {
            Ok(self.context.then(|| GrantContext {
                deployment_token: TOKEN.to_owned(),
                fencing_epoch: EPOCH,
                signing_secret: SECRET.to_owned(),
                local_machine_id: Some(LOCAL_MACHINE.to_owned()),
            }))
        })
    }

    fn principal_revoked<'a>(
        &'a self,
        _grant: &'a GrantBundle,
    ) -> BoxFut<'a, Result<bool, LookupError>> {
        let revoked = self.revoked;
        Box::pin(async move { revoked })
    }
}

/// Resolves every well-formed key to one identity, or fails every lookup.
struct Keys {
    fail: bool,
}

impl KeyResolver for Keys {
    fn resolve<'a>(&'a self, _key_hash: &'a str) -> ResolveFuture<'a> {
        let fail = self.fail;
        Box::pin(async move {
            if fail {
                return Err(anyhow!("the key resolver is down"));
            }
            Ok(Some(KeyIdentity {
                user_id: KEY_USER.into(),
                machine_id: KEY_MACHINE.into(),
                key_id: KEY_ID.into(),
            }))
        })
    }
}

struct Live;

impl CapabilityLiveness for Live {
    fn try_is_live<'a>(
        &'a self,
        _claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async { Ok(true) })
    }
}

/// A native family claiming the legacy matrix route.
struct Legacy {
    served: Arc<Mutex<Vec<String>>>,
}

impl RouteFamily<FrontDoorState> for Legacy {
    fn name(&self) -> &'static str {
        "grant_legacy"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/mcp", "/api/llm"]
    }

    fn router(&self) -> Router<FrontDoorState> {
        let served = Arc::clone(&self.served);
        let handler = move |request: Request<Body>| {
            let served = Arc::clone(&served);
            async move {
                let (parts, _) = request.into_parts();
                served
                    .lock()
                    .expect("served record")
                    .push(grant_claimant::summary(admission::of(&parts)));
                grant_claimant::NATIVE
            }
        };
        Router::new()
            .route(LEGACY, any(handler.clone()))
            .route(UNBOUND_GRANT, any(handler))
    }

    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Native
    }

    fn claims(&self, _parts: &Parts) -> bool {
        true
    }
}

// ---------------------------------------------------------------------------------------------
// The door
// ---------------------------------------------------------------------------------------------

/// A Gobby home holding the break-glass credential and the capability signing key.
fn home() -> CredentialHome {
    let home = CredentialHome::new(BREAK_GLASS);
    write_capability_signing_key(home.path(), &KEY).expect("write the signing key");
    home
}

type Seen = Arc<Mutex<Vec<String>>>;

async fn recording_backend() -> (SocketAddr, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("stub backend");
    let addr = listener.local_addr().expect("stub backend address");
    let seen: Seen = Arc::default();
    let record = Arc::clone(&seen);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let record = Arc::clone(&record);
            tokio::spawn(async move {
                let service = service_fn(move |request: Request<Incoming>| {
                    record
                        .lock()
                        .expect("backend record")
                        .push(request.uri().path().to_owned());
                    async {
                        Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(
                            BACKEND.as_bytes(),
                        ))))
                    }
                });
                let _ = server_http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (addr, seen)
}

fn take(seen: &Seen) -> Vec<String> {
    std::mem::take(&mut *seen.lock().expect("backend record"))
}

/// How one door is configured.
struct Setup {
    agents: Option<Arc<dyn AgentAuthority>>,
    grants: Option<Grants>,
    fail_keys: bool,
    claimant_backend: RouteBackend,
    class_b: Option<Arc<BrowserTestingRegistry>>,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            agents: Some(Arc::new(Agents::live())),
            grants: Some(Grants::ready()),
            fail_keys: false,
            claimant_backend: RouteBackend::Native,
            class_b: None,
        }
    }
}

/// The families of a door and what reached them.
struct Door {
    door: FrontDoor,
    claimant: &'static GrantClaimant,
    legacy: Arc<Mutex<Vec<String>>>,
    seen: Seen,
}

impl Door {
    async fn new(home: &CredentialHome, setup: Setup) -> Self {
        let (backend, seen) = recording_backend().await;
        let claimant = GrantClaimant::leak("grant_claimant");
        let legacy_served: Arc<Mutex<Vec<String>>> = Arc::default();
        let legacy: &'static Legacy = Box::leak(Box::new(Legacy {
            served: Arc::clone(&legacy_served),
        }));
        let families: [&'static dyn RouteFamily<FrontDoorState>; 2] = [claimant, legacy];
        let resolver: Arc<dyn KeyResolver> = Arc::new(Keys {
            fail: setup.fail_keys,
        });
        let auth = Arc::new(
            AuthState::new("boot-secret".into(), Some(resolver), Default::default())
                .expect("auth state"),
        );
        let mut state = FrontDoorState::new(backend, BackendState::Down, auth);
        state.credential_home = Some(Arc::from(home.path()));
        state.agent_authority = setup.agents;
        state.context = Arc::new(context(
            GrantTable::build(&families, &surfaces()).expect("the claimant's table builds"),
            setup.grants,
            ContextExtensions::new(),
        ));
        if let Some(registry) = setup.class_b {
            state =
                state.with_browser_testing(BrowserTestingOwner::Native, registry, Arc::new(Live));
        }
        let routes = BTreeMap::from([("grant_claimant".to_owned(), setup.claimant_backend)]);
        let table = RouteTable::new(&families, &routes, &state);
        Self {
            door: FrontDoor::new(state, table),
            claimant,
            legacy: legacy_served,
            seen,
        }
    }

    /// The status and body a loopback client saw, what the native handlers recorded, and the
    /// paths that reached the backend.
    async fn send(
        &self,
        method: Method,
        path: &str,
        pairs: &[(&str, &str)],
    ) -> ((u16, Value), Vec<String>, Vec<String>) {
        let peer: SocketAddr = LOOPBACK_PEER.parse().expect("a fixture peer");
        let response = self
            .door
            .handle(request(method, path, pairs), peer, false)
            .await;
        let status = response.status().as_u16();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("response body")
            .to_bytes();
        let body = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
        let mut served: Vec<String> = self
            .claimant
            .take_served()
            .into_iter()
            .map(|(summary, _)| summary)
            .collect();
        served.extend(std::mem::take(
            &mut *self.legacy.lock().expect("served record"),
        ));
        ((status, body), served, take(&self.seen))
    }
}

fn context(
    table: GrantTable,
    grants: Option<Grants>,
    mut extensions: ContextExtensions,
) -> FamilyContext {
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    extensions.insert(table);
    if let Some(grants) = grants {
        let service: Arc<dyn GrantService> = Arc::new(grants);
        extensions.insert(service);
    }
    FamilyContext::new(ContextParts {
        publisher: Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default())),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: None,
        config,
        home: std::path::PathBuf::new(),
        degraded: DegradedServices::default(),
        config_publisher,
        startup: None,
        extensions,
    })
}

fn request(method: Method, path: &str, pairs: &[(&str, &str)]) -> Request<Body> {
    let mut headers = HeaderMap::new();
    headers.insert("host", HeaderValue::from_static(HOST));
    for (name, value) in pairs {
        headers.append(
            axum::http::HeaderName::from_bytes(name.as_bytes()).expect("a fixture header name"),
            HeaderValue::from_str(value).expect("a fixture header value"),
        );
    }
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .body(Body::empty())
        .expect("a request");
    *request.headers_mut() = headers;
    request
}

// ---------------------------------------------------------------------------------------------
// Credentials and grants
// ---------------------------------------------------------------------------------------------

fn api_key() -> String {
    format!("Bearer {}", api_key_format::generate())
}

fn agent_token(kind: &str, run: Option<&str>, execution: Option<&str>) -> String {
    let token = mint_agent_token(
        &KEY,
        &AgentTokenClaims {
            session_id: SESSION,
            project_id: PROJECT,
            machine_id: MACHINE,
            iat: now() - 60,
            exp: now() + 3600,
            agent_run_id: run,
            managed_execution_id: execution,
            kind: Some(kind),
        },
    );
    format!("Bearer {token}")
}

fn run_bearer() -> String {
    agent_token("agent_run", Some(RUN), None)
}

/// The identity headers a run bearer binds on a matrix route that binds identity.
fn run_headers(bearer: &str) -> Vec<(&str, &str)> {
    vec![
        ("authorization", bearer),
        ("x-gobby-project-id", PROJECT),
        ("x-gobby-session-id", SESSION),
        ("x-gobby-agent-run-id", RUN),
    ]
}

fn principal(kind: PrincipalKind, machine: &str) -> GrantPrincipal {
    GrantPrincipal {
        kind,
        machine_id: machine.to_owned(),
        project_id: PROJECT.to_owned(),
        execution_id: None,
        session_id: None,
        code_overlay_project_id: None,
    }
}

/// The interactive, session-less principal an operator presents for `machine`.
fn operator(machine: &str) -> GrantPrincipal {
    principal(PrincipalKind::Interactive, machine)
}

/// The run principal a run bearer presents.
fn run_principal() -> GrantPrincipal {
    GrantPrincipal {
        execution_id: Some(RUN.to_owned()),
        session_id: Some(SESSION.to_owned()),
        ..principal(PrincipalKind::AgentRun, MACHINE)
    }
}

fn capabilities() -> GrantCapabilities {
    GrantCapabilities {
        postgres: PostgresCapability::Unavailable {},
        falkordb: FalkorCapability::Unavailable {},
        qdrant: QdrantCapability::Brokered {
            operations: vec![offered(INVALIDATE_OPERATION)],
        },
        embed: AiCapability::Daemon {},
        text_generate: AiCapability::Unavailable {},
        tool_chat: AiCapability::Unavailable {},
        audio_transcribe: AiCapability::Unavailable {},
        broker_operations: Vec::new(),
    }
}

fn offered(operation: BrokerOperation) -> OfferedOperation {
    OfferedOperation {
        name: operation.kind.to_owned(),
        method: operation.method.to_owned(),
        path: operation.path.to_owned(),
    }
}

fn bundle(principal: GrantPrincipal) -> GrantBundle {
    GrantBundle {
        version: GRANT_VERSION,
        api_contract: EXPECTED_API_CONTRACT,
        config_revision: 1,
        deployment: GrantDeployment {
            token: TOKEN.to_owned(),
            fencing_epoch: EPOCH,
        },
        schema_identity: expected_schema_identity(),
        principal,
        capabilities: capabilities(),
        issued_at: now() - 10,
        expires_at: now() + 3600,
        payload_checksum: String::new(),
        signature: String::new(),
    }
}

/// The header value of `bundle`, signed with the test secret.
fn header(bundle: &GrantBundle) -> String {
    let signed = sign_grant(bundle, SECRET.as_bytes()).expect("sign the grant");
    encode_grant_header(&signed).expect("encode the grant")
}

/// A grant lacking the `embed` capability every claimant row but one requires.
fn without_embed(principal: GrantPrincipal) -> GrantBundle {
    let mut grant = bundle(principal);
    grant.capabilities.embed = AiCapability::Unavailable {};
    grant
}

fn with_grant<'a>(grant: &'a str, mut pairs: Vec<(&'a str, &'a str)>) -> Vec<(&'a str, &'a str)> {
    pairs.push(("x-gobby-runtime-grant", grant));
    pairs
}

// ---------------------------------------------------------------------------------------------
// Expected answers
// ---------------------------------------------------------------------------------------------

type Outcome = ((u16, Value), Vec<String>, Vec<String>);

/// A native refusal: nothing served, nothing forwarded.
fn refused(status: u16, code: &str, message: &str) -> Outcome {
    (
        (status, json!({"error": message, "code": code})),
        vec![],
        vec![],
    )
}

const REJECTED: &str = "Request rejected";
const LOGIN: &str = "Authentication required. CLI clients need an API key in bootstrap.yaml \
     and gdaemon (run 'gobby auth login'). Browsers: log in.";

fn missing_auth() -> Outcome {
    refused(401, "missing_auth", LOGIN)
}

fn typed_503() -> Outcome {
    refused(503, "runtime_grant_authority_unavailable", REJECTED)
}

fn served(summary: &str) -> Outcome {
    (
        (200, Value::String("native".into())),
        vec![summary.into()],
        vec![],
    )
}

fn operator_served() -> Outcome {
    served(&format!("grant Interactive {PROJECT} operator {KEY_ID}"))
}

fn run_served() -> Outcome {
    served(&format!("grant AgentRun {PROJECT} agent agent_run"))
}

struct FixtureVoiceStatus;

impl VoiceStatusSource for FixtureVoiceStatus {
    fn status(&self) -> BoxFut<'_, Result<VoiceAudioStatus, VoiceStatusUnavailable>> {
        Box::pin(async { Ok(VoiceAudioStatus::default()) })
    }
}

#[tokio::test]
async fn native_ai_rows_check_runtime_grants_before_dispatch() {
    let model = "fixture-embedding";
    let family: &'static dyn RouteFamily<FrontDoorState> = Box::leak(Box::new(
        AiFamily::new(catalog_state(
            json!({"ai.embeddings.model": model, "ai.embeddings.dim": 2}),
            None,
        ))
        .with_voice_source(Arc::new(FixtureVoiceStatus)),
    ));
    let code_index = FAMILIES
        .iter()
        .copied()
        .find(|family| family.name() == "code_index")
        .expect("the code-index family is registered");
    let families = [family, code_index];
    let grants = GrantTable::build(&families, &surfaces()).expect("AI grant table builds");
    let mut extensions = ContextExtensions::new();
    extensions.insert(FamilyGrantService {
        family: "ai",
        service: Arc::new(Grants::ready()),
    });
    let context = Arc::new(context(grants, None, extensions));
    let entries = [ActivationEntry {
        family,
        backend: RouteBackend::Native,
    }];
    let budget = Duration::from_secs(1);
    activate_families(&entries, &context, budget)
        .await
        .expect("AI activates with the synthetic Voice probe");

    let (backend, forwarded) = recording_backend().await;
    let auth = AuthState::new(
        "fixture-ai-front-door".into(),
        Some(Arc::new(Keys { fail: false })),
        Default::default(),
    )
    .expect("fixture auth");
    let mut state = FrontDoorState::new(backend, BackendState::Down, Arc::new(auth));
    state.context = context;
    let routes = BTreeMap::from([
        ("ai".to_owned(), RouteBackend::Native),
        ("code_index".to_owned(), RouteBackend::Native),
    ]);
    let table = RouteTable::new(&families, &routes, &state);
    let door = FrontDoor::new(state, table);
    let peer = LOOPBACK_PEER.parse().expect("fixture peer");
    let key = api_key();
    let mut grant = bundle(operator(KEY_MACHINE));
    grant.capabilities.text_generate = AiCapability::Daemon {};
    grant.capabilities.tool_chat = AiCapability::Daemon {};
    let accepted = header(&grant);
    grant.capabilities.embed = AiCapability::Unavailable {};
    grant.capabilities.text_generate = AiCapability::Unavailable {};
    grant.capabilities.tool_chat = AiCapability::Unavailable {};
    let denied = header(&grant);

    // Empty POST bodies exercise native validation without contacting any provider.
    for (method, path, expected_status, field, value) in [
        (
            Method::POST,
            "/api/embeddings",
            StatusCode::UNPROCESSABLE_ENTITY,
            "/detail/0/type",
            json!("missing"),
        ),
        (
            Method::GET,
            "/api/embeddings/status",
            StatusCode::OK,
            "/model",
            json!(model),
        ),
        (
            Method::GET,
            "/api/embeddings/doctor",
            StatusCode::OK,
            "/dim",
            json!(2),
        ),
        (
            Method::GET,
            "/api/llm/status",
            StatusCode::OK,
            "/capabilities/audio_transcribe/available",
            json!(false),
        ),
        (
            Method::POST,
            "/api/llm/generate",
            StatusCode::UNPROCESSABLE_ENTITY,
            "/detail/0/type",
            json!("missing"),
        ),
        (
            Method::POST,
            "/api/llm/chat/completions",
            StatusCode::UNPROCESSABLE_ENTITY,
            "/detail/0/type",
            json!("json_invalid"),
        ),
    ] {
        for (grant, code) in [
            (None, "missing_grant"),
            (Some(denied.as_str()), "wrong_capability"),
        ] {
            let mut headers = vec![("authorization", key.as_str())];
            if let Some(grant) = grant {
                headers = with_grant(grant, headers);
            }
            let response = door
                .handle(request(method.clone(), path, &headers), peer, false)
                .await;
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {path}"
            );
            let body = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .expect("small grant refusal");
            let body: Value = serde_json::from_slice(&body).expect("structured grant refusal");
            assert_eq!(body["code"], code, "{method} {path}: {body}");
            assert!(
                take(&forwarded).is_empty(),
                "refusal forwarded {method} {path}"
            );
        }

        let headers = with_grant(&accepted, vec![("authorization", key.as_str())]);
        let response = door
            .handle(request(method.clone(), path, &headers), peer, false)
            .await;
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("bounded native AI response");
        assert_eq!(
            status,
            expected_status,
            "{method} {path} with a valid grant: {}",
            String::from_utf8_lossy(&body),
        );
        let body: Value = serde_json::from_slice(&body).expect("structured native AI response");
        assert_eq!(body.pointer(field), Some(&value), "{method} {path}: {body}");
        assert!(
            take(&forwarded).is_empty(),
            "native dispatch forwarded {method} {path}"
        );
    }

    let headers = with_grant(&accepted, vec![("authorization", key.as_str())]);
    let response = door
        .handle(request(Method::POST, INVALIDATE, &headers), peer, false)
        .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .expect("small code-index refusal");
    let body: Value = serde_json::from_slice(&body).expect("structured code-index refusal");
    assert_eq!(body["code"], "missing_grant");
    assert!(take(&forwarded).is_empty());

    let stopped = deactivate_families(
        &entries,
        StopMode::Stop,
        tokio::time::Instant::now() + budget,
    )
    .await;
    assert!(stopped.is_empty(), "AI teardown completes");
}

// ---------------------------------------------------------------------------------------------
// R26: authority classes and refusal ownership
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn bound_grant_route_refuses_without_proxy() {
    let home = home();
    let door = Door::new(&home, Setup::default()).await;
    let key = api_key();
    let grant = header(&bundle(operator(KEY_MACHINE)));
    assert_eq!(
        door.send(Method::POST, EMBED, &[]).await,
        missing_auth(),
        "no credential"
    );
    assert_eq!(
        door.send(Method::POST, EMBED, &[("authorization", key.as_str())])
            .await,
        refused(401, "missing_grant", REJECTED),
        "no grant header"
    );
    assert_eq!(
        door.send(
            Method::POST,
            EMBED,
            &with_grant(&grant, vec![("authorization", key.as_str())])
        )
        .await,
        operator_served(),
        "a valid operator grant is admitted natively"
    );
}

#[tokio::test]
async fn bound_grant_liveness_outage_is_typed_503() {
    let home = home();
    let grant = header(&bundle(run_principal()));
    let bearer = run_bearer();
    for failure in [LookupError::Pool, LookupError::Query] {
        let door = Door::new(
            &home,
            Setup {
                agents: Some(Arc::new(Agents {
                    live: Err(failure),
                    ..Agents::live()
                })),
                ..Setup::default()
            },
        )
        .await;
        assert_eq!(
            door.send(
                Method::POST,
                EMBED,
                &with_grant(&grant, run_headers(&bearer))
            )
            .await,
            typed_503(),
            "{failure:?}"
        );
    }
    // The hub authority itself, with a hub that cannot be reached.
    let door = Door::new(
        &home,
        Setup {
            agents: Some(Arc::new(HubAgentAuthority::new(unreachable_pool()))),
            ..Setup::default()
        },
    )
    .await;
    assert_eq!(
        door.send(
            Method::POST,
            EMBED,
            &with_grant(&grant, run_headers(&bearer))
        )
        .await,
        typed_503()
    );
}

#[tokio::test]
async fn bound_grant_key_read_error_is_typed_503() {
    let grant = header(&bundle(run_principal()));
    let bearer = run_bearer();
    // A key path that exists but is not a readable key file.
    let unreadable = CredentialHome::new(BREAK_GLASS);
    std::fs::create_dir(unreadable.path().join("capability_signing_key"))
        .expect("a directory at the key path");
    let door = Door::new(&unreadable, Setup::default()).await;
    assert_eq!(
        door.send(
            Method::POST,
            EMBED,
            &with_grant(&grant, run_headers(&bearer))
        )
        .await,
        typed_503()
    );
    // A missing key leaves the token unverifiable: 401 missing_auth, as in Python.
    let missing = CredentialHome::new(BREAK_GLASS);
    let door = Door::new(&missing, Setup::default()).await;
    assert_eq!(
        door.send(
            Method::POST,
            EMBED,
            &with_grant(&grant, run_headers(&bearer))
        )
        .await,
        missing_auth()
    );
}

#[tokio::test]
async fn bound_grant_resolver_error_is_typed_503() {
    let home = home();
    let grant = header(&bundle(run_principal()));
    let bearer = run_bearer();
    // A session reference other than the claimed id is resolved; a failed resolution is the
    // typed 503, never an unresolved reference.
    let pairs = vec![
        ("authorization", bearer.as_str()),
        ("x-gobby-project-id", PROJECT),
        ("x-gobby-session-id", "#41"),
        ("x-gobby-agent-run-id", RUN),
    ];
    for failure in [LookupError::Pool, LookupError::Query] {
        let door = Door::new(
            &home,
            Setup {
                agents: Some(Arc::new(Agents {
                    resolve: Err(failure),
                    ..Agents::live()
                })),
                ..Setup::default()
            },
        )
        .await;
        assert_eq!(
            door.send(Method::POST, EMBED, &with_grant(&grant, pairs.clone()))
                .await,
            typed_503(),
            "{failure:?}"
        );
    }
}

#[tokio::test]
async fn bound_grant_revocation_outage_is_typed_503() {
    let home = home();
    let key = api_key();
    let operator_grant = header(&bundle(operator(KEY_MACHINE)));
    let run_grant = header(&bundle(run_principal()));
    let bearer = run_bearer();
    for failure in [LookupError::Pool, LookupError::Query] {
        let door = Door::new(
            &home,
            Setup {
                grants: Some(Grants {
                    revoked: Err(failure),
                    ..Grants::ready()
                }),
                ..Setup::default()
            },
        )
        .await;
        assert_eq!(
            door.send(
                Method::POST,
                EMBED,
                &with_grant(&operator_grant, vec![("authorization", key.as_str())])
            )
            .await,
            typed_503(),
            "operator, {failure:?}"
        );
        assert_eq!(
            door.send(
                Method::POST,
                EMBED,
                &with_grant(&run_grant, run_headers(&bearer))
            )
            .await,
            typed_503(),
            "agent, {failure:?}"
        );
    }
}

/// A legacy matrix route keeps today's policy: a failed liveness query reads as not live.
#[tokio::test]
async fn legacy_route_liveness_error_stays_401() {
    let home = home();
    let bearer = run_bearer();
    let door = Door::new(
        &home,
        Setup {
            agents: Some(Arc::new(Agents {
                live: Err(LookupError::Query),
                ..Agents::live()
            })),
            ..Setup::default()
        },
    )
    .await;
    assert_eq!(
        door.send(Method::POST, LEGACY, &run_headers(&bearer)).await,
        refused(401, "run_inactive", REJECTED)
    );
    // The hub authority: a run id that is not a UUID fails its query.
    let Some(run) = crate::fixture_database::ready_database() else {
        return;
    };
    let pool = Arc::new(
        Pool::build(
            run.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-admission-grant-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("a pool"),
    );
    let malformed = agent_token("agent_run", Some("not-a-uuid"), None);
    let door = Door::new(
        &home,
        Setup {
            agents: Some(Arc::new(HubAgentAuthority::new(pool))),
            ..Setup::default()
        },
    )
    .await;
    let pairs = vec![
        ("authorization", malformed.as_str()),
        ("x-gobby-project-id", PROJECT),
        ("x-gobby-session-id", SESSION),
        ("x-gobby-agent-run-id", "not-a-uuid"),
    ];
    assert_eq!(
        door.send(Method::POST, LEGACY, &pairs).await,
        refused(401, "run_inactive", REJECTED)
    );
}

/// R36.1: a pool that cannot be acquired keeps the legacy `lookup_unavailable()` 503.
#[tokio::test]
async fn legacy_pool_outage_still_lookup_unavailable_503() {
    let home = home();
    let bearer = run_bearer();
    let door = Door::new(
        &home,
        Setup {
            agents: Some(Arc::new(HubAgentAuthority::new(unreachable_pool()))),
            ..Setup::default()
        },
    )
    .await;
    assert_eq!(
        door.send(Method::POST, LEGACY, &run_headers(&bearer)).await,
        refused(
            503,
            "key_resolver_unavailable",
            "API key resolver unavailable"
        )
    );
}

/// R36.2: the front door's API-key resolver answers before admission on every route, a bound
/// grant row included.
#[tokio::test]
async fn bound_grant_ingress_resolver_failure_keeps_todays_response() {
    let home = home();
    let door = Door::new(
        &home,
        Setup {
            fail_keys: true,
            ..Setup::default()
        },
    )
    .await;
    let key = api_key();
    let grant = header(&bundle(operator(KEY_MACHINE)));
    assert_eq!(
        door.send(
            Method::POST,
            EMBED,
            &with_grant(&grant, vec![("authorization", key.as_str())])
        )
        .await,
        refused(
            503,
            "key_resolver_unavailable",
            "API key resolver unavailable"
        )
    );
}

/// One outage: its label, the door's setup and the headers presented beside the grant.
type OutageCase<'a> = (&'a str, Setup, Vec<(&'a str, &'a str)>);

/// R36.2: every lookup inside the adapter that cannot be read is the typed 503.
#[tokio::test]
async fn bound_grant_adapter_lookup_failure_is_typed_503() {
    let home = home();
    let grant = header(&bundle(run_principal()));
    let bearer = run_bearer();
    let selector = vec![
        ("authorization", bearer.as_str()),
        ("x-gobby-project-id", PROJECT),
        ("x-gobby-session-id", "#41"),
        ("x-gobby-agent-run-id", RUN),
    ];
    let cases: Vec<OutageCase> = vec![
        (
            "liveness query",
            Setup {
                agents: Some(Arc::new(Agents {
                    live: Err(LookupError::Query),
                    ..Agents::live()
                })),
                ..Setup::default()
            },
            run_headers(&bearer),
        ),
        (
            "selector resolution",
            Setup {
                agents: Some(Arc::new(Agents {
                    resolve: Err(LookupError::Query),
                    ..Agents::live()
                })),
                ..Setup::default()
            },
            selector.clone(),
        ),
        (
            "revocation",
            Setup {
                grants: Some(Grants {
                    revoked: Err(LookupError::Query),
                    ..Grants::ready()
                }),
                ..Setup::default()
            },
            run_headers(&bearer),
        ),
    ];
    for (name, setup, pairs) in cases {
        let door = Door::new(&home, setup).await;
        assert_eq!(
            door.send(Method::POST, EMBED, &with_grant(&grant, pairs))
                .await,
            typed_503(),
            "{name}"
        );
    }
}

#[tokio::test]
async fn grant_bearer_order_matches_python() {
    let home = home();
    let door = Door::new(&home, Setup::default()).await;
    let key = api_key();
    let bearer = run_bearer();
    let operator_grant = header(&bundle(operator(KEY_MACHINE)));
    let local_grant = header(&bundle(operator(LOCAL_MACHINE)));
    let run_grant = header(&bundle(run_principal()));
    // Break-glass is the operator before a bearer is read.
    let mut pairs = run_headers(&bearer);
    pairs.push(("x-gobby-break-glass", BREAK_GLASS));
    let (answer, served, forwarded) = door
        .send(
            Method::POST,
            EMBED,
            &with_grant(&local_grant, vec![("x-gobby-break-glass", BREAK_GLASS)]),
        )
        .await;
    assert_eq!(
        (answer.0, served, forwarded),
        (
            200,
            vec![format!("grant Interactive {PROJECT} break-glass")],
            vec![]
        )
    );
    // With the bearer's session selectors beside it, break-glass meets the selector refusal
    // first (R14 step 2).
    assert_eq!(
        door.send(Method::POST, EMBED, &with_grant(&run_grant, pairs))
            .await,
        refused(
            403,
            "session_requires_bound_credential",
            "Session selection requires a credential bound to that session"
        ),
    );
    let both = vec![
        ("authorization", bearer.as_str()),
        ("x-gobby-break-glass", BREAK_GLASS),
    ];
    assert_eq!(
        door.send(Method::POST, EMBED, &with_grant(&run_grant, both.clone()))
            .await,
        refused(401, "forged_identity", REJECTED),
        "break-glass is read before the agent bearer, and an operator presents no run grant"
    );
    let ((status, _), served, _) = door
        .send(Method::POST, EMBED, &with_grant(&local_grant, both))
        .await;
    assert_eq!(
        (status, served),
        (
            200,
            vec![format!("grant Interactive {PROJECT} break-glass")]
        )
    );
    // A verified key is the operator, whatever cookie follows it.
    assert_eq!(
        door.send(
            Method::POST,
            EMBED,
            &with_grant(
                &operator_grant,
                vec![
                    ("authorization", key.as_str()),
                    ("cookie", "gobby_session=abc")
                ]
            )
        )
        .await,
        operator_served()
    );
    // An agent bearer is read before the cookie.
    let mut pairs = run_headers(&bearer);
    pairs.push(("cookie", "gobby_session=abc"));
    assert_eq!(
        door.send(Method::POST, EMBED, &with_grant(&run_grant, pairs))
            .await,
        run_served()
    );
    // The bearer scheme alone falls through to the cookie, and no cookie is missing_auth.
    assert_eq!(
        door.send(
            Method::POST,
            EMBED,
            &with_grant(&operator_grant, vec![("authorization", "Bearer")])
        )
        .await,
        missing_auth()
    );
    // A bearer that is no live agent token collapses to missing_auth.
    let foreign = agent_token("agent_run", Some(OTHER_RUN), None);
    let pairs = vec![
        ("authorization", foreign.as_str()),
        ("x-gobby-project-id", PROJECT),
        ("x-gobby-session-id", SESSION),
        ("x-gobby-agent-run-id", RUN),
    ];
    assert_eq!(
        door.send(Method::POST, EMBED, &with_grant(&run_grant, pairs))
            .await,
        missing_auth(),
        "identity_mismatch collapses to missing_auth"
    );
}

#[test]
fn grant_omitted_session_and_execution_narrow() {
    let claims = AgentClaims {
        kind: "agent_run".into(),
        session_id: SESSION.into(),
        project_id: PROJECT.into(),
        machine_id: MACHINE.into(),
        agent_run_id: Some(RUN.into()),
        managed_execution_id: None,
        iat: 0,
        exp: i64::MAX,
    };
    let omitted = principal(PrincipalKind::AgentRun, MACHINE);
    assert!(bearer_matches_grant(&omitted, Some(&claims), None));
    assert!(bearer_matches_grant(&run_principal(), Some(&claims), None));
    let other_session = GrantPrincipal {
        session_id: Some(OTHER_SESSION.into()),
        ..run_principal()
    };
    let other_execution = GrantPrincipal {
        execution_id: Some(OTHER_RUN.into()),
        ..run_principal()
    };
    let other_project = GrantPrincipal {
        project_id: OTHER_PROJECT.into(),
        ..run_principal()
    };
    let other_kind = GrantPrincipal {
        kind: PrincipalKind::ToolChat,
        ..run_principal()
    };
    for (name, principal) in [
        ("session", other_session),
        ("execution", other_execution),
        ("project", other_project),
        ("kind", other_kind),
    ] {
        assert!(
            !bearer_matches_grant(&principal, Some(&claims), None),
            "{name}"
        );
    }
    // A managed execution's token: an absent kind means tool_chat.
    let managed = AgentClaims {
        kind: String::new(),
        agent_run_id: None,
        managed_execution_id: Some(EXECUTION.into()),
        ..claims.clone()
    };
    let tool_chat = GrantPrincipal {
        execution_id: Some(EXECUTION.into()),
        ..principal(PrincipalKind::ToolChat, MACHINE)
    };
    assert!(bearer_matches_grant(&tool_chat, Some(&managed), None));
    let maintenance = GrantPrincipal {
        kind: PrincipalKind::Maintenance,
        ..tool_chat.clone()
    };
    assert!(!bearer_matches_grant(&maintenance, Some(&managed), None));
    // An identity header is compared only when present and non-blank, so an omitted header
    // narrows nothing, and a header naming a field the grant omits is refused.
    let mut headers = HeaderMap::new();
    assert!(identity_headers_match(&headers, &omitted));
    headers.insert("x-gobby-session-id", HeaderValue::from_static("  "));
    assert!(identity_headers_match(&headers, &omitted));
    headers.insert("x-gobby-session-id", HeaderValue::from_static(SESSION));
    assert!(!identity_headers_match(&headers, &omitted));
    assert!(identity_headers_match(&headers, &run_principal()));
}

#[tokio::test]
async fn operator_grant_machine_must_match_forwarded_machine() {
    let home = home();
    let door = Door::new(&home, Setup::default()).await;
    let key = api_key();
    let key_pairs = || vec![("authorization", key.as_str())];
    let glass = || vec![("x-gobby-break-glass", BREAK_GLASS)];
    let key_machine = header(&bundle(operator(KEY_MACHINE)));
    let local_machine = header(&bundle(operator(LOCAL_MACHINE)));
    assert_eq!(
        door.send(Method::POST, EMBED, &with_grant(&key_machine, key_pairs()))
            .await,
        operator_served(),
        "a key presents its own machine's grant"
    );
    assert_eq!(
        door.send(
            Method::POST,
            EMBED,
            &with_grant(&local_machine, key_pairs())
        )
        .await,
        refused(401, "forged_identity", REJECTED),
        "a key never presents the local machine's grant"
    );
    let (answer, served, _) = door
        .send(Method::POST, EMBED, &with_grant(&local_machine, glass()))
        .await;
    assert_eq!(
        (answer.0, served.len()),
        (200, 1),
        "break-glass: the local machine"
    );
    assert_eq!(
        door.send(Method::POST, EMBED, &with_grant(&key_machine, glass()))
            .await,
        refused(401, "forged_identity", REJECTED),
        "break-glass never presents another machine's grant"
    );
    assert!(!bearer_matches_grant(
        &operator(KEY_MACHINE),
        None,
        Some(LOCAL_MACHINE)
    ));
    assert!(bearer_matches_grant(&operator(KEY_MACHINE), None, None));
}

#[tokio::test]
async fn row_binds_only_for_selected_family() {
    let home = home();
    let key = api_key();
    let grant = header(&bundle(operator(KEY_MACHINE)));
    let pairs = || with_grant(&grant, vec![("authorization", key.as_str())]);
    // Routed to Proxy, the declaring family's rows are forwarded unread.
    let proxied = Door::new(
        &home,
        Setup {
            claimant_backend: RouteBackend::Proxy,
            ..Setup::default()
        },
    )
    .await;
    let ((status, _), served, forwarded) = proxied.send(Method::POST, EMBED, &pairs()).await;
    assert_eq!(
        (status, served, forwarded),
        (200, vec![], vec![EMBED.to_owned()])
    );
    let ((status, _), served, forwarded) = proxied.send(Method::POST, EMBED, &[]).await;
    assert_eq!(
        (status, served, forwarded),
        (200, vec![], vec![EMBED.to_owned()])
    );
    // A grant route no family binds keeps the legacy refusal under its own family.
    let native = Door::new(&home, Setup::default()).await;
    assert_eq!(
        native.send(Method::GET, UNBOUND_GRANT, &pairs()).await,
        refused(401, "missing_grant", REJECTED)
    );
    // The bound rows answer every requirement shape for their own family.
    let mut grant_without_embed = without_embed(operator(KEY_MACHINE));
    let header_without_embed = header(&grant_without_embed);
    assert_eq!(
        native
            .send(
                Method::GET,
                EMBED_STATUS,
                &with_grant(&header_without_embed, vec![("authorization", key.as_str())])
            )
            .await,
        refused(
            401,
            "wrong_capability",
            "grant lacks the required capability"
        )
    );
    assert_eq!(
        native.send(Method::POST, INVALIDATE, &pairs()).await,
        operator_served()
    );
    grant_without_embed.capabilities.qdrant = QdrantCapability::Brokered { operations: vec![] };
    let header_without_operation = header(&grant_without_embed);
    assert_eq!(
        native
            .send(
                Method::POST,
                INVALIDATE,
                &with_grant(
                    &header_without_operation,
                    vec![("authorization", key.as_str())]
                )
            )
            .await,
        refused(
            401,
            "wrong_capability",
            "grant lacks the required capability"
        )
    );
}

/// R34: a runtime-grant caller forwards by its bearer: an agent bearer as a bearer, a key as
/// the key, break-glass as nothing.
#[tokio::test]
async fn runtime_grant_caller_forwards_by_bearer() {
    let home = home();
    let door = Door::new(&home, Setup::default()).await;
    let key = api_key();
    let bearer = run_bearer();
    let cases: Vec<(String, Vec<(&str, &str)>)> = vec![
        (header(&bundle(run_principal())), run_headers(&bearer)),
        (
            header(&bundle(operator(KEY_MACHINE))),
            vec![("authorization", key.as_str())],
        ),
        (
            header(&bundle(operator(LOCAL_MACHINE))),
            vec![("x-gobby-break-glass", BREAK_GLASS)],
        ),
    ];
    let mut credentials = Vec::new();
    for (grant, pairs) in &cases {
        let peer: SocketAddr = LOOPBACK_PEER.parse().expect("a fixture peer");
        let response = door
            .door
            .handle(
                request(Method::POST, EMBED, &with_grant(grant, pairs.clone())),
                peer,
                false,
            )
            .await;
        assert_eq!(response.status().as_u16(), 200);
        let served = door.claimant.take_served();
        assert_eq!(served.len(), 1);
        credentials.push(served.into_iter().next().map(|(_, credential)| credential));
    }
    match &credentials[0] {
        Some(Some(VerifiedCredential::Bearer {
            authorization,
            bound,
        })) => {
            assert_eq!(authorization, bearer.as_str());
            assert_eq!(
                bound.get("x-gobby-agent-run-id").map(|v| v.as_bytes()),
                Some(RUN.as_bytes())
            );
        }
        other => panic!("an agent bearer forwards as a bearer, got {other:?}"),
    }
    match &credentials[1] {
        Some(Some(VerifiedCredential::ApiKey(identity))) => {
            assert_eq!(identity.key_id, KEY_ID);
        }
        other => panic!("a key forwards as the key, got {other:?}"),
    }
    assert_eq!(credentials[2], Some(None), "break-glass forwards nothing");
}

// ---------------------------------------------------------------------------------------------
// R14: precedence, dual faults
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn grant_precedence_no_bearer_and_no_grant_is_missing_auth() {
    let home = home();
    let door = Door::new(&home, Setup::default()).await;
    assert_eq!(door.send(Method::POST, EMBED, &[]).await, missing_auth());
}

#[tokio::test]
async fn grant_precedence_valid_bearer_and_malformed_grant_is_invalid_signature() {
    let home = home();
    let door = Door::new(&home, Setup::default()).await;
    let key = api_key();
    assert_eq!(
        door.send(
            Method::POST,
            EMBED,
            &with_grant("not a grant", vec![("authorization", key.as_str())])
        )
        .await,
        refused(401, "invalid_signature", "invalid grant")
    );
}

#[tokio::test]
async fn grant_precedence_malformed_grant_before_forged_identity() {
    let home = home();
    let door = Door::new(&home, Setup::default()).await;
    let key = api_key();
    assert_eq!(
        door.send(
            Method::POST,
            EMBED,
            &with_grant(
                "not a grant",
                vec![
                    ("authorization", key.as_str()),
                    ("x-gobby-project-id", OTHER_PROJECT)
                ]
            )
        )
        .await,
        refused(401, "invalid_signature", "invalid grant")
    );
}

#[tokio::test]
async fn grant_precedence_revoked_before_wrong_capability() {
    let home = home();
    let door = Door::new(
        &home,
        Setup {
            grants: Some(Grants {
                revoked: Ok(true),
                ..Grants::ready()
            }),
            ..Setup::default()
        },
    )
    .await;
    let key = api_key();
    let grant = header(&without_embed(operator(KEY_MACHINE)));
    assert_eq!(
        door.send(
            Method::POST,
            EMBED,
            &with_grant(&grant, vec![("authorization", key.as_str())])
        )
        .await,
        refused(401, "revoked", "grant has been revoked")
    );
}

#[tokio::test]
async fn grant_precedence_stale_epoch_before_wrong_capability_is_409() {
    let home = home();
    let door = Door::new(&home, Setup::default()).await;
    let key = api_key();
    let mut stale = without_embed(operator(KEY_MACHINE));
    stale.deployment.fencing_epoch = EPOCH - 1;
    assert_eq!(
        door.send(
            Method::POST,
            EMBED,
            &with_grant(&header(&stale), vec![("authorization", key.as_str())])
        )
        .await,
        refused(409, "stale_epoch", "grant fencing epoch is stale")
    );
}

#[tokio::test]
async fn grant_precedence_machine_key_with_session_grant_is_forged_identity() {
    let home = home();
    let door = Door::new(&home, Setup::default()).await;
    let key = api_key();
    let session_grant = GrantPrincipal {
        session_id: Some(SESSION.into()),
        ..operator(KEY_MACHINE)
    };
    assert_eq!(
        door.send(
            Method::POST,
            EMBED,
            &with_grant(
                &header(&bundle(session_grant)),
                vec![("authorization", key.as_str())]
            )
        )
        .await,
        refused(401, "forged_identity", REJECTED)
    );
}

#[tokio::test]
async fn grant_precedence_session_key_with_other_session_grant_is_forged_identity() {
    let home = home();
    let door = Door::new(&home, Setup::default()).await;
    let bearer = agent_token("session", None, None);
    let pairs = || {
        vec![
            ("authorization", bearer.as_str()),
            ("x-gobby-project-id", PROJECT),
            ("x-gobby-session-id", SESSION),
        ]
    };
    let own = GrantPrincipal {
        session_id: Some(SESSION.into()),
        ..principal(PrincipalKind::Interactive, MACHINE)
    };
    let other = GrantPrincipal {
        session_id: Some(OTHER_SESSION.into()),
        ..own.clone()
    };
    assert_eq!(
        door.send(
            Method::POST,
            EMBED,
            &with_grant(&header(&bundle(own)), pairs())
        )
        .await,
        served(&format!("grant Interactive {PROJECT} agent session"))
    );
    assert_eq!(
        door.send(
            Method::POST,
            EMBED,
            &with_grant(&header(&bundle(other)), pairs())
        )
        .await,
        refused(401, "forged_identity", REJECTED)
    );
}

#[tokio::test]
async fn grant_precedence_browser_confined_refused_at_step_one() {
    let home = home();
    let registry = Arc::new(BrowserTestingRegistry::new());
    let door = Door::new(
        &home,
        Setup {
            class_b: Some(Arc::clone(&registry)),
            ..Setup::default()
        },
    )
    .await;
    let cookie = format!(
        "gobby_session={}",
        registry.mint(
            KEY_USER,
            &AgentClaims {
                kind: "agent_run".into(),
                session_id: SESSION.into(),
                project_id: PROJECT.into(),
                machine_id: MACHINE.into(),
                agent_run_id: Some(RUN.into()),
                managed_execution_id: None,
                iat: 0,
                exp: i64::MAX,
            },
        )
    );
    let key = api_key();
    let grant = header(&bundle(operator(KEY_MACHINE)));
    let ((status, body), served, forwarded) = door
        .send(
            Method::POST,
            EMBED,
            &with_grant(
                &grant,
                vec![("authorization", key.as_str()), ("cookie", cookie.as_str())],
            ),
        )
        .await;
    assert_eq!(
        (status, body["code"].clone(), served, forwarded),
        (403, json!("browser_authority_refused"), vec![], vec![])
    );
}

#[tokio::test]
async fn grant_precedence_revocation_outage_before_wrong_capability_is_typed_503() {
    let home = home();
    let door = Door::new(
        &home,
        Setup {
            grants: Some(Grants {
                revoked: Err(LookupError::Pool),
                ..Grants::ready()
            }),
            ..Setup::default()
        },
    )
    .await;
    let key = api_key();
    let grant = header(&without_embed(operator(KEY_MACHINE)));
    assert_eq!(
        door.send(
            Method::POST,
            EMBED,
            &with_grant(&grant, vec![("authorization", key.as_str())])
        )
        .await,
        typed_503()
    );
}

#[tokio::test]
async fn grant_precedence_revocation_query_error_is_typed_503() {
    let home = home();
    let door = Door::new(
        &home,
        Setup {
            grants: Some(Grants {
                revoked: Err(LookupError::Query),
                ..Grants::ready()
            }),
            ..Setup::default()
        },
    )
    .await;
    let key = api_key();
    let grant = header(&without_embed(operator(KEY_MACHINE)));
    assert_eq!(
        door.send(
            Method::POST,
            EMBED,
            &with_grant(&grant, vec![("authorization", key.as_str())])
        )
        .await,
        typed_503()
    );
}

#[tokio::test]
async fn grant_precedence_pool_outage_at_bearer_step_is_typed_503() {
    let home = home();
    let door = Door::new(
        &home,
        Setup {
            agents: Some(Arc::new(Agents {
                live: Err(LookupError::Pool),
                ..Agents::live()
            })),
            ..Setup::default()
        },
    )
    .await;
    let bearer = run_bearer();
    // The bearer step answers before a missing grant is read.
    assert_eq!(
        door.send(Method::POST, EMBED, &run_headers(&bearer)).await,
        typed_503()
    );
}

#[tokio::test]
async fn grant_precedence_no_grant_service_is_missing_grant() {
    let home = home();
    let key = api_key();
    let grant = header(&bundle(operator(KEY_MACHINE)));
    for grants in [
        None,
        Some(Grants {
            context: false,
            ..Grants::ready()
        }),
    ] {
        let door = Door::new(
            &home,
            Setup {
                grants,
                ..Setup::default()
            },
        )
        .await;
        assert_eq!(
            door.send(
                Method::POST,
                EMBED,
                &with_grant("not a grant", vec![("authorization", key.as_str())])
            )
            .await,
            refused(401, "missing_grant", REJECTED),
            "checked before the header decodes"
        );
        assert_eq!(
            door.send(
                Method::POST,
                EMBED,
                &with_grant(&grant, vec![("authorization", key.as_str())])
            )
            .await,
            refused(401, "missing_grant", REJECTED)
        );
    }
}

// ---------------------------------------------------------------------------------------------
// R13 and R26: the table build
// ---------------------------------------------------------------------------------------------

/// A family with no handlers, for table builds only.
fn family(
    name: &'static str,
    prefixes: &'static [&'static str],
    rows: &'static [GrantRequirement],
    claims: &'static [RouteClaim],
) -> &'static dyn RouteFamily<FrontDoorState> {
    GrantClaimant::leak_with(name, prefixes, rows, claims)
}

const fn requirement(method: Method, path: &'static str) -> GrantRequirement {
    GrantRequirement {
        method,
        path,
        effectful: true,
        required: RequiredCapability {
            name: "embed",
            mode: None,
            operation: None,
        },
    }
}

static EMBED_ROW: [GrantRequirement; 1] = [requirement(Method::POST, EMBED)];
static STATUS_ROW: [GrantRequirement; 1] = [requirement(Method::GET, EMBED_STATUS)];
static TWICE: [GrantRequirement; 2] = [
    requirement(Method::POST, EMBED),
    requirement(Method::POST, EMBED),
];
static UNKNOWN: [GrantRequirement; 1] = [requirement(Method::GET, "/api/embeddings/other")];
static WRONG_METHOD: [GrantRequirement; 1] = [requirement(Method::GET, EMBED)];
static EMBED_CLAIM: [RouteClaim; 1] = [RouteClaim {
    method: Some(Method::POST),
    path: PathMatch::Exact(EMBED),
    gate: Gate::AfterRefusal,
    credential: Credential::AfterAuthenticate,
    peer: PeerRule::Any,
    kind: Kind::Any,
}];
static ANY_CLAIM: [RouteClaim; 1] = [RouteClaim {
    method: None,
    path: PathMatch::Any,
    gate: Gate::AfterRefusal,
    credential: Credential::AfterAuthenticate,
    peer: PeerRule::Any,
    kind: Kind::Any,
}];

#[test]
fn grant_table_build_refuses_duplicate() {
    let first = family("first", &["/api/embeddings"], &EMBED_ROW, &[]);
    let second = family("second", &["/api/embeddings"], &EMBED_ROW, &[]);
    assert!(matches!(
        GrantTable::build(&[first, second], &[]),
        Err(GrantTableError::Duplicate {
            family: "second",
            ..
        })
    ));
    let twice = family("twice", &["/api/embeddings"], &TWICE, &[]);
    assert!(matches!(
        GrantTable::build(&[twice], &[]),
        Err(GrantTableError::Duplicate {
            family: "twice",
            ..
        })
    ));
}

#[test]
fn grant_table_build_refuses_unknown_route() {
    for rows in [&UNKNOWN, &WRONG_METHOD] {
        let declaring = family("unknown", &["/api/embeddings"], rows, &[]);
        assert!(matches!(
            GrantTable::build(&[declaring], &[]),
            Err(GrantTableError::UnknownRoute {
                family: "unknown",
                ..
            })
        ));
    }
}

#[test]
fn grant_table_build_refuses_outside_prefix() {
    let declaring = family(
        "outside",
        &["/api/llm", "/api/embeddingsx"],
        &EMBED_ROW,
        &[],
    );
    assert!(matches!(
        GrantTable::build(&[declaring], &[]),
        Err(GrantTableError::OutsidePrefix {
            family: "outside",
            ..
        })
    ));
}

#[test]
fn grant_table_build_refuses_foreign_longer_prefix() {
    let declaring = family("short", &["/api/embeddings"], &STATUS_ROW, &[]);
    let longer = family("long", &["/api/embeddings/status"], &[], &[]);
    assert!(matches!(
        GrantTable::build(&[declaring, longer], &[]),
        Err(GrantTableError::ForeignPrefix {
            family: "short",
            other: "long",
            ..
        })
    ));
    let equal = family("equal", &["/api/embeddings"], &[], &[]);
    assert!(matches!(
        GrantTable::build(&[declaring, equal], &[]),
        Err(GrantTableError::ForeignPrefix { other: "equal", .. })
    ));
    // A shorter foreign prefix leaves the row to its own family.
    let shorter = family("shorter", &["/api"], &[], &[]);
    let table = GrantTable::build(&[declaring, shorter], &[]).expect("the row binds");
    assert_eq!(
        table
            .bound(&Method::GET, EMBED_STATUS)
            .map(|(name, _)| name),
        Some("short")
    );
}

/// A stateless family under the embeddings prefix that binds the status row.
struct StatelessDeclaring;
/// A stateless family with the declaring family's own prefix.
struct StatelessEqual;
/// A stateless family with a prefix more specific than the declaring family's.
struct StatelessLonger;
/// A stateless family with a prefix less specific than the declaring family's.
struct StatelessShorter;

macro_rules! stateless_family {
    ($family:ty, $name:literal, $prefixes:expr, $rows:expr) => {
        impl RouteFamily<FrontDoorState> for $family {
            fn name(&self) -> &'static str {
                $name
            }

            fn prefixes(&self) -> &'static [&'static str] {
                $prefixes
            }

            fn router(&self) -> Router<FrontDoorState> {
                Router::new()
            }

            fn grant_requirements(&self) -> &'static [GrantRequirement] {
                $rows
            }
        }
    };
}

stateless_family!(
    StatelessDeclaring,
    "stateless_declaring",
    &["/api/embeddings"],
    &STATUS_ROW
);
stateless_family!(StatelessEqual, "stateless_equal", &["/api/embeddings"], &[]);
stateless_family!(
    StatelessLonger,
    "stateless_longer",
    &["/api/embeddings/status"],
    &[]
);
stateless_family!(StatelessShorter, "stateless_shorter", &["/api"], &[]);

/// R26: distinct zero-sized families can share one data address, so the table tells the
/// declaring family from another by its slot, never by address. A foreign prefix as specific
/// or more specific than the declaring family's is refused, and a bound row is bound to the
/// family that declared it.
#[test]
fn grant_table_build_refuses_overlapping_stateless_family() {
    let declaring: &'static dyn RouteFamily<FrontDoorState> =
        Box::leak(Box::new(StatelessDeclaring));
    let equal: &'static dyn RouteFamily<FrontDoorState> = Box::leak(Box::new(StatelessEqual));
    let longer: &'static dyn RouteFamily<FrontDoorState> = Box::leak(Box::new(StatelessLonger));
    let shorter: &'static dyn RouteFamily<FrontDoorState> = Box::leak(Box::new(StatelessShorter));
    assert_eq!(std::mem::size_of::<StatelessDeclaring>(), 0);
    // The hazard is real here: every one of these families has the same data address.
    assert!(std::ptr::addr_eq(declaring as *const _, equal as *const _));
    assert!(std::ptr::addr_eq(declaring as *const _, longer as *const _));

    for (other, name) in [(equal, "stateless_equal"), (longer, "stateless_longer")] {
        for families in [[declaring, other], [other, declaring]] {
            let built = GrantTable::build(&families, &[]);
            assert!(
                matches!(
                    &built,
                    Err(GrantTableError::ForeignPrefix {
                        family: "stateless_declaring",
                        other,
                        ..
                    }) if *other == name
                ),
                "{name}: {built:?}"
            );
        }
        let built = GrantTable::build(&[declaring], &[other]);
        assert!(
            matches!(
                &built,
                Err(GrantTableError::ForeignPrefix { other, .. }) if *other == name
            ),
            "{name} as a surface: {built:?}"
        );
    }
    let table = GrantTable::build(&[shorter, declaring], &[]).expect("the row binds");
    assert_eq!(
        table
            .bound(&Method::GET, EMBED_STATUS)
            .map(|(name, _)| name),
        Some("stateless_declaring")
    );
}

#[test]
fn grant_table_build_refuses_surface_overlap() {
    let declaring = family("declaring", &["/api/embeddings"], &EMBED_ROW, &[]);
    let surface = family("claiming_surface", &[], &[], &EMBED_CLAIM);
    assert!(matches!(
        GrantTable::build(&[declaring], &[surface]),
        Err(GrantTableError::SurfaceOverlap {
            claimant: "claiming_surface",
            ..
        })
    ));
    let own_claim = family("own_claim", &["/api/embeddings"], &EMBED_ROW, &EMBED_CLAIM);
    assert!(matches!(
        GrantTable::build(&[own_claim], &[]),
        Err(GrantTableError::SurfaceOverlap {
            claimant: "own_claim",
            ..
        })
    ));
}

/// A claim that yields to the route table never answers a bound row's path, because that path
/// always has the declaring family's route table entry. A catch-all claim that does not yield
/// still shadows the row.
#[test]
fn grant_table_build_ignores_only_claims_that_yield_to_the_route_table() {
    let declaring = family("declaring", &["/api/embeddings"], &EMBED_ROW, &[]);
    assert!(UI.claims_yield_to_route_table());
    let table = GrantTable::build(&[declaring, &UI], &[]).expect("the row binds beside the ui");
    assert_eq!(
        table.bound(&Method::POST, EMBED).map(|(name, _)| name),
        Some("declaring")
    );
    let catch_all = family("catch_all", &[], &[], &ANY_CLAIM);
    assert!(!catch_all.claims_yield_to_route_table());
    assert!(matches!(
        GrantTable::build(&[declaring, catch_all], &[]),
        Err(GrantTableError::SurfaceOverlap {
            claimant: "catch_all",
            ..
        })
    ));
}

#[test]
fn grant_table_build_binds_rows_for_their_family_only() {
    let claimant = GrantClaimant::leak("table_claimant");
    let table = GrantTable::build(&[claimant], &surfaces()).expect("the claimant's rows bind");
    for row in &ROWS {
        assert_eq!(
            table
                .bound(&row.method, row.path)
                .map(|(name, bound)| (name, bound.path)),
            Some(("table_claimant", row.path))
        );
    }
    assert_eq!(table.bound(&Method::GET, EMBED), None, "another method");
    assert_eq!(
        table.bound(&Method::GET, UNBOUND_GRANT),
        None,
        "an unbound route"
    );
    assert_eq!(
        table
            .bound(&Method::POST, "/api/embeddings/")
            .map(|(name, _)| name),
        Some("table_claimant"),
        "Python strips the outer slashes"
    );
}

/// Voice binds its status read and code index binds its three brokered mutations.
#[test]
fn voice_and_code_index_bind_the_grant_class() {
    let pool = unreachable_pool();
    let families = selectable(Some(&pool), std::path::Path::new("/nonexistent/gobby-home"));
    assert!(families.iter().any(|family| family.name() == "runtime"));
    let row = |path, name, kind| GrantRequirement {
        method: Method::POST,
        path,
        effectful: true,
        required: RequiredCapability {
            name,
            mode: None,
            operation: Some(BrokerOperation {
                kind,
                method: "POST",
                path,
            }),
        },
    };
    let rows = [
        row(
            "/api/code-index/graph/clear",
            "falkordb",
            "clear_projection",
        ),
        row(
            "/api/code-index/graph/rebuild",
            "falkordb",
            "rebuild_projection",
        ),
        row(
            "/api/code-index/invalidate",
            "qdrant",
            "invalidate_projection",
        ),
    ];
    let voice = [
        GrantRequirement {
            method: Method::GET,
            path: "/api/voice/status",
            effectful: false,
            required: RequiredCapability {
                name: "audio_transcribe",
                mode: None,
                operation: None,
            },
        },
        GrantRequirement {
            method: Method::POST,
            path: "/api/voice/transcribe",
            effectful: true,
            required: RequiredCapability {
                name: "audio_transcribe",
                mode: Some("daemon"),
                operation: None,
            },
        },
    ];
    for family in families.iter().chain(&surfaces()).chain(FAMILIES) {
        let expected: &[GrantRequirement] = match family.name() {
            "voice" => &voice,
            "code_index" => &rows,
            _ => &[],
        };
        assert_eq!(family.grant_requirements(), expected, "{}", family.name());
    }
    let table = GrantTable::production();
    let bound: Vec<_> = GRANT_ROUTES
        .iter()
        .filter_map(|route| {
            let method = Method::from_bytes(route.method.as_bytes()).expect("a grant method");
            table.bound(&method, route.route)
        })
        .collect();
    let expected: Vec<_> = voice
        .iter()
        .map(|row| ("voice", row))
        .chain(rows.iter().map(|row| ("code_index", row)))
        .collect();
    assert_eq!(bound, expected);
}

// ---------------------------------------------------------------------------------------------
// The gcore binding API (R13)
// ---------------------------------------------------------------------------------------------

#[test]
fn runtime_grant_caller_has_its_class_and_bearer_project() {
    let claims = AgentClaims {
        kind: "agent_run".into(),
        session_id: SESSION.into(),
        project_id: OTHER_PROJECT.into(),
        machine_id: MACHINE.into(),
        agent_run_id: Some(RUN.into()),
        managed_execution_id: None,
        iat: 0,
        exp: i64::MAX,
    };
    let caller = |bearer| RuntimeGrantCaller {
        principal: run_principal(),
        grant: bundle(run_principal()),
        bearer,
    };
    let agent = caller(GrantBearer::Agent(claims));
    assert_eq!(agent.bearer_project(), Some(OTHER_PROJECT));
    let operator = caller(GrantBearer::Operator {
        user_id: Some(KEY_USER.into()),
        machine_id: Some(KEY_MACHINE.into()),
        key_id: Some(KEY_ID.into()),
    });
    assert_eq!(operator.bearer_project(), None);
    assert_eq!(caller(GrantBearer::BreakGlass).bearer_project(), None);
    let admitted = Caller::RuntimeGrant(Box::new(agent));
    assert_eq!(admitted.class(), CallerClass::RuntimeGrant);
    assert_eq!(
        Admission::Admitted(admitted).class(),
        Some(CallerClass::RuntimeGrant)
    );
}

#[test]
fn claims_row_matches_method_and_path_whatever_the_caller() {
    let parts = |method: Method, path: &str, admission: Admission| {
        let (mut parts, ()) = Request::builder()
            .method(method)
            .uri(path)
            .body(())
            .expect("a request")
            .into_parts();
        parts.extensions.insert(admission);
        parts
    };
    let refused = Admission::Rejected(Refusal::new(
        axum::http::StatusCode::UNAUTHORIZED,
        Some("missing_auth"),
    ));
    for admission in [Admission::Unauthenticated, refused] {
        assert!(claims_row(
            &parts(Method::POST, EMBED, admission.clone()),
            &ROWS
        ));
        assert!(claims_row(
            &parts(Method::GET, EMBED_STATUS, admission.clone()),
            &ROWS
        ));
        assert!(!claims_row(
            &parts(Method::GET, EMBED, admission.clone()),
            &ROWS
        ));
        assert!(!claims_row(
            &parts(Method::POST, UNBOUND_GRANT, admission),
            &ROWS
        ));
    }
}

#[test]
fn capability_matches_follows_python() {
    let grant = bundle(run_principal());
    let daemon = RequiredCapability {
        name: "embed",
        mode: Some("daemon"),
        operation: None,
    };
    let bare = RequiredCapability {
        mode: None,
        ..daemon
    };
    let operation = ROWS[2].required;
    assert!(capability_matches(&grant, &daemon));
    assert!(capability_matches(&grant, &bare));
    assert!(capability_matches(&grant, &operation));
    let other_operation = RequiredCapability {
        operation: Some(BrokerOperation {
            kind: "invalidate_projection",
            method: "GET",
            path: INVALIDATE,
        }),
        ..operation
    };
    assert!(
        !capability_matches(&grant, &other_operation),
        "the whole tuple"
    );
    let unavailable = without_embed(run_principal());
    assert!(!capability_matches(&unavailable, &daemon));
    assert!(!capability_matches(&unavailable, &bare));
    let wrong_mode = RequiredCapability {
        mode: Some("direct"),
        ..daemon
    };
    assert!(!capability_matches(&grant, &wrong_mode));
    let unknown = RequiredCapability {
        name: "no_such_capability",
        ..bare
    };
    assert!(!capability_matches(&grant, &unknown));
}

fn unreachable_pool() -> Arc<Pool> {
    Arc::new(
        Pool::build(
            "postgresql://test@127.0.0.1:1/test",
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-admission-grant-test".into(),
                acquire_timeout: Duration::from_secs(1),
            },
        )
        .expect("a lazy pool"),
    )
}
