//! Native `list_tools` and `get_tool_schema` on `/mcp`, through the real front door.
//!
//! The discovery meta-tools are served natively under the same interception conditions as
//! `call_tool`, with the inner server (for `list_tools`) or server:tool (for
//! `get_tool_schema`) taking the place of the call's inner tool, and with no policy pass,
//! as in Python. A server with a Native entry is listed from Python's own list, fetched
//! through the internal caller, with the Native entries overlaid, and from the Native
//! entries alone when Python does not know the server. A Native schema is answered from the
//! registry and records its lease for the resolved caller session. A request failing any
//! condition is relayed whole, fetches nothing and records no lease, so Python answers it
//! and Python writes whatever lease it grants.
//!
//! The expected wire bytes are Python's: `list_tools` and `get_tool_schema` answer one SSE
//! event whose result carries the payload as indented JSON text, `isError` false, and the
//! payload again as `structuredContent`, with `success` kept.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::fixture_database::migrated_database;
use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{Method, Response};
use gobby_core::admission::{InternalCall, InternalCallError, OutboundRequest};
use gobby_core::family::{
    BackendStatus, ConfigEpoch, Extensions as ContextExtensions, FamilyContext,
};
use gobby_core::mcp::{ToolContext, ToolDefinition, ToolFamily, ToolRegistry, ToolServer};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::mcp::discovery;
use gobby_daemon::mcp::dispatch::{
    CallContext, CanonicalCall, PolicyError, PolicyOutcome, PostDispatch, PreDispatch,
};
use gobby_daemon::mcp::intercept::NativeTools;
use gobby_daemon::mcp::leases::{HubLeases, LeaseError, LeaseStore, Leases};
use gobby_daemon::mcp::resolve::{AliasTable, PROXY_NAMESPACE};
use gobby_daemon::mcp::routing::{Backend, BackendTable, ToolKey};
use gobby_daemon::mcp::runtime::NativeRuntime;
use gobby_daemon::mcp::session::{EffectBarrier, OwnerKey, SessionTable};
use gobby_daemon::mcp::surface::GatewayMount;
use gobby_test_support::database::RunDatabase;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::common::fixture_args::fixture_args;
use crate::mcp_intercept::{
    Answer, CALLER_PROJECT, CALLER_REF, CALLER_SESSION, FixedKey, FixtureSessions, Gap, Probe,
    Relayed, SESSION, Shared, api_key_owner, auth, json_response, native_headers, send,
    stub_backend, take,
};
use crate::mcp_runtime::{ContextHandles, no_node_name};

/// A synthetic server whose every tool is Native.
const NATIVE: &str = "fixture-native";
/// A synthetic server whose one registry tool is Native, which Python serves alongside a
/// tool the registry does not hold.
const PARTIAL: &str = "fixture-partial";
/// A synthetic server with Native, Proxy and Compare tools.
const MIXED: &str = "fixture-mixed";
/// A synthetic server whose only tool is Proxy.
const RELAYED: &str = "fixture-relayed";
/// A server no registry holds.
const UNKNOWN: &str = "fixture-unknown";
/// A synthetic server whose one tool takes a typed input with required properties.
const TYPED: &str = "fixture-typed";
/// A synthetic alias of [`NATIVE`] in the fixture's alias table.
const NATIVE_ALIAS: &str = "fixture-native-alias";

// The fixture's tools.

/// A fixture family contributing one server of tools that each count their dispatches.
struct Family {
    server: &'static str,
    description: &'static str,
    tools: Vec<(&'static str, &'static str, Option<&'static str>)>,
    dispatched: Shared<usize>,
}

impl ToolFamily for Family {
    fn server(&self) -> ToolServer {
        let tools = self
            .tools
            .iter()
            .map(|(name, description, brief)| {
                let dispatched = Arc::clone(&self.dispatched);
                if *name == "fixture_list" {
                    return ToolDefinition::new(
                        name,
                        description,
                        move |_ctx: ToolContext, arguments: MemoryReadArguments<false>| {
                            *dispatched.lock().expect("dispatches") += 1;
                            async move { Ok(arguments.0) }
                        },
                    );
                }
                if *name == "fixture_search" {
                    return ToolDefinition::new(
                        name,
                        description,
                        move |_ctx: ToolContext, arguments: MemoryReadArguments<true>| {
                            *dispatched.lock().expect("dispatches") += 1;
                            async move { Ok(arguments.0) }
                        },
                    );
                }
                if *name == "native_only" {
                    // A typed input with no required field and no declared property: Python's
                    // argument check refuses every argument before the handler runs, and the
                    // brief stays the description's first sentence.
                    return ToolDefinition::new(
                        name,
                        description,
                        move |_ctx: ToolContext, _flags: BTreeMap<String, bool>| {
                            *dispatched.lock().expect("dispatches") += 1;
                            async move { Ok(json!({"success": true})) }
                        },
                    );
                }
                if *name == "ranged" {
                    // A typed input with two required integers and no other field. A
                    // range whose start passes its end raises an argument error.
                    return ToolDefinition::new(
                        name,
                        description,
                        move |_ctx: ToolContext, range: std::ops::Range<i64>| {
                            *dispatched.lock().expect("dispatches") += 1;
                            async move {
                                assert!(
                                    range.start <= range.end,
                                    "fixture range argument out of order"
                                );
                                Ok(json!({"success": true}))
                            }
                        },
                    );
                }
                if *name == "scoped" {
                    // Requires a session and a project argument, and answers with the ones
                    // it was given.
                    return ToolDefinition::new(
                        name,
                        description,
                        move |_ctx: ToolContext, scoped: ScopedArguments| {
                            *dispatched.lock().expect("dispatches") += 1;
                            async move { Ok(scoped.received()) }
                        },
                    );
                }
                if *name == "bounded" {
                    // Two required integers, each bounded to 0..=255 by its schema, which
                    // only the registry's schema check enforces.
                    return ToolDefinition::new(
                        name,
                        description,
                        move |_ctx: ToolContext, _range: std::ops::Range<u8>| {
                            *dispatched.lock().expect("dispatches") += 1;
                            async move { Ok(json!({"success": true})) }
                        },
                    );
                }
                let definition = if *name == "first_tool" {
                    // Declares the keys its handler reads, which the gateway's argument
                    // check otherwise refuses.
                    ToolDefinition::new(
                        name,
                        description,
                        move |_ctx: ToolContext, FirstToolArgs(arguments)| {
                            *dispatched.lock().expect("dispatches") += 1;
                            async move { fixture_answer(&arguments) }
                        },
                    )
                } else {
                    ToolDefinition::new(
                        name,
                        description,
                        move |_ctx: ToolContext, arguments: Value| {
                            *dispatched.lock().expect("dispatches") += 1;
                            async move { fixture_answer(&arguments) }
                        },
                    )
                };
                let definition = if *name == "second_tool" {
                    definition.output_schema::<bool>()
                } else {
                    definition
                };
                match brief {
                    Some(brief) => definition.brief(brief),
                    None => definition,
                }
            })
            .collect();
        ToolServer::new(self.server, self.description, tools)
    }
}

fixture_args!(FirstToolArgs { "invalid", "refuse", "raise", "returned_failure" });

// Publish the dormant memory descriptors without invoking either memory handler.
#[derive(serde::Deserialize)]
#[serde(transparent)]
struct MemoryReadArguments<const SEARCH: bool>(Value);

impl<const SEARCH: bool> schemars::JsonSchema for MemoryReadArguments<SEARCH> {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        if SEARCH { "MemorySearch" } else { "MemoryList" }.into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let name = if SEARCH {
            "search_memories"
        } else {
            "list_memories"
        };
        let descriptor = gobby_memory::mcp::descriptors::descriptors()
            .into_iter()
            .find(|descriptor| descriptor.name == name)
            .expect("memory read descriptor");
        schemars::Schema::try_from(descriptor.input_schema).expect("an input schema object")
    }
}

/// A default fixture tool's answer to `arguments`.
fn fixture_answer(arguments: &Value) -> Result<Value, gobby_core::mcp::ToolError> {
    if arguments["invalid"] == true {
        return Err(gobby_core::mcp::ToolError::InvalidArguments(
            "invalid fixture arguments".into(),
        ));
    }
    // The handler's own refusal, with the text the call sends.
    if let Some(message) = arguments["refuse"].as_str() {
        return Err(gobby_core::mcp::ToolError::InvalidArguments(
            message.to_owned(),
        ));
    }
    // Raises with the text the call sends.
    if let Some(message) = arguments["raise"].as_str() {
        panic!("{message}");
    }
    if arguments["returned_failure"] == true {
        return Ok(json!({"success": false, "error": "fixture result"}));
    }
    Ok(json!({"success": true}))
}

/// The input of a fixture tool whose schema requires a session and a project argument.
#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ScopedArguments {
    session_id: String,
    project_id: String,
}

impl ScopedArguments {
    /// The tool's answer: the session and project arguments it was given.
    fn received(&self) -> Value {
        json!({
            "success": true,
            "session_id": self.session_id,
            "project_id": self.project_id,
        })
    }
}

/// The fixture registry: [`NATIVE`] with a tool that carries its own brief and one that
/// does not, [`MIXED`] in an order that differs from Python's list of it, [`RELAYED`],
/// [`TYPED`], and [`PARTIAL`].
fn registry(dispatched: &Shared<usize>) -> ToolRegistry {
    let family = |server, description, tools| -> Box<dyn ToolFamily> {
        Box::new(Family {
            server,
            description,
            tools,
            dispatched: Arc::clone(dispatched),
        })
    };
    ToolRegistry::new(vec![
        family(
            NATIVE,
            "Fixture native server",
            vec![
                (
                    "first_tool",
                    "First caf\u{e9}. More.",
                    Some("First caf\u{e9}."),
                ),
                ("second_tool", "Second. More text.", None),
            ],
        ),
        family(
            MIXED,
            "Fixture mixed server",
            vec![
                ("native_late", "Native late. Detail.", None),
                ("proxy_tool", "Native proxy description.", None),
                ("native_early", "Native early. Detail.", None),
                ("compare_tool", "Native compare description.", None),
                ("native_only", "Native only. Detail.", None),
            ],
        ),
        family(
            RELAYED,
            "Fixture relayed server",
            vec![("relayed_tool", "Relayed tool.", None)],
        ),
        family(
            TYPED,
            "Fixture typed server",
            vec![
                ("ranged", "Ranged. Detail.", None),
                ("bounded", "Bounded. Detail.", None),
                ("scoped", "Scoped. Detail.", None),
                ("empty_schema", "Empty schema. Detail.", None),
                ("fixture_list", "Fixture list.", None),
                ("fixture_search", "Fixture search.", None),
            ],
        ),
        family(
            PARTIAL,
            "Fixture partial server",
            vec![("partial_native", "Partial native. Detail.", None)],
        ),
    ])
    .expect("the fixture families compose")
}

