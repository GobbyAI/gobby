//! The no-worker start sequence in process over the production hub step on the isolated test hub,
//! with a temporary home and bootstrap whose paths are asserted, injected probes and synthetic
//! families; and a decided refusal published and rendered through an in-process front door.

use std::collections::BTreeMap;
use std::future::Future;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use anyhow::Result;
use axum::Router;
use axum::body::Body;
use gobby_core::bootstrap::{RouteBackend, RunMode};
use gobby_core::family::lifecycle::HookError;
use gobby_core::family::{
    BackendStatus, ConfigEpoch, Extensions, FamilyContext, FramePublisher, LeaseState,
    PublishRefused,
};
use gobby_core::hub_identity::system_session_id;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_core::schema::{SchemaIdentityContract, SchemaRunner};
use gobby_daemon::family_start::{ConfigEpochSource, PrepareInputs};
use gobby_daemon::front_door::auth::AuthState;
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::lifecycle::backend::{BackendConfig, BackendSupervisor};
use gobby_daemon::lifecycle::pid_file::{Role, claim_pid_file};
use gobby_daemon::lifecycle::worker_handshake::RunnerMode;
use gobby_daemon::lifecycle::worker_phases::public_refusal_reason;
use gobby_daemon::serve::publish_start_outcome;
use gobby_daemon::startup::StartForm;
use gobby_daemon::startup::hub::{PgHubConnector, VERIFY_REFUSED};
use gobby_daemon::startup::progress::shared;
use gobby_daemon::startup::readiness::{
    ProbeError, ReadinessConfig, ReadinessConfigReader, ReadinessProbes,
};
use gobby_daemon::startup::sequence::{
    BeforeBind, NativeContentSteps, PgHubStep, StartOutcome, before_bind,
};
use gobby_daemon::state::RuntimeState;
use gobby_test_support::database::{RunDatabase, start_run_database};
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
use http_body_util::BodyExt;
use hyper::{Request, StatusCode};
use serde_json::{Value, json};
use tempfile::TempDir;
use tracing_subscriber::layer::SubscriberExt;
use uuid::Uuid;

const MACHINE: &str = "21000000-0000-4000-8000-0000000000b1";
const OTHER_MACHINE: &str = "21000000-0000-4000-8000-0000000000b2";
const USER: &str = "31000000-0000-4000-8000-0000000000b3";
const PERSONAL: &str = "00000000-0000-0000-0000-000000060887";
const NO_USER: &str =
    "Expected exactly one installed user, found 0; run gobby install to repair identity";
const ROLE_UNAVAILABLE: &str = "PostgreSQL runtime role is unavailable";
/// A role the isolated hub does not have.
const ABSENT_ROLE: &str = "gobby_absent_runtime_role";
/// The synthetic family whose start fails fatally.
const FATAL_FAMILY: &str = "fixture_fatal_start";
/// Text no public body may carry.
const SENTINELS: [&str; 6] = [
    "/Users/sentinel-home/.gobby/x",
    "sentinel-user-6f1c",
    "sentinel-pass-91ab",
    "qdrant-key-sentinel-7f3a",
    "postgresql://u:sentinel-pass-91ab@h/db?sslpassword=sentinel-query-3d",
    "sentinel-query-3d",
];

/// A fresh run database on the test hub, or `None` after printing a skip line.
fn run_database() -> Option<RunDatabase> {
    let url = match database_url_for_tests() {
        Ok(url) => url,
        Err(DbUrlError::Unset) => {
            eprintln!("skipped: DATABASE_URL is not set");
            return None;
        }
        Err(error) => panic!("{error}"),
    };
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
        .expect("DATABASE_URL names the isolated test hub");
    Some(start_run_database(&guard).expect("start a run database"))
}

fn id(text: &str) -> Uuid {
    Uuid::parse_str(text).expect("a fixture id parses")
}

fn client(run: &RunDatabase) -> Result<postgres::Client> {
    connect_readwrite_without_grant(run.url())
}

/// The run database applied to the embedded head.
fn applied(run: &RunDatabase) -> Result<postgres::Client> {
    let mut client = client(run)?;
    SchemaRunner::new(&mut client, "public")?.apply()?;
    Ok(client)
}

