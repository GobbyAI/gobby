use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use gobby_assets::BUNDLED;
use gobby_workflows::seams::{
    CheckoutFacts, NodeCheckoutBackend, NodeReadError, NodeReply, NodeRequest, PathFact, PathKind,
};

use super::{
    CheckoutReads, CompiledRules, EpochScope, LocalCheckout, Map, Outcome, PassDriver, PassInput,
    PassOutcome, Recorder, Rows, RuleTriggerEvent, StoredRule, Templates, ToolClassPolicy, Uuid,
    Value, json, map, rule_functions, skill_rule,
};

const PROJECT: Uuid = Uuid::from_u128(41);
const REMOTE: Uuid = Uuid::from_u128(42);
const PATH: &str = "tests/test_projection_oracle.py";
const REMOTE_SOURCE: &str = "tests/fixture.py";
const CALL: &str = "projected_definition_pins()";
const ANSWER: &str = "projection_answer";

#[derive(serde::Deserialize)]
struct ProjectionOracle {
    before: BTreeMap<String, String>,
    cases: Vec<ProjectionCase>,
}

#[derive(serde::Deserialize)]
struct ProjectionCase {
    label: String,
    expression: String,
    project: bool,
    tool_input: Value,
    event_data: Value,
    python: Value,
}

fn sample_names() -> (String, String) {
    let available = |name: &str| {
        !name.is_empty()
            && name != "default"
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    };
    let mut name = None;
    let mut rule = None;
    for (path, bytes) in BUNDLED.under("workflows") {
        if !path.ends_with(".yaml") || path.split('/').any(|part| part == "deprecated") {
            continue;
        }
        let doc: serde_yaml::Value = serde_yaml::from_slice(bytes).expect("embedded YAML");
        if name.is_none() {
            name = doc
                .get("name")
                .and_then(serde_yaml::Value::as_str)
                .filter(|name| available(name))
                .map(str::to_owned);
        }
        if rule.is_none() {
            rule = doc
                .get("rules")
                .and_then(serde_yaml::Value::as_mapping)
                .and_then(|rules| {
                    rules
                        .keys()
                        .filter_map(serde_yaml::Value::as_str)
                        .find(|name| available(name))
                })
                .map(str::to_owned);
        }
        if let (Some(name), Some(rule)) = (&name, &rule) {
            return (name.clone(), rule.clone());
        }
    }
    panic!("embedded catalog has no suitable name and rule key");
}

fn write_project(root: &Path) {
    fs::create_dir(root.join(".git")).expect("checkout marker");
    fs::create_dir(root.join(".gobby")).expect("marker directory");
    fs::write(
        root.join(".gobby/project.json"),
        json!({"id": PROJECT}).to_string(),
    )
    .expect("project marker");
}

async fn evaluate(
    rule: StoredRule,
    root: &Path,
    project: Option<Uuid>,
    origin: EpochScope,
    data: &Map<String, Value>,
    variables: &Map<String, Value>,
) -> PassOutcome {
    let driver = PassDriver::new(CompiledRules::new(
        std::sync::Arc::new(rule_functions),
        std::sync::Arc::new(Templates::new()),
    ));
    let host = Recorder::default();
    let tool_classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let local = LocalCheckout::default();
    let mut node = ProvedRemote { root };
    let cwd = root.to_str().expect("test checkout path");
    let mut reads = CheckoutReads::new(origin, cwd, &local, &mut node);
    let input = PassInput {
        triggers: &[RuleTriggerEvent::BeforeTool],
        event_type: RuleTriggerEvent::BeforeTool.as_str(),
        project_id: project,
        project_path: None,
        data,
        metadata: &Map::new(),
        variables,
        is_spawned_agent: false,
        agent: None,
        tool_classes: &tool_classes,
        host: &host,
        path_host: None,
        can_rewrite_input: false,
    };
    let outcome = driver
        .evaluate(&Rows(vec![rule]), &input, &mut reads, None, None)
        .await
        .expect("projection rule pass completes");
    assert!(host.0.into_inner().unwrap().is_empty());
    outcome
}

struct ProvedRemote<'a> {
    root: &'a Path,
}

impl NodeCheckoutBackend for ProvedRemote<'_> {
    fn read(&mut self, machine: Uuid, request: NodeRequest) -> Result<NodeReply, NodeReadError> {
        let NodeRequest::Files {
            cwd,
            paths,
            read_limit,
        } = request
        else {
            return Err(NodeReadError::TransportClosed);
        };
        assert_eq!(machine, REMOTE);
        let root = self.root.to_str().expect("absolute checkout");
        let project_id = PROJECT.to_string();
        let files = paths
            .into_iter()
            .map(|path| {
                let resolved = Path::new(&cwd).join(&path);
                assert!(
                    resolved.starts_with(self.root),
                    "fixture path left checkout"
                );
                let kind = match resolved.strip_prefix(self.root).ok().and_then(Path::to_str) {
                    Some(REMOTE_SOURCE | ".gobby/project.json") => PathKind::File,
                    Some("" | "tests" | ".git" | ".gobby") => PathKind::Dir,
                    _ => PathKind::Missing,
                };
                let (data, truncated) = match (kind, read_limit) {
                    (PathKind::File, Some(limit)) => {
                        let mut bytes = fs::read(&resolved).expect("read fixture file");
                        let truncated = bytes.len() > limit;
                        bytes.truncate(limit);
                        (Some(bytes), truncated)
                    }
                    _ => (None, false),
                };
                PathFact {
                    path,
                    resolved: resolved.to_string_lossy().into_owned(),
                    kind,
                    checkout_root: Some(root.into()),
                    git_common_dir: Some(format!("{root}/.git")),
                    project_root: Some(root.into()),
                    project_id: Some(project_id.clone()),
                    data,
                    truncated,
                }
            })
            .collect();
        Ok(NodeReply::Files(CheckoutFacts {
            root: root.into(),
            project_id,
            home: root.into(),
            temp_dir: root.into(),
            files,
        }))
    }
}

