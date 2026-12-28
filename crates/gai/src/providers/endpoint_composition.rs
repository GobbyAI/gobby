//! Native composition of the endpoint health owner: targets projected from every AI
//! configuration snapshot the shared state publishes, and the probe each target runs through
//! the AI host.

use std::hash::RandomState;
use std::sync::Arc;
use std::time::Duration;

use axum::http::header::AUTHORIZATION;
use axum::http::{HeaderMap, HeaderValue, Method};
use bytes::Bytes;
use gobby_core::route_family::BoxFut;
use gobby_runtime::pystr::strip;
use serde_json::Value;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use super::endpoint_health::{
    EndpointHealth, HealthRow, HealthTarget, ProbeOutcome, ProbeRefusal, ProbeSuccess,
};
use super::list::local_provider_label;
use crate::AiState;
use crate::config::{AiConfigSnapshot, GenerationEndpoint};
use crate::host::{HostRequest, HostTimeouts};
use crate::llm::vllm_origin;

#[cfg(test)]
mod tests;

/// httpx `timeout=1.5` of `probe_generation_endpoint` (servers/local_provider_models.py).
const PROBE_TIMEOUTS: HostTimeouts = HostTimeouts {
    connect: Duration::from_millis(1500),
    read: Duration::from_millis(1500),
};
const VLLM: &str = "vllm";
const VLLM_AUTO_MODEL: &str = "auto";

/// The endpoint health owner and the forwarder that feeds it projected targets.
pub(crate) struct ComposedHealth {
    forwarder: Forwarder,
    owner: EndpointHealth,
}

/// Aborts the forwarder when dropped, so an abandoned teardown leaves no forwarder running.
struct Forwarder(JoinHandle<()>);

impl Drop for Forwarder {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl ComposedHealth {
    /// Start the owner over the snapshot `state` holds now. The forwarder's receiver marks
    /// that snapshot read as it samples it, so every later publication reaches the forwarder.
    pub(crate) fn start(state: Arc<AiState>) -> Self {
        let keys = RandomState::new();
        let mut snapshots = state.config_updates();
        let sampled = snapshots.borrow_and_update().clone();
        let (targets, config) = watch::channel(sampled.map(|snapshot| project(&snapshot, &keys)));
        let forwarder = tokio::spawn({
            let keys = keys.clone();
            async move {
                while snapshots.changed().await.is_ok() {
                    let published = snapshots.borrow_and_update().clone();
                    // An absent snapshot keeps the previous targets.
                    if let Some(snapshot) = published {
                        targets.send_replace(Some(project(&snapshot, &keys)));
                    }
                }
                // Keep the owner's configuration open until teardown aborts this task.
                std::future::pending::<()>().await;
            }
        });
        // A bound sender takes its authority from the published snapshot, so the owner then
        // decides each batch's freshness against that publisher. The ordinary host does not.
        let authority = state.endpoint_health_http().map(|_| state.config_updates());
        let probe = move |target| -> BoxFut<'static, Option<ProbeOutcome>> {
            // Only infallible clones run here. Snapshot reads, key resolution and host I/O
            // run inside the returned future, which the owner's probe set holds and joins.
            let state = Arc::clone(&state);
            let keys = keys.clone();
            Box::pin(async move { probe(&state, &keys, target).await })
        };
        let owner = match authority {
            Some(authority) => EndpointHealth::start_bound(config, authority, probe),
            None => EndpointHealth::start(config, probe),
        };
        Self {
            forwarder: Forwarder(forwarder),
            owner,
        }
    }

    /// The owner's cached rows.
    pub(crate) fn rows(&self) -> watch::Receiver<Vec<HealthRow>> {
        self.owner.rows()
    }

    /// Stop the forwarder, then return once the owner and every in-flight probe are gone.
    pub(crate) async fn stop(self) {
        let Self {
            mut forwarder,
            owner,
        } = self;
        forwarder.0.abort();
        // An aborted forwarder ends with a cancellation error.
        let _ = (&mut forwarder.0).await;
        owner.stop().await;
    }
}

/// Every configured generation endpoint of `snapshot` as a health target.
fn project(snapshot: &AiConfigSnapshot, keys: &RandomState) -> Vec<HealthTarget> {
    snapshot
        .generation_endpoints_in_order()
        .into_iter()
        .map(|(name, endpoint)| target(snapshot, keys, name, endpoint))
        .collect()
}

