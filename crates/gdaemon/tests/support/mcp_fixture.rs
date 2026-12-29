//! `gdaemon-mcp-fixture`: the stdio MCP server the `mcp_client` tests drive.
//!
//! `GDAEMON_MCP_FIXTURE_DIR` names a per-test record directory:
//! - `launches` gains a line at every start;
//! - `fail_launches`, when present, holds N: a start whose launch count is at most N exits 1
//!   before serving, so a connect fails;
//! - `tools.json`, when present, is the array `tools/list` answers instead of the list below;
//! - `calls` gains the tool name on every `tools/call`, at receipt;
//! - `cancelled` gains a line when a `sleep` call receives `notifications/cancelled`;
//! - `pids` gains the server's pid and its grandchild's when `spawn_grandchild` runs.
//!
//! Tools: `echo`, `whoami` (pid, ppid and `GOBBY_HOME`), `getenv`, `sleep`, `invisible_error`,
//! `spawn_grandchild` (starts a lingering process in the server's group) and `stderr` (writes its
//! `text` argument to stderr). Resource: `fixture://hello`.
//!
//! With `GDAEMON_MCP_FIXTURE_META` set, `echo` also names that server, version 1.0.0, in its
//! result's `_meta`, as the recorder's scripted server does. With `GDAEMON_MCP_FIXTURE_LEGACY`
//! set, the server does not know `server/discover`. `handshake` in the record directory gains
//! `discover` and `initialized` as they arrive.
//!
//! Two other command lines serve the supervision tests. `--linger [<dir>]` is the grandchild: it
//! lives until it is signalled, `<dir>` is removed or [`LINGER_CAP`] passes, so a test that fails
//! leaves no process behind without signalling one it cannot prove it owns. `--own-pool <dir> <mode> [<text>]` is the owner harness: it holds a
//! [`Pool`] with the default policy, connects to this binary as a server recording into `<dir>`,
//! calls `spawn_grandchild`, then acts by `<mode>` and appends the mode to `<dir>/ready`:
//! - `hold` holds the pool until the harness is killed;
//! - `disconnect` disconnects the server, then holds;
//! - `idle` holds a pool whose idle timeout closes the connection;
//! - `stderr` calls `stderr` with `<text>`, shuts the pool down and exits.
//!
//! The watchdog dispatch runs first, so this binary can host the private child watchdog.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::Duration;

use gobby_daemon::mcp_client::{
    McpOp, McpReply, McpRequest, Pool, PoolConfig, ServerSpec, Transport,
};

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, DiscoverResult,
    ErrorCode, Implementation, InitializeResult, ListResourcesResult, ListToolsResult, MetaObject,
    PaginatedRequestParams, ProtocolVersion, ReadResourceRequestParams, ReadResourceResponse,
    ReadResourceResult, ResourcesCapability, ServerCapabilities, ServerConfig, ToolsCapability,
};
use rmcp::service::{NotificationContext, RequestContext};
use rmcp::transport::async_rw::AsyncRwTransport;
use rmcp::transport::io::stdio;
use rmcp::{ErrorData, RoleServer, ServerHandler, serve_server};
use serde_json::{Map, Value, json};

/// The JSON-RPC code `invisible_error` answers with.
const INVISIBLE_RPC_CODE: i32 = -32010;

/// How long the `idle` owner's connection stays open with no request.
const OWNER_IDLE_TIMEOUT: Duration = Duration::from_millis(300);

/// The longest a `--linger` grandchild lives.
const LINGER_CAP: Duration = Duration::from_secs(120);

fn main() -> ExitCode {
    if let Some(code) = gobby_core::child::dispatch_watchdog() {
        std::process::exit(code);
    }
    let mut args = std::env::args_os().skip(1);
    match args.next().as_deref().and_then(std::ffi::OsStr::to_str) {
        Some("--linger") => linger(args.next().map(PathBuf::from).as_deref()),
        Some("--own-pool") => {
            let dir = args.next().map(PathBuf::from);
            let mode = args.next().and_then(|mode| mode.into_string().ok());
            let text = args.next().and_then(|text| text.into_string().ok());
            match (dir, mode) {
                (Some(dir), Some(mode)) => own_pool(&dir, &mode, text.unwrap_or_default()),
                _ => ExitCode::FAILURE,
            }
        }
        _ => serve(),
    }
}

fn linger(dir: Option<&Path>) -> ExitCode {
    let started = std::time::Instant::now();
    while started.elapsed() < LINGER_CAP && dir.is_none_or(Path::exists) {
        std::thread::sleep(Duration::from_millis(100));
    }
    ExitCode::SUCCESS
}

