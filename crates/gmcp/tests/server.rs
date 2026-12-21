//! `gmcp` over stdio, checked against the Python wrapper's captured fixtures.

use crate::stub_daemon::{Response, StubDaemon};
use anyhow::{Context, Result, bail};
use gobby_mcp::contract::WRAPPER_CONTRACT;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

const TOOLS_LIST: &str = include_str!("../contracts/tools_list.v1.json");
const WIRE_CASES: &str = include_str!("../contracts/wire_cases.v1.json");
const SHAPING_CASES: &str = include_str!("../contracts/shaping_cases.v1.json");
const PROTOCOL_VERSION: &str = "2025-11-25";
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);
/// The daemon address the wire cases captured from the Python wrapper.
const FIXTURE_DAEMON: &str = "localhost:61040";

fn fixture(text: &str) -> Result<Value> {
    serde_json::from_str(text).context("fixture is valid JSON")
}

/// The lookups gmcp makes for its own use around a first call: the runtime config, then the
/// tool budgets.
const GMCP_LOOKUPS: [&str; 2] = [
    "GET /api/runtime/config",
    "GET /api/mcp/bridge/tool-timeouts",
];

/// The launch probe precedes the per-call response sequence.
fn start_daemon(mut responses: Vec<Response>) -> Result<StubDaemon> {
    responses.insert(0, Response::json(200, json!({"status": "healthy"})));
    StubDaemon::start(responses)
}

fn tasks_listing() -> Value {
    json!({
        "success": true,
        "tools": [{
            "name": "create_task",
            "description": "Create a task",
            "inputSchema": {"type": "object", "properties": {"title": {"type": "string"}}},
        }],
    })
}

/// Normalizes what the test must not compare exactly: the crate version, and the
/// pretty-printed text block, whose object order the wire format leaves open.
fn canonical(mut value: Value) -> Value {
    if let Some(version) = value.pointer_mut("/serverInfo/version") {
        *version = json!("<version>");
    }
    if let Some(items) = value.pointer_mut("/content").and_then(Value::as_array_mut) {
        for item in items {
            if let Some(text) = item.get("text").and_then(Value::as_str).map(str::to_owned) {
                item["text"] = serde_json::from_str(&text).unwrap_or(json!(text));
            }
        }
    }
    value
}

/// The working directory belongs to the host, so both sides compare a placeholder.
fn with_cwd_placeholder(requests: Vec<Value>) -> Vec<Value> {
    requests
        .into_iter()
        .map(|mut request| {
            if let Some(body) = request.get_mut("body").and_then(Value::as_object_mut)
                && body.contains_key("cwd")
            {
                body.insert("cwd".into(), json!("<cwd>"));
            }
            request
        })
        .collect()
}

/// A stdio `gmcp` child that speaks newline-delimited JSON-RPC.
struct Gmcp {
    child: Child,
    stdin: Option<ChildStdin>,
    messages: mpsc::Receiver<Value>,
    next_id: u64,
    stderr: Arc<Mutex<Vec<String>>>,
}

impl Gmcp {
    fn spawn(daemon_url: &str, home: &Path) -> Result<Self> {
        Self::spawn_with_env(daemon_url, home, &[])
    }

    fn spawn_with_env(daemon_url: &str, home: &Path, environment: &[(&str, &str)]) -> Result<Self> {
        std::fs::write(home.join("bootstrap.yaml"), "api_key: test\n")?;
        let mut child = Command::new(env!("CARGO_BIN_EXE_gmcp"))
            .current_dir(home)
            .env("GOBBY_HOME", home)
            .env("GOBBY_DAEMON_URL", daemon_url)
            .env_remove("GOBBY_MANAGED_EXECUTION_BOOTSTRAP")
            .env_remove("GOBBY_MANAGED_EXECUTION_ID")
            .env_remove("GOBBY_AGENT_API_TOKEN")
            // A managed run: these tests cover the machine-key wire contract.
            .env("GOBBY_AGENT_RUN_ID", "run")
            .env_remove("GOBBY_SESSION_ID")
            .env_remove("GOBBY_PROJECT_ID")
            .envs(environment.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("spawn gmcp")?;
        let stdout = child.stdout.take().context("gmcp stdout")?;
        let (sender, messages) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Ok(message) = serde_json::from_str::<Value>(&line)
                    && sender.send(message).is_err()
                {
                    break;
                }
            }
        });
        let stderr_pipe = child.stderr.take().context("gmcp stderr")?;
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let lines = Arc::clone(&stderr);
        thread::spawn(move || {
            for line in BufReader::new(stderr_pipe).lines().map_while(Result::ok) {
                lines.lock().unwrap().push(line);
            }
        });
        let stdin = child.stdin.take();
        Ok(Self {
            child,
            stdin,
            messages,
            next_id: 1,
            stderr,
        })
    }

    fn send(&mut self, message: &Value) -> Result<()> {
        let stdin = self.stdin.as_mut().context("gmcp stdin is closed")?;
        writeln!(stdin, "{message}")?;
        stdin.flush()?;
        Ok(())
    }

    fn request(&mut self, method: &str, params: Value) -> Result<u64> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        Ok(id)
    }

    fn response(&self, id: u64) -> Result<Value> {
        loop {
            let message = self
                .messages
                .recv_timeout(RESPONSE_TIMEOUT)
                .with_context(|| format!("no response to request {id}"))?;
            if message.get("id") == Some(&json!(id)) {
                if let Some(error) = message.get("error") {
                    bail!("request {id} failed: {error}");
                }
                return Ok(message["result"].clone());
            }
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.request(method, params)?;
        self.response(id)
    }

    fn call_tool(&mut self, name: &str, arguments: Value) -> Result<Value> {
        self.call("tools/call", json!({"name": name, "arguments": arguments}))
    }

    fn initialize(&mut self) -> Result<Value> {
        let params = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {"name": "fixture", "version": "0"},
        });
        let result = self.call("initialize", params)?;
        self.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))?;
        Ok(result)
    }

    fn close_stdin(&mut self) {
        self.stdin = None;
    }

    fn wait_for_exit(&mut self, limit: Duration) -> Result<ExitStatus> {
        let deadline = Instant::now() + limit;
        loop {
            if let Some(status) = self.child.try_wait()? {
                return Ok(status);
            }
            if Instant::now() >= deadline {
                bail!("gmcp did not exit within {limit:?} of stdin closing");
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Gmcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        // Shows the child's own error when a stub expectation fails.
        if thread::panicking() {
            for line in self.stderr.lock().unwrap().iter() {
                eprintln!("gmcp stderr: {line}");
            }
        }
    }
}

/// A URL whose port has nothing listening, so every dial is refused.
fn closed_url() -> Result<String> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    drop(listener);
    Ok(format!("http://127.0.0.1:{port}"))
}

