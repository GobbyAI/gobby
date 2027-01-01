//! The WebSocket message `tool_call`: one tool call of an admitted operator through the
//! shared call entry. Nothing registers this port while Python serves the message.

use std::sync::Arc;

use axum::http::Request;
use gobby_core::family::FamilyContext;
use gobby_core::family::websocket::{
    WsClaim, WsClaimPort, WsConnection, WsFamilyPorts, WsFrame, WsHandlerError, WsSchedule,
};
use gobby_core::project::GLOBAL_PROJECT_ID;
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};

use super::authority::{AuthorizedScope, EffectAuthority};
use super::call_tool::{python_str, truthy};
use super::cancel::{CallEntry, RestEntryCall};
use super::dispatch::{CallContext, CanonicalCall};
use super::preflight::Served;
use super::rest::NoUpstream;
use super::routing::Backend;
use super::runtime::NativeRuntime;
use crate::websocket::BROWSER_REFUSED;

/// Python's answer to a frame without its three string fields.
const FIELDS: &str = "Missing or invalid required fields: request_id, mcp, tool (must be strings)";

/// The answer to a call this port cannot run. It names no detail of the failure.
const FAILED: &str = "Tool call failed";

/// Serves `tool_call` frames through a [`CallEntry`].
pub struct ToolCallWs {
    entry: CallEntry,
}

impl ToolCallWs {
    pub(super) fn ports(ctx: &FamilyContext) -> WsFamilyPorts {
        WsFamilyPorts {
            claims: Self::from_context(ctx).map(|port| Arc::new(port) as Arc<dyn WsClaimPort>),
            ..Default::default()
        }
    }

    fn from_context(ctx: &FamilyContext) -> Option<Self> {
        let runtime = ctx.extension::<NativeRuntime>()?;
        let tools = runtime.tools()?;
        tools.external()?;
        let mut entry = CallEntry::new(
            Arc::clone(tools),
            Arc::clone(runtime.cancel()?),
            Arc::new(NoUpstream),
        );
        if let Some(pool) = &runtime.metrics_pool {
            entry = entry.with_metrics_pool(Arc::clone(pool));
        }
        Some(Self::new(entry))
    }

    /// Serves frames through `entry`.
    pub fn new(entry: CallEntry) -> Self {
        Self { entry }
    }

    /// The answer to `frame`, called with `authority` in the global project and no session.
    async fn answer(&self, authority: EffectAuthority, mut frame: Value) -> Value {
        let (Some(request_id), Some(server), Some(tool)) = (
            frame["request_id"].as_str().map(str::to_owned),
            frame["mcp"].as_str().map(str::to_owned),
            frame["tool"].as_str().map(str::to_owned),
        ) else {
            return error(FIELDS, frame.get("request_id"));
        };
        let failed = || error(FAILED, Some(&Value::from(request_id.as_str())));

        let tools = self.entry.tools();
        if tools.external_for(&server).is_none()
            && tools.table().backend(&server, &tool) != Backend::Native
        {
            // Only without another backend is a server no native tool names known to be absent.
            let absent =
                tools.proxy().is_none() && tools.registry().tools(&server).next().is_none();
            if !absent {
                return failed();
            }
            return result(
                &request_id,
                json!({
                    "success": false,
                    "error": format!(
                        "Server '{server}' not found in project scope {GLOBAL_PROJECT_ID}"
                    ),
                    "error_code": "SERVER_NOT_FOUND",
                    "server_name": server,
                    "tool_name": tool,
                }),
            );
        }
        let arguments = match frame.get_mut("args").map(Value::take) {
            None => Map::new(),
            Some(Value::Object(arguments)) => arguments,
            Some(_) => return failed(),
        };

        let global = || Some(GLOBAL_PROJECT_ID.to_owned());
        let context = CallContext::new(String::new(), global()).with_authority(authority.clone());
        // A context built here has no scope before this one write.
        let _ =
            context
                .authorized_scope
                .set(AuthorizedScope::new(authority, None, global(), global()));
        // The socket keeps no verified credential, so the call carries no dispatch authority.
        let (inbound, ()) = Request::new(()).into_parts();
        let answer = self
            .entry
            .call_rest(RestEntryCall {
                inbound: &inbound,
                scope: None,
                call_id: None,
                context,
                served: Served::Socket,
                pass_runs: false,
                offload: false,
                cli_internal: false,
                intent: None,
                timeout: None,
                body: &Value::Null,
                call: CanonicalCall {
                    server: server.clone(),
                    tool,
                    arguments,
                },
                caller_server: server,
            })
            .await;
        result(&request_id, answer.result)
    }
}

impl WsClaimPort for ToolCallWs {
    fn claims(&self) -> &'static [WsClaim] {
        &[WsClaim {
            message_type: "tool_call",
            schedule: |_| WsSchedule::OnLoop,
        }]
    }

    fn handle<'a>(
        &'a self,
        connection: &'a WsConnection,
        _message_type: &'static str,
        frame: Value,
    ) -> BoxFut<'a, Result<(), WsHandlerError>> {
        Box::pin(async move {
            let reply = match EffectAuthority::from_socket(connection) {
                Some(authority) => self.answer(authority, frame).await.to_string(),
                None => BROWSER_REFUSED.to_owned(),
            };
            connection
                .sender
                .send(WsFrame::Text(reply))
                .await
                .map_err(|_| WsHandlerError)
        })
    }
}

fn result(request_id: &str, result: Value) -> Value {
    json!({"type": "tool_result", "request_id": request_id, "result": result})
}

/// Python's error envelope: a `request_id` it holds true, as `str()` writes it.
fn error(message: &str, request_id: Option<&Value>) -> Value {
    let mut frame = json!({"type": "error", "code": "ERROR", "message": message});
    if let Some(id) = request_id
        && truthy(request_id)
    {
        frame["request_id"] = json!(python_str(id));
    }
    frame
}
