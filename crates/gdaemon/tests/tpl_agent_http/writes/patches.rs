//! The three PATCH routes of an agent definition (`agents.py:476-615`): `rules`,
//! `rule-selectors` and `variables`. Each one removes, then adds or sets, and writes one field of
//! the stored body's `workflows` under the definition's mutation lock.
//!
//! The first accepted row of each route is its recorded case
//! (`catalog_tpl_http_agents_patch_*_ok.json`). Every other expected value is the answer and
//! row of Python's own route for the same request. Where the refusal text is pydantic's, only
//! the status is pinned.

use axum::http::Method;
use serde_json::{Value, json};

use super::edits::{WIDENED, edit, row_id, seeded, with_keys};
use super::regexes::over_cap;
use super::{ABSENT, LIVE, QUIET, Refusal, Writes, detail, internal};
use crate::common;

const LIVE_NAME: &str = "synthetic-tpl-ag-live";

/// One accepted request of each route.
const REQUESTS: [(&str, &str); 3] = [
    ("rules", r#"{"add": ["synthetic-tpl-alpha"]}"#),
    (
        "rule-selectors",
        r#"{"add_include": ["tag:synthetic"], "add_exclude": ["name:synthetic-tpl-beta"]}"#,
    ),
    ("variables", r#"{"set": {"synthetic_flag": true}}"#),
];

/// The route, the stored `workflows` (the string `"absent"` for none), the sent body, the
/// answer, and the `workflows` stored afterwards. An empty body and unknown keys still write.
const ACCEPTED: &str = r#"[
    ["rules", {"rule_selectors": {"include": ["name:synthetic-tpl-*"], "exclude": []}}, {"add": ["synthetic-tpl-alpha"]},
        {"status": "success", "rules": ["synthetic-tpl-alpha"]},
        {"rules": ["synthetic-tpl-alpha"], "rule_selectors": {"include": ["name:synthetic-tpl-*"], "exclude": []}}],
    ["rules", {"rules": ["a", "b", "c"], "variables": {"x": 1, "y": 2}}, {"remove": ["a", "zz"], "add": ["b", "a", "d", "d"]},
        {"status": "success", "rules": ["b", "c", "a", "d"]},
        {"rules": ["b", "c", "a", "d"], "variables": {"x": 1, "y": 2}}],
    ["rules", {"rules": ["a", "b", "c"], "variables": {"x": 1, "y": 2}}, {},
        {"status": "success", "rules": ["a", "b", "c"]},
        {"rules": ["a", "b", "c"], "variables": {"x": 1, "y": 2}}],
    ["rules", {"rules": ["a", "b", "c"], "variables": {"x": 1, "y": 2}}, {"synthetic_field": 1},
        {"status": "success", "rules": ["a", "b", "c"]},
        {"rules": ["a", "b", "c"], "variables": {"x": 1, "y": 2}}],
    ["rules", "absent", {"add": ["synthetic-tpl-alpha"]},
        {"status": "success", "rules": ["synthetic-tpl-alpha"]},
        {"rules": ["synthetic-tpl-alpha"]}],
    ["rule-selectors", {"rule_selectors": {"include": ["name:synthetic-tpl-*"], "exclude": []}}, {"add_include": ["tag:synthetic"], "add_exclude": ["name:synthetic-tpl-beta"]},
        {"status": "success", "rule_selectors": {"include": ["name:synthetic-tpl-*", "tag:synthetic"], "exclude": ["name:synthetic-tpl-beta"]}},
        {"rules": [], "pipeline": null, "variables": {}, "skill_format": null, "rule_selectors": {"include": ["name:synthetic-tpl-*", "tag:synthetic"], "exclude": ["name:synthetic-tpl-beta"]}, "skill_selectors": null, "variable_selectors": null}],
    ["rule-selectors", {"rule_selectors": {"include": ["a", "b"], "exclude": ["c", "d"]}}, {"remove_include": ["a", "zz"], "add_include": ["b", "a", "e", "e"], "remove_exclude": ["c"], "add_exclude": ["d", "c"]},
        {"status": "success", "rule_selectors": {"include": ["b", "a", "e"], "exclude": ["d", "c"]}},
        {"rules": [], "pipeline": null, "variables": {}, "skill_format": null, "rule_selectors": {"include": ["b", "a", "e"], "exclude": ["d", "c"]}, "skill_selectors": null, "variable_selectors": null}],
    ["rule-selectors", {"rule_selectors": {"include": ["a", "b"], "exclude": ["c", "d"]}}, {},
        {"status": "success", "rule_selectors": {"include": ["a", "b"], "exclude": ["c", "d"]}},
        {"rules": [], "pipeline": null, "variables": {}, "skill_format": null, "rule_selectors": {"include": ["a", "b"], "exclude": ["c", "d"]}, "skill_selectors": null, "variable_selectors": null}],
    ["rule-selectors", {"rule_selectors": {"include": ["a", "b"], "exclude": ["c", "d"]}}, {"synthetic_field": 1},
        {"status": "success", "rule_selectors": {"include": ["a", "b"], "exclude": ["c", "d"]}},
        {"rules": [], "pipeline": null, "variables": {}, "skill_format": null, "rule_selectors": {"include": ["a", "b"], "exclude": ["c", "d"]}, "skill_selectors": null, "variable_selectors": null}],
    ["variables", {"rule_selectors": {"include": ["name:synthetic-tpl-*"], "exclude": []}}, {"set": {"synthetic_flag": true}},
        {"status": "success", "variables": {"synthetic_flag": true}},
        {"variables": {"synthetic_flag": true}, "rule_selectors": {"include": ["name:synthetic-tpl-*"], "exclude": []}}],
    ["variables", {"rules": ["a", "b", "c"], "variables": {"x": 1, "y": 2}}, {"remove": ["x", "zz"], "set": {"y": {"n": null}, "x": 3}},
        {"status": "success", "variables": {"y": {"n": null}, "x": 3}},
        {"rules": ["a", "b", "c"], "variables": {"x": 3, "y": {"n": null}}}],
    ["variables", {"rules": ["a", "b", "c"], "variables": {"x": 1, "y": 2}}, {},
        {"status": "success", "variables": {"x": 1, "y": 2}},
        {"rules": ["a", "b", "c"], "variables": {"x": 1, "y": 2}}],
    ["variables", {"rules": ["a", "b", "c"], "variables": {"x": 1, "y": 2}}, {"synthetic_field": 1},
        {"status": "success", "variables": {"x": 1, "y": 2}},
        {"rules": ["a", "b", "c"], "variables": {"x": 1, "y": 2}}],
    ["variables", "absent", {"set": {"synthetic_flag": true}},
        {"status": "success", "variables": {"synthetic_flag": true}},
        {"variables": {"synthetic_flag": true}}]
]"#;

/// The route, a body its request model (`agents.py:476-494`) refuses, and its `detail`.
const UNPROCESSABLE: &str = r#"[
    ["rules", "{\"add\": \"x\"}", [{"type": "list_type", "loc": ["body", "add"], "msg": "Input should be a valid list", "input": "x"}]],
    ["rules", "{\"remove\": [5]}", [{"type": "string_type", "loc": ["body", "remove", 0], "msg": "Input should be a valid string", "input": 5}]],
    ["rule-selectors", "{\"add_include\": \"x\"}", [{"type": "list_type", "loc": ["body", "add_include"], "msg": "Input should be a valid list", "input": "x"}]],
    ["rule-selectors", "{\"remove_exclude\": [5]}", [{"type": "string_type", "loc": ["body", "remove_exclude", 0], "msg": "Input should be a valid string", "input": 5}]],
    ["variables", "{\"set\": []}", [{"type": "dict_type", "loc": ["body", "set"], "msg": "Input should be a valid dictionary", "input": []}]],
    ["variables", "{\"remove\": [5]}", [{"type": "string_type", "loc": ["body", "remove", 0], "msg": "Input should be a valid string", "input": 5}]]
]"#;

