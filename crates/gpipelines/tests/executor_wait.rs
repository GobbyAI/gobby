//! The `wait` step: the completion id and timeout rules, the request the completion seam gets,
//! and what a result, an unknown completion and a timeout do to the step and the run. Pinned to
//! `_execute_wait_step` (`src/gobby/workflows/pipeline_executor_steps.py:126-176`),
//! `CompletionEventRegistry.wait` (`src/gobby/events/completion_registry.py:225-254`) and the
//! Python tests `tests/workflows/test_pipeline_executor_errors.py::TestExecuteWaitStep` and
//! `tests/events/test_pipeline_integration.py::TestWaitStepExecution`.
//!
//! The host is a fake that answers from a script, so no test waits on a clock. The behavior
//! without a host is pinned in `executor_steps.rs`.

mod executor_support;

use std::future::{Future, pending, poll_fn};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use gobby_pipelines::executions::{
    ExecutionStatus, ExecutionStore, PipelineExecution, StepExecution, StepStatus,
};
use gobby_pipelines::executor::{
    BoxFuture, ExecuteRequest, Executor, WaitFailure, WaitHost, WaitRequest,
};
use serde_json::{Value, json};
use uuid::Uuid;

use executor_support::{
    CALLER, CHILD, Delivery, Events, Fixture, Gate, Hook, Loader, Log, PROJECT, Runner, SYSTEM,
    Sessions, cancel_hook, exit, object, outcome, outcome_without, pipeline, renderer, row,
    summary,
};

/// The completion every test waits on. It holds letters, so its uppercase form differs.
const DONE: Uuid = Uuid::from_u128(0x7731_00ab_00cd_4e00_8000_0000_0000_00aa);
const DONE_TEXT: &str = "773100ab-00cd-4e00-8000-0000000000aa";
const NAME: &str = "synthetic-alpha";
const DEFAULT: Option<Duration> = Some(Duration::from_secs(600));

/// A [`WaitHost`] that records every request, runs a hook inside the wait, then answers.
struct Host {
    reply: Result<Value, WaitFailure>,
    during: Option<Hook>,
    requests: Mutex<Vec<WaitRequest>>,
}

impl Host {
    fn replying(reply: Result<Value, WaitFailure>) -> Arc<Self> {
        Arc::new(Self {
            reply,
            during: None,
            requests: Mutex::new(Vec::new()),
        })
    }

    fn during(hook: Hook, reply: Result<Value, WaitFailure>) -> Arc<Self> {
        Arc::new(Self {
            reply,
            during: Some(hook),
            requests: Mutex::new(Vec::new()),
        })
    }

    fn requests(&self) -> Vec<WaitRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl WaitHost for Host {
    fn wait(&self, request: WaitRequest) -> BoxFuture<'_, Result<Value, WaitFailure>> {
        let during = self.during.as_ref().map(|hook| hook(request.execution_id));
        self.requests.lock().unwrap().push(request);
        let reply = self.reply.clone();
        Box::pin(async move {
            if let Some(during) = during {
                during.await;
            }
            reply
        })
    }
}

/// One step `hold` that waits on `wait`.
fn hold(wait: Value) -> Value {
    pipeline(json!({"name": NAME, "steps": [{"id": "hold", "wait": wait}]}))
}

/// The step `hold` on [`DONE`], then the step `later`.
fn hold_then_later() -> Value {
    pipeline(json!({
        "name": NAME,
        "steps": [
            {"id": "hold", "wait": {"completion_id": DONE_TEXT}},
            {"id": "later", "exec": "tool later"},
        ],
    }))
}

/// A run of `definition` for [`PROJECT`], called from [`CALLER`].
fn request(definition: Value) -> ExecuteRequest {
    let mut call = ExecuteRequest::new(
        definition,
        object(json!({})),
        PROJECT,
        gobby_core::mcp::LauncherScope::unbound(),
    );
    call.session_id = Some(CALLER);
    call
}

/// What [`request`] without a session manager asks the host for.
fn asked(execution_id: Uuid, timeout: Option<Duration>) -> WaitRequest {
    WaitRequest {
        completion_id: DONE,
        timeout,
        project_id: PROJECT,
        execution_id,
        session_id: Some(CALLER),
    }
}

fn executor(fx: &Fixture, host: &Arc<Host>) -> Executor {
    fx.executor(Runner::new(), Gate::open())
        .with_wait_host(host.clone())
}

/// Run `definition` and return its outcome, its row and its step rows.
fn launch(
    fx: &Fixture,
    executor: &Executor,
    definition: Value,
) -> (String, PipelineExecution, Vec<StepExecution>) {
    let result = fx.run(executor.execute(request(definition)));
    let run = fx.executions().pop().expect("execution row");
    let steps = fx.steps(run.id);
    (outcome(&result), run, steps)
}

/// The timeout each `wait` object hands to the host, one per call.
fn limits(fx: &Fixture, waits: Vec<Value>) -> Vec<Option<Duration>> {
    let host = Host::replying(Ok(json!({"status": "completed"})));
    let executor = executor(fx, &host);
    for wait in waits {
        let definition = pipeline(json!({
            "name": NAME,
            "inputs": {"unset": {}},
            "steps": [{"id": "hold", "wait": wait}],
        }));
        launch(fx, &executor, definition);
    }
    host.requests()
        .into_iter()
        .map(|request| request.timeout)
        .collect()
}

