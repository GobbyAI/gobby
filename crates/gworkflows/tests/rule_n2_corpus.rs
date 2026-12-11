#[path = "rule_n2_support/cwd.rs"]
mod cwd;
#[path = "rule_n2_support/interpreters.rs"]
mod interpreters;
#[cfg(unix)]
#[path = "rule_n2_support/links.rs"]
mod links;
#[path = "rule_n2_support/matching.rs"]
mod matching;
#[path = "rule_n2_support/navigation.rs"]
mod navigation;
#[path = "rule_n2_support/patterns.rs"]
mod patterns;
#[path = "rule_n2_support/provider_launch.rs"]
mod provider_launch;
#[path = "rule_n2_support/python_source.rs"]
mod python_source;
mod rule_n2_support;
#[path = "rule_n2_support/scope.rs"]
mod scope;
#[path = "rule_n2_support/tool_handlers.rs"]
mod tool_handlers;
#[path = "rule_n2_support/tools.rs"]
mod tools;

const NORMALIZE_VECTORS: &str =
    include_str!("../../../tests/contracts/rules/normalize_vectors.json");

fn normalization_oracle() -> serde_json::Value {
    serde_json::from_str(NORMALIZE_VECTORS).expect("Python normalization oracle")
}

#[test]
fn count_only_reader_replays_exact_oracle_rows() {
    let mismatches = navigation::count_only_reader_mismatches();
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}
