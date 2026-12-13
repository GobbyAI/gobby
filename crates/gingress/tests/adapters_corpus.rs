#[path = "adapters_corpus/claude.rs"]
mod claude;
#[path = "adapters_corpus/codex.rs"]
mod codex;
#[path = "adapters_corpus/support.rs"]
mod support;

use gobby_core::hook_ledger::EpochScope;
use gobby_core::json::Json;
use gobby_workflows::definitions::PermissionDecision;
use gobby_workflows::event::{
    HookDecision, HookEvent, HookEventType, HookLifecycle, HookResponse, ProtocolCursor,
    SessionSource, TurnDisposition, WaitKind, WaitResolution,
};
use serde_json::json;

use support::{event_expect_json, response_from_row, rows};

#[test]
fn adapter_loader_keeps_every_row() {
    for (file, count) in [
        ("agy.json", 14),
        ("claude.json", 68),
        ("codex.json", 30),
        ("droid.json", 19),
        ("git.json", 2),
        ("grok.json", 35),
        ("node_origin.json", 6),
        ("refusals.json", 2),
    ] {
        let cases = rows(file);
        assert_eq!(cases.len(), count, "{file}");
        for row in cases {
            assert_eq!(row.raw["id"].as_str(), Some(row.id.as_str()), "{file}");
            assert_eq!(row.raw["kind"].as_str(), Some(row.kind.as_str()), "{file}");
            assert_eq!(
                row.hook_type.as_deref(),
                row.raw["hook_type"].as_str(),
                "{}",
                row.id
            );
            assert_eq!(row.payload.as_ref(), row.raw.get("payload"), "{}", row.id);
            assert_eq!(row.response.as_ref(), row.raw.get("response"), "{}", row.id);
            assert_eq!(row.expect, row.raw["expect"], "{}", row.id);
            match row.kind.as_str() {
                "inbound" => {
                    assert!(
                        row.hook_type.is_some() && row.payload.is_some(),
                        "{}",
                        row.id
                    );
                    assert!(row.expect["event"].is_object(), "{}", row.id);
                }
                "outbound" => {
                    assert!(
                        row.hook_type.is_some() && row.response.is_some(),
                        "{}",
                        row.id
                    );
                    assert!(
                        row.expect["output"].is_object() || row.expect["output"].is_string(),
                        "{}",
                        row.id
                    );
                    let _ = response_from_row(&row.raw);
                }
                "git_verdict" => assert!(row.raw["verdict"].is_string(), "{}", row.id),
                "node_origin" => {
                    assert!(row.raw["branch"].is_string(), "{}", row.id);
                    assert!(row.raw["file_present"].is_boolean(), "{}", row.id);
                }
                "route_refusal" => {}
                kind => panic!("unexpected case kind {kind:?} in {file}"),
            }
        }
    }

    let deny = rows("claude.json")
        .into_iter()
        .find(|row| row.id == "claude-out-pre-tool-use-deny")
        .expect("recorded Claude denial");
    assert_eq!(
        response_from_row(&deny.raw),
        HookResponse {
            decision: HookDecision::Deny,
            permission_decision: Some(PermissionDecision::Deny),
            reason: Some("Recursive removal is not allowed here.".into()),
            system_message: Some("Gobby blocked a recursive removal.".into()),
            ..HookResponse::default()
        },
    );

    let git_cases = rows("git.json");
    assert_eq!(git_cases[0].raw["verdict"], "allow");
    assert_eq!(git_cases[1].raw["verdict"], "block");
    assert_eq!(
        git_cases[1].raw["reason"],
        "Commits to main need a linked task."
    );
    assert_eq!(
        response_from_row(&git_cases[0].raw),
        HookResponse::default()
    );
    assert_eq!(
        response_from_row(&git_cases[1].raw),
        HookResponse {
            decision: HookDecision::Block,
            reason: Some("Commits to main need a linked task.".into()),
            ..HookResponse::default()
        },
    );
    let node = rows("node_origin.json")
        .into_iter()
        .find(|row| row.id == "claude-node-spill-pointer")
        .expect("recorded node spill");
    assert_eq!(node.raw["branch"], "spill_reader_skip");
    assert_eq!(node.raw["file_present"], false);

    let hub = "7a1e2b3c-4d5e-4f60-8172-839405162738";
    let node = "0f1e2d3c-4b5a-4968-8776-655443322110";
    assert!(matches!(
        EpochScope::admit(Some(node), Some(node), Ok(hub)),
        Ok(EpochScope::Remote(_))
    ));
    let event = HookEvent {
        event_type: HookEventType::SessionStart,
        session_id: hub.into(),
        source: SessionSource::Claude,
        timestamp: time::OffsetDateTime::UNIX_EPOCH,
        data: json!({
            "items": ["/srv/run/7a1e2b3c-4d5e-4f60-8172-839405162738.jsonl", "/tmp/tool.log",
                      "C:\\Users\\fixture\\tool.log", "2026-11-19T12:00:00.25+00:00", "2026-11-19 12:00:00+0000", "2026-11-19T12:00:00+0000",
                      "0011223344556677"],
            "nested": {"latency_ms": 3, "keep": true},
        })
        .as_object()
        .unwrap()
        .clone(),
        machine_id: Some(node.into()),
        cwd: Some("/srv/app".into()),
        user_id: Some("operator".into()),
        project_id: None,
        task_id: Some("task".into()),
        workflow_id: None,
        metadata: json!({"updated_at": "anything", "status": "ready"})
            .as_object()
            .unwrap()
            .clone(),
        lifecycle: HookLifecycle {
            turn_disposition: TurnDisposition::Unknown,
            wait_kind: None::<WaitKind>,
            wait_token: Some("wait".into()),
            wait_resolution: None::<WaitResolution>,
            provider_turn_key: Some("turn".into()),
            request_id: Some("request".into()),
            protocol_cursor: Some(ProtocolCursor::try_from(&Json::Bool(false)).unwrap()),
        },
    };
    assert_eq!(
        event_expect_json(&event),
        json!({
            "event": {
                "event_type": "session_start",
                "session_id": "<uuid>",
                "source": "claude",
                "timestamp": "<volatile>",
                "data": {
                    "items": ["/srv/run/<uuid>.jsonl", "<path>", "<path>", "<timestamp>", "<timestamp>", "<timestamp>", "<token>"],
                    "nested": {"latency_ms": "<volatile>", "keep": true},
                },
                "machine_id": "<uuid>",
                "cwd": "/srv/app",
                "user_id": "operator",
                "project_id": null,
                "task_id": "task",
                "workflow_id": null,
                "metadata": {"updated_at": "<volatile>", "status": "ready"},
                "turn_disposition": "unknown",
                "wait_kind": null,
                "wait_token": "wait",
                "wait_resolution": null,
                "provider_turn_key": "turn",
                "request_id": "request",
                "protocol_cursor": false,
            },
        }),
    );
}

#[path = "adapters_corpus/git.rs"]
mod git;

#[path = "adapters_corpus/grok.rs"]
mod grok;

#[path = "adapters_corpus/droid.rs"]
mod droid;

#[path = "adapters_corpus/agy.rs"]
mod agy;
