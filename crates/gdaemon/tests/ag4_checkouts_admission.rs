//! The native front door decides checkout admission before application effects.

use std::collections::BTreeMap;
use std::fs;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::routing::any;
use gobby_core::admission::{self, Admission, AgentClaims, BrowserScope, Caller, ObjectScope};
use gobby_core::api_key_format;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::{
    BoxFut, Credential, Gate, Kind as ClaimKind, PathMatch, PeerRule, RouteClaim, RouteFamily,
};
use gobby_daemon::front_door::admission::agent::{AgentAuthority, AuthorityUnavailable};
use gobby_daemon::front_door::admission::browser::{
    BrowserTestingOwner, BrowserTestingRegistry, CapabilityLiveness,
};
use gobby_daemon::front_door::admission::cookie::SessionCookieVerifier;
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::proxy::client_for;
use gobby_daemon::front_door::registry::{FAMILIES, activation_plan, selectable};
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::mcp::surface::GatewayMount;
use gobby_daemon::startup::StartForm;
use gobby_test_support::credentials::{
    AgentTokenClaims, mint_agent_token, write_capability_signing_key,
};
use http_body_util::BodyExt;
use serde_json::{Value, json};

use super::admission_cookie::{USER, insert_session, run_database};
use super::admission_local::{BREAK_GLASS, CredentialHome};
use super::node_support::fake_hub::FakeHub;

const FAMILY: &str = "checkouts";
const STATS: &str = "HTTP GET /api/source-control/worktrees/stats";
const CORPUS: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/fixtures/port/ag4-checkouts"
);
const TOKEN: &str = "ag4-ordinary-cookie";
const KEY: [u8; 32] = [63; 32];
const PROJECT: &str = "d1000000-0000-4000-8000-000000000001";
const SESSION: &str = "d1000000-0000-4000-8000-000000000003";
const MACHINE: &str = "d1000000-0000-4000-8000-000000000004";
const WORKTREE: &str = "d1000000-0000-4000-8000-000000000005";
const CLONE: &str = "d1000000-0000-4000-8000-000000000006";
const MODES: [StartForm; 2] = [StartForm::Worker, StartForm::NoWorker];

fn read_json(path: &Path) -> Value {
    let bytes = fs::read(path).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
    serde_json::from_slice(&bytes).unwrap_or_else(|err| panic!("{}: {err}", path.display()))
}

fn shards(kind: &str, count: usize) -> Vec<Value> {
    let mut paths: Vec<_> = fs::read_dir(Path::new(CORPUS).join("cases"))
        .expect("checkout corpus cases")
        .map(|entry| entry.expect("case directory entry").path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(kind) && name.ends_with(".json"))
        })
        .collect();
    paths.sort();
    assert_eq!(paths.len(), count, "{kind} checkout corpus count");
    paths.iter().map(|path| read_json(path)).collect()
}

fn recorded_case<'a>(shard: &'a Value, caller: Option<&str>, variant: &str) -> &'a Value {
    shard["cases"]
        .as_array()
        .expect("checkout cases")
        .iter()
        .find(|case| case["caller"].as_str() == caller && case["variant"] == variant)
        .unwrap_or_else(|| panic!("missing {caller:?}/{variant} for {}", shard["identity"]))
}

fn materialize(arguments: &Value) -> Value {
    let text = arguments
        .to_string()
        .replace("@project@", PROJECT)
        .replace("@uuid:1@", "d1000000-0000-4000-8000-000000000002")
        .replace("@worktree@", WORKTREE)
        .replace("@clone@", CLONE)
        .replace("@parent@", SESSION)
        .replace("@task:checkout@", "d1000000-0000-4000-8000-000000000007");
    serde_json::from_str(&text).expect("materialized arguments")
}

struct CheckoutRequest {
    method: Method,
    uri: String,
    json: Option<Value>,
}

impl CheckoutRequest {
    fn http(shard: &Value, case: &Value) -> Self {
        let (method, template) = shard["identity"]
            .as_str()
            .and_then(|identity| identity.strip_prefix("HTTP "))
            .and_then(|identity| identity.split_once(' '))
            .expect("HTTP method and path");
        let mut uri = template
            .replace("{worktree_id}", WORKTREE)
            .replace("{clone_id}", CLONE);
        let args = materialize(&case["arguments"]);
        if let Some(params) = args["params"].as_object() {
            let mut query = form_urlencoded::Serializer::new(String::new());
            for (name, value) in params {
                query.append_pair(name, value.as_str().expect("recorded string selector"));
            }
            uri.push('?');
            uri.push_str(&query.finish());
        }
        Self {
            method: method.parse().expect("recorded HTTP verb"),
            uri,
            json: args.get("json").cloned(),
        }
    }

