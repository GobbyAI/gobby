//! The store-backed approval gate run by the executor: when it pauses, what it persists, the
//! token, the message, the timeout, the webhook and event order and the re-issued token.
//! Pinned to `ApprovalManager.check_approval_gate`
//! (`src/gobby/workflows/pipeline/gatekeeper.py:75-165`), its call site
//! `src/gobby/workflows/pipeline_executor.py:667-669` and the Python tests
//! `tests/workflows/test_pipeline_executor_approvals.py:64-356`.
//!
//! A gate token is never printed: assertions on one compare booleans.

mod executor_support;

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use gobby_core::postgres_pool::Pool;
use gobby_pipelines::executions::{ExecutionStore, PipelineExecution, StepExecution};
use gobby_pipelines::executor::{
    ApprovalManager, ApprovalRequired, BoxFuture, CompletionDelivery, ExecError, ExecuteRequest,
    Executor, approve_step,
};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use executor_support::{
    CALLER, CHILD, Delivery, Events, Fixture, Hook, Log, PROJECT, Runner, Sessions, TOKEN_REFUSED,
    exit, object, outcome, outcome_without, pipeline, row, summary,
};

type RunResult = Result<PipelineExecution, ExecError>;

/// `first` runs `tool one`, then `gated` runs `tool two` behind `approval`.
fn gated(approval: Value) -> Value {
    pipeline(json!({
        "name": "synthetic-gate",
        "steps": [
            {"id": "first", "exec": "tool one"},
            {"id": "gated", "exec": "tool two", "approval": approval},
        ],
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

/// Run `definition` and return the result with the new execution row.
fn launch(fx: &Fixture, executor: &Executor, definition: Value) -> (RunResult, PipelineExecution) {
    let result = fx.run(executor.execute(request(definition)));
    let run = fx.executions().pop().expect("execution row");
    (result, run)
}

/// The outcome of a run paused at `gated`.
fn paused(run: Uuid, message: &str) -> String {
    format!(
        "err:ApprovalRequired:Approval required for step 'gated' in execution '{run}': {message}"
    )
}

const DEFAULT_MESSAGE: &str = "Approval required for step 'gated'";

fn approval(result: &RunResult) -> &ApprovalRequired {
    match result {
        Err(ExecError::ApprovalRequired(approval)) => approval,
        _ => panic!("the run did not pause for approval"),
    }
}

fn gated_row(fx: &Fixture, run: Uuid) -> StepExecution {
    fx.steps(run)
        .into_iter()
        .find(|step| step.step_id == "gated")
        .expect("gated step row")
}

/// gatekeeper.py:100-101, pipeline_models.py:30; test_pipeline_executor_approvals.py:243,
/// 268: a step with no approval, or with `required` false or unset, runs. A message and a
/// timeout alone do not gate it.
#[test]
fn unrequired_or_absent_approval_runs_the_step() {
    let Some(fx) = Fixture::new() else { return };
    let events = Events::new();
    let runner = Runner::new();
    let executor = fx.executor(
        runner.clone(),
        Arc::new(fx.manager().with_events(events.clone())),
    );
    for approval in [
        Value::Null,
        json!({"required": false}),
        json!({"message": "look", "timeout_seconds": 5}),
    ] {
        let (result, run) = launch(&fx, &executor, gated(approval));
        assert_eq!(outcome(&result), "ok:completed");
        let step = gated_row(&fx, run.id);
        assert!(step.approval_token.is_none(), "an ungated step got a token");
        assert_eq!(step.approval_timeout_seconds, None);
        assert!(run.resume_token.is_none(), "an ungated run got a token");
    }
    assert_eq!(runner.commands(), ["tool one", "tool two"].repeat(3));
    assert!(events.names().is_empty());
}

/// gatekeeper.py:160-165, pipeline_executor.py:667-676;
/// test_pipeline_executor_approvals.py:65, 301: earlier steps run first, then the run pauses
/// before the gated step renders (its template would fail) and before anything after it.
#[test]
fn required_approval_pauses_before_render_and_exec() {
    let Some(fx) = Fixture::new() else { return };
    let runner = Runner::new();
    let executor = fx.executor(runner.clone(), Arc::new(fx.manager()));
    let definition = pipeline(json!({
        "name": "synthetic-gate",
        "steps": [
            {"id": "first", "exec": "tool one"},
            {"id": "gated", "exec": "tool ${{ inputs.nope }}", "approval": {"required": true}},
            {"id": "later", "exec": "tool three"},
        ],
    }));
    let (result, run) = launch(&fx, &executor, definition);
    assert_eq!(outcome(&result), paused(run.id, DEFAULT_MESSAGE));
    assert_eq!(runner.commands(), vec!["tool one"]);
    assert_eq!(
        summary(&fx.steps(run.id)),
        vec![
            row("first", "completed", None),
            row("gated", "waiting_approval", None)
        ]
    );
}

/// gatekeeper.py:115-130, 160-165; test_pipeline_executor_approvals.py:151, 181, 212: the
/// step, the execution and the raised approval carry the same token, and nothing is decided.
#[test]
fn pause_writes_waiting_step_and_execution_with_one_token() {
    let Some(fx) = Fixture::new() else { return };
    let executor = fx.executor(Runner::new(), Arc::new(fx.manager()));
    let (result, run) = launch(&fx, &executor, gated(json!({"required": true})));
    assert_eq!(outcome(&result), paused(run.id, DEFAULT_MESSAGE));
    let raised = approval(&result);
    assert_eq!(raised.execution_id, run.id);
    assert_eq!(raised.step_id, "gated");
    let step = gated_row(&fx, run.id);
    assert_eq!(step.status.as_str(), "waiting_approval");
    assert!(
        step.approval_token.as_ref() == Some(&raised.token),
        "the step row holds another token"
    );
    assert_eq!((step.approved_by, step.approved_at), (None, None));
    assert!(step.started_at.is_some());
    assert_eq!((step.completed_at, step.output_json), (None, None));
    assert_eq!(run.status.as_str(), "waiting_approval");
    assert!(
        run.resume_token.as_ref() == Some(&raised.token),
        "the execution row holds another token"
    );
    assert_eq!((run.completed_at, run.outputs_json), (None, None));
}

/// gatekeeper.py:109 (`secrets.token_urlsafe(24)`: 24 random bytes as 32 unpadded base64url
/// characters); test_pipeline_executor_approvals.py:95.
#[test]
fn token_is_32_base64url_characters_and_unique() {
    let Some(fx) = Fixture::new() else { return };
    let executor = fx.executor(Runner::new(), Arc::new(fx.manager()));
    let mut tokens = BTreeSet::new();
    for _ in 0..3 {
        let (result, run) = launch(&fx, &executor, gated(json!({"required": true})));
        assert_eq!(outcome(&result), paused(run.id, DEFAULT_MESSAGE));
        let token = approval(&result).token.clone();
        assert_eq!(token.len(), 32);
        assert!(
            token
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')),
            "a token character is not base64url"
        );
        tokens.insert(token);
    }
    assert_eq!(tokens.len(), 3);
}

/// gatekeeper.py:112 (`message or ...`): a missing, null or empty message takes the default.
#[test]
fn blank_message_uses_the_default_text() {
    let Some(fx) = Fixture::new() else { return };
    let executor = fx.executor(Runner::new(), Arc::new(fx.manager()));
    for approval_config in [
        json!({"required": true}),
        json!({"required": true, "message": null}),
        json!({"required": true, "message": ""}),
    ] {
        let (result, run) = launch(&fx, &executor, gated(approval_config));
        assert_eq!(outcome(&result), paused(run.id, DEFAULT_MESSAGE));
        assert_eq!(approval(&result).message, DEFAULT_MESSAGE);
    }
}

/// gatekeeper.py:112; test_pipeline_executor_approvals.py:124: a configured message is used
/// as written. Whitespace is truthy, and the gate sees the unrendered step.
#[test]
fn configured_message_is_kept() {
    let Some(fx) = Fixture::new() else { return };
    let executor = fx.executor(Runner::new(), Arc::new(fx.manager()));
    for message in ["Ship it?", " ", "Ship ${{ inputs.target }}?"] {
        let definition = gated(json!({"required": true, "message": message}));
        let (result, run) = launch(&fx, &executor, definition);
        assert_eq!(outcome(&result), paused(run.id, message));
        assert_eq!(approval(&result).message, message);
    }
}

/// gatekeeper.py:115-122, storage/pipeline_steps.py:112-114: the timeout is stored with the
/// pause, 0 and negative values included; without one the column stays NULL.
#[test]
fn timeout_seconds_is_persisted() {
    let Some(fx) = Fixture::new() else { return };
    let executor = fx.executor(Runner::new(), Arc::new(fx.manager()));
    for (timeout, stored) in [
        (json!(90), Some(90)),
        (json!(0), Some(0)),
        (json!(-5), Some(-5)),
        (Value::Null, None),
    ] {
        let definition = gated(json!({"required": true, "timeout_seconds": timeout}));
        let (result, run) = launch(&fx, &executor, definition);
        assert_eq!(outcome(&result), paused(run.id, DEFAULT_MESSAGE));
        assert_eq!(gated_row(&fx, run.id).approval_timeout_seconds, stored);
    }
}

/// gatekeeper.py:116-122 over the `integer` column `approval_timeout_seconds`: PostgreSQL
/// refuses a value outside 32 bits in Python's step write, so the run fails with no token
/// and no event. The largest value pauses. The error text is the port's own and not pinned.
#[test]
fn out_of_range_timeout_is_refused_before_the_step_waits() {
    let Some(fx) = Fixture::new() else { return };
    let events = Events::new();
    let gate = Arc::new(fx.manager().with_events(events.clone()));
    let executor = fx.executor(Runner::new(), gate);
    let with_timeout = |seconds: i64| gated(json!({"required": true, "timeout_seconds": seconds}));
    let (result, run) = launch(&fx, &executor, with_timeout(i64::from(i32::MAX)));
    assert_eq!(outcome(&result), paused(run.id, DEFAULT_MESSAGE));
    assert_eq!(
        gated_row(&fx, run.id).approval_timeout_seconds,
        Some(i32::MAX)
    );
    assert_eq!(events.names(), vec!["approval_required"]);
    for seconds in [i64::from(i32::MAX) + 1, i64::from(i32::MIN) - 1, 1 << 40] {
        let (result, run) = launch(&fx, &executor, with_timeout(seconds));
        assert!(
            matches!(&result, Err(error) if !matches!(error, ExecError::ApprovalRequired(_))),
            "timeout {seconds} was not refused"
        );
        let step = gated_row(&fx, run.id);
        assert_eq!(step.status.as_str(), "failed");
        assert_eq!(step.approval_timeout_seconds, None);
        assert!(step.approval_token.is_none(), "a refused step got a token");
        assert_eq!(run.status.as_str(), "failed");
        assert!(run.resume_token.is_none(), "a refused run got a token");
    }
    assert_eq!(events.names(), vec!["approval_required"]);
}

/// `step=<status> run=<status>` of the gated run as stored at the time of the call.
async fn stored_statuses(pool: Arc<Pool>, run: Uuid) -> String {
    let store = ExecutionStore::new(pool, Some(PROJECT));
    let steps = store.get_steps_for_execution(run).await.expect("steps");
    let step = steps
        .iter()
        .find(|step| step.step_id == "gated")
        .map_or("absent", |step| step.status.as_str());
    let execution = store.get_execution(run).await.expect("execution");
    let execution = execution.map_or("absent", |execution| execution.status.as_str());
    format!("step={step} run={execution}")
}

/// A delivery that logs what the store holds when the approval webhook is called.
struct ApprovalWebhook {
    pool: Arc<Pool>,
    log: Arc<Log>,
    tokens: Mutex<Vec<String>>,
}

impl CompletionDelivery for ApprovalWebhook {
    fn webhook_approval_pending<'a>(
        &'a self,
        execution: &'a PipelineExecution,
        pipeline: &'a Value,
        step_id: &'a str,
        token: &'a str,
        message: &'a str,
    ) -> BoxFuture<'a, ()> {
        self.tokens.lock().unwrap().push(token.to_owned());
        Box::pin(async move {
            let stored = stored_statuses(Arc::clone(&self.pool), execution.id).await;
            let name = pipeline["name"].as_str().unwrap_or_default();
            let record = execution.status.as_str();
            self.log.push(format!(
                "webhook {name} {step_id} '{message}' record={record} {stored}"
            ));
        })
    }

    fn webhook_completed<'a>(
        &'a self,
        _execution: &'a PipelineExecution,
        _pipeline: &'a Value,
    ) -> BoxFuture<'a, ()> {
        self.log.push("webhook_completed");
        Box::pin(async {})
    }

    fn webhook_failed<'a>(
        &'a self,
        _execution: &'a PipelineExecution,
        _pipeline: &'a Value,
        _error: &'a str,
    ) -> BoxFuture<'a, ()> {
        self.log.push("webhook_failed");
        Box::pin(async {})
    }

    fn notify_completion<'a>(
        &'a self,
        _execution_id: Uuid,
        _status: &'a str,
        _pipeline_name: &'a str,
        _outputs: Option<&'a Map<String, Value>>,
        _error: Option<&'a str>,
    ) -> BoxFuture<'a, ()> {
        self.log.push("notify_completion");
        Box::pin(async {})
    }
}

