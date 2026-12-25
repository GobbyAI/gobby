//! Native composition of the endpoint health owner through the public family lifecycle.
//!
//! Endpoints are synthetic loopback addresses that nothing serves: the synthetic host answers
//! every request. Each observation is a count, a boolean or a label, never a credential or a
//! request URL.

use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::http::{HeaderMap, Method, StatusCode, header};
use bytes::Bytes;
use gobby_ai::config::{AiConfigSnapshot, SecretSource};
use gobby_ai::host::{
    AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError,
};
use gobby_ai::providers::endpoint_rows::EndpointRows;
use gobby_ai::{AiFamily, AiState};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::lifecycle::{
    ActivationEntry, StopMode, activate_families, deactivate_families,
};
use gobby_core::family::{ConfigEpoch, FamilyContext};
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_runtime::config::ActiveState;
use gobby_runtime::secrets::SecretError;
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, sleep, timeout};

const FIRST: &str = "synthetic-first";
const SECOND: &str = "synthetic-second";
const FIRST_BASE: &str = "http://127.0.0.1:9/v1";
const SECOND_BASE: &str = "http://127.0.0.1:10/v1";
const MODEL: &str = "synthetic-model";
const KEY_A: &str = "synthetic-binding-a";
const KEY_B: &str = "synthetic-binding-b";
const EMBED_A: &str = "synthetic-embed-a";
const EMBED_B: &str = "synthetic-embed-b";
const BUDGET: Duration = Duration::from_secs(1);
/// Long enough for a started owner's first probe, shorter than the 1.5 s probe timeout.
const WAIT: Duration = Duration::from_secs(1);
/// Shorter than the owner's 60 s refresh interval.
const QUIET: Duration = Duration::from_secs(30);
/// The owner's per-probe timeout.
const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);

/// Which configured binding a probe presented, as a label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Binding {
    A,
    B,
    Other,
    Missing,
}

/// One request the owner sent, reduced to labels and booleans.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Seen {
    endpoint: &'static str,
    catalog_read: bool,
    binding: Binding,
}

impl Seen {
    fn catalog(endpoint: &'static str, binding: Binding) -> Self {
        Self {
            endpoint,
            catalog_read: true,
            binding,
        }
    }
}

/// Counts the probe futures the host has built and not yet seen dropped.
struct Live(Arc<AtomicUsize>);

impl Live {
    fn new(count: &Arc<AtomicUsize>) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(count))
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

struct Host {
    hold: bool,
    seen: mpsc::UnboundedSender<Seen>,
    live: Arc<AtomicUsize>,
}

impl Host {
    /// A host that records each request, then answers it or, with `hold`, never does.
    fn new(hold: bool) -> (Arc<Self>, mpsc::UnboundedReceiver<Seen>) {
        let (seen, requests) = mpsc::unbounded_channel();
        let host = Arc::new(Self {
            hold,
            seen,
            live: Arc::new(AtomicUsize::new(0)),
        });
        (host, requests)
    }

    fn live(&self) -> usize {
        self.live.load(Ordering::SeqCst)
    }
}

fn binding(headers: &HeaderMap) -> Binding {
    let Some(value) = headers.get(header::AUTHORIZATION) else {
        return Binding::Missing;
    };
    if *value == format!("Bearer {KEY_A}") {
        Binding::A
    } else if *value == format!("Bearer {KEY_B}") {
        Binding::B
    } else {
        Binding::Other
    }
}

fn catalog() -> HostResponse {
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
    HostResponse {
        status: StatusCode::OK,
        headers,
        body: Bytes::from(json!({"data": [{"id": MODEL}]}).to_string()),
    }
}

impl AiHost for Host {
    fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        let endpoint = if request.url.starts_with("http://127.0.0.1:9/") {
            FIRST
        } else if request.url.starts_with("http://127.0.0.1:10/") {
            SECOND
        } else {
            "unexpected"
        };
        let observed = Seen {
            endpoint,
            catalog_read: request.method == Method::GET && request.url.ends_with("/v1/models"),
            binding: binding(&request.headers),
        };
        // The test holds the receiver for its whole body.
        let _ = self.seen.send(observed);
        let live = Live::new(&self.live);
        let hold = self.hold;
        Box::pin(async move {
            let _live = live;
            if hold {
                std::future::pending::<()>().await;
            }
            Ok(catalog())
        })
    }

    fn run(&self, _: &[&str], _: Duration) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        panic!("endpoint health runs no command")
    }

    fn which(&self, _: &str) -> Option<PathBuf> {
        None
    }

    fn jitter(&self, low: f64, _: f64) -> f64 {
        low
    }
}

/// Literal keys never reach the secret source.
struct NoSecrets;

impl SecretSource for NoSecrets {
    fn open_sealed<'a>(
        &'a self,
        _: &'a str,
        _: &'a [u8],
    ) -> BoxFut<'a, Result<Vec<u8>, SecretError>> {
        panic!("literal endpoint keys open no sealed value")
    }

    fn secret<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        panic!("literal endpoint keys read no named secret")
    }
}

