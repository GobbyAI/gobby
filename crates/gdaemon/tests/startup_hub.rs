//! The hub step against the isolated test hub: each test builds its schema state on its own run
//! database and runs `connect_with_retry` over the production connector.
//!
//! The tests are plain `#[test]`s: the blocking client the step returns owns a runtime of its
//! own, so it is built, used and dropped outside the runtime that drives the loop.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Result};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::schema::{
    BASELINE_CHECKSUM, BASELINE_SQL, BASELINE_VERSION, SchemaIdentityContract, SchemaRunner,
    split_sql_statements,
};
use gobby_daemon::startup::hub::{
    ConnectError, HubConnector, HubOutcome, PgHubConnector, STARTUP_RETRY_DELAYS, VERIFY_REFUSED,
    VerifyRefusal, connect_with_retry, verify_database_identity,
};
use gobby_test_support::database::{RunDatabase, start_run_database};
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};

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

fn head() -> i32 {
    SchemaIdentityContract::embedded().latest_version
}

/// The run database applied to the embedded head, as the schema commands apply it.
fn applied_to_head(run: &RunDatabase) -> Result<()> {
    let mut client = connect_readwrite_without_grant(run.url())?;
    SchemaRunner::new(&mut client, "public")?.apply()?;
    Ok(())
}

/// The run database holding the baseline only, so every migration is pending. The statements and
/// the receipt are the runner's own baseline step for a fresh lineage, under the same catalog lock.
fn baseline_only(run: &RunDatabase) -> Result<()> {
    let mut client = connect_readwrite_without_grant(run.url())?;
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
    Ok(())
}

/// One `schema_migrations` row: version, filename, checksum and applied_at as text.
type Receipt = (i32, Option<String>, Option<String>, String);

/// Every receipt row, in order.
fn receipts(run: &RunDatabase) -> Result<Vec<Receipt>> {
    let mut client = connect_readwrite_without_grant(run.url())?;
    Ok(client
        .query(
            "SELECT version, filename, checksum, applied_at::text FROM schema_migrations \
             ORDER BY version, filename",
            &[],
        )?
        .into_iter()
        .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3)))
        .collect())
}

fn current_version(run: &RunDatabase) -> Result<i32> {
    let mut client = connect_readwrite_without_grant(run.url())?;
    Ok(SchemaRunner::new(&mut client, "public")?.current_version()?)
}

fn execute(run: &RunDatabase, statement: &str, version: i32) -> Result<()> {
    let mut client = connect_readwrite_without_grant(run.url())?;
    let changed = client.execute(statement, &[&version])?;
    anyhow::ensure!(changed == 1, "{statement} changed {changed} rows");
    Ok(())
}

/// The production connector, counting its attempts.
struct Counting {
    inner: PgHubConnector,
    attempts: AtomicUsize,
}

impl HubConnector for Counting {
    type Client = postgres::Client;

    fn connect_and_apply(&self) -> Result<Self::Client, ConnectError> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        self.inner.connect_and_apply()
    }
}

/// Runs the hub step's loop over the production connector; returns its outcome and attempts.
fn hub_step(run: &RunDatabase) -> (HubOutcome<postgres::Client>, usize) {
    hub_step_at(run.url())
}

/// [`hub_step`] at any URL.
fn hub_step_at(url: &str) -> (HubOutcome<postgres::Client>, usize) {
    let connector = Arc::new(Counting {
        inner: PgHubConnector::new(url.to_owned()),
        attempts: AtomicUsize::new(0),
    });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build a runtime");
    let outcome = runtime.block_on(connect_with_retry(connector.clone(), &STARTUP_RETRY_DELAYS));
    (outcome, connector.attempts.load(Ordering::SeqCst))
}

