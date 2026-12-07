//! Native managed rotation held to Python's `ManagedCredentialManager`
//! (src/gobby/storage/managed_credentials.py): the reuse fence `reuse_current_during_drain`
//! (:456-555) with `_rotation_owner_is_live` (:691-759), `_rotate_if_generation`'s failure
//! outcomes (:612-689), and one attempt of the retry caller (runner_init/servers.py:447-464).
//!
//! Rulings: R18 (the negative matrix, one test per row), R28 (the three-way failure split, which
//! supersedes R18's compensation bullets: every reuse refusal writes nothing), R36.4 (every
//! check, revoke and cancel uses the successor generation the SQL returned: the rotation fixtures
//! leave a revoked generation 2, so the successor is 3 while the predecessor is 1) and R36.5
//! (reuse answers `None` only without a draining binding; a binding that is not live or is
//! ambiguous, or authority that changed between the reads, refuses as `Authorization`; an unsafe
//! or mismatched bootstrap as `Issuance`).
//!
//! Drain fixtures never go through the rotation under test: the successor is minted with
//! `rotate_principal_if_generation` on the admin connection and its bootstrap written with
//! `materialize_bootstrap`. Faults that no file state reaches are injected through the
//! `RotationProbe` seam; the `grant.json` rows use file state.
//!
//! Errors, returned values and the crate's captured logs are checked for credential material
//! before any is printed, and failure messages print no bootstrap or grant bytes.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs::{self, OpenOptions, Permissions};
use std::io;
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow, ensure};
use gobby_core::grant::deployment_token;
use gobby_core::write_fence::WriteFence;
use gobby_runtime::managed::{
    Bootstrap, CredentialError, GrantSigning, IssueRequest, MaintenanceRequest, ManagedCredential,
    ManagedCredentials, NoProbe, OwnedGrantSigning, OwnerKind, ProbeFuture, ReuseRequest,
    RotationContext, RotationError, RotationOutcome, RotationPoint, RotationProbe,
    SWEEP_APPLICATION_NAME, SweepError, issue_managed_with_retry, materialize_bootstrap,
    rotate_due, rotate_due_on_hub, scoped_dsn, write_grant_file,
};
use serde_json::Value;
use tokio_postgres::Client;
use uuid::Uuid;

use super::common::{EPOCH, SECRET, TestDb, daemon_home, database_case, pool};
use super::handshake_managed::{hold_execution_lock, parked_waiters, release_execution_lock};
use super::vectors_a1::{grant_rewrite_vector, launch_grant};

const NOT_LIVE: &str = "managed rotation binding is not live";
const DOES_NOT_MATCH: &str = "managed rotation authority does not match";
const CHANGED: &str = "managed rotation authority changed";
const BOOTSTRAP_UNAVAILABLE: &str = "managed current bootstrap is unavailable";
const ROTATION_FAILED: &str = "managed credential rotation failed";
const NO_BINDING: &str = "managed principal binding does not exist";
const DEPLOYMENT: &str = "rotation-test-deployment";

// ---------------------------------------------------------------------------------------------
// Fixtures

/// A whole-second expiry `minutes` from now, so `isoformat()` has no fraction.
fn expiry(minutes: u64) -> SystemTime {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    UNIX_EPOCH + Duration::from_secs(now + minutes * 60)
}

fn test_password() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

/// One managed owner: its session and agent run, the run being the execution.
#[derive(Debug, Clone, Copy)]
struct Owner {
    session: Uuid,
    run: Uuid,
}

struct Fixture {
    machine: Uuid,
    project: Uuid,
    work: tempfile::TempDir,
    runtime_root: PathBuf,
    manager: Arc<ManagedCredentials>,
}

async fn fixture(db: &TestDb) -> Result<Fixture> {
    let (machine, project) = (Uuid::new_v4(), Uuid::new_v4());
    db.seed_machine(machine).await?;
    db.seed_project(project).await?;
    let work = tempfile::tempdir()?;
    let runtime_root = work.path().join("managed");
    let manager = Arc::new(ManagedCredentials::new(
        pool(&db.url)?,
        db.url.clone(),
        machine,
        runtime_root.clone(),
    ));
    Ok(Fixture {
        machine,
        project,
        work,
        runtime_root,
        manager,
    })
}

async fn owner(db: &TestDb, fixture: &Fixture) -> Result<Owner> {
    let owner = Owner {
        session: Uuid::new_v4(),
        run: Uuid::new_v4(),
    };
    db.seed_managed_owner(fixture.machine, fixture.project, owner.session, owner.run)
        .await?;
    Ok(owner)
}

fn execution_root(fixture: &Fixture, execution: Uuid) -> PathBuf {
    fixture.runtime_root.join(execution.to_string())
}

fn bootstrap_path(fixture: &Fixture, execution: Uuid) -> PathBuf {
    execution_root(fixture, execution).join("bootstrap.json")
}

fn grant_path(fixture: &Fixture, execution: Uuid) -> PathBuf {
    execution_root(fixture, execution).join("grant.json")
}

/// Generation 1 through the native `issue`, which commit 7 ported.
async fn issue_first(fixture: &Fixture, owner: Owner) -> Result<ManagedCredential> {
    fixture
        .manager
        .issue(IssueRequest {
            managed_execution_id: owner.run,
            owner_kind: OwnerKind::AgentRun,
            session_id: owner.session,
            agent_run_id: Some(owner.run),
            expires_at: expiry(30),
            requested_project_path: None,
        })
        .await
        .map_err(|error| anyhow!("issuing generation 1 failed: {error}"))
}

/// `rotate_principal_if_generation` on the admin connection: the role and generation it minted.
async fn admin_rotate(
    db: &TestDb,
    execution: Uuid,
    expected: i32,
    expires_at: SystemTime,
    password: &str,
) -> Result<(String, i32)> {
    let row = db
        .admin()
        .query_one(
            &format!(
                "SELECT role_name::text, credential_generation \
                 FROM \"{}\".rotate_principal_if_generation($1, $2, $3, $4)",
                db.auth
            ),
            &[&execution, &expected, &expires_at, &password],
        )
        .await
        .map_err(|_| anyhow!("the admin rotation of generation {expected} returned no row"))?;
    Ok((row.try_get(0)?, row.try_get(1)?))
}

async fn admin_revoke(db: &TestDb, execution: Uuid, generation: i32) -> Result<i32> {
    let row = db
        .admin()
        .query_one(
            &format!("SELECT \"{}\".revoke_principal($1, $2)", db.auth),
            &[&execution, &generation],
        )
        .await?;
    Ok(row.try_get(0)?)
}

/// A drained rotation: generation 1 marked for drain and generation 2 current, with the
/// successor bootstrap materialized as Python's rotation leaves it.
struct Drain {
    predecessor_bytes: Vec<u8>,
    predecessor_role: String,
    role: String,
    generation: i32,
    expires_at: SystemTime,
    password: String,
}

async fn drained(db: &TestDb, fixture: &Fixture, owner: Owner) -> Result<Drain> {
    let first = issue_first(fixture, owner).await?;
    let predecessor_bytes = fs::read(&first.bootstrap_path)?;
    let expires_at = expiry(40);
    let password = test_password();
    let (role, generation) = admin_rotate(db, owner.run, 1, expires_at, &password).await?;
    write_bootstrap(
        &fixture.runtime_root,
        &db.url,
        owner.run,
        &role,
        generation,
        expires_at,
        &password,
    )?;
    Ok(Drain {
        predecessor_bytes,
        predecessor_role: first.role_name,
        role,
        generation,
        expires_at,
        password,
    })
}

fn write_bootstrap(
    runtime_root: &Path,
    hub_conninfo: &str,
    execution: Uuid,
    role: &str,
    generation: i32,
    expires_at: SystemTime,
    password: &str,
) -> Result<PathBuf> {
    let dsn = scoped_dsn(hub_conninfo, role, password, execution)
        .map_err(|_| anyhow!("the scoped DSN did not render"))?;
    materialize_bootstrap(
        runtime_root,
        &Bootstrap {
            managed_execution_id: execution,
            role_name: role,
            credential_generation: generation,
            expires_at,
            scoped_dsn: &dsn,
        },
    )
    .map_err(|_| anyhow!("the fixture bootstrap did not materialize"))
}

/// A prior rolled-back rotation: generation 2 minted, revoked and cancelled, so generation 1
/// stays current with no drain marks and the next successor the SQL allocates is 3 (R36.4).
async fn revoked_gap(db: &TestDb, execution: Uuid) -> Result<()> {
    admin_rotate(db, execution, 1, expiry(40), &test_password()).await?;
    ensure!(
        admin_revoke(db, execution, 2).await? == 1,
        "the gap generation is revoked"
    );
    db.admin()
        .execute(
            &format!("SELECT \"{}\".cancel_principal_rotation($1, 1, 2)", db.auth),
            &[&execution],
        )
        .await?;
    Ok(())
}

/// Runs `sql` against this case's hub schema on the admin connection.
async fn admin_sql(db: &TestDb, sql: &str) -> Result<()> {
    db.admin().batch_execute(sql).await?;
    Ok(())
}

/// A launch grant for `principal_execution` at the execution's `grant.json` with `file_mode`,
/// written by the native `write_grant_file` from the Python-generated launch grant. Returns its
/// bytes.
fn place_grant(
    fixture: &Fixture,
    execution: Uuid,
    principal_execution: Uuid,
    token: Option<&str>,
    file_mode: u32,
) -> Result<Vec<u8>> {
    let mut grant = launch_grant(&grant_rewrite_vector()?)?;
    grant.principal.execution_id = Some(principal_execution.to_string());
    let path = grant_path(fixture, execution);
    write_grant_file(&path, &grant, token).map_err(|error| anyhow!("grant fixture: {error}"))?;
    fs::set_permissions(&path, Permissions::from_mode(file_mode))?;
    Ok(fs::read(&path)?)
}

fn signing(signing_key: Option<&[u8]>) -> GrantSigning<'_> {
    GrantSigning {
        deployment_token: DEPLOYMENT,
        fencing_epoch: EPOCH,
        signing_secret: SECRET,
        signing_key,
    }
}

fn reuse_request(fixture: &Fixture, owner: Owner) -> ReuseRequest {
    ReuseRequest {
        managed_execution_id: owner.run,
        owner_kind: OwnerKind::AgentRun,
        session_id: owner.session,
        project_id: fixture.project,
    }
}

fn mode(path: &Path) -> Result<u32> {
    Ok(fs::symlink_metadata(path)?.permissions().mode() & 0o7777)
}

fn entries(directory: &Path) -> Result<Vec<String>> {
    let mut names = fs::read_dir(directory)?
        .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
        .collect::<Result<Vec<String>>>()?;
    names.sort();
    Ok(names)
}

// ---------------------------------------------------------------------------------------------
// The probe seam

/// Fails at each point in `fail`, and runs `sql` on the admin connection when reuse reaches the
/// re-read.
struct Probe<'a> {
    fail: &'a [RotationPoint],
    at_reread: Option<(&'a Client, String)>,
}

impl<'a> Probe<'a> {
    fn failing(fail: &'a [RotationPoint]) -> Self {
        Self {
            fail,
            at_reread: None,
        }
    }

    fn between_reads(client: &'a Client, sql: String) -> Self {
        Self {
            fail: &[],
            at_reread: Some((client, sql)),
        }
    }
}

