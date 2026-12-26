use super::*;
use crate::hosts::interactions::{
    APPROVAL_LIMIT, PERSIST_LIMIT, PLAN_LIMIT, PlanOutcome, PlanState, QUESTION_LIMIT,
    extract_marked_plan, should_supersede_pending_plan,
};
use crate::ws_config::ChatMode;

fn tool(id: &str, decision: ToolDecision) -> ChatDecision<'_> {
    ChatDecision::Tool {
        tool_call_id: id,
        decision,
    }
}

pub(super) fn plan() -> ReconnectPlan {
    ReconnectPlan {
        content: SECRET.into(),
        allowed_prompts: json!([]),
        source: None,
        options: Vec::new(),
    }
}

fn questions() -> Value {
    json!({"questions":[{"question":SECRET}],"answers":{"x":"model supplied"}})
}

pub(super) async fn wait_for_prompt(rig: &Rig) -> Result<(), tokio::time::error::Elapsed> {
    tokio::time::timeout(WAIT, async {
        while rig.pending().await.is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
}

pub(super) async fn approve_always(
    rig: &Rig,
    callbacks: &Callbacks,
) -> Result<(), tokio::time::error::Elapsed> {
    let pending = callbacks.approval(TURN, "a", "Write");
    let decision = async {
        wait_for_prompt(rig).await?;
        assert_eq!(
            rig.decide(&target(), tool("a", ToolDecision::ApproveAlways))
                .await,
            DecisionOutcome::Quiet
        );
        Ok(())
    };
    let (result, prompted) = tokio::join!(pending, decision);
    prompted?;
    assert!(result.is_ok());
    assert!(
        rig.fake
            .calls()
            .ends_with(&["persist Write".into(), "persisted".into()])
    );
    assert_eq!(
        rig.hosts.tool_policy(&target()).approved_tools,
        ["stored", "Write"]
    );
    Ok(())
}

#[tokio::test]
async fn policy_reads_current_rules_and_approval_without_a_database_round_trip() {
    let rig = Rig::new();
    let callbacks = rig.start().await;
    let hooks = callbacks.hooks(TURN).unwrap();
    let policy = rig.hosts.tool_policy(&target());
    assert!(policy.global_rules.is_empty());
    assert!(policy.project_root.is_none());
    let write = ToolCall {
        name: "Write".into(),
        input: json!({"file_path":"/fixture/file","content":SECRET}),
        tool_use_id: Some("test".into()),
    };
    assert!(matches!(
        hooks.before_tool(write).await.gate,
        ToolGate::Refuse(ToolRefusal::OutsideProject)
    ));
    let calls = rig.fake.calls();
    *rig.fake.rules.lock().unwrap() = Some(json!(["Read"]));
    assert_eq!(rig.hosts.tool_policy(&target()).global_rules, ["Read"]);
    *rig.fake.rules.lock().unwrap() = Some(json!({}));
    assert!(rig.hosts.tool_policy(&target()).global_rules.is_empty());
    *rig.fake.rules.lock().unwrap() = None;
    assert!(rig.hosts.tool_policy(&target()).global_rules.is_empty());
    assert_eq!(calls, rig.fake.calls());
    approve_always(&rig, &callbacks).await.unwrap();
}

#[tokio::test]
async fn approval_decides_once_and_failed_persistence_denies() {
    let rig = Rig::new();
    let callbacks = rig.start().await;
    for (decision, allowed) in [
        (ToolDecision::Approve, true),
        (ToolDecision::Reject, false),
        (ToolDecision::ApproveAlways, false),
    ] {
        rig.fake.persist_failed.store(true, Ordering::SeqCst);
        let wait = callbacks.approval(TURN, "a", "Write");
        let answer = async {
            wait_for_prompt(&rig).await.unwrap();
            rig.decide(&target(), tool("a", decision)).await
        };
        let (result, outcome) = tokio::join!(wait, answer);
        assert_eq!(outcome, DecisionOutcome::Quiet);
        assert_eq!(result.is_ok(), allowed);
        assert_eq!(rig.hosts.tool_policy(&target()).approved_tools, ["stored"]);
        assert!(rig.pending().await.is_none());
    }
    assert!(rig.fake.calls().ends_with(&["persist Write".into()]));
}

#[tokio::test(start_paused = true)]
async fn panicking_approval_write_releases_teardown() {
    let rig = Rig::new();
    let callbacks = rig.start().await;
    rig.fake.panic_persist.store(true, Ordering::SeqCst);
    let decision = async {
        wait_for_prompt(&rig).await.unwrap();
        rig.decide(&target(), tool("a", ToolDecision::ApproveAlways))
            .await
    };
    let (approval, outcome) = tokio::join!(callbacks.approval(TURN, "a", "Write"), decision);
    assert_eq!(outcome, DecisionOutcome::Quiet);
    assert!(approval.is_err());
    assert_eq!(rig.hosts.tool_policy(&target()).approved_tools, ["stored"]);
    rig.send("clear_chat", TURN).await;
    assert!(rig.runtime.conversation(ID).is_none());
    assert!(
        rig.fake
            .calls()
            .ends_with(&["interrupt".into(), "stop".into()])
    );
}

#[tokio::test(start_paused = true)]
async fn approval_times_out_and_a_late_decision_is_quiet() {
    let rig = Rig::new();
    let callbacks = rig.start().await;
    let start = tokio::time::Instant::now();
    assert!(callbacks.approval(TURN, "a", "Write").await.is_err());
    assert_eq!(start.elapsed(), Duration::from_secs(300));
    assert!(rig.pending().await.is_none());
    assert_eq!(
        rig.decide(&target(), tool("a", ToolDecision::ApproveAlways))
            .await,
        DecisionOutcome::NotPending
    );
    assert_eq!(rig.hosts.tool_policy(&target()).approved_tools, ["stored"]);
}

#[tokio::test]
async fn live_bound_approval_reports_pending_id_before_decision() {
    let rig = Rig::new();
    let callbacks = rig.start().await;
    let mut unrelated_outputs = Vec::new();
    for (id, conversation, project, session) in [
        (2, "other-conversation", PROJECT, "other-session"),
        (
            3,
            "foreign-conversation",
            "foreign-project",
            "foreign-session",
        ),
    ] {
        rig.runtime.register_conversation(
            conversation.into(),
            crate::ws_heartbeat::LiveConversation {
                project_id: project.into(),
                session_id: session.into(),
                last_activity: chrono::Utc::now(),
            },
        );
        let sender = Arc::new(Output::default());
        let connection = WsConnection {
            id: WsConnectionId::new(id),
            caller: Caller::BreakGlass,
            sender: sender.clone(),
        };
        rig.runtime
            .handle(
                &connection,
                "heartbeat",
                json!({"conversation_id": conversation}),
            )
            .await
            .unwrap();
        assert_eq!(
            rig.runtime.connection_conversation(connection.id),
            Some((conversation.into(), project.into()))
        );
        unrelated_outputs.push((connection, sender));
    }
    let approval = callbacks.approval(TURN, "live-read", "Read");
    let observe_and_resolve = async {
        wait_for_prompt(&rig).await.unwrap();
        let pending = rig.pending().await.unwrap();
        assert_eq!(pending.target, target());
        assert_eq!(pending.interactions.len(), 1);
        let mut frames = Vec::new();
        let _ = rig
            .receive_frames(&mut frames, |frame| frame["status"] == "pending_approval")
            .await;
        assert_eq!(
            rig.decide(&target(), tool("live-read", ToolDecision::Approve))
                .await,
            DecisionOutcome::Quiet
        );
        (frames, pending.interactions.into_iter().next().unwrap())
    };
    let (decision, (frames, pending)) = tokio::join!(approval, observe_and_resolve);
    assert!(decision.is_ok());
    assert!(rig.pending().await.is_none());
    for (_, sender) in unrelated_outputs {
        assert!(
            sender
                .0
                .lock()
                .unwrap()
                .iter()
                .all(|frame| frame["status"] != "pending_approval")
        );
    }
    let approvals: Vec<_> = frames
        .iter()
        .filter(|frame| frame["type"] == "tool_status" && frame["status"] == "pending_approval")
        .collect();
    assert_eq!(approvals.len(), 1);
    assert_eq!(
        approvals[0],
        &json!({
            "type": "tool_status",
            "conversation_id": ID,
            "message_id": "message",
            "request_id": TURN,
            "tool_call_id": "live-read",
            "status": "pending_approval",
            "tool_name": pending["tool_name"],
            "arguments": pending.get("arguments").cloned().unwrap_or_else(|| json!({})),
        })
    );
}

pub(super) const APPROVAL_ORDER: &str = "approval-order";
pub(super) const UNDECIDED_APPROVAL: &str = "undecided-approval";
pub(super) const FLAGGED_APPROVAL: &str = "flagged-approval";
pub(super) const REPLACED_INPUT_APPROVAL: &str = "replaced-input-approval";
const REPLACED_CALL: &str = "replaced-call";

fn replacement_input() -> serde_json::Map<String, Value> {
    serde_json::Map::from_iter([("path".into(), json!("replacement.txt"))])
}

pub(super) async fn drive_replaced_input(
    output: &mut TurnOutput<'_>,
    callbacks: &Callbacks,
    fake: &Fake,
) -> Result<(), TurnStreamError> {
    use crate::turn_output::{ToolCallEvent, TurnEvent};

    let arguments = replacement_input();
    callbacks
        .approval_with_replaced_input(
            REPLACED_INPUT_APPROVAL,
            REPLACED_CALL,
            "Write",
            arguments.clone(),
        )
        .await
        .map_err(|_| TurnStreamError::Internal)?;
    fake.finish.notified().await;
    output
        .event(TurnEvent::ToolCall(ToolCallEvent {
            tool_call_id: REPLACED_CALL.into(),
            tool_name: "Write".into(),
            server_name: String::new(),
            arguments,
            status: None,
            tool_kind: None,
            locations: None,
            content_blocks: None,
            raw_output: None,
        }))
        .await
        .map_err(|_| TurnStreamError::OutputClosed)?;
    emit_tool_call(output, "next-call", None).await
}

#[tokio::test]
async fn paired_approval_displays_replacement_input_and_waits_for_its_call() {
    let rig = Rig::new();
    rig.send("chat_message", REPLACED_INPUT_APPROVAL).await;
    let mut frames = Vec::new();
    rig.receive_frames(&mut frames, |frame| frame["status"] == "pending_approval")
        .await
        .expect("paired approval is pending");
    let live = frames
        .iter()
        .find(|frame| frame["status"] == "pending_approval")
        .unwrap();
    assert_eq!(live["tool_call_id"], REPLACED_CALL);
    assert_eq!(live["arguments"], Value::Object(replacement_input()));

    let replay = Arc::new(Output::default());
    let connection = WsConnection {
        id: WsConnectionId::new(2),
        caller: Caller::BreakGlass,
        sender: replay.clone(),
    };
    rig.runtime.rebroadcast_pending(&connection).await.unwrap();
    let reconnect = replay.0.lock().unwrap().clone();
    assert_eq!(reconnect.len(), 1);
    assert_eq!(reconnect[0]["tool_call_id"], REPLACED_CALL);
    assert_eq!(reconnect[0]["arguments"], live["arguments"]);

    assert_eq!(
        rig.decide(&target(), tool(REPLACED_CALL, ToolDecision::ApproveAlways))
            .await,
        DecisionOutcome::Quiet
    );
    assert!(rig.pending().await.is_none());
    assert!(
        rig.frames().is_empty(),
        "allow must leave the paired notice open"
    );
    assert!(
        rig.fake
            .calls()
            .ends_with(&["persist Write".into(), "persisted".into()])
    );
    assert_eq!(
        rig.hosts.tool_policy(&target()).approved_tools,
        ["stored", "Write"]
    );
    rig.fake.finish.notify_one();
    frames.clear();
    rig.receive_frames(&mut frames, |frame| frame["tool_call_id"] == "next-call")
        .await
        .expect("the paired and following calls arrive");
    let calling: Vec<_> = frames
        .iter()
        .filter(|frame| frame["type"] == "tool_status" && frame["status"] == "calling")
        .map(|frame| frame["tool_call_id"].as_str().unwrap())
        .collect();
    assert_eq!(calling, [REPLACED_CALL, REPLACED_CALL, "next-call"]);
    rig.fake.finish.notify_one();
    rig.receive_frames(&mut frames, |frame| frame["done"] == true)
        .await
        .expect("approved turn finishes");
}

#[tokio::test(start_paused = true)]
async fn paired_replacement_approval_rejects_times_out_and_cannot_be_decided_late() {
    let rig = Rig::new();
    let callbacks = rig.start().await;
    let pending =
        callbacks.approval_with_replaced_input(TURN, "denied", "Write", replacement_input());
    let reject = async {
        wait_for_prompt(&rig).await.unwrap();
        assert_eq!(
            rig.decide(&target(), tool("denied", ToolDecision::Reject))
                .await,
            DecisionOutcome::Quiet
        );
    };
    let (denied, ()) = tokio::join!(pending, reject);
    assert_eq!(denied, Err(ToolRefusal::Stopped));
    assert!(rig.pending().await.is_none());

    let start = tokio::time::Instant::now();
    assert_eq!(
        callbacks
            .approval_with_replaced_input(TURN, "timed-out", "Write", replacement_input())
            .await,
        Err(ToolRefusal::Stopped)
    );
    assert_eq!(start.elapsed(), Duration::from_secs(300));
    assert!(rig.pending().await.is_none());
    rig.send("stop_chat", TURN).await;
    let _successor = rig.start().await;
    for id in ["denied", "timed-out"] {
        assert_eq!(
            rig.decide(&target(), tool(id, ToolDecision::ApproveAlways))
                .await,
            DecisionOutcome::NotPending
        );
    }
    assert_eq!(rig.hosts.tool_policy(&target()).approved_tools, ["stored"]);
}

pub(super) async fn drive_flagged_approval(
    output: &mut TurnOutput<'_>,
    callbacks: &Callbacks,
) -> Result<(), TurnStreamError> {
    use crate::turn_output::{ToolCallEvent, TurnEvent};

    let arguments = serde_json::Map::from_iter([("file".into(), json!("fixture.txt"))]);
    if callbacks
        .approval_without_call(FLAGGED_APPROVAL, "subagent-call", "Write", arguments)
        .await
        .is_ok()
    {
        output
            .event(TurnEvent::ToolCall(ToolCallEvent {
                tool_call_id: "unrelated-call".into(),
                tool_name: "Read".into(),
                server_name: String::new(),
                arguments: serde_json::Map::from_iter([("path".into(), json!("other.txt"))]),
                status: None,
                tool_kind: None,
                locations: None,
                content_blocks: None,
                raw_output: None,
            }))
            .await
            .map_err(|_| TurnStreamError::OutputClosed)?;
    }
    Ok(())
}

async fn start_flagged_approval(rig: &Rig) -> Vec<Value> {
    rig.send("chat_message", FLAGGED_APPROVAL).await;
    let mut frames = Vec::new();
    rig.receive_frames(&mut frames, |frame| frame["status"] == "pending_approval")
        .await
        .expect("flagged approval is pending");
    frames
}

#[tokio::test]
async fn flagged_approval_pending_and_removal_keep_order_for_each_live_socket() {
    let rig = Rig::new();
    rig.send("chat_message", "bind-approval-peer").await;
    rig.fake.finish.notify_one();
    rig.receive_frames(&mut Vec::new(), |frame| frame["done"] == true)
        .await
        .expect("warmup turn finishes before peer binds");
    let peer = rig.bind_peer().await;
    let mut owner_frames = start_flagged_approval(&rig).await;

    let decide = async {
        assert_eq!(
            rig.decide(&target(), tool("subagent-call", ToolDecision::Approve))
                .await,
            DecisionOutcome::Quiet
        );
        rig.fake.finish.notify_one();
    };
    let ((), result) = tokio::join!(
        decide,
        rig.receive_frames(&mut owner_frames, |frame| frame["done"] == true)
    );
    result.expect("the decision releases the provider stream");
    let peer_frames = peer.0.lock().unwrap();
    for frames in [owner_frames.as_slice(), peer_frames.as_slice()] {
        let statuses: Vec<_> = frames
            .iter()
            .filter(|frame| frame["tool_call_id"] == "subagent-call")
            .map(|frame| frame["status"].as_str().unwrap())
            .collect();
        assert_eq!(statuses, ["pending_approval", "completed"]);
    }
}

#[tokio::test]
async fn approval_without_call_replays_arguments_and_leaves_the_next_call_independent() {
    let rig = Rig::new();
    let mut frames = start_flagged_approval(&rig).await;
    let live = frames
        .iter()
        .find(|frame| frame["status"] == "pending_approval")
        .unwrap()
        .clone();
    let replay = Arc::new(Output::default());
    let connection = WsConnection {
        id: WsConnectionId::new(2),
        caller: Caller::BreakGlass,
        sender: replay.clone(),
    };
    rig.runtime.rebroadcast_pending(&connection).await.unwrap();
    let reconnect = replay.0.lock().unwrap().clone();
    assert_eq!(
        rig.decide(&target(), tool("subagent-call", ToolDecision::Approve))
            .await,
        DecisionOutcome::Quiet
    );
    replay.0.lock().unwrap().clear();
    rig.runtime.rebroadcast_pending(&connection).await.unwrap();
    assert!(replay.0.lock().unwrap().is_empty());
    let callbacks = rig.hosts.callbacks(&target()).unwrap();
    let ordinary = callbacks.approval(FLAGGED_APPROVAL, "later-approval", "Read");
    let refuse_stale = async {
        rig.receive_frames(&mut frames, |frame| {
            frame["tool_call_id"] == "later-approval"
        })
        .await
        .expect("the later approval is pending");
        let normal = frames
            .iter()
            .find(|frame| frame["tool_call_id"] == "later-approval")
            .unwrap();
        assert_eq!(normal["arguments"], json!({}));
        let approved_before = rig.hosts.tool_policy(&target()).approved_tools;
        rig.runtime
            .handle(
                &connection,
                "tool_approval_response",
                json!({"conversation_id": ID, "tool_call_id": "subagent-call", "decision": "approve_always"}),
            )
            .await
            .unwrap();
        assert!(replay.0.lock().unwrap().is_empty());
        assert_eq!(
            rig.hosts.tool_policy(&target()).approved_tools,
            approved_before
        );
        assert!(
            rig.fake
                .calls()
                .iter()
                .all(|call| !call.starts_with("persist "))
        );
        let pending = rig.pending().await.unwrap();
        assert_eq!(pending.interactions.len(), 1);
        assert_eq!(pending.interactions[0]["interaction_id"], "later-approval");
        assert_eq!(
            rig.decide(&target(), tool("later-approval", ToolDecision::Reject))
                .await,
            DecisionOutcome::Quiet
        );
    };
    let (answer, ()) = tokio::join!(ordinary, refuse_stale);
    assert_eq!(answer, Err(ToolRefusal::Stopped));
    rig.fake.finish.notify_one();
    rig.receive_frames(&mut frames, |frame| frame["done"] == true)
        .await
        .expect("approved turn finishes");
    let closed: Vec<_> = frames
        .iter()
        .filter(|frame| {
            frame["tool_call_id"] == "subagent-call" && frame["status"] != "pending_approval"
        })
        .collect();
    assert_eq!(closed.len(), 1);
    assert_eq!(closed[0]["status"], "completed");
    assert_eq!(closed[0]["tool_name"], "Write");
    assert_eq!(live["request_id"], FLAGGED_APPROVAL);
    assert_eq!(live["arguments"], json!({"file": "fixture.txt"}));
    assert_eq!(reconnect.len(), 1);
    assert_eq!(reconnect[0]["tool_call_id"], live["tool_call_id"]);
    assert_eq!(reconnect[0]["arguments"], live["arguments"]);
    let unrelated = frames
        .iter()
        .find(|frame| frame["tool_call_id"] == "unrelated-call")
        .expect("next call keeps its id");
    assert_eq!(unrelated["tool_name"], "Read");
    assert_eq!(unrelated["arguments"], json!({"path": "other.txt"}));
}

#[tokio::test(start_paused = true)]
async fn approval_without_call_closes_once_when_refused_or_stopped() {
    let mut closed = Vec::new();
    for outcome in ["deny", "timeout", "stop", "persist-failed"] {
        let rig = Rig::new();
        let mut frames = start_flagged_approval(&rig).await;
        match outcome {
            "deny" => {
                assert_eq!(
                    rig.decide(&target(), tool("subagent-call", ToolDecision::Reject))
                        .await,
                    DecisionOutcome::Quiet
                );
            }
            "timeout" => tokio::time::advance(APPROVAL_LIMIT).await,
            "stop" => rig.send("stop_chat", FLAGGED_APPROVAL).await,
            "persist-failed" => {
                rig.fake.persist_failed.store(true, Ordering::SeqCst);
                assert_eq!(
                    rig.decide(
                        &target(),
                        tool("subagent-call", ToolDecision::ApproveAlways)
                    )
                    .await,
                    DecisionOutcome::Quiet
                );
            }
            _ => unreachable!(),
        }
        if outcome != "stop" {
            rig.fake.finish.notify_one();
            rig.receive_frames(&mut frames, |frame| frame["done"] == true)
                .await
                .expect("refused approval releases the waiter");
        }
        frames.extend(rig.frames());
        let errors: Vec<_> = frames
            .iter()
            .filter(|frame| frame["tool_call_id"] == "subagent-call" && frame["status"] == "error")
            .map(|frame| frame["tool_name"].clone())
            .collect();
        closed.push((outcome, errors));
        assert!(rig.pending().await.is_none());
    }
    assert_eq!(
        closed,
        [
            ("deny", vec![json!("Write")]),
            ("timeout", vec![json!("Write")]),
            ("stop", vec![json!("Write")]),
            ("persist-failed", vec![json!("Write")]),
        ]
    );
}

#[tokio::test]
async fn approval_without_call_closes_on_waiter_cancellation() {
    let rig = Rig::new();
    let callbacks = rig.start().await;
    let mut frames = Vec::new();
    {
        let approval =
            callbacks.approval_without_call(TURN, "cancelled", "Write", Default::default());
        tokio::pin!(approval);
        tokio::select! {
            biased;
            answer = &mut approval => panic!("approval returned before cancellation: {answer:?}"),
            result = rig.receive_frames(&mut frames, |frame| frame["status"] == "pending_approval") => {
                result.expect("the approval is registered");
            }
        }
    }
    assert!(rig.pending().await.is_none());
    let closed = rig.frames();
    assert_eq!(closed.len(), 1);
    assert_eq!(closed[0]["tool_call_id"], "cancelled");
    assert_eq!(closed[0]["status"], "error");
}

#[tokio::test]
async fn approval_without_call_closes_when_the_turn_ends() {
    let rig = Rig::new();
    let callbacks = rig.start().await;
    let approval = callbacks.approval_without_call(TURN, "ended", "Write", Default::default());
    let mut frames = Vec::new();
    let finish = async {
        rig.receive_frames(&mut frames, |frame| frame["status"] == "pending_approval")
            .await
            .expect("the approval is registered");
        rig.fake.finish.notify_one();
        rig.receive_frames(&mut frames, |frame| frame["done"] == true)
            .await
            .expect("turn finishes while the detached approval waits");
    };
    let (answer, ()) = tokio::join!(approval, finish);
    assert_eq!(answer, Err(ToolRefusal::Stopped));
    assert!(rig.pending().await.is_none());
    assert_eq!(
        frames
            .iter()
            .filter(|frame| frame["tool_call_id"] == "ended" && frame["status"] == "error")
            .count(),
        1
    );
}

async fn emit_tool_call(
    output: &mut TurnOutput<'_>,
    id: &str,
    status: Option<&str>,
) -> Result<(), TurnStreamError> {
    use crate::turn_output::{ToolCallEvent, TurnEvent};

    output
        .event(TurnEvent::ToolCall(ToolCallEvent {
            tool_call_id: id.into(),
            tool_name: "Read".into(),
            server_name: String::new(),
            arguments: Default::default(),
            status: status.map(str::to_owned),
            tool_kind: None,
            locations: None,
            content_blocks: None,
            raw_output: None,
        }))
        .await
        .map_err(|_| TurnStreamError::OutputClosed)
}

pub(super) async fn drive_approval_order(
    output: &mut TurnOutput<'_>,
    callbacks: &Callbacks,
) -> Result<(), TurnStreamError> {
    let (first, second) = tokio::join!(
        callbacks.approval(APPROVAL_ORDER, "oldest", "Read"),
        callbacks.approval(APPROVAL_ORDER, "matching", "Read"),
    );
    first.map_err(|_| TurnStreamError::Internal)?;
    second.map_err(|_| TurnStreamError::Internal)?;
    for id in ["matching", "different-provider-id"] {
        emit_tool_call(output, id, None).await?;
    }
    Ok(())
}

pub(super) async fn drive_undecided_approval(
    output: &mut TurnOutput<'_>,
    callbacks: &Callbacks,
) -> Result<(), TurnStreamError> {
    let approval = callbacks.approval(UNDECIDED_APPROVAL, "still-pending", "Read");
    let foreign_call = async {
        emit_tool_call(output, "foreign-provider-id", Some("pending_approval")).await?;
        output
            .chunk(TurnChunk {
                content: "foreign call emitted".into(),
                content_blocks: Vec::new(),
            })
            .await
            .map_err(|_| TurnStreamError::OutputClosed)
    };
    let (decision, sent) = tokio::join!(biased; approval, foreign_call);
    sent?;
    decision.map_err(|_| TurnStreamError::Internal)
}

#[tokio::test]
async fn foreign_provider_id_cannot_consume_an_undecided_approval() {
    let rig = Rig::new();
    rig.send("chat_message", UNDECIDED_APPROVAL).await;
    let mut frames = Vec::new();
    rig.receive_frames(&mut frames, |frame| {
        frame["content"] == "foreign call emitted"
    })
    .await
    .expect("provider emitted its foreign tool id");
    let pending = rig.pending().await.expect("approval remains answerable");
    assert_eq!(pending.interactions.len(), 1);
    assert_eq!(pending.interactions[0]["interaction_id"], "still-pending");
    assert_eq!(
        rig.decide(&target(), tool("still-pending", ToolDecision::Approve))
            .await,
        DecisionOutcome::Quiet
    );
    assert!(rig.pending().await.is_none());
    rig.fake.finish.notify_one();
    rig.receive_frames(&mut frames, |frame| frame["done"] == true)
        .await
        .expect("the real approval decision released the waiter");
    assert_eq!(
        frames
            .iter()
            .filter(|frame| {
                frame["status"] == "calling" && frame["tool_call_id"] == "foreign-provider-id"
            })
            .count(),
        1
    );
    assert!(
        frames.iter().all(|frame| {
            frame["status"] != "calling" || frame["tool_call_id"] != "still-pending"
        })
    );
    assert!(frames.iter().all(|frame| {
        frame["status"] != "pending_approval" || frame["tool_call_id"] == "still-pending"
    }));
}

#[tokio::test]
async fn calling_resolves_matching_approval_before_oldest_fallback() {
    let rig = Rig::new();
    rig.send("chat_message", APPROVAL_ORDER).await;
    wait_for_prompt(&rig).await.unwrap();
    assert_eq!(rig.pending().await.unwrap().interactions.len(), 2);
    for id in ["oldest", "matching"] {
        assert_eq!(
            rig.decide(&target(), tool(id, ToolDecision::Approve)).await,
            DecisionOutcome::Quiet
        );
    }
    rig.fake.finish.notify_one();
    let mut frames = Vec::new();
    rig.receive_frames(&mut frames, |frame| frame["done"] == true)
        .await
        .expect("the two approved calls finish");
    let ids: Vec<_> = frames
        .iter()
        .filter(|frame| frame["type"] == "tool_status" && frame["status"] == "calling")
        .map(|frame| frame["tool_call_id"].as_str().expect("tool id"))
        .collect();
    assert_eq!(
        ids,
        ["matching", "matching", "oldest", "different-provider-id"]
    );
}

#[tokio::test]
async fn two_approvals_and_reconnect_are_exactly_scoped() {
    let rig = Rig::new();
    let callbacks = rig.start().await;
    let first = callbacks.approval(TURN, "a", "Read");
    let second = callbacks.approval(TURN, "b", "Write");
    let decisions = async {
        wait_for_prompt(&rig).await.unwrap();
        let snapshot = rig.pending().await.unwrap();
        assert_eq!(snapshot.target, target());
        assert_eq!(snapshot.interactions.len(), 2);
        for other in [
            TurnIdentity {
                session_id: "other".into(),
                ..target()
            },
            TurnIdentity {
                project_id: "other".into(),
                ..target()
            },
            TurnIdentity {
                conversation_id: "other".into(),
                ..target()
            },
        ] {
            assert!(rig.hosts.pending(&other).await.is_none());
            assert!(rig.hosts.callbacks(&other).is_none());
            assert!(rig.hosts.tool_policy(&other).approved_tools.is_empty());
            assert_eq!(
                rig.decide(&other, tool("a", ToolDecision::ApproveAlways))
                    .await,
                DecisionOutcome::NotPending
            );
        }
        assert_eq!(
            rig.decide(&target(), tool("missing", ToolDecision::Approve))
                .await,
            DecisionOutcome::NotPending
        );
        assert_eq!(
            rig.decide(&target(), tool("b", ToolDecision::Reject)).await,
            DecisionOutcome::Quiet
        );
        assert_eq!(
            rig.decide(&target(), tool("b", ToolDecision::Approve))
                .await,
            DecisionOutcome::NotPending
        );
        assert_eq!(
            rig.decide(&target(), tool("a", ToolDecision::Approve))
                .await,
            DecisionOutcome::Quiet
        );
    };
    let (a, b, ()) = tokio::join!(first, second, decisions);
    assert!(a.is_ok());
    assert!(b.is_err());
    assert!(rig.pending().await.is_none());
}

#[tokio::test]
async fn dropped_waiter_leaves_nothing_to_approve() {
    let rig = Rig::new();
    let callbacks = rig.start().await;
    let mut pending = Box::pin(callbacks.approval(TURN, "a", "Write"));
    tokio::select! {
        _ = &mut pending => panic!("approval returned before a decision"),
        result = wait_for_prompt(&rig) => result.unwrap(),
    }
    drop(pending);
    assert!(rig.pending().await.is_none());
    assert_eq!(
        rig.decide(&target(), tool("a", ToolDecision::ApproveAlways))
            .await,
        DecisionOutcome::NotPending
    );
    assert_eq!(rig.hosts.tool_policy(&target()).approved_tools, ["stored"]);
}

#[tokio::test]
async fn unknown_wire_decision_declines_without_persisting() {
    let rig = Rig::new();
    let callbacks = rig.start().await;
    let decision = async {
        wait_for_prompt(&rig).await.unwrap();
        let kind = "tool_approval_response";
        let frame =
            json!({"type":kind,"conversation_id":ID,"tool_call_id":"a","decision":"unknown"});
        rig.runtime
            .handle(&rig.connection, kind, frame)
            .await
            .unwrap();
    };
    let (outcome, ()) = tokio::join!(callbacks.approval(TURN, "a", "Write"), decision);
    assert!(outcome.is_err());
    assert!(rig.pending().await.is_none());
    assert!(
        !rig.fake
            .calls()
            .iter()
            .any(|call| call.starts_with("persist "))
    );
}

#[tokio::test]
async fn approved_plan_splits_live_assistant_message_once() {
    for decision in [
        PlanDecision::RequestChanges {
            feedback: Some(SECRET),
        },
        PlanDecision::Approve { option_id: None },
    ] {
        let approved = matches!(decision, PlanDecision::Approve { .. });
        let rig = Rig::new();
        rig.send("chat_message", APPROVAL_SPLIT).await;
        wait_for_prompt(&rig).await.unwrap();
        assert!(matches!(
            rig.decide(
                &target(),
                ChatDecision::Plan {
                    tool_call_id: Some("split-plan"),
                    decision,
                }
            )
            .await,
            DecisionOutcome::PlanResolved { .. }
        ));
        assert_eq!(
            rig.decide(
                &target(),
                ChatDecision::Plan {
                    tool_call_id: Some("split-plan"),
                    decision: PlanDecision::Approve { option_id: None },
                }
            )
            .await,
            DecisionOutcome::NotPending
        );
        rig.fake.finish.notify_one();
        let mut frames = Vec::new();
        rig.receive_frames(&mut frames, |frame| frame["done"] == true)
            .await
            .expect("the approved or rejected prompt finishes");
        let chunks: Vec<_> = frames
            .iter()
            .filter(|frame| frame["type"] == "chat_stream" && frame["done"] == false)
            .collect();
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0]["content"], "before decision");
        assert_eq!(chunks[1]["content"], "");
        assert_eq!(
            chunks[1]["content_blocks"],
            json!([{"type": "text", "content": "after decision"}])
        );
        assert_eq!(chunks[2]["content"], "continued after decision");
        let first = chunks[0]["message_id"]
            .as_str()
            .expect("initial assistant id");
        let second = chunks[1]["message_id"]
            .as_str()
            .expect("final assistant id");
        assert_eq!(chunks[2]["message_id"], second);
        let done = frames.iter().find(|frame| frame["done"] == true).unwrap();
        assert_eq!(done["message_id"], second);
        assert_eq!(first != second, approved);
        if approved {
            let suffix = second
                .strip_prefix("assistant-")
                .expect("assistant id prefix");
            assert_eq!(suffix.len(), 12);
            assert!(suffix.bytes().all(|byte| byte.is_ascii_hexdigit()));
        }
    }
}

