//! The configured cap on a definition's regexes. Create and import check the whole dumped body,
//! its step workflow included, before any other refusal of the write
//! (`storage/definitions/agents.py:654-655`), and a longer regex answers 400. The cap is
//! `workflow.definition_regex_max_length`, 2048 when unset (`config/tasks.py:504-508`), and
//! counts code points. Only a definition that holds a regex reads it
//! (`storage/definition_validation.py:19-21`).
//!
//! These cases hold the regex fields: the keys `iter_definition_regexes` names
//! (`workflows/regex_validation.py:21-39`). Every refusal text is
//! `validate_definition_regexes`'s own output for the dumped body.

use axum::http::Method;
use serde_json::{Value, json};

use super::{DEFINITIONS, QUIET, Refusal, TAKEN, Writes, definition, detail, post, seeded_body};
use crate::common;

const CAPPED: &str = "synthetic-tpl-ag-capped";

impl Writes {
    /// Stores the cap's configuration row as raw JSON text.
    pub(super) async fn set_regex_cap(&self, value: &str) {
        self.client
            .execute(
                "INSERT INTO config_store (key, value)
                 VALUES ('workflow.definition_regex_max_length', $1)
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
                &[&value],
            )
            .await
            .expect("store the regex cap");
    }
}

/// A create request for `name` whose workflow variables are `variables`.
fn request(name: &str, variables: Value) -> Value {
    json!({
        "name": name,
        "prompts": {"agent": "Synthetic agent prompt."},
        "workflows": {
            "rule_selectors": {"include": ["tag:default"]},
            "variables": variables,
        },
    })
}

/// [`request`] for [`CAPPED`] with `step_workflow` beside its variables.
fn stepped(variables: Value, step_workflow: Value) -> Value {
    let mut request = request(CAPPED, variables);
    request["step_workflow"] = step_workflow;
    request
}

/// Python's refusal of a regex of `length` code points in `field`.
pub(super) fn over_cap(name: &str, field: &str, length: usize, cap: usize) -> (u16, Value) {
    detail(
        400,
        &format!(
            "Definition '{name}' field '{field}': regex length {length} exceeds \
             configured cap {cap}"
        ),
    )
}

fn create(request: &Value, answer: (u16, Value)) -> Refusal {
    let (method, uri, body) = post(DEFINITIONS.to_owned(), &request.to_string());
    (method, uri, body, None, answer)
}

#[tokio::test]
async fn agent_definition_create_refuses_regexes_over_the_configured_cap() {
    let Some(writes) = Writes::open().await else {
        return;
    };
    writes
        .seed(
            TAKEN,
            "synthetic-tpl-ag-taken",
            &seeded_body("synthetic-tpl-ag-taken"),
            r#"["synthetic"]"#,
            false,
        )
        .await;
    writes.set_regex_cap("8").await;
    let (at_cap, over) = ("é".repeat(8), "é".repeat(9));

    // Accepted: a regex at the cap, and long text under keys that name no regex.
    let accepted = request(
        "synthetic-tpl-ag-at-cap",
        json!({"pattern": at_cap, "patterns": over, "pattern_note": over}),
    );
    let answer = writes
        .send(&Method::POST, DEFINITIONS, Some(&accepted.to_string()))
        .await;
    let (status, body) = answer.json();
    assert_eq!(status, 200, "a regex at the cap: {body}");
    definition(&body);

    let steps = json!([{"name": "begin"}]);
    let rows = vec![
        create(
            &request(CAPPED, json!({"pattern": over})),
            over_cap(CAPPED, "workflows.variables.pattern", 9, 8),
        ),
        create(
            &request(CAPPED, json!({"nested": {"regex": over}})),
            over_cap(CAPPED, "workflows.variables.nested.regex", 9, 8),
        ),
        create(
            &request(CAPPED, json!({"my_regex": ["ok", over]})),
            over_cap(CAPPED, "workflows.variables.my_regex[1]", 9, 8),
        ),
        create(
            &stepped(
                json!({}),
                json!({"steps": steps, "variables": {"line_regex": over}}),
            ),
            over_cap(CAPPED, "step_workflow.variables.line_regex", 9, 8),
        ),
        create(
            &stepped(
                json!({}),
                json!({"steps": [{"name": "begin", "on_enter": [{"command_pattern": over}]}]}),
            ),
            over_cap(
                CAPPED,
                "step_workflow.steps[0].on_enter[0].command_pattern",
                9,
                8,
            ),
        ),
        // The first field in body order is the one named.
        create(
            &stepped(
                json!({"pattern": over}),
                json!({"steps": steps, "variables": {"pattern": over}}),
            ),
            over_cap(CAPPED, "workflows.variables.pattern", 9, 8),
        ),
        // The cap answers ahead of the name conflict.
        create(
            &request("synthetic-tpl-ag-taken", json!({"pattern": over})),
            over_cap(
                "synthetic-tpl-ag-taken",
                "workflows.variables.pattern",
                9,
                8,
            ),
        ),
    ];
    let (observed, expected) = writes.refusals(rows).await;
    assert_eq!(observed, expected, "regexes over the configured cap");
    common::assert_never_dialed(&writes.dialed, QUIET).await;
}

