//! The step's tool policy (`src/gobby/workflows/engine/enforcement_checks.py:543-897`).

#[path = "support/driver_cases.rs"]
pub mod driver_cases;
#[path = "support/stored_seat.rs"]
pub mod stored_seat;

use driver_cases::event;
use gobby_workflows::condition::HelperError;
use gobby_workflows::engine::driver::{DriverError, PassProject};
use gobby_workflows::engine::lifecycle::{EnforcementDenial, EnforcementInput};
use gobby_workflows::engine::step_tools::{
    ActiveStep, BoundTask, StepOutcome, StepRules, ToolList, check,
};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookEventType, SessionSource};
use serde_json::{Map, Value, json};
use stored_seat::{CALLER, PROJECT, StoredSeat};
use uuid::Uuid;

const CALL_TOOL: &str = "mcp__gobby__call_tool";
const SET_VARIABLE: &str = "mcp__gobby__set_variable";
const END_RUN: &str = "gobby-agents:end_agent_run";
/// The one terminal-control tool these tests declare.
const TERMINAL_TOOL: &str = "steer_pane";
const BLOCKED: &str = "\nThis capability is unavailable for the rest of the 'polish' step. Abandon \
    this call, continue with an allowed operation, and do not retry the same blocked tool in this \
    step. Repeating an identical denial three times ends an autonomous run in a terminal blocked \
    state.";
const ADMIT: Answer = Ok(StepOutcome::Admit);

type Answer = Result<StepOutcome, DriverError>;

#[derive(Debug)]
struct Call {
    data: Value,
    rules: StepRules,
    stored: StoredSeat,
}

/// A call whose stored state cannot be read, so an answer comes from the call and the step alone.
fn call(tool: &str, input: Value, rules: StepRules) -> Call {
    Call {
        data: json!({"tool_name": tool, "tool_input": input}),
        rules,
        stored: StoredSeat::unreadable(),
    }
}

/// A proxy call with this stored state.
fn proxied(target: &str, arguments: Value, rules: StepRules, stored: StoredSeat) -> Call {
    let (server, tool) = target.split_once(':').expect("server:tool");
    let input = json!({"server_name": server, "tool_name": tool, "arguments": arguments});
    Call {
        stored,
        ..call(CALL_TOOL, input, rules)
    }
}

/// The stored state of a session without a row or a run.
fn plain() -> StoredSeat {
    StoredSeat::default()
}

/// The stored state of a session whose run is bound to its own task.
fn bound(closed: bool) -> StoredSeat {
    StoredSeat {
        task: Some(BoundTask {
            id: Uuid::from_u128(40).to_string(),
            project_id: PROJECT.to_string(),
            seq_num: Some(40),
            path: None,
            closed,
            claimed_by: None,
        }),
        ..plain()
    }
}

fn step() -> StepRules {
    StepRules {
        name: "polish".to_owned(),
        ..StepRules::default()
    }
}

fn names(list: &[&str]) -> Vec<String> {
    list.iter().map(ToString::to_string).collect()
}

fn native(allowed: &[&str]) -> StepRules {
    StepRules {
        allowed_tools: ToolList::Only(names(allowed)),
        ..step()
    }
}

fn mcp(allowed: &[&str]) -> StepRules {
    StepRules {
        allowed_mcp_tools: ToolList::Only(names(allowed)),
        ..step()
    }
}

fn idle(rules: StepRules) -> StepRules {
    StepRules {
        idle: true,
        ..rules
    }
}

/// A refusal under the rule name core.py:588 finalizes every step check with.
fn denied(detail: &str) -> Answer {
    Ok(StepOutcome::Deny(EnforcementDenial {
        rule_name: "step-tool-enforcement",
        reason: format!("Rule enforced by Gobby: [step-enforcement:quartz/polish]\n{detail}"),
    }))
}

fn unlisted(tool: &str, allowed: &str) -> Answer {
    denied(&format!(
        "Tool '{tool}' is not allowed in the 'polish' step.\nAllowed tools: {allowed}{BLOCKED}"
    ))
}

fn blocked(tool: &str) -> Answer {
    denied(&format!(
        "Tool '{tool}' is blocked in the 'polish' step.{BLOCKED}"
    ))
}