/// gatekeeper.py:115-158; test_pipeline_executor_approvals.py:331: both rows are written,
/// then the webhook is called, then `approval_required` is emitted. The webhook gets the
/// record from before the pause, so its status still reads running.
#[test]
fn webhook_then_event_follow_both_row_writes() {
    let Some(fx) = Fixture::new() else { return };
    let log = Arc::new(Log::default());
    let webhook = Arc::new(ApprovalWebhook {
        pool: fx.pool(),
        log: log.clone(),
        tokens: Mutex::new(Vec::new()),
    });
    let (pool, event_log) = (fx.pool(), log.clone());
    let hook: Hook = Arc::new(move |run| {
        let (pool, log) = (Arc::clone(&pool), Arc::clone(&event_log));
        Box::pin(async move {
            let stored = stored_statuses(pool, run).await;
            log.push(format!("event {stored}"));
        })
    });
    let events = Events::hooked("approval_required", hook);
    let manager = ApprovalManager::new(fx.store())
        .with_events(events.clone())
        .with_delivery(webhook.clone());
    let executor = fx.executor(Runner::new(), Arc::new(manager));
    let definition = gated(json!({"required": true, "message": "Ship it?"}));
    let (result, run) = launch(&fx, &executor, definition);
    assert_eq!(outcome(&result), paused(run.id, "Ship it?"));
    assert_eq!(
        log.entries(),
        vec![
            "webhook synthetic-gate gated 'Ship it?' record=running step=waiting_approval \
             run=waiting_approval",
            "event step=waiting_approval run=waiting_approval",
        ]
    );
    let token = &approval(&result).token;
    assert!(
        *webhook.tokens.lock().unwrap() == [token.clone()],
        "the webhook got another token"
    );
    assert_eq!(events.execution_ids(), vec![run.id]);
    let (name, payload) = events.payloads().pop().expect("one event");
    assert_eq!(name, "approval_required");
    let mut payload = object(payload);
    assert_eq!(
        payload.keys().collect::<Vec<_>>(),
        vec!["step_id", "step_name", "message", "token"]
    );
    let sent = payload.shift_remove("token");
    assert!(
        sent.as_ref().and_then(Value::as_str) == Some(token),
        "the event got another token"
    );
    assert_eq!(
        Value::Object(payload),
        json!({"step_id": "gated", "step_name": "gated", "message": "Ship it?"})
    );
}

