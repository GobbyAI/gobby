//! The gateway corpus and the gmcp wire contract replayed through the real front door, on
//! each `/mcp` mount.
//!
//! Every recorded case of the corpus's gateway family enters through a front door built by
//! the replay driver, whose family is proxied to a stub answering the recording, and is
//! compared with its recording as the driver compares every case. The compiled default
//! mount answers each one as recorded. The native mount, over a family context whose native
//! runtime holds a synthetic fixture tool family, a fixture policy, a fixture caller
//! resolver and an internal caller answering the liveness ping, answers each one as
//! recorded too, with no native dispatch and no policy pass: no recorded case names a
//! fixture tool, so each one the mount admits is relayed. The native mount authenticates a
//! `/mcp` request itself, so an HTTP case recorded with the API key presents the replay key
//! in its place, and one recorded with an agent-run token presents an agent-run bearer
//! signed with the key the mount's admission reads. On `/mcp` that admission refuses it as
//! Python did, and the backend never receives it. A call
//! of the fixture tool through the same door, in a session the relayed `initialize` opened,
//! is served natively and never reaches the stub.
//! Each daemon-facing request of the gmcp wire contract reaches the backend unchanged
//! through either mount, and its answer is the same on both.
//!
//! The existing corpus on code defaults is replayed unchanged by the driver's own self-replay
//! (`v3_cases_proxy_self_replay`), whose listeners are the compiled door this file names.

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{Method, Request, Response};
use bytes::Bytes;
#[cfg(unix)]
use gobby_core::admission::AgentClaims;
use gobby_core::admission::{InternalCall, InternalCallError, OutboundRequest};
use gobby_core::family::{
    BackendStatus, ConfigEpoch, Extensions as ContextExtensions, FamilyContext,
};
use gobby_core::mcp::{ToolContext, ToolDefinition, ToolFamily, ToolRegistry, ToolServer};
use gobby_core::route_family::BoxFut;
#[cfg(unix)]
use gobby_daemon::front_door::admission::agent::{AgentAuthority, AuthorityUnavailable};
use gobby_daemon::front_door::routes::FAMILIES;
use gobby_daemon::mcp::dispatch::{
    CallContext, CanonicalCall, PolicyError, PolicyOutcome, PreDispatch,
};
use gobby_daemon::mcp::intercept::{CallerSessions, NativeTools};
use gobby_daemon::mcp::routing::{Backend, BackendTable, ToolKey};
use gobby_daemon::mcp::runtime::NativeRuntime;
use gobby_daemon::mcp::surface::GatewayMount;
#[cfg(unix)]
use gobby_test_support::credentials::{
    AgentTokenClaims, mint_agent_token, write_capability_signing_key,
};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use crate::common::fixture_args::fixture_args;
use crate::http_replay::body_placeholders::{contract_body_placeholders, expand_body_placeholders};
use crate::http_replay::corpus::{Case, Kind, load_manifest};
use crate::http_replay::mcp_session::{
    replay_bearer, session_call_as, session_door, stub_answer, transport,
};
use crate::http_replay::{
    Backends, Door, Presents, Replay, Transports, classify, no_waivers, observe_on, open_window,
    start_door_task, v3_manifest,
};
use crate::mcp_runtime::{ContextHandles, no_node_name};

/// The corpus family whose cases this file replays.
const FAMILY: &str = "gateway";

/// The synthetic server the fixture family registers, and its one tool.
const FIXTURE_SERVER: &str = "fixture-replay";
const FIXTURE_TOOL: &str = "fixture_echo";

/// The caller session reference a fixture call names, and what it resolves to.
const CALLER_REF: &str = "#41";
const CALLER_SESSION: &str = "4c000000-0000-4000-8000-0000000000aa";
const CALLER_PROJECT: &str = "4c000000-0000-4000-8000-0000000000bb";

/// The gmcp wire contract: what gmcp sends the daemon for each of its own tools.
const WIRE_CASES: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../gmcp/contracts/wire_cases.v1.json"
));

type Shared<T> = Arc<Mutex<T>>;

fn count<T>(shared: &Shared<Vec<T>>) -> usize {
    shared.lock().expect("a fixture log").len()
}

/// The fixture family: one tool answering a fixed result, recording each dispatch.
struct FixtureFamily {
    dispatched: Shared<Vec<Value>>,
}

