//! The WebSocket `tool_call` message on the leg-free socket, against synthetic native tools.

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::request::Parts;
use futures_util::{SinkExt, StreamExt};
use gobby_core::admission::grant::{GrantBearer, RuntimeGrantCaller};
use gobby_core::admission::{AgentClaims, Caller, Confinement};
use gobby_core::family::websocket::{
    WsClaimPort, WsConnection, WsConnectionId, WsFamilyPorts, WsFrame, WsSendRefused, WsSender,
};
use gobby_core::grant::{DirectConnections, managed_direct_grant};
use gobby_core::mcp::{
    ToolContext, ToolDefinition, ToolError, ToolFamily, ToolRegistry, ToolServer,
};
use gobby_core::project::GLOBAL_PROJECT_ID;
use gobby_core::route_family::BoxFut;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{DuplexStream, duplex};
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::Role;

use super::broker::BroadcastBroker;
use super::registry::WsRegistry;
use super::subscriptions::EntryMode;
use super::transport::NativeWs;
use crate::mcp::cancel::{CallEntry, Registry, Upstream};
use crate::mcp::dispatch::{CallContext, CanonicalCall, PolicyError, PolicyOutcome, PreDispatch};
use crate::mcp::intercept::{CallerSessions, NativeTools};
use crate::mcp::routing::{Backend, BackendTable, ToolKey};
use crate::mcp::ws_call::ToolCallWs;

const SERVER: &str = "fixture-socket";
const USER: &str = "52000000-0000-4000-8000-000000000001";
const PROJECT: &str = "52000000-0000-4000-8000-000000000002";
const SESSION: &str = "52000000-0000-4000-8000-000000000003";
const MACHINE: &str = "52000000-0000-4000-8000-000000000004";
const FIELDS: &str = "Missing or invalid required fields: request_id, mcp, tool (must be strings)";

#[derive(Deserialize, JsonSchema)]
struct Input {
    sample: Option<String>,
}

/// What the fixture tools saw, and the gate the held one waits at.
struct Probe {
    runs: Mutex<Vec<Value>>,
    events: mpsc::UnboundedSender<&'static str>,
    release: Notify,
}

impl Probe {
    fn take(&self) -> Vec<Value> {
        std::mem::take(&mut self.runs.lock().expect("fixture runs"))
    }
}

struct Family(Arc<Probe>);

impl ToolFamily for Family {
    fn server(&self) -> ToolServer {
        let echo = Arc::clone(&self.0);
        let held = Arc::clone(&self.0);
        ToolServer::new(
            SERVER,
            "Socket fixtures",
            vec![
                ToolDefinition::new(
                    "echo",
                    "Records its caller.",
                    move |context: ToolContext, input: Input| {
                        let probe = Arc::clone(&echo);
                        async move {
                            probe.runs.lock().expect("fixture runs").push(json!({
                                "caller": format!("{:?}", context.caller),
                                "principal": context.principal,
                                "project": context.project_id,
                                "session": context.session_id,
                            }));
                            Ok(json!({"echo": input.sample}))
                        }
                    },
                ),
                ToolDefinition::new(
                    "fail",
                    "Refuses every call.",
                    |_: ToolContext, _: Input| async {
                        Err::<Value, _>(ToolError::Failed {
                            code: "FIXTURE_REFUSED".into(),
                            message: "fixture refusal".into(),
                        })
                    },
                ),
                ToolDefinition::new(
                    "crash",
                    "Panics with its sample.",
                    |_: ToolContext, input: Input| async { crash(input) },
                ),
                ToolDefinition::new(
                    "held",
                    "Runs until it is released.",
                    move |_: ToolContext, _: Input| {
                        let probe = Arc::clone(&held);
                        async move {
                            probe.events.send("started").expect("record start");
                            probe.release.notified().await;
                            probe.events.send("finished").expect("record finish");
                            Ok(json!({"held": true}))
                        }
                    },
                ),
            ],
        )
    }
}

fn crash(input: Input) -> Result<Value, ToolError> {
    panic!("{}", input.sample.expect("a panic text"))
}

/// No policy pass, session lookup or upstream call belongs to a socket call.
struct Unused;

impl PreDispatch for Unused {
    fn deadline(&self) -> Duration {
        Duration::from_secs(1)
    }

    fn before<'a>(
        &'a self,
        _: &'a CallContext,
        _: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<PolicyOutcome, PolicyError>> {
        panic!("a socket call ran the policy pass")
    }
}

impl CallerSessions for Unused {
    fn resolve<'a>(
        &'a self,
        _: &'a Parts,
        _: &'a str,
        _: Option<&'a str>,
    ) -> BoxFut<'a, Option<CallContext>> {
        panic!("a socket call resolved a caller session")
    }
}