/// Active values with each endpoint bound to the literal `key`; `embed` varies a value no
/// endpoint reads.
fn values(key: &str, embed: &str, endpoints: &[(&str, &str)]) -> Map<String, Value> {
    let mut values = Map::new();
    values.insert("ai.embeddings.model".into(), json!(embed));
    values.insert("ai.embeddings.dim".into(), json!(2));
    for (name, api_base) in endpoints {
        let prefix = format!("ai.generation.endpoints.{name}");
        values.insert(format!("{prefix}.protocol"), json!("openai-compatible"));
        values.insert(format!("{prefix}.api_base"), json!(api_base));
        values.insert(format!("{prefix}.model"), json!(MODEL));
        values.insert(format!("{prefix}.api_key"), json!(key));
    }
    values
}

fn snapshot(revision: i64, values: &Map<String, Value>) -> Arc<AiConfigSnapshot> {
    let document = serde_json::from_value(json!({
        "active_values": values, "active_bindings": {}, "desired_values": {},
        "desired_bindings": {}, "desired_overrides": {}, "pending_restart_keys": [],
        "failed_live_keys": {},
    }))
    .expect("synthetic active state document");
    let active = ActiveState { revision, document };
    Arc::new(
        AiConfigSnapshot::from_active(active, "composition-fixture")
            .expect("valid synthetic configuration"),
    )
}

struct Fixture {
    family: &'static dyn RouteFamily<()>,
    rows: EndpointRows,
    ctx: FamilyContext,
    snapshots: watch::Sender<Option<Arc<AiConfigSnapshot>>>,
}

impl Fixture {
    /// The family over shared state whose published snapshot is `values` at revision 1.
    fn new(host: Arc<Host>, values: &Map<String, Value>) -> Self {
        let (snapshots, config) = watch::channel(Some(snapshot(1, values)));
        let state = AiState::new(config, Arc::new(NoSecrets), host);
        let family = AiFamily::new(state);
        Self {
            rows: family.endpoint_rows(),
            family: Box::leak(Box::new(family)),
            ctx: FamilyContext::unconfigured(),
            snapshots,
        }
    }

    fn entry(&self, backend: RouteBackend) -> [ActivationEntry<()>; 1] {
        [ActivationEntry {
            family: self.family,
            backend,
        }]
    }

    async fn activate(&self, backend: RouteBackend) {
        activate_families(&self.entry(backend), &self.ctx, BUDGET)
            .await
            .expect("activation succeeds");
    }

    async fn deactivate(&self) {
        let failures = deactivate_families(
            &self.entry(RouteBackend::Native),
            StopMode::Stop,
            Instant::now() + BUDGET,
        )
        .await;
        assert!(failures.is_empty(), "native teardown succeeds");
    }

    /// The cached rows as [name, healthy, served model, error].
    fn cached(&self) -> Vec<Value> {
        self.rows
            .snapshot()
            .iter()
            .map(|row| {
                let row = serde_json::to_value(row).expect("a row serializes");
                json!([
                    row["name"],
                    row["healthy"],
                    row["served_model"],
                    row["error"]
                ])
            })
            .collect()
    }

    /// Wait within `WAIT` for the cached rows to equal `expected`, and return the last read.
    async fn cached_become(&self, expected: &[Value]) -> Vec<Value> {
        let deadline = Instant::now() + WAIT;
        loop {
            let rows = self.cached();
            if rows == expected || Instant::now() >= deadline {
                return rows;
            }
            sleep(Duration::from_millis(10)).await;
        }
    }

    /// Publish `values` as the daemon does: the AI snapshot first, then the epoch move.
    async fn publish(&self, revision: i64, values: &Map<String, Value>) {
        self.snapshots
            .send_replace(Some(snapshot(revision, values)));
        let epoch = ConfigEpoch {
            revision,
            active_values: Arc::new(values.clone()),
        };
        let moved = self
            .ctx
            .config_publisher()
            .reload(|| async move { Ok::<_, Infallible>(epoch) })
            .await
            .expect("an infallible read");
        assert!(moved, "the synthetic epoch moved");
    }
}

async fn next(requests: &mut mpsc::UnboundedReceiver<Seen>, expectation: &str) -> Seen {
    timeout(WAIT, requests.recv())
        .await
        .expect(expectation)
        .expect("the host keeps its sender")
}

async fn quiet(requests: &mut mpsc::UnboundedReceiver<Seen>) -> bool {
    timeout(QUIET, requests.recv()).await.is_err()
}

#[tokio::test(start_paused = true)]
async fn only_native_activation_composes_endpoint_health() {
    let (host, mut requests) = Host::new(false);
    let fixture = Fixture::new(host, &values(KEY_A, EMBED_A, &[(FIRST, FIRST_BASE)]));
    for backend in [RouteBackend::Proxy, RouteBackend::Compare] {
        fixture.activate(backend).await;
        // Reached and passing on HEAD: the dormant modes compose nothing.
        assert!(quiet(&mut requests).await, "only Native starts the owner");
    }

    fixture.activate(RouteBackend::Native).await;
    let first = next(
        &mut requests,
        "Native activation starts the endpoint health owner",
    )
    .await;
    // Reached only once the owner is composed.
    assert_eq!(first, Seen::catalog(FIRST, Binding::A));
    fixture.deactivate().await;
}

