//! The stored-definition admission model, on synthetic definitions and rule rows.

use gobby_tasks::admission::{AdmissionPolicy, Declaration, Evidence, PolicyError};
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

/// An author granted `writes` that declares `kinds`.
fn writer(writes: &[&str], kinds: Value) -> Value {
    let mut body = selecting(&["synthetic-shape"]);
    body["task_attestation_writes"] = json!(writes);
    body["task_attestation_kinds"] = kinds;
    body["task_attestation_scope"] = json!({"own_claim_only": true});
    body
}

/// A declared kind accepting `results`.
fn declared(results: &[&str]) -> Value {
    json!({"allowed_results": results, "guidance": "Synthetic guidance."})
}

#[test]
fn a_writer_grant_is_required_for_the_kind() {
    let body = writer(&["synthetic-other"], json!({}));
    assert_eq!(
        DefinitionAdmission.evidence_grant(&body, "synthetic-kind", "synthetic-pass"),
        Err("definition has no writer grant for this attestation kind".to_owned())
    );
}

#[test]
fn an_undeclared_kind_needs_a_wildcard_grant_and_no_declared_kinds() {
    let named = writer(&["synthetic-kind"], json!({}));
    let declaring = writer(
        &["*"],
        json!({"synthetic-other": declared(&["synthetic-pass"])}),
    );
    for body in [named, declaring] {
        assert_eq!(
            DefinitionAdmission.evidence_grant(&body, "synthetic-kind", "synthetic-pass"),
            Err("attestation kind is not declared by this definition".to_owned())
        );
    }
    let open = writer(&["*"], json!({}));
    let scope = DefinitionAdmission
        .evidence_grant(&open, "synthetic-kind", "synthetic-pass")
        .expect("a wildcard writer records an undeclared kind");
    assert_eq!(scope["own_claim_only"], true);
}

#[test]
fn a_declared_kind_refuses_a_result_it_does_not_allow() {
    let body = writer(
        &["synthetic-kind"],
        json!({"synthetic-kind": declared(&["synthetic-pass", "synthetic-fail"])}),
    );
    assert_eq!(
        DefinitionAdmission.evidence_grant(&body, "synthetic-kind", "synthetic-maybe"),
        Err(
            "Invalid result 'synthetic-maybe' for synthetic-kind; allowed results: \
             synthetic-pass, synthetic-fail. Synthetic guidance."
                .to_owned()
        )
    );
    assert!(
        DefinitionAdmission
            .evidence_grant(&body, "synthetic-kind", "synthetic-fail")
            .is_ok()
    );
}

/// A selected closure rule declaring `shape`.
fn shaped(shape: Value) -> [Value; 1] {
    let mut body = closure("task_close", None);
    body["attestation_shape"] = shape;
    [row("synthetic-shape", true, 1, Value::Null, body)]
}

fn evidence<'a>(result: &'a str, reference: Option<(&'a str, &'a str)>) -> Evidence<'a> {
    Evidence {
        kind: "synthetic-kind",
        result,
        reference,
    }
}

#[test]
fn a_selected_shape_refuses_a_result_it_can_never_accept() {
    let body = writer(&["*"], json!({}));
    let rules = shaped(json!({"kinds": ["synthetic-kind"], "result": "synthetic-pass"}));
    let task = json!({"category": "code"});
    assert_eq!(
        DefinitionAdmission.shape_refusal(&body, &rules, &task, &evidence("synthetic-fail", None)),
        Some(
            "Selected closure rules can never accept this synthetic-kind attestation: \
             task_close rule synthetic-shape needs result 'synthetic-pass', got result \
             'synthetic-fail'. Accepted shape: result 'synthetic-pass'."
                .to_owned()
        )
    );
    assert_eq!(
        DefinitionAdmission.shape_refusal(&body, &rules, &task, &evidence("synthetic-pass", None)),
        None
    );
}

#[test]
fn a_result_the_definition_declares_stays_recordable() {
    let body = writer(
        &["synthetic-kind"],
        json!({"synthetic-kind": declared(&["synthetic-pass", "synthetic-fail"])}),
    );
    let rules = shaped(json!({"kinds": ["synthetic-kind"], "result": "synthetic-pass"}));
    assert_eq!(
        DefinitionAdmission.shape_refusal(
            &body,
            &rules,
            &json!({}),
            &evidence("synthetic-fail", None)
        ),
        None
    );
}