impl Upstream for Unused {
    fn send<'a>(
        &'a self,
        _: &'a Parts,
        _: &'a CallContext,
        _: &'a CanonicalCall,
    ) -> BoxFut<'a, Value> {
        panic!("a socket call was sent upstream")
    }
}

struct Fixture {
    probe: Arc<Probe>,
    events: mpsc::UnboundedReceiver<&'static str>,
    port: Arc<ToolCallWs>,
}

impl Fixture {
    fn new() -> Self {
        let (send, events) = mpsc::unbounded_channel();
        let probe = Arc::new(Probe {
            runs: Mutex::default(),
            events: send,
            release: Notify::new(),
        });
        let registry =
            ToolRegistry::new(vec![Box::new(Family(Arc::clone(&probe)))]).expect("fixture tools");
        let table = BackendTable::new(
            ["echo", "fail", "crash", "held"]
                .map(|tool| (ToolKey::new(SERVER, tool), Backend::Native)),
            Some(Arc::new(Unused)),
        )
        .expect("native fixture backends");
        let tools = Arc::new(NativeTools::new(registry, table, Arc::new(Unused)));
        let entry = CallEntry::new(tools, Arc::new(Registry::new()), Arc::new(Unused));
        Self {
            probe,
            events,
            port: Arc::new(ToolCallWs::new(entry)),
        }
    }

    /// A leg-free socket admitted for `caller`, past its welcome.
    async fn open(&self, caller: Caller) -> Socket {
        let (client, server) = duplex(16 * 1024);
        let mut client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let ports = WsFamilyPorts {
            claims: Some(Arc::clone(&self.port) as Arc<dyn WsClaimPort>),
            ..WsFamilyPorts::default()
        };
        let native = NativeWs::new(
            BroadcastBroker::default(),
            "fixture-secret".into(),
            None,
            ([127, 0, 0, 1], 1).into(),
        );
        let settings = serde_json::from_value(json!({
            "max_message_size": 16 * 1024,
            "ping_interval": 30,
            "ping_timeout": 10,
        }))
        .expect("valid WebSocket settings");
        let driver = tokio::spawn(async move {
            native
                .serve_leg_free(
                    server,
                    settings,
                    Arc::new(WsRegistry::new([("fixture-owner", ports)])),
                    caller,
                    EntryMode::Browser,
                    None,
                )
                .await;
        });
        let welcome = read(&mut client).await;
        assert_eq!(welcome["type"], "connection_established");
        Socket { client, driver }
    }

    async fn event(&mut self, expected: &'static str) {
        let event = within(self.events.recv(), expected).await;
        assert_eq!(event, Some(expected));
    }
}

struct Socket {
    client: WebSocketStream<DuplexStream>,
    driver: JoinHandle<()>,
}

impl Socket {
    async fn send(&mut self, frame: Value) {
        within(
            self.client.send(Message::text(frame.to_string())),
            "the client writes its frame",
        )
        .await
        .expect("client frame sent");
    }

    async fn ask(&mut self, frame: Value) -> Value {
        self.send(frame).await;
        read(&mut self.client).await
    }
}

async fn within<T>(future: impl Future<Output = T>, expected: &str) -> T {
    tokio::time::timeout(Duration::from_secs(5), future)
        .await
        .unwrap_or_else(|_| panic!("timed out before: {expected}"))
}

async fn read(client: &mut WebSocketStream<DuplexStream>) -> Value {
    let frame = within(client.next(), "a socket frame arrives")
        .await
        .expect("the socket remains open")
        .expect("a valid socket frame");
    serde_json::from_str(frame.to_text().expect("a text frame")).expect("a JSON frame")
}

fn api_key() -> Caller {
    Caller::ApiKey {
        user_id: USER.into(),
        machine_id: MACHINE.into(),
        key_id: "fixture-key".into(),
    }
}

fn browser() -> Caller {
    Caller::Browser {
        user_id: USER.into(),
    }
}

fn confined() -> Caller {
    Caller::BrowserConfined(Confinement {
        user_id: USER.into(),
        project_id: PROJECT.into(),
        session_id: None,
        run_id: None,
        expires_at: i64::MAX,
    })
}

fn call(id: &str, tool: &str) -> Value {
    json!({"type": "tool_call", "request_id": id, "mcp": SERVER, "tool": tool, "args": {}})
}

fn answer(id: &str, result: Value) -> Value {
    json!({"type": "tool_result", "request_id": id, "result": result})
}

fn error(id: Option<&str>, message: &str) -> Value {
    let mut frame = json!({"type": "error", "code": "ERROR", "message": message});
    if let Some(id) = id {
        frame["request_id"] = json!(id);
    }
    frame
}

