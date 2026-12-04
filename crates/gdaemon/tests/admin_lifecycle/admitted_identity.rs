//! Review finding 3: a lifecycle claim commits only against the admission it was admitted
//! under. A preflight that suspends across a worker respawn must not reserve the stop for
//! the replacement generation.

use std::sync::Arc;

use axum::http::StatusCode;
use futures_util::future::BoxFuture;
use gobby_daemon::admin_lifecycle::ports::{PortUnavailable, StartProofPort};
use gobby_daemon::lifecycle::worker_ops::StopFlag;
use tokio::sync::Notify;

use super::response_json;
use super::restart::{FORCE, Restart, key_request, typed_unavailable};
use super::support::{Script, peer};

#[derive(Default)]
struct HeldProof(Notify);

impl StartProofPort for HeldProof {
    fn refusal(&self) -> BoxFuture<'_, Result<Option<String>, PortUnavailable>> {
        Box::pin(async {
            self.0.notified().await;
            Ok(None)
        })
    }
}

#[tokio::test]
async fn restart_preflight_delayed_across_a_respawn_commits_nothing() {
    let proof = Arc::new(HeldProof::default());
    let (fixture, mut requests) = Restart::with_ports(Script::default(), |ports| {
        ports.start_proof = proof.clone();
    });
    let first = StopFlag::new();
    fixture.stop.attach(first.clone());
    let mut held = Box::pin(fixture.door.handle(key_request(FORCE), peer(), false));
    assert!(futures_util::poll!(held.as_mut()).is_pending());

    // The admitted generation is replaced while the proof is suspended.
    let replacement = StopFlag::new();
    fixture.stop.attach(replacement.clone());
    proof.0.notify_one();

    let response = held.await;
    assert_eq!(
        response.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "a restart admitted under the replaced generation reserved the stop"
    );
    assert_eq!(response_json(response).await, typed_unavailable());
    assert!(requests.try_recv().is_none(), "no stop was committed");
    assert!(!fixture.stop.in_progress());
    assert!(
        !replacement.is_set(),
        "the replacement generation stays unfenced"
    );

    // A fresh claim under the replacement generation still restarts.
    proof.0.notify_one();
    assert_eq!(
        fixture.send(FORCE, StatusCode::OK).await["status"],
        "restarting"
    );
    assert!(requests.try_recv().is_some());
}
