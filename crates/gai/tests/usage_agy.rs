//! The production usage composition: `ProvidersFamily::with_services` over a scripted host,
//! replayed against the recorded Python contracts on the isolated test hub.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_ai::LocalStore;
use gobby_ai::host::{
    AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError,
};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::redaction::TRUNCATION_MARKER;
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};

use super::config::isolated_database;
use super::registry::state_with_store;
use super::usage::{MACHINE_ID, SEED, usage_route_body};

const RECORDED_MACHINE: &str = "21000000-0000-4000-8000-000000000002";
const AGY_USAGE: &str = "/api/providers/agy/usage";
const STALE_SEED: &str =
    include_str!("../../../tests/contracts/v3/seeds/catalog_ai_providers_usage_agy_stale.sql");

type RunResult = Result<CommandOutput, CommandError>;

fn exited(code: i32, stdout: &str, stderr: &str) -> RunResult {
    Ok(CommandOutput {
        code: Some(code),
        stdout: stdout.into(),
        stderr: stderr.into(),
    })
}

/// A host with one installed Antigravity binary. It answers the version probe and the usage
/// command, and records every command it runs.
struct AgyHost {
    executable: PathBuf,
    version: &'static str,
    usage: Mutex<Option<RunResult>>,
    calls: Mutex<Vec<(Vec<String>, Duration)>>,
}

impl AgyHost {
    fn new(executable: PathBuf, version: &'static str, usage: RunResult) -> Arc<Self> {
        Arc::new(Self {
            executable,
            version,
            usage: Mutex::new(Some(usage)),
            calls: Mutex::default(),
        })
    }

    fn version_call(&self) -> (Vec<String>, Duration) {
        self.call(&["--version"], 10)
    }

    fn usage_call(&self) -> (Vec<String>, Duration) {
        self.call(&["-p", "/usage", "--output-format", "json"], 15)
    }

    fn call(&self, args: &[&str], seconds: u64) -> (Vec<String>, Duration) {
        let program = self.executable.to_str().unwrap();
        let argv = [program].into_iter().chain(args.iter().copied());
        (
            argv.map(str::to_owned).collect(),
            Duration::from_secs(seconds),
        )
    }
}

impl AiHost for AgyHost {
    fn send(&self, _request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        panic!("provider usage sends no HTTP request");
    }

    fn run(&self, argv: &[&str], timeout: Duration) -> BoxFut<'_, RunResult> {
        let argv: Vec<_> = argv.iter().map(|arg| (*arg).to_owned()).collect();
        let result = if argv.last().is_some_and(|arg| arg == "--version") {
            exited(0, self.version, "")
        } else {
            self.usage
                .lock()
                .unwrap()
                .take()
                .expect("one usage command per scenario")
        };
        self.calls.lock().unwrap().push((argv, timeout));
        Box::pin(async move { result })
    }

    fn which(&self, name: &str) -> Option<PathBuf> {
        (name == "agy").then(|| self.executable.clone())
    }

    fn jitter(&self, low: f64, _high: f64) -> f64 {
        low
    }
}

struct Fixture {
    url: String,
    pool: Arc<Pool>,
    executable: PathBuf,
    /// Dropped with the fixture: the database and the binary's directory.
    _owned: (Box<dyn Send>, tempfile::TempDir),
}

