//! Memory list and show parity through the public operator entry point.

use std::collections::BTreeMap;
use std::process::Output;

use crate::config_verb::{assert_exit, text, OperatorProgram};
use crate::mock_daemon::MockDaemon;
use crate::sessions_verbs::cli_golden::CliGolden;
use serde_json::{json, Value};

const TOKEN: &str = "memory-record-fixture-operator";
const ID: &str = "b4440000-0000-4000-8000-000000000001";
const PREFIX: &str = "b4440000";
const PROJECT: &str = "00000000-0000-0000-0000-000000000e2e";
const CREATED: &str = "2026-01-01T00:00:00+00:00";
const DISPLAY_CREATED: &str = "2026-01-01 00:00:00+00:00";
const LIST: &str = "/api/memories";

// The public record returned for the seed in cli_v4_memories.sql.
fn seeded_record() -> Value {
    json!({
        "id": ID, "memory_type": "fact", "content": "Synthetic orchard reference.",
        "project_id": PROJECT, "is_global": false, "source_type": "user",
        "tags": ["synthetic-orchard"], "access_count": 0, "surfaced_count": 0,
        "rationale": "When checking the synthetic orchard inventory.",
        "created_at": CREATED, "updated_at": CREATED,
    })
}

async fn invoke(daemon: &MockDaemon, args: &[&str]) -> Output {
    OperatorProgram::new()
        .run(daemon.url(), Some(TOKEN), args)
        .await
}

async fn replay(daemon: &MockDaemon, name: &str) {
    let golden = CliGolden::load(name).expect("recorded memory list or show case");
    assert!(golden.invocation.stdin.is_none());
    let args: Vec<_> = golden.invocation.argv.iter().map(String::as_str).collect();
    let result = invoke(daemon, &args).await;
    let stdout = text(&result.stdout)
        .replace(ID, "@uuid:1@")
        .replace(DISPLAY_CREATED, "@ts:1@");
    golden.assert_output(
        result.status.code().expect("command exit code"),
        &stdout,
        text(&result.stderr),
    );
}

fn requested_url(daemon: &MockDaemon) -> reqwest::Url {
    let requests = daemon.requests();
    let [request] = requests.as_slice() else {
        panic!("expected one request: {requests:?}");
    };
    assert_eq!(request.method, "GET");
    assert_eq!(
        request.authorization.as_deref(),
        Some("Bearer memory-record-fixture-operator")
    );
    reqwest::Url::parse(&format!("http://localhost{}", request.target)).expect("request target URL")
}

