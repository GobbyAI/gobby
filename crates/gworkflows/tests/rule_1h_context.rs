//! What the rule pass hands a bound helper: the running variables, the event and the
//! caller's verified project path.

use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use gobby_core::hook_ledger::EpochScope;
use gobby_workflows::condition::rule_queries::{QueryFuture, TaskQueries, TaskRecord};
use gobby_workflows::condition::value::Value as ConditionValue;
use gobby_workflows::condition::{Args, Condition, HelperError, HelperFuture, Scope};
use gobby_workflows::definitions::{DefinitionsUnavailable, RuleTriggerEvent, StoredRule};
use gobby_workflows::engine::compiled::{
    CompiledRuleSource, CompiledRules, FunctionNames, RevisionVector, rule_functions,
};
use gobby_workflows::engine::pass::{
    HelperContext, HelperHost, Outcome, PassDriver, PassInput, PassOutcome,
};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::seams::memory::ScriptedCheckout;
use gobby_workflows::seams::{CheckoutReads, LocalCheckout};
use gobby_workflows::templates::Templates;
use serde_json::{Map, Value, json};
use uuid::Uuid;

const OBSERVE: &str = "observe_context";

#[cfg(unix)]
#[path = "support/helper_verdicts.rs"]
mod helper_verdicts;
#[path = "support/monolith_dispatch.rs"]
mod monolith_dispatch;
#[path = "support/path_dispatch.rs"]
mod path_dispatch;
#[path = "support/projected_definition_pins.rs"]
mod projected_definition_pins;
#[path = "support/remote_fetch_dispatch.rs"]
mod remote_fetch_dispatch;
#[path = "support/session_dispatch.rs"]
mod session_dispatch;
#[path = "support/task_dispatch.rs"]
mod task_dispatch;
#[path = "support/workspace_dispatch.rs"]
mod workspace_dispatch;
#[path = "support/wrapped_validation_command.rs"]
mod wrapped_validation_command;

struct Rows(Vec<StoredRule>);

impl CompiledRuleSource for Rows {
    fn revisions(
        &self,
    ) -> impl Future<Output = Result<RevisionVector, DefinitionsUnavailable>> + Send {
        std::future::ready(Ok(RevisionVector {
            rules: 1,
            agents: 1,
            step_workflows: 1,
        }))
    }

    fn load(
        &self,
        _triggers: &[RuleTriggerEvent],
        _project_id: Option<Uuid>,
    ) -> impl Future<Output = Result<Vec<StoredRule>, DefinitionsUnavailable>> + Send {
        std::future::ready(Ok(self.0.clone()))
    }
}

/// Records what each helper call was given.
#[derive(Default)]
struct Recorder(Mutex<Vec<Value>>);

impl HelperHost for Recorder {
    fn rule_now(&self) -> Result<DateTime<Utc>, HelperError> {
        Err(HelperError::UnavailableReader)
    }

    fn has_function(&self, name: &str) -> bool {
        name == OBSERVE
    }

    fn call<'a>(
        &'a self,
        context: HelperContext<'a>,
        _name: &'a str,
        _args: Args,
    ) -> HelperFuture<'a> {
        self.0.lock().unwrap().push(json!({
            "variables": context.variables,
            "data": context.data,
            "metadata": context.metadata,
            "tool_input": context.tool_input,
            "project_path": context.project_path,
        }));
        Box::pin(async { Ok(ConditionValue::Bool(true)) })
    }
}

fn map(value: Value) -> Map<String, Value> {
    value.as_object().expect("an object").clone()
}

/// Two rules: each calls the helper, and the first sets a variable between the calls.
fn rows() -> Rows {
    let rule = |id: u128, variable: &str| StoredRule {
        id: Uuid::from_u128(id),
        project_id: None,
        name: format!("sample-{id}"),
        priority: i32::try_from(id).expect("small id"),
        definition: Some(json!({
            "event": "before_tool",
            "mandatory": true,
            "when": format!("{OBSERVE}()"),
            "effects": [{"type": "set_variable", "variable": variable, "value": 7}],
        })),
        tags: Vec::new(),
        source: "installed".to_owned(),
    };
    Rows(vec![rule(1, "sample_first"), rule(2, "sample_second")])
}

