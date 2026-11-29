//! The isolated FalkorDB helper: it refuses the live store's address and skips without a
//! password. Every test drives the resolver with an explicit environment, never the process one.

use std::collections::HashMap;

use gobby_test_support::falkor_store::{
    ISOLATED_FALKOR_PORT, IsolatedFalkor, REFUSED_FALKOR_PORTS, isolated_falkor_from,
    unique_graph_name,
};

fn resolve(pairs: &[(&str, &str)]) -> anyhow::Result<Option<IsolatedFalkor>> {
    let env: HashMap<String, String> = pairs
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
    isolated_falkor_from(&|name| env.get(name).cloned())
}

#[test]
fn refuses_live_and_production_ports() {
    for port in REFUSED_FALKOR_PORTS {
        let port = port.to_string();
        let result = resolve(&[
            ("GOBBY_TEST_FALKOR_PASSWORD", "fixture-only"),
            ("GOBBY_TEST_FALKOR_PORT", &port),
        ]);
        let refused = matches!(&result, Err(error) if error.to_string().contains(&port));
        assert!(
            refused,
            "port {port} must be refused by name, got {result:?}"
        );
    }
    let result = resolve(&[
        ("GOBBY_TEST_FALKOR_PASSWORD", "fixture-only"),
        ("GOBBY_TEST_FALKOR_HOST", "10.0.0.5"),
    ]);
    let refused = matches!(&result, Err(error) if error.to_string().contains("10.0.0.5"));
    assert!(
        refused,
        "a non-loopback host must be refused by name, got {result:?}"
    );
}

#[test]
fn skips_without_password() {
    let result = resolve(&[("GOBBY_TEST_FALKOR_PORT", &ISOLATED_FALKOR_PORT.to_string())]);
    assert!(
        matches!(result, Ok(None)),
        "an unset password skips the test, got {result:?}"
    );
}

#[test]
fn unique_graph_names_are_distinct() {
    let first = unique_graph_name("gcode_live_test");
    let second = unique_graph_name("gcode_live_test");
    assert_ne!(first, second, "two calls must name two graphs");
    assert!(
        first.starts_with("gcode_live_test_"),
        "the name keeps its prefix: {first}"
    );
}
