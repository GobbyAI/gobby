//! Retirement of the Native endpoint health owner across cancelled lifecycle transitions,
//! through the public family lifecycle. A gated key opening holds the running owner's probe
//! in flight, so a joined probe is observed as its dropped release receiver.
//!
//! Endpoints are synthetic loopback addresses that nothing serves: the synthetic host answers
//! every request. Each observation is a count or a dropped channel, never a credential.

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
use gobby_core::family::FamilyContext;
use gobby_core::family::lifecycle::{
    ActivationEntry, StopMode, activate_families, deactivate_families,
};
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_runtime::config::ActiveState;
use gobby_runtime::secrets::SecretError;
use serde_json::json;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, timeout};

const API_KEY: &str = "ai.generation.endpoints.synthetic-retired.api_key";
const PREFIX: &str = "ai.generation.endpoints.synthetic-retired";
const MODEL: &str = "synthetic-model";
const KEY: &str = "synthetic-binding";
const REFERENCE: &str = "$secret:synthetic-endpoint-key";
const FINGERPRINT: &str = "synthetic-fingerprint";
const BUDGET: Duration = Duration::from_secs(1);
/// Long enough for a started owner's first probe, shorter than the 1.5 s probe timeout.
const WAIT: Duration = Duration::from_secs(1);

/// Counts every request that reaches the host.
struct Host {
    seen: mpsc::UnboundedSender<()>,
}

impl AiHost for Host {
    fn send(&self, _: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        // The test holds the receiver for its whole body.
        let _ = self.seen.send(());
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

/// Opens the binding only after the test releases it, and signals once the opening began.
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
            aad.ends_with(FINGERPRINT.as_bytes()),
            "only the synthetic binding is opened"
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
            Ok(KEY.as_bytes().to_vec())
        })
    }

    fn secret<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        panic!("a sealed endpoint binding reads no named secret")
    }
}

/// The one synthetic endpoint, keyed by a sealed binding.
fn snapshot() -> Arc<AiConfigSnapshot> {
    let document = serde_json::from_value(json!({
        "active_values": {
            "ai.embeddings.model": "synthetic-embed", "ai.embeddings.dim": 2,
            (format!("{PREFIX}.protocol")): "openai-compatible",
            (format!("{PREFIX}.api_base")): "http://127.0.0.1:9/v1",
            (format!("{PREFIX}.model")): MODEL,
            (API_KEY): REFERENCE,
        },
        "active_bindings": {(API_KEY): {
            "reference": REFERENCE, "fingerprint": FINGERPRINT, "sealed": "synthetic-sealed",
        }},
        "desired_values": {}, "desired_bindings": {}, "desired_overrides": {},
        "pending_restart_keys": [], "failed_live_keys": {},
    }))
    .expect("synthetic active state document");
    let active = ActiveState {
        revision: 1,
        document,
    };
    Arc::new(
        AiConfigSnapshot::from_active(active, "composition-retirement")
            .expect("valid synthetic configuration"),
    )
}

/// A Native family whose running owner's first probe is held at the gated key opening.
struct Fixture {
    family: &'static dyn RouteFamily<()>,
    ctx: FamilyContext,
    requests: mpsc::UnboundedReceiver<()>,
    /// Dropped once the held probe future is gone.
    release: oneshot::Sender<()>,
}

impl Fixture {
    /// Activate Native and return once the owner's probe is resolving the endpoint key.
    async fn holding_a_probe() -> Self {
        let (seen, requests) = mpsc::unbounded_channel();
        let (_snapshots, config) = tokio::sync::watch::channel(Some(snapshot()));
        let (entered_signal, entered) = oneshot::channel();
        let (release, released) = oneshot::channel();
        let gated = Arc::new(Gated {
            entered: Mutex::new(Some(entered_signal)),
            release: Mutex::new(Some(released)),
        });
        let state = AiState::new(config, gated, Arc::new(Host { seen }));
        let fixture = Self {
            family: Box::leak(Box::new(AiFamily::new(state))),
            ctx: FamilyContext::unconfigured(),
            requests,
            release,
        };
        activate_families(&fixture.native(), &fixture.ctx, BUDGET)
            .await
            .expect("activation succeeds");
        // The control: the composed owner's probe is resolving the endpoint key.
        timeout(WAIT, entered)
            .await
            .expect("Native activation begins resolving the endpoint key")
            .expect("the opening keeps its signal");
        fixture
    }

