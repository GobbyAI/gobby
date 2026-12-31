//! The checkout-read facade: every read for one delivery goes through it, choosing the
//! hub's disk or the delivery's node by origin (`src/gobby/hooks/checkout_reads.py`).

use super::latch::{CheckoutReadCode, CheckoutReadError, CheckoutReadUnavailable, LatchedReads};
use super::local_checkout::changes::{local_changed_paths, local_conflicted_paths, wait};
use super::local_checkout::{LocalCheckout, PrefixRead};
use super::source::{MAX_SOURCE_BYTES, read_checkout_source};
use crate::engine::CheckoutChanges;
use crate::normalize::pyre::py_strip;
use gobby_core::deployment::LinkUnresolved;
use gobby_core::git_child::{GitChildError, GitOutput};
use gobby_core::hook_ledger::EpochScope;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use uuid::Uuid;

#[cfg(test)]
pub(super) use super::local_checkout::TestProofs;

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

    /// The first failure shared with other readers of the same delivery, if supported.
    fn delivery_failure(&self) -> Option<CheckoutReadCode> {
        None
    }

    /// Publish a latchable failure for other readers of the same delivery.
    fn latch_delivery_failure(&mut self, _code: &CheckoutReadCode) {}
}

#[derive(Debug, PartialEq, Eq)]
pub enum LocalProof<T> {
    Proven(T),
    Unproven,
}

