use serde_json::{Value, json};

use super::{ListingError, validate_hook_listing};

const SOURCE: &str = "/fixture/profile/hooks.json";
const MANAGED_COMMAND: &str = "/fixture/bin/ghook --cli agy --type PreToolUse";

fn listing() -> Value {
    json!({
        "conversation_id": "fixture",
        "status": "SUCCESS",
        "response": "",
        "duration_seconds": 0,
        "num_turns": 0,
        "usage": {
            "cache_read_tokens": 0,
            "input_tokens": 0,
            "output_tokens": 0,
            "thinking_tokens": 0,
            "total_tokens": 0,
        },
        "command": {
            "name": "hooks",
            "data": {"hooks": [{
                "name": "gobby",
                "source": SOURCE,
                "enabled": true,
                "actions": [{
                    "event": "PreToolUse",
                    "type": "command",
                    "command": MANAGED_COMMAND,
                    "matcher": "*",
                    "timeout_seconds": 45,
                }],
            }]},
        },
    })
}

fn verify(output: &Value) -> Result<(), ListingError> {
    validate_hook_listing(output.to_string().as_bytes(), SOURCE, MANAGED_COMMAND)
}

#[test]
fn agy_listing_accepts_only_active_managed_gate_with_no_model_turn() {
    assert_eq!(verify(&listing()), Ok(()));
}

#[test]
fn agy_listing_refuses_absent_disabled_or_untrusted_managed_gate() {
    for (pointer, value) in [
        ("/command/data/hooks", json!([])),
        ("/command/data/hooks/0/enabled", json!(false)),
        (
            "/command/data/hooks/0/source",
            json!("/fixture/foreign/hooks.json"),
        ),
        (
            "/command/data/hooks/0/actions/0/command",
            json!("/fixture/foreign/ghook --cli agy --type PreToolUse"),
        ),
        (
            "/command/data/hooks/0/actions/0/matcher",
            json!("SpecificTool"),
        ),
        (
            "/command/data/hooks/0/actions/0/event",
            json!("PostToolUse"),
        ),
    ] {
        let mut output = listing();
        *output.pointer_mut(pointer).expect("fixture listing field") = value;
        assert_eq!(
            verify(&output),
            Err(ListingError::ManagedGateMissing),
            "{pointer}"
        );
    }
}

#[test]
fn agy_listing_refuses_non_success_non_hook_command_or_model_usage() {
    for (pointer, value) in [
        ("/status", json!("ERROR")),
        ("/command/name", json!("other")),
        ("/num_turns", json!(1)),
        ("/usage/input_tokens", json!(1)),
        ("/usage/output_tokens", json!(1)),
        ("/usage/cache_read_tokens", json!(1)),
        ("/usage/thinking_tokens", json!(1)),
        ("/usage/total_tokens", json!(1)),
    ] {
        let mut output = listing();
        *output.pointer_mut(pointer).expect("fixture listing field") = value;
        assert_eq!(
            verify(&output),
            Err(ListingError::InvalidResponse),
            "{pointer}"
        );
    }
}

#[test]
fn agy_listing_refuses_missing_unknown_duplicate_and_malformed_fields() {
    let mut unknown = listing();
    unknown["command"]["data"]["other"] = json!(true);
    let mut missing = listing();
    missing
        .as_object_mut()
        .expect("fixture object")
        .remove("status");
    let duplicate = format!(r#"{{"status":"SUCCESS",{}"#, &listing().to_string()[1..]);
    let mut oversized = listing().to_string().into_bytes();
    oversized.resize(1024 * 1024 + 1, b' ');
    for bytes in [
        unknown.to_string().into_bytes(),
        missing.to_string().into_bytes(),
        duplicate.into_bytes(),
        b"{".to_vec(),
        vec![0xff],
        oversized,
    ] {
        assert_eq!(
            validate_hook_listing(&bytes, SOURCE, MANAGED_COMMAND),
            Err(ListingError::InvalidResponse)
        );
    }
}

#[cfg(target_os = "macos")]
#[path = "tests/process.rs"]
mod process;
