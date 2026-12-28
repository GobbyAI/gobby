//! The Rust start proof behind the restart row, over fake installed binaries. The order and the
//! texts are Python's (`src/gobby/cli/daemon_preflight.py:38-116`,
//! `src/gobby/storage/schema_contract.py:97-200`, `src/gobby/config/bootstrap.py:192-199`).

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use futures_util::future::BoxFuture;
use gobby_core::installed_set::{IDENTITY_STAMP_NAME, SET_MEMBERS};
use gobby_daemon::admin_lifecycle::ports::StartProofPort as _;
use gobby_daemon::lifecycle::start_proof::{ProofConfig, RustStartProof, child_env};
use gobby_daemon::nodes::agents::sandbox::runtime::SRT_VERSION;
use serde_json::{Map, Value, json};

use super::RESTART_PATH;
use super::restart::{FORCE, Restart};
use super::support::Script;

const IDENTITY: &str = r#"{"runner_protocol":1,"baseline_version":1,"baseline_checksum":"aa","latest_version":7,"latest_checksum":"bb","assets_root_hash":"cc"}"#;
const DRIFTED: &str = r#"{"runner_protocol":1,"baseline_version":1,"baseline_checksum":"aa","latest_version":8,"latest_checksum":"dd","assets_root_hash":"cc"}"#;
const URL: &str = "postgresql://proof@127.0.0.1:1/proof";
const URL_ENV: &str = "GOBBY_DATABASE_URL";
const IDENTITY_ENV: &str = "GOBBY_EXPECTED_SCHEMA_IDENTITY";

#[derive(Clone)]
struct Config {
    build_root: Result<Option<String>, String>,
    sandbox: Result<bool, String>,
}

impl ProofConfig for Config {
    fn build_root(&self) -> BoxFuture<'_, Result<Option<String>, String>> {
        Box::pin(async { self.build_root.clone() })
    }

    fn sandbox_enabled(&self) -> BoxFuture<'_, Result<bool, String>> {
        Box::pin(async { self.sandbox.clone() })
    }
}

/// A sound start: a coherent installed set, a readable bootstrap, and a gdaemon whose plan and
/// preflight pass. Each test breaks one part.
struct Start {
    dir: tempfile::TempDir,
    config: Config,
    bound: Duration,
}

impl Start {
    fn new() -> Self {
        let start = Self {
            dir: tempfile::tempdir().unwrap(),
            config: Config {
                build_root: Ok(None),
                sandbox: Ok(false),
            },
            bound: Duration::from_secs(60),
        };
        fs::create_dir(start.bin()).unwrap();
        for member in SET_MEMBERS {
            start.member(member, IDENTITY);
        }
        start.gdaemon("", "");
        fs::write(start.bin().join(IDENTITY_STAMP_NAME), IDENTITY).unwrap();
        start.bootstrap(&format!("database_url: {URL}\n"));
        start
    }

    fn bin(&self) -> PathBuf {
        self.dir.path().join("bin")
    }

    fn bootstrap(&self, text: &str) {
        fs::write(self.dir.path().join("bootstrap.yaml"), text).unwrap();
    }

    fn script(&self, name: &str, body: &str) {
        let path = self.bin().join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn member(&self, name: &str, identity: &str) {
        self.script(name, &format!("printf '%s' '{identity}'"));
    }

    /// gdaemon answers its identity probe, then runs `plan` or `preflight` after it recorded the
    /// call, its environment and its pid.
    fn gdaemon(&self, plan: &str, preflight: &str) {
        let dir = self.dir.path().display();
        self.script(
            "gdaemon",
            &format!(
                "case \"$*\" in\n\
                 'schema version --json') printf '%s' '{IDENTITY}'; exit 0 ;;\n\
                 'schema plan'|'schema preflight') ;;\n\
                 *) exit 64 ;;\n\
                 esac\n\
                 echo \"$2\" >> '{dir}/calls'\n\
                 env > '{dir}/env'\n\
                 echo $$ > '{dir}/pid'\n\
                 case \"$2\" in\n\
                 plan) : ; {plan}\n ;;\n\
                 preflight) : ; {preflight}\n ;;\n\
                 esac"
            ),
        );
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.dir.path().join(name)).unwrap_or_default()
    }

    fn proof(&self) -> RustStartProof {
        RustStartProof {
            home: self.dir.path().to_owned(),
            bin_dir: self.bin(),
            bootstrap_path: self.dir.path().join("bootstrap.yaml"),
            config: Arc::new(self.config.clone()),
            bound: self.bound,
        }
    }

    /// Plain and forced restarts are both refused with `message`, and neither stops anything.
    async fn refuses(&self, message: &str) {
        for path in [RESTART_PATH, FORCE] {
            let proof = Arc::new(self.proof());
            let (fixture, mut requests) = Restart::with_ports(Script::default(), |ports| {
                ports.start_proof = proof;
            });
            let body = fixture.send(path, StatusCode::CONFLICT).await;
            assert_eq!(body, json!({"status": "start_refused", "message": message}));
            fixture.assert_no_stop(&mut requests);
        }
    }
}

