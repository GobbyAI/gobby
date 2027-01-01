use super::mock_daemon::MockDaemon;
use super::sessions_verbs::cli_golden::CliGolden;
use gobby_client::command::operator_dispatch::{self, OperatorContext};
use serde_json::json;
use std::path::Path;

const PROJECT: &str = "00000000-0000-0000-0000-000000000e2e";
const RESOLUTION: &str = "a3110000-0000-4000-8000-000000000001";
const PENDING: &str = "/api/source-control/merge/operator/pending";
const START: &str = "/api/source-control/merge/operator/start";

fn golden(name: &str) -> CliGolden {
    CliGolden::load(&format!("cli_v3_merge_{name}")).expect("merge corpus case")
}

fn context(home: &Path, cwd: &Path, url: &str) -> OperatorContext {
    OperatorContext {
        cwd: cwd.to_path_buf(),
        gobby_home: home.to_path_buf(),
        bin_dir: home.join("bin"),
        search_path: None,
        cargo_target_dir: None,
        session: None,
        daemon_url: Some(url.to_owned()),
        config_path: None,
    }
}

fn project(home: &Path) -> std::path::PathBuf {
    std::fs::write(home.join("bootstrap.yaml"), "api_key: fixture-token\n")
        .expect("fixture API key");
    let workdir = home.join("checkout");
    std::fs::create_dir_all(workdir.join(".gobby")).expect("marker directory");
    std::fs::write(
        workdir.join(".gobby/project.json"),
        json!({"id": PROJECT}).to_string(),
    )
    .expect("fixture project marker");
    workdir.canonicalize().expect("canonical fixture checkout")
}

fn claim_daemon(home: &Path) -> gobby_core::pid_file::PidFileClaim {
    use gobby_core::pid_file::{claim_pid_file, Role};

    claim_pid_file(&home.join("gobby.pid"), Role::Daemon)
        .expect("claim fixture daemon")
        .expect("fixture daemon claim is free")
}

#[tokio::test]
async fn merge_usage_matches_python_without_a_daemon() {
    let home = tempfile::tempdir().expect("temporary home");
    let context = context(home.path(), home.path(), "invalid daemon address");

    for name in [
        "help",
        "unknown_subcommand",
        "abort_unknown_option",
        "apply_unknown_option",
        "resolve_unknown_option",
        "start_unknown_option",
        "status_unknown_option",
    ] {
        let case = golden(name);
        let output = operator_dispatch::run(&case.invocation.argv, &context).await;
        assert_eq!(output.exit, case.response.exit, "exit status: {name}");
        assert_eq!(output.stdout, case.response.stdout, "stdout: {name}");
        assert_eq!(output.stderr, case.response.stderr, "stderr: {name}");
    }
}

#[tokio::test]
async fn status_asks_for_pending_resolutions_in_the_current_checkout() {
    let home = tempfile::tempdir().expect("temporary home");
    let cwd = project(home.path());
    let daemon = MockDaemon::start("fixture-token").await;
    let _claim = claim_daemon(home.path());
    daemon.enqueue("GET", PENDING, 200, json!({"resolutions": []}));
    let context = context(home.path(), &cwd, daemon.url());
    let case = golden("status_no_active");

    let output = operator_dispatch::run(&case.invocation.argv, &context).await;

    case.assert_output(output.exit, &output.stdout, &output.stderr);
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    let url = reqwest::Url::parse(&format!("http://fixture{}", requests[0].target))
        .expect("captured request URL");
    assert_eq!(url.path(), PENDING);
    let query: std::collections::BTreeMap<_, _> = url.query_pairs().collect();
    assert_eq!(query["project_id"], PROJECT);
    assert_eq!(query["cwd"], cwd.to_string_lossy());
}

#[tokio::test]
async fn start_sends_only_the_pending_record_request() {
    let home = tempfile::tempdir().expect("temporary home");
    let cwd = project(home.path());
    let daemon = MockDaemon::start("fixture-token").await;
    let _claim = claim_daemon(home.path());
    daemon.enqueue(
        "POST",
        START,
        200,
        json!({"resolution": {"id": RESOLUTION, "status": "pending"}}),
    );
    let context = context(home.path(), &cwd, daemon.url());
    let case = golden("start_human");

    let output = operator_dispatch::run(&case.invocation.argv, &context).await;

    let stdout = output.stdout.replace(RESOLUTION, "@uuid:1@");
    case.assert_output(output.exit, &stdout, &output.stderr);
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].target, START);
    assert_eq!(
        requests[0].body.as_ref(),
        Some(&json!({
            "project_id": PROJECT,
            "cwd": cwd,
            "source_branch": "synthetic-branch",
            "target_branch": "main",
            "strategy": "human",
        }))
    );
}
