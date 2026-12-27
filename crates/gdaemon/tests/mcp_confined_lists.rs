//! Confined browsers read the two MCP tool lists on the no-worker mount.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{Method, Request, Response, StatusCode};
use gobby_core::admission::{AgentClaims, InternalCall, InternalCallError, OutboundRequest};
use gobby_core::family::{BackendStatus, ConfigEpoch, Extensions};
use gobby_core::mcp::{ToolContext, ToolDefinition, ToolFamily, ToolRegistry, ToolServer};
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::admission::agent::AuthorityUnavailable;
use gobby_daemon::front_door::admission::browser::{BrowserTesting, CapabilityLiveness};
use gobby_daemon::front_door::auth::AuthState;
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::mcp::confined_lists::{ExternalServer, ExternalToolSource, ExternalTools};
use gobby_daemon::mcp::dispatch::{
    CallContext, CanonicalCall, PolicyError, PolicyOutcome, PreDispatch,
};
use gobby_daemon::mcp::intercept::NativeTools;
use gobby_daemon::mcp::routing::{Backend, BackendTable, ToolKey};
use gobby_daemon::mcp::runtime::NativeRuntime;
use gobby_daemon::mcp::surface::GatewayMount;
use gobby_daemon::serve::browser_testing_for;
use gobby_daemon::startup::StartForm;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::common::rest_fixture::{AGENT_MACHINE, AGENT_SESSION, Hub, OTHER_PROJECT};
use crate::mcp_intercept::{CALLER_PROJECT, FixtureSessions, api_key_owner};
use crate::mcp_runtime::{ContextHandles, no_node_name};

const INTERNAL: &str = "fixture-internal";
const MEASURED: &str = "measured";
const UNMEASURED: &str = "unmeasured";
const OTHER_SESSION: &str = "fixture-other-owner-session";

struct InternalFamily;

impl ToolFamily for InternalFamily {
    fn server(&self) -> ToolServer {
        let tools = [MEASURED, UNMEASURED]
            .into_iter()
            .map(|name| {
                ToolDefinition::new(name, "Fixture tool.", |_: ToolContext, _: Value| async {
                    panic!("a list does not dispatch tools")
                })
            })
            .collect();
        ToolServer::new(INTERNAL, "Fixture internal server.", tools)
    }
}

struct ListPolicy;

impl PreDispatch for ListPolicy {
    fn deadline(&self) -> Duration {
        Duration::from_secs(1)
    }

    fn before<'a>(
        &'a self,
        _: &'a CallContext,
        _: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<PolicyOutcome, PolicyError>> {
        Box::pin(async { panic!("a list does not run the call policy") })
    }
}

struct Live;

impl CapabilityLiveness for Live {
    fn try_is_live<'a>(
        &'a self,
        _: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async { Ok(true) })
    }
}

struct NoBackend;

impl InternalCall for NoBackend {
    fn forward<'a>(
        &'a self,
        _: &'a Parts,
        _: OutboundRequest,
    ) -> BoxFut<'a, Result<Response<Body>, InternalCallError>> {
        Box::pin(async { Err(InternalCallError::Unavailable) })
    }
}

struct Fixture {
    door: FrontDoor,
    cookie: String,
    _status: watch::Sender<BackendStatus>,
}

