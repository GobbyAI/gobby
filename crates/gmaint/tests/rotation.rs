//! Changing a datastore password.
//!
//! Every PostgreSQL rotation here changes a role of its own on the isolated test hub, over a
//! bootstrap file in a temporary home. The rotation reaches the hub through [`Wire`], which
//! reads what is sent and can hold or cut the connection at a chosen statement.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_core::child::{CancelSignal, ProviderEnvironment};
use gobby_core::durable_file::exclusive_file_lock;
use gobby_maintenance::rotation::{
    FalkorDbStore, PostgresRotation, RotationError, rotate_falkordb,
};
use gobby_maintenance::services::lock;
use gobby_test_support::database::{RunDatabase, start_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio_postgres::{Client, Config, NoTls};
use uuid::Uuid;

const OLD_PASSWORD: &str = "old p@ss/word'7f3a";
const RESUME: &str = "`gobby datastores rotate-password postgres`";
const LIMIT: Duration = Duration::from_secs(20);

/// The statement at which the connection stops.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum At {
    /// `ALTER ROLE` was sent and has not reached the server.
    Alter,
    /// `COMMIT` was sent and has not reached the server.
    Commit,
    /// The server has committed, and its answer has not come back.
    Answer,
}

#[derive(Clone, Copy, Debug)]
enum Then {
    Cut,
    /// Waits for [`Wire::release`], or for the client to go away.
    Hold,
}

/// A connection to the test hub that the test can read and stop.
#[derive(Clone)]
struct Wire {
    port: u16,
    bootstrap: PathBuf,
    /// Every message from the client after its first, as text.
    sent: Arc<Mutex<Vec<String>>>,
    /// The bootstrap file and its mode when `ALTER ROLE` was sent.
    at_alter: Arc<Mutex<Option<(Value, u32)>>>,
    /// Used once, so that a second rotation passes.
    stop: Arc<Mutex<Option<(At, Then)>>>,
    reached: Arc<Notify>,
    release: Arc<Notify>,
}

impl Wire {
    async fn open(upstream: (String, u16), bootstrap: PathBuf) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let wire = Self {
            port: listener.local_addr().expect("address").port(),
            bootstrap,
            sent: Arc::default(),
            at_alter: Arc::default(),
            stop: Arc::default(),
            reached: Arc::default(),
            release: Arc::default(),
        };
        let serving = wire.clone();
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let wire = serving.clone();
                let upstream = upstream.clone();
                tokio::spawn(async move {
                    let server = TcpStream::connect(upstream).await.expect("the test hub");
                    // An error is a side that went away, which ends both.
                    let _ = wire.carry(client, server).await;
                });
            }
        });
        wire
    }

    fn stop(&self, at: At, then: Then) {
        *self.stop.lock().expect("stop") = Some((at, then));
    }

    fn due(&self, at: At) -> Option<Then> {
        let mut stop = self.stop.lock().expect("stop");
        let then = stop.filter(|(due, _)| *due == at).map(|(_, then)| then);
        if then.is_some() {
            *stop = None;
        }
        then
    }

    /// Whether the connection goes on.
    async fn pause(&self, then: Then, client: &mut TcpStream) -> bool {
        self.reached.notify_one();
        let mut rest = [0; 256];
        match then {
            Then::Cut => false,
            Then::Hold => tokio::select! {
                () = self.release.notified() => true,
                _ = client.read(&mut rest) => false,
            },
        }
    }

    async fn carry(&self, mut client: TcpStream, mut server: TcpStream) -> std::io::Result<()> {
        // The first message has no type byte.
        let length = client.read_u32().await?;
        let mut first = vec![0; length as usize - 4];
        client.read_exact(&mut first).await?;
        server.write_u32(length).await?;
        server.write_all(&first).await?;

        let mut pending: Vec<u8> = Vec::new();
        let mut committing = false;
        let (mut from_client, mut from_server) = ([0; 8192], [0; 8192]);
        loop {
            tokio::select! {
                read = client.read(&mut from_client) => {
                    let read = read?;
                    if read == 0 {
                        return Ok(());
                    }
                    pending.extend_from_slice(&from_client[..read]);
                    while pending.len() >= 5 {
                        let length = [pending[1], pending[2], pending[3], pending[4]];
                        let end = 1 + u32::from_be_bytes(length) as usize;
                        if pending.len() < end {
                            break;
                        }
                        let message: Vec<u8> = pending.drain(..end).collect();
                        let text = String::from_utf8_lossy(&message).into_owned();
                        self.sent.lock().expect("sent").push(text.clone());
                        let at = if text.contains("ALTER ROLE") {
                            self.look();
                            Some(At::Alter)
                        } else if text.contains("COMMIT") {
                            committing = true;
                            Some(At::Commit)
                        } else {
                            None
                        };
                        if let Some(then) = at.and_then(|at| self.due(at))
                            && !self.pause(then, &mut client).await
                        {
                            return Ok(());
                        }
                        server.write_all(&message).await?;
                    }
                }
                read = server.read(&mut from_server) => {
                    let read = read?;
                    if read == 0 {
                        return Ok(());
                    }
                    if committing
                        && let Some(then) = self.due(At::Answer)
                        && !self.pause(then, &mut client).await
                    {
                        return Ok(());
                    }
                    client.write_all(&from_server[..read]).await?;
                }
            }
        }
    }

    fn look(&self) {
        let mode = fs::metadata(&self.bootstrap)
            .expect("bootstrap")
            .permissions()
            .mode();
        *self.at_alter.lock().expect("at_alter") = Some((read(&self.bootstrap), mode & 0o777));
    }

    fn sent(&self) -> String {
        self.sent.lock().expect("sent").join("\n")
    }
}

