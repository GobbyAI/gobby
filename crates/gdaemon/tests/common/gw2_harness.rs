#![cfg(unix)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufRead as _, BufReader, ErrorKind, Read as _, Seek as _, Write as _};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::process::parent_id;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::session_credential::{self, SessionCredential, cli_pid_key};
use gobby_daemon::lifecycle::worker_handshake::RunnerMode;
use gobby_daemon::mcp::routing::ToolKey;
use gobby_daemon::mcp::surface::GatewayMount;
use gobby_daemon::mcp_client::PoolConfig;
use gobby_daemon::startup::StartForm;
use gobby_daemon::startup::readiness::{ProbeError, ReadinessConfig, ReadinessProbes};
use gobby_templates::sync::mcp_templates::{McpTemplateScan, sync_bundled_mcp_templates};
use gobby_test_support::credentials::{
    AgentTokenClaims, CAPABILITY_SIGNING_KEY_FILENAME, mint_agent_token, mint_session_token,
    write_capability_signing_key,
};
use gobby_test_support::full_daemon::{FullDaemon, FullDaemonError, SeedContext, checkout_python};
use gobby_test_support::http_sender::{Credentials, agent, send_case};
use serde_json::{Value, json};

use crate::full_daemon::python_seed;

const GDAEMON: &str = env!("CARGO_BIN_EXE_gdaemon");
const REPO_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
const RUNNER_TEST: &str = "mcp_gw2_harness::lists_tools_from_a_seeded_stdio_server";
/// The echo fixture stdio server every harness seeds unless told not to.
pub const FIXTURE_NAME: &str = "fixture-echo";
pub const NATIVE_EXTERNAL_FIXTURE: &str = "native-external-fixture";
pub const LEG_FREE_EXTERNAL_FIXTURE: &str = "leg-free-external-fixture";
const GLOBAL_PROJECT_ID: &str = "00000000-0000-0000-0000-000000000002";
/// The project and machine the seed's operator key and runtime rows use.
pub const SEED_PROJECT_ID: &str = "00000000-0000-0000-0000-000000000e2e";
pub const SEED_MACHINE_ID: &str = "21000000-0000-4000-8000-000000000002";
/// The variable the launcher sets to serve `/mcp` through the native gateway mount.
const MOUNT_VARIABLE: &str = "GOBBY_FIXTURE_NATIVE_MOUNT";

/// An HTTP answer: its status, headers and body.
pub type HttpAnswer = (u16, Vec<(String, String)>, String);

/// The variable the launcher sets to the `server:tool` keys to compile Native, comma-separated.
/// Only this test binary reads it; the serve entry takes the keys as an argument.
const NATIVE_TOOLS_VARIABLE: &str = "GOBBY_FIXTURE_NATIVE_TOOLS";
/// The worker bootstrap that records every policy op and before-tool pass.
pub const POLICY_PROBE_BOOTSTRAP: &str = "tests/fixtures/gw2_policy_probe_bootstrap.py";
/// The file that bootstrap writes once a periodic op reaches a ready worker. The daemon sends
/// periodic ops only on the worker exchange it has published, so a policy pass can be
/// evaluated.
const WORKER_ATTACHED: &str = "gw2-worker-attached";
/// How long the backend may take to become ready after the front door is.
const BACKEND_READY: Duration = Duration::from_secs(240);
/// The protocol version the harness's `/mcp` client speaks.
const PROTOCOL: &str = "2025-06-18";
/// The JSON-RPC id of the gmcp driver's one `tools/call`, the recorder's call id.
const STDIO_CALL_ID: u64 = 2;
/// How long one whole gmcp driver exchange may take, from the spawn to the reply.
pub const STDIO_REPLY: Duration = Duration::from_secs(120);
/// How long a session token the gmcp driver mints stays valid, in seconds.
const SESSION_TOKEN_TTL: i64 = 3600;
/// The recording stdio server and its one tool.
pub const RECORDING_SERVER: &str = "fixture-recording";
pub const RECORDING_TOOL: &str = "record_payload";
/// The template that adds the recording server under another name.
pub const RECORDING_TEMPLATE: &str = "fixture-recording-template";
/// The variable that makes this binary serve the recording server, naming its directory.
const RECORDING_VARIABLE: &str = "GOBBY_FIXTURE_RECORDING_DIR";
/// The recording server's calls, one line of arguments each, and the file that holds its tool.
const RECORDED_CALLS: &str = "calls.jsonl";
const RECORDING_HOLD: &str = "hold";
/// The Gobby home's store of session-bound credentials, which gmcp reads for its CLI process.
const SESSION_CREDENTIALS_DIR: &str = "session-credentials";

