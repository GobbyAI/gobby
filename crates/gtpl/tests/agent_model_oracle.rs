//! Native agent body validation against answers recorded from Python's AgentDefinitionBody.
//!
//! `fixtures/agent_model_oracle.json` holds each synthetic input with Python's complete
//! `model_dump(mode="json")` or its ordered `(location, message)` errors. The recorder is named
//! in the TPL evidence for this commit; never edit an answer by hand.

use gobby_templates::agent_model::{
    AgentDefinitionBody, FileCheckError, InputMode, ValidationIssue, check_yaml,
};
use serde_json::{Value, json};

const ORACLE: &str = include_str!("fixtures/agent_model_oracle.json");

fn issues(value: &Value) -> Vec<ValidationIssue> {
    value
        .as_array()
        .expect("recorded error list")
        .iter()
        .map(|item| ValidationIssue {
            location: item[0]
                .as_array()
                .expect("recorded location")
                .iter()
                .map(|part| part.as_str().expect("location part").to_owned())
                .collect(),
            message: item[1].as_str().expect("recorded message").to_owned(),
        })
        .collect()
}

#[test]
fn native_body_matches_every_recorded_python_answer() {
    let oracle: Value = serde_json::from_str(ORACLE).expect("parse recorded oracle");
    let cases = oracle["cases"].as_array().expect("recorded cases");
    assert!(cases.len() > 100, "the oracle covers the model");
    let mut mismatches = Vec::new();
    for case in cases {
        let label = case["label"].as_str().expect("case label");
        let mode = match case["mode"].as_str() {
            Some("forbid") => InputMode::RejectExtras,
            Some("ignore") => InputMode::IgnoreExtras,
            other => panic!("{label}: unknown mode {other:?}"),
        };
        let actual = AgentDefinitionBody::validate(case["input"].clone(), mode);
        let expect = &case["expect"];
        match (actual, expect.get("ok"), expect.get("err")) {
            (Ok(body), Some(dump), None) => {
                // Byte comparison also pins key order, which Map equality ignores.
                let native = serde_json::to_string(body.normalized()).expect("encode native");
                let python = serde_json::to_string(dump).expect("encode recorded");
                if native != python {
                    mismatches.push(format!("{label}:\n native {native}\n python {python}"));
                }
            }
            (Err(native), None, Some(recorded)) => {
                let python = issues(recorded);
                if native != python {
                    mismatches.push(format!("{label}:\n native {native:?}\n python {python:?}"));
                }
            }
            (Ok(_), None, Some(recorded)) => {
                mismatches.push(format!(
                    "{label}: native accepted, python refused {recorded}"
                ));
            }
            (Err(native), Some(_), None) => {
                mismatches.push(format!(
                    "{label}: native refused {native:?}, python accepted"
                ));
            }
            _ => panic!("{label}: malformed recorded answer"),
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

fn consensus_body(pattern: &str) -> Value {
    json!({
        "name": "synthetic-seat",
        "prompts": {"agent": "Synthetic instructions"},
        "workflows": {"rule_selectors": {}},
        "step_workflow": {"steps": [{
            "name": "synthetic_stage",
            "on_mcp_before": [{"action": "advance_seat", "protocol": {
                "consensus_pattern": pattern,
                "consensus_step": "review",
                "withdrawal_step": "stamp",
                "consensus_event": "GO",
                "withdrawal_event": "STOP",
            }}],
        }]},
    })
}

fn consensus_issue(pattern: &str) -> ValidationIssue {
    let mut issues =
        AgentDefinitionBody::validate(consensus_body(pattern), InputMode::IgnoreExtras)
            .expect_err("pattern is refused");
    assert_eq!(issues.len(), 1, "{issues:?}");
    issues.remove(0)
}

/// D18 known-bad row (coordinator ruling, Dec 2): Python reports `re.error`'s text after the
/// prefix; native reports fancy-regex's. The location and prefix match.
#[test]
fn invalid_consensus_pattern_keeps_the_python_location_and_prefix() {
    let issue = consensus_issue("(a");
    assert_eq!(
        issue.location,
        ["step_workflow", "steps", "0", "on_mcp_before"]
    );
    assert!(
        issue
            .message
            .starts_with("Value error, Invalid consensus_pattern: "),
        "{}",
        issue.message
    );
}

/// D18 known-bad row (coordinator ruling, Dec 2): Python's `re` accepts the end-of-string
/// anchor `\Z`; fancy-regex 0.11 refuses it.
#[test]
fn python_only_end_anchor_is_refused_natively() {
    let pattern = r"(a)(b)\Z";
    let issue = consensus_issue(pattern);
    assert!(
        issue
            .message
            .starts_with("Value error, Invalid consensus_pattern: "),
        "{}",
        issue.message
    );
}

#[test]
fn every_bundled_agent_definition_validates_natively() {
    let mut checked = 0;
    for (key, bytes) in gobby_assets::BUNDLED.under("workflows/agents") {
        if !key.ends_with(".yaml") {
            continue;
        }
        let text = std::str::from_utf8(bytes).expect("bundled YAML is UTF-8");
        if let Err(error) = check_yaml(text) {
            panic!("{key}: {error:?}");
        }
        checked += 1;
    }
    assert!(checked > 0, "the bundle carries agent definitions");
}

#[test]
fn yaml_reader_refuses_duplicate_keys_and_unsafe_tags() {
    for text in [
        "name: a\nname: b\nworkflows: {rule_selectors: {}}\n",
        "name: a\nworkflows: {rule_selectors: {}, rule_selectors: {}}\n",
        "name: !synthetic_tag a\nworkflows: {rule_selectors: {}}\n",
        "name: a\nworkflows: !synthetic_tag {rule_selectors: {}}\n",
        "name: a\nworkflows: {rule_selectors: {}}\n1: x\n",
    ] {
        assert!(
            matches!(check_yaml(text), Err(FileCheckError::Decode(_))),
            "{text:?}"
        );
    }
}

#[test]
fn yaml_reader_applies_merge_keys_with_explicit_precedence() {
    let body = check_yaml(
        "shared: &shared\n  agent: Merged\n  persona: Merged persona\n\
         name: synthetic-seat\nprompts:\n  <<: *shared\n  agent: Explicit\n\
         workflows: {rule_selectors: {}}\n",
    )
    .expect("merged body is valid");
    assert_eq!(body.normalized()["prompts"]["agent"], "Explicit");
    assert_eq!(body.normalized()["prompts"]["persona"], "Merged persona");
}

/// Approved fail-closed difference (coordinator gobby#22918): pydantic's integer domain is
/// unbounded, and a JSON body holds integers up to `u64::MAX`. Python accepts the recorded
/// input; native refuses it with pydantic's own integer message.
#[test]
fn positive_integer_beyond_u64_is_refused_natively() {
    let oracle: Value = serde_json::from_str(ORACLE).expect("parse recorded oracle");
    let differences = oracle["differences"]
        .as_array()
        .expect("recorded differences");
    let case = differences
        .iter()
        .find(|case| case["label"] == "idle_ttl_beyond_u64")
        .expect("recorded row");
    assert!(case["expect"].get("ok").is_some(), "python accepts it");
    assert_eq!(
        AgentDefinitionBody::validate(case["input"].clone(), InputMode::IgnoreExtras)
            .expect_err("native refuses it"),
        [ValidationIssue {
            location: vec!["idle_ttl_seconds".to_owned()],
            message: "Input should be a valid integer".to_owned(),
        }]
    );
}

#[test]
fn debug_output_never_shows_the_api_token() {
    let token = "synthetic-token-value";
    let body = AgentDefinitionBody::validate(
        json!({
            "name": "synthetic-seat",
            "prompts": {"agent": "Synthetic instructions"},
            "workflows": {"rule_selectors": {}},
            "api_token": token,
        }),
        InputMode::IgnoreExtras,
    )
    .expect("valid body");
    assert_eq!(body.normalized()["api_token"], token);
    for formatted in [format!("{body:?}"), format!("{body:#?}")] {
        assert!(!formatted.contains(token), "{formatted}");
        assert!(formatted.contains("synthetic-seat"), "{formatted}");
    }
}

/// D18 known-bad row (map-v2.md:2780): files are read as YAML 1.2, so PyYAML 1.1's `yes` is a
/// string natively and a strict boolean field refuses it where Python accepts it.
#[test]
fn yaml_one_one_boolean_words_are_strings_natively() {
    let issues = match check_yaml(
        "name: synthetic-seat\nprompts: {agent: A}\nworkflows: {rule_selectors: {}}\n\
         persistent_workspace: yes\n",
    ) {
        Err(FileCheckError::Invalid(issues)) => issues,
        other => panic!("expected a validation refusal, got {other:?}"),
    };
    assert_eq!(
        issues,
        [ValidationIssue {
            location: vec!["persistent_workspace".to_owned()],
            message: "Input should be a valid boolean".to_owned(),
        }]
    );
}
