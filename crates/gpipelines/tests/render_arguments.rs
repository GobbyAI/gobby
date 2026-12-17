//! String rendering, argument coercion, MCP argument rendering and step rendering, pinned to
//! `src/gobby/workflows/pipeline/renderer.py:163-350` and the Python tests
//! `tests/workflows/test_pipeline_renderer.py:84-159`, `test_pipeline_input_types.py:16-65`
//! and `test_mcp_step.py` (render_step cases).

use std::sync::Arc;

use gobby_pipelines::render::{
    ArgumentOptions, RenderFailure, StepRenderCause, StepRenderer, coerce_value,
};
use gobby_workflows::templates::{RenderError, Templates};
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

fn dropping() -> ArgumentOptions {
    ArgumentOptions {
        drop_none: true,
        ..ArgumentOptions::default()
    }
}

/// A normalized step (model.rs `normalize_step` defaults) with `fields` laid over it.
fn step(fields: Value) -> Value {
    let mut step = json!({
        "id": null, "exec": null, "prompt": null, "invoke_pipeline": null, "mcp": null,
        "wait": null, "condition": null, "approval": null, "tools": [], "input": null,
        "timeout_seconds": null,
    });
    if let (Some(base), Value::Object(fields)) = (step.as_object_mut(), fields) {
        base.extend(fields);
    }
    step
}

fn mcp(arguments: Value) -> Value {
    json!({
        "server": "synthetic-server",
        "tool": "synthetic-tool",
        "arguments": arguments,
        "on_refused": "fail",
    })
}

/// renderer.py:227-236: `${{ ... }}` becomes `{{ ... }}` across lines, then renders.
#[test]
fn render_string_rewrites_pipeline_delimiters() {
    let renderer = renderer();
    let context = object(json!({"inputs": {"name": "zed", "a": 1, "b": 2}}));

    assert_eq!(
        renderer.render_string("Hello ${{ inputs.name }}!", &context),
        Ok("Hello zed!".to_owned())
    );
    assert_eq!(
        renderer.render_string("{{ inputs.name }}", &context),
        Ok("zed".to_owned())
    );
    assert_eq!(
        renderer.render_string("${{\n  inputs.name\n}}", &context),
        Ok("zed".to_owned())
    );
    assert_eq!(
        renderer.render_string("${{ inputs.a }}-${{ inputs.b }}", &context),
        Ok("1-2".to_owned())
    );
    assert_eq!(renderer.render_string("", &context), Ok(String::new()));
}

/// renderer.py:229-230: without a template engine the text returns unchanged.
#[test]
fn render_string_without_engine_returns_source() {
    let context = object(json!({"inputs": {"name": "zed"}}));

    assert_eq!(
        bare_renderer().render_string("Hello ${{ inputs.name }}!", &context),
        Ok("Hello ${{ inputs.name }}!".to_owned())
    );
}

/// templates.py:94-110: the pipeline engine is strict about undefined names and refuses
/// sandbox escapes and mutation (test_templates.py:48-58).
#[test]
fn render_string_refuses_undefined_names_and_unsafe_access() {
    let renderer = renderer();
    let context = object(json!({"inputs": {"name": "zed"}}));

    for source in ["a ${{ inputs.missing }} b", "${{ nothere }}"] {
        let result = renderer.render_string(source, &context);
        assert!(
            matches!(
                &result,
                Err(RenderFailure::Template(RenderError::Undefined(_)))
            ),
            "{source}: {result:?}"
        );
    }
    for source in [
        "{{ inputs.update({'name': 'forged'}) }}",
        "{{ [].__class__.__mro__ }}",
    ] {
        let result = renderer.render_string(source, &context);
        assert!(
            matches!(&result, Err(RenderFailure::Template(_))),
            "{source}: {result:?}"
        );
    }
}

