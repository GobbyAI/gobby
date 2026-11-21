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

use super::{
    ProbeError, ReadinessConfig, ReadinessProbes, RedactedSecret, database_error_class,
    postgres_error_class, run_readiness, stored_test_mode,
};
use crate::startup::progress::StartupProgress;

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

#[tokio::test]
async fn postgres_error_text_is_a_fixed_class() {
    let refused = refused_connect_error().await;
    let classes = [
        database_error_class(None, true),
        database_error_class(Some(&SqlState::UNDEFINED_TABLE), false),
        database_error_class(Some(&SqlState::TOO_MANY_CONNECTIONS), false),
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
    let text = format!("{result:?}");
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

#[tokio::test(start_paused = true)]
async fn failure_records_nothing_on_the_progress_state() {
    let progress = StartupProgress::with_clock(|| Duration::ZERO);
    let body = || String::from_utf8_lossy(&progress.body()).into_owned();
    let before = body();
    let probes = FakeProbes::healthy().with_falkor(|_| false);
    let (result, _) = timed(&config(), &probes).await;

    assert_eq!(
        (result.is_err(), body()),
        (true, before),
        "a readiness failure leaves the startup-progress body unchanged"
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
