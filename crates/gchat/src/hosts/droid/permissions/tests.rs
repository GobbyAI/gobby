use super::canonical_tool_name;

#[test]
fn factory_and_canonical_mcp_names_produce_the_same_policy_key() {
    let canonical = Some("mcp__gobby__list_mcp_servers");
    assert_eq!(
        canonical_tool_name("mcp__gobby__list_mcp_servers").as_deref(),
        canonical
    );
    assert_eq!(
        canonical_tool_name("gobby___list_mcp_servers").as_deref(),
        canonical
    );
}

#[test]
fn factory_mcp_name_rejects_multiple_separators() {
    assert_eq!(
        canonical_tool_name("mcp__gobby__list_mcp_servers").as_deref(),
        Some("mcp__gobby__list_mcp_servers")
    );
    assert_eq!(canonical_tool_name("gobby___list___servers"), None);
}

#[test]
fn factory_mcp_name_rejects_empty_server() {
    assert_eq!(canonical_tool_name("Read").as_deref(), Some("Read"));
    assert_eq!(canonical_tool_name("___list_mcp_servers"), None);
}

#[test]
fn factory_mcp_name_rejects_empty_tool() {
    assert_eq!(canonical_tool_name("Read").as_deref(), Some("Read"));
    assert_eq!(canonical_tool_name("gobby___"), None);
}

#[test]
fn factory_mcp_name_rejects_canonical_separator_inside_server() {
    assert_eq!(
        canonical_tool_name("mcp__gobby__list_mcp_servers").as_deref(),
        Some("mcp__gobby__list_mcp_servers")
    );
    assert_eq!(canonical_tool_name("x__y___z"), None);
}

#[test]
fn factory_mcp_name_rejects_canonical_separator_inside_tool() {
    assert_eq!(canonical_tool_name("Read").as_deref(), Some("Read"));
    assert_eq!(canonical_tool_name("x___y__z"), None);
}

#[test]
fn factory_mcp_name_rejects_ambiguous_underscore_runs() {
    assert_eq!(canonical_tool_name("Read").as_deref(), Some("Read"));
    assert_eq!(canonical_tool_name("a____b"), None);
}

#[test]
fn canonical_mcp_name_rejects_factory_separator_inside_name() {
    assert_eq!(
        canonical_tool_name("mcp__gobby__list_mcp_servers").as_deref(),
        Some("mcp__gobby__list_mcp_servers")
    );
    assert_eq!(canonical_tool_name("mcp__gobby___list_mcp_servers"), None);
}

#[test]
fn native_execute_uses_the_shared_shell_policy() {
    assert_eq!(canonical_tool_name("Read").as_deref(), Some("Read"));
    assert_eq!(canonical_tool_name("Execute").as_deref(), Some("Bash"));
}
