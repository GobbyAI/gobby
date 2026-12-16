//! `PUT /api/agents/definitions/{id}` (`agents.py:350-440`): the sent fields replace the stored
//! body's, under the definition's mutation lock (`storage/definitions/agents.py:412-475`).
//!
//! The first case is the recorded `catalog_tpl_http_agents_update_ok.json`. Every other expected
//! value is the answer and row of Python's own route and `AgentDefinitionManager` for the same
//! request. Where the refusal text is pydantic's, only the status is pinned.

use std::time::Duration;

use axum::http::Method;
use serde_json::{Value, json};

use super::regexes::over_cap;
use super::steps::{EXIT, SEEDED_CHILD, STEP_REQUEST, STEPS_TEXT};
use super::{
    ABSENT, Answer, DEFINITIONS, LIVE, QUIET, Refusal, SEEDED_AT, Stored, TWIN_LIVE, WIDENED_GONE,
    Writes, definition, detail, internal, seeded_body, settled, stored_body,
};
use crate::common;

const LIVE_NAME: &str = "synthetic-tpl-ag-live";
const TWIN_NAME: &str = "synthetic-tpl-ag-twin";
pub(super) const WIDENED: &str = "72000000-0000-4000-8000-000000000005";
const PATTERNED: &str = "72000000-0000-4000-8000-000000000006";
const STEPPED: &str = "72000000-0000-4000-8000-000000000007";

/// The recorded `update_ok` body text, under [`LIVE_NAME`].
const UPDATED_JSON: &str = r#"{"name": "synthetic-tpl-ag-live", "enabled": true, "prompts": {"agent": "Synthetic agent prompt."}, "workflows": {"rule_selectors": {"exclude": [], "include": ["name:synthetic-tpl-*"]}}, "description": "Synthetic updated."}"#;

/// Keys stored beside the seeded body, the row's tags, the sent fields, the body keys they
/// change, and the columns they change. Stored keys the definition model does not declare are
/// dropped. `gobby` is the sync marker: a request cannot add it, and a row keeps it first. The
/// last four are born passing: an empty `provider` or `checkout_mode`, and an empty stored
/// `surfaces`, are written as the value each stands for.
const ACCEPTED: &str = r#"[
    [{}, ["synthetic"], {"description": null}, {"description": null}, {"description": null}],
    [{}, ["synthetic"],
        {"name": "synthetic-tpl-ag-renamed", "description": "Synthetic edited.", "version": "1.2.3", "sources": ["synthetic"], "surfaces": ["spawn"], "prompts": {"agent": "Synthetic edited prompt."}, "provider": "synthetic-provider", "model": "synthetic-model", "reasoning_effort": " High ", "reasoning_required": "yes", "fallback_agent": "synthetic-fallback", "fallbacks": [{"provider": "synthetic-provider", "model": "synthetic-other"}], "checkout_mode": "inherit", "base_branch": "synthetic-base", "timeout": "5", "prewarm_pre_commit_store": "off", "workflows": {"rule_selectors": {"include": ["tag:synthetic"]}}, "enabled": "off", "blocked_tools": ["synthetic_tool"], "blocked_mcp_tools": ["synthetic:tool"], "implementation_domains": [], "task_categories": [], "tags": ["edited"]},
        {"name": "synthetic-tpl-ag-renamed", "description": "Synthetic edited.", "version": "1.2.3", "sources": ["synthetic"], "surfaces": ["spawn"], "prompts": {"agent": "Synthetic edited prompt."}, "provider": "synthetic-provider", "model": "synthetic-model", "reasoning_effort": "high", "reasoning_required": true, "fallback_agent": "synthetic-fallback", "fallbacks": [{"provider": "synthetic-provider", "model": "synthetic-other"}], "checkout_mode": "inherit", "base_branch": "synthetic-base", "timeout": 5.0, "prewarm_pre_commit_store": false, "workflows": {"rule_selectors": {"include": ["tag:synthetic"]}}, "enabled": false, "blocked_tools": ["synthetic_tool"], "blocked_mcp_tools": ["synthetic:tool"], "implementation_domains": [], "task_categories": []},
        {"name": "synthetic-tpl-ag-renamed", "description": "Synthetic edited.", "enabled": false, "enabled_pinned": true, "tags": ["edited"]}],
    [{"synthetic_stored": 1, "terminal_backend": "x", "skills": {}}, ["synthetic"], {"version": "1"}, {"version": "1"}, {}],
    [{}, ["synthetic"], {"tags": ["a", "gobby"]}, {}, {"tags": ["a"]}],
    [{}, ["synthetic", "gobby"], {"tags": ["a", "gobby"]}, {}, {"tags": ["gobby", "a"]}],
    [{}, ["synthetic"], {"tags": []}, {}, {"tags": []}],
    [{}, ["synthetic", "gobby"], {"tags": []}, {}, {"tags": ["gobby"]}],
    [{}, ["synthetic"], {"tags": null}, {}, {"tags": null}],
    [{}, ["synthetic", "gobby"], {"tags": null}, {}, {"tags": ["gobby"]}],
    [{}, ["synthetic"], {"enabled": false}, {"enabled": false}, {"enabled": false, "enabled_pinned": true}],
    [{}, ["synthetic"], {"checkout_mode": null}, {"checkout_mode": null}, {}],
    [{}, ["synthetic"], {"surfaces": null}, {"surfaces": null}, {}],
    [{}, ["synthetic"], {"reasoning_effort": null}, {"reasoning_effort": null}, {}],
    [{}, ["synthetic"], {"reasoning_required": null}, {"reasoning_required": null}, {}],
    [{}, ["synthetic"], {"sources": null}, {"sources": null}, {}],
    [{}, ["synthetic"], {"model": null}, {"model": null}, {}],
    [{}, ["synthetic"], {"version": null}, {"version": null}, {}],
    [{}, ["synthetic"], {"fallback_agent": null}, {"fallback_agent": null}, {}],
    [{}, ["synthetic"], {"provider": ""}, {"provider": "inherit"}, {}],
    [{}, ["synthetic"], {"checkout_mode": ""}, {"checkout_mode": "inherit"}, {}],
    [{"provider": ""}, ["synthetic"], {"version": "1"}, {"version": "1", "provider": "inherit"}, {}],
    [{"surfaces": ""}, ["synthetic"], {"version": "1"}, {"version": "1", "surfaces": ["spawn"]}, {}]
]"#;

