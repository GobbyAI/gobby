//! `gobby config`.

use std::process::Output;

use gobby_core::pid_file::{claim_pid_file, PidFileClaim, Role};
use serde_json::{json, Value};

use crate::mock_daemon::MockDaemon;

const VALUES: &str = "/api/config/values";
const OPERATOR: &str = "config-fixture-operator";

pub(super) struct OperatorProgram {
    _daemon: PidFileClaim,
    home: tempfile::TempDir,
    executable: std::path::PathBuf,
}

impl OperatorProgram {
    pub(super) fn new() -> Self {
        let home = tempfile::tempdir().expect("temporary operator home");
        let daemon = claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)
            .expect("claim fixture daemon PID file")
            .expect("fixture daemon PID file available");
        let executable = home
            .path()
            .join(format!("gobby{}", std::env::consts::EXE_SUFFIX));
        std::fs::copy(env!("CARGO_BIN_EXE_gclient"), &executable).expect("copy gclient as gobby");
        Self {
            _daemon: daemon,
            home,
            executable,
        }
    }

    pub(super) fn cwd(&self) -> &std::path::Path {
        self.home.path()
    }

    pub(super) fn home(&self) -> &std::path::Path {
        self.home.path()
    }

    /// Puts a `gdaemon` that runs the shell script `body` into this home's binary directory.
    pub(super) fn install_gdaemon(&self, body: &str) {
        let directory = self.home.path().join("bin");
        std::fs::create_dir_all(&directory).expect("binary directory");
        let path = directory.join(format!("gdaemon{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write the fake gdaemon");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("make it executable");
        }
    }

    pub(super) fn command(
        &self,
        url: &str,
        token: Option<&str>,
        args: &[&str],
    ) -> tokio::process::Command {
        let mut command = tokio::process::Command::new(&self.executable);
        command
            .args(args)
            .current_dir(self.home.path())
            .env_clear()
            .env("GOBBY_HOME", self.home.path())
            .env("GOBBY_NATIVE_BIN_DIR", self.home.path().join("bin"))
            .env("GOBBY_DAEMON_URL", url);
        if let Some(token) = token {
            command.env("GOBBY_AGENT_API_TOKEN", token);
        }
        command
    }

    pub(super) async fn run(&self, url: &str, token: Option<&str>, args: &[&str]) -> Output {
        self.command(url, token, args)
            .output()
            .await
            .expect("run operator command")
    }
}

pub(super) fn assert_exit(output: &Output, code: i32) {
    assert_eq!(output.status.code(), Some(code), "{}", text(&output.stderr));
}

pub(super) fn text(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes).expect("UTF-8 command output")
}

fn enqueue_read(daemon: &MockDaemon, revision: u64) {
    daemon.enqueue("GET", VALUES, 200, json!({"revision": revision}));
}

fn committed() -> Value {
    json!({
        "committed": true, "revision": 8, "changed_keys": ["code_index.limit"],
        "apply_status": "applied", "pending_restart_keys": [], "failed_live_keys": {}
    })
}

#[tokio::test]
async fn get_reads_one_key() {
    let daemon = MockDaemon::start(OPERATOR).await;
    let program = OperatorProgram::new();
    let snapshot = json!({
        "revision": 7,
        "desired": {"code_index": {"limit": 20}, "service": {"token": "********", "label": "name\u{202e}"}},
        "active": {"code_index": {"limit": 10}, "service": {"token": "********", "label": "name\u{202e}"}},
        "pending_restart_keys": ["code_index.limit"],
        "failed_live_keys": {}
    });
    for key in [
        "code_index.limit",
        "service.token",
        "service.label",
        "code_index.missing",
    ] {
        daemon.enqueue("GET", VALUES, 200, snapshot.clone());
        let output = program
            .run(daemon.url(), Some(OPERATOR), &["config", "get", key])
            .await;
        match key {
            "code_index.limit" => {
                assert_exit(&output, 0);
                let stdout = text(&output.stdout);
                assert_eq!(stdout.lines().next(), Some("20"));
                assert!(stdout.contains("active: 10"));
                assert!(stdout.contains("code_index.limit"));
            }
            "service.token" => {
                assert_exit(&output, 0);
                assert_eq!(text(&output.stdout).trim(), "\"********\"");
            }
            "service.label" => {
                assert_exit(&output, 0);
                assert!(!text(&output.stdout).contains('\u{202e}'));
                let value: Value = serde_json::from_slice(&output.stdout).expect("config JSON");
                assert_eq!(value, json!("name\u{202e}"));
            }
            _ => {
                assert_exit(&output, 1);
                assert!(
                    text(&output.stderr).contains("unknown or non-public key code_index.missing")
                );
            }
        }
    }
    let requests = daemon.requests();
    assert_eq!(requests.len(), 4);
    for request in requests {
        assert_eq!(request.method, "GET");
        assert_eq!(request.target, VALUES);
        assert!(
            request.authorization.as_deref() == Some("Bearer config-fixture-operator"),
            "synthetic authorization missing"
        );
    }
}