fn insert_user(client: &mut postgres::Client) -> Result<()> {
    client.execute(
        "INSERT INTO users (id, email, name, password_hash) VALUES ($1, $2, 'Fixture', 'fixture')",
        &[&id(USER), &format!("{USER}@example.test")],
    )?;
    Ok(())
}

fn count(client: &mut postgres::Client, query: &str) -> Result<i64> {
    Ok(client.query_one(query, &[])?.get(0))
}

/// A temporary home holding `machine_id`, and a local-mode bootstrap named `bootstrap_file` in
/// `bootstrap_dir`, whose files_home is under the home.
struct Home {
    dir: TempDir,
    bootstrap_dir: PathBuf,
    bootstrap_file: &'static str,
}

impl Home {
    fn new() -> Self {
        let dir = TempDir::new().expect("a temporary home");
        let bootstrap_dir = dir.path().to_path_buf();
        let home = Self {
            dir,
            bootstrap_dir,
            bootstrap_file: "bootstrap.yaml",
        };
        home.write();
        home
    }

    /// A home whose bootstrap sits in its own directory, `config`.
    fn with_bootstrap_dir() -> Self {
        let dir = TempDir::new().expect("a temporary home");
        let bootstrap_dir = dir.path().join("config");
        std::fs::create_dir(&bootstrap_dir).expect("create the bootstrap directory");
        let home = Self {
            dir,
            bootstrap_dir,
            bootstrap_file: "bootstrap.yaml",
        };
        home.write();
        home
    }

    /// A home whose only bootstrap is a legacy `config.yaml`, with no sibling bootstrap.yaml.
    fn with_legacy_config() -> Self {
        let dir = TempDir::new().expect("a temporary home");
        let bootstrap_dir = dir.path().to_path_buf();
        let home = Self {
            dir,
            bootstrap_dir,
            bootstrap_file: "config.yaml",
        };
        home.write();
        home
    }

    fn write(&self) {
        std::fs::write(self.path().join("machine_id"), MACHINE).expect("write machine_id");
        // An installed local owner's files_home exists; the `_personal` step refuses a missing one.
        std::fs::create_dir_all(self.path().join("files")).expect("create files_home");
        let bootstrap = json!({
            "hub_backend": "postgres",
            "datastore_mode": "local",
            "files_home": self.path().join("files").display().to_string(),
        });
        std::fs::write(self.bootstrap_path(), bootstrap.to_string()).expect("write bootstrap");
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn bootstrap_path(&self) -> PathBuf {
        self.bootstrap_dir.join(self.bootstrap_file)
    }

    /// The production hub step on `run` with `role`, its paths asserted under the home.
    fn hub_step(&self, run: &RunDatabase, role: &'static str) -> PgHubStep {
        let step = PgHubStep {
            connector: Arc::new(PgHubConnector::new(run.url().to_owned())),
            home: self.path().to_path_buf(),
            bootstrap_path: self.bootstrap_path(),
            runtime_role: role,
        };
        assert!(step.home.starts_with(self.path()), "the home is temporary");
        assert!(
            step.bootstrap_path.starts_with(self.path()),
            "the bootstrap is under the temporary home"
        );
        step
    }
}

/// A reader whose stored configuration skips readiness.
struct TestModeReader;

impl ReadinessConfigReader for TestModeReader {
    async fn read(&self) -> anyhow::Result<ReadinessConfig> {
        Ok(ReadinessConfig {
            test_mode: true,
            qdrant_url: None,
            falkor_host: "127.0.0.1".to_owned(),
            falkor_port: 1,
            falkor_password: None,
            graph: "fixture_graph".to_owned(),
        })
    }
}

/// Probes that contact nothing and fail.
struct NoProbes;

impl ReadinessProbes for NoProbes {
    async fn postgres(&self) -> Result<bool, ProbeError> {
        Ok(false)
    }

    async fn qdrant(&self, _url: &str) -> bool {
        false
    }