#[tokio::test]
async fn agent_definition_create_caps_regexes_at_the_default_length() {
    let Some(writes) = Writes::open().await else {
        return;
    };
    let at_default = request(
        "synthetic-tpl-ag-at-default",
        json!({"pattern": "x".repeat(2048)}),
    );
    let answer = writes
        .send(&Method::POST, DEFINITIONS, Some(&at_default.to_string()))
        .await;
    assert_eq!(answer.status, 200, "a regex at the default cap");

    let rows = vec![create(
        &request(CAPPED, json!({"pattern": "x".repeat(2049)})),
        over_cap(CAPPED, "workflows.variables.pattern", 2049, 2048),
    )];
    let (observed, expected) = writes.refusals(rows).await;
    assert_eq!(observed, expected, "a regex over the default cap");
    common::assert_never_dialed(&writes.dialed, QUIET).await;
}

/// A stored cap that is not a positive integer is a `ValueError`, 400; one that is not JSON is
/// a `ConfigRepositoryError`, 500 (`storage/config_repository.py:78-83`). The texts differ from
/// Python's as the rule publisher's do (D18), so only the status is pinned.
#[tokio::test]
async fn agent_definition_create_reads_the_cap_only_for_regexes() {
    let Some(writes) = Writes::open().await else {
        return;
    };
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (index, (cap, refused)) in [("0", 400), ("\"abc\"", 400), ("[", 500)]
        .into_iter()
        .enumerate()
    {
        writes.set_regex_cap(cap).await;
        let plain = request(&format!("synthetic-tpl-ag-plain-{index}"), json!({}));
        let answer = writes
            .send(&Method::POST, DEFINITIONS, Some(&plain.to_string()))
            .await;
        assert_eq!(answer.status, 200, "cap {cap}: a create without a regex");

        let before = writes.revision().await;
        let capped = request(&format!("{CAPPED}-{index}"), json!({"pattern": "x"}));
        let answer = writes
            .send(&Method::POST, DEFINITIONS, Some(&capped.to_string()))
            .await;
        observed.push((cap, answer.status, writes.revision().await));
        expected.push((cap, refused, before));
    }
    assert_eq!(observed, expected, "a create with a regex");
    common::assert_never_dialed(&writes.dialed, QUIET).await;
}

#[tokio::test]
async fn agent_definition_import_refuses_regexes_over_the_configured_cap() {
    let Some(writes) = Writes::open().await else {
        return;
    };
    writes.set_regex_cap("8").await;
    let rows: Vec<Refusal> = [
        ("synthetic-patterned", "workflows.variables.pattern"),
        (
            "synthetic-patterned-steps",
            "step_workflow.variables.pattern",
        ),
    ]
    .into_iter()
    .map(|(name, field)| {
        (
            Method::POST,
            format!("{DEFINITIONS}/import/{name}"),
            None,
            None,
            over_cap(name, field, 9, 8),
        )
    })
    .collect();
    let (observed, expected) = writes.refusals(rows).await;
    assert_eq!(observed, expected, "imported regexes over the cap");
    common::assert_never_dialed(&writes.dialed, QUIET).await;
}
