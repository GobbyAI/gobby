//! Per-tool comparisons. The endpoint supplies the client answer and the registry
//! supplies a shadow result for tools explicitly marked read-only that declare no effect
//! (`nested_callable`), so a shadow never repeats one.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::http::Response;
use axum::http::request::Parts;
use gobby_core::mcp::ToolContext;
use gobby_core::route_family::BoxFut;
use gobby_core::tool_results::envelope::ResultForm;
use serde_json::{Map, Value, json};
use tokio::time::Instant;

use crate::front_door::compare::{CompareLog, Outcome, Record};

use super::authority::{AuthorizedScope, DispatchedPair};
use super::call_tool::text_param;
use super::compat_client::{CompatError, ListReq, SchemaReq};
use super::completion::{self, CompletionInput, Finish};
use super::discovery;
use super::dispatch::{CallContext, CanonicalCall, PostDispatch};
use super::intercept::{self, Call, Invoked, NativeTools};
use super::preflight::Served;
use super::proxy_backend::{self, McpAnswer, McpLeg, Proxied, ProxyBackend, RestAnswer, RestLeg};
use super::routing::Backend;
use super::session::ProbeOutcome;

const MCP_CALL: Ledger = Ledger::new("POST", "/mcp", "MCP HTTP gobby:call_tool");
const MCP_SCHEMA: Ledger = Ledger::new("POST", "/mcp", "MCP HTTP gobby:get_tool_schema");
const MCP_LIST: Ledger = Ledger::new("POST", "/mcp", "MCP HTTP gobby:list_tools");
const REST_CALL: Ledger = Ledger::new(
    "POST",
    "/api/mcp/tools/call",
    "HTTP POST /api/mcp/tools/call",
);
const REST_PER_TOOL: Ledger = Ledger::new(
    "POST",
    "/api/mcp/{server_name}/tools/{tool_name}",
    "HTTP POST /api/mcp/{server_name}/tools/{tool_name}",
);
pub(super) const REST_SCHEMA: Ledger = Ledger::new(
    "POST",
    "/api/mcp/tools/schema",
    "HTTP POST /api/mcp/tools/schema",
);
pub(super) const REST_LIST: Ledger =
    Ledger::new("GET", "/api/mcp/tools", "HTTP GET /api/mcp/tools");
pub(super) const REST_LIST_SERVER: Ledger = Ledger::new(
    "GET",
    "/api/mcp/{server_name}/tools",
    "HTTP GET /api/mcp/{server_name}/tools",
);

/// The method, path and ledger row of the surface that initiated a comparison.
pub struct Ledger {
    method: &'static str,
    path: &'static str,
    key: &'static str,
}

impl Ledger {
    pub const fn new(method: &'static str, path: &'static str, key: &'static str) -> Self {
        Self { method, path, key }
    }
}

/// Test-table binding for per-tool Compare. The compiled table has no Compare entries.
#[derive(Clone)]
pub struct CompareBackend {
    log: Arc<CompareLog>,
}

impl CompareBackend {
    pub fn new(log: Arc<CompareLog>) -> Self {
        Self { log }
    }

    /// Runs `compare` off the reply path, on a blocking task: a comparison ends in a write
    /// to the ledger file, and the caller already holds Python's answer.
    pub(super) fn detach(&self, compare: impl FnOnce(&Self) + Send + 'static) {
        let backend = self.clone();
        drop(tokio::task::spawn_blocking(move || compare(&backend)));
    }

