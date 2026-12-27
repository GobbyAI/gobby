//! Readiness's configuration read against the isolated test hub: each test builds its own run
//! database, seeds `config_store` and the secret rows, and reads through the serve pool and the
//! secret store with a temporary home.
//!
//! The tests are plain `#[test]`s: the blocking seeding client owns a runtime of its own, so the
//! async read runs on a runtime each test builds after seeding.

#[cfg(unix)]
use std::fs;
use std::future::Future;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use crate::fixture_database::{empty_database, ready_database};
use anyhow::{Context, Result};
#[cfg(unix)]
use base64::{Engine as _, engine::general_purpose::URL_SAFE};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::lifecycle::worker_queue::{CAPACITY_KEY as QUEUE_KEY, QueueCapacity};
use gobby_daemon::startup::readiness::{
    ProbeError, ProductionProbes, ReadinessConfig, ReadinessConfigReader, ReadinessProbes,
    RedactedSecret, StoredConfigReader, run_readiness, run_readiness_with_deadline,
};
use gobby_runtime::secrets::SecretStore;
use gobby_test_support::database::RunDatabase;
use serde_json::Value;
use tempfile::TempDir;
use tracing_subscriber::layer::SubscriberExt;

const VECTOR: &str = include_str!("../../gruntime/tests/fixtures/secret_seal_vector.json");
const GLOBAL_PROJECT_ID: &str = "00000000-0000-0000-0000-000000000002";

const URL_KEY: &str = "databases.qdrant.url";
const HOST_KEY: &str = "databases.falkordb.host";
const PORT_KEY: &str = "databases.falkordb.port";
const PASSWORD_KEY: &str = "databases.falkordb.password";
const GRAPH_KEY: &str = "databases.falkordb.graph_name";
const TEST_MODE_KEY: &str = "test_mode";

const UNSEAL_FAILED: &str = "FalkorDB credentials could not be opened; run `gobby install`";
const FALKOR_INVALID: &str = "FalkorDB configuration is invalid";
const QDRANT_INVALID: &str = "Qdrant configuration is invalid";

const SENTINEL_KEY: &str = "qdrant-key-sentinel-7f3a";
const SENTINEL_PASSWORD: &str = "sentinel-pass-91ab";
const SENTINEL_QUERY: &str = "sentinel-query-3d";
/// The name in a marker graph value. No configuration key contains it, so a log that names a key
/// does not show it.
const GRAPH_MARKER_NAME: &str = "graph-marker-sentinel-4e7c";

/// A fresh run database on the test hub, or `None` after printing a skip line. The log capture is
/// installed first, so every record a later read emits is captured.
fn run_database() -> Option<RunDatabase> {
    let _ = logs();
    ready_database()
}

fn vector() -> Value {
    serde_json::from_str(VECTOR).expect("the seal vector parses")
}

fn text(vector: &Value, name: &str) -> String {
    vector[name]
        .as_str()
        .unwrap_or_else(|| panic!("vector field `{name}` is a string"))
        .to_owned()
}

/// The run database applied to the embedded head, with the vector's key-file row and its
/// `fixture` secret, and `config_store` rows for each `(key, raw JSON text)`.
fn seeded(run: &RunDatabase, rows: &[(&str, &str)]) -> Result<postgres::Client> {
    let mut client = connect_readwrite_without_grant(run.url())?;
    let vector = vector();
    client.execute(
        "INSERT INTO secret_key_material (id, wrapped_dek, kek_posture) \
         VALUES ('default', $1, 'key_file')",
        &[&text(&vector, "wrapped_dek")],
    )?;
    client.execute(
        &format!(
            "INSERT INTO secrets (id, name, encrypted_value, project_id) \
             VALUES (gen_random_uuid(), 'fixture', $1, '{GLOBAL_PROJECT_ID}'::uuid)"
        ),
        &[&text(&vector, "encrypted_secret")],
    )?;
    for (key, raw) in rows {
        put(&mut client, key, raw)?;
    }
    Ok(client)
}

