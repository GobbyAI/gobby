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
    ScriptedCheckout, Templates, ToolClassPolicy, Value, json, rule_functions, skill_rule,
};

const CALLER: &str = "11111111-1111-4111-8111-111111111111";
const TARGET: &str = "22222222-2222-4222-8222-222222222222";
const PROJECT: &str = "33333333-3333-4333-8333-333333333333";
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
            _ => None,
        };
        self.answer(
            "session",
            id.map(|id| SessionRecord {
                id: id.into(),
                project_id: Some(PROJECT.into()),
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