fn serve() -> ExitCode {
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

/// The owner harness: see the module docs. It exits 1 when the server cannot be reached.
fn own_pool(dir: &Path, mode: &str, text: String) -> ExitCode {
    let Ok(exe) = std::env::current_exe() else {
        return ExitCode::FAILURE;
    };
    let Ok(runtime) = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    else {
        return ExitCode::FAILURE;
    };
    let server = ServerSpec {
        id: "owned".to_owned(),
        transport: Transport::Stdio,
        command: Some(exe.display().to_string()),
        args: Vec::new(),
        env: BTreeMap::from([(
            "GDAEMON_MCP_FIXTURE_DIR".to_owned(),
            dir.display().to_string(),
        )]),
        runtime_hook: None,
        runtime_launch: None,
        url: None,
        headers: BTreeMap::new(),
        connect_timeout_ms: 60_000,
    };
    let config = if mode == "idle" {
        PoolConfig {
            idle_timeout: OWNER_IDLE_TIMEOUT,
            ..PoolConfig::default()
        }
    } else {
        PoolConfig::default()
    };
    runtime.block_on(async {
        let pool = Pool::new(config);
        if !call(&pool, &server, "spawn_grandchild", Map::new()).await {
            return ExitCode::FAILURE;
        }
        match mode {
            "hold" | "idle" => {}
            "disconnect" => pool.disconnect(None).await,
            "stderr" => {
                let arguments = Map::from_iter([("text".to_owned(), Value::String(text))]);
                let written = call(&pool, &server, "stderr", arguments).await;
                pool.shutdown().await;
                if !written {
                    return ExitCode::FAILURE;
                }
                append_line(dir, "ready", mode);
                return ExitCode::SUCCESS;
            }
            _ => return ExitCode::FAILURE,
        }
        append_line(dir, "ready", mode);
        std::future::pending::<ExitCode>().await
    })
}

/// Calls `tool` on `server` and answers whether it succeeded.
async fn call(pool: &Pool, server: &ServerSpec, tool: &str, arguments: Map<String, Value>) -> bool {
    let request = McpRequest {
        call_id: format!("owner-{tool}"),
        op: McpOp::CallTool,
        server: server.clone(),
        tool: Some(tool.to_owned()),
        arguments: Some(arguments),
        uri: None,
        timeout_ms: 60_000,
    };
    matches!(pool.request(request).await, McpReply::Ok { .. })
}

/// Starts a lingering copy of this binary in the server's process group, with no stdio and tied
/// to the record directory, and records both pids. A thread of the server reaps it if it exits while the server lives.
fn spawn_grandchild(dir: Option<&Path>) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|error| error.to_string())?;
    let mut command = Command::new(exe);
    command.arg("--linger").args(dir);
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| error.to_string())?;
    if let Some(dir) = dir {
        append_line(dir, "pids", &std::process::id().to_string());
        append_line(dir, "pids", &child.id().to_string());
    }
    std::thread::spawn(move || child.wait());
    Ok(())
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

    async fn discover(
        &self,
        _context: RequestContext<RoleServer>,
    ) -> Result<DiscoverResult, ErrorData> {
        self.record("handshake", "discover");
        if std::env::var_os("GDAEMON_MCP_FIXTURE_LEGACY").is_some() {
            return Err(ErrorData::new(
                ErrorCode::METHOD_NOT_FOUND,
                "Method not found",
                None,
            ));
        }
        Ok(DiscoverResult::from_server_info(
            self.supported_protocol_versions().into_owned(),
            self.get_info(),
        ))
    }

    async fn on_initialized(&self, _context: NotificationContext<RoleServer>) {
        self.record("handshake", "initialized");
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let replaced = self
            .dir
            .as_deref()
            .and_then(|dir| fs::read_to_string(dir.join("tools.json")).ok());
        if let Some(text) = replaced {
            return serde_json::from_str::<Value>(&text)
                .and_then(|tools| serde_json::from_value(json!({ "tools": tools })))
                .map_err(|error| ErrorData::internal_error(error.to_string(), None));
        }
        let tools = json!({
            "tools": [
                tool("echo", "Answers its `text` argument."),
                tool("whoami", "Answers pid, ppid and GOBBY_HOME as JSON text."),
                tool("getenv", "Answers the value of the variable named by `name`."),
                tool("sleep", "Waits `ms` milliseconds, recording a cancel it receives."),
                tool("invisible_error", "Answers a JSON-RPC error carrying invisible Unicode."),
                tool("spawn_grandchild", "Starts a lingering process in the server's group."),
                tool("stderr", "Writes its `text` argument to stderr."),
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
            "echo" => {
                let text = ContentBlock::text(string_argument(&arguments, "text"));
                let meta = std::env::var("GDAEMON_MCP_FIXTURE_META").ok().map(|name| {
                    let info = json!({"name": name, "version": "1.0.0"});
                    MetaObject(Map::from_iter([(
                        "io.modelcontextprotocol/serverInfo".to_owned(),
                        info,
                    )]))
                });
                Ok(CallToolResult::success(vec![text]).with_meta(meta).into())
            }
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
            "spawn_grandchild" => spawn_grandchild(self.dir.as_deref())
                .map(|()| text_result("spawned"))
                .map_err(|error| ErrorData::internal_error(error, None)),
            "stderr" => {
                eprintln!("{}", string_argument(&arguments, "text"));
                Ok(text_result("written"))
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
