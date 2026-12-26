//! Per-run databases on the test hub: create, teardown drop WITH FORCE, and the dead-pid sweep.
//! Rehearsal mode uses the profile's database as it is and touches
//! nothing: no connection, no create, no drop, no sweep.

use std::fmt;
use std::future::Future;
use std::time::{Duration, Instant};

use tokio_postgres::{
    Client, NoTls,
    error::{DbError, SqlState},
};

use crate::hub_guard::{self, GuardMode, HARNESS_DATABASE_PREFIX, HubGuard, HubGuardError};

/// A database operation that failed, or a guard refusal.
#[derive(Debug)]
pub enum DatabaseError {
    Guard(HubGuardError),
    Postgres { context: String, message: String },
    Runtime(String),
    Template(String),
}

impl fmt::Display for DatabaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Guard(error) => write!(f, "{error}"),
            Self::Postgres { context, message } => write!(f, "{context}: {message}"),
            Self::Runtime(message) => write!(f, "tokio runtime: {message}"),
            Self::Template(message) => write!(f, "test database template: {message}"),
        }
    }
}

impl std::error::Error for DatabaseError {}

impl From<HubGuardError> for DatabaseError {
    fn from(error: HubGuardError) -> Self {
        Self::Guard(error)
    }
}

/// One run's database and its URL. An owned run is dropped by `teardown`, or best-effort on drop.
#[derive(Debug)]
pub struct RunDatabase {
    name: Option<String>,
    url: String,
    /// The maintenance URL used to drop the database; `None` in rehearsal mode.
    admin_url: Option<String>,
    dropped: bool,
}

impl RunDatabase {
    /// The URL the run connects to.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// The run's database name, or `None` in rehearsal mode.
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Drop the run's database WITH FORCE. Rehearsal mode drops nothing.
    pub fn teardown(mut self) -> Result<(), DatabaseError> {
        let result = self.drop_owned();
        self.dropped = true;
        result
    }

    fn drop_owned(&self) -> Result<(), DatabaseError> {
        match (&self.name, &self.admin_url) {
            (Some(name), Some(admin)) => drop_database(admin, name),
            _ => Ok(()),
        }
    }
}

impl Drop for RunDatabase {
    /// A run that was never torn down, such as one left by a panic, is dropped best-effort so the
    /// test hub's tmpfs does not fill. Errors cannot be reported from drop, so they are ignored.
    fn drop(&mut self) {
        if !self.dropped {
            let _ = self.drop_owned();
            self.dropped = true;
        }
    }
}

/// Start a run on the guarded hub: sweep dead-pid harness databases, then create this run's own.
///
/// Rehearsal mode returns the profile's URL with no name and makes no connection.
pub fn start_run_database(guard: &HubGuard) -> Result<RunDatabase, DatabaseError> {
    start_run_database_as(guard, std::process::id(), &new_run_suffix())
}

/// Create an owned test-hub database from `template0` without installing extensions.
pub fn start_extension_free_run_database(guard: &HubGuard) -> Result<RunDatabase, DatabaseError> {
    let validated =
        hub_guard::check_test_hub(Some(&guard.base), &|name| std::env::var(name).ok(), None)?;
    if guard.mode != GuardMode::TestHub || validated.mode != GuardMode::TestHub {
        return Err(HubGuardError {
            rule: "ARG",
            detail: "an extension-free database requires an owned test-hub database".into(),
        }
        .into());
    }
    start_run_database_from(
        &validated,
        std::process::id(),
        &new_run_suffix(),
        RunDatabaseSource::ExtensionFree,
    )
}

/// `start_run_database` with an explicit pid and run suffix.
pub fn start_run_database_as(
    guard: &HubGuard,
    pid: u32,
    run_suffix: &str,
) -> Result<RunDatabase, DatabaseError> {
    start_run_database_from(guard, pid, run_suffix, RunDatabaseSource::SearchExtension)
}