/// Bodies the merged definition's validation refuses with 400.
const INVALID: &str = r#"[
    {"name": null},
    {"prompts": null},
    {"provider": null},
    {"workflows": null},
    {"blocked_tools": null},
    {"blocked_mcp_tools": null},
    {"fallbacks": null},
    {"timeout": null},
    {"base_branch": null},
    {"prewarm_pre_commit_store": null},
    {"implementation_domains": null},
    {"task_categories": null},
    {"step_workflow": {}},
    {"workflows": {"rule_selectors": 5}}
]"#;

/// A body the request model (`agent_definition_requests.py:89-129`) refuses, and its `detail`.
const UNPROCESSABLE: &str = r#"[
    ["{\"synthetic_field\": 1}", [{"type": "extra_forbidden", "loc": ["body", "synthetic_field"], "msg": "Extra inputs are not permitted", "input": 1}]],
    ["{\"project_id\": \"x\"}", [{"type": "extra_forbidden", "loc": ["body", "project_id"], "msg": "Extra inputs are not permitted", "input": "x"}]],
    ["{\"name\": 5}", [{"type": "string_type", "loc": ["body", "name"], "msg": "Input should be a valid string", "input": 5}]],
    ["{\"tags\": \"x\"}", [{"type": "list_type", "loc": ["body", "tags"], "msg": "Input should be a valid list", "input": "x"}]],
    ["{\"enabled\": \"maybe\"}", [{"type": "bool_parsing", "loc": ["body", "enabled"], "msg": "Input should be a valid boolean, unable to interpret input", "input": "maybe"}]],
    ["{\"prompts\": {\"agent\": \"  \"}}", [{"type": "value_error", "loc": ["body", "prompts", "agent"], "msg": "Value error, prompt blocks must be non-empty strings", "input": "  ", "ctx": {"error": {}}}]],
    ["{\"steps\": []}", [{"type": "value_error", "loc": ["body"], "msg": "Value error, Use step_workflow.steps instead of top-level steps", "input": {"steps": []}, "ctx": {"error": {}}}]],
    ["{\"role\": \"x\"}", [{"type": "value_error", "loc": ["body"], "msg": "Value error, Legacy prompt fields are no longer accepted: role. Use prompts.persona for interactive guidance and prompts.agent for spawned-run instructions.", "input": {"role": "x"}, "ctx": {"error": {}}}]],
    ["[]", [{"type": "model_attributes_type", "loc": ["body"], "msg": "Input should be a valid dictionary or object to extract fields from", "input": []}]],
    ["", [{"type": "missing", "loc": ["body"], "msg": "Field required", "input": null}]],
    ["{", [{"type": "json_invalid", "loc": ["body", 1], "msg": "JSON decode error", "input": {}, "ctx": {"error": "Expecting property name enclosed in double quotes"}}]]
]"#;

pub(super) fn edit(id: &str) -> String {
    format!("{DEFINITIONS}/{id}")
}

/// The id of a table's row `index`.
pub(super) fn row_id(index: usize) -> String {
    format!("74000000-0000-4000-8000-{index:012}")
}

/// `target` with the keys of `changes` set.
pub(super) fn with_keys(mut target: Value, changes: &Value) -> Value {
    for (key, value) in changes.as_object().expect("an object of changes") {
        target[key.as_str()] = value.clone();
    }
    target
}

/// [`seeded_body`] for `name`, parsed.
pub(super) fn seeded(name: &str) -> Value {
    serde_json::from_str(&seeded_body(name)).expect("the seeded body")
}

/// The answer's columns and parsed body; null for each one the answer lacks.
fn answered(answer: &Value) -> Value {
    let found = &answer["definition"];
    let body = found["definition_json"]
        .as_str()
        .and_then(|text| serde_json::from_str::<Value>(text).ok());
    json!({
        "name": found["name"],
        "description": found["description"],
        "enabled": found["enabled"],
        "enabled_pinned": found["enabled_pinned"],
        "tags": found["tags"],
        "definition_json": body,
    })
}

