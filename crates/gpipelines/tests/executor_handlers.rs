//! The executor's pure pieces: the `exec` and `prompt` step handlers, declared input
//! resolution and per-step invocation ids. Pinned to
//! `src/gobby/workflows/pipeline/handlers.py:152-221`, `src/gobby/workflows/pipeline_executor.py:
//! 67-69, 497-514` and the Python tests `tests/workflows/test_pipeline_executor_core.py:641-851`,
//! `test_pipeline_invocation_id.py:56`, `test_pipeline_input_types.py:70` and
//! `test_pipeline_executor_conditions.py:199-260`. Expected texts were checked against live
//! Python with the probes in the session workspace (`p3probe/probe_handlers.py`,
//! `probe_timeout_default.py`, `probe_lifecycle.py`). No test spawns a process.

mod executor_support;

use gobby_pipelines::executor::{
    ChildEnvironment, ChildWorkingDirectory, ExecError, ExecRequest, PROMPT_STEP_CALLER,
    PromptFailure, resolve_inputs, run_exec_step, run_prompt_step, step_invocation_id,
};
use serde_json::{Value, json};
use uuid::Uuid;

use executor_support::{Prompt, Reply, Runner, exit, object};

fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(future)
}

fn exec(runner: &Runner, command: &str, timeout: Option<f64>) -> Value {
    block_on(run_exec_step(runner, command, timeout))
}

/// handlers.py:162-168: an empty argv never reaches the runner.
#[test]
fn exec_empty_command_reports_empty_command() {
    let runner = Runner::new();
    let expected = json!({"stdout": "", "stderr": "Empty command", "exit_code": 1});
    assert_eq!(exec(&runner, "", None), expected);
    assert_eq!(exec(&runner, "   ", None), expected);
    assert!(runner.commands().is_empty());
}

/// handlers.py:160, 196-199: `shlex.split` errors are a ValueError reported with exit code 1.
#[test]
fn exec_split_errors_report_shlex_text() {
    let runner = Runner::new();
    assert_eq!(
        exec(&runner, "tool 'open", None),
        json!({"stdout": "", "stderr": "No closing quotation", "exit_code": 1})
    );
    assert_eq!(
        exec(&runner, "tool trailing\\", None),
        json!({"stdout": "", "stderr": "No escaped character", "exit_code": 1})
    );
    assert!(runner.commands().is_empty());
}

/// handlers.py:160-189, utils/spawn.py:312-323: the split argv runs with the inherited
/// environment and working directory and the default 300-second timeout; output decodes as
/// UTF-8 with replacement.
#[test]
fn exec_runs_split_argv_and_decodes_output_lossily() {
    let runner = Runner::with(&[(
        "tool a b tail",
        Reply::Exit {
            code: 0,
            stdout: b"\xffok",
            stderr: b"warn",
        },
    )]);
    assert_eq!(
        exec(&runner, "tool \"a b\" tail", None),
        json!({"stdout": "\u{fffd}ok", "stderr": "warn", "exit_code": 0})
    );
    assert_eq!(
        *runner.requests.lock().unwrap(),
        vec![ExecRequest {
            argv: vec!["tool".into(), "a b".into(), "tail".into()],
            timeout_seconds: 300.0,
            environment: ChildEnvironment::Inherit,
            working_directory: ChildWorkingDirectory::Inherit,
        }]
    );
}

/// handlers.py:185-189: a non-zero exit is data, not an error, at the handler.
#[test]
fn exec_reports_nonzero_exit_with_both_streams() {
    let runner = Runner::with(&[("tool fail", exit(3, "out", "err"))]);
    assert_eq!(
        exec(&runner, "tool fail", None),
        json!({"stdout": "out", "stderr": "err", "exit_code": 3})
    );
}

/// handlers.py:188 (`proc.returncode` is `-signum`); probe `kill -9 $$` gave -9.
#[test]
fn exec_signal_is_a_negative_exit_code() {
    let runner = Runner::with(&[("tool killed", Reply::Signal(9))]);
    assert_eq!(
        exec(&runner, "tool killed", None),
        json!({"stdout": "", "stderr": "", "exit_code": -9})
    );
}

/// handlers.py:159, 176-183: the default timeout is the int 300 and prints `300s`.
#[test]
fn exec_default_timeout_prints_integer_seconds() {
    let runner = Runner::with(&[("tool slow", Reply::TimedOut)]);
    assert_eq!(
        exec(&runner, "tool slow", None),
        json!({"stdout": "", "stderr": "Command timed out after 300s", "exit_code": -1})
    );
    assert_eq!(runner.timeouts(), vec![300.0]);
}

/// handlers.py:176-183, steps.py:89-94: a rendered timeout is a float and prints its repr.
#[test]
fn exec_rendered_timeout_prints_python_float() {
    let runner = Runner::with(&[("tool slow", Reply::TimedOut)]);
    assert_eq!(
        exec(&runner, "tool slow", Some(5.0)),
        json!({"stdout": "", "stderr": "Command timed out after 5.0s", "exit_code": -1})
    );
    assert_eq!(
        exec(&runner, "tool slow", Some(7.5)),
        json!({"stdout": "", "stderr": "Command timed out after 7.5s", "exit_code": -1})
    );
    assert_eq!(runner.timeouts(), vec![5.0, 7.5]);
}

