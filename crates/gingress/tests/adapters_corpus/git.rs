use gobby_ingress::adapters::{Adapter, AdapterKind, git::GitAdapter};
use gobby_ingress::envelope::AdapterDelivery;
use gobby_workflows::definitions::PermissionDecision;
use gobby_workflows::event::{HookDecision, HookEvent, HookResponse};
use serde_json::{Value, json};

use super::support::{event_expect_json, response_from_row, rows};

fn delivery(input_data: Value, platform_session_id: Option<&str>) -> AdapterDelivery<'static> {
    AdapterDelivery {
        source: "git",
        hook_type: "PreToolUse",
        key: None,
        platform_session_id: platform_session_id.map(str::to_owned),
        enqueued_at: None,
        input_data,
    }
}

fn git_event(input_data: Value, platform_session_id: Option<&str>) -> HookEvent {
    GitAdapter
        .translate_to_hook_event(&delivery(input_data, platform_session_id))
        .unwrap()
        .expect("Git guard input becomes a BEFORE_TOOL event")
}

#[test]
fn git_cases_replay_equal() {
    let cases = rows("git.json");
    assert_eq!(cases.len(), 2);
    for row in cases {
        let delivery = delivery(row.payload.expect("recorded Git payload"), None);
        let event = GitAdapter.translate_to_hook_event(&delivery).unwrap();
        let output = GitAdapter
            .translate_from_hook_response(response_from_row(&row.raw))
            .unwrap();
        assert_eq!(
            (event.as_ref().map(event_expect_json), Value::Object(output)),
            (
                Some(json!({"event": row.expect["event"]})),
                row.expect["output"].clone()
            ),
            "{}",
            row.id
        );
    }
}

#[test]
fn git_preserves_staged_paths_and_session_precedence() {
    assert_eq!(GitAdapter.kind(), AdapterKind::Git);
    let event = git_event(
        json!({
            "session_id": "external-session",
            "staged_paths": ["src/b.py", 7, "docs/a.md", "src/b.py"],
            "integration_branch": "0.9.0",
            "cwd": "/repo",
            "machine_id": "machine-1"
        }),
        Some("platform-session"),
    );
    let projected = event_expect_json(&event);
    let fields = &projected["event"];
    assert_eq!(fields["event_type"], "before_tool");
    assert_eq!(fields["source"], "git");
    assert_eq!(fields["session_id"], "platform-session");
    assert_eq!(fields["machine_id"], "machine-1");
    assert_eq!(fields["cwd"], "/repo");
    assert_eq!(
        fields["metadata"],
        json!({"_platform_session_id": "platform-session"})
    );
    assert_eq!(
        fields["data"],
        json!({
            "tool_name": "Bash",
            "tool_input": {"command": "git commit"},
            "staged_paths": ["src/b.py", "docs/a.md", "src/b.py"],
            "integration_branch": "0.9.0",
            "cwd": "/repo"
        })
    );

    let event = git_event(
        json!({
            "session_id": "external-session",
            "staged_paths": "src/a.py",
            "integration_branch": "",
            "cwd": 7,
            "machine_id": true,
            "tool_input": {"command": "git commit --amend"}
        }),
        None,
    );
    let projected = event_expect_json(&event);
    let fields = &projected["event"];
    assert_eq!(fields["session_id"], "external-session");
    assert_eq!(fields["metadata"], json!({}));
    assert_eq!(fields["machine_id"], Value::Null);
    assert_eq!(fields["cwd"], Value::Null);
    assert_eq!(
        fields["data"],
        json!({
            "tool_name": "Bash",
            "tool_input": {"command": "git commit --amend"},
            "staged_paths": [],
            "integration_branch": null,
            "cwd": null
        })
    );

    let event = git_event(json!({"session_id": 7, "tool_input": "bad"}), None);
    let projected = event_expect_json(&event);
    assert_eq!(projected["event"]["session_id"], "");
    assert_eq!(
        projected["event"]["data"]["tool_input"],
        json!({"command": "git commit"})
    );
}

#[test]
fn git_only_explicit_allow_passes() {
    let allowed = HookResponse {
        decision: HookDecision::Allow,
        ..HookResponse::default()
    };
    assert_eq!(
        Value::Object(GitAdapter.translate_from_hook_response(allowed).unwrap()),
        json!({"decision": "allow"})
    );

    let fallback = "Gobby refused this integration-branch update.";
    let sentinel = "Blocked by hook (ghook fallback — no reason forwarded; file a bug)";
    for (decision, permission_decision, reason, expected_reason) in [
        (
            HookDecision::Allow,
            Some(PermissionDecision::Deny),
            None,
            fallback,
        ),
        (
            HookDecision::Block,
            None,
            Some("  Code lands through the task gate.  "),
            "Code lands through the task gate.",
        ),
        (HookDecision::Block, None, None, sentinel),
        (HookDecision::Block, None, Some(" \t"), sentinel),
        (HookDecision::Deny, None, Some(""), sentinel),
        (HookDecision::Deny, None, Some(" \t"), sentinel),
        (HookDecision::Ask, None, None, fallback),
        (HookDecision::Modify, None, Some(" \t"), fallback),
        (
            HookDecision::Ask,
            None,
            Some("  Review is required.  "),
            "Review is required.",
        ),
    ] {
        let response = HookResponse {
            decision,
            permission_decision,
            reason: reason.map(str::to_owned),
            ..HookResponse::default()
        };
        assert_eq!(
            Value::Object(GitAdapter.translate_from_hook_response(response).unwrap()),
            json!({"decision": "block", "reason": expected_reason}),
            "{decision:?} with reason {reason:?}"
        );
    }
}