/// `wait` objects on [`DONE`], one per timeout value.
fn with_timeouts(values: Value) -> Vec<Value> {
    values
        .as_array()
        .expect("a list of timeouts")
        .iter()
        .map(|timeout| json!({"completion_id": DONE_TEXT, "timeout": timeout}))
        .collect()
}

/// pipeline_executor_steps.py:175-176, pipeline_executor.py:718-745;
/// test_pipeline_integration.py `test_wait_step_blocks_until_notify`: the result is the step
/// output unchanged, in the row, in `step_completed` and for later steps.
#[test]
fn result_becomes_the_step_output() {
    let Some(fx) = Fixture::new() else { return };
    let definition = pipeline(json!({
        "name": NAME,
        "steps": [
            {"id": "hold", "wait": {"completion_id": DONE_TEXT}},
            {"id": "later", "exec": "tool ${{ steps.hold.output.run_id }}"},
        ],
        "outputs": {"status": "${{ steps.hold.output.status }}"},
    }));
    let reply = json!({"run_id": "r-1", "status": "completed", "detail": {"notes": [1, null]}});
    let host = Host::replying(Ok(reply.clone()));
    let runner = Runner::new();
    let events = Events::new();
    let executor = fx
        .executor(runner.clone(), Gate::open())
        .with_wait_host(host.clone())
        .with_events(events.clone());
    let (text, run, steps) = launch(&fx, &executor, definition);
    assert_eq!(text, "ok:completed");
    assert_eq!(
        summary(&steps),
        vec![
            row("hold", "completed", None),
            row("later", "completed", None)
        ]
    );
    assert_eq!(steps[0].output_json, Some(reply.clone()));
    assert_eq!(
        events.payloads()[1..3],
        [
            (
                "step_started".to_owned(),
                json!({"step_id": "hold", "step_name": "hold"})
            ),
            (
                "step_completed".to_owned(),
                json!({"step_id": "hold", "step_name": "hold", "output": reply})
            ),
        ]
    );
    assert_eq!(runner.commands(), vec!["tool r-1"]);
    assert_eq!(run.outputs_json, Some(json!({"status": "completed"})));
    assert_eq!(host.requests(), vec![asked(run.id, DEFAULT)]);
}

/// Coordinator ruling 3 on #26685, no Python counterpart (the registry takes only the id): the
/// request names the project of the execution row, the execution and the run's own child
/// session. The resumed run's row belongs to another project than the one its caller names.
#[test]
fn request_carries_the_persisted_project_execution_and_own_session() {
    let Some(fx) = Fixture::new() else { return };
    let foreign = Uuid::from_u128(0x7731_0000_0000_4000_8000_0000_0000_0002);
    fx.sql(&format!(
        "INSERT INTO projects (id, name) VALUES ('{foreign}', 'synthetic second project');"
    ));
    let definition = hold(json!({"completion_id": DONE_TEXT, "timeout": 30}));
    let seeded = fx.seed_run(foreign, NAME, None, &json!({}));
    let host = Host::replying(Ok(json!({"status": "completed"})));
    let executor = Executor::new(
        fx.store_for(None),
        renderer(),
        Gate::open(),
        Runner::new(),
        SYSTEM,
    )
    .with_wait_host(host.clone())
    .with_sessions(Sessions::new());
    let launched = fx.run(executor.execute(request(definition.clone())));
    let mut resume = request(definition);
    resume.execution_id = Some(seeded);
    let resumed = fx.run(executor.execute(resume));
    let launched_id = fx
        .executions()
        .iter()
        .map(|run| run.id)
        .find(|id| *id != seeded)
        .expect("launched run");
    let expected = |execution_id, project_id| WaitRequest {
        completion_id: DONE,
        timeout: Some(Duration::from_secs(30)),
        project_id,
        execution_id,
        session_id: Some(CHILD),
    };
    assert_eq!(
        host.requests(),
        vec![expected(launched_id, PROJECT), expected(seeded, foreign)]
    );
    assert_eq!(outcome(&launched), "ok:completed");
    assert_eq!(outcome(&resumed), "ok:completed");
    let stored = fx
        .run(fx.store_for(None).get_execution(seeded))
        .expect("read the resumed run")
        .expect("resumed run");
    assert_eq!(
        (stored.project_id, stored.session_id),
        (foreign, Some(CHILD))
    );
}

