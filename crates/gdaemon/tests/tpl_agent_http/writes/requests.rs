//! Create's request model (`agent_definition_requests.py:39-86`). FastAPI validates the body
//! against it before the handler runs (`agents.py:281-287`), so a mistyped field answers 422
//! with pydantic's errors, and a body that is not JSON answers 422 with the decoder's own
//! message and character position (`fastapi/routing.py:427-441`).
//!
//! Every expected answer is the request model's or `json.loads`'s own output (Python 3.14.3,
//! pydantic 2.12.5).

use axum::http::Method;
use serde_json::{Value, json};

use super::{DEFINITIONS, QUIET, Writes};
use crate::common;

/// A request body and the `detail` Python refuses it with. The last row pins the order:
/// declared fields first, then unknown keys.
const MISTYPED: &str = r#"[
    [{"name": 5}, [{"type": "string_type", "loc": ["body", "name"], "msg": "Input should be a valid string", "input": 5}]],
    [{"name": null}, [{"type": "string_type", "loc": ["body", "name"], "msg": "Input should be a valid string", "input": null}]],
    [{}, [{"type": "missing", "loc": ["body", "name"], "msg": "Field required", "input": {}}]],
    [{"name": "synthetic-tpl-ag-field", "project_id": 5}, [{"type": "string_type", "loc": ["body", "project_id"], "msg": "Input should be a valid string", "input": 5}]],
    [{"name": "synthetic-tpl-ag-field", "description": 5}, [{"type": "string_type", "loc": ["body", "description"], "msg": "Input should be a valid string", "input": 5}]],
    [{"name": "synthetic-tpl-ag-field", "version": 1.5}, [{"type": "string_type", "loc": ["body", "version"], "msg": "Input should be a valid string", "input": 1.5}]],
    [{"name": "synthetic-tpl-ag-field", "provider": null}, [{"type": "string_type", "loc": ["body", "provider"], "msg": "Input should be a valid string", "input": null}]],
    [{"name": "synthetic-tpl-ag-field", "provider": 5}, [{"type": "string_type", "loc": ["body", "provider"], "msg": "Input should be a valid string", "input": 5}]],
    [{"name": "synthetic-tpl-ag-field", "model": ["m"]}, [{"type": "string_type", "loc": ["body", "model"], "msg": "Input should be a valid string", "input": ["m"]}]],
    [{"name": "synthetic-tpl-ag-field", "fallback_agent": true}, [{"type": "string_type", "loc": ["body", "fallback_agent"], "msg": "Input should be a valid string", "input": true}]],
    [{"name": "synthetic-tpl-ag-field", "checkout_mode": 5}, [{"type": "string_type", "loc": ["body", "checkout_mode"], "msg": "Input should be a valid string", "input": 5}]],
    [{"name": "synthetic-tpl-ag-field", "base_branch": null}, [{"type": "string_type", "loc": ["body", "base_branch"], "msg": "Input should be a valid string", "input": null}]],
    [{"name": "synthetic-tpl-ag-field", "base_branch": {}}, [{"type": "string_type", "loc": ["body", "base_branch"], "msg": "Input should be a valid string", "input": {}}]],
    [{"name": "synthetic-tpl-ag-field", "sources": "x"}, [{"type": "list_type", "loc": ["body", "sources"], "msg": "Input should be a valid list", "input": "x"}]],
    [{"name": "synthetic-tpl-ag-field", "sources": ["a", 5, null]}, [{"type": "string_type", "loc": ["body", "sources", 1], "msg": "Input should be a valid string", "input": 5}, {"type": "string_type", "loc": ["body", "sources", 2], "msg": "Input should be a valid string", "input": null}]],
    [{"name": "synthetic-tpl-ag-field", "surfaces": "spawn"}, [{"type": "list_type", "loc": ["body", "surfaces"], "msg": "Input should be a valid list", "input": "spawn"}]],
    [{"name": "synthetic-tpl-ag-field", "surfaces": [1]}, [{"type": "string_type", "loc": ["body", "surfaces", 0], "msg": "Input should be a valid string", "input": 1}]],
    [{"name": "synthetic-tpl-ag-field", "blocked_tools": "x"}, [{"type": "list_type", "loc": ["body", "blocked_tools"], "msg": "Input should be a valid list", "input": "x"}]],
    [{"name": "synthetic-tpl-ag-field", "blocked_tools": [5]}, [{"type": "string_type", "loc": ["body", "blocked_tools", 0], "msg": "Input should be a valid string", "input": 5}]],
    [{"name": "synthetic-tpl-ag-field", "blocked_mcp_tools": {}}, [{"type": "list_type", "loc": ["body", "blocked_mcp_tools"], "msg": "Input should be a valid list", "input": {}}]],
    [{"name": "synthetic-tpl-ag-field", "blocked_mcp_tools": [[]]}, [{"type": "string_type", "loc": ["body", "blocked_mcp_tools", 0], "msg": "Input should be a valid string", "input": []}]],
    [{"name": "synthetic-tpl-ag-field", "implementation_domains": 5}, [{"type": "list_type", "loc": ["body", "implementation_domains"], "msg": "Input should be a valid list", "input": 5}]],
    [{"name": "synthetic-tpl-ag-field", "implementation_domains": [false]}, [{"type": "string_type", "loc": ["body", "implementation_domains", 0], "msg": "Input should be a valid string", "input": false}]],
    [{"name": "synthetic-tpl-ag-field", "task_categories": true}, [{"type": "list_type", "loc": ["body", "task_categories"], "msg": "Input should be a valid list", "input": true}]],
    [{"name": "synthetic-tpl-ag-field", "task_categories": ["code", {}]}, [{"type": "string_type", "loc": ["body", "task_categories", 1], "msg": "Input should be a valid string", "input": {}}]],
    [{"name": "synthetic-tpl-ag-field", "tags": "x"}, [{"type": "list_type", "loc": ["body", "tags"], "msg": "Input should be a valid list", "input": "x"}]],
    [{"name": "synthetic-tpl-ag-field", "tags": ["a", 5]}, [{"type": "string_type", "loc": ["body", "tags", 1], "msg": "Input should be a valid string", "input": 5}]],
    [{"name": "synthetic-tpl-ag-field", "enabled": []}, [{"type": "bool_type", "loc": ["body", "enabled"], "msg": "Input should be a valid boolean", "input": []}]],
    [{"name": "synthetic-tpl-ag-field", "enabled": "maybe"}, [{"type": "bool_parsing", "loc": ["body", "enabled"], "msg": "Input should be a valid boolean, unable to interpret input", "input": "maybe"}]],
    [{"name": "synthetic-tpl-ag-field", "enabled": 2}, [{"type": "bool_parsing", "loc": ["body", "enabled"], "msg": "Input should be a valid boolean, unable to interpret input", "input": 2}]],
    [{"name": "synthetic-tpl-ag-field", "enabled": 0.5}, [{"type": "bool_type", "loc": ["body", "enabled"], "msg": "Input should be a valid boolean", "input": 0.5}]],
    [{"name": "synthetic-tpl-ag-field", "enabled": null}, [{"type": "bool_type", "loc": ["body", "enabled"], "msg": "Input should be a valid boolean", "input": null}]],
    [{"name": "synthetic-tpl-ag-field", "reasoning_required": "maybe"}, [{"type": "bool_parsing", "loc": ["body", "reasoning_required"], "msg": "Input should be a valid boolean, unable to interpret input", "input": "maybe"}]],
    [{"name": "synthetic-tpl-ag-field", "reasoning_required": {}}, [{"type": "bool_type", "loc": ["body", "reasoning_required"], "msg": "Input should be a valid boolean", "input": {}}]],
    [{"name": "synthetic-tpl-ag-field", "prewarm_pre_commit_store": null}, [{"type": "bool_type", "loc": ["body", "prewarm_pre_commit_store"], "msg": "Input should be a valid boolean", "input": null}]],
    [{"name": "synthetic-tpl-ag-field", "prewarm_pre_commit_store": "maybe"}, [{"type": "bool_parsing", "loc": ["body", "prewarm_pre_commit_store"], "msg": "Input should be a valid boolean, unable to interpret input", "input": "maybe"}]],
    [{"name": "synthetic-tpl-ag-field", "timeout": "soon"}, [{"type": "float_parsing", "loc": ["body", "timeout"], "msg": "Input should be a valid number, unable to parse string as a number", "input": "soon"}]],
    [{"name": "synthetic-tpl-ag-field", "timeout": null}, [{"type": "float_type", "loc": ["body", "timeout"], "msg": "Input should be a valid number", "input": null}]],
    [{"name": "synthetic-tpl-ag-field", "timeout": []}, [{"type": "float_type", "loc": ["body", "timeout"], "msg": "Input should be a valid number", "input": []}]],
    [{"name": "synthetic-tpl-ag-field", "workflows": []}, [{"type": "dict_type", "loc": ["body", "workflows"], "msg": "Input should be a valid dictionary", "input": []}]],
    [{"name": "synthetic-tpl-ag-field", "workflows": "x"}, [{"type": "dict_type", "loc": ["body", "workflows"], "msg": "Input should be a valid dictionary", "input": "x"}]],
    [{"name": "synthetic-tpl-ag-field", "step_workflow": []}, [{"type": "dict_type", "loc": ["body", "step_workflow"], "msg": "Input should be a valid dictionary", "input": []}]],
    [{"name": "synthetic-tpl-ag-field", "step_workflow": 5}, [{"type": "dict_type", "loc": ["body", "step_workflow"], "msg": "Input should be a valid dictionary", "input": 5}]],
    [{"name": "synthetic-tpl-ag-field", "prompts": null}, [{"type": "model_attributes_type", "loc": ["body", "prompts"], "msg": "Input should be a valid dictionary or object to extract fields from", "input": null}]],
    [{"name": "synthetic-tpl-ag-field", "prompts": "x"}, [{"type": "model_attributes_type", "loc": ["body", "prompts"], "msg": "Input should be a valid dictionary or object to extract fields from", "input": "x"}]],
    [{"name": "synthetic-tpl-ag-field", "prompts": []}, [{"type": "model_attributes_type", "loc": ["body", "prompts"], "msg": "Input should be a valid dictionary or object to extract fields from", "input": []}]],
    [{"name": "synthetic-tpl-ag-field", "prompts": {"agent": 5}}, [{"type": "string_type", "loc": ["body", "prompts", "agent"], "msg": "Input should be a valid string", "input": 5}]],
    [{"name": "synthetic-tpl-ag-field", "prompts": {"agent": "  "}}, [{"type": "value_error", "loc": ["body", "prompts", "agent"], "msg": "Value error, prompt blocks must be non-empty strings", "input": "  ", "ctx": {"error": {}}}]],
    [{"name": "synthetic-tpl-ag-field", "prompts": {"persona": ["p"], "other": "x"}}, [{"type": "string_type", "loc": ["body", "prompts", "persona"], "msg": "Input should be a valid string", "input": ["p"]}, {"type": "extra_forbidden", "loc": ["body", "prompts", "other"], "msg": "Extra inputs are not permitted", "input": "x"}]],
    [{"name": "synthetic-tpl-ag-field", "fallbacks": {}}, [{"type": "list_type", "loc": ["body", "fallbacks"], "msg": "Input should be a valid list", "input": {}}]],
    [{"name": "synthetic-tpl-ag-field", "fallbacks": "x"}, [{"type": "list_type", "loc": ["body", "fallbacks"], "msg": "Input should be a valid list", "input": "x"}]],
    [{"name": "synthetic-tpl-ag-field", "fallbacks": ["x"]}, [{"type": "model_attributes_type", "loc": ["body", "fallbacks", 0], "msg": "Input should be a valid dictionary or object to extract fields from", "input": "x"}]],
    [{"name": "synthetic-tpl-ag-field", "fallbacks": [{"provider": "p"}]}, [{"type": "missing", "loc": ["body", "fallbacks", 0, "model"], "msg": "Field required", "input": {"provider": "p"}}]],
    [{"name": "synthetic-tpl-ag-field", "fallbacks": [{"provider": "p", "model": "m"}, {"provider": "", "model": 5, "other": 1}]}, [{"type": "string_too_short", "loc": ["body", "fallbacks", 1, "provider"], "msg": "String should have at least 1 character", "input": "", "ctx": {"min_length": 1}}, {"type": "string_type", "loc": ["body", "fallbacks", 1, "model"], "msg": "Input should be a valid string", "input": 5}, {"type": "extra_forbidden", "loc": ["body", "fallbacks", 1, "other"], "msg": "Extra inputs are not permitted", "input": 1}]],
    [{"name": "synthetic-tpl-ag-field", "fallbacks": [{"provider": "p", "model": "m", "reasoning_effort": ""}]}, [{"type": "string_too_short", "loc": ["body", "fallbacks", 0, "reasoning_effort"], "msg": "String should have at least 1 character", "input": "", "ctx": {"min_length": 1}}]],
    [{"name": "synthetic-tpl-ag-field", "fallbacks": [{"provider": "p", "model": "m", "reasoning_effort": 5}]}, [{"type": "string_type", "loc": ["body", "fallbacks", 0, "reasoning_effort"], "msg": "Input should be a valid string", "input": 5}]],
    [{"synthetic_field": 1, "tags": 5, "enabled": [], "timeout": "soon", "prompts": {"agent": 5}}, [{"type": "missing", "loc": ["body", "name"], "msg": "Field required", "input": {"synthetic_field": 1, "tags": 5, "enabled": [], "timeout": "soon", "prompts": {"agent": 5}}}, {"type": "string_type", "loc": ["body", "prompts", "agent"], "msg": "Input should be a valid string", "input": 5}, {"type": "float_parsing", "loc": ["body", "timeout"], "msg": "Input should be a valid number, unable to parse string as a number", "input": "soon"}, {"type": "bool_type", "loc": ["body", "enabled"], "msg": "Input should be a valid boolean", "input": []}, {"type": "list_type", "loc": ["body", "tags"], "msg": "Input should be a valid list", "input": 5}, {"type": "extra_forbidden", "loc": ["body", "synthetic_field"], "msg": "Extra inputs are not permitted", "input": 1}]]
]"#;