async fn observed(data: Value, project_path: Option<&str>) -> Vec<Value> {
    let functions: FunctionNames = Arc::new(|name: &str| rule_functions(name) || name == OBSERVE);
    let driver = PassDriver::new(CompiledRules::new(functions, Arc::new(Templates::new())));
    let host = Recorder::default();
    let tool_classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let local = LocalCheckout::default();
    let mut node = ScriptedCheckout::new(std::iter::empty());
    let mut reads = CheckoutReads::new(EpochScope::Local, "", &local, &mut node);
    let input = PassInput {
        triggers: &[RuleTriggerEvent::BeforeTool],
        event_type: RuleTriggerEvent::BeforeTool.as_str(),
        project_id: None,
        project_path,
        data: &map(data),
        metadata: &map(json!({"sample_meta": 1})),
        variables: &map(json!({"sample_start": 1, "project_path": "/synthetic/variable"})),
        is_spawned_agent: false,
        agent: None,
        tool_classes: &tool_classes,
        host: &host,
        path_host: None,
        can_rewrite_input: false,
    };
    driver
        .evaluate(&rows(), &input, &mut reads, None, None)
        .await
        .expect("the pass completes");
    host.0.into_inner().unwrap()
}

#[tokio::test]
async fn a_later_helper_call_reads_variables_an_earlier_rule_set() {
    let calls = observed(json!({"tool_name": "Sample"}), None).await;

    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0]["variables"]["sample_start"], 1);
    assert_eq!(calls[0]["variables"].get("sample_first"), None);
    assert_eq!(calls[1]["variables"]["sample_start"], 1);
    assert_eq!(calls[1]["variables"]["sample_first"], 7);
}

#[tokio::test]
async fn a_helper_reads_the_event_and_its_tool_input() {
    let calls = observed(
        json!({"tool_name": "Sample", "tool_input": {"label": "one"}}),
        None,
    )
    .await;

    assert_eq!(calls[0]["data"]["tool_name"], "Sample");
    assert_eq!(calls[0]["metadata"], json!({"sample_meta": 1}));
    assert_eq!(calls[0]["tool_input"]["label"], "one");
}

#[tokio::test]
async fn an_event_without_a_tool_input_object_gives_none() {
    let calls = observed(json!({"sample_key": "text"}), None).await;

    assert_eq!(calls[0]["tool_input"], Value::Null);
}

#[tokio::test]
async fn the_project_path_is_the_callers_and_never_a_rule_variable() {
    let data = json!({"tool_name": "Sample"});
    let given = observed(data.clone(), Some("/synthetic/checkout")).await;
    let absent = observed(data, None).await;

    assert_eq!(given[0]["project_path"], "/synthetic/checkout");
    assert_eq!(absent[0]["project_path"], Value::Null);
}

fn skill_rule(id: u128, condition: Option<&str>, effects: Value) -> StoredRule {
    let mut definition = json!({
        "event": "before_tool",
        "mandatory": true,
        "effects": effects,
    });
    if let Some(condition) = condition {
        definition["when"] = json!(condition);
    }
    StoredRule {
        id: Uuid::from_u128(id),
        project_id: None,
        name: format!("instruction-fixture-{id}"),
        priority: i32::try_from(id).expect("small id"),
        definition: Some(definition),
        tags: Vec::new(),
        source: "installed".to_owned(),
    }
}

#[tokio::test]
async fn rule_conditions_and_messages_use_the_admitted_event_project() {
    let project = Uuid::from_u128(42);
    let foreign = Uuid::from_u128(43);
    let condition = format!("event.project_id == '{project}'");
    let rows = vec![
        skill_rule(
            1,
            Some(&condition),
            json!([{
                "type": "block",
                "when": condition,
                "reason": "Project {{ event.project_id }}",
            }]),
        ),
        skill_rule(
            2,
            Some("event.project_id is None"),
            json!([{"type": "block", "reason": "No admitted project"}]),
        ),
    ];
    let data = map(json!({"tool_name": "Sample", "project_id": foreign}));
    let variables = map(json!({"event": {"project_id": foreign}}));
    let host = Recorder::default();
    let bound = context_pass(rows.clone(), &variables, &data, Some(project), &host).await;
    let unbound = context_pass(rows, &variables, &data, None, &host).await;

    assert_eq!(bound.gates.len(), 1);
    assert_eq!(bound.gates[0].reason, format!("Project {project}"));
    assert_eq!(unbound.gates.len(), 1);
    assert_eq!(unbound.gates[0].reason, "No admitted project");
}

async fn skill_pass(rules: Vec<StoredRule>, variables: &Map<String, Value>) -> PassOutcome {
    let host = Recorder::default();
    let outcome = context_pass(rules, variables, &Map::new(), None, &host).await;
    assert!(host.0.into_inner().unwrap().is_empty());
    outcome
}

