//! What an MCP server's settings may not name.

use gobby_runtime::reserved_names::mcp_refusal;

const KEY: &str = "names that start with GOBBY_ are reserved for Gobby";
const VALUE: &str = "may not use DATABASE_URL or a variable that starts with GOBBY_";

#[test]
fn an_mcp_server_may_not_name_gobbys_variables_or_read_its_credentials() {
    for key in ["GOBBY_X", "gobby_x"] {
        assert_eq!(
            mcp_refusal([], [(key, "$secret:mine")]),
            Some(format!("MCP env \"{key}\": {KEY}"))
        );
    }
    for value in [
        "${DATABASE_URL}",
        "${database_url}",
        "--dsn=${DATABASE_URL:-hidden}",
        "${GOBBY_AGENT_API_TOKEN}",
        "a${HOME}b${gobby_x:-hidden}c",
    ] {
        assert_eq!(
            mcp_refusal([value], []),
            Some(format!("MCP args {VALUE}")),
            "{value}"
        );
        assert_eq!(
            mcp_refusal([], [("MINE", value)]),
            Some(format!("MCP env \"MINE\" {VALUE}")),
            "{value}"
        );
    }
}

#[test]
fn every_other_name_and_placeholder_stays_allowed() {
    for value in [
        "${HOME}",
        "${MY_DATABASE_URL}",
        "${GOBBYX}",
        "${MY_GOBBY_X:-GOBBY_X}",
        "$DATABASE_URL",
        "${GOBBY-X}",
        "GOBBY_X",
        "$secret:mine",
    ] {
        assert_eq!(
            mcp_refusal([value], [("DATABASE_URL", value)]),
            None,
            "{value}"
        );
    }
}
