//! `gobby hooks status`, `enable` and `disable` against Python's recorded answers.
//!
//! Expected text comes from the REC-CLI goldens and from `fixtures/hooks/status_vectors.json`,
//! which runs Python's real click commands in-process under a temp cwd with a fake runtime.
//! Per coordinator ruling 1de8959d the vectors bind Python's config readers to cwd, so they pin
//! a status that shows the configured sections. Every project root is a tempdir and every daemon
//! is a local one-shot responder; nothing reaches a live daemon, database or real project.
//!
//! Recorded differences, which these tests pin:
//! - Python logs config read failures to stderr; status here prints nothing there.
//! - project.json is written by the shared gcore writer: a trailing newline and raw non-ASCII
//!   where Python writes neither, so content is compared parsed, with key order and mode.
//! - The shared writer refuses symlinked, hard-linked and pending-recovery markers, and a
//!   malformed file names serde's error where Python names its decoder's.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use serde_json::Value;
use tempfile::TempDir;

use super::super::run;
use super::super::tests::{closed_url, outcome, recorded, OneShot};
use super::status;
use crate::command::operator::cli_golden::CliGolden;
use crate::command::operator::{escape_terminal_text, OperatorClient, OperatorOutput};

const VECTORS: &str = include_str!("fixtures/hooks/status_vectors.json");
const RTK_BODY: &str = "synthetic-rtk-body-must-not-appear";

fn cases() -> Vec<Value> {
    let vectors: Value = serde_json::from_str(VECTORS).expect("python vectors");
    vectors["cases"].as_array().expect("cases").clone()
}

fn case(name: &str) -> Value {
    cases()
        .into_iter()
        .find(|case| case["name"] == name)
        .unwrap_or_else(|| panic!("vector {name}"))
}

fn words(case: &Value) -> Vec<String> {
    case["argv"]
        .as_array()
        .expect("argv")
        .iter()
        .map(|word| word.as_str().expect("word").to_owned())
        .collect()
}

/// A temp tree laid out as the generator lays it out: `<root>/proj` is the cwd and
/// `<root>/hookshome` the hooks dir.
struct Tree {
    _dir: TempDir,
    root: PathBuf,
    project: PathBuf,
    hooks: PathBuf,
}

impl Tree {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonical root");
        let project = root.join("proj");
        let hooks = root.join("hookshome");
        fs::create_dir_all(project.join(".gobby")).expect("project dir");
        fs::create_dir(&hooks).expect("hooks dir");
        Self {
            _dir: dir,
            root,
            project,
            hooks,
        }
    }

    fn for_case(case: &Value) -> Self {
        let tree = Self::new();
        if let Some(text) = case["project"].as_str() {
            tree.write_marker(text);
        }
        if case["installed"] == true {
            fs::write(tree.hooks.join("validate_settings.py"), "").expect("install marker");
        }
        tree
    }

    fn marker(&self) -> PathBuf {
        self.project.join(".gobby").join("project.json")
    }

    fn write_marker(&self, text: &str) {
        fs::write(self.marker(), text).expect("project.json");
        #[cfg(unix)]
        fs::set_permissions(self.marker(), fs::Permissions::from_mode(0o644)).expect("mode");
    }

    fn env(&self, disabled: Option<&str>) -> HashMap<String, OsString> {
        let mut env = HashMap::from([(
            "GOBBY_HOOKS_DIR".to_owned(),
            self.hooks.as_os_str().to_owned(),
        )]);
        if let Some(value) = disabled {
            env.insert("GOBBY_HOOKS_DISABLED".into(), value.into());
        }
        env
    }

    fn expand(&self, text: &str) -> String {
        text.replace("<ROOT>", &self.root.display().to_string())
    }
}

async fn status_in(
    tree: &Tree,
    url: &str,
    arguments: &[String],
    disabled: Option<&str>,
) -> OperatorOutput {
    let client = OperatorClient::new(url, Some("operator")).expect("operator client");
    let env = tree.env(disabled);
    let lookup = |name: &str| env.get(name).cloned();
    let words: Vec<&str> = arguments[1..].iter().map(String::as_str).collect();
    status(&words, &tree.project, &client, &lookup).await
}

async fn run_in(cwd: &Path, arguments: &[String]) -> OperatorOutput {
    let client = OperatorClient::new(&closed_url().await, Some("operator")).expect("client");
    run(arguments, cwd, &client).await
}

