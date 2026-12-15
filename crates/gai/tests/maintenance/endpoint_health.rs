//! Endpoint health coordination with a recorded snapshot and synthetic probes.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gobby_ai::providers::endpoint_health::{
    EndpointHealth, HealthTarget, ProbeOutcome, ProbeRefusal, ProbeSuccess,
};
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{advance, sleep, timeout};

struct ProbeCall {
    target: HealthTarget,
    answer: oneshot::Sender<ProbeOutcome>,
}

impl ProbeCall {
    fn succeed(self) {
        self.succeed_with(1);
    }

    fn succeed_with(self, model_count: usize) {
        let success = ProbeSuccess {
            served_model: self.target.model,
            model_count,
        };
        assert!(
            self.answer.send(ProbeOutcome::Healthy(success)).is_ok(),
            "active synthetic probe"
        );
    }

    fn refuse(self, refusal: ProbeRefusal) {
        assert!(
            self.answer.send(ProbeOutcome::Refused(refusal)).is_ok(),
            "active synthetic probe"
        );
    }
}

fn held_probe(
    calls: mpsc::UnboundedSender<ProbeCall>,
) -> impl Fn(HealthTarget) -> BoxFut<'static, Option<ProbeOutcome>> {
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
            protocol: "openai-compatible".into(),
            provider_label: "OpenAI Compatible".into(),
            wire_api: "chat-completions".into(),
            api_base: Some("http://127.0.0.1:1/v1".into()),
            model: model.into(),
            revision: 0,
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
    let mut primary = local[0].clone();
    primary["api_base"] = json!("http://127.0.0.1:1");
    let mut stable = primary.clone();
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
    json!([primary, stable])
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
    let (changes, config_rx) = watch::channel(Some(config("fixture-a")));
    let (probe, mut calls) = mpsc::unbounded_channel();
    let health = EndpointHealth::start(config_rx, held_probe(probe));
    assert_eq!(
        json!(health.snapshot()),
        with_stable_endpoint(&recorded["pending"], false),
        "initial pending rows publish in configured order"
    );

    // Both probes start before either response is released.
    let [first, second] = next_batch(&mut calls, "fixture-a").await;
    changes.send_replace(Some(config("fixture-intermediate")));
    changes.send_replace(Some(config("fixture-b")));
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

const CREDENTIALED_BASE: &str =
    "http://fixture-user:fixture-password@127.0.0.1:8001/v1?api_key=fixture-query-value";
const MALFORMED_BASE: &str = "fixture-malformed-value@127.0.0.1:8002/v1";

fn target(name: &str, api_base: &str) -> HealthTarget {
    HealthTarget {
        name: name.into(),
        protocol: "openai-compatible".into(),
        provider_label: "OpenAI Compatible".into(),
        wire_api: "chat-completions".into(),
        api_base: Some(api_base.into()),
        model: format!("{name}-model"),
        revision: 0,
    }
}

fn public_row(name: &str, api_base: Option<&str>, status: Value) -> Value {
    let mut row = json!({
        "name": name,
        "protocol": "openai-compatible",
        "provider_label": "OpenAI Compatible",
        "wire_api": "chat-completions",
        "api_base": api_base,
        "model": format!("{name}-model"),
    });
    let (Some(row_fields), Value::Object(status)) = (row.as_object_mut(), status) else {
        panic!("public rows and statuses are objects");
    };
    row_fields.extend(status);
    row
}

fn unhealthy(error: &str) -> Value {
    json!({"healthy": false, "served_model": null, "model_count": null, "error": error})
}

fn healthy(name: &str, model_count: usize) -> Value {
    json!({
        "healthy": true,
        "served_model": format!("{name}-model"),
        "model_count": model_count,
        "error": null,
    })
}

#[tokio::test(start_paused = true)]
async fn endpoint_health_public_projection_omits_configured_path() {
    let configured_base = "http://127.0.0.1:8003/provider-prefix/v1";
    let (_changes, config_rx) = watch::channel(Some(vec![target("ordinary", configured_base)]));
    let (probe, mut calls) = mpsc::unbounded_channel();
    let health = EndpointHealth::start(config_rx, held_probe(probe));

    let snapshot = health.snapshot();
    let call = next_call(&mut calls).await;
    health.stop().await;

    assert_eq!(call.target.api_base.as_deref(), Some(configured_base));
    assert_eq!(snapshot.len(), 1);
    assert_eq!(
        json!(&snapshot[0])["api_base"],
        json!("http://127.0.0.1:8003"),
        "the public row publishes the origin only"
    );
}

