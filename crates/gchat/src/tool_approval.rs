//! Dormant decisions for chat tool approvals and provider permission requests.

use gobby_core::project_metadata::MetadataRefusal;
use gobby_sessions::approval_policy::{is_tool_auto_allowed, normalize_approved_tool_keys};
use serde_json::{Map, Value};

use crate::ws_config::ChatMode;

pub struct ApprovalTool<'a> {
    pub name: &'a str,
    pub input: &'a Map<String, Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderPermission {
    Allow,
    Ask,
    Refuse,
}

/// `_needs_tool_approval` (chat_session_permissions.py:399-422). Bypass and plan never read the
/// project rules. Refused project metadata needs approval, whatever any other rule allows.
pub fn needs_tool_approval(
    mode: ChatMode,
    tool: ApprovalTool<'_>,
    session_rules: &[String],
    global_rules: &[String],
    project_rules: impl FnOnce() -> Result<Vec<String>, MetadataRefusal>,
) -> bool {
    match mode {
        ChatMode::Bypass | ChatMode::Plan => false,
        ChatMode::Normal => project_rules().map_or(true, |project_rules| {
            !is_tool_auto_allowed(
                tool.name,
                tool.input,
                &normalized(session_rules),
                &project_rules,
                global_rules,
            )
        }),
    }
}

/// The rules step of a provider's permission request (codex.py:685-697,
/// droid_permissions.py:102-152) over all of its tools. An empty request or refused project
/// metadata refuses, whatever any other rule allows.
pub fn provider_permission(
    tools: &[ApprovalTool<'_>],
    session_rules: &[String],
    global_rules: &[String],
    project_rules: Result<Vec<String>, MetadataRefusal>,
) -> ProviderPermission {
    let Ok(project_rules) = project_rules else {
        return ProviderPermission::Refuse;
    };
    if tools.is_empty() {
        return ProviderPermission::Refuse;
    }
    let session_rules = normalized(session_rules);
    if tools.iter().all(|tool| {
        is_tool_auto_allowed(
            tool.name,
            tool.input,
            &session_rules,
            &project_rules,
            global_rules,
        )
    }) {
        ProviderPermission::Allow
    } else {
        ProviderPermission::Ask
    }
}

fn normalized(session_rules: &[String]) -> Vec<String> {
    normalize_approved_tool_keys(session_rules.iter().map(String::as_str))
        .into_iter()
        .collect()
}
