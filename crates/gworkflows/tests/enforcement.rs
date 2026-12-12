#[path = "support/driver_cases.rs"]
pub mod driver_cases;
#[path = "support/step_fixtures.rs"]
pub mod step_fixtures;

use std::sync::Arc;

use driver_cases::{Probe, ScriptedDefinitions, event};
use gobby_workflows::condition::HelperError;
use gobby_workflows::condition::rule_queries::{DefinitionRecord, InvalidDefinition};
use gobby_workflows::engine::driver::{DriverError, PassProject};
use gobby_workflows::engine::lifecycle::{EnforcementDenial, EnforcementInput};
use gobby_workflows::engine::native_driver::DefinitionReads;
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookEventType, SessionSource};
use serde_json::{Map, Value, json};
use step_fixtures::{
    Decision, Denial, EnforcementSubject, Request, agent_tools, subject, unresolved_definition,
};
use uuid::Uuid;

fn observation() -> Request<'static> {
    Request {
        tool: "sample_observation",
        registered: true,
        read_only: false,
        neutral: false,
        agent_denied: &[],
        step_denied: &[],
        step_allowed: &["sample_observation"],
    }
}

#[test]
fn explicit_deny_wins_over_neutral_readonly_and_allowlist() {
    let request = Request {
        read_only: true,
        neutral: true,
        step_denied: &["sample_observation"],
        ..observation()
    };
    let actual = subject().evaluate(&request);
    assert_eq!(
        actual,
        Decision {
            denial: Some(Denial::StepPolicy),
            dispatch_eligible: false,
        },
        "an explicit step restriction must be honored"
    );
}

#[test]
fn agent_denial_precedes_step_permission() {
    let request = Request {
        agent_denied: &["sample_observation"],
        ..observation()
    };
    assert_eq!(
        subject().evaluate(&request),
        Decision {
            denial: Some(Denial::AgentPolicy),
            dispatch_eligible: false,
        }
    );
}

#[test]
fn registered_observation_outside_allowlist_is_denied() {
    let request = Request {
        tool: "unlisted_observation",
        ..observation()
    };
    assert_eq!(
        subject().evaluate(&request),
        Decision {
            denial: Some(Denial::StepPolicy),
            dispatch_eligible: false,
        }
    );
}

#[test]
fn declared_observation_is_eligible() {
    assert_eq!(
        subject().evaluate(&observation()),
        Decision {
            denial: None,
            dispatch_eligible: true,
        }
    );
}

/// The block's answer and the definition reads it made, by name and project.
type Checked = (
    Result<Option<EnforcementDenial>, DriverError>,
    Vec<(String, Option<String>)>,
);

/// Runs the unresolved-definition block for a tool call with these session variables.
async fn definition_check(probe: Arc<Probe>, variables: Value, project: PassProject) -> Checked {
    let reader = Arc::clone(&probe);
    let definitions: DefinitionReads =
        Arc::new(move || Box::new(ScriptedDefinitions(Arc::clone(&reader))));
    let mut call = event(SessionSource::Claude);
    call.event_type = HookEventType::BeforeTool;
    let variables = variables.as_object().expect("fixture variables");
    let answer = unresolved_definition(
        &definitions,
        EnforcementInput {
            event: &call,
            session_id: Some(Uuid::from_u128(5)),
            project,
            tool_classes: &ToolClassPolicy::default(),
            data: &Map::new(),
            variables,
        },
    )
    .await;
    let reads = probe.named.lock().expect("fixture reads").clone();
    (answer, reads)
}

fn definition_row(enabled: bool) -> DefinitionRecord {
    DefinitionRecord {
        name: "quartz".to_owned(),
        enabled,
        ..DefinitionRecord::default()
    }
}

