//! MEM-2 tool registration and default routing contracts.

use axum::http::Request;
use gobby_core::{bootstrap::RouteBackend, route_family::RouteFamily};
use gobby_memory::{MEMORY, MemoryFamily, mcp::descriptors::descriptors};
use serde_json::Value;

const TOOL_CONTRACT: &str = include_str!("fixtures/mem2/tools.json");

fn contract() -> Value {
    serde_json::from_str(TOOL_CONTRACT).expect("valid MEM-2 tool contract")
}

#[test]
fn tool_descriptors_match_python() {
    let contract = contract();
    let expected = contract["schemas"].as_array().expect("tool schemas");
    let descriptors = descriptors();
    assert_eq!(expected.len(), 7);

    for tool in expected {
        let name = tool["name"].as_str().expect("tool name");
        let descriptor = descriptors
            .iter()
            .find(|descriptor| descriptor.name == name)
            .unwrap_or_else(|| panic!("missing descriptor for {name}"));
        assert_eq!(descriptor.input_schema, tool["inputSchema"], "{name}");
    }
}

#[test]
fn default_memory_family_is_dormant() {
    let contract = contract();
    let routes = contract["http_routes"]
        .as_array()
        .expect("HTTP route cases");
    assert_eq!(routes.len(), 11);
    assert!(matches!(
        <MemoryFamily as RouteFamily<()>>::default_backend(&MEMORY),
        RouteBackend::Proxy
    ));

    for route in routes {
        let method = route[0].as_str().expect("HTTP method");
        let path = route[1].as_str().expect("HTTP path");
        let (parts, ()) = Request::builder()
            .method(method)
            .uri(path)
            .body(())
            .expect("valid fixture route")
            .into_parts();
        assert!(
            !<MemoryFamily as RouteFamily<()>>::claims(&MEMORY, &parts),
            "default Memory claimed {method} {path}"
        );
    }
}
