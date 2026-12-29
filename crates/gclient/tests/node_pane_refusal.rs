use super::mock_daemon::MockDaemon;
use std::path::Path;
use std::process::Output;
use tokio::process::Command;

const REMOTE: &str = "datastore_mode: remote\nhub_daemon_url: https://hub.invalid\n";
const REFUSAL: &str = "workspace and pane verbs do not run on a node yet; they would act on the hub host's panes. Gobby task #20202 (remote terminal attach) brings them to nodes.";

fn client(program: &Path, home: &Path) -> Command {
    let mut command = Command::new(program);
    command.env_clear().env("GOBBY_HOME", home);
    command
}

fn pane_command(home: &Path, daemon: &MockDaemon, args: &[&str]) -> Command {
    let mut command = client(Path::new(env!("CARGO_BIN_EXE_gclient")), home);
    command
        .arg(args[0])
        .arg("--daemon-url")
        .arg(daemon.url())
        .arg("--token-file")
        .arg(home.join("token"))
        .args(&args[1..]);
    command
}

async fn invoke(home: &Path, daemon: &MockDaemon, args: &[&str]) -> Output {
    pane_command(home, daemon, args)
        .output()
        .await
        .expect("run gclient")
}

#[tokio::test]
async fn pane_verbs_refuse_on_node() {
    let home = tempfile::tempdir().expect("temporary home");
    std::fs::write(home.path().join("bootstrap.yaml"), REMOTE).expect("remote bootstrap");
    let daemon = MockDaemon::start("fixture-token").await;
    let cases: &[&[&str]] = &[
        &["list", "--workspace", "default"],
        &["new-tab", "--workspace", "default", "--project", "fixture"],
        &["split", "0:0:0:0", "--right"],
        &["resize", "0:0:0:0", "0.5"],
        &["title", "0:0:0", "renamed"],
        &["select", "0:0:0:0"],
        &["send-keys", "0:0:0:0", "fixture text"],
        &["capture-pane", "0:0:0:0"],
        &["wait-for-output", "0:0:0:0", "--pattern", "ready"],
        &["kill", "0:0:0:0"],
        &["arrange", "0:0:0", "--layout", "tiled"],
        &["move-pane", "0:0:0:0", "--to-tab", "0:0:1"],
    ];
    for args in cases {
        let output = invoke(home.path(), &daemon, args).await;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{args:?}: {stderr}");
        assert_eq!(stderr, format!("gclient {}: {REFUSAL}\n", args[0]));
        assert!(output.stdout.is_empty());
    }
    assert!(daemon.requests().is_empty());
    assert!(daemon.workspace_requests().is_empty());
}

#[tokio::test]
async fn pane_verbs_run_on_hub_and_without_bootstrap() {
    let daemon = MockDaemon::start("fixture-token").await;
    let seeded = daemon.seed_workspace(
        "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
        &[(&["terminal-a"], "first")],
    );
    let (tab, _) = &seeded[0];
    for has_bootstrap in [true, false] {
        let home = tempfile::tempdir().expect("temporary home");
        if has_bootstrap {
            let files_home = serde_json::to_string(home.path()).expect("encode files home");
            let bootstrap = format!("datastore_mode: local\nfiles_home: {files_home}\n");
            std::fs::write(home.path().join("bootstrap.yaml"), bootstrap).expect("local bootstrap");
        }
        std::fs::write(home.path().join("token"), "fixture-token").expect("fake token");
        let output = invoke(home.path(), &daemon, &["list", "--workspace", "default"]).await;
        assert_eq!(
            output.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains(tab));
    }
}

#[tokio::test]
async fn pane_usage_errors_exit_two_on_node() {
    let home = tempfile::tempdir().expect("temporary home");
    std::fs::write(home.path().join("bootstrap.yaml"), REMOTE).expect("remote bootstrap");
    let daemon = MockDaemon::start("fixture-token").await;
    let output = invoke(home.path(), &daemon, &["resize", "0:0:0:0", "1"]).await;
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "gclient resize: RATIO must be less than 1\n"
    );
    let help = invoke(home.path(), &daemon, &["resize", "--help"]).await;
    assert_eq!(help.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&help.stdout).contains("resize [REF] RATIO"));
    assert!(daemon.requests().is_empty());
    assert!(daemon.workspace_requests().is_empty());
}

#[tokio::test]
async fn pane_verbs_refuse_on_unreadable_bootstrap() {
    let home = tempfile::tempdir().expect("temporary home");
    std::fs::write(home.path().join("bootstrap.yaml"), "datastore_mode: [").expect("bad bootstrap");
    std::fs::write(home.path().join("token"), "fixture-token").expect("fake token");
    let daemon = MockDaemon::start("fixture-token").await;
    let output = invoke(home.path(), &daemon, &["list", "--workspace", "default"]).await;
    assert_eq!(output.status.code(), Some(3));
    assert!(
        String::from_utf8_lossy(&output.stderr).starts_with("gclient list: cannot read bootstrap:")
    );
    assert!(output.stdout.is_empty());
    assert!(daemon.requests().is_empty());
    assert!(daemon.workspace_requests().is_empty());
}

#[tokio::test]
async fn pane_verbs_refuse_when_bootstrap_metadata_fails() {
    let home = tempfile::tempdir().expect("temporary home");
    let not_directory = home.path().join("not-directory");
    std::fs::write(&not_directory, "fixture file").expect("non-directory home");
    std::fs::write(home.path().join("token"), "fixture-token").expect("fake token");
    let daemon = MockDaemon::start("fixture-token").await;
    let output = pane_command(home.path(), &daemon, &["list", "--workspace", "default"])
        .env("GOBBY_HOME", not_directory)
        .output()
        .await
        .expect("run gclient");
    assert_eq!(output.status.code(), Some(3));
    assert!(
        String::from_utf8_lossy(&output.stderr).starts_with("gclient list: cannot read bootstrap:")
    );
    assert!(output.stdout.is_empty());
    assert!(daemon.requests().is_empty());
    assert!(daemon.workspace_requests().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn pane_verbs_refuse_a_dangling_bootstrap_symlink() {
    let home = tempfile::tempdir().expect("temporary home");
    std::os::unix::fs::symlink(
        home.path().join("missing"),
        home.path().join("bootstrap.yaml"),
    )
    .expect("dangling bootstrap");
    std::fs::write(home.path().join("token"), "fixture-token").expect("fake token");
    let daemon = MockDaemon::start("fixture-token").await;
    let output = invoke(home.path(), &daemon, &["list", "--workspace", "default"]).await;
    assert_eq!(output.status.code(), Some(3));
    assert!(
        String::from_utf8_lossy(&output.stderr).starts_with("gclient list: cannot read bootstrap:")
    );
    assert!(output.stdout.is_empty());
    assert!(daemon.requests().is_empty());
    assert!(daemon.workspace_requests().is_empty());
}

#[tokio::test]
async fn operator_verbs_pass_guard_on_node() {
    let home = tempfile::tempdir().expect("temporary home");
    std::fs::write(home.path().join("bootstrap.yaml"), REMOTE).expect("remote bootstrap");
    let program = home
        .path()
        .join(format!("gobby{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(env!("CARGO_BIN_EXE_gclient"), &program).expect("copy client");
    let output = client(&program, home.path())
        .args(["rollback", "--help"])
        .output()
        .await
        .expect("run gobby");
    assert_eq!(output.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&output.stdout).starts_with("Usage: gobby rollback "));
}