/// gatekeeper.py:63-73: a failing event callback is swallowed and the run still pauses.
#[test]
fn failing_event_sink_still_pauses() {
    let Some(fx) = Fixture::new() else { return };
    let events = Events::failing();
    let gate = Arc::new(fx.manager().with_events(events.clone()));
    let executor = fx.executor(Runner::new(), gate);
    let (result, run) = launch(&fx, &executor, gated(json!({"required": true})));
    assert_eq!(outcome(&result), paused(run.id, DEFAULT_MESSAGE));
    assert_eq!(events.names(), vec!["approval_required"]);
    assert_eq!(run.status.as_str(), "waiting_approval");
}

/// pipeline_executor.py:815-817; test_pipeline_executor_child_session.py:63: a pause is not
/// a failure. The child session stays open and no failure webhook, event or notice is sent.
#[test]
fn pause_keeps_the_child_session_open_and_emits_no_failure() {
    let Some(fx) = Fixture::new() else { return };
    let events = Events::new();
    let log = Arc::new(Log::default());
    let delivery = Arc::new(Delivery { log: log.clone() });
    let sessions = Sessions::with_live_child();
    let manager = fx
        .manager()
        .with_events(events.clone())
        .with_delivery(delivery.clone());
    let executor = fx
        .executor(Runner::new(), Arc::new(manager))
        .with_events(events.clone())
        .with_delivery(delivery)
        .with_sessions(sessions.clone());
    let mut call = request(gated(json!({"required": true})));
    call.session_id = Some(CALLER);
    let result = fx.run(executor.execute(call));
    let run = fx.executions().pop().expect("execution row");
    assert_eq!(outcome(&result), paused(run.id, DEFAULT_MESSAGE));
    assert_eq!(run.session_id, Some(CHILD));
    assert!(sessions.closed().is_empty());
    assert_eq!(
        events.names(),
        vec![
            "pipeline_started",
            "step_started",
            "step_completed",
            "step_started",
            "approval_required",
        ]
    );
    assert_eq!(
        log.entries(),
        vec![format!("webhook_approval_pending:gated:{DEFAULT_MESSAGE}")]
    );
}

