//! The readiness loop over counting fake probes on a paused clock, and the pure helpers it is
//! built from.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use deadpool_postgres::HookError;
use deadpool_postgres::tokio_postgres::error::SqlState;
use deadpool_postgres::tokio_postgres::{self, NoTls};
use gobby_core::postgres_pool::PoolError;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{
    ProbeError, ReadinessConfig, ReadinessProbes, RedactedSecret, check_present_values,
    postgres_error_class, run_readiness, stored_test_mode,
};
use crate::startup::progress;

/// A credential no failure text may carry.
const SENTINEL_PASSWORD: &str = "sentinel-pass-91ab";
/// A URL query value no failure text may carry.
const SENTINEL_QUERY: &str = "sentinel-query-3d";
/// A database URL holding both sentinels.
const SENTINEL_URL: &str = "postgresql://u:sentinel-pass-91ab@h/db?sslpassword=sentinel-query-3d";

const QDRANT_MISSING: &str = "Qdrant configuration is missing; run `gobby install`";
const FALKOR_MISSING: &str = "FalkorDB credentials are missing; run `gobby install`";

type PgAnswer = Box<dyn Fn(usize) -> Result<bool, ProbeError> + Send + Sync>;
type Healthy = Box<dyn Fn(usize) -> bool + Send + Sync>;

/// Answers each probe from a function of its call number and records every call in order.
struct FakeProbes {
    pg: PgAnswer,
    qdrant: Healthy,
    falkor: Healthy,
    calls: Mutex<Vec<&'static str>>,
    qdrant_urls: Mutex<Vec<String>>,
    pg_calls: AtomicUsize,
    qdrant_calls: AtomicUsize,
    falkor_calls: AtomicUsize,
}

impl FakeProbes {
    fn healthy() -> Self {
        Self {
            pg: Box::new(|_| Ok(true)),
            qdrant: Box::new(|_| true),
            falkor: Box::new(|_| true),
            calls: Mutex::default(),
            qdrant_urls: Mutex::default(),
            pg_calls: AtomicUsize::new(0),
            qdrant_calls: AtomicUsize::new(0),
            falkor_calls: AtomicUsize::new(0),
        }
    }

    fn with_pg(
        mut self,
        pg: impl Fn(usize) -> Result<bool, ProbeError> + Send + Sync + 'static,
    ) -> Self {
        self.pg = Box::new(pg);
        self
    }

    fn with_qdrant(mut self, qdrant: impl Fn(usize) -> bool + Send + Sync + 'static) -> Self {
        self.qdrant = Box::new(qdrant);
        self
    }

    fn with_falkor(mut self, falkor: impl Fn(usize) -> bool + Send + Sync + 'static) -> Self {
        self.falkor = Box::new(falkor);
        self
    }

    fn calls(&self) -> Vec<&'static str> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn probe_count(&self) -> usize {
        self.calls().len()
    }

    fn pg_attempts(&self) -> usize {
        self.pg_calls.load(Ordering::SeqCst)
    }

    fn qdrant_urls(&self) -> Vec<String> {
        self.qdrant_urls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn record(&self, name: &'static str) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(name);
    }
}

impl ReadinessProbes for FakeProbes {
    fn postgres(&self) -> impl Future<Output = Result<bool, ProbeError>> + Send {
        self.record("pg");
        let call = self.pg_calls.fetch_add(1, Ordering::SeqCst);
        let answer = (self.pg)(call);
        async move { answer }
    }

    fn qdrant(&self, url: &str) -> impl Future<Output = bool> + Send {
        self.record("qdrant");
        self.qdrant_urls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(url.to_owned());
        let call = self.qdrant_calls.fetch_add(1, Ordering::SeqCst);
        let answer = (self.qdrant)(call);
        async move { answer }
    }

