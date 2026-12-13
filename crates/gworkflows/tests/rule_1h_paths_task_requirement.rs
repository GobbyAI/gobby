#![cfg(unix)]

use std::fs;
use std::ops::Range;
use std::os::unix::fs::symlink;

use gobby_core::hook_ledger::EpochScope;
use gobby_workflows::condition::helpers::{call_path_helper, paths::PathHost};
use gobby_workflows::condition::regex_specs::{
    NativeCompiler, PatternCompiler, RegexRefusal, RegexSpec,
};
use gobby_workflows::condition::value::Value;
use gobby_workflows::condition::{Args, HelperError};
use gobby_workflows::seams::{CheckoutReads, LocalCheckout, memory::ScriptedCheckout};
use serde::Deserialize;
use serde_json::{Map, Value as Json};

const CASES: &str = include_str!("rule_1h_support/task_requirement_cases.json");
const HELPER: &str = "requires_task_for_any_touched_file";

#[derive(Deserialize)]
struct Case {
    group: String,
    label: String,
    args: Vec<Json>,
    #[serde(default)]
    kwargs: Map<String, Json>,
    expected: Option<bool>,
    compiles: Option<usize>,
}

#[derive(Default)]
struct CountingCompiler {
    compiles: usize,
}

impl PatternCompiler for CountingCompiler {
    type Prepared = <NativeCompiler as PatternCompiler>::Prepared;

    fn compile(&mut self, spec: &RegexSpec) -> Result<Self::Prepared, RegexRefusal> {
        self.compiles += 1;
        NativeCompiler.compile(spec)
    }

    fn group0(
        &mut self,
        prepared: &Self::Prepared,
        subject: &str,
    ) -> Result<Option<Range<usize>>, RegexRefusal> {
        NativeCompiler.group0(prepared, subject)
    }
}

fn check_group(group: &str) {
    let fixture = tempfile::tempdir().expect("isolated test tree");
    let base = fixture.path().canonicalize().expect("canonical test root");
    let root = base.join("project");
    let plans = root.join(".gobby/plans");
    fs::create_dir_all(&plans).expect("plans directory");
    fs::create_dir(root.join("elsewhere")).expect("tool working directory");
    let outside = base.join("outside.md");
    fs::write(&outside, "").expect("outside target");
    symlink(outside, plans.join("outside.md")).expect("outside symlink");

    let root = root.to_str().expect("UTF-8 fixture path");
    let escaped_root = serde_json::to_string(root).expect("quoted fixture path");
    let cases: Vec<Case> =
        serde_json::from_str(&CASES.replace("$ROOT", escaped_root.trim_matches('"')))
            .expect("test vectors");

    let local = LocalCheckout::default();
    let host = PathHost::default();
    let mut failures = Vec::new();
    let mut count = 0;
    for case in cases.into_iter().filter(|case| case.group == group) {
        count += 1;
        let args = Args {
            positional: case.args.iter().map(value).collect(),
            keywords: case
                .kwargs
                .iter()
                .map(|(key, item)| (key.as_str().into(), value(item)))
                .collect(),
        };
        let mut node = ScriptedCheckout::default();
        let mut reads = CheckoutReads::new(EpochScope::Local, root, &local, &mut node);
        let mut compiler = CountingCompiler::default();
        let actual = call_path_helper(&mut reads, &host, &mut compiler, HELPER, &args);
        let matched = match (&actual, case.expected) {
            (Some(Ok(Value::Bool(actual))), Some(expected)) => *actual == expected,
            (Some(Err(HelperError::Exception)), None) => true,
            _ => false,
        };
        if !matched
            || case
                .compiles
                .is_some_and(|count| count != compiler.compiles)
        {
            failures.push(format!(
                "{}: expected {:?} / {:?} compiles, got {actual:?} / {} compiles",
                case.label, case.expected, case.compiles, compiler.compiles
            ));
        }
    }
    assert!(count > 0, "missing fixture group {group}");
    assert!(failures.is_empty(), "{failures:#?}");
}

fn value(item: &Json) -> Value {
    Value::from_json(item).expect("synthetic argument fits native value")
}

#[test]
fn task_requirement_selects_paths_and_binds_arguments() {
    check_group("paths");
}

