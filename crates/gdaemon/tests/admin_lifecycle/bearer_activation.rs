use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::header::{AUTHORIZATION, RETRY_AFTER};
use axum::http::{Request, StatusCode};
use futures_util::future::BoxFuture;
use gobby_core::admission::AgentClaims;
use gobby_daemon::admin_lifecycle::native_activation::{NativeManagedActivation, SignedProof};
use gobby_daemon::admin_lifecycle::ports::{
    ActivationCapabilityPort, CapabilityDecision, PortUnavailable, VerifiedActivation,
};
use gobby_daemon::front_door::admission::agent::{AgentAuthority, AuthorityUnavailable};
use serde_json::json;

use super::seat::{seat_bearer, with_credentials};
use super::{
    Caller, Case, MANAGED_ACTIVATION_REFUSED, RESTART_PATH, RESTART_SUPERVISOR, Script, peer,
    response_json,
};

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
        Arc::clone(&case.script),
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