impl RotationProbe for Probe<'_> {
    fn reached(&self, point: RotationPoint) -> ProbeFuture<'_> {
        Box::pin(async move {
            if self.fail.contains(&point) {
                return Err(io::Error::other("injected rotation fault"));
            }
            if point == RotationPoint::ReuseReread
                && let Some((client, sql)) = &self.at_reread
            {
                client.batch_execute(sql).await.map_err(io::Error::other)?;
            }
            Ok(())
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Observation

/// Every hub row and file this execution has: the bindings as JSON, the audit events, the
/// roles' login state, and each runtime file's kind, mode and bytes.
#[derive(PartialEq)]
struct State {
    hub: Vec<String>,
    files: Vec<(String, String, u32, Option<Vec<u8>>)>,
}

impl State {
    /// The state without file bytes, which name the scoped DSN.
    fn describe(&self) -> String {
        let files: Vec<String> = self
            .files
            .iter()
            .map(|(name, kind, mode, _)| format!("{name} {kind} {mode:o}"))
            .collect();
        format!("hub {:?}; files {files:?}", self.hub)
    }
}

async fn state(db: &TestDb, fixture: &Fixture, execution: Uuid) -> Result<State> {
    let mut hub = Vec::new();
    for row in db
        .admin()
        .query(
            &format!(
                "SELECT row_to_json(pb)::text FROM \"{}\".principal_bindings pb \
                 WHERE managed_execution_id = $1 ORDER BY credential_generation",
                db.auth
            ),
            &[&execution],
        )
        .await?
    {
        hub.push(row.try_get::<_, String>(0)?);
    }
    for (event, generation) in audit(db, execution).await? {
        hub.push(format!("audit {event} {generation}"));
    }
    for row in db
        .admin()
        .query(
            "SELECT rolname::text, rolcanlogin FROM pg_roles WHERE rolname LIKE $1 \
             ORDER BY rolname",
            &[&format!("gobby_agent_{}_%", execution.simple())],
        )
        .await?
    {
        hub.push(format!(
            "role {} login {}",
            row.try_get::<_, String>(0)?,
            row.try_get::<_, bool>(1)?
        ));
    }
    let mut files = Vec::new();
    let directory = execution_root(fixture, execution);
    if directory.is_dir() {
        for name in entries(&directory)? {
            let path = directory.join(&name);
            let metadata = fs::symlink_metadata(&path)?;
            let kind = metadata.file_type();
            let (kind, bytes) = if kind.is_symlink() {
                ("symlink", None)
            } else if kind.is_fifo() {
                ("fifo", None)
            } else if kind.is_file() {
                ("file", Some(fs::read(&path)?))
            } else {
                ("other", None)
            };
            files.push((
                name,
                kind.to_owned(),
                metadata.permissions().mode() & 0o7777,
                bytes,
            ));
        }
    }
    Ok(State { hub, files })
}

async fn audit(db: &TestDb, execution: Uuid) -> Result<Vec<(String, i32)>> {
    db.admin()
        .query(
            &format!(
                "SELECT event_type, credential_generation FROM \"{}\".principal_audit_events \
                 WHERE managed_execution_id = $1 ORDER BY id",
                db.auth
            ),
            &[&execution],
        )
        .await?
        .iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
        .collect()
}

fn events(expected: &[(&str, i32)]) -> Vec<(String, i32)> {
    expected
        .iter()
        .map(|(event, generation)| ((*event).to_owned(), *generation))
        .collect()
}

/// Per generation: revoked, revocation requested, drain deadline, retry scheduled, and the last
/// revocation failure.
type Marks = (i32, bool, bool, bool, bool, Option<String>);

async fn marks(db: &TestDb, execution: Uuid) -> Result<Vec<Marks>> {
    db.admin()
        .query(
            &format!(
                "SELECT credential_generation, revoked_at IS NOT NULL, \
                 revocation_requested_at IS NOT NULL, predecessor_drain_deadline IS NOT NULL, \
                 next_revocation_retry_at IS NOT NULL, last_revocation_failure \
                 FROM \"{}\".principal_bindings WHERE managed_execution_id = $1 \
                 ORDER BY credential_generation",
                db.auth
            ),
            &[&execution],
        )
        .await?
        .iter()
        .map(|row| {
            Ok((
                row.try_get(0)?,
                row.try_get(1)?,
                row.try_get(2)?,
                row.try_get(3)?,
                row.try_get(4)?,
                row.try_get(5)?,
            ))
        })
        .collect()
}

/// `rolcanlogin` for `role`, or `None` when the role was dropped.
async fn login(db: &TestDb, role: &str) -> Result<Option<bool>> {
    Ok(db
        .admin()
        .query_opt(
            "SELECT rolcanlogin FROM pg_roles WHERE rolname = $1",
            &[&role],
        )
        .await?
        .map(|row| row.get(0)))
}

fn role(execution: Uuid, generation: i32) -> String {
    format!("gobby_agent_{}_{generation}", execution.simple())
}

// Captured logs: the crate's own events, kept so tests can check them for credential material.
// They are what gdaemon's subscriber records, which takes `tracing` events under a `gobby`
// target and nothing from the `log` macros.

struct Capture;

static CAPTURE: Capture = Capture;
static RECORDS: Mutex<Vec<(tracing::Level, String)>> = Mutex::new(Vec::new());
/// What `tokio_postgres` sent, in order: each statement it prepared and each batch, which is how
/// it opens and ends a transaction. Its records of executed statements hold parameters, such as
/// a role's password, and are never kept.
static STATEMENTS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// An event's message and fields as one text.
struct EventText(String);

impl tracing::field::Visit for EventText {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        let _ = write!(self.0, "{field}={value:?} ");
    }
}

impl tracing::Subscriber for Capture {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.target() == "gobby.runtime"
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut text = EventText(String::new());
        event.record(&mut text);
        if let Ok(mut records) = RECORDS.lock() {
            records.push((*event.metadata().level(), text.0));
        }
    }

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}

impl log::Log for Capture {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.target().starts_with("tokio_postgres")
    }

    fn log(&self, record: &log::Record<'_>) {
        if record.target().starts_with("tokio_postgres") {
            let message = format!("{}", record.args());
            if ["preparing query ", "executing statement batch: "]
                .iter()
                .any(|kind| message.starts_with(kind))
                && let Ok(mut statements) = STATEMENTS.lock()
            {
                statements.push(message);
            }
        }
    }

    fn flush(&self) {}
}

/// Installs the capture once and answers the current record count, a mark for `logs_since`.
fn log_mark() -> usize {
    static INSTALLED: OnceLock<()> = OnceLock::new();
    INSTALLED.get_or_init(|| {
        if log::set_logger(&CAPTURE).is_ok() {
            log::set_max_level(log::LevelFilter::Trace);
        }
        tracing::subscriber::set_global_default(Capture)
            .expect("no other subscriber in the test process");
    });
    RECORDS.lock().map_or(0, |records| records.len())
}

fn logs_since(mark: usize) -> Vec<(tracing::Level, String)> {
    RECORDS
        .lock()
        .map(|records| records.get(mark..).unwrap_or_default().to_vec())
        .unwrap_or_default()
}

/// True when `text` names no credential material: no DSN, no password key, no hub login and none
/// of `secrets`.
fn secret_free(text: &str, secrets: &[&str]) -> bool {
    ["://", "password", "gobby_test"]
        .iter()
        .chain(secrets)
        .all(|secret| secret.is_empty() || !text.contains(secret))
}

fn assert_logs_secret_free(mark: usize, secrets: &[&str], what: &str) {
    assert!(
        logs_since(mark)
            .iter()
            .all(|(_, message)| secret_free(message, secrets)),
        "{what}: a captured log carries credential material"
    );
}

/// The outcome as text, once it is known to carry no credential material.
fn shown<T: std::fmt::Debug>(
    result: &Result<T, RotationError>,
    secrets: &[&str],
    what: &str,
) -> String {
    let text = match result {
        Ok(value) => format!("Ok({value:?})"),
        Err(error) => format!("Err({error:?}: {error})"),
    };
    assert!(
        secret_free(&text, secrets),
        "{what}: the returned value or error carries credential material"
    );
    text
}

fn is_authorization<T>(result: &Result<T, RotationError>, message: &str) -> bool {
    matches!(result, Err(RotationError::Authorization(found)) if *found == message)
}

fn is_issuance<T>(result: &Result<T, RotationError>, message: &str) -> bool {
    matches!(result, Err(RotationError::Issuance(found)) if *found == message)
}

// ---------------------------------------------------------------------------------------------
// The reuse negative matrix (R18, R28, R36.5)

/// Python's outcome for one reuse row.
#[derive(Debug, Clone, Copy)]
enum Expect {
    None,
    Authorization(&'static str),
    Issuance(&'static str),
}

/// Runs one reuse refusal and holds it to Python: the expected outcome, no grant, nothing
/// written (R28 zero-write), and no credential material in the result or the logs.
async fn refuses_reuse(
    db: &TestDb,
    fixture: &Fixture,
    request: ReuseRequest,
    drain: &Drain,
    expect: Expect,
    row: &str,
) -> Result<()> {
    let execution = request.managed_execution_id;
    let before = state(db, fixture, execution).await?;
    let mark = log_mark();
    let result = fixture
        .manager
        .reuse_current_during_drain(&request, &NoProbe)
        .await;
    let shown = shown(&result, &[&drain.password], row);
    assert_logs_secret_free(mark, &[&drain.password], row);
    let matched = match expect {
        Expect::None => matches!(result, Ok(None)),
        Expect::Authorization(message) => is_authorization(&result, message),
        Expect::Issuance(message) => is_issuance(&result, message),
    };
    assert!(
        matched,
        "{row}: Python's reuse_current_during_drain answers {expect:?} \
         (managed_credentials.py:456-555, R36.5), got {shown}"
    );
    let after = state(db, fixture, execution).await?;
    assert!(
        before == after,
        "{row}: a reuse refusal writes nothing (R28 zero-write)\nbefore {}\nafter  {}",
        before.describe(),
        after.describe()
    );
    Ok(())
}

/// Python compares the requested owner kind with the current binding's (:494-504).
#[tokio::test]
async fn reuse_refuses_owner_kind_substitution() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        let owner = owner(db, &fixture).await?;
        let drain = drained(db, &fixture, owner).await?;
        let mut request = reuse_request(&fixture, owner);
        request.owner_kind = OwnerKind::ToolChat;
        refuses_reuse(
            db,
            &fixture,
            request,
            &drain,
            Expect::Authorization(DOES_NOT_MATCH),
            "owner kind",
        )
        .await
    })
    .await
}

/// Python compares the requested session with the current binding's (:496).
#[tokio::test]
async fn reuse_refuses_session_substitution() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        let owner = owner(db, &fixture).await?;
        let drain = drained(db, &fixture, owner).await?;
        let mut request = reuse_request(&fixture, owner);
        request.session_id = Uuid::new_v4();
        refuses_reuse(
            db,
            &fixture,
            request,
            &drain,
            Expect::Authorization(DOES_NOT_MATCH),
            "session",
        )
        .await
    })
    .await
}

/// Python compares the requested project with the current binding's (:497).
#[tokio::test]
async fn reuse_refuses_project_substitution() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        let owner = owner(db, &fixture).await?;
        let drain = drained(db, &fixture, owner).await?;
        let mut request = reuse_request(&fixture, owner);
        request.project_id = Uuid::new_v4();
        refuses_reuse(
            db,
            &fixture,
            request,
            &drain,
            Expect::Authorization(DOES_NOT_MATCH),
            "project",
        )
        .await
    })
    .await
}

/// Both bindings name another live run: owner liveness passes (that run is pending), and the
/// current binding's run is not the execution an agent-run reuse requires (:498-499).
#[tokio::test]
async fn reuse_refuses_run_substitution() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        let owner = owner(db, &fixture).await?;
        let other = self::owner(db, &fixture).await?;
        let drain = drained(db, &fixture, owner).await?;
        admin_sql(
            db,
            &format!(
                "UPDATE \"{}\".principal_bindings SET agent_run_id = '{}' \
                 WHERE managed_execution_id = '{}'",
                db.auth, other.run, owner.run
            ),
        )
        .await?;
        refuses_reuse(
            db,
            &fixture,
            reuse_request(&fixture, owner),
            &drain,
            Expect::Authorization(DOES_NOT_MATCH),
            "run",
        )
        .await
    })
    .await
}

/// The current binding moved to another machine: this machine's `managed_binding_states` lists
/// only the draining predecessor, so the two-binding guard refuses it as not live (:482).
#[tokio::test]
async fn reuse_refuses_machine_substitution() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        let owner = owner(db, &fixture).await?;
        let drain = drained(db, &fixture, owner).await?;
        let other_machine = Uuid::new_v4();
        db.seed_machine(other_machine).await?;
        admin_sql(
            db,
            &format!(
                "UPDATE \"{}\".principal_bindings SET issuing_machine_id = '{other_machine}' \
                 WHERE managed_execution_id = '{}' AND credential_generation = {}",
                db.auth, owner.run, drain.generation
            ),
        )
        .await?;
        refuses_reuse(
            db,
            &fixture,
            reuse_request(&fixture, owner),
            &drain,
            Expect::Authorization(NOT_LIVE),
            "machine",
        )
        .await
    })
    .await
}

