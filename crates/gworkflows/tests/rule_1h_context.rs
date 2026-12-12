//! What the rule pass hands a bound helper: the running variables, the event and the
//! caller's verified project path.

use std::future::Future;
use std::sync::{Arc, Mutex};

use gobby_core::hook_ledger::EpochScope;
use gobby_workflows::condition::value::Value as ConditionValue;
use gobby_workflows::condition::{Args, HelperFuture};
use gobby_workflows::definitions::{DefinitionsUnavailable, RuleTriggerEvent, StoredRule};
use gobby_workflows::engine::compiled::{
    CompiledRuleSource, CompiledRules, FunctionNames, RevisionVector, rule_functions,
};
use gobby_workflows::engine::pass::{HelperContext, HelperHost, PassDriver, PassInput};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::seams::memory::ScriptedCheckout;
use gobby_workflows::seams::{CheckoutReads, LocalCheckout};
use gobby_workflows::templates::Templates;
use serde_json::{Map, Value, json};
use uuid::Uuid;

const OBSERVE: &str = "observe_context";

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
        event: RuleTriggerEvent::BeforeTool,
        project_id: None,
        project_path,
        data: &map(data),
        metadata: &map(json!({"sample_meta": 1})),
        variables: &map(json!({"sample_start": 1, "project_path": "/synthetic/variable"})),
        is_spawned_agent: false,
        agent: None,
        tool_classes: &tool_classes,
        host: &host,
        can_rewrite_input: false,
    };
    driver
        .evaluate(&rows(), &input, &mut reads)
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
