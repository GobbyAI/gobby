//! The no-worker form end to end. Tests boot the real serve entry in a child
//! built by the shared isolation builder, on its own run database on the isolated test hub, and
//! checks the built command's isolation before the child starts. Every wait is bounded, and every
//! child is stopped when its test ends.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::fixture_database::{empty_database as run_database, ready_database};
use anyhow::{Context, Result};
use gobby_core::bootstrap::read_hub_database_bootstrap_file;
use gobby_core::capability_signing_key::{
    capability_signing_key_path, read_capability_signing_key,
};
use gobby_core::hub_identity::system_session_id;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{
    BASELINE_CHECKSUM, BASELINE_SQL, BASELINE_VERSION, SchemaIdentityContract, SchemaRunner,
    split_sql_statements,
};
use gobby_templates::sync::agents::AgentFile;
use gobby_templates::sync::rules::{RuleFile, RuleScan};
use gobby_templates::sync::startup::{StartupFiles, sync_startup_content_with_extractor};
use gobby_test_support::credentials::{
    AgentTokenClaims, mint_agent_token, write_capability_signing_key,
};
use gobby_test_support::database::RunDatabase;
use gobby_test_support::full_daemon::checkout_python;
use gobby_test_support::ports::ephemeral_port;
use gobby_workflows::condition::regex_specs::cap_patterns;
use serde_json::{Value, json};
use uuid::Uuid;

#[cfg(feature = "memory-recovery-fixture")]
#[path = "startup_no_worker/memory_coordination.rs"]
mod memory_coordination;

#[cfg(all(
    any(target_os = "linux", target_os = "macos"),
    feature = "memory-recovery-fixture"
))]
#[path = "startup_no_worker/composer_owners.rs"]
mod composer_owners;

#[path = "startup_no_worker/active_config.rs"]
mod active_config;

#[path = "startup_no_worker/memory_reads.rs"]
mod memory_reads;

#[path = "startup_no_worker/operator_memory.rs"]
mod operator_memory;

use super::common::fixture_isolation::{
    ALLOWLIST, FixtureRoot, MACHINE_ID, assert_fixture_isolation, fixture_command,
};
use super::common::{assert_never_dialed, recording_listener};

const USER: &str = "31000000-0000-4000-8000-0000000000c1";
const NO_USER: &str =
    "Expected exactly one installed user, found 0; run gobby install to repair identity";
const VERIFY_REFUSED: &str = "database schema does not match this binary; see the daemon log";
const QDRANT_MISSING: &str = "Qdrant configuration is missing; run `gobby install`";
const SECRET_VECTOR: &str = include_str!("../../gruntime/tests/fixtures/secret_seal_vector.json");
/// A run database URL that is never dialed, for the tests that start no hub.
const UNDIALED_URL: &str = "postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test_undialed";
/// How long a boot may take to bind or to exit.
const BOOT_WAIT: Duration = Duration::from_secs(20);
// Template publication performs serial database writes before reporting ready.
// Match STARTUP_READINESS_TIMEOUT_SECONDS used by the gobby start progress poll.
const TEMPLATE_BOOT_WAIT: Duration = Duration::from_secs(300);
/// How long a boot that applies the whole schema may take to accept connections.
const SCHEMA_BOOT_WAIT: Duration = Duration::from_secs(75);
/// How long a failing boot may take to exit.
const EXIT_WAIT: Duration = Duration::from_secs(10);

fn head() -> i32 {
    SchemaIdentityContract::embedded().latest_version
}

fn client(url: &str) -> Result<postgres::Client> {
    connect_readwrite_without_grant(url)
}

/// The run database's schema version, or the error that reading it hit.
fn current_version(run: &RunDatabase) -> Result<i32> {
    let mut client = client(run.url())?;
    Ok(SchemaRunner::new(&mut client, "public")?.current_version()?)
}

/// The run database holding the baseline only, so every migration is pending: the runner's own
/// baseline step for a fresh lineage, under the same catalog lock.
fn baseline_only(run: &RunDatabase) -> Result<postgres::Client> {
    let mut client = client(run.url())?;
    let mut transaction = client.transaction()?;
    transaction.batch_execute(
        "SET LOCAL lock_timeout = '30s'; \
         LOCK TABLE pg_catalog.pg_authid IN SHARE ROW EXCLUSIVE MODE",
    )?;
    for statement in split_sql_statements(BASELINE_SQL)? {
        transaction.batch_execute(&statement)?;
    }
    transaction.execute(
        "INSERT INTO schema_migrations(version, filename, checksum, applied_at) \
         VALUES ($1, $2, $3, NOW())",
        &[
            &BASELINE_VERSION,
            &format!("baseline@{BASELINE_VERSION}"),
            &BASELINE_CHECKSUM,
        ],
    )?;
    transaction.commit()?;
    Ok(client)
}