/// Checks every row and reports all of them, at the calling test's line. The event carries no
/// tool data, so an answer can only come from the current `data`.
#[track_caller]
fn assert_answers(rows: Vec<(Call, Answer)>) {
    let classes = ToolClassPolicy::new([TERMINAL_TOOL]);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("test runtime");
    let variables = Map::new();
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (mut call, answer) in rows {
        let case = format!("{call:?}");
        let mut hook = event(SessionSource::Claude);
        hook.event_type = HookEventType::BeforeTool;
        let active = ActiveStep {
            agent_name: "quartz".to_owned(),
            rules: call.rules,
        };
        let input = EnforcementInput {
            event: &hook,
            session_id: Some(CALLER),
            project: PassProject::Project(PROJECT),
            tool_classes: &classes,
            data: call.data.as_object().expect("fixture data"),
            variables: &variables,
        };
        let checked = runtime.block_on(check(&mut call.stored, input, &active));
        actual.push((case.clone(), checked));
        expected.push((case, answer));
    }
    assert_eq!(actual, expected);
}

/// :556-559, :590-594, :634-696: the allowlist, then the block list, over canonical names.
/// Discovery passes both, and the one neutral tool passes the allowlist alone.
#[test]
fn native_lists_restrict_the_step() {
    let blocking = |tools: &[&str]| StepRules {
        blocked_tools: names(tools),
        ..step()
    };
    let poll = "get_command_or_subagent_output";
    let mut rows = Vec::new();
    for (tool, rules, answer) in [
        ("Edit", step(), ADMIT),
        ("Edit", native(&["Read", "Edit"]), ADMIT),
        (
            "Edit",
            native(&["Read", "Grep"]),
            unlisted("Edit", "Read, Grep"),
        ),
        ("edit", native(&["Edit"]), unlisted("edit", "Edit")),
        ("Edit", native(&[]), unlisted("Edit", "")),
        ("Edit", blocking(&["Edit"]), blocked("Edit")),
        (
            "Edit",
            StepRules {
                blocked_tools: names(&["Edit"]),
                ..native(&["Edit"])
            },
            blocked("Edit"),
        ),
        (CALL_TOOL, native(&["Read"]), unlisted(CALL_TOOL, "Read")),
        ("call_tool", blocking(&[CALL_TOOL]), blocked("call_tool")),
        ("init_project", native(&["mcp__gobby__init_project"]), ADMIT),
        (
            "mcp_gobby_init_project",
            blocking(&["init_project"]),
            blocked("mcp_gobby_init_project"),
        ),
        (
            "sample_js_repl",
            native(&["Read"]),
            denied(&format!(
                "Tool 'sample_js_repl' is not allowed in the 'polish' step.\n\
                 Allowed tools: Read\n\
                 Tool 'sample_js_repl' is an execution wrapper. Call mcp__gobby__call_tool \
                 directly instead of the wrapper.{BLOCKED}"
            )),
        ),
        (poll, native(&["Read"]), ADMIT),
        (poll, blocking(&[poll]), blocked(poll)),
        ("ToolSearch", blocking(&["ToolSearch"]), ADMIT),
        ("search_tool", native(&[]), ADMIT),
        ("list_tools", blocking(&["list_tools"]), ADMIT),
        ("get_variable", native(&[]), ADMIT),
        ("get_variable", idle(native(&[])), ADMIT),
    ] {
        rows.push((call(tool, json!({}), rules), answer));
    }
    assert_answers(rows);
}

/// :561-588: a native write to a runtime-owned name is refused whatever the lists say. Any other
/// native write passes them.
#[test]
fn native_runtime_variable_write_is_refused() {
    let refused = |name: &str| {
        denied(&format!(
            "Variable '{name}' is managed by the step workflow runtime.\n\
             Abandon only this write to variable '{name}' in the 'polish' step; set_variable \
             remains available for other permitted variables. Continue with an allowed operation \
             and do not retry this variable write. Repeating an identical denial three times ends \
             an autonomous run in a terminal blocked state."
        ))
    };
    assert_answers(vec![
        (
            call(SET_VARIABLE, json!({"name": "project_policy"}), native(&[])),
            refused("project_policy"),
        ),
        (
            call("set_variable", json!({"variable": "_agent_type"}), step()),
            refused("_agent_type"),
        ),
        (
            call(SET_VARIABLE, json!({"name": "sample_note"}), native(&[])),
            ADMIT,
        ),
    ]);
}

