//! Normalization entry points used by downstream rule callers.

use gobby_core::hook_ledger::EpochScope;
use gobby_workflows::normalize::{
    ShellError, canonicalize_shell_tool_name, is_shell_tool, normalize_mcp_fields,
    normalize_notification_input, normalize_tool_display_fields, normalize_tool_fields,
};
use gobby_workflows::seams::memory::ScriptedCheckout;
use gobby_workflows::seams::{CheckoutReads, LocalCheckout};
use serde_json::{Map, Value, json};

fn object(value: Value) -> Map<String, Value> {
    value.as_object().expect("fixture object").clone()
}

#[test]
fn tool_normalization_accepts_provider_fields() -> Result<(), ShellError> {
    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::default();
    let mut reads = CheckoutReads::new(EpochScope::Local, "/", &local, &mut backend);

    let mut data = object(json!({
        "function_name": "fixture_lookup",
        "parameters": {"query": "sample"},
    }));
    normalize_tool_fields(&mut reads, &mut data, false)?;
    assert_eq!(data["tool_name"], "fixture_lookup");
    assert_eq!(data["tool_input"], json!({"query": "sample"}));

    let mut display = object(json!({
        "toolName": "shell",
        "toolArgs": {"note": "sample"},
    }));
    normalize_tool_display_fields(&mut reads, &mut display)?;
    assert_eq!(display["tool_name"], "Bash");
    assert_eq!(display["tool_input"], json!({"note": "sample"}));
    assert!(backend.is_complete());
    Ok(())
}

#[test]
fn mcp_and_notification_normalization_backfill_fields() {
    let mut tool = object(json!({"tool_name": "fixture___lookup"}));
    normalize_mcp_fields(&mut tool);
    assert_eq!(tool["tool_name"], "mcp__fixture__lookup");
    assert_eq!(tool["mcp_server"], "fixture");
    assert_eq!(tool["mcp_tool"], "lookup");

    let mut notice = object(json!({
        "notificationType": " sample ", "title": " status ", "level": "WARNING",
    }));
    normalize_notification_input(&mut notice);
    assert_eq!(notice["notification_type"], "sample");
    assert_eq!(notice["message"], "status");
    assert_eq!(notice["severity"], "warning");
}

#[test]
fn shell_aliases_and_other_names_are_distinguished() {
    for alias in ["Bash", "bash", "shell", "run_command", "exec_command"] {
        assert!(is_shell_tool(alias));
        assert_eq!(canonicalize_shell_tool_name(json!(alias)), json!("Bash"));
    }
    assert!(!is_shell_tool("fixture_lookup"));
    assert_eq!(
        canonicalize_shell_tool_name(json!("fixture_lookup")),
        json!("fixture_lookup")
    );
    assert_eq!(canonicalize_shell_tool_name(Value::Null), Value::Null);
}