fn read(bootstrap: &PathBuf) -> Value {
    let text = fs::read_to_string(bootstrap).expect("bootstrap");
    serde_yaml::from_str(&text).expect("YAML")
}

fn encode(text: &str) -> String {
    utf8_percent_encode(text, NON_ALPHANUMERIC).to_string()
}

async fn connect(config: &Config) -> Result<Client, tokio_postgres::Error> {
    let (client, connection) = config.connect(NoTls).await?;
    tokio::spawn(connection);
    Ok(client)
}

/// A home whose hub role is this test's own.
struct Fixture {
    root: TempDir,
    wire: Wire,
    role: String,
    /// Reaches the hub without the wire, as an administrator.
    admin: Config,
    _database: RunDatabase,
}

impl Fixture {
    async fn new() -> Self {
        // These tests prove nothing without a database, so a missing one fails them.
        let url = database_url_for_tests().expect("DATABASE_URL names the isolated test hub");
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
            .expect("DATABASE_URL names the isolated test hub");
        let database = tokio::task::spawn_blocking(move || start_run_database(&guard))
            .await
            .expect("run database")
            .expect("run database");
        let admin: Config = database.url().parse().expect("run database URL");
        let role = format!("rotate \"me\" {}", Uuid::new_v4().simple());

        let root = tempfile::tempdir().expect("root");
        let bootstrap = root.path().join("bootstrap.yaml");
        let reqwest_url = reqwest::Url::parse(database.url()).expect("run database URL");
        let upstream = (
            reqwest_url.host_str().expect("host").to_owned(),
            reqwest_url.port().expect("port"),
        );
        let wire = Wire::open(upstream, bootstrap.clone()).await;
        let fixture = Self {
            root,
            wire,
            role,
            admin,
            _database: database,
        };
        fixture
            .administer(&format!(
                "CREATE ROLE {} LOGIN PASSWORD '{}'",
                fixture.quoted_role(),
                OLD_PASSWORD.replace('\'', "''")
            ))
            .await;
        let files_home = fixture.root.path().join("files");
        fs::create_dir(&files_home).expect("files home");
        fs::write(
            &bootstrap,
            json!({
                "hub_backend": "postgres",
                "datastore_mode": "local",
                "files_home": files_home,
                "database_url": format!(
                    "postgresql://{}:{}@127.0.0.1:{}/{}",
                    encode(&fixture.role),
                    encode(OLD_PASSWORD),
                    fixture.wire.port,
                    fixture.admin.get_dbname().expect("database"),
                ),
            })
            .to_string(),
        )
        .expect("bootstrap");
        fs::set_permissions(&bootstrap, fs::Permissions::from_mode(0o600)).expect("mode");
        // The hub tells a right password from a wrong one, or no test here means anything.
        assert!(fixture.opens(OLD_PASSWORD).await);
        assert!(!fixture.opens("a wrong password").await);
        fixture
    }

