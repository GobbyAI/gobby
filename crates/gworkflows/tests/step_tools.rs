//! The step's tool policy (`src/gobby/workflows/engine/enforcement_checks.py:543-897`).

#[path = "support/driver_cases.rs"]
pub mod driver_cases;
#[path = "support/stored_seat.rs"]
pub mod stored_seat;

use driver_cases::event;
use gobby_workflows::condition::HelperError;
use gobby_workflows::engine::driver::{DriverError, PassProject};
use gobby_workflows::engine::lifecycle::{DenialRecord, EnforcementDenial, EnforcementInput};
use gobby_workflows::engine::step_tools::{
    ActiveStep, BoundTask, StepOutcome, StepRules, ToolList, check,
};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookEventType, SessionSource};
use serde_json::{Value, json};
use stored_seat::{CALLER, PROJECT, StoredSeat};
use uuid::Uuid;

const CALL_TOOL: &str = "mcp__gobby__call_tool";
const SET_VARIABLE: &str = "mcp__gobby__set_variable";
const END_RUN: &str = "gobby-agents:end_agent_run";
const CLAIM: &str = "gobby-tasks:claim_task";
/// The one terminal-control tool these tests declare.
const TERMINAL_TOOL: &str = "steer_pane";
const BLOCKED: &str = "\nThis capability is unavailable for the rest of the 'polish' step. Abandon \
    this call, continue with an allowed operation, and do not retry the same blocked tool in this \
    step. Repeating an identical denial three times ends an autonomous run in a terminal blocked \
    state.";
const ADMIT: Answer = Ok(StepOutcome::Admit { clears: None });
const OWN_CLAIM: Answer = Ok(StepOutcome::OwnClaim {
    clears: String::new(),
});

type Answer = Result<StepOutcome, DriverError>;

#[derive(Debug)]
struct Call {
    data: Value,
    metadata: Value,
    session: Option<Uuid>,
    rules: StepRules,
    stored: StoredSeat,
    /// The session's variables, then the step instance's.
    variables: [Value; 2],
}

