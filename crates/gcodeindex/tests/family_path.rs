mod support;

use axum::http::StatusCode;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_test_support::falkor_store::isolated_falkor;
use serde_json::json;

use support::projection::Projection;
use support::{FOREIGN_PROJECT, Fixture, PROJECT, answer, recorded_case, runtime};

const PATH: &str = "/api/code-index/graph/path";
const MISSING_SYMBOLS: &str =
    include_str!("../../../tests/contracts/v3/code_index_graph_path_missing_symbols.json");
const FOUND_PATH: &str = include_str!("../../../tests/contracts/v3/code_index_graph_path_ok.json");

#[test]
fn path_follows_python_order_and_bodies() {
    let fixture = Fixture::new();
    let mut router = fixture.router(true);
    let mut disabled = fixture.router(false);
    let runtime = runtime();
    let (uri, status, body) = recorded_case(MISSING_SYMBOLS);
    assert_eq!(
        runtime.block_on(answer(&mut disabled, &uri)),
        (status, body)
    );
    for (query, status, body) in [
        (
            "symbol_a=main",
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"detail": [{
                "type": "missing", "loc": ["query", "symbol_b"], "msg": "Field required", "input": null,
            }]}),
        ),
        (
            "symbol_a=main&symbol_b=normalize&max_depth=0",
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"detail": [{
                "type": "greater_than_equal", "loc": ["query", "max_depth"],
                "msg": "Input should be greater than or equal to 1", "input": "0", "ctx": {"ge": 1},
            }]}),
        ),
        (
            "symbol_a=main&symbol_b=normalize",
            StatusCode::BAD_REQUEST,
            json!({"detail": "project_id is required"}),
        ),
    ] {
        let uri = format!("{PATH}?{query}");
        assert_eq!(
            runtime.block_on(answer(&mut router, &uri)),
            (status, body),
            "{uri}"
        );
    }
    for (project, query, status, detail) in [
        (
            PROJECT,
            "symbol_a=%2Fmain&symbol_b=-normalize",
            StatusCode::BAD_REQUEST,
            "Invalid symbol_b: value must not start with '-'".to_owned(),
        ),
        (
            PROJECT,
            "symbol_a=%2Fmain&symbol_b=normalize",
            StatusCode::BAD_REQUEST,
            "Invalid symbol_a: value must not be an absolute path".to_owned(),
        ),
        (
            PROJECT,
            "symbol_a=pkg%2F..%2Fmain&symbol_b=normalize",
            StatusCode::BAD_REQUEST,
            "Invalid symbol_a: value must not contain '..' segments".to_owned(),
        ),
        (
            FOREIGN_PROJECT,
            "symbol_a=-main&symbol_b=normalize",
            StatusCode::NOT_FOUND,
            format!("Code index project not found: {FOREIGN_PROJECT}"),
        ),
    ] {
        let uri = format!("{PATH}?project_id={project}&{query}");
        assert_eq!(
            runtime.block_on(answer(&mut router, &uri)),
            (status, json!({"detail": detail})),
            "{uri}"
        );
    }
    let uri = format!("{PATH}?project_id={PROJECT}&symbol_a=-main&symbol_b=normalize");
    assert_eq!(
        runtime.block_on(answer(&mut disabled, &uri)),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"detail": "Code graph not available"})
        ),
        "the graph gate precedes positional validation"
    );
}

#[test]
fn path_returns_the_cli_response() {
    let fixture = Fixture::new();
    let mut router = fixture.router(true);
    let uri =
        format!("{PATH}?project_id={PROJECT}&symbol_a=missing&symbol_b=unknown&max_depth=100");
    assert_eq!(
        runtime().block_on(answer(&mut router, &uri)),
        (
            StatusCode::OK,
            json!({
                "project_id": PROJECT, "found": false,
                "from": {"display_name": "missing"}, "to": {"display_name": "unknown"},
                "max_depth": 16, "hops": null, "path": [],
                "hint": "Graph commands require a configured FalkorDB graph backend and synced graph projection.",
            })
        ),
        "missing ends in an unconfigured graph retain the CLI hint and depth clamp"
    );
}

#[test]
fn path_replays_the_recorded_direction() {
    let Some(falkor) = isolated_falkor().expect("Falkor test guard") else {
        eprintln!("directional replay requires GOBBY_TEST_FALKOR_PASSWORD");
        return;
    };
    let fixture = Fixture::new();
    let project = fixture.projected_checkout(&falkor);
    let _projection = Projection::new(&project, falkor);
    let mut router = fixture.router(true);
    let runtime = runtime();
    let (uri, status, mut expected) = recorded_case(FOUND_PATH);
    let uri = uri.replace(
        &format!("project_id={PROJECT}"),
        &format!("project_id={project}"),
    );
    expected["project_id"] = json!(project);
    assert_eq!(
        runtime.block_on(answer(&mut router, &uri)),
        (status, expected.clone()),
        "{uri}"
    );

    let reversed = format!("{PATH}?project_id={project}&symbol_a=normalize&symbol_b=main");
    let expected_reversed = json!({
        "project_id": project, "found": false, "from": expected["to"], "to": expected["from"],
        "max_depth": 6, "hops": null, "path": [],
    });
    assert_eq!(
        runtime.block_on(answer(&mut router, &reversed)),
        (StatusCode::OK, expected_reversed),
        "{reversed}"
    );

    let from_id = expected["from"]["id"].as_str().expect("recorded source ID");
    let to_id = expected["to"]["id"].as_str().expect("recorded target ID");
    let by_id = format!("{PATH}?project_id={project}&symbol_a={from_id}&symbol_b={to_id}");
    assert_eq!(
        runtime.block_on(answer(&mut router, &by_id)),
        (status, expected)
    );

    let database = fixture.database();
    if database.name().is_none() {
        eprintln!("absent-extension replay requires a named run database");
        return;
    }
    connect_readwrite_without_grant(database.url())
        .expect("isolated run database")
        .batch_execute("DROP EXTENSION pg_search CASCADE")
        .expect("remove pg_search from the isolated run database");
    assert_eq!(
        runtime.block_on(answer(&mut router, &uri)),
        (
            StatusCode::OK,
            json!({
                "project_id": project, "found": false,
                "from": {"display_name": "main"}, "to": {"display_name": "normalize"},
                "max_depth": 6, "hops": null, "path": [],
            }),
        ),
        "the CLI cannot resolve either indexed endpoint without a usable index schema"
    );
}
