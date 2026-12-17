//! `$step.output` references, pipeline outputs, output coercion and strict-input refusals,
//! pinned to `src/gobby/workflows/pipeline/renderer.py:352-382`,
//! `src/gobby/workflows/pipeline_executor_outputs.py`, `src/gobby/workflows/pipeline_inputs.py`
//! and the Python tests `tests/workflows/test_pipeline_executor_outputs.py:15-221`,
//! `test_pipeline_output_coercion.py` and `test_pipeline_inputs.py:16-51`.

use std::sync::Arc;

use gobby_pipelines::render::{
    RenderFailure, StepRenderer, build_outputs, coerce_rendered_value, input_refusal,
};
use gobby_workflows::templates::Templates;
use serde_json::{Map, Value, json};

const TODAY: &str = "2026-03-04";

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

fn renderer() -> StepRenderer {
    StepRenderer::new(Some(Arc::new(Templates::new())))
        .with_env(Vec::new())
        .with_today(TODAY)
}

fn bare_renderer() -> StepRenderer {
    StepRenderer::new(None)
        .with_env(Vec::new())
        .with_today(TODAY)
}

fn pipeline(outputs: Value) -> Value {
    json!({
        "name": "synthetic-outputs",
        "steps": [{"id": "a", "exec": "true"}],
        "outputs": outputs,
    })
}

fn strict_pipeline(strict: bool) -> Value {
    json!({
        "name": "synthetic-strict",
        "strict_inputs": strict,
        "inputs": {
            "writer_model": {"type": "string", "default": null},
            "task": {"type": "string", "required": true},
            "settings": {"type": "object"},
            "city": "Little Rock",
        },
    })
}

/// renderer.py:362-382: a `$step.output[.path]` reference, walked through objects only.
#[test]
fn resolve_reference_walks_step_outputs() {
    let context = object(json!({
        "steps": {
            "s1": {"output": {"a": {"b": 7}, "items": [1], "": 3}},
            "s2": {"output": 5},
            "s3": {"output": [1]},
        },
    }));
    let renderer = bare_renderer();
    let cases = [
        ("$s1.output.a.b", json!(7)),
        ("$s1.output.a.b.deeper", json!(7)),
        ("$s1.output.items.x", json!([1])),
        ("$s1.output", json!({"a": {"b": 7}, "items": [1], "": 3})),
        ("$s1.output.", json!({"a": {"b": 7}, "items": [1], "": 3})),
        ("$s2.outputx", json!(5)),
        ("$s3.output.a", json!([1])),
        ("s1.output", json!("s1.output")),
        ("$1s.output", json!("$1s.output")),
        ("$s1.result", json!("$s1.result")),
        ("$s1.output.missing", Value::Null),
        ("$absent.output", Value::Null),
        ("$absent.output.a", Value::Null),
    ];
    for (reference, expected) in cases {
        assert_eq!(
            renderer.resolve_reference(reference, &context),
            expected,
            "{reference}"
        );
    }
    assert_eq!(
        renderer.resolve_reference("$s1.output", &Map::new()),
        Value::Null
    );
}

/// test_pipeline_executor_outputs.py:18-57.
#[test]
fn build_outputs_pure_expression_with_len() {
    let definition = pipeline(json!({
        "task_count": "${{ len(scan.output.tasks) }}",
        "has_tasks": "${{ len(scan.output.tasks) > 0 }}",
    }));
    let context = object(json!({
        "inputs": {},
        "steps": {"scan": {"status": "completed", "output": {"tasks": ["t1", "t2", "t3"]}}},
    }));

    assert_eq!(
        build_outputs(&renderer(), &definition, &context),
        Ok(object(json!({"task_count": 3, "has_tasks": true})))
    );
}

/// test_pipeline_executor_outputs.py:59-92.
#[test]
fn build_outputs_mixed_string_uses_templates() {
    let definition = pipeline(json!({"message": "Result: ${{ step1.output.value }}"}));
    let context = object(json!({
        "inputs": {},
        "steps": {"step1": {"status": "completed", "output": {"value": "hello"}}},
    }));

    assert_eq!(
        build_outputs(&renderer(), &definition, &context),
        Ok(object(json!({"message": "Result: hello"})))
    );
}

/// test_pipeline_executor_outputs.py:94-131.
#[test]
fn build_outputs_conditional_expression_with_len() {
    let definition = pipeline(json!({
        "count": "${{ len(scan.output.tasks) if scan.output else 0 }}",
    }));
    let context = object(json!({
        "inputs": {},
        "steps": {"scan": {"status": "completed", "output": {"tasks": ["a", "b"]}}},
    }));

    assert_eq!(
        build_outputs(&renderer(), &definition, &context),
        Ok(object(json!({"count": 2})))
    );
}