/// The RTK route's answer for a vector: its status object, or its failing status with a
/// body that must never print.
async fn rtk_daemon(case: &Value) -> OneShot {
    if case["rtk"].is_object() {
        let body = serde_json::to_string(&case["rtk"]).expect("rtk body");
        OneShot::start(200, body).await
    } else {
        let status =
            u16::try_from(case["rtk_error_status"].as_u64().expect("rtk status")).expect("status");
        OneShot::start(status, RTK_BODY.into()).await
    }
}

#[track_caller]
fn assert_output(tree: &Tree, case: &Value, output: &OperatorOutput, stderr: &str) {
    let name = &case["name"];
    assert_eq!(
        output.stdout,
        tree.expand(case["stdout"].as_str().expect("stdout")),
        "stdout: {name}"
    );
    assert_eq!(output.stderr, stderr, "stderr: {name}");
    assert_eq!(
        i64::from(output.exit),
        case["exit"].as_i64().expect("exit"),
        "exit: {name}"
    );
}

fn status_cases() -> Vec<Value> {
    cases()
        .into_iter()
        .filter(|case| {
            let name = case["name"].as_str().expect("name");
            name.starts_with("status_")
                && case["argv"].as_array().is_some_and(|argv| {
                    argv.iter().all(|word| word == "status" || word == "--json")
                })
        })
        .collect()
}

#[tokio::test]
async fn status_matches_python() {
    let cases = status_cases();
    assert_eq!(cases.len(), 30, "status vectors");
    for case in cases {
        let tree = Tree::for_case(&case);
        let daemon = rtk_daemon(&case).await;
        let disabled = case["env_disabled"].as_str();
        let output = status_in(&tree, &daemon.url, &words(&case), disabled).await;
        // Python logs config read failures to stderr; status here prints nothing there.
        assert_output(&tree, &case, &output, "");
        assert!(
            !output.stdout.contains(RTK_BODY),
            "{}: route body",
            case["name"]
        );
        let seen = daemon.take().expect("status asks the RTK route");
        assert_eq!(seen.request_line, "GET /api/rtk/status HTTP/1.1");
    }
}

#[tokio::test]
async fn status_replays_the_recorded_golden() {
    let golden = CliGolden::load("cli_v5a_hooks_status").expect("recorded status");
    let tree = Tree::new();
    let body = r#"{"binary_path":null,"version":null,"rule_enabled":false,"direct_artifact_conflicts":[],"health":"disabled","managed_binary":false}"#;
    let daemon = OneShot::start(200, body.into()).await;
    let output = status_in(&tree, &daemon.url, &golden.invocation.argv[1..], None).await;
    assert_eq!(outcome(&output), recorded(&golden));
}

#[tokio::test]
async fn status_failed_route_reads_keep_pythons_shape() {
    let base = case("status_no_project");
    let expected = base["stdout"].as_str().expect("stdout");
    let tree = Tree::new();
    let arguments = vec!["status".to_owned()];

    let down = status_in(&tree, &closed_url().await, &arguments, None).await;
    assert_eq!(
        down.stdout,
        expected.replace("HTTP 404", "daemon request failed")
    );
    assert_eq!((down.exit, down.stderr.as_str()), (0, ""));

    let daemon = OneShot::start(200, "[]".into()).await;
    let list = status_in(&tree, &daemon.url, &arguments, None).await;
    assert_eq!(
        list.stdout,
        expected.replace("HTTP 404", "daemon returned a non-object reply")
    );
    assert_eq!(list.exit, 0);
}

#[tokio::test]
async fn status_renders_route_text_through_the_terminal_escape() {
    let tree = Tree::new();
    let body = r#"{"health":"ok\u001b[31m","error":"bad\u0007"}"#;
    let daemon = OneShot::start(200, body.into()).await;
    let output = status_in(&tree, &daemon.url, &["status".into()], None).await;
    for line in [
        format!("  Health: {}\n", escape_terminal_text("ok\u{1b}[31m")),
        format!("  Error: {}\n", escape_terminal_text("bad\u{7}")),
    ] {
        assert!(
            output.stdout.contains(&line),
            "{line:?} in {:?}",
            output.stdout
        );
    }
    assert!(
        !output.stdout.contains('\u{1b}'),
        "escape byte printed: {:?}",
        output.stdout
    );
    assert!(
        !output.stdout.contains('\u{7}'),
        "bell byte printed: {:?}",
        output.stdout
    );
}