/// pipeline_executor_steps.py:148-149; test_pipeline_executor_errors.py
/// `test_wait_step_no_completion_id_raises`: a falsy rendered id is refused before the registry
/// is looked at. The text is fixed by an earlier ruling: Python appends the wait object. Each
/// refusal is the one the step gets without a host.
#[test]
fn falsy_or_unresolved_id_is_refused_before_the_host() {
    let Some(fx) = Fixture::new() else { return };
    let host = Host::replying(Ok(json!({"status": "completed"})));
    let hosted = executor(&fx, &host);
    let bare = fx.executor(Runner::new(), Gate::open());
    let waits = [
        json!({"timeout": 5}),
        json!({"completion_id": null}),
        json!({"completion_id": ""}),
        json!({"completion_id": 0}),
        json!({"completion_id": 0.0}),
        json!({"completion_id": false}),
        json!({"completion_id": []}),
        json!({"completion_id": {}}),
        json!({"completion_id": "${{ inputs.unset }}"}),
        json!({"completion_id": "${{ inputs.blank }}"}),
    ];
    let refusal = "wait step requires completion_id";
    let run_all = |executor: &Executor| {
        waits
            .iter()
            .map(|wait| {
                let definition = pipeline(json!({
                    "name": NAME,
                    "inputs": {"unset": {}, "blank": {"type": "string", "default": ""}},
                    "steps": [{"id": "hold", "wait": wait}],
                }));
                let (text, _, steps) = launch(&fx, executor, definition);
                (text, summary(&steps))
            })
            .collect::<Vec<_>>()
    };
    let refused = vec![
        (
            format!("err:Invalid:{refusal}"),
            vec![row("hold", "failed", Some(refusal))]
        );
        waits.len()
    ];
    assert_eq!(run_all(&bare), refused, "without a host");
    assert_eq!(run_all(&hosted), refused, "with a host");
    assert!(host.requests().is_empty());
}

/// pipeline_executor_steps.py:84-86 (trap T2), control: dispatch tests the unrendered step, so
/// an empty wait object runs nothing and completes with a null output.
#[test]
fn empty_wait_object_completes_without_waiting() {
    let Some(fx) = Fixture::new() else { return };
    let host = Host::replying(Ok(json!({"status": "completed"})));
    let (text, _, steps) = launch(&fx, &executor(&fx, &host), hold(json!({})));
    assert_eq!(text, "ok:completed");
    assert_eq!(summary(&steps), vec![row("hold", "completed", None)]);
    assert_eq!(steps[0].output_json, None);
    assert!(host.requests().is_empty());
}

/// pipeline_executor_steps.py:146, 157-166; test_pipeline_executor_errors.py
/// `test_wait_step_invalid_timeout_defaults`: without a timeout, or with one `float()` refuses,
/// the wait lasts 600 seconds. Literal text is not coerced, so `"true"` and `""` are refused
/// text here.
#[test]
fn absent_null_or_unusable_timeout_waits_600_seconds() {
    let Some(fx) = Fixture::new() else { return };
    let mut waits = vec![json!({"completion_id": DONE_TEXT})];
    waits.extend(with_timeouts(json!([
        null,
        "${{ inputs.unset }}",
        "",
        "abc",
        "true",
        "1__0",
        "0x10",
        [],
        [5],
        {"seconds": 5},
    ])));
    assert_eq!(limits(&fx, waits), vec![DEFAULT; 11]);
}

/// pipeline_executor_steps.py:157-159: the timeout goes through `float()`: numbers, `true`, and
/// text with spaces, underscores, a sign, an exponent or Unicode digits.
#[test]
fn timeout_follows_python_float() {
    let Some(fx) = Fixture::new() else { return };
    let waits = with_timeouts(json!([
        30,
        7.5,
        "30",
        " 5 ",
        "1_0",
        "+2.5",
        "1e3",
        "\u{663}\u{660}",
        true,
    ]));
    assert_eq!(
        limits(&fx, waits),
        [30.0, 7.5, 30.0, 5.0, 10.0, 2.5, 1000.0, 30.0, 1.0]
            .map(|seconds| Some(Duration::from_secs_f64(seconds)))
    );
}

/// pipeline_executor_steps.py:157-159, completion_registry.py:244-248 (trap T5): a timeout of
/// zero or less has already passed. The host is still asked, because it alone knows whether the
/// completion exists.
#[test]
fn zero_and_negative_timeouts_pass_a_zero_limit() {
    let Some(fx) = Fixture::new() else { return };
    let waits = with_timeouts(json!([
        0, 0.0, -0.0, "0", false, -5, "-0.25", "-inf", "-1e999"
    ]));
    assert_eq!(limits(&fx, waits), vec![Some(Duration::ZERO); 9]);
}

/// pipeline_executor_steps.py:157-159 (trap T3): an infinite timeout has no deadline. Neither
/// has a finite one past what a `Duration` holds.
#[test]
fn infinite_and_oversized_timeouts_pass_no_limit() {
    let Some(fx) = Fixture::new() else { return };
    let waits = with_timeouts(json!([
        "inf",
        "+Infinity",
        "1e999",
        "9".repeat(400),
        1e300,
        "1e20",
        u64::MAX,
    ]));
    assert_eq!(limits(&fx, waits), vec![None; 7]);
}

/// Coordinator ruling 4 on #26685 (trap T4): a NaN timeout counts as unusable and waits 600
/// seconds. In Python `float()` accepts it and the event loop then fails.
#[test]
fn nan_timeout_waits_600_seconds() {
    let Some(fx) = Fixture::new() else { return };
    let waits = with_timeouts(json!(["nan", "-NaN", " nan "]));
    assert_eq!(limits(&fx, waits), vec![DEFAULT; 3]);
}

