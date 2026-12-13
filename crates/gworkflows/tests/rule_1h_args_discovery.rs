use gobby_workflows::condition::helpers::is_helper;
use gobby_workflows::condition::value::{Value, py_eq};
use gobby_workflows::condition::{Args, Cause, Condition, ConditionError, HelperFuture, Scope};

struct ArgumentScope;

impl Scope for ArgumentScope {
    fn variable(&self, _name: &str) -> Option<Value> {
        None
    }

    fn has_function(&self, name: &str) -> bool {
        is_helper(name)
    }

    fn call<'a>(&'a mut self, name: &'a str, _args: Args) -> HelperFuture<'a> {
        panic!("argument-only helper reached the host: {name}");
    }
}

async fn assert_outcome(source: &str, expected: Option<Value>) {
    let condition = Condition::prepare(source, &is_helper).expect("registered helper prepares");
    let actual = condition.evaluate(&mut ArgumentScope).await;
    let matches = match (&actual, &expected) {
        (Ok(value), Some(expected)) => py_eq(value, expected).expect("comparable values"),
        (Err(ConditionError::Deterministic(error)), None) => error.cause == Cause::Helper,
        _ => false,
    };
    assert!(matches, "{source}: expected {expected:?}, got {actual:?}");
}

#[tokio::test]
async fn schema_lease_key_uses_exact_nonempty_strings_from_a_dict() {
    for (arguments, expected) in [
        (
            "{'server_name': 'custom', 'tool_name': 'lookup'}",
            "custom:lookup",
        ),
        (
            "tool_input={'tool_name': ' LookUp ', 'server_name': 'Custom '}",
            "Custom : LookUp ",
        ),
        ("{'server_name': ' ', 'tool_name': ' '}", " : "),
        ("None", ""),
        ("''", ""),
        ("42", ""),
        ("['custom', 'lookup']", ""),
        ("{}", ""),
        ("{'tool_name': 'lookup'}", ""),
        ("{'server_name': 'custom'}", ""),
        ("{'server_name': '', 'tool_name': 'lookup'}", ""),
        ("{'server_name': 'custom', 'tool_name': ''}", ""),
        ("{'server_name': 42, 'tool_name': 'lookup'}", ""),
        ("{'server_name': 'custom', 'tool_name': None}", ""),
        (
            "{'arguments': {'server_name': 'custom', 'tool_name': 'lookup'}}",
            "",
        ),
    ] {
        let source = format!("schema_lease_key({arguments})");
        assert_outcome(&source, Some(Value::Str(expected.into()))).await;
    }
}

#[tokio::test]
async fn argumentless_proxy_tool_matches_the_exact_lease_key() {
    for (arguments, expected) in [
        (
            "{'server_name': 'gobby-sessions', 'tool_name': 'get_handoff'}",
            true,
        ),
        (
            "tool_input={'server_name': 'gobby-sessions', 'tool_name': 'get_handoff', 'arguments': {'x': 1}}",
            true,
        ),
        (
            "{'server_name': 'custom', 'tool_name': 'get_handoff'}",
            false,
        ),
        (
            "{'server_name': 'gobby-sessions', 'tool_name': 'unknown'}",
            false,
        ),
        (
            "{'server_name': 'Gobby-sessions', 'tool_name': 'get_handoff'}",
            false,
        ),
        (
            "{'server_name': 'gobby-sessions', 'tool_name': ' get_handoff '}",
            false,
        ),
        ("{'tool_name': 'get_handoff'}", false),
        ("{'server_name': 'gobby-sessions'}", false),
        ("{'server_name': '', 'tool_name': 'get_handoff'}", false),
        ("{'server_name': 'gobby-sessions', 'tool_name': ''}", false),
        ("{'server_name': 42, 'tool_name': 'get_handoff'}", false),
        (
            "{'server_name': 'gobby-sessions', 'tool_name': None}",
            false,
        ),
        ("'gobby-sessions:get_handoff'", false),
        ("None", false),
    ] {
        let source = format!("is_argumentless_proxy_tool({arguments})");
        assert_outcome(&source, Some(Value::Bool(expected))).await;
    }
}

#[tokio::test]
async fn discovery_tool_uses_exact_membership_and_python_truthiness() {
    for name in [
        "list_mcp_servers",
        "list_tools",
        "get_tool_schema",
        "search_tools",
        "search_tool_result",
        "get_tool_result",
        "recommend_tools",
        "list_skills",
        "get_skill",
        "search_skills",
    ] {
        let source = format!("is_discovery_tool('{name}')");
        assert_outcome(&source, Some(Value::Bool(true))).await;
    }
    assert_outcome(
        "is_discovery_tool(tool_name='list_tools')",
        Some(Value::Bool(true)),
    )
    .await;
    for argument in [
        "'unknown'",
        "'List_tools'",
        "' list_tools '",
        "'mcp__gobby__list_tools'",
        "None",
        "''",
        "42",
        "True",
        "[]",
        "{}",
        "('list_tools',)",
    ] {
        let source = format!("is_discovery_tool({argument})");
        assert_outcome(&source, Some(Value::Bool(false))).await;
    }
    for argument in [
        "['list_tools']",
        "{'name': 'list_tools'}",
        "(['list_tools'],)",
    ] {
        let source = format!("is_discovery_tool({argument})");
        assert_outcome(&source, None).await;
    }
}

#[tokio::test]
async fn discovery_helpers_reject_invalid_argument_binding() {
    for (helper, parameter) in [
        ("schema_lease_key", "tool_input"),
        ("is_argumentless_proxy_tool", "tool_input"),
        ("is_discovery_tool", "tool_name"),
    ] {
        for arguments in [
            String::new(),
            "None, None".into(),
            "unknown=None".into(),
            format!("None, {parameter}=None"),
            format!("{parameter}=None, extra=None"),
        ] {
            let source = format!("{helper}({arguments})");
            assert_outcome(&source, None).await;
        }
    }
}
