//! The `mcp` step: the call the tool seam gets, and what every reply shape, recorded refusal and
//! host failure does to the step and the run. Pinned to `execute_mcp_step`
//! (`src/gobby/workflows/pipeline/handlers.py:25-149`) and the Python tests
//! `tests/workflows/test_mcp_step.py`.
//!
//! The host is a fake that answers from a script. It stands for the adapter, so the refusals the
//! adapter decides appear here only as its answers. The behavior without a host is pinned in
//! `executor_steps.rs`. "Ruling" means a coordinator ruling on #26706.

mod executor_support;

use std::future::{Future, pending, poll_fn};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;

use gobby_pipelines::executions::{
    ExecutionStatus, ExecutionStore, PipelineExecution, StepExecution, StepStatus,
};
use gobby_pipelines::executor::{
    BoxFuture, ExecuteRequest, Executor, SdkReply, ToolCall, ToolCallFailure, ToolHost, ToolReply,
    step_invocation_id,
};
use serde_json::{Value, json};
use uuid::Uuid;

use executor_support::{
    CALLER, CHILD, Delivery, Events, Fixture, Gate, Hook, Loader, Log, PROJECT, Runner, SYSTEM,
    Sessions, cancel_hook, exit, object, outcome, outcome_without, pipeline, renderer, row,
    summary,
};

const NAME: &str = "synthetic-alpha";
const UNKNOWN: &str = "Unknown MCP tool error";
const UNAVAILABLE: &str = "tool_proxy_getter returned None";
const UNRESOLVED: &str = "spawnable_agents: pipeline caller session cannot be resolved";

type Answer = Result<ToolReply, ToolCallFailure>;

/// A [`ToolHost`] that records every call, runs a hook inside it, then answers.
struct Host {
    answer: Answer,
    during: Option<Hook>,
    calls: Mutex<Vec<Value>>,
}

impl Host {
    fn answering(answer: Answer) -> Arc<Self> {
        Arc::new(Self {
            answer,
            during: None,
            calls: Mutex::new(Vec::new()),
        })
    }

    /// Answers with an internal tool's reply.
    fn value(reply: Value) -> Arc<Self> {
        Self::answering(Ok(ToolReply::Value(reply)))
    }

    fn during(hook: Hook, reply: Value) -> Arc<Self> {
        Arc::new(Self {
            answer: Ok(ToolReply::Value(reply)),
            during: Some(hook),
            calls: Mutex::new(Vec::new()),
        })
    }

    /// Each call as [`called`] shows it; `Debug` of a [`ToolCall`] hides its arguments.
    fn calls(&self) -> Vec<Value> {
        self.calls.lock().unwrap().clone()
    }

    /// One field of each call.
    fn each(&self, field: &str) -> Vec<Value> {
        self.calls()
            .iter()
            .map(|call| call[field].clone())
            .collect()
    }
}

impl ToolHost for Host {
    fn call(&self, call: ToolCall) -> BoxFuture<'_, Answer> {
        let during = self.during.as_ref().map(|hook| hook(call.execution_id));
        self.calls.lock().unwrap().push(json!({
            "server": call.server,
            "tool": call.tool,
            "arguments": call.arguments,
            "project": call.project_id,
            "execution": call.execution_id,
            "step": call.step_execution_id,
            "session": call.session_id,
        }));
        let answer = self.answer.clone();
        Box::pin(async move {
            if let Some(during) = during {
                during.await;
            }
            answer
        })
    }
}

/// The call [`ask`] makes from `execution` and its step row `step`, for [`PROJECT`].
fn called(execution: Uuid, step: i32, session: Uuid, arguments: Value) -> Value {
    json!({
        "server": "synthetic",
        "tool": "echo",
        "arguments": arguments,
        "project": PROJECT,
        "execution": execution,
        "step": step,
        "session": session,
    })
}

/// The step `ask`, which calls `synthetic:echo` with `arguments`.
fn ask(arguments: Value) -> Value {
    json!({"id": "ask", "mcp": {"server": "synthetic", "tool": "echo", "arguments": arguments}})
}

fn steps_of(steps: Value) -> Value {
    pipeline(json!({"name": NAME, "steps": steps}))
}

/// The step `ask`, then the step `later`.
fn ask_then_later() -> Value {
    steps_of(json!([ask(json!({})), {"id": "later", "exec": "tool later"}]))
}

/// One step `ask` with this exact `mcp` block, not normalized: the definition model refuses
/// some of these blocks and fills in the missing keys of others.
fn raw(mcp: Value) -> Value {
    json!({"name": NAME, "steps": [{"id": "ask", "mcp": mcp}]})
}