#[tokio::test]
async fn plan_decisions_consume_the_prompt_once() {
    let rig = Rig::new();
    let callbacks = rig.start().await;
    for (decision, expected) in [
        (
            PlanDecision::Approve { option_id: None },
            PlanOutcome::Approved,
        ),
        (
            PlanDecision::RequestChanges {
                feedback: Some(SECRET),
            },
            PlanOutcome::Changes(Some(SECRET.into())),
        ),
    ] {
        let waiting = callbacks.plan(TURN, "plan", plan());
        let decision = ChatDecision::Plan {
            tool_call_id: Some("plan"),
            decision,
        };
        let answer = async {
            wait_for_prompt(&rig).await.unwrap();
            assert_eq!(rig.pending().await.unwrap().plan.unwrap().content, SECRET);
            assert!(matches!(
                rig.decide(&target(), decision).await,
                DecisionOutcome::PlanResolved { .. }
            ));
            assert_eq!(
                rig.decide(&target(), decision).await,
                DecisionOutcome::NotPending
            );
        };
        let (result, ()) = tokio::join!(waiting, answer);
        assert_eq!(result.unwrap(), expected);
        assert!(rig.pending().await.is_none());
    }
}

#[tokio::test(start_paused = true)]
async fn plan_timeout_clears_reports_then_interrupts_even_when_reporting_fails() {
    for fail in [false, true] {
        let rig = Rig::new();
        let callbacks = rig.start().await;
        rig.fake.report_failed.store(fail, Ordering::SeqCst);
        let start = tokio::time::Instant::now();
        assert_eq!(
            callbacks.plan(TURN, "p", plan()).await.unwrap(),
            PlanOutcome::TimedOut
        );
        assert_eq!(start.elapsed(), Duration::from_secs(600));
        assert!(rig.pending().await.is_none());
        assert!(
            rig.fake
                .calls()
                .ends_with(&["plan_approval_timed_out".into(), "interrupt".into()])
        );
    }
}