/// renderer.py:238-267: empty, boolean and null literals, then Python `int()` and `float()`.
#[test]
fn coerce_value_maps_rendered_literals() {
    let cases = [
        ("600", json!(600)),
        ("", Value::Null),
        ("true", json!(true)),
        ("TRUE", json!(true)),
        ("False", json!(false)),
        ("null", Value::Null),
        ("Null", Value::Null),
        ("NONE", Value::Null),
        ("none", Value::Null),
        ("-0", json!(0)),
        ("+5", json!(5)),
        ("003", json!(3)),
        (" 5 ", json!(5)),
        ("1_000", json!(1000)),
        ("0.75", json!(0.75)),
        ("1e3", json!(1000.0)),
        ("1.5\n", json!(1.5)),
        ("1_0.5", json!(10.5)),
        ("  true ", json!("  true ")),
        ("  ", json!("  ")),
        ("0x10", json!("0x10")),
        ("12abc", json!("12abc")),
        ("1__000", json!("1__000")),
        ("_1", json!("_1")),
        ("#18705", json!("#18705")),
        ("hello world", json!("hello world")),
    ];
    for (text, expected) in cases {
        let coerced = coerce_value(json!(text));
        assert_eq!(coerced, expected, "{text:?}");
        assert_eq!(coerced.is_f64(), expected.is_f64(), "{text:?} float-ness");
    }
}

/// renderer.py:258-261: Python `int()` accepts Unicode decimal digits.
#[test]
fn coerce_value_accepts_unicode_decimal_digits() {
    assert_eq!(coerce_value(json!("\u{663}")), json!(3));
}

/// renderer.py:244-245: non-strings pass through.
#[test]
fn coerce_value_passes_non_strings_through() {
    for value in [
        json!(42),
        json!(false),
        Value::Null,
        json!([1, "2"]),
        json!({"a": "600"}),
        json!(2.5),
    ] {
        assert_eq!(coerce_value(value.clone()), value);
    }
}

/// test_mcp_step.py pure-expression cases: lists, dicts and scalars keep their native type.
#[test]
fn pure_expression_arguments_keep_native_types() {
    let context = object(json!({
        "inputs": {"count": 42, "name": "test", "flag": true},
        "steps": {
            "execute": {"output": {"created": ["#9633", "#9634", "#9635"]}},
            "prev": {"output": {"settings": {"timeout": 600, "retries": 3}}},
        },
    }));
    let arguments = object(json!({
        "task_ids": "${{ steps.execute.output.created }}",
        "settings": "${{ steps.prev.output.settings }}",
        "count": "${{ inputs.count }}",
        "name": "${{ inputs.name }}",
        "flag": "${{ inputs.flag }}",
    }));

    assert_eq!(
        renderer().render_mcp_arguments(&arguments, &context, ArgumentOptions::default()),
        Ok(object(json!({
            "task_ids": ["#9633", "#9634", "#9635"],
            "settings": {"timeout": 600, "retries": 3},
            "count": 42,
            "name": "test",
            "flag": true,
        })))
    );
}

/// renderer.py:282-305: a pure expression, even padded, is coerced; a mixed string or bare
/// Jinja renders as text without coercion.
#[test]
fn pure_expressions_coerce_and_mixed_strings_render_as_text() {
    let context = object(json!({
        "inputs": {
            "task_title": "Fix bug #42", "wait_timeout": "600", "force": "true",
            "verbose": "false", "ratio": "0.75", "n": "7",
        },
        "steps": {"prev": {"output": {"ids": ["#1", "#2"]}}},
    }));
    let arguments = object(json!({
        "prompt": "Work on ${{ inputs.task_title }}",
        "timeout": "${{ inputs.wait_timeout }}",
        "force": "${{ inputs.force }}",
        "verbose": "${{ inputs.verbose }}",
        "ratio": "${{ inputs.ratio }}",
        "padded": "  ${{ inputs.n }}  ",
        "prefixed": "x${{ inputs.n }}",
        "jinja": "{{ inputs.n }}",
    }));

    let rendered =
        renderer().render_mcp_arguments(&arguments, &context, ArgumentOptions::default());

    assert_eq!(
        rendered,
        Ok(object(json!({
            "prompt": "Work on Fix bug #42",
            "timeout": 600,
            "force": true,
            "verbose": false,
            "ratio": 0.75,
            "padded": 7,
            "prefixed": "x7",
            "jinja": "7",
        })))
    );
    let listed = renderer().render_mcp_arguments(
        &object(json!({"prompt": "Process tasks: ${{ steps.prev.output.ids }}"})),
        &context,
        ArgumentOptions::default(),
    );
    assert!(
        matches!(&listed, Ok(map) if map.get("prompt")
            .and_then(Value::as_str)
            .is_some_and(|text| text.starts_with("Process tasks: "))),
        "{listed:?}"
    );
}