/// Clone the public-schema template for the checkout's schema identity on the test hub.
/// `initialize` runs only to build that template: when it is missing, or when it holds another
/// schema version than the checkout pins for this assets hash. A start rebuilds it at most once.
/// A build repeats `initialize` after a lock timeout, for as long as fixtures with their own
/// database wait for the cluster-wide catalog lock.
pub fn start_migrated_run_database(
    guard: &HubGuard,
    runner_protocol: u32,
    assets_root_hash: &str,
    initialize: impl FnMut(&str) -> anyhow::Result<()> + Send + 'static,
) -> Result<RunDatabase, DatabaseError> {
    start_migrated_run_database_within(
        guard,
        runner_protocol,
        assets_root_hash,
        gobby_core::schema::SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
        initialize,
    )
}

/// [`start_migrated_run_database`], where no new try of `initialize` starts once `deadline` has
/// passed since the first one.
pub fn start_migrated_run_database_within(
    guard: &HubGuard,
    runner_protocol: u32,
    assets_root_hash: &str,
    deadline: Duration,
    initialize: impl FnMut(&str) -> anyhow::Result<()> + Send + 'static,
) -> Result<RunDatabase, DatabaseError> {
    if guard.mode == GuardMode::Rehearsal {
        return start_run_database(guard);
    }
    if assets_root_hash.len() != 64
        || !assets_root_hash
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(DatabaseError::Template("invalid schema assets hash".into()));
    }
    // Keep the public template name and advisory lock in sync with tests/fixtures/postgres.py.
    let template = format!("gobby_tpl_p{runner_protocol}_{}", &assets_root_hash[..40]);
    let pinned = pinned_schema_version(assets_root_hash);
    let mut initialize = Some(initialize);
    let mut stale = None;
    loop {
        // The oid is read before the clone, so a template replaced in between is never called stale.
        let oid = ensure_template(guard, &template, pinned, stale, deadline, &mut initialize)?;
        let run = start_run_database_from(
            guard,
            std::process::id(),
            &new_run_suffix(),
            RunDatabaseSource::MigratedTemplate(&template),
        )?;
        let Some(pinned) = pinned else {
            return Ok(run);
        };
        // The template refuses connections, so its schema version is read from the clone.
        let held = schema_version(run.url())?;
        if held == Some(pinned) {
            return Ok(run);
        }
        run.teardown()?;
        if stale.is_some() {
            return Err(version_mismatch(&template, held, pinned));
        }
        stale = Some(oid);
    }
}

/// The schema version this checkout pins for `assets_root_hash`, or `None` for another hash.
fn pinned_schema_version(assets_root_hash: &str) -> Option<i64> {
    let identity = gobby_core::schema::schema_identity();
    (identity.root_hash == assets_root_hash).then_some(i64::from(identity.latest_asset.version))
}

/// The newest version a database's public schema records, or `None` when it records none.
fn schema_version(run_url: &str) -> Result<Option<i64>, DatabaseError> {
    block_on(async {
        let client = connect(run_url, "connect to read the schema version").await?;
        match client
            .query_one(
                "SELECT max(version)::bigint FROM public.schema_migrations",
                &[],
            )
            .await
        {
            Ok(row) => Ok(row.get(0)),
            Err(error) if error.code() == Some(&SqlState::UNDEFINED_TABLE) => Ok(None),
            Err(error) => Err(postgres("read the schema version", &error)),
        }
    })
}

fn version_mismatch(subject: &str, held: Option<i64>, pinned: i64) -> DatabaseError {
    let held = held.map_or_else(
        || "no schema version".into(),
        |v| format!("schema version {v}"),
    );
    DatabaseError::Template(format!(
        "{subject} holds {held}, but this checkout pins {pinned}"
    ))
}

