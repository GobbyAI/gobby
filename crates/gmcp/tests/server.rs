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
/// The wire cases capture the Python wrapper against this port, so it stays fixed.
const FIXTURE_DAEMON_PORT: u16 = 61040;

fn fixture(text: &str) -> Result<Value> {
    serde_json::from_str(text).context("fixture is valid JSON")
}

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

    TcpListener::bind(("127.0.0.1", FIXTURE_DAEMON_PORT))
        .context("the fixture port must be free for the unavailable case")?;
    let down_home = tempfile::tempdir()?;
    let mut down = Gmcp::spawn(
        &format!("http://localhost:{FIXTURE_DAEMON_PORT}"),
        down_home.path(),
    )?;
    down.initialize()?;
    let unavailable = down.call_tool("list_mcp_servers", json!({}))?;
    assert_eq!(
        canonical(unavailable),
        canonical(calls["daemon_unavailable"].clone())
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
            let id = gmcp.request("tools/call", json!({"name": tool, "arguments": arguments}))?;
            let response = gmcp.messages.recv_timeout(RESPONSE_TIMEOUT)?;
            assert_eq!(response["id"], id, "invalid input response identity");
            assert_eq!(response["error"]["code"], -32602, "invalid params code");
            let error = response["error"]["message"]
                .as_str()
                .context("invalid input error message")?;
            assert!(
                error.contains("session_id must name one session"),
                "{error}"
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
        let arguments = json!({"session_id": "target-session", "name": "x", "value": 1});
        gmcp.call_tool("set_variable", arguments.clone())?;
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
        for request in &requests {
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
        for (tool, arguments) in [
            ("remove_mcp_server", json!({"name": ".."})),
            ("remove_mcp_server", json!({"name": "."})),
            ("remove_mcp_server", json!({"name": ""})),
            ("list_tools", json!({"server_name": ".."})),
            ("list_tools", json!({"server_name": "."})),
        ] {
            let error = gmcp
                .call_tool(tool, arguments)
                .expect_err("a dot-only or empty name must be refused");
            assert!(
                error.to_string().contains("must name one server"),
                "{error}"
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
