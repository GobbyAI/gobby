use super::{projects, row, words, CliGolden, MockDaemon, OperatorClient, TempDir, Value, PROJECT};
use serde_json::json;

const NAME: &str = "cli-v5b-plan-project";

fn unchanged() -> Value {
    json!({
        "project_path": "/checkout",
        "project_json": "/checkout/.gobby/project.json",
        "changed": false,
        "written": false,
        "warnings": [],
        "ai": {"mode": "off", "used": false, "error": null, "rejected": []},
        "before": {},
        "after": {},
        "diff": "",
        "candidates": []
    })
}

#[tokio::test]
async fn refresh_from_current_checkout_matches_the_recorded_preview() {
    let golden = CliGolden::load("cli_v5b_projects_refresh_verification").expect("preview case");
    let root = TempDir::new().expect("checkout");
    let marker = root.path().join(".gobby");
    std::fs::create_dir(&marker).expect("marker directory");
    std::fs::write(
        marker.join("project.json"),
        json!({"id": PROJECT, "name": NAME}).to_string(),
    )
    .expect("project marker");
    let cwd = root.path().join("nested");
    std::fs::create_dir(&cwd).expect("nested checkout directory");
    let daemon = MockDaemon::start("operator").await;
    let target = format!("/api/projects/{PROJECT}/verification/refresh");
    daemon.enqueue("POST", &target, 200, unchanged());
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let output = projects::run(&golden.invocation.argv[1..], &cwd, root.path(), &client).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].target, target);
    assert_eq!(requests[0].body, Some(json!({"fix": false, "ai": "off"})));
}

#[tokio::test]
async fn refresh_outside_a_checkout_matches_the_recording_without_a_request() {
    let golden = CliGolden::load("cli_v5b_projects_refresh_verification_outside_project")
        .expect("outside case");
    let root = TempDir::new().expect("sandbox");
    let cwd = root.path().join("cwd");
    std::fs::create_dir(&cwd).expect("working directory");
    let daemon = MockDaemon::start("operator").await;
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let output = projects::run(&golden.invocation.argv[1..], &cwd, root.path(), &client).await;
    let cwd = cwd.canonicalize().expect("resolved working directory");
    let stderr = output
        .stderr
        .replace(cwd.to_str().expect("UTF-8 cwd"), "@root:sandbox@/cwd");
    let stderr = stderr.replace(
        "Run 'gobby init -C @root:sandbox@/cwd'",
        "Run 'gobby init -C @root:cwd@'",
    );
    golden.assert_output(output.exit, &output.stdout, &stderr);
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn refresh_by_name_sends_explicit_write_and_synthesis_options() {
    let root = TempDir::new().expect("sandbox");
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "GET",
        "/api/projects",
        200,
        json!([row(PROJECT, NAME, None)]),
    );
    let target = format!("/api/projects/{PROJECT}/verification/refresh");
    let mut reply = unchanged();
    reply["changed"] = json!(true);
    reply["written"] = json!(true);
    reply["ai"]["mode"] = json!("on");
    daemon.enqueue("POST", &target, 200, reply.clone());
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let arguments = words(&[
        "refresh-verification",
        NAME,
        "--fix",
        "--ai",
        "on",
        "--profile",
        "feature_high",
        "--candidate",
        "first/model",
        "--candidate=second/model",
        "--json",
    ]);
    let output = projects::run(&arguments, root.path(), root.path(), &client).await;
    assert_eq!(output.exit, 0);
    assert!(output.stderr.is_empty());
    assert_eq!(
        serde_json::from_str::<Value>(&output.stdout).expect("refresh reply"),
        reply
    );
    let requests = daemon.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[1].method, "POST");
    assert_eq!(requests[1].target, target);
    assert_eq!(
        requests[1].authorization.as_deref(),
        Some("Bearer operator")
    );
    assert_eq!(
        requests[1].body,
        Some(json!({
            "fix": true, "ai": "on", "profile": "feature_high",
            "candidates": ["first/model", "second/model"]
        }))
    );
}

#[tokio::test]
async fn refresh_rejects_invalid_choices_before_network_access() {
    let root = TempDir::new().expect("sandbox");
    let daemon = MockDaemon::start("operator").await;
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    for option in ["--ai", "--profile"] {
        let arguments = words(&["refresh-verification", NAME, option, "invalid"]);
        let output = projects::run(&arguments, root.path(), root.path(), &client).await;
        assert_eq!(output.exit, 2);
        assert!(output.stdout.is_empty());
        assert!(output.stderr.contains(option));
        assert!(output.stderr.contains("invalid"));
    }
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn refresh_preserves_ai_and_read_error_output_in_both_formats() {
    let root = TempDir::new().expect("sandbox");
    let target = format!("/api/projects/{PROJECT}/verification/refresh");
    for (error, escaped) in [
        (
            "No text generation service is available.",
            "No text generation service is available.\n",
        ),
        (
            "Refusing to update /checkout\x1b/.gobby/project.json: invalid data",
            "Refusing to update /checkout\\u{1b}/.gobby/project.json: invalid data\n",
        ),
    ] {
        for json in [false, true] {
            let daemon = MockDaemon::start("operator").await;
            let reply = json!({"error": error});
            daemon.enqueue("POST", &target, 422, reply.clone());
            let client =
                OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
            let mut arguments = words(&["refresh-verification", PROJECT, "--ai", "on"]);
            if json {
                arguments.push("--json".to_owned());
            }
            let output = projects::run(&arguments, root.path(), root.path(), &client).await;
            assert_eq!(output.exit, 1);
            if json {
                assert!(output.stderr.is_empty());
                assert!(!output.stdout.contains('\x1b'));
                assert_eq!(
                    serde_json::from_str::<Value>(&output.stdout).expect("error JSON"),
                    reply
                );
            } else {
                assert!(output.stdout.is_empty());
                assert_eq!(output.stderr, escaped);
            }
        }
    }
}

#[tokio::test]
async fn refresh_hides_a_server_error_body() {
    let root = TempDir::new().expect("sandbox");
    let target = format!("/api/projects/{PROJECT}/verification/refresh");
    for (reference, method, path) in [
        (PROJECT, "POST", target.as_str()),
        (NAME, "GET", "/api/projects"),
    ] {
        let daemon = MockDaemon::start("operator").await;
        daemon.enqueue(
            method,
            path,
            500,
            json!({"error": "private backend output"}),
        );
        let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
        let arguments = words(&["refresh-verification", reference, "--json"]);
        let output = projects::run(&arguments, root.path(), root.path(), &client).await;
        assert_eq!(output.exit, 1);
        assert!(output.stdout.is_empty());
        assert_eq!(output.stderr, "daemon returned HTTP 500\n");
        let requests = daemon.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, method);
        assert_eq!(requests[0].target, path);
    }
}