/// One installed user and, unless `readiness` runs, the stored `test_mode` that skips it.
fn seed(client: &mut postgres::Client, skip_readiness: bool) -> Result<()> {
    client.execute(
        "INSERT INTO users (id, email, name, password_hash) VALUES ($1, $2, 'Fixture', 'fixture')",
        &[&id(USER), &format!("{USER}@example.test")],
    )?;
    if skip_readiness {
        client.execute(
            "INSERT INTO config_store (key, value) VALUES ('test_mode', 'true') \
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
            &[],
        )?;
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn ungated_native_hook_carries_mail_once_before_acknowledgement() -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;

    use gobby_test_support::http_sender::agent;
    use serde_json::json;

    let Some(run) = ready_database() else {
        return Ok(());
    };
    let mut database = client(run.url())?;
    seed(&mut database, true)?;
    let project = id("00000000-0000-0000-0000-000000000e2e");
    database.execute(
        "INSERT INTO projects (id, name) VALUES ($1, 'mail-fixture')",
        &[&project],
    )?;
    let root = FixtureRoot::new(run.url());
    let bootstrap_file = root.bootstrap_path();
    let mut bootstrap: Value = serde_json::from_slice(&std::fs::read(&bootstrap_file)?)?;
    bootstrap["front_door"]["routes"]["hooks"] = json!("native");
    std::fs::write(bootstrap_file, serde_json::to_vec(&bootstrap)?)?;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(root.path().join("service-database-url"))?
        .write_all(run.url().as_bytes())?;
    let checkout = root.files_home();
    std::fs::create_dir(checkout.join(".gobby"))?;
    std::fs::write(
        checkout.join(".gobby/project.json"),
        json!({"id": project, "name": "mail-fixture"}).to_string(),
    )?;
    let mut boot = boot(&root, "mail");
    wait_accept(&mut boot, root.ports.http);
    let row = wait_for_row_matching(&mut boot, root.ports.http, BOOT_WAIT, |row| {
        row["done"] == true
    })
    .map_err(anyhow::Error::msg)?;
    assert_eq!(row["done"], true);

    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let seed_mail = |name, arguments: &[&str]| -> Result<Value> {
        let output = Command::new(poll_python())
            .arg(repo.join("tests/e2e/service_wake_seed.py"))
            .arg(name)
            .arg(root.path())
            .args(arguments)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", root.path())
            .env("GOBBY_HOME", root.path())
            .env("GOBBY_E2E_ISOLATED_HOME", root.path())
            .env("GOBBY_TEST_PROTECT", "1")
            .env("PYTHONPATH", repo.join("src"))
            .current_dir(root.path())
            .output()?;
        anyhow::ensure!(output.status.success(), "isolated mailbox seed failed");
        Ok(serde_json::from_slice(&output.stdout)?)
    };
    let credentials = seed_mail("credentials", &[])?;
    let field = |key| credentials[key].as_str().expect("fixture credential field");
    let session = field("session_id");
    let mail = seed_mail("message", &[session])?;
    let message = mail["message_id"].as_str().expect("fixture message id");
    let envelope = json!({
        "schema_version": 1,
        "enqueued_at": "2026-11-28T00:00:00Z",
        "critical": false,
        "response_capability": "hook-response.v1",
        "source": "claude",
        "hook_type": "PreToolUse",
        "input_data": {
            "hook_event_name": "PreToolUse", "session_id": field("external_id"),
            "machine_id": field("machine_id"),
            "cwd": checkout, "tool_name": "Read", "tool_input": {"file_path": checkout.join("README.md")},
        },
    });
    let hook = |id: &str| -> Result<Value> {
        let url = format!("http://127.0.0.1:{}/api/hooks/execute", root.ports.http);
        let answer = agent()
            .post(&url)
            .set("Authorization", &format!("Bearer {}", field("bearer")))
            .set("X-Gobby-Caller-Project-Id", field("project_id"))
            .set("X-Gobby-Session-Id", session)
            .set("X-Gobby-Agent-Run-Id", field("run_id"))
            .set("X-Gobby-Envelope-Id", id)
            .set("Content-Type", "application/json")
            .send_string(&envelope.to_string());
        let answer = match answer {
            Ok(answer) => answer,
            Err(error) => {
                let failure = error.to_string();
                error
                    .into_response()
                    .ok_or_else(|| anyhow::anyhow!(failure))?
            }
        };
        let status = answer.status();
        let body = answer.into_string()?;
        anyhow::ensure!(
            (200..300).contains(&status),
            "native hook returned HTTP {status}: {body}"
        );
        Ok(serde_json::from_str(&body)?)
    };
    let envelope_id = || {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("current epoch");
        format!("n-{}-{}", now.as_millis(), Uuid::new_v4())
    };
    let first = envelope_id();
    let response = hook(&first)?;
    assert!(
        response["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .is_some_and(|text| text.contains(message))
    );
    assert_eq!(
        response["_gobby_delivery_receipt"]["original_envelope_id"],
        first
    );
    let repeated = hook(&envelope_id())?;
    assert!(!repeated.to_string().contains(message));
    assert!(repeated["_gobby_delivery_receipt"].is_null());
    assert!(seed_mail("message-state", &[message])?["delivered_at"].is_null());
    assert!(!root.path().join("backend-started").exists());
    Ok(())
}

/// Python's body for a path no route claims (Starlette's default 404).
fn not_found() -> Value {
    serde_json::json!({"detail": "Not Found"})
}

fn id(text: &str) -> Uuid {
    Uuid::parse_str(text).expect("a fixture id parses")
}

fn count(run: &RunDatabase, query: &str) -> Result<i64> {
    Ok(client(run.url())?.query_one(query, &[])?.get(0))
}

/// The machine row's first_seen (as text) and ref, if it exists.
fn machine_row(run: &RunDatabase) -> Result<Option<(String, Option<i32>)>> {
    Ok(client(run.url())?
        .query_opt(
            "SELECT first_seen::text, ref FROM machines WHERE id = $1",
            &[&id(MACHINE_ID)],
        )?
        .map(|row| (row.get(0), row.get(1))))
}

/// The machine's live key ids.
fn api_key_ids(run: &RunDatabase) -> Result<Vec<Uuid>> {
    Ok(client(run.url())?
        .query(
            "SELECT id FROM api_keys WHERE machine_id = $1 AND revoked_at IS NULL ORDER BY id",
            &[&id(MACHINE_ID)],
        )?
        .iter()
        .map(|row| row.get(0))
        .collect())
}

fn system_session_exists(run: &RunDatabase) -> Result<bool> {
    Ok(client(run.url())?
        .query_opt(
            "SELECT 1 FROM sessions WHERE id = $1",
            &[&system_session_id(id(MACHINE_ID))],
        )?
        .is_some())
}

fn fixture_path() -> PathBuf {
    Path::new(env!("CARGO_BIN_EXE_gdaemon"))
        .parent()
        .expect("the target directory")
        .join("examples/no_worker_serve_fixture")
}

/// A running fixture child; stopped with SIGTERM, then killed, when it is dropped.
struct Boot {
    child: Child,
    stderr: PathBuf,
}

impl Boot {
    fn stderr(&self) -> String {
        std::fs::read_to_string(&self.stderr).unwrap_or_default()
    }

    fn exited(&mut self) -> Option<ExitStatus> {
        self.child.try_wait().expect("poll the fixture")
    }
}

impl Drop for Boot {
    fn drop(&mut self) {
        if self.exited().is_none() {
            let _ = Command::new("/bin/kill")
                .args(["-TERM", &self.child.id().to_string()])
                .status();
            let deadline = Instant::now() + Duration::from_secs(10);
            while self.exited().is_none() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Boots the fixture in `root`, its isolation checked first; `name` names its output files.
fn boot(root: &FixtureRoot, name: &str) -> Boot {
    boot_with(root, name, &fixture_path(), |_| {})
}

/// [`boot`] of the example at `fixture`, with `adjust` applied to the command once its isolation
/// is checked.
fn boot_with(
    root: &FixtureRoot,
    name: &str,
    fixture: &Path,
    adjust: impl FnOnce(&mut Command),
) -> Boot {
    assert!(
        fixture.is_file(),
        "build the {} example first",
        fixture.display()
    );
    let mut command = fixture_command(fixture, root.path());
    assert_fixture_isolation(root, &command);
    adjust(&mut command);
    let stderr = root.path().join(format!("{name}.stderr"));
    let stdout = File::create(root.path().join(format!("{name}.stdout"))).expect("stdout file");
    command
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(File::create(&stderr).expect("stderr file"));
    Boot {
        child: command.spawn().expect("spawn the fixture"),
        stderr,
    }
}

fn accepts(port: u16) -> bool {
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    TcpStream::connect_timeout(&address, Duration::from_millis(200)).is_ok()
}

/// What a bounded wait on a boot saw.
#[derive(Debug, Default)]
struct Watched {
    exited: Option<ExitStatus>,
    accepted: bool,
    refused_answer: bool,
    elapsed: Duration,
}

/// Watches `boot` until it exits, until its port accepts when `until_accept`, or for `within`.
/// While the port accepts, each pass also records whether `/api/tasks` answered refused.
fn watch(boot: &mut Boot, port: u16, within: Duration, until_accept: bool) -> Watched {
    let started = Instant::now();
    let mut seen = Watched::default();
    loop {
        if accepts(port) {
            seen.accepted = true;
            if until_accept {
                break;
            }
            if get(port, "/api/tasks").is_some_and(|(_, body)| body["error"] == "backend_refused") {
                seen.refused_answer = true;
            }
        }
        if let Some(status) = boot.exited() {
            seen.exited = Some(status);
            break;
        }
        if started.elapsed() >= within {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    seen.elapsed = started.elapsed();
    seen
}

fn wait_accept(boot: &mut Boot, port: u16) -> Watched {
    watch(boot, port, BOOT_WAIT, true)
}

/// An unauthenticated GET over a fresh connection: the status and JSON body, if any answered.
fn get(port: u16, path: &str) -> Option<(u16, Value)> {
    get_with_headers(port, path, "")
}

fn get_with_headers(port: u16, path: &str, headers: &str) -> Option<(u16, Value)> {
    request_with_headers(port, "GET", path, headers)
}

fn request_with_headers(
    port: u16,
    method: &str,
    path: &str,
    headers: &str,
) -> Option<(u16, Value)> {
    request_with_body(port, method, path, headers, "")
}

fn request_with_body(
    port: u16,
    method: &str,
    path: &str,
    headers: &str,
    body: &str,
) -> Option<(u16, Value)> {
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(2)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n{headers}Content-Length: {}\r\n\r\n{body}",
        body.len(),
    )
    .ok()?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).ok()?;
    let split = raw.windows(4).position(|window| window == b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&raw[..split]).to_ascii_lowercase();
    let status = head.split_whitespace().nth(1)?.parse().ok()?;
    let mut body = raw[split + 4..].to_vec();
    if head.contains("transfer-encoding: chunked") {
        body = dechunk(&body);
    }
    Some((status, serde_json::from_slice(&body).unwrap_or(Value::Null)))
}

fn dechunk(mut raw: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    while let Some(line) = raw.windows(2).position(|window| window == b"\r\n") {
        let size = std::str::from_utf8(&raw[..line])
            .ok()
            .and_then(|text| usize::from_str_radix(text.trim(), 16).ok())
            .unwrap_or(0);
        if size == 0 || raw.len() < line + 2 + size {
            break;
        }
        body.extend_from_slice(&raw[line + 2..line + 2 + size]);
        raw = &raw[(line + 4 + size).min(raw.len())..];
    }
    body
}

/// Asserts that `path` answers the typed refusal with `reason`.
fn assert_refused(port: u16, path: &str, reason: &str, stderr: &str) {
    let answer = get(port, path);
    let refusal = answer
        .as_ref()
        .and_then(|(_, body)| body["backend"]["refusal"].as_str());
    assert_eq!(
        refusal,
        Some(reason),
        "{path} answers the refusal: {answer:?}\nfixture stderr:\n{stderr}"
    );
    let (status, body) = answer.expect("an answer");
    assert_eq!(status, 503, "{path}");
    assert_eq!(body["error"], "backend_refused", "{path}");
    assert_eq!(body["backend"]["state"], "refused", "{path}");
}

/// Asserts that an admitted boot runs no worker: the native row answers done, gobby start's poll
/// passes, no backend child is spawned while the lease is held, and a row no family claims answers
/// Python's 404.
fn assert_admitted_without_a_worker(
    root: &FixtureRoot,
    port: u16,
    run: &RunDatabase,
) -> Result<()> {
    assert_admitted_without_a_worker_within(root, port, run, BOOT_WAIT)
}

fn assert_admitted_without_a_worker_within(
    root: &FixtureRoot,
    port: u16,
    run: &RunDatabase,
    within: Duration,
) -> Result<()> {
    let started = Instant::now();
    let mut answers: Vec<String> = Vec::new();
    let row = loop {
        match get(port, "/api/admin/startup-progress") {
            Some((200, body)) if body["done"] == true => break Some(body),
            Some(answer) => {
                let answer = format!("{answer:?}");
                if !answers.contains(&answer) {
                    answers.push(answer);
                }
            }
            None => {}
        }
        if started.elapsed() >= within {
            break None;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let row = row.with_context(|| {
        format!("the native row reports done within {within:?}; it answered: {answers:?}")
    })?;
    assert_eq!(row["done"], Value::Bool(true), "the start is done: {row}");

    let poll = run_poll(&poll_python(), root)?;
    assert_eq!(
        poll.status.code(),
        Some(0),
        "gobby start's poll passes\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&poll.stdout),
        String::from_utf8_lossy(&poll.stderr)
    );

    std::thread::sleep(Duration::from_secs(2));
    let unclaimed = get(port, "/api/unclaimed-probe");
    assert!(
        !root.path().join("backend-started").exists(),
        "no backend child was spawned; /api/unclaimed-probe answered {unclaimed:?}"
    );
    assert_eq!(
        count(run, "SELECT count(*) FROM deployment_runtime")?,
        1,
        "the lease's row is held"
    );
    assert_eq!(
        unclaimed,
        Some((404, not_found())),
        "a row no family claims answers Python's 404"
    );
    Ok(())
}

/// Asserts that the watched boot exited with status 1.
fn assert_exit_1(seen: &Watched) {
    let code = seen.exited.and_then(|status| status.code());
    assert_eq!(code, Some(1), "the boot exits 1: {seen:?}");
}

/// Asserts that the sticky refusal started no worker and holds no database authority.
fn assert_no_authority(root: &FixtureRoot, run: &RunDatabase) -> Result<()> {
    assert!(
        !root.path().join("backend-started").exists(),
        "no worker was started"
    );
    assert_eq!(
        count(run, "SELECT count(*) FROM deployment_runtime")?,
        0,
        "no lease row is held"
    );
    Ok(())
}

#[test]
fn fixture_isolation_refuses_a_leaking_command() {
    let program = Path::new("/usr/bin/true");
    let refuses = |root: &FixtureRoot, command: &Command| {
        std::panic::catch_unwind(AssertUnwindSafe(|| assert_fixture_isolation(root, command)))
            .is_err()
    };
    let root = FixtureRoot::new(UNDIALED_URL);
    assert!(
        !refuses(&root, &fixture_command(program, root.path())),
        "the builder's own command passes"
    );

    let mut extra = fixture_command(program, root.path());
    extra.env("EXTRA_KEY_SENTINEL", "1");
    assert!(refuses(&root, &extra), "an extra explicit entry is refused");

    let mut outside_home = fixture_command(program, root.path());
    outside_home.env("HOME", "/tmp/outside-the-fixture-root");
    assert!(
        refuses(&root, &outside_home),
        "a HOME outside the root is refused"
    );

    let other_database = FixtureRoot::new(UNDIALED_URL);
    other_database.write_bootstrap(
        &UNDIALED_URL.replace(":60892/", ":5432/"),
        &other_database.files_home(),
    );
    assert!(
        refuses(
            &other_database,
            &fixture_command(program, other_database.path())
        ),
        "a database other than the test hub's is refused"
    );

    let outside_files = FixtureRoot::new(UNDIALED_URL);
    outside_files.write_bootstrap(UNDIALED_URL, Path::new("/tmp/outside-the-fixture-root"));
    assert!(
        refuses(
            &outside_files,
            &fixture_command(program, outside_files.path())
        ),
        "a files_home outside the root is refused"
    );
}

#[test]
fn a_fixture_root_on_the_second_test_hub_writes_its_port_into_the_bootstrap() {
    let run_url = "postgresql://gobby_test:gobby_test@127.0.0.1:60893/gobby_test_undialed";
    let root = FixtureRoot::new(run_url);
    let written: Value =
        serde_json::from_slice(&std::fs::read(root.bootstrap_path()).expect("read the bootstrap"))
            .expect("the bootstrap is JSON");
    let database_url = written["database_url"]
        .as_str()
        .expect("the bootstrap names a database URL");
    let parsed: postgres::Config = database_url.parse().expect("the bootstrap URL parses");
    assert_eq!(
        parsed.get_ports(),
        [60893],
        "the bootstrap keeps the second test hub's port"
    );
}

/// The parent-only variable, its name and value unique to this test.
const PARENT_ONLY_NAME: &str = "GOBBY_PARENT_ONLY_SENTINEL";
const PARENT_ONLY_VALUE: &str = "parent-only-5d7e";

#[test]
fn fixture_builder_gives_the_child_only_the_allowlist() {
    // SAFETY: nextest runs this test alone in its own process, and a plain test starts no other
    // thread, so nothing reads the environment while it changes.
    unsafe { std::env::set_var(PARENT_ONLY_NAME, PARENT_ONLY_VALUE) };
    assert_eq!(
        std::env::var(PARENT_ONLY_NAME).as_deref(),
        Ok(PARENT_ONLY_VALUE)
    );
    let root = FixtureRoot::new(UNDIALED_URL);

    let output = fixture_command(Path::new("/usr/bin/env"), root.path())
        .output()
        .expect("run env in the child");

    let printed = String::from_utf8_lossy(&output.stdout);
    assert!(
        !printed.contains(PARENT_ONLY_NAME) && !printed.contains(PARENT_ONLY_VALUE),
        "the parent's variable reached the child: {printed}"
    );
    let keys: BTreeSet<&str> = printed
        .lines()
        .filter_map(|line| line.split_once('=').map(|(key, _)| key))
        .collect();
    let allowed: BTreeSet<&str> = ALLOWLIST.into_iter().collect();
    assert_eq!(keys, allowed, "the child's environment is the allowlist");
}

#[test]
fn first_boot_on_empty_hub_applies_finds_personal_and_refuses_no_user() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    let root = FixtureRoot::new(run.url());
    let mut boot = boot(&root, "boot");

    let seen = watch(&mut boot, root.ports.http, SCHEMA_BOOT_WAIT, true);

    assert_eq!(
        current_version(&run).ok(),
        Some(head()),
        "the empty hub is applied to head ({seen:?})\nfixture stderr:\n{}",
        boot.stderr()
    );
    assert_eq!(
        count(
            &run,
            "SELECT count(*) FROM projects WHERE name = '_personal' AND deleted_at IS NULL"
        )?,
        1,
        "the _personal project exists"
    );
    for path in ["/api/admin/startup-progress", "/api/tasks"] {
        assert_refused(root.ports.http, path, NO_USER, &boot.stderr());
    }
    let held = watch(&mut boot, root.ports.http, Duration::from_secs(3), false);
    assert_eq!(held.exited, None, "the refused daemon stays up: {held:?}");
    assert_no_authority(&root, &run)
}

fn wait_for_content_marker(
    boot: &mut Boot,
    root: &FixtureRoot,
    name: &str,
    marker: &str,
) -> Result<()> {
    let completed = root.path().join(marker);
    let started = Instant::now();
    while !completed.exists() {
        let elapsed = started.elapsed();
        let exit = boot.exited();
        assert!(
            elapsed < BOOT_WAIT && exit.is_none(),
            "isolated boot {name} did not write {marker} after {elapsed:?} \
             (wait limit {BOOT_WAIT:?}, child exit {exit:?}):\n{}",
            boot.stderr()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    std::fs::remove_file(completed)?;
    Ok(())
}

#[test]
fn off_tree_native_start_publishes_embedded_templates_once() -> Result<()> {
    let Some(run) = ready_database() else {
        return Ok(());
    };
    let mut database = client(run.url())?;
    seed(&mut database, true)?;
    let root = FixtureRoot::new(run.url());
    let registries = [
        "prompts",
        "agent_definitions",
        "rule_definitions",
        "pipeline_definitions",
        "session_variable_defaults",
        "detection_manifests",
        "mcp_server_templates",
    ];
    let snapshot = |database: &mut postgres::Client, table: &str| -> Result<Vec<String>> {
        let rows = database.query(
            &format!("SELECT jsonb_build_array(t.xmin::text, to_jsonb(t))::text FROM {table} t ORDER BY 1"),
            &[],
        )?;
        Ok(rows.into_iter().map(|row| row.get(0)).collect())
    };
    for table in registries {
        assert!(snapshot(&mut database, table)?.is_empty(), "fresh {table}");
    }

    let start = |name| -> Result<Boot> {
        let mut boot = boot_with(&root, name, &fixture_path(), |command| {
            command.arg("--publish-embedded-templates");
        });
        assert_admitted_without_a_worker_within(&root, root.ports.http, &run, TEMPLATE_BOOT_WAIT)
            .with_context(|| format!("Native fixture stderr:\n{}", boot.stderr()))?;
        wait_for_content_marker(&mut boot, &root, name, "embedded-publication-complete")?;
        Ok(boot)
    };
    let mut first = start("templates-first")?;
    let mut published = Vec::new();
    for table in registries {
        let rows = snapshot(&mut database, table)?;
        assert!(!rows.is_empty(), "off-tree boot publishes embedded {table}");
        published.push(rows);
    }
    let revisions = snapshot(&mut database, "definition_revisions")?;
    assert!(first.exited().is_none(), "the first boot is still running");
    drop(first);

    let mut second = start("templates-second")?;
    for (table, before) in registries.into_iter().zip(published) {
        assert_eq!(
            snapshot(&mut database, table)?,
            before,
            "repeat boot rewrites {table}"
        );
    }
    assert_eq!(snapshot(&mut database, "definition_revisions")?, revisions);
    assert!(
        second.exited().is_none(),
        "the second boot is still running"
    );
    Ok(())
}

#[test]
fn no_worker_start_keeps_the_landed_import_off_by_default() -> Result<()> {
    let Some(run) = ready_database() else {
        return Ok(());
    };
    seed(&mut client(run.url())?, true)?;
    let root = FixtureRoot::new(run.url());
    write_startup_pipeline(&root)?;
    let boot = boot(&root, "landed-default-off");
    assert_admitted_without_a_worker(&root, root.ports.http, &run)
        .with_context(|| format!("Native fixture stderr:\n{}", boot.stderr()))?;
    assert_eq!(
        count(
            &run,
            "SELECT count(*) FROM pipeline_definitions WHERE name = 'startup-fixture'"
        )?,
        0
    );
    Ok(())
}

fn write_startup_pipeline(root: &FixtureRoot) -> Result<()> {
    let pipelines = root.path().join("workflows/pipelines");
    std::fs::create_dir_all(&pipelines)?;
    std::fs::write(
        pipelines.join("startup-fixture.yaml"),
        "name: startup-fixture\ntype: pipeline\nsteps:\n  - id: sample\n    exec: echo sample\n",
    )?;
    Ok(())
}

#[test]
fn no_worker_start_imports_landed_definitions_after_template_publication() -> Result<()> {
    let Some(run) = ready_database() else {
        return Ok(());
    };
    let mut database = client(run.url())?;
    seed(&mut database, true)?;
    let root = FixtureRoot::new(run.url());
    write_startup_pipeline(&root)?;
    assert_eq!(count(&run, "SELECT count(*) FROM pipeline_definitions")?, 0);
    let mut boot = boot_with(&root, "landed-start", &fixture_path(), |command| {
        command.args(["--publish-embedded-templates", "--import-landed"]);
    });
    assert_admitted_without_a_worker_within(&root, root.ports.http, &run, TEMPLATE_BOOT_WAIT)
        .with_context(|| format!("Native fixture stderr:\n{}", boot.stderr()))?;
    wait_for_content_marker(&mut boot, &root, "landed-start", "landed-import-complete")?;
    assert!(root.path().join("embedded-publication-complete").exists());
    assert_eq!(
        std::fs::read_to_string(root.path().join("landed-import-invocations"))?,
        "completed\n",
        "one native import completed in this boot"
    );
    let rows = database.query(
        "SELECT imported.created_at = imported.updated_at,
                COALESCE((SELECT max(published.created_at) < imported.created_at
                          FROM pipeline_definitions AS published
                          WHERE published.name <> imported.name), false)
         FROM pipeline_definitions AS imported
         WHERE imported.name = 'startup-fixture' AND imported.deleted_at IS NULL",
        &[],
    )?;
    assert_eq!(rows.len(), 1, "startup imports the landed definition");
    assert!(
        rows[0].get::<_, bool>(0),
        "the importer does not rewrite it"
    );
    assert!(
        rows[0].get::<_, bool>(1),
        "templates publish before the landed import"
    );
    assert!(!root.path().join("backend-started").exists());
    Ok(())
}

#[test]
fn native_startup_passes_agent_and_rule_literals_to_the_combined_extractor() -> Result<()> {
    static SAW: AtomicU8 = AtomicU8::new(0);
    const AGENT: u8 = 1;
    const RULE: u8 = 2;
    let Some(run) = ready_database() else {
        return Ok(());
    };
    let pool = Pool::build(
        run.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-tpl-startup-extractor".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let agents = [AgentFile {
        relative_path: Path::new("workflows/agents/synth-startup-agent.yaml"),
        contents: Ok(r#"name: synth-startup-agent
prompts: {agent: synthetic prompt}
workflows: {rule_selectors: {}}
step_workflow:
  steps:
    - name: begin
      transitions:
        - to: finish
          when: "write_paths_match(a, b, '^agent$')"
    - name: finish
"#),
    }];
    let rules = [RuleFile {
        relative_path: Path::new("startup.yaml"),
        text: r#"rules:
  synth-startup-rule:
    event: before_tool
    effect:
      type: block
      reason: "{{ 'rule' | regex_replace('^rule$', 'ok') }}"
"#,
        project_id: None,
    }];
    let issues = runtime.block_on(sync_startup_content_with_extractor(
        &pool,
        StartupFiles {
            agents: Some(&agents),
            rules: Some(RuleScan {
                files: &rules,
                tag: "gobby",
                project_id: None,
                authoritative: true,
            }),
            ..StartupFiles::default()
        },
        |text| {
            let patterns = cap_patterns(text);
            for pattern in &patterns {
                match pattern.as_str() {
                    "^agent$" => SAW.fetch_or(AGENT, Ordering::Relaxed),
                    "^rule$" => SAW.fetch_or(RULE, Ordering::Relaxed),
                    _ => continue,
                };
            }
            patterns
        },
    ));
    assert!(issues.is_empty(), "startup issues: {issues:?}");
    assert_eq!(
        SAW.load(Ordering::Relaxed),
        AGENT | RULE,
        "startup should supply both agent and rule literals to the combined extractor"
    );
    assert_eq!(
        count(
            &run,
            "SELECT count(*) FROM agent_definitions WHERE name = 'synth-startup-agent'"
        )?,
        1
    );
    assert_eq!(
        count(
            &run,
            "SELECT count(*) FROM rule_definitions WHERE name = 'synth-startup-rule'"
        )?,
        1
    );
    Ok(())
}

#[test]
fn sole_user_boot_writes_identity_before_admission_and_second_boot_keeps_it() -> Result<()> {
    let Some(run) = ready_database() else {
        return Ok(());
    };
    seed(&mut client(run.url())?, true)?;
    let root = FixtureRoot::new(run.url());

    let mut first = boot(&root, "first");
    let seen = wait_accept(&mut first, root.ports.http);
    let machine = machine_row(&run)?;
    let keys = api_key_ids(&run)?;
    let session = system_session_exists(&run)?;
    assert!(
        machine
            .as_ref()
            .is_some_and(|(_, node_ref)| node_ref.is_some()),
        "the machine row and its ref exist when the port first accepts ({seen:?}): {machine:?}\n\
         fixture stderr:\n{}",
        first.stderr()
    );
    assert!(seen.accepted, "the port accepts connections: {seen:?}");
    assert_eq!(keys.len(), 1, "the machine's key exists before admission");
    assert!(session, "the system session exists before admission");
    assert_admitted_without_a_worker(&root, root.ports.http, &run)?;
    drop(first);

    let mut second = boot(&root, "second");
    let again = wait_accept(&mut second, root.ports.http);

    assert!(
        again.accepted,
        "the port accepts connections on the second boot: {again:?}"
    );
    assert_eq!(machine_row(&run)?, machine, "first_seen and ref are kept");
    assert_eq!(api_key_ids(&run)?, keys, "the key is kept");
    assert!(system_session_exists(&run)?, "the system session is kept");
    assert_admitted_without_a_worker(&root, root.ports.http, &run)
}

#[test]
fn no_worker_start_refuses_an_existing_database_from_a_fresh_home() -> Result<()> {
    let Some(run) = ready_database() else {
        anyhow::bail!("workerless restart refusal test requires the isolated hub");
    };
    seed(&mut client(run.url())?, true)?;
    let original = FixtureRoot::new(run.url());
    let mut first = boot(&original, "first");
    wait_for_row_matching(&mut first, original.ports.http, BOOT_WAIT, |row| {
        row["done"] == true
    })
    .map_err(|seen| anyhow::anyhow!("first start did not finish: {seen}\n{}", first.stderr()))?;
    drop(first);

    let other = FixtureRoot::new(run.url());
    assert!(!other.path().join(".secret_kek").exists());
    let mut second = boot(&other, "second");
    let seen = watch(&mut second, other.ports.http, BOOT_WAIT, false);
    let stderr = second.stderr();
    assert!(
        stderr.contains("Error: active configuration bindings are unavailable"),
        "the second home cannot open the existing database's bindings ({seen:?}):\n{stderr}"
    );
    assert_exit_1(&seen);
    assert!(!other.path().join(".secret_kek").exists());
    Ok(())
}

/// Python resolves a relative home before it creates the key there. A home that contains `..`
/// is served without a key, because the sandbox policy could deny another directory. Only a
/// Rust-mode start creates a key, so this boots the Rust-mode example.
#[test]
fn a_relative_home_gets_a_signing_key_unless_it_names_a_parent() -> Result<()> {
    let Some(run) = ready_database() else {
        return Ok(());
    };
    seed(&mut client(run.url())?, true)?;
    let root = FixtureRoot::new(run.url());
    let parent = root.path().parent().expect("the root has a parent");
    let name = Path::new(root.path().file_name().expect("the root has a name"));
    let key = capability_signing_key_path(root.path());
    let fixture = fixture_path().with_file_name("rust_runner_serve_fixture");

    for (label, home, creates) in [
        ("parent", name.join("..").join(name), false),
        ("plain", name.to_owned(), true),
    ] {
        let mut served = boot_with(&root, label, &fixture, |command| {
            command.current_dir(parent).env("GOBBY_HOME", &home);
        });
        let seen = wait_accept(&mut served, root.ports.http);
        assert!(
            seen.accepted,
            "{label}: the port accepts connections ({seen:?})\nfixture stderr:\n{}",
            served.stderr()
        );
        assert_eq!(
            key.exists(),
            creates,
            "{label}: GOBBY_HOME={}\nfixture stderr:\n{}",
            home.display(),
            served.stderr()
        );
    }
    assert!(read_capability_signing_key(root.path()).is_ok());
    Ok(())
}

#[cfg(unix)]
#[test]
fn no_worker_start_recovers_memory_before_admitting_records() -> Result<()> {
    let Some(run) = ready_database() else {
        return Ok(());
    };
    let mut database = client(run.url())?;
    seed(&mut database, true)?;
    let project = Uuid::new_v4();
    let orphan = Uuid::new_v4();
    database.execute(
        "INSERT INTO projects (id, name) VALUES ($1, 'memory recovery fixture')",
        &[&project],
    )?;
    database.execute(
        "INSERT INTO memory_dream_runs (id, project_id, status) VALUES ($1, $2, 'running')",
        &[&orphan, &project],
    )?;
    let root = FixtureRoot::new(run.url());
    let bootstrap_file = root.bootstrap_path();
    let mut bootstrap: Value = serde_json::from_slice(&std::fs::read(&bootstrap_file)?)?;
    bootstrap["front_door"]["routes"]["memory"] = "native".into();
    std::fs::write(bootstrap_file, serde_json::to_vec(&bootstrap)?)?;
    persist_fixture_epoch(&mut database, &root, &memory_fixture_epoch())?;
    let port = root.ports.http;
    let mut lock_client = client(run.url())?;
    let mut reconcile_lock = lock_client.transaction()?;
    reconcile_lock.query_one(
        "SELECT id FROM memory_dream_runs WHERE id = $1 FOR UPDATE",
        &[&orphan],
    )?;

    let mut boot = boot_with(&root, "recovery", &fixture_path(), |command| {
        command.arg("--memory-recovery");
    });
    assert!(wait_accept(&mut boot, port).accepted, "{}", boot.stderr());
    let row = wait_for_row(&mut boot, port, BOOT_WAIT).map_err(anyhow::Error::msg)?;
    assert_eq!(row["restart_recovery_pending"], true);
    let credential = std::fs::read_to_string(root.path().join("break_glass"))?;
    let headers = format!("X-Gobby-Break-Glass: {}\r\n", credential.trim());
    let memory_status = || {
        // The invalid query distinguishes native admission from the no-worker fallback.
        get_with_headers(port, "/api/memories?limit=invalid", &headers).map(|answer| answer.0)
    };
    let orphan_status = |database: &mut postgres::Client| -> Result<String> {
        Ok(database
            .query_one(
                "SELECT status FROM memory_dream_runs WHERE id = $1",
                &[&orphan],
            )?
            .get(0))
    };
    assert_eq!(
        memory_status(),
        Some(404),
        "memory claims requests before projection repair; orphan status is {}",
        orphan_status(&mut database)?,
    );
    reconcile_lock.commit()?;

    wait_for_row_matching(&mut boot, port, BOOT_WAIT, |row| {
        row["restart_recovery_pending"] == false
    })
    .map_err(anyhow::Error::msg)
    .context("native recovery stayed pending")?;
    assert_eq!(orphan_status(&mut database)?, "interrupted");
    assert_eq!(memory_status(), Some(422));
    assert!(!root.path().join("backend-started").exists());
    Ok(())
}

#[test]
fn no_worker_memory_selection_uses_the_real_serve_composition() -> Result<()> {
    const INVALIDATE: &str = "/api/memories/invalidate";
    const MAINTENANCE_WRITES: [&str; 5] = [
        "/api/memories/reconcile?dry_run=true",
        "/api/memories/embeddings/reindex",
        "/api/memories/crossrefs/rebuild",
        "/api/memories/graph/rebuild",
        "/api/memories/graph/clear",
    ];
    for native in [false, true] {
        // One database per home: a second home cannot open the first one's secret store.
        let Some(run) = ready_database() else {
            anyhow::bail!("memory serve wiring test requires the isolated hub");
        };
        let mut database = client(run.url())?;
        seed(&mut database, true)?;
        let project = Uuid::new_v4();
        let orphan = Uuid::new_v4();
        let memory = Uuid::new_v4();
        database.execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'native memory composition')",
            &[&project],
        )?;
        database.execute(
            "INSERT INTO memory_dream_runs (id, project_id, status) VALUES ($1, $2, 'running')",
            &[&orphan, &project],
        )?;
        database.execute(
            "INSERT INTO memories (id, project_id, content) VALUES ($1, $2, 'maintenance fixture')",
            &[&memory, &project],
        )?;
        let root = memory_fixture_root(run.url(), native)?;
        let signing_key = [0x7a; 32];
        if native {
            write_capability_signing_key(root.path(), &signing_key)?;
            persist_fixture_epoch(&mut database, &root, &memory_fixture_epoch())?;
        }
        let mut lock_client = client(run.url())?;
        let mut lock = lock_client.transaction()?;
        lock.query_one(
            "SELECT id FROM memory_dream_runs WHERE id = $1 FOR UPDATE",
            &[&orphan],
        )?;

        let mut served = boot(&root, "native-memory-composition");
        let port = root.ports.http;
        assert!(
            wait_accept(&mut served, port).accepted,
            "{}",
            served.stderr()
        );
        wait_for_row(&mut served, port, BOOT_WAIT).map_err(anyhow::Error::msg)?;
        let credential = std::fs::read_to_string(root.path().join("break_glass"))?;
        let headers = format!("X-Gobby-Break-Glass: {}\r\n", credential.trim());
        let records = || {
            get_with_headers(port, "/api/memories?limit=invalid", &headers)
                .context("the memory route did not answer")
        };
        let mut differences = Vec::new();
        if native {
            let refused = request_with_headers(port, "POST", INVALIDATE, "");
            if !matches!(&refused, Some((401, body)) if body["code"] != "memory_unavailable") {
                let diagnosis = refused
                    .as_ref()
                    .map(|(status, body)| (*status, body["code"] == "memory_unavailable"));
                differences.push(format!("unauthenticated POST {INVALIDATE} before readiness (status, memory_unavailable): {diagnosis:?}"));
            }
            let agent = memory_maintenance_agent(&mut database, project, &signing_key)?;
            let snapshot = |database: &mut postgres::Client| -> Result<String> {
                Ok(database
                    .query_one(
                        "SELECT to_jsonb(m)::text FROM memories m WHERE id = $1",
                        &[&memory],
                    )?
                    .get(0))
            };
            let initial = snapshot(&mut database)?;
            for path in std::iter::once(INVALIDATE).chain(MAINTENANCE_WRITES) {
                let operator_reply = request_with_headers(port, "POST", path, &headers);
                let operator_shape = operator_reply
                    .as_ref()
                    .map(|(status, body)| (*status, memory_unavailable_flags(body, &root)));
                if operator_shape != Some((503, [true, false, false, false])) {
                    differences.push(format!("operator POST {path} before readiness (status; memory_unavailable, backend, loopback, home): {operator_shape:?}"));
                }
                let agent_reply = request_with_headers(port, "POST", path, &agent);
                let agent_shape = agent_reply.as_ref().map(|(status, body)| {
                    (
                        *status,
                        body["code"] == "route_not_permitted",
                        body["code"] == "invalid_token",
                        body["code"] == "session_invalid",
                    )
                });
                if agent_shape != Some((401, true, false, false)) {
                    differences.push(format!("agent POST {path} before readiness (status, route_not_permitted, invalid_token, session_invalid): {agent_shape:?}"));
                }
                if snapshot(&mut database)? != initial {
                    differences.push(format!("POST {path} wrote before readiness"));
                }
            }
        }
        // Native recovery settles the Dream run before the projection repair that admits
        // records, so the locked row keeps the records route closed.
        let (status, body) = records()?;
        if native {
            if status != 503 || body["code"] != "memory_unavailable" {
                differences.push(format!(
                    "Native records with a locked Dream orphan: {status}, memory_unavailable={}",
                    body["code"] == "memory_unavailable"
                ));
            }
        } else if status != 503 || body["backend"]["state"] != "down" {
            let backend_down = body["backend"]["state"] == "down";
            differences.push(format!(
                "Proxy records before readiness: {status}, backend_down={backend_down}"
            ));
        }
        lock.commit()?;
        wait_for_row_matching(&mut served, port, BOOT_WAIT, |row| {
            row["restart_recovery_pending"] == false
        })
        .map_err(anyhow::Error::msg)?;
        let status: String = database
            .query_one(
                "SELECT status FROM memory_dream_runs WHERE id = $1",
                &[&orphan],
            )?
            .get(0);
        if status != if native { "interrupted" } else { "running" } {
            differences.push(format!("orphan after recovery (Native {native}): {status}"));
        }
        let (status, _) = records()?;
        if status != if native { 422 } else { 503 } {
            differences.push(format!(
                "records after recovery (Native {native}): {status}"
            ));
        }
        if native {
            let served = request_with_headers(port, "POST", INVALIDATE, &headers);
            let shape = served
                .as_ref()
                .map(|(status, body)| (*status, body["crossrefs_cleared"].as_u64()));
            if shape != Some((200, Some(0))) {
                differences.push(format!("operator POST {INVALIDATE} after recovery (status, cross-references cleared): {shape:?}"));
            }
        }
        assert!(!root.path().join("backend-started").exists());
        assert!(differences.is_empty(), "{}", differences.join("\n"));
    }
    Ok(())
}

fn memory_unavailable_flags(body: &Value, root: &FixtureRoot) -> [bool; 4] {
    let public = body.to_string();
    [
        body["code"] == "memory_unavailable",
        body.get("backend").is_some(),
        public.contains("127.0.0.1"),
        public.contains(root.path().to_string_lossy().as_ref()),
    ]
}

fn memory_fixture_epoch() -> Value {
    json!({
        "desired_values": {},
        "active_values": {},
        "desired_overrides": {},
        "pending_restart_keys": [],
        "failed_live_keys": {},
        "desired_bindings": {},
        "active_bindings": {},
    })
}

fn persist_fixture_epoch(
    database: &mut postgres::Client,
    root: &FixtureRoot,
    state: &Value,
) -> Result<()> {
    let token = gobby_core::grant::deployment_token(root.path());
    database.execute(
        "INSERT INTO config_active_state (deployment_token, revision, state)
         VALUES ($1, 1, $2::text::jsonb)",
        &[&token, &state.to_string()],
    )?;
    Ok(())
}

#[test]
fn no_worker_native_memory_refuses_missing_active_config() -> Result<()> {
    assert_eq!(
        check_no_worker_memory_config("missing", None, false)?,
        (503, 503, 1)
    );
    Ok(())
}

#[test]
fn no_worker_native_memory_refuses_unreadable_active_config() -> Result<()> {
    assert_eq!(
        check_no_worker_memory_config("unreadable", Some(json!({"active_values": []})), false)?,
        (503, 503, 1)
    );
    Ok(())
}

#[test]
fn no_worker_native_memory_accepts_published_omitted_settings() -> Result<()> {
    assert_eq!(
        check_no_worker_memory_config("valid-omitted", Some(memory_fixture_epoch()), true)?,
        (200, 201, 2)
    );
    Ok(())
}

#[cfg(feature = "memory-recovery-fixture")]
#[test]
fn no_worker_native_invalidate_reports_unresolved_graph_binding() -> Result<()> {
    let run = ready_database().context("graph binding control requires an isolated test hub")?;
    let mut database = client(run.url())?;
    seed(&mut database, true)?;
    let project = Uuid::new_v4();
    let source = Uuid::new_v4();
    let target = Uuid::new_v4();
    database.execute(
        "INSERT INTO projects (id, name) VALUES ($1, 'graph binding control')",
        &[&project],
    )?;
    database.execute(
        "INSERT INTO memories (id, project_id, content) VALUES
         ($1, $3, 'Cross-reference source'), ($2, $3, 'Cross-reference target')",
        &[&source, &target, &project],
    )?;
    database.execute(
        "INSERT INTO memory_crossrefs (source_id, target_id, similarity) VALUES ($1, $2, 0.8)",
        &[&source, &target],
    )?;

    let graph = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
    graph.set_nonblocking(true)?;
    let root = memory_fixture_root(run.url(), true)?;
    let mut epoch = memory_fixture_epoch();
    persist_fixture_epoch(&mut database, &root, &epoch)?;
    let port = root.ports.http;
    let mut served = boot_with(&root, "memory-graph-binding", &fixture_path(), |command| {
        command.arg("--memory-coordination");
    });
    wait_for_row_matching(&mut served, port, BOOT_WAIT, |row| {
        row["done"] == true && row["restart_recovery_pending"] == false
    })
    .map_err(anyhow::Error::msg)?;
    memory_coordination::wait_for_config_revision(&root, 1)?;

    // Publish the unbound reference after startup has repaired the initial configuration.
    // The production poller must load it before the invalidate request.
    epoch["active_values"] = json!({
        "databases.falkordb.host": "127.0.0.1",
        "databases.falkordb.port": graph.local_addr()?.port(),
        "databases.falkordb.password": format!("$secret:{}", Uuid::new_v4()),
    });
    let token = gobby_core::grant::deployment_token(root.path());
    let published = database.execute(
        "UPDATE config_active_state SET revision = 2, state = $2::text::jsonb
         WHERE deployment_token = $1 AND revision = 1",
        &[&token, &epoch.to_string()],
    )?;
    anyhow::ensure!(
        published == 1,
        "missing initial graph binding fixture epoch"
    );
    memory_coordination::wait_for_config_revision(&root, 2)?;

    let credential = std::fs::read_to_string(root.path().join("break_glass"))?;
    let headers = format!("X-Gobby-Break-Glass: {}\r\n", credential.trim());
    let (status, report) = request_with_headers(port, "POST", "/api/memories/invalidate", &headers)
        .context("operator invalidate response")?;
    assert_eq!(status, 200);
    assert!(!root.path().join("backend-started").exists());
    assert!(matches!(
        graph.accept(),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
    ));
    assert_eq!(report["crossrefs_cleared"], 1);
    assert!(report.get("vectors_cleared").is_none() && report.get("vectors_error").is_none());
    assert!(report.get("graph_cleared").is_none());
    assert!(
        report["graph_error"] == "Graph clear failed",
        "invalidate must report a safe error for an unresolved graph binding"
    );
    std::fs::write(root.path().join("memory-observer-stop"), [])?;
    Ok(())
}

#[cfg(feature = "memory-recovery-fixture")]
#[test]
fn no_worker_dream_recovery_preserves_orphans_without_usable_config() -> Result<()> {
    for (label, state) in [
        ("published", Some(memory_fixture_epoch())),
        ("missing", None),
        ("unreadable", Some(json!({"active_values": []}))),
    ] {
        let run = ready_database().context("dream recovery test requires the isolated hub")?;
        let mut database = client(run.url())?;
        seed(&mut database, true)?;
        let project = Uuid::new_v4();
        let orphan = Uuid::new_v4();
        let memory = Uuid::new_v4();
        database.execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'dream recovery config fixture')",
            &[&project],
        )?;
        database.execute(
            "INSERT INTO memory_dream_runs (id, project_id, status) VALUES ($1, $2, 'running')",
            &[&orphan, &project],
        )?;
        database.execute(
            "INSERT INTO memories (id, project_id, content) VALUES ($1, $2, 'recovery memory fixture')",
            &[&memory, &project],
        )?;
        let snapshot = |database: &mut postgres::Client| -> Result<(String, String, String)> {
            let row = database.query_one(
                "SELECT r.status, to_jsonb(r)::text, to_jsonb(m)::text
                   FROM memory_dream_runs r CROSS JOIN memories m
                  WHERE r.id = $1 AND m.id = $2",
                &[&orphan, &memory],
            )?;
            Ok((row.get(0), row.get(1), row.get(2)))
        };
        let before = snapshot(&mut database)?;
        assert_eq!(before.0, "running");
        let root = memory_fixture_root(run.url(), true)?;
        if let Some(state) = state {
            persist_fixture_epoch(&mut database, &root, &state)?;
        }
        // Ordinary Serve has no dream recovery until CP-WAVE3-CUT.
        // The existing workerless fixture gives this test that recovery slot.
        let mut served = boot_with(&root, label, &fixture_path(), |command| {
            command.arg("--memory-recovery");
        });
        assert!(wait_accept(&mut served, root.ports.http).accepted);
        let published = label == "published";
        wait_for_dream_recovery(&mut served, &root, label, published)?;
        assert!(!root.path().join("backend-started").exists());
        let after = snapshot(&mut database)?;
        if published {
            assert_eq!(after.0, "interrupted", "published recovery must run");
        } else {
            assert!(
                after.1 == before.1,
                "{label} recovery changed the orphan run"
            );
            assert!(after.2 == before.2, "{label} recovery changed its memory");
        }
    }
    Ok(())
}

/// Waits until the Dream reconcile succeeded, or failed because no configuration is usable.
/// A failed reconcile leaves recovery pending.
fn wait_for_dream_recovery(
    served: &mut Boot,
    root: &FixtureRoot,
    label: &str,
    usable: bool,
) -> Result<()> {
    // A corrupt row prevents routed logging from activating. A successful read of
    // an absent row activates it even though the epoch remains unpublished.
    let recovery_log = if label == "unreadable" {
        served.stderr.clone()
    } else {
        root.path().join("logs/daemon.log")
    };
    wait_for_row_matching(served, root.ports.http, BOOT_WAIT, |row| {
        if usable {
            return row["restart_recovery_pending"] == false;
        }
        // A failed Dream reconcile leaves the daemon ready with memory refused.
        row["done"] == true
            && row["restart_recovery_pending"] == false
            && std::fs::read_to_string(&recovery_log).is_ok_and(|log| {
                log.contains(
                    "recovery step memory_dream_reconcile failed: native recovery step failed",
                )
            })
    })
    .map_err(anyhow::Error::msg)
    .with_context(|| format!("waiting for {label} dream recovery result"))?;
    Ok(())
}

fn check_no_worker_memory_config(
    label: &str,
    state: Option<Value>,
    usable: bool,
) -> Result<(u16, u16, usize)> {
    let run = ready_database().context("memory configuration test requires the isolated hub")?;
    let mut database = client(run.url())?;
    seed(&mut database, true)?;
    let project = Uuid::new_v4();
    let seeded = Uuid::new_v4();
    database.execute(
        "INSERT INTO projects (id, name) VALUES ($1, 'memory config fixture')",
        &[&project],
    )?;
    database.execute(
        "INSERT INTO memories (id, project_id, content) VALUES ($1, $2, 'distinctive existing memory')",
        &[&seeded, &project],
    )?;
    let body = json!({
        "content": "distinctive config readiness fixture",
        "rationale": "verify native memory readiness",
        "project_id": project,
    })
    .to_string();
    let search = format!("/api/memories/search?q=distinctive&project_id={project}");
    let snapshot = |database: &mut postgres::Client| -> Result<Vec<String>> {
        Ok(database
            .query("SELECT to_jsonb(m)::text FROM memories m ORDER BY id", &[])?
            .into_iter()
            .map(|row| row.get(0))
            .collect())
    };
    let initial = snapshot(&mut database)?;

    let root = memory_fixture_root(run.url(), true)?;
    if let Some(state) = state {
        persist_fixture_epoch(&mut database, &root, &state)?;
    }
    let port = root.ports.http;
    let mut served = boot(&root, label);
    assert!(
        wait_accept(&mut served, port).accepted,
        "fixture did not accept HTTP"
    );
    wait_for_dream_recovery(&mut served, &root, label, usable)?;
    let credential = std::fs::read_to_string(root.path().join("break_glass"))?;
    let operator = format!("X-Gobby-Break-Glass: {}\r\n", credential.trim());
    let operator_json = format!("{operator}Content-Type: application/json\r\n");
    let search_denied = get_with_headers(port, &search, "").context("anonymous search response")?;
    let create_denied = request_with_body(
        port,
        "POST",
        "/api/memories",
        "Content-Type: application/json\r\n",
        "{}",
    )
    .context("anonymous malformed create response")?;
    for (status, response) in [search_denied, create_denied] {
        assert_eq!(status, 401, "{label} anonymous request");
        assert_ne!(response["code"], "memory_unavailable");
    }

    let (search_status, search_body) =
        get_with_headers(port, &search, &operator).context("operator search response")?;
    let (create_status, create_body) =
        request_with_body(port, "POST", "/api/memories", &operator_json, &body)
            .context("operator create response")?;
    let (malformed_status, malformed_body) =
        request_with_body(port, "POST", "/api/memories", &operator_json, "{}")
            .context("operator malformed create response")?;
    assert!(!root.path().join("backend-started").exists());
    let after = snapshot(&mut database)?;
    if usable {
        assert_eq!(search_body["results"][0]["id"], json!(seeded));
        assert_eq!(create_body["project_id"], json!(project));
        assert_eq!(malformed_status, 422, "published config permits validation");
    } else {
        assert_eq!(
            (
                search_status,
                memory_unavailable_flags(&search_body, &root),
                create_status,
                memory_unavailable_flags(&create_body, &root),
                malformed_status,
                memory_unavailable_flags(&malformed_body, &root),
                after == initial,
            ),
            (
                503,
                [true, false, false, false],
                503,
                [true, false, false, false],
                503,
                [true, false, false, false],
                true
            ),
            "{label} search, valid and malformed create, and unchanged durable state"
        );
    }
    Ok((search_status, create_status, after.len()))
}

fn memory_maintenance_agent(
    database: &mut postgres::Client,
    project: Uuid,
    signing_key: &[u8],
) -> Result<String> {
    let session = Uuid::new_v4();
    let run = Uuid::new_v4();
    let machine = id(MACHINE_ID);
    database.execute(
        "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
         VALUES ($1, $2, $3, 'codex', $4, 'active')",
        &[&session, &session.to_string(), &machine, &project],
    )?;
    database.execute(
        "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                 provider, prompt, status, started_at)
         VALUES ($1, $2, $3, $3, 'codex', 'synthetic prompt', 'running', now())",
        &[&run, &machine, &session],
    )?;
    database.execute(
        "UPDATE sessions SET agent_run_id = $1, agent_depth = 1 WHERE id = $2",
        &[&run, &session],
    )?;
    let now = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())?;
    let token = mint_agent_token(
        signing_key,
        &AgentTokenClaims {
            session_id: &session.to_string(),
            project_id: &project.to_string(),
            machine_id: MACHINE_ID,
            iat: now,
            exp: now + 3600,
            agent_run_id: Some(&run.to_string()),
            managed_execution_id: None,
            kind: Some("agent_run"),
        },
    );
    Ok(format!(
        "Authorization: Bearer {token}\r\nX-Gobby-Caller-Project-Id: {project}\r\n\
         X-Gobby-Session-Id: {session}\r\nX-Gobby-Agent-Run-Id: {run}\r\n"
    ))
}

fn memory_fixture_root(url: &str, native: bool) -> Result<FixtureRoot> {
    let root = FixtureRoot::new(url);
    let path = root.bootstrap_path();
    let mut bootstrap: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    let backend = if native { "native" } else { "proxy" };
    bootstrap["front_door"]["routes"]["memory"] = backend.into();
    std::fs::write(path, serde_json::to_vec(&bootstrap)?)?;
    Ok(root)
}

#[test]
fn no_worker_memory_retention_stays_withheld_without_core_services() -> Result<()> {
    for native in [true, false] {
        // One database per home: a second home cannot open the first one's secret store.
        let Some(run) = ready_database() else {
            anyhow::bail!("memory retention test requires the isolated hub");
        };
        let mut database = client(run.url())?;
        seed(&mut database, true)?;
        let project = Uuid::new_v4();
        database.execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'native retention composition')",
            &[&project],
        )?;
        let expired = Uuid::new_v4();
        database.execute(
            "INSERT INTO memories (id, project_id, content, dream_action, deleted_at)
             VALUES ($1, $2, 'expired memory', 'delete', now() - interval '365 days')",
            &[&expired, &project],
        )?;
        let root = memory_fixture_root(run.url(), native)?;
        let path = root.bootstrap_path();
        let mut bootstrap: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        bootstrap["front_door"]["routes"]["health"] = "native".into();
        std::fs::write(path, serde_json::to_vec(&bootstrap)?)?;
        persist_fixture_epoch(&mut database, &root, &memory_fixture_epoch())?;
        let mut served = boot(&root, "memory-retention-composition");
        let port = root.ports.http;
        let mut reason = Value::Null;
        let result = wait_for_row_matching(&mut served, port, BOOT_WAIT, |row| {
            if row["restart_recovery_pending"] != false {
                return false;
            }
            let Some((200, health)) = get(port, "/api/health") else {
                return false;
            };
            reason = health["gdaemon"]["periodic"]["withheld"]["session-expire"].clone();
            reason == "withheld:CoreServices"
        });
        assert!(
            result.is_ok(),
            "Native {native}: session-expire withholding {reason}, startup {result:?}"
        );
        assert!(
            database
                .query_opt("SELECT id FROM memories WHERE id = $1", &[&expired])?
                .is_some(),
            "Native {native}: workerless startup purged the due row"
        );
    }
    Ok(())
}

#[test]
fn pending_migration_boot_applies_verifies_and_admits() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    seed(&mut baseline_only(&run)?, true)?;
    assert!(current_version(&run)? < head(), "a migration is pending");
    let root = FixtureRoot::new(run.url());
    let mut boot = boot(&root, "boot");

    let seen = watch(&mut boot, root.ports.http, SCHEMA_BOOT_WAIT, true);

    assert_eq!(
        current_version(&run).ok(),
        Some(head()),
        "the pending hub is applied to head ({seen:?})\nfixture stderr:\n{}",
        boot.stderr()
    );
    assert!(seen.accepted, "the port accepts connections: {seen:?}");
    assert_admitted_without_a_worker(&root, root.ports.http, &run)
}