/// Stores `raw`, a JSON text, as `key`'s value.
fn put(client: &mut postgres::Client, key: &str, raw: &str) -> Result<()> {
    client.execute(
        "INSERT INTO config_store (key, value) VALUES ($1, $2) \
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
        &[&key, &raw],
    )?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn the_stored_worker_queue_size_is_taken_at_start() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    let home = home(Kek::Vector);
    let mut client = seeded(&run, &[(QUEUE_KEY, "6")])?;
    let capacity = QueueCapacity::default();
    let reader = reader(run.url(), home.path()).with_queue_capacity(capacity.clone());
    block_on(reader.read())?;
    assert_eq!(capacity.get(), 6);

    for raw in ["0", "65", "-1", "\"4\""] {
        put(&mut client, QUEUE_KEY, raw)?;
        let fresh = QueueCapacity::default();
        let refused = block_on(
            self::reader(run.url(), home.path())
                .with_queue_capacity(fresh)
                .read(),
        );
        assert_eq!(
            failure(&refused).as_deref(),
            Some(
                "Invalid worker setting python_worker.queue_capacity: \
                 use a whole number from 1 to 64"
            ),
            "{raw}"
        );
    }
    Ok(())
}

/// A JSON string's text.
fn json_string(value: &str) -> String {
    Value::String(value.to_owned()).to_string()
}

/// Which `.secret_kek` the temporary home holds.
#[derive(Clone, Copy)]
enum Kek {
    /// The seal vector's, which opens its wrapped DEK.
    Vector,
    /// A valid Fernet key that is not the vector's.
    Wrong,
}

#[cfg(unix)]
fn wrong_kek() -> String {
    URL_SAFE.encode([0x5a_u8; 32])
}

/// A temporary home holding a `.secret_kek`; the key file's path is asserted under it.
fn home(kek: Kek) -> TempDir {
    let home = TempDir::new().expect("a temporary home");
    #[cfg(unix)]
    {
        let path = home.path().join(".secret_kek");
        assert!(
            path.starts_with(home.path()),
            "the key file is under the temporary home"
        );
        let contents = match kek {
            Kek::Vector => text(&vector(), "kek"),
            Kek::Wrong => wrong_kek(),
        };
        fs::write(&path, contents).expect("write the key file");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("key file mode");
    }
    #[cfg(not(unix))]
    let _ = kek;
    home
}

/// The serve pool as readiness meets it: its write fence is revoked until the first lease
/// lifetime is admitted, which comes after readiness.
fn serve_pool(url: &str) -> Arc<Pool> {
    let pool = Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-readiness-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )
    .expect("build the serve pool");
    pool.revoke_fence();
    Arc::new(pool)
}

fn reader(url: &str, home: &Path) -> StoredConfigReader {
    let pool = serve_pool(url);
    StoredConfigReader::new(pool.clone(), SecretStore::new(pool, home.to_path_buf()))
}

fn block_on<T>(future: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build a runtime")
        .block_on(future)
}

/// One read through a fresh reader.
fn read(url: &str, home: &Path) -> Result<ReadinessConfig> {
    block_on(reader(url, home).read())
}

fn failure(result: &Result<ReadinessConfig>) -> Option<String> {
    result.as_ref().err().map(ToString::to_string)
}

/// Every log record of the process that the daemon's log can write (DEBUG and above; the daemon
/// drops TRACE records), each its level, target and every field.
fn logs() -> &'static Mutex<Vec<String>> {
    static LOGS: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
    LOGS.get_or_init(|| {
        let subscriber = tracing_subscriber::Registry::default().with(Capture);
        let _ = tracing::subscriber::set_global_default(subscriber);
        Mutex::default()
    })
}

fn captured() -> String {
    captured_since(0)
}

/// How many records the capture holds, to window the records a later step emits.
fn log_mark() -> usize {
    logs().lock().unwrap_or_else(PoisonError::into_inner).len()
}

/// The records captured after `mark`.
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
        let metadata = event.metadata();
        if *metadata.level() == tracing::Level::TRACE {
            return;
        }
        let mut fields = Fields::default();
        event.record(&mut fields);
        logs()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(format!(
                "{} {}{}",
                metadata.level(),
                metadata.target(),
                fields.0
            ));
    }
}