/// The current binding names another code overlay than its predecessor: owner liveness compares
/// `code_overlay_project_id` (:731-738) and refuses as not live.
#[tokio::test]
async fn reuse_refuses_overlay_substitution() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        let owner = owner(db, &fixture).await?;
        let drain = drained(db, &fixture, owner).await?;
        admin_sql(
            db,
            &format!(
                "UPDATE \"{}\".principal_bindings SET code_overlay_project_id = '{}' \
                 WHERE managed_execution_id = '{}' AND credential_generation = {}",
                db.auth,
                Uuid::new_v4(),
                owner.run,
                drain.generation
            ),
        )
        .await?;
        refuses_reuse(
            db,
            &fixture,
            reuse_request(&fixture, owner),
            &drain,
            Expect::Authorization(NOT_LIVE),
            "overlay",
        )
        .await
    })
    .await
}

/// `bootstrap.json` is a symlink to a valid copy: `O_NOFOLLOW` refuses it (:509-511).
#[tokio::test]
async fn reuse_refuses_bootstrap_symlink() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        let owner = owner(db, &fixture).await?;
        let drain = drained(db, &fixture, owner).await?;
        let path = bootstrap_path(&fixture, owner.run);
        let target = fixture.work.path().join("bootstrap-target.json");
        fs::copy(&path, &target)?;
        fs::set_permissions(&target, Permissions::from_mode(0o600))?;
        fs::remove_file(&path)?;
        std::os::unix::fs::symlink(&target, &path)?;
        refuses_reuse(
            db,
            &fixture,
            reuse_request(&fixture, owner),
            &drain,
            Expect::Issuance(BOOTSTRAP_UNAVAILABLE),
            "symlink",
        )
        .await
    })
    .await
}

/// `bootstrap.json` is a FIFO: the `O_NONBLOCK` open returns at once and `fstat` refuses a
/// non-regular file (:509-518). A blocking open would hang, so the call runs on a worker with a
/// bound, and a hung open is released by opening the FIFO's write end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reuse_refuses_bootstrap_fifo() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        let owner = owner(db, &fixture).await?;
        let drain = drained(db, &fixture, owner).await?;
        let path = bootstrap_path(&fixture, owner.run);
        fs::remove_file(&path)?;
        let made = std::process::Command::new("mkfifo").arg(&path).status()?;
        ensure!(made.success(), "mkfifo made the bootstrap FIFO");
        let before = state(db, &fixture, owner.run).await?;
        let mark = log_mark();
        let manager = Arc::clone(&fixture.manager);
        let request = reuse_request(&fixture, owner);
        let task =
            tokio::spawn(
                async move { manager.reuse_current_during_drain(&request, &NoProbe).await },
            );
        let abort = task.abort_handle();
        let result = match tokio::time::timeout(Duration::from_secs(10), task).await {
            Ok(joined) => joined?,
            Err(_) => {
                let release = path.clone();
                tokio::task::spawn_blocking(move || OpenOptions::new().write(true).open(release))
                    .await??;
                abort.abort();
                panic!("reuse blocked opening a FIFO bootstrap; Python opens with O_NONBLOCK");
            }
        };
        let shown = shown(&result, &[&drain.password], "fifo");
        assert_logs_secret_free(mark, &[&drain.password], "fifo");
        assert!(
            is_issuance(&result, BOOTSTRAP_UNAVAILABLE),
            "fifo: Python refuses a non-regular bootstrap as CredentialIssuanceError, got {shown}"
        );
        let after = state(db, &fixture, owner.run).await?;
        assert!(
            before == after,
            "fifo: a reuse refusal writes nothing\nbefore {}\nafter  {}",
            before.describe(),
            after.describe()
        );
        Ok(())
    })
    .await
}

/// A bootstrap owned by another uid (:516). Only a root-capable run can chown it; otherwise the
/// row is skipped as unproven (ruling 31) and passes without asserting.
#[tokio::test]
async fn reuse_refuses_bootstrap_wrong_uid() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        let owner = owner(db, &fixture).await?;
        let drain = drained(db, &fixture, owner).await?;
        let path = bootstrap_path(&fixture, owner.run);
        if fs::metadata(&path)?.uid() != 0 {
            eprintln!(
                "reuse_refuses_bootstrap_wrong_uid: skipped as unproven (ruling 31); \
                 chown to another uid needs a root-capable run"
            );
            return Ok(());
        }
        std::os::unix::fs::chown(&path, Some(1), None)?;
        refuses_reuse(
            db,
            &fixture,
            reuse_request(&fixture, owner),
            &drain,
            Expect::Issuance(BOOTSTRAP_UNAVAILABLE),
            "wrong uid",
        )
        .await
    })
    .await
}

/// A 0640 bootstrap: Python requires exactly 0600 (:515).
#[tokio::test]
async fn reuse_refuses_bootstrap_mode_0640() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        let owner = owner(db, &fixture).await?;
        let drain = drained(db, &fixture, owner).await?;
        fs::set_permissions(
            bootstrap_path(&fixture, owner.run),
            Permissions::from_mode(0o640),
        )?;
        refuses_reuse(
            db,
            &fixture,
            reuse_request(&fixture, owner),
            &drain,
            Expect::Issuance(BOOTSTRAP_UNAVAILABLE),
            "mode 0640",
        )
        .await
    })
    .await
}

/// The bootstrap holds another execution's payload, otherwise the current authority (:523).
#[tokio::test]
async fn reuse_refuses_other_execution_payload() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        let owner = owner(db, &fixture).await?;
        let drain = drained(db, &fixture, owner).await?;
        let other = Uuid::new_v4();
        let scratch = fixture.work.path().join("scratch");
        let written = write_bootstrap(
            &scratch,
            &db.url,
            other,
            &drain.role,
            drain.generation,
            drain.expires_at,
            &drain.password,
        )?;
        fs::write(bootstrap_path(&fixture, owner.run), fs::read(written)?)?;
        refuses_reuse(
            db,
            &fixture,
            reuse_request(&fixture, owner),
            &drain,
            Expect::Issuance(BOOTSTRAP_UNAVAILABLE),
            "other execution payload",
        )
        .await
    })
    .await
}

/// The bootstrap still names the predecessor, generation − 1 (:524).
#[tokio::test]
async fn reuse_refuses_predecessor_generation_payload() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        let owner = owner(db, &fixture).await?;
        let drain = drained(db, &fixture, owner).await?;
        fs::write(
            bootstrap_path(&fixture, owner.run),
            &drain.predecessor_bytes,
        )?;
        refuses_reuse(
            db,
            &fixture,
            reuse_request(&fixture, owner),
            &drain,
            Expect::Issuance(BOOTSTRAP_UNAVAILABLE),
            "generation - 1",
        )
        .await
    })
    .await
}

/// The bootstrap names another role at the current generation (:525).
#[tokio::test]
async fn reuse_refuses_payload_role() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        let owner = owner(db, &fixture).await?;
        let drain = drained(db, &fixture, owner).await?;
        write_bootstrap(
            &fixture.runtime_root,
            &db.url,
            owner.run,
            &drain.predecessor_role,
            drain.generation,
            drain.expires_at,
            &drain.password,
        )?;
        refuses_reuse(
            db,
            &fixture,
            reuse_request(&fixture, owner),
            &drain,
            Expect::Issuance(BOOTSTRAP_UNAVAILABLE),
            "role",
        )
        .await
    })
    .await
}

/// The bootstrap's expiry is not the binding's (:526).
#[tokio::test]
async fn reuse_refuses_payload_expiry() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        let owner = owner(db, &fixture).await?;
        let drain = drained(db, &fixture, owner).await?;
        write_bootstrap(
            &fixture.runtime_root,
            &db.url,
            owner.run,
            &drain.role,
            drain.generation,
            drain.expires_at + Duration::from_secs(60),
            &drain.password,
        )?;
        refuses_reuse(
            db,
            &fixture,
            reuse_request(&fixture, owner),
            &drain,
            Expect::Issuance(BOOTSTRAP_UNAVAILABLE),
            "expiry",
        )
        .await
    })
    .await
}

// R46: Python compares `datetime.fromisoformat(payload["expires_at"])` with the binding's expiry
// as instants (:526). Every row rewrites only the bootstrap's `expires_at` text, in place, so the
// file keeps its 0600 mode and every other field.

/// The `expires_at` text the writer emits for `at` (`isoformat()`, `+00:00`).
fn written_expiry(fixture: &Fixture, db: &TestDb, drain: &Drain, at: SystemTime) -> Result<String> {
    let scratch = fixture.work.path().join("expiry-scratch");
    let written = write_bootstrap(
        &scratch,
        &db.url,
        Uuid::new_v4(),
        &drain.role,
        drain.generation,
        at,
        &drain.password,
    )?;
    let payload: Value = serde_json::from_slice(&fs::read(written)?)
        .map_err(|_| anyhow!("the scratch bootstrap is not JSON"))?;
    payload
        .get("expires_at")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("the scratch bootstrap has no expires_at text"))
}

/// Replaces the bootstrap's `expires_at` with `spelled`, keeping every other field and the mode.
fn respell_expiry(fixture: &Fixture, execution: Uuid, spelled: &str) -> Result<()> {
    let path = bootstrap_path(fixture, execution);
    let mut payload: Value = serde_json::from_slice(&fs::read(&path)?)
        .map_err(|_| anyhow!("the fixture bootstrap is not JSON"))?;
    let Some(object) = payload.as_object_mut() else {
        return Err(anyhow!("the fixture bootstrap is not an object"));
    };
    object.insert("expires_at".to_owned(), Value::from(spelled));
    let bytes = serde_json::to_vec(&payload)
        .map_err(|_| anyhow!("the fixture bootstrap did not encode"))?;
    fs::write(&path, bytes)?;
    ensure!(
        mode(&path)? == 0o600,
        "the respelled bootstrap keeps its 0600 mode"
    );
    Ok(())
}

/// Reuse succeeds on the respelled bootstrap and answers the binding's own expiry, writing nothing.
async fn reuses_respelled(
    db: &TestDb,
    fixture: &Fixture,
    owner: Owner,
    drain: &Drain,
    row: &str,
) -> Result<()> {
    let before = state(db, fixture, owner.run).await?;
    let mark = log_mark();
    let result = fixture
        .manager
        .reuse_current_during_drain(&reuse_request(fixture, owner), &NoProbe)
        .await;
    let shown = shown(&result, &[&drain.password], row);
    assert_logs_secret_free(mark, &[&drain.password], row);
    let reused = match result {
        Ok(Some(credential)) => credential,
        _ => panic!(
            "{row}: Python's fromisoformat reads the same instant, so the current bootstrap is \
             reused (managed_credentials.py:526, R46), got {shown}"
        ),
    };
    assert_eq!(reused.role_name, drain.role, "{row}: the current role");
    assert_eq!(
        reused.credential_generation, drain.generation,
        "{row}: the current generation"
    );
    assert_eq!(
        reused.expires_at, drain.expires_at,
        "{row}: the binding's expiry"
    );
    let after = state(db, fixture, owner.run).await?;
    assert!(
        before == after,
        "{row}: reuse writes nothing\nbefore {}\nafter  {}",
        before.describe(),
        after.describe()
    );
    Ok(())
}

/// The binding's instant spelled with `Z` for UTC reuses (R46).
#[tokio::test]
async fn reuse_accepts_same_instant_spelled_z() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        let owner = owner(db, &fixture).await?;
        let drain = drained(db, &fixture, owner).await?;
        let written = written_expiry(&fixture, db, &drain, drain.expires_at)?;
        let digits = written
            .strip_suffix("+00:00")
            .ok_or_else(|| anyhow!("the writer spells UTC as +00:00"))?;
        respell_expiry(&fixture, owner.run, &format!("{digits}Z"))?;
        reuses_respelled(db, &fixture, owner, &drain, "Z spelling").await
    })
    .await
}

/// The binding's instant spelled in a non-UTC offset (+05:30, wall clock shifted to match)
/// reuses (R46).
#[tokio::test]
async fn reuse_accepts_same_instant_non_utc_offset() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        let owner = owner(db, &fixture).await?;
        let drain = drained(db, &fixture, owner).await?;
        let shifted = drain.expires_at + Duration::from_secs(5 * 3_600 + 30 * 60);
        let written = written_expiry(&fixture, db, &drain, shifted)?;
        let wall = written
            .strip_suffix("+00:00")
            .ok_or_else(|| anyhow!("the writer spells UTC as +00:00"))?;
        respell_expiry(&fixture, owner.run, &format!("{wall}+05:30"))?;
        reuses_respelled(db, &fixture, owner, &drain, "+05:30 spelling").await
    })
    .await
}

