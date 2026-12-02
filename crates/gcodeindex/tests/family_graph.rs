mod support;

use std::net::TcpListener;

use axum::http::StatusCode;
use gobby_core::config::{CODE_GRAPH_NAME, FalkorConfig};
use gobby_core::falkor::GraphClient;
use gobby_core::route_family::RouteFamily;
use gobby_test_support::falkor_store::{isolated_falkor, isolated_falkor_from};
use serde_json::{Value, json};

use support::{FOREIGN_PROJECT, Fixture, PROJECT, admitted_get, answer, family, runtime};

const GRAPH: &str = "/api/code-index/graph";
const SYMBOL: &str = "7f3eff5b-d41f-51ce-a84e-8b3bb3a420c6";

#[test]
fn graph_reads_match_cli_payloads() {
    let fixture = Fixture::new();
    let payload_without_projection = json!({"nodes": [], "links": []});
    let mut router = fixture.router(true);
    let runtime = runtime();
    for uri in [
        format!("{GRAPH}?project_id={PROJECT}"),
        format!("{GRAPH}/file/src/pkg/main.py?project_id={PROJECT}"),
        format!("{GRAPH}/symbol/{SYMBOL}/neighbors?project_id={PROJECT}"),
        format!("{GRAPH}/blast-radius?project_id={PROJECT}&symbol_id={SYMBOL}"),
    ] {
        assert_eq!(
            runtime.block_on(answer(&mut router, &uri)),
            (StatusCode::OK, payload_without_projection.clone()),
            "{uri} without a projection must match the empty gcode graph response"
        );
    }
}

#[test]
fn graph_reads_keep_empty_cli_payloads_when_falkor_is_unreachable() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("reserve closed loopback port");
    let port = listener.local_addr().expect("loopback address").port();
    let falkor = isolated_falkor_from(&|key| match key {
        "GOBBY_TEST_FALKOR_PORT" => Some(port.to_string()),
        "GOBBY_TEST_FALKOR_PASSWORD" => Some("fixture-only".to_owned()),
        _ => None,
    })
    .expect("Falkor guard accepts the ephemeral port")
    .expect("Falkor config");
    let fixture = Fixture::new();
    fixture.publish_falkor(&falkor);
    let mut router = fixture.router(true);
    let runtime = runtime();
    drop(listener);
    for path in [
        GRAPH.to_owned(),
        format!("{GRAPH}/file/src/pkg/main.py"),
        format!("{GRAPH}/symbol/{SYMBOL}/neighbors"),
        format!("{GRAPH}/blast-radius"),
    ] {
        let uri = format!("{path}?project_id={PROJECT}&symbol_id={SYMBOL}");
        assert_eq!(
            runtime.block_on(answer(&mut router, &uri)),
            (StatusCode::OK, json!({"nodes": [], "links": []})),
            "{uri} with an unreachable Falkor service must match degraded CLI output"
        );
    }
}

fn recorded_case(raw: &str) -> (String, StatusCode, Value) {
    let case: Value = serde_json::from_str(raw).expect("recorded graph case");
    let request = &case["request"];
    let query: String = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(
            request["query"]
                .as_object()
                .expect("recorded query")
                .iter()
                .map(|(key, value)| (key, value.as_str().expect("query string"))),
        )
        .finish();
    let path = request["path"].as_str().expect("recorded path");
    let status = case["response"]["status"]
        .as_u64()
        .expect("recorded status");
    (
        format!("{path}?{query}"),
        StatusCode::from_u16(u16::try_from(status).expect("HTTP status width"))
            .expect("recorded HTTP status"),
        case["response"]["body"].clone(),
    )
}