/// Run `initialize` on the staging database, again after each lock timeout until `deadline`.
/// Every other error ends the build at once.
fn initialize_staging(
    url: &str,
    deadline: Duration,
    mut initialize: impl FnMut(&str) -> anyhow::Result<()>,
) -> Result<(), DatabaseError> {
    let started = Instant::now();
    let mut tries = 0_u32;
    loop {
        tries += 1;
        let Err(error) = initialize(url) else {
            return Ok(());
        };
        if !is_lock_timeout(&error) {
            return Err(DatabaseError::Template(format!("{error:#}")));
        }
        if started.elapsed() >= deadline {
            return Err(DatabaseError::Template(format!(
                "no lock within {:?}, tries: {tries}, last error: {error:#}",
                started.elapsed()
            )));
        }
    }
}

/// Whether `error` is a lock timeout. The SQLSTATE decides; only an error without one, such as
/// the output of `gdaemon schema apply`, is judged by its text.
fn is_lock_timeout(error: &anyhow::Error) -> bool {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<DbError>())
        .map_or_else(
            || format!("{error:#}").contains("lock timeout"),
            |cause| cause.code() == &SqlState::LOCK_NOT_AVAILABLE,
        )
}

/// Return the oid of a published `template` other than `stale`, building and publishing one when
/// there is none. The replacement is ready before the stale template is touched, and both renames
/// are one transaction, so a concurrent clone always finds the name. The template's advisory lock
/// is held for the whole build, so other starts on the same template wait for it.
fn ensure_template(
    guard: &HubGuard,
    template: &str,
    pinned: Option<i64>,
    stale: Option<u32>,
    deadline: Duration,
    initialize: &mut Option<impl FnMut(&str) -> anyhow::Result<()> + Send + 'static>,
) -> Result<u32, DatabaseError> {
    let admin_url = hub_guard::maintenance_url(&guard.base);
    hub_guard::check_maintenance_url(&admin_url)?;
    let guard = guard.clone();
    block_on(async move {
        let client = connect(&admin_url, "connect for test database template").await?;
        if let Some(oid) = template_oid(&client, template).await?
            && Some(oid) != stale
        {
            return Ok(oid);
        }
        client
            .query_one(
                "SELECT pg_advisory_lock(hashtextextended($1, 0))",
                &[&template],
            )
            .await
            .map_err(|error| postgres("lock test database template", &error))?;
        if let Some(oid) = template_oid(&client, template).await?
            && Some(oid) != stale
        {
            return Ok(oid);
        }

        let initialize = initialize.take().ok_or_else(|| {
            DatabaseError::Template(format!("{template} changed after this start built it"))
        })?;
        let subject = format!("the database built for {template}");
        // Until publication, failures and crashes use the ordinary run database cleanup.
        let mut staging = tokio::task::spawn_blocking(move || {
            let staging = start_run_database(&guard)?;
            initialize_staging(staging.url(), deadline, initialize)?;
            if let Some(pinned) = pinned {
                let held = schema_version(staging.url())?;
                if held != Some(pinned) {
                    return Err(version_mismatch(&subject, held, pinned));
                }
            }
            Ok::<_, DatabaseError>(staging)
        })
        .await
        .map_err(|error| DatabaseError::Template(error.to_string()))??;
        let staging_name = staging
            .name()
            .ok_or_else(|| DatabaseError::Template("staging database has no name".into()))?;
        let current = template_oid(&client, template).await?;
        if let Some(oid) = current
            && Some(oid) != stale
        {
            return Ok(oid);
        }
        let mut publish = String::new();
        let mut retired = None;
        if current.is_some() {
            // Under a harness name, a crash before the drop leaves it to the dead-pid sweep.
            let name = hub_guard::harness_database_name(std::process::id(), &new_run_suffix())?;
            publish = format!("ALTER DATABASE \"{template}\" RENAME TO \"{name}\"; ");
            retired = Some(name);
        }
        publish.push_str(&format!(
            "ALTER DATABASE \"{staging_name}\" WITH ALLOW_CONNECTIONS false; \
             ALTER DATABASE \"{staging_name}\" RENAME TO \"{template}\""
        ));
        // One batch is one implicit transaction.
        client
            .batch_execute(&publish)
            .await
            .map_err(|error| postgres("publish test database template", &error))?;
        staging.dropped = true;
        if let Some(name) = retired {
            client
                .batch_execute(&format!("DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)"))
                .await
                .map_err(|error| postgres("DROP DATABASE of a stale template", &error))?;
        }
        template_oid(&client, template)
            .await?
            .ok_or_else(|| DatabaseError::Template(format!("{template} is missing")))
    })
}