/// The binding's wall-clock digits under another offset name a different instant and refuse
/// (R46). Guard: this refuses before and after the instant comparison.
#[tokio::test]
async fn reuse_refuses_same_digits_other_offset() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        let owner = owner(db, &fixture).await?;
        let drain = drained(db, &fixture, owner).await?;
        let written = written_expiry(&fixture, db, &drain, drain.expires_at)?;
        let digits = written
            .strip_suffix("+00:00")
            .ok_or_else(|| anyhow!("the writer spells UTC as +00:00"))?;
        respell_expiry(&fixture, owner.run, &format!("{digits}+05:30"))?;
        refuses_reuse(
            db,
            &fixture,
            reuse_request(&fixture, owner),
            &drain,
            Expect::Issuance(BOOTSTRAP_UNAVAILABLE),
            "same digits, other offset",
        )
        .await
    })
    .await
}

/// An expiry `fromisoformat` cannot parse raises `ValueError`, which Python maps to
/// `CredentialIssuanceError` (:533-535, R46). Guard: this refuses before and after.
#[tokio::test]
async fn reuse_refuses_unparseable_expiry() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        let owner = owner(db, &fixture).await?;
        let drain = drained(db, &fixture, owner).await?;
        respell_expiry(&fixture, owner.run, "not an isoformat instant")?;
        refuses_reuse(
            db,
            &fixture,
            reuse_request(&fixture, owner),
            &drain,
            Expect::Issuance(BOOTSTRAP_UNAVAILABLE),
            "unparseable expiry",
        )
        .await
    })
    .await
}

/// An offset-less expiry parses to a naive datetime, which never equals the aware binding expiry
/// (Python's `!=` answers True without raising), so Python raises `ValueError` and maps it to
/// `CredentialIssuanceError` (:526-535). Guard: this refuses before and after.
#[tokio::test]
async fn reuse_refuses_naive_expiry() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        let owner = owner(db, &fixture).await?;
        let drain = drained(db, &fixture, owner).await?;
        let written = written_expiry(&fixture, db, &drain, drain.expires_at)?;
        let digits = written
            .strip_suffix("+00:00")
            .ok_or_else(|| anyhow!("the writer spells UTC as +00:00"))?;
        respell_expiry(&fixture, owner.run, digits)?;
        refuses_reuse(
            db,
            &fixture,
            reuse_request(&fixture, owner),
            &drain,
            Expect::Issuance(BOOTSTRAP_UNAVAILABLE),
            "naive expiry",
        )
        .await
    })
    .await
}

/// The bootstrap DSN names another host, or another database, than the scoped DSN Python
/// rebuilds from the hub conninfo (:529-530).
#[tokio::test]
async fn reuse_refuses_payload_dsn_host_or_db() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        let owner = owner(db, &fixture).await?;
        let drain = drained(db, &fixture, owner).await?;
        let host = db.url.replacen("@127.0.0.1:", "@localhost:", 1);
        let database = db.url.replacen("/gobby_test?", "/gobby_test_other?", 1);
        ensure!(
            host != db.url && database != db.url,
            "the hub URL names the isolated host and database"
        );
        for (name, conninfo) in [("dsn host", host), ("dsn db", database)] {
            write_bootstrap(
                &fixture.runtime_root,
                &conninfo,
                owner.run,
                &drain.role,
                drain.generation,
                drain.expires_at,
                &drain.password,
            )?;
            refuses_reuse(
                db,
                &fixture,
                reuse_request(&fixture, owner),
                &drain,
                Expect::Issuance(BOOTSTRAP_UNAVAILABLE),
                name,
            )
            .await?;
        }
        Ok(())
    })
    .await
}

/// Three unrevoked bindings, one draining: the two-binding guard refuses as not live (:482).
/// `rotate_principal` refuses while a predecessor drains (migration 466, lines 190-196), so the
/// third row is written directly, a copy of the current binding at generation 3 with no role.
#[tokio::test]
async fn reuse_refuses_three_bindings() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        let owner = owner(db, &fixture).await?;
        let drain = drained(db, &fixture, owner).await?;
        admin_sql(
            db,
            &format!(
                "INSERT INTO \"{auth}\".principal_bindings (role_name, owner_kind, \
                 managed_execution_id, agent_run_id, session_id, project_id, issuing_machine_id, \
                 expires_at, credential_generation) \
                 SELECT '{third}', owner_kind, managed_execution_id, agent_run_id, session_id, \
                 project_id, issuing_machine_id, expires_at, 3 \
                 FROM \"{auth}\".principal_bindings \
                 WHERE managed_execution_id = '{run}' AND credential_generation = {generation}",
                auth = db.auth,
                third = role(owner.run, 3),
                run = owner.run,
                generation = drain.generation,
            ),
        )
        .await?;
        refuses_reuse(
            db,
            &fixture,
            reuse_request(&fixture, owner),
            &drain,
            Expect::Authorization(NOT_LIVE),
            "three bindings",
        )
        .await
    })
    .await
}

/// Two current bindings and none draining. Python's reuse answers `None` before any guard
/// (:474-481), the one `None` R36.5 keeps; the caller then rotates, which this row does not run.
#[tokio::test]
async fn reuse_refuses_two_current_bindings() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        let owner = owner(db, &fixture).await?;
        let drain = drained(db, &fixture, owner).await?;
        admin_sql(
            db,
            &format!(
                "UPDATE \"{}\".principal_bindings \
                 SET revocation_requested_at = NULL, predecessor_drain_deadline = NULL \
                 WHERE managed_execution_id = '{}' AND credential_generation = 1",
                db.auth, owner.run
            ),
        )
        .await?;
        refuses_reuse(
            db,
            &fixture,
            reuse_request(&fixture, owner),
            &drain,
            Expect::None,
            "two current",
        )
        .await
    })
    .await
}

/// The predecessor's drain deadline lies beyond five minutes of its request: owner liveness
/// refuses (:725) and reuse raises not live.
#[tokio::test]
async fn reuse_refuses_predecessor_deadline_beyond_five_minutes() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        let owner = owner(db, &fixture).await?;
        let drain = drained(db, &fixture, owner).await?;
        admin_sql(
            db,
            &format!(
                "UPDATE \"{}\".principal_bindings \
                 SET predecessor_drain_deadline = revocation_requested_at + interval '6 minutes' \
                 WHERE managed_execution_id = '{}' AND credential_generation = 1",
                db.auth, owner.run
            ),
        )
        .await?;
        refuses_reuse(
            db,
            &fixture,
            reuse_request(&fixture, owner),
            &drain,
            Expect::Authorization(NOT_LIVE),
            "deadline beyond 5 min",
        )
        .await
    })
    .await
}

/// Runs reuse with `sql` applied between the bootstrap read and the re-read, and holds it to
/// Python's `authority changed` refusal (:536-547): no grant, the bootstrap and runtime files as
/// they were, and only the probe's own audit events added.
async fn refuses_changed_between_reads(
    db: &TestDb,
    fixture: &Fixture,
    owner: Owner,
    drain: &Drain,
    sql: String,
    added: &[(&str, i32)],
    row: &str,
) -> Result<()> {
    let before = state(db, fixture, owner.run).await?;
    let mut expected_audit = audit(db, owner.run).await?;
    expected_audit.extend(events(added));
    let mark = log_mark();
    let probe = Probe::between_reads(db.admin(), sql);
    let result = fixture
        .manager
        .reuse_current_during_drain(&reuse_request(fixture, owner), &probe)
        .await;
    let shown = shown(&result, &[&drain.password], row);
    assert_logs_secret_free(mark, &[&drain.password], row);
    assert!(
        is_authorization(&result, CHANGED),
        "{row}: Python's re-read refuses changed authority as CredentialAuthorizationError \
         (managed_credentials.py:546-547), got {shown}"
    );
    let after = state(db, fixture, owner.run).await?;
    assert!(
        before.files == after.files,
        "{row}: the refusal leaves the runtime files as they were\nbefore {}\nafter  {}",
        before.describe(),
        after.describe()
    );
    assert_eq!(
        audit(db, owner.run).await?,
        expected_audit,
        "{row}: only the change made between the reads is recorded"
    );
    Ok(())
}

/// The run ends between the bootstrap read and the re-read.
#[tokio::test]
async fn reuse_refuses_run_ended_between_reads() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        let owner = owner(db, &fixture).await?;
        let drain = drained(db, &fixture, owner).await?;
        let sql = format!(
            "UPDATE \"{}\".agent_runs SET status = 'success' WHERE id = '{}'",
            db.schema, owner.run
        );
        refuses_changed_between_reads(db, &fixture, owner, &drain, sql, &[], "run ended").await
    })
    .await
}

/// The predecessor binding is revoked between the reads.
#[tokio::test]
async fn reuse_refuses_binding_revoked_between_reads() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        let owner = owner(db, &fixture).await?;
        let drain = drained(db, &fixture, owner).await?;
        let sql = format!(
            "SELECT \"{}\".revoke_principal('{}'::uuid, 1)",
            db.auth, owner.run
        );
        refuses_changed_between_reads(
            db,
            &fixture,
            owner,
            &drain,
            sql,
            &[("revoke", 1)],
            "binding revoked",
        )
        .await
    })
    .await
}

/// Another process publishes a successor between the reads. The SQL refuses to rotate while a
/// predecessor drains (migration 466, lines 293-297), so the drain ends first: the predecessor is
/// revoked and the current generation rotated to the next.
#[tokio::test]
async fn reuse_refuses_successor_published_between_reads() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        let owner = owner(db, &fixture).await?;
        let drain = drained(db, &fixture, owner).await?;
        let sql = format!(
            "SELECT \"{auth}\".revoke_principal('{run}'::uuid, 1); \
             SELECT * FROM \"{auth}\".rotate_principal_if_generation(\
             '{run}'::uuid, {generation}, now() + interval '45 minutes', '{password}')",
            auth = db.auth,
            run = owner.run,
            generation = drain.generation,
            password = test_password()
        );
        refuses_changed_between_reads(
            db,
            &fixture,
            owner,
            &drain,
            sql,
            &[("revoke", 1), ("rotate", drain.generation + 1)],
            "successor published",
        )
        .await
    })
    .await
}

/// The positive control of the fence: a bootstrap owned by this process's uid, 0600, naming the
/// current binding exactly, is reused as Python returns it (:548-555), with nothing written.
///
/// Python compares `st_uid` with `os.getuid()`, the real uid (:516, R28), and native uses
/// `libc::getuid()`. A test process that is not setuid has equal real and effective uids, so this
/// test cannot tell them apart; the split is recorded as unproven (ruling 31) and the call is
/// reviewed at commit 11.
#[tokio::test]
async fn reuse_uid_check_uses_real_uid() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        let owner = owner(db, &fixture).await?;
        let drain = drained(db, &fixture, owner).await?;
        let before = state(db, &fixture, owner.run).await?;
        let mark = log_mark();
        let result = fixture
            .manager
            .reuse_current_during_drain(&reuse_request(&fixture, owner), &NoProbe)
            .await;
        let shown = shown(&result, &[&drain.password], "reuse");
        assert_logs_secret_free(mark, &[&drain.password], "reuse");
        let reused = match result {
            Ok(Some(credential)) => credential,
            _ => panic!(
                "a bootstrap owned by this uid naming the current binding is reused \
                 (managed_credentials.py:548-555), got {shown}"
            ),
        };
        assert_eq!(reused.managed_execution_id, owner.run, "execution");
        assert_eq!(reused.role_name, drain.role, "the current role");
        assert_eq!(
            reused.credential_generation, drain.generation,
            "the current generation"
        );
        assert_eq!(reused.expires_at, drain.expires_at, "the binding's expiry");
        assert_eq!(
            reused.bootstrap_path,
            bootstrap_path(&fixture, owner.run),
            "the bootstrap path"
        );
        let after = state(db, &fixture, owner.run).await?;
        assert!(
            before == after,
            "reuse writes nothing\nbefore {}\nafter  {}",
            before.describe(),
            after.describe()
        );
        Ok(())
    })
    .await
}