async fn context_pass(
    rules: Vec<StoredRule>,
    variables: &Map<String, Value>,
    data: &Map<String, Value>,
    project_id: Option<Uuid>,
    host: &dyn HelperHost,
) -> PassOutcome {
    let driver = PassDriver::new(CompiledRules::new(
        Arc::new(rule_functions),
        Arc::new(Templates::new()),
    ));
    let tool_classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let local = LocalCheckout::default();
    let mut node = ScriptedCheckout::new(std::iter::empty());
    let mut reads = CheckoutReads::new(EpochScope::Local, "", &local, &mut node);
    let input = PassInput {
        triggers: &[RuleTriggerEvent::BeforeTool],
        event_type: RuleTriggerEvent::BeforeTool.as_str(),
        project_id,
        project_path: None,
        data,
        metadata: &Map::new(),
        variables,
        is_spawned_agent: false,
        agent: None,
        tool_classes: &tool_classes,
        host,
        path_host: None,
        can_rewrite_input: false,
    };
    driver
        .evaluate(&Rows(rules), &input, &mut reads, None, None)
        .await
        .expect("rule fixture pass completes")
}

async fn assert_tool_input_block_reason(data: Value, reason: &str, expected: &str) {
    let rule = skill_rule(1, None, json!([{"type": "block", "reason": reason}]));
    let outcome = context_pass(
        vec![rule],
        &Map::new(),
        &map(data),
        None,
        &Recorder::default(),
    )
    .await;
    assert_eq!(outcome.outcome, Outcome::Block);
    assert_eq!(outcome.gates.len(), 1);
    assert_eq!(outcome.gates[0].reason, expected);
}

const INVALID_TOOL_INPUT_REASON: &str = "tool input unavailable (invalid_json in args): resend the call with its complete arguments as a JSON object.";

fn marked_tool_input() -> Value {
    json!({
        "tool_input_error": {"field": "args", "code": "invalid_json"},
        "args": "malformed payload that must never appear in the reason"
    })
}

#[tokio::test]
async fn tool_input_reason_renders_the_unavailable_marker() {
    assert_tool_input_block_reason(
        marked_tool_input(),
        "Denied: {{ tool_input }}",
        INVALID_TOOL_INPUT_REASON,
    )
    .await;
}

#[tokio::test]
async fn tool_input_reason_reports_the_marker_with_a_scoped_helper() {
    assert_tool_input_block_reason(
        marked_tool_input(),
        "{% if is_tool_unlocked('fixture:read') %}Unlocked{% endif %}Denied: {{ tool_input['path'] }}",
        INVALID_TOOL_INPUT_REASON,
    )
    .await;
}

#[tokio::test]
async fn tool_input_reason_reports_a_non_object() {
    assert_tool_input_block_reason(
        json!({"tool_input": 42}),
        "Denied: {{ tool_input.path }}",
        "tool input unavailable (non_object in tool_input): resend the call with its complete arguments as a JSON object.",
    )
    .await;
}

#[tokio::test]
async fn tool_input_reason_reports_unavailable_length() {
    assert_tool_input_block_reason(
        marked_tool_input(),
        "Denied: {{ tool_input | length }}",
        INVALID_TOOL_INPUT_REASON,
    )
    .await;
}

#[tokio::test]
async fn tool_input_reason_leaves_unused_unavailable_input_lazy() {
    assert_tool_input_block_reason(marked_tool_input(), "{{ 'Denied' }}", "Denied").await;
}

#[tokio::test]
async fn tool_input_reason_renders_an_available_object() {
    assert_tool_input_block_reason(
        json!({"tool_input": {"path": "fixture.txt"}}),
        "Denied: {{ tool_input.path }}",
        "Denied: fixture.txt",
    )
    .await;
}

#[derive(serde::Deserialize)]
struct LoadedSkillCase {
    label: String,
    name: Value,
    variables: Map<String, Value>,
    mode: String,
    python: Value,
}

#[tokio::test]
async fn skill_loaded_matches_python_instruction_ledgers() {
    let cases: Vec<LoadedSkillCase> =
        serde_json::from_str(include_str!("fixtures/rule_1h/skill_loaded.json"))
            .expect("Python skill_loaded oracle");
    let mut mismatches = Vec::new();
    for mut case in cases {
        let expression = match case.mode.as_str() {
            "positional" => "skill_loaded(variables.requested_instruction)",
            "keyword" => "skill_loaded(name=variables.requested_instruction)",
            "missing" => "skill_loaded()",
            "extra" => "skill_loaded(variables.requested_instruction, None)",
            other => panic!("Unknown fixture argument mode: {other}"),
        };
        case.variables
            .insert("requested_instruction".to_owned(), case.name);
        let rules = vec![skill_rule(
            1,
            None,
            json!([
                { "type": "set_variable", "variable": "instruction_checked", "value": true, "when": expression },
                { "type": "block", "reason": "Instruction fixture", "when": expression },
            ]),
        )];
        let outcome = skill_pass(rules, &case.variables).await;
        let expected = match case.python.as_bool() {
            Some(answer) => (answer, answer),
            None => {
                assert_eq!(case.python, "TypeError", "{}", case.label);
                (true, false)
            }
        };
        let actual = (
            outcome.outcome == Outcome::Block,
            outcome.eager_changes.contains_key("instruction_checked"),
        );
        if actual != expected {
            mismatches.push((case.label, expected, actual));
        }
    }
    assert!(mismatches.is_empty(), "{mismatches:#?}");
}

