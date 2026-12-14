use std::path::{Path, PathBuf};

use gobby_workflows::condition::helpers::paths::{LocalIdentities, PathHost};
use gobby_workflows::condition::helpers::sessions::{HelperQueries, Reads};
use gobby_workflows::condition::helpers::{INVENTORY, call_workspace_helper, is_workspace_helper};

use super::session_dispatch::Queries;
use super::{
    Arc, Args, CheckoutReads, CompiledRules, ConditionValue, EpochScope, LocalCheckout, Map,
    Outcome, PassDriver, PassInput, PassOutcome, Recorder, Rows, RuleTriggerEvent,
    ScriptedCheckout, Templates, ToolClassPolicy, Value, json, rule_functions, skill_rule,
};

const ANSWER: &str = "workspace_helper_answer";
const CALLER: &str = "11111111-1111-4111-8111-111111111111";
const READ: &str = "agent_workspace_read_violation";
const WRITE: &str = "agent_workspace_write_violation";

struct Fixture {
    _directory: tempfile::TempDir,
    root: PathBuf,
    own: PathBuf,
    other: PathBuf,
    host: PathHost,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().expect("fixture checkout");
        let root = directory.path().canonicalize().expect("absolute checkout");
        let own = root.join("project/fixture/own");
        let other = root.join("project/fixture/other");
        for folder in [&own, &other] {
            std::fs::create_dir_all(folder).expect("workspace folder");
            std::fs::write(folder.join("file.rs"), "").expect("workspace file");
        }
        let host = PathHost {
            workspaces_root: Some(root.clone()),
            ..PathHost::default()
        };
        Self {
            _directory: directory,
            root,
            own,
            other,
            host,
        }
    }

    fn cases(&self) -> [Case; 4] {
        [
            self.case(READ, "Read", &self.own, false),
            self.case(READ, "Read", &self.other, true),
            self.case(WRITE, "Write", &self.own, false),
            self.case(WRITE, "Write", &self.other, true),
        ]
    }

    fn case(&self, name: &'static str, tool: &str, folder: &Path, blocks: bool) -> Case {
        Case {
            name,
            blocks,
            args: [
                json!({"tool_name": tool}),
                json!({"file_path": folder.join("file.rs")}),
                json!({"_agent_workspace_dir": self.own}),
                json!(CALLER),
            ],
        }
    }
}

struct Case {
    name: &'static str,
    blocks: bool,
    args: [Value; 4],
}

async fn run_pass(
    root: &Path,
    path_host: Option<&PathHost>,
    case: &Case,
    queries: Option<&mut (dyn HelperQueries + Send)>,
) -> PassOutcome {
    let driver = PassDriver::new(CompiledRules::new(
        Arc::new(rule_functions),
        Arc::new(Templates::new()),
    ));
    let variables: Map<_, _> = ["event_arg", "tool_arg", "variables_arg", "caller_arg"]
        .into_iter()
        .map(str::to_owned)
        .zip(case.args.iter().cloned())
        .collect();
    let expression = format!(
        "{}(variables.event_arg, variables.tool_arg, variables.variables_arg, variables.caller_arg)",
        case.name
    );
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
            {"type": "block", "when": expression, "reason": "Workspace helper fixture"}
        ]),
    );
    let outcome = driver
        .evaluate(&Rows(vec![rule]), &input, &mut reads, queries, None)
        .await
        .expect("workspace helper fixture pass completes");
    assert!(host.0.into_inner().unwrap().is_empty());
    outcome
}

#[tokio::test]
async fn workspace_helpers_with_both_readers_match_direct_dispatch_in_the_rule_pass() {
    let fixture = Fixture::new();
    let local = LocalCheckout::default();
    let mut node = ScriptedCheckout::new(std::iter::empty());
    let mut checkout = CheckoutReads::new(
        EpochScope::Local,
        fixture.root.to_str().unwrap(),
        &local,
        &mut node,
    );
    let mut direct_queries = Queries::default();
    let empty_args = Args::default();
    for &name in INVENTORY {
        let expected = matches!(name, READ | WRITE);
        assert_eq!(
            is_workspace_helper(name),
            expected,
            "{name} rule registration"
        );
        let registered = call_workspace_helper(
            &mut Reads::new(&mut direct_queries),
            &mut checkout,
            &fixture.host,
            &mut LocalIdentities,
            name,
            &empty_args,
        )
        .await;
        assert_eq!(
            registered.is_some(),
            expected,
            "{name} dispatcher registration"
        );
    }
    assert!(direct_queries.reads.is_empty());

    let mut mismatches = Vec::new();
    for case in fixture.cases() {
        let args = Args {
            positional: case
                .args
                .iter()
                .map(|value| ConditionValue::from_json(value).expect("workspace fixture value"))
                .collect(),
            keywords: Vec::new(),
        };
        direct_queries.reads.clear();
        let direct = call_workspace_helper(
            &mut Reads::new(&mut direct_queries),
            &mut checkout,
            &fixture.host,
            &mut LocalIdentities,
            case.name,
            &args,
        )
        .await
        .expect("registered workspace helper")
        .expect("direct workspace fixture dispatch succeeds");
        assert_eq!(
            direct.to_json(),
            json!(case.blocks),
            "{} fixture verdict",
            case.name
        );
        assert_eq!(
            direct_queries.reads.first().copied(),
            Some("assigned_run_checkout"),
            "{} fixture read coverage",
            case.name,
        );

        let mut pass_queries = Queries::default();
        let outcome = run_pass(
            &fixture.root,
            Some(&fixture.host),
            &case,
            Some(&mut pass_queries),
        )
        .await;
        let expected = (
            case.blocks,
            Some(direct.to_json()),
            direct_queries.reads.repeat(2),
        );
        let actual = (
            outcome.outcome == Outcome::Block,
            outcome.eager_changes.get(ANSWER).cloned(),
            pass_queries.reads,
        );
        if actual != expected {
            mismatches.push((case.name, case.blocks, expected, actual));
        }
    }
    assert!(mismatches.is_empty(), "{mismatches:#?}");
}

#[tokio::test]
async fn workspace_helpers_fail_closed_when_either_reader_is_missing() {
    let fixture = Fixture::new();
    for case in fixture.cases() {
        let mut queries = Queries::default();
        for (host, reader) in [
            (None, Some(&mut queries as &mut (dyn HelperQueries + Send))),
            (Some(&fixture.host), None),
        ] {
            let outcome = run_pass(&fixture.root, host, &case, reader).await;
            assert_eq!(
                (outcome.outcome, outcome.eager_changes.get(ANSWER)),
                (Outcome::Block, None),
                "{} with host present: {}",
                case.name,
                host.is_some(),
            );
        }
        assert!(
            queries.reads.is_empty(),
            "{} queried without both readers",
            case.name
        );
    }
}
