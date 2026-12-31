use std::fs;

use crate::config_verb::{text, OperatorProgram};
use crate::sessions_verbs::cli_golden::CliGolden;

const OFFLINE: &str = "http://127.0.0.1:0";

#[tokio::test]
async fn restore_unknown_option_matches_the_recording_offline() {
    let golden = CliGolden::load("cli_v4_memory_restore_unknown_option").expect("restore golden");
    let args: Vec<_> = golden.invocation.argv.iter().map(String::as_str).collect();
    let output = OperatorProgram::new().run(OFFLINE, None, &args).await;

    golden.assert_output(
        output.status.code().expect("command exit code"),
        text(&output.stdout),
        text(&output.stderr),
    );
}

#[tokio::test]
async fn restore_reports_the_resolved_explicit_missing_path_offline() {
    let golden = CliGolden::load("cli_v4_memory_restore_missing_file").expect("restore golden");
    let program = OperatorProgram::new();
    let output = program
        .run(
            OFFLINE,
            None,
            &["memory", "restore", "--input", "synthetic-missing.jsonl"],
        )
        .await;
    let cwd = program.cwd().canonicalize().expect("resolve fixture cwd");
    let stderr = text(&output.stderr).replace(cwd.to_str().expect("UTF-8 cwd"), "@root:cwd@");

    golden.assert_output(
        output.status.code().expect("command exit code"),
        text(&output.stdout),
        &stderr,
    );
}

#[tokio::test]
async fn restore_missing_default_is_a_quiet_noop_offline() {
    let program = OperatorProgram::new();
    let output = program.run(OFFLINE, None, &["memory", "restore"]).await;
    let default_path = program.home().join("backups").join("memories.jsonl");
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(
        text(&output.stdout),
        format!("No memory backup found at {}\n", default_path.display())
    );
    assert!(output.stderr.is_empty());

    let quiet = program
        .run(OFFLINE, None, &["memory", "restore", "-q"])
        .await;
    assert!(quiet.status.success(), "{}", text(&quiet.stderr));
    assert!(quiet.stdout.is_empty());
    assert!(quiet.stderr.is_empty());
}

#[tokio::test]
async fn restore_default_uses_the_project_marker_above_a_nested_code_index_root() {
    let program = OperatorProgram::new();
    let project = "190a0000-0000-4000-8000-000000000001";
    let project_marker = program.cwd().join(".gobby");
    let nested = program.cwd().join("nested");
    let index_marker = nested.join(".gobby");
    fs::create_dir_all(&index_marker).expect("create nested code index marker directory");
    fs::create_dir_all(&project_marker).expect("create project marker directory");
    fs::write(
        project_marker.join("project.json"),
        format!(r#"{{"id":"{project}"}}"#),
    )
    .expect("write the project marker");
    fs::write(
        index_marker.join("gcode.json"),
        r#"{"id":"190a0000-0000-4000-8000-000000000002"}"#,
    )
    .expect("write the nested code index marker");

    let output = program
        .command(OFFLINE, None, &["memory", "restore"])
        .current_dir(nested)
        .output()
        .await
        .expect("run restore from the nested root");
    let expected = program
        .home()
        .join("backups")
        .join(project)
        .join("memories.jsonl");
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(
        text(&output.stdout),
        format!("No memory backup found at {}\n", expected.display())
    );
}

#[tokio::test]
async fn restore_refuses_a_non_utf8_project_marker() {
    let program = OperatorProgram::new();
    let marker = program.cwd().join(".gobby");
    fs::create_dir_all(&marker).expect("create project marker directory");
    fs::write(marker.join("project.json"), [0xff]).expect("write the non-UTF-8 marker");

    let output = program.run(OFFLINE, None, &["memory", "restore"]).await;
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(text(&output.stderr).contains("project.json is not valid UTF-8"));
}

#[cfg(unix)]
#[tokio::test]
async fn restore_passes_the_caller_file_to_the_offline_one_shot() {
    let program = OperatorProgram::new();
    let path = program.cwd().join("synthetic-restore.jsonl");
    std::fs::write(&path, "{\"fixture\":true}\n").expect("write synthetic input");
    let resolved = path.canonicalize().expect("resolve synthetic input");
    program.install_gdaemon(
        r#"set -eu
[ "$#" = 3 ]
[ "$1" = memory-restore ]
[ "$2" = --input ]
case "$3" in
    /*/synthetic-restore.jsonl) ;;
    *) exit 9 ;;
esac
[ -f "$3" ]
printf '1\n'"#,
    );
    let output = program
        .run(
            OFFLINE,
            None,
            &["memory", "restore", "--input", "synthetic-restore.jsonl"],
        )
        .await;
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(
        text(&output.stdout),
        format!("Restored 1 memories from {}\n", resolved.display())
    );
    assert!(output.stderr.is_empty());
}
