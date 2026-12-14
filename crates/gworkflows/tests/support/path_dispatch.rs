use std::path::Path;

use gobby_workflows::condition::helpers::{
    INVENTORY, call_path_helper, is_path_helper, paths::PathHost,
    read_path_patterns::HostEnvironment,
};
use gobby_workflows::condition::regex_specs::NativeCompiler;
use gobby_workflows::condition::value::truthy;

use super::{
    Arc, Args, CheckoutReads, CompiledRules, ConditionValue, EpochScope, LocalCheckout, Map,
    Outcome, PassDriver, PassInput, PassOutcome, Recorder, Rows, RuleTriggerEvent,
    ScriptedCheckout, Templates, ToolClassPolicy, Value, json, rule_functions, skill_rule,
};

const ANSWER: &str = "path_answer";
const CURRENT_PLAN: &str = ".gobby/plans/current.md";

struct Case {
    name: &'static str,
    args: Vec<Value>,
}

fn path_host(root: &Path) -> PathHost {
    PathHost {
        resolved_home: root.join("home"),
        temp_roots: vec![root.join("temp")],
        transcript_roots: vec![root.join("config/projects").to_str().unwrap().into()],
        environment: HostEnvironment::new([
            ("HOME".into(), root.join("home").to_str().unwrap().into()),
            (
                "GOBBY_HOME".into(),
                root.join("config").to_str().unwrap().into(),
            ),
        ]),
        credential_roots: vec![root.join("config"), root.join("home/.gobby")],
        plan_project_path: Some(root.to_str().unwrap().into()),
        ..PathHost::default()
    }
}

fn cases(root: &Path) -> [Case; 11] {
    let allowed = root.join("allowed");
    let epic = root.join("epic");
    [
        Case {
            name: "agent_workspace_write_dirs",
            args: vec![json!({"_agent_workspace_dir": allowed, "_agent_workspace_epic_dir": epic})],
        },
        Case {
            name: "credential_file_access",
            args: vec![
                json!({"tool_name": "Read"}),
                json!({"file_path": root.join("config/bootstrap.yaml")}),
            ],
        },
        Case {
            name: "is_current_plan_artifact",
            args: vec![json!(root.join(CURRENT_PLAN)), json!(CURRENT_PLAN)],
        },
        Case {
            name: "plan_write_paths_allowed",
            args: vec![
                json!({"file_path": CURRENT_PLAN}),
                json!("active"),
                json!(CURRENT_PLAN),
                json!(true),
            ],
        },
        Case {
            name: "requires_task_for_any_touched_file",
            args: vec![
                json!({"file_paths": ["docs/research/gobby-feedback/inbox/synthetic.md"]}),
                json!("codex"),
                json!(false),
            ],
        },
        Case {
            name: "session_transcript_write",
            args: vec![
                json!({"canonical_tool_kind": "write",
                    "canonical_write_file_paths": [root.join("config/projects/quartz/session.jsonl")]}),
                json!({}),
            ],
        },
        Case {
            name: "temp_scratchpad_write",
            args: vec![
                json!({"canonical_write_file_paths": [root.join("temp/note.md"), root.join("note.md")]}),
                json!({}),
            ],
        },
        Case {
            name: "temp_write_admitted_dirs",
            args: vec![json!({"_agent_workspace_dir": "", "_agent_workspace_epic_dir": epic})],
        },
        Case {
            name: "touches_docker_policy_path",
            args: vec![json!({}), json!({"file_path": root.join("Dockerfile")})],
        },
        write_within_case(root, &allowed, "allowed/file.rs"),
        write_within_case(root, &allowed, "allowed-sibling/file.rs"),
    ]
}

fn write_within_case(root: &Path, allowed: &Path, file: &str) -> Case {
    Case {
        name: "write_paths_within",
        args: vec![
            json!({"cwd": root}),
            json!({"file_path": file}),
            json!([allowed]),
        ],
    }
}

