use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use gobby_core::acp::{AgyReceipts, PreToolCallback, PreToolDecision};
use serde_json::{Value, json};

use crate::acp::{agy_scoped_permission_request, scoped_permission_dialogue_for};

fn hook_receipt(conversation: &str, call_id: &str, args: Value) -> Value {
    json!({
        "hookEventName": "PreToolUse",
        "rootConversationId": "session-1",
        "conversationId": conversation,
        "toolCall": {"id": call_id, "name": "run_command", "args": args},
    })
}

fn permission(call_id: &str, args: Value) -> Value {
    agy_scoped_permission_request(call_id, "run_command", args)
}

fn counted_policy() -> (PreToolCallback, Arc<AtomicUsize>) {
    let count = Arc::new(AtomicUsize::new(0));
    let policy_count = Arc::clone(&count);
    let callback: PreToolCallback = Arc::new(move |_| {
        policy_count.fetch_add(1, Ordering::Relaxed);
        Box::pin(async {
            Ok(Some(PreToolDecision::Allow {
                private_payload: None,
            }))
        })
    });
    (callback, count)
}

#[tokio::test]
async fn agy_missing_duplicate_and_different_receipts_never_reach_policy() {
    let receipts = Arc::new(AgyReceipts::default());
    let _turn = receipts
        .begin_turn("session-1")
        .expect("trusted test session");
    let (policy, evaluated) = counted_policy();
    let original = json!({"CommandLine": "printf fixture"});
    let changed = json!({"CommandLine": "printf different"});
    let duplicate = hook_receipt("session-1", "duplicate", original.clone());
    assert!(receipts.register(&duplicate));
    assert!(!receipts.register(&duplicate));
    assert!(receipts.register(&hook_receipt("session-1", "different", original.clone())));

    let outcomes = scoped_permission_dialogue_for(
        "agy",
        vec![
            permission("missing", original.clone()),
            permission("duplicate", original),
            permission("different", changed),
        ],
        receipts.permission_callback(policy),
    )
    .await;
    assert_eq!(evaluated.load(Ordering::Relaxed), 0);
    assert_eq!(outcomes.len(), 3);
    assert!(outcomes.iter().all(|reply| reply["optionId"] != "allow"));
}

#[tokio::test]
async fn agy_child_tool_receipt_binds_conversation_and_call_id_and_is_consumed_once() {
    let receipts = Arc::new(AgyReceipts::default());
    let _turn = receipts
        .begin_turn("session-1")
        .expect("trusted test session");
    let args = json!({"CommandLine": "touch fixture-marker"});
    let mut receipt = hook_receipt("child-session", "call_shell", args.clone());
    receipt["rootConversationId"] = json!("another-session");
    assert!(!receipts.register(&receipt));
    receipt
        .as_object_mut()
        .unwrap()
        .remove("rootConversationId");
    assert!(receipts.register(&receipt));
    let (policy, evaluated) = counted_policy();
    let outcomes = scoped_permission_dialogue_for(
        "agy",
        vec![
            permission("other-child:call_shell", args.clone()),
            permission("child-session:call_shell", args.clone()),
            permission("child-session:call_shell", args),
        ],
        receipts.permission_callback(policy),
    )
    .await;
    assert_eq!(evaluated.load(Ordering::Relaxed), 1);
    assert_eq!(outcomes.len(), 3);
    assert_ne!(outcomes[0]["optionId"], "allow");
    assert_eq!(
        outcomes[1],
        json!({"outcome": "selected", "optionId": "allow"})
    );
    assert_ne!(outcomes[2]["optionId"], "allow");
}