    fn mcp(shard: &Value) -> [Self; 3] {
        let (server, tool) = shard["identity"]
            .as_str()
            .and_then(|identity| identity.strip_prefix("MCP "))
            .and_then(|identity| identity.split_once(':'))
            .expect("MCP server and tool");
        let arguments = materialize(&recorded_case(shard, None, "default")["arguments"]);
        let call = json!({"server_name": server, "tool_name": tool, "arguments": arguments});
        [
            Self::post(
                "/mcp".into(),
                json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
                    "name": "call_tool", "arguments": call
                }}),
            ),
            Self::post("/api/mcp/tools/call".into(), call),
            Self::post(format!("/api/mcp/{server}/tools/{tool}"), arguments),
        ]
    }

    fn post(uri: String, json: Value) -> Self {
        Self {
            method: Method::POST,
            uri,
            json: Some(json),
        }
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

impl AgentAuthority for Live {
    fn is_live<'a>(
        &'a self,
        _claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async { Ok(true) })
    }

    fn resolve_session<'a>(
        &'a self,
        _reference: &'a str,
        _project_id: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, AuthorityUnavailable>> {
        Box::pin(async { Ok(None) })
    }
}

struct Keys(String);

impl KeyResolver for Keys {
    fn resolve<'a>(&'a self, key_hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async move {
            Ok((self.0 == key_hash).then(|| KeyIdentity {
                user_id: USER.into(),
                machine_id: MACHINE.into(),
                key_id: "ag4-api-key".into(),
            }))
        })
    }
}

#[derive(Default)]
struct Probe {
    handlers: AtomicUsize,
    storage_reads: AtomicUsize,
    git: AtomicUsize,
    node: AtomicUsize,
    writes: AtomicUsize,
}

impl Probe {
    fn counts(&self) -> [usize; 5] {
        [
            &self.handlers,
            &self.storage_reads,
            &self.git,
            &self.node,
            &self.writes,
        ]
        .map(|count| count.load(Ordering::Relaxed))
    }

    fn handle(&self, request: Request<Body>) -> &'static str {
        let (parts, _) = request.into_parts();
        self.handlers.fetch_add(1, Ordering::Relaxed);
        self.storage_reads.fetch_add(1, Ordering::Relaxed);
        if parts.method != Method::GET {
            self.git.fetch_add(1, Ordering::Relaxed);
            self.node.fetch_add(1, Ordering::Relaxed);
            self.writes.fetch_add(1, Ordering::Relaxed);
        }
        match admission::of(&parts) {
            Admission::Admitted(Caller::ApiKey { .. }) => "api_key",
            Admission::Admitted(Caller::BreakGlass) => "break_glass",
            Admission::Admitted(Caller::Browser { .. }) => "ordinary_cookie",
            Admission::Admitted(Caller::BrowserConfined(_)) => "managed_cookie",
            other => panic!("unexpected handler admission: {other:?}"),
        }
    }
}

// Supply a recording handler while the registered checkout family is dormant.
struct ProbeFamily(Arc<Probe>);

impl RouteFamily<FrontDoorState> for ProbeFamily {
    fn name(&self) -> &'static str {
        "ag4_checkout_admission_probe"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/source-control"]
    }

    fn router(&self) -> Router<FrontDoorState> {
        let probe = Arc::clone(&self.0);
        Router::new().route(
            "/api/source-control/{*checkout}",
            any(move |request| async move { probe.handle(request) }),
        )
    }

    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Native
    }

    fn browser_scope(&self) -> Option<&dyn BrowserScope> {
        Some(&CheckoutScope)
    }
}

struct CheckoutScope;

impl BrowserScope for CheckoutScope {
    fn object_scope(&self, method: &Method, _path: &str) -> Option<ObjectScope> {
        (*method == Method::GET).then_some(ObjectScope::ProjectSelector)
    }
}

#[derive(Clone, Copy)]
enum DoorMode {
    Probe,
    RealDefault,
    RealNative,
}