#[test]
fn initialize_does_not_wait_for_startup_probe() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}", listener.local_addr()?);
    // Accept the startup probe and leave it unanswered.
    let (probes, probe_arrived) = mpsc::channel();
    thread::spawn(move || {
        let _ = probes.send(listener.accept().map(|(stream, _)| stream));
    });
    let home = tempfile::tempdir()?;
    let mut gmcp = Gmcp::spawn(&url, home.path())?;
    let mut probe = probe_arrived
        .recv_timeout(RESPONSE_TIMEOUT)
        .context("startup probe never reached the listener")??;

    let result = gmcp.initialize()?;

    // The probe stays open only if initialize returned before startup gave up on it.
    assert!(
        probe_still_open(&mut probe)?,
        "initialize waited for the startup probe to close"
    );
    let expected = fixture(WIRE_CASES)?["initialize"].clone();
    assert_eq!(canonical(result), canonical(expected));
    Ok(())
}

/// Drains buffered probe bytes without blocking; false once the peer has closed.
fn probe_still_open(probe: &mut TcpStream) -> Result<bool> {
    probe.set_nonblocking(true)?;
    let mut buffer = [0_u8; 1024];
    loop {
        match probe.read(&mut buffer) {
            Ok(0) => return Ok(false),
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::WouldBlock => return Ok(true),
            Err(error) => return Err(error.into()),
        }
    }
}

#[test]
fn tools_list_matches_fixture() -> Result<()> {
    let home = tempfile::tempdir()?;
    let mut gmcp = Gmcp::spawn(&closed_url()?, home.path())?;
    gmcp.initialize()?;

    let result = gmcp.call("tools/list", json!({}))?;

    assert_eq!(result, fixture(TOOLS_LIST)?);
    Ok(())
}

#[test]
fn tools_forward_like_python_wrapper() -> Result<()> {
    let wire = fixture(WIRE_CASES)?;
    for case in wire["forwarded"].as_array().context("forwarded cases")? {
        let daemon = start_daemon(
            (0..8)
                .map(|_| Response::json(200, json!({"success": true})))
                .collect(),
        )?;
        let home = tempfile::tempdir()?;
        let mut gmcp = Gmcp::spawn(&daemon.url(), home.path())?;
        daemon.wait_for_requests(1);
        gmcp.initialize()?;

        gmcp.call_tool(
            case["tool"].as_str().context("tool name")?,
            case["arguments"].clone(),
        )?;

        let requests: Vec<_> = daemon
            .requests()
            .into_iter()
            .filter(|request| {
                !request.path.starts_with("/api/mcp/bridge/ready") && request.path != "/api/health"
            })
            .collect();
        let header = WRAPPER_CONTRACT
            .protocol_version_header
            .to_ascii_lowercase();
        for request in &requests {
            assert_eq!(
                request.headers.get(&header),
                Some(&WRAPPER_CONTRACT.protocol_version)
            );
        }
        let observed = requests
            .into_iter()
            .map(|request| {
                let (path, query) = request.path.split_once('?').unwrap_or((&request.path, ""));
                let query: BTreeMap<&str, &str> = query
                    .split('&')
                    .filter(|pair| !pair.is_empty())
                    .map(|pair| pair.split_once('=').unwrap_or((pair, "")))
                    .collect();
                json!({
                    "method": request.method,
                    "path": path,
                    "query": query,
                    "body": request.body,
                })
            })
            .collect();
        let expected = case["requests"]
            .as_array()
            .context("expected requests")?
            .clone();
        assert_eq!(
            with_cwd_placeholder(observed),
            with_cwd_placeholder(expected),
            "tool {}",
            case["tool"]
        );
    }
    Ok(())
}

#[test]
fn wire_results_match_fixture() -> Result<()> {
    let wire = fixture(WIRE_CASES)?;
    let calls = wire["calls"].as_object().context("calls")?;

    let daemon = start_daemon(vec![
        Response::json(200, json!({"success": true, "servers": []})),
        Response::json(200, tasks_listing()),
    ])?;
    let home = tempfile::tempdir()?;
    let mut reachable = Gmcp::spawn(&daemon.url(), home.path())?;
    daemon.wait_for_requests(1);
    reachable.initialize()?;
    let listed = reachable.call_tool("list_tools", json!({"server_name": "gobby-tasks"}))?;
    assert_eq!(
        canonical(listed),
        canonical(calls["list_tools_success"].clone())
    );

    // Another process can hold the captured port, so dial a free one and expect its address.
    let address = closed_url()?.replace("http://127.0.0.1", "localhost");
    let expected = fixture(&WIRE_CASES.replace(FIXTURE_DAEMON, &address))?;
    let down_home = tempfile::tempdir()?;
    let mut down = Gmcp::spawn(&format!("http://{address}"), down_home.path())?;
    down.initialize()?;
    let unavailable = down.call_tool("list_mcp_servers", json!({}))?;
    assert_eq!(
        canonical(unavailable),
        canonical(expected["calls"]["daemon_unavailable"].clone())
    );
    let init_project = down.call_tool("init_project", json!({"name": "demo"}))?;
    assert_eq!(
        canonical(init_project),
        canonical(calls["init_project"].clone())
    );
    Ok(())
}