/// Probes that count their calls and answer from fixed outcomes.
struct CountingProbes {
    calls: AtomicUsize,
    postgres: bool,
    qdrant: bool,
    falkor: bool,
}

impl CountingProbes {
    fn new(postgres: bool, qdrant: bool, falkor: bool) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            postgres,
            qdrant,
            falkor,
        }
    }

    fn healthy() -> Self {
        Self::new(true, true, true)
    }

    fn count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl ReadinessProbes for CountingProbes {
    fn postgres(&self) -> impl Future<Output = Result<bool, ProbeError>> + Send {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let up = self.postgres;
        async move {
            if up {
                Ok(true)
            } else {
                Err(ProbeError::Pool(
                    gobby_core::postgres_pool::PoolError::AcquireTimeout,
                ))
            }
        }
    }

    fn qdrant(&self, _url: &str) -> impl Future<Output = bool> + Send {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let up = self.qdrant;
        async move { up }
    }

    fn falkor(&self, _config: &ReadinessConfig, _graph: &str) -> impl Future<Output = bool> + Send {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let up = self.falkor;
        async move { up }
    }
}

/// What the start runs: the read, then readiness over counting probes only when the read passed.
/// Returns the read's failure text and the probe count.
fn read_then_readiness(url: &str, home: &Path) -> (Option<String>, usize) {
    let probes = CountingProbes::healthy();
    let result = read(url, home);
    if let Ok(config) = &result {
        let _ = block_on(run_readiness_with_deadline(config, &probes, Duration::ZERO));
    }
    (failure(&result), probes.count())
}

#[cfg(unix)]
#[test]
fn stored_values_are_read_for_this_start() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    let home = home(Kek::Vector);
    let mut client = seeded(
        &run,
        &[
            (URL_KEY, &json_string("http://stored:6333")),
            (HOST_KEY, &json_string("h")),
            (PORT_KEY, "1234"),
            (GRAPH_KEY, &json_string("g")),
            (PASSWORD_KEY, &json_string("$secret:fixture")),
        ],
    )?;
    let first = read(run.url(), home.path());
    put(&mut client, URL_KEY, &json_string("http://changed:6333"))?;
    let second = read(run.url(), home.path());
    let fields = |result: &Result<ReadinessConfig>| {
        result.as_ref().ok().map(|config| {
            (
                config.qdrant_url.clone(),
                config.falkor_host.clone(),
                config.falkor_port,
                config.graph.clone(),
            )
        })
    };

    assert_eq!(
        (fields(&first), fields(&second).and_then(|fields| fields.0)),
        (
            Some((
                Some("http://stored:6333".to_owned()),
                "h".to_owned(),
                1234,
                "g".to_owned()
            )),
            Some("http://changed:6333".to_owned())
        ),
        "each read takes the stored values, and a changed row reads as the new value"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn password_reference_opens_through_the_secret_store() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    let home = home(Kek::Vector);
    seeded(&run, &[(PASSWORD_KEY, &json_string("$secret:  FiXture  "))])?;
    let result = read(run.url(), home.path());
    let password = result
        .as_ref()
        .ok()
        .and_then(|config| config.falkor_password.as_ref())
        .map(|secret| secret.expose().to_owned());

    assert_eq!(
        password,
        Some(text(&vector(), "secret_plaintext")),
        "a padded, mixed-case reference opens the stored secret"
    );
    Ok(())
}

#[test]
fn plain_password_is_refused_with_pythons_text() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    let home = home(Kek::Vector);
    seeded(&run, &[(PASSWORD_KEY, &json_string("hunter2"))])?;
    let error = failure(&read(run.url(), home.path()));

    assert_eq!(
        error.as_deref(),
        Some("Secret configuration key 'databases.falkordb.password' has no reference"),
        "a plain password is refused"
    );
    assert!(
        !error.unwrap_or_default().contains("hunter2"),
        "the error does not print the stored value"
    );
    Ok(())
}