#[tokio::test]
async fn skill_loaded_reads_a_ledger_written_earlier_in_the_same_pass() {
    let rules = vec![
        skill_rule(
            1,
            None,
            json!([
                { "type": "set_variable", "variable": "loaded_skills", "value": ["fixture-spruce-v7"] },
            ]),
        ),
        skill_rule(
            2,
            Some("skill_loaded('fixture-spruce-v7')"),
            json!([
                { "type": "set_variable", "variable": "instruction_checked", "value": true },
            ]),
        ),
    ];
    let outcome = skill_pass(rules, &map(json!({ "loaded_skills": [] }))).await;
    assert_eq!(
        outcome.eager_changes.get("instruction_checked"),
        Some(&Value::Bool(true))
    );
}

#[derive(Default)]
struct StepSkillScope(Vec<(String, Args)>);

impl Scope for StepSkillScope {
    fn variable(&self, _: &str) -> Option<ConditionValue> {
        None
    }

    fn has_function(&self, name: &str) -> bool {
        name == "skill_loaded"
    }

    fn call<'a>(&'a mut self, name: &'a str, args: Args) -> HelperFuture<'a> {
        self.0.push((name.to_owned(), args));
        Box::pin(async { Ok(ConditionValue::Bool(true)) })
    }
}

#[tokio::test]
async fn skill_loaded_reaches_a_scope_that_claims_it() {
    let condition = Condition::prepare("skill_loaded('fixture-spruce-v7')", &rule_functions)
        .expect("registered helper prepares");
    let mut scope = StepSkillScope::default();
    let answer = condition.evaluate(&mut scope).await;
    assert!(
        matches!(&answer, Ok(ConditionValue::Bool(true))),
        "{answer:?}"
    );
    let [(name, args)] = scope.0.as_slice() else {
        panic!("expected exactly one call, got {}", scope.0.len());
    };
    assert_eq!(name, "skill_loaded");
    assert!(matches!(
        args.positional.as_slice(),
        [ConditionValue::Str(name)] if name.as_ref() == "fixture-spruce-v7"
    ));
    assert!(args.keywords.is_empty());
}

struct FixedRuleClock {
    now: Result<DateTime<Utc>, HelperError>,
    reads: AtomicUsize,
}

impl HelperHost for FixedRuleClock {
    fn has_function(&self, _: &str) -> bool {
        false
    }

    fn rule_now(&self) -> Result<DateTime<Utc>, HelperError> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        self.now
    }

    fn call<'a>(&'a self, _: HelperContext<'a>, name: &'a str, _: Args) -> HelperFuture<'a> {
        panic!("time-window helper fell through to the host dispatcher: {name}");
    }
}

async fn time_window_expression(
    expression: &str,
    windows: Value,
    now: Result<DateTime<Utc>, HelperError>,
) -> (Option<bool>, usize) {
    let definitions = Rows(vec![StoredRule {
        id: Uuid::from_u128(1),
        project_id: None,
        name: "fixture-window".to_owned(),
        priority: 1,
        definition: Some(json!({
            "event": "before_tool",
            "mandatory": true,
            "effects": [{
                "type": "set_variable",
                "variable": "window_answer",
                "value": format!("False or {expression}"),
            }],
        })),
        tags: Vec::new(),
        source: "installed".to_owned(),
    }]);
    let driver = PassDriver::new(CompiledRules::new(
        Arc::new(rule_functions),
        Arc::new(Templates::new()),
    ));
    let clock = FixedRuleClock {
        now,
        reads: AtomicUsize::new(0),
    };
    let tool_classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let local = LocalCheckout::default();
    let mut node = ScriptedCheckout::new(std::iter::empty());
    let mut reads = CheckoutReads::new(EpochScope::Local, "", &local, &mut node);
    let input = PassInput {
        triggers: &[RuleTriggerEvent::BeforeTool],
        event_type: RuleTriggerEvent::BeforeTool.as_str(),
        project_id: None,
        project_path: None,
        data: &Map::new(),
        metadata: &Map::new(),
        variables: &map(json!({ "windows": windows })),
        is_spawned_agent: false,
        agent: None,
        tool_classes: &tool_classes,
        host: &clock,
        path_host: None,
        can_rewrite_input: false,
    };
    let pass = driver
        .evaluate(&definitions, &input, &mut reads, None, None)
        .await
        .expect("time-window rule pass completes");
    let answer = pass
        .eager_changes
        .get("window_answer")
        .map(|value| value.as_bool().expect("time-window result is boolean"));
    (answer, clock.reads.load(Ordering::Relaxed))
}

