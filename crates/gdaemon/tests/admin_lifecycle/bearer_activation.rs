use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::header::{AUTHORIZATION, RETRY_AFTER};
use axum::http::{Request, StatusCode};
use futures_util::future::BoxFuture;
use gobby_core::admission::AgentClaims;
use gobby_daemon::admin_lifecycle::native_activation::{NativeManagedActivation, SignedProof};
use gobby_daemon::admin_lifecycle::ports::{
    ActivationCapabilityPort, CapabilityDecision, ManagedActivationPort, ManagedRequest,
    ManagedVerdict, PortUnavailable, VerifiedActivation,
};
use gobby_daemon::front_door::admission::agent::{AgentAuthority, AuthorityUnavailable};
use serde_json::json;

use super::seat::{KEY, seat_bearer, seat_token, with_credentials};
use super::{
    Admission, Admitted, Caller, Case, MANAGED_ACTIVATION_REFUSED, RESTART_PATH,
    RESTART_SUPERVISOR, Script, peer, response_json,
};

struct ScriptedLegacy(Arc<dyn ManagedActivationPort>);

impl ManagedActivationPort for ScriptedLegacy {
    fn admit(
        &self,
        request: ManagedRequest,
    ) -> BoxFuture<'_, Result<ManagedVerdict, PortUnavailable>> {
        self.0.admit(request)
    }
}

struct Liveness(bool);

impl AgentAuthority for Liveness {
    fn is_live<'a>(
        &'a self,
        _claims: &'a AgentClaims,
    ) -> BoxFuture<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async { Ok(self.0) })
    }

    fn resolve_session<'a>(
        &'a self,
        _reference: &'a str,
        _project_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, AuthorityUnavailable>> {
        Box::pin(async { Ok(None) })
    }
}

struct Decide {
    answer: Result<CapabilityDecision, PortUnavailable>,
    seen: Mutex<Vec<VerifiedActivation>>,
}

impl Decide {
    fn answering(answer: Result<CapabilityDecision, PortUnavailable>) -> Arc<Self> {
        Arc::new(Self {
            answer,
            seen: Mutex::default(),
        })
    }
}

impl ActivationCapabilityPort for Decide {
    fn decide<'a>(
        &'a self,
        activation: &'a VerifiedActivation,
    ) -> BoxFuture<'a, Result<CapabilityDecision, PortUnavailable>> {
        self.seen.lock().unwrap().push(activation.clone());
        Box::pin(async { self.answer.clone() })
    }
}

fn case(capability: Option<Arc<Decide>>, live: bool) -> Case {
    let mut case = Case::new(Script::default());
    case.state = with_credentials(case.state, case.home.path());
    let proof = SignedProof {
        owner: || false,
        ..SignedProof::runtime(case.home.path().to_owned(), Some(Arc::new(Liveness(live))))
    };
    case.ports.managed = Arc::new(NativeManagedActivation::new(
        ScriptedLegacy(Arc::clone(&case.ports.managed)),
        capability.map(|port| port as Arc<dyn ActivationCapabilityPort>),
        proof,
    ));
    case
}

#[tokio::test]
async fn bearer_activation_admits_live_capability() {
    for path in [RESTART_PATH, RESTART_SUPERVISOR] {
        let decide = Decide::answering(Ok(CapabilityDecision::Allowed));
        let case = case(Some(Arc::clone(&decide)), true);
        let request = seat_bearer(Request::post(path))
            .body(Body::empty())
            .unwrap();
        let header = request.headers()[AUTHORIZATION]
            .to_str()
            .unwrap()
            .to_owned();
        assert_eq!(case.admit(request, peer()).await.unwrap(), Caller::Managed);
        let seen = decide.seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "the capability port decides {path}");
        assert_eq!(seen[0].operation, "restart");
        assert_eq!(seen[0].claims.session_id, "sess-1");
        assert_eq!(seen[0].claims.project_id, "proj-a");
        assert_eq!(seen[0].claims.machine_id, "machine-1");
        assert_eq!(seen[0].claims.agent_run_id.as_deref(), Some("run-1"));
        assert!(seen[0].bearer.as_deref() == header.strip_prefix("Bearer "));
        case.assert_no_port_call();
    }
}

