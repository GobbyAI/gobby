use std::future::ready;

use gobby_workflows::condition::helpers::sessions::{HelperQueries, NamedDefinition, Reads};
use gobby_workflows::condition::helpers::{INVENTORY, call_session_helper, is_session_helper};
use gobby_workflows::condition::rule_queries::{
    AgentDefinitions, AgentRunRecord, DefinitionRecord, MessageRecord, QueryFuture, SessionQueries,
    SessionRecord, SessionRole,
};
use gobby_workflows::condition::value::truthy;

use super::{
    Arc, Args, CheckoutReads, CompiledRules, ConditionValue, EpochScope, LocalCheckout, Map,
    Outcome, PassDriver, PassInput, PassOutcome, Recorder, Rows, RuleTriggerEvent,
    ScriptedCheckout, StoredRule, Templates, ToolClassPolicy, Value, json, rule_functions,
    skill_rule,
};

const CALLER: &str = "11111111-1111-4111-8111-111111111111";
const TARGET: &str = "22222222-2222-4222-8222-222222222222";
const PROJECT: &str = "33333333-3333-4333-8333-333333333333";
/// A session in another project, outside `CALLER`'s agent tree.
const OUTSIDE: &str = "44444444-4444-4444-8444-444444444444";
const OTHER_PROJECT: &str = "55555555-5555-4555-8555-555555555555";
const AGENT: &str = "fixture-quartz";
const ANSWER: &str = "session_answer";

#[derive(Default)]
pub(super) struct Queries {
    pub(super) reads: Vec<&'static str>,
}

impl Queries {
    fn answer<T: Send + 'static>(
        &mut self,
        read: &'static str,
        value: T,
    ) -> QueryFuture<'static, T> {
        self.reads.push(read);
        Box::pin(ready(Ok(value)))
    }
}

impl SessionQueries for Queries {
    fn session<'a>(
        &'a mut self,
        reference: &'a str,
        project: Option<&'a str>,
    ) -> QueryFuture<'a, Option<SessionRecord>> {
        let id = match (reference, project) {
            (CALLER, None | Some(PROJECT)) => Some(CALLER),
            (TARGET | "#2", Some(PROJECT)) => Some(TARGET),
            (OUTSIDE, _) => Some(OUTSIDE),
            _ => None,
        };
        self.answer(
            "session",
            id.map(|id| SessionRecord {
                id: id.into(),
                project_id: Some(
                    if id == OUTSIDE {
                        OTHER_PROJECT
                    } else {
                        PROJECT
                    }
                    .into(),
                ),
                ..SessionRecord::default()
            }),
        )
    }

    fn has_pending_messages<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, bool> {
        self.answer("has_pending_messages", true)
    }

    fn has_pending_stop_signal<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, bool> {
        self.answer("has_pending_stop_signal", true)
    }

    fn pending_message_count<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, u64> {
        self.answer("pending_message_count", 2)
    }

    fn role<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, SessionRole> {
        self.answer("role", SessionRole::Admitted(None))
    }

    fn live_terminal<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, Option<String>> {
        self.answer("live_terminal", Some("fixture-terminal".into()))
    }

    fn composer<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, String> {
        self.answer("composer", "draft".into())
    }

    fn agent_run<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, Option<AgentRunRecord>> {
        self.answer("agent_run", None)
    }

    fn message<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, Option<MessageRecord>> {
        self.answer(
            "message",
            Some(MessageRecord {
                from_session: CALLER.into(),
                to_session: TARGET.into(),
                content: "EVENT=SEAT_READY NOTE=idle".into(),
            }),
        )
    }

    fn project_context<'a>(
        &'a mut self,
        _: &'a str,
    ) -> QueryFuture<'a, Option<Map<String, Value>>> {
        self.answer("project_context", None)
    }

    fn assigned_run_checkout<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, Option<String>> {
        self.answer("assigned_run_checkout", None)
    }

    fn predecessor_folder_readable<'a>(
        &'a mut self,
        _: &'a str,
        _: &'a str,
    ) -> QueryFuture<'a, bool> {
        self.answer("predecessor_folder_readable", false)
    }
}