struct Door {
    front: FrontDoor,
    worker: FakeHub,
    probe: Arc<Probe>,
    managed_cookie: String,
    api_key: String,
    _home: CredentialHome,
}

impl Door {
    async fn new(
        form: StartForm,
        mount: GatewayMount,
        verifier: Option<Arc<SessionCookieVerifier>>,
    ) -> Self {
        Self::with_mode(form, mount, verifier, DoorMode::Probe).await
    }

    async fn with_mode(
        form: StartForm,
        mount: GatewayMount,
        verifier: Option<Arc<SessionCookieVerifier>>,
        mode: DoorMode,
    ) -> Self {
        let worker = FakeHub::start().await.expect("recording worker");
        let target = worker
            .origin
            .trim_start_matches("http://")
            .parse()
            .expect("worker target");
        let api_key = api_key_format::generate();
        let auth = Arc::new(
            AuthState::new(
                "ag4-fixture-secret".into(),
                Some(Arc::new(Keys(api_key_format::hash(&api_key)))),
                Default::default(),
            )
            .expect("front door authentication"),
        );
        let home = CredentialHome::new(BREAK_GLASS);
        write_capability_signing_key(home.path(), &KEY).expect("test capability signing key");
        let registry = Arc::new(BrowserTestingRegistry::new());
        let managed_token = registry.mint(
            USER,
            &AgentClaims {
                kind: "session".into(),
                session_id: SESSION.into(),
                project_id: PROJECT.into(),
                machine_id: MACHINE.into(),
                agent_run_id: None,
                managed_execution_id: None,
                iat: 0,
                exp: 0,
            },
        );
        // Exercise the native credential owner in both worker transport forms.
        let mut state = FrontDoorState::new(target, BackendState::Down, auth)
            .with_credential_home(home.path().to_owned())
            .with_agent_authority(Arc::new(Live))
            .with_browser_testing(BrowserTestingOwner::Native, registry, Arc::new(Live));
        state.client = client_for(form);
        if let Some(verifier) = verifier {
            state = state.with_session_cookies(verifier);
        }
        let probe = Arc::new(Probe::default());
        let mut families = FAMILIES.to_vec();
        if matches!(mode, DoorMode::Probe) {
            // The probe stands in for the dormant checkout handlers, as before cp2
            // gave the family its own route prefixes.
            families.retain(|family| family.name() != FAMILY);
            families.push(Box::leak(Box::new(ProbeFamily(Arc::clone(&probe)))));
        }
        let routes = if matches!(mode, DoorMode::RealNative) {
            BTreeMap::from([(FAMILY.to_owned(), RouteBackend::Native)])
        } else {
            BTreeMap::new()
        };
        let table = RouteTable::new(&mount.families(&families), &routes, &state);
        Self {
            front: FrontDoor::new(state, table),
            worker,
            probe,
            managed_cookie: format!("gobby_session={managed_token}"),
            api_key: format!("Bearer {api_key}"),
            _home: home,
        }
    }

    async fn send(
        &self,
        input: &CheckoutRequest,
        header: Option<(&str, &str)>,
    ) -> (StatusCode, String) {
        let mut request = Request::builder()
            .method(input.method.clone())
            .uri(input.uri.as_str())
            .header("host", "127.0.0.1:4000");
        if let Some((name, value)) = header {
            request = request.header(name, value);
        }
        let body = if let Some(json) = &input.json {
            let body = json.to_string();
            request = request
                .header("content-type", "application/json")
                .header("content-length", body.len());
            Body::from(body)
        } else {
            Body::empty()
        };
        if input.uri == "/mcp" {
            request = request
                .header("accept", "application/json, text/event-stream")
                .header("mcp-session-id", "d1000000000040008000000000000008")
                .header("mcp-protocol-version", "2025-03-26");
        }
        let peer = SocketAddr::from(([127, 0, 0, 1], 4100));
        let response = self
            .front
            .handle(request.body(body).expect("checkout request"), peer, false)
            .await;
        let (parts, body) = response.into_parts();
        let bytes = body
            .collect()
            .await
            .expect("checkout response body")
            .to_bytes();
        (
            parts.status,
            String::from_utf8(bytes.to_vec()).expect("UTF-8 response"),
        )
    }