impl Writes {
    /// Seeds a live row tagged `synthetic`.
    pub(super) async fn seed_live(&self, id: &str, name: &str, body: &Value) {
        self.seed(id, name, &body.to_string(), r#"["synthetic"]"#, false)
            .await;
    }

    /// The stored columns and body [`answered`] reads from an answer.
    async fn kept(&self, id: &str) -> Value {
        let text: String = self
            .client
            .query_one(
                "SELECT jsonb_build_object('name', name, 'description', description,
                            'enabled', enabled, 'enabled_pinned', enabled_pinned, 'tags', tags,
                            'definition_json', definition_json)::text
                   FROM agent_definitions WHERE id = $1::text::uuid",
                &[&id],
            )
            .await
            .expect("read the stored columns")
            .get(0);
        serde_json::from_str(&text).expect("stored columns are JSON")
    }

    /// Every stored definition and child, and both revisions.
    pub(super) async fn everything(&self) -> (String, i64, i64) {
        let rows = self
            .client
            .query_one(
                "SELECT jsonb_build_array(
                     (SELECT jsonb_agg(to_jsonb(a) ORDER BY a.id) FROM agent_definitions a),
                     (SELECT jsonb_agg(to_jsonb(s) ORDER BY s.id) FROM agent_step_workflows s)
                 )::text",
                &[],
            )
            .await
            .expect("read every stored row")
            .get(0);
        (rows, self.revision().await, self.steps_revision().await)
    }

    /// Returns once a connection in this fixture waits for the advisory key.
    async fn lock_waiter(&self, key: &str) {
        let mut poll = tokio::time::interval(Duration::from_millis(20));
        loop {
            poll.tick().await;
            let waiting: bool = self
                .client
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_locks
                      WHERE locktype = 'advisory' AND NOT granted AND objsubid = 1
                        AND ((classid::bigint << 32) | objid::bigint) = hashtext($1)::bigint
                        AND database = (SELECT oid FROM pg_database
                                         WHERE datname = current_database()))",
                    &[&key],
                )
                .await
                .expect("read pg_locks")
                .get(0);
            if waiting {
                return;
            }
        }
    }
}

