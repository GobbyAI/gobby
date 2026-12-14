use std::future::ready;

use gobby_workflows::condition::helpers::{INVENTORY, call_task_helper, is_task_helper};
use gobby_workflows::condition::value::truthy;

use super::{
    Arc, Args, CheckoutReads, CompiledRules, ConditionValue, EpochScope, HelperError,
    LocalCheckout, Map, Outcome, PassDriver, PassInput, PassOutcome, QueryFuture, Recorder, Rows,
    RuleTriggerEvent, ScriptedCheckout, TaskQueries, TaskRecord, Templates, ToolClassPolicy, Value,
    json, rule_functions, skill_rule,
};

const ANSWER: &str = "task_helper_answer";
const CALLER: &str = "11111111-1111-4111-8111-111111111111";
const FAILED_TASK: &str = "#91";

#[derive(Clone, Debug, PartialEq, Eq)]
enum Read {
    Task(String),
    TaskId(String),
    LabelUpdateAllowed(String, String),
}

#[derive(Default)]
struct Queries {
    reads: Vec<Read>,
}

impl TaskQueries for Queries {
    fn task<'a>(&'a mut self, reference: &'a str) -> QueryFuture<'a, Option<TaskRecord>> {
        self.reads.push(Read::Task(reference.to_owned()));
        let result = match reference {
            FAILED_TASK => Err(HelperError::Exception),
            "#17" | "#18" => Ok(Some(TaskRecord {
                has_linked_commits: false,
                projected_state: "escalated".to_owned(),
                task_type: Some("bug".to_owned()),
                labels: vec!["fixture-label".to_owned()],
            })),
            _ => Ok(None),
        };
        Box::pin(ready(result))
    }

    fn task_id<'a>(&'a mut self, reference: &'a str) -> QueryFuture<'a, Option<String>> {
        self.reads.push(Read::TaskId(reference.to_owned()));
        Box::pin(ready(Ok(None)))
    }

    fn label_update_allowed<'a>(
        &'a mut self,
        session_id: &'a str,
        reference: &'a str,
    ) -> QueryFuture<'a, bool> {
        self.reads.push(Read::LabelUpdateAllowed(
            session_id.to_owned(),
            reference.to_owned(),
        ));
        Box::pin(ready(Ok(session_id == CALLER && reference == "#17")))
    }
}

fn cases() -> [(&'static str, Vec<Value>); 6] {
    [
        ("task_has_no_commits", vec![json!(17)]),
        (
            "all_tasks_have_label",
            vec![json!(["#17", "#18"]), json!("fixture-label")],
        ),
        ("task_needs_human_review", vec![json!("#17")]),
        ("task_state_in", vec![json!("#17"), json!("escalated")]),
        (
            "task_type_in",
            vec![json!(["#17", "#18"]), json!("feature")],
        ),
        (
            "task_label_update_allowed",
            vec![
                json!(CALLER),
                json!({"task_id": "#17", "labels": ["fixture-label"]}),
            ],
        ),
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
        .map(|(index, value)| (format!("task_arg_{index}"), value.clone()))
        .collect();
    let operands = (0..values.len())
        .map(|index| format!("variables.task_arg_{index}"))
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
            {"type": "block", "when": expression, "reason": "Task helper fixture"}
        ]),
    );
    let reader = with_reader.then_some(queries as &mut (dyn TaskQueries + Send));
    let outcome = driver
        .evaluate(&Rows(vec![rule]), &input, &mut reads, None, reader)
        .await
        .expect("task helper fixture pass completes");
    assert!(host.0.into_inner().unwrap().is_empty());
    outcome
}

#[tokio::test]
async fn task_helpers_with_a_reader_match_direct_dispatch_in_the_rule_pass() {
    let cases = cases();
    let mut direct_queries = Queries::default();
    let empty_args = Args::default();
    for &name in INVENTORY {
        let expected = cases.iter().any(|(case, _)| *case == name);
        assert_eq!(is_task_helper(name), expected, "{name} rule registration");
        assert_eq!(
            call_task_helper(&mut direct_queries, name, &empty_args)
                .await
                .is_some(),
            expected,
            "{name} dispatcher registration"
        );
    }
    assert!(direct_queries.reads.is_empty());

    let failed_read = ("task_has_no_commits", vec![json!(FAILED_TASK)]);
    let mut mismatches = Vec::new();
    for ((name, values), read_fails) in cases
        .into_iter()
        .map(|case| (case, false))
        .chain(std::iter::once((failed_read, true)))
    {
        let args = Args {
            positional: values
                .iter()
                .map(|value| ConditionValue::from_json(value).expect("task fixture value"))
                .collect(),
            keywords: Vec::new(),
        };
        direct_queries.reads.clear();
        let direct = call_task_helper(&mut direct_queries, name, &args)
            .await
            .expect("registered task helper");
        let (blocks, answer) = if read_fails {
            assert!(matches!(direct, Err(HelperError::Exception)));
            (true, None)
        } else {
            let answer = direct.expect("direct fixture dispatch succeeds");
            (truthy(&answer), Some(answer.to_json()))
        };
        assert!(
            !direct_queries.reads.is_empty(),
            "{name} fixture read coverage"
        );

        let mut pass_queries = Queries::default();
        let outcome = run_pass(name, &values, &mut pass_queries, true).await;
        let reads = direct_queries
            .reads
            .iter()
            .chain(&direct_queries.reads)
            .cloned()
            .collect::<Vec<_>>();
        let expected = (blocks, answer, reads);
        let actual = (
            outcome.outcome == Outcome::Block,
            outcome.eager_changes.get(ANSWER).cloned(),
            pass_queries.reads,
        );
        if actual != expected {
            mismatches.push((name, read_fails, expected, actual));
        }
    }
    assert!(mismatches.is_empty(), "{mismatches:#?}");
}

#[tokio::test]
async fn task_helpers_without_a_reader_fail_closed_in_the_rule_pass() {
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