fixture_args!(FixtureArgs { "text", "x" });

impl ToolFamily for FixtureFamily {
    fn server(&self) -> ToolServer {
        let dispatched = Arc::clone(&self.dispatched);
        ToolServer::new(
            FIXTURE_SERVER,
            "Fixture replay server",
            vec![ToolDefinition::new(
                FIXTURE_TOOL,
                "Fixture tool",
                move |_ctx: ToolContext, FixtureArgs(arguments)| {
                    dispatched.lock().expect("dispatches").push(arguments);
                    async move { Ok(json!({"success": true, "echo": "fixture"})) }
                },
            )],
        )
    }
}

/// A policy that allows every call and records each pass.
struct FixturePolicy {
    passes: Shared<Vec<CanonicalCall>>,
}

impl PreDispatch for FixturePolicy {
    fn deadline(&self) -> Duration {
        Duration::from_secs(5)
    }

    fn before<'a>(
        &'a self,
        _ctx: &'a CallContext,
        call: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<PolicyOutcome, PolicyError>> {
        Box::pin(async move {
            self.passes.lock().expect("passes").push(call.clone());
            Ok(PolicyOutcome::Allow)
        })
    }
}

/// Resolves [`CALLER_REF`] to the fixture caller; any other reference to nothing.
struct FixtureSessions;

impl CallerSessions for FixtureSessions {
    fn resolve<'a>(
        &'a self,
        _inbound: &'a Parts,
        reference: &'a str,
        project: Option<&'a str>,
    ) -> BoxFut<'a, Option<CallContext>> {
        Box::pin(async move {
            (reference == CALLER_REF && project.is_none_or(|project| project == CALLER_PROJECT))
                .then(|| CallContext::new(CALLER_SESSION, Some(CALLER_PROJECT.into())))
        })
    }
}

/// An internal caller that answers every liveness ping with a correlated result.
struct LivePing {
    probes: Shared<Vec<()>>,
}

impl InternalCall for LivePing {
    fn forward<'a>(
        &'a self,
        _inbound: &'a Parts,
        outbound: OutboundRequest,
    ) -> BoxFut<'a, Result<Response<Body>, InternalCallError>> {
        Box::pin(async move {
            self.probes.lock().expect("probes").push(());
            let bytes = outbound
                .body
                .collect()
                .await
                .map(|body| body.to_bytes())
                .unwrap_or_default();
            let message: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            let reply = json!({"jsonrpc": "2.0", "id": message["id"].clone(), "result": {}});
            Ok(Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .body(Body::from(reply.to_string()))
                .expect("a ping answer"))
        })
    }
}

/// One native mount over the fixture family and policy, with what it observed.
struct Native {
    context: Arc<FamilyContext>,
    dispatched: Shared<Vec<Value>>,
    passes: Shared<Vec<CanonicalCall>>,
    probes: Shared<Vec<()>>,
    _status: watch::Sender<BackendStatus>,
    /// The Gobby home holding [`SIGNING_KEY`], which the mount verifies an agent bearer with.
    #[cfg(unix)]
    signing_home: tempfile::TempDir,
}

impl Native {
    async fn new() -> Self {
        let dispatched: Shared<Vec<Value>> = Arc::default();
        let passes: Shared<Vec<CanonicalCall>> = Arc::default();
        let probes: Shared<Vec<()>> = Arc::default();
        let registry = ToolRegistry::new(vec![Box::new(FixtureFamily {
            dispatched: Arc::clone(&dispatched),
        })])
        .expect("the fixture family composes");
        let entries: Vec<(ToolKey, Backend)> = registry
            .tools(FIXTURE_SERVER)
            .map(|tool| (ToolKey::new(FIXTURE_SERVER, tool.name()), Backend::Native))
            .collect();
        let policy = Arc::new(FixturePolicy {
            passes: Arc::clone(&passes),
        });
        let table = BackendTable::new(entries, Some(policy as Arc<dyn PreDispatch>))
            .expect("Native entries with a bound policy build");
        let tools = NativeTools::new(registry, table, Arc::new(FixtureSessions));
        let mut extensions = ContextExtensions::new();
        extensions.insert(Arc::new(LivePing {
            probes: Arc::clone(&probes),
        }) as Arc<dyn InternalCall>);
        extensions.insert(tools);
        let (status, receiver) = watch::channel(BackendStatus::Starting { pid: 100 });
        let context = ContextHandles::new(Some(receiver), ConfigEpoch::unpublished())
            .install(extensions, GatewayMount::Native, no_node_name())
            .await;
        let context = Arc::new(context);
        assert!(
            context
                .extension::<NativeRuntime>()
                .and_then(|runtime| runtime.sessions().cloned())
                .is_some(),
            "the native runtime holds a session table, so the mount can serve natively"
        );
        #[cfg(unix)]
        let signing_home = tempfile::tempdir().expect("a temporary gobby home");
        #[cfg(unix)]
        write_capability_signing_key(signing_home.path(), &SIGNING_KEY)
            .expect("write the signing key");
        Self {
            context,
            dispatched,
            passes,
            probes,
            _status: status,
            #[cfg(unix)]
            signing_home,
        }
    }