#[test]
fn empty_reference_is_refused_with_pythons_text() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    let home = home(Kek::Vector);
    seeded(&run, &[(PASSWORD_KEY, &json_string("$secret:"))])?;

    assert_eq!(
        failure(&read(run.url(), home.path())).as_deref(),
        Some("Secret configuration key 'databases.falkordb.password' has an empty reference"),
        "a reference with no name is refused"
    );
    Ok(())
}

#[test]
fn missing_secret_row_reads_as_no_password() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    let home = home(Kek::Vector);
    seeded(
        &run,
        &[
            (PASSWORD_KEY, &json_string("$secret:absent")),
            (HOST_KEY, &json_string("h")),
        ],
    )?;
    let result = read(run.url(), home.path());
    let fields = result
        .as_ref()
        .ok()
        .map(|config| (config.falkor_password.is_none(), config.falkor_host.clone()));

    assert_eq!(
        fields,
        Some((true, "h".to_owned())),
        "a reference with no secret row is an absent password"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn unseal_failure_fails_with_the_fixed_text() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    let home = home(Kek::Wrong);
    seeded(&run, &[(PASSWORD_KEY, &json_string("$secret:fixture"))])?;
    let mark = log_mark();
    let error = failure(&read(run.url(), home.path()));
    let logs = captured_since(mark);

    assert_eq!(
        (
            error.as_deref(),
            logs.contains(
                "readiness: FalkorDB password reference could not be opened \
                 (secret key unavailable)"
            )
        ),
        (Some(UNSEAL_FAILED), true),
        "an unseal failure is a fixed text, not a default and not an absent password, and the \
         log records its class: {logs}"
    );
    for secret in [text(&vector(), "encrypted_secret"), wrong_kek()] {
        assert!(
            !error.as_deref().unwrap_or_default().contains(&secret) && !logs.contains(&secret),
            "neither the error nor the log holds the ciphertext or the key file's contents"
        );
    }
    Ok(())
}

#[test]
fn missing_config_state_row_is_an_error() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    let home = home(Kek::Vector);
    let mut client = seeded(&run, &[(URL_KEY, &json_string("http://stored:6333"))])?;
    client.execute("DELETE FROM config_state", &[])?;

    assert_eq!(
        failure(&read(run.url(), home.path())).as_deref(),
        Some("Configuration revision state is missing"),
        "a hub with no revision row cannot be read"
    );
    Ok(())
}

/// The baseline's two idempotent role statements and nothing else, under the `pg_authid`
/// lock the schema runner takes before the baseline. Roles are cluster-wide, so that lock
/// keeps this setup and a concurrent baseline in turn.
fn runtime_role_only(run: &RunDatabase) -> Result<()> {
    let baseline = gobby_core::schema::BASELINE_SQL;
    let roles = section(baseline, "DO $roles$", "$roles$;")?;
    let membership = section(baseline, "DO $runtime_membership$", "$runtime_membership$;")?;
    let mut client = connect_readwrite_without_grant(run.url())?;
    let mut transaction = client.transaction()?;
    transaction.batch_execute("LOCK TABLE pg_catalog.pg_authid IN SHARE ROW EXCLUSIVE MODE")?;
    transaction.batch_execute(roles)?;
    transaction.batch_execute(membership)?;
    transaction.commit()?;
    Ok(())
}

/// The text of `sql` from `start` through the end of the first `end` after it.
fn section<'a>(sql: &'a str, start: &str, end: &str) -> Result<&'a str> {
    let from = sql
        .find(start)
        .context("the baseline holds the statement")?;
    let length = sql[from..]
        .find(end)
        .context("the statement is terminated")?
        + end.len();
    Ok(&sql[from..from + length])
}