#[tokio::test]
async fn list_unknown_option_matches_recording_without_a_request() {
    let daemon = MockDaemon::start(TOKEN).await;
    replay(&daemon, "cli_v4_memory_list_unknown_option").await;
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn show_unknown_option_matches_recording_without_a_request() {
    let daemon = MockDaemon::start(TOKEN).await;
    replay(&daemon, "cli_v4_memory_show_unknown_option").await;
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn list_seeded_record_matches_recording() {
    let daemon = MockDaemon::start(TOKEN).await;
    daemon.enqueue(
        "GET",
        LIST,
        200,
        json!({"memories": [seeded_record()], "total_memories": 1}),
    );
    replay(&daemon, "cli_v4_memory_list_seeded").await;
    let url = requested_url(&daemon);
    assert_eq!(url.path(), LIST);
    let query: BTreeMap<_, _> = url.query_pairs().collect();
    assert_eq!(query.get("limit").map(|value| value.as_ref()), Some("50"));
    assert!(!query.contains_key("project_id"));
}

#[tokio::test]
async fn show_full_id_matches_recording() {
    let daemon = MockDaemon::start(TOKEN).await;
    let path = format!("/api/memories/{ID}");
    daemon.enqueue("GET", &path, 200, seeded_record());
    replay(&daemon, "cli_v4_memory_show_seeded").await;
    let url = requested_url(&daemon);
    assert_eq!(url.path(), path);
    assert!(url.query().is_none());
}

#[tokio::test]
async fn list_forwards_explicit_project_and_tag_filters() {
    let daemon = MockDaemon::start(TOKEN).await;
    daemon.enqueue(
        "GET",
        LIST,
        200,
        json!({"memories": [], "total_memories": 0}),
    );
    let result = invoke(
        &daemon,
        &[
            "memory",
            "list",
            "-p",
            PROJECT,
            "-t",
            "fact",
            "-n",
            "17",
            "--tags-all",
            "a & b, second",
            "--tags-any",
            "a/b",
            "--tags-none",
            "c+d",
        ],
    )
    .await;
    assert_exit(&result, 0);
    assert_eq!(text(&result.stdout), "No memories found.\n");
    let url = requested_url(&daemon);
    assert_eq!(url.path(), LIST);
    let query: BTreeMap<_, _> = url.query_pairs().into_owned().collect();
    for (name, value) in [
        ("project_id", PROJECT),
        ("memory_type", "fact"),
        ("limit", "17"),
        ("tags_any", "a/b"),
        ("tags_none", "c+d"),
    ] {
        assert_eq!(query.get(name).map(String::as_str), Some(value));
    }
    let all = query.get("tags_all").expect("tags_all query");
    assert!(all.split(',').map(str::trim).eq(["a & b", "second"]));
}

#[tokio::test]
async fn show_passes_a_scoped_prefix_to_the_record_route() {
    let daemon = MockDaemon::start(TOKEN).await;
    let path = format!("/api/memories/{PREFIX}");
    daemon.enqueue("GET", &path, 200, seeded_record());
    let result = invoke(&daemon, &["memory", "show", PREFIX, "--project", PROJECT]).await;
    assert_exit(&result, 0);
    assert!(text(&result.stdout).starts_with(&format!("ID: {ID}\n")));
    let url = requested_url(&daemon);
    assert_eq!(url.path(), path);
    let query: BTreeMap<_, _> = url.query_pairs().collect();
    assert_eq!(
        query.get("project_id").map(|value| value.as_ref()),
        Some(PROJECT)
    );
}

#[tokio::test]
async fn list_resolves_an_explicit_project_name() {
    let daemon = MockDaemon::start(TOKEN).await;
    daemon.enqueue(
        "GET",
        "/api/projects",
        200,
        json!([{"id": PROJECT, "name": "memory fixture"}]),
    );
    daemon.enqueue(
        "GET",
        LIST,
        200,
        json!({"memories": [seeded_record()], "total_memories": 1}),
    );

    let result = invoke(&daemon, &["memory", "list", "--project", "memory fixture"]).await;
    assert_exit(&result, 0);
    let requests = daemon.requests();
    let [resolve, list] = requests.as_slice() else {
        panic!("expected project lookup and memory list: {requests:?}");
    };
    assert_eq!(
        (resolve.method.as_str(), resolve.target.as_str()),
        ("GET", "/api/projects")
    );
    assert_eq!(list.method, "GET");
    let url = reqwest::Url::parse(&format!("http://localhost{}", list.target)).unwrap();
    assert_eq!(url.path(), LIST);
    let query: BTreeMap<_, _> = url.query_pairs().collect();
    assert_eq!(
        query.get("project_id").map(|value| value.as_ref()),
        Some(PROJECT)
    );
}

#[tokio::test]
async fn show_prints_ambiguous_candidate_ids_on_stderr() {
    let daemon = MockDaemon::start(TOKEN).await;
    let path = format!("/api/memories/{PREFIX}");
    let second = "b4440000-0000-4000-8000-000000000002";
    daemon.enqueue(
        "GET",
        &path,
        409,
        json!({"detail": "Memory reference is ambiguous", "candidates": [ID, second]}),
    );

    let result = invoke(&daemon, &["memory", "show", PREFIX]).await;
    assert_exit(&result, 1);
    assert!(result.stdout.is_empty());
    assert_eq!(
        text(&result.stderr),
        format!(
            "Ambiguous memory reference '{PREFIX}' matches:\n  {ID}\n  {second}\nError: Ambiguous memory reference: {PREFIX}\n"
        )
    );
    assert_eq!(requested_url(&daemon).path(), path);
}