/// renderer.py:306-309, 339-350; test_mcp_step.py nested case: dicts and lists render
/// recursively and drop_none strips only the top level.
#[test]
fn nested_dicts_and_lists_render_recursively() {
    let context = object(json!({"inputs": {"name": "test", "count": "5", "n": "7", "e": ""}}));
    let arguments = object(json!({
        "outer": {"inner_str": "${{ inputs.name }}", "inner_num": "${{ inputs.count }}"},
        "items": ["${{ inputs.n }}", 5, null, {"a": "${{ inputs.e }}"}, ["${{ inputs.count }}"]],
        "gone": "${{ inputs.e }}",
    }));

    assert_eq!(
        renderer().render_mcp_arguments(&arguments, &context, dropping()),
        Ok(object(json!({
            "outer": {"inner_str": "test", "inner_num": 5},
            "items": [7, 5, null, {"a": null}, [5]],
        })))
    );
}

/// renderer.py:322-336; test_pipeline_renderer.py:124-137.
#[test]
fn drop_none_strips_top_level_nulls_only_and_defaults_off() {
    let context = object(json!({"inputs": {"unset": ""}, "steps": {}}));
    let arguments = object(json!({
        "unset": "${{ inputs.unset }}",
        "payload": {"keep_null": null, "value": 1},
    }));

    assert_eq!(
        renderer().render_mcp_arguments(&arguments, &context, dropping()),
        Ok(object(json!({"payload": {"keep_null": null, "value": 1}})))
    );
    assert_eq!(
        renderer().render_mcp_arguments(&arguments, &context, ArgumentOptions::default()),
        Ok(object(
            json!({"unset": null, "payload": {"keep_null": null, "value": 1}})
        ))
    );
}

/// renderer.py:304, 317: with coercion off a pure expression keeps its rendered value.
#[test]
fn coerce_strings_off_keeps_expression_values() {
    let context = object(json!({"inputs": {"n": "7", "e": ""}}));
    let options = ArgumentOptions {
        coerce_strings: false,
        drop_none: false,
    };

    assert_eq!(
        renderer().render_mcp_arguments(
            &object(json!({"k": "${{ inputs.n }}", "e": "${{ inputs.e }}"})),
            &context,
            options,
        ),
        Ok(object(json!({"k": "7", "e": ""})))
    );
}

/// renderer.py:284-303; test_pipeline_input_types.py:16-33: a declared string input read as
/// `inputs.x` or `inputs['x']` keeps its text, also inside a list.
#[test]
fn declared_string_inputs_keep_their_text() {
    let renderer = renderer();
    for value in ["3", "003", "3.5", "true", "false", "null", "none", ""] {
        for expression in ["inputs.value", "inputs['value']", "inputs[\"value\"]"] {
            let original = step(json!({
                "id": "guard",
                "mcp": mcp(json!({
                    "value": format!("${{{{ {expression} }}}}"),
                    "nested": ["${{ inputs.value }}"],
                })),
            }));
            let context = object(json!({"inputs": {"value": value}, "_string_inputs": ["value"]}));

            let rendered = renderer.render_step(&original, &context);

            assert_eq!(
                rendered
                    .as_ref()
                    .ok()
                    .and_then(|rendered_step| rendered_step.pointer("/mcp/arguments")),
                Some(&json!({"value": value, "nested": [value]})),
                "{value:?} via {expression}"
            );
        }
    }
}

