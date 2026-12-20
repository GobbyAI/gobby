//! The session-bound token an adapter answer may carry: the caller gets it in the live response,
//! and the envelope ledger never stores it (routes/mcp/session_claim.py `attach_session_credential`,
//! called after the envelope is finalized).

use std::net::SocketAddr;
use std::sync::Arc;

use gobby_core::route_family::BoxFut;
use gobby_core::session_credential::{SESSION_CREDENTIAL_FIELD, SessionCredential};
use gobby_ingress::adapter_execution::{
    AdapterExecution, AdapterExecutionError, AdapterOutcome, AdmittedDelivery,
};
use serde_json::json;

use super::{
    Gate, HUB_MACHINE_ID, Home, PEER, PROJECT_ID, SESSION_ID, ScriptedAdapter, Step,
    continue_answer, envelope, observe, observe_with_calls, redeliver_until_settled, scripted_door,
    session_post,
};

/// A value no other part of a delivery or its marker prints.
const TOKEN: &str = "synthetic-session-token-918273645";

/// `{"continue": true}` with a minted token beside it.
pub(super) fn minted_answer() -> AdapterOutcome {
    AdapterOutcome {
        credential: Some(SessionCredential {
            token: TOKEN.to_owned(),
            session_id: SESSION_ID.to_owned(),
            project_id: PROJECT_ID.to_owned(),
            provider_session_id: "synthetic-provider-session".to_owned(),
        }),
        ..continue_answer()
    }
}

pub(super) fn assert_stores_no_token(home: &Home, envelope_id: &str) {
    let marker = std::fs::read_to_string(home.marker_path(envelope_id)).expect("the marker");
    assert!(marker.contains("continue"), "the answer is stored");
    assert!(
        !marker.contains(TOKEN) && !marker.contains(SESSION_CREDENTIAL_FIELD),
        "the stored envelope holds no token"
    );
}

/// FAIL at RED (the door drops the credential). The live response carries the token, with
/// Python's three fields and no other; the stored envelope does not, so a replay answers the
/// stored response without it.
#[tokio::test]
async fn a_session_token_reaches_the_live_response_and_never_the_envelope() {
    const ENVELOPE_ID: &str = "n-1767225600000-fixture-session-credential";
    let home = Home::new(Some(HUB_MACHINE_ID));
    let adapter = ScriptedAdapter::new([Step::Outcome(minted_answer())]);
    let door = scripted_door(
        &home.path,
        Arc::clone(&adapter),
        json!({"hooks.adapter_timeout": 5.0}),
    );
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let body = envelope(HUB_MACHINE_ID, json!("SessionStart"));
    let post = || session_post(ENVELOPE_ID, &body, SESSION_ID);

    let live = observe_with_calls(door.handle(post(), peer, false).await, &adapter).await;
    let token = json!({"token": TOKEN, "session_id": SESSION_ID, "project_id": PROJECT_ID});
    assert_eq!(
        live,
        json!({
            "status": 200,
            "body": {"continue": true, SESSION_CREDENTIAL_FIELD: token},
            "adapter_calls": 1,
        }),
        "the live response carries the token"
    );
    assert_stores_no_token(&home, ENVELOPE_ID);

    let replayed = observe_with_calls(door.handle(post(), peer, false).await, &adapter).await;
    assert_eq!(
        replayed,
        json!({"status": 200, "body": {"continue": true}, "adapter_calls": 1}),
        "a replay answers the stored response"
    );
}

/// Answers with a token once the test opens its gate.
struct LateToken(Arc<Gate>);

impl AdapterExecution for LateToken {
    fn execute(
        &self,
        _delivery: AdmittedDelivery,
    ) -> BoxFut<'_, Result<AdapterOutcome, AdapterExecutionError>> {
        Box::pin(async {
            self.0.started.notify_one();
            self.0.release.notified().await;
            Ok(minted_answer())
        })
    }
}

/// PASS guard. A worker that answers after its request has left at the adapter timeout has its
/// answer stored for replay, and the token goes nowhere.
#[tokio::test]
async fn a_late_answer_carries_no_session_token() {
    const ENVELOPE_ID: &str = "n-1767225600000-fixture-late-credential";
    let home = Home::new(Some(HUB_MACHINE_ID));
    let gate = Gate::new(false);
    let door = scripted_door(
        &home.path,
        Arc::new(LateToken(Arc::clone(&gate))),
        json!({"hooks.adapter_timeout": 0.2}),
    );
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let body = envelope(HUB_MACHINE_ID, json!("Notification"));

    let response = door
        .handle(session_post(ENVELOPE_ID, &body, SESSION_ID), peer, false)
        .await;
    assert_eq!(observe(response).await["status"], 503, "the request left");
    gate.wait_started().await;
    gate.open();

    // The helper counts a scripted adapter's runs; this door has its own adapter, so the count
    // is always zero.
    let uncounted = ScriptedAdapter::new([]);
    let replayed = redeliver_until_settled(&door, ENVELOPE_ID, SESSION_ID, &uncounted).await;
    assert_eq!(
        replayed,
        json!({"status": 200, "body": {"continue": true}, "adapter_calls": 0}),
        "the late answer is stored without its token"
    );
    assert_stores_no_token(&home, ENVELOPE_ID);
}
