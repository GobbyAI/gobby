use std::{
    collections::{HashSet, VecDeque},
    sync::Mutex,
    time::{Duration, Instant},
};

use gobby_chat::lifecycle::{
    BoundedLifecycleOp, LifecycleDecision, LifecycleError, LifecycleEvent, LifecycleFuture,
    LifecyclePort, LifecycleSession, WEB_CHAT_LIFECYCLE_OP, WorkerLifecycle,
};
use serde_json::{Map, Value, json};
use uuid::Uuid;

#[derive(Debug)]
struct Call {
    op: &'static str,
    params: Value,
    deadline: Instant,
}

#[derive(Default)]
struct Worker {
    calls: Mutex<Vec<Call>>,
    settled_deliveries: Mutex<HashSet<Uuid>>,
    replies: Mutex<VecDeque<Result<Value, LifecycleError>>>,
}

impl BoundedLifecycleOp for &Worker {
    fn invoke(
        &self,
        op: &'static str,
        params: Value,
        deadline: Instant,
    ) -> LifecycleFuture<'_, Result<Value, LifecycleError>> {
        Box::pin(async move {
            if params["phase"] == "acknowledge_prompt" {
                // Model a receipt committed before the reply can time out.
                let id = Uuid::parse_str(params["delivery_id"].as_str().unwrap()).unwrap();
                self.settled_deliveries.lock().unwrap().insert(id);
            }
            self.calls.lock().unwrap().push(Call {
                op,
                params,
                deadline,
            });
            self.replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Ok(json!({
                    "result": {"decision": "allow"}
                })))
        })
    }
}

fn session(provider: &str) -> LifecycleSession {
    LifecycleSession {
        session_id: Uuid::new_v4(),
        project_id: Some(Uuid::new_v4()),
        project_path: Some("/fixture/project".to_owned()),
        provider: provider.to_owned(),
        chat_mode: Some("plan".to_owned()),
    }
}

fn data(value: Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(1)
}

const EVENTS: [(LifecycleEvent, &str, bool); 13] = [
    (LifecycleEvent::SessionStart, "session_start", false),
    (LifecycleEvent::BeforeAgent, "before_agent", false),
    (LifecycleEvent::BeforeTool, "before_tool", false),
    (LifecycleEvent::AfterTool, "after_tool", false),
    (
        LifecycleEvent::PlanPermissionRequest,
        "plan_permission_request",
        false,
    ),
    (
        LifecycleEvent::ToolPermissionRequest,
        "tool_permission_request",
        false,
    ),
    (LifecycleEvent::PreCompact, "pre_compact", false),
    (LifecycleEvent::Stop, "stop", false),
    (
        LifecycleEvent::PlanResolutionNotification,
        "plan_resolution_notification",
        false,
    ),
    (LifecycleEvent::SessionEnd, "session_end", true),
    (LifecycleEvent::Interrupt, "interrupt", true),
    (
        LifecycleEvent::AskUserNotification,
        "ask_user_notification",
        true,
    ),
    (
        LifecycleEvent::ToolApprovalNotification,
        "tool_approval_notification",
        true,
    ),
];

#[tokio::test]
async fn managed_and_native_hook_authority_matrix() {
    for provider in ["codex", "agy"] {
        let session = session(provider);
        let worker = Worker::default();
        let port: &dyn LifecyclePort = &WorkerLifecycle::new(&worker);
        let expires = deadline();
        for (event, _, runs_for_native) in EVENTS {
            let pass = port.evaluate(&session, event, Map::new(), expires).await;
            let expected = if provider == "codex" || runs_for_native {
                LifecycleDecision::Response(data(json!({"decision": "allow"})))
            } else {
                LifecycleDecision::NoDecision
            };
            assert_eq!(pass.decision, expected, "{provider} {event:?}");
        }
        let calls = worker.calls.lock().unwrap();
        let expected: Vec<_> = EVENTS
            .iter()
            .filter_map(|(_, wire, runs_for_native)| {
                (provider == "codex" || *runs_for_native).then_some(*wire)
            })
            .collect();
        assert_eq!(
            calls
                .iter()
                .map(|c| c.params["event"].as_str().unwrap())
                .collect::<Vec<_>>(),
            expected
        );
        for call in calls.iter() {
            assert_eq!(call.op, WEB_CHAT_LIFECYCLE_OP);
            assert_eq!(call.deadline, expires);
            assert_eq!(call.params["phase"], "evaluate");
            assert_eq!(
                call.params["session"],
                json!({
                    "session_id": session.session_id,
                    "project_id": session.project_id,
                    "project_path": session.project_path,
                    "provider": provider,
                    "chat_mode": "plan"
                })
            );
        }
    }
}

