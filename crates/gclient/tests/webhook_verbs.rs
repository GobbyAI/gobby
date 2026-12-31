//! Python CLI parity at the native operator entry point and isolated HTTP boundary.

use serde_json::{json, Value};

use crate::config_verb::{assert_exit, text, OperatorProgram};
use crate::mock_daemon::MockDaemon;

const TOKEN: &str = "webhook-fixture-operator";
const LIST: &str = "/api/webhooks";
const TEST: &str = "/api/webhooks/test";

#[tokio::test]
async fn list_renders_the_public_endpoint_projection_in_text_and_json() {
    let daemon = MockDaemon::start(TOKEN).await;
    let program = OperatorProgram::new();
    let reply = json!({
        "success": true,
        "enabled": true,
        "endpoints": [{
            "name": "notify",
            "url": "https://example.test:8443",
            "events": ["notification", "session_start"],
            "enabled": false,
            "can_block": true,
            "fail_closed": false,
            "timeout": 2.0,
            "retry_count": 1,
        }],
    });
    daemon.enqueue("GET", LIST, 200, reply.clone());
    daemon.enqueue("GET", LIST, 200, reply.clone());

    let output = program
        .run(daemon.url(), Some(TOKEN), &["webhooks", "list"])
        .await;
    assert_exit(&output, 0);
    assert_eq!(
        text(&output.stdout),
        concat!(
            "Webhook Endpoints (1):\n\n",
            "  notify [disabled]\n",
            "    URL: https://example.test:8443\n",
            "    Events: notification, session_start\n",
            "    Can block: yes\n"
        )
    );
    assert!(output.stderr.is_empty());

    let output = program
        .run(daemon.url(), Some(TOKEN), &["webhooks", "list", "--json"])
        .await;
    assert_exit(&output, 0);
    let rendered: Value = serde_json::from_slice(&output.stdout).expect("list JSON");
    assert_eq!(rendered, reply);
    assert!(output.stderr.is_empty());
    let requests = daemon.requests();
    assert_eq!(requests.len(), 2);
    for request in requests {
        assert_eq!(
            (request.method.as_str(), request.target.as_str()),
            ("GET", LIST)
        );
        assert_eq!(
            request.authorization.as_deref(),
            Some("Bearer webhook-fixture-operator")
        );
        assert!(request.body.is_none());
    }
}

#[tokio::test]
async fn test_posts_the_default_and_explicit_events() {
    let daemon = MockDaemon::start(TOKEN).await;
    let program = OperatorProgram::new();
    let reply = json!({"success": true, "status_code": 204, "response_time_ms": 12.0});
    daemon.enqueue("POST", TEST, 200, reply.clone());
    daemon.enqueue("POST", TEST, 200, reply.clone());

    let output = program
        .run(daemon.url(), Some(TOKEN), &["webhooks", "test", "notify"])
        .await;
    assert_exit(&output, 0);
    assert_eq!(
        text(&output.stdout),
        "Webhook 'notify' test successful!\n  Status: 204\n  Response time: 12ms\n"
    );
    assert!(output.stderr.is_empty());

    let output = program
        .run(
            daemon.url(),
            Some(TOKEN),
            &[
                "webhooks",
                "test",
                "notify",
                "-e",
                "session_start",
                "--json",
            ],
        )
        .await;
    assert_exit(&output, 0);
    let rendered: Value = serde_json::from_slice(&output.stdout).expect("test JSON");
    assert_eq!(rendered, reply);
    assert!(output.stderr.is_empty());
    let requests = daemon.requests();
    assert_eq!(requests.len(), 2);
    for (request, event) in requests.iter().zip(["notification", "session_start"]) {
        assert_eq!(
            (request.method.as_str(), request.target.as_str()),
            ("POST", TEST)
        );
        assert_eq!(
            request.authorization.as_deref(),
            Some("Bearer webhook-fixture-operator")
        );
        assert_eq!(
            request.body,
            Some(json!({"name": "notify", "event_type": event}))
        );
    }
}

#[tokio::test]
async fn test_preserves_python_exit_and_streams_for_a_failed_delivery() {
    let daemon = MockDaemon::start(TOKEN).await;
    let program = OperatorProgram::new();
    let reply = json!({"success": false, "status_code": 503, "error": "fixture refused"});
    daemon.enqueue("POST", TEST, 200, reply.clone());
    daemon.enqueue("POST", TEST, 200, reply.clone());

    let output = program
        .run(daemon.url(), Some(TOKEN), &["webhooks", "test", "notify"])
        .await;
    assert_exit(&output, 1);
    assert_eq!(
        text(&output.stderr),
        "Webhook test failed: fixture refused\n"
    );
    assert_eq!(text(&output.stdout), "  Status: 503\n");

    let output = program
        .run(
            daemon.url(),
            Some(TOKEN),
            &["webhooks", "test", "notify", "--json"],
        )
        .await;
    assert_exit(&output, 0);
    let rendered: Value = serde_json::from_slice(&output.stdout).expect("failure JSON");
    assert_eq!(rendered, reply);
    assert!(output.stderr.is_empty());
}

#[tokio::test]
async fn test_help_describes_arguments_without_contacting_the_daemon() {
    let daemon = MockDaemon::start(TOKEN).await;
    let program = OperatorProgram::new();
    let output = program
        .run(daemon.url(), Some(TOKEN), &["webhooks", "test", "--help"])
        .await;
    assert_exit(&output, 0);
    let help = text(&output.stdout);
    assert!(
        help.contains("Usage: gobby webhooks test [OPTIONS] WEBHOOK_NAME"),
        "{help}"
    );
    assert!(help.contains("--event"), "{help}");
    assert!(help.contains("--json"), "{help}");
    assert!(output.stderr.is_empty());
    assert!(daemon.requests().is_empty());
}
