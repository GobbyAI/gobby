//! `gruntime::probe` matches Python's generation-endpoint probes for every case that
//! `tests/ai/generate_endpoint_probe_corpus.py` recorded: the outcome, what the fake Codex
//! program and the fake HTTP endpoint received, and the retry delays.
//!
//! `fixtures/probe_fakes.py` plays both, for Python and for this suite. The host's `PATH`
//! holds the fake `codex` only, and the fake endpoint listens on 127.0.0.1.
//!
//! Each probe runs in a child process of its own with a new environment, as Python's does.
//! A client that looks outside its [`Host`] finds no `codex`, no home of the operator and no
//! credential there, and its proxy is the fake endpoint.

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
const PROCESS_EXIT: Duration = Duration::from_secs(10);
/// How much of a differing log value a failure shows.
const SHOWN_CHARACTERS: usize = 160;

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
    name: String,
    endpoint: Endpoint,
    timeout_seconds: f64,
    codex_installed: bool,
    scenario: Scenario,
    expected: Expected,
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
/// still running at its limit.
#[derive(Deserialize, Serialize)]
struct Answer {
    result: Option<Result<Found, String>>,
    delays: Vec<f64>,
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
    corpus: &Corpus,
    case: &Case,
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
    Ok(corpus
        .base_env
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

/// Starts the child process that probes the call in `directory`. Its environment is new:
/// `PATH` and both homes are an empty directory, and the proxy is the fake endpoint. The
/// child ends when its stdin closes, so what a chain leaves behind can finish first.
fn spawn_child(directory: &Path, port: Option<&str>) -> Result<tokio::process::Child> {
    let output = std::fs::File::create(directory.join("child.out"))?;
    let outside = directory.join("outside");
    let mut command = tokio::process::Command::new(std::env::current_exe()?);
    command
        .args([CORPUS_TEST, "--exact", "--nocapture"])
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
    std::fs::write(&part, serde_json::to_vec(&Answer { result, delays })?)?;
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
    let output = tokio::process::Command::new("ps")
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

/// Runs one case in a new directory and returns how it differs from Python.
async fn case_differences(corpus: &Corpus, case: &Case, python: &str) -> Result<Vec<String>> {
    let temporary = tempfile::tempdir()?;
    let directory = temporary.path().canonicalize()?;
    let env = environment(corpus, case, &directory, python)?;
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

    let mut child = spawn_child(&directory, port.as_deref())?;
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
    let Answer { result, delays } = answer
        .and_then(|text| Ok(serde_json::from_str(&text)?))
        .with_context(|| {
            let output = std::fs::read_to_string(directory.join("child.out"));
            format!("the child did not answer: {}", output.unwrap_or_default())
        })?;
    ensure!(
        ended.context("the child did not end")??.success(),
        "the child failed after its answer"
    );

    let mut differences = Vec::new();
    match result {
        Some(result) => {
            let actual = result.map_err(ProbeError).map(
                |(probed_model, input_modalities, probed_json, probed_tools, diagnostics)| {
                    ProbeOutcome {
                        probed_model,
                        input_modalities,
                        probed_json,
                        probed_tools,
                        diagnostics,
                    }
                },
            );
            let colors = lines(directory.join("colors"))?;
            differences.extend(outcome_differences(
                &case.expected.outcome,
                &actual,
                port.as_deref(),
                colors.last().map(String::as_str),
            ));
            // A prefix says nothing about the words after it, so the key is searched for.
            let shown = match &actual {
                Ok(outcome) => format!("{outcome:?}"),
                Err(ProbeError(text)) => text.clone(),
            };
            let key = case.endpoint.api_key.as_deref();
            let key = key.filter(|key| !key.is_empty());
            if key.is_some_and(|key| shown.contains(key)) {
                differences.push("the outcome shows the API key".to_owned());
            }
        }
        None => differences.push(format!("the chain was still running after {limit:?}")),
    }
    let log = lines(directory.join("log.jsonl"))?
        .iter()
        .map(|line| serde_json::from_str(line))
        .collect::<Result<Vec<Value>, _>>()?;
    let expected_log = case
        .expected
        .log
        .iter()
        .map(|index| {
            let entry = corpus.log_entries.get(*index);
            entry.with_context(|| format!("the corpus has no log entry {index}"))
        })
        .collect::<Result<Vec<_>>>()?;
    if log.len() != expected_log.len() {
        differences.push(format!(
            "the log has {} entries, not {}",
            log.len(),
            expected_log.len()
        ));
    }
    differences.extend((0..log.len().max(expected_log.len())).find_map(|index| {
        let expected = expected_log.get(index).copied();
        value_difference(expected, log.get(index), &format!("log entry {index}"))
    }));
    if delays != case.expected.delays {
        differences.push(format!(
            "delays are {delays:?}, not {:?}",
            case.expected.delays
        ));
    }
    let descendants = case
        .scenario
        .codex
        .iter()
        .filter(|entry| entry.get("descendant").is_some())
        .count();
    let scripted = servers + case.scenario.codex.len() + descendants;
    if pids.len() != scripted {
        differences.push(format!("{} fakes ran, not {scripted}", pids.len()));
    }
    if !left.is_empty() {
        differences.push(format!("{} fakes were left running", left.len()));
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
                .then(|| format!("{}:\n    {}", case.name, differences.join("\n    ")))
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
