//! Dormant decisions for chat tool approvals and provider permission requests.

use gobby_core::project_metadata::MetadataRefusal;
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

pub fn needs_tool_approval(
    _mode: ChatMode,
    _tool: ApprovalTool<'_>,
    _session_rules: &[String],
    _global_rules: &[String],
    _project_rules: impl FnOnce() -> Result<Vec<String>, MetadataRefusal>,
) -> bool {
    false
}

pub fn provider_permission(
    _tools: &[ApprovalTool<'_>],
    _session_rules: &[String],
    _global_rules: &[String],
    _project_rules: Result<Vec<String>, MetadataRefusal>,
) -> ProviderPermission {
    ProviderPermission::Ask
}