/// The public projection of one endpoint, revised by its key binding's opaque identity.
fn target(
    snapshot: &AiConfigSnapshot,
    keys: &RandomState,
    name: String,
    endpoint: GenerationEndpoint,
) -> HealthTarget {
    HealthTarget {
        revision: snapshot.generation_endpoint_key_identity(&name, keys),
        provider_label: local_provider_label(&endpoint.protocol).to_owned(),
        protocol: endpoint.protocol,
        wire_api: endpoint.wire_api,
        api_base: Some(endpoint.api_base),
        model: endpoint.model,
        name,
    }
}

/// Whether `snapshot` projects exactly `target`.
fn projects(snapshot: &AiConfigSnapshot, keys: &RandomState, target: &HealthTarget) -> bool {
    snapshot
        .generation_endpoints_in_order()
        .into_iter()
        .find(|(name, _)| *name == target.name)
        .is_some_and(|(name, endpoint)| self::target(snapshot, keys, name, endpoint) == *target)
}

/// Python `_probe_generation_endpoint_sync` (servers/local_provider_models.py:686-723). A vLLM
/// selection refusal is a typed refusal; any other failure yields no result. Nothing is logged.
async fn probe(state: &AiState, keys: &RandomState, target: HealthTarget) -> Option<ProbeOutcome> {
    // A changed endpoint is a new target, and the owner discards the row of a probe whose
    // target it has replaced. Resolve only the binding this target identifies.
    let mut updates = state.config_updates();
    let snapshot = updates.borrow_and_update().clone()?;
    if !projects(&snapshot, keys, &target) {
        return None;
    }
    let key = snapshot
        .generation_endpoint_key(&target.name, state.secrets())
        .await
        .ok()?;
    let mut headers = HeaderMap::new();
    if let Some(key) = key.filter(|key| !key.is_empty()) {
        let mut value = HeaderValue::from_str(&format!("Bearer {key}")).ok()?;
        value.set_sensitive(true);
        headers.insert(AUTHORIZATION, value);
    }
    let api_base = target.api_base.as_deref()?;
    let request = HostRequest {
        method: Method::GET,
        url: format!("{}/v1/models", vllm_origin(api_base)),
        headers,
        body: Bytes::new(),
        timeouts: PROBE_TIMEOUTS,
    };
    let response = match state.endpoint_health_http() {
        // The bound sender's authority is the sampled snapshot the request was built from, so
        // any later publication, even one with identical target values or a clear, retires the
        // request before the sender is invoked or while it is in flight.
        Some(http) => {
            // One read guard spans the final check and the sender's synchronous admission, so no
            // publication lands between them. The Ref reports a publication left unseen even
            // after its publisher closed. It is dropped before any await; a later publication
            // wins the biased select below and drops the owned future.
            let send = {
                let current = updates.borrow();
                if current.has_changed() {
                    return None;
                }
                http.send(snapshot, target.name.clone(), request)
            };
            let republished = async {
                if updates.changed().await.is_err() {
                    // A closed publisher publishes nothing further.
                    std::future::pending::<()>().await;
                }
            };
            tokio::select! {
                // A publication ready beside the response wins.
                biased;
                () = republished => return None,
                response = send => response.ok()?,
            }
        }
        None => {
            // The configuration may have moved while the key resolved. Recheck the exact target
            // after that await and before the send, with no await between them.
            state
                .config()
                .filter(|current| projects(current, keys, &target))?;
            state.host().send(request).await.ok()?
        }
    };
    // Only a success status carries a catalog; a redirect is not followed.
    if !response.status.is_success() {
        return None;
    }
    let catalog: Value = serde_json::from_slice(&response.body).ok()?;
    let served = served_models(&catalog);
    let served_model = if target.protocol == VLLM {
        match select_vllm(&target.model, &served) {
            Ok(model) => model,
            Err(refusal) => return Some(ProbeOutcome::Refused(refusal)),
        }
    } else {
        target.model
    };
    Some(ProbeOutcome::Healthy(ProbeSuccess {
        served_model,
        model_count: served.len(),
    }))
}