/// A body every route's request model refuses, and its `detail`.
const MALFORMED: &str = r#"[
    ["[]", [{"type": "model_attributes_type", "loc": ["body"], "msg": "Input should be a valid dictionary or object to extract fields from", "input": []}]],
    ["", [{"type": "missing", "loc": ["body"], "msg": "Field required", "input": null}]],
    ["{", [{"type": "json_invalid", "loc": ["body", 1], "msg": "JSON decode error", "input": {}, "ctx": {"error": "Expecting property name enclosed in double quotes"}}]]
]"#;

fn patch(id: &str, route: &str, sent: &str, answer: (u16, Value)) -> Refusal {
    let uri = format!("{}/{route}", edit(id));
    (Method::PATCH, uri, Some(sent.to_owned()), None, answer)
}

/// [`seeded`] for `name` with `workflows` in place of its own; `"absent"` stores none.
fn working(name: &str, workflows: &Value) -> Value {
    let mut body = seeded(name);
    body.as_object_mut()
        .expect("an object body")
        .remove("workflows");
    if workflows != "absent" {
        body["workflows"] = workflows.clone();
    }
    body
}

#[tokio::test]
async fn agent_definition_patches_edit_the_stored_workflows() {
    let Some(writes) = Writes::open().await else {
        return;
    };
    let rows: Vec<(String, Value, Value, Value, Value)> =
        serde_json::from_str(ACCEPTED).expect("the accepted rows");
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (index, (route, workflows, sent, answer, stored)) in rows.into_iter().enumerate() {
        let (id, name) = (row_id(index), format!("synthetic-tpl-ag-patch-{index}"));
        // A stored key the definition model does not declare and the child are both kept.
        let beside = json!({"synthetic_stored": 1});
        let body = with_keys(working(&name, &workflows), &beside);
        writes.seed_live(&id, &name, &body).await;
        let child_id = format!("73000000-0000-4000-8000-{index:012}");
        writes.seed_child(&child_id, &id).await;
        let children = writes.children(&id).await;
        let before = (writes.revision().await, writes.steps_revision().await);

        let uri = format!("{}/{route}", edit(&id));
        let sent = sent.to_string();
        let (status, seen) = writes.send(&Method::PATCH, &uri, Some(&sent)).await.json();
        let after = (writes.revision().await, writes.steps_revision().await);
        let row = writes.row(&id).await;
        observed.push((
            format!("{route} {sent}"),
            status,
            // As text: the answer keeps Python's key order.
            seen.to_string(),
            serde_json::from_str::<Value>(&row.body).expect("stored JSON"),
            row.touched,
            writes.children(&id).await == children,
            (after.0 - before.0, after.1 - before.1),
        ));
        expected.push((
            format!("{route} {sent}"),
            200,
            answer.to_string(),
            with_keys(body, &json!({"workflows": stored})),
            true,
            true,
            (1, 0),
        ));
    }
    assert_eq!(observed, expected, "accepted patches");
    common::assert_never_dialed(&writes.dialed, QUIET).await;
}