#[test]
fn list_and_call_results_carry_no_newer_protocol_fields() -> Result<()> {
    let keys = |result: &Value| -> Result<Vec<String>> {
        let mut keys: Vec<_> = result
            .as_object()
            .context("result object")?
            .keys()
            .cloned()
            .collect();
        keys.sort();
        Ok(keys)
    };
    let call_keys = ["content", "isError", "structuredContent"];
    let daemon = start_daemon(
        (0..8)
            .map(|_| Response::json(200, tasks_listing()))
            .collect(),
    )?;
    let home = tempfile::tempdir()?;
    let mut reachable = Gmcp::spawn(&daemon.url(), home.path())?;
    daemon.wait_for_requests(1);
    reachable.initialize()?;
    let listed = reachable.call("tools/list", json!({}))?;
    assert_eq!(keys(&listed)?, ["tools"]);
    let listing = reachable.call_tool("list_tools", json!({"server_name": "gobby-tasks"}))?;
    assert_eq!(keys(&listing)?, call_keys);

    let down_home = tempfile::tempdir()?;
    let mut down = Gmcp::spawn(&closed_url()?, down_home.path())?;
    down.initialize()?;
    let unavailable = down.call_tool("list_mcp_servers", json!({}))?;
    assert_eq!(keys(&unavailable)?, call_keys);
    let init_project = down.call_tool("init_project", json!({"name": "demo"}))?;
    assert_eq!(keys(&init_project)?, call_keys);
    Ok(())
}

#[test]
fn bridge_ready_follows_wrapper_schedule() -> Result<()> {
    let wire = fixture(WIRE_CASES)?;
    let delays: Vec<f64> = wire["bridge_ready"]["delays_seconds"]
        .as_array()
        .context("delays")?
        .iter()
        .map(|delay| delay.as_f64().context("delay seconds"))
        .collect::<Result<_>>()?;
    let conflict = json!({"detail": {"success": false, "error_code": "SESSION_REQUIRED"}});
    let daemon = start_daemon(vec![
        Response::json(409, conflict.clone()),
        Response::json(409, conflict),
        Response::json(200, json!({"success": true})),
    ])?;
    let home = tempfile::tempdir()?;
    let mut gmcp = Gmcp::spawn(&daemon.url(), home.path())?;
    daemon.wait_for_requests(1);
    gmcp.initialize()?;
    assert!(
        daemon
            .requests()
            .iter()
            .all(|request| request.path == "/api/health"),
        "readiness waits for the first tools/list"
    );

    gmcp.call("tools/list", json!({}))?;
    let started = Instant::now();
    let mut arrivals = Vec::new();
    for count in 1..=3 {
        daemon.wait_for_requests(count + 1);
        arrivals.push(started.elapsed());
    }
    let tolerance = Duration::from_millis(50);
    assert!(arrivals[1] + tolerance >= Duration::from_secs_f64(delays[1]));
    assert!(arrivals[2] - arrivals[1] + tolerance >= Duration::from_secs_f64(delays[2]));
    Ok(())
}

#[test]
fn bridge_ready_posts_once_across_tools_lists() -> Result<()> {
    let ok = || Response::json(200, json!({"success": true}));
    let daemon = start_daemon((0..4).map(|_| ok()).collect())?;
    let home = tempfile::tempdir()?;
    let mut gmcp = Gmcp::spawn(&daemon.url(), home.path())?;
    daemon.wait_for_requests(1);
    gmcp.initialize()?;

    for _ in 0..3 {
        gmcp.call("tools/list", json!({}))?;
    }
    daemon.wait_for_requests(1);
    gmcp.call_tool("list_mcp_servers", json!({}))?;
    let readiness = daemon
        .requests()
        .iter()
        .filter(|request| request.path.starts_with("/api/mcp/bridge/ready"))
        .count();
    assert_eq!(readiness, 1, "repeated tools/list must post readiness once");
    Ok(())
}

#[test]
fn session_ids_stay_one_path_segment() -> Result<()> {
    let ok = || Response::json(200, json!({"success": true}));

    {
        let daemon = start_daemon(vec![ok(), ok()])?;
        let home = tempfile::tempdir()?;
        let mut gmcp = Gmcp::spawn(&daemon.url(), home.path())?;
        daemon.wait_for_requests(1);
        gmcp.initialize()?;
        let arguments = json!({"session_id": "sess/1", "name": "x", "value": 1});
        gmcp.call_tool("set_variable", arguments.clone())?;
        gmcp.call_tool("get_variable", arguments)?;
        assert_eq!(
            request_targets(&daemon),
            [
                "POST /api/sessions/sess%2F1/variables/set",
                "POST /api/sessions/sess%2F1/variables/get",
            ]
        );
    }

    {
        let daemon = start_daemon((0..6).map(|_| ok()).collect())?;
        let home = tempfile::tempdir()?;
        let mut gmcp = Gmcp::spawn(&daemon.url(), home.path())?;
        daemon.wait_for_requests(1);
        gmcp.initialize()?;
        for (tool, session_id) in [
            ("set_variable", ""),
            ("set_variable", "."),
            ("set_variable", ".."),
            ("get_variable", ""),
            ("get_variable", "."),
            ("get_variable", ".."),
        ] {
            let arguments = json!({"session_id": session_id, "name": "x", "value": 1});
            let answer = gmcp.call_tool(tool, arguments)?;
            assert_eq!(
                canonical(answer),
                local_refusal("session_id must name one session"),
                "{tool} {session_id:?}"
            );
        }
        assert!(request_targets(&daemon).is_empty());
    }
    Ok(())
}