#[test]
fn missing_config_tables_fail_readiness_with_the_fixed_text() -> Result<()> {
    let _ = logs();
    let Some(run) = empty_database() else {
        return Ok(());
    };
    let home = home(Kek::Vector);
    runtime_role_only(&run)?;
    let schema_mark = log_mark();
    let schema_error = failure(&read(run.url(), home.path()));
    let schema_logs = captured_since(schema_mark);
    let absent_name = format!("{}_absent", run.name().context("a named run database")?);
    let absent_url = run.url().replacen(
        &format!("/{}", run.name().context("a named run database")?),
        &format!("/{absent_name}"),
        1,
    );
    let pool_mark = log_mark();
    let pool_error = failure(&read(&absent_url, home.path()));
    let pool_logs = captured_since(pool_mark);

    assert_eq!(
        (schema_error.as_deref(), pool_error.as_deref()),
        (
            Some("hub schema is missing or unreadable; run gobby start"),
            Some("configuration read failed; see the daemon log")
        ),
        "a missing table is the schema text; a refused database is the generic text"
    );
    assert!(
        schema_logs.contains("readiness: configuration read failed (SQLSTATE 42P01)")
            && pool_logs.contains("readiness: configuration read failed (pool unavailable)"),
        "each read's own log records name its class: {schema_logs} / {pool_logs}"
    );
    let texts = [
        schema_error.unwrap_or_default(),
        pool_error.unwrap_or_default(),
        schema_logs,
        pool_logs,
    ];
    for driver_text in [
        "does not exist",
        "config_state",
        absent_name.as_str(),
        "SQLSTATE 3D000",
    ] {
        assert!(
            texts.iter().all(|text| !text.contains(driver_text)),
            "no error or log record holds the driver's text `{driver_text}`"
        );
    }
    Ok(())
}

/// What a start shows for one present value: the read's failure text, the probe count, whether
/// the log names the key, and whether the error or the log shows the value.
#[derive(Debug, PartialEq)]
struct Refusal {
    error: Option<String>,
    probes: usize,
    key_logged: bool,
    value_shown: bool,
}

/// The refusal a start reaches for `rows` beside a password reference whose unseal would fail
/// (the home's key file is not the vector's), or `None` when no test hub is configured.
fn refusal_for(rows: &[(&str, String)], key: &str, value: &str) -> Option<Refusal> {
    let run = run_database()?;
    let home = home(Kek::Wrong);
    let reference = json_string("$secret:fixture");
    let mut all = vec![(PASSWORD_KEY, reference.as_str())];
    all.extend(rows.iter().map(|(key, raw)| (*key, raw.as_str())));
    seeded(&run, &all).expect("seed the run database");
    let mark = log_mark();
    let (error, probes) = read_then_readiness(run.url(), home.path());
    let logs = captured_since(mark);
    let value_shown = !value.is_empty()
        && (error.as_deref().unwrap_or_default().contains(value) || logs.contains(value));
    Some(Refusal {
        error,
        probes,
        key_logged: logs.contains(key),
        value_shown,
    })
}

/// The refusal before any unseal and any probe: `error`, no probe, the key logged, the value not
/// shown.
fn refused(error: &str) -> Refusal {
    Refusal {
        error: Some(error.to_owned()),
        probes: 0,
        key_logged: true,
        value_shown: false,
    }
}

#[test]
fn configured_blank_falkor_host_fails_before_unseal_and_probe() {
    let Some(refusal) = refusal_for(&[(HOST_KEY, json_string("  "))], HOST_KEY, "") else {
        return;
    };

    assert_eq!(
        refusal,
        refused(FALKOR_INVALID),
        "a blank host is refused before the unseal and before any host is contacted"
    );
}

#[test]
fn configured_falkor_host_that_is_not_bare_fails_before_unseal_and_probe() {
    let cases = [
        ("u:sentinel-pass-91ab@h", SENTINEL_PASSWORD),
        ("redis://sentinel-scheme-h", "sentinel-scheme-h"),
        ("h/sentinel-path-h", "sentinel-path-h"),
        ("h?sentinel-query-3d", SENTINEL_QUERY),
        ("h sentinel-space-h", "sentinel-space-h"),
    ];
    let mut refusals = Vec::new();
    for (host, fragment) in cases {
        let rows = [(HOST_KEY, json_string(host))];
        let Some(refusal) = refusal_for(&rows, HOST_KEY, fragment) else {
            return;
        };
        refusals.push(refusal);
    }

    assert_eq!(
        refusals,
        (0..cases.len())
            .map(|_| refused(FALKOR_INVALID))
            .collect::<Vec<_>>(),
        "a host with userinfo, a scheme, a path, a query or whitespace is refused with the fixed \
         text before the unseal and before any probe, and its value is never shown"
    );
}