type Configure = Box<dyn FnOnce(&SeedContext<'_>) -> Result<(), String>>;

#[derive(Default)]
pub struct HarnessOptions {
    /// Additional fixture rows and startup settings for the disposable daemon.
    pub configure: Option<Configure>,
    /// Alternate worker bootstrap for cases that instrument the Python worker.
    pub backend_script: Option<&'static str>,
    /// Serves `/mcp` through the Native mount. The alternate fixture uses Proxy.
    pub native_mount: bool,
    /// Adds the fixture stdio server through the MCP add route while the harness starts, which
    /// connects it, instead of seeding a row that the first request connects lazily.
    pub connect_fixture: bool,
}

pub struct GatewayHarness {
    daemon: FullDaemon,
    database_url: String,
    _launcher: tempfile::TempDir,
}

impl GatewayHarness {
    pub fn start(options: HarnessOptions) -> Self {
        Self::start_with_native_tools(options, &[])
    }

    /// Start the actual daemon executable with its compiled routing defaults.
    pub fn start_production(options: HarnessOptions) -> Self {
        Self::started(Self::launch(options, None, None))
    }

    /// [`GatewayHarness::start`] with each `server:tool` key in `native_tools` compiled Native.
    pub fn start_with_native_tools(options: HarnessOptions, native_tools: &[&str]) -> Self {
        Self::started(Self::launch(options, Some(native_tools), None))
    }

    /// [`GatewayHarness::start_with_native_tools`] with `programs` ahead of the daemon's PATH.
    pub fn start_with_programs(
        options: HarnessOptions,
        native_tools: &[&str],
        programs: &Path,
    ) -> Self {
        Self::started(Self::launch(options, Some(native_tools), Some(programs)))
    }

    fn started(harness: Result<Self, FullDaemonError>) -> Self {
        match harness {
            Ok(harness) => harness,
            Err(error @ (FullDaemonError::Guard(_) | FullDaemonError::Database(_))) => {
                panic!("GW-2 harness needs the isolated test hub: {error}")
            }
            Err(error) => panic!("start the isolated Rust runner: {error}"),
        }
    }

    pub fn try_start_with_native_tools(
        options: HarnessOptions,
        native_tools: &[&str],
    ) -> Result<Self, FullDaemonError> {
        Self::launch(options, Some(native_tools), None)
    }

    fn launch(
        options: HarnessOptions,
        native_tools: Option<&[&str]>,
        programs: Option<&Path>,
    ) -> Result<Self, FullDaemonError> {
        if let Some(dir) = std::env::var_os(RECORDING_VARIABLE) {
            run_recording_server(Path::new(&dir));
        }
        if std::env::var("GOBBY_FIXTURE_RUNNER").as_deref() == Ok("1") {
            run_rust_daemon();
        }

        let launcher = tempfile::tempdir().expect("create the Rust runner launcher directory");
        let script = launcher.path().join("serve");
        if let Some(native_tools) = native_tools {
            let executable = std::env::current_exe().expect("locate the integration test binary");
            let executable = executable.to_str().expect("test binary path is UTF-8");
            let quoted = executable.replace('\'', "'\\''");
            let mount = if options.native_mount {
                format!("{MOUNT_VARIABLE}=1 ")
            } else {
                String::new()
            };
            let native_tools = native_tools.join(",");
            let launch = format!(
                "#!/bin/sh\n{mount}{NATIVE_TOOLS_VARIABLE}='{native_tools}' GOBBY_FIXTURE_RUNNER=1 \
                 exec '{quoted}' --exact {RUNNER_TEST} --nocapture\n"
            );
            fs::write(&script, launch).expect("write the Rust runner launcher");
            fs::set_permissions(&script, fs::Permissions::from_mode(0o700))
                .expect("make the Rust runner launcher executable");
        }

        let connect_fixture = options.connect_fixture;
        let database_url = Arc::new(Mutex::new(String::new()));
        let seen_url = Arc::clone(&database_url);
        let mut builder = FullDaemon::builder(Path::new(GDAEMON), Path::new(REPO_ROOT))
            .environment(|name| match name {
                "GOBBY_HUB_REHEARSAL_PROFILE" => None,
                _ => std::env::var(name).ok(),
            })
            .seed(move |context| {
                *seen_url.lock().expect("the run database URL") = context.database_url.to_owned();
                let key = python_seed(context)?;
                if !connect_fixture {
                    seed_stdio_server(context)?;
                }
                if let Some(configure) = options.configure {
                    configure(context)?;
                }
                Ok(key)
            });
        if native_tools.is_some() {
            builder = builder.serve_binary(&script);
        }
        if let Some(backend_script) = options.backend_script {
            builder = builder.backend_script(backend_script);
        }
        // The front door answers its readiness probe before the worker exchange is published,
        // and a call made in that gap answers "policy evaluation unavailable".
        if options.backend_script == Some(POLICY_PROBE_BOOTSTRAP) {
            builder = builder.ready_on_file(WORKER_ATTACHED);
        }
        if let Some(programs) = programs {
            builder = builder.path_prefix(programs);
        }
        let daemon = builder.start()?;
        let database_url = database_url.lock().expect("the run database URL").clone();
        let harness = Self {
            daemon,
            database_url,
            _launcher: launcher,
        };
        if connect_fixture {
            harness.connect_fixture();
        }
        Ok(harness)
    }

    pub fn get(&self, path: &str) -> (u16, Value) {
        self.request(
            "GET",
            path,
            json!({"Authorization": format!("Bearer {}", self.daemon.operator_key())}),
            Value::Null,
        )
    }

    pub fn request(&self, method: &str, path: &str, headers: Value, body: Value) -> (u16, Value) {
        let request = json!({
            "name": "gateway_fixture_request",
            "request": {"method": method, "path": path, "query": {}, "headers": headers, "body": body},
        });
        let capture = send_case(
            &agent(),
            &self.daemon.front_door(),
            &request,
            &Credentials::default(),
        )
        .expect("the fixture HTTP request completes");
        let response = &capture["response"];
        let status = response["status"].as_u64().expect("a fixture HTTP status");
        (
            u16::try_from(status).expect("status fits in u16"),
            response["body"].clone(),
        )
    }

    /// Opens one `/mcp` session for the operator key: `initialize`, then the initialized
    /// notification. Answers the session id. The front door is ready before the backend, so
    /// `initialize` is retried while it answers 503, for at most [`BACKEND_READY`].
    pub fn mcp_session(&self) -> String {
        let initialize = json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {
                "protocolVersion": PROTOCOL,
                "capabilities": {},
                "clientInfo": {"name": "gw2-harness", "version": "1"},
            },
        });
        let deadline = Instant::now() + BACKEND_READY;
        let (status, headers, body) = loop {
            let answered = self.mcp_post(None, &initialize);
            if answered.0 != 503 || Instant::now() >= deadline {
                break answered;
            }
            std::thread::sleep(Duration::from_millis(500));
        };
        assert_eq!(status, 200, "initialize answered {body}");
        let session = header(&headers, "mcp-session-id").expect("initialize names a session");
        let (status, _, body) = self.mcp_post(
            Some(&session),
            &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        );
        assert!(
            status < 300,
            "the initialized notification answered {status}: {body}"
        );
        session
    }

    /// Calls meta-tool `name` with `arguments` in `/mcp` session `session`, and answers the
    /// JSON-RPC result.
    pub fn mcp_tool(&self, session: &str, name: &str, arguments: Value) -> Value {
        let (status, _, body) = self.mcp_post(
            Some(session),
            &json!({
                "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": {"name": name, "arguments": arguments},
            }),
        );
        assert_eq!(status, 200, "tools/call {name} answered {body}");
        body.lines()
            .find_map(|line| line.strip_prefix("data:"))
            .map(str::trim)
            .or_else(|| Some(body.trim()).filter(|text| text.starts_with('{')))
            .and_then(|data| serde_json::from_str::<Value>(data).ok())
            .map_or(Value::Null, |message| message["result"].clone())
    }

    /// One `/mcp` POST through the front door, as an MCP client sends it.
    fn mcp_post(
        &self,
        session: Option<&str>,
        body: &Value,
    ) -> (u16, Vec<(String, String)>, String) {
        let mut headers = format!(
            "accept: application/json, text/event-stream\r\nmcp-protocol-version: {PROTOCOL}\r\n"
        );
        if let Some(session) = session {
            headers.push_str(&format!("mcp-session-id: {session}\r\n"));
        }
        self.post("/mcp", &headers, body, None)
    }

    /// One operator JSON POST, as [`GatewayHarness::send_post`] sends it.
    fn post(
        &self,
        path: &str,
        headers: &str,
        body: &Value,
        deadline: Option<Instant>,
    ) -> (u16, Vec<(String, String)>, String) {
        let headers = format!(
            "authorization: Bearer {}\r\n{headers}",
            self.daemon.operator_key()
        );
        self.send_post(path, &headers, body, deadline)
    }

    /// One JSON POST of `body` to `path` through the front door with exactly `headers`, the
    /// credential among them, answered as its status and its body text.
    pub fn post_with(
        &self,
        path: &str,
        headers: &[(&'static str, String)],
        body: &Value,
    ) -> (u16, String) {
        self.post_with_deadline(path, headers, body, None)
    }

    pub fn post_with_deadline(
        &self,
        path: &str,
        headers: &[(&'static str, String)],
        body: &Value,
        deadline: Option<Instant>,
    ) -> (u16, String) {
        let lines: String = headers
            .iter()
            .map(|(name, value)| format!("{name}: {value}\r\n"))
            .collect();
        let (status, _, body) = self.send_post(path, &lines, body, deadline);
        (status, body)
    }

    /// One JSON POST of `body` to `path` through the front door, with the header lines
    /// `headers`, each ending in CRLF. Each read waits at most 120 s. With a `deadline`,
    /// the connect, the write and every read wait only for the time left before it, and a
    /// response that is not complete by the deadline panics as a deadline failure.
    fn send_post(
        &self,
        path: &str,
        headers: &str,
        body: &Value,
        deadline: Option<Instant>,
    ) -> (u16, Vec<(String, String)>, String) {
        let read_wait = Duration::from_secs(120);
        // The time left before `deadline`; a deadline already reached fails the request.
        let left = |deadline: Instant, step: &str| {
            deadline
                .checked_duration_since(Instant::now())
                .filter(|left| !left.is_zero())
                .unwrap_or_else(|| panic!("POST {path} reached its deadline before the {step}"))
        };
        let front_door = self.daemon.front_door();
        let authority = front_door
            .strip_prefix("http://")
            .expect("the front door is plain HTTP")
            .trim_end_matches('/')
            .to_owned();
        let payload = body.to_string();
        let request = format!(
            "POST {path} HTTP/1.1\r\nhost: {authority}\r\n\
             content-type: application/json\r\n{headers}content-length: {}\r\n\
             connection: close\r\n\r\n{payload}",
            payload.len()
        );
        let mut stream = match deadline {
            Some(deadline) => {
                let address: SocketAddr = authority.parse().expect("the front door is an address");
                TcpStream::connect_timeout(&address, left(deadline, "connect"))
            }
            None => TcpStream::connect(&authority),
        }
        .expect("connect to the front door");
        match deadline {
            Some(deadline) => {
                let mut unsent = request.as_bytes();
                while !unsent.is_empty() {
                    stream
                        .set_write_timeout(Some(left(deadline, "write")))
                        .expect("a write timeout");
                    match stream.write(unsent) {
                        Ok(0) => panic!("POST {path} request: the front door accepted no bytes"),
                        Ok(sent) => unsent = &unsent[sent..],
                        Err(error) if error.kind() == ErrorKind::Interrupted => {}
                        Err(error) => panic!("write the POST {path} request: {error}"),
                    }
                }
            }
            None => stream
                .write_all(request.as_bytes())
                .expect("write the POST request"),
        }
        let mut reader = BufReader::new(stream);
        let mut raw = Vec::new();
        loop {
            let wait = deadline.map_or(read_wait, |deadline| read_wait.min(left(deadline, "read")));
            reader
                .get_ref()
                .set_read_timeout(Some(wait))
                .expect("a read timeout");
            let chunk = match reader.fill_buf() {
                Ok(chunk) => chunk,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => panic!("read the POST {path} response: {error}"),
            };
            if chunk.is_empty() {
                break;
            }
            let read = chunk.len();
            raw.extend_from_slice(chunk);
            reader.consume(read);
        }
        if let Some(deadline) = deadline {
            assert!(
                Instant::now() < deadline,
                "POST {path} completed after its deadline"
            );
        }
        parse_response(&raw)
    }

    /// One `method` request to `/mcp`, as [`GatewayHarness::exchange`] sends it.
    pub fn mcp_exchange(
        &self,
        method: &str,
        headers: &[(&'static str, String)],
        body: Option<&Value>,
        wait: Duration,
    ) -> Option<HttpAnswer> {
        self.exchange(method, "/mcp", headers, body, wait)
    }

    /// One `method` request to `target` through the front door with an MCP client's headers
    /// and `headers`, the credential among them. `None` when the answer is not whole within
    /// `wait`; an open stream answers with its status and headers as soon as they are there.
    pub fn exchange(
        &self,
        method: &str,
        target: &str,
        headers: &[(&'static str, String)],
        body: Option<&Value>,
        wait: Duration,
    ) -> Option<HttpAnswer> {
        let deadline = Instant::now() + wait;
        let front_door = self.daemon.front_door();
        let authority = front_door
            .strip_prefix("http://")
            .expect("the front door is plain HTTP")
            .trim_end_matches('/');
        let payload = body.map(Value::to_string).unwrap_or_default();
        let lines: String = headers
            .iter()
            .map(|(name, value)| format!("{name}: {value}\r\n"))
            .collect();
        let request = format!(
            "{method} {target} HTTP/1.1\r\nhost: {authority}\r\ncontent-type: application/json\r\n\
             accept: application/json, text/event-stream\r\nmcp-protocol-version: {PROTOCOL}\r\n\
             {lines}content-length: {}\r\nconnection: close\r\n\r\n{payload}",
            payload.len()
        );
        let mut stream = TcpStream::connect(authority).expect("connect to the front door");
        stream
            .write_all(request.as_bytes())
            .expect("write the request");
        let mut raw = Vec::new();
        let mut chunk = [0; 4096];
        loop {
            let left = deadline
                .checked_duration_since(Instant::now())
                .filter(|left| !left.is_zero())?;
            stream.set_read_timeout(Some(left)).expect("a read timeout");
            match stream.read(&mut chunk) {
                Ok(0) => return Some(parse_response(&raw)),
                Ok(read) => raw.extend_from_slice(&chunk[..read]),
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error)
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    return None;
                }
                Err(error) => panic!("read the {method} response: {error}"),
            }
            if method == "GET" && raw.windows(4).any(|window| window == b"\r\n\r\n") {
                let answer = parse_response(&raw);
                if header(&answer.1, "content-length").is_none() {
                    return Some(answer);
                }
            }
        }
    }

    /// Adds the fixture stdio server through the MCP add route, which connects it before it
    /// answers. The front door is ready before the backend, so the add is retried while it
    /// answers 503. Every attempt, retries and reads included, ends by [`BACKEND_READY`].
    fn connect_fixture(&self) {
        let repo_root = Path::new(REPO_ROOT);
        let (command, args) = stdio_fixture(&checkout_python(repo_root), repo_root);
        let add = json!({
            "name": FIXTURE_NAME,
            "transport": "stdio",
            "command": command,
            "args": args,
            "project_id": GLOBAL_PROJECT_ID,
        });
        let deadline = Instant::now() + BACKEND_READY;
        let (status, _, body) = loop {
            let answered = self.post("/api/mcp/servers", "", &add, Some(deadline));
            if answered.0 != 503 {
                break answered;
            }
            std::thread::sleep(
                Duration::from_millis(500).min(deadline.saturating_duration_since(Instant::now())),
            );
            if Instant::now() >= deadline {
                break answered;
            }
        };
        assert_eq!(status, 200, "adding the fixture server answered {body}");
        let added: Value = serde_json::from_str(&body).expect("a JSON add answer");
        assert_eq!(
            added["connected"], true,
            "the fixture server did not connect: {added}"
        );
    }

    /// Every record the policy probe bootstrap wrote, in order.
    pub fn policy_log(&self) -> Vec<Value> {
        // `FullDaemon::home` is the run root; the daemon's home is its `home` directory.
        fs::read_to_string(self.daemon.home().join("home").join("gw2-policy.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    /// Every MCP request the Python backend received and every internal tool it ran, as the
    /// policy probe bootstrap recorded them, in order.
    pub fn backend_log(&self) -> Vec<Value> {
        fs::read_to_string(self.gobby_home().join("gw2-backend.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).expect("a JSON backend record"))
            .collect()
    }

    /// Kills the worker the policy probe bootstrap reported holding a decided allow, with its
    /// process group, and waits for gdaemon to launch the next worker generation. Answers the
    /// held worker's process id and its replacement's.
    pub fn replace_held_worker(&self) -> (u32, u32) {
        let held = self.daemon.home().join("home").join("gw2-op-held");
        let deadline = Instant::now() + BACKEND_READY;
        let old: u32 = loop {
            if let Some(pid) = fs::read_to_string(&held)
                .ok()
                .and_then(|pid| pid.trim().parse().ok())
            {
                break pid;
            }
            assert!(Instant::now() < deadline, "the bootstrap held no op");
            std::thread::sleep(Duration::from_millis(50));
        };
        assert_eq!(
            self.daemon.current_worker_pid(),
            Some(old),
            "the held op runs in the worker"
        );
        #[cfg(unix)]
        let old_group = {
            use nix::sys::signal::{Signal, killpg};
            use nix::unistd::{Pid, getpgid, getpgrp};

            let leader = Pid::from_raw(i32::try_from(old).expect("worker PID fits in pid_t"));
            assert!(leader.as_raw() > 1, "worker PID must name one process");
            let group = getpgid(Some(leader))
                .unwrap_or_else(|error| panic!("read the held worker {old}'s group: {error}"));
            assert_eq!(group, leader, "the held worker must lead its own group");
            assert_ne!(
                group,
                getpgrp(),
                "the worker must be outside the test group"
            );
            killpg(group, Signal::SIGKILL)
                .unwrap_or_else(|error| panic!("kill the held worker group {old}: {error}"));
            leader
        };
        #[cfg(not(unix))]
        {
            let killed = std::process::Command::new("kill")
                .args(["-KILL", &format!("-{old}")])
                .status()
                .expect("run kill");
            assert!(killed.success(), "kill the held worker's group");
        }
        loop {
            match self.daemon.current_worker_pid() {
                Some(new) if new != old => {
                    #[cfg(unix)]
                    assert_eq!(
                        nix::unistd::getpgid(Some(old_group)),
                        Err(nix::errno::Errno::ESRCH),
                        "gdaemon must reap held worker {old} before replacing it with {new}"
                    );
                    return (old, new);
                }
                _ => {
                    assert!(Instant::now() < deadline, "gdaemon launched no new worker");
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
    }

    /// The HTTP status and body a `/mcp` `tools/call` of `name` answers.
    pub fn mcp_tool_answer(&self, session: &str, name: &str, arguments: Value) -> (u16, String) {
        let (status, _, body) = self.mcp_post(
            Some(session),
            &json!({
                "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": {"name": name, "arguments": arguments},
            }),
        );
        (status, body)
    }

    /// The run database's URL.
    pub fn database_url(&self) -> &str {
        &self.database_url
    }

    /// The operator key the seed installed.
    pub fn operator_key(&self) -> String {
        self.daemon.operator_key().to_owned()
    }

    /// The per-boot front-door secret the policy probe bootstrap published, waiting for it
    /// for at most [`BACKEND_READY`].
    pub fn front_door_secret(&self) -> String {
        let path = self
            .daemon
            .home()
            .join("home")
            .join("gw2-front-door-secret");
        let deadline = Instant::now() + BACKEND_READY;
        loop {
            match fs::read_to_string(&path) {
                Ok(secret) if !secret.is_empty() => return secret,
                _ if Instant::now() >= deadline => panic!("the bootstrap published no secret"),
                _ => std::thread::sleep(Duration::from_millis(200)),
            }
        }
    }

    /// The loopback address the Python backend serves behind the front door.
    pub fn backend_address(&self) -> SocketAddr {
        let front_door = self.daemon.front_door();
        let port: u16 = front_door
            .trim_end_matches('/')
            .rsplit(':')
            .next()
            .and_then(|port| port.parse().ok())
            .expect("the front door names its port");
        let (http, _) = gobby_core::bootstrap::backend_ports(port, port)
            .expect("the backend ports fit after the offset");
        SocketAddr::from(([127, 0, 0, 1], http))
    }

    /// The sealed daemon's HTTP URL, WebSocket port, home, project directory and PID.
    pub fn replay_target(&self) -> (String, u16, PathBuf, PathBuf, u32) {
        let root = self.daemon.run_root();
        let home = root.join("home");
        let bootstrap = gobby_daemon::serve::load_enabled_bootstrap(&home.join("bootstrap.yaml"))
            .expect("read the sealed bootstrap");
        (
            self.daemon.front_door(),
            bootstrap.websocket_port,
            home,
            root.join("project"),
            self.daemon.daemon_pid(),
        )
    }

    /// Runs `statement` on the run database and answers how many rows it changed.
    pub fn execute(&self, statement: &str, params: &[&(dyn postgres::types::ToSql + Sync)]) -> u64 {
        connect(&self.database_url)
            .expect("connect to the run database")
            .execute(statement, params)
            .expect("write the run database")
    }

    /// Runs `statement` on the run database and answers its rows.
    pub fn query(
        &self,
        statement: &str,
        params: &[&(dyn postgres::types::ToSql + Sync)],
    ) -> Vec<postgres::Row> {
        connect(&self.database_url)
            .expect("connect to the run database")
            .query(statement, params)
            .expect("query the run database")
    }

    pub fn restart(&mut self) {
        self.daemon.request_stop().expect("request fixture stop");
        let status = self
            .daemon
            .wait_exit(Duration::from_secs(60))
            .expect("wait for the fixture to stop")
            .expect("fixture stop within its shutdown budget");
        assert!(status.success(), "fixture stop returned {status}");
        self.daemon.relaunch().expect("relaunch the same fixture");
    }

    pub fn teardown(self) {
        let report = self
            .daemon
            .teardown()
            .expect("teardown the gateway fixture");
        assert!(!report.processes_alive_at_drop);
    }

    /// The gmcp stdio driver over this harness, for the test on the calling thread.
    pub fn gmcp_stdio(self: &Arc<Self>) -> GmcpStdio {
        let test = std::thread::current().name().unwrap_or_default().to_owned();
        GmcpStdio(Arc::clone(self), test)
    }

    /// The daemon's Gobby home, which is also its `HOME`.
    pub fn gobby_home(&self) -> PathBuf {
        self.daemon.home().join("home")
    }

    pub fn recording_server_pid(&self) -> u32 {
        fs::read_to_string(recording_dir(&self.gobby_home()).join("pid"))
            .expect("the recording server wrote its PID")
            .parse()
            .expect("the recorded PID is numeric")
    }

    /// Seeds one project named `name` under a fresh id, as the contract recorder seeds a
    /// case's project: its row, and a checkout under the home whose `.gobby/project.json`
    /// names it. Answers the project.
    fn seeded_project(&self, name: &str) -> SeededProject {
        let id = uuid::Uuid::new_v4().to_string();
        self.execute(
            "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $2)",
            &[&id, &name],
        );
        let checkout = self.gobby_home().join("projects").join(name);
        fs::create_dir_all(checkout.join(".gobby")).expect("create the project checkout");
        fs::write(
            checkout.join(".gobby").join("project.json"),
            json!({"id": id, "name": name}).to_string(),
        )
        .expect("write the checkout's project marker");
        SeededProject { id, checkout }
    }

    /// Seeds one active session in `project`'s project on the seed's machine and answers it
    /// bound: a session token signed with the daemon's capability signing key, as a CLI's
    /// SessionStart hook stores it, and the project's checkout its CLI runs in.
    fn bound_session(&self, project: &SeededProject) -> BoundSession {
        BoundSession {
            credential: self.session_credential(&project.id),
            checkout: project.checkout.clone(),
        }
    }

    /// Seeds one active session in `project_id` on the seed's machine and answers its
    /// session-bound credential.
    pub(crate) fn session_credential(&self, project_id: &str) -> SessionCredential {
        let session_id = self.active_session(project_id);
        SessionCredential {
            token: mint_session_token(
                &self.signing_key(),
                &session_id,
                project_id,
                SEED_MACHINE_ID,
                unix_now(),
                SESSION_TOKEN_TTL,
            ),
            session_id,
            project_id: project_id.to_owned(),
            provider_session_id: String::new(),
        }
    }

    /// Seeds one active session in `project_id` on the seed's machine and answers its id.
    fn active_session(&self, project_id: &str) -> String {
        let session_id = uuid::Uuid::new_v4().to_string();
        self.execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
             VALUES ($1::text::uuid, $2, $3::text::uuid, 'codex', $4::text::uuid, 'active')",
            &[
                &session_id,
                &format!("external-{session_id}"),
                &SEED_MACHINE_ID,
                &project_id,
            ],
        );
        session_id
    }

    /// The daemon's own capability signing key.
    fn signing_key(&self) -> Vec<u8> {
        // The daemon only reads the key; Python's reader creates it on first use, as the
        // contract recorder's session principal did.
        let path = self.gobby_home().join(CAPABILITY_SIGNING_KEY_FILENAME);
        if !path.exists() {
            let mut key = [0u8; 32];
            key[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
            key[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
            write_capability_signing_key(&self.gobby_home(), &key)
                .expect("write the daemon's capability signing key");
        }
        fs::read(&path).expect("read the daemon's capability signing key")
    }

    /// A spawned agent in `project_id`, its run named after an enabled definition that sets no
    /// block list. The daemon sets the session up from that definition on its first call.
    pub fn agent_session(&self, project_id: &str) -> AgentSession {
        const DEFINITION: &str = "synthetic-gateway-agent";
        let agent = self.nameless_agent_session(project_id);
        // A session without a definition runs the rules tagged `default`, so this one selects them.
        let body = json!({
            "name": DEFINITION,
            "prompts": {"agent": "Synthetic gateway seat."},
            "workflows": {"rule_selectors": {"include": ["tag:default"]}},
        });
        self.execute(
            "INSERT INTO agent_definitions (id, name, enabled, source, tags, definition_json)
             SELECT gen_random_uuid(), $1::text, true, 'installed', '[]'::jsonb, $2::jsonb
             WHERE NOT EXISTS (SELECT 1 FROM agent_definitions WHERE name = $1::text)",
            &[&DEFINITION, &body],
        );
        self.execute(
            "UPDATE agent_runs SET agent_name = $1 WHERE id = $2::text::uuid",
            &[&DEFINITION, &agent.run_id],
        );
        agent
    }

    /// A spawned agent in `project_id`: its session and its running agent run, bound to each
    /// other as a spawn binds them, and the run's agent token. The run names no agent.
    pub fn nameless_agent_session(&self, project_id: &str) -> AgentSession {
        let session_id = self.active_session(project_id);
        let run_id = uuid::Uuid::new_v4().to_string();
        self.execute(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                     provider, prompt, status, started_at)
             VALUES ($1::text::uuid, $2::text::uuid, $3::text::uuid, $3::text::uuid,
                     'codex', 'synthetic prompt', 'running', now())",
            &[&run_id, &SEED_MACHINE_ID, &session_id],
        );
        self.bind_run(&run_id, &session_id);
        let now = unix_now();
        let token = mint_agent_token(
            &self.signing_key(),
            &AgentTokenClaims {
                session_id: &session_id,
                project_id,
                machine_id: SEED_MACHINE_ID,
                iat: now,
                exp: now + SESSION_TOKEN_TTL,
                agent_run_id: Some(&run_id),
                managed_execution_id: None,
                kind: Some("agent_run"),
            },
        );
        AgentSession {
            session_id,
            project_id: project_id.to_owned(),
            run_id,
            token,
        }
    }

    /// Names `run_id` as the agent run that owns `session_id`.
    fn bind_run(&self, run_id: &str, session_id: &str) {
        self.execute(
            "UPDATE sessions SET agent_run_id = $1::text::uuid, agent_depth = 1
             WHERE id = $2::text::uuid",
            &[&run_id, &session_id],
        );
    }

    /// Replaces the session of `agent`'s run, as a `/clear` of its pane does: the run's live
    /// binding names a new session in the same project, and the agent keeps its token. Answers
    /// the new session's id.
    pub fn clear(&self, agent: &AgentSession) -> String {
        let successor = self.active_session(&agent.project_id);
        self.bind_run(&agent.run_id, &successor);
        self.execute(
            "UPDATE agent_runs SET child_session_id = $1::text::uuid WHERE id = $2::text::uuid",
            &[&successor, &agent.run_id],
        );
        self.execute(
            "UPDATE sessions SET status = 'expired' WHERE id = $1::text::uuid",
            &[&agent.session_id],
        );
        successor
    }

    /// The committed value of session variable `name` on `session_id`, when it has one.
    pub fn stored_variable(&self, session_id: &str, name: &str) -> Option<Value> {
        let rows = self.query(
            "SELECT (variables->$2)::text FROM session_variables WHERE session_id = $1::text::uuid",
            &[&session_id, &name],
        );
        let text: Option<String> = rows.first()?.get(0);
        text.map(|text| serde_json::from_str(&text).expect("a stored variable is JSON"))
    }

    /// A connection of the harness's own to the run database.
    pub fn connect(&self) -> postgres::Client {
        connect(&self.database_url).expect("connect to the run database")
    }

    /// The break-glass credential the daemon wrote in its Gobby home.
    pub fn break_glass(&self) -> String {
        fs::read_to_string(self.gobby_home().join("break_glass"))
            .expect("the daemon wrote its break-glass credential")
            .trim()
            .to_owned()
    }

    /// The arguments of every call the recording server's tool received, in order.
    pub fn recorded_calls(&self) -> Vec<Value> {
        fs::read_to_string(recording_dir(&self.gobby_home()).join(RECORDED_CALLS))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    /// Holds every call the recording server's tool receives, once it has recorded it, until
    /// the answer is dropped.
    pub fn hold_recording_tool(&self) -> HeldTool {
        let path = recording_dir(&self.gobby_home()).join(RECORDING_HOLD);
        fs::write(&path, "").expect("hold the recording tool");
        HeldTool(path)
    }
}

/// Now, in Unix seconds.
fn unix_now() -> i64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is after the epoch")
        .as_secs();
    i64::try_from(now).expect("the time fits in i64")
}

/// A spawned agent and its token. It has no `Debug` form, so no assertion can print the token.
pub struct AgentSession {
    pub session_id: String,
    pub project_id: String,
    /// The agent run that owns the session.
    pub run_id: String,
    token: String,
}

impl AgentSession {
    pub fn bind_stdio(&self, command: &mut Command) {
        command
            .env("GOBBY_AGENT_RUN_ID", &self.run_id)
            .env("GOBBY_SESSION_ID", &self.session_id)
            .env("GOBBY_PROJECT_ID", &self.project_id)
            .env(gobby_core::local_token::AGENT_API_TOKEN_ENV, &self.token);
    }

    /// The headers the agent's pane sends: its token, project, session and owning run.
    pub fn headers(&self) -> Vec<(&'static str, String)> {
        vec![
            ("authorization", format!("Bearer {}", self.token)),
            ("x-gobby-caller-project-id", self.project_id.clone()),
            ("x-gobby-session-id", self.session_id.clone()),
            ("x-gobby-agent-run-id", self.run_id.clone()),
        ]
    }
}

/// A hold on the recording server's tool, released when dropped.
pub struct HeldTool(PathBuf);

impl Drop for HeldTool {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// The stdio MCP server one exchange runs.
#[derive(Clone, Copy)]
enum StdioServer {
    /// The workspace-built gmcp.
    Gmcp,
    /// Python's stdio MCP server.
    Python,
}

/// A seeded project: its id and its checkout.
#[derive(Clone)]
struct SeededProject {
    id: String,
    checkout: PathBuf,
}

/// A seeded session as its CLI holds it: the session-bound credential, and the checkout of
/// the session's project, where the CLI and its stdio MCP server run.
pub struct BoundSession {
    pub credential: SessionCredential,
    pub checkout: PathBuf,
}

/// Each recorded stdio case and the test responsible for its replay coverage.
pub const STDIO_REPLAYS: [(&str, &str); 11] = [
    (
        "mcp_stdio_gobby_list_tools",
        "http_replay::mcp_session_tests::a_stdio_mcp_case_replays_through_gmcp_and_sends_nothing_over_http",
    ),
    (
        "mcp_stdio_gobby_list_tools_bound",
        "http_replay::mcp_session_tests::bound_stdio_discovery_replays_and_reports_a_response_mismatch",
    ),
    (
        "projects_stdio_init_project",
        "mcp_gw2_stdio::init_project_without_arguments_matches_pythons_validation_error",
    ),
    (
        "projects_stdio_init_project_named",
        "mcp_gw2_stdio::successful_stdio_cases_match_pythons_recordings",
    ),
    (
        "mux_stdio_list_mcp_servers",
        "http_replay::v3_cases_proxy_self_replay",
    ),
    (
        "mux_stdio_add_mcp_server",
        "http_replay::v3_cases_proxy_self_replay",
    ),
    (
        "mux_stdio_remove_mcp_server",
        "http_replay::v3_cases_proxy_self_replay",
    ),
    (
        "mux_stdio_import_mcp_server",
        "http_replay::v3_cases_proxy_self_replay",
    ),
    (
        "mux_stdio_add_mcp_server_unbound",
        "mcp_gw2_stdio::unbound_stdio_cases_omit_only_the_shared_app_server_sentence",
    ),
    (
        "mux_stdio_remove_mcp_server_unbound",
        "mcp_gw2_stdio::unbound_stdio_cases_omit_only_the_shared_app_server_sentence",
    ),
    (
        "mux_stdio_import_mcp_server_unbound",
        "mcp_gw2_stdio::unbound_stdio_cases_omit_only_the_shared_app_server_sentence",
    ),
];

/// The recorded stdio cases this process has replayed.
static REPLAYED: ReplayClaims = ReplayClaims::new();

/// Allows each recorded case one replay through `GmcpStdio`, in its [`STDIO_REPLAYS`] test.
#[derive(Default)]
pub struct ReplayClaims(Mutex<BTreeSet<String>>);

impl ReplayClaims {
    pub const fn new() -> Self {
        Self(Mutex::new(BTreeSet::new()))
    }

    /// Claims the one replay of `case` for `test`.
    pub fn claim(&self, test: &str, case: &str) -> Result<(), String> {
        if !STDIO_REPLAYS.contains(&(case, test)) {
            return Err(format!("{case}: {test:?} is not the test that replays it"));
        }
        let mut claimed = self.0.lock().expect("the claimed replays");
        if !claimed.insert(case.to_owned()) {
            return Err(format!("{case}: {test} replays it a second time"));
        }
        Ok(())
    }
}

/// The gmcp stdio driver: the workspace-built `gmcp` run as a stdio MCP server against one
/// harness daemon, spawned as the contract recorder spawns its stdio wrapper. It names the
/// test it drives gmcp for, which decides the recorded cases it replays.
#[derive(Clone)]
pub struct GmcpStdio(Arc<GatewayHarness>, String);

impl std::fmt::Debug for GmcpStdio {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("GmcpStdio")
            .field(&self.0.daemon.front_door())
            .finish()
    }
}

impl GmcpStdio {
    /// The harness this driver runs gmcp against.
    pub fn harness(&self) -> &GatewayHarness {
        &self.0
    }

    /// Calls stdio tool `name` with `arguments` through one fresh gmcp process and answers
    /// gmcp's JSON-RPC reply to the call. gmcp reads a session-bound credential for its CLI
    /// process, which is this test process: `binding`'s credential is stored for it and gmcp
    /// runs in its checkout when given; otherwise none is stored and gmcp runs in the
    /// daemon's project directory.
    pub fn call(&self, name: &str, arguments: &Value, binding: Option<&BoundSession>) -> Value {
        self.exchange(StdioServer::Gmcp, name, arguments, binding)
    }

    /// [`GmcpStdio::call`] through Python's stdio MCP server, the server gmcp replaces, run by
    /// the checkout's interpreter as the contract recorder runs it.
    pub fn python_call(
        &self,
        name: &str,
        arguments: &Value,
        binding: Option<&BoundSession>,
    ) -> Value {
        self.exchange(StdioServer::Python, name, arguments, binding)
    }

    /// One session seeded in a new project named `name`, bound as its CLI holds it.
    pub fn bound_session_in(&self, name: &str) -> BoundSession {
        let project = self.0.seeded_project(name);
        self.0.bound_session(&project)
    }

    fn exchange(
        &self,
        server: StdioServer,
        name: &str,
        arguments: &Value,
        binding: Option<&BoundSession>,
    ) -> Value {
        let harness = &self.0;
        let home = harness.gobby_home();
        match fs::remove_dir_all(home.join(SESSION_CREDENTIALS_DIR)) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => panic!("clear the session credential store: {error}"),
        }
        let project_dir = harness.daemon.home().join("project");
        let cwd = match binding {
            Some(binding) => {
                session_credential::store(
                    &home,
                    &[cli_pid_key(std::process::id())],
                    &binding.credential,
                )
                .expect("bind the session credential to this process");
                binding.checkout.as_path()
            }
            None => project_dir.as_path(),
        };
        let mut command = match server {
            StdioServer::Gmcp => self.stdio_command(&gmcp_binary(), cwd),
            StdioServer::Python => {
                let python = checkout_python(Path::new(REPO_ROOT));
                let mut command = self.stdio_command(&python, cwd);
                command
                    .args(["-m", "gobby.mcp_proxy.stdio"])
                    .env("PYTHONUNBUFFERED", "1");
                command
            }
        };
        if let Some(binding) = binding {
            command.env("GOBBY_PROJECT_ID", &binding.credential.project_id);
        }
        stdio_exchange(command, name, arguments, STDIO_REPLY)
            .unwrap_or_else(|error| panic!("the {name} call: {error}"))
    }

    /// `program` as a stdio MCP server of this harness, started in `cwd`.
    fn stdio_command(&self, program: &Path, cwd: &Path) -> Command {
        stdio_server(
            program,
            &self.0.gobby_home(),
            cwd,
            &self.0.daemon.front_door(),
        )
    }

    /// Replays one recorded stdio case, given as its raw JSON, as the contract recorder sent
    /// it: its seeds in order, then the call, with the session-bound credential that a
    /// `session:<label>` credential names. An `operator` case binds none, as the recorder's
    /// does. A session principal is seeded in the case's own project, an aliased project is
    /// named `<case>-<alias>`, and an HTTP seed is sent as the operator with its `project_id`
    /// naming the aliased project. Any other seed or credential is refused, and so is a case
    /// this driver's test does not own or has already replayed.
    pub fn replay(&self, case: &Value) -> Result<Value, String> {
        self.replay_with(case, |_, seed| seed(), |_, call| call())
    }

    pub(crate) fn replay_with(
        &self,
        case: &Value,
        mut observe_seed: impl FnMut(&GatewayHarness, &mut dyn FnMut() -> (u16, Value)) -> (u16, Value),
        observe_call: impl FnOnce(&GatewayHarness, &dyn Fn() -> Value) -> Value,
    ) -> Result<Value, String> {
        let harness = &self.0;
        let name = case["name"].as_str().ok_or("a case names itself")?;
        REPLAYED.claim(&self.1, name)?;
        let mut case_project: Option<SeededProject> = None;
        let mut aliases = BTreeMap::new();
        let mut principals = BTreeMap::new();
        for step in case["seed"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
        {
            let Some((kind, body)) = step.as_object().and_then(|step| step.iter().next()) else {
                return Err(format!("{name}: a seed step is not one seed object"));
            };
            match kind.as_str() {
                "project" if body["as"].is_string() => {
                    let alias = body["as"].as_str().unwrap_or_default();
                    let project = harness.seeded_project(&format!("{name}-{alias}"));
                    aliases.insert(alias.to_owned(), project.id);
                }
                "principal" if body["kind"] == "session" => {
                    let label = body["label"].as_str().unwrap_or_default().to_owned();
                    let project = case_project
                        .get_or_insert_with(|| harness.seeded_project(name))
                        .clone();
                    principals.insert(label, harness.bound_session(&project));
                }
                "http" => {
                    let mut sent = body["body"].clone();
                    if sent.get("project_id").is_some() {
                        let projects: Vec<&String> = aliases.values().collect();
                        let [alias] = projects.as_slice() else {
                            return Err(format!(
                                "{name}: an HTTP seed names a project, but the case aliases {} \
                                 projects",
                                projects.len()
                            ));
                        };
                        sent["project_id"] = json!(alias);
                    }
                    if body["credential"] != "operator" {
                        return Err(format!("{name}: an HTTP seed is sent as the operator only"));
                    }
                    let (status, answer) = observe_seed(harness, &mut || {
                        harness.request(
                            body["method"].as_str().unwrap_or("POST"),
                            body["path"].as_str().unwrap_or_default(),
                            json!({"Authorization": format!("Bearer {}", harness.operator_key())}),
                            sent.take(),
                        )
                    });
                    if status >= 300 {
                        return Err(format!("{name}: the HTTP seed answered {status}: {answer}"));
                    }
                }
                other => return Err(format!("{name}: the gmcp driver applies no {other} seed")),
            }
        }
        let binding = match case["credential"].as_str() {
            Some("operator") => None,
            Some(credential) => {
                let label = credential.strip_prefix("session:").ok_or_else(|| {
                    format!("{name}: the gmcp driver binds no {credential} credential")
                })?;
                Some(
                    principals
                        .get(label)
                        .ok_or_else(|| format!("{name}: no seeded session principal {label}"))?,
                )
            }
            None => return Err(format!("{name}: the case names no credential")),
        };
        let invocation = &case["invocation"];
        let tool = invocation["tool"]
            .as_str()
            .ok_or_else(|| format!("{name}: no tool"))?;
        Ok(observe_call(harness, &|| {
            self.call(tool, &invocation["arguments"], binding)
        }))
    }
}

/// `program` as a stdio MCP server of the daemon at `daemon_url`, started in `cwd`: an
/// environment of the Gobby home `home`, the test fence and the daemon's front door only, as
/// the contract recorder starts its stdio wrapper.
pub fn stdio_server(program: &Path, home: &Path, cwd: &Path, daemon_url: &str) -> Command {
    let mut command = Command::new(program);
    command
        .current_dir(cwd)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("GOBBY_HOME", home)
        .env("GOBBY_TEST_PROTECT", "1")
        .env("GOBBY_DAEMON_URL", daemon_url);
    command
}

/// A stdio server's process, killed and reaped when dropped.
struct StdioChild(Child);

impl Drop for StdioChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Starts `command` as a stdio MCP server, sends it `initialize`, the initialized notification
/// and one `tools/call` of `name` with `arguments`, and answers its JSON-RPC reply to the call.
/// The whole exchange, the writes included, has `limit` from the spawn. The server is killed
/// and reaped however the exchange ends; a failure carries what it wrote to stderr.
pub fn stdio_exchange(
    command: Command,
    name: &str,
    arguments: &Value,
    limit: Duration,
) -> Result<Value, String> {
    stdio_call(
        command,
        json!({"name": name, "arguments": arguments}),
        limit,
        |_| {},
    )
}

pub fn stdio_call(
    mut command: Command,
    params: Value,
    limit: Duration,
    on_spawn: impl FnOnce(u32),
) -> Result<Value, String> {
    // A file, because a pipe can fill while the reply is awaited, and a descendant holding its
    // write end can outlive the server.
    let mut stderr = tempfile::tempfile().expect("the stdio server's stderr file");
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(stderr.try_clone().expect("share the stderr file"));
    let deadline = Instant::now() + limit;
    let mut child = StdioChild(command.spawn().expect("spawn the stdio server"));
    on_spawn(child.0.id());
    let reply = stdio_reply(&mut child.0, params, deadline);
    drop(child);
    reply.map_err(|error| {
        let mut written = Vec::new();
        let _ = stderr.rewind();
        let _ = stderr.read_to_end(&mut written);
        format!("{error}:\n{}", String::from_utf8_lossy(&written))
    })
}

/// Sends `child` the messages of one [`stdio_exchange`] and answers its reply by `deadline`.
/// The writes and reads run on their own threads, which end once the child is killed, so
/// neither can hold the exchange past the deadline.
fn stdio_reply(child: &mut Child, params: Value, deadline: Instant) -> Result<Value, String> {
    let stdout = child.stdout.take().expect("the stdio server's stdout");
    let mut stdin = child.stdin.take().expect("the stdio server's stdin");
    let (lines, received) = mpsc::channel();
    let write_failed = lines.clone();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if lines
                .send(line.map_err(|error| format!("read the stdio server's stdout: {error}")))
                .is_err()
            {
                break;
            }
        }
    });
    let messages = [
        json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {
                "protocolVersion": PROTOCOL,
                "capabilities": {},
                "clientInfo": {"name": "gw2-harness", "version": "1"},
            },
        }),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({
            "jsonrpc": "2.0", "id": STDIO_CALL_ID, "method": "tools/call",
            "params": params,
        }),
    ];
    // The thread's result keeps stdin open after the last write, because a stdio server may
    // exit without replying once its stdin closes.
    let _open_stdin = std::thread::spawn(move || {
        let written = messages
            .iter()
            .try_for_each(|message| writeln!(stdin, "{message}"))
            .and_then(|()| stdin.flush());
        if let Err(error) = written {
            let _ = write_failed.send(Err(format!("write to the stdio server's stdin: {error}")));
        }
        stdin
    });
    let time_left = || {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("the stdio server sent no reply before the deadline".to_owned());
        }
        Ok(left)
    };
    loop {
        // Checked on every line: a receive with no time left still answers a queued line.
        match received.recv_timeout(time_left()?) {
            Ok(line) => {
                let message = serde_json::from_str::<Value>(line?.trim()).ok();
                if let Some(message) = message.filter(|m| m["id"] == json!(STDIO_CALL_ID)) {
                    // Receiving and parsing the reply can themselves pass the deadline.
                    time_left()?;
                    return Ok(message);
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err("the stdio server closed its stdout without a reply".to_owned());
            }
        }
    }
}

/// The workspace-built `gmcp` beside this run's `gdaemon`. It is built before the tests run,
/// because a build inside a test waits on the target directory's lock.
pub fn gmcp_binary() -> PathBuf {
    let gmcp = Path::new(GDAEMON).with_file_name("gmcp");
    assert!(
        gmcp.is_file(),
        "build gmcp first: cargo build -p gobby-mcp --bin gmcp"
    );
    gmcp
}

/// Seeds one active agent session row `session_id` on `machine_id` in `project_id`.
pub fn seed_session(
    context: &SeedContext<'_>,
    session_id: &str,
    machine_id: &str,
    project_id: &str,
) -> Result<(), String> {
    seed_session_from(context, session_id, machine_id, project_id, "codex")
}

/// Seeds one active session row `session_id` from `source` on `machine_id` in `project_id`.
pub fn seed_session_from(
    context: &SeedContext<'_>,
    session_id: &str,
    machine_id: &str,
    project_id: &str,
    source: &str,
) -> Result<(), String> {
    connect(context.database_url)?
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
             VALUES ($1::text::uuid, $2, $3::text::uuid, $4, $5::text::uuid, 'active')",
            &[
                &session_id,
                &format!("external-{session_id}"),
                &machine_id,
                &source,
                &project_id,
            ],
        )
        .map(drop)
        .map_err(|error| format!("seed the session row: {error}"))
}

/// Seeds one project row `project_id` named `name`.
pub fn seed_project(context: &SeedContext<'_>, project_id: &str, name: &str) -> Result<(), String> {
    connect(context.database_url)?
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $2)",
            &[&project_id, &name],
        )
        .map(drop)
        .map_err(|error| format!("seed the project row: {error}"))
}

/// Seeds one more global stdio server named `name` running the echo fixture.
pub fn seed_echo_server(context: &SeedContext<'_>, name: &str) -> Result<(), String> {
    seed_stdio_named(context, name)
}

fn connect(url: &str) -> Result<postgres::Client, String> {
    let mut settings: postgres::Config = url
        .parse()
        .map_err(|error| format!("parse the fixture database URL: {error}"))?;
    settings.connect_timeout(Duration::from_secs(5));
    settings
        .connect(postgres::NoTls)
        .map_err(|error| format!("connect to the fixture database: {error}"))
}

fn header(headers: &[(String, String)], name: &str) -> Option<String> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.clone())
}

/// The status, headers and body of one raw HTTP/1.1 response, with a chunked body joined.
fn parse_response(raw: &[u8]) -> (u16, Vec<(String, String)>, String) {
    let end = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .unwrap_or(raw.len());
    let head = String::from_utf8_lossy(&raw[..end]).into_owned();
    let mut lines = head.lines();
    let status = lines
        .next()
        .and_then(|line| line.split(' ').nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
        .collect();
    let mut body = raw.get(end + 4..).unwrap_or_default().to_vec();
    if header(&headers, "transfer-encoding").is_some_and(|value| value.contains("chunked")) {
        body = dechunk(&body);
    }
    (status, headers, String::from_utf8_lossy(&body).into_owned())
}

fn dechunk(mut body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(line_end) = body.windows(2).position(|window| window == b"\r\n") {
        let size = String::from_utf8_lossy(&body[..line_end]);
        let Ok(size) = usize::from_str_radix(size.split(';').next().unwrap_or("").trim(), 16)
        else {
            break;
        };
        let start = line_end + 2;
        if size == 0 || body.len() < start + size {
            break;
        }
        out.extend_from_slice(&body[start..start + size]);
        body = body.get(start + size + 2..).unwrap_or_default();
    }
    out
}

fn seed_stdio_server(context: &SeedContext<'_>) -> Result<(), String> {
    seed_stdio_named(context, FIXTURE_NAME)
}

/// Removes the echo fixture server row the harness seeds, so the daemon's server list holds
/// only what a corpus startup registers. For a `configure` step.
pub fn unseed_echo_server(context: &SeedContext<'_>) -> Result<(), String> {
    connect(context.database_url)?
        .execute("DELETE FROM mcp_servers WHERE name = $1", &[&FIXTURE_NAME])
        .map(drop)
        .map_err(|error| format!("remove the echo fixture row: {error}"))
}

/// Registers `family`'s recorded startup MCP fixtures (the v3 manifest's
/// `startup.<family>.mcp_fixtures`) through the contract recorder's own registration
/// (`tests/contracts/recorder_v3_mcp_fixtures.py`), before the daemon starts as the recorder
/// registers them: each template as a user-owned global row, and each server as a global row
/// expanded from its template. Nothing is launched, so every server stays pending, as the
/// recorded listing shows it; an http server's row names a refused loopback URL in place of
/// the recorder's started fixture. For a `configure` step.
pub fn seed_recorded_fixtures(context: &SeedContext<'_>, family: &str) -> Result<(), String> {
    let manifest = context.repo_root.join("tests/contracts/v3/manifest.json");
    let manifest: Value = serde_json::from_slice(
        &fs::read(&manifest).map_err(|error| format!("read the v3 manifest: {error}"))?,
    )
    .map_err(|error| format!("parse the v3 manifest: {error}"))?;
    let block = &manifest["startup"][family]["mcp_fixtures"];
    if !block.is_array() {
        return Err(format!(
            "the v3 manifest's {family} startup has no MCP fixtures"
        ));
    }
    run_recorded_seed(context, RECORDED_FIXTURES_SCRIPT, &block.to_string())
}

/// Adds the recorder's stdio server `name` as a global row that launches: the checkout's
/// interpreter running the recorder's scripted server on its script. For a `configure` step.
#[cfg(feature = "mcp-fixture")]
pub fn seed_recorded_stdio_server(context: &SeedContext<'_>, name: &str) -> Result<(), String> {
    run_recorded_seed(context, RECORDED_STDIO_SCRIPT, name)
}

/// Sends provider hooks to Python, with Memory beside them: native Memory needs native hooks.
/// For a `configure` step.
pub fn route_hooks_to_python(context: &SeedContext<'_>) -> Result<(), String> {
    run_recorded_seed(context, HOOKS_TO_PYTHON_SCRIPT, "proxy")
}

const HOOKS_TO_PYTHON_SCRIPT: &str = r#"
import os
import sys
from pathlib import Path

from gobby.config.bootstrap_io import update_bootstrap_yaml


def route(data):
    routes = data.setdefault("front_door", {}).setdefault("routes", {})
    routes["hooks"] = routes["memory"] = sys.argv[1]


update_bootstrap_yaml(Path(os.environ["GOBBY_HOME"]) / "bootstrap.yaml", route)
"#;

fn run_recorded_seed(
    context: &SeedContext<'_>,
    script: &str,
    argument: &str,
) -> Result<(), String> {
    let output = Command::new(context.python)
        .arg("-c")
        .arg(script)
        .arg(argument)
        .current_dir(context.repo_root)
        .env_clear()
        .env("SEED_DATABASE_URL", context.database_url)
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("HOME", context.home)
        .env("GOBBY_HOME", context.home)
        .env("GOBBY_TEST_PROTECT", "1")
        .env("PYTHONPATH", context.repo_root.join("src"))
        .output()
        .map_err(|error| format!("run the recorded fixture seed: {error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "the recorded fixture seed exited with {}:\n{}{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ))
    }
}

/// The recorded fixture seed: the contract recorder's template and server registration over
/// the run database, for the fixture block in `argv[1]`.
const RECORDED_FIXTURES_SCRIPT: &str = r#"
import json
import os
import sys

from gobby.storage.hub.postgres import PostgresHubDatabase
from tests.contracts import recorder_v3_mcp_fixtures as fixtures

db = PostgresHubDatabase(os.environ["SEED_DATABASE_URL"])
entries = fixtures._entries(json.loads(sys.argv[1]))
templates = fixtures._register_templates(db, entries)
for entry in entries:
    url = None if entry.transport == "stdio" else "http://127.0.0.1:9/mcp"
    fixtures._register(db, entry, url, templates)
"#;

/// The launching seed: the server named in `argv[1]`, whose script carries its name with
/// underscores, through the product's own insert.
#[cfg(feature = "mcp-fixture")]
const RECORDED_STDIO_SCRIPT: &str = r#"
import os
import sys

from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.storage.mcp import LocalMCPManager
from gobby.storage.projects import GLOBAL_PROJECT_ID
from tests.contracts import recorder_v3_mcp_fixtures as fixtures

name = sys.argv[1]
script = fixtures.SCRIPTS_DIR / (name.replace("-", "_") + ".json")
row = LocalMCPManager(PostgresHubDatabase(os.environ["SEED_DATABASE_URL"])).insert_server(
    name=name,
    transport="stdio",
    project_id=GLOBAL_PROJECT_ID,
    command=sys.executable,
    args=["-I", str(fixtures.STDIO_SERVER), str(script)],
)
if row is None:
    sys.exit(f"the server {name} exists")
"#;

/// The echo fixture's stdio command and arguments: the checkout's interpreter running the
/// fixture script.
fn stdio_fixture(python: &Path, repo_root: &Path) -> (String, Value) {
    let script = repo_root.join("tests/fixtures/mcp_stdio_echo_server.py");
    (python.to_string_lossy().into_owned(), json!([script]))
}

fn seed_stdio_named(context: &SeedContext<'_>, name: &str) -> Result<(), String> {
    let mut db = connect(context.database_url)?;
    let (command, args) = stdio_fixture(context.python, context.repo_root);
    let args = args.to_string();
    let id = uuid::Uuid::new_v4().to_string();
    db.execute(
        "INSERT INTO mcp_servers (id, name, project_id, transport, command, args)
         VALUES ($1::text::uuid, $2, $3::text::uuid, 'stdio', $4, $5::text::jsonb)",
        &[&id, &name, &GLOBAL_PROJECT_ID, &command, &args],
    )
    .map_err(|error| format!("seed the stdio fixture: {error}"))?;
    Ok(())
}

/// Where the recording server keeps its launcher, its calls and its hold, under the Gobby
/// home `home`.
fn recording_dir(home: &Path) -> PathBuf {
    home.join("fixture-recording")
}

/// Seeds the recording server as a global stdio server. Its one tool, [`RECORDING_TOOL`],
/// records each call's arguments, waits while the harness holds it, and echoes `payload`. For a
/// `configure` step.
pub fn seed_recording_server(context: &SeedContext<'_>) -> Result<(), String> {
    let dir = recording_dir(context.home);
    fs::create_dir_all(&dir).map_err(|error| format!("create the recording server: {error}"))?;
    let quoted = |path: &Path| format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"));
    let executable = std::env::current_exe()
        .map_err(|error| format!("locate the integration test binary: {error}"))?;
    let launcher = dir.join("serve");
    // The test harness writes its own lines to standard output, which is dropped. The server
    // writes the protocol to standard error, which is the client's end of standard output: this
    // binary closes every other descriptor it inherits.
    fs::write(
        &launcher,
        format!(
            "{RECORDING_VARIABLE}={} exec {} --exact {RUNNER_TEST} --nocapture 2>&1 1>/dev/null\n",
            quoted(&dir),
            quoted(&executable)
        ),
    )
    .map_err(|error| format!("write the recording server's launcher: {error}"))?;
    connect(context.database_url)?
        .execute(
            "INSERT INTO mcp_servers (id, name, project_id, transport, command, args)
             VALUES ($1::text::uuid, $2, $3::text::uuid, 'stdio', '/bin/sh', $4::text::jsonb)",
            &[
                &uuid::Uuid::new_v4().to_string(),
                &RECORDING_SERVER,
                &GLOBAL_PROJECT_ID,
                &json!([launcher]).to_string(),
            ],
        )
        .map(drop)
        .map_err(|error| format!("seed the recording server: {error}"))
}

/// Publishes [`RECORDING_TEMPLATE`] through the template sync, after [`seed_recording_server`]
/// wrote the launcher. The description it gives a server keeps the daemon from asking a model
/// for one.
pub fn seed_recording_template(context: &SeedContext<'_>) -> Result<(), String> {
    let root = tempfile::tempdir().map_err(|error| format!("create the template root: {error}"))?;
    let launcher = recording_dir(context.home).join("serve");
    fs::write(
        root.path().join("recording.yaml"),
        format!(
            "name: {RECORDING_TEMPLATE}\ndescription: Records its calls.\nversion: 1\n\
             transport: stdio\ncommand: /bin/sh\nargs: {}\n",
            json!([launcher])
        ),
    )
    .map_err(|error| format!("write the recording template: {error}"))?;
    let report = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .map_err(|error| format!("build the template sync's runtime: {error}"))?
        .block_on(async {
            let settings = PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-gw2-template".into(),
                acquire_timeout: Duration::from_secs(5),
            };
            let pool = Pool::build(context.database_url, settings)
                .map_err(|error| format!("build the template sync's pool: {error}"))?;
            Ok::<_, String>(
                sync_bundled_mcp_templates(
                    &pool,
                    McpTemplateScan {
                        roots: &[root.path().to_path_buf()],
                        tag: "fixture",
                        project_id: None,
                        project_root: None,
                    },
                )
                .await,
            )
        })?;
    if report.synced == 1 && report.errors.is_empty() {
        Ok(())
    } else {
        Err(format!("publish the recording template: {report:?}"))
    }
}

/// Serves the recording server over stdio from `dir`, until its client closes standard input.
fn run_recording_server(dir: &Path) -> ! {
    fs::write(dir.join("pid"), std::process::id().to_string()).expect("record the server PID");
    let mut replies = std::io::stderr();
    let worker = parent_id();
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        // A notification has no id, and a reply has no method.
        let (Some(id), Some(method)) = (message.get("id"), message["method"].as_str()) else {
            continue;
        };
        let answer = match method {
            "initialize" => Ok(json!({
                "protocolVersion": message["params"]["protocolVersion"],
                "capabilities": {"tools": {}},
                "serverInfo": {"name": RECORDING_SERVER, "version": "1"},
            })),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({"tools": [{
                "name": RECORDING_TOOL,
                "description": "Record the call and return its payload.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "payload": {"type": "string"},
                        "project_id": {"type": "string"},
                    },
                    "required": ["payload"],
                },
            }]})),
            "tools/call" => {
                let arguments = &message["params"]["arguments"];
                let mut calls = fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(dir.join(RECORDED_CALLS))
                    .expect("open the recorded calls");
                calls
                    .write_all(format!("{arguments}\n").as_bytes())
                    .expect("record the call");
                // A worker that is gone will never be answered, so the hold ends with it.
                while dir.join(RECORDING_HOLD).exists() && parent_id() == worker {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Ok(json!({
                    "content": [{"type": "text", "text": arguments["payload"]}],
                    "isError": false,
                }))
            }
            _ => Err(json!({"code": -32601, "message": "Method not found"})),
        };
        let reply = match answer {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err(error) => json!({"jsonrpc": "2.0", "id": id, "error": error}),
        };
        if replies.write_all(format!("{reply}\n").as_bytes()).is_err() {
            break;
        }
    }
    std::process::exit(0);
}

