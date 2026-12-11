use axum::body::Body;
use bytes::Bytes;
use gobby_core::bootstrap::RouteBackend;
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::front_door::{FrontDoor, FrontDoorState, proxy};
use http_body_util::BodyExt;
use hyper::{Request, StatusCode};
use std::{
    collections::BTreeMap,
    net::SocketAddr,
    sync::{Arc, Mutex},
};

/// A response body fed chunk by chunk from a channel.
pub(crate) const TEST_API_KEY: &str = "gobby_003aUlTJC7tjlCTQj2uNU3MFagCXG9LRKRcwGkBIDlf1Yo7hP";

pub(crate) struct FixedResolver {
    pub(crate) calls: Mutex<Vec<String>>,
    pub(crate) identity: Option<KeyIdentity>,
}

impl KeyResolver for FixedResolver {
    fn resolve<'a>(&'a self, key_hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async move {
            self.calls
                .lock()
                .expect("resolver calls")
                .push(key_hash.to_owned());
            Ok(self.identity.clone())
        })
    }
}

pub(crate) fn forwarding_door_with_context(
    target: SocketAddr,
    routes: &[(&str, RouteBackend)],
    client: proxy::ProxyClient,
    context: gobby_core::family::FamilyContext,
) -> FrontDoor {
    let state = forwarding_state(target, client, context);
    let routes: BTreeMap<String, RouteBackend> = routes
        .iter()
        .map(|(name, backend)| ((*name).to_owned(), *backend))
        .collect();
    let table = RouteTable::new(FAMILIES, &routes, &state);
    FrontDoor::new(state, table)
}

pub(crate) fn forwarding_state(
    target: SocketAddr,
    client: proxy::ProxyClient,
    context: gobby_core::family::FamilyContext,
) -> FrontDoorState {
    let resolver: Arc<dyn KeyResolver> = Arc::new(FixedResolver {
        calls: Mutex::new(Vec::new()),
        identity: Some(KeyIdentity {
            user_id: "operator-user".into(),
            machine_id: "node-machine".into(),
            key_id: "operator-key".into(),
        }),
    });
    let mut state = FrontDoorState::new(
        target,
        BackendState::Down,
        Arc::new(
            AuthState::new("boot-secret".into(), Some(resolver), Default::default())
                .expect("auth state"),
        ),
    );
    state.client = client;
    state.context = Arc::new(context);
    state
}

/// An authenticated GET of `path`, asking to upgrade to WebSocket when `upgrade`.
pub(crate) fn forwarding_request(path: &str, upgrade: bool) -> Request<Body> {
    let mut request = Request::get(path).header("authorization", format!("Bearer {TEST_API_KEY}"));
    if upgrade {
        request = request
            .header("upgrade", "websocket")
            .header("connection", "Upgrade")
            .header("sec-websocket-key", "AAAAAAAAAAAAAAAAAAAAAA==")
            .header("sec-websocket-version", "13");
    }
    request.body(Body::empty()).expect("request")
}

/// The status, headers and collected body `door` answers `request` with.
pub(crate) async fn door_answer(
    door: &FrontDoor,
    request: Request<Body>,
) -> (StatusCode, hyper::HeaderMap, Bytes) {
    let response = door
        .handle(request, "127.0.0.1:1234".parse().expect("peer"), false)
        .await;
    let status = response.status();
    let headers = response.headers().clone();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    (status, headers, body)
}