#[test]
fn hub_ahead_by_destructive_receipt_stays_up_refusing_every_row() -> Result<()> {
    let Some(run) = ready_database() else {
        return Ok(());
    };
    let mut seeded = client(run.url())?;
    seed(&mut seeded, true)?;
    let ahead = head() + 1;
    seeded.execute(
        "INSERT INTO schema_migrations(version, filename, checksum, applied_at) \
         VALUES ($1, $2, 'fixture', NOW())",
        &[&ahead, &format!("{ahead}_fixture_destructive.sql")],
    )?;
    let root = FixtureRoot::new(run.url());
    let paths = ["/api/admin/startup-progress", "/api/tasks", "/api/sessions"];

    let mut first = boot(&root, "first");
    wait_accept(&mut first, root.ports.http);
    for path in paths {
        assert_refused(root.ports.http, path, VERIFY_REFUSED, &first.stderr());
    }
    let detail = format!(
        "binary-embedded schema identity v{} does not match database schema v{ahead}",
        head()
    );
    assert!(
        first.stderr().contains(&detail),
        "the detail is logged: {}",
        first.stderr()
    );
    let held = watch(&mut first, root.ports.http, Duration::from_secs(2), false);
    assert_eq!(held.exited, None, "the refusing daemon stays up: {held:?}");
    assert_refused(
        root.ports.http,
        "/api/tasks",
        VERIFY_REFUSED,
        &first.stderr(),
    );
    assert_no_authority(&root, &run)?;
    drop(first);

    let mut second = boot(&root, "second");
    wait_accept(&mut second, root.ports.http);
    assert_refused(
        root.ports.http,
        "/api/tasks",
        VERIFY_REFUSED,
        &second.stderr(),
    );
    drop(second);

    seeded.execute(
        "DELETE FROM schema_migrations WHERE version = $1",
        &[&ahead],
    )?;
    let mut third = boot(&root, "third");
    let seen = wait_accept(&mut third, root.ports.http);
    assert!(
        seen.accepted,
        "the boot after the receipt is deleted binds: {seen:?}"
    );
    let answer = get(root.ports.http, "/api/tasks");
    assert!(
        answer
            .as_ref()
            .is_some_and(|(_, body)| body["error"] != "backend_refused"),
        "the hub at head is not refused: {answer:?}"
    );
    Ok(())
}

