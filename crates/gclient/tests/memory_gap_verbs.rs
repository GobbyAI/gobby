//! Isolated parity checks for the remaining memory operator commands.

use crate::config_verb::{assert_exit, text, OperatorProgram};
use crate::mock_daemon::MockDaemon;
use serde_json::{json, Value};

const TOKEN: &str = "memory-gap-fixture-operator";
const PROJECT: &str = "00000000-0000-0000-0000-000000000e2e";

#[tokio::test]
async fn reconcile_dry_run_preserves_the_query_and_reports_each_store() {
    let daemon = MockDaemon::start(TOKEN).await;
    daemon.enqueue(
        "POST",
        "/api/memories/reconcile",
        200,
        json!({
            "storage_count": 9,
            "qdrant": {"orphans_found": 2, "orphans_deleted": 0},
            "falkordb": {
                "orphan_memories_found": 3, "orphan_memories_deleted": 0,
                "orphan_entities_deleted": 0
            }
        }),
    );

    let output = OperatorProgram::new()
        .run(
            daemon.url(),
            Some(TOKEN),
            &["memory", "reconcile", "--dry-run"],
        )
        .await;

    assert_exit(&output, 0);
    assert_eq!(
        text(&output.stdout),
        concat!(
            "Dry-run: scanning memory stores...\n",
            "Hub memories: 9\n",
            "Qdrant: 2 orphans found, 0 deleted\n",
            "FalkorDB: 3 orphan memories, 0 deleted; 0 orphan entities cleaned\n",
            "(dry run — no changes made)\n",
        ),
    );
    assert_eq!(text(&output.stderr), "");
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].target, "/api/memories/reconcile?dry_run=true");
}

#[tokio::test]
async fn reindex_reports_success_and_application_error_as_python_does() {
    let endpoint = "/api/memories/embeddings/reindex";
    for (payload, outcome) in [
        (
            json!({"success": true, "embeddings_generated": 6, "total_memories": 8}),
            "Reindexed 6/8 memory embeddings.\n",
        ),
        (
            json!({"success": false, "error": "Embedding provider unavailable"}),
            "Error: Embedding provider unavailable\n",
        ),
    ] {
        let daemon = MockDaemon::start(TOKEN).await;
        daemon.enqueue("POST", endpoint, 200, payload);

        let output = OperatorProgram::new()
            .run(daemon.url(), Some(TOKEN), &["memory", "reindex-embeddings"])
            .await;

        assert_exit(&output, 0);
        assert_eq!(
            text(&output.stdout),
            format!("Reindexing memory embeddings...\n{outcome}"),
        );
        assert_eq!(text(&output.stderr), "");
        let requests = daemon.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "POST");
        assert_eq!(requests[0].target, endpoint);
    }
}

#[tokio::test]
async fn clear_graph_requires_confirmation_before_mutating() {
    let daemon = MockDaemon::start(TOKEN).await;
    daemon.enqueue("GET", "/api/health", 200, Value::Null);

    let output = OperatorProgram::new()
        .run(
            daemon.url(),
            Some(TOKEN),
            &["memory", "clear-graph", "--project", PROJECT],
        )
        .await;

    assert_exit(&output, 1);
    assert_eq!(
        text(&output.stdout),
        "This will clear the knowledge graph for this project and requeue affected memories. Continue? [y/N]: ",
    );
    assert_eq!(text(&output.stderr), "Aborted!\n");
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].target, "/api/health");
}

#[tokio::test]
async fn graph_rebuild_wait_polls_the_job_returned_by_the_daemon() {
    let daemon = MockDaemon::start(TOKEN).await;
    daemon.enqueue("GET", "/api/health", 200, json!({}));
    daemon.enqueue(
        "POST",
        "/api/memories/graph/rebuild",
        200,
        json!({"job_id": "orchard-job", "already_running": true}),
    );
    daemon.enqueue(
        "GET",
        "/api/memories/graph/rebuild/status",
        200,
        json!({
            "status": "completed", "memories_total": 2, "memories_completed": 2,
            "errors": 1, "result": {"memories_extracted": 1, "memories_processed": 2},
            "failed_memories": [{"memory_id": "orchard-2", "status": "failed", "errors": ["Extraction failed"]}]
        }),
    );

    let output = OperatorProgram::new()
        .run(
            daemon.url(),
            Some(TOKEN),
            &["memory", "rebuild-graph", "--project", PROJECT, "--wait"],
        )
        .await;

    assert_exit(&output, 0);
    assert_eq!(
        text(&output.stdout),
        concat!(
            "Knowledge graph rebuild already running (job orchard-job).\n",
            "Polling knowledge graph rebuild progress...\n",
            "Done: 1/2 memories extracted, 1 errors\n",
            "  failure: orchard-2 (failed) Extraction failed\n",
        ),
    );
    assert_eq!(text(&output.stderr), "");
    let requests = daemon.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].target, "/api/health");
    assert_eq!(requests[1].method, "POST");
    assert_eq!(
        requests[1].target,
        format!("/api/memories/graph/rebuild?background=true&project_id={PROJECT}")
    );
    assert_eq!(requests[2].method, "GET");
    assert_eq!(
        requests[2].target,
        "/api/memories/graph/rebuild/status?job_id=orchard-job"
    );
}

#[tokio::test]
async fn invalidate_forwards_the_scope_and_prints_the_rebuild_notice() {
    let daemon = MockDaemon::start(TOKEN).await;
    daemon.enqueue("GET", "/api/health", 200, json!({}));
    daemon.enqueue(
        "POST",
        "/api/memories/invalidate",
        200,
        json!({"graph_cleared": {"skipped": true}, "vectors_cleared": true, "crossrefs_cleared": 0}),
    );

    let output = OperatorProgram::new()
        .run(
            daemon.url(),
            Some(TOKEN),
            &["memory", "invalidate", "--project", PROJECT, "--yes"],
        )
        .await;

    assert_exit(&output, 0);
    assert_eq!(
        text(&output.stdout),
        concat!(
            "Clearing memory indices...\n",
            "  Vectors: cleared\n",
            "  Crossrefs: 0 deleted\n",
            "Indices cleared. Rebuild started in background.\n",
            "Check daemon logs for rebuild progress.\n",
        ),
    );
    assert_eq!(text(&output.stderr), "");
    let requests = daemon.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].target, "/api/health");
    assert_eq!(requests[1].method, "POST");
    assert_eq!(
        requests[1].target,
        format!("/api/memories/invalidate?project_id={PROJECT}")
    );
}

#[tokio::test]
async fn rebuild_crossrefs_reports_processed_memories_and_created_links() {
    let daemon = MockDaemon::start(TOKEN).await;
    daemon.enqueue("GET", "/api/health", 200, json!({}));
    daemon.enqueue(
        "POST",
        "/api/memories/crossrefs/rebuild",
        200,
        json!({"memories_processed": 6, "crossrefs_created": 4}),
    );

    let output = OperatorProgram::new()
        .run(
            daemon.url(),
            Some(TOKEN),
            &["memory", "rebuild-crossrefs", "--project", PROJECT],
        )
        .await;

    assert_exit(&output, 0);
    assert_eq!(
        text(&output.stdout),
        concat!(
            "Rebuilding cross-references (this may take a while)...\n",
            "Done: 6 memories processed, 4 crossrefs created\n",
        ),
    );
    assert_eq!(text(&output.stderr), "");
    let requests = daemon.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].target, "/api/health");
    assert_eq!(requests[1].method, "POST");
    assert_eq!(
        requests[1].target,
        format!("/api/memories/crossrefs/rebuild?project_id={PROJECT}")
    );
}