    fn quoted_role(&self) -> String {
        format!("\"{}\"", self.role.replace('"', "\"\""))
    }

    async fn administer(&self, statement: &str) {
        let client = connect(&self.admin).await.expect("administrator");
        client.batch_execute(statement).await.expect("statement");
    }

    /// Whether the role logs in with `password`, past the wire.
    async fn opens(&self, password: &str) -> bool {
        let mut config = self.admin.clone();
        config.user(self.role.as_str()).password(password);
        connect(&config).await.is_ok()
    }

    fn bootstrap(&self) -> Value {
        read(&self.wire.bootstrap)
    }

    /// The password in the bootstrap file's URL.
    fn stored(&self) -> String {
        let bootstrap = self.bootstrap();
        let url = bootstrap["database_url"].as_str().expect("a URL");
        let config: Config = url.parse().expect("a PostgreSQL URL");
        assert_eq!(config.get_user(), Some(self.role.as_str()));
        String::from_utf8(config.get_password().expect("a password").to_vec()).expect("UTF-8")
    }

    /// The intended password of a rotation that has not finished.
    fn pending(&self) -> Option<String> {
        let pending = &self.bootstrap()["credential_rotation"]["pending_password"];
        pending.as_str().map(str::to_owned)
    }

    async fn rotate(&self) -> Result<(), RotationError> {
        self.rotate_until(&CancelSignal::new()).await
    }

    async fn rotate_until(&self, cancel: &CancelSignal) -> Result<(), RotationError> {
        PostgresRotation {
            home: self.root.path(),
            environment: &ProviderEnvironment::new(),
            lock_limit: LIMIT,
            alter_limit: LIMIT,
        }
        .run(cancel)
        .await
    }

    /// Runs a rotation until the wire stops it, and then drops it as a crash would.
    async fn crash(&self, at: At) {
        self.wire.stop(at, Then::Hold);
        tokio::select! {
            result = self.rotate() => panic!("{at:?} was not reached: {result:?}"),
            () = self.wire.reached.notified() => {}
        }
    }

    /// The finished state: one password, which works, and no other record of it.
    async fn assert_rotated(&self) -> String {
        let password = self.stored();
        assert_ne!(password, OLD_PASSWORD);
        assert!(password.len() >= 32, "a short password");
        assert!(self.opens(&password).await, "the stored password fails");
        assert!(!self.opens(OLD_PASSWORD).await, "the old password works");
        assert!(self.bootstrap().get("credential_rotation").is_none());
        password
    }
}

impl Drop for Fixture {
    /// Roles belong to the whole server, so the run database does not take this one along.
    fn drop(&mut self) {
        let admin = self.admin.clone();
        let statement = format!("DROP ROLE IF EXISTS {}", self.quoted_role());
        let dropped = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime")
                .block_on(async { connect(&admin).await?.batch_execute(&statement).await })
        })
        .join();
        if !std::thread::panicking() {
            dropped
                .expect("thread")
                .expect("the test's role is dropped");
        }
    }
}