#[test]
fn apply_time_error_exits_and_is_not_sticky() -> Result<()> {
    let Some(run) = ready_database() else {
        return Ok(());
    };
    let mut seeded = client(run.url())?;
    seed(&mut seeded, true)?;
    seeded.execute(
        "DELETE FROM schema_migrations WHERE version = $1",
        &[&head()],
    )?;
    seeded.execute(
        "UPDATE schema_migrations SET checksum = 'drifted' WHERE version = $1",
        &[&(BASELINE_VERSION + 1)],
    )?;
    let root = FixtureRoot::new(run.url());
    let mut boot = boot(&root, "boot");

    let seen = watch(&mut boot, root.ports.http, EXIT_WAIT, false);

    assert!(
        boot.stderr()
            .contains("receipt mismatch for schema asset v"),
        "the apply error is printed ({seen:?}):\n{}",
        boot.stderr()
    );
    assert_exit_1(&seen);
    assert!(!seen.refused_answer, "the port never answered refused");
    Ok(())
}

/// Refuses connections on `port` for `delay`, then relays each one to the test hub on `hub_port`.
fn relay_after(port: u16, hub_port: u16, delay: Duration) {
    std::thread::spawn(move || {
        std::thread::sleep(delay);
        let listener = TcpListener::bind(("127.0.0.1", port)).expect("bind the relay");
        for inbound in listener.incoming().flatten() {
            let Ok(outbound) = TcpStream::connect(("127.0.0.1", hub_port)) else {
                continue;
            };
            for (mut from, mut to) in [
                (inbound.try_clone(), outbound.try_clone()),
                (outbound.try_clone(), inbound.try_clone()),
            ]
            .into_iter()
            .filter_map(|(from, to)| Some((from.ok()?, to.ok()?)))
            {
                std::thread::spawn(move || {
                    let _ = std::io::copy(&mut from, &mut to);
                    let _ = to.shutdown(std::net::Shutdown::Write);
                });
            }
        }
    });
}

