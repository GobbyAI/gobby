use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt as _;
use std::sync::Arc;

use axum::http::HeaderValue;
use futures_util::FutureExt as _;

use super::*;
use crate::front_door::health::BackendState;
use crate::front_door::tests::{hold_blocking_thread, one_blocking_thread};

const CREDENTIAL: &str = "bg-0123456789abcdefghijklmnopqrstuvwxyzABCD";

/// A presented break-glass credential is read on the blocking pool: with that pool held, the
/// decision waits, and once it is released the credential admits.
#[test]
fn a_presented_break_glass_credential_is_read_on_the_blocking_pool() {
    one_blocking_thread().block_on(async {
        let home = tempfile::tempdir().expect("credential home");
        let file = home.path().join(local::BREAK_GLASS_FILENAME);
        std::fs::write(&file, CREDENTIAL).expect("write the credential");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600))
            .expect("owner-only credential");
        let state = FrontDoorState::new(
            "127.0.0.1:9".parse().expect("target"),
            BackendState::Down,
            Arc::new(
                crate::front_door::auth::AuthState::new(
                    "test-secret".into(),
                    None,
                    Default::default(),
                )
                .expect("auth"),
            ),
        )
        .with_credential_home(home.path().to_owned());
        let mut headers = HeaderMap::new();
        headers.insert(
            local::BREAK_GLASS_HEADER,
            HeaderValue::from_static(CREDENTIAL),
        );
        let mut extensions = Extensions::new();
        let peer: SocketAddr = "127.0.0.1:53412".parse().expect("peer");
        extensions.insert(ObservedPeer(peer));
        let request = AdmissionRequest {
            method: &Method::GET,
            path: "/api/tasks",
            headers: &headers,
            extensions: &extensions,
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