/// renderer.py:292-304: a declared string input is `str()`-ed (null stays null); a call such
/// as `inputs.get('n')` or a non-`inputs` root is coerced as usual.
#[test]
fn declared_string_inputs_stringify_only_direct_input_reads() {
    let context = object(json!({
        "inputs": {"n": 3, "b": true, "z": null, "s": "3"},
        "alpha": {"s": "3"},
        "_string_inputs": ["n", "b", "z", "s"],
    }));
    let arguments = object(json!({
        "n": "${{ inputs.n }}",
        "b": "${{ inputs['b'] }}",
        "z": "${{ inputs.z }}",
        "call": "${{ inputs.get('s') }}",
        "other_root": "${{ alpha.s }}",
    }));

    assert_eq!(
        renderer().render_mcp_arguments(&arguments, &context, ArgumentOptions::default()),
        Ok(object(json!({
            "n": "3",
            "b": "True",
            "z": null,
            "call": 3,
            "other_root": 3,
        })))
    );
}

/// test_pipeline_input_types.py:36-46: a multi-line pure expression parses normalized.
#[test]
fn multiline_pure_expression_uses_normalized_parser() {
    for (condition, expected) in [(true, "x"), (false, "y")] {
        let context = object(json!({
            "inputs": {"a": "x", "b": condition},
            "_string_inputs": ["a"],
        }));

        assert_eq!(
            renderer().render_mcp_arguments(
                &object(json!({"k": "${{ inputs.a\n  if inputs.b else \"y\" }}"})),
                &context,
                ArgumentOptions::default(),
            ),
            Ok(object(json!({"k": expected}))),
            "{condition}"
        );
    }
}

/// test_pipeline_input_types.py:49-65.
#[test]
fn declared_optional_string_and_untyped_values_keep_existing_semantics() {
    let context = object(json!({
        "inputs": {"optional": null, "untyped": "3"},
        "steps": {"count": {"output": "4"}},
        "_string_inputs": ["optional"],
    }));
    let arguments = object(json!({
        "optional": "${{ inputs.optional }}",
        "untyped": "${{ inputs.untyped }}",
        "output": "${{ steps.count.output }}",
    }));

    assert_eq!(
        renderer().render_mcp_arguments(&arguments, &context, dropping()),
        Ok(object(json!({"untyped": 3, "output": 4})))
    );
}

/// test_pipeline_renderer.py:140-159: a conditional pure expression reads a peer's output
/// only on the branch Python takes.
#[test]
fn seat_prompt_reads_a_peer_output_only_once_the_peer_is_launched() {
    let prompt = concat!(
        "${{ 'name ' + steps['beta'].output.get('child_session_id') ",
        "if 'beta' in steps.guard.output.launch ",
        "and steps['beta'].output.get('child_session_id') else 'not launched' }}"
    );
    let arguments = object(json!({"prompt": prompt}));
    let skipped = object(json!({
        "inputs": {},
        "steps": {"guard": {"output": {"launch": ["alpha"]}}, "beta": {"output": null}},
    }));
    let launched = object(json!({
        "inputs": {},
        "steps": {
            "guard": {"output": {"launch": ["beta"]}},
            "beta": {"output": {"child_session_id": "session-1"}},
        },
    }));

    assert_eq!(
        renderer().render_mcp_arguments(&arguments, &skipped, ArgumentOptions::default()),
        Ok(object(json!({"prompt": "not launched"})))
    );
    assert_eq!(
        renderer().render_mcp_arguments(&arguments, &launched, ArgumentOptions::default()),
        Ok(object(json!({"prompt": "name session-1"})))
    );
}