fn backend_of(server: &str, tool: &str) -> Backend {
    match (server, tool) {
        (MIXED, "proxy_tool") | (RELAYED, _) => Backend::Proxy,
        (MIXED, "compare_tool") => Backend::Compare,
        _ => Backend::Native,
    }
}

/// A policy that allows every call and counts its passes; discovery must make none.
struct CountingPolicy {
    passes: Shared<usize>,
}

impl PreDispatch for CountingPolicy {
    fn deadline(&self) -> Duration {
        Duration::from_millis(200)
    }

    fn before<'a>(
        &'a self,
        _ctx: &'a CallContext,
        _call: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<PolicyOutcome, PolicyError>> {
        Box::pin(async move {
            *self.passes.lock().expect("policy passes") += 1;
            Ok(PolicyOutcome::Allow)
        })
    }
}

/// A post-dispatch hook that counts its calls.
struct CountingHook {
    calls: Shared<usize>,
}

impl PostDispatch for CountingHook {
    fn after<'a>(
        &'a self,
        _ctx: &'a CallContext,
        _call: &'a CanonicalCall,
        _result: &'a Value,
    ) -> BoxFut<'a, ()> {
        Box::pin(async move { *self.calls.lock().expect("hook calls") += 1 })
    }
}

/// A lease store that records every append, or refuses every one while told to fail.
#[derive(Default)]
struct RecordingStore {
    appends: Shared<Vec<(String, String)>>,
    fail: Mutex<bool>,
}

impl LeaseStore for RecordingStore {
    fn append<'a>(
        &'a self,
        session_id: &'a str,
        entry: &'a str,
    ) -> BoxFut<'a, Result<(), LeaseError>> {
        Box::pin(async move {
            if *self.fail.lock().expect("fail switch") {
                return Err(LeaseError::NotASession);
            }
            self.appends
                .lock()
                .expect("appends")
                .push((session_id.to_owned(), entry.to_owned()));
            Ok(())
        })
    }
}

// Python behind the internal caller.

/// How Python answers the gateway's fetch of its list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Listing {
    /// Python lists [`native_list`] for [`NATIVE`] and its alias, and [`python_list`] for
    /// any other server.
    Listed,
    /// Python does not know the server.
    NotFound,
    /// Python reports a close server name along with the missing server.
    Suggestion,
    /// Python refuses the caller session.
    Refused,
    /// Python could not discover the server's tools.
    DiscoveryError,
    /// Python answers with a JSON-RPC error.
    Failed,
    /// Python lists [`partial_list`].
    Partial,
    /// Python answers [`python_list`] as a result with an error member beside it.
    ResultAndError,
}

/// One request the gateway sent Python through the internal caller, other than a probe:
/// its method and path, its session header and its JSON-RPC params.
#[derive(Clone, Debug, PartialEq)]
struct Fetched {
    method: Method,
    path: String,
    session: Option<String>,
    params: Value,
}

/// An in-memory internal caller standing in for Python's `/mcp`: it answers a `ping` with a
/// result (or 404 while told to), answers a `tools/call` with its scripted [`Listing`] in
/// Python's wire shape, counts the pings and records every other request.
struct FakePython {
    ping_found: Mutex<bool>,
    listing: Mutex<Listing>,
    pings: Mutex<usize>,
    fetched: Shared<Vec<Fetched>>,
}

impl InternalCall for FakePython {
    fn forward<'a>(
        &'a self,
        _inbound: &'a Parts,
        outbound: OutboundRequest,
    ) -> BoxFut<'a, Result<Response<Body>, InternalCallError>> {
        Box::pin(async move {
            let session = outbound
                .headers
                .get("mcp-session-id")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let bytes = outbound
                .body
                .collect()
                .await
                .map(|body| body.to_bytes())
                .unwrap_or_default();
            let message: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            let id = message.get("id").cloned().unwrap_or(Value::Null);
            if message.get("method").and_then(Value::as_str) == Some("ping") {
                *self.pings.lock().expect("pings") += 1;
                return Ok(if *self.ping_found.lock().expect("ping switch") {
                    json_response(200, &json!({"jsonrpc": "2.0", "id": id, "result": {}}))
                } else {
                    json_response(
                        404,
                        &json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32600, "message": "Session not found"}}),
                    )
                });
            }
            self.fetched.lock().expect("fetched").push(Fetched {
                method: outbound.method.clone(),
                path: outbound.path.clone(),
                session,
                params: message.get("params").cloned().unwrap_or(Value::Null),
            });
            let listing = *self.listing.lock().expect("listing");
            let server = message
                .pointer("/params/arguments/server_name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            Ok(match listing {
                // Python aliases the caller's name before it lists.
                Listing::Listed if server == NATIVE || server == NATIVE_ALIAS => {
                    python_answer(&id, &native_list())
                }
                Listing::Listed => python_answer(&id, &python_list()),
                Listing::NotFound => python_answer(
                    &id,
                    &json!({"success": false, "tools": [], "error": format!("Server '{server}' not found")}),
                ),
                Listing::Suggestion => python_answer(
                    &id,
                    &json!({"success": false, "tools": [], "error": format!("Server '{server}' not found. Did you mean 'fixture-listed'?")}),
                ),
                Listing::Refused => python_answer(
                    &id,
                    &json!({"success": false, "error": "Caller session not found"}),
                ),
                Listing::DiscoveryError => python_answer(
                    &id,
                    &json!({"success": false, "tools": [], "error": "Discovery connection closed"}),
                ),
                Listing::Failed => json_response(
                    200,
                    &json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32603, "message": "boom"}}),
                ),
                Listing::Partial => python_answer(&id, &partial_list()),
                Listing::ResultAndError => {
                    let payload = python_list();
                    let text = serde_json::to_string_pretty(&payload).expect("a payload");
                    json_response(
                        200,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {"content": [{"text": text, "type": "text"}], "isError": false, "structuredContent": payload},
                            "error": {"code": -32603, "message": "boom"},
                        }),
                    )
                }
            })
        })
    }
}

/// Python's own list of [`MIXED`]: in its order, with its own briefs, naming a tool the
/// registry does not hold and leaving out one Native tool.
fn python_list() -> Value {
    json!({
        "success": true,
        "tools": [
            {"name": "python_only", "brief": "Python only."},
            {"name": "native_early", "brief": "Python early."},
            {"name": "proxy_tool", "brief": "Python proxy."},
            {"name": "compare_tool", "brief": "Python compare."},
            {"name": "native_late", "brief": "Python late."},
        ],
        "tool_count": 5,
    })
}

/// Python's own list of [`PARTIAL`]: a tool the registry does not hold, then the registry's
/// Native tool with Python's own brief.
fn partial_list() -> Value {
    json!({
        "success": true,
        "tools": [
            {"name": "python_served", "brief": "Python served."},
            {"name": "partial_native", "brief": "Python partial."},
        ],
        "tool_count": 2,
    })
}

/// Python's own list of [`NATIVE`]: its tools in registry order, with Python's own briefs.
fn native_list() -> Value {
    json!({
        "success": true,
        "tools": [
            {"name": "first_tool", "brief": "Python first."},
            {"name": "second_tool", "brief": "Python second."},
        ],
        "tool_count": 2,
    })
}

/// The SSE event Python's `/mcp` answers a discovery `tools/call` with: the payload as
/// indented JSON text, `isError` false, and the payload as `structuredContent`.
fn python_sse(id: &Value, payload: &Value) -> String {
    let text = serde_json::to_string_pretty(payload).expect("a payload");
    let message = json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {"content": [{"text": text, "type": "text"}], "isError": false, "structuredContent": payload},
    });
    format!("event: message\r\ndata: {message}\r\n\r\n")
}

/// [`python_sse`] as the internal caller's answer.
fn python_answer(id: &Value, payload: &Value) -> Response<Body> {
    Response::builder()
        .status(200)
        .header("content-type", "text/event-stream")
        .body(Body::from(python_sse(id, payload)))
        .expect("a response")
}

// The gateway.

/// What one fixture's doors share.
struct Discovery {
    context: Arc<FamilyContext>,
    backend: std::net::SocketAddr,
    relayed: Shared<Vec<Relayed>>,
    python: Arc<FakePython>,
    gap: Arc<Gap>,
    status: Arc<watch::Sender<BackendStatus>>,
    passes: Shared<usize>,
    dispatched: Shared<usize>,
    hooked: Shared<usize>,
    leases: Arc<Leases>,
}

/// What a fixture observed for one request, beyond its answer.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Effects {
    probes: usize,
    fetches: usize,
    passes: usize,
    dispatched: usize,
    relayed: usize,
}

impl Discovery {
    async fn new(store: Arc<dyn LeaseStore>) -> Self {
        Self::with_context(store, None, Arc::new(FixtureSessions)).await
    }