    fn native(&self) -> [ActivationEntry<()>; 1] {
        [ActivationEntry {
            family: self.family,
            backend: RouteBackend::Native,
        }]
    }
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
async fn a_cancelled_retirement_is_joined_by_the_next_transition() {
    let mut fixture = Fixture::holding_a_probe().await;
    let native = fixture.native();

    // Every check below is reached only once the owner is composed.
    {
        let mut retirement = pin!(activate_families(&native, &fixture.ctx, BUDGET));
        assert!(
            poll_once(retirement.as_mut()).await.is_pending(),
            "the re-activation awaits the running owner's retirement"
        );
    }
    // The re-activation is dropped there, cancelling its first wait on the retirement.
    let failures = deactivate_families(&native, StopMode::Stop, Instant::now() + BUDGET).await;
    assert!(failures.is_empty(), "the next transition succeeds");
    assert!(
        fixture.release.send(()).is_err(),
        "the cancelled retirement's in-flight probe is joined before the stop returns"
    );
    assert!(
        fixture.requests.try_recv().is_err(),
        "the retired owner's held probe never reaches the host"
    );
    assert!(
        !fixture.family.claims(&generate_request()),
        "the stop leaves generation unclaimed"
    );
}

#[tokio::test(start_paused = true)]
async fn an_activation_superseded_by_a_cancelled_activation_is_refused() {
    let mut fixture = Fixture::holding_a_probe().await;
    let native = fixture.native();
    let generate = generate_request();

    // Every check below is reached only once the owner is composed.
    let mut stop = pin!(deactivate_families(
        &native,
        StopMode::Stop,
        Instant::now() + BUDGET
    ));
    assert!(
        poll_once(stop.as_mut()).await.is_pending(),
        "the stop holds the transition while it joins the running owner"
    );
    let mut superseded = pin!(activate_families(&native, &fixture.ctx, BUDGET));
    assert!(
        poll_once(superseded.as_mut()).await.is_pending(),
        "the activation queues behind the stop"
    );
    {
        let mut successor = pin!(activate_families(&native, &fixture.ctx, BUDGET));
        assert!(
            poll_once(successor.as_mut()).await.is_pending(),
            "the successor activation queues behind both"
        );
    }
    // The successor is dropped there, cancelled before it ever holds the transition.
    let stop = async {
        let failures = stop.await;
        (failures, fixture.family.claims(&generate))
    };
    let ((failures, claimed_at_stop), activated) = tokio::join!(stop, superseded);
    assert!(failures.is_empty(), "the stop succeeds");
    assert!(!claimed_at_stop, "the stop returns unclaimed");
    let name = fixture.family.name();
    let refused = match &activated {
        Ok(report) => report.ordinary.iter().any(|failure| failure.family == name),
        Err(failure) => failure.family == name,
    };
    assert!(
        refused,
        "an activation superseded by a cancelled one is refused, never reported as a success"
    );
    assert!(
        !fixture.family.claims(&generate),
        "the refused activation leaves the family stopped"
    );
    assert!(
        fixture.release.send(()).is_err(),
        "the stop joined the running owner's held probe"
    );
    assert!(
        fixture.requests.try_recv().is_err(),
        "no owner reaches the host"
    );
}

#[tokio::test(start_paused = true)]
async fn an_activation_overtaken_by_a_cancelled_stop_during_retirement_is_refused() {
    let mut fixture = Fixture::holding_a_probe().await;
    let native = fixture.native();
    let generate = generate_request();

    // Every check below is reached only once the owner is composed.
    let mut overtaken = pin!(activate_families(&native, &fixture.ctx, BUDGET));
    {
        let mut holder = pin!(activate_families(&native, &fixture.ctx, BUDGET));
        assert!(
            poll_once(holder.as_mut()).await.is_pending(),
            "the re-activation holds the transition while it retires the running owner"
        );
        assert!(
            poll_once(overtaken.as_mut()).await.is_pending(),
            "the older activation queues behind the re-activation"
        );
        {
            let mut stop = pin!(deactivate_families(
                &native,
                StopMode::Stop,
                Instant::now() + BUDGET
            ));
            assert!(
                poll_once(stop.as_mut()).await.is_pending(),
                "the newer stop queues behind both"
            );
        }
        // The newer stop is dropped there, cancelled before it ever holds the transition.
    }
    // The re-activation is dropped while it awaits the retirement, which stays unfinished.
    let activated = overtaken.await;
    let name = fixture.family.name();
    let refused = match &activated {
        Ok(report) => report.ordinary.iter().any(|failure| failure.family == name),
        Err(failure) => failure.family == name,
    };
    assert!(
        refused,
        "an activation overtaken only by a cancelled stop is refused while a retirement is \
         unfinished, never reported as a success"
    );
    assert!(
        !fixture.family.claims(&generate),
        "the refused activation leaves generation unclaimed"
    );
    let failures = deactivate_families(&native, StopMode::Stop, Instant::now() + BUDGET).await;
    assert!(
        failures.is_empty(),
        "an explicit stop resumes the retirement"
    );
    assert!(
        fixture.release.send(()).is_err(),
        "the explicit stop joined the retired owner's held probe"
    );
    assert!(
        fixture.requests.try_recv().is_err(),
        "no owner reaches the host"
    );
}