/// handlers.py:194-199 with CPython's `OSError(errno, strerror, filename)`: the spawn failure
/// prints `[Errno N] strerror: 'argv0'` (probe: missing binary and a non-executable file).
#[test]
fn exec_spawn_failure_prints_python_oserror() {
    let runner = Runner::with(&[
        ("synthetic-missing-tool arg", Reply::SpawnErrno(2)),
        ("/synthetic/not-executable", Reply::SpawnErrno(13)),
    ]);
    assert_eq!(
        exec(&runner, "synthetic-missing-tool arg", None),
        json!({
            "stdout": "",
            "stderr": "[Errno 2] No such file or directory: 'synthetic-missing-tool'",
            "exit_code": 1,
        })
    );
    assert_eq!(
        exec(&runner, "/synthetic/not-executable", None),
        json!({
            "stdout": "",
            "stderr": "[Errno 13] Permission denied: '/synthetic/not-executable'",
            "exit_code": 1,
        })
    );
}

/// handlers.py:170-173, 194-199: an argv with a NUL byte is a ValueError before any spawn.
#[test]
fn exec_embedded_nul_is_refused_before_spawn() {
    let runner = Runner::new();
    assert_eq!(
        exec(&runner, "printf a\u{0}b", None),
        json!({"stdout": "", "stderr": "embedded null byte", "exit_code": 1})
    );
    assert!(runner.commands().is_empty());
}

/// handlers.py:205-206: no LLM service is an error result, not an exception.
#[test]
fn prompt_without_runner_reports_missing_service() {
    let result = block_on(run_prompt_step(None, "summarize", &json!({})));
    assert_eq!(
        result.ok(),
        Some(json!({"error": "prompt step requires llm_service but none configured"}))
    );
}

/// handlers.py:208-214; test_pipeline_executor_core.py:823: the configured feature, the
/// rendered prompt and the fixed caller name reach `call_feature`.
#[test]
fn prompt_success_wraps_response_and_passes_config_and_caller() {
    let prompt = Prompt::replying(Ok("synthetic answer".to_owned()));
    let feature = json!({"feature": "synthetic-feature"});
    let result = block_on(run_prompt_step(Some(&*prompt), "summarize", &feature));
    assert_eq!(result.ok(), Some(json!({"response": "synthetic answer"})));
    assert_eq!(
        prompt.calls(),
        vec![(
            feature,
            "summarize".to_owned(),
            "workflows.pipeline.prompt_step".to_owned()
        )]
    );
    assert_eq!(PROMPT_STEP_CALLER, "workflows.pipeline.prompt_step");
}

/// handlers.py:215-221: OSError, RuntimeError and ValueError become an error result.
#[test]
fn prompt_handled_failure_returns_empty_response_and_error() {
    let prompt = Prompt::replying(Err(PromptFailure::Handled("model down".to_owned())));
    let result = block_on(run_prompt_step(Some(&*prompt), "summarize", &json!({})));
    assert_eq!(
        result.ok(),
        Some(json!({"response": "", "error": "model down"}))
    );
}

/// handlers.py:208-221: any other exception propagates with its own text (probe: KeyError).
#[test]
fn prompt_other_failure_propagates_unprefixed() {
    let prompt = Prompt::replying(Err(PromptFailure::Other("'odd'".to_owned())));
    let result = block_on(run_prompt_step(Some(&*prompt), "summarize", &json!({})));
    let text = match &result {
        Err(ExecError::Host(text)) => Some(text.clone()),
        _ => None,
    };
    assert_eq!(text.as_deref(), Some("'odd'"));
}

/// pipeline_executor.py:67-69; test_pipeline_invocation_id.py:56. Constants from the probe's
/// `step_invocation_id("7730aaaa-0000-4000-8000-0000000000e1", ...)`.
#[test]
fn invocation_id_is_uuid5_of_execution_and_step() {
    let execution = Uuid::parse_str("7730aaaa-0000-4000-8000-0000000000e1").unwrap();
    assert_eq!(
        step_invocation_id(execution, "first").to_string(),
        "c3015aa5-dfd4-5180-9458-1f1afae8ac27"
    );
    assert_eq!(
        step_invocation_id(execution, "second").to_string(),
        "07c0c4c5-71dd-502d-bb9c-9135bea2703d"
    );
}

/// pipeline_executor.py:497-505; test_pipeline_executor_conditions.py:199, 227: object specs
/// give their `default` (null when absent), bare specs are their own default, and caller
/// inputs override.
#[test]
fn resolve_inputs_applies_defaults_bare_specs_and_overrides() {
    let pipeline = json!({
        "name": "synthetic-inputs",
        "inputs": {
            "label": {"default": "fallback"},
            "limit": {"type": "integer", "default": 5},
            "unset": {"description": "no default"},
            "bare": "plain",
        },
    });
    let resolved = resolve_inputs(&pipeline, &object(json!({"limit": 9, "extra": true})));
    assert_eq!(
        Value::Object(resolved.inputs),
        json!({"label": "fallback", "limit": 9, "unset": null, "bare": "plain", "extra": true})
    );
    assert!(resolved.string_inputs.is_empty());
}

/// pipeline_executor.py:506-514; test_pipeline_input_types.py:70: declared string inputs are
/// converted with Python `str()` unless null, from defaults and caller values alike.
#[test]
fn resolve_inputs_coerces_declared_string_inputs() {
    let pipeline = json!({
        "name": "synthetic-strings",
        "inputs": {
            "count": {"type": "string", "default": 3},
            "flag": {"type": "string", "default": true},
            "ratio": {"type": "string", "default": "x"},
            "items": {"type": "string", "default": ["a", 1]},
            "missing": {"type": "string", "default": null},
            "native": {"type": "integer", "default": 4},
        },
    });
    let resolved = resolve_inputs(&pipeline, &object(json!({"ratio": 2.5})));
    assert_eq!(
        Value::Object(resolved.inputs),
        json!({
            "count": "3",
            "flag": "True",
            "ratio": "2.5",
            "items": "['a', 1]",
            "missing": null,
            "native": 4,
        })
    );
    assert_eq!(
        resolved.string_inputs,
        vec!["count", "flag", "ratio", "items", "missing"]
    );
}