fn expect_ready(outcome: HubOutcome<postgres::Client>) -> postgres::Client {
    match outcome {
        HubOutcome::Ready(client) => client,
        HubOutcome::Refused(refusal) => panic!("expected Ready, got Refused({})", refusal.detail()),
        HubOutcome::Exit(error) => panic!("expected Ready, got Exit({error:#})"),
    }
}

fn expect_refused(outcome: HubOutcome<postgres::Client>) -> VerifyRefusal {
    match outcome {
        HubOutcome::Refused(refusal) => refusal,
        HubOutcome::Ready(_) => panic!("expected Refused, got Ready"),
        HubOutcome::Exit(error) => panic!("expected Refused, got Exit({error:#})"),
    }
}

fn expect_identity_refusal(run: &RunDatabase) -> Result<VerifyRefusal> {
    let mut client = connect_readwrite_without_grant(run.url())?;
    let error = verify_database_identity(&mut SchemaRunner::new(&mut client, "public")?, false)
        .expect_err("verify refuses this schema");
    error
        .downcast_ref::<VerifyRefusal>()
        .cloned()
        .with_context(|| format!("expected a VerifyRefusal, got {error:#}"))
}

/// Python's admission line for a connect the server refuses (runner_init/helpers.py:95-100):
/// psycopg's connect raises `OperationalError` whatever the SQLSTATE.
const CONNECT_REFUSED: &str = "PostgreSQL hub admission failed (OperationalError); credentials \
     were not modified. If a password rotation was interrupted, resume it with \
     `gobby datastores rotate-password postgres`.";

/// `url` with its password replaced by one the test hub refuses.
fn with_wrong_password(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let (userinfo, host) = rest.split_once('@')?;
    let user = userinfo.split(':').next()?;
    Some(format!(
        "{scheme}://{user}:not-the-hub-password-5c1e@{host}"
    ))
}

/// The hub step at `url` makes one attempt, so it sleeps no retry delay, and exits with
/// [`CONNECT_REFUSED`].
fn expect_refused_at_once(url: &str) {
    let (outcome, attempts) = hub_step_at(url);

    assert_eq!(attempts, 1, "a refused connect is never retried");
    match outcome {
        HubOutcome::Exit(error) => assert_eq!(error.to_string(), CONNECT_REFUSED),
        HubOutcome::Refused(refusal) => panic!("expected Exit, got Refused({})", refusal.detail()),
        HubOutcome::Ready(_) => panic!("expected Exit, got Ready"),
    }
}

#[test]
fn a_missing_database_fails_at_once_with_pythons_admission_line() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    if run.name().is_none() {
        eprintln!("skipped: a rehearsal run database is never dropped");
        return Ok(());
    }
    let url = run.url().to_owned();
    run.teardown()?;

    expect_refused_at_once(&url);
    Ok(())
}

#[test]
fn a_wrong_password_fails_at_once_with_pythons_admission_line() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    let url = with_wrong_password(run.url()).context("the run URL names a user and a host")?;

    expect_refused_at_once(&url);
    Ok(())
}

/// The no-grant connect every setup, assertion and teardown here uses returns the hub's SQLSTATE
/// 28P01 refusal as it is. gobby-core's grant-aware connect answers a 28P01 by rehandshaking a
/// grant with the running daemon, and every way out of that path is either a connected client or
/// an error carrying a `grant rehandshake` context (`connect_after_grant_rehandshake` in gcore's
/// postgres module). So an error that holds the 28P01 and no such context made no grant call. The
/// grant-aware connect is not run here: under a project root it would reach the running daemon.
#[test]
fn a_no_grant_connect_with_a_wrong_password_returns_the_refusal_and_makes_no_grant_call()
-> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    let url = with_wrong_password(run.url()).context("the run URL names a user and a host")?;

    let error = match connect_readwrite_without_grant(&url) {
        Ok(_) => panic!("the test hub accepted a wrong password"),
        Err(error) => error,
    };

    let refused = error
        .chain()
        .find_map(|source| source.downcast_ref::<postgres::Error>())
        .with_context(|| format!("expected a driver error, got {error:#}"))?;
    assert_eq!(
        refused.code(),
        Some(&postgres::error::SqlState::INVALID_PASSWORD),
        "the hub refuses the login with SQLSTATE 28P01: {refused}"
    );
    let rendered = format!("{error:#}");
    assert!(
        !rendered.contains("grant rehandshake"),
        "a no-grant connect never enters the grant path: {rendered}"
    );
    Ok(())
}