    fn falkor(&self, _config: &ReadinessConfig, _graph: &str) -> impl Future<Output = bool> + Send {
        self.record("falkor");
        let call = self.falkor_calls.fetch_add(1, Ordering::SeqCst);
        let answer = (self.falkor)(call);
        async move { answer }
    }
}

/// A complete configuration: a Qdrant URL, a FalkorDB host, port, password and graph.
fn config() -> ReadinessConfig {
    ReadinessConfig {
        test_mode: false,
        qdrant_url: Some("http://q:6333/".to_owned()),
        falkor_host: "h".to_owned(),
        falkor_port: 1234,
        falkor_password: Some(RedactedSecret::new("falkor-password".to_owned())),
        graph: "g".to_owned(),
    }
}

fn with_url(url: &str) -> ReadinessConfig {
    ReadinessConfig {
        qdrant_url: Some(url.to_owned()),
        ..config()
    }
}

fn pool_timeout(_: usize) -> Result<bool, ProbeError> {
    Err(ProbeError::Pool(PoolError::AcquireTimeout))
}

/// Runs readiness and returns its result with the virtual time it took.
async fn timed(config: &ReadinessConfig, probes: &FakeProbes) -> (Result<(), String>, Duration) {
    let started = tokio::time::Instant::now();
    let result = run_readiness(config, probes).await;
    (result, started.elapsed())
}

/// A driver error with no SQLSTATE: a connect to a loopback port nothing listens on.
async fn refused_connect_error() -> tokio_postgres::Error {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
    let port = listener.local_addr().expect("local addr").port();
    drop(listener);
    let target = format!("host=127.0.0.1 port={port} user=nobody dbname=nothing connect_timeout=2");
    match tokio_postgres::connect(&target, NoTls).await {
        Ok(_) => panic!("a dropped loopback listener accepted a PostgreSQL connection"),
        Err(error) => error,
    }
}

#[tokio::test(start_paused = true)]
async fn test_mode_true_runs_no_probe() {
    let probes = FakeProbes::healthy().with_pg(pool_timeout);
    let skipped = ReadinessConfig {
        test_mode: true,
        qdrant_url: None,
        falkor_password: None,
        ..config()
    };
    let (result, elapsed) = timed(&skipped, &probes).await;

    assert_eq!(
        (result, probes.probe_count(), elapsed),
        (Ok(()), 0, Duration::ZERO),
        "test_mode skips the whole check"
    );
}

#[tokio::test(start_paused = true)]
async fn test_mode_must_be_boolean_true() {
    let raw = [
        Some("true"),
        Some("\"true\""),
        Some("\"yes\""),
        Some("1"),
        Some("TRUE"),
        None,
    ];
    let read: Vec<bool> = raw.iter().map(|value| stored_test_mode(*value)).collect();
    let probes = FakeProbes::healthy();
    let (result, _) = timed(&config(), &probes).await;

    assert_eq!(
        (read, result, probes.pg_attempts()),
        (vec![true, false, false, false, false, false], Ok(()), 1),
        "only the JSON boolean true skips, and a false test_mode runs one passing attempt"
    );
}

#[tokio::test(start_paused = true)]
async fn missing_qdrant_url_fails_at_once_with_pythons_message() {
    let probes = FakeProbes::healthy();
    let missing = ReadinessConfig {
        qdrant_url: None,
        ..config()
    };
    let (result, elapsed) = timed(&missing, &probes).await;

    assert_eq!(
        (result, probes.probe_count(), elapsed),
        (Err(QDRANT_MISSING.to_owned()), 0, Duration::ZERO),
        "no probe and no sleep before the pre-check fails"
    );
}