/// R36.5: each reuse raise ends the retry caller's attempt (runner_init/servers.py:447-482). The
/// attempt returns the raise, no issue or rotation follows, and the raise is not one the retry
/// loop retries (`_transient_rotation_failure`, :425-429).
#[tokio::test]
async fn failed_reuse_guard_cannot_continue_to_issue_or_rotate() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        for row in [
            "not live",
            "does not match",
            "bootstrap unavailable",
            "changed",
        ] {
            let owner = owner(db, &fixture).await?;
            let drain = drained(db, &fixture, owner).await?;
            let mut request = reuse_request(&fixture, owner);
            let mut sql = None;
            let mut added = Vec::new();
            match row {
                "not live" => {
                    admin_sql(
                        db,
                        &format!(
                            "UPDATE \"{}\".principal_bindings SET predecessor_drain_deadline = \
                             revocation_requested_at + interval '6 minutes' \
                             WHERE managed_execution_id = '{}' AND credential_generation = 1",
                            db.auth, owner.run
                        ),
                    )
                    .await?;
                }
                "does not match" => request.session_id = Uuid::new_v4(),
                "bootstrap unavailable" => fs::set_permissions(
                    bootstrap_path(&fixture, owner.run),
                    Permissions::from_mode(0o640),
                )?,
                _ => {
                    sql = Some(format!(
                        "SELECT \"{}\".revoke_principal('{}'::uuid, 1)",
                        db.auth, owner.run
                    ));
                    added.push(("revoke", 1));
                }
            }
            let bindings_before = marks(db, owner.run).await?.len();
            let mut expected_audit = audit(db, owner.run).await?;
            expected_audit.extend(events(&added));
            let probe = match sql {
                Some(sql) => Probe::between_reads(db.admin(), sql),
                None => Probe::failing(&[]),
            };
            let context = RotationContext {
                signing: Some(signing(None)),
                probe: &probe,
            };
            let mark = log_mark();
            let result = fixture
                .manager
                .issue_or_rotate(&request, expiry(50), &context)
                .await;
            let shown = shown(&result, &[&drain.password], row);
            assert_logs_secret_free(mark, &[&drain.password], row);
            let raised = match row {
                "not live" => is_authorization(&result, NOT_LIVE),
                "does not match" => is_authorization(&result, DOES_NOT_MATCH),
                "bootstrap unavailable" => is_issuance(&result, BOOTSTRAP_UNAVAILABLE),
                _ => is_authorization(&result, CHANGED),
            };
            assert!(
                raised,
                "{row}: the attempt returns reuse's raise as Python's attempt() propagates it, \
                 got {shown}"
            );
            assert!(
                result
                    .as_ref()
                    .err()
                    .is_some_and(|error| !error.is_transient()),
                "{row}: the retry loop stops on this raise (servers.py:469-471)"
            );
            assert_eq!(
                marks(db, owner.run).await?.len(),
                bindings_before,
                "{row}: no binding is issued or rotated after the raise"
            );
            assert_eq!(
                audit(db, owner.run).await?,
                expected_audit,
                "{row}: no issue or rotate event follows the raise"
            );
        }
        Ok(())
    })
    .await
}

/// A live run whose only binding was revoked is issued again as generation 2 (migration 475), and
/// `issue` rewrites the launch grant it finds (managed_credentials.py:198-203). Python's own pin:
/// tests/storage/test_managed_credential_recovery.py:343-351.
#[tokio::test]
async fn reissue_over_a_launch_grant_rewrites_it() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        let owner = owner(db, &fixture).await?;
        issue_first(&fixture, owner).await?;
        place_grant(&fixture, owner.run, owner.run, None, 0o600)?;
        assert_eq!(admin_revoke(db, owner.run, 1).await?, 1, "revoked");
        let context = RotationContext {
            signing: Some(signing(None)),
            probe: &NoProbe,
        };
        let expires_at = expiry(50);
        let mark = log_mark();
        let result = fixture
            .manager
            .issue_or_rotate(&reuse_request(&fixture, owner), expires_at, &context)
            .await;
        let shown = shown(&result, &[], "reissue");
        assert_logs_secret_free(mark, &[], "reissue");
        let reissued = match result {
            Ok(credential) => credential,
            Err(_) => panic!("Python reissues and rewrites the grant, got {shown}"),
        };
        let successor_role = role(owner.run, 2);
        assert_eq!(reissued.credential_generation, 2, "the SQL's generation");
        assert_eq!(reissued.role_name, successor_role, "the role");
        assert_eq!(reissued.expires_at, expires_at, "the requested expiry");
        assert_eq!(
            audit(db, owner.run).await?,
            events(&[("issue", 1), ("revoke", 1), ("issue", 2)]),
            "no rollback revoke"
        );
        assert_eq!(login(db, &successor_role).await?, Some(true), "logs in");
        let bootstrap: Value =
            serde_json::from_slice(&fs::read(bootstrap_path(&fixture, owner.run))?)?;
        assert_eq!(bootstrap["credential_generation"], 2, "bootstrap");
        let path = grant_path(&fixture, owner.run);
        let grant: Value = serde_json::from_slice(&fs::read(&path)?)?;
        let postgres = &grant["capabilities"]["postgres"];
        assert_eq!(postgres["credential_generation"], 2, "grant generation");
        assert_eq!(postgres["role_name"], successor_role.as_str(), "grant role");
        assert!(
            postgres["dsn"] == bootstrap["database_url"],
            "the grant and the bootstrap name one DSN"
        );
        assert_eq!(grant["deployment"]["token"], DEPLOYMENT, "grant deployment");
        assert_eq!(grant["deployment"]["fencing_epoch"], EPOCH, "grant epoch");
        assert_eq!(mode(&path)?, 0o600, "grant mode");
        Ok(())
    })
    .await
}

/// A reissue that cannot rewrite the launch grant revokes the generation it minted and raises
/// `CredentialIssuanceError` (managed_credentials.py:205-222). The grant is unchanged.
#[tokio::test]
async fn reissue_that_cannot_rewrite_the_grant_rolls_back() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        for (row, signed, file_mode) in [
            ("no grant signing context", false, 0o600),
            ("grant.json not private", true, 0o640),
        ] {
            let owner = owner(db, &fixture).await?;
            issue_first(&fixture, owner).await?;
            let grant_bytes = place_grant(&fixture, owner.run, owner.run, None, file_mode)?;
            assert_eq!(admin_revoke(db, owner.run, 1).await?, 1, "{row}: revoked");
            let context = RotationContext {
                signing: signed.then(|| signing(None)),
                probe: &NoProbe,
            };
            let mark = log_mark();
            let result = fixture
                .manager
                .issue_or_rotate(&reuse_request(&fixture, owner), expiry(50), &context)
                .await;
            let shown = shown(&result, &[], row);
            assert_logs_secret_free(mark, &[], row);
            assert!(
                matches!(
                    result,
                    Err(RotationError::Credential(CredentialError::Issuance))
                ),
                "{row}: Python raises CredentialIssuanceError, got {shown}"
            );
            assert_eq!(
                audit(db, owner.run).await?,
                events(&[("issue", 1), ("revoke", 1), ("issue", 2), ("revoke", 2)]),
                "{row}: the minted generation is revoked"
            );
            assert!(
                fs::read(grant_path(&fixture, owner.run)).is_ok_and(|after| after == grant_bytes),
                "{row}: grant.json is unchanged"
            );
            assert_eq!(
                entries(&execution_root(&fixture, owner.run))?,
                ["grant.json"],
                "{row}: the bootstrap naming the revoked generation is deleted"
            );
        }
        Ok(())
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// Rotation failure outcomes (R28, R36.4)

/// R28's zero-write split: the owner is not live (:620-621) and the SQL's lost race (:636-637)
/// answer `None`; a predecessor bootstrap read failure raises before the SQL (:628-629, :682);
/// `rotate` without a live binding refuses (:443-445). Nothing is written in any case. Python's
/// own pins: tests/storage/test_managed_capability_renewal.py:280-328 (an owner guard refusal
/// answers `None` and leaves the bootstrap) and tests/storage/test_managed_rotation_drain.py:
/// 277-319 (an unproven predecessor fails the owner guard and the bootstrap is unchanged).
#[tokio::test]
async fn rotation_zero_write_cases_touch_nothing() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        let context = RotationContext {
            signing: Some(signing(None)),
            probe: &NoProbe,
        };
        for row in ["owner not live", "bootstrap read fails", "lost race"] {
            let owner = owner(db, &fixture).await?;
            issue_first(&fixture, owner).await?;
            place_grant(&fixture, owner.run, owner.run, None, 0o600)?;
            let mut expected_generation = 1;
            match row {
                "owner not live" => {
                    admin_sql(
                        db,
                        &format!(
                            "UPDATE \"{}\".agent_runs SET status = 'success' WHERE id = '{}'",
                            db.schema, owner.run
                        ),
                    )
                    .await?;
                }
                "bootstrap read fails" => fs::remove_file(bootstrap_path(&fixture, owner.run))?,
                _ => expected_generation = 2,
            }
            let before = state(db, &fixture, owner.run).await?;
            let mark = log_mark();
            let result = fixture
                .manager
                .rotate_if_generation(
                    owner.run,
                    expected_generation,
                    SystemTime::now(),
                    expiry(50),
                    &context,
                )
                .await;
            let shown = shown(&result, &[], row);
            assert_logs_secret_free(mark, &[], row);
            let matched = if row == "bootstrap read fails" {
                is_issuance(&result, ROTATION_FAILED)
            } else {
                matches!(result, Ok(None))
            };
            assert!(
                matched,
                "{row}: Python's _rotate_if_generation outcome (R28 zero-write), got {shown}"
            );
            let after = state(db, &fixture, owner.run).await?;
            assert!(
                before == after,
                "{row}: nothing is written, revoked or cancelled\nbefore {}\nafter  {}",
                before.describe(),
                after.describe()
            );
        }

        let unbound = Uuid::new_v4();
        let result = fixture.manager.rotate(unbound, expiry(50), &context).await;
        let shown = shown(&result, &[], "no binding");
        assert!(
            is_authorization(&result, NO_BINDING),
            "rotate without a live binding raises CredentialAuthorizationError \
             (managed_credentials.py:443-445), got {shown}"
        );
        assert!(
            marks(db, unbound).await?.is_empty() && audit(db, unbound).await?.is_empty(),
            "no binding: nothing is issued"
        );
        Ok(())
    })
    .await
}

/// The launch grant a compensating case starts with.
#[derive(Debug, Clone, Copy)]
enum LaunchGrant {
    Absent,
    Valid,
    WithToken,
    Mode0640,
    OtherExecution,
}

/// Places the case's launch grant; its bytes, or `None` when absent.
fn launch_grant_for(
    fixture: &Fixture,
    owner: Owner,
    grant: LaunchGrant,
) -> Result<Option<Vec<u8>>> {
    Ok(match grant {
        LaunchGrant::Absent => None,
        LaunchGrant::Valid => Some(place_grant(fixture, owner.run, owner.run, None, 0o600)?),
        LaunchGrant::WithToken => Some(place_grant(
            fixture,
            owner.run,
            owner.run,
            Some("launch-capability-token"),
            0o600,
        )?),
        LaunchGrant::Mode0640 => Some(place_grant(fixture, owner.run, owner.run, None, 0o640)?),
        LaunchGrant::OtherExecution => Some(place_grant(
            fixture,
            owner.run,
            Uuid::new_v4(),
            None,
            0o600,
        )?),
    })
}

/// The rows Python leaves after a compensated rotation of generation 1 whose successor is 3: the
/// predecessor current with its drain marks cleared by `cancel_principal_rotation`, the gap and
/// the successor revoked, and only the successor's `rotation-rollback` revoke added.
async fn assert_compensated(db: &TestDb, owner: Owner, row: &str) -> Result<()> {
    assert_eq!(
        marks(db, owner.run).await?,
        [
            (1, false, false, false, false, None),
            (2, true, true, false, false, None),
            (3, true, true, false, false, None),
        ],
        "{row}: successor 3 (the SQL's generation, R36.4) revoked and the predecessor's drain \
         marks cleared by cancel_principal_rotation(execution, 1, 3)"
    );
    assert_eq!(
        audit(db, owner.run).await?,
        events(&[
            ("issue", 1),
            ("rotate", 2),
            ("revoke", 2),
            ("rotate", 3),
            ("revoke", 3),
        ]),
        "{row}: the rotation and its rollback revoke of the successor"
    );
    assert_eq!(
        login(db, &role(owner.run, 3)).await?,
        None,
        "{row}: the successor role is dropped"
    );
    assert_eq!(
        login(db, &role(owner.run, 1)).await?,
        Some(true),
        "{row}: the predecessor role still logs in"
    );
    Ok(())
}

