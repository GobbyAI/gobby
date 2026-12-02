#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::time::Duration;

use gobby_daemon::lifecycle::worker_handshake::RunnerMode;
use gobby_daemon::startup::StartForm;
use gobby_daemon::startup::readiness::{ProbeError, ReadinessConfig, ReadinessProbes};
use gobby_test_support::full_daemon::{FullDaemon, FullDaemonError, SeedContext};
use gobby_test_support::http_sender::{Credentials, agent, send_case};
use serde_json::{Value, json};

use crate::full_daemon::python_seed;

const GDAEMON: &str = env!("CARGO_BIN_EXE_gdaemon");
const REPO_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
const RUNNER_TEST: &str = "mcp_gw2_harness::lists_tools_from_a_seeded_stdio_server";
const FIXTURE_NAME: &str = "fixture-echo";
const GLOBAL_PROJECT_ID: &str = "00000000-0000-0000-0000-000000000002";

type Configure = Box<dyn FnOnce(&SeedContext<'_>) -> Result<(), String>>;

#[derive(Default)]
pub struct HarnessOptions {
    /// Additional fixture rows and startup settings for the disposable daemon.
    pub configure: Option<Configure>,
    /// Alternate worker bootstrap for cases that instrument the Python worker.
    pub backend_script: Option<&'static str>,
}

pub struct GatewayHarness {
    daemon: FullDaemon,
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
        let script = launcher.path().join("serve");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\nGOBBY_FIXTURE_RUNNER=1 exec '{quoted}' --exact {RUNNER_TEST} --nocapture\n"
            ),
        )
        .expect("write the Rust runner launcher");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700))
            .expect("make the Rust runner launcher executable");

        let mut builder = FullDaemon::builder(Path::new(GDAEMON), Path::new(REPO_ROOT))
            .serve_binary(&script)
            .environment(|name| match name {
                "GOBBY_HUB_REHEARSAL_PROFILE" => None,
                _ => std::env::var(name).ok(),
            })
            .seed(|context| {
                let key = python_seed(context)?;
                seed_stdio_server(context)?;
                if let Some(configure) = options.configure {
                    configure(context)?;
                }
                Ok(key)
            });
        if let Some(backend_script) = options.backend_script {
            builder = builder.backend_script(backend_script);
        }
        let daemon = match builder.start() {
            Ok(daemon) => daemon,
            Err(error @ (FullDaemonError::Guard(_) | FullDaemonError::Database(_))) => {
                panic!("GW-2 harness needs the isolated test hub: {error}")
            }
            Err(error) => panic!("start the isolated Rust runner: {error}"),
        };
        Self {
            daemon,
            _launcher: launcher,
        }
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

    pub fn teardown(self) {
        let report = self
            .daemon
            .teardown()
            .expect("teardown the gateway fixture");
        assert!(!report.processes_alive_at_drop);
    }
}

fn seed_stdio_server(context: &SeedContext<'_>) -> Result<(), String> {
    let mut settings: postgres::Config = context
        .database_url
        .parse()
        .map_err(|error| format!("parse the fixture database URL: {error}"))?;
    settings.connect_timeout(Duration::from_secs(5));
    let mut db = settings
        .connect(postgres::NoTls)
        .map_err(|error| format!("connect to the fixture database: {error}"))?;
    let script = context
        .repo_root
        .join("tests/fixtures/mcp_stdio_echo_server.py");
    let args = json!([script]).to_string();
    let command = context.python.to_string_lossy();
    let id = uuid::Uuid::new_v4().to_string();
    db.execute(
        "INSERT INTO mcp_servers (id, name, project_id, transport, command, args)
         VALUES ($1::text::uuid, $2, $3::text::uuid, 'stdio', $4, $5::text::jsonb)",
        &[
            &id,
            &FIXTURE_NAME,
            &GLOBAL_PROJECT_ID,
            &command.as_ref(),
            &args,
        ],
    )
    .map_err(|error| format!("seed the stdio fixture: {error}"))?;
    Ok(())
}

// The integration binary supplies the Rust runner to the isolated daemon process.
fn run_rust_daemon() -> ! {
    assert_eq!(std::env::var("GOBBY_TEST_PROTECT").as_deref(), Ok("1"));
    gobby_daemon::logging::install_pre_config();
    gobby_daemon::serve::run_form_with_runner(StartForm::Worker, RunnerMode::Rust, |_| {
        FixtureProbes
    })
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
