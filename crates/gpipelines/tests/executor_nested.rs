//! `invoke_pipeline` steps: child runs, their outputs and errors, nesting limits and the
//! pass-through of approvals and refusals. Pinned to
//! `src/gobby/workflows/pipeline_executor_steps.py:264-345`,
//! `src/gobby/workflows/pipeline_executor.py:273-302, 350-371, 815-833` and the Python tests
//! `tests/workflows/test_pipeline_executor_nested.py:40-671` and
//! `test_pipeline_executor_core.py:67`. Expected values were checked against live Python over
//! in-memory fakes (`p3probe/probe_handlers.py`, the `nested-*` cases).

mod executor_support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use gobby_pipelines::executions::{ExecutionStatus, ExecutionStore};
use gobby_pipelines::executor::{ExecuteRequest, PipelineConfig};
use serde_json::{Value, json};

use executor_support::{
    CALLER, Events, Fixture, Gate, Hook, Loader, PROJECT, Runner, exit, object, outcome, pipeline,
    row, summary,
};

fn child() -> Value {
    pipeline(json!({
        "name": "synthetic-child",
        "inputs": {"who": {"default": "nobody"}},
        "steps": [{"id": "inner", "exec": "tool ${{ inputs.who }}"}],
        "outputs": {"echo": "${{ inputs.who }}"},
    }))
}

fn parent(invoke: Value) -> Value {
    pipeline(json!({
        "name": "synthetic-parent",
        "inputs": {"who": {"default": "parent"}},
        "steps": [{"id": "call", "invoke_pipeline": invoke}],
    }))
}

fn request(definition: Value) -> ExecuteRequest {
    ExecuteRequest::new(
        definition,
        object(json!({})),
        PROJECT,
        gobby_core::mcp::LauncherScope::unbound(),
    )
}

/// `(pipeline_name, status, outputs_json)` of every execution row, oldest first.
fn runs(fx: &Fixture) -> Vec<(String, &'static str, Option<Value>)> {
    fx.executions()
        .into_iter()
        .map(|run| (run.pipeline_name, run.status.as_str(), run.outputs_json))
        .collect()
}

/// steps.py:264-332; test_pipeline_executor_nested.py:40-120: the child runs with the
/// parent's inputs, its own row and the parent's session, and its outputs surface in the
/// parent step's output.
#[test]
fn nested_pipeline_runs_child_and_surfaces_outputs() {
    let Some(fx) = Fixture::new() else { return };
    let loader = Loader::with(&[child()]);
    let runner = Runner::new();
    let executor = fx
        .executor(runner.clone(), Gate::open())
        .with_loader(loader.clone());
    let mut call = request(parent(json!("synthetic-child")));
    call.session_id = Some(CALLER);
    let result = fx.run(executor.execute(call));
    assert_eq!(outcome(&result), "ok:completed");
    assert_eq!(runner.commands(), vec!["tool parent"]);
    assert_eq!(
        loader.requested(),
        vec![("synthetic-child".to_owned(), PROJECT)]
    );
    let rows = fx.executions();
    assert_eq!(rows.len(), 2);
    let (outer, inner) = (&rows[0], &rows[1]);
    assert_eq!(
        fx.steps(outer.id)[0].output_json,
        Some(json!({
            "pipeline": "synthetic-child",
            "execution_id": inner.id.to_string(),
            "status": "completed",
            "output": {"echo": "parent"},
        }))
    );
    assert_eq!(inner.pipeline_name, "synthetic-child");
    assert_eq!(inner.status, ExecutionStatus::Completed);
    assert_eq!(inner.session_id, Some(CALLER));
    assert_eq!(inner.parent_execution_id, Some(outer.id));
    assert_eq!(
        inner.inputs_json,
        Some(json!({"who": "parent", "session_id": CALLER.to_string()}))
    );
}

/// steps.py:281-287, 300-304 (probe `invoke {'name': ...}`): a dict without `arguments`
/// inherits the parent's inputs; a dict without `name` looks up the empty name.
#[test]
fn dict_form_defaults_inherit_inputs_and_empty_name() {
    let Some(fx) = Fixture::new() else { return };
    let loader = Loader::with(&[child()]);
    let runner = Runner::new();
    let executor = fx
        .executor(runner.clone(), Gate::open())
        .with_loader(loader.clone());
    let inherited = fx.run(executor.execute(request(parent(json!({"name": "synthetic-child"})))));
    assert_eq!(outcome(&inherited), "ok:completed");
    assert_eq!(runner.commands(), vec!["tool parent"]);
    let unnamed = fx.run(executor.execute(request(parent(json!({"arguments": {"who": "x"}})))));
    assert_eq!(
        outcome(&unnamed),
        "err:StepFailed:Step 'call' failed: Pipeline '' not found"
    );
    assert_eq!(
        loader.requested(),
        vec![
            ("synthetic-child".to_owned(), PROJECT),
            (String::new(), PROJECT)
        ]
    );
}

