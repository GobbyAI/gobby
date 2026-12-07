//! Binds the path helper cases to the production exports over a node whose facts are
//! lexical, so synthetic paths never reach a disk. Each input key maps onto one fact.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use gobby_core::hook_ledger::EpochScope;
use gobby_workflows::condition::helpers::read_path_patterns::{self, HostEnvironment};
use gobby_workflows::condition::helpers::read_targets::ReadSeed;
use gobby_workflows::condition::helpers::{self, paths::FileIdentities, paths::PathHost};
use gobby_workflows::condition::regex_specs::NativeCompiler;
use gobby_workflows::condition::value::Value as Native;
use gobby_workflows::condition::{Args, HelperError};
use gobby_workflows::normalize::ShellParseError;
use gobby_workflows::seams::{
    CheckoutFacts, CheckoutReadCode, CheckoutReads, LocalCheckout, NodeCheckoutBackend,
    NodeReadError, NodeReply, NodeRequest, PathFact, PathKind,
};
use serde_json::{Value, json};
use uuid::Uuid;

/// The delivery's directory on the synthetic node.
const NODE_CWD: &str = "/synthetic";

/// Answers the first file read in place of the lexical rule; `Err` is an unavailable node.
pub type FirstRead<'f> = Box<dyn FnMut(&[String]) -> Result<Vec<String>, ()> + 'f>;

/// The production answer for a bound path helper, or `None` for one no green has bound yet.
/// `first`, when given, answers the delivery's first file read.
pub fn run(
    helper: &str,
    input: &Value,
    first: Option<FirstRead<'_>>,
) -> Option<Result<Value, HelperError>> {
    if helper == "agent_workspace_write_violation" {
        return Some(workspace(input));
    }
    if let Some(answer) = patterns(helper, input) {
        return Some(answer);
    }
    let event_tool = || vec![input["event_data"].clone(), input["tool_input"].clone()];
    let written =
        || json!({"project_path": input["project"], "canonical_file_paths": input["paths"]});
    let tool = input["tool_input"].clone();
    let host = PathHost::default();
    let (args, host) = match helper {
        "write_paths_within" => (vec![written(), tool, input["dirs"].clone()], host),
        "write_paths_match" => (
            vec![written(), tool, input["pattern"].clone()],
            PathHost {
                resolved_home: PathBuf::from(input["home"].as_str()?),
                ..host
            },
        ),
        "agent_workspace_write_dirs" | "temp_write_admitted_dirs" => (vec![input.clone()], host),
        "temp_scratchpad_write" => (
            event_tool(),
            PathHost {
                temp_roots: vec![PathBuf::from(input["temp_dir"].as_str()?)],
                ..host
            },
        ),
        "session_transcript_write" => (
            event_tool(),
            PathHost {
                transcript_roots: vec![
                    format!("{}/projects", input["config_home"].as_str()?),
                    format!("{}/.claude/projects", input["home"].as_str()?),
                ],
                ..host
            },
        ),
        "touches_docker_policy_path" => (event_tool(), host),
        _ => return None,
    };
    Some(call(helper, &args, &host, first))
}

/// The read-pattern and read-target helpers, called directly: none is a registered condition
/// helper. `tool_read_targets` reads over the node unless `origin` is `"hub"`.
fn patterns(helper: &str, input: &Value) -> Option<Result<Value, HelperError>> {
    let text = |key: &str| input[key].as_str().expect("synthetic text input");
    let strings = |key: &str| -> Vec<String> {
        input[key]
            .as_array()
            .expect("synthetic part list")
            .iter()
            .map(|part| part.as_str().expect("synthetic part").to_owned())
            .collect()
    };
    let answer = match helper {
        "brace_read_words" => json!(read_path_patterns::brace_read_words(text("word"))),
        "extglob_read_word" => json!(read_path_patterns::extglob_read_word(text("word"))),
        "pattern_reaches_root" => json!(read_path_patterns::pattern_reaches_root(
            &strings("parts"),
            &strings("root_parts")
        )),
        "resolve_read_target" => {
            let local = LocalCheckout::default();
            let mut node = LexicalNode { first: None };
            let machine = EpochScope::Remote(Uuid::from_u128(0x5b));
            let mut reads = CheckoutReads::new(machine, NODE_CWD, &local, &mut node);
            let target = read_path_patterns::resolve_read_target(
                &mut reads,
                &HostEnvironment::default(),
                text("raw"),
                Some(Path::new(text("base"))),
            );
            match target {
                Ok(target) => json!(target.map(|(path, start)| json!([path, start]))),
                Err(_) => return Some(Err(HelperError::Seam)),
            }
        }
        "tool_read_targets" => {
            let local = LocalCheckout::default();
            let mut node = LexicalNode { first: None };
            let machine = match input["origin"].as_str() {
                Some("hub") => EpochScope::Local,
                _ => EpochScope::Remote(Uuid::from_u128(0x5b)),
            };
            let mut reads = CheckoutReads::new(machine, NODE_CWD, &local, &mut node);
            let native =
                |key: &str| Native::from_json(&input[key]).expect("fixture JSON is shallow");
            let targets = helpers::read_targets::tool_read_targets_seeded(
                &mut reads,
                &PathHost::default(),
                &native("event_data"),
                &native("tool_input"),
                false,
                seed(&input["read_parse_fixture"]),
            );
            match targets {
                Ok(targets) => json!(targets.map(|found| {
                    found
                        .into_iter()
                        .map(|(path, start)| json!([path, start]))
                        .collect::<Vec<_>>()
                })),
                Err(error) => return Some(Err(error)),
            }
        }
        _ => return None,
    };
    Some(Ok(answer))
}