impl AgentDefinitions for Queries {
    fn session_definition<'a>(
        &'a mut self,
        _: &'a str,
    ) -> QueryFuture<'a, Option<DefinitionRecord>> {
        self.answer(
            "session_definition",
            Some(DefinitionRecord {
                name: AGENT.into(),
                enabled: true,
                capabilities: vec![
                    "fixture-capability".into(),
                    "direct_integration_commit".into(),
                ],
                direct_integration_commit_paths: vec!["fixture/*.rs".into()],
                ..DefinitionRecord::default()
            }),
        )
    }

    fn named_definition<'a>(
        &'a mut self,
        name: &'a str,
        _: Option<&'a str>,
    ) -> QueryFuture<'a, NamedDefinition> {
        let definition = (name == AGENT).then(|| {
            Ok(DefinitionRecord {
                name: AGENT.into(),
                enabled: true,
                ..DefinitionRecord::default()
            })
        });
        self.answer("named_definition", definition)
    }
}

fn cases() -> [(&'static str, Vec<Value>); 16] {
    [
        ("has_pending_messages", vec![json!(CALLER)]),
        ("has_stop_signal", vec![json!(CALLER)]),
        (
            "is_message_delivery_tool",
            vec![json!("get_inter_session_message")],
        ),
        ("network_override_allowed", vec![json!(CALLER)]),
        ("operator_session", vec![json!(CALLER)]),
        ("pending_message_count", vec![json!(CALLER)]),
        (
            "seat_readiness_completed",
            vec![json!(CALLER), json!({"message_ids": [TARGET]})],
        ),
        (
            "send_keys_target_in_scope",
            vec![json!(CALLER), json!("#2")],
        ),
        (
            "send_message_target_allowed",
            vec![json!(CALLER), json!(AGENT), json!("session")],
        ),
        ("session_composer_state", vec![json!(CALLER), json!("#2")]),
        (
            "session_declared_paths_cover",
            vec![json!(CALLER), json!(["fixture/test.rs"])],
        ),
        (
            "session_has_capability",
            vec![json!(CALLER), json!("fixture-capability")],
        ),
        (
            "session_refs_equal",
            vec![json!(CALLER), json!("#2"), json!(CALLER)],
        ),
        (
            "spawn_capabilities_allowed",
            vec![json!(CALLER), json!(AGENT)],
        ),
        (
            "spawn_target_allowed",
            vec![json!(CALLER), json!("spawn_agent"), json!(AGENT)],
        ),
        ("spawner_admitted", vec![json!(CALLER), json!(AGENT)]),
    ]
}

async fn run_pass(
    name: &str,
    values: &[Value],
    queries: &mut Queries,
    with_reader: bool,
) -> PassOutcome {
    let driver = PassDriver::new(CompiledRules::new(
        Arc::new(rule_functions),
        Arc::new(Templates::new()),
    ));
    let variables: Map<_, _> = values
        .iter()
        .enumerate()
        .map(|(index, value)| (format!("session_arg_{index}"), value.clone()))
        .collect();
    let operands = (0..values.len())
        .map(|index| format!("variables.session_arg_{index}"))
        .collect::<Vec<_>>();
    let expression = format!("{name}({})", operands.join(", "));
    let host = Recorder::default();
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
        variables: &variables,
        is_spawned_agent: false,
        agent: None,
        tool_classes: &tool_classes,
        host: &host,
        path_host: None,
        can_rewrite_input: false,
    };
    let rule = skill_rule(
        1,
        None,
        json!([
            {"type": "set_variable", "variable": ANSWER, "value": format!("False or {expression}")},
            {"type": "block", "when": expression, "reason": "Session helper fixture"}
        ]),
    );
    let reader = with_reader.then_some(queries as &mut (dyn HelperQueries + Send));
    let outcome = driver
        .evaluate(&Rows(vec![rule]), &input, &mut reads, reader, None)
        .await
        .expect("session helper fixture pass completes");
    assert!(host.0.into_inner().unwrap().is_empty());
    outcome
}

