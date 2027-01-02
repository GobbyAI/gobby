//! The step's tool policy (`src/gobby/workflows/engine/enforcement_checks.py:543-897`).

#[path = "support/driver_cases.rs"]
pub mod driver_cases;
#[path = "support/stored_seat.rs"]
pub mod stored_seat;

use driver_cases::event;
use gobby_core::hook_ledger::EpochScope;
use gobby_sessions::variables::RESERVED_PREFIXES;
use gobby_workflows::condition::value::Value as ConditionValue;
use gobby_workflows::condition::{Args, HelperError, HelperFuture};
use gobby_workflows::engine::RuleHelpers;
use gobby_workflows::engine::driver::{DriverError, PassProject};
use gobby_workflows::engine::lifecycle::{DenialRecord, EnforcementDenial, EnforcementInput};
use gobby_workflows::engine::pass::{CheckoutHelpers, HelperContext, HelperHost};
use gobby_workflows::engine::step_tools::{
    ActiveStep, BoundTask, StepOutcome, StepRules, ToolList, check,
};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookEventType, SessionSource};
use gobby_workflows::seams::memory::ScriptedCheckout;
use gobby_workflows::seams::{CheckoutReads, LocalCheckout};
use serde_json::{Value, json};
use stored_seat::{CALLER, PROJECT, StoredSeat, TASK};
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
    project: PassProject,
    rules: StepRules,
    stored: StoredSeat,
    /// The session's variables, then the step instance's.
    variables: [Value; 2],
    /// The delivery directory of the lent checkout reads, if any are lent. It can be empty.
    checkout: Option<String>,
    /// Helpers the host binds besides its own, and answers with true.
    bound: &'static [&'static str],
    /// Check with the production host in place of the fixture's.
    rule_helpers: bool,
}

/// A call whose stored state cannot be read, so an answer comes from the call and the step alone.
fn call(tool: &str, input: Value, rules: StepRules) -> Call {
    Call {
        data: json!({"tool_name": tool, "tool_input": input}),
        metadata: json!({}),
        session: Some(CALLER),
        project: PassProject::Project(PROJECT),
        rules,
        stored: StoredSeat::unreadable(),
        variables: [json!({}), json!({})],
        checkout: None,
        bound: &[],
        rule_helpers: false,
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
    let fixture = HandlerHost {
        failure: call.stored.failures.get("helper").copied(),
        bound: call.bound,
    };
    let production = RuleHelpers::new();
    let host: &dyn HelperHost = if call.rule_helpers {
        &production
    } else {
        &fixture
    };
    let local = LocalCheckout::default();
    let mut node = ScriptedCheckout::default();
    let mut reads = call
        .checkout
        .as_deref()
        .map(|cwd| CheckoutReads::new(EpochScope::Local, cwd, &local, &mut node));
    let checkout = reads
        .as_mut()
        .map(|reads| reads as &mut dyn CheckoutHelpers);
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
        project: call.project,
        tool_classes: &classes,
        data: call.data.as_object().expect("fixture data"),
        variables: &session,
    };
    tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("test runtime")
        .block_on(check(&mut call.stored, host, checkout, input, &active))
}

/// A host for the rule helpers of a handler's `when`. `operator_session(name)` is whether the
/// variables hold `name`, and `spawner_admitted(value)` whether the tool input holds `value`.
/// `session_has_capability()` is true, or fails as the stored seat's `helper` failure says. Every
/// call of a `bound` name is true.
struct HandlerHost {
    failure: Option<HelperError>,
    bound: &'static [&'static str],
}

impl HelperHost for HandlerHost {
    fn rule_now(&self) -> Result<chrono::DateTime<chrono::Utc>, HelperError> {
        Err(HelperError::UnavailableReader)
    }

    fn has_function(&self, name: &str) -> bool {
        matches!(
            name,
            "operator_session" | "spawner_admitted" | "session_has_capability"
        ) || self.bound.contains(&name)
    }

    /// A handler's helpers see no event: any of its parts fails the call.
    fn call<'a>(
        &'a self,
        context: HelperContext<'a>,
        name: &'a str,
        args: Args,
    ) -> HelperFuture<'a> {
        let no_event = context.data.is_empty()
            && context.metadata.is_empty()
            && context.project_path.is_none();
        let result = match (name, args.positional.as_slice()) {
            ("operator_session", [ConditionValue::Str(variable)]) if no_event => {
                Ok(context.variables.contains_key(&**variable))
            }
            ("spawner_admitted", [ConditionValue::Str(value)]) if no_event => Ok(context
                .tool_input
                .is_some_and(|input| input.values().any(|held| held == &**value))),
            ("session_has_capability", []) if no_event => self.failure.map_or(Ok(true), Err),
            (name, _) if self.bound.contains(&name) => Ok(true),
            _ => Err(HelperError::Exception),
        };
        Box::pin(async move { result.map(ConditionValue::Bool) })
    }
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
            Ok(StepOutcome::Handled {
                end: Ok(target), ..
            }) => Ok(Some(target)),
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
        // `<project>#N` is `#N` when it names the project in scope.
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

/// A step with these before-call handlers, for `notes:erase` unless a handler names its own target.
fn before(handlers: Value, rules: StepRules) -> StepRules {
    let on_mcp_before = handlers
        .as_array()
        .expect("handlers")
        .iter()
        .map(|handler| {
            let mut fields = json!({"server": "notes", "tool": "erase"});
            let fields = fields.as_object_mut().expect("fields");
            fields.extend(handler.as_object().expect("handler").clone());
            fields.clone()
        })
        .collect();
    StepRules {
        on_mcp_before,
        ..rules
    }
}

/// A `notes:erase` call in a step with these handlers. The session's count is 2, and the step
/// instance's `mark` hides the session's.
fn erase(handlers: Value) -> Call {
    Call {
        variables: [
            json!({"count": 2, "names": ["reef", "cove"], "mark": "session"}),
            json!({"mark": "instance"}),
        ],
        ..proxied(
            "notes:erase",
            json!({"title": "Reef"}),
            before(handlers, step()),
            plain(),
        )
    }
}