    /// The native mount's door, presenting `presents`.
    fn door(&self, presents: Presents) -> Door {
        Door {
            families: GatewayMount::Native.families(FAMILIES),
            context: Some(Arc::clone(&self.context)),
            presents,
        }
    }

    /// The door `case` enters through on the native mount, which authenticates a `/mcp`
    /// request itself: an HTTP case recorded with the API key presents the replay key in its
    /// place, and one recorded with an agent-run token presents an agent-run bearer the
    /// mount's admission verifies.
    fn door_for(&self, case: &Case) -> Door {
        let credential = recorded_credential(case);
        let presents = match credential.as_str() {
            API_KEY_CREDENTIAL => Presents::ReplayKey,
            #[cfg(unix)]
            value if value.starts_with(AGENT_RUN_CREDENTIAL) => {
                Presents::Agent(crate::http_replay::AgentBearer {
                    home: self.signing_home.path().to_owned(),
                    authority: Arc::new(EveryAgentLive),
                    bearer: agent_run_bearer(),
                    identity: agent_run_identity(),
                })
            }
            _ => Presents::AsRecorded,
        };
        self.door(presents)
    }
}

/// The key [`agent_run_bearer`] is signed with.
#[cfg(unix)]
const SIGNING_KEY: [u8; 32] = [9; 32];

/// The session, project and run [`agent_run_bearer`] claims.
#[cfg(unix)]
const AGENT_SESSION: &str = "4d000000-0000-4000-8000-000000000001";
#[cfg(unix)]
const AGENT_PROJECT: &str = "4d000000-0000-4000-8000-000000000002";
#[cfg(unix)]
const AGENT_RUN: &str = "4d000000-0000-4000-8000-000000000004";

/// The identity headers the recorder sends beside an agent-run token: its run, its session
/// and its caller project.
#[cfg(unix)]
fn agent_run_identity() -> Vec<(&'static str, String)> {
    vec![
        ("x-gobby-agent-run-id", AGENT_RUN.to_owned()),
        ("x-gobby-session-id", AGENT_SESSION.to_owned()),
        ("x-gobby-project-id", AGENT_PROJECT.to_owned()),
    ]
}

/// A well-signed agent-run bearer, live for years, as Python issues one for a run.
#[cfg(unix)]
fn agent_run_bearer() -> String {
    let token = mint_agent_token(
        &SIGNING_KEY,
        &AgentTokenClaims {
            session_id: AGENT_SESSION,
            project_id: AGENT_PROJECT,
            machine_id: "4d000000-0000-4000-8000-000000000003",
            iat: 1_700_000_000,
            exp: 4_000_000_000,
            agent_run_id: Some(AGENT_RUN),
            managed_execution_id: None,
            kind: Some("agent_run"),
        },
    );
    format!("Bearer {token}")
}

/// Hub state under which every agent capability is live and no session reference resolves.
#[cfg(unix)]
struct EveryAgentLive;