    async fn falkor(&self, _config: &ReadinessConfig, _graph: &str) -> bool {
        false
    }
}

/// An epoch source that finds no stored row.
struct Unpublished;

impl ConfigEpochSource for Unpublished {
    fn read(&self) -> Pin<Box<dyn Future<Output = anyhow::Result<ConfigEpoch>> + Send + '_>> {
        Box::pin(async { Ok(ConfigEpoch::unpublished()) })
    }
}

struct NoFrames;

impl FramePublisher for NoFrames {
    fn publish_frames(&self, _filter: &Value, _frames: Vec<String>) -> Result<(), PublishRefused> {
        Err(PublishRefused)
    }
}

/// A family whose start fails fatally, no relaunch clearing it, with every sentinel in its
/// message.
struct FatalStart;

impl RouteFamily<FrontDoorState> for FatalStart {
    fn name(&self) -> &'static str {
        FATAL_FAMILY
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    fn router(&self) -> Router<FrontDoorState> {
        Router::new()
    }

    fn start<'a>(&'a self, _ctx: &'a FamilyContext) -> BoxFut<'a, Result<(), HookError>> {
        Box::pin(async {
            Err(HookError::Fatal {
                message: SENTINELS.join(" "),
                relaunch_could_clear: false,
            })
        })
    }
}

static FATAL_START: FatalStart = FatalStart;

fn prepare_inputs(
    home: &Home,
    families: Vec<&'static dyn RouteFamily<FrontDoorState>>,
) -> PrepareInputs {
    PrepareInputs {
        serve_pool: None,
        home: home.path().to_path_buf(),
        routes: families
            .iter()
            .map(|family| (family.name().to_owned(), RouteBackend::Native))
            .collect(),
        publisher: Arc::new(NoFrames),
        backend: None,
        lease: None,
        epoch_source: Arc::new(Unpublished),
        cpu_count: 8,
        families,
        extensions: Extensions::new(),
        startup: None,
    }
}

/// Runs the no-worker `before_bind` over `step` on a runtime of its own.
fn start_with(
    home: &Home,
    step: &PgHubStep,
    families: Vec<&'static dyn RouteFamily<FrontDoorState>>,
) -> anyhow::Result<StartOutcome> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build a runtime");
    runtime.block_on(before_bind(
        StartForm::NoWorker,
        BeforeBind {
            mode: RunnerMode::Python,
            hub: step,
            config: &TestModeReader,
            probes: &NoProbes,
            content: &NativeContentSteps(Vec::new()),
            prepare: prepare_inputs(home, families),
            progress: shared(),
            bootstrap_path: home.bootstrap_path(),
        },
    ))
}

fn start(home: &Home, run: &RunDatabase) -> anyhow::Result<StartOutcome> {
    start_with(
        home,
        &home.hub_step(run, PgHubStep::RUNTIME_ROLE),
        Vec::new(),
    )
}

fn describe(result: &anyhow::Result<StartOutcome>) -> String {
    match result {
        Ok(StartOutcome::Admitted(_)) => "Admitted".to_owned(),
        Ok(StartOutcome::Refused(reason)) => format!("Refused({reason})"),
        Err(error) => format!("Err({error:#})"),
    }
}

/// Every log record of the process, each its level, target and fields.
fn logs() -> &'static Mutex<Vec<String>> {
    static LOGS: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
    LOGS.get_or_init(|| {
        let subscriber = tracing_subscriber::Registry::default().with(Capture);
        let _ = tracing::subscriber::set_global_default(subscriber);
        Mutex::default()
    })
}

fn log_mark() -> usize {
    logs().lock().unwrap_or_else(PoisonError::into_inner).len()
}

fn captured_since(mark: usize) -> String {
    let records = logs().lock().unwrap_or_else(PoisonError::into_inner);
    records.get(mark..).unwrap_or_default().join("\n")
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

/// Restores a directory's write permission when the test ends.
struct ReadOnly(PathBuf);

impl ReadOnly {
    fn new(dir: &Path) -> Self {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o555))
            .expect("make the directory read-only");
        Self(dir.to_path_buf())
    }
}

impl Drop for ReadOnly {
    fn drop(&mut self) {
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
    }
}

