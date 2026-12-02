use crate::common::gw2_harness::{GatewayHarness, HarnessOptions};

#[tokio::test]
async fn lists_tools_from_a_seeded_stdio_server() {
    let harness = GatewayHarness::start(HarnessOptions::default()).await;
    let (status, body) = harness.get("/api/mcp/fixture-echo/tools").await;

    assert_eq!(status, 200, "fixture tools request returned {body}");
    assert_eq!(body["success"], true, "fixture tool listing failed: {body}");
    let mut names: Vec<_> = body["tools"]
        .as_array()
        .expect("fixture tool list")
        .iter()
        .map(|tool| tool["name"].as_str().expect("fixture tool name"))
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["echo_payload", "repeat_payload"]);
}
