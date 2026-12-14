//! The configured cap on the regexes a definition's strings carry: the literal patterns of a
//! condition's `write_paths_match` and regex-mode `assistant_response_matches_any` calls, and
//! of a template's `regex_search` and `regex_replace` filters
//! (`workflows/regex_validation.py:36-103`). Create, import, PUT and the three PATCH routes
//! refuse a longer one as they refuse a regex field's.
//!
//! Python reads each string twice, as a condition and as a template, and a reading that does
//! not parse yields no pattern: prose is stored. Every expected value is the answer of Python's
//! own models, regex walk and routes for the same input, unless its test says Native differs.

use axum::http::Method;
use serde_json::{Value, json};

use super::edits::{edit, row_id, seeded, with_keys};
use super::regexes::over_cap;
use super::steps::SEEDED_CHILD;
use super::{DEFINITIONS, LIVE, QUIET, Refusal, Writes};
use crate::common;

const LIVE_NAME: &str = "synthetic-tpl-ag-live";
const STEPPED: &str = "72000000-0000-4000-8000-000000000007";
const STEPPED_NAME: &str = "synthetic-tpl-ag-stepped";

/// A condition and a template filter, each carrying a regex of nine code points.
const CONDITION: &str = "write_paths_match(event, variables, 'ééééééééé')";
const FILTER: &str = "{{ note | regex_search('ééééééééé') }}";

/// Strings that carry one regex over a cap of eight, with that regex's length.
const REFUSED: [(&str, usize); 9] = [
    (CONDITION, 9),
    (
        "write_paths_match(event, variables, pattern='ééééééééé')",
        9,
    ),
    (
        "assistant_response_matches_any(['ok', 'ééééééééé'], regex=True)",
        9,
    ),
    ("assistant_response_matches_any(('ééééééééé',), true)", 9),
    (FILTER, 9),
    (
        "{{ note | regex_replace(pattern='ééééééééé', replacement='') }}",
        9,
    ),
    // An escaped backslash is one code point of the pattern.
    (r"{{ note | regex_search('\\dééééééééé') }}", 11),
    // Not a condition, but a template.
    (
        "Call write_paths_match first. {{ note | regex_search('ééééééééé') }}",
        9,
    ),
    // Not a template, but a condition.
    (
        "write_paths_match(event, variables, 'ééééééééé') or note == '{{ regex_search('",
        9,
    ),
];

/// Prose that parses neither as a condition nor as a template.
const PROSE: [&str; 2] = [
    "Call write_paths_match(event, variables, 'ééééééééé') first.",
    "Write {{ note | regex_search('ééééééééé' }} to search.",
];

/// Strings that parse and carry no regex over the cap: one at it, or a literal no regex reads.
const WITHIN: [&str; 4] = [
    "write_paths_match(event, variables, 'éééééééé')",
    "{{ note | regex_search('éééééééé') }}",
    "assistant_response_matches_any(['ééééééééé'])",
    "{{ note | replace('ééééééééé', '') }}",
];

/// Workflows whose `note` variable is `text`.
fn noted(text: &str) -> Value {
    json!({
        "rule_selectors": {"include": ["name:synthetic-tpl-*"], "exclude": []},
        "variables": {"note": text},
    })
}

/// A create request for `name` with `changes` over a minimal definition.
fn request(name: &str, changes: &Value) -> Value {
    with_keys(seeded(name), changes)
}

#[tokio::test]
async fn agent_definition_create_refuses_string_regexes_over_the_configured_cap() {
    let Some(writes) = Writes::open().await else {
        return;
    };
    writes.set_regex_cap("8").await;
    let mut cases: Vec<(Value, &str, usize)> = REFUSED
        .iter()
        .map(|(text, length)| {
            let changes = json!({"workflows": noted(text)});
            (changes, "workflows.variables.note", *length)
        })
        .collect();
    let exit = json!({"steps": [{"name": "begin"}], "exit_condition": CONDITION});
    let transitions = json!([{"to": "begin", "when": CONDITION}]);
    let on_enter = json!([{"action": "inject_context", "template": FILTER}]);
    cases.extend([
        (json!({"prompts": {"agent": FILTER}}), "prompts.agent", 9),
        (
            json!({"step_workflow": exit}),
            "step_workflow.exit_condition",
            9,
        ),
        (
            json!({"step_workflow": {"steps": [{"name": "begin", "transitions": transitions}]}}),
            "step_workflow.steps[0].transitions[0].when",
            9,
        ),
        (
            json!({"step_workflow": {"steps": [{"name": "begin", "on_enter": on_enter}]}}),
            "step_workflow.steps[0].on_enter[0].template",
            9,
        ),
    ]);
    let rows: Vec<Refusal> = cases
        .into_iter()
        .enumerate()
        .map(|(index, (changes, field, length))| {
            let name = format!("synthetic-tpl-ag-string-{index}");
            (
                Method::POST,
                DEFINITIONS.to_owned(),
                Some(request(&name, &changes).to_string()),
                None,
                over_cap(&name, field, length, 8),
            )
        })
        .collect();
    let (observed, expected) = writes.refusals(rows).await;
    assert_eq!(observed, expected, "created strings over the cap");
    common::assert_never_dialed(&writes.dialed, QUIET).await;
}