fn write(variable: &str, value: Value) -> Value {
    json!({"variable": variable, "value": value})
}

fn writes(list: &[(&str, Value)]) -> Vec<(String, Value)> {
    list.iter()
        .map(|(name, value)| ((*name).to_owned(), value.clone()))
        .collect()
}

/// An admitted `notes:erase` whose handlers wrote these variables.
fn wrote(list: &[(&str, Value)]) -> Answer {
    Ok(StepOutcome::Handled {
        mcp_key: "notes:erase".to_owned(),
        writes: writes(list),
        end: Ok("mcp:notes:erase".to_owned()),
    })
}

/// A handler's refusal of `key` after these writes.
fn stopped(key: &str, list: &[(&str, Value)], reason: &str) -> Answer {
    Ok(StepOutcome::Handled {
        mcp_key: key.to_owned(),
        writes: writes(list),
        end: Err(EnforcementDenial {
            rule_name: "step-tool-enforcement",
            reason: format!("Rule enforced by Gobby: [step-enforcement:quartz/polish]\n{reason}"),
            record: DenialRecord {
                rule: "step-mcp-before-handler",
                target: format!("mcp:{}", key.to_lowercase()),
                mcp_key: Some(key.to_owned()),
            },
        }),
    })
}

/// The refusal of a `notes:erase` handler that gives no reason of its own.
fn stopped_by_default(list: &[(&str, Value)]) -> Answer {
    stopped(
        "notes:erase",
        list,
        "MCP tool 'notes:erase' is blocked by a workflow on_mcp_before handler.",
    )
}

