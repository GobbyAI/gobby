use super::{
    ExitReason, SrtInstallation, exec_with_private_stdin, sandbox_from_inputs, write_private,
};
use std::{
    fs,
    path::{Path, PathBuf},
};

fn installation() -> SrtInstallation {
    SrtInstallation {
        root: PathBuf::new(),
        node: PathBuf::new(),
        runner: PathBuf::new(),
    }
}

#[test]
fn the_prompt_file_is_removed_when_the_operator_lookup_fails() {
    let dir = tempfile::tempdir().expect("temp dir");
    let prompt_file = dir.path().join("run.md");
    fs::write(&prompt_file, "prompt").expect("write prompt file");

    let failure = sandbox_from_inputs(
        Err(anyhow::anyhow!("passwd lookup failed")),
        &prompt_file,
        &installation(),
    )
    .expect_err("an unresolved operator account fails the launch");

    assert_eq!(failure.reason, ExitReason::PrepareFailed);
    assert!(
        !prompt_file.exists(),
        "the prompt file must not outlive a failed preparation"
    );
}

#[test]
fn a_failed_removal_is_reported_beside_the_preparation_failure() {
    let dir = tempfile::tempdir().expect("temp dir");
    // A directory at the prompt path makes the removal fail, which is not a missing file.
    let prompt_file = dir.path().join("run.md");
    fs::create_dir(&prompt_file).expect("create blocking directory");

    let failure = sandbox_from_inputs(
        Err(anyhow::anyhow!("passwd lookup failed")),
        &prompt_file,
        &installation(),
    )
    .expect_err("an unresolved operator account fails the launch");

    assert_eq!(failure.reason, ExitReason::PrepareFailed);
    assert!(
        failure.detail.contains("passwd lookup failed"),
        "{}",
        failure.detail
    );
    assert!(
        failure.detail.contains("remove prompt file"),
        "{}",
        failure.detail
    );
}

const STDIN_FIXTURE: &str = "synthetic first line\nsynthetic second line";

#[test]
fn private_stdin_reaches_the_child_after_the_file_is_unlinked() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let input = home.path().join("input");
    write_private(home.path(), &input, STDIN_FIXTURE)?;
    let child = private_stdin_wrapper(home.path())?;

    assert!(
        child.status.success(),
        "the private stdin wrapper must exec"
    );
    assert!(!input.try_exists()?);
    assert!(std::fs::read(home.path().join("received"))? == STDIN_FIXTURE.as_bytes());
    Ok(())
}

#[test]
fn private_stdin_open_failure_does_not_start_the_child() -> anyhow::Result<()> {
    if let Some(home) = std::env::var_os("GOBBY_PRIVATE_STDIN_TEST_HOME") {
        private_stdin_wrapper_child(Path::new(&home));
    }
    let home = tempfile::tempdir()?;
    let child = private_stdin_wrapper(home.path())?;

    assert!(!child.status.success());
    assert!(!home.path().join("started").try_exists()?);
    assert_eq!(child.stderr, b"prompt_stdin_open_failed\n");
    Ok(())
}

fn private_stdin_wrapper(home: &Path) -> std::io::Result<std::process::Output> {
    std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "nodes::agents::launch::tests::private_stdin_open_failure_does_not_start_the_child",
            "--nocapture",
        ])
        .env("GOBBY_PRIVATE_STDIN_TEST_HOME", home)
        .output()
}

fn private_stdin_wrapper_child(home: &Path) -> ! {
    let input = home.join("input");
    let mut child = std::process::Command::new("/bin/sh");
    child
        .args([
            "-c",
            ": > started; test ! -e \"$1\" || exit 7; exec /bin/cat > received",
            "fixture",
        ])
        .arg(&input)
        .current_dir(home);
    if let Err(reason) = exec_with_private_stdin(&input, &mut child) {
        use std::io::Write as _;
        writeln!(std::io::stderr().lock(), "{reason}").expect("write wrapper diagnostic");
        std::process::exit(1);
    }
    panic!("wrapper returned without replacing the process");
}