#[tokio::test]
async fn session_helpers_with_a_reader_match_direct_dispatch_in_the_rule_pass() {
    let cases = cases();
    let mut direct_queries = Queries::default();
    let empty_args = Args::default();
    for &name in INVENTORY {
        let expected = cases.iter().any(|(case, _)| *case == name);
        assert_eq!(
            is_session_helper(name),
            expected,
            "{name} rule registration"
        );
        let registered =
            call_session_helper(&mut Reads::new(&mut direct_queries), name, &empty_args).await;
        assert_eq!(
            registered.is_some(),
            expected,
            "{name} dispatcher registration"
        );
    }
    assert!(direct_queries.reads.is_empty());

    let mut mismatches = Vec::new();
    for (name, values) in cases {
        let args = Args {
            positional: values
                .iter()
                .map(|value| ConditionValue::from_json(value).expect("session fixture value"))
                .collect(),
            keywords: Vec::new(),
        };
        direct_queries.reads.clear();
        let direct = call_session_helper(&mut Reads::new(&mut direct_queries), name, &args)
            .await
            .expect("registered session helper")
            .expect("direct fixture dispatch succeeds");
        assert_eq!(
            direct_queries.reads.is_empty(),
            name == "is_message_delivery_tool",
            "{name} fixture read coverage"
        );

        let mut pass_queries = Queries::default();
        let outcome = run_pass(name, &values, &mut pass_queries, true).await;
        let expected = (
            truthy(&direct),
            Some(direct.to_json()),
            direct_queries.reads.repeat(2),
        );
        let actual = (
            outcome.outcome == Outcome::Block,
            outcome.eager_changes.get(ANSWER).cloned(),
            pass_queries.reads,
        );
        if actual != expected {
            mismatches.push((name, expected, actual));
        }
    }
    assert!(mismatches.is_empty(), "{mismatches:#?}");
}

#[tokio::test]
async fn session_helpers_without_a_reader_fail_closed_in_the_rule_pass() {
    for (name, values) in cases() {
        let mut queries = Queries::default();
        let outcome = run_pass(name, &values, &mut queries, false).await;
        assert_eq!(
            (outcome.outcome, outcome.eager_changes.get(ANSWER)),
            (Outcome::Block, None),
            "{name} without a reader"
        );
        assert!(queries.reads.is_empty(), "{name} queried without a reader");
    }
}

/// The terminal tools a configured scope guard covers.
const TERMINAL_TOOLS: [&str; 3] = ["send_keys", "send_wake", "capture_output"];

/// A rule pass over a normalized before_tool event for the terminal tool `tool` whose
/// `session_id` is `target`, through the proxy's `call_tool` when `proxied` and as a direct
/// MCP call otherwise. The synthetic rule is shaped like a configured scope guard; it picks
/// the tool from the event's MCP identity, which both paths set, and the target from the
/// rule's `tool_input`.
async fn scope_guard_pass(
    tool: &str,
    target: &str,
    proxied: bool,
    queries: &mut Queries,
) -> PassOutcome {
    let arguments = json!({"session_id": target});
    if proxied {
        let wrapper =
            json!({"server_name": "gobby-sessions", "tool_name": tool, "arguments": arguments});
        guard_pass("mcp__gobby__call_tool", tool, wrapper, false, queries).await
    } else {
        let name = format!("mcp__gobby-sessions__{tool}");
        guard_pass(&name, tool, arguments, false, queries).await
    }
}

/// The variable a capture rule stores the rule `tool_input` in.
const RULE_TOOL_INPUT: &str = "rule_tool_input";

/// The variable the non-block control rule sets.
const CONTROL: &str = "fixture_control";

/// The scope guard pass over an event whose normalized `tool_input` is `tool_input`. With
/// `capture`, a second rule stores what conditions read as `tool_input` in
/// [`RULE_TOOL_INPUT`]. A bare `tool_input` value would be stored as a literal string, so
/// the value is an expression that yields the input itself.
async fn guard_pass(
    tool_name: &str,
    tool: &str,
    tool_input: Value,
    capture: bool,
    queries: &mut Queries,
) -> PassOutcome {
    let data = Map::from_iter([
        ("tool_name".to_owned(), json!(tool_name)),
        ("tool_input".to_owned(), tool_input),
        ("mcp_server".to_owned(), json!("gobby-sessions")),
        ("mcp_tool".to_owned(), json!(tool)),
    ]);
    let mut rules = vec![scope_rule()];
    if capture {
        rules.push(skill_rule(
            2,
            None,
            json!([{"type": "set_variable", "variable": RULE_TOOL_INPUT,
                "value": "tool_input or tool_input"}]),
        ));
    }
    pass_over(data, rules, queries).await
}

