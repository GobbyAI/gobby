use gobby_workflows::matching::patterns::{CompiledPattern, PatternRuntimeError};
use serde_json::{Value, json};

use crate::rule_n2_support::Handler;

const HANDLERS: &[(&str, Handler)] = &[];
type Search = fn(&CompiledPattern, &str) -> Result<bool, PatternRuntimeError>;
type MatchWithSearch = fn(&Value, Search) -> Value;
const MATCH_WITH_SEARCH: Option<MatchWithSearch> = None;

const MATCH_ENTRY: &str = "gobby.workflows.engine.command_matching.command_patterns_match";
const SELECTOR_ENTRY: &str = "gobby.workflows.selectors.rule_matches_agent";

fn require_handler(entry: &str) -> Handler {
    HANDLERS
        .iter()
        .find_map(|(name, handler)| (*name == entry).then_some(*handler))
        .unwrap_or_else(|| panic!("missing RULE-N2 matching handler: {entry}"))
}

fn frozen_rows() -> Vec<Value> {
    let mut fixture: Value = serde_json::from_str(include_str!(
        "../../../../tests/contracts/rules/normalize_vectors.json"
    ))
    .expect("normalization oracle");
    std::mem::take(fixture["vectors"].as_array_mut().expect("vector array"))
}

fn matching_fixture() -> Value {
    serde_json::from_str(include_str!("../fixtures/rule_n2/matching.json"))
        .expect("CPython matching fixture")
}

fn observe_row(run: Handler, row: &Value) -> Value {
    run(&json!({
        "entry": row["entry"],
        "input": row["input"],
        "construct": row["construct"],
    }))
}

#[test]
fn command_vectors_equal() {
    let run = require_handler("command_matching");
    let rows = frozen_rows();
    let named = [
        "entry-executable_command_subjects",
        "contrast-command_matching._selector_subjects",
        "contrast-command_matching.mask_quoted_spans",
        "contrast-command_matching._mask_quoted_command_boundaries",
        "contrast-command_matching._resolve_substitutions",
        "contrast-command_matching_heredoc.classify_heredoc_execution",
        "contrast-command_matching_heredoc.heredoc_free_text",
        "realistic-workflows.engine.command_matching_uv._uv_run_argvs",
    ];
    let comparisons: Vec<_> = rows
        .iter()
        .filter(|row| row["entry"] == MATCH_ENTRY || named.iter().any(|id| row["id"] == *id))
        .collect();
    assert_eq!(
        comparisons.len(),
        276 + named.len(),
        "frozen match and subject rows"
    );
    for row in comparisons {
        assert_eq!(observe_row(run, row), row["expect"], "{}", row["id"]);
    }

    let fixture = matching_fixture();
    let controls = fixture["command"].as_array().expect("command controls");
    assert_eq!(controls.len(), 50);
    for row in controls {
        assert_eq!(
            observe_row(run, row),
            *native_or_python(row),
            "{}",
            row["id"]
        );
    }
}

/// A declared divergence's native value, else the CPython recording.
fn native_or_python(row: &Value) -> &Value {
    row.get("native")
        .map_or(&row["expect"], |native| &native["expect"])
}

/// D48 form: the lane's copy of the waiver entries its rows cite. The entries move to
/// docs/contracts/parity-waivers.json in the activation commit of their surface.
fn waiver_ids() -> Vec<String> {
    let fixture: Value =
        serde_json::from_str(include_str!("../fixtures/rule_n2/waivers.json")).expect("waivers");
    fixture["waivers"]
        .as_array()
        .expect("waiver entries")
        .iter()
        .map(|entry| entry["id"].as_str().expect("waiver id").to_owned())
        .collect()
}

#[test]
fn native_divergences_cite_a_waiver() {
    let waivers = waiver_ids();
    let fixture = matching_fixture();
    let divergent: Vec<_> = fixture["command"]
        .as_array()
        .expect("command controls")
        .iter()
        .filter_map(|row| row.get("native").map(|native| (row, native)))
        .collect();
    assert_eq!(divergent.len(), 23, "declared native divergences");
    for (row, native) in divergent {
        assert_ne!(native["expect"], row["expect"], "{}", row["id"]);
        let waiver = native["waiver"].as_str().expect("waiver id");
        assert!(
            waivers.iter().any(|id| id == waiver),
            "{}: {waiver}",
            row["id"]
        );
    }
}

#[test]
fn command_environment_vectors_equal() {
    let run = require_handler("command_environment");
    let rows = frozen_rows();
    let relevant: Vec<_> = rows
        .iter()
        .filter(|row| {
            row["entry"].as_str().is_some_and(|entry| {
                entry.starts_with("gobby.workflows.engine.command_environment.")
                    || entry.starts_with("gobby.workflows.engine.command_matching_variables.")
            })
        })
        .collect();
    assert_eq!(relevant.len(), 14);
    for row in relevant {
        assert_eq!(observe_row(run, row), row["expect"], "{}", row["id"]);
    }
    let fixture = matching_fixture();
    let controls = fixture["environment"]
        .as_array()
        .expect("environment controls");
    assert_eq!(controls.len(), 8);
    for row in controls {
        assert_eq!(observe_row(run, row), row["expect"], "{}", row["id"]);
    }
}

