mod support;

use axum::http::StatusCode;
use gobby_core::config::{CODE_GRAPH_NAME, FalkorConfig};
use gobby_core::falkor::GraphClient;
use gobby_core::route_family::RouteFamily;
use gobby_test_support::falkor_store::isolated_falkor;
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
fn graph_reads_return_projected_files_symbols_and_calls() {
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
    for (path, query, source, target, relation) in [
        ("", "", "src/pkg/main.py", "main", "DEFINES"),
        ("/file/./src/pkg/main.py", "", "main", "helper", "CALLS"),
        ("/symbol/helper/neighbors", "", "main", "helper", "CALLS"),
        (
            "/blast-radius",
            "&symbol_id=helper",
            "main",
            "helper",
            "CALLS",
        ),
    ] {
        let uri = format!("{GRAPH}{path}?project_id={project}{query}");
        let (status, payload) = runtime.block_on(answer(&mut router, &uri));
        assert_eq!(status, StatusCode::OK, "{uri}: {payload}");
        let links = payload["links"].as_array().expect("array of graph links");
        assert!(
            links.iter().any(|link| {
                link["source"] == source && link["target"] == target && link["type"] == relation
            }),
            "{uri} should expose {source} {relation} {target}: {payload}"
        );
    }
}

struct Projection<'a> {
    client: GraphClient,
    project: &'a str,
}

impl Projection<'_> {
    fn seed(&mut self) {
        let project = self.project;
        self.client
            .query(
                &format!(
                    "CREATE
                    (file:CodeFile {{project: '{project}', path: 'src/pkg/main.py'}}),
                    (lib:CodeFile {{project: '{project}', path: 'src/pkg/helper.py'}}),
                    (main:CodeSymbol {{project: '{project}', id: 'main', name: 'main',
                        kind: 'function', file_path: 'src/pkg/main.py',
                        file_content_hash: 'fixture-hash', line_start: 1}}),
                    (helper:CodeSymbol {{project: '{project}', id: 'helper', name: 'helper',
                        kind: 'function', file_path: 'src/pkg/helper.py',
                        file_content_hash: 'fixture-hash', line_start: 4}}),
                    (file)-[:DEFINES {{content_hash: 'fixture-hash'}}]->(main),
                    (lib)-[:DEFINES {{content_hash: 'fixture-hash'}}]->(helper),
                    (main)-[:CALLS {{file: 'src/pkg/main.py', line: 2,
                        content_hash: 'fixture-hash'}}]->(helper)"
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