/// definition_binding.py:27-44, rule_selection.py:160-168: a named definition with no row or a
/// disabled row blocks the call. The name is used exactly as stored, in the caller's project.
#[tokio::test]
async fn unresolved_named_definition_blocks_the_call() {
    let project = Uuid::from_u128(77);
    let cases = [
        ("missing", "quartz", None),
        ("disabled", "quartz", Some(definition_row(false))),
        ("other case", "Default", None),
        ("blank", " ", None),
    ];
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (case, name, record) in cases {
        for (scope, read_in) in [
            (PassProject::GlobalOnly, None),
            (PassProject::Project(project), Some(project.to_string())),
        ] {
            let probe = Arc::new(Probe::default());
            if let Some(record) = record.clone() {
                probe
                    .definitions
                    .lock()
                    .expect("fixture definitions")
                    .insert(name.to_owned(), Ok(Some(Ok(record))));
            }
            let (answer, reads) =
                definition_check(probe, json!({"_agent_type": name}), scope).await;
            actual.push((case, answer, reads));
            let denial = EnforcementDenial {
                rule_name: "unresolved-agent-definition",
                reason: format!(
                    "Rule enforced by Gobby: [unresolved-agent-definition]\n\
                     This session's agent definition '{name}' is missing or disabled, so it has \
                     no tool authority. Restore or re-enable the definition from the web UI or \
                     another session, or reassign this seat. Ending the turn stays allowed."
                ),
            };
            expected.push((case, Ok(Some(denial)), vec![(name.to_owned(), read_in)]));
        }
    }
    assert_eq!(actual, expected);
}

/// definition_binding.py:30-31: an enabled row resolves, after one read.
#[tokio::test]
async fn enabled_named_definition_is_admitted_after_one_read() {
    let probe = Arc::new(Probe::default());
    probe
        .definitions
        .lock()
        .expect("fixture definitions")
        .insert("quartz".to_owned(), Ok(Some(Ok(definition_row(true)))));
    let checked = definition_check(
        probe,
        json!({"_agent_type": "quartz"}),
        PassProject::GlobalOnly,
    )
    .await;
    assert_eq!(checked, (Ok(None), vec![("quartz".to_owned(), None)]));
}

/// selectors.py:162: a session that names no definition is unbound, so nothing is read. No row
/// exists here, so a wrongly bound name would be refused.
#[tokio::test]
async fn unbound_session_is_admitted_without_a_read() {
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for variables in [
        json!({}),
        json!({"_agent_type": null}),
        json!({"_agent_type": ""}),
        json!({"_agent_type": "default"}),
        json!({"_agent_type": 7}),
        json!({"_agent_type": ["quartz"]}),
    ] {
        let (answer, reads) = definition_check(
            Arc::new(Probe::default()),
            variables.clone(),
            PassProject::GlobalOnly,
        )
        .await;
        actual.push((variables.clone(), answer, reads));
        expected.push((variables, Ok(None), Vec::new()));
    }
    assert_eq!(actual, expected);
}

/// rule_selection.py:160-170: an invalid body or a failed read gives no answer, so the call is
/// refused with the same errors the driver gives its own definition read.
#[tokio::test]
async fn unreadable_named_definition_is_a_typed_error() {
    let invalid = InvalidDefinition {
        terminal_backend: false,
    };
    let cases = [
        (Ok(Some(Err(invalid))), DriverError::DefinitionsUnavailable),
        (Err(HelperError::Deadline), DriverError::DeadlineExceeded),
        (Err(HelperError::Cancelled), DriverError::DeadlineExceeded),
        (Err(HelperError::Seam), DriverError::SeamUnavailable),
        (Err(HelperError::Exception), DriverError::SeamUnavailable),
        (
            Err(HelperError::UnavailableReader),
            DriverError::SeamUnavailable,
        ),
    ];
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (stored, error) in cases {
        let probe = Arc::new(Probe::default());
        let case = format!("{stored:?}");
        probe
            .definitions
            .lock()
            .expect("fixture definitions")
            .insert("quartz".to_owned(), stored);
        let (answer, reads) = definition_check(
            probe,
            json!({"_agent_type": "quartz"}),
            PassProject::GlobalOnly,
        )
        .await;
        actual.push((case.clone(), answer, reads));
        expected.push((case, Err(error), vec![("quartz".to_owned(), None)]));
    }
    assert_eq!(actual, expected);
}