    pub(super) async fn discovery(
        &self,
        call: &Call<'_>,
        id: &Value,
        method: &str,
        arguments: &Map<String, Value>,
    ) -> Option<Response<Body>> {
        if !matches!(method, "get_tool_schema" | "list_tools") {
            return None;
        }
        let server = text_param(arguments, "server_name")??;
        // Both lookups resolve an alias and select by its target, as Python's do; Python is
        // sent the caller's name.
        let table = call.tools.table();
        let target = table.aliases().target(&server).unwrap_or(&server);
        let tool = match method {
            "get_tool_schema" => {
                let tool = text_param(arguments, "tool_name")??;
                (table.backend(target, &tool) == Backend::Compare).then_some(Some(tool))?
            }
            _ => table
                .entries()
                .any(|(key, backend)| key.server == target && backend == Backend::Compare)
                .then_some(None)?,
        };
        let reference = text_param(arguments, "session_id")??;
        if reference.is_empty() {
            return None;
        }
        let context = call
            .tools
            .sessions()
            .resolve(call.parts, &reference, None)
            .await?;
        let ProbeOutcome::Proceed(ticket) = call.table.probe(call.parts, call.session).await else {
            return None;
        };
        let _request = call.table.request(call.session);
        let _effect = call.table.fence(&ticket).await.ok()?;
        let payload = if let Some(tool) = tool {
            let request = SchemaReq {
                server_name: server.clone(),
                tool_name: tool.clone(),
                project_id: context.project_id,
            };
            let payload = self
                .schema(call.tools, call.parts, request, &MCP_SCHEMA)
                .await
                .ok()?;
            if payload.get("success").and_then(Value::as_bool) == Some(true)
                && let Some(leases) = call.tools.leases()
            {
                leases.record(&context.session_id, &server, &tool).await;
            }
            payload
        } else {
            let request = ListReq {
                server_name: Some(server),
                session_id: Some(context.session_id),
                project_id: context.project_id,
                brief: true,
            };
            self.list(call.tools, call.parts, request, &MCP_LIST)
                .await
                .ok()?
        };
        let text = serde_json::to_string_pretty(&payload).ok()?;
        Some(intercept::sse(
            id,
            call.session,
            json!({
                "content": [{"text": text, "type": "text"}], "isError": false, "structuredContent": payload,
            }),
        ))
    }

    /// Serve Python's schema while comparing it with the registered definition, which an
    /// alias names under its target.
    pub async fn schema(
        &self,
        tools: &Arc<NativeTools>,
        inbound: &Parts,
        request: SchemaReq,
        ledger: &'static Ledger,
    ) -> Result<Value, CompatError> {
        let (server, tool) = (request.server_name.clone(), request.tool_name.clone());
        let proxy = tools.proxy().ok_or(CompatError::Unavailable)?;
        let answer = proxy.client().schema(inbound, request).await?;
        let python = answer.get("tool").cloned();
        let tools = Arc::clone(tools);
        self.detach(move |compare| {
            let server = tools.table().aliases().target(&server).unwrap_or(&server);
            let native = tools.registry().tool(server, &tool).map(discovery::schema);
            compare.record(ledger, native.as_ref(), python.as_ref());
        });
        Ok(answer)
    }

    /// Serve Python's list unchanged, comparing Compare entries by server and tool name, an
    /// alias's under its target.
    pub async fn list(
        &self,
        tools: &Arc<NativeTools>,
        inbound: &Parts,
        request: ListReq,
        ledger: &'static Ledger,
    ) -> Result<Value, CompatError> {
        let server = request.server_name.clone();
        let proxy = tools.proxy().ok_or(CompatError::Unavailable)?;
        let answer = proxy.client().list(inbound, request).await?;
        if let Some(server) = server {
            let listed = answer.get("tools").and_then(Value::as_array).cloned();
            let tools = Arc::clone(tools);
            self.detach(move |compare| {
                let server = tools.table().aliases().target(&server).unwrap_or(&server);
                compare.listed(&tools, server, listed.as_deref(), ledger);
            });
        }
        Ok(answer)
    }

    /// Compares each Compare entry of `server` by tool name against Python's `listed`
    /// entries for it, one record per entry.
    pub(super) fn listed(
        &self,
        tools: &NativeTools,
        server: &str,
        listed: Option<&[Value]>,
        ledger: &Ledger,
    ) {
        for (key, backend) in tools.table().entries() {
            if backend != Backend::Compare || server != key.server {
                continue;
            }
            let native = tools
                .registry()
                .tool(&key.server, &key.tool)
                .map(discovery::entry);
            let python = listed.and_then(|listed| {
                listed.iter().find(|item| {
                    item.get("name").and_then(Value::as_str) == Some(key.tool.as_str())
                })
            });
            self.record(ledger, native.as_ref(), python);
        }
    }

