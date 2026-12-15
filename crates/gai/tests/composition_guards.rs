//! Guards on the Native endpoint health composition, through the public family lifecycle:
//! the binding a probe presents, publication the owner must not miss, and overlapping
//! lifecycle transitions.
//!
//! Endpoints are synthetic loopback addresses that nothing serves: the synthetic host answers
//! every request. Each observation is a label, never a credential or a request URL.

use std::convert::Infallible;
use std::future::{Future, poll_fn};
use std::path::PathBuf;
use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode, header};
use bytes::Bytes;
use gobby_ai::config::{AiConfigSnapshot, SecretSource};
use gobby_ai::host::{
    AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError,
};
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
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{Instant, timeout};

const ENDPOINT: &str = "synthetic-guarded";
const API_BASE: &str = "http://127.0.0.1:9/v1";
const API_KEY: &str = "ai.generation.endpoints.synthetic-guarded.api_key";
const MODEL: &str = "synthetic-model";
const KEY_A: &str = "synthetic-binding-a";
const KEY_B: &str = "synthetic-binding-b";
const REFERENCE: &str = "$secret:synthetic-endpoint-key";
const FINGERPRINT_A: &str = "synthetic-fingerprint-a";
const FINGERPRINT_B: &str = "synthetic-fingerprint-b";
const EMBED_A: &str = "synthetic-embed-a";
const EMBED_B: &str = "synthetic-embed-b";
const DEPLOYMENT: &str = "composition-guards";
const BUDGET: Duration = Duration::from_secs(1);
/// Long enough for a started owner's first probe, shorter than the 1.5 s probe timeout.
const WAIT: Duration = Duration::from_secs(1);
/// Shorter than the owner's 60 s refresh interval.
const QUIET: Duration = Duration::from_secs(30);

/// Which binding a probe presented, as a label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Binding {
    A,
    B,
    Other,
    Missing,
}

struct Host {
    seen: mpsc::UnboundedSender<Binding>,
}

