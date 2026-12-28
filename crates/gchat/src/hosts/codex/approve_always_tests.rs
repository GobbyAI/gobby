use super::*;

fn response(wire: &str, id: u64) -> Value {
    wire.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|value| value["id"] == id && value.get("result").is_some())
        .expect("expected the provider reply")
}

#[tokio::test]
async fn approve_always_persists_in_gobby_and_never_grants_codex_session_authority() {
    for persistence_succeeds in [true, false] {
        let first = r#"approval 70 'item/commandExecution/requestApproval' '{"threadId":"thread-a","turnId":"turn-a","itemId":"always-first","startedAtMs":0,"command":"date"}'"#;
        let second = r#"approval 71 'item/commandExecution/requestApproval' '{"threadId":"thread-a","turnId":"turn-a","itemId":"always-second","startedAtMs":0,"command":"date"}'"#;
        let completion = r#"event 'turn/completed' '{"threadId":"thread-a","turn":{"id":"turn-a","status":"completed"}}'"#;
        let script = if persistence_succeeds {
            format!("{first}\n{second}\n{completion}")
        } else {
            format!("{first}\n{completion}")
        };
        let fixture = Fixture::new(&script, None);
        *fixture.output.ports.mode.lock().unwrap() = ChatMode::Normal;
        if persistence_succeeds {
            *fixture.output.ports.stored_approval_keys.lock().unwrap() = Some(Vec::new());
        }

        let turn = fixture.turn();
        tokio::pin!(turn);
        let target = target();
        let pending = tokio::time::timeout(LIMIT, async {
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
        });
        let id = tokio::select! {
            result = &mut turn => panic!("turn ended before Approve Always was pending: {result:?}"),
            id = pending => id.expect("Approve Always must be available"),
        };
        DecisionHost::resolve(
            &*fixture.hosts,
            &Caller::BreakGlass,
            DecisionRequest {
                connection_id: WsConnectionId::new(1),
                project_id: PROJECT,
                session_id: SESSION,
                conversation_id: Some(ID),
                decision: ChatDecision::Tool {
                    tool_call_id: &id,
                    decision: ToolDecision::ApproveAlways,
                },
            },
        )
        .await
        .unwrap();
        assert_eq!(
            tokio::time::timeout(LIMIT, turn).await.unwrap(),
            CallerTurnEnd::Finished
        );
        assert_eq!(*fixture.output.ports.persisted_approvals.lock().unwrap(), 1);
        let wire = fixture.wire();
        let calls = fixture.output.ports.tool_calls.lock().unwrap();
        assert_eq!(calls[0]["tool_use_id"], "always-first");
        if persistence_succeeds {
            let saved = fixture.output.ports.stored_approval_keys.lock().unwrap();
            assert_eq!(saved.as_deref(), Some(&[String::from("tool:Bash")][..]));
            assert_eq!(response(&wire, 70)["result"], json!({"decision":"accept"}));
            assert_eq!(response(&wire, 71)["result"], json!({"decision":"accept"}));
            assert_eq!(calls.len(), 2);
            assert_eq!(calls[1]["tool_use_id"], "always-second");
        } else {
            assert_eq!(response(&wire, 70)["result"], json!({"decision":"decline"}));
            assert_eq!(calls.len(), 1);
        }
    }
}