#[cfg(unix)]
impl AgentAuthority for EveryAgentLive {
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

/// The compiled default mount's door: the compiled families, with the default context.
fn proxy_door() -> Door {
    Door::of(&GatewayMount::Proxy.families(FAMILIES))
}

/// The credential a recorded case declares for the API key the recorder presented.
const API_KEY_CREDENTIAL: &str = "operator";

/// The prefix of the credential a recorded case declares for an agent-run token the recorder
/// minted for one of its seeded principals.
const AGENT_RUN_CREDENTIAL: &str = "agent_run:";

/// The `credential` a case's recording declares, read from its file.
fn recorded_credential(case: &Case) -> String {
    let path = v3_manifest().with_file_name(format!("{}.json", case.name));
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{} is read: {error}", path.display()));
    let recorded: Value = serde_json::from_str(&text).expect("a case file is JSON");
    recorded["credential"]
        .as_str()
        .expect("a case declares its credential")
        .to_owned()
}

/// Every gateway case of the v3 corpus, each entering through the front door over HTTP.
fn gateway_cases() -> Vec<Case> {
    let cases: Vec<Case> = load_manifest(&v3_manifest())
        .expect("the v3 manifest")
        .into_iter()
        .filter(|case| case.family == FAMILY)
        .collect();
    assert!(!cases.is_empty(), "the corpus holds gateway cases");
    let other: Vec<&str> = cases
        .iter()
        .filter(|case| {
            let http = case.kind == Kind::Http
                || (case.kind == Kind::Mcp && transport(case) == Some("http"));
            !http || case.target == "backend"
        })
        .map(|case| case.name.as_str())
        .collect();
    assert_eq!(
        other,
        Vec::<&str>::new(),
        "every gateway case enters through the front door over HTTP"
    );
    cases
}

/// The cases whose replay through the door `door` names for each does not answer the
/// recording, by name, each with how it differed and what it answered.
async fn mismatches(cases: &[Case], door: impl Fn(&Case) -> Door) -> BTreeMap<String, String> {
    let home = tempfile::tempdir().expect("home");
    let window = open_window();
    let mut differ = BTreeMap::new();
    for case in cases {
        let observed = observe_on(
            case,
            home.path(),
            &window,
            &Transports::recorded(),
            &door(case),
        )
        .await
        .unwrap_or_else(|error| panic!("{} is observed: {error:?}", case.name));
        let difference = match classify(case, &no_waivers(), &observed, &window) {
            Ok(Replay::Match) => continue,
            Ok(replay) => format!("{replay:?}"),
            Err(error) => format!("{error:?}"),
        };
        differ.insert(
            case.name.clone(),
            format!("{difference}, answered {}", observed.response),
        );
    }
    differ
}

#[test]
fn the_compiled_mount_registers_the_gateway_claims() {
    let compiled: Vec<&str> = FAMILIES.iter().map(|family| family.name()).collect();
    let mounted: Vec<&str> = GatewayMount::Proxy
        .families(FAMILIES)
        .iter()
        .map(|family| family.name())
        .collect();
    assert_eq!(mounted, compiled, "the explicit proxy mount adds no family");

    let families = GatewayMount::default().families(FAMILIES);
    let gateway = families
        .iter()
        .find(|family| family.name() == "mcp_gateway")
        .expect("the compiled default must register the gateway family");

    let claims = [
        (Method::POST, "/mcp"),
        (Method::GET, "/api/mcp/tools"),
        (Method::POST, "/api/mcp/tools/call"),
        (Method::POST, "/api/mcp/tools/schema"),
        (Method::GET, "/api/mcp/fixture-replay/tools"),
        (Method::POST, "/api/mcp/fixture-replay/tools/fixture_echo"),
    ];
    for (method, path) in claims {
        assert!(
            gateway
                .route_claims()
                .iter()
                .any(|claim| claim.matches(&method, path, false)),
            "the compiled gateway must claim {method} {path}"
        );
    }
}

#[tokio::test]
async fn every_gateway_case_answers_its_recording_on_the_compiled_mount() {
    let cases = gateway_cases();
    let differ = mismatches(&cases, |_| proxy_door()).await;
    assert!(
        differ.is_empty(),
        "every gateway case replays as recorded through the compiled mount: {differ:#?}"
    );
}

#[tokio::test]
async fn every_gateway_case_answers_its_recording_on_the_native_mount_with_a_fixture_family() {
    let cases = gateway_cases();
    #[cfg(not(unix))]
    let cases: Vec<_> = cases
        .into_iter()
        .filter(|case| !recorded_credential(case).starts_with(AGENT_RUN_CREDENTIAL))
        .collect();
    let native = Native::new().await;
    let differ = mismatches(&cases, |case| native.door_for(case)).await;
    assert!(
        differ.is_empty(),
        "every gateway case replays as recorded through the native mount: {differ:#?}"
    );
    assert_eq!(
        count(&native.dispatched),
        0,
        "no recorded case is dispatched natively"
    );
    assert_eq!(
        count(&native.passes),
        0,
        "no recorded case passes the policy"
    );
}

/// The wire form of a recorded `/mcp` request, every body placeholder expanded, and the
/// large-body sizes its answer is contracted with.
fn recorded_wire(request: &Value) -> (Received, BTreeSet<usize>) {
    let (request, _, lengths) =
        expand_body_placeholders(request, Value::Null).expect("the request's placeholders expand");
    let sent = (
        request["method"].as_str().expect("a method").to_owned(),
        request["path"].as_str().expect("a path").to_owned(),
        serde_json::to_vec(&request["body"]).expect("a body"),
    );
    (sent, lengths)
}

#[test]
fn a_recorded_request_carries_its_body_placeholders_expanded() {
    let ((_, _, body), lengths) = recorded_wire(&json!({
        "method": "POST",
        "path": "/mcp",
        "body": {"cursor": {"@b64json": {"p": "x"}}, "text": "@large_body:40@"},
    }));

    assert_eq!(
        String::from_utf8(body).expect("utf-8"),
        r#"{"cursor":"eyJwIjoieCJ9","text":"synthetic large body text. synthetic lar"}"#
    );
    assert_eq!(lengths, BTreeSet::from([40]));
}

#[cfg(unix)]
#[tokio::test]
async fn the_native_mount_refuses_each_agent_run_mcp_case_itself_and_relays_nothing() {
    let native = Native::new().await;
    let mut refused = Vec::new();
    for case in gateway_cases() {
        let door = native.door_for(&case);
        let Presents::Agent(agent) = &door.presents else {
            continue;
        };
        let bearer = agent.bearer.clone();
        let path = v3_manifest().with_file_name(format!("{}.json", case.name));
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("{} is read: {error}", path.display()));
        let recorded: Value = serde_json::from_str(&text).expect("a case file is JSON");
        let request = &recorded["request"];
        if request["path"] != "/mcp" {
            continue;
        }
        let (sent, lengths) = recorded_wire(request);
        let (backend, received) = recording_backend().await;
        let home = tempfile::tempdir().expect("home");
        let (addr, task) = start_door_task(&door, &Backends::new([]), backend, home.path()).await;
        let (status, body) = send(addr, &bearer, &sent).await;
        task.abort();
        let body: Value = serde_json::from_slice(&body).expect("a JSON answer");
        let answer = contract_body_placeholders(
            json!({"status": status, "body": body}),
            &lengths,
            &case.b64json_answers,
        );
        assert_eq!(
            (status, answer["body"].clone()),
            (
                u16::try_from(recorded["response"]["status"].as_u64().expect("a status"))
                    .expect("an HTTP status"),
                recorded["response"]["body"].clone(),
            ),
            "{} answers its recording",
            case.name
        );
        assert!(
            received.lock().expect("received").is_empty(),
            "{} never reaches the backend",
            case.name
        );
        refused.push(case.name);
    }
    assert!(
        !refused.is_empty(),
        "the corpus holds a /mcp gateway case recorded with an agent-run token"
    );
}