fn project_case_names() -> Vec<&'static str> {
    vec![
        "disable_keeps_order",
        "disable_appends",
        "enable_keeps_order",
        "enable_absent_key",
        "enable_missing",
        "disable_missing",
        "enable_list",
        "disable_str",
        "enable_null",
    ]
}

#[tokio::test]
async fn enable_and_disable_match_python() {
    for name in project_case_names() {
        let case = case(name);
        let tree = Tree::for_case(&case);
        let output = run_in(&tree.project, &words(&case)).await;
        assert_output(
            &tree,
            &case,
            &output,
            &tree.expand(case["stderr"].as_str().expect("stderr")),
        );
        let marker = tree.marker();
        match case["after"] {
            Value::Null if case["project"].is_null() => {
                assert!(!marker.exists(), "{name}: no file is created");
            }
            ref after => {
                let written: Value =
                    serde_json::from_str(&fs::read_to_string(&marker).expect("marker"))
                        .expect("written json");
                // Key order counts: compare the serialized forms.
                assert_eq!(
                    serde_json::to_string(&written).expect("written"),
                    serde_json::to_string(after).expect("after"),
                    "{name}: content"
                );
                let mode = fs::metadata(&marker).expect("mode").permissions().mode() & 0o777;
                assert_eq!(format!("0o{mode:o}"), case["mode"], "{name}: mode");
            }
        }
    }
}

#[tokio::test]
async fn enable_malformed_names_pythons_prefix() {
    let case = case("enable_malformed");
    let tree = Tree::for_case(&case);
    let output = run_in(&tree.project, &words(&case)).await;
    let prefix = format!(
        "Failed to read project.json: Project metadata at {} is not valid UTF-8 JSON: ",
        tree.marker().display()
    );
    assert!(
        output.stderr.starts_with(&prefix),
        "stderr {:?}",
        output.stderr
    );
    assert!(output.stderr.ends_with('\n'), "stderr {:?}", output.stderr);
    assert_eq!((output.exit, output.stdout.as_str()), (1, ""));
    assert_eq!(fs::read_to_string(tree.marker()).expect("marker"), "{");
}

#[tokio::test]
async fn usage_matches_python() {
    for name in [
        "status_help",
        "status_unknown_option",
        "status_extra",
        "enable_help",
        "enable_unknown_option",
        "disable_help",
        "disable_extra",
    ] {
        let case = case(name);
        let tree = Tree::new();
        let output = run_in(&tree.project, &words(&case)).await;
        assert_output(
            &tree,
            &case,
            &output,
            case["stderr"].as_str().expect("stderr"),
        );
    }
    for name in [
        "cli_v5a_hooks_status_unknown_option",
        "cli_v5a_hooks_enable_not_a_project",
    ] {
        let golden = CliGolden::load(name).expect("recorded case");
        let cwd = tempfile::tempdir().expect("cwd");
        let output = run_in(cwd.path(), &golden.invocation.argv[1..]).await;
        assert_eq!(outcome(&output), recorded(&golden));
    }
}