#[test]
fn no_sole_user_refuses_with_pythons_message() {
    let Some(run) = run_database() else {
        return;
    };
    let home = Home::new();

    let result = start(&home, &run);

    assert_eq!(describe(&result), format!("Refused({NO_USER})"));
}

#[test]
fn system_session_mismatch_exits() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    let mut client = applied(&run)?;
    insert_user(&mut client)?;
    client.execute(
        "INSERT INTO machines (id, owner_user_id, ref) VALUES ($1, $2, 1)",
        &[&id(OTHER_MACHINE), &id(USER)],
    )?;
    client.execute(
        "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, \
         agent_depth) VALUES ($1, $2, $3, 'system', $4, 'active', 0)",
        &[
            &system_session_id(id(MACHINE)),
            &format!("system:{MACHINE}"),
            &id(OTHER_MACHINE),
            &id(PERSONAL),
        ],
    )?;
    let home = Home::new();

    let result = start(&home, &run);

    assert!(
        result.is_err(),
        "a system session on another machine exits: {}",
        describe(&result)
    );
    Ok(())
}

#[test]
fn api_key_adoption_failure_logs_and_continues() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    let mut client = applied(&run)?;
    insert_user(&mut client)?;
    let home = Home::with_bootstrap_dir();
    let _locked = ReadOnly::new(&home.bootstrap_dir);
    let mark = log_mark();

    let result = start(&home, &run);

    assert!(
        matches!(result, Ok(StartOutcome::Admitted(_))),
        "an adoption failure does not stop the start: {}",
        describe(&result)
    );
    let logged = captured_since(mark);
    assert!(
        logged.contains("Local API key adoption failed: "),
        "the adoption failure is logged as a warning: {logged}"
    );
    Ok(())
}

/// The daemon installs a tracing sink only, so a legacy-bootstrap adoption skip must
/// reach the startup logger (`gobby.lifecycle`) once, with Python's migration hint, and the start
/// goes on.
#[test]
fn legacy_bootstrap_adoption_skip_warns_once_through_the_startup_logger() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    let mut client = applied(&run)?;
    insert_user(&mut client)?;
    let home = Home::with_legacy_config();
    let legacy = home.bootstrap_path();
    assert!(
        !home.path().join("bootstrap.yaml").exists(),
        "the legacy config has no sibling bootstrap.yaml"
    );
    let legacy_before = std::fs::read(&legacy)?;
    let mark = log_mark();

    let result = start(&home, &run);

    assert!(
        matches!(result, Ok(StartOutcome::Admitted(_))),
        "a skipped adoption does not stop the start: {}",
        describe(&result)
    );
    let logged = captured_since(mark);
    let prefix = format!(
        "WARN gobby.lifecycle message=Skipping local API key adoption: {} is a legacy config \
         with no sibling bootstrap.yaml; run `gobby install` to migrate to ",
        legacy.display()
    );
    let skips: Vec<&str> = logged
        .lines()
        .filter(|line| line.contains("Skipping local API key adoption"))
        .collect();
    assert_eq!(
        skips.len(),
        1,
        "the skip is warned exactly once through the tracing sink: {logged}"
    );
    let skip = skips.first().copied().unwrap_or_default();
    assert!(
        skip.starts_with(&prefix) && skip.ends_with("bootstrap.yaml"),
        "the warning is the startup logger's, with the migration hint: {logged}"
    );
    assert_eq!(
        std::fs::read(&legacy)?,
        legacy_before,
        "the legacy config is not rewritten"
    );
    assert_eq!(count(&mut client, "SELECT count(*) FROM api_keys")?, 0);
    Ok(())
}

/// Bootstrap bytes that are not UTF-8, so every read of the file fails.
const CORRUPT_BOOTSTRAP: &[u8] = b"\xff\xfe not UTF-8\n";

/// Whether a session waits for the ROW EXCLUSIVE table lock an `INSERT INTO api_keys` takes.
fn api_keys_insert_waits(client: &mut postgres::Client) -> Result<bool> {
    let waiting = count(
        client,
        "SELECT count(*) FROM pg_locks WHERE relation = 'api_keys'::regclass \
         AND mode = 'RowExclusiveLock' AND NOT granted",
    )?;
    Ok(waiting > 0)
}