#[tokio::test]
async fn only_before_tool_blocks_on_worker_failure() {
    let session = session("codex");
    for (event, _, _) in EVENTS {
        let worker = Worker::default();
        let failures = [
            Err(LifecycleError::Unavailable),
            Err(LifecycleError::Deadline),
            Ok(json!({"result": "invalid"})),
            Ok(json!([{"decision": "allow"}, null])),
            Ok(json!({"prompt": {"staged": {}, "pending_message_ids": []}})),
            Ok(json!({"result": {"decision": "invalid"}})),
        ];
        let failure_count = failures.len();
        worker.replies.lock().unwrap().extend(failures);
        let port = WorkerLifecycle::new(&worker);
        for attempt in 0..failure_count {
            let pass = port.evaluate(&session, event, Map::new(), deadline()).await;
            let expected = if event == LifecycleEvent::BeforeTool {
                LifecycleDecision::Blocked {
                    reason: "Web-chat lifecycle evaluation failed. The tool did not run.",
                }
            } else {
                LifecycleDecision::NoDecision
            };
            assert_eq!(pass.decision, expected, "{event:?}, failure {attempt}");
            assert!(pass.prompt_delivery.is_none());
        }
        assert_eq!(worker.calls.lock().unwrap().len(), failure_count);
    }
}

#[tokio::test]
async fn whole_tool_payload_reaches_the_worker() {
    let session = session("codex");
    let worker = Worker::default();
    let port = WorkerLifecycle::new(&worker);
    let input = json!({"tool_name": "fixture", "tool_input": {"content": "x".repeat(70 * 1024)}});
    let expiry = deadline();
    let pass = port
        .evaluate(
            &session,
            LifecycleEvent::BeforeTool,
            data(input.clone()),
            expiry,
        )
        .await;
    assert_eq!(
        pass.decision,
        LifecycleDecision::Response(data(json!({"decision": "allow"})))
    );
    let calls = worker.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].params["data"], input);
    assert_eq!(calls[0].deadline, expiry);
    let bytes = serde_json::to_vec(&calls[0].params).unwrap().len();
    assert!((65_537..16_777_216).contains(&bytes));
}

#[tokio::test]
async fn delivered_prompt_acknowledges_once_and_retries_the_same_delivery() {
    let worker = Worker::default();
    let staged = json!({"session_variables": {"fixture": true}});
    worker.replies.lock().unwrap().extend([
        Ok(
            json!({"result": {"decision": "allow", "context": "test"}, "prompt": {
                "session_id": Uuid::new_v4(), "staged": staged, "pending_message_ids": ["message-1"]
            }}),
        ),
        Err(LifecycleError::Deadline),
        Ok(json!({"acknowledged": false})),
        Ok(json!({"acknowledged": true})),
    ]);
    let session = session("codex");
    let port = WorkerLifecycle::new(&worker);
    let pass = port
        .evaluate(
            &session,
            LifecycleEvent::BeforeAgent,
            Map::new(),
            deadline(),
        )
        .await;
    let mut delivery = pass.prompt_delivery.expect("staged prompt delivery");
    assert_eq!(
        pass.decision,
        LifecycleDecision::Response(data(json!({"decision": "allow", "context": "test"})))
    );
    assert_eq!(worker.calls.lock().unwrap().len(), 1);
    assert_eq!(
        port.acknowledge_prompt(&mut delivery, deadline()).await,
        Err(LifecycleError::Deadline)
    );
    assert_eq!(
        port.acknowledge_prompt(&mut delivery, deadline()).await,
        Err(LifecycleError::InvalidReply)
    );
    assert_eq!(
        port.acknowledge_prompt(&mut delivery, deadline()).await,
        Ok(())
    );
    assert_eq!(
        port.acknowledge_prompt(&mut delivery, deadline()).await,
        Ok(())
    );
    let calls = worker.calls.lock().unwrap();
    assert_eq!(calls.len(), 4);
    assert_eq!(worker.settled_deliveries.lock().unwrap().len(), 1);
    let ack = &calls[1].params;
    assert_eq!(ack, &calls[2].params);
    assert_eq!(ack, &calls[3].params);
    assert_eq!(calls[1].op, WEB_CHAT_LIFECYCLE_OP);
    assert_eq!(calls[2].op, WEB_CHAT_LIFECYCLE_OP);
    assert_eq!(calls[3].op, WEB_CHAT_LIFECYCLE_OP);
    assert_eq!(ack["phase"], "acknowledge_prompt");
    assert_eq!(ack["session_id"], session.session_id.to_string());
    assert!(Uuid::parse_str(ack["delivery_id"].as_str().unwrap()).is_ok());
    assert_eq!(ack["staged"], staged);
    assert_eq!(ack["pending_message_ids"], json!(["message-1"]));
}

#[tokio::test]
async fn dropping_an_undelivered_prompt_does_not_acknowledge() {
    let worker = Worker::default();
    worker.replies.lock().unwrap().push_back(Ok(json!({
        "result": {"decision": "allow"},
        "prompt": {"staged": {}, "pending_message_ids": ["message-1"]}
    })));
    let session = session("codex");
    let port = WorkerLifecycle::new(&worker);
    let pass = port
        .evaluate(
            &session,
            LifecycleEvent::BeforeAgent,
            Map::new(),
            deadline(),
        )
        .await;
    drop(pass.prompt_delivery.expect("staged prompt delivery"));
    assert!(worker.settled_deliveries.lock().unwrap().is_empty());
    assert_eq!(worker.calls.lock().unwrap().len(), 1);
}
