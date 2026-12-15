//! JSON probes over path scope, script reads and code navigation, for the conformance
//! corpus only.
//!
//! A probe takes `{query, script: [{request, reply}]}` and answers
//! `{requests, replay_complete, result}`: every checkout read it makes is recorded as JSON
//! and answered from the script in order, so a test pins both the reads and the outcome.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use gobby_core::hook_ledger::EpochScope;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::canonical::Shell;
use super::commands::{CommandInputs, classify_base_command};
use super::execution::shell_execution;
use super::interpreters::Interpreters;
use super::path_scope::apply_path_scope_metadata;
use super::segments::ShellSegmentMetadata;
use super::shell_execution::{ScriptReads, ShellProgram, path_execution};
use crate::matching::navigation::metadata::narrow_counts;
use crate::matching::navigation::recovery::{
    annotate_navigation_outcome, ignored_targets, local_line_count, navigation_requires_index,
    verified_source_line_count,
};
use crate::matching::navigation::{CodeNavigation, count_only_reader as count_only};
use crate::seams::{
    CheckoutFacts, CheckoutReadCode, CheckoutReads, LocalCheckout, NodeCheckoutBackend,
    NodeGitResult, NodeReadError, NodeReply, NodeRequest, PathFact, PathKind,
};

/// The node every node-origin probe reads through.
pub(super) const MACHINE: Uuid = Uuid::from_u128(0x2601_8000);
/// The project root `{repo}` stands for in the Python oracle's path scope rows; it never
/// exists, so a hub-local read of it resolves lexically.
pub(super) const ORACLE_REPO: &str = "/rule-n2-oracle/repo";
/// How long a scripted hub prefix read may take.
const PREFIX_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) type Reads<'a> = CheckoutReads<'a, ReplayBackend>;

/// The scripted reads of one probe call, shared by the node backend and the hub's
/// prefix and chunk readers.
#[derive(Debug, Default)]
pub(super) struct Replay {
    script: Vec<(Value, Value)>,
    next: usize,
    requests: Vec<Value>,
    mismatch: bool,
}

pub(super) type Shared = Arc<Mutex<Replay>>;

pub(super) fn answer(replay: &Shared, request: Value) -> Option<Value> {
    let mut replay = replay.lock().unwrap_or_else(PoisonError::into_inner);
    let expected = replay.script.get(replay.next).cloned();
    replay.requests.push(request.clone());
    match expected {
        Some((scripted, reply)) if scripted == request => {
            replay.next += 1;
            Some(reply)
        }
        _ => {
            replay.mismatch = true;
            None
        }
    }
}

/// A node that answers each request from the script.
pub(super) struct ReplayBackend {
    replay: Shared,
    checkout: String,
}

impl NodeCheckoutBackend for ReplayBackend {
    fn read(
        &mut self,
        _machine_id: Uuid,
        request: NodeRequest,
    ) -> Result<NodeReply, NodeReadError> {
        let (encoded, requested) = match &request {
            NodeRequest::Files {
                cwd,
                paths,
                read_limit,
            } => (
                json!({"op":"paths", "paths":paths, "cwd":cwd, "read_limit":read_limit}),
                paths.clone(),
            ),
            NodeRequest::Git {
                cwd,
                args,
                stdin,
                timeout_ms,
            } => (
                json!({
                    "op":"git",
                    "argv":args.iter().map(|arg| arg.to_string_lossy()).collect::<Vec<_>>(),
                    "cwd":cwd,
                    "timeout_ms":timeout_ms,
                    "stdin":stdin.as_deref().map(String::from_utf8_lossy),
                }),
                Vec::new(),
            ),
        };
        let Some(reply) = answer(&self.replay, encoded) else {
            return Err(NodeReadError::Command(CheckoutReadCode::Other(
                "replay_mismatch".to_owned(),
            )));
        };
        decode_reply(&reply, &requested, &self.checkout)
    }
}

fn decode_reply(
    reply: &Value,
    requested: &[String],
    checkout: &str,
) -> Result<NodeReply, NodeReadError> {
    if let Some(code) = reply.get("error").and_then(Value::as_str) {
        return Err(match code {
            "node_reply_lost" => NodeReadError::ReplyLost,
            "timeout" => NodeReadError::TimedOut,
            "unavailable" => NodeReadError::TransportClosed,
            "outside" => NodeReadError::Command(CheckoutReadCode::Outside),
            other => NodeReadError::Command(CheckoutReadCode::Other(other.to_owned())),
        });
    }
    if let Some(files) = reply.get("files").and_then(Value::as_array) {
        let files = files
            .iter()
            .enumerate()
            .map(|(index, file)| decode_fact(file, requested.get(index)))
            .collect();
        return Ok(NodeReply::Files(CheckoutFacts {
            root: checkout.to_owned(),
            project_id: String::new(),
            home: "/rule-n2-node/home".to_owned(),
            temp_dir: "/rule-n2-node/tmp".to_owned(),
            files,
        }));
    }
    Ok(NodeReply::Git(NodeGitResult {
        exit_code: reply
            .get("status")
            .and_then(Value::as_i64)
            .and_then(|code| i32::try_from(code).ok()),
        timed_out: false,
        stdout: text(reply, "stdout").into_bytes(),
        stderr: String::new(),
        truncated: false,
    }))
}