/// The daemon installs a tracing sink only, so when the bootstrap readback fails after a failed
/// publish, Python's warning that the minted key stays live must reach the startup logger
/// (`gobby.lifecycle`) once, and the start goes on. The fault is injected by holding the key
/// insert behind a table lock while the bootstrap is overwritten with bytes that are not UTF-8,
/// so the publish's read and the readback both fail.
#[test]
fn bootstrap_readback_failure_after_publish_warns_once_through_the_startup_logger() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    let mut client = applied(&run)?;
    insert_user(&mut client)?;
    let home = Home::new();
    let bootstrap = home.bootstrap_path();
    let step = home.hub_step(&run, PgHubStep::RUNTIME_ROLE);
    let mark = log_mark();

    let mut holder = connect_readwrite_without_grant(run.url())?;
    holder.batch_execute("BEGIN; LOCK TABLE api_keys IN SHARE MODE")?;
    let (result, corrupted) = std::thread::scope(|scope| {
        let started = scope.spawn(|| start_with(&home, &step, Vec::new()));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        // Each poll is a round trip to the hub, which paces the loop until the deadline.
        let corrupted = loop {
            match api_keys_insert_waits(&mut holder) {
                Ok(true) => {
                    break std::fs::write(&bootstrap, CORRUPT_BOOTSTRAP).map_err(Into::into);
                }
                Ok(false) if !started.is_finished() && std::time::Instant::now() < deadline => {}
                Ok(false) => break Err(anyhow::anyhow!("the key insert never waited on the lock")),
                Err(error) => break Err(error),
            }
        };
        // Closing the connection ends its transaction and releases the lock on every path.
        drop(holder);
        let outcome = started
            .join()
            .unwrap_or_else(|_| Err(anyhow::anyhow!("the start panicked")));
        (outcome, corrupted)
    });
    corrupted?;

    assert!(
        matches!(result, Ok(StartOutcome::Admitted(_))),
        "a failed adoption does not stop the start: {}",
        describe(&result)
    );
    let keys = client.query("SELECT id, revoked_at IS NULL FROM api_keys", &[])?;
    assert_eq!(keys.len(), 1, "one key was minted");
    let minted: Uuid = keys[0].get(0);
    let live: bool = keys[0].get(1);
    assert!(live, "a key whose readback failed is left live");
    assert_eq!(
        std::fs::read(&bootstrap)?,
        CORRUPT_BOOTSTRAP.to_vec(),
        "the publish did not replace the corrupted bootstrap"
    );
    let logged = captured_since(mark);
    let expected = format!(
        "WARN gobby.lifecycle message=Bootstrap readback failed after publishing API key \
         {minted}; leaving it live"
    );
    let readbacks: Vec<&str> = logged
        .lines()
        .filter(|line| line.contains("Bootstrap readback failed"))
        .collect();
    assert_eq!(
        readbacks,
        vec![expected.as_str()],
        "the readback failure is warned exactly once through the tracing sink: {logged}"
    );
    Ok(())
}

/// The captured records that contain `needle`, in order.
fn records_naming(logged: &str, needle: &str) -> Vec<String> {
    logged
        .lines()
        .filter(|line| line.contains(needle))
        .map(str::to_owned)
        .collect()
}