impl Host {
    fn new() -> (Arc<Self>, mpsc::UnboundedReceiver<Binding>) {
        let (seen, requests) = mpsc::unbounded_channel();
        (Arc::new(Self { seen }), requests)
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

impl AiHost for Host {
    fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        // The test holds the receiver for its whole body.
        let _ = self.seen.send(binding(&request.headers));
        Box::pin(async move {
            let mut headers = HeaderMap::new();
            headers.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
            Ok(HostResponse {
                status: StatusCode::OK,
                headers,
                body: Bytes::from(json!({"data": [{"id": MODEL}]}).to_string()),
            })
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

type Snapshots = Arc<watch::Sender<Option<Arc<AiConfigSnapshot>>>>;

/// Opens binding A as key A and binding B as key B. While opening binding A it first
/// publishes the staged snapshot, once, as a configuration change that lands while a key
/// resolution is in flight.
struct Sealed {
    snapshots: Snapshots,
    during: Mutex<Option<Arc<AiConfigSnapshot>>>,
}

impl SecretSource for Sealed {
    fn open_sealed<'a>(
        &'a self,
        _: &'a str,
        aad: &'a [u8],
    ) -> BoxFut<'a, Result<Vec<u8>, SecretError>> {
        let key = if aad.ends_with(FINGERPRINT_A.as_bytes()) {
            if let Some(next) = self.during.lock().unwrap().take() {
                self.snapshots.send_replace(Some(next));
            }
            KEY_A
        } else if aad.ends_with(FINGERPRINT_B.as_bytes()) {
            KEY_B
        } else {
            panic!("only the synthetic bindings are opened")
        };
        Box::pin(async move { Ok(key.as_bytes().to_vec()) })
    }

    fn secret<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        panic!("a sealed endpoint binding reads no named secret")
    }
}

/// How the endpoint's key is configured.
#[derive(Clone, Copy)]
enum Key {
    Literal(&'static str),
    Sealed(&'static str),
    Withdrawn,
}

/// Active values and bindings for the endpoint under `key`; `embed` varies a value no
/// endpoint reads.
fn state(key: Key, embed: &str) -> (Map<String, Value>, Value) {
    let mut values = Map::new();
    values.insert("ai.embeddings.model".into(), json!(embed));
    values.insert("ai.embeddings.dim".into(), json!(2));
    let prefix = format!("ai.generation.endpoints.{ENDPOINT}");
    values.insert(format!("{prefix}.protocol"), json!("openai-compatible"));
    values.insert(format!("{prefix}.api_base"), json!(API_BASE));
    values.insert(format!("{prefix}.model"), json!(MODEL));
    let bindings = match key {
        Key::Literal(literal) => {
            values.insert(API_KEY.into(), json!(literal));
            json!({})
        }
        Key::Sealed(fingerprint) => {
            values.insert(API_KEY.into(), json!(REFERENCE));
            json!({(API_KEY): {
                "reference": REFERENCE, "fingerprint": fingerprint, "sealed": "synthetic-sealed",
            }})
        }
        Key::Withdrawn => json!({}),
    };
    (values, bindings)
}

fn snapshot(
    revision: i64,
    (values, bindings): &(Map<String, Value>, Value),
) -> Arc<AiConfigSnapshot> {
    let document = serde_json::from_value(json!({
        "active_values": values, "active_bindings": bindings, "desired_values": {},
        "desired_bindings": {}, "desired_overrides": {}, "pending_restart_keys": [],
        "failed_live_keys": {},
    }))
    .expect("synthetic active state document");
    let active = ActiveState { revision, document };
    Arc::new(
        AiConfigSnapshot::from_active(active, DEPLOYMENT).expect("valid synthetic configuration"),
    )
}

struct Fixture {
    family: &'static dyn RouteFamily<()>,
    ctx: FamilyContext,
    snapshots: Snapshots,
    sealed: Arc<Sealed>,
}

impl Fixture {
    /// The family over shared state whose published snapshot is `initial` at revision 1, or
    /// no snapshot at all.
    fn new(host: Arc<Host>, initial: Option<&(Map<String, Value>, Value)>) -> Self {
        let (snapshots, config) = watch::channel(initial.map(|initial| snapshot(1, initial)));
        let snapshots = Arc::new(snapshots);
        let sealed = Arc::new(Sealed {
            snapshots: Arc::clone(&snapshots),
            during: Mutex::new(None),
        });
        let state = AiState::new(config, Arc::clone(&sealed) as Arc<dyn SecretSource>, host);
        Self {
            family: Box::leak(Box::new(AiFamily::new(state))),
            ctx: FamilyContext::unconfigured(),
            snapshots,
            sealed,
        }
    }

    fn native(&self) -> [ActivationEntry<()>; 1] {
        [ActivationEntry {
            family: self.family,
            backend: RouteBackend::Native,
        }]
    }

    async fn activate(&self) {
        activate_families(&self.native(), &self.ctx, BUDGET)
            .await
            .expect("activation succeeds");
    }

    async fn deactivate(&self) {
        let failures =
            deactivate_families(&self.native(), StopMode::Stop, Instant::now() + BUDGET).await;
        assert!(failures.is_empty(), "native teardown succeeds");
    }

    /// Publish `state` while the next resolution of binding A is in flight.
    fn during_key_resolution(&self, revision: i64, state: &(Map<String, Value>, Value)) {
        *self.sealed.during.lock().unwrap() = Some(snapshot(revision, state));
    }

    /// Publish the AI snapshot alone, with no epoch move.
    fn publish_snapshot(&self, revision: i64, state: &(Map<String, Value>, Value)) {
        self.snapshots.send_replace(Some(snapshot(revision, state)));
    }

    /// Move the configuration epoch alone.
    async fn publish_epoch(&self, revision: i64, (values, _): &(Map<String, Value>, Value)) {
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

async fn next(requests: &mut mpsc::UnboundedReceiver<Binding>, expectation: &str) -> Binding {
    timeout(WAIT, requests.recv())
        .await
        .expect(expectation)
        .expect("the host keeps its sender")
}

async fn quiet(requests: &mut mpsc::UnboundedReceiver<Binding>) -> bool {
    timeout(QUIET, requests.recv()).await.is_err()
}

/// The request head the Native family claims while it serves generation.
fn generate_request() -> Parts {
    axum::http::Request::post("/api/llm/generate")
        .body(())
        .expect("a valid request head")
        .into_parts()
        .0
}

/// Poll `future` exactly once.
async fn poll_once<F: Future + ?Sized>(future: std::pin::Pin<&mut F>) -> Poll<F::Output> {
    let mut future = future;
    poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx))).await
}

#[tokio::test(start_paused = true)]
async fn a_binding_changed_during_key_resolution_is_never_presented() {
    let (host, mut requests) = Host::new();
    let fixture = Fixture::new(host, Some(&state(Key::Sealed(FINGERPRINT_A), EMBED_A)));
    let rebound = state(Key::Sealed(FINGERPRINT_B), EMBED_A);
    fixture.during_key_resolution(2, &rebound);
    fixture.activate().await;

    let first = next(&mut requests, "Native activation probes the endpoint").await;
    // Reached only once the owner is composed.
    assert_eq!(
        first,
        Binding::B,
        "the binding replaced mid-resolution is never sent"
    );
    fixture.publish_epoch(2, &rebound).await;
    assert!(
        quiet(&mut requests).await,
        "the current binding is probed once"
    );
    fixture.deactivate().await;
}

#[tokio::test(start_paused = true)]
async fn a_binding_withdrawn_during_key_resolution_is_never_presented() {
    let (host, mut requests) = Host::new();
    let fixture = Fixture::new(host, Some(&state(Key::Sealed(FINGERPRINT_A), EMBED_A)));
    let withdrawn = state(Key::Withdrawn, EMBED_A);
    fixture.during_key_resolution(2, &withdrawn);
    fixture.activate().await;

    let first = next(&mut requests, "Native activation probes the endpoint").await;
    // Reached only once the owner is composed.
    assert_eq!(
        first,
        Binding::Missing,
        "the withdrawn binding is never sent"
    );
    fixture.publish_epoch(2, &withdrawn).await;
    assert!(
        quiet(&mut requests).await,
        "the keyless endpoint is probed once"
    );
    fixture.deactivate().await;
}

#[tokio::test(start_paused = true)]
async fn an_unrelated_change_during_key_resolution_keeps_the_probe() {
    let (host, mut requests) = Host::new();
    let fixture = Fixture::new(host, Some(&state(Key::Sealed(FINGERPRINT_A), EMBED_A)));
    let unrelated = state(Key::Sealed(FINGERPRINT_A), EMBED_B);
    fixture.during_key_resolution(2, &unrelated);
    fixture.activate().await;

    let first = next(&mut requests, "Native activation probes the endpoint").await;
    // Reached only once the owner is composed.
    assert_eq!(
        first,
        Binding::A,
        "a change that keeps the target keeps its probe"
    );
    fixture.publish_epoch(2, &unrelated).await;
    assert!(
        quiet(&mut requests).await,
        "the unchanged target is not re-probed"
    );
    fixture.deactivate().await;
}

#[tokio::test(start_paused = true)]
async fn a_snapshot_published_without_an_epoch_is_projected() {
    let (host, mut requests) = Host::new();
    let fixture = Fixture::new(host, Some(&state(Key::Literal(KEY_A), EMBED_A)));
    fixture.activate().await;
    let initial = next(&mut requests, "Native activation probes the endpoint").await;

    // Every check below is reached only once the owner is composed.
    assert_eq!(initial, Binding::A);
    fixture.publish_snapshot(2, &state(Key::Literal(KEY_B), EMBED_A));
    let rebound = next(&mut requests, "a snapshot-only publication is projected").await;
    assert_eq!(rebound, Binding::B);
    fixture.deactivate().await;
}

#[tokio::test(start_paused = true)]
async fn a_snapshot_published_after_its_epoch_is_projected() {
    let (host, mut requests) = Host::new();
    let fixture = Fixture::new(host, Some(&state(Key::Literal(KEY_A), EMBED_A)));
    fixture.activate().await;
    let initial = next(&mut requests, "Native activation probes the endpoint").await;

    // Every check below is reached only once the owner is composed.
    assert_eq!(initial, Binding::A);
    let rebound = state(Key::Literal(KEY_B), EMBED_A);
    fixture.publish_epoch(2, &rebound).await;
    // The paused clock advances only once every task is idle, so the owner has handled the
    // epoch against the still-current snapshot before that snapshot is replaced.
    assert!(
        quiet(&mut requests).await,
        "an epoch over an unchanged snapshot is not re-probed"
    );
    fixture.publish_snapshot(2, &rebound);
    let probed = next(
        &mut requests,
        "a snapshot that trails its epoch is projected",
    )
    .await;
    assert_eq!(probed, Binding::B);
    fixture.deactivate().await;
}

#[tokio::test(start_paused = true)]
async fn the_first_snapshot_published_after_activation_is_projected() {
    let (host, mut requests) = Host::new();
    let fixture = Fixture::new(host, None);
    fixture.activate().await;
    // Reached and passing on HEAD: there is nothing to probe yet.
    assert!(quiet(&mut requests).await, "no snapshot, no probe");

    fixture.publish_snapshot(1, &state(Key::Literal(KEY_A), EMBED_A));
    let first = next(&mut requests, "the first published snapshot is projected").await;
    // Reached only once the owner is composed.
    assert_eq!(first, Binding::A);
    fixture.deactivate().await;
}

#[tokio::test(start_paused = true)]
async fn an_activation_overtaken_by_a_newer_stop_installs_no_owner() {
    let (host, mut requests) = Host::new();
    let fixture = Fixture::new(host, Some(&state(Key::Literal(KEY_A), EMBED_A)));
    fixture.activate().await;
    let initial = next(&mut requests, "Native activation probes the endpoint").await;

    // Every check below is reached only once the owner is composed.
    assert_eq!(initial, Binding::A);
    let native = fixture.native();
    let mut activation = pin!(activate_families(&native, &fixture.ctx, BUDGET));
    // The precondition: the re-activation is suspended while it stops the running owner.
    assert!(
        poll_once(activation.as_mut()).await.is_pending(),
        "the re-activation awaits the previous owner's stop"
    );
    let generate = generate_request();
    let stop = async {
        let failures = deactivate_families(&native, StopMode::Stop, Instant::now() + BUDGET).await;
        (failures, fixture.family.claims(&generate))
    };
    let (activated, (failures, claimed_at_stop)) = tokio::join!(activation, stop);
    activated.expect("the overtaken activation returns");
    assert!(failures.is_empty(), "the newer stop succeeds");
    assert!(!claimed_at_stop, "the newer stop returns unclaimed");
    assert!(
        !fixture.family.claims(&generate),
        "the overtaken activation does not reclaim the generation route"
    );
    assert!(
        quiet(&mut requests).await,
        "an activation overtaken by a newer stop leaves no owner probing"
    );
}

#[tokio::test(start_paused = true)]
async fn an_activation_after_a_pending_stop_leaves_one_owner() {
    let (host, mut requests) = Host::new();
    let fixture = Fixture::new(host, Some(&state(Key::Literal(KEY_A), EMBED_A)));
    fixture.activate().await;
    let initial = next(&mut requests, "Native activation probes the endpoint").await;

    // Every check below is reached only once the owner is composed.
    assert_eq!(initial, Binding::A);
    let native = fixture.native();
    let mut stop = pin!(deactivate_families(
        &native,
        StopMode::Stop,
        Instant::now() + BUDGET
    ));
    // The precondition: the stop is suspended while it joins the running owner.
    assert!(
        poll_once(stop.as_mut()).await.is_pending(),
        "the stop awaits the owner's join"
    );
    let generate = generate_request();
    let stop = async {
        let failures = stop.await;
        (failures, fixture.family.claims(&generate))
    };
    let activation = activate_families(&native, &fixture.ctx, BUDGET);
    let ((failures, claimed_at_stop), activated) = tokio::join!(stop, activation);
    assert!(failures.is_empty(), "the pending stop succeeds");
    // At its return the stop is complete: the newer activation has not taken over yet.
    assert!(!claimed_at_stop, "the pending stop returns unclaimed");
    activated.expect("the newer activation succeeds");
    assert!(
        fixture.family.claims(&generate),
        "the newer activation claims the generation route"
    );
    let fresh = next(&mut requests, "the newer activation composes an owner").await;
    assert_eq!(fresh, Binding::A);
    assert!(quiet(&mut requests).await, "exactly one owner probes");
    fixture.deactivate().await;
}

/// Opens binding A only after the test releases it, and signals once the opening began.
struct Gated {
    entered: Mutex<Option<oneshot::Sender<()>>>,
    release: Mutex<Option<oneshot::Receiver<()>>>,
}

impl SecretSource for Gated {
    fn open_sealed<'a>(
        &'a self,
        _: &'a str,
        aad: &'a [u8],
    ) -> BoxFut<'a, Result<Vec<u8>, SecretError>> {
        assert!(
            aad.ends_with(FINGERPRINT_A.as_bytes()),
            "only binding A is opened"
        );
        if let Some(entered) = self.entered.lock().unwrap().take() {
            // The test holds the receiver until the opening is observed.
            let _ = entered.send(());
        }
        let release = self.release.lock().unwrap().take();
        Box::pin(async move {
            if let Some(release) = release {
                // A dropped sender also releases the opening.
                let _ = release.await;
            }
            Ok(KEY_A.as_bytes().to_vec())
        })
    }

    fn secret<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        panic!("a sealed endpoint binding reads no named secret")
    }
}

