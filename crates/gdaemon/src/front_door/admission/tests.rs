use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt as _;
use std::sync::Arc;

use axum::http::HeaderValue;
use futures_util::FutureExt as _;

use super::*;
use crate::front_door::health::BackendState;
use crate::front_door::tests::{hold_blocking_thread, one_blocking_thread};

const CREDENTIAL: &str = "bg-0123456789abcdefghijklmnopqrstuvwxyzABCD";

/// A front door whose credential home holds `CREDENTIAL` as an owner-only file.
fn break_glass_state(home: &std::path::Path) -> FrontDoorState {
    let file = home.join(local::BREAK_GLASS_FILENAME);
    std::fs::write(&file, CREDENTIAL).expect("write the credential");
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600))
        .expect("owner-only credential");
    FrontDoorState::new(
        "127.0.0.1:9".parse().expect("target"),
        BackendState::Down,
        Arc::new(
            crate::front_door::auth::AuthState::new("test-secret".into(), None, Default::default())
                .expect("auth"),
        ),
    )
    .with_credential_home(home.to_owned())
}

/// Request headers that present `CREDENTIAL`, plus `extra`.
fn presenting(extra: &[(&'static str, &'static str)]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        local::BREAK_GLASS_HEADER,
        HeaderValue::from_static(CREDENTIAL),
    );
    for (name, value) in extra {
        headers.insert(*name, HeaderValue::from_static(value));
    }
    headers
}

/// Extensions recording `peer` as the socket peer the front door observed.
fn observed(peer: &str) -> Extensions {
    let mut extensions = Extensions::new();
    let peer: SocketAddr = peer.parse().expect("peer");
    extensions.insert(ObservedPeer(peer));
    extensions
}

/// A presented break-glass credential is read on the blocking pool: with that pool held, the
/// decision waits, and once it is released the credential admits.
#[test]
fn a_presented_break_glass_credential_is_read_on_the_blocking_pool() {
    one_blocking_thread().block_on(async {
        let home = tempfile::tempdir().expect("credential home");
        let state = break_glass_state(home.path());
        let headers = presenting(&[]);
        let extensions = observed("127.0.0.1:53412");
        let request = AdmissionRequest {
            method: &Method::GET,
            path: "/api/tasks",
            query: None,
            headers: &headers,
            extensions: &extensions,
            prove_signed: false,
        };

        let release = hold_blocking_thread().await;
        let mut decision = std::pin::pin!(presents_break_glass(&state, &request));
        assert!(
            decision.as_mut().now_or_never().is_none(),
            "the credential file was read on the async worker"
        );
        release.send(()).expect("release the blocking thread");
        assert!(decision.await, "the credential admits once it is read");
    });
}

/// A request break-glass can never admit, a remote peer or a WebSocket upgrade, is refused
/// without waiting on the blocking pool.
#[test]
fn an_ineligible_break_glass_request_is_refused_without_the_blocking_pool() {
    one_blocking_thread().block_on(async {
        let home = tempfile::tempdir().expect("credential home");
        let state = break_glass_state(home.path());
        let upgrade = presenting(&[("connection", "upgrade"), ("upgrade", "websocket")]);
        let plain = presenting(&[]);
        let cases = [
            ("a remote peer", &plain, observed("192.0.2.7:53412")),
            ("no observed peer", &plain, Extensions::new()),
            ("a WebSocket upgrade", &upgrade, observed("127.0.0.1:53412")),
        ];
        let _release = hold_blocking_thread().await;
        for (label, headers, extensions) in &cases {
            let request = AdmissionRequest {
                method: &Method::GET,
                path: "/api/tasks",
                query: None,
                headers,
                extensions,
                prove_signed: false,
            };
            assert_eq!(
                presents_break_glass(&state, &request).now_or_never(),
                Some(false),
                "{label} waited on the blocking pool"
            );
        }
    });
}