/// The `tools/call` messages a counting session stub received.
type Calls = Shared<Vec<Value>>;

/// A session stub whose call answer is `call_reply`, recording each message it receives.
async fn counting_stub(call_reply: Value) -> (SocketAddr, Calls) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind the session stub");
    let addr = listener.local_addr().expect("the stub address");
    let received: Calls = Arc::default();
    let log = Arc::clone(&received);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let log = Arc::clone(&log);
            let call_reply = call_reply.clone();
            tokio::spawn(async move {
                let service = service_fn(move |request: Request<Incoming>| {
                    let log = Arc::clone(&log);
                    let call_reply = call_reply.clone();
                    async move {
                        let (parts, body) = request.into_parts();
                        let bytes = body
                            .collect()
                            .await
                            .map(|body| body.to_bytes())
                            .unwrap_or_default();
                        let message: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                        log.lock().expect("messages").push(message.clone());
                        let header = |name: &str| {
                            parts
                                .headers
                                .get(name)
                                .and_then(|value| value.to_str().ok())
                        };
                        Ok::<_, Infallible>(stub_answer(
                            &message,
                            header("authorization"),
                            header("mcp-session-id"),
                            &call_reply,
                        ))
                    }
                });
                let _ = server_http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (addr, received)
}

fn methods(received: &Calls) -> Vec<String> {
    received
        .lock()
        .expect("messages")
        .iter()
        .map(|message| message["method"].as_str().unwrap_or_default().to_owned())
        .collect()
}

#[tokio::test]
async fn a_fixture_tool_call_is_served_natively_in_a_session_the_relayed_initialize_opened() {
    let native = Native::new().await;
    let relayed = json!({"jsonrpc": "2.0", "id": 2, "result": {"content": [{"type": "text", "text": "relayed"}], "isError": false}});
    let (stub, received) = counting_stub(relayed).await;
    let home = tempfile::tempdir().expect("home");
    let (addr, task) = session_door(&native.door(Presents::ReplayKey), stub, home.path()).await;
    let invocation = json!({
        "tool": "call_tool",
        "arguments": {
            "server_name": FIXTURE_SERVER,
            "tool_name": FIXTURE_TOOL,
            "arguments": {"text": "fixture"},
            "session_id": CALLER_REF,
        },
    });
    // The SDK's Host check on a loopback bind takes a loopback host with a port.
    let host = format!("127.0.0.1:{}", addr.port());
    let answered = session_call_as(addr, &host, &invocation).await;
    task.abort();
    let answered = answered.expect("the fixture call answers");
    assert_eq!(
        answered,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "result": {
                "content": [{"type": "text", "text": "{\n  \"echo\": \"fixture\"\n}"}],
                "isError": false,
            },
        }),
        "the fixture tool's result, in Python's /mcp call_tool shape"
    );
    assert_eq!(
        methods(&received),
        ["initialize", "notifications/initialized"],
        "the stub receives the session's handshake and never the call"
    );
    assert_eq!(
        *native.dispatched.lock().expect("dispatches"),
        [json!({"text": "fixture"})],
        "the fixture tool is dispatched once with the call's arguments"
    );
    assert_eq!(count(&native.passes), 1, "the call passes the policy once");
    assert!(
        count(&native.probes) >= 1,
        "the session is probed live before the call is served"
    );
}

