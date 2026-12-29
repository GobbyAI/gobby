use serde_json::json;

use super::{healthy, marked, replay, targets, PROJECT};

#[tokio::test]
async fn search_tools_replays_the_server_filtered_discovery_request() {
    let checkout = marked(PROJECT);
    let target = "/api/mcp/tools/search";
    let requests = replay(
        "cli_v5b_mcp_proxy_search_tools",
        checkout.path(),
        vec![
            healthy(),
            (
                "POST",
                target.to_owned(),
                200,
                json!({"success": true, "query": "cli-v5b echo", "total_results": 0, "results": []}),
            ),
        ],
    )
    .await;

    assert_eq!(
        targets(&requests),
        ["GET /api/health".to_owned(), format!("POST {target}")]
    );
    assert_eq!(
        requests[1].body,
        Some(json!({
            "query": "cli-v5b echo",
            "top_k": 10,
            "min_similarity": 0.0,
            "server": "cli-v5b-fixture",
            "cwd": checkout.path(),
        })),
    );
}

#[tokio::test]
async fn recommend_tools_replays_a_missing_provider_as_an_empty_result() {
    let checkout = marked(PROJECT);
    let target = "/api/mcp/tools/recommend";
    let requests = replay(
        "cli_v5b_mcp_proxy_recommend_tools_no_embedding_provider",
        checkout.path(),
        vec![
            healthy(),
            (
                "POST",
                target.to_owned(),
                200,
                json!({"success": false, "error": "No embedding provider configured", "recommendations": []}),
            ),
        ],
    )
    .await;

    assert_eq!(
        targets(&requests),
        ["GET /api/health".to_owned(), format!("POST {target}")]
    );
    assert_eq!(
        requests[1].body,
        Some(json!({
            "task_description": "cli-v5b echo",
            "agent_id": null,
            "search_mode": "semantic",
            "top_k": 10,
            "cwd": checkout.path(),
        })),
    );
}

#[tokio::test]
async fn recommend_tools_refuses_unknown_mode_before_any_request() {
    let checkout = marked(PROJECT);
    let requests = replay(
        "cli_v5b_mcp_proxy_recommend_tools_unknown_mode",
        checkout.path(),
        vec![],
    )
    .await;
    assert!(requests.is_empty());
}

#[tokio::test]
async fn search_tools_refuses_invalid_top_k_before_any_request() {
    let checkout = marked(PROJECT);
    let requests = replay(
        "cli_v5b_mcp_proxy_search_tools_bad_top_k",
        checkout.path(),
        vec![],
    )
    .await;
    assert!(requests.is_empty());
}