#[tokio::test]
async fn agent_definition_update_replaces_the_sent_fields() {
    let Some(writes) = Writes::open().await else {
        return;
    };
    writes.seed_live(LIVE, LIVE_NAME, &seeded(LIVE_NAME)).await;
    let before = writes.revision().await;

    // The recorded update_ok case.
    let answer = writes
        .send(
            &Method::PUT,
            &edit(LIVE),
            Some(r#"{"description": "Synthetic updated."}"#),
        )
        .await;
    assert_eq!(answer.status, 200, "update: {:?}", answer.json());
    assert_eq!(answer.content_type.as_deref(), Some("application/json"));
    let (_, body) = answer.json();
    let updated = definition(&body);
    assert_eq!(updated["id"], LIVE);
    assert_eq!(updated["created_at"], SEEDED_AT);
    assert_ne!(
        updated["updated_at"], SEEDED_AT,
        "an update touches the row"
    );
    assert_eq!(
        settled(updated),
        json!({
            "project_id": null,
            "name": LIVE_NAME,
            "description": "Synthetic updated.",
            "enabled": true,
            "enabled_pinned": false,
            "definition_json": UPDATED_JSON,
            "source": "installed",
            "tags": ["synthetic"],
            "deleted_at": null,
            "step_workflow_id": null,
        })
    );
    assert_eq!(
        writes.row(LIVE).await,
        Stored {
            project_id: None,
            name: LIVE_NAME.to_owned(),
            source: "installed".to_owned(),
            tags: Some(json!(["synthetic"])),
            enabled: true,
            enabled_pinned: false,
            body: UPDATED_JSON.to_owned(),
            deleted: false,
            deleted_at_is_updated_at: false,
            touched: true,
        },
        "the stored row Python reads"
    );
    assert_eq!(writes.revision().await, before + 1);

    // The row's own name is no conflict, and an update that changes nothing still writes.
    let same = json!({"name": LIVE_NAME}).to_string();
    let answer = writes.send(&Method::PUT, &edit(LIVE), Some(&same)).await;
    assert_eq!(answer.status, 200, "the same name: {:?}", answer.json());
    assert_eq!(writes.row(LIVE).await.body, UPDATED_JSON);
    assert_eq!(writes.revision().await, before + 2);
    common::assert_never_dialed(&writes.dialed, QUIET).await;
}

#[tokio::test]
async fn agent_definition_update_stores_what_python_stores() {
    let Some(writes) = Writes::open().await else {
        return;
    };
    let rows: Vec<(Value, Value, Value, Value, Value)> =
        serde_json::from_str(ACCEPTED).expect("the accepted rows");
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (index, (beside, tags, sent, changed, columns)) in rows.into_iter().enumerate() {
        let (id, name) = (row_id(index), format!("synthetic-tpl-ag-edit-{index}"));
        let body = with_keys(seeded(&name), &beside).to_string();
        writes
            .seed(&id, &name, &body, &tags.to_string(), false)
            .await;
        let before = writes.revision().await;
        let sent = sent.to_string();
        let answer = writes.send(&Method::PUT, &edit(&id), Some(&sent)).await;
        let (status, seen) = answer.json();
        observed.push((
            sent.clone(),
            status,
            answered(&seen),
            writes.kept(&id).await,
            writes.revision().await - before,
        ));
        let row = json!({
            "name": name,
            "description": "Synthetic seeded row.",
            "enabled": true,
            "enabled_pinned": false,
            "tags": tags,
            "definition_json": with_keys(seeded(&name), &changed),
        });
        let row = with_keys(row, &columns);
        expected.push((sent, 200, row.clone(), row, 1));
    }
    assert_eq!(observed, expected, "accepted updates");
    common::assert_never_dialed(&writes.dialed, QUIET).await;
}

/// The child's program as the answer reads it back: key order aside, its three columns.
fn read_back(steps: &Value, exit: &Value) -> Value {
    json!({"variables": {}, "exit_condition": exit, "steps": steps})
}

/// A changed program is written to the child row as it was sent and touches `agents` a second
/// time; the same program leaves the child alone (`storage/definitions/agents.py:811-847`).
#[tokio::test]
async fn agent_definition_update_writes_the_step_workflow_child() {
    let Some(writes) = Writes::open().await else {
        return;
    };
    let program: Value = serde_json::from_str(STEP_REQUEST).expect("the step program");
    let stored: Value = serde_json::from_str(STEPS_TEXT).expect("the stored steps");
    let same = json!({"steps": stored, "exit_condition": EXIT});
    let only = json!([{"name": "only"}]);
    let kept = read_back(&stored, &json!(EXIT));
    let added = read_back(&program["steps"], &json!(EXIT));
    // Whether a child is stored, the sent fields, the child afterwards and whether it keeps its
    // id, and the advances of `agents` and `agent_step_workflows`.
    let rows = [
        (
            false,
            json!({"step_workflow": program}),
            Some((added, false)),
            (2, 1),
        ),
        (
            true,
            json!({"step_workflow": {"steps": only}}),
            Some((read_back(&only, &Value::Null), true)),
            (2, 1),
        ),
        (
            true,
            json!({"step_workflow": same}),
            Some((kept.clone(), true)),
            (1, 0),
        ),
        (true, json!({"step_workflow": null}), None, (2, 1)),
        (false, json!({"step_workflow": null}), None, (1, 0)),
        (true, json!({"version": "1"}), Some((kept, true)), (1, 0)),
    ];
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (index, (seeded_child, sent, child, advances)) in rows.into_iter().enumerate() {
        let (id, name) = (row_id(index), format!("synthetic-tpl-ag-stepped-{index}"));
        writes.seed_live(&id, &name, &seeded(&name)).await;
        let child_id = format!("73000000-0000-4000-8000-{index:012}");
        if seeded_child {
            writes.seed_child(&child_id, &id).await;
        }
        let before = (writes.revision().await, writes.steps_revision().await);
        let label = format!("child {seeded_child}: {sent}");
        let answer = writes
            .send(&Method::PUT, &edit(&id), Some(&sent.to_string()))
            .await;
        let (status, seen) = answer.json();
        let after = (writes.revision().await, writes.steps_revision().await);
        let children = writes.children(&id).await;
        let parsed = |text: &str| serde_json::from_str::<Value>(text).expect("child JSON");
        let programs: Vec<(Value, bool)> = children
            .iter()
            .map(|child| {
                let program = json!({
                    "variables": parsed(&child.variables),
                    "exit_condition": child.exit_condition,
                    "steps": parsed(&child.steps),
                });
                (program, child.id == child_id)
            })
            .collect();
        observed.push((
            label.clone(),
            status,
            answered(&seen)["definition_json"]["step_workflow"].clone(),
            seen["definition"]["step_workflow_id"] == json!(children.first().map(|row| &row.id)),
            programs,
            parsed(&writes.row(&id).await.body)["step_workflow"].clone(),
            (after.0 - before.0, after.1 - before.1),
        ));
        expected.push((
            label,
            200,
            child
                .as_ref()
                .map_or(Value::Null, |(program, _)| program.clone()),
            true,
            child.into_iter().collect(),
            Value::Null,
            advances,
        ));
    }
    assert_eq!(observed, expected, "step workflow updates");
    common::assert_never_dialed(&writes.dialed, QUIET).await;
}

fn put(id: &str, sent: &Value, answer: (u16, Value)) -> Refusal {
    (Method::PUT, edit(id), Some(sent.to_string()), None, answer)
}

/// A live row, a second one to collide with, and one whose network is wider than a request may
/// store.
async fn seed_refused(writes: &Writes) {
    writes.seed_live(LIVE, LIVE_NAME, &seeded(LIVE_NAME)).await;
    writes
        .seed_live(TWIN_LIVE, TWIN_NAME, &seeded(TWIN_NAME))
        .await;
    let name = "synthetic-tpl-ag-widened";
    let widened = with_keys(seeded(name), &json!({"network": "trusted"}));
    writes.seed_live(WIDENED, name, &widened).await;
}

#[tokio::test]
async fn agent_definition_update_refusals_answer_as_python() {
    let Some(writes) = Writes::open().await else {
        return;
    };
    seed_refused(&writes).await;
    let before = writes.everything().await;
    let program: Value = serde_json::from_str(STEP_REQUEST).expect("the step program");
    let described = json!({"description": "x"});
    let missing = |id: &str| detail(404, &format!("Agent definition {id} not found"));
    let rows = vec![
        // An empty update is refused before the row is looked up.
        put(LIVE, &json!({}), detail(400, "No fields to update")),
        put(ABSENT, &json!({}), detail(400, "No fields to update")),
        // The recorded update_missing case.
        put(ABSENT, &described, missing(ABSENT)),
        put("not-a-uuid", &described, missing("not-a-uuid")),
        // Python's name conflict and a null `enabled` fall outside the route's 400 tuple.
        put(LIVE, &json!({"name": TWIN_NAME}), internal()),
        put(
            LIVE,
            &json!({"name": TWIN_NAME, "step_workflow": program}),
            internal(),
        ),
        put(LIVE, &json!({"enabled": null}), internal()),
        put(WIDENED, &described, detail(400, "network is sync-owned")),
        put(
            WIDENED,
            &json!({"step_workflow": program}),
            detail(400, "network is sync-owned"),
        ),
    ];
    let (observed, expected) = writes.refusals(rows).await;
    assert_eq!(observed, expected, "update refusals");
    assert_eq!(
        writes.everything().await,
        before,
        "a refused update writes nothing"
    );
    common::assert_never_dialed(&writes.dialed, QUIET).await;
}

/// `_refuse_locked_network` (`agents.py:83-90`) selects the body uncast, so the pool's loader
/// (`postgres_pool.py:694-707`) decodes a stored JSON string before `decode_json_object` parses
/// it: a widened `network` inside the string refuses the write. A hydrated read parses once and
/// takes the body as empty, so the update sends every field that validation needs.
#[tokio::test]
async fn a_widened_network_in_a_string_body_refuses_the_locked_writes() {
    let Some(writes) = Writes::open().await else {
        return;
    };
    let (live, gone) = ("synthetic-tpl-ag-widened", "synthetic-tpl-ag-gone");
    for (id, name, deleted) in [(WIDENED, live, false), (WIDENED_GONE, gone, true)] {
        let widened = with_keys(seeded(name), &json!({"network": "trusted"}));
        let stored = Value::String(widened.to_string()).to_string();
        writes.seed(id, name, &stored, "[]", deleted).await;
    }
    let before = writes.everything().await;
    let program: Value = serde_json::from_str(STEP_REQUEST).expect("the step program");
    let created = seeded(live);
    let stepped = with_keys(created.clone(), &json!({"step_workflow": program}));
    let refused = |status| detail(status, "network is sync-owned");
    let rows = vec![
        (
            Method::POST,
            DEFINITIONS.to_owned(),
            Some(created.to_string()),
            None,
            refused(400),
        ),
        put(WIDENED, &stepped, refused(400)),
        (
            Method::POST,
            format!("{DEFINITIONS}/{WIDENED_GONE}/restore"),
            None,
            Some(WIDENED_GONE),
            refused(404),
        ),
    ];
    let (observed, expected) = writes.refusals(rows).await;
    assert_eq!(observed, expected, "refusals of a widened string body");
    assert_eq!(
        writes.everything().await,
        before,
        "a refused write changes nothing"
    );
    common::assert_never_dialed(&writes.dialed, QUIET).await;
}

/// `serde_json` refuses a body nested past its recursion limit, which Python reads. A write to a
/// row whose body cannot be read is refused: as in Python for the live rows, whose `network` is
/// widened, and stricter than Python for the deleted row, whose `network` is not.
#[tokio::test]
async fn an_unreadable_stored_body_refuses_the_locked_writes() {
    let Some(writes) = Writes::open().await else {
        return;
    };
    let deep = (0..200).fold(Value::Null, |inner, _| json!([inner]));
    let unreadable = |name: &str, network: &str| {
        let keys = json!({"network": network, "synthetic": deep});
        with_keys(seeded(name), &keys).to_string()
    };
    let (stepped, quoted) = ("synthetic-tpl-ag-widened", "synthetic-tpl-ag-quoted");
    let (plain, gone) = ("synthetic-tpl-ag-plain", "synthetic-tpl-ag-gone");
    let in_string = Value::String(unreadable(quoted, "trusted")).to_string();
    for (id, name, stored, deleted) in [
        (WIDENED, stepped, unreadable(stepped, "trusted"), false),
        (PATTERNED, quoted, in_string, false),
        (STEPPED, plain, unreadable(plain, "trusted"), false),
        (WIDENED_GONE, gone, unreadable(gone, "none"), true),
    ] {
        writes.seed(id, name, &stored, "[]", deleted).await;
    }
    let before = writes.everything().await;
    let program: Value = serde_json::from_str(STEP_REQUEST).expect("the step program");
    let with_steps = |name| with_keys(seeded(name), &json!({"step_workflow": program}));
    let refused = |status| detail(status, "network is sync-owned");
    let rows = vec![
        (
            Method::POST,
            DEFINITIONS.to_owned(),
            Some(seeded(stepped).to_string()),
            None,
            refused(400),
        ),
        put(WIDENED, &with_steps(stepped), refused(400)),
        put(PATTERNED, &with_steps(quoted), refused(400)),
        put(STEPPED, &seeded(plain), refused(400)),
        (
            Method::POST,
            format!("{DEFINITIONS}/{WIDENED_GONE}/restore"),
            None,
            Some(WIDENED_GONE),
            refused(404),
        ),
    ];
    let (observed, expected) = writes.refusals(rows).await;
    assert_eq!(observed, expected, "refusals of an unreadable body");
    assert_eq!(
        writes.everything().await,
        before,
        "a refused write changes nothing"
    );

    // Born passing: a plain update reads a string body as empty, as Python's `_write_update`
    // does, and accepts it whatever the string holds.
    let sent = seeded(quoted).to_string();
    let answer = writes
        .send(&Method::PUT, &edit(PATTERNED), Some(&sent))
        .await;
    assert_eq!(answer.status, 200, "a plain update of a string body");
    assert_eq!(writes.row(PATTERNED).await.body, stored_body(quoted));
    common::assert_never_dialed(&writes.dialed, QUIET).await;
}

#[tokio::test]
async fn agent_definition_update_validates_the_merged_definition() {
    let Some(writes) = Writes::open().await else {
        return;
    };
    writes.seed_live(LIVE, LIVE_NAME, &seeded(LIVE_NAME)).await;
    let before = writes.everything().await;
    let rows: Vec<Value> = serde_json::from_str(INVALID).expect("the invalid rows");
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for sent in rows {
        let sent = sent.to_string();
        let answer = writes.send(&Method::PUT, &edit(LIVE), Some(&sent)).await;
        observed.push((sent.clone(), answer.status));
        expected.push((sent, 400));
    }
    assert_eq!(observed, expected, "invalid updates");
    assert_eq!(
        writes.everything().await,
        before,
        "an invalid update writes nothing"
    );
    common::assert_never_dialed(&writes.dialed, QUIET).await;
}

/// The request model answers before the row is looked up, so an absent id answers the same.
#[tokio::test]
async fn agent_definition_update_refuses_bodies_at_the_request_model() {
    let Some(writes) = Writes::open().await else {
        return;
    };
    writes.seed_live(LIVE, LIVE_NAME, &seeded(LIVE_NAME)).await;
    let before = writes.everything().await;
    let bodies: Vec<(String, Value)> =
        serde_json::from_str(UNPROCESSABLE).expect("the unprocessable rows");
    let mut rows: Vec<Refusal> = Vec::new();
    for (body, errors) in bodies {
        for id in [LIVE, ABSENT] {
            let answer = (422, json!({"detail": errors}));
            rows.push((Method::PUT, edit(id), Some(body.clone()), None, answer));
        }
    }
    let (observed, expected) = writes.refusals(rows).await;
    assert_eq!(observed, expected, "unprocessable updates");
    assert_eq!(writes.everything().await, before);
    common::assert_never_dialed(&writes.dialed, QUIET).await;
}

/// The cap covers the merged body, the stored child included. A sent step workflow is checked
/// first, alone and under the stored name.
#[tokio::test]
async fn agent_definition_update_refuses_regexes_over_the_configured_cap() {
    let Some(writes) = Writes::open().await else {
        return;
    };
    seed_refused(&writes).await;
    let over = "é".repeat(9);
    let workflows = json!({
        "rule_selectors": {"include": ["name:synthetic-tpl-*"], "exclude": []},
        "variables": {"pattern": over},
    });
    let patterned = "synthetic-tpl-ag-patterned";
    let body = with_keys(seeded(patterned), &json!({"workflows": workflows}));
    writes.seed_live(PATTERNED, patterned, &body).await;
    let stepped = "synthetic-tpl-ag-stepped";
    writes.seed_live(STEPPED, stepped, &seeded(stepped)).await;
    writes.seed_child(SEEDED_CHILD, STEPPED).await;
    let variables = json!({"pattern": over}).to_string();
    writes
        .client
        .execute(
            "UPDATE agent_step_workflows SET variables_json = $1::text::jsonb",
            &[&variables],
        )
        .await
        .expect("store a regex in the child");
    writes.set_regex_cap("8").await;
    let before = writes.everything().await;

    let renamed = "synthetic-tpl-ag-renamed";
    let described = json!({"description": "x"});
    let program: Value = serde_json::from_str(STEP_REQUEST).expect("the step program");
    let regexed = with_keys(program.clone(), &json!({"variables": {"pattern": over}}));
    let field = "workflows.variables.pattern";
    let rows = vec![
        put(
            LIVE,
            &json!({"workflows": workflows}),
            over_cap(LIVE_NAME, field, 9, 8),
        ),
        put(
            LIVE,
            &json!({"workflows": workflows, "name": renamed}),
            over_cap(renamed, field, 9, 8),
        ),
        put(PATTERNED, &described, over_cap(patterned, field, 9, 8)),
        put(
            LIVE,
            &json!({"step_workflow": regexed, "name": renamed}),
            over_cap(LIVE_NAME, "variables.pattern", 9, 8),
        ),
        put(
            STEPPED,
            &described,
            over_cap(stepped, "step_workflow.variables.pattern", 9, 8),
        ),
        // The cap answers ahead of the network refusal.
        put(
            WIDENED,
            &json!({"workflows": workflows}),
            over_cap("synthetic-tpl-ag-widened", field, 9, 8),
        ),
        // Born passing: with steps sent, the network refusal comes before the merged body's cap.
        put(
            WIDENED,
            &json!({"step_workflow": program, "workflows": workflows}),
            detail(400, "network is sync-owned"),
        ),
    ];
    let (observed, expected) = writes.refusals(rows).await;
    assert_eq!(observed, expected, "updated regexes over the cap");
    assert_eq!(writes.everything().await, before);
    common::assert_never_dialed(&writes.dialed, QUIET).await;
}

/// PUT and the three PATCH routes read the row under the definition's mutation lock, so a write
/// that held the lock first is kept (`storage/hub/postgres_pool.py:919-920`).
#[tokio::test]
async fn agent_definition_edits_wait_for_the_mutation_lock() {
    let Some(writes) = Writes::open().await else {
        return;
    };
    let requests = [
        (Method::PUT, "", r#"{"description": "Synthetic updated."}"#),
        (
            Method::PATCH,
            "/rules",
            r#"{"add": ["synthetic-tpl-alpha"]}"#,
        ),
        (
            Method::PATCH,
            "/rule-selectors",
            r#"{"add_include": ["tag:synthetic"]}"#,
        ),
        (
            Method::PATCH,
            "/variables",
            r#"{"set": {"synthetic_flag": true}}"#,
        ),
    ];
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (index, (method, suffix, sent)) in requests.into_iter().enumerate() {
        let (id, name) = (row_id(index), format!("synthetic-tpl-ag-locked-{index}"));
        writes.seed_live(&id, &name, &seeded(&name)).await;
        writes
            .client
            .batch_execute(&format!(
                "BEGIN;
                 SELECT pg_advisory_xact_lock(hashtext('workflow_definition:{id}'));
                 UPDATE agent_definitions
                    SET definition_json = definition_json || '{{\"version\": \"held\"}}'::jsonb
                  WHERE id = '{id}'"
            ))
            .await
            .expect("hold the mutation lock");
        let uri = format!("{}{suffix}", edit(&id));
        let key = format!("workflow_definition:{id}");
        let request = writes.send(&method, &uri, Some(sent));
        tokio::pin!(request);
        let early = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::select! {
                answer = &mut request => Some(answer),
                () = writes.lock_waiter(&key) => None,
            }
        })
        .await
        .expect("the edit answers or waits for the lock");
        writes
            .client
            .batch_execute("COMMIT")
            .await
            .expect("release the mutation lock");
        let waited = early.is_none();
        let answer = match early {
            Some(answer) => answer,
            None => request.await,
        };
        let stored = writes.kept(&id).await;
        let version = stored["definition_json"]["version"].clone();
        observed.push((uri.clone(), waited, answer.status, version));
        expected.push((uri.clone(), true, 200, json!("held")));
    }
    assert_eq!(observed, expected, "edits under the mutation lock");
    common::assert_never_dialed(&writes.dialed, QUIET).await;
}

