//! Binds the path helper cases to the production exports over a node whose facts are
//! lexical, so synthetic paths never reach a disk. Each input key maps onto one fact.

use std::path::PathBuf;

use gobby_core::hook_ledger::EpochScope;
use gobby_workflows::condition::helpers::{self, paths::PathHost};
use gobby_workflows::condition::regex_specs::NativeCompiler;
use gobby_workflows::condition::value::Value as Native;
use gobby_workflows::condition::{Args, HelperError};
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