/// :726-803, :870-889: a call that never reaches the step's before-call handlers is answered
/// without them, and so is a call that none of them names.
#[test]
fn call_that_skips_the_before_handlers_is_answered_without_them() {
    let handled = |target: &str, rules: StepRules| {
        let (server, tool) = target.split_once(':').expect("server:tool");
        let handler = json!({"server": server, "tool": tool, "action": "block"});
        before(json!([handler]), rules)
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
        (erase(handled("notes:scan", step()), plain()), ADMIT),
        (erase(handled("maps:erase", step()), plain()), ADMIT),
        (erase(handled("Notes:erase", step()), plain()), ADMIT),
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

/// enforcement_handlers.py:138-171: every handler of the call runs in order and reads what the
/// earlier ones wrote. A write covers the instance's value and the session's. A handler without
/// an action sets a variable, and an unknown action does nothing.
#[test]
fn before_handlers_write_in_order() {
    let mut rows = vec![
        (
            erase(json!([
                write("count", json!("vars.count + 1")),
                write("total", json!("variables.count + 1")),
                write("seen", json!("vars.mark")),
                write("mark", json!(9)),
                write("seen", json!("vars.mark")),
            ])),
            wrote(&[
                ("count", json!(3)),
                ("total", json!(4)),
                ("seen", json!("instance")),
                ("mark", json!(9)),
                ("seen", json!(9)),
            ]),
        ),
        // A handler for another tool takes no part.
        (
            erase(json!([
                {"tool": "scan", "variable": "other", "value": 1},
                write("sample_note", json!(1)),
            ])),
            wrote(&[("sample_note", json!(1))]),
        ),
        (
            erase(json!([{"variable": "sample_note"}])),
            wrote(&[("sample_note", json!(null))]),
        ),
    ];
    for action in [json!("set_variable"), json!(null), json!("")] {
        rows.push((
            erase(json!([{"action": action, "variable": "sample_note", "value": 1}])),
            wrote(&[("sample_note", json!(1))]),
        ));
    }
    for action in [json!("advance_seat"), json!("Block"), json!(7)] {
        rows.push((
            erase(json!([{"action": action, "variable": "sample_note", "value": 1}])),
            ADMIT,
        ));
    }
    assert_answers(rows);
}

/// enforcement_handlers.py:76-115, safe_evaluator.py:428-448: text that holds a marker of an
/// expression is evaluated with ten functions, and any other value is stored as it is. A value
/// that cannot be evaluated is skipped, and the next handler runs.
#[test]
fn before_handler_value_is_an_expression_only_with_a_marker() {
    let mut rows = Vec::new();
    for value in [
        json!("plain text"),
        json!("len of it"),
        json!("1+1"),
        json!("count"),
        json!("true"),
        json!(7),
        json!({"nested": "vars.count"}),
        json!(["vars.count"]),
    ] {
        rows.push((
            erase(json!([write("sample_note", value.clone())])),
            wrote(&[("sample_note", value)]),
        ));
    }
    for (source, value) in [
        ("vars.count", json!(2)),
        ("variables.count", json!(2)),
        ("tool_input.title", json!("Reef")),
        ("1 + 1", json!(2)),
        ("3 - 1", json!(2)),
        ("1 and 2", json!(2)),
        ("0 or 2", json!(2)),
        ("2 not in [1]", json!(true)),
        ("{'a': 2}.get('a')", json!(2)),
        ("len([1, 2])", json!(2)),
        ("int('2')", json!(2)),
        ("str(2)", json!("2")),
        ("bool(1)", json!(true)),
        (
            "isinstance(vars.names, list) and vars.names",
            json!(["reef", "cove"]),
        ),
    ] {
        rows.push((
            erase(json!([write("sample_note", json!(source))])),
            wrote(&[("sample_note", value)]),
        ));
    }
    for source in [
        "vars.count +",
        "vars.absent",
        "tool_output.title",
        // Rule helpers, which a `when` can call.
        "operator_session('count') or vars.count",
        "is_operator_tool('steer_pane') or vars.count",
    ] {
        rows.push((
            erase(json!([
                write("sample_note", json!(source)),
                write("later", json!(1)),
            ])),
            wrote(&[("later", json!(1))]),
        ));
    }
    assert_answers(rows);
}

/// enforcement_handlers.py:141-151, templating.py:359-395: a handler runs when its condition
/// holds or is empty. The condition calls the rule helpers, which see the variables and the inner
/// arguments, and no event. When it cannot be evaluated, a write is skipped and a block runs.
#[test]
fn before_handler_condition_decides() {
    let held = [
        json!(null),
        json!(""),
        json!(0),
        json!("true"),
        json!("vars.count == 2"),
        json!("variables.mark == 'instance'"),
        json!("len(vars.names) == 2"),
        json!("tool_input.title == 'Reef'"),
        json!(format!("session_id == '{CALLER}'")),
        json!("operator_session('names')"),
        json!("spawner_admitted('Reef')"),
        json!("session_has_capability()"),
        json!(format!("is_operator_tool('{TERMINAL_TOOL}')")),
        json!("assistant_response_matches_any(['anchor'])"),
    ];
    let failed = [
        // A rule condition can name a variable alone; a handler's cannot.
        json!("count == 2"),
        json!("event.data"),
        json!("vars.absent"),
        json!("vars.count =="),
        json!("sample_helper()"),
        json!(7),
        json!(["true"]),
    ];
    let with_response = |handlers: Value| {
        let mut call = erase(handlers);
        call.variables[0]["last_assistant_response"] = json!("Drop the anchor.");
        call
    };
    let set = |when: &Value| json!([{"when": when, "variable": "sample_note", "value": 1}]);
    let block = |when: &Value| json!([{"when": when, "action": "block"}]);
    let note = [("sample_note", json!(1))];
    let mut rows = Vec::new();
    for when in &held {
        rows.push((with_response(set(when)), wrote(&note)));
        rows.push((with_response(block(when)), stopped_by_default(&[])));
    }
    for when in [
        json!("false"),
        json!("vars.count == 3"),
        json!("operator_session('absent')"),
        json!("spawner_admitted('Cove')"),
        json!("is_operator_tool('erase')"),
        json!("assistant_response_matches_any(['rudder'])"),
    ] {
        rows.push((with_response(set(&when)), ADMIT));
        rows.push((with_response(block(&when)), ADMIT));
    }
    for when in &failed {
        rows.push((with_response(set(when)), ADMIT));
        rows.push((with_response(block(when)), stopped_by_default(&[])));
    }
    // A helper sees what an earlier handler wrote.
    rows.push((
        erase(json!([
            write("sample_note", json!(1)),
            {"when": "operator_session('sample_note')", "action": "block"},
        ])),
        stopped_by_default(&note),
    ));
    assert_answers(rows);
}

/// safe_evaluator.py:685-698: a handler's condition calls the helpers the rule pass answers itself.
/// A handler has no event, so no tool outcome is known and none failed.
#[test]
fn before_handler_condition_calls_the_rule_pass_helpers() {
    let block = |when: &str| erase(json!([{"when": when, "action": "block"}]));
    assert_answers(vec![
        (block("not tool_call_failed()"), stopped_by_default(&[])),
        (block("tool_call_failed()"), ADMIT),
    ]);
}

/// A handler's context holds no fact, so its condition sees no wait (templating.py:95-99).
#[test]
fn before_handler_condition_sees_no_wait() {
    let block = |when: String| erase(json!([{"when": when, "action": "block"}]));
    let mut rows = Vec::new();
    for helper in [
        "has_active_agent_wait",
        "has_active_coordination_wait",
        "has_durable_stop_wait",
    ] {
        rows.push((block(format!("{helper}()")), ADMIT));
        rows.push((block(format!("not {helper}()")), stopped_by_default(&[])));
    }
    assert_answers(rows);
}

/// A block handler, then a write, under the condition `when`, for a delivery from `cwd` when reads
/// are lent. `holds` is the condition's answer, or `None` when it cannot be evaluated.
fn conditional(
    when: &str,
    cwd: Option<&str>,
    holds: Option<bool>,
    adjust: impl Fn(&mut Call),
) -> [(Call, Answer); 2] {
    let call = |handlers: Value| {
        let mut call = erase(handlers);
        call.checkout = cwd.map(str::to_owned);
        adjust(&mut call);
        call
    };
    let blocked = match holds {
        Some(false) => ADMIT,
        Some(true) | None => stopped_by_default(&[]),
    };
    let written = match holds {
        Some(true) => wrote(&[("sample_note", json!(1))]),
        Some(false) | None => ADMIT,
    };
    [
        (call(json!([{"when": when, "action": "block"}])), blocked),
        (
            call(json!([{"when": when, "variable": "sample_note", "value": 1}])),
            written,
        ),
    ]
}

#[test]
fn before_handler_condition_reads_paths_written_this_turn() {
    const CALL: &str = "paths_written_this_turn('src/a.rs')";
    let written = json!(["src/a.rs"]);
    let mut rows = Vec::new();
    rows.extend(conditional(CALL, None, Some(true), |call| {
        call.variables[0]["turn_written_paths"] = written.clone();
    }));
    rows.extend(conditional(CALL, None, Some(false), |call| {
        call.variables[0]["turn_written_paths"] = written.clone();
        call.variables[1]["turn_written_paths"] = json!(["src/b.rs"]);
    }));
    rows.extend(conditional(
        "paths_written_this_turn('src/a.rs', ['src/a.rs'])",
        None,
        None,
        |call| {
            call.variables[0]["turn_written_paths"] = written.clone();
        },
    ));

    let call = erase(json!([
        {"when": format!("not {CALL}"), "variable": "before_write", "value": true},
        write("turn_written_paths", written.clone()),
        {"when": CALL, "variable": "after_write", "value": true},
    ]));
    rows.push((
        call,
        wrote(&[
            ("before_write", json!(true)),
            ("turn_written_paths", written),
            ("after_write", json!(true)),
        ]),
    ));
    assert_answers(rows);
}

/// A directory that holds the fixture project's marker, and its resolved path.
fn project_checkout() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().expect("temporary checkout");
    let root = dir.path().canonicalize().expect("absolute checkout path");
    std::fs::create_dir(root.join(".gobby")).expect("marker directory");
    let marker = json!({"id": PROJECT.to_string()}).to_string();
    std::fs::write(root.join(".gobby/project.json"), marker).expect("project marker");
    (dir, root)
}

/// condition_helpers_paths.py:74-99: a handler's condition matches write paths. The base of a
/// relative path and of a `./` pattern is the delivery's. Python takes it from the first argument,
/// which a handler can fill from text the agent wrote.
#[test]
fn before_handler_condition_matches_write_paths_from_the_delivery() {
    const WORK: &str = "/synthetic/work";
    let matching = |event: &str, path: &str, pattern: &str| {
        format!("write_paths_match({event}, {{'file_path': '{path}'}}, '{pattern}')")
    };
    let mut rows = Vec::new();
    for (event, path, pattern, cwd, holds) in [
        (
            "{}",
            "/synthetic/docs/a.md",
            "/synthetic/docs/.*",
            WORK,
            Some(true),
        ),
        (
            "{}",
            "/synthetic/docs/a.md",
            "/synthetic/other/.*",
            WORK,
            Some(false),
        ),
        (
            "None",
            "/synthetic/docs/a.md",
            "/synthetic/docs/.*",
            WORK,
            Some(true),
        ),
        (
            "{}",
            "~/fixture-docs/a.md",
            "~/fixture-docs/.*",
            WORK,
            Some(true),
        ),
        (
            "{}",
            "docs/a.md",
            "/synthetic/work/docs/.*",
            WORK,
            Some(true),
        ),
        // A relative path has no base without a delivery directory.
        ("{}", "docs/a.md", ".*", "", Some(false)),
        (
            "{'cwd': '/synthetic/other'}",
            "docs/a.md",
            ".*",
            "",
            Some(false),
        ),
        (
            "{'project_path': '/synthetic/other'}",
            "docs/a.md",
            ".*",
            "",
            Some(false),
        ),
        // The first argument does not move the base.
        (
            "{'cwd': '/synthetic/other'}",
            "docs/a.md",
            "/synthetic/work/docs/.*",
            WORK,
            Some(true),
        ),
        (
            "{'cwd': '/synthetic/other'}",
            "docs/a.md",
            "/synthetic/other/docs/.*",
            WORK,
            Some(false),
        ),
        (
            "{'tool_input': {'workdir': '/synthetic/other'}}",
            "docs/a.md",
            "/synthetic/work/docs/.*",
            WORK,
            Some(true),
        ),
        (
            "{'tool_input': {'cwd': '/synthetic/other'}}",
            "docs/a.md",
            "/synthetic/other/docs/.*",
            WORK,
            Some(false),
        ),
        // No verified project root.
        ("{}", "/synthetic/work/docs/a.md", "./docs/.*", WORK, None),
        (
            "{'project_path': '/synthetic/other'}",
            "/synthetic/other/docs/a.md",
            "./docs/.*",
            WORK,
            None,
        ),
        ("{}", "/synthetic/work/docs/a.md", "./docs/.*", "", None),
        // An empty first argument is an empty dict. Nonempty text or a nonempty list is an error.
        (
            "[]",
            "/synthetic/docs/a.md",
            "/synthetic/docs/.*",
            WORK,
            Some(true),
        ),
        (
            "'text'",
            "/synthetic/docs/a.md",
            "/synthetic/other/.*",
            WORK,
            None,
        ),
        (
            "['text']",
            "/synthetic/docs/a.md",
            "/synthetic/other/.*",
            WORK,
            None,
        ),
        // A handler has no event.
        (
            "event.data",
            "/synthetic/docs/a.md",
            "/synthetic/docs/.*",
            WORK,
            None,
        ),
    ] {
        let when = matching(event, path, pattern);
        rows.extend(conditional(&when, Some(cwd), holds, |_| {}));
    }
    rows.extend(conditional(
        "write_paths_match(pattern='/synthetic/work/docs/.*', \
         tool_input={'file_path': 'docs/a.md'}, \
         event_data={'cwd': '/synthetic/other', 'tool_input': {'cwd': '/synthetic/other'}})",
        Some(WORK),
        Some(true),
        |_| {},
    ));
    // The call's own arguments, which the agent writes.
    rows.extend(conditional(
        "write_paths_match(tool_input, tool_input, '/synthetic/work/docs/.*')",
        Some(WORK),
        Some(true),
        |call| {
            call.data["tool_input"]["arguments"] =
                json!({"cwd": "/synthetic/other", "file_path": "docs/a.md"});
        },
    ));

    let (_dir, root) = project_checkout();
    let root = root.to_str().expect("text path");
    for (event, path, holds) in [
        ("{}", "docs/a.md", true),
        ("{}", "src/a.md", false),
        ("{'project_path': '/synthetic/other'}", "docs/a.md", true),
        (
            "{'project_path': '/synthetic/other'}",
            "/synthetic/other/docs/a.md",
            false,
        ),
    ] {
        let when = matching(event, path, "./docs/.*");
        rows.extend(conditional(&when, Some(root), Some(holds), |_| {}));
    }
    // The checkout belongs to another project, or the call has none.
    for project in [
        PassProject::Project(Uuid::from_u128(78)),
        PassProject::GlobalOnly,
    ] {
        let when = matching("{}", "docs/a.md", "./docs/.*");
        rows.extend(conditional(&when, Some(root), None, |call| {
            call.project = project;
        }));
    }
    assert_answers(rows);
}

/// safe_evaluator.py:550: a handler's condition asks whether a navigation needs the code index. It
/// sees the variables with the writes so far, and its directories are the delivery's.
#[test]
fn before_handler_condition_judges_navigation_from_the_delivery() {
    const CALL: &str = "navigation_requires_index(vars.look)";
    let (_dir, root) = project_checkout();
    let status = std::process::Command::new("git")
        .args(["init", "--quiet", "--template="])
        .env_clear()
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("gitconfig"))
        .current_dir(&root)
        .status()
        .expect("fixture git init starts");
    assert!(status.success(), "fixture git init succeeds");
    std::fs::write(root.join(".gitignore"), "/ignored.rs\n").expect("fixture ignore file");
    let (source, ignored) = (root.join("source.rs"), root.join("ignored.rs"));
    for file in [&source, &ignored] {
        std::fs::write(file, "fn fixture() {}\n").expect("fixture source file");
    }
    let delivery = root.to_str().expect("text path");
    let look = |path: &std::path::Path, more: Value| {
        let mut look = json!({
            "canonical_code_navigation_action": "read",
            "canonical_file_paths": [path],
        });
        let fields = look.as_object_mut().expect("fixture look");
        fields.extend(more.as_object().expect("fixture fields").clone());
        look
    };
    let none = json!([]);
    let written = json!(["source.rs"]);
    let mut rows = Vec::new();
    for (look, written, cwd, holds) in [
        (look(&source, json!({})), &none, delivery, Some(true)),
        (json!({}), &none, delivery, Some(false)),
        (json!(null), &none, delivery, None),
        // A file written this turn needs no index. Its relative path starts at the delivery's
        // directory, and the argument does not move it.
        (look(&source, json!({})), &written, delivery, Some(false)),
        (
            look(&source, json!({"cwd": "/synthetic/other"})),
            &written,
            delivery,
            Some(false),
        ),
        (
            look(
                &source,
                json!({"tool_input": {"workdir": "/synthetic/other"}}),
            ),
            &written,
            delivery,
            Some(false),
        ),
        (
            look(&source, json!({"cwd": root})),
            &written,
            "/synthetic/work",
            Some(true),
        ),
        (
            look(&source, json!({"tool_input": {"cwd": root}})),
            &written,
            "",
            Some(true),
        ),
        // The delivery's project ignores the file, whatever project the argument names.
        (
            look(
                &ignored,
                json!({
                    "canonical_code_navigation_ignore_candidates": [ignored],
                    "project_path": "/synthetic/other",
                }),
            ),
            &none,
            delivery,
            Some(false),
        ),
        (
            look(
                &ignored,
                json!({
                    "canonical_code_navigation_ignore_candidates": [ignored],
                    "project_path": root,
                }),
            ),
            &none,
            "",
            Some(true),
        ),
    ] {
        rows.extend(conditional(CALL, Some(cwd), holds, |call| {
            call.variables[0]["look"] = look.clone();
            call.variables[0]["turn_written_paths"] = written.clone();
        }));
    }
    let mut after_write = erase(json!([
        write("turn_written_paths", written.clone()),
        {"when": CALL, "action": "block"},
        {"when": format!("not {CALL}"), "variable": "sample_note", "value": 1},
    ]));
    after_write.variables[0]["look"] = look(&source, json!({}));
    after_write.checkout = Some(delivery.to_owned());
    rows.push((
        after_write,
        wrote(&[("turn_written_paths", written), ("sample_note", json!(1))]),
    ));
    assert_answers(rows);
}