/// `_model_list` then `_first_string(model, "id", "model", "name")`
/// (servers/local_provider_models.py:539-547, :640-645): the `models` list before `data`,
/// object records only, no deduplication.
fn served_models(catalog: &Value) -> Vec<String> {
    let records = catalog
        .get("models")
        .and_then(Value::as_array)
        .or_else(|| catalog.get("data").and_then(Value::as_array));
    records
        .into_iter()
        .flatten()
        .filter_map(|record| {
            ["id", "model", "name"].iter().find_map(|key| {
                record
                    .get(*key)
                    .and_then(Value::as_str)
                    .map(strip)
                    .filter(|id| !id.is_empty())
            })
        })
        .map(str::to_owned)
        .collect()
}

/// `select_vllm_served_model` (agents/local_model.py:417-433). A refusal is typed with no
/// payload: the Python refusal text names the base and the served models.
fn select_vllm(requested: &str, served: &[String]) -> Result<String, ProbeRefusal> {
    let requested = strip(requested);
    if requested == VLLM_AUTO_MODEL {
        return match served {
            [only] => Ok(only.clone()),
            _ => Err(ProbeRefusal::VllmAutoSelection),
        };
    }
    served
        .iter()
        .any(|model| model == requested)
        .then(|| requested.to_owned())
        .ok_or(ProbeRefusal::VllmModelNotServed)
}

#[cfg(test)]
mod epoch_tests {
    use std::future::{Future, pending};
    use std::path::PathBuf;
    use std::task::{Context, Poll, Waker};

    use gobby_core::config::embedding_keys;
    use gobby_runtime::config::ActiveState;
    use gobby_runtime::secrets::SecretError;
    use serde_json::json;

    use super::*;
    use crate::EndpointHealthHttp;
    use crate::config::SecretSource;
    use crate::host::{AiHost, CommandError, CommandOutput, HostResponse, TransportError};

    #[derive(Default)]
    struct PendingProbe(Arc<()>);

    impl AiHost for PendingProbe {
        fn send(&self, _: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
            let in_flight = Arc::clone(&self.0);
            Box::pin(async move {
                let _in_flight = in_flight;
                pending().await
            })
        }

        fn run(&self, _: &[&str], _: Duration) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
            panic!("a health probe uses no subprocess")
        }

        fn which(&self, _: &str) -> Option<PathBuf> {
            None
        }