/// A body that is not JSON, the character the decoder stopped on, and its message.
const MALFORMED: &str = r#"[
    ["{", 1, "Expecting property name enclosed in double quotes"],
    ["{\"name\": }", 9, "Expecting value"],
    ["{\"name\":", 8, "Expecting value"],
    ["  ", 2, "Expecting value"],
    ["{\"name\": tru}", 9, "Expecting value"],
    ["{\n  \"name\": ,\n}", 12, "Expecting value"],
    ["{\"name\": \"é\", \"tags\": }", 22, "Expecting value"],
    ["{name: 1}", 1, "Expecting property name enclosed in double quotes"],
    ["{'name': 1}", 1, "Expecting property name enclosed in double quotes"],
    ["{\"name\": \"a\", 5: 1}", 14, "Expecting property name enclosed in double quotes"],
    ["{\"name\": \"a\",", 13, "Expecting property name enclosed in double quotes"],
    ["{\"name\" \"x\"}", 8, "Expecting ':' delimiter"],
    ["{\"name\"", 7, "Expecting ':' delimiter"],
    ["{\"name\": \"a\" \"tags\": []}", 13, "Expecting ',' delimiter"],
    ["{\"name\": \"a\"", 12, "Expecting ',' delimiter"],
    ["{\"tags\": [\"a\" \"b\"]}", 14, "Expecting ',' delimiter"],
    ["{\"tags\": [\"a\"", 13, "Expecting ',' delimiter"],
    ["{\"name\": 01}", 10, "Expecting ',' delimiter"],
    ["{\"name\": \"a\",}", 12, "Illegal trailing comma before end of object"],
    ["{\"name\": \"a\" , }", 13, "Illegal trailing comma before end of object"],
    ["{\"tags\": [\"a\",]}", 13, "Illegal trailing comma before end of array"],
    ["{\"name\": \"a\"} x", 14, "Extra data"],
    ["{\"name\": \"a\"}{}", 13, "Extra data"],
    ["{\"name\": \"abc", 9, "Unterminated string starting at"],
    ["{\"na", 1, "Unterminated string starting at"],
    ["{\"name\": \"a\nb\"}", 11, "Invalid control character at"],
    ["{\"name\": \"a\tb\"}", 11, "Invalid control character at"],
    ["{\"name\": \"a\\qb\"}", 11, "Invalid \\escape"],
    ["{\"name\": \"a\\u12\"}", 12, "Invalid \\uXXXX escape"],
    ["{\"name\": \"a\\", 9, "Unterminated string starting at"],
    ["[", 1, "Expecting value"],
    ["[1,", 3, "Expecting value"],
    ["nul", 0, "Expecting value"],
    ["{\"name\": -}", 9, "Expecting value"],
    ["{\"name\": 1.}", 10, "Expecting ',' delimiter"]
]"#;

