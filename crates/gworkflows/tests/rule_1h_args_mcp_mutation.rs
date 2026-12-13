use gobby_workflows::condition::helpers::is_helper;
use gobby_workflows::condition::value::Value;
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

async fn check(helper: &str, arguments: &str, expected: Result<bool, Cause>) {
    let source = format!("{helper}({arguments})");
    let condition = Condition::prepare(&source, &is_helper).expect("registered helper prepares");
    let actual = condition.evaluate(&mut ArgumentScope).await;
    let outcome = match actual {
        Ok(Value::Bool(value)) => Ok(value),
        Err(ConditionError::Deterministic(error)) => Err(error.cause),
        _ => panic!("{source}: unexpected outcome {actual:?}"),
    };
    assert_eq!(outcome, expected, "{source}");
}

#[tokio::test]
async fn git_mutation_checks_exact_server_and_tool_pairs() {
    for (server, tools) in [
        (
            "gobby-worktrees",
            &["sync_worktree", "merge_worktree", "push_branch"][..],
        ),
        ("gobby-clones", &["sync_clone", "merge_clone"][..]),
        (
            "gobby-merge",
            &[
                "merge_start",
                "merge_resolve",
                "merge_apply",
                "merge_abort",
                "cherry_pick_into_worktree",
                "merge_subset",
            ][..],
        ),
    ] {
        for tool in tools {
            let arguments = format!("{{'mcp_server': '{server}', 'mcp_tool': '{tool}'}}");
            check("git_mutating_mcp_call", &arguments, Ok(true)).await;
        }
    }
    for arguments in [
        "{'mcp_server': 'gobby-merge', 'mcp_tool': 'sync_worktree'}",
        "{'mcp_server': 'Gobby-worktrees', 'mcp_tool': 'sync_worktree'}",
        "{'mcp_server': 'gobby-worktrees', 'mcp_tool': ' sync_worktree '}",
        "{'mcp_server': 'gobby-worktrees', 'mcp_tool': 'unknown'}",
        "{'server': 'gobby-worktrees', 'tool': 'sync_worktree'}",
        "{'mcp_server': 'gobby-worktrees'}",
        "{'mcp_tool': 'sync_worktree'}",
        "{}",
        "None",
        "['gobby-worktrees', 'sync_worktree']",
    ] {
        check("git_mutating_mcp_call", arguments, Ok(false)).await;
    }
    check(
        "git_mutating_mcp_call",
        "event_data={'mcp_server': 'gobby-worktrees', 'mcp_tool': 'sync_worktree'}",
        Ok(true),
    )
    .await;
}

#[tokio::test]
async fn git_mutation_checks_hashability_of_both_fields() {
    for (arguments, expected) in [
        ("{'mcp_server': 42, 'mcp_tool': 'sync_worktree'}", Ok(false)),
        (
            "{'mcp_server': 'gobby-worktrees', 'mcp_tool': ('sync_worktree',)}",
            Ok(false),
        ),
        (
            "{'mcp_server': [], 'mcp_tool': 'sync_worktree'}",
            Err(Cause::Helper),
        ),
        (
            "{'mcp_server': ('x', []), 'mcp_tool': 'sync_worktree'}",
            Err(Cause::Helper),
        ),
        (
            "{'mcp_server': 'wrong', 'mcp_tool': {}}",
            Err(Cause::Helper),
        ),
        ("{'mcp_tool': ['sync_worktree']}", Err(Cause::Helper)),
        ("", Err(Cause::Helper)),
        ("None, None", Err(Cause::Helper)),
    ] {
        check("git_mutating_mcp_call", arguments, expected).await;
    }
}