/// One step `ask` with `on_refused` set to `mode`.
fn on_refused(mode: &str) -> Value {
    let mut step = ask(json!({}));
    step["mcp"]["on_refused"] = json!(mode);
    steps_of(json!([step]))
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

fn executor(fx: &Fixture, host: &Arc<Host>) -> Executor {
    fx.executor(Runner::new(), Gate::open())
        .with_tool_host(host.clone())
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

/// Run `definition`, whose one step is `ask`, against `answer`: the outcome, the step row, its
/// stored output and the number of calls.
fn result(fx: &Fixture, definition: Value, answer: Answer) -> Value {
    let host = Host::answering(answer);
    let (text, _, steps) = launch(fx, &executor(fx, &host), definition);
    json!([
        text,
        summary(&steps),
        steps[0].output_json,
        host.calls().len()
    ])
}

/// [`result`] of a plain step for each internal reply.
fn results(fx: &Fixture, replies: &[Value]) -> Vec<Value> {
    replies
        .iter()
        .map(|reply| {
            let definition = steps_of(json!([ask(json!({}))]));
            result(fx, definition, Ok(ToolReply::Value(reply.clone())))
        })
        .collect()
}

/// [`result`] when the step completes with `output`.
fn completed(output: &Value) -> Value {
    json!(["ok:completed", [["ask", "completed", null]], output, 1])
}

/// The step error of a tool that answered `error` (handlers.py:119-122, 140-143).
fn returned(error: &str) -> String {
    format!("MCP step ask failed: synthetic:echo returned error: {error}")
}

/// [`result`] when the handler refuses the reply: no output is stored.
fn refused(error: &str) -> Value {
    let error = returned(error);
    json!([
        format!("err:StepFailed:{error}"),
        [["ask", "failed", error]],
        null,
        1
    ])
}

/// [`result`] when the handler passes the reply and the output rules fail it: `output` is kept.
fn classified(error: &str, output: &Value) -> Value {
    json!([
        format!("err:StepFailed:{error}"),
        [["ask", "failed", error]],
        output,
        1
    ])
}

fn sdk(text: &[&str], is_error: bool, structured_content: Option<Value>) -> Answer {
    Ok(ToolReply::Sdk(SdkReply {
        text: text.iter().map(|item| (*item).to_owned()).collect(),
        is_error,
        structured_content,
    }))
}

/// handlers.py:146-149, pipeline_executor.py:718-745; test_mcp_step.py
/// `test_mcp_step_executes_in_pipeline`: the reply is the step output, in the row, in
/// `step_completed` and for later steps.
#[test]
fn reply_object_becomes_the_step_output() {
    let Some(fx) = Fixture::new() else { return };
    let definition = pipeline(json!({
        "name": NAME,
        "steps": [
            ask(json!({"n": 1})),
            {"id": "later", "exec": "tool ${{ steps.ask.output.run_id }}"},
        ],
        "outputs": {"state": "${{ steps.ask.output.state }}"},
    }));
    let reply = json!({"run_id": "r-1", "state": "open", "detail": {"notes": [1, null]}});
    let host = Host::value(reply.clone());
    let runner = Runner::new();
    let events = Events::new();
    let executor = fx
        .executor(runner.clone(), Gate::open())
        .with_tool_host(host.clone())
        .with_events(events.clone());
    let (text, run, steps) = launch(&fx, &executor, definition);
    assert_eq!(text, "ok:completed");
    assert_eq!(
        summary(&steps),
        vec![
            row("ask", "completed", None),
            row("later", "completed", None)
        ]
    );
    assert_eq!(steps[0].output_json, Some(reply.clone()));
    assert_eq!(
        events.payloads()[2],
        (
            "step_completed".to_owned(),
            json!({"step_id": "ask", "step_name": "ask", "output": reply})
        )
    );
    assert_eq!(runner.commands(), vec!["tool r-1"]);
    assert_eq!(run.outputs_json, Some(json!({"state": "open"})));
    assert_eq!(
        host.calls(),
        vec![called(run.id, steps[0].id, CALLER, json!({"n": 1}))]
    );
}

/// Ruling 3; handlers.py:57-78, 103-109; test_pipeline_executor_child_session.py
/// `test_mcp_steps_use_child_session_id`: the call names the project of the execution row, the
/// execution, the running step row and the run's own child session. The resumed run's row belongs
/// to another project than the one its caller names.
#[test]
fn call_carries_the_persisted_project_execution_step_row_and_session() {
    let Some(fx) = Fixture::new() else { return };
    let foreign = Uuid::from_u128(0x7731_0000_0000_4000_8000_0000_0000_0002);
    fx.sql(&format!(
        "INSERT INTO projects (id, name) VALUES ('{foreign}', 'synthetic second project');"
    ));
    let definition = steps_of(json!([ask(json!({"n": 1}))]));
    let seeded = fx.seed_run(foreign, NAME, None, &json!({}));
    let host = Host::value(json!({"a": 1}));
    let executor = Executor::new(
        fx.store_for(None),
        renderer(),
        Gate::open(),
        Runner::new(),
        SYSTEM,
    )
    .with_tool_host(host.clone())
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
    let expected = |execution: Uuid, project: Uuid| {
        let steps = fx
            .run(fx.store_for(None).get_steps_for_execution(execution))
            .expect("read steps");
        let mut call = called(execution, steps[0].id, CHILD, json!({"n": 1}));
        call["project"] = json!(project);
        call
    };
    assert_eq!(
        host.calls(),
        vec![expected(launched_id, PROJECT), expected(seeded, foreign)]
    );
    assert_eq!(outcome(&launched), "ok:completed");
    assert_eq!(outcome(&resumed), "ok:completed");
}

/// handlers.py:71-72 (trap T11); test_pipeline_executor_child_session.py
/// `test_nested_pipeline_inherits_session`: a nested run's call names the nested execution and
/// its step row, and the session it shares with its parent.
#[test]
fn nested_call_carries_the_childs_execution_and_the_shared_session() {
    let Some(fx) = Fixture::new() else { return };
    let mut child = steps_of(json!([ask(json!({"n": 1}))]));
    child["name"] = json!("synthetic-child");
    let parent = steps_of(json!([{"id": "call", "invoke_pipeline": "synthetic-child"}]));
    let host = Host::value(json!({"a": 1}));
    let executor = executor(&fx, &host)
        .with_loader(Loader::with(&[child]))
        .with_sessions(Sessions::new());
    let result = fx.run(executor.execute(request(parent)));
    let nested = fx
        .executions()
        .into_iter()
        .find(|run| run.pipeline_name == "synthetic-child")
        .expect("nested run");
    let step = fx.steps(nested.id)[0].id;
    assert_eq!(
        host.calls(),
        vec![called(nested.id, step, CHILD, json!({"n": 1}))]
    );
    assert_eq!(outcome(&result), "ok:completed");
}

/// renderer.py:195-198, 238-336; test_mcp_step.py
/// `test_string_input_default_and_override_reach_mcp_argument`, test_pipeline_input_types.py
/// `test_integer_inputs_keep_native_values_in_mcp_arguments`: a pure template keeps its type, text
/// from an untyped source is coerced, a string input stays text, and only top-level nulls go.
#[test]
fn rendered_arguments_reach_the_host_typed_and_without_top_level_nulls() {
    let Some(fx) = Fixture::new() else { return };
    let definition = pipeline(json!({
        "name": NAME,
        "inputs": {
            "count": {"default": 3},
            "tags": {"default": ["a", 1]},
            "text": {"type": "string", "default": "600"},
            "given": {"type": "string", "default": "unused"},
            "unset": {},
        },
        "steps": [
            {"id": "first", "exec": "tool one"},
            ask(json!({
                "count": "${{ inputs.count }}",
                "tags": "${{ inputs.tags }}",
                "coerced": "${{ steps.first.output.stdout }}",
                "text": "${{ inputs.text }}",
                "given": "${{ inputs.given }}",
                "mixed": "n-${{ inputs.count }}",
                "literal": "600",
                "flag": true,
                "nested": {"unset": "${{ inputs.unset }}", "null": null},
                "unset": "${{ inputs.unset }}",
                "null": null,
            })),
        ],
    }));
    let host = Host::value(json!({"a": 1}));
    let runner = Runner::with(&[("tool one", exit(0, "600", ""))]);
    let executor = fx
        .executor(runner, Gate::open())
        .with_tool_host(host.clone());
    let mut call = request(definition);
    call.inputs = object(json!({"given": 12}));
    let result = fx.run(executor.execute(call));
    assert_eq!(
        host.each("arguments"),
        vec![json!({
            "count": 3,
            "tags": ["a", 1],
            "coerced": 600,
            "text": "600",
            "given": "12",
            "mixed": "n-3",
            "literal": "600",
            "flag": true,
            "nested": {"unset": null, "null": null},
        })]
    );
    assert_eq!(outcome(&result), "ok:completed");
}

/// handlers.py:106 (`arguments or {}`); test_mcp_step.py `test_mcp_step_no_arguments`: a step
/// without arguments, with null or empty ones, or whose arguments all render to null calls with
/// an empty object.
#[test]
fn absent_null_and_fully_dropped_arguments_are_an_empty_object() {
    let Some(fx) = Fixture::new() else { return };
    let host = Host::value(json!({"a": 1}));
    let executor = executor(&fx, &host);
    let unset = pipeline(json!({
        "name": NAME,
        "inputs": {"unset": {}},
        "steps": [ask(json!({"gone": "${{ inputs.unset }}", "null": null}))],
    }));
    let outcomes: Vec<String> = [
        raw(json!({"server": "synthetic", "tool": "echo"})),
        steps_of(json!([ask(Value::Null)])),
        steps_of(json!([ask(json!({}))])),
        unset,
    ]
    .into_iter()
    .map(|definition| launch(&fx, &executor, definition).0)
    .collect();
    assert_eq!(host.each("arguments"), vec![json!({}); 4]);
    assert_eq!(outcomes, vec!["ok:completed"; 4]);
}

/// renderer.py:163-225, handlers.py:103-105: only the arguments render. A template in the server
/// or tool name is passed as literal text.
#[test]
fn server_and_tool_are_passed_unrendered() {
    let Some(fx) = Fixture::new() else { return };
    let definition = pipeline(json!({
        "name": NAME,
        "inputs": {"name": {"default": "other"}},
        "steps": [{"id": "ask", "mcp": {
            "server": "${{ inputs.name }}",
            "tool": "echo-${{ inputs.name }}",
        }}],
    }));
    let host = Host::value(json!({"a": 1}));
    let (text, _, _) = launch(&fx, &executor(&fx, &host), definition);
    assert_eq!(
        (host.each("server"), host.each("tool")),
        (
            vec![json!("${{ inputs.name }}")],
            vec![json!("echo-${{ inputs.name }}")]
        )
    );
    assert_eq!(text, "ok:completed");
}

/// Ruling 7, no Python counterpart (its model is typed): a raw block the definition model refuses
/// fails with the model's own text (`src/model.rs`, `mcp`) and the host is never asked. Without a
/// host the missing proxy is reported first (handlers.py:36-39).
#[test]
fn malformed_raw_mcp_blocks_are_refused_before_the_host() {
    let Some(fx) = Fixture::new() else { return };
    let hostless = fx.executor(Runner::new(), Gate::open());
    assert_eq!(
        launch(&fx, &hostless, raw(json!("synthetic:echo"))).0,
        "err:Runtime:MCP step ask requires tool_proxy_getter but none configured"
    );
    let arguments = "mcp.arguments must be an object";
    let server = "mcp.server must be a string";
    let tool = "mcp.tool must be a string";
    let mode = "mcp.on_refused must be fail or record";
    let cases = [
        (json!("synthetic:echo"), "mcp must be an object"),
        (json!({"tool": "echo"}), server),
        (json!({"server": null, "tool": "echo"}), server),
        (json!({"server": 7, "tool": 7, "arguments": 7}), server),
        (json!({"server": "synthetic"}), tool),
        (json!({"server": "synthetic", "tool": ["echo"]}), tool),
        (
            json!({"server": "synthetic", "tool": "echo", "arguments": ["a"]}),
            arguments,
        ),
        (
            json!({"server": "synthetic", "tool": "echo", "arguments": "a"}),
            arguments,
        ),
        (
            json!({"server": "synthetic", "tool": "echo", "arguments": false}),
            arguments,
        ),
        (
            json!({"server": "synthetic", "tool": "echo", "on_refused": "skip"}),
            mode,
        ),
        (
            json!({"server": "synthetic", "tool": "echo", "on_refused": null}),
            mode,
        ),
    ];
    let reply = Ok(ToolReply::Value(json!({"a": 1})));
    let (seen, expected): (Vec<Value>, Vec<Value>) = cases
        .into_iter()
        .map(|(mcp, error)| {
            (
                result(&fx, raw(mcp), reply.clone()),
                json!([
                    format!("err:Invalid:{error}"),
                    [["ask", "failed", error]],
                    null,
                    0
                ]),
            )
        })
        .unzip();
    assert_eq!(seen, expected);
}

/// handlers.py:145-149 (trap T5): a true `success` is dropped and the other keys keep their
/// order. Two keys follow it, so a swapping removal would show.
#[test]
fn true_success_marker_is_stripped_and_key_order_kept() {
    let Some(fx) = Fixture::new() else { return };
    let cases = [
        (
            json!({"z": 1, "success": true, "y": 2, "a": 3}),
            r#"{"z":1,"y":2,"a":3}"#,
        ),
        (json!({"success": true}), "{}"),
    ];
    for (reply, expected) in cases {
        let events = Events::new();
        let executor = executor(&fx, &Host::value(reply)).with_events(events.clone());
        let definition = steps_of(json!([ask(json!({}))]));
        let (text, _, steps) = launch(&fx, &executor, definition);
        let emitted = events
            .payloads()
            .iter()
            .find(|(event, _)| event == "step_completed")
            .map(|(_, payload)| payload["output"].to_string());
        assert_eq!(
            (text.as_str(), emitted.as_deref()),
            ("ok:completed", Some(expected))
        );
        assert_eq!(
            steps[0].output_json,
            Some(serde_json::from_str(expected).expect("expected output"))
        );
    }
}

/// handlers.py:132, 146-149: a reply that is not an object is the output unchanged. A null one
/// stores no output.
#[test]
fn non_object_replies_pass_through() {
    let Some(fx) = Fixture::new() else { return };
    let replies = [
        json!([1, "a", null, {"error": "x"}]),
        json!("plain text"),
        json!(""),
        json!(7),
        json!(2.5),
        json!(true),
        json!(false),
        json!(null),
    ];
    let expected: Vec<Value> = replies.iter().map(completed).collect();
    assert_eq!(results(&fx, &replies), expected);
    let last = fx.executions().pop().expect("the run of the null reply");
    assert_eq!(fx.steps(last.id)[0].output_json, None);
}

/// What a run of [`ask_then_later`] against `answer` leaves behind, in one value.
fn failed_run(fx: &Fixture, answer: Answer) -> Value {
    let host = Host::answering(answer);
    let log = Arc::new(Log::default());
    let events = Events::logging(log.clone());
    let runner = Runner::new();
    let executor = fx
        .executor(runner.clone(), Gate::open())
        .with_tool_host(host.clone())
        .with_events(events.clone())
        .with_delivery(Arc::new(Delivery { log: log.clone() }));
    let (text, run, steps) = launch(fx, &executor, ask_then_later());
    json!({
        "outcome": text,
        "steps": summary(&steps),
        "output": steps[0].output_json,
        "run": [run.status.as_str(), run.outputs_json],
        "log": log.entries(),
        "last_payload": events.payloads().pop().map(|(_, payload)| payload),
        "commands": runner.commands(),
        "calls": host.calls().len(),
    })
}

/// [`failed_run`] when the step and the run fail with exactly `error`.
fn failed_with(kind: &str, error: &str) -> Value {
    json!({
        "outcome": format!("err:{kind}:{error}"),
        "steps": [["ask", "failed", error]],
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
        "calls": 1,
    })
}

/// handlers.py:132-143, pipeline_executor.py:819-892; ruling 2; test_mcp_step.py
/// `test_mcp_step_raises_on_failure_result` and
/// `test_mcp_failure_is_an_operator_visible_step_error`: the tool's text, unchanged, ends up in
/// the step, the run, the webhook, the event and the notice. No output is stored.
#[test]
fn false_success_fails_the_run_with_the_tool_error() {
    let Some(fx) = Fixture::new() else { return };
    let error = "tool broke on 'a b'\nsecond line";
    let reply = json!({"success": false, "error": error, "detail": "dropped"});
    assert_eq!(
        failed_run(&fx, Ok(ToolReply::Value(reply))),
        failed_with("StepFailed", &returned(error))
    );
}

/// handlers.py:136 (trap T3); test_mcp_step.py
/// `test_mcp_step_failure_with_null_error_names_no_none`: a failure whose `error` is missing or
/// falsy still fails, with the fallback text.
#[test]
fn falsy_or_missing_error_reads_unknown_tool_error() {
    let Some(fx) = Fixture::new() else { return };
    let replies = [
        json!({"success": false}),
        json!({"success": false, "error": null}),
        json!({"success": false, "error": ""}),
        json!({"success": false, "error": 0}),
        json!({"success": false, "error": false}),
        json!({"success": false, "error": []}),
        json!({"success": false, "error": {}}),
        json!({"error": ""}),
        json!({"error": false}),
    ];
    assert_eq!(results(&fx, &replies), vec![refused(UNKNOWN); 9]);
}

/// handlers.py:136-143 (trap T4): an error that is not text is written as Python's `str()` does,
/// not as JSON.
#[test]
fn non_text_errors_use_the_python_text() {
    let Some(fx) = Fixture::new() else { return };
    let cases = [
        (json!({"a": null, "b": true}), "{'a': None, 'b': True}"),
        (json!(["x", 1]), "['x', 1]"),
        (json!(42), "42"),
        (json!(1.5), "1.5"),
        (json!(true), "True"),
    ];
    let replies: Vec<Value> = cases
        .iter()
        .map(|(error, _)| json!({"success": false, "error": error}))
        .collect();
    let expected: Vec<Value> = cases.iter().map(|(_, text)| refused(text)).collect();
    assert_eq!(results(&fx, &replies), expected);
}

/// handlers.py:132-135 (trap T2): an `error` fails the step unless `success` is the boolean true.
/// A truthy value is not enough.
#[test]
fn error_without_a_true_success_fails() {
    let Some(fx) = Fixture::new() else { return };
    let replies = [
        json!({"error": "x"}),
        json!({"success": null, "error": "x"}),
        json!({"success": 0, "error": "x"}),
        json!({"success": 1, "error": "x"}),
        json!({"success": "true", "error": "x"}),
    ];
    assert_eq!(results(&fx, &replies), vec![refused("x"); 5]);
}

/// handlers.py:132-135, 146-147 (trap T2): without an `error` only the boolean false fails. Any
/// other `success` is dropped like a true one.
#[test]
fn non_boolean_false_success_without_an_error_completes() {
    let Some(fx) = Fixture::new() else { return };
    let replies = [
        json!({"success": 0, "a": 1}),
        json!({"success": "false", "a": 1}),
        json!({"success": "", "a": 1}),
        json!({"success": null, "a": 1}),
    ];
    assert_eq!(results(&fx, &replies), vec![completed(&json!({"a": 1})); 4]);
}

/// handlers.py:132-149, pipeline_executor.py:704-716 (trap T1): a true `success` passes the
/// handler even with an `error`. The output rules then fail the step with their own text and keep
/// the output.
#[test]
fn true_success_with_an_error_fails_in_classification_and_keeps_its_output() {
    let Some(fx) = Fixture::new() else { return };
    let replies = [
        json!({"success": true, "error": "x", "a": 1}),
        json!({"success": true, "error": ""}),
    ];
    assert_eq!(
        results(&fx, &replies),
        vec![
            classified("Step 'ask' failed: x", &json!({"error": "x", "a": 1})),
            classified("Step 'ask' failed: ", &json!({"error": ""})),
        ]
    );
}

/// handlers.py:128-135; test_mcp_step.py `test_mcp_step_passes_success_reply_with_null_error` and
/// `test_step_output_with_null_error_completes`: a null `error` is no failure and stays in the
/// output.
#[test]
fn null_error_completes_the_step() {
    let Some(fx) = Fixture::new() else { return };
    let replies = [
        json!({"success": true, "error": null, "a": 1}),
        json!({"error": null, "a": 1}),
    ];
    let output = json!({"error": null, "a": 1});
    assert_eq!(results(&fx, &replies), vec![completed(&output); 2]);
}

/// pipeline_executor.py:685-724: a reply follows the output rules of any step: a non-zero
/// `exit_code` fails it, and a JSON object on `stdout` merges into it.
#[test]
fn exit_code_and_stdout_in_a_reply_follow_the_output_rules() {
    let Some(fx) = Fixture::new() else { return };
    let exited = json!({"exit_code": 3, "stderr": "broke"});
    let printed = json!({"success": true, "exit_code": 0, "stdout": "{\"merged\": 1}\n"});
    assert_eq!(
        results(&fx, &[exited.clone(), printed]),
        vec![
            classified("Step 'ask' failed with exit code 3: broke", &exited),
            completed(&json!({"exit_code": 0, "stdout": "{\"merged\": 1}\n", "merged": 1})),
        ]
    );
}

/// handlers.py:137-139; test_runbook_pipeline.py
/// `test_recorded_layout_refusal_completes_with_skipped_seat`: with `on_refused: record` a
/// forbidden reply completes the step with the refusal, which later steps read. The error keeps
/// its JSON type, and a falsy one becomes the fallback text.
#[test]
fn recorded_forbidden_completes_with_the_refusal() {
    let Some(fx) = Fixture::new() else { return };
    let mut step = ask(json!({}));
    step["mcp"]["on_refused"] = json!("record");
    let definition = steps_of(json!([
        step,
        {"id": "later", "exec": "tool ${{ steps.ask.output.refused.code }}"},
    ]));
    let cases = [
        (
            json!({"success": false, "error": "not yours", "code": "forbidden", "a": 1}),
            json!("not yours"),
        ),
        (
            json!({"error": {"why": null}, "code": "forbidden"}),
            json!({"why": null}),
        ),
        (
            json!({"success": false, "code": "forbidden"}),
            json!(UNKNOWN),
        ),
        (
            json!({"success": false, "error": "", "code": "forbidden"}),
            json!(UNKNOWN),
        ),
    ];
    let (seen, expected): (Vec<Value>, Vec<Value>) = cases
        .into_iter()
        .map(|(reply, error)| {
            let runner = Runner::new();
            let executor = fx
                .executor(runner.clone(), Gate::open())
                .with_tool_host(Host::value(reply));
            let (text, _, steps) = launch(&fx, &executor, definition.clone());
            (
                json!([
                    text,
                    summary(&steps),
                    steps[0].output_json,
                    runner.commands()
                ]),
                json!([
                    "ok:completed",
                    [["ask", "completed", null], ["later", "completed", null]],
                    {"refused": {"code": "forbidden", "error": error}},
                    ["tool forbidden"],
                ]),
            )
        })
        .unzip();
    assert_eq!(seen, expected);
}

/// handlers.py:132-143 (traps T8, T9): recording needs the mode `record`, a failing reply and the
/// exact `code`. `error_code` is another key, and an absent mode means `fail`.
#[test]
fn record_applies_only_to_a_failed_forbidden_reply() {
    let Some(fx) = Fixture::new() else { return };
    let forbidden = json!({"success": false, "error": "x", "code": "forbidden"});
    let passed = json!({"code": "forbidden", "a": 1});
    let record = || on_refused("record");
    let cases = [
        (
            record(),
            json!({"success": false, "error": "x", "code": "denied"}),
            refused("x"),
        ),
        (
            record(),
            json!({"success": false, "error": "x", "code": "Forbidden"}),
            refused("x"),
        ),
        (
            record(),
            json!({"success": false, "error": "x", "error_code": "forbidden"}),
            refused("x"),
        ),
        (
            record(),
            json!({"success": true, "error": "x", "code": "forbidden"}),
            classified(
                "Step 'ask' failed: x",
                &json!({"error": "x", "code": "forbidden"}),
            ),
        ),
        (record(), passed.clone(), completed(&passed)),
        (on_refused("fail"), forbidden.clone(), refused("x")),
        (
            raw(json!({"server": "synthetic", "tool": "echo"})),
            forbidden,
            refused("x"),
        ),
    ];
    let (seen, expected): (Vec<Value>, Vec<Value>) = cases
        .into_iter()
        .map(|(definition, reply, expected)| {
            let answer = Ok(ToolReply::Value(reply));
            (result(&fx, definition, answer), expected)
        })
        .unzip();
    assert_eq!(seen, expected);
}

/// handlers.py:116-126 (trap T7); test_mcp_step.py `test_mcp_step_converts_sdk_success_result`:
/// the text items are joined by newlines and structured content goes under `structured_content`
/// unless it is null. The output rules do not look inside it.
#[test]
fn sdk_text_is_joined_and_structured_content_kept() {
    let Some(fx) = Fixture::new() else { return };
    let nested = json!({"error": "x", "exit_code": 3});
    let cases = [
        (
            sdk(&["one", "two"], false, None),
            json!({"result": "one\ntwo"}),
        ),
        (sdk(&[], false, None), json!({"result": ""})),
        (
            sdk(&["one"], false, Some(Value::Null)),
            json!({"result": "one"}),
        ),
        (
            sdk(&["one"], false, Some(json!({}))),
            json!({"result": "one", "structured_content": {}}),
        ),
        (
            sdk(&["one"], false, Some(nested.clone())),
            json!({"result": "one", "structured_content": nested}),
        ),
    ];
    let (seen, expected): (Vec<Value>, Vec<Value>) = cases
        .into_iter()
        .map(|(answer, output)| {
            let definition = steps_of(json!([ask(json!({}))]));
            (result(&fx, definition, answer), completed(&output))
        })
        .unzip();
    assert_eq!(seen, expected);
}

/// handlers.py:116-122 (trap T8); test_mcp_step.py `test_mcp_step_fails_closed_on_sdk_error_result`:
/// an SDK error fails the step with its joined text, also under `on_refused: record`, and its
/// structured content is dropped. Without text the message ends after the colon and a space.
#[test]
fn sdk_error_fails_with_its_text_even_when_recording() {
    let Some(fx) = Fixture::new() else { return };
    let structured = Some(json!({"error": "x", "code": "forbidden"}));
    let seen: Vec<Value> = [
        ("fail", sdk(&["one", "two"], true, None)),
        ("record", sdk(&["one"], true, structured)),
        ("record", sdk(&[], true, None)),
    ]
    .into_iter()
    .map(|(mode, answer)| result(&fx, on_refused(mode), answer))
    .collect();
    assert_eq!(seen, vec![refused("one\ntwo"), refused("one"), refused("")]);
}

/// handlers.py:116, 132 (trap T6): the reply's kind comes from the host. An internal reply that
/// looks like an SDK result is an ordinary object.
#[test]
fn sdk_shaped_object_in_a_plain_reply_stays_an_object() {
    let Some(fx) = Fixture::new() else { return };
    let content = json!([{"type": "text", "text": "one"}]);
    let replies = [
        json!({"content": content, "isError": true, "structuredContent": {"a": 1}}),
        json!({"content": content, "is_error": true}),
    ];
    let expected: Vec<Value> = replies.iter().map(completed).collect();
    assert_eq!(results(&fx, &replies), expected);
}

/// handlers.py:41-43, 80-86, 103-109; rulings 1, 2 and 4; test_mcp_step.py
/// `test_mcp_step_raises_when_tool_proxy_returns_none` and
/// `test_pipeline_spawn_refuses_unresolved_supplied_caller` (the text only): each host failure
/// fails the run with its own text and no prefix, after one call.
#[test]
fn host_failures_store_their_own_texts() {
    let Some(fx) = Fixture::new() else { return };
    let seen: Vec<Value> = [
        ToolCallFailure::Unavailable,
        ToolCallFailure::CallerUnresolved,
        ToolCallFailure::Failed("synthetic: the call may have run".to_owned()),
    ]
    .into_iter()
    .map(|failure| failed_run(&fx, Err(failure)))
    .collect();
    assert_eq!(
        seen,
        vec![
            failed_with("Runtime", UNAVAILABLE),
            failed_with("Runtime", UNRESOLVED),
            failed_with("Host", "synthetic: the call may have run"),
        ]
    );
}

/// pipeline_executor.py:650-664, 802: while the call is open, the run and the step read RUNNING,
/// no later step has a row and the child session is open. Read inside the call.
#[test]
fn run_and_step_read_running_while_the_call_is_open() {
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
                    .expect("read the open run")
                    .expect("open run");
                let steps = store
                    .get_steps_for_execution(execution_id)
                    .await
                    .expect("read the open steps");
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
    let host = Host::during(look, json!({"a": 1}));
    let executor = executor(&fx, &host)
        .with_events(events)
        .with_sessions(sessions.clone());
    let (text, _, _) = launch(&fx, &executor, ask_then_later());
    assert_eq!(
        *seen.lock().unwrap(),
        vec![json!({
            "run": "running",
            "session": CHILD,
            "steps": [["ask", "running", null]],
            "output": null,
            "events": ["pipeline_started", "step_started"],
            "closed": [],
        })]
    );
    assert_eq!(text, "ok:completed");
    assert_eq!(sessions.closed(), vec![CHILD]);
}

/// pipeline_executor.py:678-684: a cancellation persisted while the call is open discards the
/// reply: the cancelled row is returned, the step gets no output and nothing runs after it.
#[test]
fn cancel_during_the_call_discards_the_reply() {
    let Some(fx) = Fixture::new() else { return };
    let host = Host::during(
        cancel_hook(fx.pool()),
        json!({"success": true, "error": "ignored"}),
    );
    let events = Events::new();
    let sessions = Sessions::new();
    let runner = Runner::new();
    let executor = fx
        .executor(runner.clone(), Gate::open())
        .with_tool_host(host.clone())
        .with_events(events.clone())
        .with_sessions(sessions.clone());
    let (text, run, steps) = launch(&fx, &executor, ask_then_later());
    assert_eq!(text, "ok:cancelled");
    assert_eq!(run.status, ExecutionStatus::Cancelled);
    assert_eq!(run.outputs_json, None);
    assert_eq!(summary(&steps), vec![row("ask", "running", None)]);
    assert_eq!(steps[0].output_json, None);
    assert_eq!(events.names(), vec!["pipeline_started", "step_started"]);
    assert!(runner.commands().is_empty());
    assert_eq!(sessions.closed(), vec![CHILD]);
    assert_eq!(host.calls().len(), 1);
}

/// Counts how often the call that owns it is dropped.
struct CountDrop(Arc<AtomicUsize>);

impl Drop for CountDrop {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// Inferred from Python cancelling the background task (`cancel_pipeline`), which ends the await
/// at handlers.py:103: dropping the run drops the open call with it and writes nothing. The run
/// is polled only until it ends or enters the host.
#[test]
fn dropping_the_run_drops_the_call() {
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
    let host = Host::during(block, json!({"a": 1}));
    let events = Events::new();
    let sessions = Sessions::new();
    let executor = executor(&fx, &host)
        .with_events(events.clone())
        .with_sessions(sessions.clone());
    let (ended, drops_while_open) = fx.run(async {
        let mut run = Box::pin(executor.execute(request(ask_then_later())));
        let ended = poll_fn(|cx| match run.as_mut().poll(cx) {
            Poll::Ready(result) => Poll::Ready(Some(outcome(&result))),
            Poll::Pending if entered.load(Ordering::SeqCst) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        })
        .await;
        (ended, drops.load(Ordering::SeqCst))
    });
    assert_eq!(ended, None, "the run ended instead of blocking");
    assert_eq!(drops_while_open, 0);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    let run = fx.executions().pop().expect("execution row");
    assert_eq!(run.status, ExecutionStatus::Running);
    assert_eq!(run.outputs_json, None);
    assert_eq!(
        summary(&fx.steps(run.id)),
        vec![row("ask", "running", None)]
    );
    assert_eq!(events.names(), vec!["pipeline_started", "step_started"]);
    assert!(sessions.closed().is_empty());
    assert_eq!(host.calls().len(), 1);
}

/// pipeline_executor.py:67-69, 583-664; test_runbook_pipeline.py
/// `test_restart_reruns_on_same_child`: a RUNNING step row is not replayed, so a resumed run calls
/// again from the same row, and a templated invocation id has the same value as before.
#[test]
fn resumed_running_step_calls_again_with_the_same_invocation_id() {
    let Some(fx) = Fixture::new() else { return };
    let definition = steps_of(json!([
        {"id": "first", "exec": "tool one"},
        ask(json!({"key": "${{ invocation_id }}", "from": "${{ steps.first.output.name }}"})),
    ]));
    let run = fx.seed_execution(NAME, ExecutionStatus::Running);
    let stored = r#"{"name": "stored"}"#;
    fx.seed_step(run, "first", StepStatus::Completed, Some(stored), None);
    let open = fx.seed_step(run, "ask", StepStatus::Running, None, None);
    let host = Host::value(json!({"a": 1}));
    let runner = Runner::new();
    let executor = fx
        .executor(runner.clone(), Gate::open())
        .with_tool_host(host.clone());
    let mut resume = request(definition);
    resume.execution_id = Some(run);
    let result = fx.run(executor.execute(resume));
    let key = step_invocation_id(run, "ask");
    assert_eq!(
        host.calls(),
        vec![called(
            run,
            open,
            CALLER,
            json!({"key": key, "from": "stored"})
        )]
    );
    assert_eq!(outcome(&result), "ok:completed");
    assert!(runner.commands().is_empty());
    let steps = fx.steps(run);
    assert_eq!(
        (steps[1].id, steps[1].output_json.clone()),
        (open, Some(json!({"a": 1})))
    );
}

/// Ruling 5; pipeline_executor.py:559-570: resuming a FAILED run starts over, so a call that had
/// completed is made again, with the same arguments and row, and its new reply replaces the
/// stored one.
#[test]
fn failed_resume_repeats_completed_calls() {
    let Some(fx) = Fixture::new() else { return };
    let definition = steps_of(json!([
        ask(json!({"key": "${{ invocation_id }}"})),
        {"id": "later", "exec": "tool ${{ steps.ask.output.name }}"},
    ]));
    let run = fx.seed_execution(NAME, ExecutionStatus::Failed);
    let stored = r#"{"name": "stored"}"#;
    let done = fx.seed_step(run, "ask", StepStatus::Completed, Some(stored), None);
    fx.seed_step(run, "later", StepStatus::Failed, None, Some("old failure"));
    let host = Host::value(json!({"name": "fresh"}));
    let runner = Runner::new();
    let executor = fx
        .executor(runner.clone(), Gate::open())
        .with_tool_host(host.clone());
    let mut resume = request(definition);
    resume.execution_id = Some(run);
    let result = fx.run(executor.execute(resume));
    let key = step_invocation_id(run, "ask");
    assert_eq!(
        host.calls(),
        vec![called(run, done, CALLER, json!({"key": key}))]
    );
    assert_eq!(outcome(&result), "ok:completed");
    assert_eq!(runner.commands(), vec!["tool fresh"]);
    assert_eq!(fx.steps(run)[0].output_json, Some(json!({"name": "fresh"})));
}

/// pipeline_executor.py:583-600, control: when the resumed run had not failed, a COMPLETED call
/// replays its stored output for the steps after it and is not made again.
#[test]
fn completed_call_is_replayed_without_the_host() {
    let Some(fx) = Fixture::new() else { return };
    let definition = steps_of(json!([
        ask(json!({})),
        {"id": "later", "exec": "tool ${{ steps.ask.output.name }}"},
    ]));
    let run = fx.seed_execution(NAME, ExecutionStatus::Running);
    let stored = r#"{"name": "stored"}"#;
    fx.seed_step(run, "ask", StepStatus::Completed, Some(stored), None);
    let host = Host::value(json!({"name": "fresh"}));
    let runner = Runner::new();
    let executor = fx
        .executor(runner.clone(), Gate::open())
        .with_tool_host(host.clone());
    let mut resume = request(definition);
    resume.execution_id = Some(run);
    let result = fx.run(executor.execute(resume));
    assert_eq!(outcome(&result), "ok:completed");
    assert_eq!(runner.commands(), vec!["tool stored"]);
    assert_eq!(
        fx.steps(run)[0].output_json,
        Some(json!({"name": "stored"}))
    );
    assert!(host.calls().is_empty());
}

/// pipeline_executor.py:626-676 (trap T13), control: a false condition skips the call before the
/// gate sees it, and a gate that pauses the run stops it before the call.
#[test]
fn condition_and_gate_run_before_the_call() {
    let Some(fx) = Fixture::new() else { return };
    let host = Host::value(json!({"a": 1}));
    let gate = Gate::requiring_approval("ask");
    let executor = fx
        .executor(Runner::new(), gate.clone())
        .with_tool_host(host.clone());
    let mut skipped = ask(json!({}));
    skipped["condition"] = json!("false");
    let (text, _, steps) = launch(&fx, &executor, steps_of(json!([skipped])));
    assert_eq!(text, "ok:completed");
    assert_eq!(summary(&steps), vec![row("ask", "skipped", None)]);
    assert!(gate.checked().is_empty());
    let (text, run, steps) = launch(&fx, &executor, steps_of(json!([ask(json!({}))])));
    assert_eq!(
        text,
        format!(
            "err:ApprovalRequired:Approval required for step 'ask' in execution '{}': needs a \
             human",
            run.id
        )
    );
    assert_eq!(gate.checked(), vec!["ask"]);
    assert_eq!(summary(&steps), vec![row("ask", "running", None)]);
    assert!(host.calls().is_empty());
}

/// pipeline_executor_steps.py:338-345, pipeline_executor.py:705-715; ruling 6: a tool failure and
/// a host failure inside a nested run both fail the parent step with the wrapped text. A refusal
/// variant would pass through unwrapped.
#[test]
fn nested_call_failures_are_wrapped_for_the_parent() {
    let Some(fx) = Fixture::new() else { return };
    let mut child = steps_of(json!([ask(json!({}))]));
    child["name"] = json!("synthetic-child");
    let parent = steps_of(json!([{"id": "call", "invoke_pipeline": "synthetic-child"}]));
    let tool_error = returned("not yours");
    let reply = json!({"success": false, "error": "not yours", "code": "forbidden"});
    let (seen, expected): (Vec<Value>, Vec<Value>) = [
        (Ok(ToolReply::Value(reply)), tool_error.as_str()),
        (Err(ToolCallFailure::Unavailable), UNAVAILABLE),
    ]
    .into_iter()
    .map(|(answer, inner)| {
        let executor = executor(&fx, &Host::answering(answer))
            .with_loader(Loader::with(std::slice::from_ref(&child)));
        let result = fx.run(executor.execute(request(parent.clone())));
        let mut runs = fx.executions();
        let nested = runs.pop().expect("nested run");
        let calling = runs.pop().expect("parent run");
        let steps = fx.steps(calling.id);
        let outer = format!("Step 'call' failed: {inner}");
        (
            json!([
                outcome(&result),
                summary(&steps),
                steps[0].output_json,
                nested.pipeline_name,
                summary(&fx.steps(nested.id)),
            ]),
            json!([
                format!("err:StepFailed:{outer}"),
                [["call", "failed", outer]],
                {"pipeline": "synthetic-child", "error": inner},
                "synthetic-child",
                [["ask", "failed", inner]],
            ]),
        )
    })
    .unzip();
    assert_eq!(seen, expected);
}

/// pipeline_executor_steps.py:236-249, handlers.py:38-43, 86, 119-143: after an approval a tool
/// failure is a step error, which `approve` raises. A host failure is not, so `approve` returns
/// the failed run. The stored error text proves which failure it was.
#[test]
fn approve_raises_a_tool_failure_and_returns_a_host_failure() {
    let Some(fx) = Fixture::new() else { return };
    let mut step = ask(json!({}));
    step["approval"] = json!({"required": true});
    let definition = steps_of(json!([step]));
    let tool_error = returned("x");
    let (seen, expected): (Vec<Value>, Vec<Value>) = [
        (
            Ok(ToolReply::Value(json!({"error": "x"}))),
            "synthetic-token-tool",
            format!("err:StepFailed:{tool_error}"),
            tool_error.as_str(),
        ),
        (
            sdk(&["x"], true, None),
            "synthetic-token-sdk",
            format!("err:StepFailed:{tool_error}"),
            tool_error.as_str(),
        ),
        (
            Err(ToolCallFailure::Unavailable),
            "synthetic-token-unavailable",
            "ok:failed".to_owned(),
            UNAVAILABLE,
        ),
        (
            Err(ToolCallFailure::Failed("adapter broke".to_owned())),
            "synthetic-token-failed",
            "ok:failed".to_owned(),
            "adapter broke",
        ),
    ]
    .into_iter()
    .map(|(answer, token, text, error)| {
        let run = fx.seed_run(PROJECT, NAME, Some(&definition), &json!({}));
        fx.wait_at(run, "ask", token);
        let host = Host::answering(answer);
        let executor = fx
            .executor(Runner::new(), Arc::new(fx.manager()))
            .with_tool_host(host.clone());
        let scope = gobby_core::mcp::LauncherScope::unbound();
        let result = fx.run(executor.approve(token, Some("synthetic-reviewer"), scope));
        let stored = fx.execution(run).expect("the approved run");
        (
            json!([
                outcome_without(&result, token),
                stored.outputs_json,
                summary(&fx.steps(run)),
                host.calls().len(),
            ]),
            json!([text, {"error": error}, [["ask", "failed", error]], 1]),
        )
    })
    .unzip();
    assert_eq!(seen, expected);
}

/// Ruling 2, no Python counterpart, control: `Debug` of the call, the replies and the failures
/// hides arguments, replies and texts, `Debug` of the executor names the host only as set, and
/// nothing a run returns or stores shows a secret in its `Debug`.
#[test]
fn debug_output_never_contains_arguments_replies_or_failure_texts() {
    let Some(fx) = Fixture::new() else { return };
    let secret = "synthetic-secret";
    let call = ToolCall {
        server: "synthetic".to_owned(),
        tool: "echo".to_owned(),
        arguments: object(json!({"synthetic-secret-key": secret})),
        project_id: PROJECT,
        execution_id: CALLER,
        step_execution_id: Some(7),
        session_id: Some(CHILD),
        launcher: gobby_core::mcp::LauncherScope::unbound(),
    };
    assert_eq!(
        format!("{call:?}"),
        format!(
            "ToolCall {{ server: \"synthetic\", tool: \"echo\", arguments: <redacted>, \
             project_id: {PROJECT}, execution_id: {CALLER}, step_execution_id: Some(7), \
             session_id: Some({CHILD}) }}"
        )
    );
    let answers = [
        Ok(ToolReply::Value(json!({"a": secret}))),
        Ok(ToolReply::Value(json!({"error": secret}))),
        sdk(&[secret], false, Some(json!({"a": secret}))),
        sdk(&[secret], true, None),
        Err(ToolCallFailure::Failed(secret.to_owned())),
        Err(ToolCallFailure::CallerUnresolved),
        Err(ToolCallFailure::Unavailable),
    ];
    assert_eq!(
        answers.each_ref().map(|answer| format!("{answer:?}")),
        [
            "Ok(Value(<redacted>))",
            "Ok(Value(<redacted>))",
            "Ok(Sdk(SdkReply { is_error: false, .. }))",
            "Ok(Sdk(SdkReply { is_error: true, .. }))",
            "Err(Failed(<redacted>))",
            "Err(CallerUnresolved)",
            "Err(Unavailable)",
        ]
    );
    let bare = fx.executor(Runner::new(), Gate::open());
    assert!(format!("{bare:?}").contains("tool_host: false"));
    for answer in answers {
        let executor = executor(&fx, &Host::answering(answer));
        let definition = steps_of(json!([ask(json!({"key": secret}))]));
        let result = fx.run(executor.execute(request(definition)));
        let run = fx.executions().pop().expect("execution row");
        let shown = format!("{executor:?}");
        assert!(shown.contains("tool_host: true"), "{shown}");
        for (what, text) in [
            ("executor", shown),
            ("result", format!("{result:?}")),
            ("execution", format!("{run:?}")),
            ("steps", format!("{:?}", fx.steps(run.id))),
        ] {
            assert!(!text.contains(secret), "{what} shows a secret");
        }
    }
}