/// renderer.py:284 and safe_evaluator.py:171-179: a value that starts with `${{` and ends
/// with `}}` is one pure expression, so two templates in one value fail to parse, and a
/// missing key or a helper outside the pipeline set fails the render.
#[test]
fn pure_expression_failures_are_render_errors() {
    let context = object(json!({"inputs": {"n": "7", "name": "zed"}}));
    for value in [
        "${{ inputs.n }}-${{ inputs.name }}",
        "${{ inputs.missing }}",
        "${{ list([1]) }}",
        "${{ isinstance(1, int) }}",
        "${{ project_file_exists('x') }}",
    ] {
        let result = renderer().render_mcp_arguments(
            &object(json!({"k": value})),
            &context,
            ArgumentOptions::default(),
        );
        assert!(
            matches!(&result, Err(RenderFailure::Expression(_))),
            "{value}: {result:?}"
        );
    }
}

/// renderer.py:282-305 with no engine: pure expressions still evaluate, mixed strings stay.
#[test]
fn without_engine_pure_expressions_still_resolve() {
    let context = object(json!({"inputs": {"n": "7"}}));

    assert_eq!(
        bare_renderer().render_mcp_arguments(
            &object(json!({"k": "${{ inputs.n }}", "m": "a ${{ inputs.n }}"})),
            &context,
            ArgumentOptions::default(),
        ),
        Ok(object(json!({"k": 7, "m": "a ${{ inputs.n }}"})))
    );
}

/// renderer.py:195-198; test_pipeline_renderer.py:96-122.
#[test]
fn render_step_omits_unset_optional_mcp_arguments() {
    let original = step(json!({
        "id": "spawn_reviewer",
        "mcp": mcp(json!({
            "agent": "synthetic-definition",
            "task_id": "${{ inputs.task_id }}",
            "provider": "${{ inputs.provider }}",
            "model": "${{ inputs.model }}",
            "worktree_id": "${{ inputs.worktree_id }}",
        })),
    }));
    let context = object(json!({
        "inputs": {"task_id": "#18705", "provider": "codex", "model": "", "worktree_id": ""},
        "steps": {},
    }));

    assert_eq!(
        renderer().render_step(&original, &context),
        Ok(step(json!({
            "id": "spawn_reviewer",
            "mcp": mcp(json!({
                "agent": "synthetic-definition",
                "task_id": "#18705",
                "provider": "codex",
            })),
        })))
    );
}

/// renderer.py:183-190 and pipeline_models.py:68-84: exec renders and a template timeout is
/// rendered, coerced and revalidated into a float.
#[test]
fn render_step_renders_exec_and_timeout() {
    let original = step(json!({
        "id": "s",
        "exec": "echo ${{ inputs.n }}",
        "timeout_seconds": "${{ inputs.n }}",
    }));

    assert_eq!(
        renderer().render_step(&original, &object(json!({"inputs": {"n": "7"}}))),
        Ok(step(
            json!({"id": "s", "exec": "echo 7", "timeout_seconds": 7.0})
        ))
    );
}

/// renderer.py:186-190, 222-223: a rendered timeout that is not a positive number fails the
/// step.
#[test]
fn render_step_refuses_an_invalid_rendered_timeout() {
    let cases = [
        ("${{ 0 }}", json!({})),
        ("${{ inputs.t }}", json!({"inputs": {"t": "true"}})),
        ("${{ inputs.t }}", json!({"inputs": {"t": "-5"}})),
        ("${{ inputs.t }}", json!({"inputs": {"t": "soon"}})),
    ];
    for (timeout, context) in cases {
        let original = step(json!({"id": "s", "exec": "true", "timeout_seconds": timeout}));

        let result = renderer().render_step(&original, &object(context));

        assert!(
            matches!(&result, Err(error) if error.step_id == "s"
                && matches!(error.cause, StepRenderCause::Timeout(_))
                && error.to_string().starts_with("Failed to render step s: ")),
            "{timeout}: {result:?}"
        );
    }
}

