use std::fs;
use std::path::Path;

use serde::Deserialize;

use super::{
    Arc, CheckoutReads, CompiledRules, EpochScope, LocalCheckout, Map, Outcome, PassDriver,
    PassInput, PassOutcome, Recorder, Rows, RuleTriggerEvent, ScriptedCheckout, Templates,
    ToolClassPolicy, Uuid, Value, json, rule_functions, skill_rule,
};

const PROJECT: Uuid = Uuid::from_u128(51);
const ANSWER: &str = "wrapper_answer";
const CALL: &str = "wrapped_validation_command(variables.command)";

#[derive(Deserialize)]
struct Oracle {
    project_files: std::collections::BTreeMap<String, Option<String>>,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    label: String,
    command: Value,
    project: Option<String>,
    expression: String,
    python: Value,
}

fn write_checkout(root: &Path, marker: Option<&str>) {
    fs::create_dir(root.join(".git")).expect("checkout marker directory");
    fs::create_dir(root.join(".gobby")).expect("project marker directory");
    if let Some(marker) = marker {
        fs::write(root.join(".gobby/project.json"), marker).expect("project fixture");
    }
}

async fn evaluate(
    root: &Path,
    project_id: Option<Uuid>,
    origin: EpochScope,
    command: Value,
    expression: &str,
) -> PassOutcome {
    let driver = PassDriver::new(CompiledRules::new(
        Arc::new(rule_functions),
        Arc::new(Templates::new()),
    ));
    let tool_classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let host = Recorder::default();
    let local = LocalCheckout::default();
    let mut node = ScriptedCheckout::new(std::iter::empty());
    let mut reads = CheckoutReads::new(origin, root.to_str().unwrap(), &local, &mut node);
    let variables = Map::from_iter([("command".into(), command)]);
    let input = PassInput {
        triggers: &[RuleTriggerEvent::BeforeTool],
        event_type: RuleTriggerEvent::BeforeTool.as_str(),
        project_id,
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
            {"type": "block", "when": expression, "reason": "Wrapped validation fixture"}
        ]),
    );
    let outcome = driver
        .evaluate(&Rows(vec![rule]), &input, &mut reads, None, None)
        .await
        .expect("rule fixture pass completes");
    assert!(host.0.into_inner().unwrap().is_empty());
    outcome
}

#[tokio::test]
async fn wrapped_validation_command_matches_python_rule_answers() {
    let fixture: Oracle = serde_json::from_str(include_str!(
        "../fixtures/rule_1h/wrapped_validation_command.json"
    ))
    .expect("wrapper oracle");
    let mut mismatches = Vec::new();
    for case in fixture.cases {
        let checkout = tempfile::tempdir().expect("fixture checkout");
        let root = checkout.path().canonicalize().expect("absolute checkout");
        let mut unproved_marker = false;
        let marker = if let Some(project) = case.project.as_deref() {
            let source = fixture.project_files[project].as_deref();
            match source.and_then(|source| serde_json::from_str::<Map<String, Value>>(source).ok())
            {
                Some(mut settings) => {
                    settings.insert("id".into(), json!(PROJECT));
                    Some(Value::Object(settings).to_string())
                }
                None => {
                    unproved_marker = true;
                    source.map(str::to_owned)
                }
            }
        } else {
            Some(json!({"id": PROJECT}).to_string())
        };
        write_checkout(&root, marker.as_deref());
        let outcome = evaluate(
            &root,
            Some(PROJECT),
            EpochScope::Local,
            case.command,
            &case.expression,
        )
        .await;
        let expected = match case.python.as_str() {
            Some("TypeError" | "ValidationError") => (true, None),
            Some("pipeline") if unproved_marker => (true, None),
            Some(_) => (true, Some(&case.python)),
            None => (false, Some(&Value::Null)),
        };
        let actual = (
            outcome.outcome == Outcome::Block,
            outcome.eager_changes.get(ANSWER),
        );
        if expected != actual {
            mismatches.push((
                case.label,
                expected.0,
                expected.1.cloned(),
                actual.0,
                actual.1.cloned(),
            ));
        }
    }
    assert!(mismatches.is_empty(), "{mismatches:#?}");
}

#[tokio::test]
async fn wrapped_validation_command_requires_proof_only_after_detecting_a_wrapper() {
    let checkout = tempfile::tempdir().expect("fixture checkout");
    let root = checkout.path().canonicalize().expect("absolute checkout");
    write_checkout(&root, Some(&json!({"id": PROJECT}).to_string()));
    let wrong_project = Some(Uuid::from_u128(52));
    let node_origin = EpochScope::Remote(Uuid::from_u128(53));
    for (label, project, origin) in [
        ("wrong project", wrong_project, EpochScope::Local),
        ("no project", None, EpochScope::Local),
        ("node with a matching hub path", Some(PROJECT), node_origin),
    ] {
        let outcome = evaluate(
            &root,
            project,
            origin,
            json!("pytest tests/unit | cat"),
            CALL,
        )
        .await;
        assert_eq!(
            (outcome.outcome, outcome.eager_changes.get(ANSWER)),
            (Outcome::Block, None),
            "{label}"
        );
    }
    let outcome = evaluate(
        &root,
        wrong_project,
        EpochScope::Local,
        json!("echo hello | cat"),
        CALL,
    )
    .await;
    assert_eq!(
        (outcome.outcome, outcome.eager_changes.get(ANSWER)),
        (Outcome::Block, None)
    );
    let outcome = evaluate(
        &root,
        wrong_project,
        EpochScope::Local,
        json!("pytest tests/unit"),
        CALL,
    )
    .await;
    assert_eq!(
        (
            outcome.outcome == Outcome::Block,
            outcome.eager_changes.get(ANSWER)
        ),
        (false, Some(&Value::Null))
    );
}