type Answer = Result<Option<EnforcementDenial>, DriverError>;

/// One tool call as the agent checks see it.
#[derive(Debug)]
struct Call {
    source: SessionSource,
    session_id: Option<Uuid>,
    data: Value,
    variables: Value,
    base_merge_write: bool,
}

fn call(tool: &str, input: Value, variables: Value) -> Call {
    Call {
        source: SessionSource::Claude,
        session_id: Some(Uuid::from_u128(5)),
        data: json!({"tool_name": tool, "tool_input": input}),
        variables,
        base_merge_write: false,
    }
}

const CALL_TOOL: &str = "mcp__gobby__call_tool";
/// The one terminal-control tool these tests declare.
const TERMINAL_TOOL: &str = "steer_pane";

/// A proxy call to `tool` on `server`.
fn proxied(server: &str, tool: &str, variables: Value) -> Call {
    call(
        CALL_TOOL,
        json!({"server_name": server, "tool_name": tool, "arguments": {}}),
        variables,
    )
}

/// Checks every row and reports all of them, at the calling test's line. The event carries no
/// tool data, so an answer can only come from the current `data`.
#[track_caller]
fn assert_agent_answers(rows: Vec<(Call, Answer)>) {
    let classes = ToolClassPolicy::new([TERMINAL_TOOL]);
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (call, answer) in rows {
        let mut hook = event(call.source);
        hook.event_type = HookEventType::BeforeTool;
        let input = EnforcementInput {
            event: &hook,
            session_id: call.session_id,
            project: PassProject::GlobalOnly,
            tool_classes: &classes,
            data: call.data.as_object().expect("fixture data"),
            variables: call.variables.as_object().expect("fixture variables"),
        };
        let case = format!("{call:?}");
        actual.push((case.clone(), agent_tools(input, call.base_merge_write)));
        expected.push((case, answer));
    }
    assert_eq!(actual, expected);
}

/// A refusal under the rule name core.py:551 finalizes every agent check with.
fn denied(text: &str) -> Answer {
    Ok(Some(EnforcementDenial {
        rule_name: "agent-tool-enforcement",
        reason: format!("Rule enforced by Gobby: {text}"),
    }))
}

/// enforcement_guidance.py:40-45.
fn agent_denied(agent: &str, detail: &str) -> Answer {
    denied(&format!(
        "[agent-enforcement:{agent}]\n{detail}\n\
         Abandon this call and continue with an operation permitted by the agent definition. \
         Do not retry the same denied target. Repeating an identical denial three times ends \
         an autonomous run in a terminal blocked state."
    ))
}

/// idle_declaration.py:58-78: the refusals of a native variable write that need no stored state,
/// in Python's order. Every other native write needs the caller's capabilities, which are not read
/// yet, so it has no answer.
#[test]
fn native_variable_write_is_refused_without_stored_authority() {
    let refused = |detail: &str| denied(&format!("[native-variable-authority]\n{detail}"));
    let mut rows = Vec::new();
    for (role, shown) in [(json!(null), "None"), (json!(""), "''"), (json!(7), "7")] {
        rows.push((
            call(
                "mcp__gobby__set_variable",
                json!({"name": "_agent_workspace_dir", "value": 1}),
                json!({"_agent_type": role}),
            ),
            refused(&format!(
                "Native set_variable is blocked for agent definition {shown}."
            )),
        ));
    }
    for name in [
        "_agent_workspace_dir",
        "_agent_workspace_epic_dir",
        "_agent_workspace_persistent",
        "_agent_workspace_definition",
    ] {
        rows.push((
            call(
                "mcp__gobby__set_variable",
                json!({"name": name, "value": 1}),
                json!({"_agent_type": "quartz"}),
            ),
            refused(&format!(
                "Native set_variable may not rebind the agent workspace '{name}'."
            )),
        ));
    }
    for tool in [
        "mcp__gobby__set_variable",
        "mcp_gobby_set_variable",
        "gobby__set_variable",
        "set_variable",
    ] {
        rows.push((
            call(
                tool,
                json!({"name": "enforce_sample", "value": 1}),
                json!({}),
            ),
            refused(
                "Native set_variable may not change the reserved variable 'enforce_sample'. \
                 set_variable remains available for other permitted variables.",
            ),
        ));
        rows.push((
            call(tool, json!({"name": "sample_note", "value": 1}), json!({})),
            Err(DriverError::SeamUnavailable),
        ));
    }
    // Python's `!r` quotes a name that holds an apostrophe with double quotes.
    rows.push((
        call("set_variable", json!({"name": "enforce_it's"}), json!({})),
        refused(
            "Native set_variable may not change the reserved variable \"enforce_it's\". \
             set_variable remains available for other permitted variables.",
        ),
    ));
    rows.push((
        Call {
            session_id: None,
            ..call(
                "set_variable",
                json!({"name": "sample_note", "value": 1}),
                json!({}),
            )
        },
        refused("Native set_variable requires a resolved calling session."),
    ));
    assert_agent_answers(rows);
}

