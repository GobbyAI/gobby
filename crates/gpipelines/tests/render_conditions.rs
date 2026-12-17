//! Step conditions, `project_file_exists` and pure expressions, pinned to
//! `src/gobby/workflows/pipeline/renderer.py:17-43, 269-272, 384-425` and the Python tests
//! `tests/workflows/test_pipeline_executor_conditions.py:16-170`,
//! `test_pipeline_report_conditions.py:16-114` and
//! `test_pipeline_executor_child_session.py:606-640`.

use std::fs;
use std::path::{Path, PathBuf};

use gobby_pipelines::render::{StepRenderer, project_file_exists};
use serde_json::{Map, Value, json};

const TODAY: &str = "2026-03-04";
const REPORT_CONDITION: &str = "${{ project_file_exists('reports/digest-' + today + '.md') }}";

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

fn renderer() -> StepRenderer {
    StepRenderer::new(None)
        .with_env(vec![("PATH".to_owned(), "/usr/bin".to_owned())])
        .with_today(TODAY)
}

fn strict() -> StepRenderer {
    renderer().with_strict_conditions(true)
}

/// A normalized exec step (model.rs `normalize_step` defaults) with `condition`.
fn conditioned(condition: Value) -> Value {
    json!({
        "id": "gated", "exec": "true", "prompt": null, "invoke_pipeline": null, "mcp": null,
        "wait": null, "condition": condition, "approval": null, "tools": [], "input": null,
        "timeout_seconds": null,
    })
}

