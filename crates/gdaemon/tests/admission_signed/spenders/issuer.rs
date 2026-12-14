//! The issuer a signed protected-runs capability carries (ruling 68d75fcd): it comes from the
//! proved claims, as Python's `admit_signed_request` attributes them
//! (`servers/auth_service.py:501-545`), and an `Authorization` header outside the proof changes
//! nothing. A bearer of the same claims gets the same issuer, the session they were minted for.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderValue, Method, Request};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use gobby_core::admission::{
    Admission, Caller, VerifiedCredentialIssuer, verified_credential_issuer,
};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions as ContextExtensions, FamilyContext,
    config_channel,
};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::front_door::admission::attach;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};

use super::super::super::admission_runtime_public::{home, recording_backend};
use super::{Capability, PROTECTED_RUNS, routed_door};
use crate::admission_cookie::{USER, run_database};

const MACHINE: &str = "21000000-0000-4000-8000-000000000002";
const SESSION: &str = "52800000-0000-4000-8000-000000000011";
/// A route the agent capability matrix opens to a bearer without binding identity headers;
/// protected-runs is not one, since only its signed form admits an agent.
const BEARER_ROUTE: &str = "/api/providers/models";

/// `state` with a context whose serve pool reaches `url`, so admission can look up owners.
fn pooled(state: &FrontDoorState, url: &str) -> FrontDoorState {
    let pool = Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-admission-signed-issuer-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )
    .expect("a run database pool");
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let mut state = state.clone();
    state.context = Arc::new(FamilyContext::new(ContextParts {
        publisher: Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default())),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(Arc::new(pool)),
        config,
        home: std::path::PathBuf::new(),
        degraded: DegradedServices::default(),
        config_publisher,
        startup: None,
        extensions: ContextExtensions::new(),
    }));
    state
}

/// The issuer `request` is admitted with, after checking it admits the capability's agent.
async fn issuer_of(
    state: &FrontDoorState,
    mut request: Request<Body>,
) -> Option<VerifiedCredentialIssuer> {
    assert_eq!(
        attach(state, &mut request).await,
        None,
        "admission refuses nothing"
    );
    let (parts, _) = request.into_parts();
    assert!(
        matches!(
            parts.extensions.get::<Admission>(),
            Some(Admission::Admitted(Caller::Agent(claims))) if claims.session_id == SESSION
        ),
        "the capability's agent is admitted"
    );
    verified_credential_issuer(&parts).cloned()
}

/// The issuers of the same signed request, bare and then with an unrelated bearer header, and
/// of a bearer of the same claims. Each signed request spends a fresh nonce, so both are proved.
async fn issuers(
    door: &FrontDoor,
    state: &FrontDoorState,
) -> [Option<VerifiedCredentialIssuer>; 3] {
    let capability = Capability::new();
    let signed = async |header: bool| {
        let nonce = capability.nonce(door).await;
        let mac = capability.mac("protected-runs", &Method::GET, PROTECTED_RUNS, &nonce);
        let mut request = capability.protected_runs(&nonce, &mac);
        if header {
            request.headers_mut().insert(
                "authorization",
                HeaderValue::from_static("Bearer unrelated-to-the-proof"),
            );
        }
        issuer_of(state, request).await
    };
    let bare = signed(false).await;
    let headed = signed(true).await;
    let token = format!(
        "Bearer gobby-agent-v1.{}.{}",
        capability.payload,
        URL_SAFE_NO_PAD.encode(&capability.signature)
    );
    let bearer = Request::builder()
        .method(Method::GET)
        .uri(BEARER_ROUTE)
        .header("host", "127.0.0.1:60887")
        .header("authorization", token)
        .body(Body::empty())
        .expect("a request");
    [bare, headed, issuer_of(state, bearer).await]
}

#[test]
fn a_signed_capability_takes_its_issuer_from_its_claims_never_a_header() {
    let Some((run, mut client)) = run_database() else {
        return;
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    let home = home();
    let (door, state) = runtime.block_on(async {
        let (target, _seen) = recording_backend().await;
        let routed = routed_door(&home, target, RouteBackend::Native, true).await;
        (routed.door, routed.state)
    });
    let state = pooled(&state, run.url());

    // No machines row: the owner is unresolved, so no request has an issuer.
    assert_eq!(runtime.block_on(issuers(&door, &state)), [None, None, None]);

    client
        .batch_execute(&format!(
            "INSERT INTO machines (id, hostname, owner_user_id) \
             VALUES ('{MACHINE}', 'synthetic-host', '{USER}');"
        ))
        .expect("seed the machine and its owner");

    // The owner resolves: both signed requests carry the session the claims were minted for,
    // the issuer the bearer of the same claims gets.
    let minted = Some(VerifiedCredentialIssuer::MintingSession {
        session_id: SESSION.to_owned(),
    });
    assert_eq!(
        runtime.block_on(issuers(&door, &state)),
        [minted.clone(), minted.clone(), minted]
    );
}