enum Checkout<'a, B: NodeCheckoutBackend> {
    Local(&'a LocalCheckout),
    Remote(LatchedReads<'a, B>),
}

pub struct CheckoutReads<'a, B: NodeCheckoutBackend> {
    checkout: Checkout<'a, B>,
    delivery_cwd: &'a str,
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
        Self {
            checkout,
            delivery_cwd,
        }
    }

    pub(crate) fn delivery_cwd(&self) -> Option<&'a str> {
        Path::new(self.delivery_cwd)
            .is_absolute()
            .then_some(self.delivery_cwd)
    }

    /// The code a failed node read latched these reads on; a hub-local delivery never latches.
    pub(crate) fn latched(&self) -> Option<CheckoutReadCode> {
        match &self.checkout {
            Checkout::Local(_) => None,
            Checkout::Remote(node) => node.latched(),
        }
    }

    /// Match the checkout's reported project to the admission's project before using its root.
    pub(crate) fn admitted_project_root(
        &mut self,
        project: Uuid,
    ) -> Result<Option<PathBuf>, CheckoutReadError> {
        let Some(cwd) = self.delivery_cwd() else {
            return Ok(None);
        };
        match &mut self.checkout {
            Checkout::Local(local) => Ok(local
                .project_root(Path::new(cwd))
                .map_err(unresolved_link)?
                .filter(|root| {
                    let Some((_, bytes)) =
                        local.read_prefix(".gobby/project.json", Some(root), MAX_SOURCE_BYTES + 1)
                    else {
                        return false;
                    };
                    bytes.len() <= MAX_SOURCE_BYTES
                        && serde_json::from_slice::<serde_json::Value>(&bytes)
                            .ok()
                            .and_then(|marker| Uuid::parse_str(marker.get("id")?.as_str()?).ok())
                            == Some(project)
                })),
            Checkout::Remote(node) => {
                let facts = node.path_facts(None, &[], None)?;
                let root = PathBuf::from(facts.root);
                Ok(
                    (root.is_absolute()
                        && Uuid::parse_str(&facts.project_id).ok() == Some(project))
                    .then_some(root),
                )
            }
        }
    }

    pub(crate) fn admitted_local_project_marker(
        &mut self,
        project: Uuid,
    ) -> Result<Option<serde_json::Map<String, serde_json::Value>>, CheckoutReadError> {
        let Checkout::Local(local) = &self.checkout else {
            return Ok(None);
        };
        let Some(cwd) = self.delivery_cwd() else {
            return Ok(None);
        };
        let cwd = local.resolve(Path::new(cwd)).map_err(unresolved_link)?;
        let Some(root) = local.project_root(&cwd).map_err(unresolved_link)? else {
            return Ok(None);
        };
        if local
            .checkout_root(&cwd)
            .is_some_and(|checkout| checkout != root)
        {
            return Ok(None);
        }
        let marker_path = root.join(".gobby/project.json");
        let Some(bytes) = read_checkout_source(&root, &marker_path, MAX_SOURCE_BYTES + 1)
            .ok()
            .flatten()
        else {
            return Ok(None);
        };
        if bytes.len() > MAX_SOURCE_BYTES {
            return Ok(None);
        }
        let marker =
            serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(&bytes).ok();
        Ok(marker.filter(|marker| {
            marker
                .get("id")
                .and_then(serde_json::Value::as_str)
                .and_then(|id| Uuid::parse_str(id).ok())
                == Some(project)
        }))
    }

    pub(crate) fn delivery_home(&mut self) -> Result<Option<PathBuf>, CheckoutReadError> {
        match &mut self.checkout {
            Checkout::Local(_) => LocalCheckout::default()
                .resolve_tool_path("~", None)
                .map_err(unresolved_link),
            Checkout::Remote(node) => node
                .path_facts(None, &[], None)
                .map(|facts| Some(PathBuf::from(facts.home))),
        }
    }

    /// Node facts for `paths`; a hub-local delivery has none (`_require_node_delivery`).
    pub fn path_facts(
        &mut self,
        cwd: Option<&str>,
        paths: &[String],
        read_limit: Option<usize>,
    ) -> Result<CheckoutFacts, CheckoutReadError> {
        match &mut self.checkout {
            Checkout::Local(_) => Err(CheckoutReadError::NotNodeDelivery),
            Checkout::Remote(node) => node.path_facts(cwd, paths, read_limit),
        }
    }

    /// Git in `cwd`: the hub's runner for a hub-local delivery, the node's otherwise.
    /// The inner result is Git's own outcome, a timeout included.
    pub fn run_git(
        &mut self,
        cwd: &Path,
        args: &[OsString],
        stdin: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<Result<GitOutput, GitChildError>, CheckoutReadError> {
        match &mut self.checkout {
            Checkout::Local(local) => Ok(local.run_git(cwd, args, stdin, timeout)),
            Checkout::Remote(node) => {
                let cwd = node_path(node, cwd)?;
                node.run_git(cwd, args, stdin, timeout)
            }
        }
    }

    /// What differs from HEAD among the tracked paths of the checkout at `root`, with the outcomes
    /// of [`Self::run_git`]. No output means nothing differs.
    pub fn tracked_changes(
        &mut self,
        root: &Path,
        timeout: Duration,
    ) -> Result<Result<GitOutput, GitChildError>, CheckoutReadError> {
        match &self.checkout {
            Checkout::Local(_) => {
                Ok(root
                    .to_str()
                    .map_or(Err(GitChildError::SpawnFailed), |root| {
                        let changes = CheckoutChanges::AgainstHead;
                        wait(local_changed_paths(root, changes, Instant::now() + timeout))
                    }))
            }
            Checkout::Remote(_) => {
                let args = ["status", "--porcelain", "--untracked-files=no"];
                self.run_git(root, &args.map(OsString::from), None, timeout)
            }
        }
    }

    /// The NUL-terminated names of the paths a merge left conflicted in the checkout at `root`,
    /// with the outcomes of [`Self::run_git`].
    pub fn conflicted_paths(
        &mut self,
        root: &Path,
        timeout: Duration,
    ) -> Result<Result<GitOutput, GitChildError>, CheckoutReadError> {
        match &self.checkout {
            Checkout::Local(_) => Ok(root
                .to_str()
                .map_or(Err(GitChildError::SpawnFailed), |root| {
                    wait(local_conflicted_paths(root, Instant::now() + timeout))
                })),
            Checkout::Remote(_) => {
                let args = ["diff", "-z", "--name-only", "--diff-filter=U"];
                self.run_git(root, &args.map(OsString::from), None, timeout)
            }
        }
    }

    /// Whether any of `paths` exists under `cwd` on the hub; a node path is never probed here.
    pub fn local_path_exists(&self, cwd: &Path, paths: &[PathBuf]) -> LocalProof<bool> {
        match &self.checkout {
            Checkout::Local(local) => LocalProof::Proven(local.path_exists(cwd, paths)),
            Checkout::Remote(_) => LocalProof::Unproven,
        }
    }

    /// At most `limit` bytes of the regular file `word` names, with its resolved path
    /// (`_bounded_read`). `Ok(None)` when unresolved, missing, unreadable or too slow.
    pub fn read_prefix(
        &mut self,
        word: &str,
        base: Option<&Path>,
        limit: usize,
    ) -> Result<PrefixRead, CheckoutReadError> {
        let node = match &mut self.checkout {
            Checkout::Local(local) => return Ok(local.read_prefix(word, base, limit)),
            Checkout::Remote(node) => node,
        };
        let Some(resolved) = node_resolve(node, word, base)? else {
            return Ok(None);
        };
        let facts = node.path_facts(None, std::slice::from_ref(&resolved), Some(limit))?;
        let fact = first_fact(node, facts)?;
        Ok(match (fact.kind, fact.data) {
            (PathKind::File, Some(data)) => Some((PathBuf::from(resolved), data)),
            _ => None,
        })
    }

    /// `_path_scope.resolve_tool_path`: the node resolves on its own disk and the hub
    /// never rewrites the path; a hub-local delivery expands `~` and resolves here.
    pub fn resolve_tool_path(
        &mut self,
        path: &str,
        cwd: Option<&Path>,
    ) -> Result<Option<PathBuf>, CheckoutReadError> {
        match &mut self.checkout {
            Checkout::Local(local) => local.resolve_tool_path(path, cwd).map_err(unresolved_link),
            Checkout::Remote(node) => Ok(node_resolve(node, path, cwd)?.map(PathBuf::from)),
        }
    }

    /// Whether `path` is a directory (`_normalization_operands.py:284-288`): the node's
    /// `kind == dir`, or the hub's own disk, following links.
    pub fn is_dir(&mut self, path: &Path) -> Result<bool, CheckoutReadError> {
        match &mut self.checkout {
            Checkout::Local(local) => Ok(local.is_dir(path)),
            Checkout::Remote(node) => Ok(node_fact(node, path)?.kind == PathKind::Dir),
        }
    }

    /// The nearest enclosing checkout (`_path_scope.checkout_root`).
    pub fn checkout_root(&mut self, path: &Path) -> Result<Option<PathBuf>, CheckoutReadError> {
        match &mut self.checkout {
            Checkout::Local(local) => Ok(local.checkout_root(path)),
            Checkout::Remote(node) => Ok(node_fact(node, path)?.checkout_root.map(PathBuf::from)),
        }
    }

    /// `current_project_root`'s fallback from a tool directory (`_path_scope.py:125-139`): the
    /// node's root for a node delivery, else the nearest hub `.gobby/project.json` directory.
    pub fn project_root(&mut self, cwd: &Path) -> Result<Option<PathBuf>, CheckoutReadError> {
        match &mut self.checkout {
            Checkout::Local(local) => local.project_root(cwd).map_err(unresolved_link),
            Checkout::Remote(node) => {
                let cwd = node_path(node, cwd)?;
                let facts = node.path_facts(Some(&cwd), &[], None)?;
                Ok(Some(PathBuf::from(facts.root)))
            }
        }
    }

    /// The checkout's Git common dir (`_path_scope._git_common_dir`).
    pub fn git_common_dir(&mut self, path: &Path) -> Result<Option<PathBuf>, CheckoutReadError> {
        match &mut self.checkout {
            Checkout::Local(local) => local.git_common_dir(path).map_err(unresolved_link),
            Checkout::Remote(node) => Ok(node_fact(node, path)?.git_common_dir.map(PathBuf::from)),
        }
    }

    /// The checked patch bytes for a literal `git apply` operand; never for a node.
    pub fn validated_patch_bytes(&self, root: &Path, operand: &Path) -> LocalProof<Vec<u8>> {
        match &self.checkout {
            Checkout::Local(local) => local.validated_patch_bytes(root, operand),
            Checkout::Remote(_) => LocalProof::Unproven,
        }
    }

    /// `_enterable`'s probe (`workspace_read_targets.py:423-430`): `Some` on the hub, where it is
    /// `os.path.isdir` plus `os.access(X_OK)`. `None` on a node, whose disk the hub cannot probe;
    /// each caller decides which answer is the stricter one (coordinator ruling 83ad508f).
    pub fn enterable(&self, path: &Path) -> Option<bool> {
        match &self.checkout {
            Checkout::Local(local) => Some(local.enterable(path)),
            Checkout::Remote(_) => None,
        }
    }

    /// `checkout_reads.node_origin()`: the delivery's checkout is a node's.
    pub fn node_origin(&self) -> bool {
        matches!(self.checkout, Checkout::Remote(_))
    }

    pub(crate) fn node_machine_id(&self) -> Option<Uuid> {
        match &self.checkout {
            Checkout::Local(_) => None,
            Checkout::Remote(node) => Some(node.machine_id()),
        }
    }

    /// `_checkout_probe` (`_normalization_git.py:338-340`): a hub-local Git cwd resolves
    /// leniently; a node cwd stays as given, since the node resolves its own root. A hub-local
    /// link that loops or cannot be read refuses.
    pub fn checkout_probe(&self, git_cwd: &str) -> Result<PathBuf, CheckoutReadError> {
        match &self.checkout {
            Checkout::Local(local) => local.resolve(Path::new(git_cwd)).map_err(unresolved_link),
            Checkout::Remote(_) => Ok(PathBuf::from(git_cwd)),
        }
    }

    /// Proof that `directory` is a standalone UV project; never for a node.
    pub fn uv_standalone_proof(&self, directory: &Path) -> LocalProof<()> {
        match &self.checkout {
            Checkout::Local(local) => local.uv_standalone_proof(directory),
            Checkout::Remote(_) => LocalProof::Unproven,
        }
    }

    /// Proof that UV cannot find a project marker in this directory or its ancestors.
    pub(crate) fn uv_project_ancestry_absent(&self, directory: &Path) -> LocalProof<()> {
        match &self.checkout {
            Checkout::Local(local) => local.uv_project_ancestry_absent(directory),
            Checkout::Remote(_) => LocalProof::Unproven,
        }
    }
}

