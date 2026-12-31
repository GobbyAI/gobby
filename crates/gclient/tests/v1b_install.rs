//! Installer input checks and uninstall confirmation run before setup or removal.

use std::fs;
use std::process::{Output, Stdio};

use super::config_verb::{assert_exit, text, OperatorProgram};
use super::sessions_verbs::cli_golden::CliGolden;

async fn run_without_input(program: &OperatorProgram, argv: &[&str]) -> Output {
    program
        .command("http://127.0.0.1:1", None, argv)
        .env("HOME", program.home())
        .env("USERPROFILE", program.home())
        .stdin(Stdio::null())
        .output()
        .await
        .expect("run the operator command in a temporary home")
}

#[tokio::test]
async fn full_install_refuses_noninteractive_stdin_without_the_flag() {
    let program = OperatorProgram::new();
    let golden = CliGolden::load("cli_v1b_install_no_tty").expect("install golden");
    let argv: Vec<_> = golden.invocation.argv.iter().map(String::as_str).collect();

    let output = run_without_input(&program, &argv).await;

    assert!(!program.home().join("bootstrap.yaml").exists());
    golden.assert_output(
        output.status.code().expect("normal exit"),
        text(&output.stdout),
        text(&output.stderr),
    );
}

#[tokio::test]
async fn install_refuses_an_embedding_provider_without_a_url() {
    let program = OperatorProgram::new();
    let output = run_without_input(
        &program,
        &[
            "install",
            "--no-interactive",
            "--embedding-provider",
            "ollama",
        ],
    )
    .await;

    assert!(!program.home().join("bootstrap.yaml").exists());
    assert!(output.stdout.is_empty());
    assert_exit(&output, 2);
    assert!(text(&output.stderr).contains("--embedding-provider requires --embedding-url."));
}

#[tokio::test]
async fn uninstall_shows_confirmation_and_preserves_the_hook_on_eof() {
    let program = OperatorProgram::new();
    let hooks = program.cwd().join(".git/hooks");
    fs::create_dir_all(&hooks).expect("create disposable hook directory");
    let hook = hooks.join("reference-transaction");
    let original = b"#!/bin/sh\n# User reference hook\n";
    fs::write(&hook, original).expect("write the existing reference hook");
    let golden = CliGolden::load("cli_v1b_uninstall_unconfirmed").expect("uninstall golden");
    let argv: Vec<_> = golden.invocation.argv.iter().map(String::as_str).collect();

    let output = run_without_input(&program, &argv).await;

    assert_eq!(fs::read(hook).expect("read the preserved hook"), original);
    golden.assert_output(
        output.status.code().expect("normal exit"),
        text(&output.stdout),
        text(&output.stderr),
    );
}
