//! The shared tool-approval policy: approval keys, stored-key normalization, the built-in
//! exemptions and allowlist matching, ported from `src/gobby/servers/tool_approvals.py`.
//!
//! RED (L10 #26908): inert stubs. GREEN ports each item verbatim with its Python line cite.

use std::collections::BTreeSet;

use serde_json::{Map, Value};

/// `SAFE_MCP_PROXY_TOOLS` (tool_approvals.py:37-46).
pub const SAFE_MCP_PROXY_TOOLS: &[&str] = &[];

/// `GOBBY_EXEMPT_SERVERS` (tool_approvals.py:53-109).
pub const GOBBY_EXEMPT_SERVERS: &[&str] = &[];

/// `DEFAULT_GLOBAL_APPROVAL_RULES` (tool_approvals.py:28-33).
pub const DEFAULT_GLOBAL_APPROVAL_RULES: &[&str] = &[];

/// `sanitize_approval_rules` (tool_approvals.py:120-132). `None` is Python's `None`.
pub fn sanitize_approval_rules(_rules: Option<&[Value]>) -> Vec<String> {
    Vec::new()
}

/// `get_global_approval_rules` (tool_approvals.py:263-270) over the published
/// `tool_approvals.global_rules` value; `None` means the key is unpublished. A published list
/// replaces the defaults, each item `str()`-coerced before trimming and dedup.
pub fn global_approval_rules(_stored: Option<&Value>) -> Vec<String> {
    Vec::new()
}

/// `normalize_stored_approval_key` (tool_approvals.py:135-153). Empty means dropped.
pub fn normalize_stored_approval_key(_key: &str) -> String {
    String::new()
}

/// `normalize_approved_tool_keys` (tool_approvals.py:156-163).
pub fn normalize_approved_tool_keys<'a>(
    _keys: impl IntoIterator<Item = &'a str>,
) -> BTreeSet<String> {
    BTreeSet::new()
}

/// `approval_key_for_tool` (tool_approvals.py:186-192).
pub fn approval_key_for_tool(_tool_name: &str, _input: &Map<String, Value>) -> String {
    String::new()
}

/// `_BASH_WRITE_PATTERNS.search(command) is not None` (chat_session_helpers.py:79-88).
pub fn matches_bash_write_pattern(_command: &str) -> bool {
    false
}

/// `is_gcode_shell_command` (tool_approvals.py:215-227).
pub fn is_gcode_shell_command(_input: &Map<String, Value>) -> bool {
    false
}

/// `is_auto_exempt_shell_command` (tool_approvals.py:230-241).
pub fn is_auto_exempt_shell_command(_input: &Map<String, Value>) -> bool {
    false
}

/// `is_builtin_auto_exempt` (tool_approvals.py:244-255).
pub fn is_builtin_auto_exempt(_tool_name: &str, _input: &Map<String, Value>) -> bool {
    false
}

/// `matches_allowlist` (tool_approvals.py:258-260), with POSIX `fnmatch` semantics.
pub fn matches_allowlist(_key: &str, _rules: &[String]) -> bool {
    false
}

/// `is_tool_auto_allowed` (tool_approvals.py:393-410).
pub fn is_tool_auto_allowed(
    _tool_name: &str,
    _input: &Map<String, Value>,
    _session_rules: &[String],
    _project_rules: &[String],
    _global_rules: &[String],
) -> bool {
    false
}