/// Python's `revoke` raising ends the `except` arm, so a rotation that is not a maintenance
/// renewal never reaches the cancel and the predecessor stays marked for drain.
#[tokio::test]
async fn rotation_rollback_stops_when_the_revoke_raises() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        let owner = owner(db, &fixture).await?;
        issue_first(&fixture, owner).await?;
        fs::create_dir(execution_root(&fixture, owner.run).join("revocation-retry.json"))?;
        let probe = Probe::failing(&[RotationPoint::Materialize]);
        let context = RotationContext {
            signing: None,
            probe: &probe,
        };
        let result = fixture
            .manager
            .rotate_if_generation(owner.run, 1, SystemTime::now(), expiry(50), &context)
            .await;
        let shown = shown(&result, &[], "revoke raises");
        assert!(
            matches!(result, Err(RotationError::Credential(_))),
            "the revoke's own error is answered, got {shown}"
        );
        assert_eq!(
            marks(db, owner.run).await?,
            [
                (1, false, true, true, false, None),
                (2, true, true, false, false, None),
            ],
            "the successor is revoked and the cancel never ran"
        );
        Ok(())
    })
    .await
}

/// R28's compensating split: every failure after the successor exists restores the predecessor
/// bootstrap (only when `grant.json` existed), revokes the successor (`rotation-rollback`), runs
/// `cancel_principal_rotation` and raises `CredentialIssuanceError` (:660-682). The temp write,
/// sync and rename failures inside `write_grant_file` all surface as the rewrite raising
/// (launch.py:31-64), injected at the rewrite.
#[tokio::test]
async fn rotation_compensates_after_successor_issued() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        // (row, launch grant, signing context bound, injected faults)
        let cases: [(&str, LaunchGrant, bool, &[RotationPoint]); 7] = [
            (
                "materialize fails without a launch grant",
                LaunchGrant::Absent,
                true,
                &[RotationPoint::Materialize],
            ),
            (
                "materialize fails over a launch grant",
                LaunchGrant::Valid,
                true,
                &[RotationPoint::Materialize],
            ),
            ("no grant signing context", LaunchGrant::Valid, false, &[]),
            (
                "managed signing key missing",
                LaunchGrant::WithToken,
                true,
                &[],
            ),
            ("grant.json not private", LaunchGrant::Mode0640, true, &[]),
            (
                "grant.json names another execution",
                LaunchGrant::OtherExecution,
                true,
                &[],
            ),
            (
                "grant temp write, sync or rename fails",
                LaunchGrant::Valid,
                true,
                &[RotationPoint::Rewrite],
            ),
        ];
        for (row, grant, signed, fail) in cases {
            let owner = owner(db, &fixture).await?;
            let first = issue_first(&fixture, owner).await?;
            let predecessor_bytes = fs::read(&first.bootstrap_path)?;
            revoked_gap(db, owner.run).await?;
            let grant_bytes = launch_grant_for(&fixture, owner, grant)?;
            let grant_mode = match grant_bytes {
                Some(_) => Some(mode(&grant_path(&fixture, owner.run))?),
                None => None,
            };
            let probe = Probe::failing(fail);
            let context = RotationContext {
                signing: signed.then(|| signing(None)),
                probe: &probe,
            };
            let mark = log_mark();
            let result = fixture
                .manager
                .rotate_if_generation(owner.run, 1, SystemTime::now(), expiry(50), &context)
                .await;
            let shown = shown(&result, &[], row);
            assert_logs_secret_free(mark, &[], row);
            assert!(
                is_issuance(&result, ROTATION_FAILED),
                "{row}: Python raises CredentialIssuanceError after compensating, got {shown}"
            );
            assert_compensated(db, owner, row).await?;
            assert!(
                fs::read(bootstrap_path(&fixture, owner.run))
                    .is_ok_and(|bytes| bytes == predecessor_bytes),
                "{row}: bootstrap.json holds the predecessor bytes"
            );
            let mut expected_entries = vec!["bootstrap.json".to_owned()];
            if let (Some(bytes), Some(file_mode)) = (&grant_bytes, grant_mode) {
                let path = grant_path(&fixture, owner.run);
                assert!(
                    fs::read(&path).is_ok_and(|after| &after == bytes),
                    "{row}: grant.json is unchanged"
                );
                assert_eq!(mode(&path)?, file_mode, "{row}: grant.json keeps its mode");
                expected_entries.push("grant.json".to_owned());
            }
            assert_eq!(
                entries(&execution_root(&fixture, owner.run))?,
                expected_entries,
                "{row}: no temp file or retry record is left"
            );
        }
        Ok(())
    })
    .await
}

/// R28's restore-fails row: the restore failure is logged, and the successor is still revoked
/// and the rotation cancelled (:662-681). Python's `revoke(generation=s)` then deletes the
/// bootstrap naming s (:346, :936-951), so no bootstrap is left; R28's "bootstrap.json is left
/// naming the revoked successor" does not hold in Python, which governs (R28's own first line).
#[tokio::test]
async fn rotation_restore_failure_still_revokes_successor() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        let owner = owner(db, &fixture).await?;
        issue_first(&fixture, owner).await?;
        revoked_gap(db, owner.run).await?;
        let grant_bytes = place_grant(&fixture, owner.run, owner.run, None, 0o640)?;
        let probe = Probe::failing(&[RotationPoint::Restore]);
        let context = RotationContext {
            signing: Some(signing(None)),
            probe: &probe,
        };
        let mark = log_mark();
        let result = fixture
            .manager
            .rotate_if_generation(owner.run, 1, SystemTime::now(), expiry(50), &context)
            .await;
        let shown = shown(&result, &[], "restore fails");
        assert_logs_secret_free(mark, &[], "restore fails");
        assert!(
            is_issuance(&result, ROTATION_FAILED),
            "a failed restore still raises CredentialIssuanceError, got {shown}"
        );
        assert_compensated(db, owner, "restore fails").await?;
        assert!(
            logs_since(mark)
                .iter()
                .any(|(level, _)| *level <= tracing::Level::WARN),
            "the restore failure is logged (managed_credentials.py:665-668)"
        );
        assert!(
            !bootstrap_path(&fixture, owner.run).exists(),
            "the successor revoke deletes the bootstrap naming it (managed_credentials.py:346)"
        );
        let path = grant_path(&fixture, owner.run);
        assert!(
            fs::read(&path).is_ok_and(|after| after == grant_bytes),
            "grant.json is unchanged"
        );
        assert_eq!(
            entries(&execution_root(&fixture, owner.run))?,
            ["grant.json"],
            "no temp file or retry record is left"
        );
        Ok(())
    })
    .await
}

/// R28's post-rename row (R4 item 4): the native directory sync after the grant rename fails, is
/// logged, and the rotation counts as done with no compensation. The successor is the SQL's
/// generation 3 (R36.4), the predecessor drains, and both runtime files name the successor.
#[tokio::test]
async fn post_rename_dir_fsync_failure_counts_as_success() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        let owner = owner(db, &fixture).await?;
        issue_first(&fixture, owner).await?;
        revoked_gap(db, owner.run).await?;
        place_grant(&fixture, owner.run, owner.run, None, 0o600)?;
        let probe = Probe::failing(&[RotationPoint::GrantDirectorySync]);
        let context = RotationContext {
            signing: Some(signing(None)),
            probe: &probe,
        };
        let expires_at = expiry(50);
        let mark = log_mark();
        let result = fixture
            .manager
            .rotate_if_generation(owner.run, 1, SystemTime::now(), expires_at, &context)
            .await;
        let bootstrap: Value = fs::read(bootstrap_path(&fixture, owner.run))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or(Value::Null);
        let password = bootstrap["database_url"]
            .as_str()
            .and_then(|dsn| dsn.parse::<tokio_postgres::Config>().ok())
            .and_then(|config| config.get_password().map(<[u8]>::to_vec))
            .and_then(|password| String::from_utf8(password).ok())
            .unwrap_or_default();
        let shown = shown(&result, &[&password], "dir fsync");
        assert_logs_secret_free(mark, &[&password], "dir fsync");
        let successor_role = role(owner.run, 3);
        let rotated = match result {
            Ok(Some(credential)) => credential,
            _ => panic!(
                "a failed directory sync after the rename counts as success (R4 item 4, R28), \
                 got {shown}"
            ),
        };
        assert_eq!(rotated.credential_generation, 3, "the SQL's generation");
        assert_eq!(rotated.role_name, successor_role, "the successor role");
        assert_eq!(rotated.expires_at, expires_at, "the requested expiry");
        assert!(
            logs_since(mark)
                .iter()
                .any(|(level, _)| *level <= tracing::Level::WARN),
            "the directory sync failure is logged"
        );
        assert_eq!(
            marks(db, owner.run).await?,
            [
                (1, false, true, true, false, None),
                (2, true, true, false, false, None),
                (3, false, false, false, false, None),
            ],
            "the predecessor drains and the successor is current; nothing is compensated"
        );
        assert_eq!(
            audit(db, owner.run).await?,
            events(&[("issue", 1), ("rotate", 2), ("revoke", 2), ("rotate", 3)]),
            "no rollback revoke"
        );
        assert_eq!(
            login(db, &successor_role).await?,
            Some(true),
            "the successor logs in"
        );
        assert_eq!(
            bootstrap["credential_generation"], 3,
            "bootstrap generation"
        );
        assert_eq!(
            bootstrap["role_name"],
            successor_role.as_str(),
            "bootstrap role"
        );
        let path = grant_path(&fixture, owner.run);
        let grant: Value = serde_json::from_slice(&fs::read(&path)?)?;
        let postgres = &grant["capabilities"]["postgres"];
        assert_eq!(postgres["credential_generation"], 3, "grant generation");
        assert_eq!(postgres["role_name"], successor_role.as_str(), "grant role");
        assert_eq!(grant["deployment"]["token"], DEPLOYMENT, "grant deployment");
        assert_eq!(grant["deployment"]["fencing_epoch"], EPOCH, "grant epoch");
        assert_eq!(mode(&path)?, 0o600, "grant mode");
        Ok(())
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// The periodic sweep, `rotate_due` (managed_credentials.py:557-610)

fn owned_signing() -> OwnedGrantSigning {
    OwnedGrantSigning {
        deployment_token: DEPLOYMENT.to_owned(),
        fencing_epoch: EPOCH,
        signing_secret: SECRET.to_owned(),
        signing_key: None,
    }
}

async fn sweep(fixture: &Fixture) -> Result<RotationOutcome, RotationError> {
    rotate_due(fixture.manager.clone(), Some(owned_signing())).await
}

/// The execution and generation of each credential the sweep answered, in its order.
fn swept(result: Result<RotationOutcome, RotationError>, what: &str) -> Vec<(Uuid, i32)> {
    let shown = shown(&result, &[], what);
    match result {
        Ok(outcome) => outcome
            .credentials
            .iter()
            .map(|credential| {
                (
                    credential.managed_execution_id,
                    credential.credential_generation,
                )
            })
            .collect(),
        Err(_) => panic!("{what}: the sweep completes, got {shown}"),
    }
}

/// `N` owners in the order the sweep's queries answer them: by execution.
async fn owners<const N: usize>(db: &TestDb, fixture: &Fixture) -> Result<[Owner; N]> {
    let mut owners = Vec::with_capacity(N);
    for _ in 0..N {
        owners.push(owner(db, fixture).await?);
    }
    owners.sort_by_key(|owner| owner.run);
    owners
        .try_into()
        .map_err(|_| anyhow!("the owner count is fixed"))
}

/// Makes the current binding due for rotation: issued 61 minutes ago, or already expired
/// (tests/storage/test_managed_rotation_drain.py:29-38).
async fn age_current(db: &TestDb, execution: Uuid, expired: bool) -> Result<()> {
    let aged = if expired {
        "issued_at = now() - interval '2 minutes', expires_at = now() - interval '1 minute'"
    } else {
        "issued_at = now() - interval '61 minutes'"
    };
    admin_sql(
        db,
        &format!(
            "UPDATE \"{}\".principal_bindings SET {aged} \
             WHERE managed_execution_id = '{execution}' AND revocation_requested_at IS NULL",
            db.auth
        ),
    )
    .await
}

/// A live run whose first binding is due, with a launch grant of `file_mode`.
async fn due_run(db: &TestDb, fixture: &Fixture, owner: Owner, file_mode: u32) -> Result<()> {
    issue_first(fixture, owner).await?;
    place_grant(fixture, owner.run, owner.run, None, file_mode)?;
    age_current(db, owner.run, false).await
}

/// A live run whose only binding was revoked, with a launch grant of `file_mode`.
async fn revoked_run(db: &TestDb, fixture: &Fixture, owner: Owner, file_mode: u32) -> Result<()> {
    issue_first(fixture, owner).await?;
    place_grant(fixture, owner.run, owner.run, None, file_mode)?;
    ensure!(admin_revoke(db, owner.run, 1).await? == 1, "revoked");
    Ok(())
}

