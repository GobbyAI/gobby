mod support;

use std::net::TcpListener;

use axum::http::StatusCode;
use gobby_core::route_family::RouteFamily;
use gobby_test_support::falkor_store::{isolated_falkor, isolated_falkor_from};
use serde_json::json;

use support::projection::Projection;
use support::{
    FOREIGN_PROJECT, Fixture, PROJECT, admitted_get, answer, family, recorded_case, runtime,
};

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
    let projected = fixture.projected_checkout(&falkor);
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

    let uri = format!("{GRAPH}/path?project_id={projected}&symbol_a=main&symbol_b=normalize");
    let (_, _, recorded) = recorded_case(include_str!(
        "../../../tests/contracts/v3/code_index_graph_path_ok.json"
    ));
    assert_eq!(
        runtime.block_on(answer(&mut router, &uri)),
        (
            StatusCode::OK,
            json!({
                "project_id": projected, "found": false,
                "from": recorded["from"], "to": recorded["to"],
                "max_depth": 6, "hops": null, "path": [],
            }),
        ),
        "path keeps resolved endpoints when the configured Falkor service is unreachable"
    );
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
    let _projection = Projection::new(&project, falkor);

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