impl Fixture {
    async fn new() -> Option<Self> {
        let database = tokio::task::spawn_blocking(|| {
            let database = isolated_database()?;
            connect_readwrite_without_grant(database.url())
                .unwrap()
                .batch_execute(SEED)
                .expect("seed the fixture machine");
            Some(database)
        })
        .await
        .unwrap()?;
        let url = database.url().to_owned();
        let pool = Pool::build(
            &url,
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-ai-usage-agy-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .unwrap();
        let bin = tempfile::tempdir().unwrap();
        let executable = bin.path().canonicalize().unwrap().join("agy");
        std::fs::write(&executable, "scripted").unwrap();
        Some(Self {
            url,
            pool: Arc::new(pool),
            executable,
            _owned: (Box::new(database), bin),
        })
    }

    async fn seed(&self, sql: &str) {
        let (url, sql) = (self.url.clone(), sql.replace(RECORDED_MACHINE, MACHINE_ID));
        tokio::task::spawn_blocking(move || {
            connect_readwrite_without_grant(&url)
                .unwrap()
                .batch_execute(&sql)
                .expect("seed the recorded capacity row");
        })
        .await
        .unwrap();
    }

    /// The whole persisted row, so an unwanted write of any column shows.
    async fn row(&self, provider: &'static str) -> String {
        let url = self.url.clone();
        tokio::task::spawn_blocking(move || {
            connect_readwrite_without_grant(&url)
                .unwrap()
                .query_one(
                    "SELECT to_jsonb(s)::text FROM provider_capacity_snapshots s \
                     WHERE provider = $1",
                    &[&provider],
                )
                .unwrap()
                .get(0)
        })
        .await
        .unwrap()
    }

    /// One read through a newly composed production family.
    async fn usage(&self, host: &Arc<AgyHost>, path: &str) -> Value {
        let store = LocalStore {
            pool: Arc::clone(&self.pool),
            machine_id: MACHINE_ID.into(),
        };
        let host = Arc::<AgyHost>::clone(host);
        usage_route_body(state_with_store(json!({}), host, Some(store)), path).await
    }

    /// One refresh that ends in `result` answers the persisted reading and `reason`.
    async fn assert_failed_refresh(&self, result: RunResult, reason: &str) {
        let host = AgyHost::new(self.executable.clone(), "1.1.19\n", result);
        let (mut expected, actual) = masked(
            include_str!(
                "../../../tests/contracts/v3/catalog_ai_providers_usage_transient_failure.json"
            ),
            self.usage(&host, AGY_USAGE).await,
        );
        expected["reason"] = json!(reason);
        assert_eq!(actual, expected);
        assert_eq!(
            *host.calls.lock().unwrap(),
            [host.version_call(), host.usage_call()],
            "{reason}"
        );
    }
}

/// The recorded response body, and the actual one with the contract's masks applied.
fn masked(contract: &str, mut actual: Value) -> (Value, Value) {
    let contract: Value = serde_json::from_str(contract).unwrap();
    for pointer in contract["mask"].as_array().unwrap() {
        let pointer = pointer.as_str().unwrap();
        let pointer = pointer.strip_prefix("/response/body").unwrap();
        if let Some(value) = actual.pointer_mut(pointer) {
            assert!(value.is_string(), "{pointer} holds a time");
            *value = json!("@mask@");
        }
    }
    (contract["response"]["body"].clone(), actual)
}

fn envelope(groups: Value) -> Value {
    json!({
        "status": "SUCCESS",
        "num_turns": 0,
        "command": {"name": "usage", "data": {"groups": groups}},
    })
}

fn bucket(name: &str, remaining: Value, reset_time: Value) -> Value {
    envelope(json!([{"name": "Synthetic", "buckets": [{
        "name": name,
        "remaining_fraction": remaining,
        "reset_time": reset_time,
    }]}]))
}

#[tokio::test]
async fn production_usage_refreshes_a_stale_agy_row() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    fixture.seed(STALE_SEED).await;
    let payload = bucket("daily", json!(0.75), Value::Null).to_string();
    let host = AgyHost::new(
        fixture.executable.clone(),
        "1.1.18\n",
        exited(0, &payload, ""),
    );
    let (expected, actual) = masked(
        include_str!("../../../tests/contracts/v3/catalog_ai_providers_usage_agy_stale.json"),
        fixture.usage(&host, AGY_USAGE).await,
    );
    assert_eq!(actual, expected);
    assert_eq!(
        *host.calls.lock().unwrap(),
        [host.version_call(), host.usage_call()]
    );
    let refreshed = fixture.row("agy").await;

    // The committed reading is recent, so the next read runs no command and writes nothing.
    let idle = AgyHost::new(
        fixture.executable.clone(),
        "1.1.18\n",
        Err(CommandError::Timeout),
    );
    let reread = fixture.usage(&idle, AGY_USAGE).await;
    assert_eq!(reread["windows"], expected["windows"]);
    assert_eq!(reread["source_version"], "1.1.18");
    assert!(idle.calls.lock().unwrap().is_empty());
    assert_eq!(fixture.row("agy").await, refreshed);
}