/// The oid of the published template, which refuses connections.
async fn template_oid(client: &Client, name: &str) -> Result<Option<u32>, DatabaseError> {
    let row = client
        .query_opt(
            "SELECT oid FROM pg_database WHERE datname = $1 AND NOT datallowconn",
            &[&name],
        )
        .await
        .map_err(|error| postgres("check test database template", &error))?;
    Ok(row.map(|row| row.get(0)))
}

enum RunDatabaseSource<'a> {
    SearchExtension,
    ExtensionFree,
    MigratedTemplate(&'a str),
}

fn start_run_database_from(
    guard: &HubGuard,
    pid: u32,
    run_suffix: &str,
    source: RunDatabaseSource<'_>,
) -> Result<RunDatabase, DatabaseError> {
    if guard.mode == GuardMode::Rehearsal {
        return Ok(RunDatabase {
            name: None,
            url: guard.base.clone(),
            admin_url: None,
            dropped: false,
        });
    }
    let name = hub_guard::harness_database_name(pid, run_suffix)?;
    let admin = hub_guard::maintenance_url(&guard.base);
    sweep_dead_pid(&admin)?;
    if matches!(source, RunDatabaseSource::SearchExtension) {
        // A raw run database is migrated by its caller; a template clone already was.
        ensure_migration_roles(&admin)?;
    }
    let url = hub_guard::derive_run_url(guard, &name, None)?;
    hub_guard::check_derived_url(&url, &name, None)?;
    let template = match source {
        RunDatabaseSource::SearchExtension => None,
        RunDatabaseSource::ExtensionFree => Some("template0"),
        RunDatabaseSource::MigratedTemplate(template) => Some(template),
    };
    create_database_from(&admin, &name, template)?;
    let setup = match source {
        RunDatabaseSource::SearchExtension => install_search_extension(&url),
        RunDatabaseSource::ExtensionFree => Ok(()),
        RunDatabaseSource::MigratedTemplate(template) => {
            restore_template_acl(&admin, template, &name)
        }
    };
    let run = RunDatabase {
        name: Some(name),
        url,
        admin_url: Some(admin),
        dropped: false,
    };
    if let Err(error) = setup {
        // Drop the unusable clone or raw database and report the setup failure.
        let _ = run.teardown();
        return Err(error);
    }
    Ok(run)
}

fn restore_template_acl(admin: &str, template: &str, clone: &str) -> Result<(), DatabaseError> {
    block_on(async {
        let client = connect(admin, "connect to restore test database ACL").await?;
        let row = client
            .query_one(
                include_str!("template_database_acl.sql"),
                &[&template, &clone],
            )
            .await
            .map_err(|error| postgres("read test database template ACL", &error))?;
        let commands: &str = row.get(0);
        if !commands.is_empty() {
            client
                .batch_execute(commands)
                .await
                .map_err(|error| postgres("restore test database ACL", &error))?;
        }
        Ok(())
    })
}

/// A fresh run suffix: 12 lowercase hex digits (48 random bits).
pub fn new_run_suffix() -> String {
    format!("{:012x}", rand::random::<u64>() & 0xffff_ffff_ffff)
}

/// CREATE DATABASE for a harness-named database on the maintenance connection.
pub fn create_database(admin_url: &str, name: &str) -> Result<(), DatabaseError> {
    create_database_from(admin_url, name, None)
}