/// A fresh directory under the cargo test scratch area, holding `checkout/reports`.
fn scratch(name: &str) -> PathBuf {
    let base = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("render-conditions-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(base.join("checkout").join("reports")).expect("create scratch checkout");
    base
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn run(renderer: &StepRenderer, condition: &str, context: Value) -> Result<bool, String> {
    renderer
        .should_run_step(&conditioned(json!(condition)), &object(context))
        .map_err(|error| error.to_string())
}

/// renderer.py:386-388; test_pipeline_executor_conditions.py:19-37: no condition runs.
#[test]
fn a_step_without_a_condition_runs() {
    let context = object(json!({"inputs": {}, "steps": {}}));

    assert_eq!(
        renderer().should_run_step(&conditioned(Value::Null), &context),
        Ok(true)
    );
    assert_eq!(
        renderer().should_run_step(&conditioned(json!("")), &context),
        Ok(true)
    );
}

/// renderer.py:390-394; test_pipeline_executor_conditions.py:39-77, 139-157.
#[test]
fn literal_conditions_with_and_without_the_wrapper() {
    let context = json!({"inputs": {}, "steps": {}});

    assert_eq!(run(&renderer(), "${{ True }}", context.clone()), Ok(true));
    assert_eq!(
        run(&renderer(), "  ${{ True }}  ", context.clone()),
        Ok(true)
    );
    assert_eq!(
        run(&renderer(), "${{\n  true\n}}", context.clone()),
        Ok(true)
    );
    assert_eq!(run(&renderer(), "${{ False }}", context.clone()), Ok(false));
    assert_eq!(run(&renderer(), "False", context), Ok(false));
}

/// test_pipeline_executor_conditions.py:79-137.
#[test]
fn conditions_read_inputs() {
    assert_eq!(
        run(
            &renderer(),
            "${{ inputs.get('mode') == 'deploy' }}",
            json!({"inputs": {"mode": "deploy"}, "steps": {}}),
        ),
        Ok(true)
    );
    assert_eq!(
        run(
            &renderer(),
            "${{ inputs.get('count', 0) >= 5 }}",
            json!({"inputs": {"count": 3}, "steps": {}}),
        ),
        Ok(false)
    );
    assert_eq!(
        run(
            &renderer(),
            "${{ inputs.get('command') }}",
            json!({"inputs": {"command": null}, "steps": {}}),
        ),
        Ok(false)
    );
}

/// renderer.py:399-409; test_pipeline_executor_child_session.py:606-640.
#[test]
fn conditions_read_session_and_project_fields() {
    let context = json!({
        "inputs": {},
        "steps": {},
        "session_id": "child-abc",
        "parent_session_id": "parent-789",
        "project_id": "project-1",
        "project_path": "/synthetic/checkout",
        "current_branch": "synthetic-branch",
        "invocation_id": "invocation-1",
    });

    assert_eq!(
        run(
            &renderer(),
            "${{ parent_session_id == 'parent-789' and session_id == 'child-abc' }}",
            context.clone(),
        ),
        Ok(true)
    );
    assert_eq!(
        run(
            &renderer(),
            concat!(
                "project_id == 'project-1' and project_path == '/synthetic/checkout' ",
                "and current_branch == 'synthetic-branch' and invocation_id == 'invocation-1'"
            ),
            context.clone(),
        ),
        Ok(true)
    );
    assert_eq!(
        run(&strict(), "${{ parent_session_id == 'wrong-id' }}", context),
        Ok(false)
    );
}

/// renderer.py:408: conditions see the injected host-local day.
#[test]
fn conditions_read_today() {
    assert_eq!(
        run(&renderer(), "today == '2026-03-04'", json!({})),
        Ok(true)
    );
    assert_eq!(
        run(&renderer(), "today == '1999-01-01'", json!({})),
        Ok(false)
    );
}

/// renderer.py:410-413: step ids flatten to top-level names unless reserved.
#[test]
fn conditions_flatten_step_ids_except_reserved_keys() {
    let context = json!({
        "inputs": {"real": true},
        "steps": {"alpha": {"output": {"ok": true}}, "inputs": {"output": true}},
    });

    assert_eq!(
        run(&renderer(), "alpha.output.ok", context.clone()),
        Ok(true)
    );
    assert_eq!(
        run(
            &renderer(),
            "steps.alpha.output.ok and inputs.real",
            context.clone()
        ),
        Ok(true)
    );
    assert_eq!(
        run(&renderer(), "inputs.output", context.clone()),
        Ok(false)
    );
    assert!(run(&strict(), "inputs.output", context).is_err());
}

/// renderer.py:420-425 and safe_evaluator.py:320-335: a missing key fails closed, or is an
/// error naming the step with strict conditions.
#[test]
fn a_missing_key_skips_or_fails_strictly() {
    let context = json!({"steps": {"a": {"output": {}}}});

    let strict_result = run(&strict(), "steps.a.output.z", context.clone());
    assert!(
        matches!(&strict_result, Err(message)
            if message.starts_with("Condition evaluation failed for step gated: ")),
        "{strict_result:?}"
    );
    assert_eq!(run(&renderer(), "steps.a.output.z", context), Ok(false));
}

/// test_pipeline_executor_conditions.py:119-137: an undefined (null) step output is falsy.
#[test]
fn a_null_step_output_is_false() {
    assert_eq!(
        run(
            &renderer(),
            "${{ a.output }}",
            json!({"steps": {"a": {"output": {"ok": 1}}}}),
        ),
        Ok(true)
    );
    assert_eq!(
        run(
            &renderer(),
            "${{ a.output }}",
            json!({"steps": {"a": {"output": null}}}),
        ),
        Ok(false)
    );
}

/// renderer.py:392-394: two wrappers are one expression that does not parse.
#[test]
fn two_wrappers_are_one_unparsable_condition() {
    let condition = "${{ inputs.a }} and ${{ inputs.b }}";
    let context = json!({"inputs": {"a": true, "b": true}});

    assert!(run(&strict(), condition, context.clone()).is_err());
    assert_eq!(run(&renderer(), condition, context), Ok(false));
}

/// renderer.py:18-25, 414-417: the pipeline helpers and `project_file_exists` only.
#[test]
fn conditions_admit_only_the_pipeline_helpers() {
    assert_eq!(
        run(
            &strict(),
            "str(1) == '1' and int('2') == 2 and bool(1) and any([0, 1]) and all([1]) and len('ab') == 2",
            json!({}),
        ),
        Ok(true)
    );
    for condition in ["list([1])", "isinstance(1, int)", "dict()", "open('x')"] {
        assert!(run(&strict(), condition, json!({})).is_err(), "{condition}");
    }
}

/// renderer.py:399-409 (confinement pin): the condition scope has no environment and no
/// `_string_inputs`.
#[test]
fn conditions_cannot_read_the_environment() {
    let context = json!({"inputs": {"flag": true}, "_string_inputs": ["flag"]});

    assert_eq!(run(&strict(), "inputs.flag", context.clone()), Ok(true));
    assert!(run(&strict(), "env", context.clone()).is_err());
    assert!(run(&strict(), "_string_inputs", context.clone()).is_err());
    assert_eq!(run(&renderer(), "env", context), Ok(false));
}

/// renderer.py:33-43: only a regular file under the resolved checkout counts.
#[test]
fn project_file_exists_is_confined_to_the_checkout() {
    let base = scratch("confined");
    let root = base.join("checkout");
    fs::create_dir_all(root.join("sub")).expect("create sub directory");
    fs::write(root.join("f.md"), "inside\n").expect("write inside file");
    fs::write(base.join("outside.md"), "outside\n").expect("write outside file");
    let root_text = text(&root);
    let project = Some(root_text.as_str());

    for relative in ["f.md", "sub/../f.md", "./f.md", "f.md/"] {
        assert!(project_file_exists(project, relative), "{relative}");
    }
    let absolute_inside = text(&root.join("f.md"));
    for relative in [
        "sub",
        "missing.md",
        "../outside.md",
        "sub/../../outside.md",
        absolute_inside.as_str(),
        "",
    ] {
        assert!(!project_file_exists(project, relative), "{relative}");
    }
    assert!(!project_file_exists(None, "f.md"));
    assert!(!project_file_exists(Some(""), "f.md"));
}

/// renderer.py:40-41: symlinks resolve first, so one leaving the checkout is refused and one
/// staying inside counts.
#[cfg(unix)]
#[test]
fn project_file_exists_resolves_symlinks() {
    let base = scratch("symlinks");
    let root = base.join("checkout");
    fs::write(root.join("target.md"), "inside\n").expect("write inside file");
    fs::write(base.join("outside.md"), "outside\n").expect("write outside file");
    std::os::unix::fs::symlink(root.join("target.md"), root.join("inner-link.md"))
        .expect("link inside");
    std::os::unix::fs::symlink(base.join("outside.md"), root.join("escape-link.md"))
        .expect("link outside");
    let root_text = text(&root);

    assert!(project_file_exists(
        Some(root_text.as_str()),
        "inner-link.md"
    ));
    assert!(!project_file_exists(
        Some(root_text.as_str()),
        "escape-link.md"
    ));
}

/// test_pipeline_report_conditions.py:63-82: today's report runs the step; another day's or
/// a missing one does not.
#[test]
fn report_condition_follows_todays_file() {
    let base = scratch("report");
    let root = base.join("checkout");
    let context = json!({"inputs": {}, "steps": {}, "project_path": text(&root)});

    fs::write(root.join("reports").join("digest-1999-01-01.md"), "old\n").expect("write old");
    assert_eq!(
        run(&renderer(), REPORT_CONDITION, context.clone()),
        Ok(false)
    );
    fs::write(
        root.join("reports").join(format!("digest-{TODAY}.md")),
        "new\n",
    )
    .expect("write today");
    assert_eq!(run(&renderer(), REPORT_CONDITION, context), Ok(true));
}

/// test_pipeline_report_conditions.py:85-114 (confinement pin): no checkout, a non-string
/// checkout, an absolute path and every traversal answer false.
#[test]
fn report_condition_never_resolves_outside_the_checkout() {
    let base = scratch("escape");
    let root = base.join("checkout");
    fs::write(base.join("outside.md"), "outside\n").expect("write outside file");
    fs::write(root.join("inside.md"), "inside\n").expect("write inside file");
    let project = json!({"inputs": {}, "steps": {}, "project_path": text(&root)});

    assert_eq!(
        run(
            &renderer(),
            "project_file_exists('inside.md')",
            project.clone()
        ),
        Ok(true)
    );
    let absolute = text(&base.join("outside.md"));
    for relative in ["../outside.md", "../../outside.md", absolute.as_str(), ""] {
        let condition = format!("${{{{ project_file_exists('{relative}') }}}}");
        assert_eq!(
            run(&renderer(), &condition, project.clone()),
            Ok(false),
            "{relative}"
        );
    }
    for context in [
        json!({"inputs": {}, "steps": {}, "project_path": null}),
        json!({"inputs": {}, "steps": {}, "project_path": 5}),
        json!({"inputs": {}, "steps": {}}),
    ] {
        assert_eq!(
            run(&renderer(), "project_file_exists('inside.md')", context),
            Ok(false)
        );
    }
}

/// renderer.py:269-272 and pipeline_executor_outputs tests: pure expressions return native
/// values with the pipeline helpers, and never see `project_file_exists`.
#[test]
fn resolve_expression_returns_native_values() {
    let context = object(json!({
        "inputs": {},
        "steps": {
            "scan": {"output": {"tasks": ["t1", "t2", "t3"]}},
            "check": {"output": {"agents": [{"provider": "codex"}, {"provider": "claude"}]}},
        },
    }));
    let renderer = renderer();
    let cases = [
        ("len(steps.scan.output.tasks)", json!(3)),
        ("len(steps.scan.output.tasks) > 0", json!(true)),
        (
            "len(steps.scan.output.tasks) if steps.scan.output else 0",
            json!(3),
        ),
        (
            "any(a.get('provider') == 'claude' for a in steps.check.output.agents)",
            json!(true),
        ),
        (
            "all(a.get('provider') == 'claude' for a in steps.check.output.agents)",
            json!(false),
        ),
        ("steps.scan.output", json!({"tasks": ["t1", "t2", "t3"]})),
        ("none", Value::Null),
    ];
    for (expression, expected) in cases {
        assert_eq!(
            renderer.resolve_expression(expression, &context),
            Ok(expected),
            "{expression}"
        );
    }
    for expression in [
        "project_file_exists('x')",
        "list([1])",
        "steps.missing",
        "1 +",
    ] {
        assert!(
            renderer.resolve_expression(expression, &context).is_err(),
            "{expression}"
        );
    }
}