#[test]
fn configured_falkor_host_with_a_port_scheme_or_malformed_name_fails_before_unseal_and_probe() {
    let cases = [
        ("sentinel-port-h:6379", "sentinel-port-h"),
        ("redis:sentinel-opaque-h", "sentinel-opaque-h"),
        ("a..sentinel-label-h", "sentinel-label-h"),
        ("-sentinel-dash-h", "sentinel-dash-h"),
        ("[sentinel::1]", "sentinel::1"),
    ];
    let mut refusals = Vec::new();
    for (host, fragment) in cases {
        let rows = [(HOST_KEY, json_string(host))];
        let Some(refusal) = refusal_for(&rows, HOST_KEY, fragment) else {
            return;
        };
        refusals.push(refusal);
    }

    assert_eq!(
        refusals,
        (0..cases.len())
            .map(|_| refused(FALKOR_INVALID))
            .collect::<Vec<_>>(),
        "a host with a port, an opaque scheme, an empty label, a leading dash or brackets is \
         refused with the fixed text before the unseal and before any probe, and its value is \
         never shown"
    );
}

#[test]
fn configured_marker_falkor_port_fails_before_unseal_and_probe() {
    let rows = [(PORT_KEY, json_string("$secret:falkordb_port"))];
    let Some(refusal) = refusal_for(&rows, PORT_KEY, "falkordb_port") else {
        return;
    };

    assert_eq!(
        refusal,
        refused(FALKOR_INVALID),
        "a marker port is refused before the unseal and before any host is contacted"
    );
}

#[test]
fn configured_unparseable_falkor_port_fails_before_unseal_and_probe() {
    let rows = [(PORT_KEY, json_string("sixteen"))];
    let Some(refusal) = refusal_for(&rows, PORT_KEY, "sixteen") else {
        return;
    };

    assert_eq!(
        refusal,
        refused(FALKOR_INVALID),
        "an unparseable port is refused before the unseal and before any host is contacted"
    );
}

#[test]
fn configured_blank_or_marker_falkor_graph_name_fails_before_unseal_and_probe() {
    let cases = [
        ("null".to_owned(), ""),
        (json_string("  "), ""),
        (
            json_string(&format!("$secret:{GRAPH_MARKER_NAME}")),
            GRAPH_MARKER_NAME,
        ),
    ];
    let mut refusals = Vec::new();
    for (raw, value) in cases {
        let Some(refusal) = refusal_for(&[(GRAPH_KEY, raw)], GRAPH_KEY, value) else {
            return;
        };
        refusals.push(refusal);
    }

    assert_eq!(
        refusals,
        [
            refused(FALKOR_INVALID),
            refused(FALKOR_INVALID),
            refused(FALKOR_INVALID)
        ],
        "a null, blank or marker graph name is refused before the unseal and before any probe"
    );
}

#[test]
fn revision_outside_the_safe_domain_is_refused() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    let home = home(Kek::Vector);
    let mut client = seeded(&run, &[(URL_KEY, &json_string("http://stored:6333"))])?;
    let mut errors = Vec::new();
    for revision in [1_i64 << 53, -1] {
        client.execute(
            "UPDATE config_state SET revision = $1 WHERE id = true",
            &[&revision],
        )?;
        errors.push(failure(&read(run.url(), home.path())));
    }

    assert_eq!(
        errors,
        [
            Some("Configuration revision is outside the safe domain: 9007199254740992".to_owned()),
            Some("Configuration revision is outside the safe domain: -1".to_owned())
        ],
        "a revision above 2^53 - 1 or below zero is refused with Python's text"
    );
    Ok(())
}

