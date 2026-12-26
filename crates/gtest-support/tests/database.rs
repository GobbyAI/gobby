//! Per-run database lifecycle on the test hub. Tests that touch the hub
//! skip with a printed line when DATABASE_URL is unset; the sweep refusals need no hub.

use std::future::Future;
use std::io::ErrorKind;
use std::net::TcpListener;
use std::panic::AssertUnwindSafe;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use tokio_postgres::NoTls;

use gobby_test_support::database::{
    DatabaseError, create_database, database_exists, drop_database, new_run_suffix,
    reap_orphaned_principal_roles, start_migrated_run_database, start_migrated_run_database_within,
    start_run_database, sweep_dead_pid,
};
use gobby_test_support::hub_guard::{
    DbUrlError, GuardMode, HARNESS_DATABASE_PREFIX, HubGuard, SHARED_PORTS, check_test_hub,
    database_url_for_tests, derive_run_url, harness_database_name, maintenance_url,
    run_database_pid,
};

use super::guard::materialize_profile;

/// The hub URL, or `None` after printing why the test is skipped.
fn test_hub_url() -> Option<String> {
    match database_url_for_tests() {
        Ok(url) => Some(url),
        Err(DbUrlError::Unset) => {
            println!("skipping: DATABASE_URL is unset, so the test hub is not available");
            None
        }
        Err(DbUrlError::Refused(error)) => panic!("DATABASE_URL is refused: {error}"),
    }
}

fn strict_guard(url: &str) -> HubGuard {
    check_test_hub(Some(url), &|_| None, None).expect("the test hub passes the strict guard")
}

/// Run a query future on a scoped worker thread, so the helper works inside an async test too.
fn block_on<T: Send>(future: impl Future<Output = T> + Send) -> T {
    std::thread::scope(|scope| {
        scope
            .spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("tokio runtime")
                    .block_on(future)
            })
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}

/// One boolean from a query on the hub, over a connection that lives for the query.
fn scalar_bool(url: &str, query: &str) -> bool {
    block_on(async {
        let (client, connection) = tokio_postgres::connect(url, NoTls)
            .await
            .expect("connect to the test hub");
        tokio::spawn(connection);
        client
            .query_one(query, &[])
            .await
            .expect("query the test hub")
            .get::<_, bool>(0)
    })
}

fn extension_installed(run_url: &str) -> bool {
    scalar_bool(
        run_url,
        "SELECT EXISTS (SELECT 1 FROM pg_extension WHERE extname = 'pg_search')",
    )
}

fn session_open_on(admin: &str, name: &str) -> bool {
    scalar_bool(
        admin,
        &format!("SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE datname = '{name}')"),
    )
}

/// Hold a session on the database with a long query; it ends when the database is dropped.
fn hold_session_open(run_url: String) {
    block_on(async move {
        let (client, connection) = tokio_postgres::connect(&run_url, NoTls)
            .await
            .expect("holder connects");
        tokio::spawn(connection);
        let _ = client.batch_execute("SELECT pg_sleep(60)").await;
    });
}

fn wait_until(mut condition: impl FnMut() -> bool, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while !condition() {
        assert!(Instant::now() < deadline, "condition not reached in time");
        thread::sleep(Duration::from_millis(50));
    }
}

/// The pid of a child that has exited and been reaped, so it is dead.
fn dead_pid() -> u32 {
    // This test binary, asked for its help text, exits at once on every platform.
    let mut child = Command::new(std::env::current_exe().expect("this test binary"))
        .arg("--help")
        .spawn()
        .expect("spawn a child that exits");
    let pid = child.id();
    child.wait().expect("reap the child");
    pid
}

fn rehearsal_spec() -> serde_json::Value {
    serde_json::json!({
        "path": "absolute", "mode": "0600", "gobby_home": "<other>",
        "postgres_host": "127.0.0.1", "postgres_system_identifier": "7000000000000000001",
        "services_postgres_port": 61500, "content": "json",
    })
}

/// The guard rule that refused, or a text naming the other error for the failure message.
fn guard_rule(error: DatabaseError) -> String {
    match error {
        DatabaseError::Guard(refusal) => refusal.rule.to_string(),
        other => format!("not a guard refusal: {other}"),
    }
}