/// pipeline_executor_steps.py:73, renderer.py:217-220; test_pipeline_executor_nested.py
/// `test_renders_wait_completion_id`: the id and the timeout render before the wait, from a
/// step output, from mixed text and from a string input that stays text (trap T9).
#[test]
fn templated_id_and_timeout_render_before_the_wait() {
    let Some(fx) = Fixture::new() else { return };
    let definition = pipeline(json!({
        "name": NAME,
        "inputs": {
            "limit": {"default": 45},
            "tens": {"default": 4},
            "text": {"type": "string", "default": "12"},
            "head": {"type": "string", "default": "773100ab"},
        },
        "steps": [
            {"id": "first", "exec": "tool one"},
            {"id": "pure", "wait": {
                "completion_id": "${{ steps.first.output.stdout }}",
                "timeout": "${{ inputs.limit }}",
            }},
            {"id": "mixed", "wait": {
                "completion_id": "${{ inputs.head }}-00cd-4e00-8000-0000000000aa",
                "timeout": "${{ inputs.tens }}0",
            }},
            {"id": "text", "wait": {
                "completion_id": DONE_TEXT,
                "timeout": "${{ inputs.text }}",
            }},
        ],
    }));
    let host = Host::replying(Ok(json!({"status": "completed"})));
    let runner = Runner::with(&[("tool one", exit(0, DONE_TEXT, ""))]);
    let executor = fx
        .executor(runner, Gate::open())
        .with_wait_host(host.clone());
    let (text, run, _) = launch(&fx, &executor, definition);
    assert_eq!(
        host.requests(),
        [45, 40, 12]
            .map(|seconds| asked(run.id, Some(Duration::from_secs(seconds))))
            .to_vec()
    );
    assert_eq!(text, "ok:completed");
}

/// Coordinator ruling 2 on #26685; completion_registry.py:240-242: Python matches the id
/// exactly, so another spelling of a UUID is unknown too. An id that is not a canonical
/// lowercase UUID never reaches the host, and its value is never echoed as Python does.
#[test]
fn noncanonical_ids_never_reach_the_host_or_the_stored_error() {
    let Some(fx) = Fixture::new() else { return };
    let host = Host::replying(Ok(json!({"status": "completed"})));
    let events = Events::new();
    let executor = executor(&fx, &host).with_events(events.clone());
    let ids = [
        json!(DONE_TEXT.to_uppercase()),
        json!(format!("{{{DONE_TEXT}}}")),
        json!(format!("urn:uuid:{DONE_TEXT}")),
        json!(DONE.simple().to_string()),
        json!(format!(" {DONE_TEXT} ")),
        json!("abc"),
        json!("${{ inputs.secret }}"),
        json!(true),
        json!(42),
        json!([DONE_TEXT]),
        json!({"id": DONE_TEXT}),
    ];
    let refusal = "Completion event not registered";
    let refused: Vec<_> = ids
        .iter()
        .map(|id| {
            let definition = pipeline(json!({
                "name": NAME,
                "inputs": {"secret": {"type": "string", "default": "synthetic-secret"}},
                "steps": [{"id": "hold", "wait": {"completion_id": id}}],
            }));
            let (text, run, steps) = launch(&fx, &executor, definition);
            (
                text,
                summary(&steps),
                steps[0].output_json.clone(),
                run.outputs_json,
            )
        })
        .collect();
    assert_eq!(
        refused,
        vec![
            (
                format!("err:Host:{refusal}"),
                vec![row("hold", "failed", Some(refusal))],
                None,
                Some(json!({"error": refusal})),
            );
            ids.len()
        ]
    );
    assert!(host.requests().is_empty());
    let failures: Vec<Value> = events
        .payloads()
        .into_iter()
        .filter(|(event, _)| event == "pipeline_failed")
        .map(|(_, payload)| payload)
        .collect();
    assert_eq!(
        failures,
        vec![json!({"pipeline_name": NAME, "error": refusal}); ids.len()]
    );
}

/// What a wait that ends in `failure` leaves behind, in one value.
fn failed_wait(fx: &Fixture, failure: WaitFailure) -> Value {
    let host = Host::replying(Err(failure));
    let log = Arc::new(Log::default());
    let events = Events::logging(log.clone());
    let runner = Runner::new();
    let executor = fx
        .executor(runner.clone(), Gate::open())
        .with_wait_host(host.clone())
        .with_events(events.clone())
        .with_delivery(Arc::new(Delivery { log: log.clone() }));
    let (text, run, steps) = launch(fx, &executor, hold_then_later());
    json!({
        "outcome": text,
        "steps": summary(&steps),
        "output": steps[0].output_json,
        "run": [run.status.as_str(), run.outputs_json],
        "log": log.entries(),
        "last_payload": events.payloads().pop().map(|(_, payload)| payload),
        "commands": runner.commands(),
        "asked": host.requests() == vec![asked(run.id, DEFAULT)],
    })
}