/// A call whose stored state cannot be read, so an answer comes from the call and the step alone.
fn call(tool: &str, input: Value, rules: StepRules) -> Call {
    Call {
        data: json!({"tool_name": tool, "tool_input": input}),
        metadata: json!({}),
        session: Some(CALLER),
        rules,
        stored: StoredSeat::unreadable(),
        variables: [json!({}), json!({})],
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

/// A proxy call whose input did not decode, so it names no target.
fn undecodable(rules: StepRules) -> Call {
    Call {
        data: json!({
            "tool_name": CALL_TOOL,
            "tool_input_error": {"field": "tool_input", "code": "invalid_json"},
        }),
        stored: plain(),
        ..call(CALL_TOOL, json!(null), rules)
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
            project_name: Some("harbor".to_owned()),
            seq_num: Some(40),
            path: Some("12.40".to_owned()),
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

fn mcp_blocking(blocked: &[&str]) -> StepRules {
    StepRules {
        blocked_mcp_tools: names(blocked),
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
        record: DenialRecord::default(),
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

fn unlisted_mcp(target: &str, allowed: &str) -> Answer {
    denied(&format!(
        "MCP tool '{target}' is not allowed in the 'polish' step.\n\
         Allowed MCP tools: {allowed}{BLOCKED}"
    ))
}

fn blocked_mcp(target: &str) -> Answer {
    denied(&format!(
        "MCP tool '{target}' is blocked in the 'polish' step.{BLOCKED}"
    ))
}

fn runtime_variable(name: &str) -> Answer {
    denied(&format!(
        "Variable '{name}' is managed by the step workflow runtime.\n\
         Abandon only this write to variable '{name}' in the 'polish' step; set_variable remains \
         available for other permitted variables. Continue with an allowed operation and do not \
         retry this variable write. Repeating an identical denial three times ends an autonomous \
         run in a terminal blocked state."
    ))
}

/// The step's answer to one call. The event carries no tool data, so an answer can only come from
/// the current `data`.
fn answer_to(mut call: Call) -> Answer {
    let classes = ToolClassPolicy::new([TERMINAL_TOOL]);
    let mut hook = event(SessionSource::Claude);
    hook.event_type = HookEventType::BeforeTool;
    hook.metadata = call.metadata.as_object().expect("metadata").clone();
    let [session, instance] = call
        .variables
        .map(|variables| variables.as_object().expect("variables").clone());
    let active = ActiveStep {
        agent_name: "quartz".to_owned(),
        rules: call.rules,
        variables: instance,
    };
    let input = EnforcementInput {
        event: &hook,
        session_id: call.session,
        project: PassProject::Project(PROJECT),
        tool_classes: &classes,
        data: call.data.as_object().expect("fixture data"),
        variables: &session,
    };
    tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("test runtime")
        .block_on(check(&mut call.stored, input, &active))
}

/// Checks every row and reports all of them, at the calling test's line. What an answer counts is
/// left to `assert_counts`.
#[track_caller]
fn assert_answers(rows: Vec<(Call, Answer)>) {
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (call, answer) in rows {
        let case = format!("{call:?}");
        let checked = match answer_to(call) {
            Ok(StepOutcome::Admit { .. }) => ADMIT,
            Ok(StepOutcome::OwnClaim { .. }) => OWN_CLAIM,
            Ok(StepOutcome::Deny(denial)) => Ok(StepOutcome::Deny(EnforcementDenial {
                record: DenialRecord::default(),
                ..denial
            })),
            other => other,
        };
        actual.push((case.clone(), checked));
        expected.push((case, answer));
    }
    assert_eq!(actual, expected);
}

/// The target whose count an admitted call clears, or the record of a refusal.
type Counted = Result<Option<String>, DenialRecord>;

/// Checks what every row counts and reports all of them, at the calling test's line.
#[track_caller]
fn assert_counts(rows: Vec<(Call, Counted)>) {
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (call, counted) in rows {
        let case = format!("{call:?}");
        let checked = match answer_to(call) {
            Ok(StepOutcome::Admit { clears }) => Ok(clears),
            Ok(StepOutcome::OwnClaim { clears }) => Ok(Some(clears)),
            Ok(StepOutcome::Deny(denial)) => Err(denial.record),
            other => panic!("{case} counts nothing: {other:?}"),
        };
        actual.push((case.clone(), checked));
        expected.push((case, counted));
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
    let wrapper = |tool: &str| {
        denied(&format!(
            "Tool '{tool}' is not allowed in the 'polish' step.\n\
             Allowed tools: Read\n\
             Tool '{tool}' is an execution wrapper. Call mcp__gobby__call_tool directly instead \
             of the wrapper.{BLOCKED}"
        ))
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
            wrapper("sample_js_repl"),
        ),
        ("Cua_Repl", native(&["Read"]), wrapper("Cua_Repl")),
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

/// :561-588: a native write to a runtime-owned name is refused whatever the lists say, in an idle
/// step too. Any other native write passes them.
#[test]
fn native_runtime_variable_write_is_refused() {
    assert_answers(vec![
        (
            call(SET_VARIABLE, json!({"name": "project_policy"}), native(&[])),
            runtime_variable("project_policy"),
        ),
        (
            call(
                SET_VARIABLE,
                json!({"name": "project_policy"}),
                idle(native(&["set_variable"])),
            ),
            runtime_variable("project_policy"),
        ),
        (
            call("set_variable", json!({"variable": "_agent_type"}), step()),
            runtime_variable("_agent_type"),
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

/// :698-772, :805-834: a proxy call meets the native lists, then the MCP block list, then the MCP
/// allowlist, by exact `server:tool` or `server:*`. Discovery and terminal control pass both MCP
/// lists, and a call that names no target is left to the proxy to refuse.
#[test]
fn mcp_lists_restrict_the_step() {
    let steer = format!("notes:{TERMINAL_TOOL}");
    let mut rows = Vec::new();
    for (target, rules, answer) in [
        ("notes:erase", step(), ADMIT),
        ("notes:erase", mcp(&["notes:erase"]), ADMIT),
        ("notes:erase", mcp(&["notes:*"]), ADMIT),
        (
            "notes:erase",
            mcp(&["notes:er*", "maps:*"]),
            unlisted_mcp("notes:erase", "notes:er*, maps:*"),
        ),
        (
            "notes-old:erase",
            mcp(&["notes:*"]),
            unlisted_mcp("notes-old:erase", "notes:*"),
        ),
        ("notes:erase", mcp(&[]), unlisted_mcp("notes:erase", "")),
        (
            "notes:erase",
            mcp_blocking(&["notes:erase"]),
            blocked_mcp("notes:erase"),
        ),
        (
            "notes:erase",
            mcp_blocking(&["notes:*"]),
            blocked_mcp("notes:erase"),
        ),
        ("notes:erase", mcp_blocking(&["notes:read_note"]), ADMIT),
        (
            "notes:erase",
            StepRules {
                blocked_mcp_tools: names(&["notes:*"]),
                ..mcp(&["notes:erase"])
            },
            blocked_mcp("notes:erase"),
        ),
        ("notes:list_tools", mcp_blocking(&["notes:*"]), ADMIT),
        (steer.as_str(), mcp_blocking(&["notes:*"]), ADMIT),
        (":erase", mcp(&[]), ADMIT),
        ("notes:", mcp(&[]), ADMIT),
        (
            "notes:erase",
            native(&["Read"]),
            unlisted(CALL_TOOL, "Read"),
        ),
    ] {
        rows.push((proxied(target, json!({}), rules, plain()), answer));
    }
    let untargeted = || {
        denied(&format!(
            "call_tool arguments arrived as undecodable JSON, so the MCP target can't be checked \
             against the 'polish' step's MCP restrictions.{BLOCKED}"
        ))
    };
    rows.extend([
        (undecodable(mcp(&["notes:*"])), untargeted()),
        (undecodable(mcp_blocking(&["notes:erase"])), untargeted()),
        (undecodable(step()), ADMIT),
    ]);
    assert_answers(rows);
}

/// :836-868: a proxy write to a runtime-owned name is refused after the allowlist, even when the
/// call names no server.
#[test]
fn proxy_runtime_variable_write_is_refused() {
    const WRITE: &str = "notes:set_variable";
    let reserved = || json!({"name": "project_policy", "value": 1});
    let note = json!({"name": "sample_note"});
    assert_answers(vec![
        (
            proxied(WRITE, reserved(), step(), plain()),
            runtime_variable("project_policy"),
        ),
        (
            proxied(WRITE, reserved(), mcp(&["notes:erase"]), plain()),
            unlisted_mcp(WRITE, "notes:erase"),
        ),
        (
            proxied(":set_variable", reserved(), step(), plain()),
            runtime_variable("project_policy"),
        ),
        (proxied(WRITE, note, step(), plain()), ADMIT),
    ]);
}

/// :55-82, :797-803: handoff, memory and parent messages, and registered read-only tools, pass
/// the MCP allowlist. The block list still refuses them.
#[test]
fn exempt_mcp_calls_pass_the_allowlist() {
    const SEND: &str = "gobby-agents:send_message";
    let read_only = || StoredSeat {
        read_only: true,
        ..plain()
    };
    let mut rows = Vec::new();
    for target in [
        "gobby-sessions:set_handoff",
        "gobby-sessions:get_handoff",
        "gobby-sessions:feedback",
        "gobby-memory:search_memories",
        "gobby-memory:get_memory",
        "gobby-memory:review_task_memories",
    ] {
        rows.push((proxied(target, json!({}), mcp(&[]), plain()), ADMIT));
        rows.push((
            proxied(target, json!({}), mcp_blocking(&[target]), plain()),
            blocked_mcp(target),
        ));
    }
    for (arguments, admitted) in [
        (json!({}), true),
        (json!({"target": null}), true),
        (json!({"target": " Parent "}), true),
        (json!({"target": ""}), true),
        (json!({"target": "session"}), false),
        (json!({"target": 1}), false),
    ] {
        rows.push((
            proxied(SEND, arguments, mcp(&[]), plain()),
            if admitted {
                ADMIT
            } else {
                unlisted_mcp(SEND, "")
            },
        ));
    }
    rows.extend([
        (
            proxied(SEND, json!("{"), mcp(&[]), plain()),
            Err(DriverError::InputUnavailable),
        ),
        (
            proxied("notes:scan", json!({}), mcp(&[]), read_only()),
            ADMIT,
        ),
        (
            proxied(
                "notes:scan",
                json!({}),
                mcp_blocking(&["notes:scan"]),
                read_only(),
            ),
            blocked_mcp("notes:scan"),
        ),
    ]);
    assert_answers(rows);
}

/// :157-204, :774-795: claiming the run's own task passes the allowlist while the task is free or
/// already the caller's. A short reference is read in the wrapper's project, given by ID or name,
/// or else the call's, and counts only in that task's project. Its number may have leading zeros
/// (`storage/tasks/_id.py:59-67`), and `#N` may carry that project's name.
#[test]
fn claiming_the_runs_own_task_passes_the_allowlist() {
    let own = Uuid::from_u128(40).to_string();
    let elsewhere = Uuid::from_u128(78).to_string();
    let held = |claimed_by: Option<Uuid>| {
        let mut stored = bound(false);
        if let Some(task) = &mut stored.task {
            task.claimed_by = claimed_by.map(|id| id.to_string());
        }
        stored
    };
    // The run's task is in another project than the call.
    let foreign = || {
        let mut stored = bound(false);
        if let Some(task) = &mut stored.task {
            task.project_id = elsewhere.clone();
            task.project_name = Some("lantern".to_owned());
        }
        stored
    };
    // The run's task is in a deleted project.
    let mut unnamed = bound(false);
    if let Some(task) = &mut unnamed.task {
        task.project_name = None;
    }
    let named = |project: &str| Some(project.to_owned());
    let mut rows = Vec::new();
    for (reference, stored, project, admitted) in [
        (json!("#40"), foreign(), None, false),
        (json!("#40"), foreign(), Some(elsewhere.clone()), true),
        (json!(own), foreign(), None, true),
        (json!(own), held(None), None, true),
        (json!("#40"), held(None), None, true),
        (json!("40"), held(None), None, true),
        (json!("12.40"), held(None), None, true),
        (json!("#40"), held(Some(CALLER)), None, true),
        (json!("#40"), held(None), Some(PROJECT.to_string()), true),
        (json!(own), held(None), Some(elsewhere.clone()), true),
        (json!("#40"), held(None), Some(elsewhere.clone()), false),
        (json!("#41"), held(None), None, false),
        (json!(40), held(None), None, false),
        (json!(null), held(None), None, false),
        (json!("#40"), held(Some(Uuid::from_u128(13))), None, false),
        (json!("#40"), plain(), None, false),
        (json!("#040"), held(None), None, true),
        (json!("040"), held(None), None, true),
        (json!("#+40"), held(None), None, true),
        (json!("+40"), held(None), None, false),
        (json!("#4_0"), held(None), None, false),
        (json!("# 40"), held(None), None, false),
        (json!("012.40"), held(None), None, false),
        (json!("#040"), foreign(), None, false),
        (json!("#40"), held(None), named("harbor"), true),
        (json!("12.40"), held(None), named("harbor"), true),
        (json!("#40"), foreign(), named("lantern"), true),
        (json!("#40"), held(None), named("lantern"), false),
        // `<project>#N` is `#N` when it names the project in scope. Python compares it as raw text.
        (json!("harbor#40"), held(None), None, true),
        (json!("harbor#040"), held(None), None, true),
        (json!("harbor#40"), held(None), named("harbor"), true),
        (
            json!("lantern#40"),
            foreign(),
            Some(elsewhere.clone()),
            true,
        ),
        (json!("lantern#40"), held(None), None, false),
        (json!("lantern#40"), foreign(), None, false),
        (json!("harbor#40"), foreign(), None, false),
        (json!("harbor#40"), held(None), named("lantern"), false),
        (json!("harbor#40"), unnamed.clone(), None, false),
        (json!("#040"), unnamed, None, true),
        (json!("Harbor#40"), held(None), None, false),
        (json!("harbor#41"), held(None), None, false),
        (json!("harbor#4_0"), held(None), None, false),
        (json!("harbor40"), held(None), None, false),
        (json!("harbor#12.40"), held(None), None, false),
        (
            json!("harbor#40"),
            held(Some(Uuid::from_u128(13))),
            None,
            false,
        ),
    ] {
        let mut claim = proxied(CLAIM, json!({"task_id": reference}), mcp(&[]), stored);
        if let Some(project) = project {
            claim.data["tool_input"]["project_id"] = json!(project);
        }
        rows.push((
            claim,
            if admitted {
                OWN_CLAIM
            } else {
                unlisted_mcp(CLAIM, "")
            },
        ));
    }
    let reference = |task: &str| json!({"task_id": task});
    rows.extend([
        (
            proxied(CLAIM, reference("#40"), mcp_blocking(&[CLAIM]), held(None)),
            blocked_mcp(CLAIM),
        ),
        // The allowlist admits any claim, but the run's own claim keeps its mark.
        (
            proxied(CLAIM, reference("#40"), mcp(&[CLAIM]), held(None)),
            OWN_CLAIM,
        ),
        (
            proxied(CLAIM, reference("#41"), mcp(&[CLAIM]), held(None)),
            ADMIT,
        ),
    ]);
    assert_answers(rows);
}

/// Without a session there is no run, bound task or own session, so no exemption applies. Python
/// never reaches the check then (:367-368).
#[test]
fn call_without_a_session_has_no_exemption() {
    let anonymous = |call: Call| Call {
        session: None,
        ..call
    };
    let declaration = json!({"name": "seat_idle", "value": true, "session_id": "#12"});
    assert_answers(vec![
        (
            anonymous(Call {
                stored: StoredSeat::operator(),
                ..call(SET_VARIABLE, declaration, idle(native(&["Read"])))
            }),
            unlisted(SET_VARIABLE, "Read"),
        ),
        (
            anonymous(proxied(END_RUN, json!({}), mcp(&[]), bound(true))),
            denied(
                "An exit outside the exit step must list blockers. Call `end_agent_run` with \
                 `blockers` from step 'polish'.",
            ),
        ),
        (
            anonymous(proxied(
                CLAIM,
                json!({"task_id": "#40"}),
                mcp(&[]),
                bound(false),
            )),
            unlisted_mcp(CLAIM, ""),
        ),
    ]);
}

/// step_instances.py:45-59: a step its definition no longer has keeps the seat restricted, with
/// handoff and an explained exit still open.
#[test]
fn removed_step_stays_restricted() {
    let removed = || StepRules::removed("polish");
    let stuck = json!({"blockers": ["stuck"]});
    assert_answers(vec![
        (
            call("Edit", json!({}), removed()),
            unlisted("Edit", CALL_TOOL),
        ),
        (
            proxied("notes:erase", json!({}), removed(), plain()),
            unlisted_mcp("notes:erase", ""),
        ),
        (
            proxied("gobby-sessions:set_handoff", json!({}), removed(), plain()),
            ADMIT,
        ),
        (
            proxied(END_RUN, stuck, removed(), plain()),
            Ok(StepOutcome::EarlyExit(Some("polish".to_owned()))),
        ),
    ]);
}

/// :870-889: the step's own before-call handlers are not ported, so an admitted call that has one
/// gets no answer. A call that never reaches the handlers is answered without them.
#[test]
fn pending_before_handler_has_no_answer() {
    let handled = |target: &str, rules: StepRules| {
        let (server, tool) = target.split_once(':').expect("server:tool");
        let handler = json!({"server": server, "tool": tool, "action": "block"});
        StepRules {
            on_mcp_before: vec![handler.as_object().expect("handler").clone()],
            ..rules
        }
    };
    let erase =
        |rules: StepRules, stored: StoredSeat| proxied("notes:erase", json!({}), rules, stored);
    // The proxy's second check of one call skips the handlers alone.
    let duplicate = |rules: StepRules| Call {
        metadata: json!({"_mcp_proxy_duplicate_before_tool": true}),
        ..erase(rules, plain())
    };
    let read_only = StoredSeat {
        read_only: true,
        ..plain()
    };
    assert_answers(vec![
        (
            erase(handled("notes:erase", step()), plain()),
            Err(DriverError::SeamUnavailable),
        ),
        (erase(handled("notes:scan", step()), plain()), ADMIT),
        (erase(handled("maps:erase", step()), plain()), ADMIT),
        (
            erase(handled("notes:erase", mcp(&["maps:*"])), plain()),
            unlisted_mcp("notes:erase", "maps:*"),
        ),
        (erase(handled("notes:erase", step()), read_only), ADMIT),
        (duplicate(handled("notes:erase", step())), ADMIT),
        (
            duplicate(handled("notes:erase", mcp(&["maps:*"]))),
            unlisted_mcp("notes:erase", "maps:*"),
        ),
    ]);
}

/// A refusal in the step `name`. `note` follows the sentence that says how long it lasts.
fn refused_in(name: &str, text: &str, note: &str) -> Answer {
    Ok(StepOutcome::Deny(EnforcementDenial {
        rule_name: "step-tool-enforcement",
        reason: format!(
            "Rule enforced by Gobby: [step-enforcement:quartz/{name}]\n{text}\n\
             This capability is unavailable for the rest of the '{name}' step.{note} Abandon this \
             call, continue with an allowed operation, and do not retry the same blocked tool in \
             this step. Repeating an identical denial three times ends an autonomous run in a \
             terminal blocked state."
        ),
        record: DenialRecord::default(),
    }))
}

fn renamed(name: &str, rules: StepRules) -> StepRules {
    StepRules {
        name: name.to_owned(),
        ..rules
    }
}

/// enforcement_guidance.py:14-21: a refusal in the step named `claim` names the call that leaves it.
#[test]
fn claim_step_refusal_names_the_way_out() {
    let leave = " Call gobby-tasks:claim_task to leave claim.";
    let erase = |rules: StepRules| proxied("notes:erase", json!({}), rules, plain());
    assert_answers(vec![
        (
            call("Edit", json!({}), renamed("claim", native(&["Read"]))),
            refused_in(
                "claim",
                "Tool 'Edit' is not allowed in the 'claim' step.\nAllowed tools: Read",
                leave,
            ),
        ),
        (
            erase(renamed("claim", mcp_blocking(&["notes:*"]))),
            refused_in(
                "claim",
                "MCP tool 'notes:erase' is blocked in the 'claim' step.",
                leave,
            ),
        ),
        (
            erase(renamed("reclaim", mcp_blocking(&["notes:*"]))),
            refused_in(
                "reclaim",
                "MCP tool 'notes:erase' is blocked in the 'reclaim' step.",
                "",
            ),
        ),
    ]);
}

const GET_SKILL: &str = "gobby-skills:get_skill";
const ALL_LOADED: &str =
    "All skills declared for this step are loaded. Continue after it advances.";

fn load_one(skill: &str) -> String {
    format!(
        "Load and fully read the skill in its own outer tool result: \
         call_tool(\"gobby-skills\", \"get_skill\", {{\"name\":\"{skill}\"}}). Then continue."
    )
}

fn load_reference(identity: &str) -> String {
    format!(
        "Load and fully read the reference in its own outer tool result: \
         call_tool(\"gobby-skills\", \"get_skill\", {{\"names\":[\"{identity}\"]}}). Follow \
         page.next_cursor with only cursor until null; it is loaded once a page.completed lists \
         it. Then continue."
    )
}

/// `names` is the JSON list, without spaces.
fn load_several(names: &str) -> String {
    format!(
        "Load and fully read these instructions with one call, in its own outer tool result: \
         call_tool(\"gobby-skills\", \"get_skill\", {{\"names\":{names}}}). Follow \
         page.next_cursor with only cursor until null; each is loaded once a page.completed lists \
         it. Then continue."
    )
}

fn invalid(problem: &str) -> String {
    format!(
        "Invalid instruction requirement: {problem}. Correct the requirement before continuing."
    )
}

/// skill_load_guidance.py: a skill-loading step's allowlist refusal leads with the call that loads
/// what is still missing, and repeats it as guidance. The targets come from the step's handlers and
/// transitions, in the order the required list gives them.
#[test]
fn skill_step_refusal_names_the_missing_skills() {
    let on = |tool: &str, when: &str| json!({"server": "gobby-skills", "tool": tool, "when": when});
    let required = "all(skill_loaded(skill) for skill in vars.required_skills)";
    let none = json!({});
    let mut rows = Vec::new();
    for (handlers, transition, session, instance, lead, directive) in [
        // Literal targets. A required skill the step does not name stays out.
        (
            json!([
                on("get_skill", "tool_input.name == 'sewing'"),
                on("get_skill", "tool_input.name == \"quilting\""),
            ]),
            "true",
            json!({"required_skills": ["quilting", "sewing", "weaving"]}),
            none.clone(),
            "get_skill(names=[\"quilting\", \"sewing\"])\n",
            load_several(r#"["quilting","sewing"]"#),
        ),
        // A handler's value names the list; what is loaded stays out.
        (
            json!([{
                "server": "gobby-skills",
                "tool": "get_skill",
                "value": "all(skill in vars.get('loaded_skills', []) for skill in \
                          vars.required_skills)",
            }]),
            "true",
            json!({"required_skills": ["sewing", "quilting"], "loaded_skills": ["sewing"]}),
            none.clone(),
            "get_skill(name=\"quilting\")\n",
            load_one("quilting"),
        ),
        // The other list variable, with a repeated name and a value that is not text.
        (
            json!([]),
            "len(vars.additional_skills) == 0",
            json!({"additional_skills": ["weaving", 7, "weaving"]}),
            none.clone(),
            "get_skill(name=\"weaving\")\n",
            load_one("weaving"),
        ),
        // Read through `vars.get`, the same list declares nothing (skill_load_guidance.py:19-21).
        (
            json!([]),
            "len(vars.get(\"additional_skills\", [])) == 0",
            json!({"additional_skills": ["weaving"]}),
            none.clone(),
            "",
            load_one("<skill-name>"),
        ),
        // A file handler pairs each name with the path in its own clause.
        (
            json!([on(
                "get_skill_file",
                "(tool_input.name == 'sewing' and tool_input.path == 'references/hems.md') or \
                 (tool_input.name == 'quilting' and tool_input.path == 'references/blocks.md')",
            )]),
            "true",
            json!({"loaded_skills": ["sewing"]}),
            none.clone(),
            "get_skill(names=[\"sewing:references/hems.md\", \"quilting:references/blocks.md\"])\n",
            load_several(r#"["sewing:references/hems.md","quilting:references/blocks.md"]"#),
        ),
        // A reference counts as loaded in its own ledger alone.
        (
            json!([]),
            "skill_loaded('sewing:references/hems.md')",
            json!({"loaded_skills": ["sewing:references/hems.md"]}),
            none.clone(),
            "get_skill(names=[\"sewing:references/hems.md\"])\n",
            load_reference("sewing:references/hems.md"),
        ),
        (
            json!([]),
            "skill_loaded('sewing:references/hems.md')",
            json!({"loaded_skill_references": ["sewing:references/hems.md"]}),
            none.clone(),
            "",
            ALL_LOADED.to_owned(),
        ),
        // A named list declares targets even when it is missing.
        (
            json!([]),
            required,
            none.clone(),
            none.clone(),
            "",
            ALL_LOADED.to_owned(),
        ),
        // The instance's variables take precedence over the session's.
        (
            json!([]),
            required,
            json!({"required_skills": ["sewing"]}),
            json!({"required_skills": ["quilting"]}),
            "get_skill(name=\"quilting\")\n",
            load_one("quilting"),
        ),
        // Nothing declared: another server's handler names no skill to load.
        (
            json!([{
                "server": "notes",
                "tool": "get_skill",
                "when": "tool_input.name == 'sewing'",
            }]),
            "true",
            none.clone(),
            none.clone(),
            "",
            load_one("<skill-name>"),
        ),
        // The lead leaves out an identity that names nothing loadable; the guidance reports it.
        (
            json!([]),
            required,
            json!({"required_skills": ["sewing:hems.md"]}),
            none.clone(),
            "",
            invalid("Invalid reference path in instruction requirement: 'sewing:hems.md'"),
        ),
        (
            json!([]),
            required,
            json!({"required_skills": ["sewing:hems.md", "quilting"]}),
            none.clone(),
            "get_skill(name=\"quilting\")\n",
            format!(
                "{}\n{}",
                load_several(r#"["quilting"]"#),
                invalid("Invalid reference path in instruction requirement: 'sewing:hems.md'")
            ),
        ),
        // A lone plain name is quoted unchecked.
        (
            json!([]),
            required,
            json!({"required_skills": ["Fine Sewing"]}),
            none.clone(),
            "get_skill(name=\"Fine Sewing\")\n",
            load_one("Fine Sewing"),
        ),
        // Python's lead raises on this pair (instruction_requirements.py:117-120).
        (
            json!([]),
            required,
            json!({"required_skills": ["Fine Sewing", "quilting"]}),
            none.clone(),
            "get_skill(name=\"quilting\")\n",
            format!(
                "{}\n{}",
                load_several(r#"["quilting"]"#),
                invalid("Invalid skill name in instruction requirement: 'Fine Sewing'")
            ),
        ),
        (
            json!([]),
            required,
            json!({"required_skills": ["sewing:references/appliqué.md"]}),
            none.clone(),
            "get_skill(names=[\"sewing:references/appliqu\\u00e9.md\"])\n",
            load_reference("sewing:references/appliqu\\u00e9.md"),
        ),
    ] {
        let handlers = handlers.as_array().expect("handlers").iter();
        let rules = StepRules {
            on_mcp_success: handlers
                .map(|handler| handler.as_object().expect("handler").clone())
                .collect(),
            transitions: names(&[transition]),
            ..renamed("load_skill", mcp(&[GET_SKILL]))
        };
        rows.push((
            Call {
                variables: [session, instance],
                ..proxied("notes:erase", json!({}), rules, plain())
            },
            refused_in(
                "load_skill",
                &format!(
                    "{lead}MCP tool 'notes:erase' is not allowed in the 'load_skill' step.\n\
                     Allowed MCP tools: {GET_SKILL}\n\
                     During this skill-loading step:\n{directive}"
                ),
                "",
            ),
        ));
    }
    assert_answers(rows);
}

/// skill_load_guidance.py:70-81: the step's name and an allowed skill tool, by its exact name, make
/// a skill-loading step. Its block list refuses without the guidance.
#[test]
fn skill_guidance_belongs_to_skill_loading_steps() {
    let load_any = load_one("<skill-name>");
    let mut rows = Vec::new();
    for (name, allowed, guided) in [
        ("load_skill", GET_SKILL, true),
        ("load_required_skills", GET_SKILL, true),
        ("load_sewing_skill", "gobby-skills:get_skill_file", true),
        ("load_skill", "gobby-skills:*", false),
        ("load_skill", "notes:scan", false),
        ("load_notes", GET_SKILL, false),
        ("reload_skill", GET_SKILL, false),
    ] {
        let guidance = if guided {
            format!("\nDuring this skill-loading step:\n{load_any}")
        } else {
            String::new()
        };
        rows.push((
            proxied(
                "notes:erase",
                json!({}),
                renamed(name, mcp(&[allowed])),
                plain(),
            ),
            refused_in(
                name,
                &format!(
                    "MCP tool 'notes:erase' is not allowed in the '{name}' step.\n\
                     Allowed MCP tools: {allowed}{guidance}"
                ),
                "",
            ),
        ));
    }
    // The native allowlist guides too, with every MCP tool allowed.
    rows.push((
        call("Edit", json!({}), renamed("load_skills", native(&["Read"]))),
        refused_in(
            "load_skills",
            &format!(
                "Tool 'Edit' is not allowed in the 'load_skills' step.\nAllowed tools: Read\n\
                 During this skill-loading step:\n{load_any}"
            ),
            "",
        ),
    ));
    rows.push((
        proxied(
            "notes:erase",
            json!({}),
            renamed("load_skills", mcp_blocking(&["notes:*"])),
            plain(),
        ),
        refused_in(
            "load_skills",
            "MCP tool 'notes:erase' is blocked in the 'load_skills' step.",
            "",
        ),
    ));
    assert_answers(rows);
}

/// :572-579, :609-629, :649-664, :677-692, :709-719, :752-768, :814-830, :851-867: each refusal
/// names its rule and its target, casefolded. A refused MCP call is audited under the key it was
/// given, which a call without a server does not have.
#[test]
fn step_refusal_is_recorded_by_rule_and_target() {
    let record = |rule: &'static str, target: &str, mcp_key: Option<&str>| {
        Err(DenialRecord {
            rule,
            target: target.to_owned(),
            mcp_key: mcp_key.map(str::to_owned),
        })
    };
    let blocking = |tool: &str| StepRules {
        blocked_tools: names(&[tool]),
        ..step()
    };
    let reserved = || json!({"name": "enforce_Straße", "value": 1});
    let street = |rules: StepRules| proxied("Notes:Straße", json!({}), rules, plain());
    assert_counts(vec![
        (
            call("Straße", json!({}), native(&["Read"])),
            record("step-native-tool-allowlist", "tool:strasse", None),
        ),
        (
            call("mcp_gobby_init_project", json!({}), native(&["Read"])),
            record(
                "step-native-tool-allowlist",
                "tool:mcp__gobby__init_project",
                None,
            ),
        ),
        // An idle step's unlisted write is counted by its tool.
        (
            call(
                "set_variable",
                json!({"name": "sample_note"}),
                idle(native(&["Read"])),
            ),
            record(
                "step-native-tool-allowlist",
                "tool:mcp__gobby__set_variable",
                None,
            ),
        ),
        // The native lists refuse a proxy call without an MCP key.
        (
            street(native(&["Read"])),
            record(
                "step-native-tool-allowlist",
                "tool:mcp__gobby__call_tool",
                None,
            ),
        ),
        (
            call("Straße", json!({}), blocking("Straße")),
            record("step-native-tool-block", "tool:strasse", None),
        ),
        (
            call("init_project", json!({}), blocking("init_project")),
            record(
                "step-native-tool-block",
                "tool:mcp__gobby__init_project",
                None,
            ),
        ),
        (
            undecodable(mcp(&["notes:*"])),
            record(
                "step-mcp-tool-unavailable-input",
                "tool:mcp__gobby__call_tool",
                None,
            ),
        ),
        (
            street(mcp_blocking(&["Notes:*"])),
            record(
                "step-mcp-tool-block",
                "mcp:notes:strasse",
                Some("Notes:Straße"),
            ),
        ),
        (
            street(mcp(&["maps:*"])),
            record(
                "step-mcp-tool-allowlist",
                "mcp:notes:strasse",
                Some("Notes:Straße"),
            ),
        ),
        (
            call(SET_VARIABLE, reserved(), step()),
            record("step-runtime-variable", "variable:enforce_strasse", None),
        ),
        (
            proxied("Notes:set_variable", reserved(), step(), plain()),
            record(
                "step-runtime-variable",
                "variable:enforce_strasse",
                Some("Notes:set_variable"),
            ),
        ),
        (
            proxied(":set_variable", reserved(), step(), plain()),
            record("step-runtime-variable", "variable:enforce_strasse", None),
        ),
        (
            proxied(END_RUN, json!({}), mcp(&[]), plain()),
            record(
                "step-end-agent-run-blockers",
                "mcp:gobby-agents:end_agent_run",
                Some(END_RUN),
            ),
        ),
    ]);
}

/// :774-794, :870-872, :891-919: the run's own claim and a call every check admits clear the count
/// of their target. A call exempted on the way clears none. The proxy's second check clears one
/// only for the own claim and for a call that names no target.
#[test]
fn admitted_call_clears_the_count_of_its_target() {
    let second_check = |call: Call| Call {
        metadata: json!({"_mcp_proxy_duplicate_before_tool": true}),
        ..call
    };
    let own_claim = || proxied(CLAIM, json!({"task_id": "#40"}), mcp(&[]), bound(false));
    let listed = || idle(native(&["set_variable"]));
    let open = |target: &str, arguments: Value| proxied(target, arguments, step(), plain());
    let mut rows = Vec::new();
    for (call, target) in [
        (call("Edit", json!({}), step()), "tool:edit"),
        (
            call("Straße", json!({}), native(&["Straße"])),
            "tool:strasse",
        ),
        (
            call("mcp_gobby_init_project", json!({}), step()),
            "tool:mcp__gobby__init_project",
        ),
        // A write that meets an idle step's lists is counted by its variable.
        (
            Call {
                stored: StoredSeat::operator(),
                ..call(
                    SET_VARIABLE,
                    json!({"name": "seat_idle", "value": true, "session_id": "#12"}),
                    idle(native(&["Read"])),
                )
            },
            "variable:seat_idle",
        ),
        (
            call(SET_VARIABLE, json!({"name": "Straße"}), listed()),
            "variable:strasse",
        ),
        (
            call(
                SET_VARIABLE,
                json!({"name": "", "variable": "Sample_Note"}),
                listed(),
            ),
            "variable:sample_note",
        ),
        (
            call(SET_VARIABLE, json!({"name": 7}), listed()),
            "variable:7",
        ),
        (
            call(SET_VARIABLE, json!({}), listed()),
            "tool:mcp__gobby__set_variable",
        ),
        (open("Notes:Straße", json!({})), "mcp:notes:strasse"),
        (
            open("notes:set_variable", json!({"name": "Straße"})),
            "variable:strasse",
        ),
        (
            open(":set_variable", json!({"variable": "Sample_Note"})),
            "variable:sample_note",
        ),
        (
            open("notes:set_variable", json!({})),
            "mcp:notes:set_variable",
        ),
        // A call that names no target is counted by the proxy tool, on the second check too.
        (open(":erase", json!({})), "tool:mcp__gobby__call_tool"),
        (open("notes:", json!({})), "tool:mcp__gobby__call_tool"),
        (undecodable(step()), "tool:mcp__gobby__call_tool"),
        (
            second_check(open(":erase", json!({}))),
            "tool:mcp__gobby__call_tool",
        ),
        (own_claim(), "mcp:gobby-tasks:claim_task"),
        (second_check(own_claim()), "mcp:gobby-tasks:claim_task"),
    ] {
        rows.push((call, Ok(Some(target.to_owned()))));
    }
    for exempt in [
        call("ToolSearch", json!({}), step()),
        call("list_tools", json!({}), step()),
        call(SET_VARIABLE, json!({"name": "sample_note"}), step()),
        open("notes:list_tools", json!({})),
        open(&format!("notes:{TERMINAL_TOOL}"), json!({})),
        open("gobby-sessions:set_handoff", json!({})),
        open("gobby-agents:send_message", json!({})),
        proxied(
            "notes:scan",
            json!({}),
            step(),
            StoredSeat {
                read_only: true,
                ..plain()
            },
        ),
        second_check(open("notes:erase", json!({}))),
    ] {
        rows.push((exempt, Ok(None)));
    }
    assert_counts(rows);
}

/// A failed read refuses the call; it is never a missing task, session or registration. An
/// exception on the target alone is an answer: the reference names no single session (`abc` above).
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
        for (target, arguments, read) in [
            (END_RUN, json!({}), "task"),
            (CLAIM, json!({"task_id": "#40"}), "task"),
            ("notes:scan", json!({}), "registration"),
        ] {
            rows.push((
                proxied(target, arguments, mcp(&[]), failing(read)),
                Err(error),
            ));
        }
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
