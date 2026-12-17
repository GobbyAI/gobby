use serde_json::json;

use super::*;
use crate::mcp_client::{McpError, McpErrorCode};

const TOOL: &str = "fetch_data";

fn fixture_index(schema: Value) -> SchemaIndex {
    SchemaIndex::new(json!({
        "paths": {"/data": {"get": {
            "operationId": "fetch-data__get",
            "responses": {"200": {"content": {"application/json": {"schema": schema}}}}
        }}}
    }))
}

fn result(payload: Value) -> McpReply {
    McpReply::Ok {
        result: payload,
        connected: true,
    }
}

fn repaired(payload: Value, index: &SchemaIndex, policy: NullPolicy) -> Value {
    match repair_reply(
        result(payload),
        McpOp::CallTool,
        TOOL,
        OutputValidation::Repair(policy),
        Some(index),
    ) {
        McpReply::Ok {
            result,
            connected: true,
        } => result,
        other => panic!("expected connected result, got {other:?}"),
    }
}

#[test]
fn drop_policy_repairs_nested_scalars_and_reports_original_paths() {
    let index = fixture_index(json!({
        "properties": {
            "count": {"type": "integer"}, "active": {"type": "boolean"},
            "list": {"items": {"type": "number"}}, "large": {"type":"number"}, "keep": {"type": ["string", "null"]}
        }
    }));
    let output = repaired(
        json!({"structuredContent": {
        "count": " \t1_000 ",
        "active": "NO",
        "list": [
            null, "1.5", "wrong", "-٤٢", "1_0.2_5e1", "1_000", "1_.0", "NaN", "1e999",
            "-9223372036854775809", "18446744073709551615"
        ],
        "large": "18446744073709551616",
        "keep": null,
        "extra": "unchanged"
    }, "content": []}),
        &index,
        NullPolicy::Drop,
    );
    assert_eq!(
        output["structuredContent"]["count"], 1000,
        "drop policy coerces the integer"
    );
    assert_eq!(output["structuredContent"]["active"], false);
    assert_eq!(
        output["structuredContent"]["list"],
        json!([
            1.5,
            "wrong",
            -42,
            102.5,
            1000.0,
            "1_.0",
            "NaN",
            "1e999",
            "-9223372036854775809",
            u64::MAX
        ])
    );
    assert_eq!(output["structuredContent"]["large"], "18446744073709551616");
    assert_eq!(output["structuredContent"]["keep"], Value::Null);
    assert_eq!(output["structuredContent"]["extra"], "unchanged");
    let deviations = output["structuredContent"]["schema_deviations"]
        .as_array()
        .expect("deviations");
    assert_eq!(deviations.len(), 14);
    assert!(deviations.contains(
        &json!({"path": "$.list[0]", "expected": "number", "actual": "null", "action": "dropped"})
    ));
    assert!(deviations.contains(&json!({"path": "$.list[2]", "expected": "number", "actual": "string", "action": "unchanged"})));
    for path in [
        "$.large",
        "$.list[6]",
        "$.list[7]",
        "$.list[8]",
        "$.list[9]",
    ] {
        assert!(deviations.contains(&json!({"path": path, "expected": "number", "actual": "string", "action": "unchanged"})), "{path} retains the original string");
    }
}

#[test]
fn empty_policy_uses_typed_defaults_and_parses_nested_json_text() {
    let index = fixture_index(json!({"properties": {
        "text": {"type": "string"}, "count": {"type": "integer"}, "flag": {"type": "boolean"},
        "rows": {"items": {"type": "object", "additionalProperties": {"type": "integer"}}},
        "map": {"type": "object"}
    }}));
    let output = repaired(
        json!({"structuredContent": {
            "text": null, "count": null, "flag": null, "map": null, "rows": "[{\"x\":\"2\"}]"
        }}),
        &index,
        NullPolicy::Empty,
    );
    let value = &output["structuredContent"];
    assert_eq!(
        value["text"], "",
        "empty policy supplies the typed empty string"
    );
    assert_eq!(value["count"], 0);
    assert_eq!(value["flag"], false);
    assert_eq!(value["map"], json!({}));
    assert_eq!(value["rows"], json!([{"x": 2}]));
    assert!(value["schema_deviations"].as_array().expect("deviations").contains(
        &json!({"path":"$.rows", "expected":"array", "actual":"string", "action":"parsed_json"})
    ));
}

#[test]
fn indexes_fastmcp_names_success_priority_and_local_response_references() {
    let index = SchemaIndex::new(json!({
        "paths": {
            "/a": {"get": {"operationId": "fetch-data__first"}},
            "/b": {"get": {"operationId": "fetch-data__second", "responses": {
                "201": {"content": {"application/json": {"schema": {"type": "boolean"}}}},
                "200": {"$ref": "#/components/responses/sample~1response"}
            }}}
        },
        "components": {"responses": {"sample/response": {
            "content": {"text/plain": {"schema": {"type": "boolean"}}, "application/json": {"schema": {"type": "integer"}}}
        }}}
    }));
    let output = repair_reply(
        result(json!({"structuredContent": {"result": "7"}})),
        McpOp::CallTool,
        "fetch_data_2",
        OutputValidation::Repair(NullPolicy::Drop),
        Some(&index),
    );
    let McpReply::Ok { result, .. } = output else {
        panic!("expected result")
    };
    assert_eq!(
        result["structuredContent"]["result"], 7,
        "collision-indexed tool uses 200 JSON schema"
    );
}