async fn run_pass(root: &Path, path_host: Option<&PathHost>, case: &Case) -> PassOutcome {
    let driver = PassDriver::new(CompiledRules::new(
        Arc::new(rule_functions),
        Arc::new(Templates::new()),
    ));
    let keys: Vec<_> = (0..case.args.len())
        .map(|i| format!("path_arg_{i}"))
        .collect();
    let variables = keys
        .iter()
        .cloned()
        .zip(case.args.iter().cloned())
        .collect();
    let operands = keys
        .iter()
        .map(|key| format!("variables.{key}"))
        .collect::<Vec<_>>();
    let expression = format!("{}({})", case.name, operands.join(", "));
    let host = Recorder::default();
    let tool_classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let local = LocalCheckout::default();
    let mut node = ScriptedCheckout::new(std::iter::empty());
    let mut reads =
        CheckoutReads::new(EpochScope::Local, root.to_str().unwrap(), &local, &mut node);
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
        path_host,
        can_rewrite_input: false,
    };
    let rule = skill_rule(
        1,
        None,
        json!([
            {"type": "set_variable", "variable": ANSWER, "value": format!("False or {expression}")},
            {"type": "block", "when": expression, "reason": "Path helper fixture"}
        ]),
    );
    let outcome = driver
        .evaluate(&Rows(vec![rule]), &input, &mut reads, None, None)
        .await
        .expect("path helper fixture pass completes");
    assert!(host.0.into_inner().unwrap().is_empty());
    outcome
}

fn direct_answer(root: &Path, host: &PathHost, case: &Case) -> ConditionValue {
    let local = LocalCheckout::default();
    let mut node = ScriptedCheckout::new(std::iter::empty());
    let mut reads =
        CheckoutReads::new(EpochScope::Local, root.to_str().unwrap(), &local, &mut node);
    let args = Args {
        positional: case
            .args
            .iter()
            .map(|value| ConditionValue::from_json(value).expect("path fixture value"))
            .collect(),
        keywords: Vec::new(),
    };
    call_path_helper(&mut reads, host, &mut NativeCompiler, case.name, &args)
        .expect("registered path helper")
        .expect("direct fixture dispatch succeeds")
}

fn assert_path_registration(root: &Path, host: &PathHost, cases: &[Case]) {
    let local = LocalCheckout::default();
    let mut node = ScriptedCheckout::new(std::iter::empty());
    let mut reads =
        CheckoutReads::new(EpochScope::Local, root.to_str().unwrap(), &local, &mut node);
    let empty_args = Args::default();
    for &name in INVENTORY {
        let expected = cases.iter().any(|case| case.name == name);
        assert_eq!(
            is_path_helper(name),
            expected,
            "{name} rule-pass registration"
        );
        let registered = call_path_helper(&mut reads, host, &mut NativeCompiler, name, &empty_args);
        assert_eq!(
            registered.is_some(),
            expected || name == "write_paths_match",
            "{name} direct dispatcher registration"
        );
    }
}

#[tokio::test]
async fn path_helpers_with_a_host_match_direct_dispatch_in_the_rule_pass() {
    let checkout = tempfile::tempdir().expect("fixture checkout");
    let root = checkout.path().canonicalize().expect("absolute checkout");
    let host = path_host(&root);
    let cases = cases(&root);
    assert_path_registration(&root, &host, &cases);
    let mut mismatches = Vec::new();
    for case in cases {
        let direct = direct_answer(&root, &host, &case);
        let outcome = run_pass(&root, Some(&host), &case).await;
        let actual = (
            outcome.outcome == Outcome::Block,
            outcome.eager_changes.get(ANSWER).cloned(),
        );
        let expected = (truthy(&direct), Some(direct.to_json()));
        if actual != expected {
            mismatches.push((case.name, expected, actual));
        }
    }
    assert!(mismatches.is_empty(), "{mismatches:#?}");
}

#[tokio::test]
async fn path_helpers_without_a_host_fail_closed_in_the_rule_pass() {
    let checkout = tempfile::tempdir().expect("fixture checkout");
    let root = checkout.path().canonicalize().expect("absolute checkout");
    for case in cases(&root) {
        let outcome = run_pass(&root, None, &case).await;
        assert_eq!(
            (outcome.outcome, outcome.eager_changes.get(ANSWER)),
            (Outcome::Block, None),
            "{} without PathHost",
            case.name,
        );
    }
}