    pub(super) async fn rest(
        &self,
        tools: &Arc<NativeTools>,
        proxy: &ProxyBackend,
        leg: RestLeg<'_>,
    ) -> RestAnswer {
        let ledger = match leg.served {
            Served::RestPerTool => &REST_PER_TOOL,
            _ => &REST_CALL,
        };
        let completion = RestCompletion {
            deadline: proxy.client().call_deadline(leg.proxy.timeout),
            tools,
            decided: (!leg.proxy.undecided()).then_some(leg.proxy.call),
            intent: leg.intent,
            ledger,
        };
        proxy_backend::dispatch_rest(proxy, &completion, leg).await
    }

    pub(super) async fn mcp<E>(
        &self,
        tools: &Arc<NativeTools>,
        proxy: &ProxyBackend,
        leg: McpLeg<'_>,
        effect: E,
    ) -> Option<McpAnswer> {
        let (context, call) = (leg.proxy.context, leg.proxy.call);
        let deadline = leg.limit.map(|limit| Instant::now() + limit);
        let endpoint_deadline = proxy.client().call_deadline(leg.proxy.timeout);
        let shadow_deadline = deadline.map_or(endpoint_deadline, |end| end.min(endpoint_deadline));
        let send = proxy.call(leg.proxy);
        let reply = match deadline {
            Some(end) => tokio::time::timeout_at(end, send).await.ok()?,
            None => send.await,
        };
        if let Ok(Proxied::Dispatched(dispatched)) = &reply
            && let Some(scope) = context.authorized_scope.get()
            && scope
                .check_dispatched(&DispatchedPair {
                    session_id: dispatched.session_id.as_deref(),
                    project_id: dispatched.project_id.as_deref(),
                })
                .is_ok()
        {
            Self::shadow(
                tools,
                scope,
                call,
                leg.intent,
                &dispatched.result,
                shadow_deadline,
                &MCP_CALL,
            );
        }
        drop(effect);
        let (answer, tool_result) = self
            .finish(
                tools,
                ServedCall {
                    surface: Served::Mcp,
                    context,
                    caller: leg.caller,
                    decided: call,
                    enforce: true,
                    offload: true,
                    cli_internal: false,
                    intent: leg.intent,
                },
                reply,
            )
            .await;
        Some(
            if tool_result
                && answer.get("content").is_some_and(Value::is_array)
                && answer.get("error_code").is_none()
            {
                McpAnswer::ToolResult(proxy_backend::legacy_tool_result(answer))
            } else {
                McpAnswer::Shaped(answer)
            },
        )
    }

    fn shadow(
        tools: &Arc<NativeTools>,
        scope: &AuthorizedScope,
        call: &CanonicalCall,
        intent: Option<&str>,
        python: &Value,
        deadline: Instant,
        ledger: &'static Ledger,
    ) {
        if !tools
            .registry()
            .tool(&call.server, &call.tool)
            .is_some_and(|tool| tool.read_only() && tool.nested_callable())
        {
            return;
        }
        // The read runs under the principal a Native dispatch in this scope is given.
        let tool_context = ToolContext {
            session_id: scope.session_id().map(str::to_owned),
            project_id: scope.dispatch_project_id().map(str::to_owned),
            principal: intercept::authority_principal(scope.authority()),
            caller: Some(scope.authority().tool_caller()),
            machine_id: tools.machine().map(str::to_owned),
            intent: intent.map(str::to_owned),
            ..ToolContext::default()
        };
        let tools = Arc::clone(tools);
        let call = call.clone();
        let python = python.clone();
        // The caller owns only the endpoint's result. The read-only observation ends
        // independently at the existing call deadline and logs its own outcome.
        drop(tokio::spawn(async move {
            let Some(compare) = &tools.compare else {
                return;
            };
            let native = if Instant::now() < deadline {
                tokio::time::timeout_at(
                    deadline,
                    intercept::invoke(
                        tools.registry(),
                        &call.server,
                        &call.tool,
                        tool_context,
                        Value::Object(call.arguments),
                        None,
                    ),
                )
                .await
                .ok()
            } else {
                None
            };
            let result = native.map(|invoked| match invoked {
                Invoked::Dispatched(value) | Invoked::Panicked(value) | Invoked::Refused(value) => {
                    value
                }
            });
            // The record ends in a write to the ledger file, so it runs on the blocking pool.
            compare.detach(move |compare| compare.record(ledger, result.as_ref(), Some(&python)));
        }));
    }

