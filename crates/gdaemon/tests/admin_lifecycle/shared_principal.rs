//! The admin claim keeps the principal shared admission authenticated: a managed bearer that
//! admission admitted is never replaced by the operator cookie beside it, whatever whitespace
//! separates its scheme from its token.

use axum::body::Body;
use axum::http::StatusCode;
use axum::http::header::COOKIE;
use gobby_daemon::admin_lifecycle::bodies::MANAGED_ACTIVATION_REFUSED;
use gobby_daemon::admin_lifecycle::ports::ManagedVerdict;
use serde_json::{Value, json};

use super::restart::Restart;
use super::seat::seat_bearer_separated;
use super::support::{Script, peer, request};
use super::{LEASE_HANDOFF_PATH, RESTART_PATH, SHUTDOWN_PATH, response_json};

/// What one request through the door did.
#[derive(Debug, PartialEq)]
struct Outcome {
    status: StatusCode,
    body: Value,
    managed_calls: usize,
    cookie_reads: usize,
    stopped: bool,
}

fn managed_refusal() -> Value {
    json!({"detail": MANAGED_ACTIVATION_REFUSED})
}

/// `path` with a live seat bearer whose scheme ends in `separator`, beside a live cookie, sent
/// to a door whose worker refuses the managed caller its activation.
async fn send_with_cookie(path: &str, separator: &str) -> Outcome {
    let (fixture, mut requests) = Restart::new(Script {
        managed: Ok(ManagedVerdict::Refused {
            status: StatusCode::FORBIDDEN,
            body: managed_refusal(),
        }),
        ..Script::default()
    });
    let request = seat_bearer_separated(request(path), separator)
        .header(COOKIE, "gobby_session=ordinary")
        .body(Body::empty())
        .unwrap();
    let response = fixture.door.handle(request, peer(), false).await;
    let status = response.status();
    Outcome {
        status,
        body: response_json(response).await,
        managed_calls: fixture.script.managed_requests.lock().unwrap().len(),
        cookie_reads: fixture.script.cookies.lock().unwrap().len(),
        stopped: requests.try_recv().is_some() || fixture.stop.in_progress(),
    }
}

#[tokio::test]
async fn a_tab_separated_live_bearer_on_restart_gets_the_managed_refusal_not_the_cookie() {
    assert_eq!(
        send_with_cookie(RESTART_PATH, "\t").await,
        Outcome {
            status: StatusCode::FORBIDDEN,
            body: managed_refusal(),
            managed_calls: 1,
            cookie_reads: 0,
            stopped: false,
        }
    );
}

#[tokio::test]
async fn a_tab_separated_live_bearer_on_shutdown_gets_the_managed_refusal_not_the_cookie() {
    assert_eq!(
        send_with_cookie(SHUTDOWN_PATH, "\t").await,
        Outcome {
            status: StatusCode::FORBIDDEN,
            body: managed_refusal(),
            managed_calls: 0,
            cookie_reads: 0,
            stopped: false,
        }
    );
}

#[tokio::test]
async fn lease_handoff_refuses_a_live_bearer_beside_a_cookie_whatever_its_separator() {
    let space = send_with_cookie(LEASE_HANDOFF_PATH, " ").await;
    assert!(space.status.is_client_error(), "{space:?}");
    assert_eq!(
        (space.managed_calls, space.cookie_reads, space.stopped),
        (0, 0, false)
    );
    assert_eq!(send_with_cookie(LEASE_HANDOFF_PATH, "\t").await, space);
}