#[tokio::test(start_paused = true)]
async fn an_endpoint_withdrawn_while_its_key_resolves_is_never_requested() {
    let (host, mut requests) = Host::new();
    let bound = state(Key::Sealed(FINGERPRINT_A), EMBED_A);
    let (snapshots, config) = watch::channel(Some(snapshot(1, &bound)));
    let (entered_signal, entered) = oneshot::channel();
    let (release, released) = oneshot::channel();
    let gated = Arc::new(Gated {
        entered: Mutex::new(Some(entered_signal)),
        release: Mutex::new(Some(released)),
    });
    let shared = AiState::new(config, gated, host);
    let family: &'static dyn RouteFamily<()> = Box::leak(Box::new(AiFamily::new(shared)));
    let ctx = FamilyContext::unconfigured();
    let native = [ActivationEntry {
        family,
        backend: RouteBackend::Native,
    }];
    activate_families(&native, &ctx, BUDGET)
        .await
        .expect("activation succeeds");

    // The control: the composed owner's probe is resolving the endpoint key.
    timeout(WAIT, entered)
        .await
        .expect("Native activation begins resolving the endpoint key")
        .expect("the opening keeps its signal");

    // Every check below is reached only once the owner is composed.
    let mut withdrawn = Map::new();
    withdrawn.insert("ai.embeddings.model".into(), json!(EMBED_A));
    withdrawn.insert("ai.embeddings.dim".into(), json!(2));
    let withdrawn = (withdrawn, json!({}));
    snapshots.send_replace(Some(snapshot(2, &withdrawn)));
    let epoch = ConfigEpoch {
        revision: 2,
        active_values: Arc::new(withdrawn.0.clone()),
    };
    let moved = ctx
        .config_publisher()
        .reload(|| async move { Ok::<_, Infallible>(epoch) })
        .await
        .expect("an infallible read");
    assert!(moved, "the synthetic epoch moved");
    // A probe already dropped with its stale target leaves no receiver, which is also safe.
    let _ = release.send(());
    assert!(
        quiet(&mut requests).await,
        "an endpoint withdrawn during its key resolution is never requested"
    );
    let failures = deactivate_families(&native, StopMode::Stop, Instant::now() + BUDGET).await;
    assert!(failures.is_empty(), "native teardown succeeds");
}