#[test]
fn binary_version_and_clean_exit() -> Result<()> {
    let output = Command::new(env!("CARGO_BIN_EXE_gmcp"))
        .arg("--version")
        .output()?;
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout)?.trim(),
        format!("gmcp {}", env!("CARGO_PKG_VERSION"))
    );
    let help = Command::new(env!("CARGO_BIN_EXE_gmcp"))
        .arg("--help")
        .output()?;
    assert!(help.status.success());
    assert!(String::from_utf8(help.stdout)?.contains("Usage: gmcp"));

    let home = tempfile::tempdir()?;
    let mut gmcp = Gmcp::spawn(&closed_url()?, home.path())?;
    gmcp.initialize()?;
    gmcp.close_stdin();
    let status = gmcp.wait_for_exit(Duration::from_secs(2))?;
    assert!(status.success());
    Ok(())
}

#[test]
fn stdin_close_exits_with_outstanding_wait() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}", listener.local_addr()?);
    let (held_sender, held) = mpsc::channel();
    let (release_sender, release) = mpsc::channel::<()>();
    thread::spawn(move || -> Result<()> {
        let (mut stream, _) = listener.accept()?;
        let mut head = Vec::new();
        let mut byte = [0_u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte)?;
            head.push(byte[0]);
        }
        held_sender.send(())?;
        // The response is withheld until the test releases it.
        let _ = release.recv();
        stream.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 17\r\nConnection: close\r\n\r\n{\"success\": true}",
        )?;
        Ok(())
    });

    let home = tempfile::tempdir()?;
    let mut gmcp = Gmcp::spawn(&url, home.path())?;
    gmcp.initialize()?;
    gmcp.request(
        "tools/call",
        json!({"name": "list_mcp_servers", "arguments": {}}),
    )?;
    held.recv_timeout(RESPONSE_TIMEOUT)
        .context("the daemon never received the wait request")?;

    gmcp.close_stdin();
    let status = gmcp.wait_for_exit(RESPONSE_TIMEOUT)?;
    // Only after the child has exited does the held response go out.
    release_sender.send(())?;
    assert!(status.success());
    Ok(())
}

/// Runs one shaping case: the stub answers the daemon calls in order, and the wrapper must make
/// the fixture's requests and return the fixture's envelope.
fn shaping_case_matches_fixture(name: &str) -> Result<()> {
    let shaping = fixture(SHAPING_CASES)?;
    let case = shaping["cases"]
        .as_array()
        .context("shaping cases")?
        .iter()
        .find(|case| case["name"] == name)
        .with_context(|| format!("no shaping case named {name}"))?;
    let responses: Vec<Response> = case["responses"]
        .as_array()
        .context("shaping responses")?
        .iter()
        .map(|body| Response::json(200, body.clone()))
        .collect();
    let daemon = start_daemon(responses)?;
    let home = tempfile::tempdir()?;
    let mut gmcp = Gmcp::spawn(&daemon.url(), home.path())?;
    daemon.wait_for_requests(1);
    gmcp.initialize()?;
    let result = gmcp.call_tool(
        case["tool"].as_str().context("tool name")?,
        case["arguments"].clone(),
    )?;

    let observed: Vec<Value> = daemon
        .requests()
        .into_iter()
        .filter(|request| {
            !request.path.starts_with("/api/mcp/bridge/ready") && request.path != "/api/health"
        })
        .map(|request| {
            let (path, query) = request.path.split_once('?').unwrap_or((&request.path, ""));
            let query: BTreeMap<&str, &str> = query
                .split('&')
                .filter(|pair| !pair.is_empty())
                .map(|pair| pair.split_once('=').unwrap_or((pair, "")))
                .collect();
            json!({
                "method": request.method,
                "path": path,
                "query": query,
                "body": request.body,
            })
        })
        .collect();
    let expected = case["requests"]
        .as_array()
        .context("expected requests")?
        .clone();
    assert_eq!(
        with_cwd_placeholder(observed),
        with_cwd_placeholder(expected),
        "requests for {name}"
    );
    assert_eq!(
        canonical(result),
        canonical(case["envelope"].clone()),
        "envelope for {name}"
    );
    Ok(())
}

#[test]
fn shaping_list_mcp_servers_compacts_rows() -> Result<()> {
    shaping_case_matches_fixture("list_mcp_servers_compacts_rows")?;
    Ok(())
}

#[test]
fn shaping_list_tools_strips_none_for_one_server() -> Result<()> {
    shaping_case_matches_fixture("list_tools_strips_none_for_one_server")?;
    Ok(())
}

#[test]
fn shaping_list_tools_aggregates_servers_without_a_name() -> Result<()> {
    shaping_case_matches_fixture("list_tools_aggregates_servers_without_a_name")?;
    Ok(())
}

#[test]
fn shaping_get_tool_schema_reshapes_the_answer() -> Result<()> {
    shaping_case_matches_fixture("get_tool_schema_reshapes_the_answer")?;
    Ok(())
}