/// test_pipeline_executor_outputs.py:133-180.
#[test]
fn build_outputs_any_all_in_expressions() {
    let definition = pipeline(json!({
        "has_claude": "${{ any(a.get('provider') == 'claude' for a in check.output.agents) }}",
        "all_claude": "${{ all(a.get('provider') == 'claude' for a in check.output.agents) }}",
    }));
    let context = object(json!({
        "inputs": {},
        "steps": {"check": {
            "status": "completed",
            "output": {"agents": [{"provider": "codex"}, {"provider": "claude"}]},
        }},
    }));

    assert_eq!(
        build_outputs(&renderer(), &definition, &context),
        Ok(object(json!({"has_claude": true, "all_claude": false})))
    );
}

/// pipeline_executor_outputs.py:56-74: pure string results and mixed renders are coerced,
/// references resolve uncoerced, and anything else passes through.
#[test]
fn build_outputs_coerces_rendered_strings_and_passes_the_rest() {
    let definition = pipeline(json!({
        "pure": "${{ a.output.flag }}",
        "pure_number": "${{ a.output.n }}",
        "padded": "${{ a.output.n }} ",
        "mixed": "n=${{ a.output.n }}",
        "mixed_empty": "x${{ a.output.e }}",
        "pure_none": "${{ a.output.none }}",
        "pure_null_text": "${{ a.output.null_text }}",
        "native": "${{ a.output.native }}",
        "reference": "$a.output.n",
        "bare_dollar": "$",
        "literal": "plain",
        "number": 5,
        "nothing": null,
        "list": [1, "${{ a.output.n }}"],
    }));
    let context = object(json!({
        "inputs": {},
        "steps": {"a": {"output": {
            "flag": "False", "n": "42", "none": "None", "null_text": "null", "e": "",
            "native": [1, 2],
        }}},
    }));

    assert_eq!(
        build_outputs(&renderer(), &definition, &context),
        Ok(object(json!({
            "pure": false,
            "pure_number": 42,
            "padded": 42,
            "mixed": "n=42",
            "mixed_empty": "x",
            "pure_none": null,
            "pure_null_text": "null",
            "native": [1, 2],
            "reference": "42",
            "bare_dollar": "$",
            "literal": "plain",
            "number": 5,
            "nothing": null,
            "list": [1, "${{ a.output.n }}"],
        })))
    );
}

/// pipeline_executor_outputs.py:61, safe_evaluator.py:171-179: a failed pure expression fails
/// the outputs.
#[test]
fn build_outputs_propagates_a_failed_expression() {
    let context = object(json!({"inputs": {}, "steps": {"a": {"output": {}}}}));

    let result = build_outputs(
        &renderer(),
        &pipeline(json!({"x": "${{ a.output.missing }}"})),
        &context,
    );

    assert!(
        matches!(&result, Err(RenderFailure::Expression(_))),
        "{result:?}"
    );
}

/// pipeline_executor_outputs.py:52-54: without an engine the render context is empty, so
/// pure expressions see no names, mixed strings stay, and references still resolve.
#[test]
fn build_outputs_without_engine_uses_an_empty_render_context() {
    let context = object(json!({"inputs": {}, "steps": {"a": {"output": {"n": "42"}}}}));

    assert_eq!(
        build_outputs(
            &bare_renderer(),
            &pipeline(json!({
                "reference": "$a.output.n",
                "literal": "plain",
                "constant": "${{ 1 }}",
                "mixed": "a ${{ 1 }}",
            })),
            &context,
        ),
        Ok(object(json!({
            "reference": "42",
            "literal": "plain",
            "constant": 1,
            "mixed": "a ${{ 1 }}",
        })))
    );
    let unbound = build_outputs(
        &bare_renderer(),
        &pipeline(json!({"x": "${{ a.output.n }}"})),
        &context,
    );
    assert!(
        matches!(&unbound, Err(RenderFailure::Expression(_))),
        "{unbound:?}"
    );
}