#[tokio::test(start_paused = true)]
async fn missing_falkor_password_fails_at_once() {
    let probes = FakeProbes::healthy();
    let absent = ReadinessConfig {
        falkor_password: None,
        ..config()
    };
    let empty = ReadinessConfig {
        falkor_password: Some(RedactedSecret::new(String::new())),
        ..config()
    };
    let (absent_result, absent_elapsed) = timed(&absent, &probes).await;
    let (empty_result, empty_elapsed) = timed(&empty, &probes).await;

    assert_eq!(
        (
            absent_result,
            empty_result,
            probes.probe_count(),
            absent_elapsed + empty_elapsed
        ),
        (
            Err(FALKOR_MISSING.to_owned()),
            Err(FALKOR_MISSING.to_owned()),
            0,
            Duration::ZERO
        ),
        "an absent and an empty password each fail before any probe"
    );
}

#[tokio::test(start_paused = true)]
async fn postgres_error_retries_to_the_deadline_with_its_message() {
    let probes = FakeProbes::healthy().with_pg(pool_timeout);
    let (result, elapsed) = timed(&config(), &probes).await;

    assert_eq!(
        (result, probes.pg_attempts(), elapsed),
        (
            Err("Managed PostgreSQL readiness check failed: pool timeout".to_owned()),
            30,
            Duration::from_secs(30)
        ),
        "attempts at t=0..29, then the 30th error at the deadline"
    );
}

/// One backend message: its tag, its length and its body.
fn backend_message(tag: u8, body: &[u8]) -> Vec<u8> {
    let length = u32::try_from(body.len() + 4).expect("a short message");
    let mut message = vec![tag];
    message.extend_from_slice(&length.to_be_bytes());
    message.extend_from_slice(body);
    message
}

/// A loopback server that reads one startup message, writes `reply`, and holds the connection
/// open until the client closes it or 10 s pass.
async fn scripted_server(reply: Vec<u8>) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind the scripted server");
    let port = listener.local_addr().expect("local addr").port();
    tokio::spawn(async move {
        let serve = async move {
            let (mut stream, _) = listener.accept().await.ok()?;
            let mut length = [0_u8; 4];
            stream.read_exact(&mut length).await.ok()?;
            let body = usize::try_from(u32::from_be_bytes(length)).ok()?;
            let mut startup = vec![0_u8; body.saturating_sub(4)];
            stream.read_exact(&mut startup).await.ok()?;
            stream.write_all(&reply).await.ok()?;
            let mut rest = [0_u8; 256];
            while stream.read(&mut rest).await.ok()? > 0 {}
            Some(())
        };
        let _ = tokio::time::timeout(Duration::from_secs(10), serve).await;
    });
    port
}

/// Connects to a scripted server that writes `reply` after the startup message.
async fn scripted_connect(
    reply: Vec<u8>,
) -> Result<
    (
        tokio_postgres::Client,
        tokio_postgres::Connection<tokio_postgres::Socket, tokio_postgres::tls::NoTlsStream>,
    ),
    tokio_postgres::Error,
> {
    let port = scripted_server(reply).await;
    let target = format!(
        "host=127.0.0.1 port={port} user=nobody dbname=nothing sslmode=disable connect_timeout=5"
    );
    tokio_postgres::connect(&target, NoTls).await
}

/// A real server error with SQLSTATE `code`, whose message holds the sentinel URL.
async fn server_error(code: &str) -> tokio_postgres::Error {
    let mut fields = Vec::new();
    for (field, value) in [(b'S', "FATAL"), (b'C', code), (b'M', SENTINEL_URL)] {
        fields.push(field);
        fields.extend_from_slice(value.as_bytes());
        fields.push(0);
    }
    fields.push(0);
    match scripted_connect(backend_message(b'E', &fields)).await {
        Ok(_) => panic!("an error response completed the startup"),
        Err(error) => error,
    }
}

/// A real closed-client error: the startup completes, the connection is dropped unpolled, and
/// the next query fails.
async fn closed_client_error() -> tokio_postgres::Error {
    let mut reply = backend_message(b'R', &0_u32.to_be_bytes());
    reply.extend(backend_message(b'Z', b"I"));
    let (client, connection) = scripted_connect(reply)
        .await
        .expect("the scripted startup completes");
    drop(connection);
    match client.simple_query("SELECT 1").await {
        Ok(_) => panic!("a client whose connection was dropped ran a query"),
        Err(error) => error,
    }
}