#[test]
fn task_requirement_applies_patterns_per_resolved_path() {
    check_group("patterns");
}

#[test]
fn task_requirement_confines_plan_artifact_grants() {
    check_group("grants");
}

#[test]
fn task_requirement_resolves_grant_roots_on_the_delivery_filesystem() {
    use std::process::Command;

    use gobby_workflows::seams::{
        CheckoutFacts, NodeReply, NodeRequest, PathFact, PathKind, memory::ScriptedRead,
    };
    use serde_json::json;
    use uuid::Uuid;

    const CHILD: &str = "GOBBY_PAIR_E_GRANT_CHILD";
    if std::env::var_os(CHILD).is_none() {
        // Give Path("") an isolated process cwd without changing the test harness's cwd.
        let fixture = tempfile::tempdir().expect("isolated checkout");
        let plans = fixture.path().join(".gobby/plans");
        fs::create_dir_all(&plans).expect("plans directory");
        symlink("loop.md", plans.join("loop.md")).expect("looping plan link");
        let output = Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "task_requirement_resolves_grant_roots_on_the_delivery_filesystem",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .current_dir(fixture.path())
            .output()
            .expect("run grant cases from the fixture");
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let grant_args = |path: &str, project: Option<&str>| {
        let mut event = json!({"canonical_structured_mutation": true});
        if let Some(project) = project {
            event["project_path"] = json!(project);
        }
        Args {
            positional: vec![value(&json!({"file_path": path}))],
            keywords: vec![
                ("event_data".into(), value(&event)),
                ("allow_plan_artifacts".into(), Value::Bool(true)),
            ],
        }
    };
    let root = std::env::current_dir().expect("fixture cwd");
    let root = root.to_str().expect("UTF-8 fixture cwd");
    let local = LocalCheckout::default();
    let host = PathHost::default();
    let mut node = ScriptedCheckout::default();
    let mut reads = CheckoutReads::new(EpochScope::Local, root, &local, &mut node);
    for (path, project, expected) in [
        (".gobby/plans/loop.md", Some(root), true),
        (".gobby/plans/new.md", Some(""), false),
        (".gobby/plans/new.md", None, true),
    ] {
        let actual = call_path_helper(
            &mut reads,
            &host,
            &mut NativeCompiler,
            HELPER,
            &grant_args(path, project),
        );
        assert!(
            matches!(actual, Some(Ok(Value::Bool(answer))) if answer == expected),
            "{path} with root {project:?}: expected {expected}, got {actual:?}"
        );
    }
    assert!(node.is_complete(), "local grants used the node seam");

    let machine = Uuid::from_u128(0x7e);
    let delivery_cwd = "/synthetic/delivery";
    let remote_root = "/synthetic/delivery/project";
    let plan = ".gobby/plans/new.md";
    let scripted_read = |cwd: &str, path: &str, resolved: &str, kind: PathKind| ScriptedRead {
        machine_id: machine,
        request: NodeRequest::Files {
            cwd: cwd.into(),
            paths: vec![path.into()],
            read_limit: None,
        },
        reply: Ok(NodeReply::Files(CheckoutFacts {
            root: remote_root.into(),
            project_id: "synthetic".into(),
            home: "/synthetic/home".into(),
            temp_dir: "/synthetic/temp".into(),
            files: vec![PathFact {
                path: path.into(),
                resolved: resolved.into(),
                kind,
                checkout_root: None,
                git_common_dir: None,
                project_root: None,
                project_id: None,
                data: None,
                truncated: false,
            }],
        })),
    };
    let mut node = ScriptedCheckout::new([
        scripted_read(delivery_cwd, "project", remote_root, PathKind::Dir),
        scripted_read(
            remote_root,
            plan,
            "/synthetic/delivery/project/.gobby/plans/new.md",
            PathKind::Missing,
        ),
    ]);
    let mut reads =
        CheckoutReads::new(EpochScope::Remote(machine), delivery_cwd, &local, &mut node);
    let actual = call_path_helper(
        &mut reads,
        &host,
        &mut NativeCompiler,
        HELPER,
        &grant_args(plan, Some("project")),
    );
    assert!(matches!(actual, Some(Ok(Value::Bool(false)))), "{actual:?}");
    assert!(node.is_complete(), "node plan grant requests: {node:?}");
}
