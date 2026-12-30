//! The daemon sends only granted operator steps to the fixed worker endpoint.

use axum::extract::State;
use axum::http::HeaderMap;
use axum::{Json, Router, routing::post};
use gobby_core::postgres_pool::Pool;
use gobby_daemon::front_door::FrontDoorState;
use gobby_daemon::front_door::auth::AuthState;
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::internal_call::InternalCaller;
use gobby_daemon::mcp::compat_client::COMPAT_CALL_PATH;
use tokio::net::TcpListener;

use super::{
    Arc, CompatClient, ExecError, ExecutionStatus, Fixture, Harness, LauncherScope, Loader, Mutex,
    PROJECT, PipelineExecution, USER, Uuid, Value, call, compose, json, model,
};

const SECRET: &str = "fixture-daemon-worker-proof";
const NAME: &str = "fixture-operator";
const DENIED: &str = "Caller is not permitted to message the operator on this channel";

#[derive(Default)]
struct Seen(Mutex<Vec<Value>>);

#[derive(Clone)]
struct Worker {
    pool: Arc<Pool>,
    seen: Arc<Seen>,
}

async fn operator(
    State(worker): State<Worker>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Json<Value> {
    worker
        .seen
        .0
        .lock()
        .expect("record the worker call")
        .push(body.clone());
    assert_eq!(headers["x-gobby-internal-call"], SECRET);
    assert_eq!(headers["x-gobby-caller-class"], "daemon_owned");
    for header in [
        "authorization",
        "cookie",
        "x-gobby-key-id",
        "x-gobby-user-id",
    ] {
        assert!(
            !headers.contains_key(header),
            "unexpected credential header {header}"
        );
    }
    assert_eq!(body["surface"], "daemon");
    assert_eq!(body["server_name"], "gobby-communications");
    assert_eq!(body["tool_name"], "send_operator_message");
    assert_eq!(body["project_id"], PROJECT.to_string());
    assert!(body.get("principal").is_none());
    assert_eq!(body["authority"]["class"], "daemon_owned");
    let id: Uuid = body["authority"]["pipeline_execution_id"]
        .as_str()
        .expect("the sealed authority names the execution")
        .parse()
        .expect("valid execution uuid");
    assert_eq!(
        body["authority"],
        json!({
            "class": "daemon_owned",
            "pipeline_execution_id": id,
            "launcher_bound": true,
            "launcher_user_id": USER,
        })
    );
    let snapshot =
        gobby_pipelines::executions::pipeline_execution_definition_json(&worker.pool, id)
            .await
            .expect("readable execution")
            .expect("the execution has a snapshot");
    let definition: Value = serde_json::from_str(&snapshot).expect("validated definition snapshot");
    assert_eq!(definition["operator_messaging"], true);
    Json(json!({
        "compat": 1,
        "dispatched": true,
        "outcome_class": "executed",
        "server_name": body["server_name"],
        "tool_name": body["tool_name"],
        "arguments": body["arguments"],
        "result_type": "json",
        "result": {"success": true, "delivered": "fixture-only"},
    }))
}

async fn worker(pool: Arc<Pool>) -> (Arc<CompatClient>, Arc<Seen>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("loopback worker");
    let addr = listener.local_addr().expect("worker address");
    let seen = Arc::new(Seen::default());
    let app = Router::new()
        .route(COMPAT_CALL_PATH, post(operator))
        .with_state(Worker {
            pool,
            seen: Arc::clone(&seen),
        });
    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("serve fixture worker")
    });
    let auth = Arc::new(AuthState::new(SECRET.into(), None, Default::default()).expect("auth"));
    let front_door = FrontDoorState::new(addr, BackendState::Down, auth);
    let client = CompatClient::new(InternalCaller::new(front_door), 1024 * 1024, 2);
    (Arc::new(client), seen)
}

fn definition(grant: bool) -> Value {
    model::normalize(json!({
        "name": NAME,
        "operator_messaging": grant,
        "steps": [
            {"id": "gate", "exec": "synthetic-command", "approval": {"required": true}},
            {"id": "operator", "mcp": {
                "server": "gobby-communications",
                "tool": "send_operator_message",
                "arguments": {"channel": "fixture", "content": "synthetic"},
            }},
        ],
        "outputs": {"delivery": "${{ steps.operator.output.delivered }}"},
    }))
    .expect("valid operator pipeline")
}

fn run_after_snapshot_change(
    fx: &Fixture,
    grant: bool,
) -> (Uuid, Result<PipelineExecution, ExecError>, Vec<Value>) {
    let (compat, seen) = fx.run(worker(Arc::clone(&fx.pool)));
    let loader = Loader::new(vec![definition(grant)]);
    let Harness { control, .. } = compose(fx, Arc::clone(&loader), Some(compat));
    let paused = fx.run(control.run_foreground(call(NAME))).expect("started");
    let Err(ExecError::ApprovalRequired(approval)) = paused else {
        panic!("expected the gate, got {paused:?}");
    };
    assert_eq!(approval.step_id, "gate");

    // The installed definition changes while the execution has its original snapshot.
    *loader.0.lock().expect("fixture definitions") = vec![definition(!grant)];
    let result = fx.run(control.approve(&approval.token, None, LauncherScope::unbound()));
    let calls = std::mem::take(&mut *seen.0.lock().expect("worker record"));
    (approval.execution_id, result, calls)
}

#[test]
fn an_operator_step_keeps_the_grant_from_its_launch() {
    let Some(fx) = Fixture::new() else { return };
    let (id, result, calls) = run_after_snapshot_change(&fx, true);
    let end = result.expect("granted operator step finishes through the worker");
    assert_eq!(end.status, ExecutionStatus::Completed);
    assert_eq!(end.outputs_json, Some(json!({"delivery": "fixture-only"})));
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0]["authority"]["pipeline_execution_id"],
        id.to_string()
    );
}

#[test]
fn an_operator_step_cannot_gain_a_grant_after_launch() {
    let Some(fx) = Fixture::new() else { return };
    let (_, result, calls) = run_after_snapshot_change(&fx, false);
    let refused = result.expect_err("the original snapshot did not grant operator messaging");
    assert_eq!(
        refused.to_string(),
        format!(
            "MCP step operator failed: gobby-communications:send_operator_message returned error: {DENIED}"
        )
    );
    assert!(
        calls.is_empty(),
        "a refused step must never reach the worker"
    );
}