#[test]
fn postgres_up_during_retry_delays_still_starts() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    seed(&mut baseline_only(&run)?, true)?;
    let port = ephemeral_port()?;
    let root = FixtureRoot::through(run.url(), port);
    relay_after(port, root.hub_port, Duration::from_millis(600));
    let mut boot = boot(&root, "boot");

    let seen = wait_accept(&mut boot, root.ports.http);

    assert_eq!(
        current_version(&run).ok(),
        Some(head()),
        "the hub that came up during the delays is applied ({seen:?})\nfixture stderr:\n{}",
        boot.stderr()
    );
    assert!(seen.accepted, "the port accepts connections: {seen:?}");
    assert_admitted_without_a_worker(&root, root.ports.http, &run)
}

#[test]
fn unreachable_postgres_exits_nonzero() -> Result<()> {
    let port = ephemeral_port()?;
    let root = FixtureRoot::through(UNDIALED_URL, port);
    let mut boot = boot(&root, "boot");

    let seen = watch(&mut boot, root.ports.http, EXIT_WAIT, false);

    assert!(
        boot.stderr()
            .contains("PostgreSQL hub unavailable during startup (attempt 4)"),
        "the retry warnings are printed ({seen:?}):\n{}",
        boot.stderr()
    );
    assert_exit_1(&seen);
    Ok(())
}

