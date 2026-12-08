//! Claude wire response shaping. Capability and context tables live in HOOK-ENV.

use gobby_workflows::definitions::{ElicitationAction, PermissionDecision};
use gobby_workflows::event::{HookDecision, HookResponse};
use serde_json::{Map, Value, json};

use super::super::capabilities::{HookCapability, ProviderDecisionStyle as Style};
use super::super::degradation::AdapterDegradation;
use super::super::normalize_adapter_response_reason;

pub(super) fn render_decision(
    output: &mut Map<String, Value>,
    hook_output: &mut Map<String, Value>,
    capability: Option<&HookCapability>,
    hook_type: &str,
    response: &HookResponse,
    record: impl FnOnce(AdapterDegradation<'_>),
) {
    let style = capability.map_or(Style::None, |hook| hook.decision_style);
    let observer = capability.is_some_and(|hook| {
        matches!(
            hook.hook_name,
            "post-tool-use"
                | "post-tool-use-failure"
                | "post-tool-batch"
                | "pre-compact"
                | "post-compact"
                | "subagent-start"
                | "subagent-stop"
                | "post-model-switch"
        )
    });
    let decision = if observer {
        HookDecision::Allow
    } else {
        response.decision
    };
    let denied = matches!(decision, HookDecision::Deny | HookDecision::Block);
    let reason = normalize_adapter_response_reason(
        decision.as_str(),
        response.reason.as_deref(),
        "claude",
        Some(hook_type),
        record,
    );
    let permission = if denied {
        Some("deny")
    } else {
        response
            .permission_decision
            .map(|decision| match decision {
                PermissionDecision::Allow => "allow",
                PermissionDecision::Deny => "deny",
            })
            .or(response.auto_approve.then_some("allow"))
    };
    let put = |map: &mut Map<String, Value>, key: &str, value: Option<&str>| {
        if let Some(value) = value {
            map.insert(key.into(), json!(value));
        }
    };
    let action = response
        .elicitation_action
        .map(|action| match action {
            ElicitationAction::Accept => "accept",
            ElicitationAction::Decline => "decline",
            ElicitationAction::Cancel => "cancel",
        })
        .or(denied.then_some("decline"));

    match style {
        Style::TopLevelBlock | Style::WorktreeCreate if denied => {
            output.insert("decision".into(), json!("block"));
            put(output, "reason", reason);
        }
        Style::PreToolUse => {
            let permission = permission.or((decision == HookDecision::Ask).then_some("ask"));
            if let Some(permission) = permission {
                hook_output.insert("permissionDecision".into(), json!(permission));
                put(hook_output, "permissionDecisionReason", reason);
            }
            if permission != Some("deny")
                && let Some(input) = &response.modified_input
            {
                hook_output.insert("updatedInput".into(), json!(input));
            }
        }
        Style::PermissionRequest => {
            if let Some(permission) = permission {
                let mut nested = Map::new();
                nested.insert("behavior".into(), json!(permission));
                if permission == "allow" {
                    if let Some(input) = &response.modified_input {
                        nested.insert("updatedInput".into(), json!(input));
                    }
                    if let Some(permissions) = response
                        .updated_permissions
                        .as_ref()
                        .filter(|items| !items.is_empty())
                    {
                        nested.insert("updatedPermissions".into(), json!(permissions));
                    }
                } else if let Some(reason) = reason {
                    nested.insert("message".into(), json!(reason));
                    if decision == HookDecision::Block {
                        nested.insert("interrupt".into(), json!(true));
                    }
                }
                hook_output.insert("decision".into(), Value::Object(nested));
            }
        }
        Style::PermissionDenied if response.retry => {
            hook_output.insert("retry".into(), json!(true));
        }
        Style::WatchPaths => {
            if let Some(paths) = &response.watch_paths {
                hook_output.insert("watchPaths".into(), json!(paths));
            }
        }
        Style::WorktreeCreate => put(
            hook_output,
            "worktreePath",
            response
                .worktree_path
                .as_deref()
                .filter(|path| !path.is_empty()),
        ),
        Style::Elicitation | Style::ElicitationResult => {
            put(hook_output, "action", action);
            if let Some(content) = &response.elicitation_content {
                hook_output.insert("content".into(), json!(content));
            }
            if style == Style::Elicitation {
                put(
                    hook_output,
                    "errorMessage",
                    response.elicitation_error.as_deref(),
                );
            }
        }
        _ => {}
    }
    if denied
        && !matches!(
            style,
            Style::TopLevelBlock
                | Style::PreToolUse
                | Style::PermissionRequest
                | Style::WorktreeCreate
                | Style::Elicitation
                | Style::ElicitationResult
                | Style::IgnoreBlock
                | Style::DisplayContent
        )
    {
        output.insert("continue".into(), json!(false));
        put(output, "stopReason", reason);
        output.remove("decision");
        for field in [
            "permissionDecision",
            "updatedInput",
            "decision",
            "retry",
            "watchPaths",
            "worktreePath",
            "action",
            "content",
            "errorMessage",
        ] {
            hook_output.remove(field);
        }
    }
}

/// Match the provider's saved-result notice and validate its session-relative shape.
pub(super) fn spill_path<'a>(notice: &'a str, session: &str) -> Option<&'a std::path::Path> {
    let rest = notice.strip_prefix("Error: result (")?;
    let (count, rest) =
        rest.split_once(" characters) exceeds maximum allowed tokens. Output has been saved to ")?;
    if count.is_empty()
        || !count.chars().all(|c| c.is_ascii_digit() || c == ',')
        || !rest.starts_with('/')
        || session.is_empty()
    {
        return None;
    }
    let line = rest.split('\n').next()?;
    let path = line.strip_suffix(".")?;
    if !path.ends_with(".txt") {
        return None;
    }
    let path = std::path::Path::new(path);
    if !path.file_name()?.to_str()?.starts_with("mcp-")
        || path.parent()?.file_name()?.to_str()? != "tool-results"
        || path.parent()?.parent()?.file_name()?.to_str()? != session
    {
        return None;
    }
    Some(path)
}