/// steps.py:281-287, 300-304; test_pipeline_executor_nested.py:249-391: the dict form passes
/// its `arguments` as the child's inputs instead of the parent's.
#[test]
fn dict_form_passes_explicit_arguments() {
    let Some(fx) = Fixture::new() else { return };
    let runner = Runner::new();
    let executor = fx
        .executor(runner.clone(), Gate::open())
        .with_loader(Loader::with(&[child()]));
    let invoke = json!({"name": "synthetic-child", "arguments": {"who": "arg"}});
    let result = fx.run(executor.execute(request(parent(invoke))));
    assert_eq!(outcome(&result), "ok:completed");
    assert_eq!(runner.commands(), vec!["tool arg"]);
    let rows = fx.executions();
    assert_eq!(rows[1].inputs_json, Some(json!({"who": "arg"})));
    assert_eq!(
        fx.steps(rows[0].id)[0]
            .output_json
            .as_ref()
            .map(|output| output["output"].clone()),
        Some(json!({"echo": "arg"}))
    );
}

/// steps.py:296-298, 340-345, pipeline_executor.py:705-715: a missing child is a step error
/// result, then the prefixed step failure.
#[test]
fn missing_child_fails_parent_with_prefixed_error() {
    let Some(fx) = Fixture::new() else { return };
    let executor = fx
        .executor(Runner::new(), Gate::open())
        .with_loader(Loader::with(&[]));
    let result = fx.run(executor.execute(request(parent(json!("synthetic-absent")))));
    let raw = "Pipeline 'synthetic-absent' not found";
    let error = format!("Step 'call' failed: {raw}");
    assert_eq!(outcome(&result), format!("err:StepFailed:{error}"));
    let rows = fx.executions();
    assert_eq!(rows.len(), 1);
    let steps = fx.steps(rows[0].id);
    assert_eq!(summary(&steps), vec![row("call", "failed", Some(&error))]);
    assert_eq!(
        steps[0].output_json,
        Some(json!({"pipeline": "synthetic-absent", "error": raw}))
    );
}

/// steps.py:290-291 (outside the try): without a loader the RuntimeError fails the step and
/// the run with no `Step 'X' failed` prefix and no output.
#[test]
fn missing_loader_fails_parent_without_prefix() {
    let Some(fx) = Fixture::new() else { return };
    let executor = fx.executor(Runner::new(), Gate::open());
    let result = fx.run(executor.execute(request(parent(json!("synthetic-child")))));
    let error = "No loader configured for nested pipeline execution";
    assert_eq!(outcome(&result), format!("err:Runtime:{error}"));
    let rows = fx.executions();
    assert_eq!(rows.len(), 1);
    let steps = fx.steps(rows[0].id);
    assert_eq!(summary(&steps), vec![row("call", "failed", Some(error))]);
    assert_eq!(steps[0].output_json, None);
    assert_eq!(rows[0].outputs_json, Some(json!({"error": error})));
}

/// steps.py:340-345; test_pipeline_executor_nested.py:204: a failed child fails its own row,
/// then the parent step with the child's error text.
#[test]
fn child_step_failure_fails_parent() {
    let Some(fx) = Fixture::new() else { return };
    let runner = Runner::with(&[("tool parent", exit(4, "", "inner bad"))]);
    let executor = fx
        .executor(runner, Gate::open())
        .with_loader(Loader::with(&[child()]));
    let result = fx.run(executor.execute(request(parent(json!("synthetic-child")))));
    let inner = "Step 'inner' failed with exit code 4: inner bad";
    let outer = format!("Step 'call' failed: {inner}");
    assert_eq!(outcome(&result), format!("err:StepFailed:{outer}"));
    assert_eq!(
        runs(&fx),
        vec![
            (
                "synthetic-parent".to_owned(),
                "failed",
                Some(json!({"error": outer}))
            ),
            (
                "synthetic-child".to_owned(),
                "failed",
                Some(json!({"error": inner}))
            ),
        ]
    );
    let rows = fx.executions();
    let steps = fx.steps(rows[0].id);
    assert_eq!(summary(&steps), vec![row("call", "failed", Some(&outer))]);
    assert_eq!(
        steps[0].output_json,
        Some(json!({"pipeline": "synthetic-child", "error": inner}))
    );
    assert_eq!(
        summary(&fx.steps(rows[1].id)),
        vec![row("inner", "failed", Some(inner))]
    );
}