/// idle_declaration.py:135-175: an idle step holds native set_variable to its allowlist, except
/// the caller declaring itself idle, in session scope, on its own session.
#[test]
fn idle_step_admits_only_its_own_declaration() {
    let caller = CALLER.to_string();
    let declare = |value: Value, target: &str| json!({"name": "seat_idle", "value": value, "session_id": target});
    let scoped = |scope: Value| json!({"name": "seat_idle", "value": true, "session_id": "#12", "scope": scope});
    let write = |input: Value, rules: StepRules, stored: StoredSeat| Call {
        stored,
        ..call(SET_VARIABLE, input, idle(rules))
    };
    let mut rows = Vec::new();
    for (input, admitted) in [
        (declare(json!(true), &caller), true),
        (declare(json!(" True "), "#12"), true),
        (declare(json!(1), &caller), false),
        (declare(json!(false), &caller), false),
        (declare(json!(true), "#13"), false),
        (declare(json!(true), "#99"), false),
        (declare(json!(true), "abc"), false),
        (declare(json!(true), ""), false),
        (json!({"name": "seat_idle", "value": true}), false),
        (scoped(json!("session")), true),
        (scoped(json!("step")), false),
        (scoped(json!(null)), false),
        (
            json!({"name": "sample_note", "value": true, "session_id": "#12"}),
            false,
        ),
    ] {
        rows.push((
            write(input, native(&["Read"]), StoredSeat::operator()),
            if admitted {
                ADMIT
            } else {
                unlisted(SET_VARIABLE, "Read")
            },
        ));
    }
    let own = || declare(json!(true), &caller);
    let note = json!({"name": "sample_note"});
    let shut = StepRules {
        blocked_tools: names(&["set_variable"]),
        ..step()
    };
    rows.extend([
        (
            write(own(), native(&["Read"]), plain()),
            unlisted(SET_VARIABLE, "Read"),
        ),
        (
            write(note, native(&["set_variable"]), StoredSeat::unreadable()),
            ADMIT,
        ),
        (
            write(own(), shut, StoredSeat::operator()),
            blocked(SET_VARIABLE),
        ),
    ]);
    assert_answers(rows);
}

/// :596-632: ending the run passes every list. Outside a step that grants it, the call must list
/// blockers unless the run's task is closed, and the step it leaves is recorded.
#[test]
fn ending_the_run_stays_reachable() {
    let left = || Ok(StepOutcome::EarlyExit(Some("polish".to_owned())));
    let in_order = || Ok(StepOutcome::EarlyExit(None));
    let unexplained = || {
        denied(
            "An exit outside the exit step must list blockers. Call `end_agent_run` with \
             `blockers` from step 'polish'.",
        )
    };
    let shut = || StepRules {
        allowed_tools: ToolList::Only(names(&["Read"])),
        blocked_tools: names(&[CALL_TOOL]),
        blocked_mcp_tools: names(&[END_RUN]),
        ..mcp(&["notes:*"])
    };
    let stuck = || json!({"blockers": ["stuck"]});
    let unreadable = StoredSeat::unreadable;
    let mut rows = Vec::new();
    for (arguments, rules, stored, answer) in [
        (json!({}), step(), unreadable(), in_order()),
        (json!({}), mcp(&[END_RUN]), unreadable(), in_order()),
        (
            json!({}),
            mcp(&["gobby-agents:*"]),
            unreadable(),
            in_order(),
        ),
        (json!({}), shut(), bound(true), in_order()),
        (json!({}), shut(), bound(false), unexplained()),
        (json!({"blockers": []}), shut(), plain(), unexplained()),
        (stuck(), shut(), plain(), left()),
        (stuck(), shut(), bound(false), left()),
        (json!(stuck().to_string()), shut(), plain(), left()),
        (
            json!("{"),
            shut(),
            plain(),
            Err(DriverError::InputUnavailable),
        ),
    ] {
        rows.push((proxied(END_RUN, arguments, rules, stored), answer));
    }
    assert_answers(rows);
}

/// A failed read refuses the call; it is never a missing task or session. An exception on the
/// target alone is an answer: the reference names no single session (`abc` above).
#[test]
fn unreadable_step_state_is_a_typed_error() {
    let mut rows = Vec::new();
    for (failure, error) in [
        (HelperError::Deadline, DriverError::DeadlineExceeded),
        (HelperError::Cancelled, DriverError::DeadlineExceeded),
        (HelperError::Seam, DriverError::SeamUnavailable),
        (HelperError::UnavailableReader, DriverError::SeamUnavailable),
        (HelperError::Exception, DriverError::SeamUnavailable),
    ] {
        let failing = |read: &'static str| StoredSeat {
            failures: [(read, failure)].into(),
            ..StoredSeat::operator()
        };
        rows.push((
            proxied(END_RUN, json!({}), mcp(&[]), failing("task")),
            Err(error),
        ));
        for read in ["session", "target"] {
            if (read, failure) == ("target", HelperError::Exception) {
                continue;
            }
            let declaration = json!({"name": "seat_idle", "value": true, "session_id": "#12"});
            rows.push((
                Call {
                    stored: failing(read),
                    ..call(SET_VARIABLE, declaration, idle(native(&["Read"])))
                },
                Err(error),
            ));
        }
    }
    assert_answers(rows);
}