#[tokio::test(start_paused = true)]
async fn the_composed_owner_follows_epochs_and_endpoint_binding_identity() {
    let (host, mut requests) = Host::new(false);
    let fixture = Fixture::new(host, &values(KEY_A, EMBED_A, &[(FIRST, FIRST_BASE)]));
    fixture.activate(RouteBackend::Native).await;
    let initial = next(
        &mut requests,
        "Native activation probes the activation snapshot",
    )
    .await;

    // Every check below is reached only once the owner is composed.
    assert_eq!(initial, Seen::catalog(FIRST, Binding::A));

    fixture
        .publish(2, &values(KEY_A, EMBED_B, &[(FIRST, FIRST_BASE)]))
        .await;
    assert!(
        quiet(&mut requests).await,
        "an epoch that keeps every endpoint binding is not re-probed before the interval"
    );

    fixture
        .publish(3, &values(KEY_B, EMBED_B, &[(FIRST, FIRST_BASE)]))
        .await;
    let rebound = next(&mut requests, "a changed endpoint binding is re-probed").await;
    assert_eq!(rebound, Seen::catalog(FIRST, Binding::B));

    fixture
        .publish(
            4,
            &values(
                KEY_B,
                EMBED_B,
                &[(FIRST, FIRST_BASE), (SECOND, SECOND_BASE)],
            ),
        )
        .await;
    let mut projected = [
        next(&mut requests, "the re-projected endpoints are probed").await,
        next(&mut requests, "the re-projected endpoints are probed").await,
    ];
    projected.sort_by_key(|seen| seen.endpoint);
    assert_eq!(
        projected,
        [
            Seen::catalog(FIRST, Binding::B),
            Seen::catalog(SECOND, Binding::B),
        ]
    );
    fixture.deactivate().await;
}

fn healthy(name: &str) -> Value {
    json!([name, true, MODEL, null])
}

#[tokio::test(start_paused = true)]
async fn endpoint_rows_follow_the_native_owner() {
    let (host, _requests) = Host::new(false);
    let fixture = Fixture::new(host, &values(KEY_A, EMBED_A, &[(FIRST, FIRST_BASE)]));
    for backend in [RouteBackend::Proxy, RouteBackend::Compare] {
        fixture.activate(backend).await;
        assert!(fixture.cached().is_empty(), "a dormant family has no rows");
    }

    fixture.activate(RouteBackend::Native).await;
    let expected = [healthy(FIRST)];
    assert_eq!(
        fixture.cached_become(&expected).await,
        expected,
        "Native activation publishes the owner's rows"
    );

    let both = [(FIRST, FIRST_BASE), (SECOND, SECOND_BASE)];
    fixture.publish(2, &values(KEY_A, EMBED_A, &both)).await;
    let expected = [healthy(FIRST), healthy(SECOND)];
    assert_eq!(
        fixture.cached_become(&expected).await,
        expected,
        "a configuration epoch refreshes the rows before the interval"
    );

    fixture.deactivate().await;
    assert!(fixture.cached().is_empty(), "a stopped owner has no rows");

    fixture.activate(RouteBackend::Native).await;
    assert_eq!(
        fixture.cached_become(&expected).await,
        expected,
        "the handle follows the next owner"
    );
    fixture.deactivate().await;
}

#[tokio::test(start_paused = true)]
async fn endpoint_rows_report_a_pending_first_probe() {
    let (host, mut requests) = Host::new(true);
    let fixture = Fixture::new(host, &values(KEY_A, EMBED_A, &[(FIRST, FIRST_BASE)]));
    fixture.activate(RouteBackend::Native).await;
    next(&mut requests, "Native activation starts a probe").await;
    assert_eq!(
        fixture.cached(),
        [json!([FIRST, false, null, "probe pending"])],
        "the held probe's endpoint is listed as pending"
    );
    fixture.deactivate().await;
}

#[tokio::test(start_paused = true)]
async fn native_teardown_returns_after_the_in_flight_probe_is_dropped() {
    let (host, mut requests) = Host::new(true);
    let fixture = Fixture::new(
        Arc::clone(&host),
        &values(KEY_A, EMBED_A, &[(FIRST, FIRST_BASE)]),
    );
    fixture.activate(RouteBackend::Native).await;
    next(&mut requests, "Native activation starts a probe").await;
    let held = Instant::now();

    // Every check below is reached only once the owner is composed.
    assert_eq!(host.live(), 1, "the probe is in flight");
    fixture.deactivate().await;
    assert_eq!(
        host.live(),
        0,
        "teardown returns only after the probe is dropped"
    );
    assert!(
        held.elapsed() < PROBE_TIMEOUT,
        "teardown, not the probe timeout, ended the probe"
    );
}
