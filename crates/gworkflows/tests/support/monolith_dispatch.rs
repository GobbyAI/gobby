use std::fs;
use std::path::{Path, PathBuf};

use gobby_workflows::seams::memory::ScriptedRead;
use gobby_workflows::seams::{
    CheckoutFacts, NodeReadError, NodeReply, NodeRequest, PathFact, PathKind,
};

use super::{
    Arc, CheckoutReads, CompiledRules, EpochScope, LocalCheckout, Map, Outcome, PassDriver,
    PassInput, Recorder, Rows, RuleTriggerEvent, ScriptedCheckout, Templates, ToolClassPolicy,
    Uuid, Value, json, rule_functions, skill_rule,
};

const NODE_ROOT: &str = "/node/project";
const MACHINE: Uuid = Uuid::from_u128(0x1234);
const READ_LIMIT: usize = 8_388_608;
const REASON_PREFIX: &str = "Over budget: ";

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    outside: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("monolith checkout fixture");
        let base = temp
            .path()
            .canonicalize()
            .expect("canonical fixture directory");
        let root = base.join("project");
        let outside = base.join("outside");
        fs::create_dir(&root).expect("fixture project");
        fs::create_dir(&outside).expect("fixture sibling directory");
        Self {
            _temp: temp,
            root,
            outside,
        }
    }

    fn write(&self, relative: &str, content: impl AsRef<[u8]>) {
        write_fixture(&self.root.join(relative), content);
    }

    fn source(&self, relative: &str, lines: usize) {
        self.write(relative, "x\n".repeat(lines));
    }

    async fn expect(&self, vars: &Value, expected: &[&str]) {
        assert_local(&self.root, self.root.to_str(), vars, expected).await;
    }
}

fn write_fixture(path: &Path, content: impl AsRef<[u8]>) {
    fs::create_dir_all(path.parent().expect("fixture parent")).expect("fixture directory");
    fs::write(path, content).expect("fixture source");
}

fn ledger(paths: impl IntoIterator<Item = impl serde::Serialize>) -> Value {
    json!({"task_edited_files": {"fixture-task": paths.into_iter().collect::<Vec<_>>()}})
}

async fn assert_pass(
    reads: &mut CheckoutReads<'_, ScriptedCheckout>,
    project_path: Option<&str>,
    vars: &Value,
    expected: &[&str],
) {
    let driver = PassDriver::new(CompiledRules::new(
        Arc::new(rule_functions),
        Arc::new(Templates::new()),
    ));
    let host = Recorder::default();
    let tool_classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let variables = vars.as_object().expect("fixture pass variables");
    let input = PassInput {
        triggers: &[RuleTriggerEvent::BeforeTool],
        event_type: RuleTriggerEvent::BeforeTool.as_str(),
        project_id: None,
        project_path,
        data: &Map::new(),
        metadata: &Map::new(),
        variables,
        is_spawned_agent: false,
        agent: None,
        tool_classes: &tool_classes,
        host: &host,
        path_host: None,
        can_rewrite_input: false,
    };
    let rule = skill_rule(
        1,
        Some("bool(outstanding_monolith_paths())"),
        json!([{
            "type": "block",
            "reason": "Over budget: {{ outstanding_monolith_paths() | join(', ') }}",
        }]),
    );
    let outcome = driver
        .evaluate(&Rows(vec![rule]), &input, reads, None, None)
        .await
        .expect("monolith fixture pass completes");
    let expected = if expected.is_empty() {
        (Outcome::ZeroMatch, Vec::new())
    } else {
        (
            Outcome::Block,
            vec![format!("{REASON_PREFIX}{}", expected.join(", "))],
        )
    };
    assert!(host.0.into_inner().unwrap().is_empty());
    let actual = (
        outcome.outcome,
        outcome
            .gates
            .into_iter()
            .map(|gate| gate.reason)
            .collect::<Vec<_>>(),
    );
    assert_eq!(actual, expected);
}

async fn assert_local(cwd: &Path, project_path: Option<&str>, vars: &Value, expected: &[&str]) {
    let local = LocalCheckout::default();
    let mut node = ScriptedCheckout::new([]);
    let mut reads = CheckoutReads::new(EpochScope::Local, cwd.to_str().unwrap(), &local, &mut node);
    assert_pass(&mut reads, project_path, vars, expected).await;
    assert!(node.is_complete());
}