#[tokio::test]
async fn agent_definition_create_waits_for_the_python_name_guard() {
    let Some(writes) = Writes::open().await else {
        return;
    };
    let name = "synthetic-tpl-ag-name-guard";
    let body = json!({"name": name, "prompts": {"agent": "Synthetic agent prompt."}}).to_string();
    let before = writes.revision().await;
    let key = hold_name_guard(&writes, name).await;

    let request = writes.send(&Method::POST, DEFINITIONS, Some(&body));
    tokio::pin!(request);
    let early = answer_before_guard_release(&writes, &key, request.as_mut()).await;
    writes.client.batch_execute("COMMIT").await.unwrap();

    let early = early.expect("create answers or waits for the definition-name guard");
    assert!(
        early.is_none(),
        "create returned before the name guard was released"
    );
    let answer = request.await;
    assert_eq!(answer.status, 200, "create: {:?}", answer.json());
    assert_eq!(definition(&answer.json().1)["name"], name);
    assert_eq!(writes.revision().await, before + 1);
}

async fn hold_name_guard(writes: &Writes, name: &str) -> String {
    let key = format!("agent_definitions:name:{name}");
    writes.client.batch_execute("BEGIN").await.unwrap();
    writes
        .client
        .query_one("SELECT pg_advisory_xact_lock(hashtext($1))", &[&key])
        .await
        .expect("hold the Python definition-name guard");
    key
}