/// Only the lent reads answer the checkout helpers, and only for a condition. A host that binds the
/// names would see the first argument as the handler wrote it.
#[test]
fn before_handler_checkout_helpers_come_from_the_lent_reads_alone() {
    const MATCH: &str = "write_paths_match({}, {'file_path': '/synthetic/a.md'}, '/other/.*')";
    const LOOK: &str = "navigation_requires_index({})";
    let bound = |call: &mut Call| call.bound = &["write_paths_match", "navigation_requires_index"];
    let mut rows = Vec::new();
    for when in [MATCH, LOOK] {
        rows.extend(conditional(
            when,
            Some("/synthetic/work"),
            Some(false),
            bound,
        ));
        rows.extend(conditional(when, None, None, bound));
        rows.extend(conditional(when, None, None, |_| {}));
        let mut value = erase(json!([write(
            "sample_note",
            json!(format!("bool({when})"))
        )]));
        value.checkout = Some("/synthetic/work".to_owned());
        rows.push((value, ADMIT));
    }
    assert_answers(rows);
}

/// A `notes:erase` call in a session that loaded the `sewing` skill and its `hems` reference.
fn sewing(handlers: Value) -> Call {
    let mut call = erase(handlers);
    call.variables[0]["loaded_skills"] = json!(["sewing"]);
    call.variables[0]["loaded_skill_references"] = json!(["sewing:references/hems.md"]);
    call
}