#[test]
fn shaping_get_tool_schema_keeps_only_the_error() -> Result<()> {
    shaping_case_matches_fixture("get_tool_schema_keeps_only_the_error")?;
    Ok(())
}

#[test]
fn variable_shortcuts_send_caller_identity_never_the_target() -> Result<()> {
    let ok = || Response::json(200, json!({"success": true}));
    let calls = |gmcp: &mut Gmcp| -> Result<()> {
        let mut arguments = json!({
            "session_id": "target-session", "name": "x", "value": 1, "scope": "step",
            "browser_authority": "confined", "caller_session_id": "synthetic-foreign-caller",
            "cookie": "synthetic-browser-cookie"
        });
        gmcp.call_tool("set_variable", arguments.clone())?;
        arguments["brief"] = json!(false);
        gmcp.call_tool("get_variable", arguments)?;
        Ok(())
    };
    let variable_requests = |daemon: &StubDaemon| {
        daemon
            .requests()
            .into_iter()
            .filter(|request| request.path.contains("/variables/"))
            .collect::<Vec<_>>()
    };

    {
        // Headless caller: no managed session, so the header must stay
        // empty and the daemon resolves the caller from terminal context.
        let daemon = start_daemon((0..4).map(|_| ok()).collect())?;
        let home = tempfile::tempdir()?;
        let mut gmcp = Gmcp::spawn(&daemon.url(), home.path())?;
        daemon.wait_for_requests(1);
        gmcp.initialize()?;
        calls(&mut gmcp)?;
        let requests = variable_requests(&daemon);
        assert_eq!(requests.len(), 2, "{requests:?}");
        for request in &requests {
            assert!(
                request
                    .path
                    .starts_with("/api/sessions/target-session/variables/"),
                "{}",
                request.path
            );
            assert!(
                !request.headers.contains_key("x-gobby-session-id"),
                "target leaked into caller identity: {:?}",
                request.headers
            );
            assert!(
                request.headers.contains_key("x-gobby-terminal-context"),
                "{:?}",
                request.headers
            );
        }
    }

    {
        // Managed caller: the environment session is the caller and must not be replaced.
        let daemon = start_daemon((0..4).map(|_| ok()).collect())?;
        let home = tempfile::tempdir()?;
        let mut gmcp = Gmcp::spawn_with_env(
            &daemon.url(),
            home.path(),
            &[("GOBBY_SESSION_ID", "caller-session")],
        )?;
        daemon.wait_for_requests(1);
        gmcp.initialize()?;
        calls(&mut gmcp)?;
        let requests = variable_requests(&daemon);
        assert_eq!(requests.len(), 2, "{requests:?}");
        for (request, (action, body)) in requests.iter().zip([
            ("set", json!({"name": "x", "scope": "step", "value": 1})),
            (
                "get",
                json!({"name": "x", "scope": "session", "brief": false}),
            ),
        ]) {
            assert_eq!(
                request.path,
                format!("/api/sessions/target-session/variables/{action}")
            );
            assert_eq!(request.body, body);
            assert!(!request.headers.contains_key("cookie"));
            assert_eq!(
                request
                    .headers
                    .get("x-gobby-session-id")
                    .map(String::as_str),
                Some("caller-session"),
                "{:?}",
                request.headers
            );
        }
    }
    Ok(())
}

/// The ordinary answer, in `canonical` form, for a call refused before any request.
fn local_refusal(error: &str) -> Value {
    let answer = json!({"success": false, "error": error});
    json!({
        "content": [{"type": "text", "text": answer}],
        "structuredContent": answer,
        "isError": false,
    })
}

#[test]
fn unknown_tools_and_missing_arguments_answer_pythons_exact_text() -> Result<()> {
    let home = tempfile::tempdir()?;
    let mut gmcp = Gmcp::spawn(&closed_url()?, home.path())?;
    gmcp.initialize()?;
    let missing_name = "Error executing tool init_project: 1 validation error for init_projectArguments\nname\n  Field required [type=missing, input_value={}, input_type=dict]\n    For further information visit https://errors.pydantic.dev/2.12/v/missing";
    for (params, text) in [
        (
            json!({"name": "no_such_tool", "arguments": {}}),
            "Unknown tool: no_such_tool",
        ),
        (
            json!({"name": "no_such_tool", "arguments": {"session_id": 5}}),
            "Unknown tool: no_such_tool",
        ),
        (json!({"name": ""}), "Unknown tool: "),
        (json!({"name": "init_project"}), missing_name),
        (
            json!({"name": "init_project", "arguments": {}}),
            missing_name,
        ),
    ] {
        // No `structuredContent`: Python sends none for an error result.
        assert_eq!(
            gmcp.call("tools/call", params.clone())?,
            json!({"content": [{"type": "text", "text": text}], "isError": true}),
            "{params}"
        );
    }
    Ok(())
}