async fn answer_before_guard_release(
    writes: &Writes,
    key: &str,
    request: std::pin::Pin<&mut impl std::future::Future<Output = Answer>>,
) -> Result<Option<Answer>, tokio::time::error::Elapsed> {
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::select! {
            answer = request => Some(answer),
            () = writes.lock_waiter(key) => None,
        }
    })
    .await
}

#[tokio::test]
async fn agent_definition_restore_waits_for_the_python_name_guard() {
    let Some(writes) = Writes::open().await else {
        return;
    };
    let id = row_id(0);
    let name = "synthetic-tpl-ag-restore-guard";
    writes.seed(&id, name, &seeded_body(name), "[]", true).await;
    let before = writes.revision().await;
    let key = hold_name_guard(&writes, name).await;
    let uri = format!("{DEFINITIONS}/{id}/restore");
    let request = writes.send(&Method::POST, &uri, None);
    tokio::pin!(request);
    let early = answer_before_guard_release(&writes, &key, request.as_mut()).await;
    writes.client.batch_execute("COMMIT").await.unwrap();

    let early = early.expect("restore answers or waits for the name guard");
    if let Some(answer) = &early {
        assert_eq!(answer.status, 200, "restore setup: {:?}", answer.json());
    }
    assert!(
        early.is_none(),
        "restore returned before the name guard was released"
    );
    let (status, body) = request.await.json();
    assert_eq!(status, 200, "restore: {body}");
    assert_eq!(definition(&body)["id"], id);
    assert!(!writes.row(&id).await.deleted);
    assert_eq!(writes.revision().await, before + 1);
}