/// Calls of `skill_loaded` and their answers in a `sewing` session.
const SKILL_CHECKS: [(&str, bool); 4] = [
    ("skill_loaded('sewing')", true),
    ("skill_loaded('sewing:references/hems.md')", true),
    ("skill_loaded('knitting')", false),
    ("skill_loaded('sewing:references/darts.md')", false),
];

/// safe_evaluator.py:428-448: a handler's condition asks whether a skill is loaded. It reads the
/// instance's ledger over the session's, with the writes so far.
#[test]
fn before_handler_condition_reads_the_loaded_skills() {
    let block = |when: &str| json!({"when": when, "action": "block"});
    let mut rows = Vec::new();
    for (check, loaded) in SKILL_CHECKS {
        let answer = if loaded {
            stopped_by_default(&[])
        } else {
            ADMIT
        };
        rows.push((sewing(json!([block(check)])), answer));
    }
    let mut hidden = sewing(json!([block("skill_loaded('sewing')")]));
    hidden.variables[1]["loaded_skills"] = json!(["knitting"]);
    rows.push((hidden, ADMIT));
    rows.push((
        sewing(json!([
            write("loaded_skills", json!(["knitting"])),
            block("skill_loaded('sewing')"),
            block("skill_loaded('knitting')"),
        ])),
        stopped_by_default(&[("loaded_skills", json!(["knitting"]))]),
    ));
    // A call without a name cannot be evaluated.
    rows.push((
        sewing(json!([block("skill_loaded()")])),
        stopped_by_default(&[]),
    ));
    assert_answers(rows);
}