    async fn refuses(
        &self,
        input: &CheckoutRequest,
        header: Option<(&str, &str)>,
        expected: &Value,
        context: &str,
    ) {
        let before = self.probe.counts();
        let (status, body) = self.send(input, header).await;
        assert_eq!(
            u64::from(status.as_u16()),
            expected["status"].as_u64().unwrap(),
            "{context}: {body}"
        );
        assert_eq!(
            serde_json::from_str::<Value>(&body).expect("refusal JSON"),
            expected["body"],
            "{context}"
        );
        assert_eq!(
            self.probe.counts(),
            before,
            "{context}: handler, storage, Git, node, writes"
        );
        assert!(
            self.worker.requests().is_empty(),
            "{context}: reached worker"
        );
    }

    async fn admits(&self, input: &CheckoutRequest, header: (&str, &str), caller: &str) {
        let (status, body) = self.send(input, Some(header)).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "{} {}: {body}",
            input.method,
            input.uri
        );
        assert_eq!(body, caller, "{} {}", input.method, input.uri);
        assert!(self.worker.requests().is_empty());
    }
}

#[test]
fn checkout_routes_admit_only_the_verified_class() {
    let registered: Vec<_> = FAMILIES
        .iter()
        .copied()
        .filter(|family| family.name() == FAMILY)
        .collect();
    assert_eq!(
        registered.len(),
        1,
        "checkout family must be registered once"
    );
    let family = registered[0];
    assert_eq!(family.default_backend(), RouteBackend::Proxy);
    assert_eq!(
        family.prefixes(),
        [
            "/api/source-control/worktrees",
            "/api/source-control/clones"
        ]
    );

    assert_eq!(
        family.route_claims(),
        &[
            RouteClaim {
                method: Some(Method::GET),
                path: PathMatch::Exact("/api/source-control/worktrees"),
                gate: Gate::AfterRefusal,
                credential: Credential::AfterAuthenticate,
                peer: PeerRule::Any,
                kind: ClaimKind::Any,
            },
            RouteClaim {
                method: Some(Method::GET),
                path: PathMatch::Exact("/api/source-control/worktrees/stats"),
                gate: Gate::AfterRefusal,
                credential: Credential::AfterAuthenticate,
                peer: PeerRule::Any,
                kind: ClaimKind::Any,
            },
            RouteClaim {
                method: Some(Method::GET),
                path: PathMatch::Exact("/api/source-control/worktrees/operator"),
                gate: Gate::AfterRefusal,
                credential: Credential::AfterAuthenticate,
                peer: PeerRule::LoopbackOnly,
                kind: ClaimKind::Any,
            },
            RouteClaim {
                method: Some(Method::GET),
                path: PathMatch::Exact("/api/source-control/worktrees/operator/claim-session"),
                gate: Gate::AfterRefusal,
                credential: Credential::AfterAuthenticate,
                peer: PeerRule::LoopbackOnly,
                kind: ClaimKind::Any,
            },
            RouteClaim {
                method: Some(Method::GET),
                path: PathMatch::Exact("/api/source-control/clones"),
                gate: Gate::AfterRefusal,
                credential: Credential::AfterAuthenticate,
                peer: PeerRule::Any,
                kind: ClaimKind::Any,
            },
            RouteClaim {
                method: Some(Method::POST),
                path: PathMatch::Exact("/api/source-control/worktrees/cleanup"),
                gate: Gate::AfterRefusal,
                credential: Credential::AfterAuthenticate,
                peer: PeerRule::Any,
                kind: ClaimKind::Any,
            },
            RouteClaim {
                method: Some(Method::POST),
                path: PathMatch::Exact("/api/source-control/worktrees"),
                gate: Gate::AfterRefusal,
                credential: Credential::AfterAuthenticate,
                peer: PeerRule::Any,
                kind: ClaimKind::Any,
            },
            RouteClaim {
                method: Some(Method::DELETE),
                path: PathMatch::Template("/api/source-control/worktrees/{}"),
                gate: Gate::AfterRefusal,
                credential: Credential::AfterAuthenticate,
                peer: PeerRule::Any,
                kind: ClaimKind::Any,
            },
            RouteClaim {
                method: Some(Method::DELETE),
                path: PathMatch::Template("/api/source-control/clones/{}"),
                gate: Gate::AfterRefusal,
                credential: Credential::AfterAuthenticate,
                peer: PeerRule::Any,
                kind: ClaimKind::Any,
            },
            RouteClaim {
                method: Some(Method::POST),
                path: PathMatch::Template("/api/source-control/worktrees/{}/sync"),
                gate: Gate::AfterRefusal,
                credential: Credential::AfterAuthenticate,
                peer: PeerRule::Any,
                kind: ClaimKind::Any,
            },
            RouteClaim {
                method: Some(Method::POST),
                path: PathMatch::Template("/api/source-control/clones/{}/sync"),
                gate: Gate::AfterRefusal,
                credential: Credential::AfterAuthenticate,
                peer: PeerRule::Any,
                kind: ClaimKind::Any,
            },
        ]
    );

    let home = tempfile::tempdir().expect("temporary family home");
    let selectable = selectable(None, home.path());
    let plan = activation_plan(&selectable, &BTreeMap::new());
    let selected: Vec<_> = plan
        .iter()
        .filter(|entry| entry.family.name() == FAMILY)
        .collect();
    assert_eq!(selected.len(), 1, "checkout family must be selectable once");
    assert_eq!(selected[0].backend, RouteBackend::Proxy);
}