/// Python answers every `ValueError` of these routes with 404, the cap and the network refusal
/// included (`agents.py:496-615`).
#[tokio::test]
async fn agent_definition_patch_refusals_answer_as_python() {
    let Some(writes) = Writes::open().await else {
        return;
    };
    let over = "é".repeat(9);
    let patterned = json!({"workflows": {
        "rule_selectors": {"include": ["name:synthetic-tpl-*"], "exclude": []},
        "variables": {"pattern": over},
    }});
    let backend = "73000000-0000-4000-8000-0000000000b1";
    let capped = "73000000-0000-4000-8000-0000000000b2";
    for (id, name, beside) in [
        (LIVE, LIVE_NAME, json!({})),
        (
            WIDENED,
            "synthetic-tpl-ag-widened",
            json!({"network": "trusted"}),
        ),
        (
            backend,
            "synthetic-tpl-ag-backend",
            json!({"terminal_backend": "x"}),
        ),
        (capped, "synthetic-tpl-ag-capped", patterned),
    ] {
        let body = with_keys(seeded(name), &beside);
        writes.seed_live(id, name, &body).await;
    }
    writes.set_regex_cap("8").await;
    let before = writes.everything().await;

    let field = "workflows.variables.pattern";
    let (_, refusal) = over_cap("synthetic-tpl-ag-capped", field, 9, 8);
    let mut rows = Vec::new();
    for (route, sent) in REQUESTS {
        for id in [ABSENT, "not-a-uuid"] {
            let missing = format!("Agent definition {id} not found");
            rows.push(patch(id, route, sent, detail(404, &missing)));
        }
        let widened = detail(404, "network is sync-owned");
        rows.push(patch(WIDENED, route, sent, widened));
        let unselectable = "terminal_backend is not accepted: terminal backends are not \
                            selectable; remove it from the agent definition";
        rows.push(patch(backend, route, sent, detail(404, unselectable)));
        rows.push(patch(capped, route, sent, (404, refusal.clone())));
    }
    let sent = json!({"set": {"pattern": over}}).to_string();
    let (_, refusal) = over_cap(LIVE_NAME, field, 9, 8);
    rows.push(patch(LIVE, "variables", &sent, (404, refusal)));
    let (observed, expected) = writes.refusals(rows).await;
    assert_eq!(observed, expected, "patch refusals");
    assert_eq!(
        writes.everything().await,
        before,
        "a refused patch writes nothing"
    );
    common::assert_never_dialed(&writes.dialed, QUIET).await;
}

