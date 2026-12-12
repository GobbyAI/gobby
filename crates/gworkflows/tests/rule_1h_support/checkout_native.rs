//! A synthetic node whose path facts are lexical, and the hub's synthetic file identities, so
//! the path helper cases never reach a disk. Shared by the path and workspace adapters.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use gobby_core::hook_ledger::EpochScope;
use gobby_workflows::condition::helpers::paths::FileIdentities;
use gobby_workflows::seams::{
    CheckoutFacts, CheckoutReadCode, NodeCheckoutBackend, NodeReadError, NodeReply, NodeRequest,
    PathFact, PathKind,
};
use serde_json::Value;
use uuid::Uuid;

/// The delivery's directory on the synthetic node.
pub const NODE_CWD: &str = "/synthetic";

/// Answers the first file read in place of the lexical rule; `Err` is an unavailable node.
pub type FirstRead<'f> = Box<dyn FnMut(&[String]) -> Result<Vec<String>, ()> + 'f>;

/// The hub when the case's `origin` is `"hub"`, else the synthetic node.
pub fn machine(input: &Value) -> EpochScope {
    match input["origin"].as_str() {
        Some("hub") => EpochScope::Local,
        _ => EpochScope::Remote(Uuid::from_u128(0x5b)),
    }
}

/// The case's `identities`: each hub path's synthetic device and inode.
pub fn identities(input: &Value) -> Identities {
    Identities(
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
    )
}

pub struct Identities(HashMap<PathBuf, (u64, u64)>);

impl FileIdentities for Identities {
    fn identity(&mut self, path: &Path) -> Option<(u64, u64)> {
        self.0.get(path).copied()
    }
}

pub struct LexicalNode<'f> {
    pub first: Option<FirstRead<'f>>,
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