#[tokio::test(start_paused = true)]
async fn question_timeout_replaces_model_answers_only_for_a_replaceable_question() {
    let rig = Rig::new();
    let callbacks = rig.start().await;
    let start = tokio::time::Instant::now();
    let input = callbacks
        .question(TURN, "q", questions(), true)
        .await
        .unwrap();
    assert_eq!(start.elapsed(), Duration::from_secs(600));
    assert_eq!(input["questions"], questions()["questions"]);
    assert_eq!(
        input["answers"]["error"],
        "Timed out waiting for user response"
    );
    assert!(!input.to_string().contains("model supplied"));
    assert!(
        callbacks
            .question(TURN, "q2", questions(), false)
            .await
            .is_err()
    );
    assert!(callbacks.approval(TURN, "other", "Write").await.is_err());
    let answers = serde_json::Map::new();
    assert_eq!(
        rig.decide(
            &target(),
            ChatDecision::Answer {
                tool_call_id: "q",
                answers: &answers
            }
        )
        .await,
        DecisionOutcome::NotPending
    );
}

#[tokio::test]
async fn exact_question_id_replaces_model_answers() {
    let rig = Rig::new();
    let callbacks = rig.start().await;
    let answers = json!({"x":"user supplied"});
    let answer = async {
        wait_for_prompt(&rig).await.unwrap();
        let answers = answers.as_object().unwrap();
        assert_eq!(
            rig.decide(
                &target(),
                ChatDecision::Answer {
                    tool_call_id: "wrong",
                    answers
                }
            )
            .await,
            DecisionOutcome::NotPending
        );
        assert_eq!(
            rig.decide(
                &target(),
                ChatDecision::Answer {
                    tool_call_id: "q",
                    answers
                }
            )
            .await,
            DecisionOutcome::Quiet
        );
    };
    let (input, ()) = tokio::join!(callbacks.question(TURN, "q", questions(), true), answer);
    let input = input.unwrap();
    assert_eq!(input["questions"], questions()["questions"]);
    assert_eq!(input["answers"], answers);
}