#[tokio::test]
async fn postgres_error_text_is_a_fixed_class() {
    let refused = refused_connect_error().await;
    let closed = closed_client_error().await;
    let undefined_table = server_error(SqlState::UNDEFINED_TABLE.code()).await;
    let too_many = server_error(SqlState::TOO_MANY_CONNECTIONS.code()).await;
    assert_eq!(
        (
            closed.is_closed(),
            undefined_table.code().cloned(),
            too_many.code().cloned()
        ),
        (
            true,
            Some(SqlState::UNDEFINED_TABLE),
            Some(SqlState::TOO_MANY_CONNECTIONS)
        ),
        "the driver errors are a closed client and two server errors with their SQLSTATE"
    );
    let classes = [
        postgres_error_class(&ProbeError::Database(closed)),
        postgres_error_class(&ProbeError::Database(undefined_table)),
        postgres_error_class(&ProbeError::Database(too_many)),
        postgres_error_class(&ProbeError::Pool(PoolError::Unavailable {
            endpoint: SENTINEL_URL.to_owned(),
            source: refused,
        })),
        postgres_error_class(&ProbeError::Pool(PoolError::RuntimeRoleUnavailable {
            endpoint: SENTINEL_URL.to_owned(),
            source: HookError::message(SENTINEL_URL.to_owned()),
        })),
        postgres_error_class(&ProbeError::Pool(PoolError::AcquireTimeout)),
        postgres_error_class(&ProbeError::Pool(PoolError::Closed)),
        postgres_error_class(&ProbeError::Pool(PoolError::InvalidConfig(
            anyhow::anyhow!(SENTINEL_URL),
        ))),
        postgres_error_class(&ProbeError::Pool(PoolError::InvalidApplicationName(
            SENTINEL_URL.to_owned(),
        ))),
    ];
    let probes = FakeProbes::healthy().with_pg(|_| {
        Err(ProbeError::Pool(PoolError::InvalidConfig(anyhow::anyhow!(
            SENTINEL_URL
        ))))
    });
    let result = run_readiness_with_one_attempt(&probes).await;

    assert_eq!(
        (classes.to_vec(), result.clone()),
        (
            [
                "connection closed",
                "SQLSTATE 42P01",
                "SQLSTATE 53300",
                "pool unavailable",
                "runtime role unavailable",
                "pool timeout",
                "pool error",
                "pool error",
                "pool error",
            ]
            .map(str::to_owned)
            .to_vec(),
            Err("Managed PostgreSQL readiness check failed: pool error".to_owned())
        ),
        "each class is fixed text, whatever the error's Display holds"
    );
    let text = format!("{result:?} {classes:?}");
    assert!(
        !text.contains(SENTINEL_PASSWORD) && !text.contains(SENTINEL_QUERY),
        "the message carries no part of the error's URL: {text}"
    );
}

#[tokio::test(start_paused = true)]
async fn postgres_no_row_message() {
    let probes = FakeProbes::healthy().with_pg(|_| Ok(false));
    let (result, elapsed) = timed(&config(), &probes).await;

    assert_eq!(
        (result, elapsed),
        (
            Err("Managed PostgreSQL readiness check returned no result".to_owned()),
            Duration::from_secs(30)
        ),
        "no row fails every attempt until the deadline"
    );
}

#[tokio::test(start_paused = true)]
async fn qdrant_unhealthy_message_names_the_url() {
    let probes = FakeProbes::healthy().with_qdrant(|_| false);
    let (result, _) = timed(&with_url("http://q:6333/"), &probes).await;
    let first_url = probes.qdrant_urls().first().cloned();

    assert_eq!(
        (result, first_url),
        (
            Err("Qdrant is not healthy at http://q:6333/".to_owned()),
            Some("http://q:6333/".to_owned())
        ),
        "the message names the URL, and the probe gets the configured URL unchanged"
    );
}

