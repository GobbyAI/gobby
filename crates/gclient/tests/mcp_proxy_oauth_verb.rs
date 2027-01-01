use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use gobby_core::pid_file::{claim_pid_file, Role};
use serde_json::json;

use super::super::run_with_relay;
use super::{healthy, marked, registered, unmarked, words, CliGolden, MockDaemon, PROJECT, SERVER};
use crate::command::operator_dispatch::{run, OperatorContext};

const SHAPE: &str = concat!(
    r#"{"tokens":null,"client":null,"expires_at":null,"#,
    r#""metadata":null,"resource":null,"issuer":null}"#
);

fn operator(cwd: &Path, home: &Path, daemon: &MockDaemon, script: &str) -> OperatorContext {
    std::fs::write(home.join("bootstrap.yaml"), "api_key: operator\n").expect("bootstrap");
    let bin_dir = home.join("bin");
    std::fs::create_dir_all(&bin_dir).expect("managed binaries");
    let path = bin_dir.join("gdaemon");
    let captured = "printf '%s\\n' \"$@\" > \"$(dirname \"$0\")/invoked\"";
    std::fs::write(&path, format!("#!/bin/sh\n{captured}\n{script}\n")).expect("fake gdaemon");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("executable");
    OperatorContext {
        config_path: None,
        cwd: cwd.to_owned(),
        gobby_home: home.to_owned(),
        bin_dir,
        search_path: None,
        cargo_target_dir: None,
        session: None,
        daemon_url: Some(daemon.url().to_owned()),
    }
}

#[tokio::test]
async fn local_shape_matches_the_recorded_output_without_http() {
    let home = unmarked();
    let cwd = unmarked();
    let daemon = MockDaemon::start("operator").await;
    let context = operator(cwd.path(), home.path(), &daemon, &format!("echo '{SHAPE}'"));
    let golden = CliGolden::load("cli_v5b_mcp_proxy_oauth_shape").expect("shape case");
    let output = run(&golden.invocation.argv, &context).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    assert!(daemon.requests().is_empty());
    let argv = std::fs::read_to_string(context.bin_dir.join("invoked")).expect("child arguments");
    assert_eq!(argv, format!("mcp-auth\n--shape\n--\n{SERVER}\n"));
}

#[tokio::test]
async fn local_shape_missing_server_matches_the_recorded_refusal() {
    let home = unmarked();
    let cwd = unmarked();
    let daemon = MockDaemon::start("operator").await;
    let context = operator(
        cwd.path(),
        home.path(),
        &daemon,
        "echo 'Error: No MCP server in the requested scope' >&2\nexit 1",
    );
    let golden =
        CliGolden::load("cli_v5b_mcp_proxy_oauth_shape_unknown_server").expect("shape refusal");
    let output = run(&golden.invocation.argv, &context).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    assert!(daemon.requests().is_empty());
    assert!(context.bin_dir.join("invoked").is_file());
}

#[tokio::test]
async fn auth_missing_server_matches_the_recording_without_launching_gdaemon() {
    let home = unmarked();
    let cwd = marked(PROJECT);
    let daemon = MockDaemon::start("operator").await;
    daemon.allow_anonymous_health();
    let _claim = claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)
        .expect("claim test daemon singleton")
        .expect("test daemon singleton is free");
    let context = operator(cwd.path(), home.path(), &daemon, "exit 99");
    for (method, path, status, body) in [healthy(), registered()] {
        daemon.enqueue(method, &path, status, body);
    }
    daemon.enqueue(
        "GET",
        &format!("/api/mcp/servers?project_id={PROJECT}"),
        200,
        json!({"servers": [], "total": 0, "connected": 0}),
    );
    let golden = CliGolden::load("cli_v5b_mcp_proxy_auth_unknown_server").expect("auth refusal");
    let output = run(&golden.invocation.argv, &context).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    let requests = daemon.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].authorization, None);
    assert!(!context.bin_dir.join("invoked").exists());
}