#[tokio::test]
async fn task_mutation_checks_the_full_direct_and_proxy_tables() {
    for (server, tools) in [
        (
            "gobby-tasks",
            &[
                "add_dependency",
                "add_label",
                "auto_link_commits",
                "backup_tasks",
                "claim_task",
                "close_task",
                "create_task",
                "de_escalate_task",
                "delegate_task",
                "delete_task",
                "escalate_task",
                "hand_off_task_claim",
                "link_commit",
                "link_task_to_session",
                "record_attestation",
                "release_task_claim",
                "remove_dependency",
                "remove_label",
                "reopen_task",
                "repair_closed_candidate",
                "unlink_commit",
                "update_observed_files",
                "update_task",
            ][..],
        ),
        (
            "gobby-tasks-ops",
            &["land_commit", "set_landing_freeze"][..],
        ),
    ] {
        for tool in tools {
            let direct = format!("event_data={{'mcp_server': '{server}', 'mcp_tool': '{tool}'}}");
            check("task_mutation_requires_tasks_skill", &direct, Ok(true)).await;
            let proxy = format!(
                "{{'server_name': '{server}', 'tool_name': '{tool}'}}, {{'tool_name': 'call_tool'}}"
            );
            check("task_mutation_requires_tasks_skill", &proxy, Ok(true)).await;
        }
    }
    for (server, tool) in [
        ("gobby-tasks", "land_commit"),
        ("gobby-tasks-ops", "close_task"),
        ("gobby-tasks", "Close_task"),
        ("gobby-tasks", " close_task "),
        ("gobby-tasks", "get_task"),
    ] {
        let direct = format!("event_data={{'mcp_server': '{server}', 'mcp_tool': '{tool}'}}");
        check("task_mutation_requires_tasks_skill", &direct, Ok(false)).await;
        let proxy = format!(
            "{{'server_name': '{server}', 'tool_name': '{tool}'}}, {{'tool_name': 'call_tool'}}"
        );
        check("task_mutation_requires_tasks_skill", &proxy, Ok(false)).await;
    }
}

#[tokio::test]
async fn task_mutation_reads_proxy_input_only_for_calls_and_schema_lookups() {
    for name in ["call_tool", "get_tool_schema"] {
        for prefix in ["", "mcp__gobby__", "mcp_gobby_", "gobby__"] {
            let arguments = format!(
                "tool_input={{'server': 'gobby-tasks', 'tool': 'close_task'}}, event_data={{'tool_name': '{prefix}{name}'}}"
            );
            check("task_mutation_requires_tasks_skill", &arguments, Ok(true)).await;
        }
    }
    for (event, expected) in [
        ("{'mcp_tool': 'get_tool_schema', 'tool_name': 'Bash'}", true),
        ("{'mcp_tool': 'get_tool_schema'}", true),
        ("{'mcp_tool': 'call_tool'}", false),
        ("{'tool_name': 'mcp__gobby__'}", false),
        ("{'tool_name': 'mcp_gobby_'}", false),
        ("{'tool_name': 'gobby__'}", false),
        ("{'tool_name': 'gobby.call_tool'}", false),
        ("{'tool_name': ' call_tool '}", false),
        ("{'tool_name': 'mcp__gobby__list_tools'}", false),
        ("{'tool_name': ['call_tool']}", false),
        ("[]", false),
        ("{}", false),
        ("None", false),
    ] {
        let arguments = format!("{{'server': 'gobby-tasks', 'tool': 'close_task'}}, {event}");
        check(
            "task_mutation_requires_tasks_skill",
            &arguments,
            Ok(expected),
        )
        .await;
    }
    for (arguments, expected) in [
        (
            "[], {'mcp_server': 'gobby-tasks', 'mcp_tool': 'close_task', 'tool_name': {'invalid': 1}}",
            Ok(true),
        ),
        ("[], {'tool_name': 'call_tool'}", Ok(false)),
        ("{'server': 'gobby-tasks', 'tool': 'close_task'}", Ok(false)),
        ("", Ok(false)),
        ("None, None, None", Err(Cause::Helper)),
    ] {
        check("task_mutation_requires_tasks_skill", arguments, expected).await;
    }
}

#[tokio::test]
async fn task_mutation_aliases_fall_back_only_for_falsy_values() {
    for (value, expected) in [
        ("None", true),
        ("False", true),
        ("''", true),
        ("[]", true),
        ("{}", true),
        ("42", false),
        ("['x']", false),
        ("{'x': 1}", false),
        ("'unknown'", false),
    ] {
        for input in [
            format!(
                "{{'server_name': {value}, 'server': 'gobby-tasks', 'tool_name': 'close_task'}}"
            ),
            format!("{{'server_name': 'gobby-tasks', 'tool_name': {value}, 'tool': 'close_task'}}"),
        ] {
            let arguments = format!("{input}, {{'tool_name': 'call_tool'}}");
            check(
                "task_mutation_requires_tasks_skill",
                &arguments,
                Ok(expected),
            )
            .await;
        }
    }
    for event in [
        "{'mcp_server': ['gobby-tasks'], 'mcp_tool': 'close_task'}",
        "{'mcp_server': 'gobby-tasks', 'mcp_tool': ['close_task']}",
        "{'mcp_server': 'gobby-tasks'}",
    ] {
        let arguments = format!("event_data={event}");
        check("task_mutation_requires_tasks_skill", &arguments, Ok(false)).await;
    }
}