/// [`failed_wait`] when the step and the run fail with exactly `error`.
fn failed_with(error: &str) -> Value {
    json!({
        "outcome": format!("err:Host:{error}"),
        "steps": [["hold", "failed", error]],
        "output": null,
        "run": ["failed", {"error": error}],
        "log": [
            "event:pipeline_started",
            "event:step_started",
            format!("webhook_failed:{error}"),
            "event:pipeline_failed",
            format!("notify:failed:{error}"),
        ],
        "last_payload": {"pipeline_name": NAME, "error": error},
        "commands": [],
        "asked": true,
    })
}

/// completion_registry.py:240-242, pipeline_executor.py:819-892; coordinator ruling 2 on
/// #26685: an unknown canonical id fails the step and the run with Python's `str(KeyError)`,
/// which is the quoted message, unprefixed and without an output.
#[test]
fn unregistered_completion_fails_the_run_with_the_quoted_text() {
    let Some(fx) = Fixture::new() else { return };
    let error = format!("\"Completion event '{DONE_TEXT}' not registered\"");
    assert_eq!(
        failed_wait(&fx, WaitFailure::NotRegistered),
        failed_with(&error)
    );
}

/// completion_registry.py:244-248, pipeline_executor.py:819-892 (trap T6); coordinator ruling 6
/// on #26685; test_pipeline_integration.py `test_wait_step_timeout_fails_pipeline`:
/// `str(TimeoutError())` is empty, and the empty text is stored, not a null.
#[test]
fn timeout_fails_the_run_with_an_empty_error() {
    let Some(fx) = Fixture::new() else { return };
    assert_eq!(failed_wait(&fx, WaitFailure::TimedOut), failed_with(""));
}

/// Run `hold` on each result: the outcome, the step row and its stored output, and the number
/// of host calls.
fn results(fx: &Fixture, replies: &[Value]) -> Vec<Value> {
    replies
        .iter()
        .map(|reply| {
            let host = Host::replying(Ok(reply.clone()));
            let definition = hold(json!({"completion_id": DONE_TEXT}));
            let (text, _, steps) = launch(fx, &executor(fx, &host), definition);
            json!([
                text,
                summary(&steps),
                steps[0].output_json,
                host.requests().len()
            ])
        })
        .collect()
}

/// pipeline_executor.py:704-716, 838-848: a result with a non-null `error`, an empty one
/// included, fails the step with the prefixed text and keeps the result as its output.
#[test]
fn result_error_fails_the_step_and_keeps_its_output() {
    let Some(fx) = Fixture::new() else { return };
    let broken = json!({"run_id": "r-1", "status": "error", "error": "agent broke"});
    let silent = json!({"status": "interrupted", "error": ""});
    let failed = |error: &str, output: &Value| {
        json!([
            format!("err:StepFailed:{error}"),
            [["hold", "failed", error]],
            output,
            1
        ])
    };
    assert_eq!(
        results(&fx, &[broken.clone(), silent.clone()]),
        vec![
            failed("Step 'hold' failed: agent broke", &broken),
            failed("Step 'hold' failed: ", &silent),
        ]
    );
}

/// pipeline_executor.py:704-705 (trap T8): only `error` fails a step. A failed or cancelled
/// `status` without one, or with a null one, completes it.
#[test]
fn failed_status_without_an_error_completes_the_step() {
    let Some(fx) = Fixture::new() else { return };
    let replies = [
        json!({"run_id": "r-1", "status": "error"}),
        json!({"run_id": "r-2", "status": "cancelled"}),
        json!({"run_id": "r-3", "status": "failed", "error": null}),
    ];
    let completed: Vec<Value> = replies
        .iter()
        .map(|reply| json!(["ok:completed", [["hold", "completed", null]], reply, 1]))
        .collect();
    assert_eq!(results(&fx, &replies), completed);
}

/// pipeline_executor.py:685-724: a result follows the output rules of any step: a non-zero
/// `exit_code` fails it, and a JSON object on `stdout` merges into it.
#[test]
fn exit_code_and_stdout_in_a_result_follow_the_output_rules() {
    let Some(fx) = Fixture::new() else { return };
    let exited = json!({"exit_code": 3, "stderr": "broke"});
    let printed = json!({"exit_code": 0, "stdout": "{\"merged\": 1}\n"});
    let error = "Step 'hold' failed with exit code 3: broke";
    assert_eq!(
        results(&fx, &[exited.clone(), printed]),
        vec![
            json!([
                format!("err:StepFailed:{error}"),
                [["hold", "failed", error]],
                exited,
                1
            ]),
            json!([
                "ok:completed",
                [["hold", "completed", null]],
                {"exit_code": 0, "stdout": "{\"merged\": 1}\n", "merged": 1},
                1
            ]),
        ]
    );
}

