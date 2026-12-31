//! `gruntime::probe` matches Python's generation-endpoint probes for every case that
//! `tests/ai/generate_endpoint_probe_corpus.py` recorded: the outcome, what the fake Codex
//! program and the fake HTTP endpoint received, and the retry delays.
//!
//! `fixtures/probe_fakes.py` plays both, for Python and for this suite. The host's `PATH`
//! holds the fake `codex` only, and the fake endpoint listens on 127.0.0.1.
//!
//! Each probe runs in a child process of its own with a new environment, as Python's does.
//! A client that looks outside its [`Host`] finds no `codex`, no home of the operator and no
//! credential there, and its proxy is the fake endpoint. A case's `trust` variables name its
//! endpoint's CA in that environment too, where Python's HTTP library reads them.
//!
//! No outcome may show eight characters of the API key in a row. Where Python shows part of
//! a key, the port differs on purpose, so those cases are this suite's own
//! ([`no_outcome_shows_part_of_the_key`]) and not the corpus's. So are the cases whose
//! deadline expires while the chain stops a `codex` process, which Python leaves running
//! ([`no_codex_outlives_a_deadline_during_stop`]), and the cases whose answer depends on the
//! OpenSSL version that Python was built with
//! ([`no_ca_behind_a_malformed_first_index_is_trusted`]).

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use futures_util::StreamExt;
use gobby_runtime::probe::{Host, ProbeEndpoint, ProbeError, ProbeOutcome, probe};
use gobby_runtime::pystr::format_g;
use serde::{Deserialize, Serialize};
use serde_json::Value;

const CORPUS: &str = include_str!("fixtures/endpoint_probe_corpus.json");
const FAKES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/probe_fakes.py");
const PARALLEL_CASES: usize = 4;
/// How long past its own deadline a chain may run before its case fails.
const CHAIN_GRACE: Duration = Duration::from_secs(30);
const PROCESS_START: Duration = Duration::from_secs(30);
/// Set in a child process to the directory of the case that it probes.
const CHILD_CASE: &str = "GOBBY_PROBE_CHILD_CASE";
const CORPUS_TEST: &str = "endpoint_probe::corpus_wire_logs_equal_python";
const KEY_TEST: &str = "endpoint_probe::no_outcome_shows_part_of_the_key";
const STOP_TEST: &str = "endpoint_probe::no_codex_outlives_a_deadline_during_stop";
const TLS_TEST: &str = "endpoint_probe::no_ca_behind_a_malformed_first_index_is_trusted";
const PROCESS_EXIT: Duration = Duration::from_secs(10);
/// How much of a differing log value a failure shows.
const SHOWN_CHARACTERS: usize = 160;
/// The most characters of the API key in a row that an outcome may show.
const KEY_WINDOW: usize = 8;
/// The corpus's synthetic key, which no other text of a case holds eight characters of.
const KEY: &str = "sk-Q7vX2mK9pL4tR8wZ";

#[derive(Deserialize)]
struct Corpus {
    base_env: BTreeMap<String, String>,
    cases: Vec<Case>,
    g_format: Vec<GVector>,
    log_entries: Vec<Value>,
}

#[derive(Deserialize)]
struct GVector {
    value: f64,
    text: String,
}

#[derive(Deserialize)]
struct Case {
    #[serde(flatten)]
    inputs: Inputs,
    expected: Expected,
}