impl Fixture {
    async fn new(hub: &Hub, external: Option<Arc<dyn ExternalToolSource>>) -> Self {
        let registry = ToolRegistry::new(vec![Box::new(InternalFamily)]).expect("registry");
        let table = BackendTable::new(
            [MEASURED, UNMEASURED].map(|name| (ToolKey::new(INTERNAL, name), Backend::Native)),
            Some(Arc::new(ListPolicy)),
        )
        .expect("Native table");
        let mut extensions = Extensions::new();
        extensions.insert(Arc::new(NoBackend) as Arc<dyn InternalCall>);
        extensions.insert(NativeTools::new(registry, table, Arc::new(FixtureSessions)));
        if let Some(external) = external {
            extensions.insert(ExternalTools(external));
        }
        let (status, receiver) = watch::channel(BackendStatus::Starting { pid: 100 });
        let mut handles = ContextHandles::new(Some(receiver), ConfigEpoch::unpublished());
        handles.serve_pool = Some(Arc::clone(&hub.pool));
        let mount = GatewayMount::Native;
        let context = handles.install(extensions, mount, no_node_name()).await;
        let runtime = context
            .extension::<NativeRuntime>()
            .expect("Native runtime");
        let sessions = runtime.sessions().expect("Native sessions");
        assert!(
            sessions
                .admit(
                    OTHER_SESSION,
                    api_key_owner("other-key"),
                    &sessions.snapshot()
                )
                .is_some()
        );

        let browser_testing = browser_testing_for(StartForm::NoWorker, Arc::new(Live));
        let BrowserTesting::Native { registry, .. } = &browser_testing else {
            panic!("the no-worker form owns class B")
        };
        let cookie = format!(
            "gobby_session={}",
            registry.mint(
                "fixture-user",
                &AgentClaims {
                    kind: "agent_run".into(),
                    session_id: AGENT_SESSION.into(),
                    project_id: CALLER_PROJECT.into(),
                    machine_id: AGENT_MACHINE.into(),
                    agent_run_id: Some("fixture-run".into()),
                    managed_execution_id: None,
                    iat: 0,
                    exp: i64::MAX,
                }
            )
        );
        let auth = AuthState::new("fixture-boot-secret".into(), None, Default::default())
            .expect("auth state");
        let state = FrontDoorState {
            client: gobby_daemon::front_door::proxy::client_for(StartForm::NoWorker),
            context: Arc::new(context),
            browser_testing,
            ..FrontDoorState::new(
                "127.0.0.1:1".parse().unwrap(),
                BackendState::Down,
                Arc::new(auth),
            )
        };
        let routes = RouteTable::new(&mount.families(FAMILIES), &BTreeMap::new(), &state);
        Self {
            door: FrontDoor::new(state, routes),
            cookie,
            _status: status,
        }
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        session: Option<&str>,
    ) -> (StatusCode, Vec<u8>) {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "127.0.0.1:60887")
            .header("cookie", &self.cookie);
        if let Some(session) = session {
            request = request.header("mcp-session-id", session);
        }
        let response = self
            .door
            .handle(
                request.body(Body::empty()).expect("request"),
                "127.0.0.1:4000".parse().unwrap(),
                false,
            )
            .await;
        let status = response.status();
        let body = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        (status, body.to_vec())
    }

    async fn get(&self, path: &str, expected: StatusCode) -> Value {
        let (status, body) = self.request(Method::GET, path, None).await;
        assert_eq!(
            status,
            expected,
            "GET {path}: {}",
            String::from_utf8_lossy(&body)
        );
        serde_json::from_slice(&body).expect("JSON answer")
    }
}

fn tool_names(tools: &Value) -> Vec<&str> {
    tools
        .as_array()
        .expect("tool list")
        .iter()
        .map(|tool| tool["name"].as_str().expect("tool name"))
        .collect()
}

#[test]
fn both_lists_serve_global_internal_tools_without_a_backend() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub, None).await;
        let all = fixture.get("/api/mcp/tools", StatusCode::OK).await;
        assert_eq!(all["success"], true);
        assert_eq!(all["tools"].as_object().expect("servers").len(), 1);
        assert_eq!(tool_names(&all["tools"][INTERNAL]), [MEASURED, UNMEASURED]);
        let server = fixture
            .get("/api/mcp/fixture-internal/tools", StatusCode::OK)
            .await;
        assert_eq!(server["success"], true);
        assert_eq!(server["tool_count"], 2);
        assert_eq!(tool_names(&server["tools"]), [MEASURED, UNMEASURED]);
    });
}

#[test]
fn the_list_uses_the_claimed_project_for_metrics_and_fills_missing_metrics() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let client = hub.pool.get().await.expect("run database client");
        client
            .execute(
                "INSERT INTO tool_metrics (id, project_id, server_name, tool_name, call_count,
                 success_count, failure_count, total_latency_ms, avg_latency_ms)
             VALUES (gen_random_uuid(), $1::text::uuid, $3, $4, 4, 3, 1, 50, 12.5),
                    (gen_random_uuid(), $2::text::uuid, $3, $4, 8, 8, 0, 200, 25)",
                &[&CALLER_PROJECT, &OTHER_PROJECT, &INTERNAL, &MEASURED],
            )
            .await
            .expect("seed project-specific metrics");
        drop(client);

        let fixture = Fixture::new(&hub, None).await;
        let all = fixture
            .get("/api/mcp/tools?include_metrics=true", StatusCode::OK)
            .await;
        let tools = &all["tools"][INTERNAL];
        assert_eq!(tool_names(tools), [MEASURED, UNMEASURED]);
        for (tool, count, rate, latency) in [
            (&tools[0], json!(4), json!(0.75), json!(12.5)),
            (&tools[1], json!(0), Value::Null, Value::Null),
        ] {
            let tool = tool.as_object().expect("tool object");
            assert_eq!(tool.get("call_count"), Some(&count));
            assert_eq!(tool.get("success_rate"), Some(&rate));
            assert_eq!(tool.get("avg_latency_ms"), Some(&latency));
        }
    });
}

struct ExternalRows(Vec<ExternalServer>);

impl ExternalToolSource for ExternalRows {
    fn rows(&self) -> BoxFut<'_, anyhow::Result<Vec<ExternalServer>>> {
        Box::pin(async { Ok(self.0.clone()) })
    }
}