const RENAME_OLD: &str = "synthetic-tpl-ag-rename-a";
const RENAME_NEW: &str = "synthetic-tpl-ag-rename-z";

async fn assert_rename_name_guard(source: &str, target: &str, held: &str, other: &str) {
    let Some(writes) = Writes::open().await else {
        return;
    };
    let id = row_id(0);
    writes.seed_live(&id, source, &seeded(source)).await;
    let before = writes.revision().await;
    let key = hold_name_guard(&writes, held).await;
    let uri = edit(&id);
    let body = json!({"name": target}).to_string();
    let request = writes.send(&Method::PUT, &uri, Some(&body));
    tokio::pin!(request);
    let early = answer_before_guard_release(&writes, &key, request.as_mut()).await;
    let other_key = format!("agent_definitions:name:{other}");
    let available: bool = writes
        .client
        .query_one(
            "SELECT pg_try_advisory_xact_lock(hashtext($1))",
            &[&other_key],
        )
        .await
        .expect("probe the other rename guard")
        .get(0);
    writes.client.batch_execute("COMMIT").await.unwrap();

    let early = early.expect("rename answers or waits for the name guard");
    if let Some(answer) = &early {
        assert_eq!(answer.status, 200, "rename setup: {:?}", answer.json());
    }
    assert!(
        early.is_none(),
        "rename returned before the guard for {held} was released"
    );
    assert_eq!(
        available,
        held < other,
        "rename must take the earlier name first"
    );
    let (status, body) = request.await.json();
    assert_eq!(status, 200, "rename: {body}");
    assert_eq!(definition(&body)["name"], target);
    assert_eq!(writes.revision().await, before + 1);
}