macro_rules! assert_refuses {
    ($start:expr, $message:expr $(,)?) => {{
        $start.refuses($message).await;
    }};
}

#[tokio::test]
async fn sound_start_is_proven_then_restarts() {
    let start = Start::new();
    let proof = Arc::new(start.proof());
    let (fixture, mut requests) = Restart::with_ports(Script::default(), |ports| {
        ports.start_proof = proof;
    });
    let body = fixture.send(RESTART_PATH, StatusCode::OK).await;
    assert_eq!(body["status"], "restarting");
    assert!(requests.try_recv().is_some());
    assert_eq!(start.read("calls"), "plan\npreflight\n");
}

#[tokio::test]
async fn node_bootstrap_refuses_before_any_probe() {
    let start = Start::new();
    start.member("gcode", DRIFTED);
    start.bootstrap("datastore_mode: remote\nhub_daemon_url: http://hub.example.test:60887\n");
    assert_refuses!(
        start,
        "datastore_mode: remote is a node; a node runs no Python daemon and never takes the \
         hub lease. See docs/guides/shared-stack.md (Client setup).",
    );
}

#[tokio::test]
async fn mixed_installed_set_refuses() {
    let start = Start::new();
    start.member("gcode", DRIFTED);
    let sorted = |text: &str| {
        let fields: BTreeMap<String, Value> = serde_json::from_str(text).unwrap();
        serde_json::to_string(&fields).unwrap()
    };
    start
        .refuses(&format!(
            "mixed installed binary set: gcode identity v8 {}; installed pin v7 {}; rebuild and \
             install all three together",
            sorted(DRIFTED),
            sorted(IDENTITY),
        ))
        .await;
    assert_eq!(start.read("calls"), "");
}

#[tokio::test]
async fn invalid_build_root_refuses_with_python_message() {
    let mut start = Start::new();
    start.config.build_root = Ok(Some("relative/builds".into()));
    assert_refuses!(
        start,
        "agent_build.build_root is invalid: agent build root must be absolute: \
             relative/builds",
    );
}

#[tokio::test]
async fn build_root_read_error_refuses() {
    let mut start = Start::new();
    start.config.build_root = Err("no config service".into());
    assert_refuses!(
        start,
        "agent_build.build_root is invalid: no config service"
    );
}

#[tokio::test]
async fn sandbox_flag_read_error_refuses() {
    let mut start = Start::new();
    start.config.sandbox = Err("no config service".into());
    assert_refuses!(
        start,
        "Managed SRT sandbox preflight failed: no config service"
    );
}

#[tokio::test]
async fn srt_verify_failure_with_sandbox_on_refuses() {
    let mut start = Start::new();
    start.config.sandbox = Ok(true);
    assert_refuses!(
        start,
        &format!(
            "Managed SRT sandbox preflight failed: managed SRT {SRT_VERSION} is missing or \
             invalid; rerun `gobby install`"
        ),
    );
}

/// The fields of Python's `SRT_RELEASE` pin, read from the source that declares it. A value is
/// the join of its string literals, so a wrapped one reads whole.
fn srt_receipt() -> Map<String, Value> {
    let source = include_str!("../../../../src/gobby/utils/dependency_requirements.py");
    let block = source
        .split("SRT_RELEASE = SrtRelease(\n")
        .nth(1)
        .and_then(|rest| rest.split("\n)\n").next())
        .expect("SRT_RELEASE declaration");
    let mut receipt = Map::new();
    let mut field = "";
    let mut value = String::new();
    for line in block.lines() {
        if let Some((name, _)) = line.trim().split_once('=')
            && !name.contains('"')
        {
            field = name;
            value.clear();
        }
        value.extend(line.split('"').skip(1).step_by(2));
        receipt.insert(field.to_owned(), json!(value));
    }
    receipt
}

#[tokio::test]
async fn drifted_runner_refuses_with_sandbox_preflight_wrapper() {
    let mut start = Start::new();
    start.config.sandbox = Ok(true);
    let root = start.dir.path().join("tools/srt").join(SRT_VERSION);
    let package = root.join("node_modules/@anthropic-ai/sandbox-runtime");
    fs::create_dir_all(&package).unwrap();
    let receipt = srt_receipt();
    let identity = json!({"name": receipt["package"], "version": receipt["version"]});
    for (path, text) in [
        (
            root.join("receipt.json"),
            Value::Object(receipt).to_string(),
        ),
        (package.join("package.json"), identity.to_string()),
        (root.join("package-lock.json"), "{}".to_owned()),
        (root.join("content-manifest.json"), "{}".to_owned()),
        (root.join("runner.mjs"), "// drifted\n".to_owned()),
    ] {
        fs::write(path, text).unwrap();
    }
    start
        .refuses(
            "Managed SRT sandbox preflight failed: managed SRT runner checksum mismatch; run \
             `gobby install srt`",
        )
        .await;
    assert_eq!(fs::read(root.join("runner.mjs")).unwrap(), b"// drifted\n");
}