#[test]
fn a_selected_shape_checks_the_reference_scheme_and_full_value() {
    let body = writer(&["*"], json!({}));
    let rules = shaped(json!({
        "kinds": ["synthetic-kind"],
        "reference": {"scheme": "synthetic-scheme", "value_pattern": "[0-9a-f]{4}"},
    }));
    let task = json!({});
    let refusal = |problem: &str| {
        Some(format!(
            "Selected closure rules can never accept this synthetic-kind attestation: \
             task_close rule synthetic-shape {problem}. Accepted shape: reference \
             {{scheme 'synthetic-scheme', value matching '[0-9a-f]{{4}}'}}."
        ))
    };
    let check = |reference| {
        DefinitionAdmission.shape_refusal(&body, &rules, &task, &evidence("any", reference))
    };
    assert_eq!(check(None), refusal("needs a reference, got no reference"));
    assert_eq!(
        check(Some(("synthetic-other", "abcd"))),
        refusal(
            "needs reference scheme 'synthetic-scheme', got reference scheme 'synthetic-other'"
        )
    );
    assert_eq!(
        check(Some(("synthetic-scheme", "abcde"))),
        refusal("needs a reference value matching '[0-9a-f]{4}', got reference value 'abcde'")
    );
    assert_eq!(check(Some(("synthetic-scheme", "abcd"))), None);
}

#[test]
fn a_shape_applies_only_where_its_task_condition_holds() {
    let body = writer(&["*"], json!({}));
    let shape = |applies_when: &str| {
        shaped(json!({
            "kinds": ["synthetic-kind"],
            "result": "synthetic-pass",
            "applies_when": applies_when,
        }))
    };
    let task = json!({"category": "synthetic-docs", "labels": ["synthetic-label"]});
    let fail = evidence("synthetic-fail", None);
    let refuses = |rules: &[Value]| {
        DefinitionAdmission
            .shape_refusal(&body, rules, &task, &fail)
            .is_some()
    };
    assert!(refuses(&shape("task['category'] == 'synthetic-docs'")));
    assert!(refuses(&shape("len(task['labels']) == 1")));
    assert!(!refuses(&shape("task['category'] == 'synthetic-code'")));
    // A condition that cannot be evaluated skips the shape; the closure gate decides later.
    assert!(!refuses(&shape("task['missing'] == 1")));
}

#[test]
fn an_unselected_or_malformed_rule_has_no_shape() {
    let body = writer(&["*"], json!({}));
    let fail = evidence("synthetic-fail", None);
    let mut unselected = shaped(json!({"kinds": ["synthetic-kind"], "result": "synthetic-pass"}));
    unselected[0]["name"] = json!("synthetic-unselected");
    let broken = [row(
        "synthetic-shape",
        true,
        1,
        Value::Null,
        malformed("task_close"),
    )];
    for rules in [&unselected, &broken] {
        assert_eq!(
            DefinitionAdmission.shape_refusal(&body, rules, &json!({}), &fail),
            None
        );
    }
}
#[test]
fn claim_handoff_matches_only_the_selected_enabled_rule_and_its_task_scope() {
    let selected = selecting(&["fixture-stage", "fixture-disabled"]);
    let stage = json!({
        "event": "task_attestation",
        "when": "task['category'] == 'code'",
        "claim_handoff": {
            "kind": "fixture-inspected",
            "result": "fixture-accepted",
            "recipient_agent": "fixture-next-stage"
        }
    });
    let rules = [
        row("fixture-stage", true, 10, json!([]), stage.clone()),
        row("fixture-disabled", false, 20, json!([]), stage.clone()),
        row("fixture-unselected", true, 30, json!([]), stage),
    ];
    let decision = |category, result| {
        DefinitionAdmission.claim_handoff(
            &selected,
            &rules,
            &json!({"category": category}),
            &Evidence {
                kind: "fixture-inspected",
                result,
                reference: None,
            },
        )
    };
    assert_eq!(
        decision("code", "fixture-accepted").unwrap().as_deref(),
        Some("fixture-next-stage")
    );
    assert_eq!(decision("docs", "fixture-accepted").unwrap(), None);
    assert_eq!(decision("code", "fixture-refused").unwrap(), None);
}

#[test]
fn claim_handoff_refuses_ambiguous_or_invalid_selected_stages() {
    let selected = selecting(&["fixture-first", "fixture-second"]);
    let rule = |when: &str| {
        json!({
            "event": "task_attestation",
            "when": when,
            "claim_handoff": {
                "kind": "fixture-inspected",
                "result": "fixture-accepted",
                "recipient_agent": "fixture-recipient"
            }
        })
    };
    let decision = |rules: &[Value]| {
        DefinitionAdmission.claim_handoff(
            &selected,
            rules,
            &json!({"category": "code"}),
            &Evidence {
                kind: "fixture-inspected",
                result: "fixture-accepted",
                reference: None,
            },
        )
    };
    let first = row(
        "fixture-first",
        true,
        1,
        json!([]),
        rule("task['category'] == 'code'"),
    );
    let second = row(
        "fixture-second",
        true,
        2,
        json!([]),
        rule("task['category'] == 'code'"),
    );
    assert!(decision(&[first, second]).is_err());
    let invalid = row("fixture-first", true, 1, json!([]), rule("task["));
    assert!(decision(&[invalid]).is_err());
}