fn failure(result: Result<(), RotationError>) -> String {
    match result {
        Err(RotationError::Failed(text)) => text,
        other => panic!("expected a failure: {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_pending_record_comes_first() {
    let fixture = Fixture::new().await;
    fixture.rotate().await.expect("a rotation");
    let password = fixture.assert_rotated().await;

    let seen = fixture.wire.at_alter.lock().expect("at_alter").take();
    let (bootstrap, mode) = seen.expect("ALTER ROLE was sent");
    assert_eq!(mode, 0o600);
    let pending = json!({
        "role": fixture.role,
        "pending_password": password,
        "previous_password": OLD_PASSWORD,
    });
    assert!(
        bootstrap["credential_rotation"] == pending,
        "the pending record differs"
    );
    let url = bootstrap["database_url"].as_str().expect("a URL");
    assert!(url.contains(&encode(OLD_PASSWORD)), "the URL changed early");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_statement_carries_a_verifier() {
    let fixture = Fixture::new().await;
    fixture.rotate().await.expect("a rotation");
    let password = fixture.assert_rotated().await;

    let sent = fixture.wire.sent();
    let statement = format!(
        "ALTER ROLE {} PASSWORD 'SCRAM-SHA-256$",
        fixture.quoted_role()
    );
    assert_eq!(sent.matches(&statement).count(), 1);
    for secret in [password.as_str(), OLD_PASSWORD, &encode(OLD_PASSWORD)] {
        assert!(!sent.contains(secret), "a password crossed the wire");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn every_crash_point_keeps_a_working_credential() {
    for (at, committed) in [(At::Alter, false), (At::Commit, false), (At::Answer, true)] {
        let fixture = Fixture::new().await;
        fixture.crash(at).await;

        // The file alone must open the hub, whichever password the server has now.
        let pending = fixture.pending().expect("a pending password");
        assert!(fixture.stored() == OLD_PASSWORD, "{at:?}: the URL changed");
        assert_eq!(fixture.opens(&pending).await, committed, "{at:?}");
        assert_eq!(fixture.opens(OLD_PASSWORD).await, !committed, "{at:?}");

        // The next rotation finishes the one that crashed, with the same password.
        fixture.rotate().await.expect("a resumed rotation");
        assert!(
            fixture.assert_rotated().await == pending,
            "{at:?}: another password"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_answer_is_observed() {
    for (at, committed) in [(At::Commit, false), (At::Answer, true)] {
        let fixture = Fixture::new().await;
        fixture.wire.stop(at, Then::Cut);
        let error = failure(fixture.rotate().await);
        assert!(
            error.starts_with(&format!(
                "phase=alter COMMIT outcome unobserved; the pending pair is preserved. \
                 Re-run {RESUME} to resume. ("
            )),
            "{at:?}: {error}"
        );
        let pending = fixture.pending().expect("a pending password");
        assert_eq!(fixture.opens(&pending).await, committed, "{at:?}");

        fixture.rotate().await.expect("a resumed rotation");
        assert!(
            fixture.assert_rotated().await == pending,
            "{at:?}: another password"
        );
    }

    // A first rotation connects once. Only a pending pair allows the second password.
    let fixture = Fixture::new().await;
    fixture
        .administer(&format!(
            "ALTER ROLE {} PASSWORD 'changed elsewhere'",
            fixture.quoted_role()
        ))
        .await;
    let error = failure(fixture.rotate().await);
    assert!(
        error.starts_with("phase=alter PostgreSQL password rotation failed: "),
        "{error}"
    );
    assert!(fixture.opens("changed elsewhere").await);
    assert!(!fixture.wire.sent().contains("ALTER ROLE"));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_rotation_is_resumed() {
    let unobserved = format!(
        "phase=alter COMMIT outcome unobserved; the pending pair is preserved. \
         Re-run {RESUME} to resume. (Interrupted)"
    );
    let failed = format!(
        "phase=alter PostgreSQL password rotation failed: Interrupted. Re-run {RESUME} to resume."
    );
    for (at, committed, expected) in [
        (At::Alter, false, &failed),
        (At::Commit, false, &unobserved),
        (At::Answer, true, &unobserved),
    ] {
        let fixture = Fixture::new().await;
        fixture.wire.stop(at, Then::Hold);
        let cancel = CancelSignal::new();
        let interrupt = async {
            fixture.wire.reached.notified().await;
            cancel.cancel();
        };
        let (result, ()) = tokio::time::timeout(LIMIT * 2, async {
            tokio::join!(fixture.rotate_until(&cancel), interrupt)
        })
        .await
        .expect("the statement is reached");
        assert_eq!(failure(result), *expected, "{at:?}");
        let pending = fixture.pending().expect("a pending password");
        assert!(fixture.stored() == OLD_PASSWORD, "{at:?}: the URL changed");
        assert_eq!(fixture.opens(&pending).await, committed, "{at:?}");

        fixture.rotate().await.expect("a resumed rotation");
        assert!(
            fixture.assert_rotated().await == pending,
            "{at:?}: another password"
        );
    }
}

#[tokio::test]
async fn an_unstarted_rotation_changes_nothing() {
    let home = tempfile::tempdir().expect("home");
    let bootstrap = home.path().join("bootstrap.yaml");
    let original = json!({
        "hub_backend": "postgres",
        "files_home": home.path().join("files"),
        "database_url": "postgresql://gobby:secret-7f3a@127.0.0.1:1/hub",
    })
    .to_string();
    fs::write(&bootstrap, &original).expect("bootstrap");
    fs::set_permissions(&bootstrap, fs::Permissions::from_mode(0o600)).expect("mode");
    let environment = ProviderEnvironment::new();
    let rotation = PostgresRotation {
        home: home.path(),
        environment: &environment,
        lock_limit: LIMIT,
        alter_limit: LIMIT,
    };

    // Interrupted while another holds the services lock, and then the lock of the file.
    let cancel = CancelSignal::new();
    let services = lock::acquire(home.path(), "other", Duration::ZERO, &cancel).await;
    cancel.cancel();
    assert_eq!(
        failure(rotation.run(&cancel).await),
        "Interrupted while waiting for the managed-services lock"
    );
    drop(services.expect("the services lock"));
    let file = exclusive_file_lock(&bootstrap).expect("the file's lock");
    assert_eq!(
        failure(rotation.run(&cancel).await),
        "Interrupted while waiting for the bootstrap.yaml lock"
    );
    drop(file);
    let unchanged = || fs::read_to_string(&bootstrap).is_ok_and(|text| text == original);
    assert!(unchanged(), "the bootstrap file changed");

    let irregular = "phase=validate bootstrap.yaml must be a regular file";
    let target = home.path().join("target.yaml");
    fs::rename(&bootstrap, &target).expect("target");
    std::os::unix::fs::symlink(&target, &bootstrap).expect("symlink");
    assert_eq!(failure(rotation.run(&CancelSignal::new()).await), irregular);
    assert_eq!(fs::read_link(&bootstrap).expect("the link"), target);
    assert!(unchanged(), "the link's target changed");
    fs::remove_file(&bootstrap).expect("remove");
    fs::create_dir(&bootstrap).expect("directory");
    assert_eq!(failure(rotation.run(&CancelSignal::new()).await), irregular);
}

#[tokio::test(flavor = "multi_thread")]
async fn passwords_are_never_printed() {
    // The server refuses the statement, which its own error text would quote.
    let refused = Fixture::new().await;
    refused
        .administer(&format!(
            "ALTER ROLE {} SET default_transaction_read_only = on",
            refused.quoted_role()
        ))
        .await;
    let refusal = refused.rotate().await;

    // The connection ends before the statement, and after the commit.
    let cut = Fixture::new().await;
    cut.wire.stop(At::Alter, Then::Cut);
    let early = cut.rotate().await;
    let lost = Fixture::new().await;
    lost.wire.stop(At::Answer, Then::Cut);
    let late = lost.rotate().await;

    // The home cannot be written once the server has committed.
    let sealed = Fixture::new().await;
    sealed.wire.stop(At::Answer, Then::Hold);
    let home = sealed.root.path().to_owned();
    let seal = async {
        sealed.wire.reached.notified().await;
        fs::set_permissions(&home, fs::Permissions::from_mode(0o500)).expect("mode");
        sealed.wire.release.notify_one();
    };
    let (unpublished, ()) =
        tokio::time::timeout(LIMIT * 2, async { tokio::join!(sealed.rotate(), seal) })
            .await
            .expect("the statement is reached");
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).expect("mode");

    for (fixture, result, phase) in [
        (
            &refused,
            refusal,
            "phase=alter PostgreSQL password rotation failed: ",
        ),
        (
            &cut,
            early,
            "phase=alter PostgreSQL password rotation failed: ",
        ),
        (&lost, late, "phase=alter COMMIT outcome unobserved; "),
        (
            &sealed,
            unpublished,
            "phase=finalize indeterminate-publication; ",
        ),
    ] {
        let debug = format!("{result:?}");
        let error = failure(result);
        assert!(error.starts_with(phase), "{error}");
        assert!(error.contains(RESUME), "{error}");
        let pending = fixture.pending().expect("a pending password");
        for secret in [
            pending.as_str(),
            OLD_PASSWORD,
            &encode(OLD_PASSWORD),
            "SCRAM-SHA-256",
            "postgresql://",
        ] {
            assert!(!error.contains(secret), "a secret in the error");
            assert!(!debug.contains(secret), "a secret in the Debug text");
        }
    }
    sealed.rotate().await.expect("a resumed rotation");
    sealed.assert_rotated().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_rotation_waits_for_the_first() {
    let fixture = Fixture::new().await;
    let statements = || fixture.wire.sent().matches("ALTER ROLE").count();
    fixture.wire.stop(At::Alter, Then::Hold);
    let second = async {
        fixture.wire.reached.notified().await;
        let before = fixture.bootstrap();
        // One that may not wait gives up at the lock, and changes nothing.
        let refused = PostgresRotation {
            home: fixture.root.path(),
            environment: &ProviderEnvironment::new(),
            lock_limit: Duration::ZERO,
            alter_limit: LIMIT,
        }
        .run(&CancelSignal::new())
        .await;
        let error = failure(refused);
        assert!(
            error.contains("waiting for managed-services lock"),
            "{error}"
        );
        assert!(fixture.bootstrap() == before, "the bootstrap file changed");
        assert_eq!(statements(), 1);
        fixture.wire.release.notify_one();
    };
    let (first, ()) =
        tokio::time::timeout(LIMIT * 2, async { tokio::join!(fixture.rotate(), second) })
            .await
            .expect("the statement is reached");
    first.expect("the first rotation");

    // Two that may wait take turns, and one working password is left.
    let (one, other) = tokio::join!(fixture.rotate(), fixture.rotate());
    one.expect("one rotation");
    other.expect("the other rotation");
    fixture.assert_rotated().await;
    assert_eq!(statements(), 3);
}

#[tokio::test]
async fn an_indirect_target_is_refused() {
    const DIRECT: &str = "postgresql://gobby:secret-7f3a@127.0.0.1:1/hub";
    let endpoint = "phase=validate database_url must name one endpoint host and port directly";
    let direct = "phase=validate database_url must name the role, password and database directly";
    let ambiguous = "phase=validate database_url contains ambiguous URI characters";
    let environment = "phase=validate unset libpq environment indirection before rotating \
                       credentials";
    // A failure names the case by its place in this list: the URL holds a password.
    for (case, (url, variable, expected)) in [
        (DIRECT, Some("PGSERVICE"), environment),
        (DIRECT, Some("PGHOSTADDR"), environment),
        (DIRECT, Some("PGOPTIONS"), environment),
        (
            "postgresql://gobby:secret-7f3a@127.0.0.1:1/hub#x",
            None,
            ambiguous,
        ),
        (
            "mysql://gobby:secret-7f3a@127.0.0.1:1/hub",
            None,
            "phase=validate invalid PostgreSQL connection URI",
        ),
        (
            "postgresql://gobby:secret-7f3a@127.0.0.1:1/hub?user=other&host=elsewhere",
            None,
            "phase=validate database_url uses indirection (host, user); address the role, \
             database and endpoint directly",
        ),
        ("postgresql://gobby@127.0.0.1:1/hub", None, direct),
        ("postgresql://gobby:secret-7f3a@127.0.0.1:1/", None, direct),
        (
            "postgresql://gobby:secret-7f3a@127.0.0.1/hub",
            None,
            endpoint,
        ),
        ("postgresql://gobby:secret-7f3a@a:1,b:2/hub", None, endpoint),
    ]
    .into_iter()
    .enumerate()
    {
        let home = tempfile::tempdir().expect("home");
        let bootstrap = home.path().join("bootstrap.yaml");
        let original = json!({
            "hub_backend": "postgres",
            "files_home": home.path().join("files"),
            "database_url": url,
        })
        .to_string();
        fs::write(&bootstrap, &original).expect("bootstrap");
        fs::set_permissions(&bootstrap, fs::Permissions::from_mode(0o600)).expect("mode");
        let environment: ProviderEnvironment = variable
            .map(|name| (name.into(), "elsewhere".into()))
            .into_iter()
            .collect();
        let result = PostgresRotation {
            home: home.path(),
            environment: &environment,
            lock_limit: LIMIT,
            alter_limit: LIMIT,
        }
        .run(&CancelSignal::new())
        .await;
        assert_eq!(failure(result), expected, "case {case} {variable:?}");
        assert!(
            fs::read_to_string(&bootstrap).expect("bootstrap") == original,
            "case {case}: the bootstrap file changed"
        );
    }
}

#[derive(Default)]
struct FakeStore {
    passwords: Mutex<Vec<String>>,
    broken: bool,
}

impl FalkorDbStore for FakeStore {
    async fn store_password(&self, password: &str) -> Result<(), String> {
        if self.broken {
            return Err("the hub is unavailable".to_owned());
        }
        self.passwords
            .lock()
            .expect("passwords")
            .push(password.to_owned());
        Ok(())
    }
}

#[tokio::test]
async fn only_a_local_hub_rotates() {
    let home = tempfile::tempdir().expect("home");
    let bootstrap = home.path().join("bootstrap.yaml");
    let environment = ProviderEnvironment::new();
    let cancel = CancelSignal::new();
    let postgres = PostgresRotation {
        home: home.path(),
        environment: &environment,
        lock_limit: LIMIT,
        alter_limit: LIMIT,
    };
    let store = FakeStore::default();

    let missing = format!("{} is missing; run `gobby install`", bootstrap.display());
    assert_eq!(failure(postgres.run(&cancel).await), missing);
    let falkordb = rotate_falkordb(home.path(), &store).await;
    assert_eq!(failure(falkordb), missing);

    fs::write(
        &bootstrap,
        "datastore_mode: remote\nhub_daemon_url: http://hub.invalid:60887\n",
    )
    .expect("bootstrap");
    fs::set_permissions(&bootstrap, fs::Permissions::from_mode(0o600)).expect("mode");
    let remote = Err(RotationError::Usage(
        "rotate-password needs datastore_mode: local; remote clients hold no datastore \
         credentials."
            .to_owned(),
    ));
    assert_eq!(postgres.run(&cancel).await, remote);
    assert_eq!(rotate_falkordb(home.path(), &store).await, remote);
    assert!(store.passwords.lock().expect("passwords").is_empty());
}

#[tokio::test]
async fn a_falkordb_rotation_stores_a_new_password() {
    let home = tempfile::tempdir().expect("home");
    let bootstrap = home.path().join("bootstrap.yaml");
    fs::write(&bootstrap, "datastore_mode: local\n").expect("bootstrap");
    fs::set_permissions(&bootstrap, fs::Permissions::from_mode(0o600)).expect("mode");
    let mut store = FakeStore::default();
    for _ in 0..2 {
        rotate_falkordb(home.path(), &store)
            .await
            .expect("a rotation");
    }
    let passwords = store.passwords.lock().expect("passwords").clone();
    assert_eq!(passwords.len(), 2);
    assert_ne!(passwords[0], passwords[1]);
    for password in &passwords {
        assert!(password.len() >= 32, "a short password");
        // The password goes into a URL and into a container's command line without quoting.
        assert!(
            password
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
        );
    }

    store.broken = true;
    assert_eq!(
        failure(rotate_falkordb(home.path(), &store).await),
        "FalkorDB password rotation failed: the hub is unavailable"
    );
}
