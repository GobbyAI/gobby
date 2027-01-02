use std::collections::BTreeMap;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// Codex's hook event names, trust labels and per-event matcher participation.
pub const CODEX_EVENTS: &[(&str, &str, bool)] = &[
    ("PreToolUse", "pre_tool_use", true),
    ("PermissionRequest", "permission_request", true),
    ("PostToolUse", "post_tool_use", true),
    ("PreCompact", "pre_compact", true),
    ("PostCompact", "post_compact", true),
    ("SessionStart", "session_start", true),
    ("SubagentStart", "subagent_start", true),
    ("UserPromptSubmit", "user_prompt_submit", false),
    ("SubagentStop", "subagent_stop", true),
    ("Stop", "stop", false),
    ("Interrupt", "interrupt", false),
    ("SessionEnd", "session_end", false),
];

/// Extract the native path from a well-formed Codex hook state key.
pub fn codex_trust_key_path(key: &str) -> Option<&str> {
    let mut parts = key.rsplitn(4, ':');
    let (handler, group, event, path) =
        (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    let is_index = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    if !is_index(handler)
        || !is_index(group)
        || !CODEX_EVENTS.iter().any(|&(_, label, _)| label == event)
    {
        return None;
    }
    // Codex can carry a Windows identity in a config shared with this host.
    if path.starts_with("\\\\")
        || matches!(
            path.as_bytes(),
            [b'a'..=b'z' | b'A'..=b'Z', b':', b'\\' | b'/', ..]
        )
    {
        return None;
    }
    Some(path)
}

/// Compute the trust digest of one command in Codex's normalized hook format.
pub fn codex_hook_hash(event: &str, matcher: Option<&Value>, handler: &Value) -> Option<String> {
    let command = handler.get("command")?;
    let command = match command {
        Value::String(command) => command.split_whitespace().collect::<Vec<_>>().join(" "),
        Value::Array(parts) => parts
            .iter()
            .map(|part| {
                part.as_str()
                    .map(|text| text.split_whitespace().collect::<Vec<_>>().join(" "))
            })
            .collect::<Option<Vec<_>>>()?
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" "),
        _ => return None,
    };
    if command.is_empty() {
        return None;
    }
    let timeout = match &handler["timeout"] {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_u64().and_then(|n| n.try_into().ok())),
        Value::String(text) => text.trim().parse().ok(),
        Value::Bool(flag) => Some(i64::from(*flag)),
        _ => None,
    }
    .unwrap_or(600)
    .max(1);
    let mut command = BTreeMap::from([
        ("async", json!(handler["async"].as_bool().unwrap_or(false))),
        ("command", json!(command)),
        ("timeout", json!(timeout)),
        ("type", json!("command")),
    ]);
    if let Some(message) = handler["statusMessage"].as_str() {
        command.insert("statusMessage", json!(message));
    }
    let mut identity = BTreeMap::from([("event_name", json!(event)), ("hooks", json!([command]))]);
    if let Some(matcher) = matcher {
        identity.insert("matcher", matcher.clone());
    }
    let encoded = serde_json::to_vec(&identity).ok()?;
    let digest: String = Sha256::digest(encoded)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Some(format!("sha256:{digest}"))
}