/// The daemon installs a tracing sink only, so Python's system-session lines must reach the
/// startup logger (`gobby.lifecycle`): an info line when the first session is created, and a
/// warning when the system session is recreated on a hub that already holds other sessions.
#[test]
fn system_session_creation_and_recreation_log_through_the_startup_logger() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    let mut client = applied(&run)?;
    insert_user(&mut client)?;
    let home = Home::new();
    let session = system_session_id(id(MACHINE));
    let needle = format!("system session {session}");
    let mark = log_mark();

    let first = start(&home, &run);

    assert!(
        matches!(first, Ok(StartOutcome::Admitted(_))),
        "the first start is admitted: {}",
        describe(&first)
    );
    let created = format!("INFO gobby.lifecycle message=Created system session {session}");
    let logged = captured_since(mark);
    assert_eq!(
        records_naming(&logged, &needle),
        vec![created],
        "the creation is logged once at info through the tracing sink: {logged}"
    );

    client.execute("DELETE FROM sessions WHERE id = $1", &[&session])?;
    client.execute(
        "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, \
         agent_depth) VALUES ($1, 'fixture-other-session', $2, 'claude', $3, 'active', 0)",
        &[&Uuid::from_u128(0x41), &id(MACHINE), &id(PERSONAL)],
    )?;
    let mark = log_mark();

    let second = start(&home, &run);

    assert!(
        matches!(second, Ok(StartOutcome::Admitted(_))),
        "the second start is admitted: {}",
        describe(&second)
    );
    let recreated =
        format!("WARN gobby.lifecycle message=Recreated missing system session {session}");
    let logged = captured_since(mark);
    assert_eq!(
        records_naming(&logged, &needle),
        vec![recreated],
        "the recreation is warned once through the tracing sink: {logged}"
    );
    Ok(())
}

/// A home whose `_personal/.gobby/project.json` holds text that is not JSON; returns its path.
fn corrupt_personal_marker(home: &Home) -> Result<PathBuf> {
    let directory = home.path().join("files").join("_personal").join(".gobby");
    std::fs::create_dir_all(&directory)?;
    let marker = directory.join("project.json");
    std::fs::write(&marker, b"not json\n")?;
    Ok(marker)
}

/// Python's two warnings for a marker that is not JSON, as the tracing sink records them.
fn corrupt_marker_warnings(marker: &Path) -> Vec<String> {
    let decode = serde_json::from_slice::<Value>(b"not json\n")
        .err()
        .map(|error| error.to_string())
        .unwrap_or_default();
    let shown = marker.display();
    vec![
        format!(
            "WARN gobby.lifecycle message=Rewriting corrupt personal project.json {shown}: {decode}"
        ),
        format!(
            "WARN gobby.lifecycle message=Repairing personal project.json {shown}: expected id \
             {PERSONAL} and name _personal"
        ),
    ]
}

/// The daemon installs a tracing sink only, so Python's warnings for a corrupt personal marker
/// must reach the startup logger (`gobby.lifecycle`) in order, and the repaired start goes on.
#[test]
fn corrupt_personal_marker_is_warned_through_the_startup_logger() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    let mut client = applied(&run)?;
    insert_user(&mut client)?;
    let home = Home::new();
    let marker = corrupt_personal_marker(&home)?;
    let mark = log_mark();

    let result = start(&home, &run);

    assert!(
        matches!(result, Ok(StartOutcome::Admitted(_))),
        "a repaired marker does not stop the start: {}",
        describe(&result)
    );
    let logged = captured_since(mark);
    assert_eq!(
        records_naming(&logged, "personal project.json"),
        corrupt_marker_warnings(&marker),
        "both warnings reach the tracing sink once each, in order: {logged}"
    );
    let repaired: Value = serde_json::from_slice(&std::fs::read(&marker)?)?;
    assert_eq!(repaired["id"], PERSONAL, "the marker is rewritten");
    Ok(())
}

/// The warnings for a corrupt marker precede its publish, so a publish that fails still leaves
/// both of them in the startup logger before the start exits.
#[test]
fn corrupt_personal_marker_warnings_survive_a_failed_publish() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    let mut client = applied(&run)?;
    insert_user(&mut client)?;
    let home = Home::new();
    let marker = corrupt_personal_marker(&home)?;
    let directory = marker.parent().map(Path::to_path_buf).unwrap_or_default();
    let _locked = ReadOnly::new(&directory);
    let mark = log_mark();

    let result = start(&home, &run);

    assert!(
        result.is_err(),
        "a marker that cannot be published exits: {}",
        describe(&result)
    );
    let logged = captured_since(mark);
    assert_eq!(
        records_naming(&logged, "personal project.json"),
        corrupt_marker_warnings(&marker),
        "both warnings reach the tracing sink before the failure: {logged}"
    );
    Ok(())
}

