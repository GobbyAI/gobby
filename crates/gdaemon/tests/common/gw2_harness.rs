#![cfg(unix)]

use std::fs;
use std::io::{BufRead as _, BufReader, ErrorKind, Write as _};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gobby_daemon::lifecycle::worker_handshake::RunnerMode;
use gobby_daemon::mcp::surface::GatewayMount;
use gobby_daemon::startup::StartForm;
use gobby_daemon::startup::readiness::{ProbeError, ReadinessConfig, ReadinessProbes};
use gobby_test_support::full_daemon::{FullDaemon, FullDaemonError, SeedContext, checkout_python};
use gobby_test_support::http_sender::{Credentials, agent, send_case};
use serde_json::{Value, json};

use crate::full_daemon::python_seed;

const GDAEMON: &str = env!("CARGO_BIN_EXE_gdaemon");
const REPO_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
const RUNNER_TEST: &str = "mcp_gw2_harness::lists_tools_from_a_seeded_stdio_server";
const FIXTURE_NAME: &str = "fixture-echo";
const GLOBAL_PROJECT_ID: &str = "00000000-0000-0000-0000-000000000002";
/// The project and machine the seed's operator key and runtime rows use.
pub const SEED_PROJECT_ID: &str = "00000000-0000-0000-0000-000000000e2e";
pub const SEED_MACHINE_ID: &str = "21000000-0000-4000-8000-000000000002";
/// The variable the launcher sets to serve `/mcp` through the native gateway mount.
const MOUNT_VARIABLE: &str = "GOBBY_FIXTURE_NATIVE_MOUNT";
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

type Configure = Box<dyn FnOnce(&SeedContext<'_>) -> Result<(), String>>;

#[derive(Default)]
pub struct HarnessOptions {
    /// Additional fixture rows and startup settings for the disposable daemon.
    pub configure: Option<Configure>,
    /// Alternate worker bootstrap for cases that instrument the Python worker.
    pub backend_script: Option<&'static str>,
    /// Serves `/mcp` through the native gateway mount instead of the compiled default.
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
        if std::env::var("GOBBY_FIXTURE_RUNNER").as_deref() == Ok("1") {
            run_rust_daemon();
        }

        let launcher = tempfile::tempdir().expect("create the Rust runner launcher directory");
        let executable = std::env::current_exe().expect("locate the integration test binary");
        let executable = executable.to_str().expect("test binary path is UTF-8");
        let quoted = executable.replace('\'', "'\\''");
        let mount = if options.native_mount {
            format!("{MOUNT_VARIABLE}=1 ")
        } else {
            String::new()
        };
        let script = launcher.path().join("serve");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\n{mount}GOBBY_FIXTURE_RUNNER=1 exec '{quoted}' --exact {RUNNER_TEST} --nocapture\n"
            ),
        )
        .expect("write the Rust runner launcher");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700))
            .expect("make the Rust runner launcher executable");

        let connect_fixture = options.connect_fixture;
        let database_url = Arc::new(Mutex::new(String::new()));
        let seen_url = Arc::clone(&database_url);
        let mut builder = FullDaemon::builder(Path::new(GDAEMON), Path::new(REPO_ROOT))
            .serve_binary(&script)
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
        if let Some(backend_script) = options.backend_script {
            builder = builder.backend_script(backend_script);
        }
        // The front door answers its readiness probe before the worker exchange is published,
        // and a call made in that gap answers "policy evaluation unavailable".
        if options.backend_script == Some(POLICY_PROBE_BOOTSTRAP) {
            builder = builder.ready_on_file(WORKER_ATTACHED);
        }
        let daemon = match builder.start() {
            Ok(daemon) => daemon,
            Err(error @ (FullDaemonError::Guard(_) | FullDaemonError::Database(_))) => {
                panic!("GW-2 harness needs the isolated test hub: {error}")
            }
            Err(error) => panic!("start the isolated Rust runner: {error}"),
        };
        let database_url = database_url.lock().expect("the run database URL").clone();
        let harness = Self {
            daemon,
            database_url,
            _launcher: launcher,
        };
        if connect_fixture {
            harness.connect_fixture();
        }
        harness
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

    /// One operator JSON POST of `body` to `path` through the front door, with the extra header
    /// lines `headers`, each ending in CRLF. Each read waits at most 120 s. With a `deadline`,
    /// the connect, the write and every read wait only for the time left before it, and a
    /// response that is not complete by the deadline panics as a deadline failure.
    fn post(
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
            "POST {path} HTTP/1.1\r\nhost: {authority}\r\nauthorization: Bearer {}\r\n\
             content-type: application/json\r\n{headers}content-length: {}\r\n\
             connection: close\r\n\r\n{payload}",
            self.daemon.operator_key(),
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
        let killed = std::process::Command::new("kill")
            .args(["-KILL", &format!("-{old}")])
            .status()
            .expect("run kill");
        assert!(killed.success(), "kill the held worker's group");
        loop {
            match self.daemon.current_worker_pid() {
                Some(new) if new != old => return (old, new),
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

    pub fn teardown(self) {
        let report = self
            .daemon
            .teardown()
            .expect("teardown the gateway fixture");
        assert!(!report.processes_alive_at_drop);
    }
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

// The integration binary supplies the Rust runner to the isolated daemon process; the
// launcher's variable chooses the gateway mount it passes to the serve entry.
fn run_rust_daemon() -> ! {
    assert_eq!(std::env::var("GOBBY_TEST_PROTECT").as_deref(), Ok("1"));
    gobby_daemon::logging::install_pre_config();
    let mount = if std::env::var(MOUNT_VARIABLE).as_deref() == Ok("1") {
        GatewayMount::Native
    } else {
        GatewayMount::default()
    };
    gobby_daemon::serve::run_form_with_runner_and_mount(
        StartForm::Worker,
        RunnerMode::Rust,
        mount,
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