#[derive(serde::Deserialize)]
struct TimeWindowCase {
    label: String,
    windows: Value,
    instant: String,
    python: Value,
}

fn fixed_utc(instant: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(instant)
        .expect("explicit fixture instant")
        .with_timezone(&Utc)
}

#[tokio::test]
async fn time_windows_match_the_python_fixture_and_validate_before_reading_time() {
    let cases: Vec<TimeWindowCase> =
        serde_json::from_str(include_str!("fixtures/rule_1h/time_windows.json"))
            .expect("Python time-window oracle");
    for case in cases {
        let expected = case.python.as_bool();
        if expected.is_none() {
            assert_eq!(case.python, "ValueError", "{}", case.label);
        }
        let actual = time_window_expression(
            "time_in_windows(variables.windows)",
            case.windows,
            Ok(fixed_utc(&case.instant)),
        )
        .await;
        assert_eq!(
            actual,
            (expected, usize::from(expected.is_some())),
            "{}",
            case.label
        );
    }
}

#[tokio::test]
async fn time_windows_binds_the_rule_arguments_and_propagates_clock_errors() {
    let windows = json!([{ "tz": "UTC", "start": "04:00", "end": "05:00" }]);
    let now = fixed_utc("2026-11-04T04:30:00+00:00");
    for expression in [
        "time_in_windows()",
        "time_in_windows(variables.windows, None)",
        "time_in_windows(variables.windows, now=123)",
        "time_in_windows(variables.windows, extra=None)",
    ] {
        assert_eq!(
            time_window_expression(expression, windows.clone(), Ok(now)).await,
            (None, 0),
            "{expression}"
        );
    }
    assert_eq!(
        time_window_expression(
            "time_in_windows(windows=variables.windows, now=None)",
            windows.clone(),
            Ok(now)
        )
        .await,
        (Some(true), 1)
    );
    assert_eq!(
        time_window_expression(
            "time_in_windows(variables.windows)",
            windows,
            Err(HelperError::UnavailableReader),
        )
        .await,
        (None, 1)
    );
}

#[tokio::test]
async fn time_windows_accepts_tuples_and_exact_iana_aliases() {
    let now = fixed_utc("2026-11-04T10:30:00+00:00");
    let supported = "time_in_windows(({'tz': 'US/Central', 'start': '04:00', 'end': '05:00', 'days': ('wed', 'wed')},))";
    let case_changed =
        "time_in_windows([{'tz': 'america/chicago', 'start': '04:00', 'end': '05:00'}])";
    assert_eq!(
        time_window_expression(case_changed, Value::Null, Ok(now)).await,
        (None, 0),
        "Rust requires the timezone key's IANA spelling"
    );
    assert_eq!(
        time_window_expression(supported, Value::Null, Ok(now)).await,
        (Some(true), 1),
        "tuple windows and days work with an IANA alias"
    );
}

#[derive(serde::Deserialize)]
struct InstructionQueueCase {
    label: String,
    helper: String,
    variables: Map<String, Value>,
    args: Vec<Value>,
    python: Map<String, Value>,
}

#[tokio::test]
async fn instruction_queue_matches_python_helper_results() {
    let cases: Vec<InstructionQueueCase> =
        serde_json::from_str(include_str!("fixtures/rule_1h/instruction_helpers.json"))
            .expect("Python instruction helper oracle");
    let mut mismatches = Vec::new();
    for mut case in cases {
        let expression = match (case.helper.as_str(), case.args.as_slice()) {
            ("missing_claimed_task_extra_skills", []) => "missing_claimed_task_extra_skills()",
            ("first_unloaded_instruction", [_]) => {
                "first_unloaded_instruction(variables.instruction_argument)"
            }
            ("context_instructions", []) => "context_instructions()",
            ("context_instructions", [_]) => "context_instructions(variables.instruction_argument)",
            _ => panic!("Unknown instruction fixture shape: {}", case.label),
        };
        if let Some(argument) = case.args.pop() {
            case.variables
                .insert("instruction_argument".to_owned(), argument);
        }
        let rule = skill_rule(
            1,
            None,
            json!([
                { "type": "set_variable", "variable": "instruction_answer", "value": format!("False or {expression}") },
            ]),
        );
        let answer = skill_pass(vec![rule], &case.variables).await;
        let actual = answer.eager_changes.get("instruction_answer");
        let expected = case.python.get("value");
        if expected.is_none() {
            assert_eq!(
                case.python.get("error"),
                Some(&json!("TypeError")),
                "{}",
                case.label
            );
        }
        if actual != expected {
            mismatches.push((case.label, expected.cloned(), actual.cloned()));
        }
    }
    assert!(mismatches.is_empty(), "{mismatches:#?}");
}

