use super::*;
use crate::hosts::interactions::{
    APPROVAL_LIMIT, PERSIST_LIMIT, PLAN_LIMIT, PlanOutcome, QUESTION_LIMIT,
};

fn tool(id: &str, decision: ToolDecision) -> ChatDecision<'_> {
    ChatDecision::Tool {
        tool_call_id: id,
        decision,
    }
}

fn plan() -> ReconnectPlan {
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

pub(super) async fn wait_for_prompt(rig: &Rig) {
    tokio::time::timeout(WAIT, async {
        while rig.pending().await.is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("pending interaction must be reconnectable");
}

pub(super) async fn approve_always(rig: &Rig, callbacks: &Callbacks) {
    let pending = callbacks.approval(TURN, "a", "Write");
    let decision = async {
        wait_for_prompt(rig).await;
        assert_eq!(
            rig.decide(&target(), tool("a", ToolDecision::ApproveAlways))
                .await,
            DecisionOutcome::Quiet
        );
    };
    let (result, ()) = tokio::join!(pending, decision);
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
    approve_always(&rig, &callbacks).await;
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
            wait_for_prompt(&rig).await;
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
async fn two_approvals_and_reconnect_are_exactly_scoped() {
    let rig = Rig::new();
    let callbacks = rig.start().await;
    let first = callbacks.approval(TURN, "a", "Read");
    let second = callbacks.approval(TURN, "b", "Write");
    let decisions = async {
        wait_for_prompt(&rig).await;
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
        () = wait_for_prompt(&rig) => {}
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
        wait_for_prompt(&rig).await;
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
            PlanOutcome::Changes,
        ),
    ] {
        let waiting = callbacks.plan(TURN, "plan", plan());
        let decision = ChatDecision::Plan {
            tool_call_id: Some("plan"),
            decision,
        };
        let answer = async {
            wait_for_prompt(&rig).await;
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
        wait_for_prompt(&rig).await;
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
        wait_for_prompt(&rig).await;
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
async fn end_joins_approval_writes_or_fails_without_storing_effects() {
    for kind in ["clear", "delete", "reset", "project"] {
        for timeout in [false, true] {
            let rig = Rig::new();
            let callbacks = rig.start().await;
            *rig.fake.switch_hosts.lock().unwrap() = Arc::downgrade(&rig.hosts);
            rig.fake.hold_persist.store(true, Ordering::SeqCst);
            let approval = callbacks.approval(TURN, "a", "Write");
            let end = async {
                wait_for_prompt(&rig).await;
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
                tokio::select! {
                    result = &mut ending => panic!("end raced a held write: {result:?}"),
                    () = tokio::time::sleep(PERSIST_LIMIT - Duration::from_millis(1)) => {}
                }
                assert!(callbacks.approval(TURN, "b", "other").await.is_err());
                if timeout {
                    assert!(!ending.await);
                    assert!(!end_while_persisting(&rig, kind).await);
                    assert!(
                        !rig.fake
                            .calls()
                            .iter()
                            .any(|call| call == "stop" || call == "store")
                    );
                    rig.fake.resume_persist.notify_one();
                    assert!(end_while_persisting(&rig, kind).await);
                } else {
                    rig.fake.resume_persist.notify_one();
                    assert!(ending.await);
                }
                let calls = rig.fake.calls();
                let stored = calls.iter().position(|call| call == "persisted").unwrap();
                let stopped = calls.iter().position(|call| call == "stop").unwrap();
                assert!(stored < stopped);
                if kind == "project" {
                    assert!(stopped < calls.iter().position(|call| call == "store").unwrap());
                }
            };
            let (result, ()) = tokio::join!(approval, end);
            assert!(result.is_err());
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
fn deadlines_match_the_contract() {
    assert_eq!(APPROVAL_LIMIT, Duration::from_secs(300));
    assert_eq!(QUESTION_LIMIT, Duration::from_secs(600));
    assert_eq!(PLAN_LIMIT, Duration::from_secs(600));
    assert_eq!(PERSIST_LIMIT, Duration::from_secs(10));
}
