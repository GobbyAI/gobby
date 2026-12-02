use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Response, request::Parts};
use gobby_core::admission::{InternalCall, InternalCallError, OutboundRequest};
use gobby_core::family::{BackendStatus, ConfigEpoch, Extensions};
use gobby_core::mcp::{ToolContext, ToolDefinition, ToolFamily, ToolRegistry, ToolServer};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::lifecycle::worker_exchange::{ExchangeClient, ExchangeDriver};
use gobby_daemon::lifecycle::worker_handshake::{ChannelError, WorkerChannel, WorkerSession};
use gobby_daemon::mcp::authority::EffectAuthority;
use gobby_daemon::mcp::dispatch::CallContext;
use gobby_daemon::mcp::intercept::{CallerSessions, NativeTools};
use gobby_daemon::mcp::leases::{LeaseError, LeaseStore, Leases};
use gobby_daemon::mcp::preflight::{POLICY_OP, WorkerHandle};
use gobby_daemon::mcp::routing::{Backend, BackendTable, ToolKey};
use gobby_daemon::mcp::runtime::NativeRuntime;
use gobby_daemon::mcp::serve_policy;
use gobby_daemon::mcp::session::EffectBarrier;
use gobby_daemon::mcp::surface::GatewayMount;
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};

use crate::mcp_intercept::{
    CALLER_PROJECT, CALLER_REF, CALLER_SESSION, FixedKey, Gap, Probe, SESSION, api_key_owner, auth,
    json_response, send, stub_backend,
};
use crate::mcp_runtime::{ContextHandles, no_node_name};

const SERVER: &str = "fixture-policy-bind";
const TOOL: &str = "fixture_echo";
const KEY: &str = "fixture-policy-key";

#[derive(Default)]
struct Effects {
    dispatches: AtomicUsize,
    leases: Mutex<Vec<(String, String)>>,
}

struct Family(Arc<Effects>);

impl ToolFamily for Family {
    fn server(&self) -> ToolServer {
        let effects = Arc::clone(&self.0);
        ToolServer::new(
            SERVER,
            "Fixture server",
            vec![ToolDefinition::new(
                TOOL,
                "Fixture echo",
                move |_context: ToolContext, arguments: Value| {
                    effects.dispatches.fetch_add(1, Ordering::SeqCst);
                    async move { Ok(json!({"echo": arguments["input"]})) }
                },
            )],
        )
    }
}

impl LeaseStore for Effects {
    fn append<'a>(
        &'a self,
        session: &'a str,
        entry: &'a str,
    ) -> BoxFut<'a, Result<(), LeaseError>> {
        Box::pin(async move {
            self.leases
                .lock()
                .expect("lease writes")
                .push((session.into(), entry.into()));
            Ok(())
        })
    }
}

struct Sessions(Pool);

impl CallerSessions for Sessions {
    fn resolve<'a>(
        &'a self,
        inbound: &'a Parts,
        reference: &'a str,
        project: Option<&'a str>,
    ) -> BoxFut<'a, Option<CallContext>> {
        Box::pin(async move {
            if reference != CALLER_REF || project.is_some_and(|project| project != CALLER_PROJECT) {
                return None;
            }
            let authority = EffectAuthority::from_verified(inbound, &self.0)
                .await
                .ok()?;
            Some(
                CallContext::new(CALLER_SESSION, Some(CALLER_PROJECT.into()))
                    .with_authority(authority),
            )
        })
    }
}

struct Internal;

impl InternalCall for Internal {
    fn forward<'a>(
        &'a self,
        _inbound: &'a Parts,
        outbound: OutboundRequest,
    ) -> BoxFut<'a, Result<Response<Body>, InternalCallError>> {
        Box::pin(async move {
            let bytes = to_bytes(outbound.body, 64 * 1024)
                .await
                .expect("internal request");
            let message: Value = serde_json::from_slice(&bytes).expect("internal RPC");
            let result = match message["method"].as_str() {
                Some("ping") => json!({}),
                Some("tools/call") => {
                    assert_eq!(message["params"]["name"], "list_tools");
                    json!({"structuredContent": {"success": true, "tools": []}})
                }
                method => panic!("unexpected internal method {method:?}"),
            };
            Ok(json_response(
                200,
                &json!({
                    "jsonrpc": "2.0", "id": message["id"], "result": result,
                }),
            ))
        })
    }
}

#[derive(Clone)]
struct Worker {
    frames: Arc<Mutex<Vec<Value>>>,
    reply: Value,
}

