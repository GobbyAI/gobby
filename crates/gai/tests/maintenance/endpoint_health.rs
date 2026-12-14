//! Endpoint health coordination with a recorded snapshot and synthetic probes.

use std::time::Duration;

use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{advance, sleep, timeout};

#[derive(Clone)]
struct HealthTarget {
    name: String,
    model: String,
}

type ProbeResult = (String, usize);

// RED uses a dormant shape until the native coordinator is available.
struct EndpointHealth;

impl EndpointHealth {
    fn start(
        config: watch::Receiver<Vec<HealthTarget>>,
        probe: impl Fn(HealthTarget) -> BoxFut<'static, Option<ProbeResult>> + Send + Sync + 'static,
    ) -> Self {
        drop((config, probe));
        Self
    }

    fn snapshot(&self) -> Vec<Value> {
        vec![]
    }
}

struct ProbeCall {
    target: HealthTarget,
    answer: oneshot::Sender<ProbeResult>,
}

impl ProbeCall {
    fn succeed(self) {
        self.answer
            .send((self.target.model, 1))
            .expect("active synthetic probe");
    }
}

fn held_probe(
    calls: mpsc::UnboundedSender<ProbeCall>,
) -> impl Fn(HealthTarget) -> BoxFut<'static, Option<ProbeResult>> {
    move |target| {
        let (answer, response) = oneshot::channel();
        assert!(calls.send(ProbeCall { target, answer }).is_ok());
        Box::pin(async move { response.await.ok() })
    }
}

fn config(model: &str) -> Vec<HealthTarget> {
    [("local", model), ("another-local", "fixture-stable")]
        .into_iter()
        .map(|(name, model)| HealthTarget {
            name: name.into(),
            model: model.into(),
        })
        .collect()
}

fn recorded_epoch() -> Value {
    let corpus: Value = serde_json::from_str(include_str!(
        "../../../../tests/contracts/fixtures/ai_1c/health.json"
    ))
    .expect("recorded health corpus");
    corpus["cases"]
        .as_array()
        .expect("health cases")
        .iter()
        .find(|case| case["id"] == "health_config_epoch")
        .expect("recorded epoch")["expect"]["result"]
        .clone()
}

fn with_stable_endpoint(local: &Value, healthy: bool) -> Value {
    let mut stable = local[0].clone();
    stable["name"] = json!("another-local");
    stable["model"] = json!("fixture-stable");
    stable["healthy"] = json!(healthy);
    stable["served_model"] = if healthy {
        json!("fixture-stable")
    } else {
        Value::Null
    };
    stable["model_count"] = if healthy { json!(1) } else { Value::Null };
    stable["error"] = if healthy {
        Value::Null
    } else {
        json!("probe pending")
    };
    json!([local[0], stable])
}

async fn next_call(calls: &mut mpsc::UnboundedReceiver<ProbeCall>) -> ProbeCall {
    timeout(Duration::from_millis(50), calls.recv())
        .await
        .expect("health probe started")
        .expect("probe recorder still open")
}

async fn next_batch(calls: &mut mpsc::UnboundedReceiver<ProbeCall>, model: &str) -> [ProbeCall; 2] {
    let first = next_call(calls).await;
    let second = next_call(calls).await;
    let mut observed = [
        (first.target.name.as_str(), first.target.model.as_str()),
        (second.target.name.as_str(), second.target.model.as_str()),
    ];
    observed.sort_unstable();
    assert_eq!(
        observed,
        [("another-local", "fixture-stable"), ("local", model)]
    );
    [first, second]
}

#[tokio::test(start_paused = true)]
async fn endpoint_health_rejects_stale_probe_after_epoch_and_coalesces_wakes() {
    let recorded = recorded_epoch();
    let (changes, config_rx) = watch::channel(config("fixture-a"));
    let (probe, mut calls) = mpsc::unbounded_channel();
    let health = EndpointHealth::start(config_rx, held_probe(probe));
    assert_eq!(
        json!(health.snapshot()),
        with_stable_endpoint(&recorded["pending"], false),
        "initial pending rows publish in configured order"
    );

    // Both probes start before either response is released.
    let [first, second] = next_batch(&mut calls, "fixture-a").await;
    changes.send_replace(config("fixture-intermediate"));
    changes.send_replace(config("fixture-b"));
    sleep(Duration::from_millis(1)).await;
    let pending = with_stable_endpoint(&recorded["between"], false);
    assert_eq!(json!(health.snapshot()), pending);

    second.succeed();
    first.succeed();
    let [current, companion] = next_batch(&mut calls, "fixture-b").await;
    assert_eq!(
        json!(health.snapshot()),
        pending,
        "obsolete results cannot overwrite the pending configuration"
    );
    companion.succeed();
    current.succeed();
    sleep(Duration::from_millis(1)).await;
    let expected = with_stable_endpoint(&recorded["final"], true);
    let mut snapshot = health.snapshot();
    assert_eq!(json!(snapshot), expected);
    snapshot.clear();
    assert_eq!(json!(health.snapshot()), expected, "callers own their copy");

    assert!(
        timeout(Duration::from_secs(59), calls.recv())
            .await
            .is_err()
    );
    advance(Duration::from_secs(1)).await;
    let [first, second] = next_batch(&mut calls, "fixture-b").await;
    second.succeed();
    first.succeed();
}