#[test]
fn configured_null_qdrant_url_fails_before_unseal_and_probe() {
    let cases = [
        ("null".to_owned(), ""),
        (json_string("  "), ""),
        (json_string("$secret:qdrant_url"), "qdrant_url"),
    ];
    let mut refusals = Vec::new();
    for (raw, value) in cases {
        let Some(refusal) = refusal_for(&[(URL_KEY, raw)], URL_KEY, value) else {
            return;
        };
        refusals.push(refusal);
    }

    assert_eq!(
        refusals,
        [
            refused(QDRANT_INVALID),
            refused(QDRANT_INVALID),
            refused(QDRANT_INVALID)
        ],
        "a null, blank or marker URL is refused before the unseal and before any probe"
    );
}

#[test]
fn stored_boolean_test_mode_skips_before_any_unseal() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    let home = home(Kek::Wrong);
    seeded(
        &run,
        &[
            (TEST_MODE_KEY, "true"),
            (PASSWORD_KEY, &json_string("$secret:fixture")),
        ],
    )?;
    let probes = CountingProbes::healthy();
    let result = read(run.url(), home.path());
    let readiness = result
        .as_ref()
        .ok()
        .map(|config| block_on(run_readiness(config, &probes)));

    assert_eq!(
        (
            result.as_ref().ok().map(|config| config.test_mode),
            readiness,
            probes.count()
        ),
        (Some(true), Some(Ok(())), 0),
        "a stored boolean true reads without an unseal and skips every probe"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn stored_string_test_mode_runs_the_check() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    let home = home(Kek::Vector);
    seeded(
        &run,
        &[
            (TEST_MODE_KEY, &json_string("true")),
            (PASSWORD_KEY, &json_string("$secret:fixture")),
        ],
    )?;
    let probes = CountingProbes::healthy();
    let result = read(run.url(), home.path());
    let readiness = result
        .as_ref()
        .ok()
        .map(|config| block_on(run_readiness(config, &probes)));

    assert_eq!(
        (
            result.as_ref().ok().map(|config| config.test_mode),
            readiness,
            probes.count()
        ),
        (
            Some(false),
            Some(Err(
                "Qdrant configuration is missing; run `gobby install`".to_owned()
            )),
            0
        ),
        "a stored string \"true\" does not skip, so the missing URL fails the check"
    );
    Ok(())
}

#[test]
fn dollar_brace_is_not_expanded() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    let home = home(Kek::Vector);
    // The Qdrant URL is free text read through the configuration resolver, so this
    // exercises the path an expansion would be added on.
    seeded(&run, &[(URL_KEY, &json_string("${HOME}"))])?;
    let result = read(run.url(), home.path());

    assert_eq!(
        result
            .as_ref()
            .ok()
            .and_then(|config| config.qdrant_url.clone()),
        Some("${HOME}".to_owned()),
        "a stored value is used as written"
    );
    Ok(())
}