#[tokio::test(start_paused = true)]
async fn qdrant_message_redacts_userinfo_and_query() {
    let configured =
        "http://u:sentinel-pass-91ab@q:6333/?api-key=sentinel-query-3d#sentinel-frag-2e";
    let probes = FakeProbes::healthy().with_qdrant(|_| false);
    let (result, _) = timed(&with_url(configured), &probes).await;
    let first_url = probes.qdrant_urls().first().cloned();

    assert_eq!(
        (result.clone(), first_url),
        (
            Err("Qdrant is not healthy at http://q:6333/".to_owned()),
            Some(configured.to_owned())
        ),
        "the message drops userinfo, query and fragment; the probe gets the configured URL"
    );
    let text = format!("{result:?}");
    for sentinel in [SENTINEL_PASSWORD, SENTINEL_QUERY, "sentinel-frag-2e"] {
        assert!(!text.contains(sentinel), "{sentinel} leaked: {text}");
    }
}

#[tokio::test(start_paused = true)]
async fn qdrant_schemeless_value_is_never_echoed() {
    let mut results = Vec::new();
    for configured in ["u:sentinel-pass-91ab@q:6333", "q:6333", "::not a url::"] {
        let probes = FakeProbes::healthy().with_qdrant(|_| false);
        results.push(timed(&with_url(configured), &probes).await.0);
    }

    assert_eq!(
        results,
        vec![Err("Qdrant is not healthy at <redacted Qdrant URL>".to_owned()); 3],
        "a value that is not an http or https URL with a host is never printed"
    );
}

#[tokio::test(start_paused = true)]
async fn falkor_failure_message_names_host_and_port() {
    let probes = FakeProbes::healthy().with_falkor(|_| false);
    let (result, _) = timed(&config(), &probes).await;

    assert_eq!(
        result,
        Err("FalkorDB authentication or PING failed at h:1234".to_owned()),
        "the message names the configured host and port"
    );
}

/// One FalkorDB host per refused shape: userinfo, a scheme, a path, a query, whitespace, a
/// fragment, a backslash and a control character. Each carries a fragment no output may show.
const NOT_BARE_HOSTS: [(&str, &str); 8] = [
    ("u:sentinel-pass-91ab@h", "sentinel-pass-91ab"),
    ("redis://sentinel-scheme-h", "sentinel-scheme-h"),
    ("h/sentinel-path-h", "sentinel-path-h"),
    ("h?sentinel-query-3d", "sentinel-query-3d"),
    ("h sentinel-space-h", "sentinel-space-h"),
    ("h#sentinel-fragment-h", "sentinel-fragment-h"),
    ("h\\sentinel-backslash-h", "sentinel-backslash-h"),
    ("h\u{1}sentinel-control-h", "sentinel-control-h"),
];

#[test]
fn falkor_host_that_is_not_a_bare_host_is_refused_by_the_pre_check() {
    let refusals: Vec<Result<(), &str>> = NOT_BARE_HOSTS
        .iter()
        .map(|(host, _)| {
            let value = BTreeMap::from([(
                "databases.falkordb.host".to_owned(),
                Some((*host).to_owned()),
            )]);
            check_present_values(&value)
        })
        .collect();

    assert_eq!(
        refusals,
        vec![Err("FalkorDB configuration is invalid"); NOT_BARE_HOSTS.len()],
        "a host with userinfo, a scheme, a path, a query, whitespace, a fragment, a backslash or \
         a control character is refused"
    );
}

