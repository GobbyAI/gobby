//! `gobby sync` checks its options, then hands the work to `gdaemon content-sync`.

use std::process::{Output, Stdio};

use tokio::io::AsyncWriteExt;

use super::config_verb::{assert_exit, text, OperatorProgram};
use super::sessions_verbs::cli_golden::CliGolden;

/// Nothing listens here, so a request would fail the command.
const NO_DAEMON: &str = "http://127.0.0.1:1";

async fn sync(program: &OperatorProgram, options: &[&str]) -> Output {
    let arguments: Vec<_> = std::iter::once("sync")
        .chain(options.iter().copied())
        .collect();
    program.run(NO_DAEMON, None, &arguments).await
}

#[tokio::test]
async fn sync_hands_every_option_to_the_one_shot_and_returns_its_exit_code() {
    let program = OperatorProgram::new();
    program.install_gdaemon("echo \"ran $*\"\necho \"one-shot warning\" >&2\nexit 7");
    let options = [
        "--force",
        "--verify-only",
        "--fail-on-verify",
        "--type",
        "rules",
        "--type",
        "workflows",
        "--verbose",
        "--reinstall",
        "all",
    ];

    let output = sync(&program, &options).await;

    assert_exit(&output, 7);
    assert_eq!(
        text(&output.stdout),
        format!("ran content-sync {}\n", options.join(" "))
    );
    assert_eq!(text(&output.stderr), "one-shot warning\n");
}

#[tokio::test]
async fn sync_accepts_type_and_reinstall_names_in_any_case() {
    let program = OperatorProgram::new();
    program.install_gdaemon("echo \"ran $*\"");

    let output = sync(&program, &["--type=Skills", "--reinstall", "PIPELINES"]).await;

    assert_exit(&output, 0);
    assert_eq!(
        text(&output.stdout),
        "ran content-sync --type skills --reinstall pipelines\n"
    );
}

#[tokio::test]
async fn sync_lets_the_one_shot_read_the_operators_answer() {
    let program = OperatorProgram::new();
    program.install_gdaemon("read answer\necho \"answered $answer\"");
    let mut child = program
        .command(NO_DAEMON, None, &["sync", "--reinstall", "rules"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("start sync");
    let mut stdin = child.stdin.take().expect("sync's input");
    // A command that never starts the one-shot may close its input first; the output shows that.
    let _ = stdin.write_all(b"y\n").await;
    drop(stdin);

    let output = child.wait_with_output().await.expect("sync's output");

    assert_exit(&output, 0);
    assert_eq!(text(&output.stdout), "answered y\n");
}

#[tokio::test]
async fn sync_without_an_installed_gdaemon_exits_three() {
    let output = sync(&OperatorProgram::new(), &[]).await;

    assert_exit(&output, 3);
    assert!(output.stdout.is_empty());
    assert!(text(&output.stderr).contains("gdaemon is not installed"));
}

#[tokio::test]
async fn sync_refuses_unknown_names_before_the_one_shot_runs() {
    let program = OperatorProgram::new();
    program.install_gdaemon("echo ran");
    let golden = CliGolden::load("cli_v1b_sync_unknown_type").expect("sync golden");
    let arguments: Vec<_> = golden.invocation.argv.iter().map(String::as_str).collect();

    let output = program.run(NO_DAEMON, None, &arguments).await;

    golden.assert_output(
        output.status.code().expect("normal exit"),
        text(&output.stdout),
        text(&output.stderr),
    );

    let output = sync(&program, &["--reinstall", "skills"]).await;
    assert_exit(&output, 2);
    assert!(output.stdout.is_empty());
    assert_eq!(
        text(&output.stderr),
        "Usage: gobby sync [OPTIONS]\nTry 'gobby sync --help' for help.\n\n\
         Error: Invalid value for '--reinstall': 'skills' is not one of 'rules', 'agents', \
         'pipelines', 'variables', 'all'.\n"
    );
}