#[tokio::test]
async fn agent_definition_rename_waits_for_the_old_name_first() {
    assert_rename_name_guard(RENAME_OLD, RENAME_NEW, RENAME_OLD, RENAME_NEW).await;
}

#[tokio::test]
async fn agent_definition_rename_holds_the_old_name_when_waiting_for_the_new() {
    assert_rename_name_guard(RENAME_OLD, RENAME_NEW, RENAME_NEW, RENAME_OLD).await;
}

#[tokio::test]
async fn agent_definition_rename_holds_an_earlier_target_when_waiting_for_the_source() {
    assert_rename_name_guard(RENAME_NEW, RENAME_OLD, RENAME_NEW, RENAME_OLD).await;
}

#[tokio::test]
async fn agent_definition_create_waits_for_a_native_rename_to_the_same_name() {
    let Some(writes) = Writes::open().await else {
        return;
    };
    let id = row_id(0);
    writes.seed_live(&id, RENAME_OLD, &seeded(RENAME_OLD)).await;
    let before = writes.revision().await;
    writes.client.batch_execute("BEGIN").await.unwrap();
    writes
        .client
        .query_one(
            "SELECT id FROM agent_definitions WHERE id = $1::text::uuid FOR UPDATE",
            &[&id],
        )
        .await
        .expect("hold the rename row");
    let uri = edit(&id);
    let rename_body = json!({"name": RENAME_NEW}).to_string();
    let rename = writes.send(&Method::PUT, &uri, Some(&rename_body));
    tokio::pin!(rename);
    let blocked = tokio::time::timeout(Duration::from_secs(10), async {
        let mut poll = tokio::time::interval(Duration::from_millis(20));
        loop {
            poll.tick().await;
            // pg_stat_activity may keep the first poll's snapshot in the holding transaction.
            let waiting: bool = writes
                .client
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_locks AS holder \
                 JOIN pg_locks AS waiter USING (locktype, transactionid) \
                 WHERE holder.locktype = 'transactionid' AND holder.granted \
                   AND holder.pid = pg_backend_pid() AND NOT waiter.granted)",
                    &[],
                )
                .await
                .expect("observe the rename row waiter")
                .get(0);
            if waiting {
                break;
            }
        }
    });
    let rename_waits = tokio::select! {
        result = blocked => result.is_ok(),
        _ = &mut rename => false,
    };
    if !rename_waits {
        writes.client.batch_execute("COMMIT").await.unwrap();
        panic!("rename did not wait for the held row");
    }
    let create_body =
        json!({"name": RENAME_NEW, "prompts": {"agent": "Synthetic prompt."}}).to_string();
    let create = writes.send(&Method::POST, DEFINITIONS, Some(&create_body));
    tokio::pin!(create);
    let key = format!("agent_definitions:name:{RENAME_NEW}");
    let early = answer_before_guard_release(&writes, &key, create.as_mut()).await;
    writes.client.batch_execute("COMMIT").await.unwrap();

    let early = early.expect("create answers or waits behind rename");
    if let Some(answer) = &early {
        assert_eq!(answer.status, 200, "create setup: {:?}", answer.json());
    }
    assert!(
        early.is_none(),
        "create returned before the blocked rename finished"
    );
    let (rename, create) = tokio::join!(rename, create);
    assert_eq!(rename.status, 200, "rename: {:?}", rename.json());
    assert_eq!(definition(&rename.json().1)["name"], RENAME_NEW);
    assert_eq!(create.status, 409, "create: {:?}", create.json());
    assert_eq!(writes.revision().await, before + 1);
}
