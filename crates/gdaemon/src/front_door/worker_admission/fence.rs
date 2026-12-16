//! A leg admitted under one worker generation never reaches the worker that replaces it.

use std::io::ErrorKind;
use std::sync::atomic::Ordering;

use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode};
use gobby_core::recovery_step::RecoverySlot;

use super::super::worker_admission::{self, LegFence};
use super::Worker;

impl Worker {
    fn open(&self) {
        self.writer.bound(1);
        self.seal(true);
        assert!(self.writer.slot_ok(1, RecoverySlot::PipelineRecovery));
        assert!(self.writer.worker_serving(1));
    }

    /// The worker of `generation` exits and the next one binds the same address, pending.
    fn replace(&self, generation: u64) {
        self.writer.worker_exited(generation);
        self.writer.reset(generation + 1);
        self.writer.bound(generation + 1);
    }

    fn fence(&self, method: Method) -> Option<LegFence> {
        worker_admission::admit(
            self.state.admission.as_ref(),
            &method,
            "/example",
            &HeaderMap::new(),
        )
        .expect("the gate admits the request")
    }

    fn writes(&self) -> usize {
        self.writes.load(Ordering::SeqCst)
    }
}

fn post(target: std::net::SocketAddr) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri(format!("http://{target}/example"))
        .body(Body::empty())
        .unwrap()
}

#[tokio::test]
async fn an_http_request_admitted_while_open_is_not_sent_to_the_pending_replacement() {
    let worker = Worker::listen().await;
    worker.open();
    let fence = worker.fence(Method::POST);
    let http = worker
        .state
        .client
        .http(fence)
        .expect("the open generation has a pool");

    worker.replace(1);
    let sent = http.request(post(worker.state.target)).await;

    let error = sent.expect_err("the admitted generation's worker is gone");
    assert!(
        error.is_connect(),
        "the refusal is a connect error: {error:?}"
    );
    assert_eq!(worker.writes(), 0, "the pending replacement got no write");
}

#[tokio::test]
async fn an_http_request_admitted_by_an_ended_generation_gets_no_pool() {
    let worker = Worker::listen().await;
    worker.open();
    let stale = worker.fence(Method::POST);
    worker.replace(1);
    let current = worker.fence(Method::GET);
    let http = worker
        .state
        .client
        .http(current)
        .expect("the pending generation reads");
    let response = http
        .request(
            Request::builder()
                .uri(format!("http://{}/example", worker.state.target))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    assert!(
        worker.state.client.http(stale).is_none(),
        "a later generation's pool replaced the ended one"
    );
    assert_eq!(worker.writes(), 0);
}

#[tokio::test]
async fn a_websocket_leg_connected_after_the_replacement_is_refused() {
    let worker = Worker::listen().await;
    worker.open();
    let fence = worker.fence(Method::GET);
    assert!(
        worker_admission::connect_leg(worker.state.target, fence.as_ref())
            .await
            .is_ok(),
        "the admitted generation's worker takes the leg"
    );

    worker.replace(1);
    let refused = worker_admission::connect_leg(worker.state.target, fence.as_ref()).await;

    assert_eq!(
        refused.expect_err("the leg reached a later worker").kind(),
        ErrorKind::ConnectionRefused
    );
}

#[tokio::test]
async fn a_retired_generation_holds_no_fence() {
    let worker = Worker::listen().await;
    worker.open();
    let fence = worker
        .fence(Method::POST)
        .expect("a gated door fences its legs");
    assert!(fence.holds());

    worker.writer.worker_exited(1);
    worker.writer.reset(1);

    assert!(!fence.holds(), "the exited worker's generation is retired");
}

#[test]
fn every_worker_leg_connects_through_the_fence() {
    for (name, source) in [
        ("front_door/proxy.rs", include_str!("../proxy.rs")),
        ("front_door/ws.rs", include_str!("../ws.rs")),
        (
            "websocket/transport.rs",
            include_str!("../../websocket/transport.rs"),
        ),
    ] {
        assert!(
            !source.contains("TcpStream::connect("),
            "{name} dials the worker only through worker_admission::connect_leg or the fenced pool"
        );
    }
}