#[tokio::test]
async fn the_call_tool_wrapper_preserves_omitted_null_and_present_arguments() {
    let native = Native::new().await;
    let (stub, _) = counting_stub(json!({})).await;
    let home = tempfile::tempdir().expect("home");
    let (addr, task) = session_door(&native.door(Presents::ReplayKey), stub, home.path()).await;
    let host = format!("127.0.0.1:{}", addr.port());
    let rows = [json!({}), json!({"x": null}), json!({"x": 1})];
    for arguments in &rows {
        let invocation = json!({
            "tool": "call_tool",
            "arguments": {
                "server_name": FIXTURE_SERVER,
                "tool_name": FIXTURE_TOOL,
                "arguments": arguments,
                "session_id": CALLER_REF,
            },
        });
        let answer = session_call_as(addr, &host, &invocation)
            .await
            .expect("the wrapped call answers");
        assert_eq!(answer["result"]["isError"], false, "{arguments}: {answer}");
    }
    task.abort();
    assert_eq!(
        *native.dispatched.lock().expect("dispatches"),
        rows,
        "the handler receives no x key, x as null, and x as 1, respectively"
    );
}

/// One request a recording backend received: its method, its request target and its body.
type Received = (String, String, Vec<u8>);

/// A backend that records each request and answers it with a fixed JSON body.
async fn recording_backend() -> (SocketAddr, Shared<Vec<Received>>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind the recording backend");
    let addr = listener.local_addr().expect("the backend address");
    let received: Shared<Vec<Received>> = Arc::default();
    let log = Arc::clone(&received);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let log = Arc::clone(&log);
            tokio::spawn(async move {
                let service = service_fn(move |request: Request<Incoming>| {
                    let log = Arc::clone(&log);
                    async move {
                        let (parts, body) = request.into_parts();
                        let bytes = body
                            .collect()
                            .await
                            .map(|body| body.to_bytes())
                            .unwrap_or_default();
                        log.lock().expect("received").push((
                            parts.method.to_string(),
                            parts.uri.to_string(),
                            bytes.to_vec(),
                        ));
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(200)
                                .header("content-type", "application/json")
                                .body(Full::new(Bytes::from_static(b"{\"success\":true}")))
                                .expect("a backend answer"),
                        )
                    }
                });
                let _ = server_http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (addr, received)
}

/// Each daemon-facing request of the gmcp wire contract, as gmcp sends it: its method, its
/// request target and its body.
fn wire_requests() -> Vec<Received> {
    let cases: Value = serde_json::from_str(WIRE_CASES).expect("the gmcp wire contract");
    let mut requests = Vec::new();
    for forwarded in cases["forwarded"].as_array().expect("forwarded calls") {
        for request in forwarded["requests"].as_array().expect("requests") {
            let query: Vec<String> = request["query"]
                .as_object()
                .expect("a query object")
                .iter()
                .map(|(name, value)| format!("{name}={}", value.as_str().expect("a query value")))
                .collect();
            let path = request["path"].as_str().expect("a path");
            let target = if query.is_empty() {
                path.to_owned()
            } else {
                format!("{path}?{}", query.join("&"))
            };
            let body = match &request["body"] {
                Value::Null => Vec::new(),
                body => serde_json::to_vec(body).expect("a body"),
            };
            requests.push((
                request["method"].as_str().expect("a method").to_owned(),
                target,
                body,
            ));
        }
    }
    assert!(
        !requests.is_empty(),
        "the wire contract holds daemon-facing requests"
    );
    requests
}

/// Send one request to `addr` with `bearer` as its `authorization`, and read its status and
/// body.
async fn send(addr: SocketAddr, bearer: &str, (method, target, body): &Received) -> (u16, Vec<u8>) {
    let mut request = Request::builder()
        .method(method.as_str())
        .uri(target.as_str())
        .header("host", "localhost")
        .header("connection", "close")
        .header("authorization", bearer);
    if !body.is_empty() {
        request = request.header("content-type", "application/json");
    }
    let request = request
        .body(Full::new(Bytes::from(body.clone())))
        .expect("a request");
    let stream = TcpStream::connect(addr).await.expect("connect the door");
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .expect("a handshake");
    tokio::spawn(connection);
    let response = sender.send_request(request).await.expect("an answer");
    let status = response.status().as_u16();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("an answer body")
        .to_bytes();
    (status, body.to_vec())
}

/// What each wire request answered through `door`, and what the backend received.
async fn wire_replay(door: &Door) -> (Vec<(u16, Vec<u8>)>, Vec<Received>) {
    let (backend, received) = recording_backend().await;
    let home = tempfile::tempdir().expect("home");
    let (addr, task) = session_door(door, backend, home.path()).await;
    let mut answers = Vec::new();
    let bearer = replay_bearer();
    for request in wire_requests() {
        answers.push(send(addr, &bearer, &request).await);
    }
    task.abort();
    let received = received.lock().expect("received").clone();
    (answers, received)
}

#[tokio::test]
async fn each_gmcp_wire_request_reaches_the_backend_unchanged_on_either_mount() {
    let sent = wire_requests();
    let (proxy_answers, proxy_received) = wire_replay(&proxy_door()).await;
    let native = Native::new().await;
    let (native_answers, native_received) = wire_replay(&native.door(Presents::ReplayKey)).await;
    assert_eq!(
        proxy_received, sent,
        "the compiled mount relays each wire request unchanged"
    );
    assert_eq!(
        native_received, sent,
        "the native mount relays each wire request unchanged"
    );
    assert!(
        proxy_answers
            .iter()
            .all(|(status, body)| *status == 200 && body == b"{\"success\":true}"),
        "each wire request gets the backend's answer: {proxy_answers:?}"
    );
    assert_eq!(
        native_answers, proxy_answers,
        "each wire request answers the same on both mounts"
    );
    assert_eq!(
        count(&native.dispatched),
        0,
        "no wire request is dispatched"
    );
    assert_eq!(
        count(&native.passes),
        0,
        "no wire request passes the policy"
    );
}
