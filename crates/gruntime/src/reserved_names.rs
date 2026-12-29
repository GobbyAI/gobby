//! Names that belong to Gobby.

/// Why an MCP server may not be saved with these settings.
pub fn mcp_refusal<'a>(
    _args: impl IntoIterator<Item = &'a str>,
    _env: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Option<String> {
    None
}