/// gatekeeper.py:105-109, pipeline_executor.py:606-609, storage/pipeline_steps.py:87-89:
/// resuming a run that was never approved pauses it again under a new token. The old token
/// stops working, and `started_at` is kept, so the timeout clock does not restart.
#[test]
fn resuming_a_waiting_run_replaces_the_token() {
    let Some(fx) = Fixture::new() else { return };
    let runner = Runner::with(&[("tool one", exit(0, "done", ""))]);
    let executor = fx.executor(runner.clone(), Arc::new(fx.manager()));
    let definition = gated(json!({"required": true, "timeout_seconds": 60}));
    let (first, run) = launch(&fx, &executor, definition.clone());
    assert_eq!(outcome(&first), paused(run.id, DEFAULT_MESSAGE));
    let before = gated_row(&fx, run.id);
    let mut again = request(definition);
    again.execution_id = Some(run.id);
    let second = fx.run(executor.execute(again));
    assert_eq!(outcome(&second), paused(run.id, DEFAULT_MESSAGE));
    let (old, new) = (&approval(&first).token, &approval(&second).token);
    assert!(old != new, "the token was not replaced");
    let after = gated_row(&fx, run.id);
    assert!(
        after.approval_token.as_ref() == Some(new),
        "the step row holds another token"
    );
    assert_eq!(after.id, before.id);
    assert_eq!(after.started_at, before.started_at);
    let stored = fx.execution(run.id).expect("execution row");
    assert!(
        stored.resume_token.as_ref() == Some(new),
        "the execution row holds another token"
    );
    assert_eq!(runner.commands(), vec!["tool one"]);
    let refused = fx.run(approve_step(&fx.store(), old, None));
    assert_eq!(outcome_without(&refused, old), TOKEN_REFUSED);
}