#[tokio::test(start_paused = true)]
async fn endpoint_health_strips_url_and_uses_fixed_probe_reasons() {
    let targets = vec![
        target("credentialed", CREDENTIALED_BASE),
        target("malformed", MALFORMED_BASE),
        target("ordinary", "http://127.0.0.1:8003/v1"),
        target("hung", "http://127.0.0.1:8004/v1"),
    ];
    let (_changes, config_rx) = watch::channel(Some(targets));
    let (probe, mut calls) = mpsc::unbounded_channel();
    let health = EndpointHealth::start(config_rx, held_probe(probe));
    let public_bases = [
        ("credentialed", Some("http://127.0.0.1:8001")),
        ("malformed", None),
        ("ordinary", Some("http://127.0.0.1:8003")),
        ("hung", Some("http://127.0.0.1:8004")),
    ];
    let rows = |statuses: [Value; 4]| {
        Value::Array(
            public_bases
                .iter()
                .zip(statuses)
                .map(|((name, api_base), status)| public_row(name, *api_base, status))
                .collect(),
        )
    };
    let pending_snapshot = json!(health.snapshot());
    assert_eq!(
        pending_snapshot,
        rows([0; 4].map(|_| unhealthy("probe pending"))),
        "pending rows publish the public URL in configured order"
    );

    let mut started = BTreeMap::new();
    for _ in 0..4 {
        let call = next_call(&mut calls).await;
        started.insert(call.target.name.clone(), call);
    }
    // Probes keep the configured binding; only the public rows drop it.
    assert_eq!(
        started["credentialed"].target.api_base.as_deref(),
        Some(CREDENTIALED_BASE)
    );
    assert_eq!(
        started["malformed"].target.api_base.as_deref(),
        Some(MALFORMED_BASE)
    );
    let hung = started.remove("hung").expect("hung probe started");
    started
        .remove("credentialed")
        .expect("credentialed probe started")
        .succeed_with(2);
    // A dropped answer is a probe that completed without a result.
    drop(
        started
            .remove("malformed")
            .expect("malformed probe started"),
    );
    started
        .remove("ordinary")
        .expect("ordinary probe started")
        .succeed();
    // Run the paused clock past the hung probe's timeout before reading the batch.
    sleep(Duration::from_secs(2)).await;
    let settled_snapshot = json!(health.snapshot());
    assert_eq!(
        settled_snapshot,
        rows([
            healthy("credentialed", 2),
            unhealthy("probe returned no result"),
            healthy("ordinary", 1),
            unhealthy("Endpoint health probe failed"),
        ]),
        "settled rows keep the pending public URL and fixed probe reasons"
    );
    for snapshot in [&pending_snapshot, &settled_snapshot] {
        let serialized = snapshot.to_string();
        for raw in [
            "fixture-user",
            "fixture-password",
            "fixture-query-value",
            "fixture-malformed-value",
        ] {
            assert!(
                !serialized.contains(raw),
                "public rows never carry configured URL parts"
            );
        }
    }
    drop(hung);
}

#[tokio::test(start_paused = true)]
async fn endpoint_health_publishes_fixed_reasons_for_refused_probes() {
    let targets = vec![
        target("auto-refused", "http://127.0.0.1:8007/v1"),
        target("absent", "http://127.0.0.1:8008/v1"),
        target("served", "http://127.0.0.1:8009/v1"),
    ];
    let (_changes, config_rx) = watch::channel(Some(targets));
    let (probe, mut calls) = mpsc::unbounded_channel();
    let health = EndpointHealth::start(config_rx, held_probe(probe));
    let mut started = BTreeMap::new();
    for _ in 0..3 {
        let call = next_call(&mut calls).await;
        started.insert(call.target.name.clone(), call);
    }
    started
        .remove("auto-refused")
        .expect("auto-refused probe started")
        .refuse(ProbeRefusal::VllmAutoSelection);
    started
        .remove("absent")
        .expect("absent probe started")
        .refuse(ProbeRefusal::VllmModelNotServed);
    started
        .remove("served")
        .expect("served probe started")
        .succeed();
    sleep(Duration::from_millis(1)).await;
    let settled = json!(health.snapshot());
    assert_eq!(
        settled,
        json!([
            public_row(
                "auto-refused",
                Some("http://127.0.0.1:8007"),
                unhealthy("vLLM auto selection requires exactly one served model"),
            ),
            public_row(
                "absent",
                Some("http://127.0.0.1:8008"),
                unhealthy("vLLM endpoint does not serve the configured model"),
            ),
            public_row(
                "served",
                Some("http://127.0.0.1:8009"),
                healthy("served", 1)
            ),
        ]),
        "each refusal publishes its own fixed reason beside a healthy control"
    );
    health.stop().await;
}

/// Records, synchronously, that the probe future holding it was destroyed.
struct Teardown(Arc<AtomicBool>);

impl Drop for Teardown {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[tokio::test(start_paused = true)]
async fn endpoint_health_stop_joins_in_flight_probe() {
    let torn_down = Arc::new(AtomicBool::new(false));
    let (entries, mut entered) = mpsc::unbounded_channel();
    let (recorder, mut calls) = mpsc::unbounded_channel();
    let probe = {
        let torn_down = Arc::clone(&torn_down);
        move |target: HealthTarget| -> BoxFut<'static, Option<ProbeOutcome>> {
            let (answer, response) = oneshot::channel();
            assert!(recorder.send(ProbeCall { target, answer }).is_ok());
            let torn_down = Arc::clone(&torn_down);
            let entries = entries.clone();
            Box::pin(async move {
                // The guard exists only once the probe future has entered.
                let _teardown = Teardown(torn_down);
                assert!(entries.send(()).is_ok());
                response.await.ok()
            })
        }
    };
    let (changes, config_rx) =
        watch::channel(Some(vec![target("held", "http://127.0.0.1:8005/v1")]));
    let health = EndpointHealth::start(config_rx, probe);
    let held = next_call(&mut calls).await;
    timeout(Duration::from_millis(50), entered.recv())
        .await
        .expect("held probe entered its future")
        .expect("entry recorder still open");
    assert!(!torn_down.load(Ordering::SeqCst));

    health.stop().await;
    assert!(
        torn_down.load(Ordering::SeqCst),
        "stop returns only after the in-flight probe is torn down"
    );
    assert!(
        held.answer
            .send(ProbeOutcome::Healthy(ProbeSuccess {
                served_model: "held-model".into(),
                model_count: 1,
            }))
            .is_err(),
        "a stopped probe cannot publish"
    );

    changes.send_replace(Some(vec![target("held", "http://127.0.0.1:8006/v1")]));
    sleep(Duration::from_secs(61)).await;
    assert!(
        calls.try_recv().is_err(),
        "a stopped owner starts no further probes"
    );
}