/// A hub-local link the walk left unresolved, refused as an unanswered node read is. A
/// hub-local read names no node, so the refusal carries the nil machine id.
fn unresolved_link(unresolved: LinkUnresolved) -> CheckoutReadError {
    let code = match unresolved {
        LinkUnresolved::Loop => CheckoutReadCode::LinkLoop,
        LinkUnresolved::Unreadable => CheckoutReadCode::LinkUnreadable,
    };
    CheckoutReadError::Unavailable(CheckoutReadUnavailable {
        code,
        machine_id: Uuid::nil(),
    })
}

/// `resolve_tool_path` for a node delivery: the node expands `~` and resolves links.
/// A relative word with no base, or a base that is not UTF-8, resolves to nothing.
fn node_resolve<B: NodeCheckoutBackend>(
    node: &mut LatchedReads<'_, B>,
    word: &str,
    base: Option<&Path>,
) -> Result<Option<String>, CheckoutReadError> {
    if py_strip(word).is_empty() || (base.is_none() && !word.starts_with(['/', '~'])) {
        return Ok(None);
    }
    let base = match base.map(Path::to_str) {
        None => None,
        Some(Some(base)) => Some(base),
        Some(None) => return Ok(None),
    };
    let facts = node.path_facts(base, &[word.to_owned()], None)?;
    Ok(Some(first_fact(node, facts)?.resolved))
}

/// A node path travels as text; a path that is not UTF-8 cannot name a node file.
fn node_path<B: NodeCheckoutBackend>(
    node: &mut LatchedReads<'_, B>,
    path: &Path,
) -> Result<String, CheckoutReadError> {
    match path.to_str() {
        Some(path) => Ok(path.to_owned()),
        None => Err(node.unavailable(CheckoutReadCode::InvalidPayload)),
    }
}

/// `path_facts([str(path)]).files[0]` on the delivery's cwd.
fn node_fact<B: NodeCheckoutBackend>(
    node: &mut LatchedReads<'_, B>,
    path: &Path,
) -> Result<PathFact, CheckoutReadError> {
    let path = node_path(node, path)?;
    let facts = node.path_facts(None, &[path], None)?;
    first_fact(node, facts)
}

/// `facts.files[0]`; `path_facts` answers each requested path, so one is always there.
fn first_fact<B: NodeCheckoutBackend>(
    node: &mut LatchedReads<'_, B>,
    facts: CheckoutFacts,
) -> Result<PathFact, CheckoutReadError> {
    match facts.files.into_iter().next() {
        Some(fact) => Ok(fact),
        None => Err(node.unavailable(CheckoutReadCode::InvalidPayload)),
    }
}