/// The shared degradation helper only examines presence, not field contents.
pub(super) fn present_response_fields(response: &HookResponse) -> Value {
    let fields = [
        ("auto_approve", response.auto_approve),
        (
            "context",
            response
                .context
                .as_ref()
                .is_some_and(|value| !value.is_empty()),
        ),
        ("decision", true),
        (
            "display_content",
            response
                .display_content
                .as_ref()
                .is_some_and(|value| !value.is_empty()),
        ),
        ("elicitation_action", response.elicitation_action.is_some()),
        (
            "elicitation_content",
            response
                .elicitation_content
                .as_ref()
                .is_some_and(|value| !value.is_empty()),
        ),
        (
            "elicitation_error",
            response
                .elicitation_error
                .as_ref()
                .is_some_and(|value| !value.is_empty()),
        ),
        ("metadata", !response.metadata.is_empty()),
        (
            "modified_input",
            response
                .modified_input
                .as_ref()
                .is_some_and(|value| !value.is_empty()),
        ),
        (
            "modify_args",
            response
                .modify_args
                .as_ref()
                .is_some_and(|value| !value.is_empty()),
        ),
        (
            "permission_decision",
            response.permission_decision.is_some(),
        ),
        (
            "reason",
            response
                .reason
                .as_ref()
                .is_some_and(|value| !value.is_empty()),
        ),
        ("retry", response.retry),
        (
            "system_message",
            response
                .system_message
                .as_ref()
                .is_some_and(|value| !value.is_empty()),
        ),
        (
            "trigger_action",
            response
                .trigger_action
                .as_ref()
                .is_some_and(|value| !value.is_empty()),
        ),
        (
            "updated_permissions",
            response
                .updated_permissions
                .as_ref()
                .is_some_and(|value| !value.is_empty()),
        ),
        (
            "watch_paths",
            response
                .watch_paths
                .as_ref()
                .is_some_and(|value| !value.is_empty()),
        ),
        (
            "worktree_path",
            response
                .worktree_path
                .as_ref()
                .is_some_and(|value| !value.is_empty()),
        ),
    ];
    Value::Object(
        fields
            .into_iter()
            .filter(|(_, present)| *present)
            .map(|(name, _)| (name.into(), Value::Bool(true)))
            .collect(),
    )
}