#[tokio::test]
async fn outstanding_monolith_without_a_project_path_is_empty() {
    let fixture = Fixture::new();
    fixture.source("source.py", 1000);
    assert_local(&fixture.root, None, &ledger(["source.py"]), &[]).await;
}

#[tokio::test]
async fn outstanding_monolith_with_a_file_as_project_root_is_empty() {
    let fixture = Fixture::new();
    fixture.source("source.py", 1000);
    let root_file = fixture.root.join("source.py");
    assert_local(
        &fixture.root,
        root_file.to_str(),
        &ledger(["source.py"]),
        &[],
    )
    .await;
}

#[tokio::test]
async fn outstanding_monolith_without_task_edited_files_is_empty() {
    let fixture = Fixture::new();
    fixture.source("source.py", 1000);
    fixture
        .expect(&json!({"edited_files": ["source.py"]}), &[])
        .await;
}

#[tokio::test]
async fn outstanding_monolith_with_a_non_mapping_ledger_is_empty() {
    let fixture = Fixture::new();
    fixture.source("source.py", 1000);
    fixture
        .expect(&json!({"task_edited_files": ["source.py"]}), &[])
        .await;
}

#[tokio::test]
async fn outstanding_monolith_drops_an_absolute_path_outside_the_root() {
    let fixture = Fixture::new();
    let external = fixture.outside.join("source.py");
    write_fixture(&external, "x\n".repeat(1000));
    fixture.expect(&ledger([external]), &[]).await;
}

#[cfg(unix)]
#[tokio::test]
async fn outstanding_monolith_drops_a_symlink_to_oversized_source_outside_the_root() {
    let fixture = Fixture::new();
    let external = fixture.outside.join("source.py");
    write_fixture(&external, "x\n".repeat(1000));
    std::os::unix::fs::symlink(external, fixture.root.join("alias.py")).expect("fixture symlink");
    fixture.expect(&ledger(["alias.py"]), &[]).await;
}

#[cfg(unix)]
#[tokio::test]
async fn outstanding_monolith_drops_a_local_path_that_fails_resolution() {
    let fixture = Fixture::new();
    std::os::unix::fs::symlink("loop.py", fixture.root.join("loop.py"))
        .expect("fixture symlink loop");
    fixture.expect(&ledger(["loop.py"]), &[]).await;
}

#[tokio::test]
async fn outstanding_monolith_counts_a_missing_file_as_zero_lines() {
    let fixture = Fixture::new();
    fixture.expect(&ledger(["missing.py"]), &[]).await;
}

#[tokio::test]
async fn outstanding_monolith_lists_1000_but_not_999_lines() {
    let fixture = Fixture::new();
    fixture.source("src/just_under.rs", 999);
    fixture.source("src/at_limit.rs", 1000);
    fixture
        .expect(
            &ledger(["src/just_under.rs", "src/at_limit.rs"]),
            &["src/at_limit.rs"],
        )
        .await;
}

#[tokio::test]
async fn outstanding_monolith_filters_tests_generated_and_output_paths() {
    let fixture = Fixture::new();
    let paths = [
        "tests/x.py",
        "src/x.md",
        "src/test_x.py",
        "src/x_test.rs",
        "src/tests.rs",
        "src/generated_x.py",
        "src/x.baseline.ts",
        "build/x.py",
        "vendor/a/x.py",
        "src/build/x.py",
    ];
    for path in paths {
        fixture.source(path, 1000);
    }
    fixture.expect(&ledger(paths), &["src/build/x.py"]).await;
}

#[tokio::test]
async fn outstanding_monolith_counts_python_splitlines_separators() {
    let fixture = Fixture::new();
    fixture.write("cr.py", vec!["x"; 1000].join("\r"));
    fixture.write("form_feed.py", vec!["x"; 1000].join("\x0c"));
    fixture
        .expect(
            &ledger(["cr.py", "form_feed.py"]),
            &["cr.py", "form_feed.py"],
        )
        .await;
}

#[tokio::test]
async fn outstanding_monolith_counts_invalid_utf8_with_replacement() {
    let fixture = Fixture::new();
    fixture.write("source.py", [0xff, b'\n'].repeat(1000));
    fixture.expect(&ledger(["source.py"]), &["source.py"]).await;
}