/// pipeline_executor_outputs.py:9-32; test_pipeline_output_coercion.py and
/// test_pipeline_executor_outputs.py:183-221.
#[test]
fn coerce_rendered_value_maps_stripped_literals() {
    let cases = [
        ("False", json!(false)),
        ("True", json!(true)),
        ("false", json!(false)),
        ("FALSE", json!(false)),
        ("TRUE", json!(true)),
        (" False ", json!(false)),
        ("  true  ", json!(true)),
        ("None", Value::Null),
        ("none", Value::Null),
        ("  none  ", Value::Null),
        ("null", json!("null")),
        ("Null", json!("Null")),
        ("42", json!(42)),
        ("-1", json!(-1)),
        ("0", json!(0)),
        (" 5 ", json!(5)),
        ("3.25", json!(3.25)),
        ("-0.5", json!(-0.5)),
        ("hello", json!("hello")),
        ("hello world", json!("hello world")),
        ("", json!("")),
        ("  ", json!("  ")),
    ];
    for (text, expected) in cases {
        let coerced = coerce_rendered_value(json!(text));
        assert_eq!(coerced, expected, "{text:?}");
        assert_eq!(coerced.is_f64(), expected.is_f64(), "{text:?} float-ness");
    }
}

/// pipeline_executor_outputs.py:15-16.
#[test]
fn coerce_rendered_value_passes_non_strings_through() {
    for value in [
        json!(42),
        json!(false),
        Value::Null,
        json!([1, 2]),
        json!({"a": "1"}),
    ] {
        assert_eq!(coerce_rendered_value(value.clone()), value);
    }
}

/// pipeline_inputs.py:19-24; test_pipeline_inputs.py:30-37: undeclared keys are refused,
/// naming the sorted declared inputs and the sorted refused keys.
#[test]
fn strict_pipeline_refuses_unknown_keys_and_names_the_flat_keys() {
    let refusal = input_refusal(
        &strict_pipeline(true),
        &object(json!({"task": "#1", "zeta": 1, "launch_defaults": {"writer_model": "m"}})),
    );

    assert_eq!(
        refusal.as_deref(),
        Some(
            "pipeline 'synthetic-strict' takes flat inputs city, settings, task, writer_model; \
             refused: launch_defaults, zeta"
        )
    );
}

/// pipeline_inputs.py:19-24: a strict pipeline with no declared inputs refuses any key.
#[test]
fn strict_pipeline_without_inputs_refuses_every_key() {
    let definition = json!({"name": "synthetic-empty", "strict_inputs": true, "inputs": {}});

    assert_eq!(
        input_refusal(&definition, &object(json!({"x": 1}))).as_deref(),
        Some("pipeline 'synthetic-empty' takes flat inputs ; refused: x")
    );
    assert_eq!(input_refusal(&definition, &Map::new()), None);
}

/// pipeline_inputs.py:25-29; test_pipeline_inputs.py:40-44: the first nested value given for a
/// string input, in input order, is refused; unknown keys are refused first.
#[test]
fn strict_pipeline_refuses_a_nested_value_for_a_string_input() {
    let definition = strict_pipeline(true);

    assert_eq!(
        input_refusal(
            &definition,
            &object(json!({"task": "#1", "writer_model": {"model": "m"}})),
        )
        .as_deref(),
        Some("pipeline 'synthetic-strict' input 'writer_model' takes a string, not a nested value")
    );
    assert_eq!(
        input_refusal(
            &definition,
            &object(json!({"writer_model": ["m"], "task": {"nested": true}})),
        )
        .as_deref(),
        Some("pipeline 'synthetic-strict' input 'writer_model' takes a string, not a nested value")
    );
    assert_eq!(
        input_refusal(
            &definition,
            &object(json!({"task": {"nested": true}, "extra": 1})),
        )
        .as_deref(),
        Some(
            "pipeline 'synthetic-strict' takes flat inputs city, settings, task, writer_model; \
             refused: extra"
        )
    );
}

/// pipeline_inputs.py:17-18, 25-30; test_pipeline_inputs.py:47-51: flat inputs, nested
/// values for non-string inputs and any lenient inputs are accepted.
#[test]
fn accepted_inputs_return_no_refusal() {
    let definition = strict_pipeline(true);

    assert!(
        input_refusal(&definition, &object(json!({"extra": 1}))).is_some(),
        "the strict pipeline refuses an undeclared key"
    );
    for inputs in [
        json!({"task": "#1", "writer_model": null}),
        json!({"task": "#1", "settings": {"nested": [1]}, "city": ["a"]}),
        json!({}),
    ] {
        assert_eq!(
            input_refusal(&definition, &object(inputs.clone())),
            None,
            "{inputs}"
        );
    }
    assert_eq!(
        input_refusal(
            &strict_pipeline(false),
            &object(json!({"task": {"nested": true}, "extra": 1})),
        ),
        None
    );
}