fn create_database_from(
    admin_url: &str,
    name: &str,
    template: Option<&str>,
) -> Result<(), DatabaseError> {
    hub_guard::check_maintenance_url(admin_url)?;
    require_harness_name(name)?;
    let mut statement = format!("CREATE DATABASE \"{name}\"");
    if let Some(template) = template {
        statement.push_str(&format!(" TEMPLATE \"{template}\""));
    }
    block_on(async {
        let client = connect(admin_url, "connect for CREATE DATABASE").await?;
        client
            .batch_execute(&statement)
            .await
            .map_err(|error| postgres("CREATE DATABASE", &error))
    })
}

/// DROP DATABASE IF EXISTS ... WITH (FORCE) on the maintenance connection, then reap the
/// principal roles that dropped test databases left behind.
pub fn drop_database(admin_url: &str, name: &str) -> Result<(), DatabaseError> {
    hub_guard::check_maintenance_url(admin_url)?;
    require_harness_name(name)?;
    block_on(async {
        let client = connect(admin_url, "connect for DROP DATABASE").await?;
        client
            .batch_execute(&format!("DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)"))
            .await
            .map_err(|error| postgres("DROP DATABASE", &error))?;
        reap_roles(&client).await?;
        Ok(())
    })
}

/// The auth schema's managed principal role names (baseline.sql's managed-role pattern).
const MANAGED_ROLE_PATTERN: &str = "^(gobby_agent_[0-9a-f]{32}|gobby_ix_([0-9a-f]{16}|[A-Za-z0-9]{1,8}_[0-9a-f]{8}_[0-9a-f]{8})|gobby_mnt_[0-9a-f]{32})_[1-9][0-9]*$";

/// Databases the test harnesses create and drop on the test hub: this crate's run databases,
/// the Python fixtures' test databases and gcore's schema scratch databases.
const TEST_DATABASE_PATTERN: &str = "^(gobby_harness_|gobby_test_|gcore_schema_unit_)";

/// Drop every managed principal role whose owner marker names a test database that no longer
/// exists; return the names dropped.
///
/// The auth schema marks each role it issues with `COMMENT ON ROLE ... IS '<database>:<schema>'`
/// and only that database's sweeps reclaim it, so a dropped test database strands its roles.
/// Unmarked roles, roles of live databases and roles of non-test databases are kept.
pub fn reap_orphaned_principal_roles(admin_url: &str) -> Result<Vec<String>, DatabaseError> {
    hub_guard::check_maintenance_url(admin_url)?;
    block_on(async {
        let client = connect(admin_url, "connect for the role reap").await?;
        reap_roles(&client).await
    })
}

async fn reap_roles(client: &Client) -> Result<Vec<String>, DatabaseError> {
    let rows = client
        .query(
            "SELECT r.rolname FROM pg_roles r \
             CROSS JOIN LATERAL (SELECT substring(shobj_description(r.oid, 'pg_authid') \
                 FROM '^([^:]+):') AS owner) marker \
             WHERE r.rolname ~ $1 AND marker.owner ~ $2 \
             AND NOT EXISTS (SELECT 1 FROM pg_database d WHERE d.datname = marker.owner)",
            &[&MANAGED_ROLE_PATTERN, &TEST_DATABASE_PATTERN],
        )
        .await
        .map_err(|error| postgres("list orphaned principal roles", &error))?;
    let mut dropped = Vec::new();
    for row in rows {
        let name: String = row.get(0);
        let Err(error) = client
            .batch_execute(&format!("DROP ROLE IF EXISTS \"{name}\""))
            .await
        else {
            dropped.push(name);
            continue;
        };
        // Concurrent harness runs reap the same hub, and a drop that races another session's
        // drop of the same role fails even with IF EXISTS. Only a role that is gone now was
        // taken by the other session; any other failure stands.
        if role_exists(client, &name).await? {
            return Err(postgres("DROP ROLE of a dropped test database", &error));
        }
    }
    Ok(dropped)
}