fn external(name: &str, project: Option<&str>, enabled: bool, tool: &str) -> ExternalServer {
    ExternalServer {
        name: name.to_owned(),
        project_id: project.map(str::to_owned),
        enabled,
        tools: vec![json!({"name": tool, "brief": "External fixture."})],
    }
}

#[test]
fn external_rows_obey_the_same_project_scope_name_precedence_and_enabled_state() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let source = ExternalRows(vec![
            external("shared", Some(CALLER_PROJECT), true, "own-shadow"),
            external("only-own", Some(CALLER_PROJECT), true, "own-tool"),
            external("only-foreign", Some(OTHER_PROJECT), true, "foreign-tool"),
            external("shared", Some(OTHER_PROJECT), true, "foreign-shadow"),
            external("shared", None, true, "global-shadow"),
            external("only-global", None, true, "global-tool"),
            external("disabled-own", None, true, "global-enabled"),
            external("disabled-own", Some(CALLER_PROJECT), false, "disabled-tool"),
        ]);
        let fixture = Fixture::new(&hub, Some(Arc::new(source))).await;

        for (path, shared, has_own) in [
            ("/api/mcp/tools", "own-shadow", true),
            ("/api/mcp/tools?scope=global", "global-shadow", false),
        ] {
            let answer = fixture.get(path, StatusCode::OK).await;
            let servers = answer["tools"].as_object().expect("servers");
            assert_eq!(servers.len(), if has_own { 5 } else { 4 }, "{path}");
            assert_eq!(tool_names(&servers["shared"]), [shared], "{path}");
            assert_eq!(
                tool_names(&servers["only-global"]),
                ["global-tool"],
                "{path}"
            );
            assert_eq!(
                tool_names(&servers["disabled-own"]),
                ["global-enabled"],
                "{path}"
            );
            assert_eq!(
                servers.get("only-own").map(tool_names),
                has_own.then(|| vec!["own-tool"]),
                "{path}"
            );
            assert!(!servers.contains_key("only-foreign"), "{path}");
        }

        for (path, names) in [
            ("/api/mcp/shared/tools", &["own-shadow"][..]),
            ("/api/mcp/shared/tools?scope=global", &["global-shadow"][..]),
            ("/api/mcp/only-own/tools", &["own-tool"][..]),
            ("/api/mcp/only-global/tools", &["global-tool"][..]),
            ("/api/mcp/disabled-own/tools", &[][..]),
        ] {
            let answer = fixture.get(path, StatusCode::OK).await;
            assert_eq!(answer["success"], true, "{path}");
            assert_eq!(tool_names(&answer["tools"]), names, "{path}");
            assert_eq!(answer["tool_count"], names.len(), "{path}");
        }
        let disabled = fixture
            .get("/api/mcp/tools?server_filter=disabled-own", StatusCode::OK)
            .await;
        assert_eq!(disabled["tools"], json!({"disabled-own": []}));

        for path in [
            "/api/mcp/only-foreign/tools",
            "/api/mcp/absent/tools",
            "/api/mcp/only-own/tools?scope=global",
        ] {
            fixture.get(path, StatusCode::NOT_FOUND).await;
        }
        for path in ["/api/mcp/tools", "/api/mcp/shared/tools"] {
            fixture
                .get(
                    &format!("{path}?project_id={OTHER_PROJECT}"),
                    StatusCode::FORBIDDEN,
                )
                .await;
        }
    });
}

#[test]
fn the_tool_lists_create_no_other_confined_admission() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub, None).await;
        for path in ["/api/mcp/tools", "/api/mcp/fixture-internal/tools"] {
            let (status, body) = fixture.request(Method::HEAD, path, None).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "HEAD {path}");
            assert_eq!(
                serde_json::from_slice::<Value>(&body).expect("not-found response"),
                json!({"detail": "Not Found"}),
                "HEAD {path}"
            );
        }
        for (method, path, session) in [
            (Method::GET, "/mcp", Some(OTHER_SESSION)),
            (Method::GET, "/mcp", None),
            (Method::POST, "/mcp", None),
            (Method::DELETE, "/mcp", None),
            (Method::POST, "/api/mcp/tools/call", None),
            (Method::POST, "/api/mcp/tools/schema", None),
            (Method::POST, "/api/mcp/tools/cancel", None),
            (
                Method::POST,
                "/api/mcp/fixture-internal/tools/measured",
                None,
            ),
        ] {
            let (status, body) = fixture.request(method.clone(), path, session).await;
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "{method} {path}: {}",
                String::from_utf8_lossy(&body)
            );
            if matches!(
                path,
                "/api/mcp/tools/call" | "/api/mcp/fixture-internal/tools/measured"
            ) {
                assert_eq!(
                    body.as_slice(),
                    br#"{"error":"Request rejected","code":"browser_authority_refused"}"#,
                    "{method} {path}"
                );
            }
        }
    });
}