/// Port rule, no Python counterpart: `Debug` of the gate, the raised error, the rows and the
/// refusal never shows the token. The refusal's `Display` does (gatekeeper.py:192).
#[test]
fn debug_output_never_contains_the_token() {
    let Some(fx) = Fixture::new() else { return };
    let manager = Arc::new(
        fx.manager()
            .with_events(Events::new())
            .with_delivery(Arc::new(Delivery {
                log: Arc::new(Log::default()),
            })),
    );
    let executor = fx.executor(Runner::new(), manager.clone());
    let (result, run) = launch(&fx, &executor, gated(json!({"required": true})));
    assert_eq!(outcome(&result), paused(run.id, DEFAULT_MESSAGE));
    let token = &approval(&result).token;
    let foreign = fx.store_for(Some(Uuid::nil()));
    let refused = fx.run(approve_step(&foreign, token, None));
    assert_eq!(outcome_without(&refused, token), TOKEN_REFUSED);
    for (what, text) in [
        ("gate", format!("{manager:?}")),
        ("error", format!("{result:?}")),
        ("error text", outcome(&result)),
        ("execution", format!("{run:?}")),
        ("steps", format!("{:?}", fx.steps(run.id))),
        ("refusal", format!("{refused:?}")),
    ] {
        assert!(!text.contains(token.as_str()), "{what} shows the token");
    }
}
