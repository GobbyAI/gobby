//! The operator command delegates to the native one-shot in its sealed home.

use super::config_verb::{assert_exit, text, OperatorProgram};

#[tokio::test]
async fn build_sweep_passes_switches_and_returns_the_child_status() {
    let program = OperatorProgram::new();
    program.install_gdaemon("echo \"ran $*\"\necho \"one-shot error\" >&2\nexit 1");

    let output = program
        .run(
            "http://127.0.0.1:1",
            None,
            &["build-sweep", "--apply", "--json"],
        )
        .await;

    assert_exit(&output, 1);
    assert_eq!(text(&output.stdout), "ran build-sweep --apply --json\n");
    assert_eq!(text(&output.stderr), "one-shot error\n");
}