/// What a case gives the chain and the fakes.
#[derive(Deserialize)]
struct Inputs {
    name: String,
    endpoint: Endpoint,
    timeout_seconds: f64,
    codex_installed: bool,
    scenario: Scenario,
    /// Environment variables of the child process that name a path in the case directory.
    #[serde(default)]
    trust: BTreeMap<String, String>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Endpoint {
    name: String,
    protocol: String,
    wire_api: String,
    api_base: String,
    model: String,
    api_key: Option<String>,
    tool_chat: bool,
}

#[derive(Deserialize, Serialize)]
struct Scenario {
    codex: Vec<Value>,
    http: Vec<Value>,
    /// The fake endpoint serves HTTPS with a CA of its own.
    #[serde(default)]
    tls: bool,
}

/// What a child process is to probe, in `call.json`.
#[derive(Deserialize, Serialize)]
struct Call {
    endpoint: Endpoint,
    env: Vec<(String, String)>,
    timeout_seconds: f64,
}

/// The members of a [`ProbeOutcome`], in its order.
type Found = (
    String,
    Vec<String>,
    bool,
    Option<bool>,
    Vec<(String, String)>,
);

/// What a child process found, in `answer.json`. The result is absent when the chain was
/// still running at its limit. `alive_at_return` lists the `codex` processes that were
/// still running when a chain that timed out returned.
#[derive(Deserialize, Serialize)]
struct Answer {
    result: Option<Result<Found, String>>,
    delays: Vec<f64>,
    alive_at_return: Vec<String>,
}

/// What one run of a case showed.
struct Run {
    result: Option<Result<ProbeOutcome, ProbeError>>,
    delays: Vec<f64>,
    alive_at_return: Vec<String>,
    port: Option<String>,
    colors: Vec<String>,
    log: Vec<Value>,
    /// Every fake process, the endpoint included.
    pids: Vec<String>,
    servers: usize,
    /// The fakes still running after the chain answered.
    left: Vec<String>,
    limit: Duration,
}

#[derive(Deserialize)]
struct Expected {
    outcome: Outcome,
    log: Vec<usize>,
    delays: Vec<f64>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Outcome {
    Failed {
        error: Text,
    },
    Activated {
        probed_model: String,
        input_modalities: Vec<String>,
        probed_json: bool,
        probed_tools: Option<bool>,
        diagnostics: Vec<(String, Text)>,
    },
}

/// An outcome's text. A prefix stands before the words of a Python library.
#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
enum Text {
    Exact(String),
    Prefix { prefix: String },
}

impl Text {
    /// Fills in the port and colours of this run, which the corpus names.
    fn filled(&self, port: Option<&str>, color: Option<&str>) -> Self {
        let fill = |text: &str| {
            let mut text = text.to_owned();
            if let Some(port) = port {
                text = text.replace("{port}", port);
            }
            if let Some(color) = color {
                let other = match color {
                    "red" => "green",
                    "green" => "blue",
                    _ => "red",
                };
                text = text
                    .replace("{color}", color)
                    .replace("{other_color}", other);
            }
            text
        };
        match self {
            Self::Exact(text) => Self::Exact(fill(text)),
            Self::Prefix { prefix } => Self::Prefix {
                prefix: fill(prefix),
            },
        }
    }

