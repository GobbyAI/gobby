//! Provider-facing decisions must reach the caller while it is waiting.

use crate::action::HookAction;
use serde_json::{Value, json};

pub(crate) const LIVE_ID_HEADER: &str = "X-Gobby-Live-Decision-Id";
pub(crate) const VERDICT_HEADER: &str = "X-Gobby-Hook-Verdict";

#[derive(Clone, Copy)]
pub(crate) enum DecisionHook {
    Tool,
    Permission,
}

impl DecisionHook {
    pub(crate) fn for_hook(source: &str, hook_type: &str) -> Option<Self> {
        match (source, hook_type) {
            ("claude" | "codex" | "grok" | "agy" | "droid", "PreToolUse")
            | ("claude", "pre-tool-use")
            | ("grok" | "agy", "pre_tool_use") => Some(Self::Tool),
            ("claude" | "codex", "PermissionRequest") | ("claude", "permission-request") => {
                Some(Self::Permission)
            }
            _ => None,
        }
    }

    pub(crate) fn accepts(self, source: &str, body: &str) -> bool {
        let Ok(Value::Object(fields)) = serde_json::from_str(body) else {
            return false;
        };
        if source == "agy" {
            return fields.iter().all(|(key, value)| match key.as_str() {
                "reason" => value.is_string(),
                "overwrite" => value.is_object(),
                "decision" => matches!(
                    value.as_str(),
                    Some("allow" | "deny" | "deny_unless_prior_grant")
                ),
                _ => false,
            });
        }
        let native_deny = fields
            .get("hookSpecificOutput")
            .and_then(|output| output.get("permissionDecision"))
            .and_then(Value::as_str)
            == Some("deny");
        if source == "grok"
            && native_deny
            && !matches!(
                fields.get("decision").and_then(Value::as_str),
                Some("deny" | "block")
            )
        {
            return false;
        }
        !fields.is_empty()
            && fields.iter().all(|(key, value)| match key.as_str() {
                "continue" | "suppressOutput" => value.is_boolean(),
                "reason" | "stopReason" | "systemMessage" => value.is_string(),
                "decision" if source == "grok" => matches!(value.as_str(), Some("block" | "deny")),
                "decision" if source == "codex" => value.as_str() == Some("block") && native_deny,
                "hookSpecificOutput" => self.accepts_hook_output(source, value),
                _ => false,
            })
    }

    fn accepts_hook_output(self, source: &str, value: &Value) -> bool {
        let Some(output) = value.as_object() else {
            return false;
        };
        let event = match (self, source) {
            (Self::Permission, _) => "PermissionRequest",
            (Self::Tool, "grok") => "pre_tool_use",
            (Self::Tool, _) => "PreToolUse",
        };
        output.get("hookEventName").and_then(Value::as_str) == Some(event)
            && output.iter().all(|(key, value)| match key.as_str() {
                "hookEventName" | "additionalContext" => value.is_string(),
                "permissionDecisionReason" if matches!(self, Self::Tool) => value.is_string(),
                "permissionDecision" if matches!(self, Self::Tool) => {
                    matches!(value.as_str(), Some("allow" | "deny" | "ask"))
                }
                "updatedInput" if matches!(self, Self::Tool) => {
                    value.is_object()
                        && (source != "codex"
                            || output.get("permissionDecision").and_then(Value::as_str)
                                == Some("allow"))
                }
                "decision" if matches!(self, Self::Permission) => {
                    matches!(
                        value.get("behavior").and_then(Value::as_str),
                        Some("allow" | "deny")
                    ) && value.as_object().is_some_and(|decision| {
                        decision.iter().all(|(field, item)| match field.as_str() {
                            "behavior" | "message" => item.is_string(),
                            "updatedInput" => item.is_object(),
                            "updatedPermissions" => item.is_array(),
                            "interrupt" => item.is_boolean(),
                            _ => false,
                        })
                    })
                }
                _ => false,
            })
    }

    pub(crate) fn on_timeout(self, source: &str, spawned: bool) -> HookAction {
        if spawned {
            return self.deny(source, "hook timed out");
        }
        let warning = "Gobby timed out before checking this call. Continuing with the host's normal permissions.";
        Self::warn_and_continue(source, warning)
    }

    pub(crate) fn on_connect_failure(self, source: &str, fail_closed: bool) -> HookAction {
        if fail_closed {
            return self.deny(source, "daemon unreachable");
        }
        Self::warn_and_continue(
            source,
            "Gobby could not reach the daemon to check this call. Continuing with the host's normal permissions.",
        )
    }

    fn warn_and_continue(source: &str, warning: &str) -> HookAction {
        let response = match source {
            "agy" => json!({"reason": warning}),
            "grok" => json!({"hookSpecificOutput": {
                "hookEventName": "pre_tool_use", "additionalContext": warning
            }}),
            _ => json!({"systemMessage": warning}),
        };
        HookAction {
            exit_code: 0,
            stdout_json: Some(response.to_string()),
            stderr_message: (source == "agy").then(|| warning.to_owned()),
        }
    }

    pub(crate) fn deny(self, source: &str, detail: &str) -> HookAction {
        let reason = format!(
            "Gobby could not authorize the call ({detail}). The tool did not run. Retry the call."
        );
        let response = match (self, source) {
            (Self::Permission, _) => json!({"hookSpecificOutput": {
                "hookEventName": "PermissionRequest", "decision": {"behavior": "deny", "message": reason}
            }}),
            (Self::Tool, "agy") => json!({"decision": "deny", "reason": reason}),
            (Self::Tool, "grok") => {
                json!({"decision": "deny", "reason": reason, "hookSpecificOutput": {
                    "hookEventName": "pre_tool_use", "permissionDecision": "deny", "permissionDecisionReason": reason
                }})
            }
            (Self::Tool, _) => json!({"hookSpecificOutput": {
                "hookEventName": "PreToolUse", "permissionDecision": "deny", "permissionDecisionReason": reason
            }}),
        };
        HookAction {
            exit_code: 0,
            stdout_json: Some(response.to_string()),
            stderr_message: None,
        }
    }
}