#[test]
fn start_creates_the_run_database_named_for_this_process() {
    let Some(url) = test_hub_url() else {
        return;
    };
    let admin = maintenance_url(&url);
    let guard = strict_guard(&url);
    let run = start_run_database(&guard).expect("start a run");
    let name = run.name().expect("an owned run has a name").to_owned();
    assert_eq!(
        run_database_pid(&name, HARNESS_DATABASE_PREFIX),
        Some(std::process::id())
    );
    assert_eq!(
        run.url(),
        derive_run_url(&guard, &name, None).expect("derived url")
    );
    assert!(database_exists(&admin, &name).expect("existence query"));
    assert!(extension_installed(run.url()), "pg_search is installed");
    run.teardown().expect("teardown drops the run database");
    assert!(!database_exists(&admin, &name).expect("existence query"));
}

#[test]
fn teardown_drops_with_force_while_a_session_is_open() {
    let Some(url) = test_hub_url() else {
        return;
    };
    let admin = maintenance_url(&url);
    let guard = strict_guard(&url);
    let run = start_run_database(&guard).expect("start a run");
    let name = run.name().expect("an owned run has a name").to_owned();
    let holder = thread::spawn({
        let run_url = run.url().to_owned();
        move || hold_session_open(run_url)
    });
    wait_until(|| session_open_on(&admin, &name), Duration::from_secs(10));
    run.teardown()
        .expect("DROP ... WITH (FORCE) ends the open session");
    assert!(!database_exists(&admin, &name).expect("existence query"));
    holder.join().expect("the holder thread ends");
}

#[test]
fn sweep_drops_dead_pid_databases_and_keeps_live_ones() {
    let Some(url) = test_hub_url() else {
        return;
    };
    let admin = maintenance_url(&url);
    let dead_name = harness_database_name(dead_pid(), &new_run_suffix()).expect("dead name");
    let live_name =
        harness_database_name(std::process::id(), &new_run_suffix()).expect("live name");
    create_database(&admin, &dead_name).expect("plant the dead-pid database");
    create_database(&admin, &live_name).expect("plant the live-pid database");
    // Other test processes sweep the same hub, so this sweep may find the dead database already
    // gone; the postconditions hold either way.
    let swept = sweep_dead_pid(&admin).expect("sweep the hub");
    assert!(!swept.contains(&live_name), "swept a live pid: {swept:?}");
    assert!(!database_exists(&admin, &dead_name).expect("existence query"));
    assert!(database_exists(&admin, &live_name).expect("existence query"));
    drop_database(&admin, &live_name).expect("clean up the live-pid database");
}

#[test]
fn start_sweeps_a_dead_pid_database_before_creating_its_own() {
    let Some(url) = test_hub_url() else {
        return;
    };
    let admin = maintenance_url(&url);
    let dead_name = harness_database_name(dead_pid(), &new_run_suffix()).expect("dead name");
    create_database(&admin, &dead_name).expect("plant the dead-pid database");
    let run = start_run_database(&strict_guard(&url)).expect("start a run");
    assert!(!database_exists(&admin, &dead_name).expect("existence query"));
    run.teardown().expect("teardown");
}

/// A loopback port that is free and outside the shared ports, bound by this test so that any
/// connection the rehearsal path makes is visible as a pending accept.
fn rehearsal_listener() -> (TcpListener, u16) {
    loop {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
        let port = listener.local_addr().expect("local address").port();
        if !SHARED_PORTS.contains(&port) {
            listener
                .set_nonblocking(true)
                .expect("nonblocking listener");
            return (listener, port);
        }
    }
}

#[test]
fn rehearsal_mode_creates_drops_and_sweeps_nothing() {
    // Rehearsal never touches the hub, so this test needs no hub. The profile's port is a
    // listener this test owns: create, sweep and drop all connect, and a pending accept on the
    // listener would show that a connection was attempted.
    let (listener, port) = rehearsal_listener();
    let rehearsal_url = format!("postgresql://gobby_test:gobby_test@127.0.0.1:{port}/gobby_test");
    let dir = tempfile::tempdir().expect("scratch dir");
    let mut spec = rehearsal_spec();
    spec["services_postgres_port"] = serde_json::json!(port);
    let profile = materialize_profile(&spec, dir.path());
    let guard = check_test_hub(Some(rehearsal_url.as_str()), &|_| None, profile.as_deref())
        .expect("the rehearsal profile is accepted");
    assert_eq!(guard.mode, GuardMode::Rehearsal);
    let run = start_run_database(&guard).expect("rehearsal start");
    assert_eq!(run.name(), None, "rehearsal creates no database");
    assert_eq!(run.url(), rehearsal_url, "rehearsal uses the profile's URL");
    run.teardown().expect("rehearsal teardown drops nothing");
    assert!(
        matches!(listener.accept(), Err(error) if error.kind() == ErrorKind::WouldBlock),
        "rehearsal opened a connection (create, sweep or drop)"
    );
}

