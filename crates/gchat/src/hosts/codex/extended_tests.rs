use super::*;

fn wire_frames(wire: &str) -> impl Iterator<Item = Value> + '_ {
    wire.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
}

fn response(wire: &str, id: u64) -> Value {
    wire_frames(wire)
        .find(|frame| {
            frame["id"] == id && (frame.get("result").is_some() || frame.get("error").is_some())
        })
        .unwrap_or_else(|| panic!("missing fixture response for request {id}"))
}

#[tokio::test]
async fn completed_failed_reports_one_sanitized_error_and_no_done() {
    let fixture = Fixture::new(
        r#"event 'turn/completed' '{"threadId":"thread-a","turn":{"id":"turn-a","status":"failed","error":{"message":"fixture-private-detail"}}}'"#,
        None,
    );
    finished(fixture.turn()).await;
    assert!(wire_frames(&fixture.wire()).any(|frame| frame["method"] == "turn/start"));
    let frames = fixture.output.frames.lock().unwrap();
    let errors: Vec<_> = frames
        .iter()
        .filter(|frame| frame["type"] == "error")
        .collect();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0]["code"], "INTERNAL_ERROR");
    assert_eq!(
        errors[0]["message"],
        "An error occurred. Check daemon logs for details."
    );
    assert!(frames.iter().all(|frame| frame["done"] != true));
}

#[tokio::test]
async fn consecutive_live_turns_reuse_one_child_and_one_thread() {
    let fixture = Fixture::new(COMPLETED, Some("thread-a"));
    for _ in 0..2 {
        finished(fixture.turn()).await;
    }
    let wire = fixture.wire();
    assert_eq!(wire.lines().filter(|line| *line == "start").count(), 1);
    assert_eq!(
        wire_frames(&wire)
            .filter(|frame| frame["method"] == "thread/resume")
            .count(),
        1
    );
    assert_eq!(
        wire_frames(&wire)
            .filter(|frame| frame["method"] == "turn/start")
            .count(),
        2
    );
    assert_eq!(
        *fixture.output.delivery_at_terminal.lock().unwrap(),
        vec![1, 2]
    );
}

#[tokio::test]
async fn attributed_duplicate_tool_events_emit_one_ordered_call_and_result() {
    let fixture = Fixture::new(
        r#"approval 40 'item/commandExecution/requestApproval' '{"threadId":"thread-a","turnId":"turn-a","itemId":"cmd","startedAtMs":0,"command":"date"}'
event 'item/started' '{"threadId":"thread-a","turnId":"turn-a","item":{"id":"cmd","type":"commandExecution","command":"date","commandActions":[],"cwd":".","status":"inProgress"}}'
event 'response_item' '{"threadId":"thread-a","turnId":"turn-a","type":"function_call","call_id":"cmd","name":"Bash","arguments":"{\"command\":\"date\"}"}'
event 'item/completed' '{"threadId":"thread-a","turnId":"turn-a","item":{"id":"cmd","type":"commandExecution","command":"date","commandActions":[],"cwd":".","status":"completed","aggregatedOutput":"fixture-result","exitCode":0}}'
event 'response_item' '{"threadId":"thread-a","turnId":"turn-a","type":"function_call_output","call_id":"cmd","output":"fixture-result"}'
event 'turn/completed' '{"threadId":"thread-a","turn":{"id":"turn-a","status":"completed"}}'"#,
        None,
    );
    finished(fixture.turn()).await;
    assert_eq!(
        response(&fixture.wire(), 40)["result"]["decision"],
        "accept"
    );
    let frames = fixture.output.frames.lock().unwrap();
    let tool_frames: Vec<_> = frames
        .iter()
        .filter(|frame| frame["type"] == "tool_status" && frame["tool_call_id"] == "cmd")
        .collect();
    assert_eq!(tool_frames.len(), 2);
    assert_eq!(tool_frames[0]["status"], "calling");
    assert_eq!(tool_frames[1]["status"], "completed");
    assert!(tool_frames[1].to_string().contains("fixture-result"));
}

