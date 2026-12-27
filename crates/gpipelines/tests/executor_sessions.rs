//! The run's sessions and project context: the top-level child session, the system-session
//! fallback, session ids injected into inputs, resume reuse, fail-open setup and the project
//! path and branch. Pinned to `src/gobby/workflows/pipeline_executor.py:430-554, 802`,
//! `src/gobby/workflows/pipeline_executor_events.py:81-105` and the Python tests
//! `tests/workflows/test_pipeline_executor_child_session.py:25-517`,
//! `test_pipeline_executor_core.py:155` and `test_pipeline_executor_outputs.py:376-422`.
//! Expected values were checked against live Python over in-memory fakes
//! (`p3probe/probe_lifecycle.py`, the `session*` and `nosession` cases).

mod executor_support;

use std::sync::Arc;

use gobby_pipelines::executions::ExecutionStatus;
use gobby_pipelines::executor::{ExecuteRequest, RegisterSession, SessionRecord};
use serde_json::{Map, Value, json};

use executor_support::{
    CALLER, CHILD, Fixture, Gate, Loader, ORIGIN, PROJECT, Project, Runner, SYSTEM, Sessions,
    object, outcome, pipeline,
};

fn simple() -> Value {
    pipeline(json!({"name": "synthetic-alpha", "steps": [{"id": "first", "exec": "tool one"}]}))
}

fn request(inputs: Value, session: Option<uuid::Uuid>) -> ExecuteRequest {
    let mut call = ExecuteRequest::new(
        simple(),
        object(inputs),
        PROJECT,
        gobby_core::mcp::LauncherScope::unbound(),
    );
    call.session_id = session;
    call
}

/// The first step row's `input_json` of execution `index` (oldest first), as an object.
fn first_context(fx: &Fixture, index: usize) -> Map<String, Value> {
    fx.executions()
        .get(index)
        .and_then(|run| fx.steps(run.id).into_iter().next())
        .and_then(|step| step.input_json)
        .map(object)
        .unwrap_or_default()
}

fn field(context: &Map<String, Value>, key: &str) -> Value {
    context.get(key).cloned().unwrap_or(Value::Null)
}

/// pipeline_executor.py:437-488, 540-554; test_pipeline_executor_child_session.py:25, 117,
/// 161: a top-level run registers a pipeline child session under the caller, persists it
/// on the execution, runs under it and closes it at the end.
#[test]
fn top_level_run_registers_and_closes_child_session() {
    let Some(fx) = Fixture::new() else { return };
    let sessions = Sessions::new();
    let executor = fx
        .executor(Runner::new(), Gate::open())
        .with_sessions(sessions.clone());
    let result = fx.run(executor.execute(request(json!({"x": 1}), Some(CALLER))));
    assert_eq!(outcome(&result), "ok:completed");
    let run = fx.executions().into_iter().next().expect("execution row");
    assert_eq!(
        sessions.registered(),
        vec![RegisterSession {
            external_id: format!("pipeline-{}", run.id),
            source: "pipeline".to_owned(),
            project_id: PROJECT,
            parent_session_id: CALLER,
            agent_depth: 0,
        }]
    );
    assert!(sessions.lookups().is_empty());
    assert_eq!(sessions.marked(), vec![CHILD]);
    assert_eq!(run.session_id, Some(CHILD));
    let context = first_context(&fx, 0);
    assert_eq!(field(&context, "session_id"), json!(CHILD.to_string()));
    assert_eq!(
        field(&context, "parent_session_id"),
        json!(CALLER.to_string())
    );
    assert_eq!(
        field(&context, "inputs"),
        json!({"x": 1, "parent_session_id": CALLER.to_string(), "session_id": CHILD.to_string()})
    );
    assert_eq!(sessions.closed(), vec![CHILD]);
}

/// pipeline_executor.py:433-437; test_pipeline_executor_child_session.py:447: without a
/// session manager the run keeps the caller's session and injects no parent.
#[test]
fn no_session_manager_keeps_caller_session() {
    let Some(fx) = Fixture::new() else { return };
    let executor = fx.executor(Runner::new(), Gate::open());
    let result = fx.run(executor.execute(request(json!({}), Some(CALLER))));
    assert_eq!(outcome(&result), "ok:completed");
    let context = first_context(&fx, 0);
    assert_eq!(field(&context, "session_id"), json!(CALLER.to_string()));
    assert_eq!(field(&context, "parent_session_id"), Value::Null);
    assert_eq!(
        field(&context, "inputs"),
        json!({"session_id": CALLER.to_string()})
    );
    assert_eq!(
        fx.executions().first().and_then(|run| run.session_id),
        Some(CALLER)
    );
}

