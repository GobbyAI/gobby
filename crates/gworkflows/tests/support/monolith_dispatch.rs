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
    assert_monolith_pass(
        reads,
        project_path,
        vars,
        &Map::new(),
        "outstanding_monolith_paths()",
        expected,
    )
    .await;
}

async fn assert_monolith_pass(
    reads: &mut CheckoutReads<'_, ScriptedCheckout>,
    project_path: Option<&str>,
    vars: &Value,
    data: &Map<String, Value>,
    call: &str,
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
    let rule = skill_rule(
        1,
        Some(&format!("bool({call})")),
        json!([{
            "type": "block",
            "reason": format!("{REASON_PREFIX}{{{{ {call} | join(', ') }}}}"),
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

async fn assert_projected(fixture: &Fixture, data: Value, call: &str, expected: &[&str]) {
    let local = LocalCheckout::default();
    let mut node = ScriptedCheckout::new([]);
    let cwd = fixture.root.to_str().expect("fixture checkout path");
    let mut reads = CheckoutReads::new(EpochScope::Local, cwd, &local, &mut node);
    assert_monolith_pass(
        &mut reads,
        Some(cwd),
        &json!({}),
        data.as_object().expect("fixture event data"),
        call,
        expected,
    )
    .await;
    assert!(node.is_complete());
}

#[tokio::test]
async fn projected_monolith_lists_a_missing_file_with_projected_content() {
    let fixture = Fixture::new();
    assert_projected(
        &fixture,
        json!({"tool_input": {"file_path": "new/nested/source.py", "content": "x\n".repeat(1000)}}),
        "projected_monolith_paths()",
        &["new/nested/source.py"],
    )
    .await;
}

#[tokio::test]
async fn projected_monolith_lists_current_and_projected_limits_in_change_order() {
    let fixture = Fixture::new();
    fixture.source("shrink.py", 1000);
    assert_projected(
        &fixture,
        json!({"tool_input": {"changes": [
            {"path": "below.py", "content": "x\n".repeat(999)},
            {"path": "shrink.py", "content": "short\n"},
            false,
            {"file_path": "cross.py", "content": "x\n".repeat(1000),
             "edits": [{"old": "x\n", "new": "", "replace_all": true}]},
            {"path": "./cross.py"}
        ]}}),
        "projected_monolith_paths()",
        &["shrink.py", "cross.py"],
    )
    .await;
}

#[tokio::test]
async fn projected_monolith_applies_ordered_edits_using_the_updated_text() {
    let fixture = Fixture::new();
    fixture.write(
        "sequence.py",
        format!("{}anchor\nanchor\n", "x\n".repeat(996)),
    );
    assert_projected(
        &fixture,
        json!({"tool_input": {"file_path": "sequence.py", "edits": [
            {"old_string": "anchor\n", "new_string": "intermediate\n", "replace_all": true},
            {"old_text": "intermediate\n", "new_text": "one\ntwo\n", "replace_all": true}
        ]}}),
        "projected_monolith_paths()",
        &["sequence.py"],
    )
    .await;
}

#[tokio::test]
async fn projected_monolith_distinguishes_first_edit_from_replace_all() {
    let fixture = Fixture::new();
    let text = format!("{}anchor\nanchor\n", "x\n".repeat(996));
    fixture.write("first.py", &text);
    fixture.write("all.py", &text);
    assert_projected(
        &fixture,
        json!({"tool_input": {"changes": [
            {"file_path": "first.py", "old": "anchor\n", "new": "anchor\nadded\n"},
            {"file_path": "all.py", "old": "anchor\n", "new": "anchor\nadded\n", "replace_all": true}
        ]}}),
        "projected_monolith_paths()",
        &["all.py"],
    )
    .await;
}

#[tokio::test]
async fn projected_monolith_counts_patch_add_update_move_and_delete() {
    let fixture = Fixture::new();
    fixture.source("original.py", 999);
    fixture.source("deleted.py", 1000);
    let patch = format!(
        "*** Begin Patch\n*** Add File: below.py\n{}+++ ignored\n\
         *** Add File: added.py\n{}\
         *** Update File: original.py\n*** Move to: nested/moved.py\n@@\n-x\n+y\n+z\n\
         *** Delete File: deleted.py\n*** End Patch\n",
        "+x\n".repeat(999),
        "+x\n".repeat(1000),
    );
    assert_projected(
        &fixture,
        json!({"tool_input": {"patch": patch}}),
        "projected_monolith_paths()",
        &["added.py", "original.py", "nested/moved.py", "deleted.py"],
    )
    .await;
}

#[tokio::test]
async fn projected_monolith_uses_explicit_arguments_and_deduplicates_fallback_paths() {
    let fixture = Fixture::new();
    for path in ["context.py", "event.py", "input.py"] {
        fixture.source(path, 1000);
    }
    assert_projected(
        &fixture,
        json!({
            "tool_input": {"file_path": "context.py"},
            "canonical_file_paths": ["context.py"]
        }),
        "projected_monolith_paths(tool_input={'file_paths': ['./event.py', 'input.py']}, event_data={'canonical_file_paths': ['event.py']})",
        &["event.py", "input.py"],
    )
    .await;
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

async fn assert_projected_paths(fixture: &Fixture, paths: &[&str], expected: &[&str]) {
    assert_projected(
        fixture,
        json!({"tool_input": {"file_paths": paths}}),
        "projected_monolith_paths()",
        expected,
    )
    .await;
}

#[cfg(unix)]
fn hard_link_fixture() -> Fixture {
    let fixture = Fixture::new();
    fixture.source("source.py", 10);
    fs::hard_link(
        fixture.root.join("source.py"),
        fixture.root.join("linked.py"),
    )
    .expect("fixture hard link");
    fixture
}

#[cfg(unix)]
#[tokio::test]
async fn outstanding_monolith_lists_a_hard_link_as_unavailable() {
    let fixture = hard_link_fixture();
    fixture
        .expect(
            &ledger(["linked.py"]),
            &["linked.py (checkout_read_unavailable: hard_link (local))"],
        )
        .await;
}

#[cfg(unix)]
#[tokio::test]
async fn projected_monolith_lists_a_hard_link_as_unavailable() {
    let fixture = hard_link_fixture();
    assert_projected_paths(
        &fixture,
        &["linked.py"],
        &["linked.py (checkout_read_unavailable: hard_link (local))"],
    )
    .await;
}

#[cfg(unix)]
fn unreadable_fixture() -> Option<Fixture> {
    use std::os::unix::fs::PermissionsExt as _;

    if nix::unistd::geteuid().is_root() {
        return None;
    }
    let fixture = Fixture::new();
    fixture.source("unreadable.py", 10);
    fs::set_permissions(
        fixture.root.join("unreadable.py"),
        fs::Permissions::from_mode(0o000),
    )
    .expect("fixture denies source reads");
    Some(fixture)
}

#[cfg(unix)]
#[tokio::test]
async fn outstanding_monolith_lists_an_unreadable_file_as_unavailable() {
    let Some(fixture) = unreadable_fixture() else {
        return;
    };
    fixture
        .expect(
            &ledger(["unreadable.py"]),
            &["unreadable.py (checkout_read_unavailable: unreadable (local))"],
        )
        .await;
}

#[cfg(unix)]
#[tokio::test]
async fn projected_monolith_lists_an_unreadable_file_as_unavailable() {
    let Some(fixture) = unreadable_fixture() else {
        return;
    };
    assert_projected_paths(
        &fixture,
        &["unreadable.py"],
        &["unreadable.py (checkout_read_unavailable: unreadable (local))"],
    )
    .await;
}

#[tokio::test]
async fn monolith_helpers_do_not_list_a_directory_with_a_source_extension() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.root.join("directory.py")).expect("fixture source-named directory");
    fixture.expect(&ledger(["directory.py"]), &[]).await;
    assert_projected_paths(&fixture, &["directory.py"], &[]).await;
}

#[cfg(unix)]
fn dangling_link_fixture() -> Fixture {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new();
    symlink("missing.md", fixture.root.join("link.py")).expect("fixture guard-path link");
    symlink("missing.py", fixture.root.join("link.md")).expect("fixture guard-path target");
    symlink(
        fixture.outside.join("missing.py"),
        fixture.root.join("outside.py"),
    )
    .expect("fixture outside link");
    fixture
}

#[cfg(unix)]
#[tokio::test]
async fn projected_monolith_lists_only_confined_dangling_links() {
    let fixture = dangling_link_fixture();
    assert_projected_paths(
        &fixture,
        &["link.py", "link.md", "outside.py"],
        &[
            "link.py (checkout_read_unavailable: dangling_link (local))",
            "link.md (checkout_read_unavailable: dangling_link (local))",
        ],
    )
    .await;
}

#[cfg(unix)]
#[tokio::test]
async fn outstanding_monolith_does_not_list_dangling_links() {
    let fixture = dangling_link_fixture();
    fixture
        .expect(&ledger(["link.py", "link.md", "outside.py"]), &[])
        .await;
}

#[tokio::test]
async fn projected_monolith_lists_only_confined_missing_parent_traversal() {
    let fixture = Fixture::new();
    assert_projected_paths(
        &fixture,
        &["missing/../source.py", "missing/../../outside/escaped.py"],
        &["source.py (checkout_read_unavailable: parent_traversal (local))"],
    )
    .await;
}

#[tokio::test]
async fn projected_monolith_keeps_unavailability_regardless_of_path_order() {
    let fixture = Fixture::new();
    fixture.source("source.py", 10);
    for paths in [
        ["source.py", "missing/../source.py"],
        ["missing/../source.py", "source.py"],
    ] {
        assert_projected_paths(
            &fixture,
            &paths,
            &["source.py (checkout_read_unavailable: parent_traversal (local))"],
        )
        .await;
    }
}

#[tokio::test]
async fn outstanding_monolith_does_not_list_missing_parent_traversal() {
    let fixture = Fixture::new();
    fixture.expect(&ledger(["missing/../source.py"]), &[]).await;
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