#[tokio::test]
async fn config_get_subtree_reports_descendant_flags() {
    let daemon = MockDaemon::start(OPERATOR).await;
    daemon.enqueue(
        "GET",
        VALUES,
        200,
        json!({
            "desired": {"code_index": {"limit": 20}}, "active": {"code_index": {"limit": 10}},
            "pending_restart_keys": ["code_index.limit", "code_index_extra.limit"],
            "failed_live_keys": {
                "code_index.embeddings": {"revision": 7, "subscriber": "index"},
                "code_index_extra.embeddings": {"revision": 7, "subscriber": "other"}
            }
        }),
    );
    let output = OperatorProgram::new()
        .run(
            daemon.url(),
            Some(OPERATOR),
            &["config", "get", "code_index", "--json"],
        )
        .await;
    assert_exit(&output, 0);
    let value: Value = serde_json::from_slice(&output.stdout).expect("config JSON");
    assert_eq!(
        value,
        json!({
            "key": "code_index", "desired": {"limit": 20}, "active": {"limit": 10},
            "pending_restart": ["code_index.limit"],
            "failed_live": {"code_index.embeddings": {"revision": 7, "subscriber": "index"}}
        })
    );
}

#[tokio::test]
async fn set_retries_one_conflict() {
    let program = OperatorProgram::new();
    for second_conflict in [false, true] {
        let daemon = MockDaemon::start(OPERATOR).await;
        let conflict = json!({"error": {
            "code": "revision_conflict", "message": "Configuration revision is stale",
            "path": ["expected_revision"], "retryable": true
        }});
        enqueue_read(&daemon, 7);
        daemon.enqueue("PATCH", VALUES, 409, conflict.clone());
        enqueue_read(&daemon, 8);
        if second_conflict {
            daemon.enqueue("PATCH", VALUES, 409, conflict);
        } else {
            daemon.enqueue("PATCH", VALUES, 200, committed());
        }
        let output = program
            .run(
                daemon.url(),
                Some(OPERATOR),
                &["config", "set", "code_index.limit", "20"],
            )
            .await;
        assert_exit(&output, i32::from(second_conflict));
        if second_conflict {
            assert!(text(&output.stderr).contains("changed concurrently; re-run"));
        }
        let requests = daemon.requests();
        assert_eq!(requests.len(), 4);
        for (request, method) in requests.iter().zip(["GET", "PATCH", "GET", "PATCH"]) {
            assert_eq!(request.method, method);
            assert_eq!(request.target, VALUES);
            assert!(
                request.authorization.as_deref() == Some("Bearer config-fixture-operator"),
                "synthetic authorization missing"
            );
        }
        assert_eq!(
            requests[1].body,
            Some(json!({"expected_revision": 7, "values": {"code_index.limit": 20}}))
        );
        assert_eq!(
            requests[3].body,
            Some(json!({"expected_revision": 8, "values": {"code_index.limit": 20}}))
        );
    }
}

#[tokio::test]
async fn config_set_parses_json_literal_or_string() {
    let program = OperatorProgram::new();
    let daemon = MockDaemon::start(OPERATOR).await;
    for (words, value) in [
        (&["true"][..], json!(true)),
        (
            &["fixture-private-string"][..],
            json!("fixture-private-string"),
        ),
        (&["--", "-5"][..], json!(-5)),
    ] {
        enqueue_read(&daemon, 7);
        daemon.enqueue("PATCH", VALUES, 200, committed());
        let mut args = vec!["config", "set", "code_index.limit"];
        args.extend(words);
        let output = program.run(daemon.url(), Some(OPERATOR), &args).await;
        assert_exit(&output, 0);
        assert!(!text(&output.stdout).contains("fixture-private-string"));
        assert!(!text(&output.stderr).contains("fixture-private-string"));
        assert_eq!(
            daemon.requests().last().expect("config write").body,
            Some(json!({"expected_revision": 7, "values": {"code_index.limit": value}}))
        );
    }
    assert_eq!(daemon.requests().len(), 6);
}

