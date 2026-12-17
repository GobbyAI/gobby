use std::sync::Mutex;

use serde_json::json;

use super::*;

const SESSION: Uuid = Uuid::from_u128(9400);
const WEB: Session = Session {
    id: SESSION,
    web_chat: true,
};
const TERMINAL: Session = Session {
    id: SESSION,
    web_chat: false,
};

#[derive(Default)]
struct Fake {
    calls: Mutex<Vec<Value>>,
    auto: bool,
    pending: usize,
    answer: Value,
    interaction_failed: bool,
    terminal_failed: bool,
}

impl Fake {
    fn record(&self, session: Uuid, call: Value) {
        assert_eq!(session, SESSION);
        self.calls.lock().unwrap().push(call);
    }

    fn calls(&self) -> Value {
        json!(*self.calls.lock().unwrap())
    }
}

impl Host for Fake {
    fn auto_approve<'a>(
        &'a self,
        session: Uuid,
        tool: &'a str,
        arguments: &'a Map<String, Value>,
    ) -> BoxFut<'a, anyhow::Result<bool>> {
        Box::pin(async move {
            self.record(session, json!(["auto", tool, arguments]));
            Ok(self.auto)
        })
    }

    fn pending_count(&self, session: Uuid) -> BoxFut<'_, anyhow::Result<usize>> {
        Box::pin(async move {
            self.record(session, json!(["count"]));
            Ok(self.pending)
        })
    }

    fn resolve<'a>(
        &'a self,
        session: Uuid,
        source: &'a str,
        interaction: Interaction<'a>,
    ) -> BoxFut<'a, anyhow::Result<Value>> {
        Box::pin(async move {
            let call = match interaction {
                Interaction::Tool { name, arguments } => json!(["tool", source, name, arguments]),
                Interaction::Question { question } => json!(["question", source, question]),
            };
            self.record(session, call);
            anyhow::ensure!(!self.interaction_failed, "interaction unavailable");
            Ok(self.answer.clone())
        })
    }

    fn remember_approval<'a>(
        &'a self,
        session: Uuid,
        tool: &'a str,
        arguments: &'a Map<String, Value>,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        Box::pin(async move {
            self.record(session, json!(["remember", tool, arguments]));
            Ok(())
        })
    }

    fn terminal_question<'a>(
        &'a self,
        session: Uuid,
        hook: Hook,
        call_id: &'a str,
        arguments: &'a Map<String, Value>,
    ) -> BoxFut<'a, anyhow::Result<Option<Value>>> {
        Box::pin(async move {
            let action = if hook == Hook::AfterTool {
                "answer"
            } else {
                "ask"
            };
            self.record(session, json!([action, call_id, arguments]));
            anyhow::ensure!(!self.terminal_failed, "terminal unavailable");
            Ok(Some(self.answer.clone()))
        })
    }
}

fn delivery(hook: Hook, input: &Value) -> Delivery<'_> {
    Delivery {
        scope: EpochScope::Local,
        session: Some(WEB),
        hook,
        source: "claude",
        input,
        adapter_denied: false,
    }
}

#[tokio::test]
async fn hold_open_requires_proven_local_session_and_preserves_denials() {
    let host = Fake {
        auto: true,
        ..Fake::default()
    };
    let input = json!({"tool_name": "Read"});
    for event in [
        Delivery {
            session: None,
            ..delivery(Hook::BeforeTool, &input)
        },
        Delivery {
            adapter_denied: true,
            ..delivery(Hook::BeforeTool, &input)
        },
        Delivery {
            session: Some(TERMINAL),
            ..delivery(Hook::BeforeTool, &input)
        },
    ] {
        assert_eq!(apply(&host, event).await.unwrap(), None);
    }
    let remote = EpochScope::Remote(Uuid::from_u128(9401));
    for hook in [Hook::BeforeTool, Hook::AskUser] {
        let event = Delivery {
            scope: remote,
            ..delivery(hook, &input)
        };
        assert!(apply(&host, event).await.is_err());
        let denied = Delivery {
            scope: remote,
            adapter_denied: true,
            ..delivery(hook, &input)
        };
        assert_eq!(apply(&host, denied).await.unwrap(), None);
    }
    assert_eq!(host.calls(), json!([]));
    assert_eq!(
        apply(&host, delivery(Hook::BeforeTool, &input))
            .await
            .unwrap(),
        Some(json!({"decision": "approve"}))
    );
    assert_eq!(host.calls(), json!([["auto", "Read", {}]]));
}

