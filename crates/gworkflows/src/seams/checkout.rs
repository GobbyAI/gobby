use super::latch::{CheckoutReadCode, CheckoutReadError, LatchedReads};
use gobby_core::git_child::{GitChildError, GitOutput};
use gobby_core::hook_ledger::EpochScope;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathKind {
    File,
    Dir,
    Other,
    Missing,
    Outside,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathFact {
    pub path: String,
    pub resolved: String,
    pub kind: PathKind,
    pub checkout_root: Option<String>,
    pub git_common_dir: Option<String>,
    pub project_root: Option<String>,
    pub project_id: Option<String>,
    pub data: Option<Vec<u8>>,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckoutFacts {
    pub root: String,
    pub project_id: String,
    pub home: String,
    pub temp_dir: String,
    pub files: Vec<PathFact>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum NodeRequest {
    Files {
        cwd: String,
        paths: Vec<String>,
        read_limit: Option<usize>,
    },
    Git {
        cwd: String,
        args: Vec<OsString>,
        stdin: Option<Vec<u8>>,
        timeout_ms: u64,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub struct NodeGitResult {
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub stdout: Vec<u8>,
    pub stderr: String,
    pub truncated: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum NodeReply {
    Files(CheckoutFacts),
    Git(NodeGitResult),
}

#[derive(Debug, PartialEq, Eq)]
pub enum NodeReadError {
    Command(CheckoutReadCode),
    TransportClosed,
    TimedOut,
    ReplyLost,
}

pub trait NodeCheckoutBackend {
    fn read(&mut self, machine_id: Uuid, request: NodeRequest) -> Result<NodeReply, NodeReadError>;
}

#[derive(Debug, PartialEq, Eq)]
pub enum LocalProof<T> {
    Proven(T),
    Unproven,
}

#[derive(Default)]
pub struct LocalCheckout {
    #[cfg(test)]
    _proofs: Option<TestProofs>,
}

type PrefixRead = Option<(PathBuf, Vec<u8>)>;

#[cfg(test)]
pub(super) struct TestProofs {
    pub(super) _patch: fn(&Path, &Path) -> LocalProof<Vec<u8>>,
    pub(super) _uv: fn(&Path) -> LocalProof<()>,
}

#[cfg(test)]
impl LocalCheckout {
    pub(super) fn with_test_proofs(proofs: TestProofs) -> Self {
        Self {
            _proofs: Some(proofs),
        }
    }

    pub(super) fn read_prefix_with(
        &self,
        _timeout: Duration,
        _read: impl FnOnce() -> PrefixRead + Send + 'static,
    ) -> PrefixRead {
        None
    }
}

enum Checkout<'a, B: NodeCheckoutBackend> {
    Local(&'a LocalCheckout),
    Remote(LatchedReads<'a, B>),
}

pub struct CheckoutReads<'a, B: NodeCheckoutBackend> {
    checkout: Checkout<'a, B>,
}

impl<'a, B: NodeCheckoutBackend> CheckoutReads<'a, B> {
    pub fn new(
        origin: EpochScope,
        delivery_cwd: &'a str,
        local: &'a LocalCheckout,
        backend: &'a mut B,
    ) -> Self {
        let checkout = match origin {
            EpochScope::Local => Checkout::Local(local),
            EpochScope::Remote(machine_id) => {
                Checkout::Remote(LatchedReads::new(machine_id, delivery_cwd, backend))
            }
        };
        Self { checkout }
    }

    pub fn path_facts(
        &mut self,
        _cwd: Option<&str>,
        _paths: &[String],
        _read_limit: Option<usize>,
    ) -> Result<CheckoutFacts, CheckoutReadError> {
        Err(self.unavailable())
    }

    pub fn run_git(
        &mut self,
        _cwd: &Path,
        _args: &[OsString],
        _stdin: Option<&[u8]>,
        _timeout: Duration,
    ) -> Result<Result<GitOutput, GitChildError>, CheckoutReadError> {
        Err(self.unavailable())
    }

    pub fn local_path_exists(&self, _cwd: &Path, _paths: &[PathBuf]) -> LocalProof<bool> {
        LocalProof::Unproven
    }

    pub fn read_prefix(
        &mut self,
        _word: &str,
        _base: Option<&Path>,
        _limit: usize,
    ) -> Result<PrefixRead, CheckoutReadError> {
        Ok(None)
    }

    pub fn checkout_root(&mut self, _path: &Path) -> Result<Option<PathBuf>, CheckoutReadError> {
        Ok(None)
    }

    pub fn git_common_dir(&mut self, _path: &Path) -> Result<Option<PathBuf>, CheckoutReadError> {
        Ok(None)
    }

    pub fn validated_patch_bytes(&self, _root: &Path, _operand: &Path) -> LocalProof<Vec<u8>> {
        LocalProof::Unproven
    }

    pub fn uv_standalone_proof(&self, _directory: &Path) -> LocalProof<()> {
        LocalProof::Unproven
    }

    fn unavailable(&self) -> CheckoutReadError {
        match &self.checkout {
            Checkout::Local(_local) => CheckoutReadError::NotNodeDelivery,
            Checkout::Remote(node) => node.unavailable(CheckoutReadCode::NodeReplyLost),
        }
    }
}