/// A synthetic block rule shaped like a configured scope guard: it picks the tool from the
/// event's MCP identity and the target from the rule's `tool_input`.
fn scope_rule() -> StoredRule {
    skill_rule(
        1,
        Some(
            "event.data.get('mcp_server') == 'gobby-sessions' \
             and event.data.get('mcp_tool') in ['send_keys', 'send_wake', 'capture_output'] \
             and not send_keys_target_in_scope(\
                 event.metadata.get('_platform_session_id'), tool_input.get('session_id'))",
        ),
        json!([{"type": "block", "mcp_tools": ["gobby-sessions:send_keys",
            "gobby-sessions:send_wake", "gobby-sessions:capture_output"],
            "reason": "Scope guard fixture"}]),
    )
}

/// A before_tool rule pass of `rules` over the event `data`, from `CALLER`.
async fn pass_over(
    data: Map<String, Value>,
    rules: Vec<StoredRule>,
    queries: &mut Queries,
) -> PassOutcome {
    let driver = PassDriver::new(CompiledRules::new(
        Arc::new(rule_functions),
        Arc::new(Templates::new()),
    ));
    let metadata = Map::from_iter([("_platform_session_id".to_owned(), json!(CALLER))]);
    let host = Recorder::default();
    let tool_classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let local = LocalCheckout::default();
    let mut node = ScriptedCheckout::new(std::iter::empty());
    let mut reads = CheckoutReads::new(EpochScope::Local, "", &local, &mut node);
    let input = PassInput {
        triggers: &[RuleTriggerEvent::BeforeTool],
        event_type: RuleTriggerEvent::BeforeTool.as_str(),
        project_id: None,
        project_path: None,
        data: &data,
        metadata: &metadata,
        variables: &Map::new(),
        is_spawned_agent: false,
        agent: None,
        tool_classes: &tool_classes,
        host: &host,
        path_host: None,
        can_rewrite_input: false,
    };
    let reader = Some(queries as &mut (dyn HelperQueries + Send));
    driver
        .evaluate(&Rows(rules), &input, &mut reads, reader, None)
        .await
        .expect("scope guard fixture pass completes")
}

/// Each terminal tool's outcome for a target outside `CALLER`'s project and agent tree and
/// for one in its project, with whether the helper read a session. The helper reads none
/// when it is handed no target.
async fn scope_guard_outcomes(proxied: bool) -> Vec<(&'static str, &'static str, Outcome, bool)> {
    let mut outcomes = Vec::new();
    for tool in TERMINAL_TOOLS {
        for target in [OUTSIDE, TARGET] {
            let mut queries = Queries::default();
            let outcome = scope_guard_pass(tool, target, proxied, &mut queries).await;
            outcomes.push((
                tool,
                target,
                outcome.outcome,
                queries.reads.contains(&"session"),
            ));
        }
    }
    outcomes
}

fn scope_guarded() -> Vec<(&'static str, &'static str, Outcome, bool)> {
    TERMINAL_TOOLS
        .into_iter()
        .flat_map(|tool| {
            [
                (tool, OUTSIDE, Outcome::Block, true),
                (tool, TARGET, Outcome::ZeroMatch, true),
            ]
        })
        .collect()
}

/// Rule conditions see a proxied call's inner arguments, as Python's rule `tool_input` does
/// (#27055 R3): the scope helper reads the inner `session_id` of a proxied send_keys,
/// send_wake or capture_output.
#[tokio::test]
async fn a_scope_rule_reads_the_inner_session_of_a_proxied_terminal_call() {
    assert_eq!(scope_guard_outcomes(true).await, scope_guarded());
}

/// The control: the same rule over a direct call reads its `session_id`.
#[tokio::test]
async fn a_scope_rule_reads_the_session_of_a_direct_terminal_call() {
    assert_eq!(scope_guard_outcomes(false).await, scope_guarded());
}