#[test]
fn sweep_refuses_a_remote_endpoint_or_another_user_before_connecting() {
    let remote = sweep_dead_pid("postgresql://gobby_test:gobby_test@10.0.0.5:60892/postgres")
        .expect_err("a non-loopback endpoint");
    assert_eq!(guard_rule(remote), "R3");
    let live = sweep_dead_pid("postgresql://gobby:gobby@127.0.0.1:60891/postgres")
        .expect_err("the live hub's user");
    assert_eq!(guard_rule(live), "R3");
}

#[test]
fn create_refuses_names_outside_the_harness_pattern_before_connecting() {
    let refused = create_database(
        "postgresql://gobby_test:gobby_test@127.0.0.1:60892/postgres",
        "gobby",
    )
    .expect_err("a name outside the harness pattern");
    assert_eq!(guard_rule(refused), "ARG");
}

#[test]
fn a_run_dropped_while_unwinding_is_removed_without_aborting() {
    let Some(url) = test_hub_url() else {
        return;
    };
    let admin = maintenance_url(&url);
    let guard = strict_guard(&url);
    let recorded: Mutex<Option<String>> = Mutex::new(None);
    let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| {
        let run = start_run_database(&guard).expect("start a run");
        *recorded.lock().expect("record the name") = run.name().map(str::to_owned);
        panic!("simulated test failure after the run started");
    }));
    assert!(outcome.is_err(), "the closure panicked");
    let name = recorded
        .into_inner()
        .expect("the name lock")
        .expect("the run was named before the panic");
    assert!(
        !database_exists(&admin, &name).expect("existence query"),
        "the drop during unwinding removed the run database"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn start_teardown_and_drop_work_inside_a_tokio_runtime() {
    let Some(url) = test_hub_url() else {
        return;
    };
    let admin = maintenance_url(&url);
    let guard = strict_guard(&url);
    let run = start_run_database(&guard).expect("start a run inside a runtime");
    let name = run.name().expect("an owned run has a name").to_owned();
    assert!(extension_installed(run.url()), "pg_search is installed");
    run.teardown().expect("teardown inside a runtime");
    assert!(!database_exists(&admin, &name).expect("existence query"));

    let dropped = start_run_database(&guard).expect("start a second run");
    let dropped_name = dropped.name().expect("an owned run has a name").to_owned();
    drop(dropped);
    assert!(
        !database_exists(&admin, &dropped_name).expect("existence query"),
        "a run dropped inside a runtime is removed"
    );
}

/// A fresh managed principal role name, in the auth schema's execution-principal form.
fn managed_role_name() -> String {
    format!(
        "gobby_agent_{:016x}{:016x}_1",
        rand::random::<u64>(),
        rand::random::<u64>()
    )
}

/// Roles a test plants on the hub; dropped when the test ends, whatever its outcome.
struct PlantedRoles {
    admin: String,
    names: Vec<String>,
}

impl PlantedRoles {
    fn new(admin: &str) -> Self {
        Self {
            admin: admin.to_owned(),
            names: Vec::new(),
        }
    }

    /// Plant a NOLOGIN role, marked as the auth schema marks the roles it issues when
    /// `owner` names a `<database>:<schema>` marker, and unmarked otherwise.
    fn plant(&mut self, owner: Option<&str>) -> String {
        let name = managed_role_name();
        let mut statement = format!("CREATE ROLE \"{name}\" NOLOGIN;");
        if let Some(owner) = owner {
            statement.push_str(&format!("COMMENT ON ROLE \"{name}\" IS '{owner}';"));
        }
        execute(&self.admin, &statement);
        self.names.push(name.clone());
        name
    }
}

impl Drop for PlantedRoles {
    fn drop(&mut self) {
        let statement: String = self
            .names
            .iter()
            .map(|name| format!("DROP ROLE IF EXISTS \"{name}\";"))
            .collect();
        if !statement.is_empty() {
            execute(&self.admin, &statement);
        }
    }
}

fn execute(url: &str, statement: &str) {
    block_on(async {
        let (client, connection) = tokio_postgres::connect(url, NoTls)
            .await
            .expect("connect to the test hub");
        tokio::spawn(connection);
        client
            .batch_execute(statement)
            .await
            .expect("execute on the test hub");
    });
}

fn role_exists(admin: &str, name: &str) -> bool {
    scalar_bool(
        admin,
        &format!("SELECT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = '{name}')"),
    )
}

#[test]
fn teardown_drops_the_principal_roles_its_database_marked() {
    let Some(url) = test_hub_url() else {
        return;
    };
    let admin = maintenance_url(&url);
    let guard = strict_guard(&url);
    let run = start_run_database(&guard).expect("start a run");
    let other = start_run_database(&guard).expect("start a second, live run");
    let name = run.name().expect("an owned run has a name").to_owned();
    let other_name = other.name().expect("an owned run has a name").to_owned();
    let mut roles = PlantedRoles::new(&admin);
    let issued = roles.plant(Some(&format!("{name}:gobby_agent_auth")));
    let live = roles.plant(Some(&format!("{other_name}:gobby_agent_auth")));
    let unmarked = roles.plant(None);

    run.teardown().expect("teardown drops the run database");

    assert!(
        !role_exists(&admin, &issued),
        "a principal role the dropped database issued outlived it"
    );
    assert!(
        role_exists(&admin, &live),
        "a live database's role was dropped"
    );
    assert!(
        role_exists(&admin, &unmarked),
        "an unmarked role was dropped"
    );
    other.teardown().expect("teardown the second run");
    assert!(
        !role_exists(&admin, &live),
        "the second run's teardown left its role behind"
    );
}

#[test]
fn sweep_reaps_principal_roles_of_a_harness_database_that_is_gone() {
    let Some(url) = test_hub_url() else {
        return;
    };
    let admin = maintenance_url(&url);
    let gone = harness_database_name(dead_pid(), &new_run_suffix()).expect("dead name");
    let live_name =
        harness_database_name(std::process::id(), &new_run_suffix()).expect("live name");
    create_database(&admin, &live_name).expect("plant the live-pid database");
    let mut roles = PlantedRoles::new(&admin);
    let orphan = roles.plant(Some(&format!("{gone}:gobby_agent_auth")));
    let live = roles.plant(Some(&format!("{live_name}:gobby_agent_auth")));
    let foreign = roles.plant(Some("gobby_elsewhere_db:gobby_agent_auth"));
    let unmarked = roles.plant(None);

    sweep_dead_pid(&admin).expect("sweep the hub");

    // Other test processes sweep the same hub, so the orphan may already be gone; the
    // postconditions hold either way.
    assert!(
        !role_exists(&admin, &orphan),
        "a role marked by a dropped harness database survived the sweep"
    );
    assert!(
        role_exists(&admin, &live),
        "a live database's role was dropped"
    );
    assert!(
        role_exists(&admin, &foreign),
        "a role marked by a database outside the harness was dropped"
    );
    assert!(
        role_exists(&admin, &unmarked),
        "an unmarked role was dropped"
    );
    drop_database(&admin, &live_name).expect("clean up the live-pid database");
}

/// Another harness run's reap drops an orphan between this reap's listing and its own DROP
/// ROLE: the competitor's uncommitted DROP ROLE holds the role while this reap waits on it,
/// then commits. The reap must succeed and the role must be gone.
#[test]
fn reap_tolerates_an_orphan_another_session_dropped_first() {
    let Some(url) = test_hub_url() else {
        return;
    };
    let admin = maintenance_url(&url);
    // The role's marker names a live database until the competitor holds its drop, so no
    // reaper on the hub can take the role first.
    let owner = harness_database_name(std::process::id(), &new_run_suffix()).expect("live name");
    create_database(&admin, &owner).expect("plant the marker's database");
    let mut roles = PlantedRoles::new(&admin);
    let orphan = roles.plant(Some(&format!("{owner}:gobby_agent_auth")));

    let (held_tx, held_rx) = mpsc::channel();
    let (commit_tx, commit_rx) = mpsc::channel::<()>();
    let competitor = {
        let admin = admin.clone();
        let orphan = orphan.clone();
        thread::spawn(move || {
            block_on(async move {
                let (client, connection) = tokio_postgres::connect(&admin, NoTls)
                    .await
                    .expect("competitor connects");
                tokio::spawn(connection);
                client
                    .batch_execute(&format!("BEGIN; DROP ROLE \"{orphan}\";"))
                    .await
                    .expect("competitor drops the orphan inside an open transaction");
                held_tx.send(()).expect("signal the held drop");
                let _ = commit_rx.recv();
                client
                    .batch_execute("COMMIT")
                    .await
                    .expect("competitor commits its drop");
            });
        })
    };
    held_rx.recv().expect("the competitor holds its drop");
    // A plain drop, so the role is orphaned without the drop helper reaping it.
    execute(&admin, &format!("DROP DATABASE \"{owner}\" WITH (FORCE)"));

    // Other tests reap the same hub, so the gate names this reap's own session: only it can
    // prove this reap listed the orphan and is waiting on the competitor's drop.
    let reaper_name = format!("gtest_reap_{}", new_run_suffix());
    let reaper = {
        let separator = if admin.contains('?') { '&' } else { '?' };
        let reaper_url = format!("{admin}{separator}application_name={reaper_name}");
        thread::spawn(move || reap_orphaned_principal_roles(&reaper_url))
    };
    let waiting = format!(
        "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE wait_event_type = 'Lock' \
         AND application_name = '{reaper_name}' \
         AND query = 'DROP ROLE IF EXISTS \"{orphan}\"')"
    );
    wait_until(|| scalar_bool(&admin, &waiting), Duration::from_secs(30));
    commit_tx.send(()).expect("release the competitor");
    competitor.join().expect("the competitor finishes");

    let reaped = reaper.join().expect("the reap thread finishes");
    assert!(
        reaped.is_ok(),
        "the reap failed on an orphan another session dropped first: {reaped:?}"
    );
    assert!(
        !role_exists(&admin, &orphan),
        "the orphan survived both drops"
    );
}

/// Raw run databases started at once all succeed, and each finds the roles migration 482 needs
/// already in place, so no fixture races another on `CREATE ROLE`.
#[test]
fn parallel_raw_starts_find_the_migration_roles_in_place() {
    let Some(url) = test_hub_url() else {
        return;
    };
    let admin = maintenance_url(&url);
    let guard = strict_guard(&url);
    let starts = 4;
    let barrier = std::sync::Barrier::new(starts);
    let runs: Vec<_> = thread::scope(|scope| {
        let handles: Vec<_> = (0..starts)
            .map(|_| {
                scope.spawn(|| {
                    barrier.wait();
                    start_run_database(&guard)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("a start thread finishes"))
            .collect()
    });
    for run in runs {
        run.expect("every parallel start succeeds")
            .teardown()
            .expect("teardown drops the run database");
    }
    assert!(
        scalar_bool(
            &admin,
            "SELECT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'gobby_query_readonly' \
             AND NOT rolcanlogin AND NOT rolinherit)"
        ),
        "gobby_query_readonly exists as NOLOGIN NOINHERIT"
    );
    assert!(
        scalar_bool(
            &admin,
            "SELECT pg_has_role('gobby_daemon_runtime', 'gobby_query_readonly', 'MEMBER')"
        ),
        "gobby_daemon_runtime is a member of gobby_query_readonly"
    );
}

/// The assets hash and schema version this checkout pins; a template named for that hash must
/// hold that version.
fn pinned_schema() -> (String, i64) {
    let identity = gobby_core::schema::schema_identity();
    (identity.root_hash, i64::from(identity.latest_asset.version))
}

/// One integer from a query on the hub, or `None` when the query finds no row.
fn scalar_i64(url: &str, query: &str) -> Option<i64> {
    block_on(async {
        let (client, connection) = tokio_postgres::connect(url, NoTls)
            .await
            .expect("connect to the test hub");
        tokio::spawn(connection);
        client
            .query_opt(query, &[])
            .await
            .expect("query the test hub")
            .map(|row| row.get(0))
    })
}

fn schema_version(run_url: &str) -> Option<i64> {
    scalar_i64(
        run_url,
        "SELECT max(version)::bigint FROM public.schema_migrations",
    )
}

/// Stands in for a schema apply: only the version receipt matters to the template.
fn write_schema_version(run_url: &str, version: i64) {
    execute(
        run_url,
        &format!(
            "CREATE TABLE public.schema_migrations (version integer NOT NULL); \
             INSERT INTO public.schema_migrations VALUES (1), ({version})"
        ),
    );
}

/// An initializer that leaves the database at `version` and counts its calls.
fn initializer(
    version: i64,
    calls: &Arc<AtomicUsize>,
) -> impl FnMut(&str) -> anyhow::Result<()> + Send + use<> + 'static {
    let calls = Arc::clone(calls);
    move |run_url| {
        calls.fetch_add(1, Ordering::SeqCst);
        write_schema_version(run_url, version);
        Ok(())
    }
}

/// Fails on the server with `message` and the SQLSTATE `code`.
fn raise(run_url: &str, code: &str, message: &str) -> anyhow::Result<()> {
    let statement =
        format!("DO $$ BEGIN RAISE EXCEPTION '{message}' USING ERRCODE = '{code}'; END $$");
    block_on(async {
        let (client, connection) = tokio_postgres::connect(run_url, NoTls).await?;
        tokio::spawn(connection);
        client.batch_execute(&statement).await
    })?;
    Ok(())
}

fn database_oid_exists(admin: &str, oid: i64) -> bool {
    scalar_bool(
        admin,
        &format!("SELECT EXISTS (SELECT 1 FROM pg_database WHERE oid = {oid})"),
    )
}

/// A template name no other test uses, because its runner protocol is random. The template is
/// dropped when the test ends, whatever its outcome.
struct PrivateTemplate {
    admin: String,
    protocol: u32,
    name: String,
}

impl PrivateTemplate {
    fn new(admin: &str, assets_root_hash: &str) -> Self {
        let protocol = rand::random::<u32>() | 0x8000_0000;
        Self {
            admin: admin.to_owned(),
            protocol,
            name: format!("gobby_tpl_p{protocol}_{}", &assets_root_hash[..40]),
        }
    }

    /// Publish a template at `version` under this name, and return its oid.
    fn plant(&self, guard: &HubGuard, version: i64) -> i64 {
        let run = start_run_database(guard).expect("start the database to plant");
        write_schema_version(run.url(), version);
        let planted = run.name().expect("an owned run has a name");
        execute(
            &self.admin,
            &format!(
                "ALTER DATABASE \"{planted}\" WITH ALLOW_CONNECTIONS false; \
                 ALTER DATABASE \"{planted}\" RENAME TO \"{}\"",
                self.name
            ),
        );
        self.oid().expect("the planted template exists")
    }

    fn oid(&self) -> Option<i64> {
        scalar_i64(
            &self.admin,
            &format!(
                "SELECT oid::bigint FROM pg_database WHERE datname = '{}'",
                self.name
            ),
        )
    }
}

impl Drop for PrivateTemplate {
    /// Runs while a failed assertion unwinds, so a failure here must stay on its own thread.
    fn drop(&mut self) {
        let statement = format!("DROP DATABASE IF EXISTS \"{}\" WITH (FORCE)", self.name);
        thread::scope(|scope| {
            let _ = scope.spawn(|| execute(&self.admin, &statement)).join();
        });
    }
}

#[test]
fn a_template_at_another_schema_version_is_rebuilt() {
    let Some(url) = test_hub_url() else {
        return;
    };
    let admin = maintenance_url(&url);
    let guard = strict_guard(&url);
    let (hash, expected) = pinned_schema();
    let template = PrivateTemplate::new(&admin, &hash);
    let stale = template.plant(&guard, expected - 1);
    let calls = Arc::new(AtomicUsize::new(0));

    let run = start_migrated_run_database(
        &guard,
        template.protocol,
        &hash,
        initializer(expected, &calls),
    )
    .expect("start on a stale template");

    assert_eq!(schema_version(run.url()), Some(expected));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let rebuilt = template.oid().expect("the template is published again");
    assert_ne!(rebuilt, stale, "the stale template kept its name");
    assert!(
        !database_oid_exists(&admin, stale),
        "the stale template was left on the hub"
    );
    run.teardown().expect("teardown");
}

/// Every parallel start on one stale template gets the expected version, and the template is
/// rebuilt once: a start that waited for the rebuild must not replace the good template.
#[test]
fn parallel_starts_rebuild_a_stale_template_once() {
    let Some(url) = test_hub_url() else {
        return;
    };
    let admin = maintenance_url(&url);
    let guard = strict_guard(&url);
    let (hash, expected) = pinned_schema();
    let template = PrivateTemplate::new(&admin, &hash);
    template.plant(&guard, expected - 1);
    let calls = Arc::new(AtomicUsize::new(0));
    let starts = 4;
    let barrier = std::sync::Barrier::new(starts);

    let runs: Vec<_> = thread::scope(|scope| {
        let handles: Vec<_> = (0..starts)
            .map(|_| {
                scope.spawn(|| {
                    barrier.wait();
                    start_migrated_run_database(
                        &guard,
                        template.protocol,
                        &hash,
                        initializer(expected, &calls),
                    )
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("a start thread finishes"))
            .collect()
    });

    for run in runs {
        let run = run.expect("every parallel start succeeds");
        assert_eq!(schema_version(run.url()), Some(expected));
        run.teardown().expect("teardown");
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn a_template_at_the_expected_schema_version_is_reused() {
    let Some(url) = test_hub_url() else {
        return;
    };
    let admin = maintenance_url(&url);
    let guard = strict_guard(&url);
    let (hash, expected) = pinned_schema();
    let template = PrivateTemplate::new(&admin, &hash);
    let planted = template.plant(&guard, expected);
    let calls = Arc::new(AtomicUsize::new(0));

    let run = start_migrated_run_database(
        &guard,
        template.protocol,
        &hash,
        initializer(expected, &calls),
    )
    .expect("start on a good template");

    assert_eq!(schema_version(run.url()), Some(expected));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(template.oid(), Some(planted));
    run.teardown().expect("teardown");
}

/// The pinned identity says nothing about another assets hash, so its template is taken as it is.
#[test]
fn a_template_for_another_assets_hash_is_not_version_checked() {
    let Some(url) = test_hub_url() else {
        return;
    };
    let admin = maintenance_url(&url);
    let guard = strict_guard(&url);
    let (pinned_hash, expected) = pinned_schema();
    let hash = "0123456789abcdef".repeat(4);
    assert_ne!(hash, pinned_hash);
    let template = PrivateTemplate::new(&admin, &hash);
    let planted = template.plant(&guard, expected - 1);
    let calls = Arc::new(AtomicUsize::new(0));

    let run = start_migrated_run_database(
        &guard,
        template.protocol,
        &hash,
        initializer(expected, &calls),
    )
    .expect("start on another hash's template");

    assert_eq!(schema_version(run.url()), Some(expected - 1));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(template.oid(), Some(planted));
    run.teardown().expect("teardown");
}

/// The replacement is checked before the stale template is touched, so a refused rebuild
/// changes nothing, and it is not tried again.
#[test]
fn a_refused_rebuild_keeps_the_existing_template() {
    let Some(url) = test_hub_url() else {
        return;
    };
    let admin = maintenance_url(&url);
    let guard = strict_guard(&url);
    let (hash, expected) = pinned_schema();
    let template = PrivateTemplate::new(&admin, &hash);
    let planted = template.plant(&guard, expected - 1);
    let calls = Arc::new(AtomicUsize::new(0));

    let error = start_migrated_run_database(
        &guard,
        template.protocol,
        &hash,
        initializer(expected - 2, &calls),
    )
    .map(|run| run.name().map(str::to_owned))
    .expect_err("a rebuild at the wrong version is refused");

    assert!(matches!(error, DatabaseError::Template(_)), "{error}");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(template.oid(), Some(planted));
}

#[test]
fn an_initializer_at_another_schema_version_publishes_nothing() {
    let Some(url) = test_hub_url() else {
        return;
    };
    let admin = maintenance_url(&url);
    let guard = strict_guard(&url);
    let (hash, expected) = pinned_schema();
    let template = PrivateTemplate::new(&admin, &hash);
    let staged: Arc<Mutex<Option<i64>>> = Arc::default();
    let record = Arc::clone(&staged);

    let error = start_migrated_run_database(&guard, template.protocol, &hash, move |run_url| {
        write_schema_version(run_url, expected - 1);
        *record.lock().expect("record the staging database") = scalar_i64(
            run_url,
            "SELECT oid::bigint FROM pg_database WHERE datname = current_database()",
        );
        Ok(())
    })
    .map(|run| run.name().map(str::to_owned))
    .expect_err("a template at the wrong version is refused");

    let message = match error {
        DatabaseError::Template(message) => message,
        other => panic!("not a template refusal: {other}"),
    };
    for version in [expected, expected - 1] {
        assert!(message.contains(&version.to_string()), "{message}");
    }
    assert_eq!(template.oid(), None, "the wrong version was published");
    let staging = staged
        .lock()
        .expect("read the staging database")
        .expect("the initializer ran");
    assert!(
        !database_oid_exists(&admin, staging),
        "the refused staging database was left on the hub"
    );
}

/// A lock timeout is known by its SQLSTATE, or by the text of a command that failed on one.
/// Every try gets the same staging database, which becomes the template.
#[test]
fn a_template_build_outlasts_lock_timeouts() {
    let Some(url) = test_hub_url() else {
        return;
    };
    let admin = maintenance_url(&url);
    let guard = strict_guard(&url);
    let (hash, expected) = pinned_schema();
    let template = PrivateTemplate::new(&admin, &hash);
    let staged: Arc<Mutex<Vec<Option<i64>>>> = Arc::default();
    let record = Arc::clone(&staged);

    let run = start_migrated_run_database(&guard, template.protocol, &hash, move |run_url| {
        let mut staged = record.lock().expect("record the staging database");
        staged.push(scalar_i64(
            run_url,
            "SELECT oid::bigint FROM pg_database WHERE datname = current_database()",
        ));
        match staged.len() {
            1 => raise(run_url, "55P03", "busy"),
            2 => anyhow::bail!("ERROR: canceling statement due to lock timeout"),
            _ => {
                write_schema_version(run_url, expected);
                Ok(())
            }
        }
    })
    .expect("start after two lock timeouts");

    assert_eq!(schema_version(run.url()), Some(expected));
    let published = template.oid();
    assert!(published.is_some(), "no template was published");
    assert_eq!(
        *staged.lock().expect("read the staging databases"),
        [published; 3]
    );
    run.teardown().expect("teardown");
}

/// The SQLSTATE wins over the text, so an error that only mentions a lock timeout ends the build.
#[test]
fn a_template_build_repeats_no_other_error() {
    let Some(url) = test_hub_url() else {
        return;
    };
    let admin = maintenance_url(&url);
    let guard = strict_guard(&url);
    let (hash, _) = pinned_schema();
    let template = PrivateTemplate::new(&admin, &hash);
    let calls = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&calls);

    let error = start_migrated_run_database(&guard, template.protocol, &hash, move |run_url| {
        // Bounded, so a build that repeats this error fails the row and does not loop.
        anyhow::ensure!(count.fetch_add(1, Ordering::SeqCst) == 0, "called again");
        raise(run_url, "P0001", "no lock timeout")
    })
    .map(|run| run.name().map(str::to_owned))
    .expect_err("another error ends the build");

    assert!(matches!(error, DatabaseError::Template(_)), "{error}");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(template.oid(), None, "a failed build was published");
}

#[test]
fn a_template_build_gives_up_after_its_deadline() {
    let Some(url) = test_hub_url() else {
        return;
    };
    let admin = maintenance_url(&url);
    let guard = strict_guard(&url);
    let (hash, _) = pinned_schema();
    let template = PrivateTemplate::new(&admin, &hash);
    let mut called = false;

    let error = start_migrated_run_database_within(
        &guard,
        template.protocol,
        &hash,
        Duration::ZERO,
        move |run_url| {
            anyhow::ensure!(!called, "called after the deadline");
            called = true;
            raise(run_url, "55P03", "still busy")
        },
    )
    .map(|run| run.name().map(str::to_owned))
    .expect_err("the build gives up");

    let message = error.to_string();
    assert!(message.contains("tries: 1"), "{message}");
    assert!(message.contains("still busy"), "{message}");
    assert_eq!(template.oid(), None, "a failed build was published");
}
