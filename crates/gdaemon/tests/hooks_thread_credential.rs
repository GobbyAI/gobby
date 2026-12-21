//! The Codex thread credential exchange on the hooks family: proxied under the compiled
//! default, and served through the daemon's port once hooks is Native.

use std::{collections::BTreeMap, net::SocketAddr, sync::Arc};

use axum::{
    body::{Body, to_bytes},
    http::{HeaderValue, Method, Request, Response, StatusCode},
};
use gobby_core::{
    bootstrap::RouteBackend,
    family::Extensions,
    route_family::{BoxFut, RouteFamily},
};
use gobby_daemon::front_door::{
    FrontDoorState, auth::AuthState, health::BackendState, routes::RouteTable,
};
use gobby_ingress::{
    ExchangeThreadCredential, ThreadCredentialExchange, family::HooksFamily,
    thread_credential::THREAD_CREDENTIAL_PATH,
};
use serde_json::{Value, json};

use crate::hooks_ingress::{DoorParts, Home, PEER, door_with, known_key, unkeyed_resolver};

/// The status the fake port answers with, which no other path produces.
const PORT_ANSWER: StatusCode = StatusCode::IM_A_TEAPOT;
const HOST: &str = "127.0.0.1:60887";

struct FakePort;

impl ExchangeThreadCredential for FakePort {
    fn exchange(&self, request: Request<Body>) -> BoxFut<'_, Response<Body>> {
        Box::pin(async move {
            let thread = to_bytes(request.into_body(), 4_096)
                .await
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .and_then(|body| body["thread_id"].as_str().map(str::to_owned))
                .unwrap_or_default();
            Response::builder()
                .status(PORT_ANSWER)
                .body(Body::from(thread))
                .expect("fake port answer")
        })
    }
}

/// A front door state on the compiled defaults, for the route-table lookup only.
async fn default_state() -> FrontDoorState {
    let auth =
        AuthState::new("fixture-boot-secret".into(), None, Default::default()).expect("auth state");
    FrontDoorState::new(
        super::common::refused_addr().await,
        BackendState::Down,
        Arc::new(auth),
    )
}

/// An exchange request that passes front-door authentication with a known key.
fn exchange_request() -> Request<Body> {
    let mut request = Request::post(THREAD_CREDENTIAL_PATH)
        .body(Body::from(
            json!({"thread_id": "fixture-thread"}).to_string(),
        ))
        .expect("build exchange request");
    let headers = request.headers_mut();
    headers.insert("host", HeaderValue::from_static(HOST));
    headers.insert("content-type", HeaderValue::from_static("application/json"));
    headers.insert(
        "authorization",
        HeaderValue::from_str(&format!("Bearer {}", known_key())).expect("a bearer header"),
    );
    request
}

#[tokio::test]
async fn the_exchange_is_native_only_when_hooks_is() {
    static HOOKS: &dyn RouteFamily<FrontDoorState> =
        &HooksFamily::new(|state: &FrontDoorState| state.context.as_ref());
    let state = default_state().await;
    let default_table = RouteTable::new(&[HOOKS], &BTreeMap::new(), &state);
    assert!(
        !default_table.native_path(&state, &Method::POST, THREAD_CREDENTIAL_PATH, false),
        "under the compiled default the exchange is proxied"
    );
    let native = BTreeMap::from([("hooks".to_string(), RouteBackend::Native)]);
    assert!(
        RouteTable::new(&[HOOKS], &native, &state).native_path(
            &state,
            &Method::POST,
            THREAD_CREDENTIAL_PATH,
            false
        ),
        "with hooks Native the exchange is native"
    );

    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let home = Home::new(None);
    let unbound = door_with(&home.path, unkeyed_resolver(), DoorParts::default());
    let response = unbound.handle(exchange_request(), peer, false).await;
    assert_eq!(
        response.status(),
        StatusCode::FORBIDDEN,
        "with no port bound the native route fails closed"
    );
    let body: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 4_096).await.expect("body"))
            .expect("refusal json");
    assert_eq!(
        body,
        json!({"success": false, "error_code": "session_credential_unbound"})
    );

    let mut extensions = Extensions::new();
    extensions.insert(ThreadCredentialExchange::new(Arc::new(FakePort)));
    let bound = door_with(
        &home.path,
        unkeyed_resolver(),
        DoorParts {
            extensions,
            ..DoorParts::default()
        },
    );
    let response = bound.handle(exchange_request(), peer, false).await;
    assert_eq!(
        response.status(),
        PORT_ANSWER,
        "the native route answers through the port"
    );
    let thread = to_bytes(response.into_body(), 4_096).await.expect("body");
    assert_eq!(
        &thread[..],
        b"fixture-thread",
        "the port receives the request body"
    );
}