#[tokio::test]
async fn confined_checkout_arguments_refuse_at_door_per_route() {
    let http = shards("http-", 9);
    let mcp = shards("mcp-", 31);
    let manifest = read_json(&Path::new(CORPUS).join("manifest.json"));
    let schemas = manifest["schemas"]
        .as_object()
        .expect("checkout tool schemas");
    assert_eq!(schemas.len(), mcp.len());
    for shard in &mcp {
        assert!(schemas.contains_key(shard["identity"].as_str().unwrap()));
    }
    let refused = json!({"status": 403, "body": {
        "error": "Request rejected", "code": "browser_authority_refused"
    }});
    for form in MODES {
        for mount in [GatewayMount::Proxy, GatewayMount::Native] {
            let door = Door::new(form, mount, None).await;
            let cookie = Some(("cookie", door.managed_cookie.as_str()));
            let mut mutations = 0;
            for shard in &http {
                let case = recorded_case(shard, Some("managed_cookie"), "default");
                let input = CheckoutRequest::http(shard, case);
                if matches!(input.method, Method::POST | Method::DELETE) {
                    mutations += 1;
                    assert_eq!(case["envelope"], refused);
                    door.refuses(
                        &input,
                        cookie,
                        &refused,
                        &format!("{form:?}/{mount:?} {}", shard["identity"]),
                    )
                    .await;
                }
            }
            assert_eq!(mutations, 6);
            for shard in &mcp {
                for input in CheckoutRequest::mcp(shard) {
                    let context = format!("{form:?}/{mount:?} {} {}", input.uri, shard["identity"]);
                    door.refuses(&input, cookie, &refused, &context).await;
                }
            }
        }
    }
}

async fn refused_http_rows(caller: &str, code: &str, header: Option<(&str, &str)>) {
    let http = shards("http-", 9);
    for form in MODES {
        let door = Door::new(form, GatewayMount::Native, None).await;
        for shard in &http {
            let case = recorded_case(shard, Some(caller), "default");
            assert_eq!(case["envelope"]["status"], 401);
            assert_eq!(case["envelope"]["body"]["code"], code);
            let input = CheckoutRequest::http(shard, case);
            door.refuses(
                &input,
                header,
                &case["envelope"],
                &format!("{form:?} {caller} {}", shard["identity"]),
            )
            .await;
        }
    }
}

#[tokio::test]
async fn missing_credential_refuses_per_http_row() {
    refused_http_rows("missing", "missing_auth", None).await;
}

fn agent_token_bearer() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let token = mint_agent_token(
        &KEY,
        &AgentTokenClaims {
            session_id: SESSION,
            project_id: PROJECT,
            machine_id: MACHINE,
            iat: now - 60,
            exp: now + 3600,
            agent_run_id: Some("d1000000-0000-4000-8000-000000000008"),
            managed_execution_id: None,
            kind: Some("agent_run"),
        },
    );
    format!("Bearer {token}")
}

#[tokio::test]
async fn agent_token_refuses_per_http_row() {
    let bearer = agent_token_bearer();
    refused_http_rows(
        "agent_token",
        "route_not_permitted",
        Some(("authorization", &bearer)),
    )
    .await;
}