/// renderer.py:192-193.
#[test]
fn render_step_renders_prompt() {
    let original = step(json!({"id": "s", "prompt": "hi ${{ inputs.name }} {{ inputs.n }}"}));

    assert_eq!(
        renderer().render_step(
            &original,
            &object(json!({"inputs": {"name": "zed", "n": "7"}}))
        ),
        Ok(step(json!({"id": "s", "prompt": "hi zed 7"})))
    );
}

/// renderer.py:200-215: an object invoke renders its name and its arguments without
/// coercion, dropping top-level nulls.
#[test]
fn render_step_renders_invoke_pipeline_object_without_coercion() {
    let original = step(json!({
        "id": "s",
        "invoke_pipeline": {
            "name": "p-${{ inputs.name }}",
            "arguments": {
                "n": "${{ inputs.n }}",
                "e": "${{ inputs.e }}",
                "z": "",
                "nested": {"q": "${{ inputs.n }}"},
            },
        },
    }));
    let context = object(json!({"inputs": {"n": "7", "name": "zed", "e": null}}));

    assert_eq!(
        renderer().render_step(&original, &context),
        Ok(step(json!({
            "id": "s",
            "invoke_pipeline": {
                "name": "p-zed",
                "arguments": {"n": "7", "z": "", "nested": {"q": "7"}},
            },
        })))
    );
}

/// renderer.py:200: a string invoke is not rendered.
#[test]
fn render_step_leaves_a_string_invoke_pipeline_unrendered() {
    let original = step(json!({"id": "s", "invoke_pipeline": "${{ inputs.name }}"}));

    assert_eq!(
        renderer().render_step(&original, &object(json!({"inputs": {"name": "zed"}}))),
        Ok(original)
    );
}

/// renderer.py:217-220.
#[test]
fn render_step_renders_wait_and_drops_unset() {
    let original = step(json!({
        "id": "s",
        "wait": {"run_id": "${{ inputs.n }}", "gone": "${{ inputs.e }}"},
    }));

    assert_eq!(
        renderer().render_step(&original, &object(json!({"inputs": {"n": "7", "e": ""}}))),
        Ok(step(json!({"id": "s", "wait": {"run_id": 7}})))
    );
}

/// test_pipeline_executor_child_session.py:585-604: session fields reach the render.
#[test]
fn render_step_sees_session_fields() {
    let original = step(json!({"id": "s", "exec": "${{ session_id }}/${{ parent_session_id }}"}));
    let context = object(json!({
        "inputs": {},
        "steps": {},
        "session_id": "child-123",
        "parent_session_id": "parent-456",
    }));

    assert_eq!(
        renderer().render_step(&original, &context),
        Ok(step(json!({"id": "s", "exec": "child-123/parent-456"})))
    );
}

/// renderer.py:222-223: a failed field names the step.
#[test]
fn render_step_failure_names_the_step() {
    let original = step(json!({"id": "s9", "exec": "echo ${{ inputs.missing }}"}));

    let result = renderer().render_step(&original, &object(json!({"inputs": {"n": "7"}})));

    assert!(
        matches!(&result, Err(error) if error.step_id == "s9"
            && matches!(error.cause, StepRenderCause::Render(RenderFailure::Template(_)))
            && error.to_string().starts_with("Failed to render step s9: ")),
        "{result:?}"
    );
}

/// renderer.py:173-174: without an engine the step returns unchanged, pure arguments too.
#[test]
fn render_step_without_engine_returns_step_unchanged() {
    let original = step(json!({
        "id": "s",
        "mcp": mcp(json!({"k": "${{ inputs.n }}", "e": "${{ inputs.e }}"})),
    }));

    assert_eq!(
        bare_renderer().render_step(&original, &object(json!({"inputs": {"n": "7", "e": ""}}))),
        Ok(original)
    );
}