fn decode_fact(file: &Value, requested: Option<&String>) -> PathFact {
    let resolved = text(file, "resolved");
    let optional = |key: &str| file.get(key).and_then(Value::as_str).map(str::to_owned);
    PathFact {
        // The node echoes each requested path in order.
        path: requested.cloned().unwrap_or_else(|| resolved.clone()),
        kind: match file.get("kind").and_then(Value::as_str) {
            Some("dir") => PathKind::Dir,
            Some("other") => PathKind::Other,
            Some("missing") => PathKind::Missing,
            Some("outside") => PathKind::Outside,
            _ => PathKind::File,
        },
        resolved,
        checkout_root: optional("checkout_root"),
        git_common_dir: optional("git_common_dir"),
        project_root: optional("project_root"),
        project_id: optional("project_id"),
        data: file.get("data").map(bytes),
        truncated: file
            .get("truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    }
}

/// Scripted file bytes: `{"text"}`, `{"repeat", "bytes"}`, or `{"json", "bytes"}` padded
/// with spaces to `bytes`.
fn bytes(data: &Value) -> Vec<u8> {
    let length = data
        .get("bytes")
        .and_then(Value::as_u64)
        .and_then(|length| usize::try_from(length).ok());
    if let Some(unit) = data.get("repeat").and_then(Value::as_str) {
        return unit.bytes().cycle().take(length.unwrap_or(0)).collect();
    }
    if let Some(document) = data.get("json") {
        let mut encoded = document.to_string().into_bytes();
        encoded.resize(length.unwrap_or(encoded.len()).max(encoded.len()), b' ');
        return encoded;
    }
    text(data, "text").into_bytes()
}

fn text(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|item| item.as_str().unwrap_or_default().to_owned())
                .collect()
        })
        .unwrap_or_default()
}