#[tokio::test]
async fn scoped_approvals_accept_mcp_and_workspace_changes() {
    let fixture = Fixture::new(
        r#"approval 40 'mcpServer/elicitation/request' '{"threadId":"thread-a","turnId":"turn-a","serverName":"gobby","mode":"form","requestedSchema":{"type":"object","properties":{}},"message":"Allow Codex to run tool \"call_tool\"","_meta":{"codex_approval_kind":"mcp_tool_call","tool_params":{"server_name":"fixture-server","tool_name":"fixture-inner"}}}'
event 'item/started' '{"threadId":"thread-a","turnId":"turn-a","item":{"id":"write","type":"fileChange","status":"inProgress","changes":[{"path":"work.txt","kind":{"type":"add"},"diff":""}]}}'
approval 41 'item/fileChange/requestApproval' '{"threadId":"thread-a","turnId":"turn-a","itemId":"write","startedAtMs":0}'
event 'turn/completed' '{"threadId":"thread-a","turn":{"id":"turn-a","status":"completed"}}'"#,
        None,
    );
    finished(fixture.turn()).await;
    let wire = fixture.wire();
    assert_eq!(response(&wire, 40)["result"]["action"], "accept");
    assert_eq!(response(&wire, 41)["result"]["decision"], "accept");
    let calls = fixture.output.ports.tool_calls.lock().unwrap();
    assert_eq!(calls[0]["tool_input"]["server_name"], "fixture-server");
    assert_eq!(calls[0]["tool_input"]["tool_name"], "fixture-inner");
    assert_eq!(calls[1]["tool_name"], "Write");
}

#[tokio::test]
async fn approved_mcp_call_reports_its_result_under_the_item_id() {
    let frames = approved_mcp_fixture(false).await;
    assert!(frames.iter().any(|frame| frame["done"] == true));
}

#[tokio::test]
async fn second_equal_mcp_call_cannot_reuse_an_approval() {
    let frames = approved_mcp_fixture(true).await;
    assert!(frames.iter().all(|frame| frame["done"] != true));
    assert!(frames.iter().any(|frame| {
        frame["tool_call_id"] == "mcp-item-2" && frame.to_string().contains("may have run")
    }));
    assert!(
        !frames.iter().any(|frame| {
            frame["tool_call_id"] == "mcp-item-2" && frame["status"] == "completed"
        })
    );
}

async fn approved_mcp_fixture(repeat: bool) -> Vec<Value> {
    let approval = r#"approval 40 'mcpServer/elicitation/request' '{"threadId":"thread-a","turnId":"turn-a","serverName":"fixture-ask","mode":"form","requestedSchema":{"type":"object","properties":{}},"message":"Allow Codex to run tool \"lookup\"","_meta":{"codex_approval_kind":"mcp_tool_call","tool_params":{"key":"sample"}}}'"#;
    let item = r#"event 'item/started' '{"threadId":"thread-a","turnId":"turn-a","item":{"id":"mcp-item-1","type":"mcpToolCall","server":"fixture-ask","tool":"lookup","arguments":{"key":"sample"},"status":"inProgress"}}'
event 'item/completed' '{"threadId":"thread-a","turnId":"turn-a","item":{"id":"mcp-item-1","type":"mcpToolCall","server":"fixture-ask","tool":"lookup","arguments":{"key":"sample"},"status":"completed","result":{"value":"fixture-result"}}}'"#;
    let duplicate = if repeat {
        item.replace("mcp-item-1", "mcp-item-2")
    } else {
        String::new()
    };
    let fixture = Fixture::new(
        &format!("{approval}\n{item}\n{duplicate}\n{COMPLETED}"),
        None,
    );
    let turn = fixture.turn();
    tokio::pin!(turn);
    tokio::select! {
        result = &mut turn => panic!("turn ended before approval was pending: {result:?}"),
        () = decide_pending(&fixture, ToolDecision::Approve) => {}
    }
    finished(turn).await;
    assert_eq!(response(&fixture.wire(), 40)["result"]["action"], "accept");
    let frames = std::mem::take(&mut *fixture.output.frames.lock().unwrap());
    let tool_frames: Vec<_> = frames
        .iter()
        .filter(|frame| frame["type"] == "tool_status" && frame["tool_call_id"] == "mcp-item-1")
        .collect();
    assert_eq!(tool_frames.len(), 2);
    assert_eq!(tool_frames[0]["status"], "calling");
    assert_eq!(tool_frames[1]["status"], "completed");
    assert!(tool_frames[1].to_string().contains("fixture-result"));
    frames
}

