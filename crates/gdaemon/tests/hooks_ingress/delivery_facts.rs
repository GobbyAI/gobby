//! The facts admission hands execution about a delivery's caller, and the refusal execution
//! answers when that caller may not act.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::http::HeaderValue;
use gobby_core::admission::{
    Admission, AgentClaims, Caller, PendingSocketPeer, ProcessStart, SocketPeerProbe,
    VerifiedSocketPeer,
};
use gobby_core::family::{Extensions as ContextExtensions, FamilyContext};
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_ingress::adapter_execution::{
    AdapterExecution, AdapterExecutionError, AdapterExecutionPort, AdapterOutcome, AdmittedDelivery,
};
use gobby_ingress::family::HooksFamily;
use serde_json::json;
use tower_service::Service;

use super::{
    DoorParts, HUB_MACHINE_ID, Home, PEER, ScriptedAdapter, Step, context, continue_answer,
    envelope, hook_post, observe, observe_with_calls, scripted_door,
};

const AGENT_RUN_HEADER: &str = "x-gobby-agent-run-id";
/// Values no other part of a delivery prints.
const PEER_PID: u32 = 918_273_645;
const PEER_START: i64 = 1_766_998_877_665_544;

fn synthetic_peer() -> VerifiedSocketPeer {
    VerifiedSocketPeer::new(PEER_PID, ProcessStart::from_unix_micros(PEER_START), None)
}

/// A kernel observation that answers the synthetic peer and counts its reads.
#[derive(Default)]
struct CountedProbe(AtomicUsize);

impl SocketPeerProbe for CountedProbe {
    fn probe(&self) -> Option<VerifiedSocketPeer> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Some(synthetic_peer())
    }
}

/// Records the caller facts of each delivery it runs.
#[derive(Default)]
struct FactRecorder(Mutex<Vec<(bool, Option<VerifiedSocketPeer>)>>);

impl AdapterExecution for FactRecorder {
    fn execute(
        &self,
        delivery: AdmittedDelivery,
    ) -> BoxFut<'_, Result<AdapterOutcome, AdapterExecutionError>> {
        self.0
            .lock()
            .expect("the facts")
            .push((delivery.agent_run, delivery.peer));
        Box::pin(async { Ok(continue_answer()) })
    }
}

/// Prints the delivery as a log line would, with both caller facts set.
#[derive(Default)]
struct PrintedDelivery(Mutex<String>);

impl AdapterExecution for PrintedDelivery {
    fn execute(
        &self,
        mut delivery: AdmittedDelivery,
    ) -> BoxFut<'_, Result<AdapterOutcome, AdapterExecutionError>> {
        delivery.agent_run = true;
        delivery.peer = Some(synthetic_peer());
        *self.0.lock().expect("the printed delivery") = format!("{delivery:?}");
        Box::pin(async { Ok(continue_answer()) })
    }
}

/// Delivers one hook to the family's own router. The front door removes an observation it did
/// not make, so a synthetic one only reaches admission here.
async fn deliver(
    adapter: Arc<impl AdapterExecution + 'static>,
    agent_run: Option<&'static str>,
    claims: Option<AgentClaims>,
    probe: Option<Arc<CountedProbe>>,
) {
    let home = Home::new(Some(HUB_MACHINE_ID));
    let mut extensions = ContextExtensions::new();
    extensions.insert(AdapterExecutionPort(adapter));
    let state = Arc::new(context(
        &home.path,
        DoorParts {
            extensions,
            ..DoorParts::default()
        },
    ));
    let mut router = HooksFamily::<Arc<FamilyContext>>::new(|state| state.as_ref())
        .router()
        .with_state(state);
    let mut request = hook_post(
        "n-1767225600000-fixture-delivery-facts",
        &envelope(HUB_MACHINE_ID, json!("Notification")),
        None,
    );
    if let Some(run) = agent_run {
        request.headers_mut().insert(
            AGENT_RUN_HEADER,
            HeaderValue::from_bytes(run.as_bytes()).expect("a header value"),
        );
    }
    if let Some(claims) = claims {
        request
            .extensions_mut()
            .insert(Admission::Admitted(Caller::Agent(claims)));
    }
    if let Some(probe) = probe {
        request
            .extensions_mut()
            .insert(PendingSocketPeer::new(probe));
    }
    let response = Service::call(&mut router, request)
        .await
        .expect("the router answers");
    assert_eq!(
        observe(response).await,
        json!({"status": 200, "body": {"continue": true}}),
        "the delivery reaches execution"
    );
}

/// The facts of the one delivery made with `agent_run` and `probe` by no verified agent.
async fn facts(
    agent_run: Option<&'static str>,
    probe: Option<Arc<CountedProbe>>,
) -> (bool, Option<VerifiedSocketPeer>) {
    facts_as(agent_run, None, probe).await
}