/// safe_evaluator.py:428-448: a handler's value asks the same, over the same ledgers.
#[test]
fn before_handler_value_reads_the_loaded_skills() {
    let store = |source: &str| write("sample_note", json!(source));
    let mut rows = Vec::new();
    for (check, loaded) in SKILL_CHECKS {
        rows.push((
            sewing(json!([store(&format!("bool({check})"))])),
            wrote(&[("sample_note", json!(loaded))]),
        ));
    }
    let mut hidden = sewing(json!([store("bool(skill_loaded('sewing'))")]));
    hidden.variables[1]["loaded_skills"] = json!(["knitting"]);
    rows.push((hidden, wrote(&[("sample_note", json!(false))])));
    rows.push((
        sewing(json!([
            write("loaded_skills", json!(["knitting"])),
            store("bool(skill_loaded('knitting'))"),
        ])),
        wrote(&[
            ("loaded_skills", json!(["knitting"])),
            ("sample_note", json!(true)),
        ]),
    ));
    // The call alone holds no marker of an expression, and one without a name cannot be evaluated.
    rows.push((
        sewing(json!([store("skill_loaded('sewing')")])),
        wrote(&[("sample_note", json!("skill_loaded('sewing')"))]),
    ));
    rows.push((sewing(json!([store("bool(skill_loaded())")])), ADMIT));
    assert_answers(rows);
}

/// templating.py:383-395: a deadline in a condition refuses the call with a typed error, whatever
/// the handler does. Any other helper failure is a condition that cannot be evaluated.
#[test]
fn before_handler_helper_failure_is_judged_by_its_kind() {
    let mut rows = Vec::new();
    for (failure, deadline) in [
        (HelperError::Deadline, true),
        (HelperError::Cancelled, true),
        (HelperError::Seam, false),
        (HelperError::UnavailableReader, false),
        (HelperError::Exception, false),
    ] {
        let failing = |handler: Value| Call {
            stored: StoredSeat {
                failures: [("helper", failure)].into(),
                ..plain()
            },
            ..erase(json!([handler]))
        };
        let when = "session_has_capability()";
        let set = failing(json!({"when": when, "variable": "sample_note", "value": 1}));
        let block = failing(json!({"when": when, "action": "block"}));
        if deadline {
            rows.push((set, Err(DriverError::DeadlineExceeded)));
            rows.push((block, Err(DriverError::DeadlineExceeded)));
        } else {
            rows.push((set, ADMIT));
            rows.push((block, stopped_by_default(&[])));
        }
    }
    assert_answers(rows);
}

/// enforcement_handlers.py:173-194: a block refuses the call under its own reason or the default
/// one. Earlier writes stand, and later handlers do not run. Its record marks it as a refusal the
/// step does not count.
#[test]
fn before_handler_block_refuses_the_call() {
    let mut rows = vec![(
        erase(json!([
            write("sample_note", json!(1)),
            {"action": "block", "reason": "Keep the notes."},
            write("later", json!(2)),
            {"action": "block", "reason": "Never read."},
        ])),
        stopped(
            "notes:erase",
            &[("sample_note", json!(1))],
            "Keep the notes.",
        ),
    )];
    for reason in [json!(null), json!("")] {
        rows.push((
            erase(json!([{"action": "block", "reason": reason}])),
            stopped_by_default(&[]),
        ));
    }
    rows.push((
        erase(json!([{"action": "block", "reason": 7}])),
        stopped("notes:erase", &[], "7"),
    ));
    // The target is named as the call spells it and counted in lower case.
    let spelled = json!([{"server": "Notes", "tool": "Erase", "action": "block"}]);
    rows.push((
        proxied("Notes:Erase", json!({}), before(spelled, step()), plain()),
        stopped(
            "Notes:Erase",
            &[],
            "MCP tool 'Notes:Erase' is blocked by a workflow on_mcp_before handler.",
        ),
    ));
    assert_answers(rows);
}

/// enforcement_handlers.py:153-171, reserved_variables.py:88-129: a handler cannot write a
/// runtime-owned variable, and a write without a name is skipped. Python raises for a name that is
/// not text, once its value is evaluated.
#[test]
fn before_handler_cannot_write_a_runtime_variable() {
    let prefixed = format!("{}sample", RESERVED_PREFIXES[0]);
    let mut rows = Vec::new();
    for skipped in [
        write("project_policy", json!(1)),
        write(&prefixed, json!(1)),
        json!({"value": 1}),
        json!({"variable": null, "value": 1}),
        json!({"variable": 7, "value": "vars.absent"}),
    ] {
        rows.push((
            erase(json!([skipped, write("later", json!(1))])),
            wrote(&[("later", json!(1))]),
        ));
    }
    for ledger in [
        "task_edited_checkout_hashes",
        "task_edited_checkout_times",
        "task_live_edit_starts",
        "task_edited_file_times",
        "task_edited_file_checkouts_history",
        "task_edited_file_checkouts_history_started_at",
        "session_edited_files",
        "task_edited_files",
    ] {
        rows.push((
            erase(json!([write(ledger, json!({})), write("later", json!(1))])),
            wrote(&[("later", json!(1))]),
        ));
    }
    rows.push((
        erase(json!([write("", json!(1))])),
        wrote(&[("", json!(1))]),
    ));
    rows.push((
        erase(json!([{"variable": 7, "value": 1}])),
        Err(DriverError::InputUnavailable),
    ));
    assert_answers(rows);
}

