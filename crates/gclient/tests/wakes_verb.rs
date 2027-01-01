use serde_json::{json, Value};

use crate::config_verb::{assert_exit, OperatorProgram};
use crate::mock_daemon::MockDaemon;

#[tokio::test]
async fn wakes_reset_calls_the_operator_route_and_reports_the_cleared_count() {
    const OPERATOR: &str = "wakes-fixture-operator";
    const RESET: &str = "/api/terminals/reset-wakes";
    let program = OperatorProgram::new();
    let daemon = MockDaemon::start(OPERATOR).await;
    for cleared in [2, 0] {
        let reply = json!({"cleared": cleared});
        daemon.enqueue("POST", RESET, 200, reply.clone());
        let output = program
            .run(daemon.url(), Some(OPERATOR), &["wakes", "reset", "--json"])
            .await;
        assert_exit(&output, 0);
        let value: Value = serde_json::from_slice(&output.stdout).expect("reset response JSON");
        assert_eq!(value, reply);
    }

    let requests = daemon.requests();
    assert_eq!(requests.len(), 2);
    for request in requests {
        assert_eq!(request.method, "POST");
        assert_eq!(request.target, RESET);
        assert_eq!(
            request.authorization.as_deref(),
            Some("Bearer wakes-fixture-operator")
        );
    }
}