#[test]
fn ordinary_browser_cookie_get_admits() {
    let Some((run, mut client)) = run_database() else {
        return;
    };
    insert_session(&mut client, TOKEN, "1 hour");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let pool = Pool::build(
            run.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-ag4-checkouts-admission-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("isolated cookie pool");
        let verifier = Arc::new(SessionCookieVerifier::new(Arc::new(pool)));
        let http = shards("http-", 9);
        let cookie = format!("gobby_session={TOKEN}");
        for form in MODES {
            let door = Door::new(form, GatewayMount::Native, Some(Arc::clone(&verifier))).await;
            for shard in &http {
                let case = recorded_case(shard, Some("api_key"), "default");
                let input = CheckoutRequest::http(shard, case);
                door.admits(&input, ("authorization", &door.api_key), "api_key")
                    .await;
                door.admits(&input, ("x-gobby-break-glass", BREAK_GLASS), "break_glass")
                    .await;
                if input.method == Method::GET {
                    door.admits(&input, ("cookie", &cookie), "ordinary_cookie")
                        .await;
                    door.admits(&input, ("cookie", &door.managed_cookie), "managed_cookie")
                        .await;
                }
            }
            let stats = http
                .iter()
                .find(|shard| shard["identity"] == STATS)
                .expect("stats shard");
            let omitted = recorded_case(stats, Some("managed_cookie"), "omitted");
            let foreign = recorded_case(stats, Some("managed_cookie"), "foreign-project");
            door.admits(
                &CheckoutRequest::http(stats, omitted),
                ("cookie", &door.managed_cookie),
                "managed_cookie",
            )
            .await;
            door.refuses(
                &CheckoutRequest::http(stats, foreign),
                Some(("cookie", &door.managed_cookie)),
                &foreign["envelope"],
                STATS,
            )
            .await;
        }
    });
}

#[tokio::test]
async fn real_checkouts_family_routes_through_the_door() {
    let proxy = Door::with_mode(
        StartForm::Worker,
        GatewayMount::Native,
        None,
        DoorMode::RealDefault,
    )
    .await;
    let get = CheckoutRequest {
        method: Method::GET,
        uri: "/api/source-control/worktrees".into(),
        json: Some(json!({})),
    };
    let delete = CheckoutRequest {
        method: Method::DELETE,
        uri: format!("/api/source-control/worktrees/{WORKTREE}"),
        json: Some(json!({})),
    };
    // The fake worker records JSON bodies for all verbs, including GET and DELETE.
    for input in [&get, &delete] {
        let expected = json!({"fixture_worker": true});
        proxy
            .worker
            .script(&input.uri, vec![(StatusCode::OK, expected.clone())]);
        let (status, body) = proxy
            .send(input, Some(("authorization", &proxy.api_key)))
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            serde_json::from_str::<Value>(&body).expect("worker JSON"),
            expected
        );
    }
    let requests = proxy.worker.requests();
    assert_eq!(
        requests.len(),
        2,
        "compiled Proxy backend must forward both requests"
    );
    for (recorded, input) in requests.iter().zip([&get, &delete]) {
        assert_eq!(recorded.method, input.method);
        assert_eq!(recorded.path, input.uri);
        assert_eq!(recorded.body, json!({}));
    }

    let shards = shards("http-", 9);
    let shard = shards
        .iter()
        .find(|shard| {
            shard["identity"] == "HTTP DELETE /api/source-control/worktrees/{worktree_id}"
        })
        .expect("worktree DELETE corpus shard");
    let native = Door::with_mode(
        StartForm::Worker,
        GatewayMount::Native,
        None,
        DoorMode::RealNative,
    )
    .await;
    let missing = recorded_case(shard, Some("missing"), "default");
    assert_eq!(missing["envelope"]["status"], 401);
    native
        .refuses(
            &CheckoutRequest::http(shard, missing),
            None,
            &missing["envelope"],
            "real Native DELETE missing credential",
        )
        .await;
    let agent = recorded_case(shard, Some("agent_token"), "default");
    assert_eq!(agent["envelope"]["status"], 401);
    let bearer = agent_token_bearer();
    native
        .refuses(
            &CheckoutRequest::http(shard, agent),
            Some(("authorization", &bearer)),
            &agent["envelope"],
            "real Native DELETE agent token",
        )
        .await;
    assert!(
        native.worker.requests().is_empty(),
        "native refusals never reach worker"
    );
}