/// step_tool_input.py:15-28: a handler reads the arguments of the inner call under either key, as
/// an object or as JSON text. Both keys, no arguments or another type read as empty. Python also
/// reads undecodable text as empty; native refuses the call.
#[test]
fn before_handler_reads_the_inner_arguments() {
    let reads = |arguments: Value| {
        let mut input = json!({"server_name": "notes", "tool_name": "erase"});
        let fields = input.as_object_mut().expect("input");
        fields.extend(arguments.as_object().expect("arguments").clone());
        let handler = write("seen", json!("tool_input.get('title', 'none')"));
        Call {
            stored: plain(),
            ..call(CALL_TOOL, input, before(json!([handler]), step()))
        }
    };
    let title = || json!({"title": "Reef"});
    let mut rows = Vec::new();
    for (arguments, seen) in [
        (json!({"arguments": title()}), "Reef"),
        (json!({"args": title()}), "Reef"),
        (json!({"arguments": null, "args": title()}), "Reef"),
        (json!({"arguments": title().to_string()}), "Reef"),
        (json!({"arguments": title(), "args": title()}), "none"),
        (json!({}), "none"),
        (json!({"arguments": [title()]}), "none"),
        (json!({"arguments": "[1]"}), "none"),
    ] {
        rows.push((reads(arguments), wrote(&[("seen", json!(seen))])));
    }
    rows.push((
        reads(json!({"arguments": "{"})),
        Err(DriverError::InputUnavailable),
    ));
    assert_answers(rows);
}

const TASK_TOOL: &str = "gobby-tasks:sample_tool";

/// A task tool call whose handler stores the `task_id` it reads.
fn task_call(reference: &Value, stored: StoredSeat) -> Call {
    let handler = json!({
        "server": "gobby-tasks",
        "tool": "sample_tool",
        "variable": "seen",
        "value": "tool_input.task_id",
    });
    proxied(
        TASK_TOOL,
        json!({"task_id": reference}),
        before(json!([handler]), step()),
        stored,
    )
}

/// A seat whose short task references cannot be read, which proves that a call reads none.
fn no_task_read(failure: HelperError) -> StoredSeat {
    StoredSeat {
        failures: [("task_id", failure)].into(),
        ..plain()
    }
}

/// step_tool_input.py:31-64: a handler reads a short `task_id` of a task tool as the task's ID, in
/// the wrapper's project or else the call's. A reference that names no task stays as sent.
#[test]
fn before_handler_reads_a_short_task_reference_as_its_task() {
    let saw = |target: &str, value: Value| {
        Ok(StepOutcome::Handled {
            mcp_key: target.to_owned(),
            writes: writes(&[("seen", value)]),
            end: Ok(format!("mcp:{target}")),
        })
    };
    let wrapped = |project_id: Value, project: PassProject, stored: StoredSeat| {
        let mut call = task_call(&json!("#7"), stored);
        call.data["tool_input"]["project_id"] = project_id;
        Call { project, ..call }
    };
    let here = PassProject::Project(PROJECT);
    let unread = || no_task_read(HelperError::Deadline);
    let (task, sent) = (json!(TASK.to_string()), json!("#7"));
    let mut rows = Vec::new();
    for reference in ["#7", "7", "3.7", "harbor#7"] {
        rows.push((
            task_call(&json!(reference), plain()),
            saw(TASK_TOOL, task.clone()),
        ));
    }
    for (call, value) in [
        (
            wrapped(json!("harbor"), PassProject::GlobalOnly, plain()),
            &task,
        ),
        (wrapped(json!(""), here, plain()), &task),
        (wrapped(json!("annex"), here, plain()), &sent),
        (wrapped(json!(7), here, unread()), &sent),
        (
            wrapped(json!(null), PassProject::GlobalOnly, unread()),
            &sent,
        ),
    ] {
        rows.push((call, saw(TASK_TOOL, value.clone())));
    }
    rows.push((
        task_call(&json!("#8"), plain()),
        saw(TASK_TOOL, json!("#8")),
    ));
    for reference in [json!(TASK.to_string()), json!(7)] {
        rows.push((task_call(&reference, unread()), saw(TASK_TOOL, reference)));
    }
    let elsewhere = proxied(
        "notes:erase",
        json!({"task_id": "#7"}),
        before(json!([write("seen", json!("tool_input.task_id"))]), step()),
        unread(),
    );
    rows.push((elsewhere, saw("notes:erase", sent)));
    // A condition's helpers read the task's ID too.
    let mut condition = task_call(&json!("#7"), plain());
    condition.rules.on_mcp_before[0].insert(
        "when".to_owned(),
        json!(format!("spawner_admitted('{TASK}')")),
    );
    rows.push((condition, saw(TASK_TOOL, task)));
    assert_answers(rows);
}

/// A failed task read refuses a call that a handler names. Without such a handler there is no read.
#[test]
fn unreadable_handler_task_is_a_typed_error() {
    let mut rows = Vec::new();
    for (failure, error) in [
        (HelperError::Deadline, DriverError::DeadlineExceeded),
        (HelperError::Cancelled, DriverError::DeadlineExceeded),
        (HelperError::Seam, DriverError::SeamUnavailable),
        (HelperError::UnavailableReader, DriverError::SeamUnavailable),
        (HelperError::Exception, DriverError::SeamUnavailable),
    ] {
        rows.push((task_call(&json!("#7"), no_task_read(failure)), Err(error)));
        let mut unhandled = task_call(&json!("#7"), no_task_read(failure));
        unhandled.rules.on_mcp_before[0].insert("tool".to_owned(), json!("other_tool"));
        rows.push((unhandled, ADMIT));
    }
    assert_answers(rows);
}

