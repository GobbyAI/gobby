use super::sessions_verbs::cli_golden::CliGolden;
use gobby_client::command::operator_dispatch::{self, OperatorContext};

#[tokio::test]
async fn merge_usage_matches_python_without_a_daemon() {
    let home = tempfile::tempdir().expect("temporary home");
    let context = OperatorContext {
        cwd: home.path().to_path_buf(),
        gobby_home: home.path().to_path_buf(),
        bin_dir: home.path().join("bin"),
        search_path: None,
        cargo_target_dir: None,
        session: None,
        daemon_url: Some("invalid daemon address".into()),
    };

    for name in [
        "help",
        "unknown_subcommand",
        "abort_unknown_option",
        "apply_unknown_option",
        "resolve_unknown_option",
        "start_unknown_option",
        "status_unknown_option",
    ] {
        let case = CliGolden::load(&format!("cli_v3_merge_{name}")).expect("merge corpus case");
        let output = operator_dispatch::run(&case.invocation.argv, &context).await;
        case.assert_output(output.exit, &output.stdout, &output.stderr);
    }
}