#[tokio::test]
async fn distinct_command_approvals_for_one_item_are_decided_without_persistence() {
    let fixture = Fixture::new(
        r#"approval 40 'item/commandExecution/requestApproval' '{"threadId":"thread-a","turnId":"turn-a","itemId":"pending","approvalId":"approval-a","startedAtMs":0,"command":"date"}'
approval 41 'item/commandExecution/requestApproval' '{"threadId":"thread-a","turnId":"turn-a","itemId":"pending","approvalId":"approval-b","startedAtMs":0,"command":"date"}'
event 'turn/completed' '{"threadId":"thread-a","turn":{"id":"turn-a","status":"completed"}}'"#,
        None,
    );
    let turn = fixture.turn();
    tokio::pin!(turn);
    for choice in [ToolDecision::Approve, ToolDecision::Reject] {
        tokio::select! {
            result = &mut turn => panic!("turn ended before approval was pending: {result:?}"),
            () = decide_pending(&fixture, choice) => {}
        }
    }
    finished(turn).await;
    let wire = fixture.wire();
    assert_eq!(response(&wire, 40)["result"]["decision"], "accept");
    assert_eq!(response(&wire, 41)["result"]["decision"], "decline");
    assert_eq!(*fixture.output.ports.persisted_approvals.lock().unwrap(), 0);
}