#[tokio::test]
async fn an_operator_runs_a_native_tool_once_and_gets_its_result() {
    for (caller, kind) in [(api_key(), "ApiKey"), (browser(), "Browser")] {
        let fixture = Fixture::new();
        let mut socket = fixture.open(caller).await;
        let mut frame = call("first", "echo");
        frame["args"] = json!({"sample": "hello"});
        assert_eq!(
            socket.ask(frame).await,
            answer("first", json!({"echo": "hello"})),
            "{kind}"
        );
        let runs = fixture.probe.take();
        assert_eq!(runs.len(), 1, "{kind}: {runs:?}");
        assert_eq!(
            runs[0]["caller"],
            format!("Some({kind} {{ user_id: {USER:?} }})")
        );
    }
}

#[tokio::test]
async fn a_malformed_frame_gets_pythons_error_and_runs_nothing() {
    let fixture = Fixture::new();
    let mut socket = fixture.open(api_key()).await;
    let with = |field: &str, value: Value| {
        let mut frame = call("first", "echo");
        frame[field] = value;
        frame
    };
    for (frame, expected) in [
        (json!({"type": "tool_call"}), error(None, FIELDS)),
        (with("mcp", Value::Null), error(Some("first"), FIELDS)),
        (with("tool", json!(["echo"])), error(Some("first"), FIELDS)),
        // Python sends back str() of a request_id that is set and of another type.
        (with("request_id", json!(5)), error(Some("5"), FIELDS)),
        (with("request_id", json!(true)), error(Some("True"), FIELDS)),
        (with("request_id", json!(0)), error(None, FIELDS)),
        (with("request_id", json!([])), error(None, FIELDS)),
        // Python fails on arguments that are no object; its exception text is not repeated.
        (
            with("args", Value::Null),
            error(Some("first"), "Tool call failed"),
        ),
        (
            with("args", json!(["hello"])),
            error(Some("first"), "Tool call failed"),
        ),
    ] {
        let sent = frame.to_string();
        assert_eq!(socket.ask(frame).await, expected, "{sent}");
    }
    assert_eq!(fixture.probe.take(), Vec::<Value>::new());

    let mut frame = call("last", "echo");
    frame
        .as_object_mut()
        .expect("a frame object")
        .shift_remove("args");
    assert_eq!(
        socket.ask(frame).await,
        answer("last", json!({"echo": null})),
        "a frame without args calls the tool with none"
    );
}

#[tokio::test]
async fn frame_fields_select_neither_the_caller_nor_the_scope() {
    let fixture = Fixture::new();
    let mut socket = fixture.open(browser()).await;
    let mut frame = call("first", "echo");
    for (field, value) in [
        ("session_id", SESSION),
        ("project_id", PROJECT),
        ("user_id", MACHINE),
        ("machine_id", MACHINE),
        ("call_id", "fixture-call"),
    ] {
        frame[field] = json!(value);
    }
    assert_eq!(
        socket.ask(frame).await,
        answer("first", json!({"echo": null}))
    );
    assert_eq!(
        fixture.probe.take(),
        [json!({
            "caller": format!("Some(Browser {{ user_id: {USER:?} }})"),
            "principal": "operator",
            "project": GLOBAL_PROJECT_ID,
            "session": null,
        })]
    );
}

#[tokio::test]
async fn a_failed_call_is_answered_and_the_next_frame_still_works() {
    let fixture = Fixture::new();
    let mut socket = fixture.open(api_key()).await;
    let mut unknown = call("first", "echo");
    unknown["mcp"] = json!("fixture-nowhere");
    assert_eq!(
        socket.ask(unknown).await,
        answer(
            "first",
            json!({
                "success": false,
                "error": format!(
                    "Server 'fixture-nowhere' not found in project scope {GLOBAL_PROJECT_ID}"
                ),
                "error_code": "SERVER_NOT_FOUND",
                "server_name": "fixture-nowhere",
                "tool_name": "echo",
            })
        )
    );
    assert_eq!(
        socket.ask(call("second", "fail")).await,
        answer(
            "second",
            json!({
                "success": false,
                "error": "fixture refusal",
                "error_code": "FIXTURE_REFUSED",
                "server_name": SERVER,
                "tool_name": "fail",
                "fallback_suggestions": [],
            })
        )
    );
    assert_eq!(
        socket.ask(call("third", "echo")).await,
        answer("third", json!({"echo": null}))
    );
}

