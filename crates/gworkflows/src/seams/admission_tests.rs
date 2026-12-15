//! The stored-definition admission model, on synthetic definitions and rule rows.

use gobby_tasks::admission::{AdmissionPolicy, Declaration, PolicyError};
use serde_json::{Value, json};

use super::admission::DefinitionAdmission;

/// A synthetic author definition naming `rules` and including rules by `include` selectors
/// only, so that nothing is selected by the default include-all selector.
fn agent(rules: &[&str], include: &[&str]) -> Value {
    json!({
        "name": "synthetic-author",
        "prompts": {"agent": "Synthetic admission fixture."},
        "workflows": {"rules": rules, "rule_selectors": {"include": include}},
    })
}

/// An agent selecting `rules` by name.
fn selecting(rules: &[&str]) -> Value {
    agent(rules, &[])
}

/// One effective rule row, as the append reads it.
fn row(name: &str, enabled: bool, priority: i32, tags: Value, definition: Value) -> Value {
    json!({
        "id": format!("id-{name}"),
        "project_id": null,
        "name": name,
        "source": "custom",
        "enabled": enabled,
        "priority": priority,
        "tags": tags,
        "definition": definition,
    })
}

/// A valid closure rule body; `implementation` declares authorship when present.
fn closure(event: &str, implementation: Option<&str>) -> Value {
    let mut body = json!({
        "event": event,
        "effects": [{"type": "block", "reason": "synthetic reason"}],
    });
    if let Some(kind) = implementation {
        body["attestation_authorship"] =
            json!({"implementation_kind": kind, "maker_kinds": [kind, "synthetic-maker"]});
    }
    body
}

/// A rule body the stored model refuses.
fn malformed(event: &str) -> Value {
    json!({"event": event, "effects": "not-a-list"})
}

fn declaration(rule: &str, kind: &str) -> Declaration {
    Declaration {
        rule: rule.to_owned(),
        implementation_kind: kind.to_owned(),
        maker_kinds: vec![kind.to_owned(), "synthetic-maker".to_owned()],
    }
}

#[test]
fn capabilities_come_from_the_validated_definition() {
    let mut body = selecting(&[]);
    body["capabilities"] = json!(["synthetic-grant-b", "synthetic-grant-a"]);
    body["synthetic_extra"] = json!(true);
    assert_eq!(
        DefinitionAdmission.definition_capabilities(&body),
        Some(vec![
            "synthetic-grant-b".to_owned(),
            "synthetic-grant-a".to_owned()
        ])
    );
}

#[test]
fn an_invalid_definition_has_no_capabilities() {
    assert_eq!(
        DefinitionAdmission.definition_capabilities(&json!({"name": 7})),
        None
    );
}

#[test]
fn an_invalid_author_definition_cannot_be_evaluated() {
    assert_eq!(
        DefinitionAdmission.authorship(&json!({"name": 7}), &[]),
        Err(PolicyError("author definition is invalid".to_owned()))
    );
}

#[test]
fn a_waiving_definition_reads_no_rule() {
    let mut body = selecting(&["synthetic-broken"]);
    body["capabilities"] = json!(["waive_review_gates"]);
    let rules = [row(
        "synthetic-broken",
        true,
        1,
        Value::Null,
        malformed("task_close"),
    )];
    assert_eq!(
        DefinitionAdmission.authorship(&body, &rules),
        Ok((true, Vec::new()))
    );
}

#[test]
fn only_selected_enabled_closure_rules_are_parsed_and_declared_in_order() {
    let body = selecting(&[
        "synthetic-first",
        "synthetic-second",
        "synthetic-plain",
        "synthetic-off",
        "synthetic-hook",
    ]);
    let rules = [
        row(
            "synthetic-first",
            true,
            1,
            Value::Null,
            closure("task_land", Some("synthetic-kind-b")),
        ),
        row(
            "synthetic-second",
            true,
            2,
            Value::Null,
            closure("task_close", Some("synthetic-kind-a")),
        ),
        row(
            "synthetic-plain",
            true,
            3,
            Value::Null,
            closure("task_close", None),
        ),
        row(
            "synthetic-off",
            false,
            4,
            Value::Null,
            malformed("task_close"),
        ),
        row(
            "synthetic-hook",
            true,
            5,
            Value::Null,
            malformed("before_tool"),
        ),
        row(
            "synthetic-unselected",
            true,
            6,
            Value::Null,
            malformed("task_close"),
        ),
    ];
    assert_eq!(
        DefinitionAdmission.authorship(&body, &rules),
        Ok((
            false,
            vec![
                declaration("synthetic-first", "synthetic-kind-b"),
                declaration("synthetic-second", "synthetic-kind-a"),
            ]
        ))
    );
}

#[test]
fn a_malformed_selected_closure_rule_cannot_be_evaluated() {
    let body = selecting(&["synthetic-broken"]);
    let rules = [row(
        "synthetic-broken",
        true,
        1,
        Value::Null,
        malformed("task_close"),
    )];
    assert_eq!(
        DefinitionAdmission.authorship(&body, &rules),
        Err(PolicyError(
            "synthetic-broken rule body is invalid".to_owned()
        ))
    );
}

#[test]
fn a_rule_is_selected_by_the_tags_its_row_stores() {
    let body = agent(&[], &["tag:synthetic-tag"]);
    let rules = [row(
        "synthetic-tagged",
        true,
        1,
        json!(["synthetic-tag"]),
        closure("task_close", Some("synthetic-kind")),
    )];
    assert_eq!(
        DefinitionAdmission.authorship(&body, &rules),
        Ok((
            false,
            vec![declaration("synthetic-tagged", "synthetic-kind")]
        ))
    );
}