/// A login role on the test hub that the server refuses with SQLSTATE 53300 at connect time,
/// dropped when the test ends.
struct RoleAtConnectionLimit {
    owner_url: String,
    role: String,
}

impl RoleAtConnectionLimit {
    fn create(owner_url: &str) -> Result<Self> {
        let role = format!("gobby_hub_limit_{}", uuid::Uuid::new_v4().simple());
        let mut owner = connect_readwrite_without_grant(owner_url)?;
        owner.batch_execute(&format!(
            "CREATE ROLE {role} LOGIN PASSWORD 'limit-pass-6b3f' CONNECTION LIMIT 0"
        ))?;
        Ok(Self {
            owner_url: owner_url.to_owned(),
            role,
        })
    }

    /// `run_url` with this role's login in place of its userinfo.
    fn url(&self, run_url: &str) -> Option<String> {
        let (scheme, rest) = run_url.split_once("://")?;
        let (_, host) = rest.split_once('@')?;
        Some(format!("{scheme}://{}:limit-pass-6b3f@{host}", self.role))
    }
}

impl Drop for RoleAtConnectionLimit {
    fn drop(&mut self) {
        let dropped = connect_readwrite_without_grant(&self.owner_url)
            .and_then(|mut owner| Ok(owner.batch_execute(&format!("DROP ROLE {}", self.role))?));
        if let Err(error) = dropped {
            eprintln!("could not drop test role {}: {error:#}", self.role);
        }
    }
}

/// Psycopg's connect raises `OperationalError` for a connection-limit refusal too (checked on the
/// test hub), so Python's plain login logs its admission line and exits.
#[test]
fn a_connection_limit_refusal_fails_at_once_with_pythons_admission_line() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    let role = RoleAtConnectionLimit::create(run.url())?;
    let url = role.url(run.url()).context("the run URL names a host")?;
    let refused = match url.parse::<postgres::Config>()?.connect(postgres::NoTls) {
        Ok(_) => panic!("a role at its connection limit logged in"),
        Err(error) => error,
    };
    assert_eq!(
        refused.code(),
        Some(&postgres::error::SqlState::TOO_MANY_CONNECTIONS),
        "the server refuses the login with SQLSTATE 53300: {refused}"
    );

    expect_refused_at_once(&url);
    Ok(())
}

#[test]
fn empty_hub_is_applied_and_verified() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    assert_eq!(current_version(&run)?, 0, "the run database starts empty");

    let (outcome, _) = hub_step(&run);
    let mut client = expect_ready(outcome);

    assert_eq!(
        SchemaRunner::new(&mut client, "public")?.current_version()?,
        head()
    );
    Ok(())
}

#[test]
fn pending_migration_is_applied_then_verified() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    baseline_only(&run)?;
    assert_eq!(current_version(&run)?, BASELINE_VERSION);
    assert!(BASELINE_VERSION < head(), "a migration is pending");

    let (outcome, _) = hub_step(&run);
    let mut client = expect_ready(outcome);

    let mut runner = SchemaRunner::new(&mut client, "public")?;
    assert_eq!(runner.current_version()?, head());
    runner.verify().context("the applied hub verifies")?;
    Ok(())
}

