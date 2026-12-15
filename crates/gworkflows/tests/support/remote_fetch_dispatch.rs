use super::*;

const HELPER: &str = "remote_fetch_execution";

struct ArgumentHelperHost;

impl HelperHost for ArgumentHelperHost {
    fn has_function(&self, name: &str) -> bool {
        name == HELPER
    }

    fn rule_now(&self) -> Result<DateTime<Utc>, HelperError> {
        Err(HelperError::UnavailableReader)
    }

    fn call<'a>(&'a self, _: HelperContext<'a>, name: &'a str, _: Args) -> HelperFuture<'a> {
        panic!("argument helper {name} fell through to the host")
    }
}

#[derive(serde::Deserialize)]
struct RemoteFetchCase {
    source: String,
    command: Value,
    python: bool,
}

#[tokio::test]
async fn remote_fetch_execution_matches_the_python_rule_table() {
    const MARKER: &str = "remote_fetch_fixture_matched";
    let cases: Vec<RemoteFetchCase> =
        serde_json::from_str(include_str!("../fixtures/rule_1h_remote_fetch.json"))
            .expect("remote fetch oracle");
    assert_eq!(cases.len(), 800);

    let driver = PassDriver::new(CompiledRules::new(
        Arc::new(rule_functions),
        Arc::new(Templates::new()),
    ));
    // A non-block effect gives positive evidence that the condition succeeded.
    let rows = Rows(vec![skill_rule(
        1,
        Some("remote_fetch_execution(tool_input.get('command', '')) == event.data.expected"),
        json!([{"type": "set_variable", "variable": MARKER, "value": true}]),
    )]);
    let host = ArgumentHelperHost;
    let tool_classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let local = LocalCheckout::default();
    let mut node = ScriptedCheckout::new(std::iter::empty());
    let mut mismatches = Vec::new();

    for (row, case) in cases.into_iter().enumerate() {
        // Commands are inert fixture strings passed only to the condition evaluator.
        let data = map(json!({"tool_input": {"command": case.command}, "expected": case.python}));
        let input = PassInput {
            triggers: &[RuleTriggerEvent::BeforeTool],
            event_type: RuleTriggerEvent::BeforeTool.as_str(),
            project_id: None,
            project_path: None,
            data: &data,
            metadata: &Map::new(),
            variables: &Map::new(),
            is_spawned_agent: false,
            agent: None,
            tool_classes: &tool_classes,
            host: &host,
            path_host: None,
            can_rewrite_input: false,
        };
        let mut reads = CheckoutReads::new(EpochScope::Local, "", &local, &mut node);
        let outcome = driver
            .evaluate(&rows, &input, &mut reads, None, None)
            .await
            .expect("remote fetch fixture pass completes");
        let marker = outcome.eager_changes.get(MARKER);
        if marker != Some(&Value::Bool(true)) {
            mismatches.push((row + 1, case.source, case.python, marker.cloned()));
        }
    }

    assert!(
        mismatches.is_empty(),
        "{} oracle mismatches (row, source, Python answer, assigned marker), first ten: {:?}; \
         host admits {HELPER}: {}; evaluator binding refusal: {:?}",
        mismatches.len(),
        &mismatches[..mismatches.len().min(10)],
        host.has_function(HELPER),
        gobby_workflows::condition::helpers::unbound(HELPER)
    );
}