#[tokio::test]
async fn config_set_refusals_never_retry() {
    let program = OperatorProgram::new();
    for (status, body, expected) in [
        (
            409,
            json!({"detail": {"code": "other_conflict", "message": "operation refused"}}),
            "other_conflict: operation refused",
        ),
        (
            422,
            json!({"error": {
                "code": "managed_activation_required", "message": "cutover required",
                "path": ["code_index", "limit"], "action": "apply with cutover",
                "retryable": false
            }}),
            "managed_activation_required: cutover required (path code_index.limit)",
        ),
        (
            500,
            json!({"error": {
                "code": "persistence_indeterminate", "message": "private-diagnostic",
                "path": [], "retryable": false
            }}),
            "outcome unknown; re-read before retrying",
        ),
        (500, json!({"detail": "private-diagnostic"}), "HTTP 500"),
        (502, json!({"detail": "private-diagnostic"}), "HTTP 502"),
        (
            504,
            json!({"detail": {"code": "revision_conflict", "message": "private-diagnostic"}}),
            "HTTP 504",
        ),
        (204, Value::Null, "could not read configuration response"),
    ] {
        let daemon = MockDaemon::start(OPERATOR).await;
        enqueue_read(&daemon, 7);
        daemon.enqueue("PATCH", VALUES, status, body);
        let output = program
            .run(
                daemon.url(),
                Some(OPERATOR),
                &["config", "set", "code_index.limit", "20"],
            )
            .await;
        assert_exit(&output, 1);
        let stderr = text(&output.stderr);
        assert!(stderr.contains(expected), "{stderr}");
        assert!(!stderr.contains("private-diagnostic"));
        if status >= 500 || status == 204 {
            assert!(stderr.contains("outcome unknown"), "{stderr}");
        }
        if status == 422 {
            assert!(stderr.contains("action: apply with cutover"));
        }
        let requests = daemon.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[1].method, "PATCH");
    }
}

#[tokio::test]
async fn config_patch_without_an_answer_is_never_retried() {
    let program = OperatorProgram::new();
    let daemon = MockDaemon::start(OPERATOR).await;
    enqueue_read(&daemon, 7);
    let _reply = daemon.enqueue_held("PATCH", VALUES, 200, committed());
    let output = program
        .run(
            daemon.url(),
            Some(OPERATOR),
            &["config", "set", "code_index.limit", "20"],
        )
        .await;
    assert_exit(&output, 1);
    assert!(output.stdout.is_empty());
    assert!(text(&output.stderr).contains("outcome unknown"));
    let requests = daemon.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[1].method, "PATCH");
}

#[tokio::test]
async fn config_validation_escapes_terminal_control_characters() {
    let program = OperatorProgram::new();
    let daemon = MockDaemon::start(OPERATOR).await;
    enqueue_read(&daemon, 7);
    daemon.enqueue(
        "PATCH",
        VALUES,
        422,
        json!({"error": {
            "code": "validation_error\u{1b}[31m",
            "message": "invalid value\u{1b}[31m",
            "path": ["code_index", "limit\u{1b}[31m"],
            "action": "choose a valid value\u{1b}[31m",
        }}),
    );
    let output = program
        .run(
            daemon.url(),
            Some(OPERATOR),
            &["config", "set", "code_index.limit", "20"],
        )
        .await;
    assert_exit(&output, 1);
    let stderr = text(&output.stderr);
    assert!(!stderr.contains('\u{1b}'));
    for detail in [
        "validation_error",
        "invalid value",
        "code_index.limit",
        "choose a valid value",
    ] {
        assert!(stderr.contains(detail), "{stderr}");
    }
}

#[tokio::test]
async fn incomplete_patch_acknowledgements_are_never_retried() {
    let program = OperatorProgram::new();
    for (field, bad_value) in [
        ("committed", json!(false)),
        ("revision", Value::Null),
        ("apply_status", Value::Null),
        ("changed_keys", json!([false])),
        ("pending_restart_keys", Value::Null),
        ("failed_live_keys", json!([])),
    ] {
        let mut reply = committed();
        reply[field] = bad_value;
        for flags in [&[][..], &["--json"][..]] {
            let daemon = MockDaemon::start(OPERATOR).await;
            enqueue_read(&daemon, 7);
            daemon.enqueue("PATCH", VALUES, 200, reply.clone());
            let mut args = vec!["config", "set", "code_index.limit", "20"];
            args.extend(flags);
            let output = program.run(daemon.url(), Some(OPERATOR), &args).await;
            assert_exit(&output, 1);
            assert!(output.stdout.is_empty());
            assert!(text(&output.stderr).contains("outcome unknown"));
            let requests = daemon.requests();
            assert_eq!(requests.len(), 2);
            assert_eq!(requests[0].method, "GET");
            assert_eq!(requests[1].method, "PATCH");
        }
    }
}