#[test]
fn readiness_failure_exits_nonzero_with_the_message_in_the_log() -> Result<()> {
    let Some(run) = ready_database() else {
        return Ok(());
    };
    seed(&mut client(run.url())?, false)?;
    let root = FixtureRoot::new(run.url());
    let mut boot = boot(&root, "boot");

    let seen = watch(&mut boot, root.ports.http, BOOT_WAIT, false);

    assert!(
        boot.stderr().contains(QDRANT_MISSING),
        "the readiness message is printed ({seen:?}):\n{}",
        boot.stderr()
    );
    assert_exit_1(&seen);
    assert!(!seen.accepted, "the port never accepted");
    Ok(())
}

/// A failed readiness check ends the native start with exit 1 and one stderr line,
/// `Fatal error: {message}`, and no other line repeats the message. The prefix follows Python
/// (runner_lifecycle.py:342-348); the one-line rule is the native contract, since Python's
/// `logger.exception` may repeat the message in its traceback.
#[test]
fn readiness_failure_prints_fatal_error_and_the_message_on_stderr_and_exits_1() -> Result<()> {
    let Some(run) = ready_database() else {
        return Ok(());
    };
    seed(&mut client(run.url())?, false)?;
    let root = FixtureRoot::new(run.url());
    let mut boot = boot(&root, "boot");

    let seen = watch(&mut boot, root.ports.http, BOOT_WAIT, false);

    let stderr = boot.stderr();
    let mentions: Vec<&str> = stderr
        .lines()
        .filter(|line| line.contains(QDRANT_MISSING))
        .collect();
    assert_eq!(
        mentions.len(),
        1,
        "one stderr line carries the readiness message ({seen:?}):\n{stderr}"
    );
    assert!(
        mentions[0].contains(&format!("Fatal error: {QDRANT_MISSING}")),
        "the readiness message is printed after `Fatal error: ` ({seen:?}):\n{stderr}"
    );
    assert_exit_1(&seen);
    assert!(!seen.accepted, "the port never accepted");
    Ok(())
}