fn projection_rule(expression: &str, reason: &str) -> StoredRule {
    skill_rule(
        1,
        None,
        json!([
            {"type": "set_variable", "variable": ANSWER, "value": format!("False or {expression}")},
            {"type": "block", "when": expression, "reason": reason}
        ]),
    )
}

#[tokio::test]
async fn projected_definition_pins_matches_the_python_rule_table() {
    let (name, rule_key) = sample_names();
    let fixture = include_str!("../fixtures/rule_1h/projected_definition_pins.json")
        .replace("oracle-amber-notation", &name)
        .replace("oracle-copper-notation", &rule_key);
    let fixture: ProjectionOracle = serde_json::from_str(&fixture).expect("projection oracle");
    let checkout = tempfile::tempdir().expect("fixture checkout");
    let root = checkout.path().canonicalize().expect("absolute checkout");
    write_project(&root);
    for (path, source) in fixture.before {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).expect("fixture directory");
        fs::write(path, source).expect("fixture source");
    }

    let mut mismatches = Vec::new();
    for case in fixture.cases {
        let mut data = case.event_data.as_object().cloned().unwrap_or_default();
        if !case.tool_input.is_null() {
            data.insert("tool_input".into(), case.tool_input);
        }
        // A native delivery uses the normalized tool input in its event data.
        // Supply an explicit event argument for rows that separate those values.
        let mut variables = Map::new();
        let expression = match case.label.as_str() {
            "canonical path not handled by structured write" => {
                variables.insert("projection_event".into(), case.event_data);
                "projected_definition_pins(None, variables.projection_event)"
            }
            "empty explicit tool without nested input" => {
                "projected_definition_pins({}, {'fixture': True})"
            }
            "false explicit tool without nested input" => {
                "projected_definition_pins(False, {'fixture': True})"
            }
            _ => &case.expression,
        };
        let outcome = evaluate(
            projection_rule(expression, "Projected fixture write"),
            &root,
            case.project.then_some(PROJECT),
            EpochScope::Local,
            &data,
            &variables,
        )
        .await;
        let expected = if let Some(pins) = case.python.as_array() {
            (!pins.is_empty(), Some(&case.python))
        } else {
            assert_eq!(case.python, "TypeError", "{}", case.label);
            (true, None)
        };
        let actual = (
            outcome.outcome == Outcome::Block,
            outcome.eager_changes.get(ANSWER),
        );
        if actual != expected {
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
async fn projected_definition_pins_renders_new_pins_and_admits_clean_content() {
    let (name, _) = sample_names();
    let checkout = tempfile::tempdir().expect("fixture checkout");
    let root = checkout.path().canonicalize().expect("absolute checkout");
    write_project(&root);
    let reason = "Projected pins: {{ projected_definition_pins() | join(' / ') }}";
    let run = |content: String| map(json!({"tool_input": {"file_path": PATH, "content": content}}));
    let pinned = evaluate(
        projection_rule(CALL, reason),
        &root,
        Some(PROJECT),
        EpochScope::Local,
        &run(format!("agent = '{name}'\n")),
        &Map::new(),
    )
    .await;
    let clean = evaluate(
        projection_rule(CALL, reason),
        &root,
        Some(PROJECT),
        EpochScope::Local,
        &run("value = 'ordinary'\n".into()),
        &Map::new(),
    )
    .await;
    let reasons: Vec<_> = pinned
        .gates
        .iter()
        .map(|gate| gate.reason.as_str())
        .collect();
    let expected_reason = format!("Projected pins: {PATH}: definition:{name}");
    assert_eq!(
        (pinned.outcome, reasons.as_slice(), clean.outcome),
        (
            Outcome::Block,
            [expected_reason.as_str()].as_slice(),
            Outcome::MatchedAllow
        ),
    );
    assert_eq!(clean.eager_changes.get(ANSWER), Some(&json!([])));
}

#[tokio::test]
async fn projected_definition_pins_treats_unavailable_checkouts_as_condition_errors() {
    const EXPRESSION: &str =
        "projected_definition_pins({'file_path': 'tests/fixture.py', 'content': 'value = 1'})";
    for (label, origin) in [
        ("unproved local", EpochScope::Local),
        ("proved remote", EpochScope::Remote(REMOTE)),
    ] {
        let checkout = tempfile::tempdir().expect("fixture checkout");
        let root = checkout.path().canonicalize().expect("absolute checkout");
        if origin == EpochScope::Remote(REMOTE) {
            write_project(&root);
            fs::create_dir(root.join("tests")).expect("source directory");
            fs::write(root.join(REMOTE_SOURCE), "value = 0\n").expect("prior source");
        }
        let outcome = evaluate(
            projection_rule(EXPRESSION, "Unavailable checkout"),
            &root,
            Some(PROJECT),
            origin,
            &Map::new(),
            &Map::new(),
        )
        .await;
        assert_eq!(
            (outcome.outcome, outcome.eager_changes.get(ANSWER)),
            (Outcome::Block, None),
            "{label}",
        );
    }
}