/// steps.py:340-345, pipeline_executor.py:331-332: a disabled child is refused inside the
/// nested try, so the parent step fails with the prefixed text and no child row exists.
#[test]
fn disabled_child_fails_parent_step() {
    let Some(fx) = Fixture::new() else { return };
    let mut disabled = child();
    disabled["enabled"] = json!(false);
    let executor = fx
        .executor(Runner::new(), Gate::open())
        .with_loader(Loader::with(&[disabled]));
    let result = fx.run(executor.execute(request(parent(json!("synthetic-child")))));
    assert_eq!(
        outcome(&result),
        "err:StepFailed:Step 'call' failed: Pipeline 'synthetic-child' is disabled"
    );
    assert_eq!(fx.execution_count(), 1);
}

/// pipeline_executor.py:358-369; test_pipeline_executor_nested.py:587-671: parent -> child
/// -> parent is a cycle; each level wraps the error once more.
#[test]
fn cycle_through_nesting_fails_every_level() {
    let Some(fx) = Fixture::new() else { return };
    let back = pipeline(json!({
        "name": "synthetic-child",
        "steps": [{"id": "back", "invoke_pipeline": "synthetic-parent"}],
    }));
    let outer = parent(json!("synthetic-child"));
    let executor = fx
        .executor(Runner::new(), Gate::open())
        .with_loader(Loader::with(&[back, outer.clone()]));
    let result = fx.run(executor.execute(request(outer)));
    let cycle = "Pipeline cycle detected: 'synthetic-parent' is already in the call stack \
                 ['synthetic-child', 'synthetic-parent'].";
    let inner = format!("Step 'back' failed: {cycle}");
    let top = format!("Step 'call' failed: {inner}");
    assert_eq!(outcome(&result), format!("err:StepFailed:{top}"));
    assert_eq!(
        runs(&fx),
        vec![
            (
                "synthetic-parent".to_owned(),
                "failed",
                Some(json!({"error": top}))
            ),
            (
                "synthetic-child".to_owned(),
                "failed",
                Some(json!({"error": inner}))
            ),
        ]
    );
}

/// pipeline_executor.py:360-362; test_pipeline_executor_nested.py:587-671: a pipeline may
/// invoke itself; a condition ends the recursion.
#[test]
fn self_recursion_completes_until_its_condition_fails() {
    let Some(fx) = Fixture::new() else { return };
    let recursive = pipeline(json!({
        "name": "synthetic-self",
        "inputs": {"n": {"default": 0}},
        "steps": [{
            "id": "again",
            "condition": "inputs.n < 2",
            "invoke_pipeline": {"name": "synthetic-self", "arguments": {"n": "${{ inputs.n + 1 }}"}},
        }],
    }));
    let executor = fx
        .executor(Runner::new(), Gate::open())
        .with_loader(Loader::with(std::slice::from_ref(&recursive)));
    let result = fx.run(executor.execute(request(recursive)));
    assert_eq!(outcome(&result), "ok:completed");
    let statuses: Vec<Vec<&str>> = fx
        .executions()
        .iter()
        .map(|run| {
            fx.steps(run.id)
                .iter()
                .map(|step| step.status.as_str())
                .collect()
        })
        .collect();
    assert_eq!(
        statuses,
        vec![vec!["completed"], vec!["completed"], vec!["skipped"]]
    );
}

