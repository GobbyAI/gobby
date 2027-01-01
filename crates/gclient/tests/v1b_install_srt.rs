//! Named SRT installation delegates through the managed one-shot boundary.

use std::fs;
use std::process::{Output, Stdio};

use super::config_verb::{assert_exit, text, OperatorProgram};

fn installed_program(body: &str) -> OperatorProgram {
    let program = OperatorProgram::new();
    fs::write(program.home().join("bootstrap.yaml"), "{}\n").expect("fixture bootstrap");
    program.install_gdaemon(body);
    program
}

async fn install_srt(program: &OperatorProgram) -> Output {
    program
        .command("http://127.0.0.1:1", None, &["install", "srt"])
        .env("HOME", program.home())
        .env("USERPROFILE", program.home())
        .env("PATH", program.home().join("bin"))
        .stdin(Stdio::null())
        .output()
        .await
        .expect("run SRT install in a disposable home")
}

#[tokio::test]
async fn named_srt_install_requires_an_existing_gobby_install() {
    let program = OperatorProgram::new();

    let output = install_srt(&program).await;

    assert_exit(&output, 2);
    assert!(text(&output.stderr).contains("Gobby is not installed; run `gobby install` first."));
}

#[tokio::test]
async fn named_srt_install_calls_the_managed_one_shot() {
    let program = installed_program(
        r#"[ "$#" -eq 1 ] && [ "$1" = srt-install ] || exit 64
printf 'installed\n' > "$GOBBY_HOME/srt-step""#,
    );

    let output = install_srt(&program).await;

    assert_exit(&output, 0);
    assert_eq!(text(&output.stdout), "SRT runner component complete.\n");
    assert_eq!(
        fs::read_to_string(program.home().join("srt-step")).expect("SRT one-shot marker"),
        "installed\n"
    );
}

#[tokio::test]
async fn named_srt_install_reports_the_managed_one_shot_failure() {
    let program = installed_program(
        r#"[ "$#" -eq 1 ] && [ "$1" = srt-install ] || exit 64
printf 'SRT install verification failed\n' >&2
exit 1"#,
    );

    let output = install_srt(&program).await;

    assert_exit(&output, 1);
    assert!(text(&output.stderr).contains("SRT install verification failed"));
    assert!(text(&output.stdout).is_empty());
}