/// A proxied capture whose arguments the proxy refuses reaches rule conditions as Python's
/// `_rule_tool_input` gives them (templating.py:236-245): the routing fields and a typed
/// `call_tool_arguments_error`, never the raw value and never an empty input. The proxy
/// refuses the call before any target runs; the guard, which reads no `session_id` from it,
/// does not block. Missing arguments are no refusal, and conditions see the wrapper.
#[tokio::test]
async fn a_scope_rule_reads_a_refused_proxied_capture_as_a_typed_error() {
    let routing = json!({"server_name": "gobby-sessions", "tool_name": "capture_output"});
    let refused = |field: &str, code: &str| {
        let mut input = routing.clone();
        input["call_tool_arguments_error"] = json!({"field": field, "code": code});
        input
    };
    let mut outcomes = Vec::new();
    let mut expected = Vec::new();
    for (case, arguments, read) in [
        ("missing", json!({}), routing.clone()),
        (
            "not decodable",
            json!({"arguments": format!("{{\"session_id\": \"{OUTSIDE}\"")}),
            refused("arguments", "invalid_json"),
        ),
        (
            "non-object JSON",
            json!({"arguments": format!("[\"{OUTSIDE}\"]")}),
            refused("arguments", "non_object_json"),
        ),
        (
            "not an object",
            json!({"arguments": 42}),
            refused("arguments", "non_object"),
        ),
        (
            "both spellings",
            json!({"arguments": {"session_id": OUTSIDE}, "args": {"session_id": TARGET}}),
            refused("arguments,args", "ambiguous_alias"),
        ),
    ] {
        let mut wrapper = routing.clone();
        if let (Some(wrapper), Value::Object(arguments)) = (wrapper.as_object_mut(), arguments) {
            wrapper.extend(arguments);
        }
        let mut queries = Queries::default();
        let outcome = guard_pass(
            "mcp__gobby__call_tool",
            "capture_output",
            wrapper,
            true,
            &mut queries,
        )
        .await;
        outcomes.push((
            case,
            outcome.outcome == Outcome::Block,
            outcome.eager_changes.get(RULE_TOOL_INPUT).cloned(),
        ));
        expected.push((case, false, Some(read)));
    }
    assert_eq!(outcomes, expected);
}

/// Rule conditions see a proxied call's arguments as the proxy dispatches them (#27055): a
/// JSON object string and the `args` alias both reach the scope helper as the inner session,
/// as Python's `canonical_call_tool_input` (_call_tool_wrapper.py:220) decodes them. The
/// in-scope string shows the session is decoded and read, not refused.
#[tokio::test]
async fn a_scope_rule_reads_a_proxied_call_s_string_and_alias_arguments() {
    let routing = json!({"server_name": "gobby-sessions", "tool_name": "send_keys"});
    let mut outcomes = Vec::new();
    for (case, field, arguments) in [
        (
            "string",
            "arguments",
            json!(format!("{{\"session_id\":\"{OUTSIDE}\"}}")),
        ),
        ("alias", "args", json!({"session_id": OUTSIDE})),
        (
            "string, in scope",
            "arguments",
            json!(format!("{{\"session_id\":\"{TARGET}\"}}")),
        ),
    ] {
        let mut wrapper = routing.clone();
        wrapper[field] = arguments;
        let mut queries = Queries::default();
        let outcome = guard_pass(
            "mcp__gobby__call_tool",
            "send_keys",
            wrapper,
            false,
            &mut queries,
        )
        .await;
        outcomes.push((case, outcome.outcome, queries.reads.contains(&"session")));
    }
    assert_eq!(
        outcomes,
        vec![
            ("string", Outcome::Block, true),
            ("alias", Outcome::Block, true),
            ("string, in scope", Outcome::ZeroMatch, true),
        ]
    );
}

/// A non-block rule whose condition is true over an empty `tool_input`.
fn control_rule() -> StoredRule {
    skill_rule(
        2,
        Some("not tool_input.get('session_id')"),
        json!([{"type": "set_variable", "variable": CONTROL, "value": true}]),
    )
}