        fn jitter(&self, low: f64, _: f64) -> f64 {
            low
        }
    }

    impl EndpointHealthHttp for PendingProbe {
        fn send(
            &self,
            _: Arc<AiConfigSnapshot>,
            _: String,
            request: HostRequest,
        ) -> BoxFut<'_, Result<HostResponse, TransportError>> {
            AiHost::send(self, request)
        }
    }

    impl SecretSource for PendingProbe {
        fn open_sealed<'a>(
            &'a self,
            _: &'a str,
            _: &'a [u8],
        ) -> BoxFut<'a, Result<Vec<u8>, SecretError>> {
            panic!("a keyless health probe opens no binding")
        }

        fn secret<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
            panic!("a keyless health probe reads no secret")
        }
    }

    fn snapshot(revision: i64) -> Arc<AiConfigSnapshot> {
        let document = serde_json::from_value(json!({
            "active_values": {
                (embedding_keys::AI_MODEL): "synthetic-embed",
                (embedding_keys::AI_DIM): 2,
                "ai.generation.endpoints.synthetic.protocol": "openai-compatible",
                "ai.generation.endpoints.synthetic.api_base": "http://127.0.0.1:9/v1",
                "ai.generation.endpoints.synthetic.model": "synthetic-model",
            },
            "active_bindings": {}, "desired_values": {}, "desired_bindings": {},
            "desired_overrides": {}, "pending_restart_keys": [], "failed_live_keys": {},
        }))
        .expect("synthetic active state document");
        Arc::new(
            AiConfigSnapshot::from_active(ActiveState { revision, document }, "fixture")
                .expect("valid synthetic configuration"),
        )
    }

    fn probe_after_epoch_change(
        next: Option<Arc<AiConfigSnapshot>>,
    ) -> (Poll<Option<ProbeOutcome>>, usize) {
        let snapshot = snapshot(1);
        let keys = RandomState::new();
        let target = project(&snapshot, &keys).pop().expect("synthetic target");
        if let Some(ref replacement) = next {
            assert!(projects(replacement, &keys, &target), "target is unchanged");
        }
        let (publisher, config) = watch::channel(Some(snapshot));
        let host = Arc::new(PendingProbe::default());
        let state =
            AiState::with_endpoint_health_http(config, host.clone(), host.clone(), host.clone());
        let mut probe = std::pin::pin!(probe(&state, &keys, target));
        let mut context = Context::from_waker(Waker::noop());
        assert!(probe.as_mut().poll(&mut context).is_pending());
        assert_eq!(Arc::strong_count(&host.0), 2, "request is in flight");

        publisher.send_replace(next);

        let outcome = probe.as_mut().poll(&mut context);
        (outcome, Arc::strong_count(&host.0))
    }

    #[test]
    fn replacing_epoch_retires_probe_for_unchanged_target() {
        let (outcome, held) = probe_after_epoch_change(Some(snapshot(2)));
        assert!(
            matches!(outcome, Poll::Ready(None)),
            "retired probe returned no outcome"
        );
        assert_eq!(held, 1, "retired request was dropped");
    }

    #[test]
    fn clearing_epoch_retires_in_flight_health_probe() {
        let (outcome, held) = probe_after_epoch_change(None);
        assert!(
            matches!(outcome, Poll::Ready(None)),
            "retired probe returned no outcome"
        );
        assert_eq!(held, 1, "retired request was dropped");
    }

    /// A bound sender whose one response is released by the test.
    struct GatedProbe(std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<HostResponse>>>);

    impl EndpointHealthHttp for GatedProbe {
        fn send(
            &self,
            _: Arc<AiConfigSnapshot>,
            _: String,
            _: HostRequest,
        ) -> BoxFut<'_, Result<HostResponse, TransportError>> {
            let gate = self
                .0
                .lock()
                .expect("gate lock")
                .take()
                .expect("one request");
            Box::pin(async move { gate.await.map_err(|_| TransportError::Timeout) })
        }
    }

    #[test]
    fn publication_ready_beside_response_retires_probe() {
        let first = snapshot(1);
        let keys = RandomState::new();
        let target = project(&first, &keys).pop().expect("synthetic target");
        let (publisher, config) = watch::channel(Some(first));
        let (release, gate) = tokio::sync::oneshot::channel();
        let host = Arc::new(PendingProbe::default());
        let http = Arc::new(GatedProbe(std::sync::Mutex::new(Some(gate))));
        let state = AiState::with_endpoint_health_http(config, host.clone(), host, http);
        let mut probe = std::pin::pin!(probe(&state, &keys, target));
        let mut context = Context::from_waker(Waker::noop());
        assert!(probe.as_mut().poll(&mut context).is_pending());

        publisher.send_replace(Some(snapshot(2)));
        let healthy = HostResponse {
            status: axum::http::StatusCode::OK,
            headers: HeaderMap::new(),
            body: Bytes::from_static(br#"{"data":[{"id":"synthetic-model"}]}"#),
        };
        assert!(release.send(healthy).is_ok(), "response is ready");

        assert!(
            matches!(probe.as_mut().poll(&mut context), Poll::Ready(None)),
            "the ready publication retired the ready response"
        );
    }

    fn healthy_catalog(model: &'static str) -> HostResponse {
        HostResponse {
            status: axum::http::StatusCode::OK,
            headers: HeaderMap::new(),
            body: Bytes::from(format!(r#"{{"data":[{{"id":"{model}"}}]}}"#)),
        }
    }

    /// A bound sender that answers the `early` endpoint at once and holds the other one's
    /// first response until the test releases it; any later held request stays pending.
    struct SplitProbe {
        early: &'static str,
        /// Each early answer, counted as its response resolves.
        answered: watch::Sender<usize>,
        held: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<HostResponse>>>,
        /// 1 once the first held request is in flight, 2 once its future has ended.
        held_stage: Arc<watch::Sender<u8>>,
    }

    /// Marks the first held request ended when its future is dropped, however it ends.
    struct HeldEnded(Arc<watch::Sender<u8>>);

    impl Drop for HeldEnded {
        fn drop(&mut self) {
            self.0.send_replace(2);
        }
    }

    impl EndpointHealthHttp for SplitProbe {
        fn send(
            &self,
            _: Arc<AiConfigSnapshot>,
            _: String,
            request: HostRequest,
        ) -> BoxFut<'_, Result<HostResponse, TransportError>> {
            if request.url.starts_with(self.early) {
                // The probe returns in the same poll that resolves this response.
                return Box::pin(async move {
                    self.answered.send_modify(|answers| *answers += 1);
                    Ok(healthy_catalog("early-model"))
                });
            }
            let Some(held) = self.held.lock().expect("held lock").take() else {
                return Box::pin(pending());
            };
            let stage = Arc::clone(&self.held_stage);
            Box::pin(async move {
                let _ended = HeldEnded(Arc::clone(&stage));
                stage.send_replace(1);
                held.await.map_err(|_| TransportError::Timeout)
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn clear_with_pending_probe_keeps_early_result_unpublished() {
        let document = serde_json::from_value(json!({
            "active_values": {
                (embedding_keys::AI_MODEL): "synthetic-embed",
                (embedding_keys::AI_DIM): 2,
                "ai.generation.endpoints.early.protocol": "openai-compatible",
                "ai.generation.endpoints.early.api_base": "http://127.0.0.1:9/v1",
                "ai.generation.endpoints.early.model": "early-model",
                "ai.generation.endpoints.held.protocol": "openai-compatible",
                "ai.generation.endpoints.held.api_base": "http://127.0.0.1:10/v1",
                "ai.generation.endpoints.held.model": "held-model",
            },
            "active_bindings": {}, "desired_values": {}, "desired_bindings": {},
            "desired_overrides": {}, "pending_restart_keys": [], "failed_live_keys": {},
        }))
        .expect("synthetic active state document");
        let paired = AiConfigSnapshot::from_active(
            ActiveState {
                revision: 1,
                document,
            },
            "fixture",
        )
        .expect("valid synthetic configuration");
        let paired = Arc::new(paired);
        let (publisher, config) = watch::channel(Some(Arc::clone(&paired)));
        let (release, held) = tokio::sync::oneshot::channel();
        let host = Arc::new(PendingProbe::default());
        let http = Arc::new(SplitProbe {
            early: "http://127.0.0.1:9/",
            answered: watch::Sender::new(0),
            held: std::sync::Mutex::new(Some(held)),
            held_stage: Arc::new(watch::Sender::new(0)),
        });
        let mut answers = http.answered.subscribe();
        let mut stage = http.held_stage.subscribe();
        let state = AiState::with_endpoint_health_http(config, host.clone(), host, http.clone());
        let health = ComposedHealth::start(state);
        answers
            .wait_for(|answers| *answers == 1)
            .await
            .expect("the early probe of the first batch completed");
        stage
            .wait_for(|stage| *stage == 1)
            .await
            .expect("the held probe of the first batch is in flight");

        publisher.send_replace(None);
        assert!(
            release.send(healthy_catalog("held-model")).is_ok(),
            "held response is ready beside the clear"
        );
        stage
            .wait_for(|stage| *stage == 2)
            .await
            .expect("the held probe of the first batch ended");
        // Republish so a later batch probes again; paused time reaches a pending refresh only
        // once every task is idle. The owner's loop is sequential: a later batch's early answer
        // shows the first batch's publication decision is made, and that batch's held request
        // stays pending, so it publishes nothing before the read.
        publisher.send_replace(Some(paired));
        answers
            .wait_for(|answers| *answers == 2)
            .await
            .expect("a later batch started");

        let rows = health.owner.snapshot();
        assert_eq!(
            rows.len(),
            2,
            "cleared configuration keeps the previous targets"
        );
        assert!(
            rows.iter().all(|row| {
                let row = serde_json::to_value(row).expect("row serializes");
                row["healthy"] == json!(false) && row["error"] == json!("probe pending")
            }),
            "the cached rows stayed and no result probed under the cleared snapshot was published"
        );
        health.stop().await;
    }

    /// Opens the endpoint's sealed key only when the test releases it, and records every
    /// request the bound sender receives.
    #[derive(Default)]
    struct GatedKey {
        opened: std::sync::atomic::AtomicUsize,
        gate: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<Vec<u8>>>>,
        sent: std::sync::atomic::AtomicUsize,
    }

    impl SecretSource for GatedKey {
        fn open_sealed<'a>(
            &'a self,
            _: &'a str,
            _: &'a [u8],
        ) -> BoxFut<'a, Result<Vec<u8>, SecretError>> {
            self.opened
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let gate = self
                .gate
                .lock()
                .expect("gate lock")
                .take()
                .expect("one key opening");
            Box::pin(async move { Ok(gate.await.expect("key released")) })
        }

        fn secret<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
            panic!("a sealed binding reads no plain secret")
        }
    }

    impl EndpointHealthHttp for GatedKey {
        fn send(
            &self,
            _: Arc<AiConfigSnapshot>,
            _: String,
            _: HostRequest,
        ) -> BoxFut<'_, Result<HostResponse, TransportError>> {
            self.sent.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Box::pin(pending())
        }
    }

    fn sealed_snapshot(revision: i64) -> Arc<AiConfigSnapshot> {
        bound_snapshot(revision, "synthetic-fingerprint", Some("synthetic-sealed"))
    }

    fn bound_snapshot(
        revision: i64,
        fingerprint: &str,
        sealed: Option<&str>,
    ) -> Arc<AiConfigSnapshot> {
        let document = serde_json::from_value(json!({
            "active_values": {
                (embedding_keys::AI_MODEL): "synthetic-embed",
                (embedding_keys::AI_DIM): 2,
                "ai.generation.endpoints.synthetic.protocol": "openai-compatible",
                "ai.generation.endpoints.synthetic.api_base": "http://127.0.0.1:9/v1",
                "ai.generation.endpoints.synthetic.model": "synthetic-model",
                "ai.generation.endpoints.synthetic.api_key": "$secret:synthetic-endpoint-key",
            },
            "active_bindings": {"ai.generation.endpoints.synthetic.api_key": {
                "reference": "$secret:synthetic-endpoint-key",
                "fingerprint": fingerprint,
                "sealed": sealed,
            }},
            "desired_values": {}, "desired_bindings": {}, "desired_overrides": {},
            "pending_restart_keys": [], "failed_live_keys": {},
        }))
        .expect("synthetic active state document");
        Arc::new(
            AiConfigSnapshot::from_active(ActiveState { revision, document }, "fixture")
                .expect("valid synthetic configuration"),
        )
    }

    /// Every publication seals the same key again, with other bytes.
    #[test]
    fn only_another_key_renews_a_target_with_a_secret_key() {
        let keys = RandomState::new();
        let first = sealed_snapshot(1);
        let target = project(&first, &keys).pop().expect("synthetic target");
        let revision = |snapshot: &AiConfigSnapshot| {
            snapshot.generation_endpoint_key_identity("synthetic", &keys)
        };
        let again = bound_snapshot(2, "synthetic-fingerprint", Some("other-sealed"));
        assert_eq!(revision(&again), revision(&first), "the same key");
        assert!(projects(&again, &keys, &target), "the target stays");

        let rotated = bound_snapshot(2, "other-fingerprint", Some("other-sealed"));
        let unsealed = bound_snapshot(2, "synthetic-fingerprint", None);
        for changed in [rotated, unsealed] {
            assert_ne!(revision(&changed), revision(&first));
            assert!(!projects(&changed, &keys, &target));
        }
    }

    #[test]
    fn publication_during_preparation_retires_probe_before_sender() {
        let first = sealed_snapshot(1);
        let keys = RandomState::new();
        let target = project(&first, &keys).pop().expect("synthetic target");
        let replacement = sealed_snapshot(2);
        assert!(
            projects(&replacement, &keys, &target),
            "target is unchanged"
        );
        let (publisher, config) = watch::channel(Some(first));
        let (release, gate) = tokio::sync::oneshot::channel();
        let gated = Arc::new(GatedKey {
            gate: std::sync::Mutex::new(Some(gate)),
            ..GatedKey::default()
        });
        let host = Arc::new(PendingProbe::default());
        let state = AiState::with_endpoint_health_http(config, gated.clone(), host, gated.clone());
        let mut probe = std::pin::pin!(probe(&state, &keys, target));
        let mut context = Context::from_waker(Waker::noop());
        assert!(probe.as_mut().poll(&mut context).is_pending());
        assert_eq!(
            gated.opened.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "the key is opening"
        );

        // The publisher's last publication stays unseen after it closes.
        publisher.send_replace(Some(replacement));
        drop(publisher);
        assert!(
            release.send(b"synthetic-key".to_vec()).is_ok(),
            "key is ready"
        );

        assert!(
            matches!(probe.as_mut().poll(&mut context), Poll::Ready(None)),
            "the intervening publication retired the prepared probe"
        );
        assert_eq!(
            gated.sent.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "the sender was never invoked"
        );
    }
}