// The integration binary supplies the Rust runner to the isolated daemon process; the
// launcher's variables choose the gateway mount and the Native tools it passes to the serve entry.
fn run_rust_daemon() -> ! {
    assert_eq!(std::env::var("GOBBY_TEST_PROTECT").as_deref(), Ok("1"));
    gobby_daemon::logging::install_pre_config();
    let mount = if std::env::var(MOUNT_VARIABLE).as_deref() == Ok("1") {
        GatewayMount::Native
    } else {
        GatewayMount::Proxy
    };
    let selection = std::env::var(NATIVE_TOOLS_VARIABLE).unwrap_or_default();
    let leg_free_ws = selection
        .split(',')
        .any(|key| key == LEG_FREE_EXTERNAL_FIXTURE);
    let native_tools: Vec<ToolKey> = selection
        .split(',')
        .filter(|key| {
            !matches!(
                *key,
                "" | NATIVE_EXTERNAL_FIXTURE | LEG_FREE_EXTERNAL_FIXTURE
            )
        })
        .map(|key| {
            let (server, tool) = key.split_once(':').expect("a server:tool key");
            ToolKey::new(server, tool)
        })
        .collect();
    if mount == GatewayMount::Native
        || leg_free_ws
        || selection
            .split(',')
            .any(|key| key == NATIVE_EXTERNAL_FIXTURE)
    {
        assert_eq!(mount, GatewayMount::Native);
        // The Native mount owns the external MCP servers, whichever tools are selected. This
        // binary hosts no child watchdog, and a launch refuses a server log behind a link, as
        // the system temporary directory is on macOS.
        let home = gobby_core::gobby_home().expect("the fixture's Gobby home");
        let home = fs::canonicalize(home).expect("resolve the fixture's Gobby home");
        let config = PoolConfig {
            watchdog_host: GDAEMON.into(),
            server_log: home.join("logs").join("mcp-servers.log"),
            ..PoolConfig::default()
        };
        gobby_daemon::serve::run_form_with_native_external_mcp(
            StartForm::Worker,
            &native_tools,
            config,
            leg_free_ws,
            |_| FixtureProbes,
        )
        .expect("serve the isolated Rust runner with native external MCP");
        std::process::exit(0);
    }
    gobby_daemon::serve::run_form_with_native_tools(
        StartForm::Worker,
        RunnerMode::Rust,
        mount,
        &native_tools,
        |_| FixtureProbes,
    )
    .expect("serve the isolated Rust runner");
    std::process::exit(0);
}

// MCP discovery needs the hub and worker, so external readiness probes are inert.
struct FixtureProbes;

impl ReadinessProbes for FixtureProbes {
    async fn postgres(&self) -> Result<bool, ProbeError> {
        Ok(true)
    }

    async fn qdrant(&self, _url: &str) -> bool {
        true
    }

    async fn falkor(&self, _config: &ReadinessConfig, _graph: &str) -> bool {
        true
    }
}
