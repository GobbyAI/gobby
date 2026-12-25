//! #27148: the door's fail-safe block for a Stop, which always blocks on failure.
//!
//! A failure after the claim answers in the source's grammar, as Python's adapter translates
//! `_hook_block_response` (hooks.py:897-912). A claim failure comes before any adapter, so it
//! keeps the neutral block (hooks.py:247).

use std::net::SocketAddr;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;

use gobby_ingress::adapter_execution::AdapterExecutionError;
#[cfg(unix)]
use serde_json::Value;
use serde_json::json;

use super::{
    HUB_MACHINE_ID, Home, PEER, ScriptedAdapter, Step, envelope, hook_post, observe_with_calls,
    scripted_door,
};

const SUFFIX: &str =
    "; blocking this critical hook for safety. Try again after the daemon recovers.";

/// FAIL at RED, where the door answers the neutral `continue: false` block. An adapter failure
/// on a Claude Stop answers Claude's block, whose `continue` stays true.
#[tokio::test]
async fn an_adapter_failure_on_a_claude_stop_answers_claudes_block() {
    let home = Home::new(Some(HUB_MACHINE_ID));
    let adapter = ScriptedAdapter::new([Step::Fail(AdapterExecutionError::Failed {
        message: "boom".into(),
    })]);
    let door = scripted_door(&home.path, Arc::clone(&adapter), json!({}));
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let body = envelope(HUB_MACHINE_ID, json!("Stop"));

    let post = hook_post("n-1767225600000-fixture-failsafe-adapter", &body, None);
    let answer = observe_with_calls(door.handle(post, peer, false).await, &adapter).await;

    let reason = format!("Gobby hook evaluation failed: boom{SUFFIX}");
    assert_eq!(
        answer,
        json!({
            "status": 200,
            "body": {"continue": true, "decision": "block", "reason": reason},
            "adapter_calls": 1,
        })
    );
}

/// CONTROL (PASS at RED and after GREEN). A claim failure on a Claude Stop runs no adapter and
/// keeps the neutral block. The marker folder is read-only, so the claim cannot be written.
#[cfg(unix)]
#[tokio::test]
async fn a_claim_failure_on_a_claude_stop_keeps_the_neutral_block() {
    let home = Home::new(Some(HUB_MACHINE_ID));
    let adapter = ScriptedAdapter::new([]);
    let door = scripted_door(&home.path, Arc::clone(&adapter), json!({}));
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let body = envelope(HUB_MACHINE_ID, json!("Stop"));
    let processed = home.path.join("hooks/inbox/processed");
    let writable = std::fs::metadata(&processed)
        .expect("the marker folder")
        .permissions();
    let mut read_only = writable.clone();
    read_only.set_mode(0o500);
    std::fs::set_permissions(&processed, read_only).expect("a read-only marker folder");

    let post = hook_post("n-1767225600000-fixture-failsafe-claim", &body, None);
    let answer = observe_with_calls(door.handle(post, peer, false).await, &adapter).await;
    std::fs::set_permissions(&processed, writable).expect("the marker folder writable again");

    assert_eq!(answer["status"], 200, "{answer}");
    assert_eq!(answer["adapter_calls"], 0, "{answer}");
    let Some(neutral) = answer["body"].as_object() else {
        panic!("an object body: {answer}");
    };
    let keys: Vec<&str> = neutral.keys().map(String::as_str).collect();
    assert_eq!(keys, ["continue", "decision", "reason"], "{answer}");
    assert_eq!(neutral["continue"], Value::Bool(false), "{answer}");
    assert_eq!(neutral["decision"], "block", "{answer}");
    let reason = neutral["reason"].as_str().unwrap_or_default();
    assert!(
        reason.starts_with("Gobby hook evaluation failed: ") && reason.ends_with(SUFFIX),
        "{answer}"
    );
}