/// pipeline_executor.py:431-434; test_pipeline_executor_child_session.py:482 (probe
/// `nosession`): with no caller the system session stands in, as the child's parent and,
/// without a session manager, as the run's session. The execution row keeps no session.
#[test]
fn system_session_stands_in_for_a_missing_caller() {
    let Some(fx) = Fixture::new() else { return };
    let sessions = Sessions::new();
    let with_manager = fx
        .executor(Runner::new(), Gate::open())
        .with_sessions(sessions.clone());
    let result = fx.run(with_manager.execute(request(json!({}), None)));
    assert_eq!(outcome(&result), "ok:completed");
    let parents: Vec<_> = sessions
        .registered()
        .iter()
        .map(|request| request.parent_session_id)
        .collect();
    assert_eq!(parents, vec![SYSTEM]);
    let without_manager = fx.executor(Runner::new(), Gate::open());
    let result = fx.run(without_manager.execute(request(json!({}), None)));
    assert_eq!(outcome(&result), "ok:completed");
    let context = first_context(&fx, 1);
    assert_eq!(field(&context, "session_id"), json!(SYSTEM.to_string()));
    assert_eq!(field(&context, "parent_session_id"), Value::Null);
    assert_eq!(fx.executions()[1].session_id, None);
}

/// pipeline_executor.py:515-519; test_pipeline_executor_child_session.py:364, 406 (probe
/// `session-explicit`): a caller `session_id` input is kept, while a falsy
/// `parent_session_id` input is replaced.
#[test]
fn explicit_session_input_is_kept_and_falsy_parent_replaced() {
    let Some(fx) = Fixture::new() else { return };
    let executor = fx
        .executor(Runner::new(), Gate::open())
        .with_sessions(Sessions::new());
    let inputs = json!({"session_id": "explicit", "parent_session_id": ""});
    let result = fx.run(executor.execute(request(inputs, Some(CALLER))));
    assert_eq!(outcome(&result), "ok:completed");
    assert_eq!(
        field(&first_context(&fx, 0), "inputs"),
        json!({"session_id": "explicit", "parent_session_id": CALLER.to_string()})
    );
}

/// pipeline_executor.py:437 (`_depth == 0`); test_pipeline_executor_child_session.py:517: a
/// nested run registers no session of its own and runs under the parent's child session.
#[test]
fn nested_run_inherits_the_pipeline_session() {
    let Some(fx) = Fixture::new() else { return };
    let inner = pipeline(json!({
        "name": "synthetic-child",
        "steps": [{"id": "inner", "exec": "tool inner"}],
    }));
    let outer = pipeline(json!({
        "name": "synthetic-parent",
        "steps": [{"id": "call", "invoke_pipeline": "synthetic-child"}],
    }));
    let sessions = Sessions::new();
    let executor = fx
        .executor(Runner::new(), Gate::open())
        .with_sessions(sessions.clone())
        .with_loader(Loader::with(&[inner]));
    let mut call = ExecuteRequest::new(
        outer,
        object(json!({})),
        PROJECT,
        gobby_core::mcp::LauncherScope::unbound(),
    );
    call.session_id = Some(CALLER);
    let result = fx.run(executor.execute(call));
    assert_eq!(outcome(&result), "ok:completed");
    assert_eq!(sessions.registered().len(), 1);
    let rows = fx.executions();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].session_id, Some(CHILD));
    let context = first_context(&fx, 1);
    assert_eq!(field(&context, "session_id"), json!(CHILD.to_string()));
    assert_eq!(
        field(&context, "parent_session_id"),
        json!(CALLER.to_string())
    );
    assert_eq!(sessions.closed(), vec![CHILD]);
}

/// pipeline_executor.py:441-453: a resume passes the child session as the caller; the
/// executor finds it by external id and registers under the session it was launched under.
#[test]
fn resume_registers_under_the_original_parent() {
    let Some(fx) = Fixture::new() else { return };
    let id = fx.seed_execution("synthetic-alpha", ExecutionStatus::Running);
    let sessions = Arc::new(Sessions {
        found: Some(SessionRecord {
            id: CHILD,
            parent_session_id: Some(ORIGIN),
        }),
        ..Sessions::default()
    });
    let executor = fx
        .executor(Runner::new(), Gate::open())
        .with_sessions(sessions.clone());
    let mut call = request(json!({}), Some(CHILD));
    call.execution_id = Some(id);
    let result = fx.run(executor.execute(call));
    assert_eq!(outcome(&result), "ok:completed");
    assert_eq!(
        sessions.lookups(),
        vec![(format!("pipeline-{id}"), PROJECT, "pipeline".to_owned())]
    );
    let parents: Vec<_> = sessions
        .registered()
        .iter()
        .map(|request| request.parent_session_id)
        .collect();
    assert_eq!(parents, vec![ORIGIN]);
}