/// Native refuses what Python stores: a real line break inside a quoted pattern, which Python's
/// cap cannot tokenize and both evaluators run with the break joined into a space.
#[tokio::test]
async fn agent_definition_create_refuses_a_broken_line_regex_over_the_configured_cap() {
    let Some(writes) = Writes::open().await else {
        return;
    };
    writes.set_regex_cap("8").await;
    let before = writes.everything().await;
    let name = "synthetic-tpl-ag-broken-line";
    let condition = "write_paths_match(event, variables, 'éééé\néééé')";
    let sent = request(name, &json!({"workflows": noted(condition)}));
    let rows: Vec<Refusal> = vec![(
        Method::POST,
        DEFINITIONS.to_owned(),
        Some(sent.to_string()),
        None,
        over_cap(name, "workflows.variables.note", 9, 8),
    )];
    let (observed, expected) = writes.refusals(rows).await;
    assert_eq!(observed, expected, "a broken-line regex over the cap");
    assert_eq!(writes.everything().await, before);
    common::assert_never_dialed(&writes.dialed, QUIET).await;
}

#[tokio::test]
async fn agent_definition_import_refuses_string_regexes_over_the_configured_cap() {
    let Some(writes) = Writes::open().await else {
        return;
    };
    writes.set_regex_cap("8").await;
    let rows: Vec<Refusal> = [
        ("synthetic-conditioned", "step_workflow.exit_condition"),
        ("synthetic-filtered", "prompts.agent"),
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
    assert_eq!(observed, expected, "imported strings over the cap");
    common::assert_never_dialed(&writes.dialed, QUIET).await;
}

/// Seeds a live row whose stored prompt is [`FILTER`], and a second one whose stored child
/// exits on [`CONDITION`].
async fn seed_stored(writes: &Writes) {
    let body = with_keys(seeded(LIVE_NAME), &json!({"prompts": {"agent": FILTER}}));
    writes.seed_live(LIVE, LIVE_NAME, &body).await;
    writes
        .seed_live(STEPPED, STEPPED_NAME, &seeded(STEPPED_NAME))
        .await;
    writes.seed_child(SEEDED_CHILD, STEPPED).await;
    writes
        .client
        .execute(
            "UPDATE agent_step_workflows SET exit_condition = $1",
            &[&CONDITION],
        )
        .await
        .expect("store a condition in the child");
}

/// The merged definition is checked, so a stored string refuses an unrelated update. A sent step
/// workflow is checked alone, and its path starts at the program.
#[tokio::test]
async fn agent_definition_update_refuses_string_regexes_over_the_configured_cap() {
    let Some(writes) = Writes::open().await else {
        return;
    };
    let plain = row_id(90);
    let plain_name = "synthetic-tpl-ag-plain";
    writes
        .seed_live(&plain, plain_name, &seeded(plain_name))
        .await;
    seed_stored(&writes).await;
    writes.set_regex_cap("8").await;
    let before = writes.everything().await;

    let described = json!({"description": "x"});
    let program = json!({"steps": [{"name": "begin"}], "exit_condition": CONDITION});
    let note = "workflows.variables.note";
    let rows: Vec<Refusal> = [
        (
            plain.as_str(),
            json!({"workflows": noted(CONDITION)}),
            over_cap(plain_name, note, 9, 8),
        ),
        (
            plain.as_str(),
            json!({"workflows": noted(FILTER)}),
            over_cap(plain_name, note, 9, 8),
        ),
        (
            plain.as_str(),
            json!({"step_workflow": program}),
            over_cap(plain_name, "exit_condition", 9, 8),
        ),
        (
            LIVE,
            described.clone(),
            over_cap(LIVE_NAME, "prompts.agent", 9, 8),
        ),
        (
            STEPPED,
            described,
            over_cap(STEPPED_NAME, "step_workflow.exit_condition", 9, 8),
        ),
    ]
    .into_iter()
    .map(|(id, sent, answer)| (Method::PUT, edit(id), Some(sent.to_string()), None, answer))
    .collect();
    let (observed, expected) = writes.refusals(rows).await;
    assert_eq!(observed, expected, "updated strings over the cap");
    assert_eq!(writes.everything().await, before);
    common::assert_never_dialed(&writes.dialed, QUIET).await;
}

/// The PATCH routes answer the cap's refusal with 404, as they do for a regex field.
#[tokio::test]
async fn agent_definition_patches_refuse_string_regexes_over_the_configured_cap() {
    let Some(writes) = Writes::open().await else {
        return;
    };
    let plain = row_id(90);
    let plain_name = "synthetic-tpl-ag-plain";
    writes
        .seed_live(&plain, plain_name, &seeded(plain_name))
        .await;
    seed_stored(&writes).await;
    writes.set_regex_cap("8").await;
    let before = writes.everything().await;

    let mut rows: Vec<Refusal> = Vec::new();
    let mut patch = |id: &str, route: &str, sent: Value, name: &str, field: &str| {
        let (_, refusal) = over_cap(name, field, 9, 8);
        let uri = format!("{}/{route}", edit(id));
        rows.push((
            Method::PATCH,
            uri,
            Some(sent.to_string()),
            None,
            (404, refusal),
        ));
    };
    for text in [CONDITION, FILTER] {
        let sent = json!({"set": {"note": text}});
        patch(
            &plain,
            "variables",
            sent,
            plain_name,
            "workflows.variables.note",
        );
    }
    for (route, sent) in [
        ("rules", json!({"add": ["synthetic-tpl-alpha"]})),
        ("rule-selectors", json!({"add_include": ["tag:synthetic"]})),
        ("variables", json!({"set": {"synthetic_flag": true}})),
    ] {
        patch(LIVE, route, sent.clone(), LIVE_NAME, "prompts.agent");
        patch(
            STEPPED,
            route,
            sent,
            STEPPED_NAME,
            "step_workflow.exit_condition",
        );
    }
    let (observed, expected) = writes.refusals(rows).await;
    assert_eq!(observed, expected, "patched strings over the cap");
    assert_eq!(writes.everything().await, before);
    common::assert_never_dialed(&writes.dialed, QUIET).await;
}

/// Born passing: a string that does not parse holds no regex to cap, and one that parses is
/// refused only for a regex over the cap, so every route stores these.
#[tokio::test]
async fn agent_definition_writes_store_strings_without_regexes_over_the_cap() {
    let Some(writes) = Writes::open().await else {
        return;
    };
    writes.seed_live(LIVE, LIVE_NAME, &seeded(LIVE_NAME)).await;
    writes.set_regex_cap("8").await;

    let import = format!("{DEFINITIONS}/import/synthetic-prose");
    let mut requests = vec![(Method::POST, import, None)];
    for (index, text) in PROSE.into_iter().chain(WITHIN).enumerate() {
        let name = format!("synthetic-tpl-ag-string-{index}");
        let changes = json!({"workflows": noted(text)});
        let variables = format!("{}/variables", edit(LIVE));
        requests.extend([
            (
                Method::POST,
                DEFINITIONS.to_owned(),
                Some(request(&name, &changes).to_string()),
            ),
            (Method::PUT, edit(LIVE), Some(changes.to_string())),
            (
                Method::PATCH,
                variables,
                Some(json!({"set": {"note": text}}).to_string()),
            ),
        ]);
    }
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (method, uri, body) in requests {
        let answer = writes.send(&method, &uri, body.as_deref()).await;
        observed.push((method.clone(), uri.clone(), body.clone(), answer.status));
        expected.push((method, uri, body, 200));
    }
    assert_eq!(observed, expected, "strings without a regex over the cap");
    common::assert_never_dialed(&writes.dialed, QUIET).await;
}