#[tokio::test]
async fn a_panicking_tool_is_answered_without_its_panic_text() {
    let fixture = Fixture::new();
    let mut socket = fixture.open(api_key()).await;
    // The shared entry reads the second text as an argument error and adds the tool's schema.
    for text in ["fixture detail", "missing argument: fixture detail"] {
        let mut frame = call("first", "crash");
        frame["args"] = json!({"sample": text});
        assert_eq!(
            socket.ask(frame).await,
            answer(
                "first",
                json!({
                    "success": false,
                    "error": "Tool call ended without a result",
                    "error_code": "EXECUTION_ERROR",
                    "server_name": SERVER,
                    "tool_name": "crash",
                    "fallback_suggestions": [],
                })
            ),
            "{text}"
        );
    }
    assert_eq!(
        socket.ask(call("second", "echo")).await,
        answer("second", json!({"echo": null}))
    );
}

/// Records the frames a handler sends.
#[derive(Default)]
struct Sent(Mutex<Vec<Value>>);

impl WsSender for Sent {
    fn send(&self, frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        let WsFrame::Text(text) = frame else {
            panic!("a refusal is a text frame")
        };
        let frame = serde_json::from_str(&text).expect("a JSON frame");
        self.0.lock().expect("sent frames").push(frame);
        Box::pin(std::future::ready(Ok(())))
    }

    fn close(&self, _: u16, _: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        panic!("a refusal keeps the socket open")
    }
}

#[tokio::test]
async fn no_other_caller_class_runs_a_tool() {
    let fixture = Fixture::new();
    let refused = error(None, "Browser message refused");
    let mut socket = fixture.open(confined()).await;
    assert_eq!(socket.ask(call("first", "echo")).await, refused);

    // Admission keeps these callers off the socket, and the port refuses them itself.
    let claims = AgentClaims {
        kind: "session".into(),
        session_id: SESSION.into(),
        project_id: PROJECT.into(),
        machine_id: MACHINE.into(),
        agent_run_id: None,
        managed_execution_id: None,
        iat: 0,
        exp: i64::MAX,
    };
    let grant = managed_direct_grant(
        PROJECT,
        MACHINE,
        &DirectConnections::postgres("postgresql://fixture@127.0.0.1:1/fixture"),
    );
    for caller in [
        confined(),
        Caller::BreakGlass,
        Caller::Agent(claims.clone()),
        Caller::AgentRenewal(claims),
        Caller::RuntimeGrant(Box::new(RuntimeGrantCaller {
            principal: grant.principal.clone(),
            grant,
            bearer: GrantBearer::BreakGlass,
        })),
        Caller::Internal {
            family: "fixture",
            on_behalf: Some(Box::new(api_key())),
        },
        Caller::daemon_owned(Some(&api_key()), None, None),
    ] {
        let class = caller.class();
        let sent = Arc::new(Sent::default());
        let connection = WsConnection {
            id: WsConnectionId::new(1),
            caller,
            sender: Arc::clone(&sent) as Arc<dyn WsSender>,
        };
        let handled = fixture
            .port
            .handle(&connection, "tool_call", call("first", "echo"))
            .await;
        assert!(handled.is_ok(), "{class:?}: the port answers its refusal");
        assert_eq!(
            *sent.0.lock().expect("sent frames"),
            std::slice::from_ref(&refused),
            "{class:?}"
        );
    }
    assert_eq!(fixture.probe.take(), Vec::<Value>::new());
}

#[tokio::test]
async fn a_second_frame_waits_and_a_started_tool_finishes_without_its_socket() {
    let mut fixture = Fixture::new();
    let mut socket = fixture.open(api_key()).await;
    socket.send(call("first", "held")).await;
    fixture.event("started").await;
    socket.send(call("second", "echo")).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        fixture.probe.take(),
        Vec::<Value>::new(),
        "the second frame ran beside the first"
    );
    fixture.probe.release.notify_one();
    fixture.event("finished").await;
    assert_eq!(
        read(&mut socket.client).await,
        answer("first", json!({"held": true}))
    );
    assert_eq!(
        read(&mut socket.client).await,
        answer("second", json!({"echo": null}))
    );

    // The connection is dropped in the middle of a call, as it is when its credential ends.
    // The started tool finishes, and the frame queued behind it never runs.
    fixture.probe.take();
    socket.send(call("third", "held")).await;
    fixture.event("started").await;
    socket.send(call("fourth", "echo")).await;
    socket.driver.abort();
    let dropped = within(&mut socket.driver, "the connection is dropped").await;
    assert!(dropped.expect_err("an aborted connection").is_cancelled());
    fixture.probe.release.notify_one();
    fixture.event("finished").await;
    within(
        async {
            // The dropped socket's registry held the only other reference to the port.
            while Arc::strong_count(&fixture.port) > 1 {
                tokio::task::yield_now().await;
            }
        },
        "nothing of the socket stays behind",
    )
    .await;
    assert_eq!(
        fixture.probe.take(),
        Vec::<Value>::new(),
        "a dropped connection started another call"
    );
}