#[test]
fn graph_reads_follow_python_validation_order() {
    let fixture = Fixture::new();
    let mut router = fixture.router(true);
    let mut disabled = fixture.router(false);
    let runtime = runtime();
    for case in [
        include_str!("../../../tests/contracts/v3/code_index_graph_overview_missing_project.json"),
        include_str!("../../../tests/contracts/v3/code_index_graph_file_unknown_project.json"),
        include_str!("../../../tests/contracts/v3/code_index_graph_neighbors_unknown_project.json"),
        include_str!("../../../tests/contracts/v3/code_index_graph_blast_radius_two_targets.json"),
    ] {
        let (uri, status, body) = recorded_case(case);
        assert_eq!(
            runtime.block_on(answer(&mut router, &uri)),
            (status, body),
            "{uri}"
        );
    }
    let uri = format!("{GRAPH}?project_id={FOREIGN_PROJECT}");
    assert_eq!(
        runtime.block_on(answer(&mut disabled, &uri)),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"detail":"Code graph not available"})
        ),
        "the graph gate precedes project lookup"
    );
    for (uri, status, detail) in [
        (
            format!("{GRAPH}/blast-radius?project_id={PROJECT}&symbol_id="),
            StatusCode::BAD_REQUEST,
            "Provide exactly one of symbol_id or file_path".to_owned(),
        ),
        (
            format!("{GRAPH}/file/%2Ftmp%2Fmain.py?project_id={PROJECT}"),
            StatusCode::BAD_REQUEST,
            "Invalid file_path: value must not be an absolute path".to_owned(),
        ),
        (
            format!("{GRAPH}/file/src/%2E%2E/main.py?project_id={PROJECT}"),
            StatusCode::BAD_REQUEST,
            "Invalid file_path: value must not contain '..' segments".to_owned(),
        ),
        (
            format!("{GRAPH}/file/src/%2E%2E/main.py?project_id={FOREIGN_PROJECT}"),
            StatusCode::NOT_FOUND,
            format!("Code index project not found: {FOREIGN_PROJECT}"),
        ),
    ] {
        assert_eq!(
            runtime.block_on(answer(&mut router, &uri)),
            (status, json!({"detail": detail})),
            "{uri}"
        );
    }
}

#[test]
fn graph_file_accepts_nested_paths_and_neighbors_refuse_decoded_slash() {
    let fixture = Fixture::new();
    let mut router = fixture.router(true);
    let runtime = runtime();
    for input in [
        "src/pkg/main.py",
        "./src/pkg/main.py",
        "src%2Fpkg%2Fmain.py",
    ] {
        let uri = format!("{GRAPH}/file/{input}?project_id={PROJECT}");
        assert!(
            family().claims(&admitted_get(&uri).into_parts().0),
            "claim {uri}"
        );
        assert_eq!(
            runtime.block_on(answer(&mut router, &uri)),
            (StatusCode::OK, json!({"nodes": [], "links": []})),
            "{uri}"
        );
    }
    let empty = format!("{GRAPH}/file/?project_id={PROJECT}");
    assert!(!family().claims(&admitted_get(&empty).into_parts().0));
    let slash = format!("{GRAPH}/symbol/namespace%2Fsymbol/neighbors?project_id={PROJECT}");
    assert_eq!(
        runtime.block_on(answer(&mut router, &slash)),
        (StatusCode::NOT_FOUND, json!({"detail":"Not Found"}))
    );
}

#[test]
fn graph_reads_replay_recorded_success_bodies() {
    let Some(falkor) = isolated_falkor().expect("Falkor test guard") else {
        eprintln!("projected graph test requires GOBBY_TEST_FALKOR_PASSWORD");
        return;
    };
    let fixture = Fixture::new();
    let project = fixture.projected_checkout(&falkor);
    let client = GraphClient::from_config(
        &FalkorConfig {
            host: falkor.host,
            port: falkor.port,
            password: Some(falkor.password),
        },
        CODE_GRAPH_NAME,
    )
    .expect("connect to the isolated code graph");
    let mut graph = Projection {
        client,
        project: &project,
    };
    graph.seed();

    let mut router = fixture.router(true);
    let runtime = runtime();
    for case in [
        include_str!("../../../tests/contracts/v3/code_index_graph_overview_ok.json"),
        include_str!("../../../tests/contracts/v3/code_index_graph_file_ok.json"),
        include_str!("../../../tests/contracts/v3/code_index_graph_neighbors_ok.json"),
        include_str!("../../../tests/contracts/v3/code_index_graph_blast_radius_ok.json"),
    ] {
        let (uri, status, body) = recorded_case(case);
        let uri = uri.replace(
            &format!("project_id={PROJECT}"),
            &format!("project_id={project}"),
        );
        assert_eq!(
            runtime.block_on(answer(&mut router, &uri)),
            (status, body.clone()),
            "{uri}"
        );
        if uri.starts_with("/api/code-index/graph/file/") {
            let dotted = uri.replace("/file/", "/file/./");
            assert_eq!(
                runtime.block_on(answer(&mut router, &dotted)),
                (status, body),
                "{dotted}"
            );
        }
    }
}

struct Projection<'a> {
    client: GraphClient,
    project: &'a str,
}