/// A field, a value the request model converts, and the value it stores.
const CONVERTED: &str = r#"[
    ["enabled", "off", false],
    ["enabled", 0, false],
    ["enabled", 1.0, true],
    ["reasoning_required", "yes", true],
    ["reasoning_required", 0, false],
    ["prewarm_pre_commit_store", "no", false],
    ["prewarm_pre_commit_store", 1, true],
    ["timeout", "5", 5.0],
    ["timeout", " 2.5 ", 2.5],
    ["timeout", true, 1.0],
    ["reasoning_effort", " High ", "high"],
    ["reasoning_effort", 5, "5"],
    ["reasoning_effort", true, "true"],
    ["reasoning_effort", [" High ", 5, true, null], "[' high ', 5, true, none]"]
]"#;

/// What one refused create did: its body, status, `detail`, the `agents` revision after it
/// and the number of stored definitions.
type Refused = (String, u16, Value, i64, i64);

impl Writes {
    async fn stored(&self) -> i64 {
        self.client
            .query_one("SELECT count(*) FROM agent_definitions", &[])
            .await
            .expect("count the stored definitions")
            .get(0)
    }

    /// Posts every body and returns what each did beside a 422 that writes nothing.
    async fn unprocessable(&self, rows: Vec<(String, Value)>) -> (Vec<Refused>, Vec<Refused>) {
        let (revision, stored) = (self.revision().await, self.stored().await);
        let mut observed = Vec::new();
        let mut expected = Vec::new();
        for (body, detail) in rows {
            let answer = self.send(&Method::POST, DEFINITIONS, Some(&body)).await;
            let (status, seen) = answer.json();
            observed.push((
                body.clone(),
                status,
                seen,
                self.revision().await,
                self.stored().await,
            ));
            expected.push((body, 422, json!({"detail": detail}), revision, stored));
        }
        (observed, expected)
    }
}

