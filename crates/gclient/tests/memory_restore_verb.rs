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