/// enforcement_handlers.py:196-198, enforcement_checks.py:891-919: a call its handlers let through
/// clears the count of its target, whether or not they wrote.
#[test]
fn call_past_its_before_handlers_clears_the_count_of_its_target() {
    let write_note = json!([{
        "server": "notes",
        "tool": "set_variable",
        "variable": "sample_note",
        "value": 1,
    }]);
    let cleared = |target: &str| Ok(Some(target.to_owned()));
    assert_counts(vec![
        (
            erase(json!([write("sample_note", json!(1))])),
            cleared("mcp:notes:erase"),
        ),
        (
            erase(json!([{"action": "sample"}])),
            cleared("mcp:notes:erase"),
        ),
        (
            proxied(
                "notes:set_variable",
                json!({"name": "Straße"}),
                before(write_note, step()),
                plain(),
            ),
            cleared("variable:strasse"),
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
                Err(error.clone()),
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
                Err(error.clone()),
            ));
        }
    }
    assert_answers(rows);
}

/// templating.py:292-301, :359-382: a handler's `when` sees the rule pass's helper set, so the
/// production host answers the argument helpers in the step check as it does in the pass. A name
/// outside Python's set fails there too: the block runs and the write is skipped (:369-371).
#[test]
fn production_host_answers_a_handler_condition() {
    let on_rule_helpers = |handlers: Value| Call {
        rule_helpers: true,
        ..erase(handlers)
    };
    let set = |when: &str| json!([{"when": when, "variable": "sample_note", "value": 1}]);
    let block = |when: &str| json!([{"when": when, "action": "block"}]);
    let validation = "is_validation_command('pytest')";
    let other = "is_validation_command('ls')";
    let unbound = "no_such_helper('#40')";
    assert_answers(vec![
        (
            on_rule_helpers(set(validation)),
            wrote(&[("sample_note", json!(1))]),
        ),
        (on_rule_helpers(set(other)), ADMIT),
        (on_rule_helpers(block(other)), ADMIT),
        (on_rule_helpers(block(validation)), stopped_by_default(&[])),
        (on_rule_helpers(set(unbound)), ADMIT),
        (on_rule_helpers(block(unbound)), stopped_by_default(&[])),
    ]);
}

/// safe_evaluator.py:560, time_windows.py:86-97: a handler's `when` reads the clock through
/// `time_in_windows`, which takes `datetime.now(UTC)` when no time is given. The two windows
/// cover the whole day, so the production clock holds at any time it is read.
#[test]
fn production_host_reads_the_clock_for_a_handler_condition() {
    let on_rule_helpers = |handlers: Value| Call {
        rule_helpers: true,
        ..erase(handlers)
    };
    let all_day = "time_in_windows([{'tz': 'UTC', 'start': '00:00', 'end': '12:00'}, \
                   {'tz': 'UTC', 'start': '12:00', 'end': '00:00'}])";
    assert_answers(vec![
        (
            on_rule_helpers(json!([{"when": all_day, "variable": "sample_note", "value": 1}])),
            wrote(&[("sample_note", json!(1))]),
        ),
        (
            on_rule_helpers(json!([{"when": all_day, "action": "block"}])),
            stopped_by_default(&[]),
        ),
    ]);
}

#[test]
fn before_handler_condition_reads_the_merged_tool_lease_ledger() {
    const CALL: &str = "is_tool_unlocked(variables.requested_tool)";
    let request = json!({"server_name": "fixture", "tool_name": "read"});
    let ledger = json!(["fixture:read"]);
    let with_lease = |call: &mut Call| {
        call.variables[0]["requested_tool"] = request.clone();
        call.variables[0]["unlocked_tools"] = ledger.clone();
    };
    let mut rows = Vec::new();
    rows.extend(conditional(CALL, None, Some(true), with_lease));
    rows.extend(conditional(CALL, None, Some(false), |call| {
        with_lease(call);
        call.variables[1]["unlocked_tools"] = json!(["fixture:write"]);
    }));
    rows.extend(conditional("is_tool_unlocked()", None, None, with_lease));
    assert_answers(rows);
}

#[test]
fn before_handler_condition_applies_the_selection_fence_without_a_project() {
    const CALL: &str = "pending_selection_fence_calls(variables.requested_task)";
    const ACTIVE: &str = "12345678-1234-4567-89ab-123456789abc";
    let inherited = |call: &mut Call| {
        call.variables[0]["requested_task"] = json!("#17");
        call.variables[0]["active_task_id"] = json!(ACTIVE);
        call.variables[0]["task_tool_bindings"] = json!({
            "other": {"task_id": "87654321-4321-4abc-8def-123456789abc", "pending": true, "fences_switch": true},
        });
    };
    let mut rows = Vec::new();
    rows.extend(conditional(CALL, None, Some(true), inherited));
    rows.extend(conditional(CALL, None, Some(false), |call| {
        inherited(call);
        call.variables[1]["requested_task"] = json!(ACTIVE);
    }));
    rows.extend(conditional(CALL, None, Some(false), |call| {
        inherited(call);
        call.variables[1]["task_tool_bindings"] = json!({});
    }));
    rows.extend(conditional(
        "pending_selection_fence_calls()",
        None,
        None,
        inherited,
    ));
    assert_answers(rows);
}

#[test]
fn before_handler_projection_is_empty_after_checking_arity() {
    let (_checkout, root) = project_checkout();
    std::fs::create_dir(root.join(".git")).expect("checkout marker");
    let cwd = root.to_str().expect("test checkout path");
    const EMPTY: &str = "projected_definition_pins({'file_path': 'tests/fixture.py', 'old_string': 'absent', 'new_string': 'value = 1'}) == []";
    let adjust = |call: &mut Call| call.project = PassProject::Project(PROJECT);
    let mut rows = Vec::new();
    rows.extend(conditional(EMPTY, Some(cwd), Some(true), adjust));
    rows.extend(conditional(
        "projected_definition_pins(None, None, None)",
        Some(cwd),
        None,
        adjust,
    ));
    assert_answers(rows);
}