    async fn with_context(
        store: Arc<dyn LeaseStore>,
        serve_pool: Option<Arc<Pool>>,
        sessions: Arc<dyn gobby_daemon::mcp::intercept::CallerSessions>,
    ) -> Self {
        let (backend, relayed) = stub_backend(Arc::new(Mutex::new(200))).await;
        let (status, receiver) = watch::channel(BackendStatus::Starting { pid: 100 });
        let python = Arc::new(FakePython {
            ping_found: Mutex::new(true),
            listing: Mutex::new(Listing::Listed),
            pings: Mutex::new(0),
            fetched: Arc::default(),
        });
        let gap = Arc::new(Gap::default());
        let passes: Shared<usize> = Arc::default();
        let dispatched: Shared<usize> = Arc::default();
        let composed = registry(&dispatched);
        let entries: Vec<(ToolKey, Backend)> = composed
            .servers()
            .flat_map(|(server, _)| {
                composed
                    .tools(server)
                    .map(move |tool| {
                        (
                            ToolKey::new(server, tool.name()),
                            backend_of(server, tool.name()),
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .collect();
        let policy = Arc::new(CountingPolicy {
            passes: Arc::clone(&passes),
        });
        let table = BackendTable::new(entries, Some(policy as Arc<dyn PreDispatch>))
            .expect("Native entries with a bound policy build")
            .with_aliases(
                AliasTable::new([(NATIVE_ALIAS.into(), NATIVE.into())])
                    .expect("a single-hop alias table"),
            );
        let leases = Arc::new(Leases::new(store));
        let hooked: Shared<usize> = Arc::default();
        let tools = NativeTools::new(registry(&dispatched), table, sessions)
            .with_leases(Arc::clone(&leases))
            .with_post_dispatch(Arc::new(CountingHook {
                calls: Arc::clone(&hooked),
            }));
        let mut extensions = ContextExtensions::new();
        extensions.insert(Arc::clone(&python) as Arc<dyn InternalCall>);
        extensions.insert(Arc::clone(&gap) as Arc<dyn EffectBarrier>);
        extensions.insert(tools);
        let mut handles = ContextHandles::new(Some(receiver), ConfigEpoch::unpublished());
        handles.serve_pool = serve_pool;
        let context = Arc::new(
            handles
                .install(extensions, GatewayMount::Native, no_node_name())
                .await,
        );
        Self {
            context,
            backend,
            relayed,
            python,
            gap,
            status: Arc::new(status),
            passes,
            dispatched,
            hooked,
            leases,
        }
    }

    fn sessions(&self) -> Option<Arc<SessionTable>> {
        self.context
            .extension::<NativeRuntime>()
            .and_then(|runtime| runtime.sessions().cloned())
    }

    /// Opens the fixture entry for `owner` unless one is held: whether one is held after.
    fn ensure_entry(&self, owner: OwnerKey) -> bool {
        let Some(sessions) = self.sessions() else {
            return false;
        };
        if sessions.entry(SESSION).is_none() {
            let snapshot = sessions.snapshot();
            sessions.admit(SESSION, owner, &snapshot);
        }
        sessions.entry(SESSION).is_some()
    }

    /// A native-mount door whose API keys all resolve to key `key` of the fixture user.
    fn door(&self, key: &'static str) -> FrontDoor {
        let state = FrontDoorState {
            context: Arc::clone(&self.context),
            ..FrontDoorState::new(
                self.backend,
                BackendState::Down,
                auth(Arc::new(FixedKey(key))),
            )
        };
        let table = RouteTable::new(
            &GatewayMount::Native.families(FAMILIES),
            &BTreeMap::new(),
            &state,
        );
        FrontDoor::new(state, table)
    }

    fn listing(&self, listing: Listing) {
        *self.python.listing.lock().expect("listing") = listing;
    }

    fn ping_found(&self, found: bool) {
        *self.python.ping_found.lock().expect("ping switch") = found;
    }

    /// Publishes a backend change in the gap between the next probe and its commit.
    fn publish_in_gap(&self) {
        let status = Arc::clone(&self.status);
        self.gap.arm(move || {
            let _ = status.send(BackendStatus::Starting { pid: 101 });
        });
    }

    /// Takes what was observed since the last call.
    fn effects(&self) -> Effects {
        Effects {
            probes: std::mem::take(&mut *self.python.pings.lock().expect("pings")),
            fetches: take(&self.python.fetched).len(),
            passes: std::mem::take(&mut *self.passes.lock().expect("passes")),
            dispatched: std::mem::take(&mut *self.dispatched.lock().expect("dispatches")),
            relayed: take(&self.relayed).len(),
        }
    }
}

// Requests.

/// A `tools/call` of discovery tool `tool` with `arguments`, in the fixture session.
fn discovery_call(id: u64, tool: &str, arguments: Value) -> Probe {
    Probe::post(
        &json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": tool, "arguments": arguments}}),
    )
}

/// `list_tools` of `server` as the fixture caller.
fn list(id: u64, server: &str) -> Probe {
    discovery_call(
        id,
        "list_tools",
        json!({"server_name": server, "session_id": CALLER_REF}),
    )
}

/// `get_tool_schema` of `server:tool` as the fixture caller.
fn schema(id: u64, server: &str, tool: &str) -> Probe {
    discovery_call(
        id,
        "get_tool_schema",
        json!({"server_name": server, "tool_name": tool, "session_id": CALLER_REF}),
    )
}

/// The effects of a natively answered discovery call that fetched `fetches` lists.
fn native_effects(fetches: usize) -> Effects {
    Effects {
        probes: 1,
        fetches,
        passes: 0,
        dispatched: 0,
        relayed: 0,
    }
}

/// The effects of a request relayed whole, after `probes` probes.
fn relay_effects(probes: usize) -> Effects {
    Effects {
        probes,
        fetches: 0,
        passes: 0,
        dispatched: 0,
        relayed: 1,
    }
}

// Python's SDK wire payloads for the fixture contract, captured at request id 2.
const NATIVE_LIST_DATA: &str = r#"{"jsonrpc":"2.0","id":2,"result":{"content":[{"text":"{\n  \"success\": true,\n  \"tools\": [\n    {\n      \"name\": \"first_tool\",\n      \"brief\": \"First café.\"\n    },\n    {\n      \"name\": \"second_tool\",\n      \"brief\": \"Second.\"\n    }\n  ],\n  \"tool_count\": 2\n}","type":"text"}],"isError":false,"structuredContent":{"success":true,"tools":[{"name":"first_tool","brief":"First café."},{"name":"second_tool","brief":"Second."}],"tool_count":2}}}"#;
const MERGED_LIST_DATA: &str = r#"{"jsonrpc":"2.0","id":2,"result":{"content":[{"text":"{\n  \"success\": true,\n  \"tools\": [\n    {\n      \"name\": \"python_only\",\n      \"brief\": \"Python only.\"\n    },\n    {\n      \"name\": \"native_early\",\n      \"brief\": \"Native early.\"\n    },\n    {\n      \"name\": \"proxy_tool\",\n      \"brief\": \"Python proxy.\"\n    },\n    {\n      \"name\": \"compare_tool\",\n      \"brief\": \"Python compare.\"\n    },\n    {\n      \"name\": \"native_late\",\n      \"brief\": \"Native late.\"\n    },\n    {\n      \"name\": \"native_only\",\n      \"brief\": \"Native only.\"\n    }\n  ],\n  \"tool_count\": 6\n}","type":"text"}],"isError":false,"structuredContent":{"success":true,"tools":[{"name":"python_only","brief":"Python only."},{"name":"native_early","brief":"Native early."},{"name":"proxy_tool","brief":"Python proxy."},{"name":"compare_tool","brief":"Python compare."},{"name":"native_late","brief":"Native late."},{"name":"native_only","brief":"Native only."}],"tool_count":6}}}"#;
const NATIVE_ONLY_LIST_DATA: &str = r#"{"jsonrpc":"2.0","id":2,"result":{"content":[{"text":"{\n  \"success\": true,\n  \"tools\": [\n    {\n      \"name\": \"native_late\",\n      \"brief\": \"Native late.\"\n    },\n    {\n      \"name\": \"native_early\",\n      \"brief\": \"Native early.\"\n    },\n    {\n      \"name\": \"native_only\",\n      \"brief\": \"Native only.\"\n    }\n  ],\n  \"tool_count\": 3\n}","type":"text"}],"isError":false,"structuredContent":{"success":true,"tools":[{"name":"native_late","brief":"Native late."},{"name":"native_early","brief":"Native early."},{"name":"native_only","brief":"Native only."}],"tool_count":3}}}"#;
const PARTIAL_LIST_DATA: &str = r#"{"jsonrpc":"2.0","id":2,"result":{"content":[{"text":"{\n  \"success\": true,\n  \"tools\": [\n    {\n      \"name\": \"python_served\",\n      \"brief\": \"Python served.\"\n    },\n    {\n      \"name\": \"partial_native\",\n      \"brief\": \"Partial native.\"\n    }\n  ],\n  \"tool_count\": 2\n}","type":"text"}],"isError":false,"structuredContent":{"success":true,"tools":[{"name":"python_served","brief":"Python served."},{"name":"partial_native","brief":"Partial native."}],"tool_count":2}}}"#;
const FIRST_SCHEMA_DATA: &str = r#"{"jsonrpc":"2.0","id":2,"result":{"content":[{"text":"{\n  \"success\": true,\n  \"tool\": {\n    \"name\": \"first_tool\",\n    \"description\": \"First café. More.\",\n    \"inputSchema\": {\n      \"type\": \"object\",\n      \"properties\": {\n        \"invalid\": {},\n        \"refuse\": {},\n        \"raise\": {},\n        \"returned_failure\": {}\n      }\n    }\n  }\n}","type":"text"}],"isError":false,"structuredContent":{"success":true,"tool":{"name":"first_tool","description":"First café. More.","inputSchema":{"type":"object","properties":{"invalid":{},"refuse":{},"raise":{},"returned_failure":{}}}}}}}"#;
const SECOND_SCHEMA_DATA: &str = r#"{"jsonrpc":"2.0","id":2,"result":{"content":[{"text":"{\n  \"success\": true,\n  \"tool\": {\n    \"name\": \"second_tool\",\n    \"description\": \"Second. More text.\",\n    \"inputSchema\": {},\n    \"outputSchema\": {\n      \"type\": \"boolean\"\n    }\n  }\n}","type":"text"}],"isError":false,"structuredContent":{"success":true,"tool":{"name":"second_tool","description":"Second. More text.","inputSchema":{},"outputSchema":{"type":"boolean"}}}}}"#;
const EARLY_SCHEMA_DATA: &str = r#"{"jsonrpc":"2.0","id":2,"result":{"content":[{"text":"{\n  \"success\": true,\n  \"tool\": {\n    \"name\": \"native_early\",\n    \"description\": \"Native early. Detail.\",\n    \"inputSchema\": {}\n  }\n}","type":"text"}],"isError":false,"structuredContent":{"success":true,"tool":{"name":"native_early","description":"Native early. Detail.","inputSchema":{}}}}}"#;

fn pinned_sse(id: u64, data: &str) -> String {
    let data = data.replacen(r#""id":2"#, &format!(r#""id":{id}"#), 1);
    format!("event: message\r\ndata: {data}\r\n\r\n")
}

fn schema_pin(id: u64, tool: &str) -> String {
    let data = match tool {
        "first_tool" => FIRST_SCHEMA_DATA,
        "second_tool" => SECOND_SCHEMA_DATA,
        "native_early" => EARLY_SCHEMA_DATA,
        _ => panic!("no Python schema recording for {tool}"),
    };
    pinned_sse(id, data)
}

/// `list_tools` of a server whose every registry tool is Native is still answered from
/// Python's own list, since the registry alone never proves a server complete: one probe,
/// one fetch of Python's list in the caller's session with the caller's arguments, each
/// Native entry taking the registry's brief, in Python's wire shape and headers, with no
/// policy pass, nothing dispatched or relayed, and no lease.
#[tokio::test]
async fn list_tools_for_an_all_native_server_overlays_pythons_list() {
    let store = Arc::new(RecordingStore::default());
    let gateway = Discovery::new(Arc::clone(&store) as Arc<dyn LeaseStore>).await;
    let door = gateway.door("key-1");
    let held = gateway.ensure_entry(api_key_owner("key-1"));
    let answer: Answer = send(&door, &list(2, NATIVE)).await;
    let fetched = take(&gateway.python.fetched);
    let mut seen = gateway.effects();
    seen.fetches = fetched.len();
    assert_eq!(
        (
            held,
            answer.status,
            answer.headers,
            answer.body,
            fetched,
            seen,
            take(&store.appends),
        ),
        (
            true,
            200,
            native_headers(),
            pinned_sse(2, NATIVE_LIST_DATA),
            vec![Fetched {
                method: Method::POST,
                path: "/mcp".into(),
                session: Some(SESSION.into()),
                params: json!({"name": "list_tools", "arguments": {"server_name": NATIVE, "session_id": CALLER_REF}}),
            }],
            native_effects(1),
            Vec::new(),
        )
    );
}

/// `list_tools` of a server with Native and other entries fetches Python's list once
/// through the internal caller, in the caller's session with the caller's arguments, and
/// overlays it: Python's order and entries are kept, each Native entry takes the registry's
/// brief, and the Native tools Python does not list follow in registry order. When Python
/// does not know the server, the Native entries answer alone, in registry order. Any other
/// answer to the fetch relays the request whole, a reply carrying an error member beside
/// its result included. None runs a policy pass or records a lease.
#[tokio::test]
async fn list_tools_for_a_mixed_server_overlays_native_entries_on_pythons_list() {
    let store = Arc::new(RecordingStore::default());
    let gateway = Discovery::new(Arc::clone(&store) as Arc<dyn LeaseStore>).await;
    let door = gateway.door("key-1");
    let fetch = Fetched {
        method: Method::POST,
        path: "/mcp".into(),
        session: Some(SESSION.into()),
        params: json!({"name": "list_tools", "arguments": {"server_name": MIXED, "session_id": CALLER_REF}}),
    };
    let relayed = Effects {
        fetches: 1,
        ..relay_effects(1)
    };
    let rows = [
        (
            Listing::Listed,
            2,
            Some(MERGED_LIST_DATA),
            native_effects(1),
        ),
        (
            Listing::NotFound,
            3,
            Some(NATIVE_ONLY_LIST_DATA),
            native_effects(1),
        ),
        (
            Listing::Suggestion,
            4,
            Some(NATIVE_ONLY_LIST_DATA),
            native_effects(1),
        ),
        (Listing::Refused, 5, None, relayed.clone()),
        (Listing::DiscoveryError, 6, None, relayed.clone()),
        (Listing::Failed, 7, None, relayed.clone()),
        (Listing::ResultAndError, 8, None, relayed),
    ];
    let mut observed = Vec::new();
    let mut wanted = Vec::new();
    for (listing, id, payload, effects) in rows {
        gateway.ensure_entry(api_key_owner("key-1"));
        gateway.listing(listing);
        let probe = list(id, MIXED);
        let answer = send(&door, &probe).await;
        let fetched = take(&gateway.python.fetched);
        let mut seen = gateway.effects();
        seen.fetches = fetched.len();
        observed.push((
            listing,
            answer.status,
            answer.body,
            seen,
            fetched,
            take(&store.appends),
        ));
        let body = payload.map_or_else(|| probe.relayed(), |data| pinned_sse(id, data));
        wanted.push((listing, 200, body, effects, vec![fetch.clone()], Vec::new()));
    }
    assert_eq!(observed, wanted);
}

/// `list_tools` of a server whose every registry tool is Native is answered from Python's
/// own list: Python serves a tool the registry does not hold, so the registry alone is not
/// the server's list. The list is
/// fetched once through the internal caller, in the caller's session with the caller's
/// arguments; Python's order and its entry for the tool the registry does not hold are
/// kept, and the Native entry takes the registry's brief. No policy pass runs and no lease
/// is recorded.
#[tokio::test]
async fn list_tools_for_a_server_python_serves_beyond_the_registry_overlays_pythons_list() {
    let store = Arc::new(RecordingStore::default());
    let gateway = Discovery::new(Arc::clone(&store) as Arc<dyn LeaseStore>).await;
    let door = gateway.door("key-1");
    let held = gateway.ensure_entry(api_key_owner("key-1"));
    gateway.listing(Listing::Partial);
    let answer = send(&door, &list(2, PARTIAL)).await;
    let fetched = take(&gateway.python.fetched);
    let mut seen = gateway.effects();
    seen.fetches = fetched.len();
    assert_eq!(
        (
            held,
            answer.status,
            answer.headers,
            answer.body,
            fetched,
            seen,
            take(&store.appends),
        ),
        (
            true,
            200,
            native_headers(),
            pinned_sse(2, PARTIAL_LIST_DATA),
            vec![Fetched {
                method: Method::POST,
                path: "/mcp".into(),
                session: Some(SESSION.into()),
                params: json!({"name": "list_tools", "arguments": {"server_name": PARTIAL, "session_id": CALLER_REF}}),
            }],
            native_effects(1),
            Vec::new(),
        )
    );
}

/// `get_tool_schema` of a Native tool is answered from the registry in Python's wire
/// shape and records the lease `server:tool` for the resolved caller session, once per
/// lookup, with one probe, no policy pass and nothing relayed. A lease the store refuses,
/// and a lease whose session went stale between the probe and the write, are each counted
/// as not recorded, and the answer is unchanged.
#[tokio::test]
async fn get_tool_schema_of_a_native_tool_answers_the_registry_schema_and_records_its_lease() {
    let store = Arc::new(RecordingStore::default());
    let gateway = Discovery::new(Arc::clone(&store) as Arc<dyn LeaseStore>).await;
    let door = gateway.door("key-1");
    let logs = Shared::default();
    let writer_logs = Arc::clone(&logs);
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(move || LogWriter(Arc::clone(&writer_logs)))
        .finish();
    let _subscriber = tracing::subscriber::set_default(subscriber);
    let lease = |entry: &str| vec![(CALLER_SESSION.to_owned(), entry.to_owned())];
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Step {
        Plain,
        StoreFails,
        StaleBeforeWrite,
    }
    let rows = [
        (
            "a native tool",
            Step::Plain,
            NATIVE,
            "first_tool",
            lease("fixture-native:first_tool"),
            0,
        ),
        (
            "a mixed server's native tool",
            Step::Plain,
            MIXED,
            "native_early",
            lease("fixture-mixed:native_early"),
            0,
        ),
        (
            "the store refuses the lease",
            Step::StoreFails,
            NATIVE,
            "second_tool",
            Vec::new(),
            1,
        ),
        (
            "the session goes stale before the write",
            Step::StaleBeforeWrite,
            NATIVE,
            "first_tool",
            Vec::new(),
            2,
        ),
    ];
    let mut observed = Vec::new();
    let mut wanted = Vec::new();
    for (id, (label, prep, server, tool, appended, unrecorded)) in (2..).zip(rows) {
        gateway.ensure_entry(api_key_owner("key-1"));
        *store.fail.lock().expect("fail switch") = prep == Step::StoreFails;
        if prep == Step::StaleBeforeWrite {
            gateway.publish_in_gap();
        }
        let answer = send(&door, &schema(id, server, tool)).await;
        observed.push((
            label,
            answer.status,
            answer.body,
            gateway.effects(),
            take(&store.appends),
            gateway.leases.unrecorded(),
        ));
        wanted.push((
            label,
            200,
            schema_pin(id, tool),
            native_effects(0),
            appended,
            unrecorded,
        ));
    }
    let logs = String::from_utf8(take(&logs)).expect("UTF-8 lease logs");
    let messages: Vec<_> = logs
        .lines()
        .filter(|line| line.trim_start().starts_with("WARN "))
        .filter_map(|line| line.split_once("schema lease ").map(|(_, message)| message))
        .collect();
    assert_eq!(
        messages,
        [
            format!(
                "fixture-native:second_tool not recorded for session {CALLER_SESSION}: the caller session id is not a session UUID"
            ),
            "fixture-native:first_tool not recorded: the session went stale".to_owned(),
        ]
    );
    assert_eq!(observed, wanted);
}

struct LogWriter(Shared<Vec<u8>>);

impl std::io::Write for LogWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .expect("captured logs")
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// What a discovery row expects.
#[derive(Clone, Debug)]
enum Expect {
    /// The native list answer over one fetch of Python's list, recording no lease.
    List,
    /// A native schema answer for this server:tool, recording its lease.
    Schema(&'static str, &'static str),
    /// The request relayed whole, before the probe or after it.
    Relay,
    RelayAfterProbe,
}

/// How a row prepares the fixture before its request.
#[derive(Clone, Copy, Debug)]
enum Prep {
    None,
    /// The request comes from another key of the entry owner's user.
    ForeignKey,
    /// The probe's `ping` is answered 404.
    PingNotFound,
}

/// Discovery is served natively only when every interception condition holds. A schema of
/// a Proxy, Compare or unregistered tool or of an unknown server, a list of a server with
/// no Native entry or of an unknown server, a call naming no caller session, a null one, a
/// list for one or one that does not resolve, another credential naming the session, and a
/// failed probe each relay the request whole: no list is fetched, no policy pass runs and
/// no lease is recorded, so Python answers and grants as it does today.
#[tokio::test]
async fn discovery_failing_any_condition_relays_whole_with_no_fetch_and_no_lease() {
    let store = Arc::new(RecordingStore::default());
    let gateway = Discovery::new(Arc::clone(&store) as Arc<dyn LeaseStore>).await;
    let door = gateway.door("key-1");
    let foreign = gateway.door("key-2");
    let caller = |id, tool, session: Option<Value>| {
        let mut arguments = json!({"server_name": NATIVE, "tool_name": "first_tool"});
        if let Some(session) = session {
            arguments["session_id"] = session;
        }
        if tool == "list_tools" {
            arguments
                .as_object_mut()
                .expect("an arguments object")
                .remove("tool_name");
        }
        discovery_call(id, tool, arguments)
    };
    let rows: Vec<(&str, Prep, Probe, Expect)> = vec![
        (
            "a native schema",
            Prep::None,
            schema(2, NATIVE, "first_tool"),
            Expect::Schema(NATIVE, "first_tool"),
        ),
        ("a native list", Prep::None, list(3, NATIVE), Expect::List),
        (
            "a Proxy tool's schema",
            Prep::None,
            schema(4, MIXED, "proxy_tool"),
            Expect::Relay,
        ),
        (
            "a Compare tool's schema",
            Prep::None,
            schema(5, MIXED, "compare_tool"),
            Expect::Relay,
        ),
        (
            "an unregistered tool's schema",
            Prep::None,
            schema(6, MIXED, "missing_tool"),
            Expect::Relay,
        ),
        (
            "an unknown server's schema",
            Prep::None,
            schema(7, UNKNOWN, "first_tool"),
            Expect::Relay,
        ),
        (
            "a server with no Native entry",
            Prep::None,
            list(8, RELAYED),
            Expect::Relay,
        ),
        (
            "an unknown server's list",
            Prep::None,
            list(9, UNKNOWN),
            Expect::Relay,
        ),
        (
            "no caller session",
            Prep::None,
            caller(10, "list_tools", None),
            Expect::Relay,
        ),
        (
            "a null caller session",
            Prep::None,
            caller(11, "get_tool_schema", Some(Value::Null)),
            Expect::Relay,
        ),
        (
            "a list as the caller session",
            Prep::None,
            caller(12, "list_tools", Some(json!([1]))),
            Expect::Relay,
        ),
        (
            "an unresolved caller session",
            Prep::None,
            caller(13, "get_tool_schema", Some(json!("#99"))),
            Expect::Relay,
        ),
        (
            "another key of the owner's user",
            Prep::ForeignKey,
            schema(14, NATIVE, "first_tool"),
            Expect::Relay,
        ),
        (
            "the probe answered 404",
            Prep::PingNotFound,
            schema(15, NATIVE, "first_tool"),
            Expect::RelayAfterProbe,
        ),
        (
            "a native schema, again",
            Prep::None,
            schema(16, NATIVE, "second_tool"),
            Expect::Schema(NATIVE, "second_tool"),
        ),
    ];
    let mut observed = Vec::new();
    let mut wanted = Vec::new();
    for (id, (label, prep, probe, expect)) in (2..).zip(rows) {
        let held = gateway.ensure_entry(api_key_owner("key-1"));
        gateway.ping_found(!matches!(prep, Prep::PingNotFound));
        let answer = send(
            if matches!(prep, Prep::ForeignKey) {
                &foreign
            } else {
                &door
            },
            &probe,
        )
        .await;
        observed.push((
            label,
            held,
            answer.status,
            answer.body,
            gateway.effects(),
            take(&store.appends),
        ));
        let (body, effects, appended) = match &expect {
            Expect::List => (
                pinned_sse(id, NATIVE_LIST_DATA),
                native_effects(1),
                Vec::new(),
            ),
            Expect::Schema(server, tool) => (
                schema_pin(id, tool),
                native_effects(0),
                vec![(CALLER_SESSION.to_owned(), format!("{server}:{tool}"))],
            ),
            Expect::Relay => (probe.relayed(), relay_effects(0), Vec::new()),
            Expect::RelayAfterProbe => (probe.relayed(), relay_effects(1), Vec::new()),
        };
        wanted.push((label, true, 200, body, effects, appended));
    }
    assert_eq!(observed, wanted);
}

/// A run database with the schema and the fixture caller's user, machine and project.
fn lease_database() -> RunDatabase {
    let url = database_url_for_tests().expect("set DATABASE_URL to the isolated test hub");
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
        .expect("DATABASE_URL names the isolated test hub");
    let run = migrated_database(&guard).expect("start a migrated run database");
    let mut client = connect_readwrite_without_grant(run.url()).expect("connect the run database");
    let user = "4c000000-0000-4000-8000-000000000001";
    let machine = "4c000000-0000-4000-8000-000000000002";
    client
        .batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash) \
             VALUES ('{user}', 'discovery@example.test', 'Fixture', 'fixture'); \
             INSERT INTO machines (id, hostname, owner_user_id) \
             VALUES ('{machine}', 'fixture-host', '{user}'); \
             INSERT INTO projects (id, name) VALUES ('{CALLER_PROJECT}', 'fixture-project'); \
             INSERT INTO sessions (id, external_id, machine_id, source, project_id) \
             VALUES ('{CALLER_SESSION}', 'fixture-caller', '{machine}', 'codex', '{CALLER_PROJECT}');"
        ))
        .expect("seed the caller session");
    run
}

/// The caller session's stored variables, or none when it has no row.
fn stored_variables(run: &RunDatabase) -> Option<Value> {
    let mut client = connect_readwrite_without_grant(run.url()).expect("connect the run database");
    client
        .query_opt(
            "SELECT variables::text FROM session_variables WHERE session_id = $1::text::uuid",
            &[&CALLER_SESSION],
        )
        .expect("read the variables row")
        .map(|row| serde_json::from_str(&row.get::<_, String>(0)).expect("stored JSON"))
}

/// On the hub, a list Python answers records nothing from the gateway, since Python records
/// the server it lists. A list the Native entries answer alone, because Python does not know
/// the server, records the server as Python records a server it lists.
#[test]
fn a_list_the_native_entries_answer_alone_records_the_server_python_would_record() {
    let run = lease_database();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("a tokio runtime");
    let (gateway, door, python_listed) = runtime.block_on(async {
        let pool = Pool::build(
            run.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-mcp-list-observation-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("a run database pool");
        let gateway = Discovery::new(Arc::new(HubLeases::new(pool))).await;
        gateway.ensure_entry(api_key_owner("key-1"));
        let door = gateway.door("key-1");
        let python_listed = send(&door, &list(2, NATIVE)).await.body;
        (gateway, door, python_listed)
    });
    let after_python = stored_variables(&run);
    let alone = runtime.block_on(async {
        gateway.ensure_entry(api_key_owner("key-1"));
        gateway.listing(Listing::NotFound);
        send(&door, &list(3, NATIVE)).await.body
    });
    assert_eq!(
        (python_listed, after_python, alone, stored_variables(&run)),
        (
            pinned_sse(2, NATIVE_LIST_DATA),
            None,
            pinned_sse(3, NATIVE_LIST_DATA),
            Some(json!({"listed_servers": [NATIVE]}))
        )
    );
}

/// On the hub, a native schema lookup appends its lease to the caller session's
/// `unlocked_tools` row Python's schema gate reads, once and in first-seen order. A relayed
/// lookup and a stale native lookup add no lease, and the latter is counted.
/// A list Python answers appends nothing from the gateway.
#[test]
fn a_native_schema_lookup_writes_the_lease_row_python_reads_and_a_relayed_one_writes_none() {
    let run = lease_database();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("a tokio runtime");
    let (observed, wanted, unrecorded) = runtime.block_on(async {
        let pool = Pool::build(
            run.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-mcp-discovery-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("a run database pool");
        let gateway = Discovery::new(Arc::new(HubLeases::new(pool))).await;
        let door = gateway.door("key-1");
        let unresolved = discovery_call(
            7,
            "get_tool_schema",
            json!({"server_name": NATIVE, "tool_name": "second_tool", "session_id": "#99"}),
        );
        let rows: Vec<(u64, Probe, Want, bool)> = vec![
            (
                2,
                schema(2, NATIVE, "first_tool"),
                Want::Schema("first_tool"),
                false,
            ),
            (
                3,
                schema(3, MIXED, "native_early"),
                Want::Schema("native_early"),
                false,
            ),
            (
                4,
                schema(4, NATIVE, "first_tool"),
                Want::Schema("first_tool"),
                false,
            ),
            (5, schema(5, MIXED, "proxy_tool"), Want::Relay, false),
            (6, list(6, NATIVE), Want::List, false),
            (7, unresolved, Want::Relay, false),
            (
                8,
                schema(8, NATIVE, "second_tool"),
                Want::Schema("second_tool"),
                true,
            ),
        ];
        let mut observed = Vec::new();
        let mut wanted = Vec::new();
        for (id, probe, want, stale) in rows {
            gateway.ensure_entry(api_key_owner("key-1"));
            if stale {
                gateway.publish_in_gap();
            }
            observed.push(send(&door, &probe).await.body);
            wanted.push(match want {
                Want::Schema(tool) => schema_pin(id, tool),
                Want::List => pinned_sse(id, NATIVE_LIST_DATA),
                Want::Relay => probe.relayed(),
            });
        }
        (observed, wanted, gateway.leases.unrecorded())
    });
    assert_eq!(
        (observed, stored_variables(&run), unrecorded),
        (
            wanted,
            Some(json!({
                "unlocked_tools": ["fixture-native:first_tool", "fixture-mixed:native_early"]
            })),
            1,
        )
    );
}

#[test]
fn invalid_arguments_latches_the_native_schema_lease_without_recording_relayed_calls() {
    let run = lease_database();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("a tokio runtime");
    runtime.block_on(async {
        let pool = Pool::build(
            run.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-mcp-latch-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("a run database pool");
        let gateway = Discovery::new(Arc::new(HubLeases::new(pool))).await;
        let door = gateway.door("key-1");
        assert!(gateway.ensure_entry(api_key_owner("key-1")));
        let invalid = |id, server, tool| {
            discovery_call(
                id,
                "call_tool",
                json!({
                    "server_name": server,
                    "tool_name": tool,
                    "session_id": CALLER_REF,
                    "arguments": {"invalid": true},
                }),
            )
        };
        let relay = invalid(2, MIXED, "proxy_tool");
        assert_eq!(send(&door, &relay).await.body, relay.relayed());

        for id in [3, 4] {
            let answer = send(&door, &invalid(id, NATIVE, "first_tool")).await;
            assert_eq!(answer.status, 200);
            assert!(answer.body.contains("invalid fixture arguments"));
            assert!(answer.body.contains(r#""isError":true"#));
        }
    });
    assert_eq!(
        stored_variables(&run),
        Some(json!({"unlocked_tools": ["fixture-native:first_tool"]})),
        "native validation grants one lease and relay leaves the row alone"
    );
}

struct MetricsSessions;

impl gobby_daemon::mcp::intercept::CallerSessions for MetricsSessions {
    fn resolve<'a>(
        &'a self,
        _inbound: &'a Parts,
        reference: &'a str,
        _project: Option<&'a str>,
    ) -> BoxFut<'a, Option<CallContext>> {
        Box::pin(async move {
            let project_id = match reference {
                CALLER_REF => Some(CALLER_PROJECT.into()),
                "#8" => None,
                _ => return None,
            };
            Some(CallContext::new(CALLER_SESSION, project_id))
        })
    }
}

#[test]
fn only_native_dispatches_with_a_project_write_an_aggregate_and_event() {
    let run = lease_database();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("a tokio runtime");
    runtime.block_on(async {
        let pool = Pool::build(
            run.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-mcp-metrics-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("a run database pool");
        let gateway = Discovery::with_context(
            Arc::new(RecordingStore::default()),
            Some(Arc::new(pool)),
            Arc::new(MetricsSessions),
        )
        .await;
        assert!(gateway.ensure_entry(api_key_owner("key-1")));
        let door = gateway.door("key-1");
        let call = |id, server, tool, caller, arguments| {
            discovery_call(
                id,
                "call_tool",
                json!({
                    "server_name": server,
                    "tool_name": tool,
                    "session_id": caller,
                    "arguments": arguments,
                }),
            )
        };
        let relay = call(2, MIXED, "proxy_tool", CALLER_REF, json!({}));
        assert_eq!(send(&door, &relay).await.body, relay.relayed());
        let projectless = call(3, NATIVE, "second_tool", "#8", json!({}));
        assert!(
            send(&door, &projectless)
                .await
                .body
                .contains(r#""isError":false"#)
        );
        let native = call(
            4,
            NATIVE,
            "first_tool",
            CALLER_REF,
            json!({"returned_failure": true}),
        );
        let answer = send(&door, &native).await;
        assert!(answer.body.contains("fixture result"));
        assert!(answer.body.contains(r#""isError":true"#));
        assert_eq!(gateway.effects().dispatched, 2);
    });

    let mut client = connect_readwrite_without_grant(run.url()).expect("connect the run database");
    let row = client
        .query_one(
            "SELECT (
                SELECT COALESCE(jsonb_agg(jsonb_build_array(
                    project_id, server_name, tool_name, call_count, success_count, failure_count,
                    total_latency_ms >= 0 AND total_latency_ms = avg_latency_ms,
                    last_called_at IS NOT NULL
                )), '[]')::text FROM tool_metrics
             ), (
                SELECT COALESCE(jsonb_agg(jsonb_build_array(
                    event_type, project_id, session_id, server_name, name, success,
                    latency_ms >= 0, result, metadata_json
                )), '[]')::text FROM metrics_events
             )",
            &[],
        )
        .expect("read the metrics written by the gateway");
    let aggregates: Value = serde_json::from_str(row.get(0)).expect("aggregate rows as JSON");
    let events: Value = serde_json::from_str(row.get(1)).expect("event rows as JSON");
    assert_eq!(
        (aggregates, events),
        (
            json!([[CALLER_PROJECT, NATIVE, "first_tool", 1, 1, 0, true, true]]),
            json!([[
                "tool_call",
                CALLER_PROJECT,
                CALLER_SESSION,
                NATIVE,
                "first_tool",
                true,
                true,
                null,
                null
            ]]),
        ),
        "only the project-bound native return contributes metrics"
    );
}

/// A project-bound Native call that passes Python's type-only check
/// (tool_proxy.py:130, argument_validation.py:168-199) but breaks a bound only the input
/// schema states is dispatched in Python, whose tool refuses it inside the dispatch, so the
/// finally block of the internal dispatch records it as a failure
/// (tool_execution.py:545-559, 692-723): one failure count and one tool_call event with
/// success false. The answer stays the registry's refusal, and the handler never runs.
#[test]
fn a_call_past_pythons_check_that_its_input_schema_refuses_writes_a_failure_count_and_event() {
    let run = lease_database();
    let observed = metrics_runtime().block_on(async {
        let gateway = metrics_gateway(&run, Arc::new(RecordingStore::default())).await;
        assert!(gateway.ensure_entry(api_key_owner("key-1")));
        let door = gateway.door("key-1");
        let refused = native_call(2, TYPED, "bounded", json!({"start": 1, "end": 300}));
        let answer = send(&door, &refused).await;
        (answer.status, answer.body, gateway.effects().dispatched)
    });
    assert_eq!(
        (observed, metric_rows(&run)),
        (
            (200, pinned_sse(2, SCHEMA_REFUSAL_DATA), 0),
            (
                json!([[CALLER_PROJECT, TYPED, "bounded", 1, 0, 1]]),
                json!([[
                    "tool_call",
                    CALLER_PROJECT,
                    CALLER_SESSION,
                    TYPED,
                    "bounded",
                    false
                ]]),
            ),
        ),
        "the schema's refusal answers as pinned and writes one failure count and one failed event"
    );
}

/// Python runs its after-tool step only inside the dispatch (tool_execution.py:570-626), so
/// a call its own argument check refuses before the dispatch (tool_execution.py:520-543)
/// runs the post-dispatch hook zero times. A call past that check is dispatched, whatever
/// the tool then answers, and runs it once: a schema bound only the input schema states,
/// and a call the tool serves.
#[tokio::test]
async fn a_refusal_before_the_dispatch_runs_no_post_dispatch_hook() {
    let gateway = Discovery::new(Arc::new(RecordingStore::default())).await;
    let door = gateway.door("key-1");
    let rows = [
        (
            "a missing required property",
            TYPED,
            "ranged",
            json!({"start": 1}),
            0,
        ),
        (
            "a property outside the schema",
            MIXED,
            "native_only",
            json!({"flag": true}),
            0,
        ),
        (
            "a bound only the input schema states",
            TYPED,
            "bounded",
            json!({"start": 1, "end": 300}),
            1,
        ),
        ("a served call", NATIVE, "first_tool", json!({}), 1),
    ];
    let mut observed = Vec::new();
    let mut wanted = Vec::new();
    for (id, (label, server, tool, arguments, hooked)) in (2..).zip(rows) {
        assert!(gateway.ensure_entry(api_key_owner("key-1")));
        let answer = send(&door, &native_call(id, server, tool, arguments)).await;
        let calls = std::mem::take(&mut *gateway.hooked.lock().expect("hook calls"));
        observed.push((label, answer.status, calls));
        wanted.push((label, 200, hooked));
    }
    assert_eq!(observed, wanted);
}

#[tokio::test]
async fn a_tool_with_an_empty_schema_dispatches_once_without_arguments() {
    let gateway = Discovery::new(Arc::new(RecordingStore::default())).await;
    assert!(gateway.ensure_entry(api_key_owner("key-1")));
    let door = gateway.door("key-1");
    let call = native_call(2, TYPED, "empty_schema", json!({}));
    let answer = send(&door, &call).await;
    assert_eq!(answer.status, 200);
    assert_eq!(served_result(&answer.body), (json!(false), json!({})));
    assert_eq!(gateway.effects().dispatched, 1);
}

/// Python fills a required `session_id` or `project_id` the arguments lack with the caller's
/// resolved session and project before its argument check (tool_execution.py:508-514,
/// :143-164), so a Native tool whose input schema requires both, called without them,
/// receives the caller's. Arguments that name them keep their own.
#[tokio::test]
async fn a_tool_requiring_session_and_project_arguments_receives_the_callers() {
    let gateway = Discovery::new(Arc::new(RecordingStore::default())).await;
    let door = gateway.door("key-1");
    let rows = [
        ("neither named", json!({}), (CALLER_SESSION, CALLER_PROJECT)),
        (
            "both named",
            json!({"session_id": "named-session", "project_id": "named-project"}),
            ("named-session", "named-project"),
        ),
    ];
    let mut observed = Vec::new();
    let mut wanted = Vec::new();
    for (id, (label, arguments, (session, project))) in (2..).zip(rows) {
        assert!(gateway.ensure_entry(api_key_owner("key-1")));
        let answer = send(&door, &native_call(id, TYPED, "scoped", arguments)).await;
        observed.push((label, answer.status, served_result(&answer.body)));
        wanted.push((
            label,
            200,
            (
                json!(false),
                json!({"session_id": session, "project_id": project}),
            ),
        ));
    }
    assert_eq!(
        (observed, gateway.effects().dispatched),
        (wanted, 2),
        "the tool receives the caller's session and project only where the call names none"
    );
}

/// The `isError` flag of the SDK event `body` and its one text block, read as JSON when it
/// is JSON and as a string otherwise.
fn served_result(body: &str) -> (Value, Value) {
    let data = body
        .strip_prefix("event: message\r\ndata: ")
        .and_then(|rest| rest.strip_suffix("\r\n\r\n"))
        .expect("one SDK event");
    let message: Value = serde_json::from_str(data).expect("a JSON-RPC message");
    let text = message["result"]["content"][0]["text"]
        .as_str()
        .expect("a text block");
    (
        message["result"]["isError"].clone(),
        serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_owned())),
    )
}

/// A handler's own INVALID_ARGUMENTS is raised inside the dispatch, so Python's finally block
/// still records it as a failure (tool_execution.py:691-723): one failure count and one
/// tool_call event with success false.
#[test]
fn a_native_call_its_handler_refuses_writes_a_failure_count_and_event() {
    let run = lease_database();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("a tokio runtime");
    let observed = runtime.block_on(async {
        let pool = Pool::build(
            run.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-mcp-metrics-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("a run database pool");
        let gateway = Discovery::with_context(
            Arc::new(RecordingStore::default()),
            Some(Arc::new(pool)),
            Arc::new(MetricsSessions),
        )
        .await;
        assert!(gateway.ensure_entry(api_key_owner("key-1")));
        let door = gateway.door("key-1");
        let refused = discovery_call(
            2,
            "call_tool",
            json!({
                "server_name": NATIVE,
                "tool_name": "first_tool",
                "session_id": CALLER_REF,
                "arguments": {"invalid": true},
            }),
        );
        let answer = send(&door, &refused).await;
        (
            answer.status,
            answer.body.contains("invalid fixture arguments"),
            answer.body.contains(r#""isError":true"#),
            gateway.effects().dispatched,
        )
    });
    assert_eq!(
        observed,
        (200, true, true, 1),
        "the handler runs and refuses the call"
    );

    let mut client = connect_readwrite_without_grant(run.url()).expect("connect the run database");
    let row = client
        .query_one(
            "SELECT (
                SELECT COALESCE(jsonb_agg(jsonb_build_array(
                    project_id, server_name, tool_name, call_count, success_count, failure_count
                )), '[]')::text FROM tool_metrics
             ), (
                SELECT COALESCE(jsonb_agg(jsonb_build_array(
                    event_type, project_id, session_id, server_name, name, success
                )), '[]')::text FROM metrics_events
             )",
            &[],
        )
        .expect("read the metrics written by the gateway");
    let aggregates: Value = serde_json::from_str(row.get(0)).expect("aggregate rows as JSON");
    let events: Value = serde_json::from_str(row.get(1)).expect("event rows as JSON");
    assert_eq!(
        (aggregates, events),
        (
            json!([[CALLER_PROJECT, NATIVE, "first_tool", 1, 0, 1]]),
            json!([[
                "tool_call",
                CALLER_PROJECT,
                CALLER_SESSION,
                NATIVE,
                "first_tool",
                false
            ]]),
        ),
        "a handler's own refusal writes one failure count and one failed event"
    );
}

/// The gateway's answer to
/// [`a_call_past_pythons_check_that_its_input_schema_refuses_writes_a_failure_count_and_event`]:
/// the registry's schema message, flattened with the tool's input schema.
const SCHEMA_REFUSAL_DATA: &str = r#"{"jsonrpc":"2.0","id":2,"result":{"content":[{"text":"Error: fixture-typed/bounded: /end: 300 is greater than the maximum of 255\n\nReview the schema for the accepted arguments.\n\nCorrect schema:\n{\n  \"type\": \"object\",\n  \"properties\": {\n    \"start\": {\n      \"type\": \"integer\",\n      \"format\": \"uint8\",\n      \"minimum\": 0,\n      \"maximum\": 255\n    },\n    \"end\": {\n      \"type\": \"integer\",\n      \"format\": \"uint8\",\n      \"minimum\": 0,\n      \"maximum\": 255\n    }\n  },\n  \"required\": [\n    \"start\",\n    \"end\"\n  ]\n}","type":"text"}],"isError":true}}"#;

/// A multi-threaded tokio runtime for a hub-backed test.
fn metrics_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("a tokio runtime")
}

/// A gateway whose native calls record metrics on `run` and whose schema leases `store`
/// records, with the metrics caller sessions.
async fn metrics_gateway(run: &RunDatabase, store: Arc<RecordingStore>) -> Discovery {
    let pool = Pool::build(
        run.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-mcp-metrics-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )
    .expect("a run database pool");
    Discovery::with_context(store, Some(Arc::new(pool)), Arc::new(MetricsSessions)).await
}

/// Every tool_metrics row and every metrics_events row on `run`, as JSON arrays of
/// (project, server, tool, calls, successes, failures) and
/// (event type, project, session, server, tool, success).
fn metric_rows(run: &RunDatabase) -> (Value, Value) {
    let mut client = connect_readwrite_without_grant(run.url()).expect("connect the run database");
    let row = client
        .query_one(
            "SELECT (
                SELECT COALESCE(jsonb_agg(jsonb_build_array(
                    project_id, server_name, tool_name, call_count, success_count, failure_count
                )), '[]')::text FROM tool_metrics
             ), (
                SELECT COALESCE(jsonb_agg(jsonb_build_array(
                    event_type, project_id, session_id, server_name, name, success
                )), '[]')::text FROM metrics_events
             )",
            &[],
        )
        .expect("read the metrics written by the gateway");
    (
        serde_json::from_str(row.get(0)).expect("aggregate rows as JSON"),
        serde_json::from_str(row.get(1)).expect("event rows as JSON"),
    )
}

/// A `call_tool` of `server:tool` with `arguments` as the project-bound fixture caller.
fn native_call(id: u64, server: &str, tool: &str, arguments: Value) -> Probe {
    discovery_call(
        id,
        "call_tool",
        json!({
            "server_name": server,
            "tool_name": tool,
            "session_id": CALLER_REF,
            "arguments": arguments,
        }),
    )
}

/// The SDK event answering request `id` with a failed `call_tool` result whose one text
/// block is `text`.
fn failure_sse(id: u64, text: &str) -> String {
    let text = serde_json::to_string(text).expect("a JSON string");
    format!(
        "event: message\r\ndata: {{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"content\":[{{\"text\":{text},\"type\":\"text\"}}],\"isError\":true}}}}\r\n\r\n"
    )
}

/// Python's `json.dumps(schema, indent=2)` of the `ranged` tool's input schema.
const RANGED_SCHEMA_TEXT: &str = "{\n  \"type\": \"object\",\n  \"properties\": {\n    \"start\": {\n      \"type\": \"integer\",\n      \"format\": \"int64\"\n    },\n    \"end\": {\n      \"type\": \"integer\",\n      \"format\": \"int64\"\n    }\n  },\n  \"required\": [\n    \"start\",\n    \"end\"\n  ]\n}";

/// Python's `json.dumps(schema, indent=2)` of the `native_only` tool's input schema.
const FLAGS_SCHEMA_TEXT: &str =
    "{\n  \"type\": \"object\",\n  \"additionalProperties\": {\n    \"type\": \"boolean\"\n  }\n}";

/// The text Python's `/mcp` wrapper flattens its pre-validation refusal to
/// (server.py:356-380): the error `Invalid arguments: <errors>`, with the errors as Python's
/// list repr (schema_guidance.py:78-84), then the default hint and any nonempty input schema.
fn prevalidation_text(errors: &str, schema: &str) -> String {
    let guidance = format!(
        "Error: Invalid arguments: {errors}\n\nReview the schema for the accepted arguments."
    );
    if schema == "{}" {
        guidance
    } else {
        format!("{guidance}\n\nCorrect schema:\n{schema}")
    }
}

/// A handler's own INVALID_ARGUMENTS is raised inside the dispatch, so Python's finally
/// block records it whatever its message says (tool_execution.py:691-723), even a message
/// that starts with the tool's own `<server>/<tool>: `.
#[test]
fn a_handler_refusal_spelled_with_its_server_and_tool_still_writes_a_failure_count_and_event() {
    let run = lease_database();
    let observed = metrics_runtime().block_on(async {
        let gateway = metrics_gateway(&run, Arc::new(RecordingStore::default())).await;
        assert!(gateway.ensure_entry(api_key_owner("key-1")));
        let door = gateway.door("key-1");
        let refused = native_call(
            2,
            NATIVE,
            "first_tool",
            json!({"refuse": "fixture-native/first_tool: fixture refuses"}),
        );
        let answer = send(&door, &refused).await;
        (
            answer.status,
            answer
                .body
                .contains("fixture-native/first_tool: fixture refuses"),
            answer.body.contains(r#""isError":true"#),
            gateway.effects().dispatched,
        )
    });
    assert_eq!(
        observed,
        (200, true, true, 1),
        "the handler runs and refuses the call"
    );
    assert_eq!(
        metric_rows(&run),
        (
            json!([[CALLER_PROJECT, NATIVE, "first_tool", 1, 0, 1]]),
            json!([[
                "tool_call",
                CALLER_PROJECT,
                CALLER_SESSION,
                NATIVE,
                "first_tool",
                false
            ]]),
        ),
        "a handler's own refusal writes one failure count and one failed event"
    );
}

/// Python checks a call's arguments with its own checker before the dispatch
/// (tool_execution.py:499-543, argument_validation.py:168-199): every argument outside the
/// schema's `properties` is unknown, a typed property must match its type, and each
/// required property must be present. A refused call answers Python's schema guidance
/// (schema_guidance.py:68-96), dispatches nothing and records no metrics, and call_tool's
/// latch records its schema lease (tool_execution.py:222-234). Every expected text is
/// Python's own answer for the same schema and arguments (read-only probe of the worktree's
/// Python).
#[test]
fn a_call_pythons_argument_check_refuses_answers_pythons_guidance_and_dispatches_nothing() {
    let dispatched = Shared::default();
    let registry = registry(&dispatched);
    let schema_text = |tool| {
        registry
            .tool(TYPED, tool)
            .or_else(|| registry.tool(MIXED, tool))
            .map(|registered| {
                serde_json::to_string_pretty(registered.input_schema()).expect("a schema")
            })
    };
    assert_eq!(
        (
            schema_text("ranged"),
            schema_text("native_only"),
            schema_text("empty_schema"),
        ),
        (
            Some(RANGED_SCHEMA_TEXT.to_owned()),
            Some(FLAGS_SCHEMA_TEXT.to_owned()),
            Some("{}".to_owned()),
        ),
        "the fixture schemas are the ones Python was asked about"
    );
    let rows = [
        (
            "a missing required property",
            TYPED,
            "ranged",
            json!({"start": 1}),
            r#"["Missing required parameter 'end'"]"#,
            RANGED_SCHEMA_TEXT,
        ),
        (
            "a property of the wrong type",
            TYPED,
            "ranged",
            json!({"start": "one", "end": 2}),
            r#"["Invalid type for parameter 'start': expected integer, got string"]"#,
            RANGED_SCHEMA_TEXT,
        ),
        (
            "a property outside the schema",
            TYPED,
            "ranged",
            json!({"start": 1, "end": 2, "step": 3}),
            r#"["Unknown parameter 'step'. Valid parameters: ['start', 'end']"]"#,
            RANGED_SCHEMA_TEXT,
        ),
        (
            "a value of the wrong type with no properties declared",
            MIXED,
            "native_only",
            json!({"flag": "not a boolean"}),
            r#"["Unknown parameter 'flag'. Valid parameters: []"]"#,
            FLAGS_SCHEMA_TEXT,
        ),
        (
            "a well-typed value with no properties declared",
            MIXED,
            "native_only",
            json!({"flag": true}),
            r#"["Unknown parameter 'flag'. Valid parameters: []"]"#,
            FLAGS_SCHEMA_TEXT,
        ),
        (
            "a property against an empty schema",
            TYPED,
            "empty_schema",
            json!({"x": 1}),
            r#"["Unknown parameter 'x'. Valid parameters: []"]"#,
            "{}",
        ),
    ];
    let run = lease_database();
    let store = Arc::new(RecordingStore::default());
    let (observed, wanted) = metrics_runtime().block_on(async {
        let gateway = metrics_gateway(&run, Arc::clone(&store)).await;
        let door = gateway.door("key-1");
        let mut observed = Vec::new();
        let mut wanted = Vec::new();
        for (id, (label, server, tool, arguments, errors, schema)) in (2..).zip(rows) {
            assert!(gateway.ensure_entry(api_key_owner("key-1")));
            let answer = send(&door, &native_call(id, server, tool, arguments)).await;
            observed.push((
                label,
                answer.status,
                answer.body,
                gateway.effects().dispatched,
                take(&store.appends),
            ));
            wanted.push((
                label,
                200,
                failure_sse(id, &prevalidation_text(errors, schema)),
                0,
                vec![(CALLER_SESSION.to_owned(), format!("{server}:{tool}"))],
            ));
        }
        (observed, wanted)
    });
    assert_eq!(
        (observed, metric_rows(&run)),
        (wanted, (json!([]), json!([]))),
        "each refused call answers Python's guidance, dispatches nothing and writes no metrics"
    );
}

/// The argument check's refusal lists its errors with Python's list repr
/// (schema_guidance.py:78-85), which escapes every character `str.isprintable()` refuses,
/// unassigned code points included, so an unknown parameter named with one prints escaped
/// (argument_validation.py:168-181; read-only probe of the worktree's Python).
#[test]
fn an_unknown_parameter_named_with_an_unassigned_code_point_prints_escaped_as_python_does() {
    let rows = [
        (
            json!({"start": 1, "end": 2, "\u{378}": 3}),
            "[\"Unknown parameter '\\u0378'. Valid parameters: ['start', 'end']\"]",
        ),
        (
            json!({"start": 1, "end": 2, "\u{e0080}": 3}),
            r#"["Unknown parameter '\U000e0080'. Valid parameters: ['start', 'end']"]"#,
        ),
    ];
    let run = lease_database();
    let store = Arc::new(RecordingStore::default());
    let (observed, wanted) = metrics_runtime().block_on(async {
        let gateway = metrics_gateway(&run, Arc::clone(&store)).await;
        let door = gateway.door("key-1");
        let mut observed = Vec::new();
        let mut wanted = Vec::new();
        for (id, (arguments, errors)) in (2..).zip(rows) {
            assert!(gateway.ensure_entry(api_key_owner("key-1")));
            let answer = send(&door, &native_call(id, TYPED, "ranged", arguments)).await;
            observed.push((answer.body, gateway.effects().dispatched));
            wanted.push((
                failure_sse(id, &prevalidation_text(errors, RANGED_SCHEMA_TEXT)),
                0,
            ));
        }
        (observed, wanted)
    });
    assert_eq!(observed, wanted);
}

#[tokio::test]
async fn gateway_checks_memory_read_descriptor_argument_types() {
    let gateway = Discovery::new(Arc::new(RecordingStore::default())).await;
    let door = gateway.door("key-1");
    let rows = [
        (
            "fixture_list",
            json!({"memory_type": true}),
            json!({"memory_type": "fact"}),
        ),
        (
            "fixture_search",
            json!({"query": "fixture", "memory_type": true}),
            json!({"query": "fixture", "memory_type": "fact"}),
        ),
    ];
    let expected_error = r#"Error: Invalid arguments: ["Invalid type for parameter 'memory_type': expected string, got boolean"]"#;
    for (id, (tool, invalid, valid)) in (2..).step_by(2).zip(rows) {
        assert!(gateway.ensure_entry(api_key_owner("key-1")));
        let refused = send(&door, &native_call(id, TYPED, tool, invalid)).await;
        assert_eq!(refused.status, 200, "{tool}");
        let (is_error, error) = served_result(&refused.body);
        assert_eq!(is_error, json!(true), "{tool}");
        assert_eq!(
            error.as_str().and_then(|text| text.lines().next()),
            Some(expected_error),
            "{tool}"
        );
        assert_eq!(gateway.effects().dispatched, 0, "{tool}");

        assert!(gateway.ensure_entry(api_key_owner("key-1")));
        let accepted = send(&door, &native_call(id + 1, TYPED, tool, valid.clone())).await;
        assert_eq!(accepted.status, 200, "{tool}");
        assert_eq!(
            served_result(&accepted.body),
            (json!(false), valid),
            "{tool}"
        );
        assert_eq!(gateway.effects().dispatched, 1, "{tool}");
    }
}

/// A tool that raises a message Python's classifier reads as an argument error gets the
/// except path's schema guidance (tool_execution.py:743-783): the message as its error, the
/// default hint, and the tool's input schema as get_tool_schema gives it
/// (tool_discovery.py:154-159), which the wrapper prints only when it is not empty
/// (server.py:371-375); each row's tool declares properties, so both print it. The schema is an
/// object, so call_tool's latch records the lease (tool_execution.py:222-234,
/// schema_guidance.py:44-65).
#[tokio::test]
async fn a_raised_argument_error_answers_pythons_guidance_and_latches_the_schema_lease() {
    let store = Arc::new(RecordingStore::default());
    let gateway = Discovery::new(Arc::clone(&store) as Arc<dyn LeaseStore>).await;
    let door = gateway.door("key-1");
    let rows = [
        (
            NATIVE,
            "first_tool",
            json!({"raise": "fixture rejects the missing value"}),
            "Error: fixture rejects the missing value\n\nReview the schema for the accepted arguments.\n\nCorrect schema:\n{\n  \"type\": \"object\",\n  \"properties\": {\n    \"invalid\": {},\n    \"refuse\": {},\n    \"raise\": {},\n    \"returned_failure\": {}\n  }\n}"
                .to_owned(),
        ),
        (
            TYPED,
            "ranged",
            json!({"start": 3, "end": 1}),
            format!(
                "Error: fixture range argument out of order\n\nReview the schema for the accepted arguments.\n\nCorrect schema:\n{RANGED_SCHEMA_TEXT}"
            ),
        ),
    ];
    let mut observed = Vec::new();
    let mut wanted = Vec::new();
    for (id, (server, tool, arguments, text)) in (2..).zip(rows) {
        assert!(gateway.ensure_entry(api_key_owner("key-1")));
        let answer = send(&door, &native_call(id, server, tool, arguments)).await;
        observed.push((
            answer.status,
            answer.body,
            gateway.effects().dispatched,
            take(&store.appends),
        ));
        wanted.push((
            200,
            failure_sse(id, &text),
            1,
            vec![(CALLER_SESSION.to_owned(), format!("{server}:{tool}"))],
        ));
    }
    assert_eq!(observed, wanted);
}

/// What a hub row expects: a native schema answer, the native list, or a relay.
#[derive(Clone, Copy, Debug)]
enum Want {
    Schema(&'static str),
    List,
    Relay,
}

/// The brief Python's internal registry gives a tool in `list_tools`: the tool's own brief
/// cut to 100 characters; else the first sentence of its description (or "No
/// description"), stripped, followed by its required parameters when it has any, cut with
/// an ellipsis to 100 characters. Every row is Python's `_generate_brief` answer for the
/// same inputs (read-only probe of the worktree's Python).
#[test]
fn the_brief_is_pythons_progressive_discovery_brief() {
    let x = "x".repeat(85);
    let y = "y".repeat(89);
    let z = "z".repeat(80);
    let p = "p".repeat(30);
    let b = "B".repeat(120);
    let e = "\u{e9}".repeat(150);
    let rows: Vec<(String, Option<String>, Value, String)> = vec![
        (
            "First caf\u{e9}. More.".into(),
            None,
            json!({"type": "object"}),
            "First caf\u{e9}.".into(),
        ),
        (
            "No sentence end".into(),
            None,
            json!({"type": "object"}),
            "No sentence end".into(),
        ),
        (
            String::new(),
            None,
            json!({"type": "object"}),
            "No description".into(),
        ),
        (
            "Do it. Extra.".into(),
            None,
            json!({"type": "object", "required": ["a", "b"]}),
            "Do it. Requires: a, b".into(),
        ),
        (
            format!("{x}."),
            None,
            json!({"type": "object", "required": ["alpha", "beta", "gamma"]}),
            format!("{x}. Requires: ..."),
        ),
        (
            format!("{y}."),
            None,
            json!({"type": "object", "required": ["a"]}),
            format!("{y}."),
        ),
        (
            "Short.".into(),
            Some(b.clone()),
            json!({"type": "object", "required": ["a"]}),
            "B".repeat(100),
        ),
        (
            "  Padded. Rest".into(),
            None,
            json!({"type": "object"}),
            "Padded.".into(),
        ),
        (
            e.clone(),
            None,
            json!({"type": "object"}),
            "\u{e9}".repeat(100),
        ),
        (
            "Line one\nline two. x".into(),
            None,
            json!({"type": "object", "required": []}),
            "Line one\nline two.".into(),
        ),
        (
            "Fits. ".into(),
            None,
            json!({"type": "object", "required": ["one"]}),
            "Fits. Requires: one".into(),
        ),
        (
            format!("{z}."),
            None,
            json!({"type": "object", "required": [p]}),
            format!("{z}. Requires: ppppp..."),
        ),
    ];
    let observed: Vec<String> = rows
        .iter()
        .map(|(description, brief, schema, _)| {
            discovery::brief(description, brief.as_deref(), schema)
        })
        .collect();
    let wanted: Vec<String> = rows.into_iter().map(|(_, _, _, brief)| brief).collect();
    assert_eq!(observed, wanted);
}

/// `get_tool_schema` of an alias of a Native tool's server is answered from the registry
/// schema of the alias's target, as Python's lookup replaces the alias: one probe, no
/// policy pass, nothing relayed. Python records the lease under the name the caller gave,
/// so the lease is that name with the tool. A lookup naming the proxy namespace is relayed
/// whole with no probe, though one Native server owns the tool, so Python's owner lookup
/// answers it and writes its lease (coordinator ruling 7932fd04).
#[tokio::test]
async fn get_tool_schema_of_an_alias_answers_the_target_under_the_callers_lease_and_the_namespace_relays()
 {
    let store = Arc::new(RecordingStore::default());
    let gateway = Discovery::new(Arc::clone(&store) as Arc<dyn LeaseStore>).await;
    let door = gateway.door("key-1");
    let rows = [
        (NATIVE_ALIAS, "first_tool"),
        (PROXY_NAMESPACE, "second_tool"),
    ];
    let mut observed = Vec::new();
    let mut wanted = Vec::new();
    for (id, (server, tool)) in (2..).zip(rows) {
        gateway.ensure_entry(api_key_owner("key-1"));
        let probe = schema(id, server, tool);
        let answer = send(&door, &probe).await;
        observed.push((
            server,
            answer.status,
            answer.body,
            gateway.effects(),
            take(&store.appends),
        ));
        wanted.push(if server == PROXY_NAMESPACE {
            (server, 200, probe.relayed(), relay_effects(0), Vec::new())
        } else {
            (
                server,
                200,
                schema_pin(id, tool),
                native_effects(0),
                vec![(CALLER_SESSION.to_owned(), format!("{server}:{tool}"))],
            )
        });
    }
    assert_eq!(observed, wanted);
}

/// `list_tools` of an alias of an all-Native server overlays Python's list of the server
/// the alias names: the fetch carries the caller's arguments as given, since Python
/// replaces the alias itself, and the registry's briefs overlay the target's entries.
#[tokio::test]
async fn list_tools_of_an_alias_overlays_the_list_of_the_server_it_names() {
    let store = Arc::new(RecordingStore::default());
    let gateway = Discovery::new(Arc::clone(&store) as Arc<dyn LeaseStore>).await;
    let door = gateway.door("key-1");
    let held = gateway.ensure_entry(api_key_owner("key-1"));
    let answer = send(&door, &list(2, NATIVE_ALIAS)).await;
    let fetched = take(&gateway.python.fetched);
    let mut seen = gateway.effects();
    seen.fetches = fetched.len();
    assert_eq!(
        (held, answer.status, answer.body, fetched, seen),
        (
            true,
            200,
            pinned_sse(2, NATIVE_LIST_DATA),
            vec![Fetched {
                method: Method::POST,
                path: "/mcp".into(),
                session: Some(SESSION.into()),
                params: json!({"name": "list_tools", "arguments": {"server_name": NATIVE_ALIAS, "session_id": CALLER_REF}}),
            }],
            native_effects(1),
        )
    );
}