#[tokio::test]
async fn stop_refuses_pending_interactions_and_revokes_callbacks() {
    let rig = Rig::new();
    let callbacks = rig.start().await;
    let end = async {
        wait_for_prompt(&rig).await.unwrap();
        rig.send("stop_chat", TURN).await;
    };
    let (approval, question, plan, ()) = tokio::join!(
        callbacks.approval(TURN, "a", "Write"),
        callbacks.question(TURN, "q", questions(), true),
        callbacks.plan(TURN, "p", plan()),
        end,
    );
    assert!(approval.is_err() && question.is_err() && plan.is_err());
    assert!(callbacks.hooks(TURN).is_err());
    assert!(rig.pending().await.is_none());
}

async fn end_while_persisting(rig: &Rig, kind: &str) -> bool {
    match kind {
        "clear" => rig.send("clear_chat", TURN).await,
        "delete" => rig.send("delete_chat", TURN).await,
        "project" => super::lifecycle::switch(rig, true).await,
        "reset" => return rig.hosts.end(&target(), TurnEnd::Reset).await.is_ok(),
        _ => unreachable!(),
    }
    let frames = rig.frames();
    assert!(!frames.is_empty());
    !frames.iter().any(|frame| frame["type"] == "error")
}

#[tokio::test(start_paused = true)]
async fn end_joins_approval_writes_and_finishes_after_expiry() {
    for kind in ["clear", "delete", "reset", "project"] {
        for timeout in [false, true] {
            let rig = Rig::new();
            let callbacks = rig.start().await;
            *rig.fake.switch_hosts.lock().unwrap() = Arc::downgrade(&rig.hosts);
            rig.fake.hold_persist.store(true, Ordering::SeqCst);
            let approval = callbacks.approval(TURN, "a", "Write");
            let end = async {
                // Paused time cannot advance while this task keeps yielding.
                for _ in 0..20 {
                    if rig.pending().await.is_some() {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
                assert!(
                    rig.pending().await.is_some(),
                    "approval never became pending before end"
                );
                rig.frames();
                let identity = target();
                let mut answer =
                    Box::pin(rig.decide(&identity, tool("a", ToolDecision::ApproveAlways)));
                tokio::select! {
                    _ = &mut answer => panic!("decision returned before persistence"),
                    () = rig.fake.persisting.notified() => {}
                }
                drop(answer);
                let mut ending = Box::pin(end_while_persisting(&rig, kind));
                let remaining = Duration::from_millis(1);
                tokio::select! {
                    biased;
                    result = &mut ending => panic!("end raced a held write: {result:?}"),
                    () = tokio::time::advance(PERSIST_LIMIT - remaining) => {}
                }
                tokio::select! {
                    biased;
                    result = &mut ending => panic!("end returned before the limit: {result:?}"),
                    () = std::future::ready(()) => {}
                }
                assert!(callbacks.approval(TURN, "b", "other").await.is_err());
                if !timeout {
                    rig.fake.resume_persist.notify_one();
                }
                assert!(ending.await, "the first teardown must finish");
                let calls = rig.fake.calls();
                let persisted = calls.iter().position(|call| call == "persisted");
                let stopped = calls.iter().position(|call| call == "stop").unwrap();
                if timeout {
                    assert!(
                        persisted.is_none(),
                        "the cancelled fake write cannot persist"
                    );
                } else {
                    assert!(persisted.unwrap() < stopped);
                }
                if kind == "project" {
                    assert!(stopped < calls.iter().position(|call| call == "store").unwrap());
                }
            };
            let (result, ()) = tokio::join!(approval, end);
            assert!(result.is_err());
            if timeout {
                assert_eq!(
                    result.unwrap_err().to_string(),
                    "Always-approve choice could not be confirmed"
                );
            }
            let other = TurnIdentity {
                project_id: "other".into(),
                ..target()
            };
            assert!(rig.hosts.tool_policy(&other).approved_tools.is_empty());
            assert!(rig.hosts.tool_policy(&target()).approved_tools.is_empty());
            if timeout && kind == "clear" {
                rig.send("chat_message", "replacement").await;
                tokio::time::timeout(WAIT, rig.fake.started.notified())
                    .await
                    .unwrap();
                assert_eq!(rig.hosts.tool_policy(&target()).approved_tools, ["stored"]);
            }
        }
    }
}

#[test]
fn marked_plan_distinguishes_empty_body_from_no_marker() {
    assert_eq!(
        extract_marked_plan("MCP stands for Model Context Protocol."),
        None
    );
    for (text, body) in [
        ("<proposed_plan></proposed_plan>", ""),
        ("<proposed_plan>   \n </proposed_plan>", ""),
        (
            "Here it is:\n<proposed_plan>## Plan\n1. Do it</proposed_plan>\nThoughts?",
            "## Plan\n1. Do it",
        ),
        ("<Proposed_Plan>the plan</PROPOSED_PLAN>", "the plan"),
        ("<proposed_plan>## Plan\n1. Do it", "## Plan\n1. Do it"),
    ] {
        assert_eq!(extract_marked_plan(text), Some(body));
    }
}

#[test]
fn pending_plan_prefers_structured_content_and_fuller_prose() {
    assert!(should_supersede_pending_plan(None, "first", false));
    for (current, text, structured, expected) in [
        (("first", false), "first", true, false),
        (("first", false), "new", true, true),
        (("first", true), "new", true, true),
        (("first", true), "a longer revision", false, false),
        (("first", false), "new", false, false),
        (("first", false), "other", false, true),
        (("first", false), "a longer revision", false, true),
        (("éé", false), "abc", false, true),
    ] {
        assert_eq!(
            should_supersede_pending_plan(Some(current), text, structured),
            expected
        );
    }
}

#[test]
fn plan_context_carries_feedback_until_delivery_and_distinguishes_approval() {
    let mut plan = PlanState::default();
    plan.set_mode(ChatMode::Plan);
    plan.request_changes(Some("Do it better"));
    let active = plan.context(ChatMode::Plan).expect("active plan context");
    assert_eq!(
        active,
        concat!(
            "<plan-mode status=\"active\">\n",
            "You are in PLAN MODE. Your role is to research and design, not execute.\n\n",
            "ALLOWED: Read, Glob, Grep, gcode via Bash for code navigation (gcode outline/search/symbol), read-only Bash (ls, cat, grep, git status/log/diff, find)\n",
            "BLOCKED: Edit, Write, NotebookEdit, write/destructive Bash/exec_command\n\n",
            "Answer questions normally. Only produce a plan when the user asks you to plan, design, or build something.\n\n",
            "When you do present a plan, structure it with:\n",
            "1. Summary of changes needed\n",
            "2. Files to modify and what changes to make\n",
            "3. Implementation order\n",
            "4. Verification steps\n\n",
            "When you present a plan as message text, the message MUST use this exact format:\n",
            "<proposed_plan>\n...the full plan...\n</proposed_plan>\n",
            "Without the <proposed_plan> wrapper the plan cannot reach the user's approval UI and is lost. Never wrap answers or status text in these tags.\n",
            "A plan delivered through a structured plan tool (ExitSpecMode, plan_update) is submitted as plain content — no tags.\n",
            "The user will approve or request changes via the chat UI.\n\n",
            "USER FEEDBACK on previous plan:\nDo it better\n",
            "Address the feedback and present the revised plan. Prose plans go wrapped in <proposed_plan> tags again; structured plan tools (ExitSpecMode, plan_update) submit plain content.\n",
            "</plan-mode>"
        )
    );
    assert_eq!(
        plan.context(ChatMode::Plan).as_deref(),
        Some(active.as_str())
    );
    plan.clear_feedback();
    assert!(
        !plan
            .context(ChatMode::Plan)
            .unwrap()
            .contains("Do it better")
    );
    plan.approve(ChatMode::Normal);
    assert_eq!(
        plan.context(ChatMode::Plan).as_deref(),
        Some(concat!(
            "<plan-mode status=\"approved\">\n",
            "The user has approved your plan, but you are still in PLAN MODE.\n",
            "Do not execute changes until the session is explicitly switched to YOLO.\n",
            "</plan-mode>"
        ))
    );
    for mode in [ChatMode::Normal, ChatMode::Bypass] {
        assert_eq!(plan.context(mode), None);
    }
}

#[test]
fn plan_approved_is_reported_once_only_after_leaving_plan_mode() {
    let mut plan = PlanState::default();
    for mode in [ChatMode::Normal, ChatMode::Bypass] {
        plan.set_mode(ChatMode::Plan);
        plan.approve(mode);
        assert_eq!(plan.take_approved_mode(ChatMode::Plan), None);
        plan.set_mode(mode);
        assert_eq!(plan.take_approved_mode(mode), Some(mode));
        assert_eq!(plan.take_approved_mode(mode), None);
        plan.set_mode(ChatMode::Plan);
        plan.set_mode(mode);
        assert_eq!(plan.take_approved_mode(mode), None);
        plan.set_mode(ChatMode::Plan);
        plan.approve(mode);
        plan.set_mode(ChatMode::Plan);
        assert_eq!(plan.take_approved_mode(mode), None);
    }
}

async fn request_revision(rig: &Rig, callbacks: &Callbacks, turn: &str, feedback: &str) {
    let waiting = callbacks.plan(turn, "revision", plan());
    let response = async {
        wait_for_prompt(rig).await.unwrap();
        let decision = ChatDecision::Plan {
            tool_call_id: Some("revision"),
            decision: PlanDecision::RequestChanges {
                feedback: Some(feedback),
            },
        };
        assert!(matches!(
            rig.decide(&target(), decision).await,
            DecisionOutcome::PlanResolved { .. }
        ));
    };
    let (outcome, ()) = tokio::join!(waiting, response);
    assert_eq!(
        outcome.unwrap(),
        PlanOutcome::Changes(Some(feedback.into()))
    );
}

async fn finish_prompt(rig: &Rig, callbacks: &Callbacks, turn: &str) {
    rig.fake.finish.notify_one();
    tokio::time::timeout(WAIT, async {
        while callbacks.hooks(turn).is_ok() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("provider finished the prompt");
}

async fn next_prompt(rig: &Rig, turn: &str) -> (Callbacks, String) {
    rig.send("chat_message", turn).await;
    tokio::time::timeout(WAIT, rig.fake.started.notified())
        .await
        .unwrap();
    (
        rig.hosts.callbacks(&target()).unwrap(),
        rig.fake.prompts.lock().unwrap().pop().unwrap(),
    )
}

#[tokio::test]
async fn normal_mode_context_does_not_settle_plan_feedback() {
    let rig = Rig::new();
    rig.fake.normal_mode.store(true, Ordering::SeqCst);
    rig.fake.provider_mode_context.store(true, Ordering::SeqCst);
    let callbacks = rig.start().await;
    let session = rig
        .hosts
        .registry
        .sessions()
        .get(&target())
        .unwrap()
        .clone();
    session.state().plan.request_changes(Some("revision A"));
    finish_prompt(&rig, &callbacks, TURN).await;

    rig.send("chat_message", "normal").await;
    tokio::time::timeout(WAIT, rig.fake.started.notified())
        .await
        .unwrap();
    let callbacks = rig.hosts.callbacks(&target()).unwrap();
    let prompt = rig.fake.prompts.lock().unwrap().pop().unwrap_or_default();
    assert!(prompt.contains("Provider mode instructions"));
    assert!(!prompt.contains("revision A"));
    finish_prompt(&rig, &callbacks, "normal").await;
    assert_eq!(session.state().plan.feedback.as_deref(), Some("revision A"));
}

#[tokio::test]
async fn feedback_is_settled_only_for_the_delivered_prompt() {
    for (replacement, send) in [
        (Some("revision B"), "success"),
        (Some("revision A"), "success"),
        (None, "success"),
        (None, "failed"),
        (None, "cancelled"),
    ] {
        let rig = Rig::new();
        rig.fake.plan_mode.store(true, Ordering::SeqCst);
        let callbacks = rig.start().await;
        assert!(
            rig.fake
                .prompts
                .lock()
                .unwrap()
                .pop()
                .unwrap()
                .contains("<plan-mode")
        );
        request_revision(&rig, &callbacks, TURN, "revision A").await;
        finish_prompt(&rig, &callbacks, TURN).await;

        let (callbacks, sending) = next_prompt(&rig, "sending").await;
        assert_eq!(sending.matches("revision A").count(), 1);
        if let Some(feedback) = replacement {
            request_revision(&rig, &callbacks, "sending", feedback).await;
        }
        if send == "cancelled" {
            rig.runtime.disconnect_turns(rig.connection.id).await;
        } else {
            rig.fake
                .stream_failed
                .store(send == "failed", Ordering::SeqCst);
            finish_prompt(&rig, &callbacks, "sending").await;
            rig.fake.stream_failed.store(false, Ordering::SeqCst);
        }
        let (callbacks, next) = next_prompt(&rig, "next").await;
        let owed = replacement.or_else(|| (send != "success").then_some("revision A"));
        for text in ["revision A", "revision B"] {
            assert_eq!(next.matches(text).count(), usize::from(owed == Some(text)));
        }
        finish_prompt(&rig, &callbacks, "next").await;
        let (callbacks, after) = next_prompt(&rig, "after").await;
        assert!(!after.contains("USER FEEDBACK on previous plan:"));
        finish_prompt(&rig, &callbacks, "after").await;
    }
}

#[tokio::test]
async fn stale_delivery_cannot_settle_a_later_turns_feedback() {
    let rig = Rig::new();
    rig.fake.plan_mode.store(true, Ordering::SeqCst);
    let callbacks = rig.start().await;
    request_revision(&rig, &callbacks, TURN, "revision A").await;
    finish_prompt(&rig, &callbacks, TURN).await;
    assert!(callbacks.prompt_delivered(TURN).await.is_err());
    let (sending_callbacks, sending) = next_prompt(&rig, "sending").await;
    assert_eq!(sending.matches("revision A").count(), 1);
    assert!(callbacks.prompt_delivered(TURN).await.is_err());
    rig.fake.stream_failed.store(true, Ordering::SeqCst);
    finish_prompt(&rig, &sending_callbacks, "sending").await;
    rig.fake.stream_failed.store(false, Ordering::SeqCst);
    let (next_callbacks, next) = next_prompt(&rig, "next").await;
    assert_eq!(next.matches("revision A").count(), 1);
    finish_prompt(&rig, &next_callbacks, "next").await;
}

async fn begin_with_wire_id(rig: &Rig, wire_id: Option<&str>) -> Callbacks {
    let mut frame =
        json!({"type":"chat_message","conversation_id":ID,"content":"hello","provider":"claude"});
    if let Some(id) = wire_id {
        frame["request_id"] = json!(id);
    }
    rig.runtime
        .handle(&rig.connection, "chat_message", frame)
        .await
        .unwrap();
    tokio::time::timeout(WAIT, rig.fake.started.notified())
        .await
        .unwrap();
    rig.fake.stream_callbacks.lock().unwrap().take().unwrap()
}

async fn refuses_without_waiting<T>(work: impl Future<Output = Result<T, ToolRefusal>>) -> bool {
    tokio::select! {
        biased;
        result = work => matches!(result, Err(ToolRefusal::Stopped)),
        () = std::future::ready(()) => false,
    }
}

async fn old_callback_results(wire_id: Option<&str>) -> ([bool; 5], bool) {
    let rig = Rig::new();
    rig.fake.plan_mode.store(true, Ordering::SeqCst);
    let id = wire_id.unwrap_or_default();
    let old = begin_with_wire_id(&rig, wire_id).await;
    request_revision(&rig, &old, id, "owed to the next prompt").await;
    finish_prompt(&rig, &old, id).await;
    let current = begin_with_wire_id(&rig, wire_id).await;
    assert!(current.hooks(id).is_ok());

    let approval = current.approval(id, "current", "Current tool");
    let exercise_old = async {
        wait_for_prompt(&rig).await.unwrap();
        let refused = [
            old.prompt_delivered(id).await.is_err(),
            old.hooks(id).is_err(),
            refuses_without_waiting(old.approval(id, "old-tool", "Old tool")).await,
            refuses_without_waiting(old.plan(id, "old-plan", plan())).await,
            refuses_without_waiting(old.question(id, "old-question", questions(), true)).await,
        ];
        let session = rig.hosts.session(&target()).unwrap();
        assert_eq!(session.state().pending.len(), 1);
        assert!(session.state().pending.contains_key("current"));
        let feedback_owed = session
            .state()
            .plan
            .context(ChatMode::Plan)
            .is_some_and(|context| context.contains("owed to the next prompt"));
        assert!(!rig.fake.calls().iter().any(|call| call == "interrupt"));
        for frame in rig
            .frames()
            .iter()
            .filter(|frame| frame["status"] == "pending_approval")
        {
            assert_eq!(frame["tool_call_id"], "current");
        }
        assert_eq!(
            rig.decide(&target(), tool("current", ToolDecision::Approve))
                .await,
            DecisionOutcome::Quiet
        );
        (refused, feedback_owed)
    };
    let (current_result, (refused, feedback_owed)) = tokio::join!(approval, exercise_old);
    assert!(
        current_result.is_ok(),
        "the successor's own approval must work"
    );
    current.prompt_delivered(id).await.unwrap();
    (refused, feedback_owed)
}

#[tokio::test]
async fn callbacks_from_a_reused_wire_id_refuse_the_successor() {
    assert_eq!(
        old_callback_results(Some(TURN)).await,
        ([true; 5], true),
        "stale delivery, hooks, approval, plan and question must refuse and preserve feedback"
    );
}

#[tokio::test]
async fn callbacks_from_an_omitted_wire_id_refuse_the_successor() {
    assert_eq!(
        old_callback_results(None).await,
        ([true; 5], true),
        "stale delivery, hooks, approval, plan and question must refuse and preserve feedback"
    );
}

#[tokio::test(start_paused = true)]
async fn delayed_plan_timeout_cannot_interrupt_a_successor_with_the_same_wire_id() {
    let rig = Rig::new();
    rig.fake.hold_plan_timeout.store(true, Ordering::SeqCst);
    let old = begin_with_wire_id(&rig, Some(TURN)).await;
    let waiting = old.plan(TURN, "expiring-plan", plan());
    let replace = async {
        wait_for_prompt(&rig).await.unwrap();
        tokio::time::advance(PLAN_LIMIT).await;
        tokio::time::timeout(WAIT, rig.fake.reporting_plan_timeout.notified())
            .await
            .unwrap();
        finish_prompt(&rig, &old, TURN).await;
        let current = begin_with_wire_id(&rig, Some(TURN)).await;
        rig.fake.resume_plan_timeout.notify_one();
        current
    };
    let (outcome, current) = tokio::join!(waiting, replace);
    assert_eq!(outcome.unwrap(), PlanOutcome::TimedOut);
    assert!(
        current.hooks(TURN).is_ok(),
        "the old timeout revoked the successor"
    );
    assert!(!rig.fake.calls().iter().any(|call| call == "interrupt"));
}

#[tokio::test(start_paused = true)]
async fn stalled_approve_always_releases_both_waiters_and_teardown() {
    let rig = Rig::new();
    let callbacks = rig.start().await;
    rig.fake.hold_persist.store(true, Ordering::SeqCst);
    let approval = callbacks.approval(TURN, "held", "Write");
    let decide = async {
        wait_for_prompt(&rig).await.unwrap();
        let identity = target();
        let answer = rig.decide(&identity, tool("held", ToolDecision::ApproveAlways));
        tokio::pin!(answer);
        tokio::select! {
            decision = &mut answer => panic!("decision returned before persistence: {decision:?}"),
            () = rig.fake.persisting.notified() => {}
        }
        assert_eq!(rig.hosts.session(&target()).unwrap().state().writes, 1);
        tokio::time::timeout(PERSIST_LIMIT + Duration::from_millis(1), answer)
            .await
            .expect("decision must finish within the persistence limit")
    };
    let (result, outcome) = tokio::time::timeout(PERSIST_LIMIT + Duration::from_millis(1), async {
        tokio::join!(approval, decide)
    })
    .await
    .expect("both decision and provider wait must finish within the persistence limit");
    assert_eq!(outcome, DecisionOutcome::Quiet);
    assert!(result.is_err(), "a stalled write must decline approval");
    assert_eq!(
        result.unwrap_err().to_string(),
        "Always-approve choice could not be confirmed"
    );
    assert_eq!(rig.hosts.session(&target()).unwrap().state().writes, 0);
    assert_eq!(rig.hosts.tool_policy(&target()).approved_tools, ["stored"]);
    let retry = callbacks.approval(TURN, "retry", "Write");
    let decline = async {
        wait_for_prompt(&rig).await.unwrap();
        rig.decide(&target(), tool("retry", ToolDecision::Reject))
            .await
    };
    let (result, _) = tokio::join!(retry, decline);
    assert!(result.is_err(), "the same tool must request approval again");
    assert!(
        end_while_persisting(&rig, "clear").await,
        "teardown is free"
    );
}

#[tokio::test(start_paused = true)]
async fn approve_always_settles_across_the_selection_deadline() {
    let rig = Rig::new();
    let callbacks = rig.start().await;
    rig.fake.hold_persist.store(true, Ordering::SeqCst);
    let approval = callbacks.approval(TURN, "near-deadline", "Write");
    let decide = async {
        wait_for_prompt(&rig).await.unwrap();
        tokio::time::advance(APPROVAL_LIMIT - Duration::from_secs(1)).await;
        let identity = target();
        let answer = rig.decide(
            &identity,
            tool("near-deadline", ToolDecision::ApproveAlways),
        );
        tokio::pin!(answer);
        tokio::select! {
            decision = &mut answer => panic!("decision returned before persistence: {decision:?}"),
            () = rig.fake.persisting.notified() => {}
        }
        tokio::time::advance(Duration::from_secs(2)).await;
        rig.fake.resume_persist.notify_one();
        answer.await
    };
    let (result, outcome) = tokio::join!(approval, decide);
    assert_eq!(outcome, DecisionOutcome::Quiet);
    assert!(
        result.is_ok(),
        "the timely selection may settle within the persistence limit"
    );
    assert!(
        rig.hosts
            .tool_policy(&target())
            .approved_tools
            .iter()
            .any(|key| key == "Write")
    );
}

#[test]
fn deadlines_match_the_contract() {
    assert_eq!(APPROVAL_LIMIT, Duration::from_secs(300));
    assert_eq!(QUESTION_LIMIT, Duration::from_secs(600));
    assert_eq!(PLAN_LIMIT, Duration::from_secs(600));
    assert_eq!(PERSIST_LIMIT, Duration::from_secs(5));
}