#[tokio::test]
async fn instruction_queue_uses_ledgers_updated_in_the_same_pass() {
    let rules = vec![
        skill_rule(
            1,
            None,
            json!([
                { "type": "set_variable", "variable": "loaded_skills", "value": ["fixture-spruce-v7"] },
                { "type": "set_variable", "variable": "loaded_skill_references", "value": ["fixture-spruce-v7:references/guide.md"] },
            ]),
        ),
        skill_rule(
            2,
            None,
            json!([
                { "type": "set_variable", "variable": "missing_answer", "value": "False or missing_claimed_task_extra_skills()" },
                { "type": "set_variable", "variable": "first_answer", "value": "False or first_unloaded_instruction(variables.claimed_task_extra_skills)" },
                { "type": "set_variable", "variable": "context_answer", "value": "False or context_instructions()" },
            ]),
        ),
    ];
    let variables = map(json!({
        "loaded_skills": [],
        "loaded_skill_references": [],
        "claimed_task_extra_skills": ["fixture-spruce-v7", "fixture-spruce-v7:references/guide.md", "fixture-birch-v7"],
        "_seat_procedure": "fixture-spruce-v7",
        "_seat_references": ["fixture-spruce-v7:references/guide.md", "fixture-elm-v7:references/guide.md"],
    }));
    let answer = skill_pass(rules, &variables).await;
    assert_eq!(
        (
            answer.eager_changes.get("missing_answer"),
            answer.eager_changes.get("first_answer"),
            answer.eager_changes.get("context_answer"),
        ),
        (
            Some(&json!(["fixture-birch-v7"])),
            Some(&json!("fixture-birch-v7")),
            Some(&json!([
                "fixture-elm-v7:references/guide.md",
                "fixture-birch-v7"
            ])),
        )
    );
}

#[tokio::test]
async fn navigation_conditions_see_an_earlier_set_variable_effect() {
    let dir = tempfile::tempdir().expect("temporary checkout");
    let root = dir.path().canonicalize().expect("absolute checkout path");
    let source = root.join("source.rs");
    std::fs::write(&source, "fn fixture() {}\n").expect("fixture source file");
    let variables = map(json!({
        "turn_written_paths": [],
        "fixture_data": {
            "canonical_code_navigation_action": "read",
            "canonical_file_paths": [source],
            "cwd": root,
        },
    }));
    let rules = vec![
        skill_rule(
            1,
            Some("navigation_requires_index(variables.fixture_data)"),
            json!([{ "type": "set_variable", "variable": "before_write", "value": true }]),
        ),
        skill_rule(
            2,
            None,
            json!([{ "type": "set_variable", "variable": "turn_written_paths", "value": ["source.rs"] }]),
        ),
        skill_rule(
            3,
            Some("not navigation_requires_index(variables.fixture_data)"),
            json!([{ "type": "set_variable", "variable": "after_write", "value": true }]),
        ),
    ];
    let outcome = skill_pass(rules, &variables).await;
    assert_eq!(
        (
            outcome.eager_changes.get("before_write"),
            outcome.eager_changes.get("after_write"),
        ),
        (Some(&Value::Bool(true)), Some(&Value::Bool(true))),
    );
}

#[derive(serde::Deserialize)]
struct WrittenPathsCase {
    label: String,
    variables: Map<String, Value>,
    expression: String,
    python: Value,
}

#[tokio::test]
async fn paths_written_this_turn_matches_the_python_rule_table() {
    let cases: Vec<WrittenPathsCase> = serde_json::from_str(include_str!(
        "fixtures/rule_1h/paths_written_this_turn.json"
    ))
    .expect("Python written paths oracle");
    let mut mismatches = Vec::new();
    for case in cases {
        let rule = skill_rule(
            1,
            None,
            json!([
                {"when": case.expression, "type": "set_variable", "variable": "path_checked", "value": true},
                {"when": case.expression, "type": "block", "reason": "Written paths fixture"},
            ]),
        );
        let outcome = skill_pass(vec![rule], &case.variables).await;
        // True does both, false does neither, and a bind error blocks but skips the write.
        let expected = match case.python.as_bool() {
            Some(answer) => (answer, answer),
            None => {
                assert_eq!(case.python, "TypeError", "{}", case.label);
                (true, false)
            }
        };
        let actual = (
            outcome.outcome == Outcome::Block,
            outcome.eager_changes.get("path_checked") == Some(&Value::Bool(true)),
        );
        if actual != expected {
            mismatches.push((case.label, expected, actual));
        }
    }
    assert!(mismatches.is_empty(), "{mismatches:#?}");
}