#[tokio::test]
async fn config_set_help_and_refusal_point_to_the_secrets_command() {
    let program = OperatorProgram::new();
    let daemon = MockDaemon::start(OPERATOR).await;
    let help = program
        .run(daemon.url(), None, &["config", "set", "--help"])
        .await;
    assert_exit(&help, 0);
    assert!(text(&help.stdout).contains("VALUE is visible in the process list"));
    assert!(text(&help.stdout).contains("gobby secrets set"));
    assert!(daemon.requests().is_empty());

    let secret = "fixture-secret-value";
    for flags in [&[][..], &["--json"][..]] {
        enqueue_read(&daemon, 7);
        daemon.enqueue(
            "PATCH",
            VALUES,
            403,
            json!({"error": {
                "code": "secret_key_requires_secrets_route",
                "message": format!("Secret-classified key rejected {secret}"),
                "path": [], "retryable": false,
            }}),
        );
        let mut args = vec!["config", "set", "service.token", secret];
        args.extend(flags);
        let output = program.run(daemon.url(), Some(OPERATOR), &args).await;
        assert_exit(&output, 1);
        assert!(output.stdout.is_empty());
        let stderr = text(&output.stderr);
        assert!(stderr.contains("secret_key_requires_secrets_route"));
        assert!(stderr.contains("gobby secrets set"));
        assert!(!stderr.contains(secret));
    }
    let requests = daemon.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[1].method, "PATCH");
    assert_eq!(requests[3].method, "PATCH");
}

#[tokio::test]
async fn config_set_prints_apply_status() {
    let daemon = MockDaemon::start(OPERATOR).await;
    let program = OperatorProgram::new();
    for (key, flags, exit) in [
        ("code_index.other", &[][..], 0),
        ("code_index.limit", &["--json"][..], 1),
    ] {
        enqueue_read(&daemon, 7);
        let result = json!({
            "committed": true, "revision": 8, "changed_keys": ["code_index.limit"],
            "apply_status": "failed_live", "pending_restart_keys": ["daemon.port"],
            "failed_live_keys": {(key): {"revision": 8, "subscriber": "index"}}
        });
        daemon.enqueue("PATCH", VALUES, 200, result.clone());
        let mut args = vec!["config", "set", "code_index.limit", "20"];
        args.extend(flags);
        let output = program.run(daemon.url(), Some(OPERATOR), &args).await;
        assert_exit(&output, exit);
        if flags.is_empty() {
            let stdout = text(&output.stdout);
            assert!(stdout.contains("failed_live"));
            assert!(stdout.contains("code_index.limit"));
            assert!(stdout.contains("daemon.port"));
            assert!(text(&output.stderr).contains("code_index.other"));
        } else {
            let value: Value = serde_json::from_slice(&output.stdout).expect("config JSON");
            assert_eq!(value, result);
        }
    }
    enqueue_read(&daemon, 8);
    daemon.enqueue(
        "PATCH",
        VALUES,
        200,
        json!({
            "committed": true, "revision": 8, "changed_keys": [],
            "apply_status": "applied", "pending_restart_keys": [], "failed_live_keys": {}
        }),
    );
    let output = program
        .run(
            daemon.url(),
            Some(OPERATOR),
            &["config", "set", "code_index.limit", "20"],
        )
        .await;
    assert_exit(&output, 0);
    assert!(text(&output.stdout).contains("changed_keys: []"));
    assert_eq!(daemon.requests().len(), 6);
}

#[tokio::test]
async fn config_usage_errors_exit_two() {
    let daemon = MockDaemon::start(OPERATOR).await;
    let program = OperatorProgram::new();
    for args in [
        &["config"][..],
        &["config", "bogus"],
        &["config", "get"],
        &["config", "set", "code_index.limit"],
        &["config", "get", "code_index.limit", "--workspace", "0:1"],
    ] {
        let output = program.run(daemon.url(), None, args).await;
        assert_exit(&output, 2);
    }
    assert!(
        daemon.requests().is_empty(),
        "usage errors must send nothing"
    );
}
