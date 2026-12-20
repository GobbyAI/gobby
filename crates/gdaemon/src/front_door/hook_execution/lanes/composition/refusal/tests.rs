use serde_json::{Map, json};

use super::*;

const HUB_CWD: &str = "Shell command blocked before execution: Gobby cannot prove its working directory and the command is not proven read-only. synthetic detail. Retry with one exec_command per functions.exec cell: a single call whose cmd and absolute workdir are literal strings in that cell's source; do not use load() or a variable for workdir.";
const NODE_CWD: &str = "Shell command blocked before execution: Gobby cannot prove its working directory and the command is not proven read-only. synthetic detail. On this node, retry with a command beginning cd '/absolute/task/worktree' && followed by one command, with no additional directory changes or subshells.";
const WRAPPER: &str = "functions.exec shell wrapper command must be one statically attributable literal exec_command call";

fn tool(name: &str, input: Value) -> HookEvent {
    HookEvent {
        event_type: HookEventType::BeforeTool,
        session_id: "synthetic-session".to_owned(),
        source: SessionSource::Claude,
        timestamp: time::OffsetDateTime::UNIX_EPOCH,
        data: Map::from_iter([
            ("tool_name".to_owned(), json!(name)),
            ("tool_input".to_owned(), input),
        ]),
        machine_id: None,
        cwd: None,
        user_id: None,
        project_id: None,
        task_id: None,
        workflow_id: None,
        metadata: Map::new(),
        lifecycle: Default::default(),
    }
}

/// One tool call whose shell the adapter could not place, with `read_only` as it proved it.
fn unproven(read_only: bool) -> HookEvent {
    let mut event = tool("Bash", json!({"command": "synthetic command"}));
    event.metadata = Map::from_iter([
        ("_native_shell_cwd_unproven".to_owned(), json!(true)),
        ("_native_shell_read_only".to_owned(), json!(read_only)),
        (
            "_native_shell_cwd_refusal".to_owned(),
            json!("synthetic detail"),
        ),
    ]);
    event
}

/// A Codex wrapper whose command is no literal, from the hook type `native`.
fn wrapper(native: &str) -> HookEvent {
    let mut event = tool(
        "functions.exec",
        json!("await tools.exec_command({cmd: input})"),
    );
    event.source = SessionSource::Codex;
    event
        .metadata
        .insert("_native_hook_type".to_owned(), json!(native));
    event
}

fn refused(event: &HookEvent, on_node: bool) -> Option<(HookDecision, Option<String>)> {
    refusal(event, on_node).map(|response| (response.decision, response.reason))
}

fn blocked(reason: &str) -> Option<(HookDecision, Option<String>)> {
    Some((HookDecision::Block, Some(reason.to_owned())))
}

#[test]
fn a_tool_call_with_an_unproven_working_directory_is_refused_for_its_origin() {
    for (on_node, reason) in [(false, HUB_CWD), (true, NODE_CWD)] {
        assert_eq!(refused(&unproven(false), on_node), blocked(reason));
    }
}

#[test]
fn a_codex_wrapper_with_no_literal_command_is_refused() {
    assert_eq!(refused(&wrapper("pre_tool_use"), false), blocked(WRAPPER));

    let mut arguments = wrapper("pre_tool_use");
    arguments.data.insert(
        "arguments".to_owned(),
        json!("await tools.exec_command({cmd: input})"),
    );
    arguments.data.insert("tool_input".to_owned(), json!({}));
    assert_eq!(
        refused(&arguments, false),
        blocked(WRAPPER),
        "the arguments are read before the tool input"
    );
}

#[test]
fn the_door_refuses_no_other_call() {
    let mut other_event = unproven(false);
    other_event.event_type = HookEventType::AfterTool;
    let mut other_cli = wrapper("pre_tool_use");
    other_cli.source = SessionSource::Claude;
    for (case, event) in [
        ("a read-only shell", unproven(true)),
        ("a placed shell", tool("Bash", json!({"command": "ls"}))),
        ("an event that runs no tool", other_event),
        ("a native PreToolUse", wrapper("PreToolUse")),
        ("another CLI's exec tool", other_cli),
    ] {
        assert_eq!(refused(&event, false), None, "{case}");
    }
}