/// Renames a function of the case's agent-auth schema, so calls to its old name fail.
async fn rename_function(db: &TestDb, from: &str, to: &str) -> Result<()> {
    admin_sql(
        db,
        &format!("ALTER FUNCTION \"{}\".{from} RENAME TO {to}", db.auth),
    )
    .await
}

/// The bootstrap and the launch grant both name `generation`, its role and one DSN.
fn assert_published(fixture: &Fixture, execution: Uuid, generation: i32, what: &str) -> Result<()> {
    let bootstrap: Value = serde_json::from_slice(&fs::read(bootstrap_path(fixture, execution))?)?;
    let grant: Value = serde_json::from_slice(&fs::read(grant_path(fixture, execution))?)?;
    let postgres = &grant["capabilities"]["postgres"];
    assert_eq!(
        bootstrap["credential_generation"], generation,
        "{what}: bootstrap"
    );
    assert_eq!(
        postgres["credential_generation"], generation,
        "{what}: grant generation"
    );
    assert_eq!(
        postgres["role_name"],
        role(execution, generation).as_str(),
        "{what}: grant role"
    );
    assert!(
        postgres["dsn"] == bootstrap["database_url"],
        "{what}: the grant and the bootstrap name one DSN"
    );
    Ok(())
}

/// A live run with no live binding and a launch grant is issued again for 59 minutes, and its
/// grant rewritten. A run without a `grant.json` (:566-567) and one an operator force-revoked
/// (migration 475) are left alone. Python's own pins:
/// tests/storage/test_managed_credential_recovery.py:165-238 and :311-357.
#[tokio::test]
async fn sweep_recovers_revoked_live_runs() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        let [revoked, without_grant, forced] = owners(db, &fixture).await?;
        revoked_run(db, &fixture, revoked, 0o600).await?;
        issue_first(&fixture, without_grant).await?;
        assert_eq!(admin_revoke(db, without_grant.run, 1).await?, 1, "revoked");
        issue_first(&fixture, forced).await?;
        place_grant(&fixture, forced.run, forced.run, None, 0o600)?;
        assert!(
            fixture.manager.force_revoke(forced.run).await?.completed,
            "force-revoked"
        );
        let untouched = [
            state(db, &fixture, without_grant.run).await?,
            state(db, &fixture, forced.run).await?,
        ];

        let mark = log_mark();
        let before = SystemTime::now();
        let result = sweep(&fixture).await;
        let after = SystemTime::now();
        let expires_at = result
            .as_ref()
            .ok()
            .and_then(|outcome| outcome.credentials.first())
            .map(|credential| credential.expires_at);
        assert_eq!(swept(result, "recovery"), [(revoked.run, 2)], "recovered");
        assert_logs_secret_free(mark, &[], "recovery");
        let lifetime = Duration::from_secs(59 * 60);
        let slack = Duration::from_secs(1);
        assert!(
            expires_at
                .is_some_and(|at| before + lifetime <= at + slack && at <= after + lifetime + slack),
            "59 minutes from the issue"
        );
        assert_published(&fixture, revoked.run, 2, "recovery")?;
        assert!(
            untouched
                == [
                    state(db, &fixture, without_grant.run).await?,
                    state(db, &fixture, forced.run).await?,
                ],
            "the run without a grant and the force-revoked run are untouched"
        );
        assert_eq!(
            swept(sweep(&fixture).await, "second sweep"),
            [],
            "nothing is left to recover"
        );
        Ok(())
    })
    .await
}

/// Only a binding that is due is rotated. A run whose predecessor still drains waits; once the
/// deadline has passed the sweep revokes the predecessor and rotates in the same pass
/// (tests/storage/test_managed_rotation_drain.py:140-176).
#[tokio::test]
async fn sweep_rotates_due_bindings_after_draining_predecessors() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        let [due, fresh, draining] = owners(db, &fixture).await?;
        due_run(db, &fixture, due, 0o600).await?;
        issue_first(&fixture, fresh).await?;
        drained(db, &fixture, draining).await?;
        age_current(db, draining.run, false).await?;

        assert_eq!(
            swept(sweep(&fixture).await, "live drain"),
            [(due.run, 2)],
            "only the due run without a live drain"
        );
        assert_published(&fixture, due.run, 2, "due")?;

        admin_sql(
            db,
            &format!(
                "UPDATE \"{}\".principal_bindings \
                 SET revocation_requested_at = now() - interval '1 minute', \
                 predecessor_drain_deadline = now() - interval '1 second' \
                 WHERE managed_execution_id = '{}' AND predecessor_drain_deadline IS NOT NULL",
                db.auth, draining.run
            ),
        )
        .await?;
        assert_eq!(
            swept(sweep(&fixture).await, "passed deadline"),
            [(draining.run, 3)],
            "drained and rotated in one pass"
        );
        assert_eq!(
            login(db, &role(draining.run, 1)).await?,
            None,
            "the predecessor's role is gone"
        );
        assert_eq!(
            marks(db, fresh.run).await?,
            [(1, false, false, false, false, None)],
            "a fresh binding is never rotated"
        );
        Ok(())
    })
    .await
}

/// An expired current binding of a live owner is rotated, with or without a live drain
/// (tests/storage/test_managed_rotation_drain.py:179-203).
#[tokio::test]
async fn sweep_repairs_expired_current_bindings() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        let [plain, draining] = owners(db, &fixture).await?;
        issue_first(&fixture, plain).await?;
        drained(db, &fixture, draining).await?;
        for owner in [plain, draining] {
            age_current(db, owner.run, true).await?;
        }
        assert_eq!(
            swept(sweep(&fixture).await, "expired"),
            [(plain.run, 2), (draining.run, 3)]
        );
        Ok(())
    })
    .await
}

/// A candidate whose issue or rotation fails is logged and rolled back, and the sweep goes on to
/// the next one (:580-581, :602-606; tests/storage/test_managed_credentials.py:1290-1343).
#[tokio::test]
async fn sweep_skips_failed_candidates() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        let [unrecoverable, recoverable] = owners(db, &fixture).await?;
        let [unrotatable, rotatable] = owners(db, &fixture).await?;
        // A grant that others can read refuses the rewrite, after the successor exists.
        revoked_run(db, &fixture, unrecoverable, 0o640).await?;
        revoked_run(db, &fixture, recoverable, 0o600).await?;
        due_run(db, &fixture, unrotatable, 0o640).await?;
        due_run(db, &fixture, rotatable, 0o600).await?;

        let mark = log_mark();
        assert_eq!(
            swept(sweep(&fixture).await, "failed candidates"),
            [(recoverable.run, 2), (rotatable.run, 2)],
            "the candidates after the failed ones"
        );
        assert_logs_secret_free(mark, &[], "failed candidates");
        let logged = logs_since(mark);
        for failed in [unrecoverable, unrotatable] {
            assert_eq!(
                logged
                    .iter()
                    .filter(|(level, message)| *level == tracing::Level::ERROR
                        && message.contains(&failed.run.to_string()))
                    .count(),
                1,
                "one error names the failed execution"
            );
        }
        assert_eq!(
            audit(db, unrecoverable.run).await?,
            events(&[("issue", 1), ("revoke", 1), ("issue", 2), ("revoke", 2)]),
            "the failed recovery is revoked"
        );
        assert_eq!(
            marks(db, unrotatable.run).await?,
            [
                (1, false, false, false, false, None),
                (2, true, true, false, false, None),
            ],
            "the failed rotation leaves its predecessor current"
        );
        Ok(())
    })
    .await
}

/// A database error outside the per-candidate `try` ends the sweep there: the owner check's
/// first read (:620) does so after the recoveries, and the sweep's own four statements before
/// any rotation. The next sweep rotates every candidate that waited.
#[tokio::test]
async fn sweep_ends_on_a_database_error_outside_a_candidate() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        let [first, second] = owners(db, &fixture).await?;
        due_run(db, &fixture, first, 0o600).await?;
        due_run(db, &fixture, second, 0o600).await?;
        let waiting = [
            state(db, &fixture, first.run).await?,
            state(db, &fixture, second.run).await?,
        ];
        let recoverable = owner(db, &fixture).await?;
        for function in [
            "heartbeat_daemon",
            "recoverable_agent_principals",
            "drain_rotation_predecessors",
            "principals_due_for_rotation",
            "managed_binding_states",
        ] {
            if function == "managed_binding_states" {
                revoked_run(db, &fixture, recoverable, 0o600).await?;
            }
            rename_function(db, function, "renamed_away").await?;
            let mark = log_mark();
            let result = sweep(&fixture).await;
            rename_function(db, "renamed_away", function).await?;
            let shown = shown(&result, &[], function);
            assert_logs_secret_free(mark, &[], function);
            assert!(
                matches!(result, Err(RotationError::Credential(_))),
                "{function}: the error ends the sweep, got {shown}"
            );
            assert!(
                waiting
                    == [
                        state(db, &fixture, first.run).await?,
                        state(db, &fixture, second.run).await?,
                    ],
                "{function}: no due binding is touched"
            );
        }
        assert_published(
            &fixture,
            recoverable.run,
            2,
            "recovered before the owner check",
        )?;
        assert_eq!(
            swept(sweep(&fixture).await, "next sweep"),
            [(first.run, 2), (second.run, 2)]
        );
        Ok(())
    })
    .await
}

/// `issue`'s rollback `revoke` runs inside its `except`, so a file error it raises is neither of
/// the two classes the sweep logs and skips (:205-211, :580): it ends the sweep.
#[tokio::test]
async fn sweep_ends_when_a_recovery_rollback_raises() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        let [unrecoverable, due] = owners(db, &fixture).await?;
        revoked_run(db, &fixture, unrecoverable, 0o640).await?;
        // The rollback deletes this record, which a directory refuses.
        fs::create_dir(execution_root(&fixture, unrecoverable.run).join("revocation-retry.json"))?;
        due_run(db, &fixture, due, 0o600).await?;
        let waiting = state(db, &fixture, due.run).await?;

        let result = sweep(&fixture).await;
        let shown = shown(&result, &[], "rollback raises");
        assert!(
            matches!(result, Err(RotationError::Credential(_))),
            "the rollback's own error ends the sweep, got {shown}"
        );
        assert!(
            waiting == state(db, &fixture, due.run).await?,
            "the due binding waits for the next sweep"
        );
        Ok(())
    })
    .await
}

/// Python sweeps in a worker thread, which nothing cancels half way. A sweep dropped while a
/// rotation waits on its execution's lock still publishes the successor.
#[tokio::test]
async fn dropped_sweep_finishes_its_rotation() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        let owner = owner(db, &fixture).await?;
        due_run(db, &fixture, owner, 0o600).await?;

        hold_execution_lock(db, owner.run).await?;
        let mut running = Box::pin(sweep(&fixture));
        let parked = tokio::select! {
            _ = &mut running => Ok(0),
            parked = parked_waiters(db, owner.run, 1) => parked,
        };
        drop(running);
        release_execution_lock(db, owner.run).await?;
        assert!(
            parked? >= 1,
            "the sweep reaches the rotation statement before it is dropped"
        );

        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let published = fs::read(grant_path(&fixture, owner.run))
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .is_some_and(|grant| {
                    grant["capabilities"]["postgres"]["credential_generation"] == 2
                });
            if published || Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_published(&fixture, owner.run, 2, "dropped sweep")
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// The sweep the daemon's periodic step runs, from its database URL and home (R35.2, R54)

/// A fixture whose managed root is the one under a daemon home, with that home's deployment row.
async fn home_fixture(db: &TestDb) -> Result<Fixture> {
    let (machine, project) = (Uuid::new_v4(), Uuid::new_v4());
    db.seed_machine(machine).await?;
    db.seed_project(project).await?;
    let work = daemon_home(machine, &db.url)?;
    db.seed_deployment(&deployment_token(work.path())).await?;
    let runtime_root = work.path().join("runtime").join("managed-executions");
    let manager = Arc::new(ManagedCredentials::new(
        pool(&db.url)?,
        db.url.clone(),
        machine,
        runtime_root.clone(),
    ));
    Ok(Fixture {
        machine,
        project,
        work,
        runtime_root,
        manager,
    })
}

/// The executions and generations a sweep from the home answered.
fn swept_on_hub(result: Result<RotationOutcome, SweepError>, what: &str) -> Vec<(Uuid, i32)> {
    let Ok(outcome) = result else {
        panic!("{what}: the sweep completes");
    };
    outcome
        .credentials
        .iter()
        .map(|credential| {
            (
                credential.managed_execution_id,
                credential.credential_generation,
            )
        })
        .collect()
}