#[tokio::test]
async fn bootstrap_without_a_hub_url_refuses() {
    let start = Start::new();
    start.bootstrap("daemon_port: 61234\n");
    start
        .refuses("Schema data preflight requires a readable hub URL; refusing restart")
        .await;
    // Python suppresses the bootstrap error at the node step and refuses here as well.
    start.bootstrap("database_url: [\n");
    start
        .refuses("Schema data preflight requires a readable hub URL; refusing restart")
        .await;
    assert_eq!(start.read("calls"), "");
}

#[tokio::test]
async fn missing_gdaemon_refuses() {
    let start = Start::new();
    fs::remove_file(start.bin().join("gdaemon")).unwrap();
    assert_refuses!(
        start,
        "gdaemon is required to schema plan; run `gobby install` to install it",
    );
}

#[tokio::test]
async fn refused_schema_plan_refuses() {
    for (plan, message) in [
        (
            "echo '  lineage diverged ' >&2; exit 3",
            "gdaemon schema plan failed: lineage diverged. Fix the schema inputs or the hub \
             before restarting",
        ),
        (
            "echo 'on stdout'; exit 3",
            "gdaemon schema plan failed: on stdout. Fix the schema inputs or the hub before \
             restarting",
        ),
        (
            "exit 3",
            "gdaemon schema plan failed: exit status 3. Fix the schema inputs or the hub before \
             restarting",
        ),
        (
            "echo 'hub busy' >&2; exit 75",
            "gdaemon schema plan temporarily unavailable: hub busy",
        ),
    ] {
        let start = Start::new();
        start.gdaemon(plan, "");
        start.refuses(message).await;
        assert_eq!(start.read("calls"), "plan\nplan\n");
    }
}

#[tokio::test]
async fn refused_schema_preflight_refuses() {
    let start = Start::new();
    start.gdaemon("", "echo 'migration 7 fails' >&2; exit 1");
    start
        .refuses(
            "gdaemon schema preflight failed: migration 7 fails. Fix the schema inputs or the \
             hub before restarting",
        )
        .await;
    assert_eq!(start.read("calls"), "plan\npreflight\nplan\npreflight\n");
}

#[tokio::test]
async fn proof_past_bound_refuses() {
    let mut start = Start::new();
    start.bound = Duration::from_secs(3);
    start.gdaemon("exec sleep 30", "");
    let begun = Instant::now();
    start.refuses("start proof did not finish within 3s").await;
    assert!(begun.elapsed() < Duration::from_secs(20));
    // The plan child is killed with the proof.
    let pid: i32 = start.read("pid").trim().parse().expect("the plan's pid");
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut reap_checks = tokio::time::interval(Duration::from_millis(20));
    // SAFETY: signal 0 only asks whether the process exists.
    while unsafe { libc::kill(pid, 0) } == 0 {
        assert!(Instant::now() < deadline, "the plan outlived the proof");
        reap_checks.tick().await;
    }
}

#[tokio::test]
async fn proof_output_past_the_limit_is_drained() {
    let start = Start::new();
    // Far more than a pipe holds: an undrained child would block until the bound.
    let flood = "head -c 400000 /dev/zero | tr '\\0' x";
    start.gdaemon(&format!("{flood}; {flood} >&2; exit 3"), "");
    let message = start.proof().refusal().await.unwrap().expect("a refusal");
    // 64 KiB of stderr are kept, and the remedy's own "Fix" adds one.
    assert_eq!(message.matches('x').count(), 64 * 1024 + 1);
}

#[tokio::test]
async fn proof_child_env_is_python_map() {
    let pair = |name: &str, value: &str| (OsString::from(name), OsString::from(value));
    let mut mapped = child_env(
        [
            pair("KEPT", "1"),
            pair(URL_ENV, "postgresql://stale"),
            pair(IDENTITY_ENV, "{}"),
        ],
        URL,
    );
    mapped.sort();
    assert_eq!(mapped, [pair(URL_ENV, URL), pair("KEPT", "1")]);

    let start = Start::new();
    assert_eq!(start.proof().refusal().await, Ok(None));
    let env = start.read("env");
    let has = |line: &str| env.lines().any(|seen| seen == line);
    assert!(has(&format!("{URL_ENV}={URL}")));
    let home = std::env::var("HOME").expect("a HOME to inherit");
    assert!(has(&format!("HOME={home}")));
    assert!(!env.contains(IDENTITY_ENV));
}
