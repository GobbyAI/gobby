//! Once the stop closes admission, Python's admission gate answers every `/api/` request
//! 503 `shutdown_in_progress` before any route runs, the compatibility endpoint's included.
//! Python's own REST routes answered that refusal as it stands, so the gateway answers it
//! as it stands on both of its legs: the call and the caller context. Only that exact
//! status and code is the gate's; every other endpoint failure keeps its own answer, and a
//! dispatched result that carries the code is still a result.

use serde_json::{Value, json};

use super::{Reply, Req, backend_unavailable, ok};
use crate::common::rest_fixture::{Ctx, DISPATCH_PROJECT, Ep, Fixture, Hub, NATIVE, REMOTE};

/// Python's admission gate's refusal (`servers/middleware/auth.py`).
fn shutdown_refusal() -> Value {
    json!({"error": "Daemon is shutting down", "code": "shutdown_in_progress"})
}

fn refused() -> Reply {
    Reply {
        status: 503,
        body: shutdown_refusal(),
    }
}

fn internal_error() -> Reply {
    Reply {
        status: 500,
        body: json!({"detail": "Internal server error"}),
    }
}

/// The gate's refusal of a call answers 503 as Python gave it on both call routes, and no
/// op phase runs for a call that never ran.
#[test]
fn the_admission_gates_refusal_of_a_call_answers_as_python_gave_it() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        fixture.endpoint(Ep::Raw(503, shutdown_refusal()));
        fixture.endpoint(Ep::Raw(503, shutdown_refusal()));
        let replies = (
            fixture
                .send(&Req::call(REMOTE, "remote_tool", json!({})))
                .await,
            fixture
                .send(&Req::per_tool(REMOTE, "remote_tool", json!({})))
                .await,
        );
        assert_eq!(replies, (refused(), refused()));
        assert_eq!(fixture.log.phases(), Vec::<String>::new());
    });
}

/// Any other endpoint failure is still the route's unexpected error: a 503 without the
/// gate's code, and the gate's code at another 5xx status.
#[test]
fn other_endpoint_failures_still_answer_500_internal_server_error() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        let failures = [
            (503, json!({"error": "Service Unavailable"})),
            (
                503,
                json!({"code": "other", "error": "Daemon is shutting down"}),
            ),
            (500, shutdown_refusal()),
            (502, shutdown_refusal()),
        ];
        let mut replies = Vec::new();
        for (status, body) in failures {
            fixture.endpoint(Ep::Raw(status, body));
            replies.push(
                fixture
                    .send(&Req::per_tool(REMOTE, "remote_tool", json!({})))
                    .await,
            );
        }
        assert_eq!(replies, vec![internal_error(); 4]);
    });
}

/// A dispatched result that carries the gate's code is a tool's result, answered as one.
#[test]
fn a_dispatched_result_carrying_the_shutdown_code_stays_a_result() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        let result = json!({"success": true, "code": "shutdown_in_progress"});
        fixture.endpoint(Ep::Echo(DISPATCH_PROJECT, result.clone()));
        let reply = fixture
            .send(&Req::per_tool(REMOTE, "remote_tool", json!({})))
            .await;
        assert_eq!(reply, ok(result));
    });
}

/// The gateway answers the gate's refusal with its own fixed body, never the backend's: a
/// refusal whose text changed and that carries an extra field still answers exactly the
/// gate's body, on both call routes and on the caller context.
#[test]
fn the_shutdown_refusal_answers_the_gateways_fixed_body_and_never_the_backends() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        let altered =
            || json!({"error": "altered text", "code": "shutdown_in_progress", "detail": "x"});
        // The context leg goes first: an unmarked call asks for a context too.
        fixture.context(Ctx::Status(503, altered()));
        let mut replies = vec![
            fixture
                .send(&Req::call(NATIVE, "native_tool", json!({})))
                .await,
        ];
        fixture.endpoint(Ep::Raw(503, altered()));
        fixture.endpoint(Ep::Raw(503, altered()));
        replies.push(
            fixture
                .send(&Req::call(REMOTE, "remote_tool", json!({})))
                .await,
        );
        replies.push(
            fixture
                .send(&Req::per_tool(REMOTE, "remote_tool", json!({})))
                .await,
        );
        assert_eq!(replies, vec![refused(); 3]);
    });
}

/// The gate's refusal of the caller-context request answers 503 as Python gave it: the call
/// is neither sent nor dispatched.
#[test]
fn the_admission_gates_refusal_of_the_caller_context_answers_as_python_gave_it() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        fixture.context(Ctx::Status(503, shutdown_refusal()));
        let reply = fixture
            .send(&Req::call(NATIVE, "native_tool", json!({})))
            .await;
        assert_eq!(reply, refused());
        assert_eq!(fixture.log.events(), ["context"]);
    });
}

/// Any other context failure at 5xx is still the front door's typed unavailable.
#[test]
fn other_caller_context_failures_still_answer_the_typed_unavailable() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        let failures = [
            (503, json!({"error": "Service Unavailable"})),
            (500, shutdown_refusal()),
        ];
        let mut replies = Vec::new();
        for (status, body) in failures {
            fixture.context(Ctx::Status(status, body));
            replies.push(
                fixture
                    .send(&Req::call(NATIVE, "native_tool", json!({})))
                    .await,
            );
        }
        assert_eq!(replies, vec![backend_unavailable(fixture.python); 2]);
        assert_eq!(fixture.log.events(), vec!["context"; 2]);
    });
}