impl WorkerChannel for Worker {
    async fn exchange(&mut self, bytes: &[u8], _limit: usize) -> Result<Vec<u8>, ChannelError> {
        let frame: Value = serde_json::from_slice(bytes).expect("worker request envelope");
        self.frames
            .lock()
            .expect("worker frames")
            .push(frame["body"].clone());
        Ok(json!({
            "protocol_version": 1,
            "generation": frame["generation"],
            "operation_id": frame["operation_id"],
            "result": self.reply,
        })
        .to_string()
        .into_bytes())
    }
}

fn exchange(worker: Worker, generation: u64) -> (ExchangeDriver, ExchangeClient<Worker>) {
    let (retire, _) = mpsc::unbounded_channel();
    ExchangeDriver::spawn(
        worker,
        WorkerSession::new(generation).expect("nonzero generation"),
        retire,
    )
}

struct Fixture {
    door: FrontDoor,
    worker: Worker,
    publish: watch::Sender<Option<ExchangeClient<Worker>>>,
    gap: Arc<Gap>,
    effects: Arc<Effects>,
    _driver: ExchangeDriver,
    _status: watch::Sender<BackendStatus>,
}

impl Fixture {
    async fn new(mount: GatewayMount, reply: Value) -> Self {
        let effects = Arc::new(Effects::default());
        let registry = ToolRegistry::new(vec![Box::new(Family(Arc::clone(&effects)))])
            .expect("fixture tool registry");
        let worker = Worker {
            frames: Arc::default(),
            reply,
        };
        let (driver, client) = exchange(worker.clone(), 7);
        let (publish, current) = watch::channel(Some(client));
        let entries = match mount {
            GatewayMount::Native => vec![(ToolKey::new(SERVER, TOOL), Backend::Native)],
            GatewayMount::Proxy => BackendTable::compiled_default(&registry)
                .entries()
                .map(|(key, backend)| (key.clone(), backend))
                .collect(),
        };
        let built = BackendTable::new(entries, serve_policy(WorkerHandle::new(current)));
        assert!(
            built.is_ok(),
            "production policy must admit a Native entry: {:?}",
            built.as_ref().err()
        );
        let sessions = Sessions(
            Pool::build(
                "postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test",
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-mcp-policy-bind-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )
            .expect("lazy pool for API key authority"),
        );
        let tools = NativeTools::new(registry, built.expect("bound table"), Arc::new(sessions))
            .with_leases(Arc::new(Leases::new(
                Arc::clone(&effects) as Arc<dyn LeaseStore>
            )));
        let gap = Arc::new(Gap::default());
        let mut extensions = Extensions::new();
        extensions.insert(Arc::new(Internal) as Arc<dyn InternalCall>);
        extensions.insert(Arc::clone(&gap) as Arc<dyn EffectBarrier>);
        extensions.insert(tools);
        let (status, receiver) = watch::channel(BackendStatus::Starting { pid: 100 });
        let context = ContextHandles::new(Some(receiver), ConfigEpoch::unpublished())
            .install(extensions, mount, no_node_name())
            .await;
        if mount == GatewayMount::Native {
            let runtime = context
                .extension::<NativeRuntime>()
                .expect("native runtime");
            let sessions = runtime.sessions().expect("MCP session table");
            sessions.admit(SESSION, api_key_owner(KEY), &sessions.snapshot());
        }
        let (backend, _) = stub_backend(Arc::new(Mutex::new(200))).await;
        let state = FrontDoorState {
            context: Arc::new(context),
            ..FrontDoorState::new(backend, BackendState::Down, auth(Arc::new(FixedKey(KEY))))
        };
        let routes = RouteTable::new(&mount.families(FAMILIES), &BTreeMap::new(), &state);
        Self {
            door: FrontDoor::new(state, routes),
            worker,
            publish,
            gap,
            effects,
            _driver: driver,
            _status: status,
        }
    }

    fn replace_during_fence(&self) -> ExchangeDriver {
        let (driver, replacement) = exchange(self.worker.clone(), 8);
        let publish = self.publish.clone();
        self.gap.arm(move || {
            publish.send_replace(Some(replacement));
        });
        driver
    }

    fn assert_effects(&self, frames: usize, dispatches: usize, leases: &[(String, String)]) {
        let messages = self.worker.frames.lock().expect("worker frames");
        assert_eq!(messages.len(), frames);
        for message in messages.iter() {
            assert_eq!(message["op"], POLICY_OP);
        }
        assert_eq!(self.effects.dispatches.load(Ordering::SeqCst), dispatches);
        assert_eq!(
            self.effects.leases.lock().expect("lease writes").as_slice(),
            leases
        );
    }

    async fn rpc(&self, method: &str, params: Value) -> Value {
        let answered = send(
            &self.door,
            &Probe::post(&json!({
                "jsonrpc": "2.0", "id": 2, "method": method, "params": params,
            })),
        )
        .await;
        assert_eq!(answered.status, 200, "{answered:?}");
        let data = answered
            .body
            .lines()
            .find_map(|line| line.strip_prefix("data: "))
            .expect("SSE data");
        let decoded: Value = serde_json::from_str(data).expect("JSON-RPC response");
        assert_eq!(decoded["id"], 2);
        assert!(decoded["result"].is_object(), "{decoded}");
        decoded["result"].clone()
    }