/// A direct send_keys event carrying `fields`: the scope guard's outcome in one pass, and
/// what the control rule set in a separate pass.
async fn unreadable_input_pass(fields: Value) -> (Outcome, Option<Value>) {
    let mut data = Map::from_iter([
        (
            "tool_name".to_owned(),
            json!("mcp__gobby-sessions__send_keys"),
        ),
        ("mcp_server".to_owned(), json!("gobby-sessions")),
        ("mcp_tool".to_owned(), json!("send_keys")),
    ]);
    if let Value::Object(fields) = fields {
        data.extend(fields);
    }
    let guard = pass_over(data.clone(), vec![scope_rule()], &mut Queries::default()).await;
    let control = pass_over(data, vec![control_rule()], &mut Queries::default()).await;
    (guard.outcome, control.eager_changes.get(CONTROL).cloned())
}

/// A tool input normalization marked unavailable, or a non-object one, reaches conditions as
/// Python's `UnavailableToolInput` (templating.py:120, :216-221): a read raises, so a block
/// rule fails closed and a non-block rule does not apply.
#[tokio::test]
async fn a_block_rule_fails_closed_over_an_unavailable_tool_input() {
    let mut outcomes = Vec::new();
    for (case, fields) in [
        (
            "marked",
            json!({"tool_input_error": {"field": "tool_input", "code": "invalid_json"}}),
        ),
        ("non-object", json!({"tool_input": 42})),
    ] {
        outcomes.push((case, unreadable_input_pass(fields).await));
    }
    assert_eq!(
        outcomes,
        vec![
            ("marked", (Outcome::Block, None)),
            ("non-object", (Outcome::Block, None)),
        ]
    );
}

/// An event with no tool input and no marker gives conditions an empty input, as Python's
/// `tool_input or arguments or {}` does: nothing raises, the guard has no target, and the
/// control applies.
#[tokio::test]
async fn a_rule_reads_an_absent_tool_input_as_empty() {
    assert_eq!(
        unreadable_input_pass(json!({})).await,
        (Outcome::ZeroMatch, Some(json!(true)))
    );
}

/// Guard: a block rule with no condition whose reason renders `tool_input` still blocks when
/// the input is unavailable. Only the reason reads the input, so this isolates the render: its
/// text may differ from Python's (docs/port/record.md), the outcome may not.
#[tokio::test]
async fn a_block_reason_over_an_unavailable_tool_input_still_blocks() {
    let rule = skill_rule(
        1,
        None,
        json!([{"type": "block", "reason": "Scope fixture {{ tool_input.session_id }}"}]),
    );
    let mut outcomes = Vec::new();
    for (case, fields) in [
        (
            "marked",
            json!({"tool_input_error": {"field": "tool_input", "code": "invalid_json"}}),
        ),
        ("non-object", json!({"tool_input": 42})),
    ] {
        let mut data = Map::from_iter([
            (
                "tool_name".to_owned(),
                json!("mcp__gobby-sessions__send_keys"),
            ),
            ("mcp_server".to_owned(), json!("gobby-sessions")),
            ("mcp_tool".to_owned(), json!("send_keys")),
        ]);
        if let Value::Object(fields) = fields {
            data.extend(fields);
        }
        let pass = pass_over(data, vec![rule.clone()], &mut Queries::default()).await;
        outcomes.push((case, pass.outcome));
    }
    assert_eq!(
        outcomes,
        vec![("marked", Outcome::Block), ("non-object", Outcome::Block)]
    );
}

/// A before_tool event for the gobby-sessions tool `tool` named `tool_name`, carrying `fields`.
fn sessions_event(tool_name: &str, tool: &str, fields: Value) -> Map<String, Value> {
    let mut data = Map::from_iter([
        ("tool_name".to_owned(), json!(tool_name)),
        ("mcp_server".to_owned(), json!("gobby-sessions")),
        ("mcp_tool".to_owned(), json!(tool)),
    ]);
    if let Value::Object(fields) = fields {
        data.extend(fields);
    }
    data
}

/// The scope guard's outcome over a send_keys event named `tool_name` carrying `fields`, with
/// whether the helper read a session.
async fn send_keys_guard(tool_name: &str, fields: Value) -> (Outcome, bool) {
    let mut queries = Queries::default();
    let data = sessions_event(tool_name, "send_keys", fields);
    let pass = pass_over(data, vec![scope_rule()], &mut queries).await;
    (pass.outcome, queries.reads.contains(&"session"))
}