#[tokio::test]
async fn paths_written_this_turn_reads_an_earlier_write_in_the_pass() {
    let rules = vec![
        skill_rule(
            1,
            Some("not paths_written_this_turn('src/a.rs')"),
            json!([{"type": "set_variable", "variable": "before_write", "value": true}]),
        ),
        skill_rule(
            2,
            None,
            json!([{"type": "set_variable", "variable": "turn_written_paths", "value": ["src/a.rs"]}]),
        ),
        skill_rule(
            3,
            Some("paths_written_this_turn('src/a.rs')"),
            json!([{"type": "set_variable", "variable": "after_write", "value": true}]),
        ),
    ];
    let outcome = skill_pass(rules, &map(json!({"turn_written_paths": []}))).await;
    assert_eq!(
        outcome.eager_changes.get("turn_written_paths"),
        Some(&json!(["src/a.rs"]))
    );
    assert_eq!(
        (
            outcome.eager_changes.get("before_write"),
            outcome.eager_changes.get("after_write"),
        ),
        (Some(&Value::Bool(true)), Some(&Value::Bool(true))),
    );
}

#[derive(serde::Deserialize)]
struct ToolLeaseCase {
    label: String,
    variables: Map<String, Value>,
    expression: String,
    native: Value,
}

#[tokio::test]
async fn is_tool_unlocked_matches_the_rule_lease_table() {
    let cases: Vec<ToolLeaseCase> =
        serde_json::from_str(include_str!("fixtures/rule_1h/is_tool_unlocked.json"))
            .expect("tool lease oracle");
    let mut mismatches = Vec::new();
    for case in cases {
        let rule = skill_rule(
            1,
            None,
            json!([
                {"when": case.expression, "type": "set_variable", "variable": "lease_checked", "value": true},
                {"when": case.expression, "type": "block", "reason": "Tool lease fixture"},
            ]),
        );
        let outcome = skill_pass(vec![rule], &case.variables).await;
        let expected = match case.native.as_bool() {
            Some(answer) => (answer, answer),
            None => {
                assert_eq!(case.native, "TypeError", "{}", case.label);
                (true, false)
            }
        };
        let actual = (
            outcome.outcome == Outcome::Block,
            outcome.eager_changes.get("lease_checked") == Some(&Value::Bool(true)),
        );
        if actual != expected {
            mismatches.push((case.label, expected, actual));
        }
    }
    assert!(mismatches.is_empty(), "{mismatches:#?}");
}

#[tokio::test]
async fn is_tool_unlocked_admits_a_leased_tool_through_a_negated_gate() {
    let rule = skill_rule(
        1,
        Some("not is_tool_unlocked(variables.requested_tool)"),
        json!([{"type": "block", "reason": "Tool lease required"}]),
    );
    let mut variables = Map::from_iter([(
        "requested_tool".into(),
        json!({"server_name": "fixture", "tool_name": "read"}),
    )]);

    let unleased = skill_pass(vec![rule.clone()], &variables).await;
    let unleased_outcome = unleased.outcome;

    variables.insert("unlocked_tools".into(), json!(["fixture:read"]));
    let leased = skill_pass(vec![rule], &variables).await;
    assert_eq!(
        (unleased_outcome, leased.outcome),
        (Outcome::Block, Outcome::ZeroMatch)
    );
}

#[derive(serde::Deserialize)]
struct SelectionFenceCase {
    label: String,
    expression: String,
    variables: Map<String, Value>,
    verified_project: Option<Uuid>,
    native_resolver: SelectionFenceResolver,
    native: Value,
    native_queries: Vec<(String, Uuid)>,
}

#[derive(Clone, Copy, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum SelectionFenceResolver {
    Unused,
    FoundA,
    FoundB,
    Missing,
    Foreign,
    Ambiguous,
    Unparsed,
    ReadError,
}

struct SelectionFenceHost {
    project: Uuid,
    resolver: SelectionFenceResolver,
    reads: Mutex<Vec<(String, Uuid)>>,
}

impl TaskQueries for &SelectionFenceHost {
    fn task<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, Option<TaskRecord>> {
        Box::pin(async { Err(HelperError::Seam) })
    }

    fn task_id<'a>(&'a mut self, reference: &'a str) -> QueryFuture<'a, Option<String>> {
        self.reads
            .lock()
            .unwrap()
            .push((reference.to_owned(), self.project));
        let resolver = self.resolver;
        Box::pin(async move {
            match resolver {
                SelectionFenceResolver::FoundA => {
                    Ok(Some("12345678-1234-4567-89ab-123456789abc".into()))
                }
                SelectionFenceResolver::FoundB => {
                    Ok(Some("87654321-4321-4abc-8def-123456789abc".into()))
                }
                SelectionFenceResolver::Unused | SelectionFenceResolver::ReadError => {
                    Err(HelperError::Seam)
                }
                SelectionFenceResolver::Missing
                | SelectionFenceResolver::Foreign
                | SelectionFenceResolver::Ambiguous
                | SelectionFenceResolver::Unparsed => Ok(None),
            }
        })
    }
}