#[test]
fn malformed_arguments_are_error_results_and_send_nothing() -> Result<()> {
    let daemon = start_daemon(
        (0..64)
            .map(|_| Response::json(200, json!({"success": true})))
            .collect(),
    )?;
    let home = tempfile::tempdir()?;
    let mut gmcp = Gmcp::spawn(&daemon.url(), home.path())?;
    daemon.wait_for_requests(1);
    gmcp.initialize()?;
    let set = |key: &str, value: Value| {
        let mut arguments = json!({"session_id": "s", "name": "x", "value": 1});
        arguments[key] = value;
        arguments
    };
    // Each case names the argument Python's validation refuses.
    for (tool, arguments, refused) in [
        ("list_mcp_servers", json!({"session_id": 5}), "session_id"),
        ("list_tools", json!({}), "server_name"),
        ("list_tools", json!({"server_name": null}), "server_name"),
        ("get_tool_schema", json!({"server_name": "a"}), "tool_name"),
        ("init_project", json!({"name": 5}), "name"),
        (
            "init_project",
            json!({"name": "d", "project_path": 5}),
            "project_path",
        ),
        (
            "search_tools",
            json!({"query": "q", "top_k": null}),
            "top_k",
        ),
        ("search_tools", json!({"query": "q", "top_k": 1.5}), "top_k"),
        ("search_tools", json!({"query": "q", "top_k": "x"}), "top_k"),
        (
            "search_tools",
            json!({"query": "q", "min_similarity": "x"}),
            "min_similarity",
        ),
        (
            "recommend_tools",
            json!({"task_description": "t", "search_mode": null}),
            "search_mode",
        ),
        (
            "add_mcp_server",
            json!({"name": "a", "headers": {"a": 1}}),
            "headers",
        ),
        ("add_mcp_server", json!({"name": "a", "args": [1]}), "args"),
        (
            "add_mcp_server",
            json!({"name": "a", "enabled": 5}),
            "enabled",
        ),
        (
            "remove_mcp_server",
            json!({"name": "a", "scope": null}),
            "scope",
        ),
        ("import_mcp_server", json!({"servers": "a"}), "servers"),
        ("set_variable", set("scope", json!("demo")), "scope"),
        (
            "set_variable",
            json!({"session_id": "s", "name": "x"}),
            "value",
        ),
        (
            "get_variable",
            json!({"session_id": "s", "brief": ""}),
            "brief",
        ),
        ("call_tool", json!({"intent": 5}), "intent"),
        ("call_tool", json!({"arguments": [1]}), "arguments"),
        // Python stdio_tools.py:122-132 excludes arrays from both fields. MCP SDK
        // 2.2.0 func_metadata.py:145-147,254-266 pre-parses JSON text before validation
        // (gmcp arguments.rs:62-72), so the array string is refused locally too.
        (
            "call_tool",
            json!({"server_name": "fixture-server", "tool_name": "fixture_tool", "args": [1]}),
            "args",
        ),
        (
            "call_tool",
            json!({"server_name": "fixture-server", "tool_name": "fixture_tool", "arguments": [1]}),
            "arguments",
        ),
        (
            "call_tool",
            json!({"server_name": "fixture-server", "tool_name": "fixture_tool", "args": "[1]"}),
            "args",
        ),
        (
            "call_tool",
            json!({"server_name": "fixture-server", "tool_name": "fixture_tool", "arguments": "[1]"}),
            "arguments",
        ),
        (
            "call_tool",
            json!({"server_name": "a", "tool_name": "b", "preflight_enabled": null}),
            "preflight_enabled",
        ),
        // JSON text in an optional string is read as JSON first, as in Python.
        ("call_tool", json!({"intent": "{\"a\": 1}"}), "intent"),
        // Every argument is checked before a dot segment is refused.
        (
            "set_variable",
            json!({"session_id": "..", "name": "x"}),
            "value",
        ),
        (
            "remove_mcp_server",
            json!({"name": "..", "scope": 5}),
            "scope",
        ),
    ] {
        let result = gmcp.call_tool(tool, arguments.clone())?;
        let text = result["content"][0]["text"]
            .as_str()
            .context("refusal text")?;
        assert_eq!(
            result,
            json!({"content": [{"type": "text", "text": text}], "isError": true}),
            "{tool} {arguments}"
        );
        assert!(
            text.starts_with(&format!("Error executing tool {tool}: ")) && text.contains(refused),
            "{tool} {arguments}: {text}"
        );
    }
    assert!(request_targets(&daemon).is_empty());

    // Ambiguity is a wrapper-level refusal with an ordinary unsuccessful result.
    let result = gmcp.call_tool(
        "call_tool",
        json!({
            "server_name": "fixture-server", "tool_name": "fixture_tool",
            "arguments": {}, "args": {"attempt": true},
        }),
    )?;
    let expected = json!({
        "success": false,
        "error": "Ambiguous call_tool input in 'arguments,args': both 'arguments' and 'args' were provided; pass exactly one.",
    });
    assert_eq!(result["isError"], false);
    assert_eq!(result["structuredContent"], expected);
    let text = result["content"][0]["text"]
        .as_str()
        .context("wrapper refusal text")?;
    assert_eq!(serde_json::from_str::<Value>(text)?, expected);
    assert!(request_targets(&daemon).is_empty());
    Ok(())
}

#[test]
fn complete_route_argument_errors_retain_transport_values() -> Result<()> {
    // Python _call_tool_wrapper.py:119-128 preserves raw arguments for a complete
    // route. Python stdio_proxy.py:553-568 and gmcp send the ordinary tool's
    // arguments as the JSON body. The stub decodes that body as a JSON Value.
    // The daemon owns pre-dispatch validation; this stub is transport only.
    for field in ["arguments", "args"] {
        let raw = json!("{");
        // start_daemon prepends launch health; call_tool also fetches the runtime config once,
        // then its budgets.
        let mut responses = vec![
            Response::json(200, json!({"config_revision": 1, "settings": {}})),
            Response::json(200, json!({"success": true, "tool_timeouts": {}})),
        ];
        responses.extend(
            (0..8).map(|_| {
                Response::json(200, json!({"success": false, "error": "fixture refusal"}))
            }),
        );
        let daemon = start_daemon(responses)?;
        let home = tempfile::tempdir()?;
        let mut gmcp = Gmcp::spawn(&daemon.url(), home.path())?;
        daemon.wait_for_requests(1);
        gmcp.initialize()?;
        let mut arguments = json!({"server_name": "fixture-server", "tool_name": "fixture_tool"});
        arguments[field] = raw.clone();
        let result = gmcp.call_tool("call_tool", arguments)?;
        assert_eq!(result["isError"], false, "{field} {raw}");
        assert_eq!(
            result["structuredContent"],
            json!({"success": false, "error": "fixture refusal"}),
            "{field} {raw}",
        );
        let calls: Vec<_> = daemon
            .requests()
            .into_iter()
            .filter(|request| request.path == "/api/mcp/fixture-server/tools/fixture_tool")
            .collect();
        assert_eq!(calls.len(), 1, "{field}");
        assert_eq!(calls[0].body, raw, "{field}");
    }
    Ok(())
}