/// enforcement_checks.py:386-410, reserved_variables.py:26-84, step_tool_input.py:14-30: a write
/// named in the tool input may not touch a runtime-owned variable, whatever the block lists say.
#[test]
fn reserved_variable_write_is_refused() {
    let refused = |name: &str| {
        denied(&format!(
            "[workflow-runtime-variable]\n\
             Variable '{name}' is managed by the workflow runtime.\n\
             Abandon only this write to variable '{name}'; set_variable remains available for \
             other permitted variables. Continue with an allowed operation and do not retry this \
             variable write. Repeating an identical denial three times ends an autonomous run in \
             a terminal blocked state."
        ))
    };
    let mut rows = Vec::new();
    for name in [
        "_agent_type",
        "project_policy",
        "_authored_merge_commits",
        "_block_reasons_shown",
        "_handoff_turn_end_pending",
        "_agent_srt_socket_root",
        "consecutive_tool_blocks",
        "contested_terminal_expiry",
        "handoff_compact_continue_pending",
        "handoff_pull_pending",
        "native_terminal_hosted",
        "operator_claim_hold",
        "operator_dirty_path_approvals",
        "session_dirty_file_checkouts",
        "session_dirty_files",
        "session_unclaimed_edits",
        "git_operation_ownership",
        "_memory_task_review_records",
        "_memory_pending_task_reviews",
        "_memory_review_stop_delivered",
        "task_edited_file_checkouts",
        "grok_pending_briefing",
        "grok_pending_delivery",
        "grok_pending_turn_context",
        "listed_servers",
        "max_consecutive_blocked_tool_attempts",
        "open_tool_errors",
        "servers_listed",
        "step_workflow_complete",
        "_agent_early_exit_step",
        "tool_block_pending",
        "turn_interrupt_initiated",
        "unlocked_tools",
        "_agent_blocked_tools",
        "_agent_blocked_mcp_tools",
        "is_subagent",
        "subagent_count",
        "is_spawned_agent",
        "_agent_workspace_sample",
        "_last_blocked_sample",
        "edit_write_sample",
        "enforce_sample",
    ] {
        rows.push((
            call(
                CALL_TOOL,
                json!({"server_name": "notes", "tool_name": "set_variable", "arguments": {"name": name}}),
                json!({}),
            ),
            refused(name),
        ));
    }
    for name in ["sample_note", "Project_policy", "project_policy_note"] {
        rows.push((
            call(
                CALL_TOOL,
                json!({"server_name": "notes", "tool_name": "set_variable", "arguments": {"name": name}}),
                json!({}),
            ),
            Ok(None),
        ));
    }
    let reserved = || json!({"name": "project_policy"});
    for (tool, input, blocked) in [
        // Where the name may sit.
        (
            CALL_TOOL,
            json!({"tool_name": "set_variable", "arguments": {"variable": "project_policy"}}),
            true,
        ),
        (
            CALL_TOOL,
            json!({"tool_name": "set_variable", "arguments": {"name": "", "variable": "project_policy"}}),
            true,
        ),
        (
            CALL_TOOL,
            json!({"tool_name": "set_variable", "args": reserved()}),
            true,
        ),
        (
            CALL_TOOL,
            json!({"tool_name": "set_variable", "arguments": null, "args": reserved()}),
            true,
        ),
        (
            CALL_TOOL,
            json!({"tool_name": "set_variable", "arguments": "{\"name\": \"project_policy\"}"}),
            true,
        ),
        (
            CALL_TOOL,
            json!({"tool_name": "set_variable", "name": "project_policy"}),
            true,
        ),
        // The outer tool is not asked about.
        (
            "sample_wrapper",
            json!({"tool_name": "set_variable", "arguments": reserved()}),
            true,
        ),
        // Inputs that name no variable.
        (
            CALL_TOOL,
            json!({"tool_name": "set_variable", "arguments": reserved(), "args": reserved()}),
            false,
        ),
        (
            CALL_TOOL,
            json!({"tool_name": "set_variable", "arguments": "[1]"}),
            false,
        ),
        (
            CALL_TOOL,
            json!({"server_name": "notes", "tool_name": "set_variable", "name": "project_policy"}),
            false,
        ),
        (
            CALL_TOOL,
            json!({"server_name": "notes", "tool_name": "read_note", "arguments": reserved()}),
            false,
        ),
    ] {
        rows.push((
            call(tool, input, json!({})),
            if blocked {
                refused("project_policy")
            } else {
                Ok(None)
            },
        ));
    }
    rows.push((
        call(
            CALL_TOOL,
            json!({"tool_name": "set_variable", "arguments": reserved()}),
            json!({"_agent_type": "quartz", "_agent_blocked_tools": [CALL_TOOL]}),
        ),
        refused("project_policy"),
    ));
    assert_agent_answers(rows);
}