/// Stored `workflows` that are not the mapping the route edits. `rule-selectors` validates them
/// first, and the other two read them as they are.
#[tokio::test]
async fn agent_definition_patches_refuse_malformed_stored_workflows() {
    let Some(writes) = Writes::open().await else {
        return;
    };
    let parts = json!({"rules": null, "rule_selectors": null, "variables": null});
    let stored = [json!("absent"), Value::Null, json!([]), parts];
    for (index, workflows) in stored.iter().enumerate() {
        let (id, name) = (row_id(index), format!("synthetic-tpl-ag-broken-{index}"));
        let body = working(&name, workflows);
        writes.seed_live(&id, &name, &body).await;
    }
    let before = writes.everything().await;

    let [(rules, add), (selectors, include), (variables, set)] = REQUESTS;
    let mut rows = Vec::new();
    for (route, sent) in [(rules, add), (variables, set)] {
        rows.push(patch(&row_id(1), route, sent, internal()));
        rows.push(patch(&row_id(2), route, sent, internal()));
        let null_part = detail(400, "'NoneType' object is not iterable");
        rows.push(patch(&row_id(3), route, sent, null_part));
    }
    let (observed, expected) = writes.refusals(rows).await;
    assert_eq!(observed, expected, "malformed workflows");

    let mut observed = Vec::new();
    for index in 0..stored.len() {
        let uri = format!("{}/{selectors}", edit(&row_id(index)));
        let answer = writes.send(&Method::PATCH, &uri, Some(include)).await;
        observed.push(answer.status);
    }
    assert_eq!(observed, [404; 4], "invalid workflows");
    assert_eq!(
        writes.everything().await,
        before,
        "a refused patch writes nothing"
    );
    common::assert_never_dialed(&writes.dialed, QUIET).await;
}

#[tokio::test]
async fn agent_definition_patches_refuse_bodies_at_the_request_model() {
    let Some(writes) = Writes::open().await else {
        return;
    };
    writes.seed_live(LIVE, LIVE_NAME, &seeded(LIVE_NAME)).await;
    let before = writes.everything().await;
    let typed: Vec<(String, String, Value)> =
        serde_json::from_str(UNPROCESSABLE).expect("the unprocessable rows");
    let malformed: Vec<(String, Value)> =
        serde_json::from_str(MALFORMED).expect("the malformed rows");
    let mut rows = Vec::new();
    for (route, sent, errors) in &typed {
        let answer = (422, json!({"detail": errors}));
        rows.push(patch(LIVE, route, sent, answer));
    }
    for (route, _) in REQUESTS {
        for (sent, errors) in &malformed {
            let answer = (422, json!({"detail": errors}));
            rows.push(patch(LIVE, route, sent, answer));
        }
    }
    let (observed, expected) = writes.refusals(rows).await;
    assert_eq!(observed, expected, "unprocessable patches");
    assert_eq!(writes.everything().await, before);
    common::assert_never_dialed(&writes.dialed, QUIET).await;
}
