//! Binds the path helper cases to the production exports over a node whose facts are
//! lexical, so synthetic paths never reach a disk. Each input key maps onto one fact.

use std::path::{Path, PathBuf};

use gobby_core::hook_ledger::EpochScope;
use gobby_workflows::condition::helpers::read_path_patterns::{self, HostEnvironment};
use gobby_workflows::condition::helpers::read_targets::ReadSeed;
use gobby_workflows::condition::helpers::{self, paths::PathHost};
use gobby_workflows::condition::regex_specs::NativeCompiler;
use gobby_workflows::condition::value::Value as Native;
use gobby_workflows::condition::{Args, HelperError};
use gobby_workflows::normalize::ShellParseError;
use gobby_workflows::seams::{CheckoutReads, LocalCheckout};
use serde_json::{Value, json};
use uuid::Uuid;

#[path = "checkout_native.rs"]
mod checkout;
pub use checkout::{FirstRead, LexicalNode, NODE_CWD};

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
        "credential_file_access" => (event_tool(), credential_host(input)),
        _ => return None,
    };
    Some(call(helper, &args, &host, first))
}

/// The hub facts of a credential case: `home` (synthetic by default) is `HOME`, and
/// `gobby_home`, when given, is `GOBBY_HOME`. The roots are `gobby_home` and `home/.gobby`,
/// unless `roots` names them.
pub fn credential_host(input: &Value) -> PathHost {
    let home = input["home"].as_str().unwrap_or("/synthetic/home");
    let mut variables = vec![("HOME".to_owned(), home.to_owned())];
    let mut roots = vec![PathBuf::from(format!("{home}/.gobby"))];
    if let Some(config) = input["gobby_home"].as_str() {
        variables.push(("GOBBY_HOME".to_owned(), config.to_owned()));
        roots.insert(0, PathBuf::from(config));
    }
    if let Some(given) = input.get("roots").and_then(Value::as_array) {
        roots = given
            .iter()
            .map(|root| PathBuf::from(root.as_str().expect("synthetic root")))
            .collect();
    }
    PathHost {
        environment: HostEnvironment::new(variables),
        credential_roots: roots,
        ..PathHost::default()
    }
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
            let mut reads =
                CheckoutReads::new(checkout::machine(input), NODE_CWD, &local, &mut node);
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
    let mut identities = checkout::identities(input);
    let local = LocalCheckout::default();
    let mut node = LexicalNode { first: None };
    let mut reads = CheckoutReads::new(checkout::machine(input), NODE_CWD, &local, &mut node);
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