impl HelperHost for SelectionFenceHost {
    fn has_function(&self, _: &str) -> bool {
        false
    }

    fn task_id<'a>(&'a self, reference: &'a str) -> QueryFuture<'a, Option<String>> {
        Box::pin(async move {
            let mut queries = self;
            TaskQueries::task_id(&mut queries, reference).await
        })
    }

    fn rule_now(&self) -> Result<DateTime<Utc>, HelperError> {
        Err(HelperError::Seam)
    }

    fn call<'a>(&'a self, _: HelperContext<'a>, _: &'a str, _: Args) -> HelperFuture<'a> {
        Box::pin(async { Err(HelperError::Seam) })
    }
}

fn selection_fence_cases() -> Vec<SelectionFenceCase> {
    serde_json::from_str(include_str!(
        "fixtures/rule_1h/pending_selection_fence_calls.json"
    ))
    .expect("selection fence oracle")
}

#[tokio::test]
async fn pending_selection_fence_calls_matches_the_rule_table() {
    let mut mismatches = Vec::new();
    for case in selection_fence_cases() {
        let host = SelectionFenceHost {
            project: case.verified_project.unwrap_or_default(),
            resolver: case.native_resolver,
            reads: Mutex::default(),
        };
        let rule = skill_rule(
            1,
            None,
            json!([
                {
                    "type": "set_variable",
                    "variable": "selection_fence_answer",
                    "value": format!("False or {}", case.expression),
                },
                {
                    "type": "block",
                    "reason": "Pending synthetic work",
                    "when": case.expression,
                },
            ]),
        );
        let outcome = context_pass(
            vec![rule],
            &case.variables,
            &Map::new(),
            case.verified_project,
            &host,
        )
        .await;
        // The value expression and block condition each evaluate the helper.
        let expected_reads = [
            case.native_queries.as_slice(),
            case.native_queries.as_slice(),
        ]
        .concat();
        let actual_reads = host.reads.into_inner().unwrap();
        let expected = if let Some(calls) = case.native.as_array() {
            (!calls.is_empty(), Some(&case.native))
        } else {
            assert!(
                matches!(case.native.as_str(), Some("TypeError" | "ReadError")),
                "{}: {}",
                case.label,
                case.native
            );
            (true, None)
        };
        let actual = (
            outcome.outcome == Outcome::Block,
            outcome.eager_changes.get("selection_fence_answer"),
        );
        if actual != expected || actual_reads != expected_reads {
            mismatches.push((
                case.label,
                expected.0,
                expected.1.cloned(),
                actual.0,
                actual.1.cloned(),
                expected_reads,
                actual_reads,
            ));
        }
    }
    assert!(mismatches.is_empty(), "{mismatches:#?}");
}

#[tokio::test]
async fn pending_selection_fence_calls_renders_sorted_reasons_and_admits_the_active_task() {
    let cases = selection_fence_cases();
    let rule = skill_rule(
        1,
        Some("pending_selection_fence_calls(variables.requested_task)"),
        json!([{
            "type": "block",
            "reason": "Still running: {{ pending_selection_fence_calls(variables.requested_task) | join(' / ') }}",
        }]),
    );
    let variables_for = |label: &str| {
        &cases
            .iter()
            .find(|case| case.label == label)
            .expect("named selection fixture")
            .variables
    };
    let blocked = skill_pass(vec![rule.clone()], variables_for("new task target")).await;
    let admitted = skill_pass(
        vec![rule],
        variables_for("UUID active task ignores stale bindings"),
    )
    .await;
    let reasons: Vec<_> = blocked
        .gates
        .iter()
        .map(|gate| gate.reason.as_str())
        .collect();
    assert_eq!(
        (blocked.outcome, reasons.as_slice(), admitted.outcome),
        (
            Outcome::Block,
            ["Still running: a:other / z:old"].as_slice(),
            Outcome::ZeroMatch
        ),
    );
}

/// Python's `is_expression` collapses whitespace outside strings before it looks for a marker, so
/// a value whose ` + ` appears only once newlines are collapsed is evaluated at runtime.
#[tokio::test]
async fn a_folded_set_variable_expression_is_evaluated() {
    let rules = vec![skill_rule(
        1,
        None,
        json!([{ "type": "set_variable", "variable": "fixture_total", "value": "1\n+\n2" }]),
    )];
    let answer = skill_pass(rules, &Map::new()).await;
    assert_eq!(answer.eager_changes.get("fixture_total"), Some(&json!(3)));
}