/// Security reader 10177305: each refusal names its reason, exits non-zero and leaves the
/// marker and anything it points at untouched.
#[tokio::test]
async fn enable_and_disable_refuse_unsafe_markers() {
    let refuse = |output: &OperatorOutput, expected: String| {
        assert_eq!(
            output,
            &OperatorOutput {
                exit: 1,
                stdout: String::new(),
                stderr: expected,
            }
        );
    };

    #[cfg(unix)]
    {
        // A symlinked marker: the write would land outside the checkout.
        let tree = Tree::new();
        let outside = tree.root.join("outside.json");
        fs::write(&outside, r#"{"a": 1}"#).expect("outside");
        std::os::unix::fs::symlink(&outside, tree.marker()).expect("symlink");
        for verb in ["disable", "enable"] {
            let output = run_in(&tree.project, &[verb.to_owned()]).await;
            refuse(
                &output,
                format!(
                    "Failed to update project.json: Project metadata at {} is a symbolic link\n",
                    tree.marker().display()
                ),
            );
        }
        assert_eq!(
            fs::read_to_string(&outside).expect("outside"),
            r#"{"a": 1}"#
        );

        // A hard-linked marker.
        let tree = Tree::new();
        tree.write_marker(r#"{"a": 1}"#);
        fs::hard_link(tree.marker(), tree.root.join("twin.json")).expect("hard link");
        let output = run_in(&tree.project, &["disable".to_owned()]).await;
        refuse(
            &output,
            format!(
                "Failed to update project.json: Project metadata at {} has more than one hard link\n",
                tree.marker().display()
            ),
        );
        assert_eq!(
            fs::read_to_string(tree.marker()).expect("marker"),
            r#"{"a": 1}"#
        );
    }

    // An interrupted update awaiting recovery.
    let tree = Tree::new();
    tree.write_marker(r#"{"hooks_disabled": true}"#);
    let recovery = tree.project.join(".gobby").join(".project-update-recovery");
    fs::create_dir(&recovery).expect("recovery dir");
    #[cfg(unix)]
    fs::set_permissions(&recovery, fs::Permissions::from_mode(0o700)).expect("recovery mode");
    fs::write(recovery.join("journal"), "{}").expect("recovery entry");
    let output = run_in(&tree.project, &["enable".to_owned()]).await;
    refuse(
        &output,
        format!(
            "Failed to update project.json: an interrupted project.json update is pending \
             recovery in {}\n",
            recovery.display()
        ),
    );
    assert_eq!(
        fs::read_to_string(tree.marker()).expect("marker"),
        r#"{"hooks_disabled": true}"#
    );
}

#[tokio::test]
async fn disable_waits_for_the_shared_lock_like_python() {
    let tree = Tree::new();
    tree.write_marker(r#"{"a": 1}"#);
    let guard = gobby_core::project_metadata::lock(
        &tree.project,
        gobby_core::project_metadata::MAX_LOCK_WAIT,
    )
    .expect("hold the sidecar lock");
    let output = run_in(&tree.project, &["disable".to_owned()]).await;
    drop(guard);
    assert_eq!(
        output,
        OperatorOutput {
            exit: 1,
            stdout: String::new(),
            stderr: format!(
                "Failed to update project.json: Project metadata lock for {} was not acquired: \
                 durable file lock deadline exceeded\n",
                tree.marker().display()
            ),
        }
    );
    assert_eq!(
        fs::read_to_string(tree.marker()).expect("marker"),
        r#"{"a": 1}"#
    );
}

/// The recorded V5A goldens for enable and disable. The `cwd: project` cases run in a
/// synthetic project, and each modifies its project.json as the recorded side effect says.
#[tokio::test]
async fn enable_and_disable_replay_the_recorded_goldens() {
    for name in ["cli_v5a_hooks_disable", "cli_v5a_hooks_enable"] {
        let golden = CliGolden::load(name).expect("recorded case");
        let tree = Tree::new();
        tree.write_marker(r#"{"hooks_disabled": false, "id": "synthetic"}"#);
        let output = run_in(&tree.project, &golden.invocation.argv[1..]).await;
        assert_eq!(outcome(&output), recorded(&golden));
        let written = fs::read_to_string(tree.marker()).expect("marker");
        assert_ne!(
            written, r#"{"hooks_disabled": false, "id": "synthetic"}"#,
            "{name}"
        );
    }
    let golden = CliGolden::load("cli_v5a_hooks_disable_not_a_project").expect("recorded case");
    let cwd = tempfile::tempdir().expect("cwd");
    let output = run_in(cwd.path(), &golden.invocation.argv[1..]).await;
    assert_eq!(outcome(&output), recorded(&golden));
}

/// gcore publishes only into a `.gobby` writable by its owner alone, where Python writes into
/// any. The refusal names the reason and leaves the marker unchanged (a recorded difference).
#[cfg(unix)]
#[tokio::test]
async fn enable_and_disable_refuse_a_shared_gobby_dir() {
    let tree = Tree::new();
    tree.write_marker(r#"{"a": 1}"#);
    let gobby = tree.project.join(".gobby");
    fs::set_permissions(&gobby, fs::Permissions::from_mode(0o775)).expect("group-writable");
    for verb in ["disable", "enable"] {
        let output = run_in(&tree.project, &[verb.to_owned()]).await;
        assert_eq!(
            output,
            OperatorOutput {
                exit: 1,
                stdout: String::new(),
                stderr: "Failed to write project.json: project metadata writes require a \
                         directory writable only by its owner (run: chmod g-w,o-w .gobby)\n"
                    .into(),
            },
            "{verb}"
        );
    }
    assert_eq!(
        fs::read_to_string(tree.marker()).expect("marker"),
        r#"{"a": 1}"#
    );
}