impl Projection<'_> {
    fn seed(&mut self) {
        let project = self.project;
        // Reconstruct the recorded projection from the REC code_index checkout.
        // The recorded center uses the fallback symbol ID. Its endpoint stamp
        // admits calls without a matching definition stamp for the center read.
        self.client
            .query(
                &format!(
                    "CREATE
                    (app:CodeFile {{project: '{project}', path: 'main.py'}}),
                    (lib:CodeFile {{project: '{project}', path: 'util.py'}}),
                    (module:CodeModule {{project: '{project}', name: 'util'}}),
                    (count:CodeSymbol {{project: '{project}',
                        id: '167ee82f-f4ad-5eda-9168-c928ec4892a4', name: 'count_words',
                        kind: 'function', file_path: 'main.py', file_content_hash: 'main.py',
                        version_file_path: 'main.py', version_content_hash: 'main.py',
                        line_start: 4}}),
                    (main:CodeSymbol {{project: '{project}',
                        id: '15f89f8e-c2b8-5a2e-92a7-019763efa806', name: 'main',
                        kind: 'function', file_path: 'main.py', file_content_hash: 'main.py',
                        line_start: 8}}),
                    (tokenize:CodeSymbol {{project: '{project}',
                        id: '7f3eff5b-d41f-51ce-a84e-8b3bb3a420c6', name: 'tokenize',
                        kind: 'function', file_path: 'util.py',
                        version_file_path: 'util.py', version_content_hash: 'util.py',
                        line_start: 5}}),
                    (normalize:CodeSymbol {{project: '{project}',
                        id: '57b2ad1d-6d79-593b-8f09-fa87a01bb9a8', name: 'normalize',
                        kind: 'function', file_path: 'util.py', file_content_hash: 'util.py',
                        version_file_path: 'util.py', version_content_hash: 'util.py',
                        line_start: 1}}),
                    (len:UnresolvedCallee {{project: '{project}',
                        id: 'c723f6b3-5e06-54ea-86f6-5a94943b704e', name: 'len'}}),
                    (split:UnresolvedCallee {{project: '{project}',
                        id: '94e3ed02-bf84-5ff1-9118-5395bdd4ea7f', name: 'split'}}),
                    (lower:UnresolvedCallee {{project: '{project}',
                        id: 'c0b4b0e0-82b8-5554-9c81-b6894f265d76', name: 'lower'}}),
                    (strip:UnresolvedCallee {{project: '{project}',
                        id: '75a0c3a1-d924-58b5-83f6-a89d088b047d', name: 'strip'}}),
                    (app)-[:IMPORTS {{content_hash: 'main.py', provenance: 'EXTRACTED',
                        confidence: 1.0, source_system: 'gcode',
                        source_file_path: 'main.py'}}]->(module),
                    (app)-[:DEFINES {{content_hash: 'main.py'}}]->(count),
                    (app)-[:DEFINES {{content_hash: 'main.py'}}]->(main),
                    (lib)-[:DEFINES {{content_hash: 'util.py'}}]->(tokenize),
                    (lib)-[:DEFINES {{content_hash: 'util.py'}}]->(normalize),
                    (count)-[:CALLS {{file: 'main.py', line: 5, content_hash: 'main.py'}}]->(tokenize),
                    (count)-[:CALLS {{file: 'main.py', line: 5, content_hash: 'main.py'}}]->(len),
                    (main)-[:CALLS {{file: 'main.py', line: 9, content_hash: 'main.py'}}]->(count),
                    (tokenize)-[:CALLS {{file: 'util.py', line: 6,
                        content_hash: 'util.py'}}]->(normalize),
                    (tokenize)-[:CALLS {{file: 'util.py', line: 6,
                        content_hash: 'util.py'}}]->(split),
                    (normalize)-[:CALLS {{file: 'util.py', line: 2,
                        content_hash: 'util.py'}}]->(lower),
                    (normalize)-[:CALLS {{file: 'util.py', line: 2,
                        content_hash: 'util.py'}}]->(strip)"
                ),
                None,
            )
            .expect("seed the isolated project graph");
    }
}

impl Drop for Projection<'_> {
    fn drop(&mut self) {
        let project = self.project;
        if let Err(error) = self.client.query(
            &format!("MATCH (n {{project: '{project}'}}) DETACH DELETE n"),
            None,
        ) {
            eprintln!("isolated graph fixture cleanup failed: {error}");
        }
    }
}