/// pipeline_executor.py:650-664, 802; test_pipeline_integration.py
/// `test_wait_step_blocks_until_notify`: while the wait blocks, the run and the step read
/// RUNNING, no later step has a row and the child session is open. Read inside the wait.
#[test]
fn run_and_step_read_running_while_blocked() {
    let Some(fx) = Fixture::new() else { return };
    let events = Events::new();
    let sessions = Sessions::new();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let look: Hook = {
        let (pool, events, sessions) = (fx.pool(), events.clone(), sessions.clone());
        let seen = seen.clone();
        Arc::new(move |execution_id| {
            let store = ExecutionStore::new(pool.clone(), Some(PROJECT));
            let (events, sessions, seen) = (events.clone(), sessions.clone(), seen.clone());
            Box::pin(async move {
                let run = store
                    .get_execution(execution_id)
                    .await
                    .expect("read the blocked run")
                    .expect("blocked run");
                let steps = store
                    .get_steps_for_execution(execution_id)
                    .await
                    .expect("read the blocked steps");
                seen.lock().unwrap().push(json!({
                    "run": run.status.as_str(),
                    "session": run.session_id,
                    "steps": summary(&steps),
                    "output": steps[0].output_json,
                    "events": events.names(),
                    "closed": sessions.closed(),
                }));
            })
        })
    };
    let host = Host::during(look, Ok(json!({"status": "completed"})));
    let executor = executor(&fx, &host)
        .with_events(events)
        .with_sessions(sessions.clone());
    let (text, run, steps) = launch(&fx, &executor, hold_then_later());
    assert_eq!(
        *seen.lock().unwrap(),
        vec![json!({
            "run": "running",
            "session": CHILD,
            "steps": [["hold", "running", null]],
            "output": null,
            "events": ["pipeline_started", "step_started"],
            "closed": [],
        })]
    );
    assert_eq!(text, "ok:completed");
    assert_eq!(run.status, ExecutionStatus::Completed);
    assert_eq!(
        summary(&steps),
        vec![
            row("hold", "completed", None),
            row("later", "completed", None)
        ]
    );
    assert_eq!(sessions.closed(), vec![CHILD]);
    assert_eq!(host.requests().len(), 1);
}

/// pipeline_executor.py:678-684: a cancellation persisted while the wait blocks discards the
/// result: the cancelled row is returned, the step gets no output and nothing runs after it.
#[test]
fn cancel_during_the_wait_discards_the_result() {
    let Some(fx) = Fixture::new() else { return };
    let host = Host::during(
        cancel_hook(fx.pool()),
        Ok(json!({"status": "completed", "error": "ignored"})),
    );
    let events = Events::new();
    let sessions = Sessions::new();
    let runner = Runner::new();
    let executor = fx
        .executor(runner.clone(), Gate::open())
        .with_wait_host(host.clone())
        .with_events(events.clone())
        .with_sessions(sessions.clone());
    let (text, run, steps) = launch(&fx, &executor, hold_then_later());
    assert_eq!(text, "ok:cancelled");
    assert_eq!(run.status, ExecutionStatus::Cancelled);
    assert_eq!(run.outputs_json, None);
    assert_eq!(summary(&steps), vec![row("hold", "running", None)]);
    assert_eq!(steps[0].output_json, None);
    assert_eq!(events.names(), vec!["pipeline_started", "step_started"]);
    assert!(runner.commands().is_empty());
    assert_eq!(sessions.closed(), vec![CHILD]);
    assert_eq!(host.requests().len(), 1);
}

/// Counts how often the wait that owns it is dropped.
struct CountDrop(Arc<AtomicUsize>);