async fn role_exists(client: &Client, name: &str) -> Result<bool, DatabaseError> {
    client
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = $1)",
            &[&name],
        )
        .await
        .map(|row| row.get(0))
        .map_err(|error| postgres("check a principal role after a failed drop", &error))
}

/// Whether a database named `name` exists on the hub.
pub fn database_exists(admin_url: &str, name: &str) -> Result<bool, DatabaseError> {
    hub_guard::check_maintenance_url(admin_url)?;
    block_on(async {
        let client = connect(admin_url, "connect for the existence query").await?;
        client
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_database WHERE datname = $1)",
                &[&name],
            )
            .await
            .map(|row| row.get::<_, bool>(0))
            .map_err(|error| postgres("existence query", &error))
    })
}

/// Drop every harness database whose pid is dead, then reap the principal roles that dropped
/// test databases left behind; return the database names dropped.
///
/// A database of a live pid is kept, and so is one whose pid cannot be signalled for another
/// reason than "no such process" (EPERM counts as alive).
pub fn sweep_dead_pid(admin_url: &str) -> Result<Vec<String>, DatabaseError> {
    hub_guard::check_maintenance_url(admin_url)?;
    block_on(async {
        let client = connect(admin_url, "connect for the sweep").await?;
        let rows = client
            .query("SELECT datname FROM pg_database", &[])
            .await
            .map_err(|error| postgres("list databases", &error))?;
        let mut dropped = Vec::new();
        for row in rows {
            let name: String = row.get(0);
            let Some(pid) = hub_guard::run_database_pid(&name, HARNESS_DATABASE_PREFIX) else {
                continue;
            };
            if process_alive(pid) {
                continue;
            }
            client
                .batch_execute(&format!("DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)"))
                .await
                .map_err(|error| postgres("DROP DATABASE of a dead run", &error))?;
            dropped.push(name);
        }
        reap_roles(&client).await?;
        Ok(dropped)
    })
}

fn require_harness_name(name: &str) -> Result<(), DatabaseError> {
    match hub_guard::run_database_pid(name, HARNESS_DATABASE_PREFIX) {
        Some(_) => Ok(()),
        None => Err(DatabaseError::Guard(HubGuardError {
            rule: "ARG",
            detail: "the database name must match the harness pattern".to_owned(),
        })),
    }
}

/// `kill(pid, 0)`: ESRCH means the process is gone; any other outcome means it may be alive.
/// Whether the process exists. A pid that cannot be checked counts as alive, so a database is
/// swept only when its owner is proven dead (never on an unknown answer).
#[cfg(unix)]
pub(crate) fn process_alive(pid: u32) -> bool {
    let Ok(raw) = i32::try_from(pid) else {
        return true;
    };
    !matches!(
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(raw), None),
        Err(nix::errno::Errno::ESRCH)
    )
}

/// Windows: tasklist filtered to this pid prints the pid as a field when the process exists. A
/// tasklist that cannot run, or exits with an error, counts as alive: an unknown answer never
/// proves a death.
#[cfg(windows)]
pub(crate) fn process_alive(pid: u32) -> bool {
    let Ok(output) = std::process::Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH"])
        .output()
    else {
        return true;
    };
    if !output.status.success() {
        return true;
    }
    let wanted = pid.to_string();
    String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .any(|field| field == wanted)
}

/// Serializes pre-creation of migration roles across every fixture on the hub. Advisory locks are
/// database-local, so every fixture takes it on the one maintenance database.
const MIGRATION_ROLES_LOCK: &str = "gobby-test-support:migration-roles:v1";