#[test]
fn rule_matches_agent_vectors_equal() {
    let run = require_handler("rule_matches_agent");
    let rows = frozen_rows();
    let relevant: Vec<_> = rows
        .iter()
        .filter(|row| row["entry"] == SELECTOR_ENTRY)
        .collect();
    for required in [
        "entry-rule_matches_agent",
        "domain-selectors.rule_matches_agent-scoped",
    ] {
        assert!(
            relevant.iter().any(|row| row["id"] == required),
            "{required}"
        );
    }
    for row in relevant {
        assert_eq!(observe_row(run, row), row["expect"], "{}", row["id"]);
    }
}

#[test]
fn selector_preserves_mandatory_and_empty() {
    let run = require_handler("select_rules");
    let rules = json!([
        {"name": "fixture-baseline", "tags": ["default"]},
        {"name": "fixture-mandatory", "mandatory": true},
        {"name": "fixture-included", "tags": ["example"]},
        {"name": "fixture-excluded", "tags": ["example"]},
        {"name": "fixture-explicit"},
        {"name": "fixture-local", "tags": ["example"], "project_id": "alpha"},
        {"name": "fixture-foreign", "tags": ["example"], "project_id": "beta"},
    ]);
    let configured = json!({
        "name": "fixture-agent",
        "workflows": {
            "rules": ["fixture-explicit", "fixture-excluded"],
            "rule_selectors": {
                "include": ["tag:example"],
                "exclude": ["name:fixture-excluded", "name:fixture-mandatory"],
            },
        },
    });
    let empty = json!({
        "name": "fixture-agent",
        "workflows": {"rules": [], "rule_selectors": {"include": [], "exclude": []}},
    });
    for (agent_type, agent, project_id, expected) in [
        (
            Value::Null,
            Value::Null,
            "alpha",
            json!(["fixture-baseline", "fixture-mandatory"]),
        ),
        (
            json!("fixture-agent"),
            Value::Null,
            "alpha",
            json!(["fixture-mandatory"]),
        ),
        (
            json!("fixture-agent"),
            empty,
            "alpha",
            json!(["fixture-mandatory"]),
        ),
        (
            json!("fixture-agent"),
            configured.clone(),
            "alpha",
            json!([
                "fixture-mandatory",
                "fixture-included",
                "fixture-explicit",
                "fixture-local",
            ]),
        ),
        (
            json!("fixture-agent"),
            configured,
            "beta",
            json!([
                "fixture-mandatory",
                "fixture-included",
                "fixture-explicit",
                "fixture-foreign",
            ]),
        ),
    ] {
        assert_eq!(
            run(&json!({
                "agent_type": agent_type, "agent_definition": agent,
                "project_id": project_id, "rules": rules,
            })),
            expected,
            "agent {agent_type}, project {project_id}"
        );
    }
}

#[test]
fn command_past_wrapper_depth_matches_block_without_exemption() {
    let run = require_handler("command_matching");
    let fixture = matching_fixture();
    let rows = fixture["depth"].as_array().expect("wrapper depth controls");
    assert_eq!(
        rows.len(),
        8,
        "depth 8 and 9 each have subject, match and exemption probes"
    );
    for row in rows {
        assert_eq!(observe_row(run, row), row["expect"], "{}", row["id"]);
    }
}

#[test]
fn fixed_regex_python_parity() {
    let run = require_handler("fixed_regex");
    let fixture = matching_fixture();
    assert_eq!(fixture["python"], "3.14.3");
    let patterns = fixture["fixed_regex"]
        .as_array()
        .expect("fixed regex probes");
    assert_eq!(patterns.len(), 53, "fixed regex and flag inventory");
    for pattern in patterns {
        let id = pattern["id"].as_str().expect("fixed regex ID");
        let probes = pattern["probes"].as_array().expect("fixed regex contrasts");
        assert!(probes.iter().any(|probe| probe["matched"] == true), "{id}");
        assert!(probes.iter().any(|probe| probe["matched"] == false), "{id}");
        for probe in probes {
            assert_eq!(
                run(&json!({"id": id, "subject": probe["subject"]})),
                probe["matched"],
                "{id}: {}",
                probe["subject"]
            );
        }
    }
}

fn exhaust_fallback(pattern: &CompiledPattern, subject: &str) -> Result<bool, PatternRuntimeError> {
    pattern.search_with_injected_fallback_error(
        subject,
        fancy_regex::Error::RuntimeError(fancy_regex::RuntimeError::BacktrackLimitExceeded),
    )
}

#[test]
fn fallback_exhaustion_preserves_block_and_denies_exemption() {
    let run = MATCH_WITH_SEARCH.expect("missing RULE-N2 command matcher search seam");
    let fallback = r"^(?=printf)printf";
    let fallback_miss = r"^(?=echo)echo";
    let command = "printf sample";
    let ordinary = [
        ("positive", json!([fallback]), Value::Null, true, false),
        ("negated", json!([fallback]), Value::Null, false, false),
        (
            "any",
            json!([fallback_miss, "^printf"]),
            Value::Null,
            true,
            false,
        ),
        (
            "exemption",
            json!(["^printf"]),
            json!(fallback),
            false,
            true,
        ),
    ];
    for (operation, patterns, not_pattern, matches, exempted) in ordinary {
        let request = json!({
            "command": command, "operation": operation,
            "patterns": patterns, "not_pattern": not_pattern,
        });
        assert_eq!(
            run(&request, CompiledPattern::search),
            json!({
                "result": {"matched": matches}, "blocks": matches,
                "allows": matches, "exempted": exempted,
            }),
            "{operation} ordinary control"
        );
        assert_eq!(
            run(&request, exhaust_fallback),
            json!({
                "result": {"error": "backtrack_limit"}, "blocks": true,
                "allows": false, "exempted": false,
            }),
            "{operation} exhausted fallback"
        );
    }
}