/// pipeline_executor.py:489-495: a failed child-session setup is logged and the run keeps
/// the caller's session; nothing is closed.
#[test]
fn session_setup_failure_keeps_caller_session() {
    let Some(fx) = Fixture::new() else { return };
    let sessions = Arc::new(Sessions {
        fail_register: true,
        ..Sessions::default()
    });
    let executor = fx
        .executor(Runner::new(), Gate::open())
        .with_sessions(sessions.clone());
    let result = fx.run(executor.execute(request(json!({}), Some(CALLER))));
    assert_eq!(outcome(&result), "ok:completed");
    let context = first_context(&fx, 0);
    assert_eq!(field(&context, "session_id"), json!(CALLER.to_string()));
    assert_eq!(field(&context, "parent_session_id"), Value::Null);
    assert!(sessions.closed().is_empty());
    assert!(sessions.marked().is_empty());
    assert_eq!(
        fx.executions().first().and_then(|run| run.session_id),
        Some(CALLER)
    );
}

/// pipeline_executor.py:520-538; test_pipeline_executor_core.py:155: the project path comes
/// from the project context and the branch from its checkout; a missing branch is `main`.
#[test]
fn project_context_supplies_path_and_branch() {
    let Some(fx) = Fixture::new() else { return };
    let project = Project::new(Some("/synthetic/checkout"), Some("feature-x"));
    let executor = fx
        .executor(Runner::new(), Gate::open())
        .with_project_context(project.clone());
    let result = fx.run(executor.execute(request(json!({}), Some(CALLER))));
    assert_eq!(outcome(&result), "ok:completed");
    let context = first_context(&fx, 0);
    assert_eq!(
        field(&context, "project_path"),
        json!("/synthetic/checkout")
    );
    assert_eq!(field(&context, "current_branch"), json!("feature-x"));
    assert_eq!(
        *project.branch_queries.lock().unwrap(),
        vec!["/synthetic/checkout".to_owned()]
    );
    let fallback = fx
        .executor(Runner::new(), Gate::open())
        .with_project_context(Project::new(Some("/synthetic/checkout"), None));
    let result = fx.run(fallback.execute(request(json!({}), Some(CALLER))));
    assert_eq!(outcome(&result), "ok:completed");
    assert_eq!(
        field(&first_context(&fx, 1), "current_branch"),
        json!("main")
    );
}

/// pipeline_executor_events.py:81-105; test_pipeline_executor_outputs.py:376-422: only a
/// pipeline session that differs from the caller's is closed, and only with a session
/// manager.
#[test]
fn close_pipeline_session_closes_only_a_distinct_session() {
    let Some(fx) = Fixture::new() else { return };
    let sessions = Sessions::new();
    let executor = fx
        .executor(Runner::new(), Gate::open())
        .with_sessions(sessions.clone());
    fx.run(executor.close_pipeline_session(Some(CHILD), Some(CALLER)));
    fx.run(executor.close_pipeline_session(Some(CALLER), Some(CALLER)));
    fx.run(executor.close_pipeline_session(None, Some(CALLER)));
    fx.run(executor.close_pipeline_session(Some(CHILD), None));
    assert_eq!(sessions.closed(), vec![CHILD, CHILD]);
    let unmanaged = fx.executor(Runner::new(), Gate::open());
    fx.run(unmanaged.close_pipeline_session(Some(CHILD), Some(CALLER)));
    assert_eq!(sessions.closed().len(), 2);
}

/// pipeline_executor_events.py:97-105 (probe `close-fail`): a failing close is logged and
/// never fails the run.
#[test]
fn session_close_failure_never_fails_the_run() {
    let Some(fx) = Fixture::new() else { return };
    let sessions = Arc::new(Sessions {
        fail_close: true,
        ..Sessions::default()
    });
    let executor = fx
        .executor(Runner::new(), Gate::open())
        .with_sessions(sessions.clone());
    let result = fx.run(executor.execute(request(json!({}), Some(CALLER))));
    assert_eq!(outcome(&result), "ok:completed");
    assert_eq!(sessions.closed(), vec![CHILD]);
}