/// Run `probe` over the reads `input` scripts, with the hub checkout `local` builds.
fn replay(
    input: &Value,
    local: impl FnOnce(&Shared) -> LocalCheckout,
    probe: impl FnOnce(&mut Reads<'_>, &Value, &Shared) -> Value,
) -> Value {
    let query = input.get("query").cloned().unwrap_or(Value::Null);
    let checkout = ["checkout", "cwd"]
        .into_iter()
        .find_map(|key| query.get(key).and_then(Value::as_str))
        .unwrap_or("/")
        .to_owned();
    let origin = if query.get("origin").and_then(Value::as_str) == Some("node") {
        EpochScope::Remote(MACHINE)
    } else {
        EpochScope::Local
    };
    replay_in(input, origin, &checkout, local, probe)
}

/// [`replay`] from `origin`, with `checkout` as the delivery's checkout.
pub(super) fn replay_in(
    input: &Value,
    origin: EpochScope,
    checkout: &str,
    local: impl FnOnce(&Shared) -> LocalCheckout,
    probe: impl FnOnce(&mut Reads<'_>, &Value, &Shared) -> Value,
) -> Value {
    let query = input.get("query").cloned().unwrap_or(Value::Null);
    let script = input
        .get("script")
        .and_then(Value::as_array)
        .map(|steps| {
            steps
                .iter()
                .map(|step| {
                    (
                        step.get("request").cloned().unwrap_or(Value::Null),
                        step.get("reply").cloned().unwrap_or(Value::Null),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let shared: Shared = Arc::new(Mutex::new(Replay {
        script,
        ..Replay::default()
    }));
    let checkout = checkout.to_owned();
    let local = local(&shared);
    let mut backend = ReplayBackend {
        replay: Arc::clone(&shared),
        checkout: checkout.clone(),
    };
    let result = {
        let mut reads = CheckoutReads::new(origin, &checkout, &local, &mut backend);
        probe(&mut reads, &query, &shared)
    };
    let replay = shared.lock().unwrap_or_else(PoisonError::into_inner);
    json!({
        "requests": replay.requests,
        "replay_complete": !replay.mismatch && replay.next == replay.script.len(),
        "result": result,
    })
}

/// A hub checkout whose prefix reads come from the script as `prefix` requests.
fn scripted_prefix(shared: &Shared) -> LocalCheckout {
    let shared = Arc::clone(shared);
    LocalCheckout::with_prefix_reader(PREFIX_TIMEOUT, move |word, base, limit| {
        let path = base.map_or_else(|| PathBuf::from(word), |base| base.join(word));
        let request = json!({"op":"prefix", "path":path.to_string_lossy(), "limit":limit});
        let reply = answer(&shared, request)?;
        (reply.get("error").is_none()).then(|| (path, bytes(&reply)))
    })
}

fn default_local(_: &Shared) -> LocalCheckout {
    LocalCheckout::default()
}

/// What a shell program writes, from its canonical classification.
struct BodyScope {
    kind: String,
    read_only: bool,
    write_paths: Vec<String>,
}

/// Classify `body` in `cwd` through the canonical shell driver; `None` when its write
/// scope cannot be proved.
fn classify_body(reads: &mut Reads<'_>, body: &str, cwd: &str) -> Option<BodyScope> {
    let (mut navigation, mut interpreters) = (CodeNavigation, Interpreters);
    let metadata = Shell::new(reads, &mut navigation, &mut interpreters)
        .normalize(body, Some(cwd), 0, Some(Path::new(cwd)), false, false)
        .ok()?;
    if metadata.contains_key("canonical_repo_mutation_scope_unknown") {
        return None;
    }
    Some(BodyScope {
        kind: metadata.get("canonical_tool_kind")?.as_str()?.to_owned(),
        read_only: metadata.get("canonical_read_only") == Some(&Value::Bool(true)),
        write_paths: strings(
            metadata
                .get("canonical_write_file_paths")
                .unwrap_or(&Value::Null),
        ),
    })
}

fn classify_words(
    reads: &mut Reads<'_>,
    words: &[String],
    cwd: &str,
) -> Option<ShellSegmentMetadata> {
    let bindings = BTreeMap::new();
    let mut inputs = CommandInputs {
        reads,
        navigation: &mut CodeNavigation,
        interpreters: &mut Interpreters,
        bindings: &bindings,
        apply_scope: super::git::apply::ApplyRewriteScope::Denied,
    };
    classify_base_command(
        words,
        Some(cwd),
        false,
        Some(Path::new(cwd)),
        None,
        false,
        &mut inputs,
    )
    .ok()
}

/// The program a shell invocation runs at `depth`, read under `budget`.
fn program(
    reads: &mut Reads<'_>,
    budget: &mut ScriptReads,
    argv: &[String],
    cwd: &str,
    depth: usize,
) -> ShellProgram {
    match shell_execution(argv, false, false) {
        Some(execution) => budget
            .program(reads, &execution, depth, Some(Path::new(cwd)))
            .unwrap_or(ShellProgram::Opaque),
        None => ShellProgram::Absent,
    }
}

/// `{"argv", "cwd", "origin"?, "checkout"?}` to the shell program's kind and writes.
pub fn shell_body_scope(input: &Value) -> Value {
    replay(input, default_local, |reads, query, _| {
        let cwd = text(query, "cwd");
        let argv = strings(&query["argv"]);
        let opaque = json!({"kind":"execute", "read_only":false, "write_paths":[],
                            "scope_unknown":true});
        let ShellProgram::Text { command, .. } =
            program(reads, &mut ScriptReads::default(), &argv, &cwd, 0)
        else {
            return opaque;
        };
        match classify_body(reads, &command, &cwd) {
            Some(scope) => json!({
                "kind":scope.kind.as_str(), "read_only":scope.read_only,
                "write_paths":scope.write_paths, "scope_unknown":false,
            }),
            None => opaque,
        }
    })
}

/// `{"checkout", "path", ...}` to the write's repository scope, reading only the checkout.
pub fn node_write_path_scope(input: &Value) -> Value {
    replay(input, default_local, |reads, query, _| {
        let checkout = text(query, "checkout");
        let path = text(query, "path");
        let event = json!({
            "tool_name":"Write", "tool_input":{"file_path":path},
            "cwd":checkout, "project_path":checkout,
        });
        let Value::Object(event) = event else {
            return Value::Null;
        };
        let mut metadata = Map::new();
        metadata.insert("canonical_tool_kind".into(), json!("write"));
        apply_path_scope_metadata(reads, &event, &mut metadata, &[path]);
        let mutation = metadata
            .get("canonical_repo_mutation")
            .cloned()
            .unwrap_or(Value::Null);
        if metadata.contains_key("canonical_repo_mutation_scope_unknown") {
            return json!({"scope":"unknown", "canonical_repo_mutation":mutation,
                          "canonical_repo_mutation_scope_unknown":true});
        }
        let scope = if mutation == Value::Bool(true) {
            "repo"
        } else {
            "external"
        };
        json!({"scope":scope, "canonical_repo_mutation":mutation})
    })
}

/// `{"argv", "cwd"}` run by path or as a transfer, to its writes or an unknown scope.
pub fn node_script_or_transfer_scope(input: &Value) -> Value {
    replay(input, default_local, |reads, query, _| {
        let cwd = text(query, "cwd");
        let argv = strings(&query["argv"]);
        let unknown = json!({"scope_unknown":true, "write_paths":[]});
        let write_paths = match path_execution(reads, &argv, Some(Path::new(&cwd)), false) {
            Err(_) => return unknown,
            Ok(Some(execution)) => {
                let ShellProgram::Text { command, .. } = ScriptReads::default()
                    .program(reads, &execution, 0, Some(Path::new(&cwd)))
                    .unwrap_or(ShellProgram::Opaque)
                else {
                    return unknown;
                };
                classify_body(reads, &command, &cwd).map(|scope| scope.write_paths)
            }
            Ok(None) => classify_words(reads, &argv, &cwd).map(|metadata| metadata.write_paths),
        };
        match write_paths {
            Some(write_paths) => json!({"scope_unknown":false, "write_paths":write_paths}),
            None => unknown,
        }
    })
}

/// `{"argv", "cwd", "origin"?}` to how a path-invoked program runs: `null` (native, or a
/// non-shell interpreter), its execution, or `{"read_error": true}`.
pub fn path_execution_probe(input: &Value) -> Value {
    replay(input, default_local, |reads, query, _| {
        let cwd = text(query, "cwd");
        match path_execution(
            reads,
            &strings(&query["argv"]),
            Some(Path::new(&cwd)),
            false,
        ) {
            Ok(None) => Value::Null,
            Ok(Some(execution)) => json!({
                "script_file": execution.script_file,
                "script_word": execution.script_word,
                "pipeline_subshell": execution.pipeline_subshell,
            }),
            Err(_) => json!({"read_error": true}),
        }
    })
}

/// Script body length, wrapper depth and per-command budget edges, read through a
/// scripted hub prefix reader.
pub fn script_read_limits(input: &Value) -> Value {
    replay(input, scripted_prefix, |reads, query, _| {
        let cwd = text(query, "cwd");
        let opaque = |program: ShellProgram| json!({"opaque": program == ShellProgram::Opaque});
        match query.get("scenario").and_then(Value::as_str) {
            Some("body") => {
                let argv = strings(&query["argv"]);
                opaque(program(reads, &mut ScriptReads::default(), &argv, &cwd, 0))
            }
            Some("wrapper_depth") => {
                let argv = strings(&query["argv"]);
                let depth = query["depth"]
                    .as_u64()
                    .and_then(|d| usize::try_from(d).ok());
                opaque(program(
                    reads,
                    &mut ScriptReads::default(),
                    &argv,
                    &cwd,
                    depth.unwrap_or(0),
                ))
            }
            Some("body_budget") => {
                let mut budget = ScriptReads::default();
                let (mut proved, mut unproved) = (0, 0);
                for index in 0..query["scripts"].as_u64().unwrap_or(0) {
                    let argv = ["sh".to_owned(), format!("sample-{index}.sh")];
                    match program(reads, &mut budget, &argv, &cwd, 0) {
                        ShellProgram::Text { .. } => proved += 1,
                        _ => unproved += 1,
                    }
                }
                json!({"proved":proved, "opaque":unproved})
            }
            _ => Value::Null,
        }
    })
}

/// `{"checkout", "paths"}` to the targets the index ignores and whether navigation of them
/// must go through the index.
pub fn navigation_ignore(input: &Value) -> Value {
    replay(input, default_local, |reads, query, _| {
        let root = PathBuf::from(text(query, "checkout"));
        let paths: Vec<PathBuf> = strings(&query["paths"])
            .into_iter()
            .map(PathBuf::from)
            .collect();
        let ignored = ignored_targets(reads, Some(&root), &paths);
        json!({
            "ignored": ignored.iter().map(|path| path.to_string_lossy()).collect::<Vec<_>>(),
            "requires_index": !paths.iter().all(|path| ignored.contains(path)),
        })
    })
}

/// `{"path"}` read whole: narrow only when its verified line count is small.
pub fn navigation_full_file_scope(input: &Value) -> Value {
    replay(input, default_local, |reads, query, _| {
        let path = PathBuf::from(text(query, "path"));
        match verified_source_line_count(reads, &[Some(path)]) {
            Some(lines) => json!({"broad":false, "narrow":true, "line_count":lines}),
            None => json!({"broad":true, "narrow":false}),
        }
    })
}

/// `{"event", "candidate_paths"}` to the event's index outcome and, per candidate, whether
/// a later read of it still requires the index.
pub fn navigation_recovery_scope(input: &Value) -> Value {
    replay(input, default_local, |reads, query, _| {
        let mut data = query["event"].as_object().cloned().unwrap_or_default();
        annotate_navigation_outcome(reads, &mut data);
        let field = |key: &str| data.get(key).cloned().unwrap_or_else(|| json!([]));
        let (attempts, verified, recovery) = (
            field("canonical_code_index_attempts"),
            field("canonical_code_index_verified"),
            field("canonical_code_index_recovery"),
        );
        let mut variables = Map::new();
        variables.insert("code_index_attempts".into(), attempts.clone());
        variables.insert("code_index_verified".into(), verified.clone());
        variables.insert("code_index_recoveries".into(), recovery.clone());
        let requires: Vec<bool> = strings(&query["candidate_paths"])
            .into_iter()
            .map(|path| {
                let mut read = Map::new();
                read.insert("canonical_code_navigation_action".into(), json!("read"));
                read.insert("canonical_file_paths".into(), json!([path]));
                navigation_requires_index(reads, &read, &variables, Some(&json!("read")), false)
                    .expect("canonical navigation probe input")
            })
            .collect();
        json!({"attempts":attempts, "verified":verified, "recovery":recovery,
               "requires_index":requires})
    })
}

/// Explicit count bounds, and a hub whole-file scan read in scripted chunks.
pub fn navigation_read_limits(input: &Value) -> Value {
    replay(input, default_local, |_, query, shared| {
        let narrow = match query.get("scenario").and_then(Value::as_str) {
            Some("explicit_read") => {
                let count = query["count"].as_u64();
                match query.get("unit").and_then(Value::as_str) {
                    Some("lines") => narrow_counts(count, None),
                    _ => narrow_counts(None, count),
                }
            }
            Some("local_full_file") => {
                let path = text(query, "path");
                local_line_count(|limit| {
                    let request = json!({"op":"local_chunk", "path":path, "limit":limit});
                    answer(shared, request)
                        .map(|reply| bytes(&reply))
                        .ok_or_else(|| io::Error::other("unscripted chunk read"))
                })
                .is_some()
            }
            _ => return Value::Null,
        };
        json!({"narrow":narrow, "broad":!narrow})
    })
}

/// `_count_only_reader` over the recorded call `{"input": {"args": [argv]}}`.
pub fn count_only_reader(call: &Value) -> Value {
    Value::Bool(count_only(&strings(&call["input"]["args"][0])))
}

/// `apply_path_scope_metadata` over the oracle's `{"args": [event, metadata, paths]}`, on the
/// hub, with `{repo}` standing for a project root that does not exist.
pub fn path_scope_metadata(input: &Value) -> Value {
    let args = substitute(&input["args"]);
    let event = args[0].as_object().cloned().unwrap_or_default();
    let mut metadata = args[1].as_object().cloned().unwrap_or_default();
    let paths = strings(&args[2]);
    let cwd = text(&args[0], "cwd");
    let local = LocalCheckout::default();
    let mut backend = ReplayBackend {
        replay: Shared::default(),
        checkout: cwd.clone(),
    };
    let mut reads = CheckoutReads::new(EpochScope::Local, &cwd, &local, &mut backend);
    apply_path_scope_metadata(&mut reads, &event, &mut metadata, &paths);
    Value::Object(metadata)
}

fn substitute(value: &Value) -> Value {
    replace_text(value, "{repo}", ORACLE_REPO)
}

/// `value` with every `from` in its strings replaced by `to`; keys are kept.
pub fn replace_text(value: &Value, from: &str, to: &str) -> Value {
    match value {
        Value::String(text) => Value::String(text.replace(from, to)),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| replace_text(item, from, to))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| (key.clone(), replace_text(value, from, to)))
                .collect(),
        ),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoded_facts_echo_requested_paths() {
        let fact = decode_fact(
            &json!({"resolved":"/r/a", "kind":"dir"}),
            Some(&"a".to_owned()),
        );
        assert_eq!((fact.path.as_str(), fact.kind), ("a", PathKind::Dir));
        let padded = bytes(&json!({"json":{"a":1}, "bytes":10}));
        assert_eq!(padded, b"{\"a\":1}   ");
    }
}