#[tokio::test]
async fn auth_updates_the_project_only_after_successful_login() {
    let home = unmarked();
    let cwd = marked(PROJECT);
    let _claim = claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)
        .expect("claim test daemon singleton")
        .expect("test daemon singleton is free");
    let heading = format!("Authorize {SERVER} in your browser:\nhttp://127.0.0.1:40123/\n");
    let mut transcripts = Vec::new();
    for child_exit in [7, 0] {
        let daemon = MockDaemon::start("operator").await;
        daemon.allow_anonymous_health();
        let script = if child_exit == 0 {
            concat!(
                "printf '%s\\n' 'http://127.0.0.1:40123/' ",
                "'https://provider.invalid/authorize?state=fixture'\n",
                "ack=\"$(dirname \"$0\")/relay-ack\"\n",
                "attempt=0\n",
                "until [ -f \"$ack\" ]; do\n",
                "  attempt=$((attempt + 1))\n",
                "  [ \"$attempt\" -lt 100 ] || exit 42\n",
                "  sleep 0.05\n",
                "done\n",
                "touch \"$(dirname \"$0\")/relay-observed\"",
            )
        } else {
            "printf '%s\\n' 'http://127.0.0.1:40123/' 'http://127.0.0.1:40123/?code=fixture'; \
             echo 'Error: OAuth authorization timed out' >&2; exit 7"
        };
        let context = operator(cwd.path(), home.path(), &daemon, script);
        for (method, path, status, body) in [healthy(), registered()] {
            daemon.enqueue(method, &path, status, body);
        }
        daemon.enqueue(
            "GET",
            &format!("/api/mcp/servers?project_id={PROJECT}"),
            200,
            json!({
                "servers": [{"name": SERVER, "scope": "project", "transport": "http"}],
                "total": 1, "connected": 0
            }),
        );
        let target = format!("/api/mcp/servers/{SERVER}");
        if child_exit == 0 {
            daemon.enqueue("PUT", &target, 200, json!({"success": true}));
        }
        let mut relay = String::new();
        let output = run_with_relay(
            &words(&["auth", SERVER, "--timeout", "9"]),
            &context,
            &mut |chunk| {
                relay.push_str(chunk);
                if child_exit == 0 && relay == heading {
                    std::fs::write(context.bin_dir.join("relay-ack"), b"")
                        .expect("acknowledge relay");
                }
            },
        )
        .await;
        let argv =
            std::fs::read_to_string(context.bin_dir.join("invoked")).expect("child arguments");
        assert_eq!(
            argv,
            format!("mcp-auth\n--project-id\n{PROJECT}\n--timeout\n9\n--\n{SERVER}\n")
        );
        let requests = daemon.requests();
        assert_eq!(requests[0].authorization, None);
        if output.exit == 0 {
            assert_eq!(requests.len(), 4);
            assert_eq!(requests[3].method, "PUT");
            assert_eq!(requests[3].target, target);
            assert_eq!(
                requests[3].body,
                Some(json!({"scope": "project", "project_id": PROJECT, "requires_oauth": true}))
            );
        } else {
            assert_eq!(requests.len(), 3);
        }
        transcripts.push((
            output.exit,
            relay,
            output.stdout,
            output.stderr,
            context.bin_dir.join("relay-observed").is_file(),
        ));
    }
    assert_eq!(
        transcripts,
        [
            (
                1,
                heading.clone(),
                String::new(),
                "Error: OAuth authorization timed out; run auth again to retry\n".to_owned(),
                false,
            ),
            (
                0,
                heading,
                format!("Authorized MCP server: {SERVER}\n"),
                String::new(),
                true,
            ),
        ],
    );
}

#[tokio::test]
async fn auth_refuses_an_unproven_listener_without_sending_a_request() {
    let home = unmarked();
    let cwd = marked(PROJECT);
    let foreign = MockDaemon::start("operator").await;
    foreign.allow_anonymous_health();
    let context = operator(cwd.path(), home.path(), &foreign, "exit 99");

    let output = run(&words(&["mcp-proxy", "auth", SERVER]), &context).await;

    assert_eq!(output.exit, 1);
    assert_eq!(
        output.stderr,
        "Error: Cannot verify the local Gobby daemon listener\n"
    );
    assert_eq!(foreign.http_request_count(), 0);
    assert!(!context.bin_dir.join("invoked").exists());
}