/// Pre-create the cluster-wide roles that schema migrations create with a check-then-create, with
/// the membership they grant, before any raw run database is migrated. Roles belong to the
/// cluster, and the schema runner locks `pg_authid` only for the baseline, so parallel fixtures
/// migrating fresh run databases on a fresh hub otherwise race: the loser fails with a unique
/// violation on `pg_authid_rolname_index`. Production migrates one hub once and never races.
///
/// Keep in step with migration 482 (`gobby_query_readonly NOLOGIN NOINHERIT`, granted to
/// `gobby_daemon_runtime`). The baseline creates `gobby_daemon_runtime` only when it is missing and
/// then sets its attributes, so creating it bare here is safe.
fn ensure_migration_roles(admin_url: &str) -> Result<(), DatabaseError> {
    const READY: &str = "SELECT pg_has_role('gobby_daemon_runtime', 'gobby_query_readonly', 'MEMBER') \
         FROM pg_roles WHERE rolname = 'gobby_query_readonly'";
    block_on(async {
        let mut client = connect(admin_url, "connect to pre-create migration roles").await?;
        let ready = |rows: Vec<tokio_postgres::Row>| rows.first().is_some_and(|row| row.get(0));
        let rows = client
            .query(READY, &[])
            .await
            .map_err(|error| postgres("check migration roles", &error))?;
        if ready(rows) {
            return Ok(());
        }
        let transaction = client
            .transaction()
            .await
            .map_err(|error| postgres("begin migration role setup", &error))?;
        transaction
            .query_one(
                "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
                &[&MIGRATION_ROLES_LOCK],
            )
            .await
            .map_err(|error| postgres("lock migration role setup", &error))?;
        transaction
            .batch_execute(
                "DO $roles$
                 BEGIN
                     IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'gobby_daemon_runtime') THEN
                         CREATE ROLE gobby_daemon_runtime;
                     END IF;
                     IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'gobby_query_readonly') THEN
                         CREATE ROLE gobby_query_readonly NOLOGIN NOINHERIT;
                     END IF;
                     IF NOT pg_has_role('gobby_daemon_runtime', 'gobby_query_readonly', 'MEMBER') THEN
                         GRANT gobby_query_readonly TO gobby_daemon_runtime;
                     END IF;
                 END
                 $roles$",
            )
            .await
            .map_err(|error| postgres("pre-create migration roles", &error))?;
        transaction
            .commit()
            .await
            .map_err(|error| postgres("commit migration role setup", &error))
    })
}

fn install_search_extension(run_url: &str) -> Result<(), DatabaseError> {
    block_on(async {
        let client = connect(run_url, "connect to the run database").await?;
        client
            .batch_execute("CREATE EXTENSION pg_search")
            .await
            .map_err(|error| postgres("CREATE EXTENSION pg_search", &error))
    })
}

/// Run one blocking database operation on a fresh current-thread runtime that lives on a scoped
/// worker thread. The caller may be inside a tokio runtime (an async test, or gdaemon's async
/// harness), where building and blocking on a second runtime would panic, and a `Drop` may run
/// while a panic unwinds, where a panic would abort. A worker panic is reported, not propagated.
fn block_on<T: Send>(
    future: impl Future<Output = Result<T, DatabaseError>> + Send,
) -> Result<T, DatabaseError> {
    std::thread::scope(|scope| {
        scope
            .spawn(move || -> Result<T, DatabaseError> {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| DatabaseError::Runtime(error.to_string()))?;
                runtime.block_on(future)
            })
            .join()
            .unwrap_or_else(|_| {
                Err(DatabaseError::Runtime(
                    "the database worker thread panicked".to_owned(),
                ))
            })
    })
}

async fn connect(url: &str, context: &str) -> Result<Client, DatabaseError> {
    let (client, connection) = tokio_postgres::connect(url, NoTls)
        .await
        .map_err(|error| postgres(context, &error))?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    Ok(client)
}

/// The server's SQLSTATE and message when Postgres refused the statement; the client error's
/// own text otherwise (its display of a server error is only "db error").
fn postgres(context: &str, error: &tokio_postgres::Error) -> DatabaseError {
    let message = match error.as_db_error() {
        Some(db) => format!("{db} (SQLSTATE {})", db.code().code()),
        None => error.to_string(),
    };
    DatabaseError::Postgres {
        context: context.to_owned(),
        message,
    }
}
