//! `gobby init` checks its options, then hands the work to `gdaemon project-init`.

use super::config_verb::{assert_exit, text, OperatorProgram};
use super::sessions_verbs::cli_golden::CliGolden;

/// Nothing listens here, so a request would fail the command.
const NO_DAEMON: &str = "http://127.0.0.1:1";

#[tokio::test]
async fn init_hands_name_and_path_to_the_one_shot_and_returns_its_exit_code() {
    let program = OperatorProgram::new();
    program.install_gdaemon("echo \"ran $*\"\necho \"one-shot warning\" >&2\nexit 7");
    let target = tempfile::tempdir().expect("project directory");
    let target = target.path().canonicalize().expect("resolved directory");
    let target = target.to_str().expect("UTF-8 path");

    for arguments in [
        ["init", "--name", "demo", "--path", target],
        ["init", "-n", "demo", "-C", target],
    ] {
        let output = program.run(NO_DAEMON, None, &arguments).await;

        assert_exit(&output, 7);
        assert_eq!(
            text(&output.stdout),
            format!("ran project-init --name demo --path {target}\n")
        );
        assert_eq!(text(&output.stderr), "one-shot warning\n");
    }
}

#[tokio::test]
async fn init_without_an_installed_gdaemon_exits_three() {
    let output = OperatorProgram::new().run(NO_DAEMON, None, &["init"]).await;

    assert_exit(&output, 3);
    assert!(output.stdout.is_empty());
    assert!(text(&output.stderr).contains("gdaemon is not installed"));
}

#[tokio::test]
async fn init_refuses_a_path_that_is_no_directory_before_the_one_shot_runs() {
    let program = OperatorProgram::new();
    program.install_gdaemon("echo ran");
    let home = program.home().to_str().expect("UTF-8 home");
    let golden = CliGolden::load("cli_v1b_init_missing_path").expect("init golden");
    let arguments: Vec<_> = golden
        .invocation
        .argv
        .iter()
        .map(|argument| argument.replace("@root:home@", home))
        .collect();
    let arguments: Vec<_> = arguments.iter().map(String::as_str).collect();

    let output = program.run(NO_DAEMON, None, &arguments).await;

    golden.assert_output(
        output.status.code().expect("normal exit"),
        text(&output.stdout),
        &text(&output.stderr).replace(home, "@root:home@"),
    );

    let file = program.home().join("a-file");
    std::fs::write(&file, "").expect("write a plain file");
    let file = file.to_str().expect("UTF-8 path");
    let output = program.run(NO_DAEMON, None, &["init", "-C", file]).await;
    assert_exit(&output, 2);
    assert!(output.stdout.is_empty());
    assert_eq!(
        text(&output.stderr),
        format!(
            "Usage: gobby init [OPTIONS]\nTry 'gobby init --help' for help.\n\n\
             Error: Invalid value for '-C' / '--path': Directory '{file}' is a file.\n"
        )
    );
}