/// The open connections of the sweep's own pool.
async fn sweep_connections(db: &TestDb) -> Result<i64> {
    Ok(db
        .admin()
        .query_one(
            "SELECT count(*) FROM pg_stat_activity WHERE application_name = $1",
            &[&SWEEP_APPLICATION_NAME],
        )
        .await?
        .get(0))
}

/// The sweep opens its own pool, which is in no pool budget, and closes it at the end of the run.
#[tokio::test]
async fn sweep_from_the_home_rotates_and_closes_its_pool() -> Result<()> {
    database_case(async |db| {
        let fixture = home_fixture(db).await?;
        let owner = owner(db, &fixture).await?;
        due_run(db, &fixture, owner, 0o600).await?;

        hold_execution_lock(db, owner.run).await?;
        let mut running = Box::pin(rotate_due_on_hub(&db.url, fixture.work.path(), None));
        let mut early = None;
        let parked = tokio::select! {
            result = &mut running => {
                early = Some(result);
                Ok(0)
            }
            parked = parked_waiters(db, owner.run, 1) => parked,
        };
        let open = sweep_connections(db).await;
        release_execution_lock(db, owner.run).await?;
        assert!(parked? >= 1, "the sweep reaches the rotation statement");
        let open = open?;
        assert!(
            (1..=2).contains(&open),
            "a running sweep holds one or two connections of its own, got {open}"
        );
        let result = match early {
            Some(result) => result,
            None => running.await,
        };
        assert_eq!(swept_on_hub(result, "due run"), [(owner.run, 2)]);
        assert_published(&fixture, owner.run, 2, "due run")?;

        let deadline = Instant::now() + Duration::from_secs(10);
        while sweep_connections(db).await? > 0 {
            assert!(
                Instant::now() < deadline,
                "the sweep's pool is gone after the run"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(())
    })
    .await
}

/// A database error in the owner check ends that sweep and no later one: each sweep starts from
/// the hub's own state (R11).
#[tokio::test]
async fn owner_liveness_db_error_stops_that_sweep_only() -> Result<()> {
    database_case(async |db| {
        let fixture = home_fixture(db).await?;
        let owner = owner(db, &fixture).await?;
        due_run(db, &fixture, owner, 0o600).await?;
        let waiting = state(db, &fixture, owner.run).await?;

        rename_function(db, "managed_binding_states", "renamed_away").await?;
        let result = rotate_due_on_hub(&db.url, fixture.work.path(), None).await;
        rename_function(db, "renamed_away", "managed_binding_states").await?;
        assert!(result.is_err(), "the error ends the sweep");
        assert!(
            waiting == state(db, &fixture, owner.run).await?,
            "the due binding is untouched"
        );
        assert_eq!(
            swept_on_hub(
                rotate_due_on_hub(&db.url, fixture.work.path(), None).await,
                "next sweep"
            ),
            [(owner.run, 2)]
        );
        Ok(())
    })
    .await
}

/// Without a deployment row there is no signing context, which only a launch grant needs: a due
/// run without one is still rotated.
#[tokio::test]
async fn sweep_without_a_deployment_row_rotates_a_run_without_a_grant() -> Result<()> {
    database_case(async |db| {
        let fixture = home_fixture(db).await?;
        db.unseed_deployment(&deployment_token(fixture.work.path()))
            .await?;
        let owner = owner(db, &fixture).await?;
        issue_first(&fixture, owner).await?;
        age_current(db, owner.run, false).await?;
        assert_eq!(
            swept_on_hub(
                rotate_due_on_hub(&db.url, fixture.work.path(), None).await,
                "no deployment row"
            ),
            [(owner.run, 2)]
        );
        Ok(())
    })
    .await
}

/// A signing read that fails costs only the candidates whose launch grant needs it, as Python
/// asks for the signing context inside the rewriter (runner_init/servers.py:632-649). The sweep
/// records its heartbeat, refuses the run with a grant, whose grant, bootstrap and binding stay
/// current, and rotates the run without one after it.
#[tokio::test]
async fn failed_signing_read_refuses_only_a_run_with_a_grant() -> Result<()> {
    database_case(async |db| {
        let fixture = home_fixture(db).await?;
        let [granted, grantless] = owners(db, &fixture).await?;
        due_run(db, &fixture, granted, 0o600).await?;
        issue_first(&fixture, grantless).await?;
        age_current(db, grantless.run, false).await?;
        let before = state(db, &fixture, granted.run).await?;
        let heartbeat = heartbeat_row(db, fixture.machine).await?;
        admin_sql(
            db,
            &format!(
                "ALTER TABLE \"{}\".deployment_runtime \
                 RENAME COLUMN grant_signing_secret TO renamed_away",
                db.schema
            ),
        )
        .await?;

        let mark = log_mark();
        let result = rotate_due_on_hub(&db.url, fixture.work.path(), None).await;
        assert_logs_secret_free(mark, &[SECRET], "failed signing read");
        let logged = logs_since(mark);
        for named in ["no grant signing context", &granted.run.to_string()] {
            assert_eq!(
                logged
                    .iter()
                    .filter(|(level, message)| *level == tracing::Level::ERROR
                        && message.contains(named))
                    .count(),
                1,
                "one error names {named}"
            );
        }
        assert_ne!(
            heartbeat_row(db, fixture.machine).await?,
            heartbeat,
            "the sweep records its heartbeat"
        );
        assert_eq!(
            swept_on_hub(result, "failed signing read"),
            [(grantless.run, 2)],
            "only the run without a grant is rotated"
        );
        assert_eq!(
            marks(db, granted.run).await?,
            [
                (1, false, false, false, false, None),
                (2, true, true, false, false, None),
            ],
            "the refused rotation leaves its predecessor current"
        );
        assert_eq!(
            login(db, &role(granted.run, 1)).await?,
            Some(true),
            "the predecessor's role still logs in"
        );
        assert!(
            before.files == state(db, &fixture, granted.run).await?.files,
            "the grant and the bootstrap are unchanged"
        );
        Ok(())
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// The lease fence (R54)

/// The machine's row in the daemon registry, which every heartbeat rewrites.
async fn heartbeat_row(db: &TestDb, machine: Uuid) -> Result<String> {
    Ok(db
        .admin()
        .query_one(
            &format!(
                "SELECT row_to_json(registry)::text FROM \"{}\".daemon_registry registry \
                 WHERE machine_id = $1",
                db.auth
            ),
            &[&machine],
        )
        .await?
        .try_get(0)?)
}

/// A sweep whose lease another daemon has taken over is refused before its first write, the
/// heartbeat. The same sweep under the hub's own epoch recovers and rotates.
#[tokio::test]
async fn stale_fence_sweep_writes_nothing() -> Result<()> {
    database_case(async |db| {
        let fixture = home_fixture(db).await?;
        let [revoked, due] = owners(db, &fixture).await?;
        revoked_run(db, &fixture, revoked, 0o600).await?;
        due_run(db, &fixture, due, 0o600).await?;
        let waiting = [
            state(db, &fixture, revoked.run).await?,
            state(db, &fixture, due.run).await?,
        ];
        let heartbeat = heartbeat_row(db, fixture.machine).await?;
        let home = fixture.work.path();
        let token = deployment_token(home);

        let stale = WriteFence::new(&token, EPOCH - 1);
        let result = rotate_due_on_hub(&db.url, home, Some(&stale)).await;
        assert!(result.is_err(), "the stale fence ends the sweep");
        assert!(
            waiting
                == [
                    state(db, &fixture, revoked.run).await?,
                    state(db, &fixture, due.run).await?,
                ],
            "no credential is written"
        );
        assert_eq!(
            heartbeat_row(db, fixture.machine).await?,
            heartbeat,
            "no heartbeat is written"
        );

        let held = WriteFence::new(&token, EPOCH);
        assert_eq!(
            swept_on_hub(
                rotate_due_on_hub(&db.url, home, Some(&held)).await,
                "held fence"
            ),
            [(revoked.run, 2), (due.run, 2)]
        );
        Ok(())
    })
    .await
}

/// An issuance runs on a task of its own, which keeps the fence its request was admitted under:
/// a pool rebound to the next lease since then does not let it write.
#[tokio::test]
async fn detached_issuance_keeps_its_admitted_fence() -> Result<()> {
    database_case(async |db| {
        let fixture = home_fixture(db).await?;
        let owner = owner(db, &fixture).await?;
        let token = deployment_token(fixture.work.path());
        let serving = pool(&db.url)?;
        serving.rebind_fence(WriteFence::new(&token, EPOCH - 1));
        let admitted = serving.capture_fence();
        serving.rebind_fence(WriteFence::new(&token, EPOCH));
        let manager = Arc::new(ManagedCredentials::new(
            serving,
            db.url.clone(),
            fixture.machine,
            fixture.runtime_root.clone(),
        ));
        let before = state(db, &fixture, owner.run).await?;
        let issue = || {
            issue_managed_with_retry(
                Arc::clone(&manager),
                reuse_request(&fixture, owner),
                expiry(30),
                None,
            )
        };

        let refused = admitted.scope(issue()).await;
        assert!(refused.is_err(), "the admitted fence is stale");
        assert!(
            before == state(db, &fixture, owner.run).await?,
            "nothing is written"
        );
        let issued = issue().await;
        assert!(
            issued.is_ok_and(|credential| credential.credential_generation == 1),
            "an issuance admitted under the hub's own epoch writes"
        );
        Ok(())
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// The write boundary (R50)

/// The functions that write managed credentials.
const WRITERS: [&str; 10] = [
    "cancel_principal_rotation",
    "drain_rotation_predecessors",
    "force_revoke_principal",
    "heartbeat_daemon",
    "issue_maintenance_principal",
    "issue_principal",
    "issue_tool_principal",
    "release_forced_revocation",
    "revoke_principal",
    "rotate_principal_if_generation",
];

/// Every managed write runs in a transaction of its own, as Python's `fetchone` commits each one.
/// The daemon's lease fence is checked where the pool opens a transaction, so a write on a raw
/// checkout would go around it.
#[tokio::test]
async fn every_managed_write_has_its_own_transaction() -> Result<()> {
    database_case(async |db| {
        let fixture = fixture(db).await?;
        let owner = owner(db, &fixture).await?;
        log_mark();
        issue_first(&fixture, owner).await?;
        // A failure after the successor exists also revokes it and cancels the rotation.
        let probe = Probe::failing(&[RotationPoint::Materialize]);
        let context = RotationContext {
            signing: None,
            probe: &probe,
        };
        let _ = fixture
            .manager
            .rotate_if_generation(owner.run, 1, SystemTime::now(), expiry(50), &context)
            .await;
        let _ = fixture.manager.force_revoke(owner.run).await;
        let _ = fixture.manager.release_forced_revocation(owner.run).await;
        let _ = sweep(&fixture).await;
        // The hub may refuse these two: the transaction is the point.
        let _ = fixture
            .manager
            .issue(IssueRequest {
                managed_execution_id: Uuid::new_v4(),
                owner_kind: OwnerKind::ToolChat,
                session_id: owner.session,
                agent_run_id: None,
                expires_at: expiry(30),
                requested_project_path: None,
            })
            .await;
        let _ = fixture
            .manager
            .issue_maintenance(MaintenanceRequest {
                managed_execution_id: Uuid::new_v4(),
                project_id: fixture.project,
                expires_at: expiry(30),
                code_overlay_project_id: None,
            })
            .await;

        let statements = STATEMENTS
            .lock()
            .map_or_else(|_| Vec::new(), |statements| statements.clone());
        let mut seen = BTreeSet::new();
        let mut outside = BTreeSet::new();
        // Writes since the open transaction began; `None` outside one.
        let mut open: Option<usize> = None;
        for statement in &statements {
            if let Some(batch) = statement.strip_prefix("executing statement batch: ") {
                open = batch.starts_with("START TRANSACTION").then_some(0);
                continue;
            }
            let Some(writer) = WRITERS
                .iter()
                .find(|writer| statement.contains(&format!(".{writer}(")))
            else {
                continue;
            };
            seen.insert(*writer);
            match &mut open {
                Some(writes) => {
                    *writes += 1;
                    assert_eq!(
                        *writes, 1,
                        "{writer} shares a transaction with another write"
                    );
                }
                None => {
                    outside.insert(*writer);
                }
            }
        }
        assert_eq!(seen, BTreeSet::from(WRITERS), "every writer ran");
        assert_eq!(
            outside,
            BTreeSet::new(),
            "these writes ran outside a transaction"
        );
        Ok(())
    })
    .await
}