/// [`facts`] of a delivery the front door admitted with `claims`.
async fn facts_as(
    agent_run: Option<&'static str>,
    claims: Option<AgentClaims>,
    probe: Option<Arc<CountedProbe>>,
) -> (bool, Option<VerifiedSocketPeer>) {
    let recorder = Arc::new(FactRecorder::default());
    deliver(Arc::clone(&recorder), agent_run, claims, probe).await;
    let mut seen = std::mem::take(&mut *recorder.0.lock().expect("the facts"));
    assert_eq!(seen.len(), 1, "one delivery runs once");
    seen.remove(0)
}

#[tokio::test]
async fn a_delivery_carries_the_process_behind_its_socket() {
    let probe = Arc::new(CountedProbe::default());
    assert_eq!(
        facts(None, Some(Arc::clone(&probe))).await,
        (false, Some(synthetic_peer()))
    );
    assert_eq!(probe.0.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn an_unverified_agent_run_header_is_carried_as_presence_and_its_process_is_read() {
    for run in ["run-1", "rün-1"] {
        let probe = Arc::new(CountedProbe::default());
        assert_eq!(
            facts(Some(run), Some(Arc::clone(&probe))).await,
            (true, Some(synthetic_peer())),
            "{run}"
        );
        assert_eq!(
            probe.0.load(Ordering::SeqCst),
            1,
            "a header proves no run: {run}"
        );
    }
}

#[tokio::test]
async fn only_a_verified_agent_run_skips_the_probe() {
    let claims = |run: Option<&str>| AgentClaims {
        kind: "session".to_owned(),
        session_id: "11111111-1111-4111-8111-111111111111".to_owned(),
        project_id: "22222222-2222-4222-8222-222222222222".to_owned(),
        machine_id: HUB_MACHINE_ID.to_owned(),
        agent_run_id: run.map(str::to_owned),
        managed_execution_id: None,
        iat: 1_700_000_000,
        exp: 4_102_444_800,
    };
    let probe = Arc::new(CountedProbe::default());
    let run = facts_as(
        Some("run-1"),
        Some(claims(Some("run-1"))),
        Some(Arc::clone(&probe)),
    );
    assert_eq!(run.await, (true, None));
    assert_eq!(
        probe.0.load(Ordering::SeqCst),
        0,
        "a verified run claims no session, so nothing needs its process"
    );
    let session = facts_as(Some("run-1"), Some(claims(None)), Some(Arc::clone(&probe)));
    assert_eq!(session.await, (true, Some(synthetic_peer())));
    assert_eq!(probe.0.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn an_empty_agent_run_header_is_no_agent_run() {
    let probe = Arc::new(CountedProbe::default());
    assert_eq!(
        facts(Some(""), Some(Arc::clone(&probe))).await,
        (false, Some(synthetic_peer()))
    );
    assert_eq!(probe.0.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_delivery_with_no_socket_observation_proves_no_peer() {
    assert_eq!(facts(None, None).await, (false, None));
}

#[tokio::test]
async fn a_printed_delivery_says_a_peer_was_verified_and_never_which() {
    let printed = Arc::new(PrintedDelivery::default());
    deliver(Arc::clone(&printed), None, None, None).await;
    let printed = printed.0.lock().expect("the printed delivery").clone();
    for field in ["agent_run: true", r#"peer: Some("verified")"#] {
        assert!(printed.contains(field), "the delivery prints `{field}`");
    }
    for private in [PEER_PID.to_string(), PEER_START.to_string()] {
        assert!(
            !printed.contains(&private),
            "the delivery prints no process identity"
        );
    }
}

fn forbidden() -> Arc<ScriptedAdapter> {
    ScriptedAdapter::new([Step::Fail(AdapterExecutionError::Forbidden {
        code: "synthetic_refusal",
    })])
}

#[tokio::test]
async fn a_forbidden_execution_answers_403_with_its_code_alone() {
    let home = Home::new(Some(HUB_MACHINE_ID));
    let adapter = forbidden();
    let door = scripted_door(&home.path, Arc::clone(&adapter), json!({}));
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let body = envelope(HUB_MACHINE_ID, json!("Notification"));
    let refused = door
        .handle(
            hook_post("n-1767225600000-fixture-forbidden", &body, None),
            peer,
            false,
        )
        .await;
    assert_eq!(
        observe_with_calls(refused, &adapter).await,
        json!({"status": 403, "body": {"code": "synthetic_refusal"}, "adapter_calls": 1})
    );
}

#[tokio::test]
async fn a_forbidden_execution_releases_the_claim_for_redelivery() {
    let home = Home::new(Some(HUB_MACHINE_ID));
    let adapter = forbidden();
    let door = scripted_door(&home.path, Arc::clone(&adapter), json!({}));
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let envelope_id = "n-1767225600000-fixture-forbidden-again";
    let body = envelope(HUB_MACHINE_ID, json!("Notification"));
    door.handle(hook_post(envelope_id, &body, None), peer, false)
        .await;
    assert!(
        !home.marker_path(envelope_id).exists(),
        "a refused caller records no terminal answer"
    );
    let admitted = door
        .handle(hook_post(envelope_id, &body, None), peer, false)
        .await;
    assert_eq!(
        observe_with_calls(admitted, &adapter).await,
        json!({"status": 200, "body": {"continue": true}, "adapter_calls": 2}),
        "the released claim lets the redelivery run"
    );
}