#[tokio::test]
async fn agent_definition_create_refuses_mistyped_fields_at_the_request_model() {
    let Some(writes) = Writes::open().await else {
        return;
    };
    let rows: Vec<(Value, Value)> = serde_json::from_str(MISTYPED).expect("the mistyped rows");
    let rows = rows
        .into_iter()
        .map(|(body, detail)| (body.to_string(), detail))
        .collect();
    let (observed, expected) = writes.unprocessable(rows).await;
    assert_eq!(observed, expected, "mistyped request fields");
    common::assert_never_dialed(&writes.dialed, QUIET).await;
}

#[tokio::test]
async fn agent_definition_create_names_the_json_decoder_error() {
    let Some(writes) = Writes::open().await else {
        return;
    };
    let rows: Vec<(String, usize, String)> =
        serde_json::from_str(MALFORMED).expect("the malformed rows");
    let rows = rows
        .into_iter()
        .map(|(body, position, message)| {
            let detail = json!([{
                "type": "json_invalid",
                "loc": ["body", position],
                "msg": "JSON decode error",
                "input": {},
                "ctx": {"error": message},
            }]);
            (body, detail)
        })
        .collect();
    let (observed, expected) = writes.unprocessable(rows).await;
    assert_eq!(observed, expected, "malformed JSON bodies");
    common::assert_never_dialed(&writes.dialed, QUIET).await;
}