impl Drop for CountDrop {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// Inferred from Python cancelling the background task (`cancel_pipeline`), which ends the
/// await at pipeline_executor_steps.py:175: dropping the blocked run drops the wait with it
/// and writes nothing. The run is polled only until it ends or enters the host.
#[test]
fn dropping_the_run_drops_the_wait() {
    let Some(fx) = Fixture::new() else { return };
    let entered = Arc::new(AtomicBool::new(false));
    let drops = Arc::new(AtomicUsize::new(0));
    let block: Hook = {
        let (entered, drops) = (entered.clone(), drops.clone());
        Arc::new(move |_| {
            let (entered, owned) = (entered.clone(), CountDrop(drops.clone()));
            Box::pin(async move {
                let _owned = owned;
                entered.store(true, Ordering::SeqCst);
                pending::<()>().await;
            })
        })
    };
    let host = Host::during(block, Ok(json!({"status": "completed"})));
    let events = Events::new();
    let sessions = Sessions::new();
    let executor = executor(&fx, &host)
        .with_events(events.clone())
        .with_sessions(sessions.clone());
    let (ended, drops_while_blocked) = fx.run(async {
        let mut run = Box::pin(executor.execute(request(hold_then_later())));
        let ended = poll_fn(|cx| match run.as_mut().poll(cx) {
            Poll::Ready(result) => Poll::Ready(Some(outcome(&result))),
            Poll::Pending if entered.load(Ordering::SeqCst) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        })
        .await;
        (ended, drops.load(Ordering::SeqCst))
    });
    assert_eq!(ended, None, "the run ended instead of blocking");
    assert_eq!(drops_while_blocked, 0);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    let run = fx.executions().pop().expect("execution row");
    assert_eq!(run.status, ExecutionStatus::Running);
    assert_eq!(run.outputs_json, None);
    assert_eq!(
        summary(&fx.steps(run.id)),
        vec![row("hold", "running", None)]
    );
    assert_eq!(events.names(), vec!["pipeline_started", "step_started"]);
    assert!(sessions.closed().is_empty());
    assert_eq!(host.requests().len(), 1);
}

/// Inferred from pipeline_executor.py:583-664: a RUNNING step row is not replayed, so a resumed
/// run waits again on the same row and id, with the full timeout however long it already
/// waited.
#[test]
fn resumed_running_wait_waits_again_with_the_full_timeout() {
    let Some(fx) = Fixture::new() else { return };
    let definition = pipeline(json!({
        "name": NAME,
        "steps": [
            {"id": "first", "exec": "tool one"},
            {"id": "hold", "wait": {
                "completion_id": "${{ steps.first.output.stdout }}",
                "timeout": 30,
            }},
        ],
    }));
    let run = fx.seed_execution(NAME, ExecutionStatus::Running);
    let first = json!({"stdout": DONE_TEXT, "stderr": "", "exit_code": 0}).to_string();
    fx.seed_step(run, "first", StepStatus::Completed, Some(&first), None);
    let held = fx.seed_step(run, "hold", StepStatus::Running, None, None);
    fx.sql(&format!(
        "UPDATE step_executions SET started_at = started_at - interval '1 hour' WHERE id = {held};"
    ));
    let reply = json!({"status": "completed"});
    let host = Host::replying(Ok(reply.clone()));
    let runner = Runner::new();
    let executor = fx
        .executor(runner.clone(), Gate::open())
        .with_wait_host(host.clone());
    let mut resume = request(definition);
    resume.execution_id = Some(run);
    let result = fx.run(executor.execute(resume));
    assert_eq!(
        host.requests(),
        vec![asked(run, Some(Duration::from_secs(30)))]
    );
    assert_eq!(outcome(&result), "ok:completed");
    assert!(runner.commands().is_empty());
    let steps = fx.steps(run);
    assert_eq!(
        summary(&steps),
        vec![
            row("first", "completed", None),
            row("hold", "completed", None)
        ]
    );
    assert_eq!(steps[1].id, held);
    assert_eq!(steps[1].output_json, Some(reply));
}

/// pipeline_executor.py:583-600, control: a COMPLETED wait replays its stored output for the
/// steps after it and does not wait again.
#[test]
fn completed_wait_is_replayed_without_the_host() {
    let Some(fx) = Fixture::new() else { return };
    let definition = pipeline(json!({
        "name": NAME,
        "steps": [
            {"id": "hold", "wait": {"completion_id": DONE_TEXT}},
            {"id": "later", "exec": "tool ${{ steps.hold.output.run_id }}"},
        ],
    }));
    let run = fx.seed_execution(NAME, ExecutionStatus::Running);
    let stored = r#"{"run_id": "stored"}"#;
    fx.seed_step(run, "hold", StepStatus::Completed, Some(stored), None);
    let host = Host::replying(Ok(json!({"run_id": "fresh"})));
    let runner = Runner::new();
    let executor = fx
        .executor(runner.clone(), Gate::open())
        .with_wait_host(host.clone());
    let mut resume = request(definition);
    resume.execution_id = Some(run);
    let result = fx.run(executor.execute(resume));
    assert_eq!(outcome(&result), "ok:completed");
    assert_eq!(runner.commands(), vec!["tool stored"]);
    assert_eq!(
        fx.steps(run)[0].output_json,
        Some(json!({"run_id": "stored"}))
    );
    assert!(host.requests().is_empty());
}

/// pipeline_executor.py:626-676 (trap T10), control: a false condition skips the wait before
/// the gate sees it, and a gate that pauses the run stops it before the wait.
#[test]
fn condition_and_gate_run_before_the_wait() {
    let Some(fx) = Fixture::new() else { return };
    let host = Host::replying(Ok(json!({"status": "completed"})));
    let gate = Gate::requiring_approval("hold");
    let executor = fx
        .executor(Runner::new(), gate.clone())
        .with_wait_host(host.clone());
    let skipped = pipeline(json!({
        "name": NAME,
        "steps": [{
            "id": "hold",
            "condition": "false",
            "wait": {"completion_id": DONE_TEXT},
        }],
    }));
    let (text, _, steps) = launch(&fx, &executor, skipped);
    assert_eq!(text, "ok:completed");
    assert_eq!(summary(&steps), vec![row("hold", "skipped", None)]);
    assert!(gate.checked().is_empty());
    let (text, run, steps) = launch(&fx, &executor, hold(json!({"completion_id": DONE_TEXT})));
    assert_eq!(
        text,
        format!(
            "err:ApprovalRequired:Approval required for step 'hold' in execution '{}': needs a \
             human",
            run.id
        )
    );
    assert_eq!(gate.checked(), vec!["hold"]);
    assert_eq!(summary(&steps), vec![row("hold", "running", None)]);
    assert!(host.requests().is_empty());
}

/// pipeline_executor_steps.py:338-345, pipeline_executor.py:705-715: a wait that fails inside a
/// nested run fails the parent step with the wrapped text; after a timeout nothing follows the
/// prefix. The request names the nested run and the session it shares with its parent.
#[test]
fn nested_wait_failure_is_wrapped_for_the_parent() {
    let Some(fx) = Fixture::new() else { return };
    let mut child = hold(json!({"completion_id": DONE_TEXT}));
    child["name"] = json!("synthetic-child");
    let parent = pipeline(json!({
        "name": "synthetic-parent",
        "steps": [{"id": "call", "invoke_pipeline": "synthetic-child"}],
    }));
    let unknown = format!("\"Completion event '{DONE_TEXT}' not registered\"");
    for (failure, inner) in [
        (WaitFailure::NotRegistered, unknown.as_str()),
        (WaitFailure::TimedOut, ""),
    ] {
        let host = Host::replying(Err(failure));
        let executor = executor(&fx, &host)
            .with_loader(Loader::with(std::slice::from_ref(&child)))
            .with_sessions(Sessions::new());
        let result = fx.run(executor.execute(request(parent.clone())));
        let outer = format!("Step 'call' failed: {inner}");
        assert_eq!(outcome(&result), format!("err:StepFailed:{outer}"));
        let mut runs = fx.executions();
        let nested = runs.pop().expect("nested run");
        let calling = runs.pop().expect("parent run");
        let steps = fx.steps(calling.id);
        assert_eq!(summary(&steps), vec![row("call", "failed", Some(&outer))]);
        assert_eq!(
            steps[0].output_json,
            Some(json!({"pipeline": "synthetic-child", "error": inner}))
        );
        assert_eq!(calling.outputs_json, Some(json!({"error": outer})));
        assert_eq!(nested.pipeline_name, "synthetic-child");
        assert_eq!(
            summary(&fx.steps(nested.id)),
            vec![row("hold", "failed", Some(inner))]
        );
        assert_eq!(nested.outputs_json, Some(json!({"error": inner})));
        assert_eq!(
            host.requests(),
            vec![WaitRequest {
                session_id: Some(CHILD),
                ..asked(nested.id, DEFAULT)
            }]
        );
    }
}

/// pipeline_executor_steps.py:236-249: an unknown completion and a timeout are not step errors,
/// so `approve` returns the failed run instead of raising. The run's error text proves which
/// failure it was.
#[test]
fn approve_returns_the_failed_run_when_the_wait_fails() {
    let Some(fx) = Fixture::new() else { return };
    let definition = pipeline(json!({
        "name": NAME,
        "steps": [{
            "id": "hold",
            "wait": {"completion_id": DONE_TEXT},
            "approval": {"required": true},
        }],
    }));
    let unknown = format!("\"Completion event '{DONE_TEXT}' not registered\"");
    for (failure, token, error) in [
        (
            WaitFailure::NotRegistered,
            "synthetic-token-unknown",
            unknown.as_str(),
        ),
        (WaitFailure::TimedOut, "synthetic-token-timeout", ""),
    ] {
        let run = fx.seed_run(PROJECT, NAME, Some(&definition), &json!({}));
        fx.wait_at(run, "hold", token);
        let host = Host::replying(Err(failure));
        let executor = fx
            .executor(Runner::new(), Arc::new(fx.manager()))
            .with_wait_host(host.clone())
            .with_sessions(Sessions::new());
        let scope = gobby_core::mcp::LauncherScope::unbound();
        let result = fx.run(executor.approve(token, Some("synthetic-reviewer"), scope));
        assert_eq!(outcome_without(&result, token), "ok:failed");
        let returned = result.expect("the failed run");
        assert_eq!(
            (returned.id, returned.outputs_json),
            (run, Some(json!({"error": error})))
        );
        assert_eq!(
            summary(&fx.steps(run)),
            vec![row("hold", "failed", Some(error))]
        );
        assert_eq!(
            host.requests(),
            vec![WaitRequest {
                session_id: Some(CHILD),
                ..asked(run, DEFAULT)
            }]
        );
    }
}

/// Port rule, no Python counterpart, control: `Debug` of the executor names the host only as
/// set, and no `Debug` of a request, a failure, the returned run, its rows or its error shows
/// the result.
#[test]
fn debug_output_never_contains_the_result() {
    let Some(fx) = Fixture::new() else { return };
    let secret = "synthetic-secret-result";
    let bare = fx.executor(Runner::new(), Gate::open());
    assert!(format!("{bare:?}").contains("wait_host: false"));
    for reply in [json!({"data": secret}), json!({"error": secret})] {
        let host = Host::replying(Ok(reply));
        let executor = executor(&fx, &host);
        let definition = hold(json!({"completion_id": DONE_TEXT}));
        let result = fx.run(executor.execute(request(definition)));
        let run = fx.executions().pop().expect("execution row");
        let shown = format!("{executor:?}");
        assert!(shown.contains("wait_host: true"), "{shown}");
        for (what, text) in [
            ("executor", shown),
            ("result", format!("{result:?}")),
            ("requests", format!("{:?}", host.requests())),
            ("execution", format!("{run:?}")),
            ("steps", format!("{:?}", fx.steps(run.id))),
        ] {
            assert!(!text.contains(secret), "{what} shows the result");
        }
    }
    assert_eq!(
        format!("{:?}", [WaitFailure::NotRegistered, WaitFailure::TimedOut]),
        "[NotRegistered, TimedOut]"
    );
}