/// #27055 follow-up R1: an empty `tool_input` is no input, so conditions read a sibling
/// `arguments` object, as Python's `tool_input or arguments or {}` does (templating.py:222-224).
/// The guard sees the outside target and blocks.
#[tokio::test]
async fn a_scope_rule_reads_arguments_beside_an_empty_direct_tool_input() {
    let fields = json!({"tool_input": {}, "arguments": {"session_id": OUTSIDE}});
    assert_eq!(
        send_keys_guard("mcp__gobby-sessions__send_keys", fields).await,
        (Outcome::Block, true)
    );
}

/// #27055 follow-up R2: the same reading through the proxy. The `arguments` wrapper is the
/// call's input, so the guard reads its inner session and blocks.
#[tokio::test]
async fn a_scope_rule_reads_a_proxied_wrapper_in_arguments_beside_an_empty_tool_input() {
    let fields = json!({
        "tool_input": {},
        "arguments": {
            "server_name": "gobby-sessions",
            "tool_name": "send_keys",
            "arguments": {"session_id": OUTSIDE},
        },
    });
    assert_eq!(
        send_keys_guard("mcp__gobby__call_tool", fields).await,
        (Outcome::Block, true)
    );
}

/// #27055 follow-up G1 (guard): a `tool_input` that carries anything wins over `arguments`.
#[tokio::test]
async fn a_scope_rule_reads_tool_input_over_a_sibling_arguments() {
    let fields = json!({
        "tool_input": {"session_id": TARGET},
        "arguments": {"session_id": OUTSIDE},
    });
    assert_eq!(
        send_keys_guard("mcp__gobby-sessions__send_keys", fields).await,
        (Outcome::ZeroMatch, true)
    );
}

/// #27055 follow-up R3 (guard): normalization decodes a string `tool_input` before any rule
/// reads it, so conditions read the decoded input and never swap in a sibling `arguments`.
/// The decoded case shows the string is read, so the unset case is no evaluation failure.
#[tokio::test]
async fn a_rule_reads_a_decoded_string_tool_input_over_a_sibling_arguments() {
    let rule = skill_rule(
        2,
        Some(&format!("tool_input.get('session_id') == '{OUTSIDE}'")),
        json!([{"type": "set_variable", "variable": CONTROL, "value": true}]),
    );
    let mut outcomes = Vec::new();
    for (case, tool_input) in [
        ("other keys", json!("{\"keys\":\"fixture\"}")),
        (
            "session",
            json!(format!("{{\"session_id\":\"{OUTSIDE}\"}}")),
        ),
    ] {
        let fields = json!({"tool_input": tool_input, "arguments": {"session_id": OUTSIDE}});
        let data = sessions_event("mcp__gobby-sessions__send_keys", "send_keys", fields);
        let pass = pass_over(data, vec![rule.clone()], &mut Queries::default()).await;
        outcomes.push((case, pass.eager_changes.get(CONTROL).cloned()));
    }
    assert_eq!(
        outcomes,
        vec![("other keys", None), ("session", Some(json!(true)))]
    );
}

/// A Bash event with no `tool_input` and no `command`, whose `arguments` are `arguments`.
fn bash_arguments_event(arguments: Value) -> Map<String, Value> {
    Map::from_iter([
        ("tool_name".to_owned(), json!("Bash")),
        ("arguments".to_owned(), arguments),
    ])
}

/// #27055 follow-up R4: the command selector reads the event's own `tool_input`, else
/// `command`, never `arguments` (effects.py:384-389). With no command it selects
/// (effects.py:427-428), so the block applies whatever `arguments` carries.
#[tokio::test]
async fn a_command_pattern_block_ignores_an_arguments_command() {
    let rule = skill_rule(
        1,
        None,
        json!([{"type": "block", "command_pattern": "^git push",
            "reason": "Command fixture"}]),
    );
    let data = bash_arguments_event(json!({"command": "ls"}));
    let pass = pass_over(data, vec![rule], &mut Queries::default()).await;
    assert_eq!(pass.outcome, Outcome::Block);
}