#[test]
fn the_active_state_row_is_never_read() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    let home = home(Kek::Vector);
    let mut client = seeded(&run, &[(URL_KEY, &json_string("http://stored:6333"))])?;
    client.execute(
        "INSERT INTO config_active_state (deployment_token, revision, state) \
         VALUES ('fixture', 7, $1::text::jsonb)",
        &[&r#"{"databases": {"qdrant": {"url": "http://active:6333"}}}"#],
    )?;
    let result = read(run.url(), home.path());

    assert_eq!(
        result
            .as_ref()
            .ok()
            .and_then(|config| config.qdrant_url.clone()),
        Some("http://stored:6333".to_owned()),
        "readiness reads config_store, never the active state"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn readiness_never_shows_credentials_userinfo_or_query() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    let plaintext = text(&vector(), "secret_plaintext");
    let home = home(Kek::Vector);
    let qdrant_url = "http://u:sentinel-pass-91ab@127.0.0.1:1/?api-key=sentinel-query-3d";
    seeded(
        &run,
        &[
            (PASSWORD_KEY, &json_string("$secret:fixture")),
            ("databases.qdrant.api_key", &json_string(SENTINEL_KEY)),
            (URL_KEY, &json_string(qdrant_url)),
        ],
    )?;
    let first = read(run.url(), home.path());

    assert_eq!(
        first
            .as_ref()
            .ok()
            .and_then(|config| config.falkor_password.as_ref())
            .map(|secret| secret.expose().to_owned()),
        Some(plaintext.clone()),
        "the read opens the stored password"
    );
    let mut texts = Vec::new();
    if let Ok(config) = &first {
        for probes in [
            CountingProbes::new(false, true, true),
            CountingProbes::new(true, false, true),
            CountingProbes::new(true, true, false),
        ] {
            let result = block_on(run_readiness_with_deadline(config, &probes, Duration::ZERO));
            texts.push(format!("{result:?}"));
        }
        texts.push(format!("{config:?}"));
    }
    let wrong_home = self::home(Kek::Wrong);
    texts.push(failure(&read(run.url(), wrong_home.path())).unwrap_or_default());
    texts.push(format!("{:?}", RedactedSecret::new(plaintext.clone())));
    texts.push(format!(
        "{:?}",
        ProbeError::Pool(
            gobby_core::postgres_pool::PoolError::InvalidApplicationName(qdrant_url.to_owned())
        )
    ));
    texts.push(captured());

    for text in &texts {
        for secret in [
            plaintext.as_str(),
            SENTINEL_KEY,
            SENTINEL_PASSWORD,
            SENTINEL_QUERY,
        ] {
            assert!(
                !text.contains(secret),
                "`{secret}` reached a failure text, a Debug output or the log: {text}"
            );
        }
    }
    Ok(())
}

/// A loopback port nothing listens on: a listener bound and dropped.
fn refused_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
    let port = listener.local_addr().expect("local addr").port();
    drop(listener);
    port
}

/// A loopback listener that answers 200 to every request for 30 s.
fn healthy_qdrant() -> u16 {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind the Qdrant listener");
    let port = listener.local_addr().expect("local addr").port();
    listener.set_nonblocking(true).expect("nonblocking");
    std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while std::time::Instant::now() < deadline {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            };
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut request = [0_u8; 4096];
            let _ = stream.read(&mut request);
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
        }
    });
    port
}

#[test]
fn production_probe_failures_carry_fixed_text() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    let qdrant_port = refused_port();
    let falkor_port = refused_port();
    let sentinel_qdrant =
        format!("http://u:sentinel-pass-91ab@127.0.0.1:{qdrant_port}/?api-key=sentinel-query-3d");
    let config = |qdrant_url: String| ReadinessConfig {
        test_mode: false,
        qdrant_url: Some(qdrant_url),
        falkor_host: "127.0.0.1".to_owned(),
        falkor_port,
        falkor_password: Some(RedactedSecret::new(SENTINEL_PASSWORD.to_owned())),
        graph: "gobby_kg".to_owned(),
    };
    let probes = ProductionProbes::new(serve_pool(run.url()));
    let deadline = Duration::from_secs(2);
    let qdrant_failure = block_on(run_readiness_with_deadline(
        &config(sentinel_qdrant),
        &probes,
        deadline,
    ));
    let healthy = format!(
        "http://u:sentinel-pass-91ab@127.0.0.1:{}/?api-key=sentinel-query-3d",
        healthy_qdrant()
    );
    let falkor_failure = block_on(run_readiness_with_deadline(
        &config(healthy),
        &probes,
        deadline,
    ));
    let logs = captured();

    assert_eq!(
        (qdrant_failure.clone(), falkor_failure.clone()),
        (
            Err(format!(
                "Qdrant is not healthy at http://127.0.0.1:{qdrant_port}/"
            )),
            Err(format!(
                "FalkorDB authentication or PING failed at 127.0.0.1:{falkor_port}"
            ))
        ),
        "each production probe failure is its fixed text"
    );
    for text in [
        format!("{qdrant_failure:?}"),
        format!("{falkor_failure:?}"),
        logs,
    ] {
        for leak in [
            SENTINEL_PASSWORD,
            SENTINEL_QUERY,
            "os error",
            "Connection refused",
        ] {
            assert!(
                !text.contains(leak),
                "`{leak}` reached a failure text or the log: {text}"
            );
        }
    }
    Ok(())
}
