use std::borrow::Cow;

const CANONICAL_GOBBY_PREFIX: &str = "mcp__gobby__";
const GOBBY_PROXY_PREFIXES: &[&str] = &[CANONICAL_GOBBY_PREFIX, "mcp_gobby_", "gobby__"];
const GOBBY_PROXY_TOOLS: &[&str] = &[
    "add_mcp_server",
    "call_tool",
    "get_tool_schema",
    "get_variable",
    "import_mcp_server",
    "init_project",
    "list_mcp_servers",
    "list_tools",
    "recommend_tools",
    "remove_mcp_server",
    "search_tools",
    "set_variable",
];

/// Normalize the provider spellings accepted by Python's proxy condition helpers.
pub(crate) fn canonical_gobby_tool_name(tool_name: &str) -> Cow<'_, str> {
    for &prefix in GOBBY_PROXY_PREFIXES {
        if let Some(suffix) = tool_name.strip_prefix(prefix)
            && !suffix.is_empty()
        {
            return if prefix == CANONICAL_GOBBY_PREFIX {
                Cow::Borrowed(tool_name)
            } else {
                Cow::Owned(format!("{CANONICAL_GOBBY_PREFIX}{suffix}"))
            };
        }
    }
    if GOBBY_PROXY_TOOLS.contains(&tool_name) {
        return Cow::Owned(format!("{CANONICAL_GOBBY_PREFIX}{tool_name}"));
    }
    Cow::Borrowed(tool_name)
}
