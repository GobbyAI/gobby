//! One node-origin delivery's reads: memo, budget re-queries and the failure latch,
//! ported from `src/gobby/hooks/checkout_reads.py:107-123,164-237,256-308`.

use super::checkout::{
    CheckoutFacts, NodeCheckoutBackend, NodeGitResult, NodeReadError, NodeReply, NodeRequest,
    PathFact,
};
use gobby_core::git_child::{GitChildError, GitExit, GitOutput};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::time::Duration;
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckoutReadCode {
    InvalidPayload,
    NoProjectRoot,
    Outside,
    Truncated,
    NodeTimeout,
    NodeReplyLost,
    ChannelClosed,
    /// A hub-local link met again before its target resolved.
    LinkLoop,
    /// A hub-local path component that could not be inspected, or a link that could not be read.
    LinkUnreadable,
    /// A node error code passed through verbatim.
    Other(String),
}

impl CheckoutReadCode {
    /// `_PER_REQUEST_CODES`: failures of one request that leave the delivery usable.
    pub fn is_per_request(&self) -> bool {
        matches!(
            self,
            Self::InvalidPayload | Self::NoProjectRoot | Self::Outside
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckoutReadUnavailable {
    pub code: CheckoutReadCode,
    pub machine_id: Uuid,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckoutReadError {
    /// A node-only read was asked of a hub-local delivery.
    NotNodeDelivery,
    Unavailable(CheckoutReadUnavailable),
}

type MemoKey = (String, Option<usize>, String);

pub(super) struct LatchedReads<'a, B: NodeCheckoutBackend> {
    machine_id: Uuid,
    delivery_cwd: &'a str,
    backend: &'a mut B,
    headers: HashMap<String, CheckoutFacts>,
    files: HashMap<MemoKey, PathFact>,
    latched: Option<CheckoutReadCode>,
}

impl<'a, B: NodeCheckoutBackend> LatchedReads<'a, B> {
    pub(super) fn new(machine_id: Uuid, delivery_cwd: &'a str, backend: &'a mut B) -> Self {
        Self {
            machine_id,
            delivery_cwd,
            backend,
            headers: HashMap::new(),
            files: HashMap::new(),
            latched: None,
        }
    }

    pub(super) fn machine_id(&self) -> Uuid {
        self.machine_id
    }

    /// The code this delivery's reads latched on, if any.
    pub(super) fn latched(&self) -> Option<CheckoutReadCode> {
        self.backend
            .delivery_failure()
            .or_else(|| self.latched.clone())
    }

    /// `path_facts`: only paths the memo lacks are queried; the node fills one reply
    /// budget in request order, so entries it cut are asked again until all are answered.
    pub(super) fn path_facts(
        &mut self,
        cwd: Option<&str>,
        paths: &[String],
        read_limit: Option<usize>,
    ) -> Result<CheckoutFacts, CheckoutReadError> {
        let target = cwd.unwrap_or(self.delivery_cwd).to_owned();
        let mut seen = HashSet::new();
        let mut missing: Vec<String> = paths
            .iter()
            .filter(|path| !self.files.contains_key(&key(&target, read_limit, path)))
            .filter(|path| seen.insert(path.as_str()))
            .cloned()
            .collect();
        let mut header = self.headers.get(&target).cloned();
        while !missing.is_empty() || header.is_none() {
            header = Some(self.read_files(&target, read_limit, &missing)?);
            // The first path is always answered, so each query shrinks the remainder.
            missing = missing
                .into_iter()
                .skip(1)
                .filter(|path| !self.files.contains_key(&key(&target, read_limit, path)))
                .collect();
        }
        let mut facts = header.ok_or_else(|| self.unavailable(CheckoutReadCode::InvalidPayload))?;
        facts.files = paths
            .iter()
            .map(|path| self.files.get(&key(&target, read_limit, path)).cloned())
            .collect::<Option<_>>()
            .ok_or_else(|| self.unavailable(CheckoutReadCode::InvalidPayload))?;
        Ok(facts)
    }

    fn read_files(
        &mut self,
        cwd: &str,
        read_limit: Option<usize>,
        paths: &[String],
    ) -> Result<CheckoutFacts, CheckoutReadError> {
        let request = NodeRequest::Files {
            cwd: cwd.to_owned(),
            paths: paths.to_vec(),
            read_limit,
        };
        let NodeReply::Files(mut reply) = self.send(request)? else {
            return Err(self.unavailable(CheckoutReadCode::InvalidPayload));
        };
        let answers_request = reply.files.len() <= paths.len()
            && (paths.is_empty() || !reply.files.is_empty())
            && reply
                .files
                .iter()
                .zip(paths)
                .all(|(fact, path)| &fact.path == path);
        if !answers_request {
            return Err(self.unavailable(CheckoutReadCode::InvalidPayload));
        }
        for (index, fact) in std::mem::take(&mut reply.files).into_iter().enumerate() {
            if index > 0 && budget_cut(&fact, read_limit) {
                continue;
            }
            self.files.insert(key(cwd, read_limit, &fact.path), fact);
        }
        self.headers.insert(cwd.to_owned(), reply.clone());
        Ok(reply)
    }

    /// `run_git` for a node delivery, mapped as `_git_result`.
    pub(super) fn run_git(
        &mut self,
        cwd: String,
        args: &[OsString],
        stdin: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<Result<GitOutput, GitChildError>, CheckoutReadError> {
        let request = NodeRequest::Git {
            cwd,
            args: args.to_vec(),
            stdin: stdin.map(<[u8]>::to_vec),
            // `int(timeout * 1000)`.
            timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
        };
        let NodeReply::Git(NodeGitResult {
            exit_code,
            timed_out,
            stdout,
            stderr,
            truncated,
        }) = self.send(request)?
        else {
            return Err(self.unavailable(CheckoutReadCode::InvalidPayload));
        };
        if timed_out {
            return Ok(Err(GitChildError::TimedOut));
        }
        if truncated {
            // Raised directly, never through the latch.
            return Err(CheckoutReadError::Unavailable(CheckoutReadUnavailable {
                code: CheckoutReadCode::Truncated,
                machine_id: self.machine_id,
            }));
        }
        let Some(code) = exit_code else {
            return Err(self.unavailable(CheckoutReadCode::NodeReplyLost));
        };
        Ok(Ok(GitOutput {
            status: GitExit::Code(code),
            stdout,
            stderr: stderr.into_bytes(),
        }))
    }

    /// `_send`: refuse on a latched delivery, then map every transport failure.
    fn send(&mut self, request: NodeRequest) -> Result<NodeReply, CheckoutReadError> {
        if let Some(code) = self.latched() {
            return Err(CheckoutReadError::Unavailable(CheckoutReadUnavailable {
                code,
                machine_id: self.machine_id,
            }));
        }
        self.backend
            .read(self.machine_id, request)
            .map_err(|failure| {
                let code = match failure {
                    NodeReadError::Command(code) => code,
                    NodeReadError::TransportClosed => CheckoutReadCode::ChannelClosed,
                    NodeReadError::TimedOut => CheckoutReadCode::NodeTimeout,
                    NodeReadError::ReplyLost => CheckoutReadCode::NodeReplyLost,
                };
                self.unavailable(code)
            })
    }

    /// `_unavailable`: latch every code that is not per-request.
    pub(super) fn unavailable(&mut self, code: CheckoutReadCode) -> CheckoutReadError {
        if !code.is_per_request() {
            self.backend.latch_delivery_failure(&code);
            self.latched.get_or_insert_with(|| code.clone());
        }
        CheckoutReadError::Unavailable(CheckoutReadUnavailable {
            code,
            machine_id: self.machine_id,
        })
    }
}

fn key(cwd: &str, read_limit: Option<usize>, path: &str) -> MemoKey {
    (cwd.to_owned(), read_limit, path.to_owned())
}

/// `_budget_cut`: the shared reply budget, not `read_limit`, cut this entry.
fn budget_cut(fact: &PathFact, read_limit: Option<usize>) -> bool {
    match read_limit {
        Some(limit) if fact.truncated => fact.data.as_ref().map_or(0, Vec::len) < limit,
        _ => false,
    }
}