/// pipeline_executor.py:273-302, 350-356; test_pipeline_executor_core.py:67,
/// test_pipeline_executor_nested.py:587-640: the settings are read once per top-level run and
/// nested runs share it, so a later settings change does not lift the depth limit mid-run.
#[test]
fn depth_limit_uses_one_config_epoch_for_nested_runs() {
    let Some(fx) = Fixture::new() else { return };
    let reads = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&reads);
    let source = Arc::new(move || {
        let limit = if counter.fetch_add(1, Ordering::SeqCst) == 0 {
            2
        } else {
            100
        };
        PipelineConfig {
            nesting_depth_limit: limit,
            ..PipelineConfig::default()
        }
    });
    let deep = pipeline(json!({
        "name": "synthetic-self",
        "steps": [{"id": "again", "invoke_pipeline": "synthetic-self"}],
    }));
    let executor = fx
        .executor(Runner::new(), Gate::open())
        .with_loader(Loader::with(std::slice::from_ref(&deep)))
        .with_config_source(source);
    let result = fx.run(executor.execute(request(deep)));
    let refusal = "Pipeline nesting depth limit exceeded (3 > 2). Pipeline 'synthetic-self' would \
                   exceed maximum recursion depth.";
    let level2 = format!("Step 'again' failed: {refusal}");
    let level1 = format!("Step 'again' failed: {level2}");
    let level0 = format!("Step 'again' failed: {level1}");
    assert_eq!(outcome(&result), format!("err:StepFailed:{level0}"));
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    let errors: Vec<Option<String>> = fx
        .executions()
        .iter()
        .map(|run| fx.steps(run.id)[0].error.clone())
        .collect();
    assert_eq!(errors, vec![Some(level0), Some(level1), Some(level2)]);
}

/// steps.py:338, pipeline_executor.py:815-817; test_pipeline_executor_nested.py:159: an
/// approval inside the child passes through both levels untouched.
#[test]
fn approval_required_passes_through_nested_runs() {
    let Some(fx) = Fixture::new() else { return };
    let executor = fx
        .executor(Runner::new(), Gate::requiring_approval("inner"))
        .with_loader(Loader::with(&[child()]));
    let result = fx.run(executor.execute(request(parent(json!("synthetic-child")))));
    let child_id = fx.executions().get(1).map(|run| run.id).unwrap_or_default();
    assert_eq!(
        outcome(&result),
        format!(
            "err:ApprovalRequired:Approval required for step 'inner' in execution \
             '{child_id}': needs a human"
        )
    );
    assert_eq!(
        runs(&fx),
        vec![
            ("synthetic-parent".to_owned(), "running", None),
            ("synthetic-child".to_owned(), "running", None),
        ]
    );
}

/// steps.py:338, pipeline_executor.py:827-860; test_pipeline_guard_refusal.py:73: a guard
/// refusal inside the child is re-raised, not wrapped, and fails both levels with its raw
/// text.
#[test]
fn step_refusal_passes_through_nested_runs_unwrapped() {
    let Some(fx) = Fixture::new() else { return };
    let executor = fx
        .executor(Runner::new(), Gate::refusing("inner"))
        .with_loader(Loader::with(&[child()]));
    let result = fx.run(executor.execute(request(parent(json!("synthetic-child")))));
    assert_eq!(outcome(&result), "err:StepRefusal:guard said no");
    let refused = Some(json!({"error": "guard said no"}));
    assert_eq!(
        runs(&fx),
        vec![
            ("synthetic-parent".to_owned(), "failed", refused.clone()),
            ("synthetic-child".to_owned(), "failed", refused),
        ]
    );
    let errors: Vec<_> = fx
        .executions()
        .iter()
        .flat_map(|run| summary(&fx.steps(run.id)))
        .collect();
    assert_eq!(
        errors,
        vec![
            row("call", "failed", Some("guard said no")),
            row("inner", "failed", Some("guard said no")),
        ]
    );
}

/// steps.py:310-313: a child that ends cancelled fails the parent step.
#[test]
fn cancelled_child_fails_parent_step() {
    let Some(fx) = Fixture::new() else { return };
    let pool = fx.pool();
    let started = Arc::new(AtomicUsize::new(0));
    let cancel_second: Hook = Arc::new(move |execution_id| {
        let store = ExecutionStore::new(Arc::clone(&pool), Some(PROJECT));
        let nth = started.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            if nth == 1 {
                store
                    .update_execution_status(execution_id, ExecutionStatus::Cancelled, None, None)
                    .await
                    .expect("cancel child");
            }
        })
    });
    let runner = Runner::new();
    let executor = fx
        .executor(runner.clone(), Gate::open())
        .with_loader(Loader::with(&[child()]))
        .with_events(Events::hooked("pipeline_started", cancel_second));
    let result = fx.run(executor.execute(request(parent(json!("synthetic-child")))));
    let error = "Step 'call' failed: Nested pipeline 'synthetic-child' finished with status \
                 cancelled";
    assert_eq!(outcome(&result), format!("err:StepFailed:{error}"));
    assert!(runner.commands().is_empty());
    assert_eq!(
        runs(&fx),
        vec![
            (
                "synthetic-parent".to_owned(),
                "failed",
                Some(json!({"error": error}))
            ),
            ("synthetic-child".to_owned(), "cancelled", None),
        ]
    );
}