    async fn finish(
        &self,
        tools: &NativeTools,
        call: ServedCall<'_>,
        reply: Result<Proxied, CompatError>,
    ) -> (Value, bool) {
        let dispatched = match reply {
            Ok(Proxied::Dispatched(dispatched)) => dispatched,
            Ok(Proxied::Answered(answer)) => return (answer, false),
            Err(error) => return (proxy_backend::error_answer(call.decided, &error), false),
        };
        let finish = Finish {
            served: call.surface,
            context: call.context,
            caller: call.caller,
            fin: &dispatched.fin,
            dispatched_pair: DispatchedPair {
                session_id: dispatched.session_id.as_deref(),
                project_id: dispatched.project_id.as_deref(),
            },
            enforce: call.enforce,
            offload: call.offload,
            cli_internal: call.cli_internal,
            intent: call.intent,
            form: if dispatched.tool_result {
                ResultForm::CallToolResult
            } else {
                ResultForm::Plain
            },
        };
        let answer = completion::finish(&**tools.post_dispatch(), finish, dispatched.result).await;
        (answer, dispatched.tool_result)
    }

    /// Writes one comparison of the `native` answer with Python's under `ledger`.
    pub(super) fn record(&self, ledger: &Ledger, native: Option<&Value>, python: Option<&Value>) {
        let (outcome, detail) = match (native, python) {
            (None, _) => (Outcome::NativeError, Some("native result unavailable")),
            (_, None) => (Outcome::Diff, Some("endpoint entry missing")),
            (Some(native), Some(python)) if native == python => (Outcome::Match, None),
            _ => (Outcome::Diff, Some("result differs")),
        };
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| {
                i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
            });
        self.log.append(&Record {
            ts,
            family: "mcp".to_owned(),
            method: ledger.method.to_owned(),
            path: ledger.path.to_owned(),
            outcome,
            native_status: None,
            proxied_status: None,
            detail: detail.map(str::to_owned),
            waiver: None,
            ledger_key: Some(ledger.key.to_owned()),
        });
    }
}

struct ServedCall<'a> {
    surface: Served,
    context: &'a CallContext,
    caller: &'a CanonicalCall,
    decided: &'a CanonicalCall,
    enforce: bool,
    offload: bool,
    cli_internal: bool,
    intent: Option<&'a str>,
}

struct RestCompletion<'a> {
    deadline: Instant,
    tools: &'a Arc<NativeTools>,
    /// The call as the policy pass decided it. `None` when no pass ran: Python resolved the
    /// call, so the read is compared as the endpoint ran it.
    decided: Option<&'a CanonicalCall>,
    intent: Option<&'a str>,
    ledger: &'static Ledger,
}

impl PostDispatch for RestCompletion<'_> {
    fn after<'a>(
        &'a self,
        context: &'a CallContext,
        call: &'a CanonicalCall,
        result: &'a Value,
    ) -> BoxFut<'a, ()> {
        self.tools.post_dispatch().after(context, call, result)
    }

    fn complete<'a>(&'a self, input: CompletionInput<'a>) -> BoxFut<'a, Value> {
        Box::pin(async move {
            let call = self.decided.unwrap_or(input.fin);
            // Python may have resolved an undecided call to a tool that is not compared.
            if self.tools.table().backend(&call.server, &call.tool) == Backend::Compare
                && input.scope.check_dispatched(&input.dispatched_pair).is_ok()
            {
                CompareBackend::shadow(
                    self.tools,
                    input.scope,
                    call,
                    self.intent,
                    &input.result,
                    self.deadline,
                    self.ledger,
                );
            }
            self.tools.post_dispatch().complete(input).await
        })
    }
}