#[test]
fn hub_without_the_runtime_role_writes_no_identity() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    let mut client = applied(&run)?;
    insert_user(&mut client)?;
    let personal_before: String = client
        .query_one(
            "SELECT updated_at::text FROM projects WHERE id = $1",
            &[&id(PERSONAL)],
        )?
        .get(0);
    let home = Home::new();
    let bootstrap_before = std::fs::read(home.bootstrap_path())?;

    let result = start_with(&home, &home.hub_step(&run, ABSENT_ROLE), Vec::new());

    assert_eq!(
        result.as_ref().err().map(ToString::to_string).as_deref(),
        Some(ROLE_UNAVAILABLE),
        "a hub without the runtime role exits: {}",
        describe(&result)
    );
    let personal_after: String = client
        .query_one(
            "SELECT updated_at::text FROM projects WHERE id = $1",
            &[&id(PERSONAL)],
        )?
        .get(0);
    assert_eq!(personal_after, personal_before, "_personal is not upserted");
    assert!(
        !home.path().join("files").join("_personal").exists(),
        "no _personal marker is written"
    );
    assert_eq!(count(&mut client, "SELECT count(*) FROM machines")?, 0);
    assert_eq!(count(&mut client, "SELECT count(*) FROM api_keys")?, 0);
    assert_eq!(
        count(
            &mut client,
            "SELECT count(*) FROM sessions WHERE source = 'system'"
        )?,
        0
    );
    assert_eq!(
        std::fs::read(home.bootstrap_path())?,
        bootstrap_before,
        "the bootstrap is byte-identical"
    );
    Ok(())
}

/// A front door over `FAMILIES` whose runtime reads `backend` and a standby lease.
fn door_over(backend: tokio::sync::watch::Receiver<BackendStatus>) -> FrontDoor {
    let mut state = FrontDoorState::new(
        "127.0.0.1:1".parse().expect("an address"),
        BackendState::Down,
        Arc::new(AuthState::new("boot-secret".into(), None, Default::default()).unwrap()),
    );
    state.runtime = Some(Arc::new(RuntimeState {
        mode: RunMode::Hub,
        lease: None,
        lease_state: Some(tokio::sync::watch::channel(LeaseState::Standby).1),
        backend,
        backend_wait: tokio::sync::watch::channel(None).1,
        write_token: Default::default(),
        terminal_route: Default::default(),
    }));
    let table = RouteTable::new(FAMILIES, &BTreeMap::new(), &state);
    FrontDoor::new(state, table)
}

