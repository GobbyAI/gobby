use std::time::Duration;

use serde_json::{json, Value};

use super::{
    healthy, marked, printed, replay, run_verb, run_words, targets, unmarked, words, MockDaemon,
    OperatorClient, PROJECT,
};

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

#[tokio::test]
async fn search_tools_formats_percent_and_truncates_before_escaping() {
    let checkout = unmarked();
    let (output, requests) = run_words(
        &[
            "search-tools",
            "find\nfiles",
            "-k",
            "7",
            "-s",
            "0.25",
            "-S",
            "files",
        ],
        checkout.path(),
        vec![
            healthy(),
            (
                "POST",
                "/api/mcp/tools/search".to_owned(),
                200,
                json!({"results": [
                    {
                        "server_name": "files",
                        "tool_name": "read\u{1b}",
                        "similarity": 0.987654,
                        "description": format!("\n{}", "é".repeat(80)),
                    },
                    {"description": ""},
                    {"description": "é".repeat(80)},
                ]}),
            ),
        ],
    )
    .await;
    printed(
        &output,
        &format!(
            "Found 3 tools matching 'find\\nfiles':\n  • files/read\\u{{1b}} (similarity: 98.77%)\n    \\n{}...\n  • unknown/unknown (similarity: 0.00%)\n  • unknown/unknown (similarity: 0.00%)\n    {}\n",
            "é".repeat(76),
            "é".repeat(80),
        ),
    );
    assert_eq!(
        requests[1].body,
        Some(json!({
            "query": "find\nfiles",
            "top_k": 7,
            "min_similarity": 0.25,
            "server": "files",
            "cwd": checkout.path(),
        })),
    );
}

#[tokio::test]
async fn recommend_tools_escapes_reasons_and_preserves_the_json_body() {
    let checkout = unmarked();
    let body = json!({
        "success": true,
        "embeddings_generating": true,
        "recommendations": [
            {"server": "files", "tool": "read", "reason": "Read\nfiles\u{1b}"},
            {"reason": ""},
        ],
    });
    let replies = || {
        vec![
            healthy(),
            (
                "POST",
                "/api/mcp/tools/recommend".to_owned(),
                200,
                body.clone(),
            ),
        ]
    };
    let args = [
        "recommend-tools",
        "find files",
        "-a",
        "agent",
        "-m",
        "hybrid",
        "-k",
        "3",
    ];
    let (output, requests) = run_words(&args, checkout.path(), replies()).await;
    printed(
        &output,
        "Recommended tools:\n  • files/read\n    Read\\nfiles\\u{1b}\n  • unknown/unknown\n",
    );
    assert_eq!(
        requests[1].body,
        Some(json!({
            "task_description": "find files",
            "agent_id": "agent",
            "search_mode": "hybrid",
            "top_k": 3,
            "cwd": checkout.path(),
        })),
    );
    let (output, _) = run_words(
        &["recommend-tools", "find files", "--json"],
        checkout.path(),
        replies(),
    )
    .await;
    assert_eq!(output.exit, 0, "{}", output.stderr);
    assert_eq!(
        serde_json::from_str::<Value>(&output.stdout).expect("valid JSON"),
        body,
    );
}

#[tokio::test]
async fn mcp_operations_accept_replies_after_the_shorter_deadlines() {
    let checkout = unmarked();
    let cases: &[(&[&str], &str, &str, u64)] = &[
        (&["list-servers"], "GET", "/api/mcp/servers", 6),
        (&["list-tools"], "GET", "/api/mcp/tools", 6),
        (
            &["get-schema", "files", "read"],
            "POST",
            "/api/mcp/tools/schema",
            6,
        ),
        (&["status"], "GET", "/api/mcp/status", 6),
        (
            &["search-tools", "files"],
            "POST",
            "/api/mcp/tools/search",
            31,
        ),
        (
            &["recommend-tools", "files"],
            "POST",
            "/api/mcp/tools/recommend",
            31,
        ),
    ];
    for &(args, method, path, seconds) in cases {
        let daemon = MockDaemon::start("operator").await;
        if seconds > 30 {
            let (method, path, status, body) = healthy();
            daemon.enqueue(method, &path, status, body);
        }
        let body = json!({"success": true, "marker": "held reply"});
        let release = daemon.enqueue_held(method, path, 200, body.clone());
        let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
        let mut args = words(args);
        if path != "/api/mcp/tools/schema" {
            args.push("--json".to_owned());
        }
        let command = run_verb(&args, checkout.path(), &client);
        tokio::pin!(command);
        let arrived =
            daemon.wait_for_request(|request| request.method == method && request.target == path);
        tokio::select! {
            output = &mut command => panic!("{path} completed before its held reply: {}", output.stderr),
            result = tokio::time::timeout(Duration::from_secs(3), arrived) => {
                result.expect("held request reached the daemon");
            }
        }
        // Advance only after the request reached loopback so the connect timer is irrelevant.
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(seconds)).await;
        tokio::select! {
            biased;
            output = &mut command => panic!("{path} gave up before release: {}", output.stderr),
            () = tokio::task::yield_now() => {}
        }
        tokio::time::resume();
        release.notify_one();

        let output = tokio::time::timeout(Duration::from_secs(3), command)
            .await
            .expect("held response completed after release");
        assert_eq!(output.exit, 0, "{path}: {}", output.stderr);
        assert_eq!(
            serde_json::from_str::<Value>(&output.stdout).expect("valid JSON"),
            body,
            "{path}",
        );
    }
}
