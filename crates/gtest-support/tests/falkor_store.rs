//! The isolated FalkorDB helper: it refuses the live store's address and answers `None`
//! without a password. Every test drives the resolver with an explicit environment, never the process one.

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

/// Every refused address is resolved before the single assertion, so one red run reports each
/// port and the non-loopback host that the helper failed to refuse by name.
#[test]
fn refuses_live_and_production_ports() {
    let ports: Vec<String> = REFUSED_FALKOR_PORTS.iter().map(u16::to_string).collect();
    let mut cases: Vec<(String, Vec<(&str, &str)>)> = ports
        .iter()
        .map(|port| {
            (
                port.clone(),
                vec![
                    ("GOBBY_TEST_FALKOR_PASSWORD", "fixture-only"),
                    ("GOBBY_TEST_FALKOR_PORT", port.as_str()),
                ],
            )
        })
        .collect();
    cases.push((
        "10.0.0.5".to_string(),
        vec![
            ("GOBBY_TEST_FALKOR_PASSWORD", "fixture-only"),
            ("GOBBY_TEST_FALKOR_HOST", "10.0.0.5"),
        ],
    ));
    let accepted: Vec<String> = cases
        .iter()
        .filter_map(|(refused_value, pairs)| {
            let result = resolve(pairs);
            let refused =
                matches!(&result, Err(error) if error.to_string().contains(refused_value.as_str()));
            (!refused).then(|| format!("{refused_value}: {result:?}"))
        })
        .collect();
    assert!(
        accepted.is_empty(),
        "each live port and the non-loopback host must be refused by name; not refused: {accepted:#?}"
    );
}

#[test]
fn skips_without_password() {
    let result = resolve(&[("GOBBY_TEST_FALKOR_PORT", &ISOLATED_FALKOR_PORT.to_string())]);
    assert!(
        matches!(result, Ok(None)),
        "an unset password resolves to no store, got {result:?}"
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