/// The status and JSON body `door` answers an unauthenticated GET of `path` with.
async fn get(door: &FrontDoor, path: &str) -> (StatusCode, Value) {
    let response = door
        .handle(
            Request::get(path).body(Body::empty()).expect("a request"),
            "127.0.0.1:1234".parse().expect("a peer"),
            false,
        )
        .await;
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("a body")
        .to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn refusal_is_published_before_any_listener_serves() {
    let home = TempDir::new().expect("a temporary home");
    let claim = claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)
        .expect("the pid file is writable")
        .expect("a fresh pid file is claimable");
    let config =
        BackendConfig::from_command_json(home.path(), Some(r#"["/bin/sh","-c","exit 0"]"#))
            .expect("a backend config");
    let supervisor = BackendSupervisor::with_lease(None, claim, config);
    let door = door_over(supervisor.subscribe());

    // The hold task is never spawned, so only the publish can set the status.
    let published = publish_start_outcome(&supervisor, StartOutcome::Refused(NO_USER.to_owned()));

    assert_eq!(published.err().as_deref(), Some(NO_USER));
    for path in ["/api/admin/startup-progress", "/api/tasks"] {
        let (status, body) = get(&door, path).await;
        assert_eq!(
            (status, &body["error"], &body["backend"]["state"]),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                &json!("backend_refused"),
                &json!("refused")
            ),
            "{path}: the first answer is the refusal, never standby: {body}"
        );
        assert_eq!(body["backend"]["refusal"], json!(NO_USER), "{path}");
    }
}

/// Whether `text` holds an 8-4-4-4-12 hexadecimal UUID.
fn has_uuid(text: &str) -> bool {
    let bytes = text.as_bytes();
    let groups = [8, 4, 4, 4, 12];
    let span = 36;
    (0..bytes.len().saturating_sub(span - 1)).any(|start| {
        let mut at = start;
        groups.iter().enumerate().all(|(index, len)| {
            let hex = bytes[at..at + len].iter().all(u8::is_ascii_hexdigit);
            at += len;
            let dash = index == groups.len() - 1 || bytes[at] == b'-';
            at += 1;
            hex && dash
        })
    })
}

/// Whether `text` holds an absolute path: `/` or `~/` followed by a segment.
fn has_absolute_path(text: &str) -> bool {
    text.contains("~/")
        || text
            .as_bytes()
            .windows(2)
            .any(|pair| pair[0] == b'/' && pair[1].is_ascii_alphanumeric())
}

#[test]
fn refusal_bodies_carry_only_public_text() -> Result<()> {
    let Some(empty) = run_database() else {
        return Ok(());
    };
    let head = SchemaIdentityContract::embedded().latest_version;
    let ahead = run_database().expect("a second run database");
    let mut client = applied(&ahead)?;
    client.execute(
        "INSERT INTO schema_migrations(version, filename, checksum, applied_at) \
         VALUES ($1, $2, 'fixture', NOW())",
        &[
            &(head + 1),
            &format!("{}_fixture_destructive.sql", head + 1),
        ],
    )?;
    let drifted = run_database().expect("a third run database");
    let mut client = applied(&drifted)?;
    let index: String = client
        .query_one(
            "SELECT indexname FROM pg_indexes WHERE schemaname = 'public' \
             AND indexname NOT IN (SELECT conname FROM pg_constraint) ORDER BY indexname LIMIT 1",
            &[],
        )?
        .get(0);
    client.batch_execute(&format!("DROP INDEX public.\"{index}\""))?;
    let sole = run_database().expect("a fourth run database");
    let mut client = applied(&sole)?;
    insert_user(&mut client)?;
    let home = Home::new();
    let step = |run: &RunDatabase| home.hub_step(run, PgHubStep::RUNTIME_ROLE);

    let results = [
        ("no sole user", start(&home, &empty)),
        ("hub ahead", start(&home, &ahead)),
        ("drift", start(&home, &drifted)),
        (
            "fatal hook",
            start_with(&home, &step(&sole), vec![&FATAL_START]),
        ),
    ];
    let described: Vec<String> = results
        .iter()
        .map(|(name, result)| format!("{name}: {}", describe(result)))
        .collect();
    assert!(
        results
            .iter()
            .all(|(_, result)| matches!(result, Ok(StartOutcome::Refused(_)))),
        "each reason is a refusal: {described:?}"
    );
    let mut reasons: Vec<(&str, String)> = results
        .into_iter()
        .filter_map(|(name, result)| match result {
            Ok(StartOutcome::Refused(reason)) => Some((name, reason)),
            _ => None,
        })
        .collect();
    reasons.push(("worker phase", public_refusal_reason("storage_and_config")));

    let home_path = home.path().display().to_string();
    for (name, reason) in reasons {
        let door = door_over(tokio::sync::watch::channel(BackendStatus::Refused { reason }).1);
        let (_status, body) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build a runtime")
            .block_on(get(&door, "/api/tasks"));
        let text = body.to_string();
        for forbidden in SENTINELS
            .iter()
            .copied()
            .chain([USER, MACHINE, home_path.as_str()])
        {
            assert!(!text.contains(forbidden), "{name}: {forbidden} in {text}");
        }
        assert!(!has_uuid(&text), "{name}: a UUID in {text}");
        let refusal = body["backend"]["refusal"].as_str().unwrap_or_default();
        assert!(!has_absolute_path(refusal), "{name}: a path in {refusal}");
        if name == "drift" {
            assert!(
                !refusal.contains(&index),
                "{name}: the index name in {refusal}"
            );
        }
        if name == "hub ahead" || name == "drift" {
            assert_eq!(refusal, VERIFY_REFUSED, "{name}");
            assert!(
                !refusal.chars().any(|c| c.is_ascii_digit()),
                "{name}: a version in {refusal}"
            );
        }
    }
    Ok(())
}