/// Stores the seal vector's `fixture` secret and names it as the FalkorDB password.
fn seed_password_reference(client: &mut postgres::Client, vector: &Value) -> Result<()> {
    client.execute(
        "INSERT INTO secrets (id, name, encrypted_value, project_id) VALUES \
         (gen_random_uuid(), 'fixture', $1, '00000000-0000-0000-0000-000000000002'::uuid)",
        &[&vector["encrypted_secret"].as_str()],
    )?;
    client.execute(
        "INSERT INTO config_store (key, value) \
         VALUES ('databases.falkordb.password', '\"$secret:fixture\"')",
        &[],
    )?;
    Ok(())
}

/// The real start opens the stored password before any lease lifetime: it gets past the password
/// to the next refusal, the Qdrant URL no row holds.
#[test]
fn readiness_opens_the_stored_password_before_the_lease() -> Result<()> {
    let Some(run) = ready_database() else {
        return Ok(());
    };
    let vector: Value = serde_json::from_str(SECRET_VECTOR)?;
    let mut seeded = client(run.url())?;
    seed(&mut seeded, false)?;
    seed_password_reference(&mut seeded, &vector)?;
    seeded.execute(
        "INSERT INTO secret_key_material (id, wrapped_dek, kek_posture) \
         VALUES ('default', $1, 'key_file')",
        &[&vector["wrapped_dek"].as_str()],
    )?;
    let root = FixtureRoot::new(run.url());
    let kek = vector["kek"].as_str().expect("the vector's kek");
    std::fs::write(root.path().join(".secret_kek"), kek)?;
    let mut boot = boot(&root, "boot");

    let seen = watch(&mut boot, root.ports.http, BOOT_WAIT, false);

    let stderr = boot.stderr();
    assert!(
        stderr.contains(&format!("Fatal error: {QDRANT_MISSING}")),
        "the start opened the password and went on to the Qdrant check ({seen:?}):\n{stderr}"
    );
    assert_exit_1(&seen);
    Ok(())
}

/// A password that cannot be opened ends the start with the fixed text, and one stderr line before
/// it names the error's class. No key material is created for it.
#[test]
fn unopened_password_prints_its_class_and_the_fixed_text() -> Result<()> {
    let Some(run) = ready_database() else {
        return Ok(());
    };
    let vector: Value = serde_json::from_str(SECRET_VECTOR)?;
    let mut seeded = client(run.url())?;
    seed(&mut seeded, false)?;
    seed_password_reference(&mut seeded, &vector)?;
    let root = FixtureRoot::new(run.url());
    let mut boot = boot(&root, "boot");

    let seen = watch(&mut boot, root.ports.http, BOOT_WAIT, false);

    let stderr = boot.stderr();
    let lines: Vec<&str> = stderr
        .lines()
        .filter(|line| line.contains("FalkorDB"))
        .collect();
    assert_eq!(
        lines,
        [
            "readiness: FalkorDB password reference could not be opened (secret key unavailable)",
            "Fatal error: FalkorDB credentials could not be opened; run `gobby install`",
        ],
        "the reason's class precedes the fixed text ({seen:?}):\n{stderr}"
    );
    assert_exit_1(&seen);
    assert_eq!(
        count(&run, "SELECT count(*) FROM secret_key_material")?,
        0,
        "the refused start created no key material"
    );
    assert!(
        !root.path().join(".secret_kek").exists(),
        "the refused start created no key file"
    );
    Ok(())
}

/// Runs the checkout's `_poll_startup_progress` against `port` with `max_wait=20`, and prints
/// the seconds the poll call alone took on stdout, so interpreter start and import time on a
/// loaded host do not count against the fail-fast bound.
const POLL_SCRIPT: &str = "import sys, time\n\
from gobby.cli.daemon_start import _poll_startup_progress\n\
started = time.monotonic()\n\
ok = _poll_startup_progress(int(sys.argv[1]), max_wait=20)\n\
print(f'poll-seconds={time.monotonic() - started}')\n\
sys.exit(0 if ok else 1)\n";

/// The poll call's own duration, read from the `poll-seconds=` line `POLL_SCRIPT` prints.
fn poll_seconds(stdout: &str) -> Option<Duration> {
    stdout
        .lines()
        .find_map(|line| line.strip_prefix("poll-seconds="))
        .and_then(|value| value.trim().parse::<f64>().ok())
        .map(Duration::from_secs_f64)
}

/// The checkout's interpreter, which the poll child runs.
fn poll_python() -> PathBuf {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let python = checkout_python(&repo_root);
    assert!(python.is_file(), "run uv sync first");
    python
}

/// Runs the poll against the root's port in a child with a cleared environment inside the root.
fn run_poll(python: &Path, root: &FixtureRoot) -> Result<std::process::Output> {
    Ok(Command::new(python)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", root.path())
        .env("GOBBY_HOME", root.path())
        .env("GOBBY_TEST_PROTECT", "1")
        .current_dir(root.path())
        .args(["-I", "-c", POLL_SCRIPT, &root.ports.http.to_string()])
        .output()?)
}

#[test]
fn pythons_poll_fails_fast_on_the_live_typed_refusal() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    let python = poll_python();
    let root = FixtureRoot::new(run.url());
    let mut boot = boot(&root, "boot");
    wait_accept(&mut boot, root.ports.http);

    let poll = run_poll(&python, &root)?;

    let stderr = String::from_utf8_lossy(&poll.stderr);
    let stdout = String::from_utf8_lossy(&poll.stdout);
    let elapsed = poll_seconds(&stdout)
        .unwrap_or_else(|| panic!("the poll reports its own duration: {stdout}\n{stderr}"));
    let line = format!("  ! Backend unavailable: {NO_USER}");
    assert!(
        stderr.lines().any(|printed| printed == line),
        "the poll shows the typed refusal: {stderr}\nfixture stderr:\n{}",
        boot.stderr()
    );
    assert_eq!(poll.status.code(), Some(1), "the poll fails");
    assert!(
        elapsed < Duration::from_secs(5),
        "the poll failed fast: {elapsed:?}"
    );
    Ok(())
}

/// Polls the startup-progress row until it answers 200, the boot exits, or `within` passes. A
/// 503, standby included, is retried. Gives the 200 body, or every distinct answer seen.
fn wait_for_row(boot: &mut Boot, port: u16, within: Duration) -> Result<Value, String> {
    wait_for_row_matching(boot, port, within, |_| true)
}

fn wait_for_row_matching(
    boot: &mut Boot,
    port: u16,
    within: Duration,
    mut matches: impl FnMut(&Value) -> bool,
) -> Result<Value, String> {
    let started = Instant::now();
    let mut seen: Vec<String> = Vec::new();
    while started.elapsed() < within {
        match get(port, "/api/admin/startup-progress") {
            Some((200, body)) if matches(&body) => return Ok(body),
            Some((status, body)) => {
                let answer = format!("{status} {body}");
                if !seen.contains(&answer) {
                    seen.push(answer);
                }
            }
            None => {}
        }
        if let Some(status) = boot.exited() {
            seen.push(format!("the boot exited: {status}"));
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(seen.join("\n"))
}

#[test]
fn hub_step_shows_on_the_live_row() -> Result<()> {
    let Some(run) = ready_database() else {
        return Ok(());
    };
    seed(&mut client(run.url())?, true)?;
    let root = FixtureRoot::new(run.url());
    let mut boot = boot(&root, "boot");
    wait_accept(&mut boot, root.ports.http);

    let row = wait_for_row_matching(&mut boot, root.ports.http, BOOT_WAIT, |row| {
        row["done"] == true
    });

    let body = match row {
        Ok(body) => body,
        Err(seen) => panic!(
            "the native row reports done within {BOOT_WAIT:?}; it answered:\n{seen}\n\
             fixture stderr:\n{}",
            boot.stderr()
        ),
    };
    let completed = body["steps_completed"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        completed.contains(&Value::from("PostgreSQL hub initialized")),
        "the hub step is on the row: {body}"
    );
    assert_eq!(body["done"], Value::Bool(true), "the start is done: {body}");
    assert_admitted_without_a_worker(&root, root.ports.http, &run)
}

#[test]
fn pythons_poll_passes_against_the_live_native_row() -> Result<()> {
    let Some(run) = ready_database() else {
        return Ok(());
    };
    let python = poll_python();
    seed(&mut client(run.url())?, true)?;
    let root = FixtureRoot::new(run.url());
    let mut boot = boot(&root, "boot");
    wait_accept(&mut boot, root.ports.http);
    if let Err(seen) = wait_for_row(&mut boot, root.ports.http, BOOT_WAIT) {
        panic!(
            "the native row answers 200 before the poll starts; it answered:\n{seen}\n\
             fixture stderr:\n{}",
            boot.stderr()
        );
    }

    let poll = run_poll(&python, &root)?;

    let stdout = String::from_utf8_lossy(&poll.stdout);
    let stderr = String::from_utf8_lossy(&poll.stderr);
    assert_eq!(
        poll.status.code(),
        Some(0),
        "the poll passes\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    for line in [
        "Subsystem initialization:",
        "  + PostgreSQL hub initialized",
    ] {
        assert!(
            stdout.lines().any(|printed| printed == line),
            "stdout has {line:?}: {stdout}"
        );
    }
    assert_admitted_without_a_worker(&root, root.ports.http, &run)
}

/// The header lines of a WebSocket upgrade, each ending in CRLF.
const UPGRADE_HEADERS: &str = "Upgrade: websocket\r\nConnection: Upgrade\r\n\
Sec-WebSocket-Key: AAAAAAAAAAAAAAAAAAAAAA==\r\nSec-WebSocket-Version: 13\r\n";

/// Sends `GET path` with the `extra` header lines (each ending in CRLF) over a fresh connection to
/// `port` and reads one answer by its content length, without waiting for the connection to
/// close: its status and body, the body as JSON when it parses and as text otherwise. `None` when
/// nothing answered or the answer carries no content length.
fn send_get(port: u16, path: &str, extra: &str) -> Option<(u16, Value)> {
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(2)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{extra}\r\n"
    )
    .ok()?;
    let mut raw = Vec::new();
    loop {
        if let Some(split) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&raw[..split]).to_ascii_lowercase();
            let length: usize = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))?
                .trim()
                .parse()
                .ok()?;
            let body_start = split + 4;
            if raw.len() >= body_start + length {
                let status = head.split_whitespace().nth(1)?.parse().ok()?;
                let body = &raw[body_start..body_start + length];
                let body = serde_json::from_slice(body)
                    .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(body).into_owned()));
                return Some((status, body));
            }
        }
        let mut chunk = [0_u8; 4096];
        match stream.read(&mut chunk) {
            Ok(read) if read > 0 => raw.extend_from_slice(&chunk[..read]),
            _ => return None,
        }
    }
}