#[tokio::test(start_paused = true)]
async fn invalid_falkor_host_prints_fixed_text_in_debug_and_failure() {
    let mut outcomes = Vec::new();
    for (host, fragment) in NOT_BARE_HOSTS {
        let invalid = ReadinessConfig {
            falkor_host: host.to_owned(),
            ..config()
        };
        let probes = FakeProbes::healthy().with_falkor(|_| false);
        let (result, _) = timed(&invalid, &probes).await;
        let debug = format!("{invalid:?}");
        let shown = debug.contains(fragment) || format!("{result:?}").contains(fragment);
        outcomes.push((
            result,
            probes.probe_count(),
            debug.contains(r#"falkor_host: "<invalid FalkorDB host>""#),
            shown,
        ));
    }

    assert_eq!(
        outcomes,
        vec![
            (
                Err("FalkorDB configuration is invalid".to_owned()),
                0,
                true,
                false
            );
            NOT_BARE_HOSTS.len()
        ],
        "an invalid host fails with the fixed text before any probe, its Debug prints a fixed \
         placeholder, and neither shows the configured value"
    );
}

/// A DNS label of `length` ASCII letters.
fn label(length: usize) -> String {
    "a".repeat(length)
}

/// A dotted name of exactly `length` characters (at least one) whose labels each have 1 to 63
/// characters.
fn name_of_length(length: usize) -> String {
    let mut name = String::new();
    while length - name.len() > 63 {
        // Leave at least one character for the label after the dot.
        let take = (length - name.len() - 2).min(63);
        name.push_str(&label(take));
        name.push('.');
    }
    let last = length - name.len();
    name.push_str(&label(last));
    name
}

#[test]
fn name_of_length_keeps_every_label_between_one_and_sixty_three_characters() {
    let off: Vec<(usize, usize, Vec<usize>)> = (1..=300)
        .map(|length| {
            let name = name_of_length(length);
            let labels: Vec<usize> = name.split('.').map(str::len).collect();
            (length, name.len(), labels)
        })
        .filter(|(length, actual, labels)| {
            actual != length || labels.iter().any(|label| !(1..=63).contains(label))
        })
        .collect();
    assert_eq!(
        off,
        Vec::<(usize, usize, Vec<usize>)>::new(),
        "every length from 1 to 300 gives a name of that length with labels of 1 to 63 characters"
    );
    assert_eq!(
        (
            name_of_length(253)
                .split('.')
                .map(str::len)
                .collect::<Vec<_>>(),
            name_of_length(254)
                .split('.')
                .map(str::len)
                .collect::<Vec<_>>(),
        ),
        (vec![63, 63, 63, 61], vec![63, 63, 63, 62]),
        "the refused and accepted name lengths keep their label shapes"
    );
}

#[test]
fn falkor_host_check_refuses_host_and_port_schemes_and_malformed_names() {
    let refused = [
        "localhost:6379".to_owned(),
        "redis:x".to_owned(),
        "redis://h".to_owned(),
        "a..b".to_owned(),
        "-a".to_owned(),
        "a-.b".to_owned(),
        ".".to_owned(),
        "a.b..".to_owned(),
        format!("{}.b", label(64)),
        name_of_length(254),
        "h\u{e9}te".to_owned(),
        "[::1]".to_owned(),
        "[::1]:6379".to_owned(),
        "127.0.0.1:6379".to_owned(),
    ];
    let outcomes: Vec<(String, Result<(), &str>)> = refused
        .iter()
        .map(|host| {
            let value =
                BTreeMap::from([("databases.falkordb.host".to_owned(), Some(host.clone()))]);
            (host.clone(), check_present_values(&value))
        })
        .collect();

    assert_eq!(
        outcomes,
        refused
            .iter()
            .map(|host| (host.clone(), Err("FalkorDB configuration is invalid")))
            .collect::<Vec<_>>(),
        "a host with a port, a scheme, brackets, an empty label, a label that starts or ends \
         with '-', a label over 63 characters, a name over 253 characters or a non-ASCII \
         character is refused"
    );
}

#[tokio::test(start_paused = true)]
async fn falkor_host_check_accepts_host_names_and_ip_addresses_and_names_them_unambiguously() {
    let accepted = [
        ("localhost".to_owned(), "localhost:1234".to_owned()),
        ("falkor_db".to_owned(), "falkor_db:1234".to_owned()),
        (
            "db.example.com.".to_owned(),
            "db.example.com.:1234".to_owned(),
        ),
        ("a-b.c-d".to_owned(), "a-b.c-d:1234".to_owned()),
        ("127.0.0.1".to_owned(), "127.0.0.1:1234".to_owned()),
        ("::1".to_owned(), "[::1]:1234".to_owned()),
        ("fe80::1:2".to_owned(), "[fe80::1:2]:1234".to_owned()),
        (label(63), format!("{}:1234", label(63))),
        (name_of_length(253), format!("{}:1234", name_of_length(253))),
    ];
    let mut outcomes = Vec::new();
    for (host, _) in &accepted {
        let value = BTreeMap::from([("databases.falkordb.host".to_owned(), Some(host.clone()))]);
        let configured = ReadinessConfig {
            falkor_host: host.clone(),
            ..config()
        };
        let probes = FakeProbes::healthy().with_falkor(|_| false);
        let result = one_attempt_for(&configured, &probes).await;
        outcomes.push((
            host.clone(),
            check_present_values(&value),
            format!("{configured:?}").contains(&format!("falkor_host: {host:?}")),
            result,
            probes.probe_count(),
        ));
    }

    assert_eq!(
        outcomes,
        accepted
            .iter()
            .map(|(host, at)| (
                host.clone(),
                Ok(()),
                true,
                Err(format!("FalkorDB authentication or PING failed at {at}")),
                3,
            ))
            .collect::<Vec<_>>(),
        "a host name or an IP address passes the pre-check, Debug shows it, every probe runs, \
         and the failure names an IPv6 address in brackets so its port is unambiguous"
    );
}

/// One FalkorDB host per newly refused shape, each carrying a fragment no output may show.
const MALFORMED_HOSTS: [(&str, &str); 7] = [
    ("sentinel-port-h:6379", "sentinel-port-h"),
    ("redis:sentinel-opaque-h", "sentinel-opaque-h"),
    ("a..sentinel-empty-label-h", "sentinel-empty-label-h"),
    ("-sentinel-leading-dash-h", "sentinel-leading-dash-h"),
    ("sentinel-trailing-dash-h-", "sentinel-trailing-dash-h"),
    ("sentinel-non-ascii-h\u{e9}", "sentinel-non-ascii-h"),
    ("[sentinel::1]", "sentinel::1"),
];

#[tokio::test(start_paused = true)]
async fn malformed_falkor_host_prints_fixed_text_in_debug_and_failure() {
    let mut outcomes = Vec::new();
    for (host, fragment) in MALFORMED_HOSTS {
        let invalid = ReadinessConfig {
            falkor_host: host.to_owned(),
            ..config()
        };
        let probes = FakeProbes::healthy().with_falkor(|_| false);
        let (result, _) = timed(&invalid, &probes).await;
        let debug = format!("{invalid:?}");
        let shown = debug.contains(fragment) || format!("{result:?}").contains(fragment);
        outcomes.push((
            host,
            result,
            probes.probe_count(),
            debug.contains(r#"falkor_host: "<invalid FalkorDB host>""#),
            shown,
        ));
    }

    assert_eq!(
        outcomes,
        MALFORMED_HOSTS
            .iter()
            .map(|(host, _)| (
                *host,
                Err("FalkorDB configuration is invalid".to_owned()),
                0,
                true,
                false
            ))
            .collect::<Vec<_>>(),
        "a host with a port, an opaque scheme, an empty label, a dash at a label's edge, a \
         non-ASCII character or brackets fails with the fixed text before any probe, its Debug \
         prints a fixed placeholder, and neither shows the configured value"
    );
}

/// Readiness for `config` with a zero deadline: exactly one attempt.
async fn one_attempt_for(config: &ReadinessConfig, probes: &FakeProbes) -> Result<(), String> {
    super::run_readiness_with_deadline(config, probes, Duration::ZERO).await
}

#[tokio::test(start_paused = true)]
async fn success_on_attempt_k_returns_ok_after_k_minus_1_sleeps() {
    let mut outcomes = Vec::new();
    for k in [1_usize, 3, 30] {
        let probes = FakeProbes::healthy().with_pg(move |call| {
            if call + 1 < k {
                pool_timeout(call)
            } else {
                Ok(true)
            }
        });
        let (result, elapsed) = timed(&config(), &probes).await;
        outcomes.push((k, result, probes.pg_attempts(), elapsed));
    }

    assert_eq!(
        outcomes,
        [1_u64, 3, 30]
            .map(|k| (k as usize, Ok(()), k as usize, Duration::from_secs(k - 1)))
            .to_vec(),
        "attempt k passes after k - 1 one-second sleeps"
    );
}

#[tokio::test(start_paused = true)]
async fn probe_order_is_postgres_qdrant_falkor_and_stops_at_first_failure() {
    let passing = FakeProbes::healthy();
    let _ = timed(&config(), &passing).await;
    let qdrant_down = FakeProbes::healthy().with_qdrant(|_| false);
    let _ = run_readiness_with_one_attempt(&qdrant_down).await;

    assert_eq!(
        (passing.calls(), qdrant_down.calls()),
        (vec!["pg", "qdrant", "falkor"], vec!["pg", "qdrant"]),
        "the probes run in order and the first failure ends the attempt"
    );
}

/// Readiness with a zero deadline: exactly one attempt.
async fn run_readiness_with_one_attempt(probes: &FakeProbes) -> Result<(), String> {
    super::run_readiness_with_deadline(&config(), probes, Duration::ZERO).await
}

/// The process's startup-progress body without its elapsed time, which runs on the real clock.
fn shared_progress_records() -> serde_json::Value {
    let mut body: serde_json::Value =
        serde_json::from_slice(&progress::shared().body()).expect("the body is JSON");
    if let Some(fields) = body.as_object_mut() {
        fields.remove("elapsed_seconds");
    }
    body
}

#[tokio::test(start_paused = true)]
async fn failure_records_nothing_on_the_progress_state() {
    let before = shared_progress_records();
    let probes = FakeProbes::healthy().with_falkor(|_| false);
    let (result, _) = timed(&config(), &probes).await;

    assert_eq!(
        (result.is_err(), shared_progress_records()),
        (true, before),
        "a readiness failure records nothing on the process's startup-progress state"
    );
}

#[test]
fn defaults_apply_for_absent_falkor_host_and_graph() {
    let url_only = BTreeMap::from([(
        "databases.qdrant.url".to_owned(),
        "http://q:6333/".to_owned(),
    )]);
    let with_port = BTreeMap::from([
        (
            "databases.qdrant.url".to_owned(),
            "http://q:6333/".to_owned(),
        ),
        ("databases.falkordb.port".to_owned(), "1234".to_owned()),
    ]);
    let defaults = ReadinessConfig::from_values(0, false, url_only, None);
    let explicit = ReadinessConfig::from_values(0, false, with_port, None);
    let fields = |config: &ReadinessConfig| {
        (
            config.falkor_host.clone(),
            config.falkor_port,
            config.graph.clone(),
            config.qdrant_url.clone(),
        )
    };

    assert_eq!(
        (fields(&defaults), fields(&explicit)),
        (
            (
                "127.0.0.1".to_owned(),
                16379,
                "gobby_kg".to_owned(),
                Some("http://q:6333/".to_owned())
            ),
            (
                "127.0.0.1".to_owned(),
                1234,
                "gobby_kg".to_owned(),
                Some("http://q:6333/".to_owned())
            )
        ),
        "an absent host, port and graph take Python's defaults; an explicit port is kept"
    );
}