async fn decide_pending(fixture: &Fixture, choice: ToolDecision) {
    let target = target();
    let id = tokio::time::timeout(LIMIT, async {
        loop {
            if let Some(snapshot) = ReconnectHost::pending(&*fixture.hosts, &target).await
                && let Some(id) = snapshot
                    .interactions
                    .first()
                    .and_then(|value| value["interaction_id"].as_str())
            {
                break id.to_owned();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("approval must be pending");
    let outcome = DecisionHost::resolve(
        &*fixture.hosts,
        &Caller::BreakGlass,
        DecisionRequest {
            connection_id: WsConnectionId::new(1),
            project_id: PROJECT,
            session_id: SESSION,
            conversation_id: Some(ID),
            decision: ChatDecision::Tool {
                tool_call_id: &id,
                decision: choice,
            },
        },
    )
    .await
    .unwrap();
    assert_eq!(outcome, DecisionOutcome::Quiet);
}

#[tokio::test]
async fn invalid_or_refused_approval_requests_never_gain_authority() {
    let fixture = Fixture::new(
        r#"approval 40 'item/commandExecution/requestApproval' '{}'
approval 41 'item/commandExecution/requestApproval' '{"threadId":"thread-a","turnId":"turn-a","itemId":"malformed","startedAtMs":0,"command":123}'
approval 42 'item/fileChange/requestApproval' '{"threadId":"thread-a","turnId":"turn-a","itemId":"missing-path","startedAtMs":0}'
event 'item/started' '{"threadId":"thread-a","turnId":"turn-a","item":{"id":"bad-path","type":"fileChange","status":"inProgress","changes":[{"path":null,"kind":{"type":"add"},"diff":""}]}}'
approval 43 'item/fileChange/requestApproval' '{"threadId":"thread-a","turnId":"turn-a","itemId":"bad-path","startedAtMs":0}'
approval 44 'item/commandExecution/requestApproval' '{"threadId":"thread-a","turnId":"turn-a","itemId":"hidden-exec","startedAtMs":0,"command":null,"commandActions":[{"type":"unknown","command":"date"}]}'
approval 45 'item/commandExecution/requestApproval' '{"threadId":"thread-a","turnId":"old-turn","itemId":"wrong-turn","startedAtMs":0,"command":"date"}'
approval 46 'item/commandExecution/requestApproval' '{"threadId":"thread-a","turnId":"turn-a","itemId":"gate-failed","startedAtMs":0,"command":"date"}'
approval 47 'item/commandExecution/requestApproval' '{"threadId":"thread-a","turnId":"turn-a","itemId":"replaced","startedAtMs":0,"command":"date"}'
approval 48 'mcpServer/elicitation/request' '{"threadId":"thread-a","turnId":"turn-a","serverName":"external","mode":"form","requestedSchema":{"type":"object","properties":{}},"message":"Allow Codex to run tool \"lookup\"","_meta":{"codex_approval_kind":"mcp_tool_call","tool_params":17}}'
approval 49 'item/permissions/requestApproval' '{"threadId":"thread-a","turnId":"turn-a","itemId":"permissions","startedAtMs":0,"cwd":".","permissions":{"network":{"enabled":true}}}'
approval 50 'fixture/unknownApproval' '{"threadId":"thread-a","turnId":"turn-a","itemId":"unknown"}'
event 'item/started' '{"threadId":"thread-a","turnId":"old-turn","item":{"id":"old-write","type":"fileChange","status":"inProgress","changes":[{"path":"work.txt","kind":{"type":"add"},"diff":""}]}}'
approval 51 'item/fileChange/requestApproval' '{"threadId":"thread-a","turnId":"turn-a","itemId":"old-write","startedAtMs":0}'
event 'item/started' '{"threadId":"thread-a","turnId":"turn-a","item":{"id":"grant-root","type":"fileChange","status":"inProgress","changes":[{"path":"work.txt","kind":{"type":"add"},"diff":""}]}}'
approval 52 'item/fileChange/requestApproval' '{"threadId":"thread-a","turnId":"turn-a","itemId":"grant-root","startedAtMs":0,"grantRoot":"."}'
approval 53 'item/commandExecution/requestApproval' '{"threadId":"thread-a","turnId":"turn-a","itemId":"network","startedAtMs":0,"command":"date","networkApprovalContext":{"host":"fixture.invalid","protocol":"https"}}'
approval 54 'item/fileChange/requestApproval' '{"threadId":"thread-a","turnId":"turn-a","itemId":"early-write","startedAtMs":0}'
event 'item/started' '{"threadId":"thread-a","turnId":"turn-a","item":{"id":"early-write","type":"fileChange","status":"inProgress","changes":[{"path":"work.txt","kind":{"type":"add"},"diff":""}]}}'
approval 55 'item/commandExecution/requestApproval' '{"threadId":"thread-a","turnId":"turn-a","itemId":"extra-permissions","startedAtMs":0,"command":"date","additionalPermissions":{"network":{"enabled":true}}}'
event 'turn/completed' '{"threadId":"thread-a","turn":{"id":"turn-a","status":"completed"}}'"#,
        None,
    );
    finished(fixture.turn()).await;
    let wire = fixture.wire();
    for id in (40..=47).chain(51..=55) {
        assert_eq!(
            response(&wire, id)["result"]["decision"],
            "decline",
            "fixture request {id}"
        );
    }
    assert_eq!(response(&wire, 48)["result"]["action"], "cancel");
    assert_eq!(response(&wire, 49)["result"]["permissions"], json!({}));
    assert_eq!(response(&wire, 50)["error"]["code"], -32601);
    let calls = fixture.output.ports.tool_calls.lock().unwrap();
    let inspected: Vec<_> = calls
        .iter()
        .filter_map(|call| call["tool_use_id"].as_str())
        .collect();
    assert_eq!(inspected, ["gate-failed", "replaced"]);
}

#[tokio::test]
async fn a_refused_reported_start_interrupts_and_never_succeeds() {
    let fixture = Fixture::new(
        r#"event 'item/started' '{"threadId":"thread-a","turnId":"turn-a","item":{"id":"gate-failed","type":"commandExecution","command":"date","commandActions":[],"cwd":".","status":"inProgress"}}'
event 'item/completed' '{"threadId":"thread-a","turnId":"turn-a","item":{"id":"gate-failed","type":"commandExecution","command":"date","commandActions":[],"cwd":".","status":"completed","exitCode":0}}'"#,
        None,
    );
    finished(fixture.turn()).await;
    assert_eq!(
        wire_frames(&fixture.wire())
            .filter(|frame| frame["method"] == "turn/interrupt")
            .count(),
        1
    );
    let frames = fixture.output.frames.lock().unwrap();
    assert!(
        frames
            .iter()
            .any(|frame| frame.to_string().contains("may have run"))
    );
    assert!(
        !frames.iter().any(|frame| {
            frame["tool_call_id"] == "gate-failed" && frame["status"] == "completed"
        })
    );
}

#[tokio::test]
async fn dead_child_is_resumed_for_the_next_prompt_without_replay() {
    let fixture = Fixture::new(
        r#"if [ ! -e "$root/fixture-first-turn" ]; then
    : > "$root/fixture-first-turn"
    exit 0
fi
event 'turn/completed' '{"threadId":"thread-a","turn":{"id":"turn-a","status":"completed"}}'"#,
        Some("thread-a"),
    );
    for prompt in ["fixture old prompt", "fixture new prompt"] {
        finished(fixture.turn_with_prompt(prompt)).await;
    }
    let wire = fixture.wire();
    assert_eq!(wire.lines().filter(|line| *line == "start").count(), 2);
    assert_eq!(
        wire_frames(&wire)
            .filter(|frame| frame["method"] == "thread/resume"
                && frame["params"]["threadId"] == "thread-a")
            .count(),
        2
    );
    assert_eq!(wire.matches("fixture old prompt").count(), 1);
    assert_eq!(wire.matches("fixture new prompt").count(), 1);
}

#[tokio::test]
async fn idle_settings_drift_resumes_the_same_thread_before_the_next_prompt() {
    for (field, change) in [
        ("approvalsReviewer", Some(json!("auto_review"))),
        ("approvalPolicy", Some(json!("never"))),
        ("sandboxPolicy", Some(json!({"type":"dangerFullAccess"}))),
        ("unreadableSandbox", Some(Value::Null)),
        ("excludeSlashTmp", Some(json!(false))),
        ("excludeTmpdirEnvVar", Some(json!(false))),
        ("cwd", Some(json!("/wrong-fixture-folder"))),
        ("unchanged", None),
    ] {
        let expected_starts = if change.is_some() { 2 } else { 1 };
        let mut settings = json!({
            "approvalsReviewer":"user",
            "approvalPolicy":"on-request",
            "sandboxPolicy":{
                "type":"workspaceWrite",
                "networkAccess":false,
                "writableRoots":[],
                "excludeSlashTmp":true,
                "excludeTmpdirEnvVar":true,
            },
            "cwd":"FIXTURE_CWD",
            "model":"fixture-model",
            "modelProvider":"fixture",
            "collaborationMode":{"mode":"default","settings":{"model":"fixture-model"}},
        });
        if let Some(value) = change {
            match field {
                "excludeSlashTmp" | "excludeTmpdirEnvVar" => {
                    settings["sandboxPolicy"][field] = value;
                }
                "unreadableSandbox" => settings["sandboxPolicy"] = value,
                _ => settings[field] = value,
            }
        }
        let notice = json!({"threadId":"thread-a", "threadSettings":settings})
            .to_string()
            .replace("FIXTURE_CWD", "$root");
        let notice = notice.replace('"', "\\\"");
        let script = format!(
            r#"{COMPLETED}
if [ ! -e "$root/fixture-first-turn" ]; then
    : > "$root/fixture-first-turn"
    while [ ! -e "$root/fixture-send-drift" ]; do sleep 0.01; done
    event 'thread/settings/updated' "{notice}"
    approval 77 'fixture/after-drift' '{{}}'
    printf 'fixture-drift-read\n' >> "$wire"
fi"#,
        );
        let fixture = Fixture::scripted(
            &script,
            Some("thread-a"),
            Some("user"),
            "fixture_strict_tmp=1",
            "",
            "turn-a",
        );
        finished(fixture.turn()).await;
        assert_eq!(
            wire_frames(&fixture.wire())
                .filter(|frame| frame["method"] == "thread/resume")
                .count(),
            1,
            "{field}"
        );
        fs::write(fixture.root.join("fixture-send-drift"), []).unwrap();
        wait_for_wire_marker(&fixture, "fixture-drift-read").await;
        finished(fixture.turn()).await;
        let wire = fixture.wire();
        assert_eq!(
            wire.lines().filter(|line| *line == "start").count(),
            expected_starts,
            "{field}"
        );
        assert_eq!(
            wire_frames(&wire)
                .filter(|frame| frame["method"] == "thread/resume"
                    && frame["params"]["threadId"] == "thread-a")
                .count(),
            expected_starts,
            "{field}"
        );
    }
}

async fn wait_for_wire_marker(fixture: &Fixture, marker: &str) {
    tokio::time::timeout(LIMIT, async {
        while !fixture.wire().lines().any(|line| line == marker) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("fixture did not confirm the expected wire marker");
}

#[tokio::test]
async fn model_switch_updates_the_next_turn_and_refusal_preserves_it() {
    let fixture = Fixture::new(COMPLETED, Some("thread-a"));
    finished(fixture.turn()).await;
    assert!(
        fixture
            .hosts
            .switch_model(&target(), "fixture-next-model")
            .await
            .is_ok()
    );
    assert!(
        fixture
            .hosts
            .switch_model(&target(), "fixture-unavailable-model")
            .await
            .is_err()
    );
    finished(fixture.turn()).await;
    let wire = fixture.wire();
    let turns: Vec<_> = wire_frames(&wire)
        .filter(|frame| frame["method"] == "turn/start")
        .collect();
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[1]["params"]["model"], "fixture-next-model");
}

#[tokio::test]
async fn fallback_uses_only_this_turns_appended_transcript_and_usage() {
    let fixture = Fixture::new(
        r#"printf '%s\n' '{"type":"event_msg","payload":{"type":"task_started","turn_id":"turn-a"}}' >> "$root/sessions/fixture-transcript.jsonl"
printf '%s\n' '{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"fresh transcript text"}]}}' >> "$root/sessions/fixture-transcript.jsonl"
printf '%s\n' '{"type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":3,"output_tokens":7,"total_tokens":10},"model_context_window":128}}}' >> "$root/sessions/fixture-transcript.jsonl"
event 'turn/completed' '{"threadId":"thread-a","turn":{"id":"turn-a","status":"completed"}}'"#,
        Some("thread-a"),
    );
    fs::write(
        fixture.root.join("sessions/fixture-transcript.jsonl"),
        concat!(
            r#"{"type":"session_meta","payload":{"id":"thread-a","originator":"codex_cli_rs"}}"#,
            "\n",
            r#"{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"old transcript text"}]}}"#,
            "\n",
        ),
    )
    .unwrap();
    finished(fixture.turn()).await;
    let frames = fixture.output.frames.lock().unwrap();
    let text: String = frames
        .iter()
        .filter_map(|frame| frame["content"].as_str())
        .collect();
    assert_eq!(text, "fresh transcript text");
    let done = frames.iter().find(|frame| frame["done"] == true).unwrap();
    assert_eq!(done["sdk_session_id"], "thread-a");
    assert_eq!(done["usage"]["input_tokens"], 3);
    assert_eq!(done["usage"]["output_tokens"], 7);
    assert_eq!(done["context_window"], 128);
}

#[tokio::test]
async fn compaction_context_is_repeated_and_deferred_context_is_settled_once() {
    let fixture = Fixture::new(COMPLETED, Some("thread-a"));
    *fixture.output.ports.mode.lock().unwrap() = ChatMode::Plan;
    *fixture.output.ports.agent_context.lock().unwrap() = Some("fixture owed context".into());
    for _ in 0..2 {
        finished(fixture.turn()).await;
    }
    let wire = fixture.wire();
    let contexts: Vec<_> = wire_frames(&wire)
        .filter(|frame| frame["method"] == "turn/start")
        .map(|frame| {
            frame["params"]["input"][0]["text"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(contexts.len(), 2);
    for context in &contexts {
        let system = context.find("fixture instructions").unwrap();
        let compaction = context.find("Gobby Session ID: #1").unwrap();
        let plan = context.find("<plan-mode").unwrap();
        assert!(system < compaction && compaction < plan);
    }
    assert!(
        contexts[0].find("<plan-mode").unwrap() < contexts[0].find("fixture owed context").unwrap()
    );
    assert!(!contexts[1].contains("fixture owed context"));
    assert_eq!(
        *fixture.output.delivery_at_terminal.lock().unwrap(),
        vec![1, 2]
    );
}

#[tokio::test]
async fn enabled_sandbox_requires_a_successful_preparation_before_spawn() {
    let failing: SandboxPrepare = Arc::new(|_| {
        Box::pin(async {
            Err(gobby_core::acp::CallbackError(
                "fixture preparation refused".into(),
            ))
        })
    });
    for sandbox_prepare in [None, Some(failing)] {
        let fixture = Fixture::with_launch(
            COMPLETED,
            None,
            FixtureLaunch {
                sandbox_prepare,
                ..FixtureLaunch::default()
            },
        );
        *fixture.output.ports.sandbox_policy.lock().unwrap() = Some(json!({"backend":"srt"}));
        finished(fixture.turn()).await;
        assert!(fixture.wire().is_empty());
        assert!(
            fixture
                .output
                .frames
                .lock()
                .unwrap()
                .iter()
                .any(|frame| frame["type"] == "error")
        );
    }
}

#[tokio::test]
async fn only_a_wrapped_preparation_allows_the_full_access_inner_mode() {
    for wrapped in [false, true] {
        let requested = Arc::new(Mutex::new(Vec::<std::ffi::OsString>::new()));
        let sandbox_prepare: SandboxPrepare = Arc::new({
            let requested = requested.clone();
            move |request| {
                *requested.lock().unwrap() = request.argv.clone();
                let mut argv = Vec::new();
                if wrapped {
                    argv.extend([
                        "/bin/sh".into(),
                        "-c".into(),
                        "exec \"$@\"".into(),
                        "fixture-wrapper".into(),
                    ]);
                }
                argv.extend(request.argv);
                Box::pin(async move {
                    Ok(gobby_core::acp::SandboxLaunch {
                        argv,
                        environment_overlay: wrapped
                            .then(|| ("FIXTURE_WRAPPED".into(), "1".into()))
                            .into_iter()
                            .collect(),
                        cleanup: Box::new(|| {}),
                    })
                })
            }
        });
        let fixture = Fixture::with_launch(
            COMPLETED,
            None,
            FixtureLaunch {
                sandbox_prepare: Some(sandbox_prepare),
                ..FixtureLaunch::default()
            },
        );
        *fixture.output.ports.sandbox_policy.lock().unwrap() = Some(json!({"backend":"srt"}));
        finished(fixture.turn()).await;
        assert!(
            requested
                .lock()
                .unwrap()
                .iter()
                .any(|arg| arg == "app-server")
        );
        let wire = fixture.wire();
        let request = wire_frames(&wire)
            .find(|frame| frame["method"] == "thread/start")
            .unwrap();
        let expected = if wrapped {
            "danger-full-access"
        } else {
            "workspace-write"
        };
        assert_eq!(request["params"]["sandbox"], expected);
        assert_eq!(
            *fixture.output.delivery_at_terminal.lock().unwrap(),
            vec![1]
        );
    }
}

#[tokio::test]
async fn child_receives_only_intentionally_selected_parent_variables() {
    let fixture = Fixture::with_launch(
        COMPLETED,
        None,
        FixtureLaunch {
            parent_env: Some(
                [
                    ("PATH".into(), "/usr/bin:/bin".into()),
                    ("HOME".into(), "/fixture-home".into()),
                    ("CODEX_HOME".into(), "/fixture-codex-home".into()),
                    ("FIXTURE_PARENT_ONLY".into(), "present".into()),
                    ("GOBBY_AGENT_API_TOKEN".into(), "fixture-agent-token".into()),
                ]
                .into_iter()
                .collect(),
            ),
            ..FixtureLaunch::default()
        },
    );
    finished(fixture.turn()).await;
    let wire = fixture.wire();
    assert!(wire.lines().any(|line| line == "fixture-env PATH"));
    assert!(wire.lines().any(|line| line == "fixture-env HOME"));
    assert!(wire.lines().any(|line| line == "fixture-env CODEX_HOME"));
    assert!(
        !wire
            .lines()
            .any(|line| line == "fixture-env FIXTURE_PARENT_ONLY")
    );
    assert!(
        !wire
            .lines()
            .any(|line| line == "fixture-env GOBBY_AGENT_API_TOKEN")
    );
}

#[path = "preparation_tests.rs"]
mod preparation_tests;