#[test]
fn arguments_are_converted_like_python_before_they_are_sent() -> Result<()> {
    for (tool, arguments, key, sent) in [
        (
            "search_tools",
            json!({"query": "q", "top_k": "5"}),
            "top_k",
            json!(5),
        ),
        (
            "search_tools",
            json!({"query": "q", "top_k": 5.0}),
            "top_k",
            json!(5),
        ),
        (
            "search_tools",
            json!({"query": "q", "top_k": true}),
            "top_k",
            json!(1),
        ),
        (
            "search_tools",
            json!({"query": "q", "min_similarity": 1}),
            "min_similarity",
            json!(1.0),
        ),
        (
            "search_tools",
            json!({"query": "q", "min_similarity": " 0.5 "}),
            "min_similarity",
            json!(0.5),
        ),
        // A plain string argument is never read as JSON.
        (
            "search_tools",
            json!({"query": "[1]"}),
            "query",
            json!("[1]"),
        ),
        // An argument the tool does not declare is ignored.
        (
            "search_tools",
            json!({"query": "q", "session_id": 5}),
            "query",
            json!("q"),
        ),
        (
            "add_mcp_server",
            json!({"name": "a", "headers": "{\"a\": \"b\"}"}),
            "headers",
            json!({"a": "b"}),
        ),
        (
            "add_mcp_server",
            json!({"name": "a", "enabled": "off"}),
            "enabled",
            json!(false),
        ),
        (
            "import_mcp_server",
            json!({"servers": "[\"a\"]"}),
            "servers",
            json!(["a"]),
        ),
        (
            "set_variable",
            json!({"session_id": "s", "name": "x", "value": "[\"a\"]"}),
            "value",
            json!(["a"]),
        ),
        // Text that reads as a number, and each plain JSON type, keeps its type.
        (
            "set_variable",
            json!({"session_id": "s", "name": "x", "value": "5"}),
            "value",
            json!("5"),
        ),
        (
            "set_variable",
            json!({"session_id": "s", "name": "x", "value": 5.0}),
            "value",
            json!(5.0),
        ),
        (
            "set_variable",
            json!({"session_id": "s", "name": "x", "value": true}),
            "value",
            json!(true),
        ),
    ] {
        let daemon = start_daemon(vec![Response::json(200, json!({"success": true}))])?;
        let home = tempfile::tempdir()?;
        let mut gmcp = Gmcp::spawn(&daemon.url(), home.path())?;
        daemon.wait_for_requests(1);
        gmcp.initialize()?;
        let result = gmcp.call_tool(tool, arguments.clone())?;
        assert_eq!(result["isError"], false, "{tool} {arguments}: {result}");
        let requests = daemon.requests();
        let request = requests.last().context("a sent request")?;
        assert_eq!(request.body[key], sent, "{tool} {arguments}");
    }
    Ok(())
}

#[test]
fn underscored_number_text_is_read_like_python() -> Result<()> {
    let daemon = start_daemon(
        (0..32)
            .map(|_| Response::json(200, json!({"success": true})))
            .collect(),
    )?;
    let home = tempfile::tempdir()?;
    let mut gmcp = Gmcp::spawn(&daemon.url(), home.path())?;
    daemon.wait_for_requests(1);
    gmcp.initialize()?;
    for (key, text, sent) in [
        ("top_k", "1_0", json!(10)),
        ("top_k", " -1_0_0 ", json!(-100)),
        ("top_k", "1_0.0", json!(10)),
        ("min_similarity", "1_0", json!(10.0)),
        ("min_similarity", "1_0.5", json!(10.5)),
    ] {
        let result = gmcp.call_tool("search_tools", json!({"query": "q", key: text}))?;
        assert_eq!(result["isError"], false, "{key} {text:?}: {result}");
        let requests = daemon.requests();
        let request = requests.last().context("a sent request")?;
        assert_eq!(request.body[key], sent, "{key} {text:?}");
    }
    let sent = request_targets(&daemon).len();
    for (key, text) in [
        ("top_k", "_1"),
        ("top_k", "1_"),
        ("top_k", "1__0"),
        ("top_k", "+_1"),
        ("top_k", "1.0_0"),
        ("min_similarity", "_1"),
        ("min_similarity", "1_"),
        ("min_similarity", "1__0"),
        // Python trims an underscored integer and refuses an underscored fraction with padding.
        ("min_similarity", " 1_0 "),
    ] {
        let result = gmcp.call_tool("search_tools", json!({"query": "q", key: text}))?;
        assert_eq!(result["isError"], true, "{key} {text:?}: {result}");
    }
    assert_eq!(request_targets(&daemon).len(), sent);
    Ok(())
}