#[test]
fn admitted_no_worker_boot_forwards_nothing_to_the_backend_target() -> Result<()> {
    let Some(run) = ready_database() else {
        return Ok(());
    };
    seed(&mut client(run.url())?, true)?;
    let root = FixtureRoot::new(run.url());
    // A multi-thread runtime keeps the recorder accepting while this thread blocks.
    let runtime = tokio::runtime::Runtime::new()?;
    let target = SocketAddr::from(([127, 0, 0, 1], root.ports.http_backend()));
    let (_, dialed) = runtime.block_on(recording_listener(target));
    let mut boot = boot(&root, "boot");
    wait_accept(&mut boot, root.ports.http);

    let ready = wait_for_row_matching(&mut boot, root.ports.http, BOOT_WAIT, |row| {
        row["done"] == true
    });
    let row = match ready {
        Ok(body) => body,
        Err(seen) => panic!(
            "the native row reports done within {BOOT_WAIT:?}; it answered:\n{seen}\n\
             fixture stderr:\n{}",
            boot.stderr()
        ),
    };
    assert_eq!(row["done"], Value::Bool(true), "the start is done: {row}");
    let key = read_hub_database_bootstrap_file(&root.bootstrap_path())?
        .and_then(|bootstrap| bootstrap.api_key)
        .expect("the boot adopted a local API key into the bootstrap");
    let authorization = format!("Authorization: Bearer {key}\r\n");

    assert_eq!(
        send_get(root.ports.http, "/api/unclaimed-probe", &authorization),
        Some((404, not_found())),
        "an authenticated unclaimed row answers Python's 404 without dialing\nfixture stderr:\n{}",
        boot.stderr()
    );
    let upgrade = format!("{authorization}{UPGRADE_HEADERS}");
    assert_eq!(
        send_get(root.ports.http, "/api/upgrade-probe", &upgrade),
        Some((404, not_found())),
        "an authenticated unclaimed upgrade answers Python's 404 without dialing"
    );
    for port in [root.ports.http, root.ports.websocket] {
        let _ = send_get(port, "/ws", &upgrade);
    }
    assert_eq!(
        get(root.ports.http, "/api/admin/startup-progress").map(|(status, _)| status),
        Some(200),
        "the native row still answers"
    );
    runtime.block_on(assert_never_dialed(&dialed, Duration::from_secs(1)));
    assert_admitted_without_a_worker(&root, root.ports.http, &run)
}

/// The no-worker front door in process, against a recording stand-in for the backend target: a
/// request no family claims answers Python's 404 where the worker form proxies it.
mod in_process {
    use std::collections::BTreeMap;
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, OnceLock, PoisonError};
    use std::time::Duration;

    use axum::body::Body;
    use bytes::Bytes;
    use gobby_core::api_key_format;
    use gobby_core::bootstrap::RouteBackend;
    use gobby_daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
    use gobby_daemon::front_door::health::BackendState;
    use gobby_daemon::front_door::proxy::{self, ProxyClient};
    use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
    use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
    use gobby_daemon::startup::StartForm;
    use http_body_util::BodyExt;
    use hyper::{HeaderMap, Request, StatusCode};
    use serde_json::Value;

    use super::super::common::{assert_never_dialed, recording_listener};
    use super::not_found;

    /// A path no family's prefix covers.
    const UNCLAIMED: &str = "/api/unclaimed-probe";
    /// A path under the native health family's prefix that its router does not route.
    const UNDER_PREFIX: &str = "/api/health/unrouted-probe";
    /// A WebSocket upgrade path no family claims.
    const UPGRADE: &str = "/api/upgrade-probe";
    /// The message `not_found` logs.
    const NO_ROUTE: &str = "no route claims this request";

    /// A recording stand-in for the backend target, and its dial count.
    async fn stub_backend() -> (SocketAddr, Arc<AtomicUsize>) {
        recording_listener("127.0.0.1:0".parse().expect("an ephemeral address")).await
    }

    /// A door on `target` whose health family is native, with `client`'s start form.
    fn door(target: SocketAddr, client: ProxyClient) -> FrontDoor {
        let auth = AuthState::new("boot-secret".into(), None, Default::default()).expect("auth");
        let mut state = FrontDoorState::new(target, BackendState::Down, Arc::new(auth));
        state.client = client;
        let routes = BTreeMap::from([("health".to_owned(), RouteBackend::Native)]);
        let table = RouteTable::new(FAMILIES, &routes, &state);
        FrontDoor::new(state, table)
    }

    /// A GET of `path`, asking to upgrade to WebSocket when `upgrade`, with `authorization`.
    fn request(path: &str, upgrade: bool, authorization: Option<&str>) -> Request<Body> {
        let mut request = Request::get(path);
        if let Some(authorization) = authorization {
            request = request.header("authorization", authorization);
        }
        if upgrade {
            request = request
                .header("upgrade", "websocket")
                .header("connection", "Upgrade")
                .header("sec-websocket-key", "AAAAAAAAAAAAAAAAAAAAAA==")
                .header("sec-websocket-version", "13");
        }
        request.body(Body::empty()).expect("request")
    }

    /// The status, headers and collected body `door` answers `request` with.
    async fn answer(door: &FrontDoor, request: Request<Body>) -> (StatusCode, HeaderMap, Bytes) {
        let response = door
            .handle(request, "127.0.0.1:1234".parse().expect("peer"), false)
            .await;
        let status = response.status();
        let headers = response.headers().clone();
        let body = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        (status, headers, body)
    }

    /// Asserts that `door` answers `request` with Python's 404: JSON, no `Retry-After`.
    async fn status_with_not_found_body(
        door: &FrontDoor,
        request: Request<Body>,
        what: &str,
    ) -> StatusCode {
        let (status, headers, body) = answer(door, request).await;
        let body: Value = serde_json::from_slice(&body).expect("a JSON body");
        assert_eq!(body, not_found(), "{what} answers Python's body");
        assert_eq!(
            headers.get("content-type").map(|value| value.as_bytes()),
            Some(b"application/json".as_slice()),
            "{what} answers JSON"
        );
        assert!(
            headers.get("retry-after").is_none(),
            "{what} carries no Retry-After"
        );
        status
    }

    async fn assert_not_found(door: &FrontDoor, request: Request<Body>, what: &str) {
        let status = status_with_not_found_body(door, request, what).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{what} answers 404");
    }

    /// Every log record of this process, each its level, target and fields.
    fn logs() -> &'static Mutex<Vec<String>> {
        static LOGS: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
        LOGS.get_or_init(|| {
            use tracing_subscriber::layer::SubscriberExt as _;
            let subscriber = tracing_subscriber::Registry::default().with(Capture);
            let _ = tracing::subscriber::set_global_default(subscriber);
            Mutex::default()
        })
    }

    fn captured() -> Vec<String> {
        logs()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    struct Capture;

    #[derive(Default)]
    struct Fields(String);

    impl tracing::field::Visit for Fields {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.0.push_str(&format!(" {}={value:?}", field.name()));
        }
    }

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Capture {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _context: tracing_subscriber::layer::Context<'_, S>,
        ) {
            let mut fields = Fields::default();
            event.record(&mut fields);
            logs()
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(format!(
                    "{} {}{}",
                    event.metadata().level(),
                    event.metadata().target(),
                    fields.0
                ));
        }
    }

    #[tokio::test]
    async fn no_worker_unclaimed_path_answers_404_with_log_ui_off() {
        let _ = logs();
        let (target, dialed) = stub_backend().await;
        let door = door(target, proxy::client_for(StartForm::NoWorker));

        let (status, _, _) =
            answer(&door, request(UNCLAIMED, false, Some("Bearer not-a-key"))).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "a bad key answers 401 before any 404"
        );
        assert_not_found(
            &door,
            request(&format!("{UNCLAIMED}?token=query-secret"), false, None),
            UNCLAIMED,
        )
        .await;

        let records = captured();
        let line = records
            .iter()
            .find(|record| record.contains(NO_ROUTE))
            .unwrap_or_else(|| panic!("the 404 is logged: {records:?}"));
        assert!(
            line.starts_with("INFO gobby.daemon "),
            "the record is an info on the daemon target: {line}"
        );
        assert!(line.contains(" method=GET"), "the method is logged: {line}");
        assert!(
            line.contains(&format!(" path={UNCLAIMED}")),
            "the path is logged: {line}"
        );
        assert!(
            !line.contains("query-secret") && !line.contains("token="),
            "the query is never logged: {line}"
        );
        assert_never_dialed(&dialed, Duration::from_millis(200)).await;
    }

    /// Resolves every API key to one identity.
    struct AnyKey;

    impl KeyResolver for AnyKey {
        fn resolve<'a>(&'a self, _key_hash: &'a str) -> ResolveFuture<'a> {
            Box::pin(async {
                Ok(Some(KeyIdentity {
                    user_id: "user-1".into(),
                    machine_id: "machine-1".into(),
                    key_id: "key-1".into(),
                }))
            })
        }
    }

    /// A request no family claims answers 404 in the no-worker form unless it presents a
    /// credential admission refuses on a protected path, which answers that refusal first.
    /// A resolved key, no credential, or a refused credential off the protected prefixes
    /// all reach the 404.
    #[tokio::test]
    async fn no_worker_refuses_a_presented_credential_before_its_404() {
        let (target, dialed) = stub_backend().await;
        let resolver: Arc<dyn KeyResolver> = Arc::new(AnyKey);
        let auth =
            AuthState::new("boot-secret".into(), Some(resolver), Default::default()).expect("auth");
        let mut state = FrontDoorState::new(target, BackendState::Down, Arc::new(auth));
        state.client = proxy::client_for(StartForm::NoWorker);
        let routes = BTreeMap::from([("health".to_owned(), RouteBackend::Native)]);
        let table = RouteTable::new(FAMILIES, &routes, &state);
        let door = FrontDoor::new(state, table);

        let (status, _, body) =
            answer(&door, request(UNCLAIMED, false, Some("Bearer not-a-key"))).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "a refused bearer answers 401: {:?}",
            String::from_utf8_lossy(&body)
        );
        let key = format!("Bearer {}", api_key_format::generate());
        assert_not_found(
            &door,
            request(UNCLAIMED, false, Some(&key)),
            "a resolved key",
        )
        .await;
        assert_not_found(&door, request(UNCLAIMED, false, None), "no credential").await;
        assert_not_found(
            &door,
            request("/unprotected-probe", false, Some("Bearer not-a-key")),
            "a refused bearer off the protected prefixes",
        )
        .await;
        assert_never_dialed(&dialed, Duration::from_millis(200)).await;
    }

    #[tokio::test]
    async fn no_worker_unclaimed_under_prefix_answers_404_ui_off() {
        let (target, dialed) = stub_backend().await;
        let door = door(target, proxy::client_for(StartForm::NoWorker));

        let status =
            status_with_not_found_body(&door, request(UNDER_PREFIX, false, None), UNDER_PREFIX)
                .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{UNDER_PREFIX} answers 404");
        assert_never_dialed(&dialed, Duration::from_millis(200)).await;
    }

    #[tokio::test]
    async fn no_worker_upgrade_answers_404() {
        let (target, dialed) = stub_backend().await;
        let door = door(target, proxy::client_for(StartForm::NoWorker));

        let status = status_with_not_found_body(&door, request(UPGRADE, true, None), UPGRADE).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{UPGRADE} answers 404");
        assert_never_dialed(&dialed, Duration::from_millis(200)).await;
    }

    #[tokio::test]
    async fn no_request_reaches_stub_backend() {
        let (target, dialed) = stub_backend().await;
        let door = door(target, proxy::client_for(StartForm::NoWorker));

        for (path, upgrade) in [(UNCLAIMED, false), (UNDER_PREFIX, false), (UPGRADE, true)] {
            let status =
                status_with_not_found_body(&door, request(path, upgrade, None), path).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{path} answers 404");
        }
        assert_never_dialed(&dialed, Duration::from_millis(200)).await;
    }

    #[tokio::test]
    async fn worker_form_still_proxies() {
        let (target, dialed) = stub_backend().await;
        let door = door(target, proxy::client());

        for (index, (path, upgrade)) in [(UNCLAIMED, false), (UNDER_PREFIX, false), (UPGRADE, true)]
            .into_iter()
            .enumerate()
        {
            let (status, _, body) = answer(&door, request(path, upgrade, None)).await;
            assert_eq!(
                (status, body.as_ref()),
                (StatusCode::OK, b"recorded".as_slice()),
                "{path} answers the backend target's answer"
            );
            assert_eq!(
                dialed.load(Ordering::SeqCst),
                index + 1,
                "{path} dialed the backend target"
            );
        }
    }
}