#[tokio::test]
async fn agent_definition_create_converts_fields_as_the_request_model_does() {
    let Some(writes) = Writes::open().await else {
        return;
    };
    let rows: Vec<(String, Value, Value)> =
        serde_json::from_str(CONVERTED).expect("the converted rows");
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (index, (field, sent, stored)) in rows.into_iter().enumerate() {
        let mut body = json!({
            "name": format!("synthetic-tpl-ag-converted-{index}"),
            "prompts": {"agent": "Synthetic agent prompt."},
        });
        body[field.as_str()] = sent;
        let body = body.to_string();
        let answer = writes.send(&Method::POST, DEFINITIONS, Some(&body)).await;
        let (status, seen) = answer.json();
        let kept = seen["definition"]["definition_json"]
            .as_str()
            .and_then(|text| serde_json::from_str::<Value>(text).ok())
            .map_or(seen, |definition| definition[field.as_str()].clone());
        observed.push((body.clone(), status, kept));
        expected.push((body, 200, stored));
    }
    assert_eq!(observed, expected, "converted request fields");
    common::assert_never_dialed(&writes.dialed, QUIET).await;
}

/// The request model types these two only as dicts, so their contents are the handler's to
/// refuse (`agents.py:291-322`), with 400.
#[tokio::test]
async fn agent_definition_create_leaves_dict_contents_to_the_handler() {
    let Some(writes) = Writes::open().await else {
        return;
    };
    let before = (writes.revision().await, writes.stored().await);
    for (field, contents) in [
        ("workflows", json!({"rule_selectors": 5})),
        ("step_workflow", json!({"steps": 5})),
    ] {
        let mut body = json!({
            "name": "synthetic-tpl-ag-contents",
            "prompts": {"agent": "Synthetic agent prompt."},
        });
        body[field] = contents;
        let body = body.to_string();
        let answer = writes.send(&Method::POST, DEFINITIONS, Some(&body)).await;
        assert_eq!(answer.status, 400, "{field} contents");
    }
    let after = (writes.revision().await, writes.stored().await);
    assert_eq!(after, before, "a refused create writes nothing");
    common::assert_never_dialed(&writes.dialed, QUIET).await;
}