#[test]
fn recursive_refs_apply_at_new_value_paths_and_union_prefers_matching_type() {
    let index = SchemaIndex::new(json!({
        "paths": {"/data": {"get": {"operationId": TOOL, "responses": {"200": {
            "content": {"application/json": {"schema": {"$ref": "#/components/schemas/Node"}}}
        }}}}},
        "components": {"schemas": {"Node": {
            "allOf": [{"$ref":"#/components/schemas/Node"}],
            "properties": {
                "count": {"type": "integer"}, "next": {"$ref":"#/components/schemas/Node"},
                "choice": {"oneOf": [{"type":"integer"}, {"type":"string"}]}
            }
        }}}
    }));
    let output = repaired(
        json!({"structuredContent": {
            "count": "2", "next": {"count": "3", "choice": "4"}
        }}),
        &index,
        NullPolicy::Drop,
    );
    assert_eq!(
        output["structuredContent"]["next"]["count"], 3,
        "recursive schema applies to the child value"
    );
    assert_eq!(output["structuredContent"]["next"]["choice"], "4");
    assert_eq!(
        output["structuredContent"]["schema_deviations"]
            .as_array()
            .expect("deviations")
            .len(),
        2
    );
}

#[test]
fn mirrors_structured_and_text_without_copying_the_report_into_text() -> anyhow::Result<()> {
    let index = fixture_index(json!({"properties":{"count":{"type":"integer"}}}));
    let output = repaired(
        json!({"content": [
        {"type":"text", "text":"{\"count\":\"2\",\"weight\":1.0}", "annotations":{"priority":0.5}},
        {"type":"image", "data":"fixture", "mimeType":"image/png"}
    ], "structuredContent":{"count":"2","weight":1}, "_meta":{"key":"present"}}),
        &index,
        NullPolicy::Drop,
    );
    let mirrored: Value =
        serde_json::from_str(output["content"][0]["text"].as_str().expect("text content"))?;
    assert_eq!(
        mirrored,
        json!({"count":2,"weight":1}),
        "matching text mirrors the repaired structured payload"
    );
    assert_eq!(output["content"][0]["annotations"]["priority"], 0.5);
    assert_eq!(output["content"][1]["data"], "fixture");
    assert_eq!(output["_meta"]["key"], "present");
    assert!(output["structuredContent"]["schema_deviations"].is_array());
    Ok(())
}

#[test]
fn text_only_results_append_a_capped_report_and_keep_the_original_content() -> anyhow::Result<()> {
    let index = fixture_index(json!({"type":"array", "items":{"type":"integer"}}));
    let original = serde_json::to_string([const { Value::Null }; 53].as_slice())?;
    let output = repaired(
        json!({"content":[{"type":"text", "text":"fixture note"},
        {"type":"text", "text":original}]}),
        &index,
        NullPolicy::Drop,
    );
    let content = output["content"].as_array().expect("content");
    assert_eq!(
        content.len(),
        3,
        "text-only repair appends one deviation report"
    );
    assert_eq!(content[0]["text"], "fixture note");
    assert_eq!(content[1]["text"], "[]");
    let report: Value = serde_json::from_str(content[2]["text"].as_str().expect("report text"))?;
    assert_eq!(
        report["schema_deviations"]
            .as_array()
            .expect("deviations")
            .len(),
        50
    );
    assert_eq!(report["schema_deviations_truncated"], 3);
    assert!(output.get("structuredContent").is_none());
    Ok(())
}

#[test]
fn only_admitted_repair_calls_with_a_schema_are_changed() {
    let index = fixture_index(json!({"type":"integer"}));
    let before = result(json!({"structuredContent":{"result":"9"}}));
    let repair = OutputValidation::Repair(NullPolicy::Drop);
    assert_eq!(
        OutputValidation::from_instance_values(&json!({"output_validation":"repair"})),
        repair
    );
    assert_eq!(
        OutputValidation::from_instance_values(
            &json!({"output_validation":"repair", "repair_null_policy":"empty"})
        ),
        OutputValidation::Repair(NullPolicy::Empty)
    );
    assert_eq!(
        OutputValidation::from_instance_values(&json!({"output_validation":"strict"})),
        OutputValidation::Strict
    );
    assert_eq!(
        OutputValidation::from_instance_values(&json!({})),
        OutputValidation::Off
    );
    for (op, tool, mode, index) in [
        (
            McpOp::CallTool,
            TOOL,
            OutputValidation::Strict,
            Some(&index),
        ),
        (McpOp::CallTool, TOOL, OutputValidation::Off, Some(&index)),
        (McpOp::ListTools, TOOL, repair, Some(&index)),
        (McpOp::CallTool, "missing", repair, Some(&index)),
        (McpOp::CallTool, TOOL, repair, None),
    ] {
        assert_eq!(repair_reply(before.clone(), op, tool, mode, index), before);
    }
    let upstream_error = result(json!({"isError":true, "structuredContent":{"result":"9"}}));
    assert_eq!(
        repair_reply(
            upstream_error.clone(),
            McpOp::CallTool,
            TOOL,
            repair,
            Some(&index)
        ),
        upstream_error
    );
    let failed = McpReply::Err(McpError::new(McpErrorCode::Timeout, "synthetic timeout"));
    assert_eq!(
        repair_reply(failed.clone(), McpOp::CallTool, TOOL, repair, Some(&index)),
        failed
    );
    assert_ne!(
        repair_reply(before.clone(), McpOp::CallTool, TOOL, repair, Some(&index)),
        before,
        "admitted repair with schema changes a mismatched result"
    );

    let bounded = fixture_index(json!({"additionalProperties":{"type":"integer"}}));
    let long_key = "x".repeat(8_193);
    let oversized_path = result(json!({"structuredContent":{"first":"1", (long_key):"2"}}));
    assert_eq!(
        repair_reply(
            oversized_path.clone(),
            McpOp::CallTool,
            TOOL,
            repair,
            Some(&bounded)
        ),
        oversized_path,
        "a repair limit preserves the entire reply"
    );
}
