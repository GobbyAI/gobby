use std::time::Duration;

use serde_json::json;

use super::*;
use crate::lifecycle::worker_ops::tests::{Answer, rig};

fn request<'a>(argv: &'a [String], env: &'a BTreeMap<String, String>) -> HubLaunchRequest<'a> {
    HubLaunchRequest {
        argv,
        env,
        project_id: "project-1",
        machine_id: "hub-1",
        child_session_id: "child-1",
        parent_session_id: "parent-1",
        agent_run_id: "run-1",
        title: Some("fixture launch"),
        auth_cli: "codex",
        cwd: "/fixture/checkout",
        timeout_ms: NonZeroU32::new(2500).unwrap(),
        retry_terminal_id: Some("terminal-1"),
    }
}

fn fixture_command() -> ([String; 2], BTreeMap<String, String>) {
    (
        [
            "/fixture/sandbox".to_owned(),
            "argument with spaces".to_owned(),
        ],
        BTreeMap::from([("FIXTURE_ENV".to_owned(), "literal value".to_owned())]),
    )
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(5)
}

#[tokio::test(start_paused = true)]
async fn sends_one_exact_launch_and_preserves_the_worker_reply() {
    let (argv, env) = fixture_command();
    let rig = rig([Answer::Reply(json!({
        "_type": "SpawnResult",
        "success": true,
        "run_id": "run-1",
        "child_session_id": "child-1",
        "status": "pending",
        "pid": 123,
        "backend": "native",
        "error": null,
        "error_detail": null,
        "message": "fixture launched",
        "codex_session_id": null,
        "terminal_id": "terminal-1",
        "locator": {"backend": "native", "frame_host_epoch": "epoch-1"},
        "retryable_infrastructure": false,
        "prior_attempt": null
    }))]);

    let reply = launch_on_hub(&rig.ops, request(&argv, &env), deadline()).await;

    assert_eq!(
        rig.worker.frames(),
        vec![(
            "agent_runtime_spawn".to_owned(),
            json!({
                "argv": ["/fixture/sandbox", "argument with spaces"],
                "env": {"FIXTURE_ENV": "literal value"},
                "project_id": "project-1", "machine_id": "hub-1", "child_session_id": "child-1",
                "parent_session_id": "parent-1", "agent_run_id": "run-1", "title": "fixture launch",
                "auth_cli": "codex", "cwd": "/fixture/checkout", "timeout_ms": 2500,
                "retry_terminal_id": "terminal-1"
            })
        )]
    );
    let reply = reply.expect("worker launch reply");
    assert!(reply.success);
    assert_eq!(reply.status, "pending");
    assert_eq!(reply.pid, Some(123));
    assert_eq!(reply.terminal_id.as_deref(), Some("terminal-1"));
    assert_eq!(reply.message.as_deref(), Some("fixture launched"));
    assert_eq!(reply.locator.unwrap()["frame_host_epoch"], "epoch-1");
}

#[tokio::test(start_paused = true)]
async fn preserves_a_returned_pre_attempt_refusal_without_claiming_a_terminal() {
    let (argv, env) = fixture_command();
    let rig = rig([Answer::Reply(json!({
        "_type": "SpawnResult", "success": false, "run_id": "run-1",
        "child_session_id": "child-1", "status": "failed",
        "error": "retry_terminal_not_pending", "error_detail": null,
        "terminal_id": null, "retryable_infrastructure": false
    }))]);

    let reply = launch_on_hub(&rig.ops, request(&argv, &env), deadline())
        .await
        .expect("worker refusal reply");

    assert!(!reply.success);
    assert_eq!(reply.error.as_deref(), Some("retry_terminal_not_pending"));
    assert_eq!(reply.terminal_id, None);
    assert_eq!(rig.worker.ops(), ["agent_runtime_spawn"]);
}

#[tokio::test(start_paused = true)]
async fn lost_reply_is_in_doubt_with_no_second_invoke() {
    let (argv, env) = fixture_command();
    let rig = rig([Answer::Lost]);

    let reply = launch_on_hub(&rig.ops, request(&argv, &env), deadline()).await;

    assert_eq!(reply, Err(HubLaunchError::InDoubt));
    assert_eq!(rig.worker.ops(), ["agent_runtime_spawn"]);
}

#[tokio::test(start_paused = true)]
async fn a_reply_for_another_run_is_in_doubt() {
    let (argv, env) = fixture_command();
    let rig = rig([Answer::Reply(json!({
        "_type": "SpawnResult", "success": true, "run_id": "other-run",
        "child_session_id": "child-1", "status": "pending", "terminal_id": "terminal-1",
        "retryable_infrastructure": false
    }))]);

    let reply = launch_on_hub(&rig.ops, request(&argv, &env), deadline()).await;

    assert_eq!(reply, Err(HubLaunchError::InDoubt));
    assert_eq!(rig.worker.ops(), ["agent_runtime_spawn"]);
}

#[tokio::test(start_paused = true)]
async fn expired_deadline_before_dispatch_writes_no_frame() {
    let (argv, env) = fixture_command();
    let rig = rig([]);

    let reply = launch_on_hub(&rig.ops, request(&argv, &env), Instant::now()).await;

    assert_eq!(reply, Err(HubLaunchError::NotDispatched));
    assert!(rig.worker.frames().is_empty());
}