/// #27055 follow-up R5: an input rewrite builds on `_raw_tool_input`, else `tool_input`, when
/// either is an object; otherwise it returns the updates alone (evaluation.py:202-206).
/// `arguments` is never the base, so no provider alias (`cmd`) is applied to the updates.
#[tokio::test]
async fn an_input_rewrite_never_builds_on_arguments() {
    let rule = skill_rule(
        1,
        None,
        json!([{"type": "rewrite_input", "input_updates": {"command": "fixture-rewrite"}}]),
    );
    let data = bash_arguments_event(json!({"cmd": "fixture-original"}));
    let pass = pass_over(data, vec![rule], &mut Queries::default()).await;
    let expected = Map::from_iter([("command".to_owned(), json!("fixture-rewrite"))]);
    assert_eq!(pass.response.modified_input, Some(expected));
}

const CALL_TOOL: &str = "mcp__gobby__call_tool";

/// The input one call to `tool` carries after every rule in `effects` changed it.
async fn rewritten(tool: &str, input: Value, effects: &[Value]) -> Value {
    let rules = (1..)
        .zip(effects)
        .map(|(id, effect)| skill_rule(id, None, json!([effect])))
        .collect();
    let data = Map::from_iter([
        ("tool_name".to_owned(), json!(tool)),
        ("tool_input".to_owned(), input),
    ]);
    let pass = pass_over(data, rules, &mut Queries::default()).await;
    json!(pass.response.modified_input)
}

fn proxied(arguments: &Value) -> Value {
    json!({"server_name": "fixture", "tool_name": "echo", "arguments": arguments})
}

/// A `rewrite_input` on the proxy's `call_tool` changes the call's own `arguments`: JSON text is
/// decoded, malformed text and non-objects count as empty (effects.py:264-283).
#[tokio::test]
async fn a_call_tool_rewrite_lands_inside_the_arguments() {
    let effect = json!({"type": "rewrite_input", "input_updates": {"label": "after"}});
    for (arguments, expected) in [
        (
            json!({"label": "before", "kept": 1}),
            json!({"label": "after", "kept": 1}),
        ),
        (
            json!(r#"{"label": "before", "kept": 1}"#),
            json!({"label": "after", "kept": 1}),
        ),
        (json!("{malformed"), json!({"label": "after"})),
        (json!("[1]"), json!({"label": "after"})),
        (json!([1]), json!({"label": "after"})),
        (json!(7), json!({"label": "after"})),
        (Value::Null, json!({"label": "after"})),
    ] {
        assert_eq!(
            rewritten(
                CALL_TOOL,
                proxied(&arguments),
                std::slice::from_ref(&effect)
            )
            .await,
            proxied(&expected),
            "{arguments}"
        );
    }
}

/// A routing name in the updates is one more argument; the call keeps its target.
#[tokio::test]
async fn a_call_tool_rewrite_never_redirects_the_call() {
    let effect = json!({"type": "rewrite_input",
        "input_updates": {"server_name": "other", "tool_name": "other"}});
    assert_eq!(
        rewritten(CALL_TOOL, proxied(&json!({"kept": 1})), &[effect]).await,
        proxied(&json!({"kept": 1, "server_name": "other", "tool_name": "other"})),
    );
}

/// Each rule starts from the original arguments, so the last rule's updates win whole.
#[tokio::test]
async fn the_last_call_tool_rewrite_wins_whole() {
    let first = json!({"type": "rewrite_input", "input_updates": {"label": "first", "extra": 1}});
    let last = json!({"type": "rewrite_input", "input_updates": {"label": "last"}});
    assert_eq!(
        rewritten(CALL_TOOL, proxied(&json!({"kept": 1})), &[first, last]).await,
        proxied(&json!({"kept": 1, "label": "last"})),
    );
}

/// Every other tool, and a permission response on any tool, takes its updates flat
/// (effects.py:299).
#[tokio::test]
async fn other_rewrites_stay_flat() {
    let rewrite = json!({"type": "rewrite_input", "input_updates": {"label": "after"}});
    assert_eq!(
        rewritten("fixture_tool", proxied(&json!({"kept": 1})), &[rewrite]).await["label"],
        "after",
    );
    let permission = json!({"type": "set_permission_response",
        "input_updates": {"arguments": {"label": "after"}}});
    assert_eq!(
        rewritten(CALL_TOOL, proxied(&json!({"kept": 1})), &[permission]).await,
        proxied(&json!({"label": "after"})),
    );
}