#[tokio::test]
async fn hold_open_caps_pending_tools_and_defaults_to_deny() {
    let input = json!({"tool_name": "Edit", "arguments": false});
    let capped = Fake {
        pending: 3,
        ..Fake::default()
    };
    assert_eq!(
        apply(&capped, delivery(Hook::BeforeTool, &input))
            .await
            .unwrap(),
        Some(json!({"decision": "deny", "reason": "too_many_pending"}))
    );
    assert_eq!(capped.calls(), json!([["auto", "Edit", {}], ["count"]]));

    let timed_out = Fake {
        pending: 2,
        ..Fake::default()
    };
    assert_eq!(
        apply(&timed_out, delivery(Hook::BeforeTool, &input))
            .await
            .unwrap(),
        Some(json!({"decision": "deny"}))
    );
    assert_eq!(
        timed_out.calls(),
        json!([
            ["auto", "Edit", {}],
            ["count"],
            ["tool", "claude", "Edit", {}]
        ])
    );
}

#[tokio::test]
async fn hold_open_remembers_only_approve_always() {
    let input = json!({"tool_name": "Edit", "arguments": {"file_path": "notes.md"}});
    for decision in ["approve_always", "approve", "deny"] {
        let host = Fake {
            answer: json!({"decision": decision}),
            ..Fake::default()
        };
        let expected = if decision == "deny" {
            "deny"
        } else {
            "approve"
        };
        assert_eq!(
            apply(&host, delivery(Hook::BeforeTool, &input))
                .await
                .unwrap(),
            Some(json!({"decision": expected}))
        );
        let mut calls = vec![
            json!(["auto", "Edit", {"file_path": "notes.md"}]),
            json!(["count"]),
            json!(["tool", "claude", "Edit", {"file_path": "notes.md"}]),
        ];
        if decision == "approve_always" {
            calls.push(json!(["remember", "Edit", {"file_path": "notes.md"}]));
        }
        assert_eq!(host.calls(), json!(calls));
    }
}

#[tokio::test]
async fn hold_open_returns_browser_question_answers_as_context() {
    let input = json!({"question": "Which item?"});
    for (answer, expected) in [
        (
            json!({"response": {"answers": {"item": "first"}}}),
            json!({"item": "first"}),
        ),
        (json!({"decision": "deny"}), json!({})),
    ] {
        let host = Fake {
            pending: 3,
            answer,
            ..Fake::default()
        };
        assert_eq!(
            apply(&host, delivery(Hook::AskUser, &input)).await.unwrap(),
            Some(json!({"additionalContext": expected}))
        );
        assert_eq!(host.calls(), json!([["question", "claude", "Which item?"]]));
    }
}

fn terminal(hook: Hook, input: &Value) -> Delivery<'_> {
    Delivery {
        session: Some(TERMINAL),
        ..delivery(hook, input)
    }
}

#[tokio::test]
async fn hold_open_routes_only_eligible_terminal_questions() {
    let input = json!({
        "tool_name": "AskUserQuestion",
        "tool_use_id": "tool-id",
        "tool_input": {"questions": ["question"]},
        "arguments": {"ignored": true}
    });
    let unrelated = json!({"tool_name": "Read"});
    let invalid = json!({"tool_name": "AskUserQuestion", "tool_input": [], "arguments": {}});
    let host = Fake {
        answer: json!({"decision": "approve"}),
        ..Fake::default()
    };
    for event in [
        terminal(Hook::Permission, &unrelated),
        terminal(Hook::Permission, &invalid),
        Delivery {
            source: "codex",
            ..terminal(Hook::Permission, &input)
        },
        Delivery {
            adapter_denied: true,
            ..terminal(Hook::Permission, &input)
        },
        delivery(Hook::Permission, &input),
    ] {
        assert_eq!(apply(&host, event).await.unwrap(), None);
    }
    assert_eq!(host.calls(), json!([]));
    assert_eq!(
        apply(&host, terminal(Hook::Permission, &input))
            .await
            .unwrap(),
        Some(json!({"decision": "approve"}))
    );
    let completed = Delivery {
        adapter_denied: true,
        ..terminal(Hook::AfterTool, &input)
    };
    assert_eq!(apply(&host, completed).await.unwrap(), None);
    assert_eq!(
        host.calls(),
        json!([
            ["ask", "tool-id", {"questions": ["question"]}],
            ["answer", "tool-id", {"questions": ["question"]}]
        ])
    );
}

#[tokio::test]
async fn hold_open_returns_hold_errors_and_ignores_settlement_errors() {
    let host = Fake {
        interaction_failed: true,
        terminal_failed: true,
        ..Fake::default()
    };
    let input = json!({"tool_name": "AskUserQuestion", "arguments": {}});
    assert!(
        apply(&host, delivery(Hook::BeforeTool, &input))
            .await
            .is_err()
    );
    assert!(
        apply(&host, terminal(Hook::Permission, &input))
            .await
            .is_err()
    );
    assert_eq!(
        apply(&host, terminal(Hook::AfterTool, &input))
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        host.calls(),
        json!([
            ["auto", "AskUserQuestion", {}],
            ["count"],
            ["tool", "claude", "AskUserQuestion", {}],
            ["ask", "", {}],
            ["answer", "", {}]
        ])
    );
}