#[test]
fn padded_session_ids_are_refused_and_send_nothing() -> Result<()> {
    let daemon = start_daemon(
        (0..64)
            .map(|_| Response::json(200, json!({"success": true})))
            .collect(),
    )?;
    let home = tempfile::tempdir()?;
    let mut gmcp = Gmcp::spawn(&daemon.url(), home.path())?;
    daemon.wait_for_requests(1);
    gmcp.initialize()?;
    for (tool, arguments) in [
        ("list_mcp_servers", json!({})),
        ("list_tools", json!({"server_name": "a"})),
        ("list_tools", json!({"server_name": ""})),
        (
            "get_tool_schema",
            json!({"server_name": "a", "tool_name": "b"}),
        ),
        ("call_tool", json!({"server_name": "a", "tool_name": "b"})),
    ] {
        for (session, shown) in [
            (" 5 ", " 5 "),
            (" 5", " 5"),
            ("5 ", "5 "),
            (" ", " "),
            ("\t5", "\\t5"),
            ("5\n", "5\\n"),
        ] {
            let mut arguments = arguments.clone();
            arguments["session_id"] = json!(session);
            assert_eq!(
                canonical(gmcp.call_tool(tool, arguments.clone())?),
                local_refusal(&format!("Illegal header value b'{shown}'")),
                "{tool} {arguments}"
            );
        }
    }
    // The dot segment is refused first.
    let arguments = json!({"server_name": "..", "session_id": " 5 "});
    assert_eq!(
        canonical(gmcp.call_tool("list_tools", arguments)?),
        local_refusal("server_name must name one server")
    );
    // `call_tool` looks up the tool budgets before it builds the call, as Python does, and
    // reads the runtime config once with that first lookup.
    let mut sent = request_targets(&daemon);
    sent.retain(|target| !GMCP_LOOKUPS.contains(&target.as_str()));
    assert!(sent.is_empty(), "{sent:?}");
    Ok(())
}

#[test]
fn padded_project_ids_are_refused_and_send_nothing() -> Result<()> {
    let daemon = start_daemon(
        (0..8)
            .map(|_| Response::json(200, json!({"success": true})))
            .collect(),
    )?;
    let home = tempfile::tempdir()?;
    let mut gmcp = Gmcp::spawn(&daemon.url(), home.path())?;
    daemon.wait_for_requests(1);
    gmcp.initialize()?;
    for (project, shown) in [(" 5 ", " 5 "), ("5\t", "5\\t"), (" ", " ")] {
        let arguments = json!({"server_name": "a", "tool_name": "b", "project_id": project});
        assert_eq!(
            canonical(gmcp.call_tool("call_tool", arguments)?),
            local_refusal(&format!("Illegal header value b'{shown}'")),
            "{project:?}"
        );
    }
    let mut sent = request_targets(&daemon);
    sent.retain(|target| !GMCP_LOOKUPS.contains(&target.as_str()));
    assert!(sent.is_empty(), "{sent:?}");
    Ok(())
}

/// The method and raw request-target of each daemon request, without its query string.
fn request_targets(daemon: &StubDaemon) -> Vec<String> {
    daemon
        .requests()
        .into_iter()
        .filter(|request| {
            !request.path.starts_with("/api/mcp/bridge/ready") && request.path != "/api/health"
        })
        .map(|request| {
            let path = request
                .path
                .split_once('?')
                .map_or(request.path.as_str(), |(path, _)| path);
            format!("{} {path}", request.method)
        })
        .collect()
}

#[test]
fn server_names_stay_one_path_segment() -> Result<()> {
    let ok = || Response::json(200, json!({"success": true, "tools": []}));

    {
        let daemon = start_daemon(vec![ok(), ok(), ok()])?;
        let home = tempfile::tempdir()?;
        let mut gmcp = Gmcp::spawn(&daemon.url(), home.path())?;
        daemon.wait_for_requests(1);
        gmcp.initialize()?;
        gmcp.call_tool("remove_mcp_server", json!({"name": "../../projects/p1"}))?;
        gmcp.call_tool("list_tools", json!({"server_name": "a/../b"}))?;
        assert_eq!(
            request_targets(&daemon),
            [
                "DELETE /api/mcp/servers/..%2F..%2Fprojects%2Fp1",
                "GET /api/mcp/servers",
                "GET /api/mcp/a%2F..%2Fb/tools",
            ]
        );
    }

    {
        let daemon = start_daemon((0..5).map(|_| ok()).collect())?;
        let home = tempfile::tempdir()?;
        let mut gmcp = Gmcp::spawn(&daemon.url(), home.path())?;
        daemon.wait_for_requests(1);
        gmcp.initialize()?;
        for (tool, key, name) in [
            ("remove_mcp_server", "name", ".."),
            ("remove_mcp_server", "name", "."),
            ("remove_mcp_server", "name", ""),
            ("list_tools", "server_name", ".."),
            ("list_tools", "server_name", "."),
        ] {
            let answer = gmcp.call_tool(tool, json!({key: name}))?;
            assert_eq!(
                canonical(answer),
                local_refusal(&format!("{key} must name one server")),
                "{tool} {name:?}"
            );
        }
        assert!(request_targets(&daemon).is_empty());
    }

    {
        let daemon = start_daemon(vec![
            Response::json(
                200,
                json!({
                    "success": true,
                    "mcp_servers": {"": {}, "..": {}, ".": {}, "tasks": {}},
                }),
            ),
            ok(),
            ok(),
        ])?;
        let home = tempfile::tempdir()?;
        let mut gmcp = Gmcp::spawn(&daemon.url(), home.path())?;
        daemon.wait_for_requests(1);
        gmcp.initialize()?;
        gmcp.call_tool("list_tools", json!({"server_name": ""}))?;
        assert_eq!(
            request_targets(&daemon),
            [
                "GET /api/admin/status",
                "GET /api/mcp/servers",
                "GET /api/mcp/tasks/tools",
            ]
        );
    }
    Ok(())
}
