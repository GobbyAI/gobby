use serde_json::json;

use super::{healthy, marked, registered, replay, targets, PROJECT};

#[tokio::test]
async fn import_server_matches_the_recorded_project_import() {
    let checkout = marked(PROJECT);
    let requests = replay(
        "cli_v5b_mcp_proxy_import_server",
        checkout.path(),
        vec![
            healthy(),
            registered(),
            (
                "POST",
                "/api/mcp/servers/import".to_owned(),
                200,
                json!({"success": true, "imported": ["cli-v5b-imported"]}),
            ),
        ],
    )
    .await;

    assert_eq!(
        targets(&requests),
        [
            "GET /api/health".to_owned(),
            format!("GET /api/projects/{PROJECT}"),
            "POST /api/mcp/servers/import".to_owned(),
        ]
    );
    assert_eq!(
        requests[2].body,
        Some(json!({
            "from_project": "cli-v5b-source",
            "github_url": null,
            "query": null,
            "servers": null,
            "project_id": PROJECT,
            "scope": "project"
        })),
    );
}

#[tokio::test]
async fn import_server_without_a_source_does_not_write() {
    let checkout = marked(PROJECT);
    let requests = replay(
        "cli_v5b_mcp_proxy_import_server_no_source",
        checkout.path(),
        vec![healthy()],
    )
    .await;

    assert_eq!(targets(&requests), ["GET /api/health"]);
}

#[tokio::test]
async fn remove_server_matches_the_recorded_global_removal() {
    let checkout = marked(PROJECT);
    let target = "/api/mcp/servers/cli-v5b-retired-server?scope=global";
    let requests = replay(
        "cli_v5b_mcp_proxy_remove_server",
        checkout.path(),
        vec![
            healthy(),
            ("DELETE", target.to_owned(), 200, json!({"success": true})),
        ],
    )
    .await;

    assert_eq!(
        targets(&requests),
        ["GET /api/health".to_owned(), format!("DELETE {target}")]
    );
    assert_eq!(requests[1].body, None);
}

#[tokio::test]
async fn remove_server_preserves_the_recorded_unknown_server_refusal() {
    let checkout = marked(PROJECT);
    let target = "/api/mcp/servers/cli-v5b-absent-server?scope=global";
    let requests = replay(
        "cli_v5b_mcp_proxy_remove_server_unknown_server",
        checkout.path(),
        vec![
            healthy(),
            (
                "DELETE",
                target.to_owned(),
                404,
                json!({"detail": {
                    "success": false,
                    "error": "Server 'cli-v5b-absent-server' not found"
                }}),
            ),
        ],
    )
    .await;

    assert_eq!(
        targets(&requests),
        ["GET /api/health".to_owned(), format!("DELETE {target}")]
    );
}