    fn matches(&self, actual: &str) -> bool {
        match self {
            Self::Exact(text) => actual == text,
            Self::Prefix { prefix } => actual.starts_with(prefix.as_str()),
        }
    }
}

fn corpus() -> Result<Corpus> {
    serde_json::from_str(CORPUS).context("parse the probe corpus")
}

/// The absolute path of an interpreter, so the shim needs no `PATH`.
fn python() -> Result<String> {
    let output = Command::new("uv")
        .args(["run", "--quiet", "--no-project", "python", "-c"])
        .arg("import sys; print(sys.executable)")
        .output()
        .context("run uv")?;
    ensure!(
        output.status.success(),
        "uv found no python: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let path = String::from_utf8(output.stdout)?.trim().to_owned();
    ensure!(Path::new(&path).is_absolute(), "{path:?} is not absolute");
    Ok(path)
}

fn shell_quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

/// Writes the case's directories and scenario, and returns its host environment. The shim
/// is the only `codex` on its `PATH`; an earlier entry holds one that is not executable.
fn environment(
    base_env: &BTreeMap<String, String>,
    case: &Inputs,
    directory: &Path,
    python: &str,
) -> Result<Vec<(String, String)>> {
    for name in ["home", "user", "bin", "decoy", "outside"] {
        std::fs::create_dir(directory.join(name))?;
    }
    std::fs::write(directory.join("decoy/codex"), "not a program\n")?;
    if case.codex_installed {
        let shim = directory.join("bin/codex");
        let command = [
            python,
            "-I",
            "-S",
            FAKES,
            "codex",
            &directory.to_string_lossy(),
        ]
        .map(shell_quoted)
        .join(" ");
        std::fs::write(&shim, format!("#!/bin/sh\nexec {command} \"$@\"\n"))?;
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755))?;
    }
    std::fs::write(
        directory.join("scenario.json"),
        serde_json::to_vec(&case.scenario)?,
    )?;
    let inside = |name: &str| directory.join(name).to_string_lossy().into_owned();
    Ok(base_env
        .clone()
        .into_iter()
        .chain(
            [
                ("PATH", format!("{}:{}", inside("decoy"), inside("bin"))),
                ("HOME", inside("user")),
                ("GOBBY_HOME", inside("home")),
                ("GOBBY_TEST_PROTECT", "1".to_owned()),
                ("NO_PROXY", "127.0.0.1".to_owned()),
            ]
            .map(|(name, value)| (name.to_owned(), value)),
        )
        .collect())
}

/// Waits until `process` has written the file at `path`, and returns its text.
async fn written(
    path: &Path,
    process: &mut tokio::process::Child,
    limit: Duration,
) -> Result<String> {
    let deadline = Instant::now() + limit;
    while !path.exists() {
        ensure!(
            process.try_wait()?.is_none() && Instant::now() < deadline,
            "{} was not written",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Ok(std::fs::read_to_string(path)?)
}

/// Starts the fake HTTP endpoint and returns it with its port.
async fn serve(python: &str, directory: &Path) -> Result<(tokio::process::Child, String)> {
    let mut server = tokio::process::Command::new(python)
        .args(["-I", "-S", FAKES, "serve"])
        .arg(directory)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let port = written(&directory.join("port"), &mut server, PROCESS_START).await?;
    Ok((server, port))
}

/// Starts the child process that probes the call in `directory`, as the test `test`. Its
/// environment is new: `PATH` and both homes are an empty directory, the proxy is the fake
/// endpoint, and each `trust` variable names its colon-separated paths in `directory`. The
/// child ends when its stdin closes, so what a chain leaves behind can finish first.
fn spawn_child(
    directory: &Path,
    port: Option<&str>,
    trust: &BTreeMap<String, String>,
    test: &str,
) -> Result<tokio::process::Child> {
    let output = std::fs::File::create(directory.join("child.out"))?;
    let outside = directory.join("outside");
    let mut command = tokio::process::Command::new(std::env::current_exe()?);
    command
        .args([test, "--exact", "--nocapture"])
        .current_dir(&outside)
        .env_clear()
        .env(CHILD_CASE, directory)
        .env("PATH", &outside)
        .env("HOME", &outside)
        .env("GOBBY_HOME", &outside)
        .env("GOBBY_TEST_PROTECT", "1")
        // The fake reports this one when a `codex` process inherits it.
        .env("CARGO_MANIFEST_DIR", &outside)
        .env("NO_PROXY", "127.0.0.1")
        .stdin(Stdio::piped())
        .stdout(output.try_clone()?)
        .stderr(output)
        .kill_on_drop(true);
    if let Some(port) = port {
        command.env("HTTP_PROXY", format!("http://127.0.0.1:{port}"));
    }
    for (name, paths) in trust {
        let paths = std::env::join_paths(paths.split(':').map(|path| directory.join(path)))?;
        command.env(name, paths);
    }
    Ok(command.spawn()?)
}

/// Probes the call in `directory`, writes the answer there and waits for the end of stdin.
async fn answer_call(directory: &Path) -> Result<()> {
    let call: Call = serde_json::from_slice(&std::fs::read(directory.join("call.json"))?)?;
    let delays = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&delays);
    let host = Host {
        env: call
            .env
            .into_iter()
            .map(|(name, value)| (name.into(), value.into()))
            .collect(),
        home: directory.join("home"),
        sleep: Arc::new(move |delay| {
            recorded
                .lock()
                .expect("no other sleep panicked")
                .push(delay.as_secs_f64());
            Box::pin(tokio::task::yield_now())
        }),
    };
    let endpoint = ProbeEndpoint {
        name: call.endpoint.name,
        protocol: call.endpoint.protocol,
        wire_api: call.endpoint.wire_api,
        api_base: call.endpoint.api_base,
        model: call.endpoint.model,
        api_key: call.endpoint.api_key,
        tool_chat: call.endpoint.tool_chat,
    };
    let limit = chain_limit(call.timeout_seconds);
    let result = tokio::time::timeout(limit, probe(&host, &endpoint, call.timeout_seconds)).await;
    // Python answers a deadline after the processes of its chain have ended.
    let timed_out =
        matches!(&result, Ok(Err(ProbeError(text))) if text.contains("timed out after"));
    let alive_at_return = if timed_out {
        running(&lines(directory.join("codex-pids"))?).await?
    } else {
        Vec::new()
    };
    let result = result.ok().map(|result| match result {
        Ok(found) => Ok((
            found.probed_model,
            found.input_modalities,
            found.probed_json,
            found.probed_tools,
            found.diagnostics,
        )),
        Err(ProbeError(text)) => Err(text),
    });
    let delays = delays.lock().expect("no sleep panicked").clone();
    let part = directory.join("answer.part");
    let answer = Answer {
        result,
        delays,
        alive_at_return,
    };
    std::fs::write(&part, serde_json::to_vec(&answer)?)?;
    std::fs::rename(part, directory.join("answer.json"))?;
    tokio::task::spawn_blocking(|| std::io::copy(&mut std::io::stdin(), &mut std::io::sink()))
        .await??;
    Ok(())
}

fn chain_limit(timeout_seconds: f64) -> Duration {
    Duration::from_secs_f64(timeout_seconds) + CHAIN_GRACE
}

/// The lines of a file that a fake appends to. A fake that never ran wrote none.
fn lines(path: PathBuf) -> Result<Vec<String>> {
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok(text.lines().map(str::to_owned).collect()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
    }
}

/// The ones of `pids` that still name a process, reaped ones excluded.
async fn running(pids: &[String]) -> Result<Vec<String>> {
    if pids.is_empty() {
        return Ok(Vec::new());
    }
    // An absolute path: a child process's `PATH` holds no programs.
    let output = tokio::process::Command::new("/bin/ps")
        .args(["-o", "pid=", "-p", &pids.join(",")])
        .output()
        .await
        .context("run ps")?;
    let listed = String::from_utf8(output.stdout)?;
    // ps exits 1 without a word when none of the pids exist.
    ensure!(
        output.status.success() || (listed.is_empty() && output.stderr.is_empty()),
        "ps failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(listed.split_whitespace().map(str::to_owned).collect())
}

/// Waits for every fake process to exit, and kills and returns the ones left running.
async fn end_fakes(pids: &[String]) -> Result<Vec<String>> {
    let deadline = Instant::now() + PROCESS_EXIT;
    loop {
        let left = running(pids).await?;
        if left.is_empty() {
            return Ok(left);
        }
        if Instant::now() > deadline {
            tokio::process::Command::new("kill")
                .arg("-9")
                .args(&left)
                .stderr(Stdio::null())
                .status()
                .await
                .context("kill the fakes left running")?;
            return Ok(left);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Describes each way in which the chain's result differs from Python's.
fn outcome_differences(
    expected: &Outcome,
    actual: &Result<ProbeOutcome, ProbeError>,
    port: Option<&str>,
    color: Option<&str>,
) -> Vec<String> {
    let mut differences = Vec::new();
    match (expected, actual) {
        (Outcome::Failed { error }, Err(ProbeError(actual))) => {
            let error = error.filled(port, color);
            if !error.matches(actual) {
                differences.push(format!("error is {actual:?}, not {error:?}"));
            }
        }
        (Outcome::Failed { error }, Ok(actual)) => {
            differences.push(format!(
                "activated as {actual:?}, not failed with {error:?}"
            ));
        }
        (Outcome::Activated { .. }, Err(ProbeError(actual))) => {
            differences.push(format!("failed with {actual:?}, not activated"));
        }
        (
            Outcome::Activated {
                probed_model,
                input_modalities,
                probed_json,
                probed_tools,
                diagnostics,
            },
            Ok(actual),
        ) => {
            let wanted = (probed_model, input_modalities, probed_json, probed_tools);
            let found = (
                &actual.probed_model,
                &actual.input_modalities,
                &actual.probed_json,
                &actual.probed_tools,
            );
            if found != wanted {
                differences.push(format!("activated as {found:?}, not {wanted:?}"));
            }
            let wanted: Vec<_> = diagnostics
                .iter()
                .map(|(probe, text)| (probe, text.filled(port, color)))
                .collect();
            let equal = wanted.len() == actual.diagnostics.len()
                && wanted
                    .iter()
                    .zip(&actual.diagnostics)
                    .all(|((probe, text), found)| **probe == found.0 && text.matches(&found.1));
            if !equal {
                differences.push(format!(
                    "diagnostics are {:?}, not {wanted:?}",
                    actual.diagnostics
                ));
            }
        }
    }
    differences
}

/// Describes the innermost first member in which two values differ, with its JSON pointer
/// below `at`.
fn value_difference(expected: Option<&Value>, actual: Option<&Value>, at: &str) -> Option<String> {
    if expected == actual {
        return None;
    }
    let members: Vec<(String, Option<&Value>, Option<&Value>)> = match (expected, actual) {
        (Some(Value::Object(expected)), Some(Value::Object(actual))) => expected
            .keys()
            .chain(actual.keys())
            .map(|key| (key.clone(), expected.get(key), actual.get(key)))
            .collect(),
        (Some(Value::Array(expected)), Some(Value::Array(actual))) => {
            (0..expected.len().max(actual.len()))
                .map(|index| (index.to_string(), expected.get(index), actual.get(index)))
                .collect()
        }
        _ => Vec::new(),
    };
    let inner = members.iter().find_map(|(name, expected, actual)| {
        value_difference(*expected, *actual, &format!("{at}/{name}"))
    });
    let shown = |value: Option<&Value>| {
        value.map_or("absent".to_owned(), |value| {
            let text = value.to_string();
            match text.char_indices().nth(SHOWN_CHARACTERS) {
                Some((end, _)) => format!("{}...", &text[..end]),
                None => text,
            }
        })
    };
    inner.or_else(|| {
        Some(format!(
            "{at} is {}, not {}",
            shown(actual),
            shown(expected)
        ))
    })
}

/// Runs one case in a new directory, its probe in a child process running as `test`.
async fn run_case(
    base_env: &BTreeMap<String, String>,
    case: &Inputs,
    python: &str,
    test: &str,
) -> Result<Run> {
    let temporary = tempfile::tempdir()?;
    let directory = temporary.path().canonicalize()?;
    let env = environment(base_env, case, &directory, python)?;
    let (server, port) = if case.endpoint.wire_api == "responses" {
        (None, None)
    } else {
        let (server, port) = serve(python, &directory).await?;
        (Some(server), Some(port))
    };
    let mut endpoint = case.endpoint.clone();
    if let Some(port) = &port {
        endpoint.api_base = endpoint.api_base.replace("{port}", port);
    }
    let call = Call {
        endpoint,
        env,
        timeout_seconds: case.timeout_seconds,
    };
    std::fs::write(directory.join("call.json"), serde_json::to_vec(&call)?)?;

    let mut child = spawn_child(&directory, port.as_deref(), &case.trust, test)?;
    let limit = chain_limit(case.timeout_seconds);
    let answer = written(
        &directory.join("answer.json"),
        &mut child,
        limit + PROCESS_START,
    )
    .await;

    let servers = usize::from(server.is_some());
    if let Some(mut server) = server {
        server.kill().await?;
    }
    let pids = lines(directory.join("pids"))?;
    let left = end_fakes(&pids).await?;
    drop(child.stdin.take());
    let ended = tokio::time::timeout(PROCESS_EXIT, child.wait()).await;
    let Answer {
        result,
        delays,
        alive_at_return,
    } = answer
        .and_then(|text| Ok(serde_json::from_str(&text)?))
        .with_context(|| {
            let output = std::fs::read_to_string(directory.join("child.out"));
            format!("the child did not answer: {}", output.unwrap_or_default())
        })?;
    ensure!(
        ended.context("the child did not end")??.success(),
        "the child failed after its answer"
    );
    let result = result.map(|result| {
        result.map_err(ProbeError).map(
            |(probed_model, input_modalities, probed_json, probed_tools, diagnostics)| {
                ProbeOutcome {
                    probed_model,
                    input_modalities,
                    probed_json,
                    probed_tools,
                    diagnostics,
                }
            },
        )
    });
    let log = lines(directory.join("log.jsonl"))?
        .iter()
        .map(|line| serde_json::from_str(line))
        .collect::<Result<Vec<Value>, _>>()?;
    Ok(Run {
        result,
        delays,
        alive_at_return,
        port,
        colors: lines(directory.join("colors"))?,
        log,
        pids,
        servers,
        left,
        limit,
    })
}

/// Whether `shown` holds [`KEY_WINDOW`] characters of `key` in a row, or all of a shorter
/// key.
fn shows_part_of(shown: &str, key: Option<&str>) -> bool {
    let Some(key) = key.filter(|key| !key.is_empty()) else {
        return false;
    };
    let characters: Vec<char> = key.chars().collect();
    characters
        .windows(KEY_WINDOW.min(characters.len()))
        .any(|window| shown.contains(&window.iter().collect::<String>()))
}

/// The differences that every case is checked for: the chain answered, showed no part of
/// the key, had ended its `codex` processes when a deadline returned, and left no fake
/// running.
fn run_differences(case: &Inputs, run: &Run) -> Vec<String> {
    let mut differences = Vec::new();
    match &run.result {
        Some(actual) => {
            // A prefix says nothing about the words after it, so the key is searched for.
            let shown = match actual {
                Ok(outcome) => format!("{outcome:?}"),
                Err(ProbeError(text)) => text.clone(),
            };
            if shows_part_of(&shown, case.endpoint.api_key.as_deref()) {
                differences.push("the outcome shows part of the API key".to_owned());
            }
        }
        None => differences.push(format!("the chain was still running after {:?}", run.limit)),
    }
    if !run.alive_at_return.is_empty() {
        differences.push(format!(
            "codex processes {:?} were alive when probe() returned",
            run.alive_at_return
        ));
    }
    if !run.left.is_empty() {
        differences.push(format!("{} fakes were left running", run.left.len()));
    }
    differences
}

/// Runs one case in a new directory and returns how it differs from Python.
async fn case_differences(corpus: &Corpus, case: &Case, python: &str) -> Result<Vec<String>> {
    let inputs = &case.inputs;
    let run = run_case(&corpus.base_env, inputs, python, CORPUS_TEST).await?;
    let mut differences = run_differences(inputs, &run);
    if let Some(actual) = &run.result {
        differences.extend(outcome_differences(
            &case.expected.outcome,
            actual,
            run.port.as_deref(),
            run.colors.last().map(String::as_str),
        ));
    }
    let expected_log = case
        .expected
        .log
        .iter()
        .map(|index| {
            let entry = corpus.log_entries.get(*index);
            entry.with_context(|| format!("the corpus has no log entry {index}"))
        })
        .collect::<Result<Vec<_>>>()?;
    if run.log.len() != expected_log.len() {
        differences.push(format!(
            "the log has {} entries, not {}",
            run.log.len(),
            expected_log.len()
        ));
    }
    differences.extend(
        (0..run.log.len().max(expected_log.len())).find_map(|index| {
            let expected = expected_log.get(index).copied();
            value_difference(expected, run.log.get(index), &format!("log entry {index}"))
        }),
    );
    if run.delays != case.expected.delays {
        differences.push(format!(
            "delays are {:?}, not {:?}",
            run.delays, case.expected.delays
        ));
    }
    let descendants = inputs
        .scenario
        .codex
        .iter()
        .filter(|entry| entry.get("descendant").is_some())
        .count();
    let scripted = run.servers + inputs.scenario.codex.len() + descendants;
    if run.pids.len() != scripted {
        differences.push(format!("{} fakes ran, not {scripted}", run.pids.len()));
    }
    Ok(differences)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn corpus_wire_logs_equal_python() -> Result<()> {
    if let Some(directory) = std::env::var_os(CHILD_CASE) {
        return answer_call(Path::new(&directory)).await;
    }
    let corpus = corpus()?;
    let python = python()?;
    ensure!(!corpus.cases.is_empty(), "the corpus holds no case");

    let failures: Vec<String> = futures_util::stream::iter(&corpus.cases)
        .map(|case| async {
            let differences = match case_differences(&corpus, case, &python).await {
                Ok(differences) => differences,
                Err(error) => vec![format!("the case did not run: {error:#}")],
            };
            (!differences.is_empty())
                .then(|| format!("{}:\n    {}", case.inputs.name, differences.join("\n    ")))
        })
        .buffered(PARALLEL_CASES)
        .filter_map(std::future::ready)
        .collect()
        .await;

    assert!(
        failures.is_empty(),
        "{} of {} cases differ from Python:\n{}",
        failures.len(),
        corpus.cases.len(),
        failures.join("\n")
    );
    Ok(())
}

/// How a native-only case ends.
#[derive(Debug, PartialEq)]
enum Ending {
    /// Activated, with a diagnostic from the vision probe alone.
    VisionDegraded,
    Failed,
    /// Failed at the chain's deadline.
    TimedOut,
}

/// The key of [`KEY`] with a backslash, a single quote and a double quote inside, which
/// Python's repr escapes. Runs of more than [`KEY_WINDOW`] characters of it stay plain.
fn escaped_key() -> String {
    format!(
        "{}\\{}'{}\"{}",
        &KEY[..11],
        &KEY[11..13],
        &KEY[13..15],
        &KEY[15..]
    )
}

/// A Responses endpoint whose `codex` processes run `codex`: the text and JSON probes, then
/// the app-server of the vision probe.
fn responses_case(name: &str, key: &str, timeout_seconds: f64, vision: Value) -> Result<Inputs> {
    let exec = |reply: &str| serde_json::json!({"mode": "exec", "last_message": reply});
    Ok(serde_json::from_value(serde_json::json!({
        "name": name,
        "endpoint": {
            "name": "k3_test-2x",
            "protocol": "openai-compatible",
            "wire_api": "responses",
            "api_base": "https://endpoint.invalid/v1",
            "model": "synthetic/k3",
            "api_key": key,
            "tool_chat": false,
        },
        "timeout_seconds": timeout_seconds,
        "codex_installed": true,
        "scenario": {
            "codex": [exec("GOBBY_K3_TEXT_OK\n"), exec(" {\"ok\": true}\n"), vision],
            "http": [],
        },
    }))?)
}

/// A vision app-server whose one turn ends with `completed`, the `turn/completed`
/// notification's turn, after `delay` seconds.
fn vision_app_server(delay: f64, completed: Value) -> Value {
    let notification = |method: &str, params: Value| serde_json::json!({"jsonrpc": "2.0", "method": method, "params": params});
    let reply = notification(
        "item/completed",
        serde_json::json!({
            "threadId": "thread-1",
            "turnId": "turn-1",
            "item": {"type": "agentMessage", "content": "{color}."},
        }),
    );
    let done = notification(
        "turn/completed",
        serde_json::json!({"threadId": "thread-1", "turn": completed}),
    );
    serde_json::json!({"mode": "app-server", "steps": [
        {"method": "initialize", "result": {"userAgent": "fake-codex"}},
        {"method": "initialized"},
        {"method": "thread/start", "result": {"thread": {"id": "thread-1"}}},
        {
            "method": "turn/start",
            "delay": delay,
            "result": {"turn": {"id": "turn-1", "status": "inProgress"}},
            "after": [reply, done],
        },
    ]})
}

/// A chat-completions reply that says `content`.
fn completion(content: &str) -> Value {
    serde_json::json!({"json": {
        "choices": [{
            "finish_reason": "stop",
            "index": 0,
            "message": {"content": content, "role": "assistant"},
        }],
        "created": 0,
        "id": "completion-1",
        "model": "synthetic-chat",
        "object": "chat.completion",
    }})
}

/// A vLLM catalog that serves `ids`.
fn catalog(ids: &[String]) -> Value {
    let data: Vec<Value> = ids.iter().map(|id| serde_json::json!({"id": id})).collect();
    serde_json::json!({"json": {"data": data, "object": "list"}})
}

/// A chat-completions case against the fake endpoint, the endpoint's `model` scripted with
/// `http`.
fn chat_case(name: &str, protocol: &str, model: &str, http: Vec<Value>) -> Result<Inputs> {
    Ok(serde_json::from_value(serde_json::json!({
        "name": name,
        "endpoint": {
            "name": "chat-test",
            "protocol": protocol,
            "wire_api": "chat-completions",
            "api_base": "http://127.0.0.1:{port}/v1",
            "model": model,
            "api_key": KEY,
            "tool_chat": false,
        },
        "timeout_seconds": 60.0,
        "codex_installed": true,
        "scenario": {"codex": [], "http": http},
    }))?)
}

/// The cases in which Python shows part of the key, each with how it ends natively.
fn key_cases() -> Result<Vec<(Inputs, Ending)>> {
    let tail = &KEY[KEY.len() - 12..];
    // The app-server's stderr is cut to its last 300 characters, which hold `tail`.
    let stderr = format!(
        "dropped {}{KEY}{}",
        "p".repeat(20),
        "z".repeat(300 - tail.len())
    );
    let app_server = serde_json::json!({"mode": "app-server", "steps": [{
        "method": "initialize",
        "delay": 0.3,
        "error": {"code": -32000, "message": "refused"},
        "stderr": stderr,
    }]});
    let responses = responses_case(
        "app_server_stderr_cut_inside_the_key",
        KEY,
        60.0,
        app_server,
    )?;
    let text = completion("GOBBY_K3_TEXT_OK.");
    let json = completion("{\"ok\": true}");
    // The reply is quoted to its first 80 characters, which hold the key's first 10.
    let reply = format!("{}{KEY}", "a".repeat(70));
    let vision_reply = chat_case(
        "vision_reply_cut_inside_the_key",
        "openai-compatible",
        "synthetic-chat",
        vec![text.clone(), json.clone(), completion(&reply)],
    )?;
    let served = |prefix: &str| format!("{prefix}{KEY}");
    let auto_two = chat_case(
        "auto_catalog_lists_the_key",
        "vllm",
        "auto",
        vec![catalog(&[served("a-"), "b".to_owned()])],
    )?;
    let auto_one = chat_case(
        "auto_served_model_holds_the_key",
        "vllm",
        "auto",
        vec![catalog(&[served("m-")]), text, json, completion("{color}")],
    )?;
    let not_served = chat_case(
        "unserved_model_catalog_lists_the_key",
        "vllm",
        "wanted",
        vec![catalog(&[served("x-")])],
    )?;
    // Structured errors that echo a key which repr escapes: Python renders them first, so
    // its literal replacement no longer finds the key. The echo names no authentication
    // word, which would replace the whole message.
    let escaped = escaped_key();
    let echo = format!("unknown credential {escaped}");
    let mut error_body = chat_case(
        "error_body_echoes_an_escaped_key",
        "openai-compatible",
        "synthetic-chat",
        vec![serde_json::json!({"status": 400, "json": {"error": {"message": echo}}})],
    )?;
    error_body.endpoint.api_key = Some(escaped.clone());
    let turn_error = responses_case(
        "turn_error_echoes_an_escaped_key",
        &escaped,
        60.0,
        vision_app_server(
            0.0,
            serde_json::json!({"id": "turn-1", "status": "failed", "error": {"message": echo}}),
        ),
    )?;
    Ok(vec![
        (responses, Ending::VisionDegraded),
        (vision_reply, Ending::VisionDegraded),
        (auto_two, Ending::Failed),
        (auto_one, Ending::Failed),
        (not_served, Ending::Failed),
        (error_body, Ending::Failed),
        (turn_error, Ending::VisionDegraded),
    ])
}

/// The cases whose deadline expires while the chain stops a `codex` process that takes
/// `term_delay` to exit after `SIGTERM`. Python leaves that process running.
fn stop_cases() -> Result<Vec<(Inputs, Ending)>> {
    // The vision turn completes after about a second. The app-server exits four seconds
    // after its SIGTERM, inside the stop's five-second grace and after the three-second
    // deadline.
    let mut vision = vision_app_server(
        1.0,
        serde_json::json!({"id": "turn-1", "status": "completed"}),
    );
    vision["term_delay"] = serde_json::json!(4.0);
    Ok(vec![(
        responses_case("deadline_during_app_server_stop", KEY, 3.0, vision)?,
        Ending::TimedOut,
    )])
}

/// The corpus's cases whose CA is found in `SSL_CERT_DIR`, with that CA at index `.1`
/// behind a malformed `.0`.
fn malformed_index_cases() -> Result<Vec<(Inputs, Ending)>> {
    let cases: Vec<(Inputs, Ending)> = corpus()?
        .cases
        .into_iter()
        .filter(|case| {
            [
                "openai-compatible_tls_ca_in_ssl_cert_dir",
                "ollama_tls_ca_in_ssl_cert_dir",
            ]
            .contains(&case.inputs.name.as_str())
        })
        .map(|Case { mut inputs, .. }| {
            inputs.name.push_str("_after_malformed_first_index");
            inputs
                .trust
                .insert("SSL_CERT_DIR".to_owned(), "bad_first".to_owned());
            (inputs, Ending::Failed)
        })
        .collect();
    ensure!(cases.len() == 2, "the corpus lacks a trusted CA case");
    Ok(cases)
}

/// Runs native-only `cases` with their probes in child processes running as `test`, and
/// checks how each ends.
async fn native_cases(cases: &[(Inputs, Ending)], test: &str) -> Result<()> {
    let base_env = &corpus()?.base_env;
    let python = &python()?;
    let failures: Vec<String> = futures_util::stream::iter(cases)
        .map(|(case, ending)| async move {
            let differences = match run_case(base_env, case, python, test).await {
                Ok(run) => {
                    let mut differences = run_differences(case, &run);
                    let found = match &run.result {
                        Some(Ok(outcome)) => {
                            let probes: Vec<&str> = outcome
                                .diagnostics
                                .iter()
                                .map(|(probe, _)| probe.as_str())
                                .collect();
                            (probes == ["vision"]).then_some(Ending::VisionDegraded)
                        }
                        Some(Err(ProbeError(text))) if text.contains("timed out after") => {
                            Some(Ending::TimedOut)
                        }
                        Some(Err(_)) => Some(Ending::Failed),
                        None => None,
                    };
                    if found.as_ref() != Some(ending) {
                        differences.push(format!("ended as {:?}, not {ending:?}", run.result));
                    }
                    // A fake that met a message it was not scripted for ran another path.
                    if let Some(entry) = run
                        .log
                        .iter()
                        .find(|entry| entry.get("unscripted").is_some())
                    {
                        differences.push(format!("a fake was not scripted for {entry}"));
                    }
                    differences
                }
                Err(error) => vec![format!("the case did not run: {error:#}")],
            };
            (!differences.is_empty())
                .then(|| format!("{}:\n    {}", case.name, differences.join("\n    ")))
        })
        .buffered(PARALLEL_CASES)
        .filter_map(std::future::ready)
        .collect()
        .await;
    assert!(
        failures.is_empty(),
        "{} of {} cases differ:\n{}",
        failures.len(),
        cases.len(),
        failures.join("\n")
    );
    Ok(())
}

/// Where Python cuts a text before it hides the key, renders a structured error before it
/// hides the key, or never hides it (a vLLM catalog's error and served model), the port
/// hides the key first and refuses a served model that holds it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_outcome_shows_part_of_the_key() -> Result<()> {
    if let Some(directory) = std::env::var_os(CHILD_CASE) {
        return answer_call(Path::new(&directory)).await;
    }
    native_cases(&key_cases()?, KEY_TEST).await
}

/// OpenSSL reads a subject hash's files in order and stops at the first unloadable one, so
/// a CA behind a malformed `.0` stays untrusted. Each case is the corpus's own that
/// activates with its CA in `certs`, so only the certificate directory can fail it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_ca_behind_a_malformed_first_index_is_trusted() -> Result<()> {
    if let Some(directory) = std::env::var_os(CHILD_CASE) {
        return answer_call(Path::new(&directory)).await;
    }
    native_cases(&malformed_index_cases()?, TLS_TEST).await
}

/// A deadline that expires while the chain stops a `codex` process returns after that
/// process has exited, as it does when the deadline drops a running probe.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_codex_outlives_a_deadline_during_stop() -> Result<()> {
    if let Some(directory) = std::env::var_os(CHILD_CASE) {
        return answer_call(Path::new(&directory)).await;
    }
    native_cases(&stop_cases()?, STOP_TEST).await
}

#[test]
fn format_g_matches_python() -> Result<()> {
    let vectors = corpus()?.g_format;
    ensure!(!vectors.is_empty(), "the corpus holds no format vector");
    let actual: Vec<(f64, String)> = vectors
        .iter()
        .map(|vector| (vector.value, format_g(vector.value)))
        .collect();
    let expected: Vec<(f64, String)> = vectors
        .into_iter()
        .map(|vector| (vector.value, vector.text))
        .collect();
    assert_eq!(actual, expected);
    Ok(())
}