    async fn call(&self, meta_tool: &str, arguments: Value) -> Value {
        self.rpc(
            "tools/call",
            json!({"name": meta_tool, "arguments": arguments}),
        )
        .await
    }

    async fn echo(&self) -> Value {
        self.call(
            "call_tool",
            json!({
                "server_name": SERVER, "tool_name": TOOL, "session_id": CALLER_REF,
                "arguments": {"input": "fixture"},
            }),
        )
        .await
    }
}

fn allow() -> Value {
    json!({
        "decision": "allow", "server_name": SERVER, "tool_name": TOOL,
        "arguments": {"input": "fixture"}, "effective_session_id": CALLER_SESSION,
        "project_id": CALLER_PROJECT, "dispatch_project_id": CALLER_PROJECT,
    })
}

fn lease() -> (String, String) {
    (CALLER_SESSION.into(), format!("{SERVER}:{TOOL}"))
}

#[tokio::test]
async fn the_production_policy_serves_the_three_meta_tools_and_relays_other_mcp_requests() {
    let fixture = Fixture::new(GatewayMount::Native, allow()).await;
    let relayed = fixture.rpc("tools/list", json!({})).await;
    assert_eq!(relayed["content"][0]["text"], "relayed");
    let schema = fixture
        .call(
            "get_tool_schema",
            json!({
                "server_name": SERVER, "tool_name": TOOL, "session_id": CALLER_REF,
            }),
        )
        .await;
    assert_eq!(schema["structuredContent"]["tool"]["name"], TOOL);
    assert!(schema["structuredContent"]["tool"]["inputSchema"].is_object());
    let listed = fixture
        .call(
            "list_tools",
            json!({
                "server_name": SERVER, "session_id": CALLER_REF,
            }),
        )
        .await;
    assert_eq!(listed["structuredContent"]["tool_count"], 1);
    assert_eq!(listed["structuredContent"]["tools"][0]["name"], TOOL);
    fixture.assert_effects(0, 0, &[lease()]);
    let called = fixture.echo().await;
    assert_eq!(called["isError"], false);
    let result: Value =
        serde_json::from_str(called["content"][0]["text"].as_str().expect("echo text"))
            .expect("echo object");
    assert_eq!(result, json!({"echo": "fixture"}));
    fixture.assert_effects(1, 1, &[lease()]);
}

#[tokio::test]
async fn the_compiled_proxy_mount_relays_without_calling_the_worker() {
    let mount = GatewayMount::default();
    assert_eq!(mount, GatewayMount::Proxy);
    let fixture = Fixture::new(mount, allow()).await;
    let relayed = fixture.echo().await;
    assert_eq!(relayed["content"][0]["text"], "relayed");
    fixture.assert_effects(0, 0, &[]);
}

#[tokio::test]
async fn an_allow_replaced_at_the_fence_has_no_effect() {
    let fixture = Fixture::new(GatewayMount::Native, allow()).await;
    let _replacement = fixture.replace_during_fence();
    let answer = fixture.echo().await;
    assert_eq!(answer["isError"], true);
    assert_eq!(
        answer["content"][0]["text"],
        "Error: policy evaluation unavailable"
    );
    assert_eq!(
        fixture
            .publish
            .borrow()
            .as_ref()
            .expect("worker")
            .generation(),
        8
    );
    fixture.assert_effects(1, 0, &[]);
}

#[tokio::test]
async fn a_policy_invalid_answer_latches_only_while_its_worker_generation_is_published() {
    for decision in ["deny", "invalid"] {
        let reply = json!({"decision": decision, "payload": {
            "success": false, "error": "fixture invalid arguments", "error_code": "INVALID_ARGUMENTS",
            "schema": {"type": "object"},
        }});
        let current = Fixture::new(GatewayMount::Native, reply.clone()).await;
        let answer = current.echo().await;
        assert_eq!(answer["isError"], true);
        assert!(
            answer["content"][0]["text"]
                .as_str()
                .expect("error text")
                .contains("Correct schema:")
        );
        current.assert_effects(1, 0, &[lease()]);

        let stale = Fixture::new(GatewayMount::Native, reply).await;
        let _replacement = stale.replace_during_fence();
        assert_eq!(
            stale.echo().await,
            answer,
            "the invalid answer survives replacement"
        );
        assert_eq!(
            stale
                .publish
                .borrow()
                .as_ref()
                .expect("worker")
                .generation(),
            8
        );
        stale.assert_effects(1, 0, &[]);
    }
}