#[tokio::test]
async fn outstanding_monolith_normalizes_and_deduplicates_ledger_in_first_seen_order() {
    let fixture = Fixture::new();
    fixture.source("src/z.py", 1000);
    fixture.source("src/a.py", 1000);
    fixture.source("src/ignored.py", 1000);
    let vars = json!({"task_edited_files": {
        "a": ["  src\\z.py\t", 22, {"path": "src/ignored.py"}],
        "b": "src/ignored.py",
        "c": ["src/z.py", "src/a.py"],
    }});
    fixture.expect(&vars, &["src/z.py", "src/a.py"]).await;
}

fn node_fact(path: &str, kind: PathKind) -> PathFact {
    PathFact {
        path: path.into(),
        resolved: path.into(),
        kind,
        checkout_root: Some(NODE_ROOT.into()),
        git_common_dir: None,
        project_root: Some(NODE_ROOT.into()),
        project_id: Some("fixture-project".into()),
        data: None,
        truncated: false,
    }
}

fn node_step(paths: Vec<String>, reply: Result<NodeReply, NodeReadError>) -> ScriptedRead {
    ScriptedRead {
        machine_id: MACHINE,
        request: NodeRequest::Files {
            cwd: NODE_ROOT.into(),
            paths,
            read_limit: Some(READ_LIMIT),
        },
        reply,
    }
}

fn node_files(files: Vec<PathFact>) -> ScriptedRead {
    node_step(
        files.iter().map(|fact| fact.path.clone()).collect(),
        Ok(NodeReply::Files(CheckoutFacts {
            root: NODE_ROOT.into(),
            project_id: "fixture-project".into(),
            home: "/node".into(),
            temp_dir: "/node/tmp".into(),
            files,
        })),
    )
}

async fn assert_node(
    project_path: &str,
    vars: &Value,
    steps: impl IntoIterator<Item = ScriptedRead>,
    expected: &[&str],
) {
    let local = LocalCheckout::default();
    let mut node = ScriptedCheckout::new(steps);
    let mut reads = CheckoutReads::new(EpochScope::Remote(MACHINE), NODE_ROOT, &local, &mut node);
    assert_pass(&mut reads, Some(project_path), vars, expected).await;
    assert!(node.is_complete(), "{node:?}");
}

#[tokio::test]
async fn outstanding_monolith_lists_a_node_unavailable_read_with_its_diagnostic() {
    let step = node_step(
        vec!["/node/project/source.rs".into()],
        Err(NodeReadError::TimedOut),
    );
    let diagnostic =
        format!("source.rs (checkout_read_unavailable: node_timeout (machine {MACHINE}))");
    assert_node(NODE_ROOT, &ledger(["source.rs"]), [step], &[&diagnostic]).await;
}

#[tokio::test]
async fn outstanding_monolith_lists_a_truncated_node_read_below_the_limit() {
    let mut fact = node_fact("/node/project/source.rs", PathKind::File);
    fact.truncated = true;
    fact.data = Some(b"x\n".to_vec());
    let diagnostic =
        format!("source.rs (checkout_read_unavailable: truncated (machine {MACHINE}))");
    assert_node(
        NODE_ROOT,
        &ledger(["source.rs"]),
        [node_files(vec![fact])],
        &[&diagnostic],
    )
    .await;
}

#[tokio::test]
async fn outstanding_monolith_drops_a_node_outside_fact() {
    let mut fact = node_fact("/node/project/source.rs", PathKind::Outside);
    fact.resolved = "/node/other/source.rs".into();
    fact.data = Some(b"x\n".repeat(1000));
    assert_node(
        NODE_ROOT,
        &ledger(["source.rs"]),
        [node_files(vec![fact])],
        &[],
    )
    .await;
}

#[tokio::test]
async fn outstanding_monolith_with_a_relative_node_project_path_is_empty() {
    assert_node("relative/project", &ledger(["source.rs"]), [], &[]).await;
}

#[tokio::test]
async fn outstanding_monolith_prefetches_node_paths_in_batches_of_1000() {
    let ledger_paths: Vec<_> = (0..1001)
        .map(|index| format!("src/file{index}.rs"))
        .collect();
    let steps = ledger_paths.chunks(1000).map(|chunk| {
        node_files(
            chunk
                .iter()
                .map(|path| node_fact(&format!("{NODE_ROOT}/{path}"), PathKind::Missing))
                .collect(),
        )
    });
    assert_node(NODE_ROOT, &ledger(&ledger_paths), steps, &[]).await;
}