/// The walk's starting state from a `read_parse_fixture`: a body count, an entry depth or a
/// named scan failure. An absent fixture is the production start.
fn seed(fixture: &Value) -> ReadSeed {
    let count = |key: &str| {
        fixture[key].as_u64().map_or(0, |count| {
            usize::try_from(count).expect("synthetic count fits")
        })
    };
    let scan_failure = fixture["failure"].as_str().map(|failure| match failure {
        "invalid_scalar" => ShellParseError::UnrepresentableAnsiScalar,
        "regex_resource" => ShellParseError::PatternRuntime,
        other => panic!("unknown synthetic scan failure {other:?}"),
    });
    ReadSeed {
        bodies: count("body_count_before"),
        depth: count("entry_depth"),
        scan_failure,
    }
}

/// `agent_workspace_write_violation` over a node delivery, or over the hub when `origin` is
/// `"hub"`; `identities` lists each hub path's synthetic device and inode.
fn workspace(input: &Value) -> Result<Value, HelperError> {
    let host = PathHost {
        workspaces_root: input["root"].as_str().map(PathBuf::from),
        ..PathHost::default()
    };
    let mut identities = Identities(
        input["identities"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|row| {
                let number = |key: &str| row[key].as_u64().expect("synthetic identity number");
                let path = row["path"].as_str().expect("synthetic identity path");
                (PathBuf::from(path), (number("device"), number("inode")))
            })
            .collect(),
    );
    let local = LocalCheckout::default();
    let mut node = LexicalNode { first: None };
    let machine = match input["origin"].as_str() {
        Some("hub") => EpochScope::Local,
        _ => EpochScope::Remote(Uuid::from_u128(0x5b)),
    };
    let mut reads = CheckoutReads::new(machine, NODE_CWD, &local, &mut node);
    let native = |key: &str| Native::from_json(&input[key]).expect("fixture JSON is shallow");
    helpers::paths::agent_workspace_write_violation(
        &mut reads,
        &host,
        &mut identities,
        &native("event_data"),
        &native("tool_input"),
        &native("variables"),
        input["task_worktree"].as_str().map(Path::new),
    )
    .map(Value::Bool)
}

struct Identities(HashMap<PathBuf, (u64, u64)>);

impl FileIdentities for Identities {
    fn identity(&mut self, path: &Path) -> Option<(u64, u64)> {
        self.0.get(path).copied()
    }
}

fn call(
    helper: &str,
    args: &[Value],
    host: &PathHost,
    first: Option<FirstRead<'_>>,
) -> Result<Value, HelperError> {
    let args = Args {
        positional: args
            .iter()
            .map(|arg| Native::from_json(arg).expect("fixture JSON is shallow"))
            .collect(),
        keywords: Vec::new(),
    };
    let local = LocalCheckout::default();
    let mut node = LexicalNode { first };
    let machine = EpochScope::Remote(Uuid::from_u128(0x5b));
    let mut reads = CheckoutReads::new(machine, NODE_CWD, &local, &mut node);
    helpers::call_path_helper(&mut reads, host, &mut NativeCompiler, helper, &args)
        .expect("a bound path helper")
        .map(|value| value.to_json())
}

struct LexicalNode<'f> {
    first: Option<FirstRead<'f>>,
}

impl NodeCheckoutBackend for LexicalNode<'_> {
    fn read(&mut self, _machine: Uuid, request: NodeRequest) -> Result<NodeReply, NodeReadError> {
        let NodeRequest::Files { cwd, paths, .. } = request else {
            return Err(NodeReadError::Command(CheckoutReadCode::InvalidPayload));
        };
        let mut resolved: Vec<String> = match self.first.take() {
            Some(mut first) => first(&paths).map_err(|()| NodeReadError::TransportClosed)?,
            None => Vec::new(),
        };
        for path in paths.iter().skip(resolved.len()) {
            resolved.push(lexical(&cwd, path));
        }
        let files = paths
            .iter()
            .zip(resolved)
            .map(|(path, resolved)| PathFact {
                path: path.clone(),
                resolved,
                kind: PathKind::File,
                checkout_root: None,
                git_common_dir: None,
                project_root: Some(cwd.clone()),
                project_id: None,
                data: None,
                truncated: false,
            })
            .collect();
        Ok(NodeReply::Files(CheckoutFacts {
            root: cwd,
            project_id: "synthetic".into(),
            home: "/synthetic/home".into(),
            temp_dir: "/synthetic/temp".into(),
            files,
        }))
    }
}

/// `os.path.normpath(os.path.join(cwd, path))` over synthetic strings.
fn lexical(cwd: &str, path: &str) -> String {
    let joined = if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("{cwd}/{path}")
    };
    let mut parts: Vec<&str> = Vec::new();
    for part in joined.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    format!("/{}", parts.join("/"))
}