#[tokio::test]
async fn production_usage_keeps_the_agy_row_when_a_refresh_fails() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    fixture.seed(STALE_SEED).await;
    let seeded = fixture.row("agy").await;
    let payload = |value: Value| exited(0, &value.to_string(), "");
    let with = |key: &str, value: Value| {
        let mut root = envelope(json!([]));
        root[key] = value;
        payload(root)
    };
    // The payload reasons are the Python parser's own messages.
    let failures = [
        (Err(CommandError::Timeout), "timed out after 15 seconds"),
        (
            Err(CommandError::Other("host refused".into())),
            "host refused",
        ),
        (
            exited(1, "ignored", " synthetic usage failure \n"),
            "synthetic usage failure",
        ),
        (exited(1, " from stdout\n", " \n"), "from stdout"),
        (exited(3, "", ""), "exit status 3"),
        (exited(0, "  \n", ""), "command returned empty stdout"),
        (
            exited(0, "nope", ""),
            "stdout is not valid JSON: Expecting value",
        ),
        (
            exited(0, r#"{"status": "SUCCESS",}"#, ""),
            "stdout is not valid JSON: Illegal trailing comma before end of object",
        ),
        (exited(0, "[]", ""), "command envelope must be an object"),
        (
            with("status", json!("ERROR")),
            "command envelope status is not SUCCESS",
        ),
        (
            with("num_turns", json!(1)),
            "usage command unexpectedly started an agent turn",
        ),
        (
            with("num_turns", Value::Null),
            "usage command unexpectedly started an agent turn",
        ),
        (with("command", Value::Null), "command must be an object"),
        (
            with("command", json!({"name": "help"})),
            "command envelope is not a usage result",
        ),
        (
            with("command", json!({"name": "usage"})),
            "command data must be an object",
        ),
        (
            payload(envelope(json!([]))),
            "command data groups must be a non-empty list",
        ),
        (
            payload(envelope(json!([3]))),
            "usage group 0 must be an object",
        ),
        (
            payload(envelope(json!([{"name": " "}]))),
            "usage group 0 name must be a non-empty string",
        ),
        (
            payload(envelope(json!([{"name": "It's", "buckets": []}]))),
            "usage group \"It's\" buckets must be a non-empty list",
        ),
        (
            payload(envelope(json!([{"name": "Synthetic", "buckets": [null]}]))),
            "usage group 'Synthetic' bucket 0 must be an object",
        ),
        (
            payload(bucket("", json!(0.75), Value::Null)),
            "usage group 'Synthetic' bucket 0 name must be a non-empty string",
        ),
        (
            payload(bucket("daily", json!(true), Value::Null)),
            "usage bucket 'daily' remaining_fraction must be numeric",
        ),
        (
            payload(bucket("daily", json!(1.5), Value::Null)),
            "usage bucket 'daily' remaining_fraction must be between 0 and 1",
        ),
        (
            payload(bucket("daily", json!(0.75), json!(5))),
            "usage bucket 'daily' reset_time must be a string or null",
        ),
    ];
    for (result, reason) in failures {
        fixture.assert_failed_refresh(result, reason).await;
    }
    assert_eq!(
        fixture.row("agy").await,
        seeded,
        "a failed refresh writes nothing"
    );
}

/// The command runs with the user's stored login, so its text is scrubbed and cut before it
/// reaches the response. Python returns it raw.
#[tokio::test]
async fn production_usage_redacts_and_bounds_a_failure_reason() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    fixture.seed(STALE_SEED).await;
    let secret = format!("sk-{}", "synthetic".repeat(4));
    let leaked = format!("login failed for {secret}");
    let scrubbed = "login failed for sk-<redacted>";
    let cut = |kept: String| format!("{kept}{TRUNCATION_MARKER}");
    let kept = 512 - TRUNCATION_MARKER.chars().count();
    let long_group = envelope(json!([{"name": "g".repeat(600), "buckets": []}])).to_string();
    let secret_group = envelope(json!([{"name": secret, "buckets": []}])).to_string();
    let failures = [
        (exited(1, "", &leaked), scrubbed.to_owned()),
        (exited(1, &leaked, ""), scrubbed.to_owned()),
        (
            Err(CommandError::Other(leaked.clone())),
            scrubbed.to_owned(),
        ),
        (exited(1, "", &"e".repeat(512)), "e".repeat(512)),
        (exited(1, "", &"e".repeat(64 * 1024)), cut("e".repeat(kept))),
        // The secret crosses the cut, so scrubbing has to run first.
        (
            exited(1, "", &format!("{} {secret}", "e".repeat(kept - 8))),
            format!("{} sk-<redacted>", "e".repeat(kept - 8)),
        ),
        (
            exited(0, &long_group, ""),
            cut(format!("usage group '{}", "g".repeat(kept - 13))),
        ),
        (
            exited(0, &secret_group, ""),
            "usage group 'sk-<redacted>' buckets must be a non-empty list".into(),
        ),
    ];
    for (result, reason) in failures {
        fixture.assert_failed_refresh(result, &reason).await;
    }
}

#[tokio::test]
async fn production_usage_gates_agy_and_leaves_other_providers_alone() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    fixture.seed(STALE_SEED).await;
    fixture
        .seed(include_str!(
            "../../../tests/contracts/v3/seeds/catalog_ai_providers_usage_no_reporter_persisted.sql"
        ))
        .await;
    let rows = [fixture.row("agy").await, fixture.row("codex").await];
    let host = AgyHost::new(
        fixture.executable.clone(),
        "1.1.17\n",
        Err(CommandError::Timeout),
    );

    let (expected, actual) = masked(
        include_str!(
            "../../../tests/contracts/v3/catalog_ai_providers_usage_no_reporter_persisted.json"
        ),
        fixture.usage(&host, "/api/providers/codex/usage").await,
    );
    assert_eq!(actual, expected);
    assert!(host.calls.lock().unwrap().is_empty());

    let gated = fixture.usage(&host, AGY_USAGE).await;
    assert_eq!(gated["supported"], false);
    assert_eq!(gated["state"], "unknown");
    assert_eq!(
        gated["reason"],
        "Installed Antigravity version 1.1.17 does not meet required version 1.1.18."
    );
    assert_eq!(*host.calls.lock().unwrap(), [host.version_call()]);
    assert_eq!([fixture.row("agy").await, fixture.row("codex").await], rows);
}