#[tokio::test]
async fn bearer_activation_refuses_without_capability_403() {
    let body = json!({"detail": MANAGED_ACTIVATION_REFUSED});
    let decide = Decide::answering(Ok(CapabilityDecision::Refused {
        status: StatusCode::FORBIDDEN,
        body: body.clone(),
    }));
    let case = case(Some(Arc::clone(&decide)), true);
    assert_eq!(
        case.refuse(
            seat_bearer(Request::post(RESTART_PATH)),
            StatusCode::FORBIDDEN
        )
        .await,
        body
    );
    assert_eq!(decide.seen.lock().unwrap().len(), 1);
    case.assert_no_port_call();
}

#[tokio::test]
async fn bearer_activation_dead_run_refused() {
    let decide = Decide::answering(Ok(CapabilityDecision::Allowed));
    let case = case(Some(Arc::clone(&decide)), false);
    assert_eq!(
        case.refuse(
            seat_bearer(Request::post(RESTART_PATH)),
            StatusCode::UNAUTHORIZED
        )
        .await,
        json!({"error": "Request rejected", "code": "run_inactive"})
    );
    assert!(decide.seen.lock().unwrap().is_empty());
    case.assert_no_port_call();
}

#[tokio::test]
async fn bearer_activation_verifies_bearer_beside_api_key() {
    for (token, code) in [
        (seat_token(&[42; 32], 3600), "capability_invalid"),
        (seat_token(&KEY, -30), "capability_expired"),
    ] {
        let decide = Decide::answering(Ok(CapabilityDecision::Allowed));
        let case = case(Some(Arc::clone(&decide)), true);
        let request = Request::post(RESTART_PATH)
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let verdict = Admission::Admitted(api_key_caller());
        let response = case.admit_with(request, verdict).await.expect_err(code);
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{code}");
        assert_eq!(
            response_json(*response).await,
            json!({"error": "Request rejected", "code": code})
        );
        assert!(decide.seen.lock().unwrap().is_empty(), "{code}");
        case.assert_no_port_call();
    }
}

fn api_key_caller() -> Admitted {
    Admitted::ApiKey {
        user_id: "user-1".into(),
        machine_id: "machine-1".into(),
        key_id: "key-1".into(),
    }
}

#[tokio::test]
async fn bearer_activation_rejects_foreign_session_selector() {
    for (caller, status, body) in [
        (
            api_key_caller(),
            StatusCode::FORBIDDEN,
            json!({
                "error": "Session selection requires a credential bound to that session",
                "code": "session_requires_bound_credential"
            }),
        ),
        (
            Admitted::Agent(super::agent_claims()),
            StatusCode::UNAUTHORIZED,
            json!({"error": "Request rejected", "code": "identity_mismatch"}),
        ),
    ] {
        let decide = Decide::answering(Ok(CapabilityDecision::Allowed));
        let case = case(Some(Arc::clone(&decide)), true);
        let mut request = seat_bearer(Request::post(RESTART_PATH))
            .body(Body::empty())
            .unwrap();
        request.headers_mut().insert(
            "x-gobby-session-id",
            axum::http::HeaderValue::from_static("other-session"),
        );
        let response = case
            .admit_with(request, Admission::Admitted(caller))
            .await
            .unwrap_err();
        assert_eq!(response.status(), status);
        assert_eq!(response_json(*response).await, body);
        assert!(decide.seen.lock().unwrap().is_empty());
        case.assert_no_port_call();
    }
}

#[tokio::test]
async fn bearer_activation_authority_unavailable_typed_503() {
    let unreachable = Decide::answering(Err(PortUnavailable));
    for capability in [None, Some(Arc::clone(&unreachable))] {
        let case = case(capability, true);
        let request = seat_bearer(Request::post(RESTART_PATH))
            .body(Body::empty())
            .unwrap();
        let response = case.admit(request, peer()).await.unwrap_err();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()[RETRY_AFTER], "1");
        assert_eq!(
            response_json(*response).await,
            json!({"status":"unavailable","backend":{"state":"down","target":peer().to_string()}})
        );
        assert!(!case.ports.stop.in_progress());
        case.assert_no_marker();
        case.assert_no_port_call();
    }
    assert_eq!(unreachable.seen.lock().unwrap().len(), 1);
}