/// step_tool_input.py:23-28: a variable write whose argument text does not decode has no answer, so
/// the call cannot pass unchecked. Python decodes every text here except the truncated one, which
/// it reads as no arguments and admits. Other tools' argument text is not read.
#[test]
fn undecodable_variable_write_has_no_answer() {
    let nested = format!("{}{}", "[".repeat(200), "]".repeat(200));
    let mut texts = vec!["{".to_owned()];
    for value in ["NaN", "Infinity", "-Infinity", "1e999", nested.as_str()] {
        for name in ["project_policy", "sample_note"] {
            texts.push(format!(r#"{{"name": "{name}", "value": {value}}}"#));
        }
    }
    let mut rows = Vec::new();
    for text in texts {
        for key in ["arguments", "args"] {
            for (tool, answer) in [
                ("set_variable", Err(DriverError::InputUnavailable)),
                ("read_note", Ok(None)),
            ] {
                let mut input = json!({"server_name": "notes", "tool_name": tool});
                input[key] = json!(text);
                rows.push((call(CALL_TOOL, input, json!({})), answer));
            }
        }
    }
    assert_agent_answers(rows);
}

/// enforcement_checks.py:412-438, block_batching.py:39-66: a provider-native subagent may not
/// drive a terminal. The payload's agent id decides; without one, Claude's call is the parent's
/// and every other CLI's follows the session flag.
#[test]
fn native_subagent_may_not_control_a_terminal() {
    let refused = |target: &str| {
        denied(&format!(
            "[operator-tool-enforcement]\n\
             MCP tool '{target}' is blocked for subagents: terminal control belongs to the \
             session that spawned them.\n\
             Use gobby-agents:send_message for cross-session coordination. Do not retry this \
             call; repeating an identical denial three times ends an autonomous run in a \
             terminal blocked state."
        ))
    };
    let mut rows = Vec::new();
    for (source, identity, flagged, blocked) in [
        (
            SessionSource::Claude,
            json!({"agent_id": "a1"}),
            false,
            true,
        ),
        (
            SessionSource::Claude,
            json!({"subagent_id": "a1"}),
            false,
            true,
        ),
        (SessionSource::Claude, json!({"agent_id": 7}), true, false),
        (SessionSource::Claude, json!({}), true, false),
        (SessionSource::Codex, json!({"agent_id": "a1"}), false, true),
        (SessionSource::Codex, json!({"agent_id": ""}), true, true),
        (SessionSource::Codex, json!({}), true, true),
        (SessionSource::Codex, json!({}), false, false),
    ] {
        let mut row = Call {
            source,
            ..proxied("panes", TERMINAL_TOOL, json!({"is_subagent": flagged}))
        };
        let data = row.data.as_object_mut().expect("fixture data");
        data.extend(identity.as_object().expect("fixture identity").clone());
        rows.push((
            row,
            if blocked {
                refused("panes:steer_pane")
            } else {
                Ok(None)
            },
        ));
    }
    let subagent = |tool: &str, input: Value, variables: Value| {
        let mut row = call(tool, input, variables);
        row.data["agent_id"] = json!("a1");
        row
    };
    rows.extend([
        // The class of the tool decides, and only for a proxy call.
        (
            subagent(
                CALL_TOOL,
                json!({"server_name": "panes", "tool_name": "list_panes"}),
                json!({}),
            ),
            Ok(None),
        ),
        (
            subagent(
                TERMINAL_TOOL,
                json!({"tool_name": TERMINAL_TOOL}),
                json!({}),
            ),
            Ok(None),
        ),
        (
            subagent(CALL_TOOL, json!({"tool_name": TERMINAL_TOOL}), json!({})),
            refused(":steer_pane"),
        ),
        // It answers ahead of the agent's own lists.
        (
            subagent(
                CALL_TOOL,
                json!({"server_name": "panes", "tool_name": TERMINAL_TOOL}),
                json!({"_agent_type": "quartz", "_agent_blocked_tools": [CALL_TOOL]}),
            ),
            refused("panes:steer_pane"),
        ),
    ]);
    assert_agent_answers(rows);
}

/// enforcement_checks.py:448-470, blocking.py:139-146: the native block list compares canonical
/// proxy names, beats the discovery exemption and yields only to an admitted base-merge write.
#[test]
fn agent_native_block_list_is_enforced() {
    let refused = |tool: &str| {
        agent_denied(
            "quartz",
            &format!("Tool '{tool}' is blocked for the 'quartz' agent."),
        )
    };
    let mut rows = Vec::new();
    for (listed, tool, blocked) in [
        ("Edit", "Edit", true),
        ("Edit", "edit", false),
        ("Edit", "Write", false),
        ("mcp__gobby__get_variable", "get_variable", true),
        ("mcp__gobby__get_variable", "mcp_gobby_get_variable", true),
        ("get_variable", "gobby__get_variable", true),
        ("mcp__gobby__sample", "mcp_gobby_sample", true),
        ("mcp__gobby__sample", "sample", false),
        ("ToolSearch", "ToolSearch", true),
        ("mcp__gobby__list_tools", "list_tools", true),
    ] {
        rows.push((
            call(
                tool,
                json!({}),
                json!({"_agent_type": "quartz", "_agent_blocked_tools": [listed]}),
            ),
            if blocked { refused(tool) } else { Ok(None) },
        ));
    }
    for (tool, blocked) in [("Edit", false), ("Write", false), ("Bash", true)] {
        rows.push((
            Call {
                base_merge_write: true,
                ..call(
                    tool,
                    json!({}),
                    json!({"_agent_type": "quartz", "_agent_blocked_tools": ["Edit", "Write", "Bash"]}),
                )
            },
            if blocked { refused(tool) } else { Ok(None) },
        ));
    }
    rows.push((
        call("Edit", json!({}), json!({"_agent_blocked_tools": ["Edit"]})),
        agent_denied("unknown", "Tool 'Edit' is blocked for the 'unknown' agent."),
    ));
    rows.push((
        call(
            "Edit",
            json!({}),
            json!({"_agent_type": null, "_agent_blocked_tools": ["Edit"]}),
        ),
        agent_denied("None", "Tool 'Edit' is blocked for the 'None' agent."),
    ));
    assert_agent_answers(rows);
}

/// enforcement_checks.py:472-527, :940-949: the MCP block list applies to a proxy call, by exact
/// `server:tool` or `server:*`. Discovery and terminal control pass, and an unreadable input is
/// refused because its target is unknown.
#[test]
fn agent_mcp_block_list_is_enforced() {
    let lists =
        |patterns: Value| json!({"_agent_type": "quartz", "_agent_blocked_mcp_tools": patterns});
    let refused = |target: &str| {
        agent_denied(
            "quartz",
            &format!("MCP tool '{target}' is blocked for the 'quartz' agent."),
        )
    };
    let mut rows = Vec::new();
    for (pattern, server, tool, blocked) in [
        ("notes:erase", "notes", "erase", true),
        ("notes:erase", "notes", "read_note", false),
        ("notes:erase", "Notes", "erase", false),
        ("notes:*", "notes", "erase", true),
        ("notes:*", "notes-archive", "erase", false),
        ("notes:er*", "notes", "erase", false),
        ("notes:*", "notes", "list_tools", false),
        ("notes:*", "notes", "get_skill", false),
        ("notes:*", "notes", "get_variable", true),
        ("notes:*", "notes", TERMINAL_TOOL, false),
        ("notes:*", "", "erase", false),
        ("notes:*", "notes", "", false),
    ] {
        rows.push((
            proxied(server, tool, lists(json!([pattern]))),
            if blocked {
                refused(&format!("{server}:{tool}"))
            } else {
                Ok(None)
            },
        ));
    }
    for (tool, blocked) in [
        ("mcp_gobby_call_tool", true),
        ("gobby__call_tool", true),
        ("call_tool", true),
        ("sample_wrapper", false),
        ("ToolSearch", false),
        ("mcp__gobby__get_tool_schema", false),
    ] {
        rows.push((
            call(
                tool,
                json!({"server_name": "notes", "tool_name": "erase"}),
                lists(json!(["notes:*"])),
            ),
            if blocked {
                refused("notes:erase")
            } else {
                Ok(None)
            },
        ));
    }
    let unreadable = |tool: &str, variables: Value| Call {
        data: json!({
            "tool_name": tool,
            "tool_input_error": {"field": "tool_input", "code": "invalid_json"},
        }),
        ..call(tool, json!(null), variables)
    };
    rows.extend([
        (
            unreadable(CALL_TOOL, lists(json!(["notes:erase"]))),
            agent_denied(
                "quartz",
                "call_tool arguments arrived as undecodable JSON, so the MCP target can't be \
                 checked against the 'quartz' agent's MCP block-list.",
            ),
        ),
        (
            unreadable("sample_wrapper", lists(json!(["notes:erase"]))),
            Ok(None),
        ),
        (
            unreadable(CALL_TOOL, json!({"_agent_blocked_tools": ["Edit"]})),
            Ok(None),
        ),
        (unreadable(CALL_TOOL, json!({})), Ok(None)),
    ]);
    assert_agent_answers(rows);
}

/// enforcement_checks.py:440-443: a falsy list blocks nothing. Any other value that is not a list
/// of names cannot be checked, so the call has no answer; Python compares what it can iterate.
#[test]
fn malformed_agent_block_list_has_no_answer() {
    let mut rows = Vec::new();
    for list in ["_agent_blocked_tools", "_agent_blocked_mcp_tools"] {
        for (value, answer) in [
            (json!(null), Ok(None)),
            (json!(""), Ok(None)),
            (json!(false), Ok(None)),
            (json!(0), Ok(None)),
            (json!({}), Ok(None)),
            (json!([]), Ok(None)),
            (json!("Edit"), Err(DriverError::InputUnavailable)),
            (json!({"Edit": true}), Err(DriverError::InputUnavailable)),
            (json!(["Edit", 7]), Err(DriverError::InputUnavailable)),
            (json!(true), Err(DriverError::InputUnavailable)),
        ] {
            let mut variables = json!({"_agent_type": "quartz"});
            variables[list] = value;
            rows.push((call("Read", json!({}), variables), answer));
        }
    }
    assert_agent_answers(rows);
}
