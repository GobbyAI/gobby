//! `gdaemon-mcp-fixture`: the stdio MCP server the `mcp_client` tests drive.
//!
//! `GDAEMON_MCP_FIXTURE_DIR` names a per-test record directory:
//! - `launches` gains a line at every start;
//! - `fail_launches`, when present, holds N: a start whose launch count is at most N exits 1
//!   before serving, so a connect fails;
//! - `calls` gains the tool name on every `tools/call`, at receipt;
//! - `cancelled` gains a line when a `sleep` call receives `notifications/cancelled`.
//!
//! Tools: `echo`, `whoami` (pid, ppid and `GOBBY_HOME`), `getenv`, `sleep` and
//! `invisible_error`. Resource: `fixture://hello`.

use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorCode,
    Implementation, InitializeResult, ListResourcesResult, ListToolsResult, PaginatedRequestParams,
    ProtocolVersion, ReadResourceRequestParams, ReadResourceResponse, ReadResourceResult,
    ResourcesCapability, ServerCapabilities, ServerConfig, ToolsCapability,
};
use rmcp::service::RequestContext;
use rmcp::transport::async_rw::AsyncRwTransport;
use rmcp::transport::io::stdio;
use rmcp::{ErrorData, RoleServer, ServerHandler, serve_server};
use serde_json::{Map, Value, json};

/// The JSON-RPC code `invisible_error` answers with.
const INVISIBLE_RPC_CODE: i32 = -32010;

fn main() -> ExitCode {
    let dir = std::env::var_os("GDAEMON_MCP_FIXTURE_DIR").map(PathBuf::from);
    if let Some(dir) = &dir {
        let launches = append_line(dir, "launches", "launch");
        if launches <= fail_launches(dir) {
            return ExitCode::FAILURE;
        }
    }
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("gdaemon-mcp-fixture: {error}");
            return ExitCode::FAILURE;
        }
    };
    let served = runtime.block_on(async {
        let (read, write) = stdio();
        let transport = AsyncRwTransport::<RoleServer, _, _>::new_server(read, write);
        let service = serve_server(Fixture { dir }, transport).await?;
        service.waiting().await?;
        anyhow::Ok(())
    });
    match served {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("gdaemon-mcp-fixture: {error:#}");
            ExitCode::FAILURE
        }
    }
}

/// Appends `line` to `dir/name` and answers the file's line count after the append.
fn append_line(dir: &Path, name: &str, line: &str) -> usize {
    let path = dir.join(name);
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(file, "{line}");
    }
    fs::read_to_string(&path)
        .map(|text| text.lines().count())
        .unwrap_or_default()
}

fn fail_launches(dir: &Path) -> usize {
    fs::read_to_string(dir.join("fail_launches"))
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or_default()
}

#[derive(Clone)]
struct Fixture {
    dir: Option<PathBuf>,
}

impl Fixture {
    fn record(&self, name: &str, line: &str) {
        if let Some(dir) = &self.dir {
            append_line(dir, name, line);
        }
    }
}

fn text_result(text: impl Into<String>) -> CallToolResponse {
    CallToolResponse::from(CallToolResult::success(vec![ContentBlock::text(text)]))
}

fn string_argument(arguments: &Map<String, Value>, key: &str) -> String {
    arguments
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn tool(name: &str, description: &str) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": {"type": "object"},
    })
}

impl ServerHandler for Fixture {
    fn get_info(&self) -> ServerConfig {
        let mut capabilities = ServerCapabilities::default();
        capabilities.tools = Some(ToolsCapability::default());
        capabilities.resources = Some(ResourcesCapability::default());
        InitializeResult::new(capabilities)
            .with_protocol_version(ProtocolVersion::V_2025_11_25)
            .with_server_info(Implementation::new("gdaemon-mcp-fixture", "0.0.0"))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let tools = json!({
            "tools": [
                tool("echo", "Answers its `text` argument."),
                tool("whoami", "Answers pid, ppid and GOBBY_HOME as JSON text."),
                tool("getenv", "Answers the value of the variable named by `name`."),
                tool("sleep", "Waits `ms` milliseconds, recording a cancel it receives."),
                tool("invisible_error", "Answers a JSON-RPC error carrying invisible Unicode."),
            ]
        });
        serde_json::from_value(tools)
            .map_err(|error| ErrorData::internal_error(error.to_string(), None))
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        let resources = json!({"resources": [{"uri": "fixture://hello", "name": "hello"}]});
        serde_json::from_value(resources)
            .map_err(|error| ErrorData::internal_error(error.to_string(), None))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        if request.uri != "fixture://hello" {
            return Err(ErrorData::resource_not_found(request.uri.clone(), None));
        }
        let contents = json!({"contents": [{"uri": "fixture://hello", "text": "hello"}]});
        serde_json::from_value::<ReadResourceResult>(contents)
            .map(ReadResourceResponse::from)
            .map_err(|error| ErrorData::internal_error(error.to_string(), None))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let name = request.name.into_owned();
        self.record("calls", &name);
        let arguments = request.arguments.unwrap_or_default();
        match name.as_str() {
            "echo" => Ok(text_result(string_argument(&arguments, "text"))),
            "whoami" => {
                let identity = json!({
                    "pid": std::process::id(),
                    "ppid": parent_pid(),
                    "gobby_home": std::env::var("GOBBY_HOME").ok(),
                });
                Ok(text_result(identity.to_string()))
            }
            "getenv" => {
                let value = std::env::var(string_argument(&arguments, "name")).ok();
                Ok(text_result(json!({ "value": value }).to_string()))
            }
            "sleep" => {
                let ms = arguments
                    .get("ms")
                    .and_then(Value::as_u64)
                    .unwrap_or_default();
                tokio::select! {
                    () = tokio::time::sleep(Duration::from_millis(ms)) => Ok(text_result("slept")),
                    () = context.ct.cancelled() => {
                        self.record("cancelled", "sleep");
                        Err(ErrorData::internal_error("cancelled", None))
                    }
                }
            }
            "invisible_error" => Err(ErrorData::new(
                ErrorCode(INVISIBLE_RPC_CODE),
                "bad\u{200b}thing\u{2060}",
                Some(json!({"detail\u{200b}": "x\u{feff}y", "plain": 1})),
            )),
            other => Err(ErrorData::invalid_params(
                format!("unknown tool {other}"),
                None,
            )),
        }
    }
}

#[cfg(unix)]
fn parent_pid() -> Option<u32> {
    Some(std::os::unix::process::parent_id())
}

#[cfg(not(unix))]
fn parent_pid() -> Option<u32> {
    None
}