#[test]
fn hub_ahead_by_destructive_receipt_is_refused_with_its_text() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    applied_to_head(&run)?;
    let ahead = head() + 1;
    {
        let mut client = connect_readwrite_without_grant(run.url())?;
        client.execute(
            "INSERT INTO schema_migrations(version, filename, checksum, applied_at) \
             VALUES ($1, $2, 'fixture', NOW())",
            &[&ahead, &format!("{ahead}_fixture_destructive.sql")],
        )?;
    }
    let before = receipts(&run)?;

    let (outcome, _) = hub_step(&run);
    let refusal = expect_refused(outcome);

    assert_eq!(
        refusal.detail(),
        format!(
            "binary-embedded schema identity v{} does not match database schema v{ahead}",
            head()
        )
    );
    assert_eq!(refusal.public_reason(), VERIFY_REFUSED);
    assert_eq!(refusal.to_string(), VERIFY_REFUSED);
    assert_eq!(receipts(&run)?, before, "apply never ran");
    Ok(())
}

#[test]
fn verify_drift_at_head_is_refused_with_the_fixed_reason() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    applied_to_head(&run)?;
    execute(
        &run,
        "UPDATE schema_migrations SET checksum = 'drifted' WHERE version = $1",
        head(),
    )?;

    let (outcome, _) = hub_step(&run);
    let refusal = expect_refused(outcome);

    let prefix = format!(
        "binary-embedded schema identity v{0} does not match database schema v{0}: ",
        head()
    );
    assert!(
        refusal.detail().starts_with(&prefix),
        "{}",
        refusal.detail()
    );
    assert!(
        refusal.detail().contains("schema receipt drift"),
        "{}",
        refusal.detail()
    );
    assert_eq!(refusal.public_reason(), VERIFY_REFUSED);
    assert_eq!(refusal.to_string(), VERIFY_REFUSED);
    Ok(())
}

#[test]
fn apply_time_error_on_a_pending_hub_exits() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    applied_to_head(&run)?;
    execute(
        &run,
        "DELETE FROM schema_migrations WHERE version = $1",
        head(),
    )?;
    let lower = BASELINE_VERSION + 1;
    execute(
        &run,
        "UPDATE schema_migrations SET checksum = 'drifted' WHERE version = $1",
        lower,
    )?;
    assert_eq!(
        current_version(&run)?,
        head() - 1,
        "the ahead check is skipped"
    );

    let (outcome, attempts) = hub_step(&run);

    assert_eq!(attempts, 1, "an apply-time error is never retried");
    match outcome {
        HubOutcome::Exit(error) => assert!(
            format!("{error:#}").contains(&format!("receipt mismatch for schema asset v{lower}")),
            "{error:#}"
        ),
        HubOutcome::Refused(refusal) => {
            panic!(
                "an apply-time error is never a refusal: {}",
                refusal.detail()
            )
        }
        HubOutcome::Ready(_) => panic!("expected Exit, got Ready"),
    }
    Ok(())
}

#[test]
fn verify_details_keep_todays_texts() -> Result<()> {
    let Some(behind) = run_database() else {
        return Ok(());
    };
    applied_to_head(&behind)?;
    execute(
        &behind,
        "DELETE FROM schema_migrations WHERE version = $1",
        head(),
    )?;
    assert_eq!(
        expect_identity_refusal(&behind)?.detail(),
        format!(
            "binary-embedded schema identity v{} does not match database schema v{}",
            head(),
            head() - 1
        )
    );

    let Some(drifted) = run_database() else {
        return Ok(());
    };
    applied_to_head(&drifted)?;
    execute(
        &drifted,
        "UPDATE schema_migrations SET checksum = 'drifted' WHERE version = $1",
        head(),
    )?;
    let prefix = format!(
        "binary-embedded schema identity v{0} does not match database schema v{0}: \
         schema verification failed: schema receipt drift: ",
        head()
    );
    let refusal = expect_identity_refusal(&drifted)?;
    assert!(
        refusal.detail().starts_with(&prefix),
        "{}",
        refusal.detail()
    );
    Ok(())
}
