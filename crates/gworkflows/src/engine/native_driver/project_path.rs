//! The hook's project path (hooks.py:489-497): the first candidate inside a git worktree
//! (git_utils.py:373-420), then the admitted machine's checkout rows
//! (hook_project_path.py:41-111).

use std::path::Path;
use std::sync::Mutex;
use std::time::Instant;

use gobby_core::hook_ledger::EpochScope;
use gobby_tasks::git::{CHECKOUT_FREE_PROJECT_IDS, lexical_normal};
use serde_json::Value;

use super::root_cache::RootCache;
use super::{DriverError, DriverStore, PassProject, checkout_git, lock};
use crate::event::HookEvent;
use crate::normalize::pyre::py_strip;
use crate::seams::{
    CheckoutReadCode, CheckoutReads, LocalCheckout, NodeCheckoutBackend, NodeReadError, NodeReply,
    NodeRequest, PathKind,
};
use uuid::Uuid;

/// A missing remote reader refuses without a local fallback.
pub(super) struct DeliveryNode(pub(super) Option<Box<dyn NodeCheckoutBackend + Send>>);

impl NodeCheckoutBackend for DeliveryNode {
    fn read(&mut self, machine_id: Uuid, request: NodeRequest) -> Result<NodeReply, NodeReadError> {
        self.0
            .as_mut()
            .ok_or(NodeReadError::TransportClosed)?
            .read(machine_id, request)
    }

    fn delivery_failure(&self) -> Option<CheckoutReadCode> {
        self.0
            .as_ref()
            .and_then(|backend| backend.delivery_failure())
    }

    fn latch_delivery_failure(&mut self, code: &CheckoutReadCode) {
        if let Some(backend) = &mut self.0 {
            backend.latch_delivery_failure(code);
        }
    }
}

pub(super) struct ResolvedPath {
    pub(super) helper: Option<String>,
    pub(super) command_checkout: Option<String>,
}

/// The path the pass reads as `project_path`, or `None` when neither the worktree `root` nor a
/// checkout row names one. A store error fails the pass, as it escapes `_evaluate_rules`
/// (hooks.py:866-868); only a missing or sentinel row falls back to the worktree root.
pub(super) async fn resolve<T: DriverStore>(
    store: &T,
    checkout: &mut CheckoutReads<'_, DeliveryNode>,
    origin: EpochScope,
    project: PassProject,
    root: Option<String>,
    event_cwd: Option<&str>,
) -> Result<ResolvedPath, DriverError> {
    let helper_only = |helper| ResolvedPath {
        helper,
        command_checkout: None,
    };
    let project_id = match project {
        PassProject::Project(id)
            if !CHECKOUT_FREE_PROJECT_IDS.contains(&id.to_string().as_str()) =>
        {
            id
        }
        _ => return Ok(helper_only(root)),
    };
    match origin {
        // A node's own row names its root, compared by normpath; the hub never resolves a
        // node path.
        EpochScope::Remote(_) => {
            let row = store
                .checkout_roots(origin, project_id, None)
                .await?
                .primary;
            let matches = |row: &str| {
                root.as_deref().is_none_or(|root| {
                    lexical_normal(Path::new(root)) == lexical_normal(Path::new(row))
                })
            };
            Ok(helper_only(match row {
                Some(row) if matches(&row) => Some(row),
                _ => root,
            }))
        }
        // The overlay is read only when the worktree is not the primary
        // (hook_project_path.py:102-109).
        EpochScope::Local => {
            let Some(primary) = store
                .checkout_roots(origin, project_id, None)
                .await?
                .primary
            else {
                return Ok(helper_only(root));
            };
            let Some(root) = root else {
                return Ok(helper_only(Some(primary)));
            };
            if same_resolved(checkout, &root, &primary) {
                return Ok(ResolvedPath {
                    command_checkout: verified_checkout(checkout, event_cwd, &root),
                    helper: Some(primary),
                });
            }
            let overlay = store
                .checkout_roots(origin, project_id, Some(&root))
                .await?
                .overlay;
            let command_checkout = overlay
                .as_deref()
                .filter(|overlay| same_resolved(checkout, &root, overlay))
                .and_then(|_| verified_checkout(checkout, event_cwd, &root));
            Ok(ResolvedPath {
                helper: Some(overlay.unwrap_or(root)),
                command_checkout,
            })
        }
    }
}

fn verified_checkout(
    checkout: &mut CheckoutReads<'_, DeliveryNode>,
    event_cwd: Option<&str>,
    root: &str,
) -> Option<String> {
    let event_cwd = event_cwd.filter(|cwd| Path::new(cwd).is_absolute())?;
    let cwd = checkout.resolve_tool_path(event_cwd, None).ok()??;
    let root = checkout.resolve_tool_path(root, None).ok()??;
    if !cwd.starts_with(&root) || !cwd.is_dir() || !root.is_dir() {
        return None;
    }
    root.into_os_string().into_string().ok()
}

/// `resolve_git_worktree_root_async(event.cwd, metadata.project_path)`: the first stripped,
/// nonblank candidate that is a directory where `git rev-parse --show-toplevel` answers.
/// Any failure skips the candidate, and Python's warning for a skipped candidate is not
/// logged. The `rev-parse` runs in the directory the test found (see `directory`). An
/// absolute directory's root is answered from `roots` when it is cached for the delivering
/// machine; otherwise the `rev-parse` runs on the blocking pool, off the async worker, and an
/// absolute directory's root is cached within `max_entries`. A relative hub spelling is never
/// cached.
///
/// The directory test and the `rev-parse` both read the delivering machine: the hub's disk for
/// a hub-local delivery (git_utils.py:388), the admitted node's otherwise
/// (daemon_git.py:460-519). A node delivery never stats the hub, so a node-only directory is a
/// candidate, and a hub directory of the same spelling is none unless the node says so. A
/// refused directory test skips the candidate, and its latch refuses the later candidates.
pub(super) async fn worktree_root(
    roots: &Mutex<RootCache>,
    max_entries: usize,
    node: &mut DeliveryNode,
    origin: EpochScope,
    event: &HookEvent,
    deadline: Instant,
) -> Option<String> {
    let metadata = event.metadata.get("project_path").and_then(Value::as_str);
    let cwd = event.cwd.clone().unwrap_or_default();
    for raw in [event.cwd.as_deref(), metadata].into_iter().flatten() {
        let path = py_strip(raw);
        if path.is_empty() {
            continue;
        }
        let candidate = path.to_owned();
        let directory = on_node(node, origin, cwd.clone(), move |reads| {
            directory(reads, candidate)
        })
        .await
        .flatten();
        let Some(directory) = directory else {
            continue;
        };
        // A relative hub spelling names a directory under the process cwd of whichever
        // reader asks, so only an absolute directory's root is shared between deliveries.
        let shared = Path::new(&directory).is_absolute();
        let cached = shared
            .then(|| lock(roots).get(origin, &directory))
            .flatten();
        if cached.is_some() {
            return cached;
        }
        let probe = directory.clone();
        let stdout = on_node(node, origin, cwd.clone(), move |reads| {
            checkout_git(
                reads,
                Path::new(&probe),
                ["rev-parse", "--show-toplevel"],
                deadline,
            )
        })
        .await
        .flatten();
        let root = stdout
            .as_deref()
            .and_then(|stdout| std::str::from_utf8(stdout).ok())
            .map(py_strip)
            .filter(|root| !root.is_empty());
        if let Some(root) = root {
            if shared {
                lock(roots).insert(origin, &directory, root.to_owned(), max_entries);
            }
            return Some(root.to_owned());
        }
    }
    None
}

/// The directory `candidate` names on the delivering machine, or `None` when it is none or the
/// test is refused. A node resolves a relative candidate under the delivery's cwd, while each
/// node request resolves its own cwd, so a node directory is the node's resolved path: the
/// `rev-parse` and the cache then name the directory the test found. The hub's disk keeps the
/// candidate's spelling (git_utils.py:388).
fn directory(reads: &mut CheckoutReads<'_, DeliveryNode>, candidate: String) -> Option<String> {
    if !reads.node_origin() {
        return reads
            .is_dir(Path::new(&candidate))
            .unwrap_or(false)
            .then_some(candidate);
    }
    let facts = reads.path_facts(None, &[candidate], None).ok()?;
    let fact = facts.files.into_iter().next()?;
    (fact.kind == PathKind::Dir).then_some(fact.resolved)
}

/// `read` on the delivery's checkout, on the blocking pool. The delivery's node reader moves
/// to the read and back. A read that latches the delivery leaves a reader that refuses with
/// the same code, so the delivery's later node reads stay latched. A panic in the read
/// resumes here; if the read is cancelled, the answer is `None`, the reader is gone and later
/// node reads of this delivery refuse.
async fn on_node<R: Send + 'static>(
    node: &mut DeliveryNode,
    origin: EpochScope,
    cwd: String,
    read: impl FnOnce(&mut CheckoutReads<'_, DeliveryNode>) -> R + Send + 'static,
) -> Option<R> {
    let backend = node.0.take();
    let task = tokio::task::spawn_blocking(move || {
        let local = LocalCheckout::default();
        let mut node = DeliveryNode(backend);
        let (latched, answer) = {
            let mut reads = CheckoutReads::new(origin, &cwd, &local, &mut node);
            let answer = read(&mut reads);
            (reads.latched(), answer)
        };
        (node.0, latched, answer)
    });
    let (backend, latched, answer) = match task.await {
        Ok(done) => done,
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Err(_) => return None,
    };
    node.0 = match latched {
        Some(code) => Some(Box::new(Latched(code)) as Box<dyn NodeCheckoutBackend + Send>),
        None => backend,
    };
    Some(answer)
}

/// A node reader after a read latched its delivery: every read refuses with the latched code,
/// which latches the delivery's next reads on that code.
struct Latched(CheckoutReadCode);

impl NodeCheckoutBackend for Latched {
    fn read(
        &mut self,
        _machine_id: Uuid,
        _request: NodeRequest,
    ) -> Result<NodeReply, NodeReadError> {
        Err(NodeReadError::Command(self.0.clone()))
    }
}

/// `Path(a).resolve() == Path(b).resolve()` on the hub (hook_project_path.py:102). A path
/// that does not resolve compares unequal. Unlike `Path.resolve`, `resolve_tool_path`
/// expands `~` and refuses a relative path, since no cwd is given.
fn same_resolved(checkout: &mut CheckoutReads<'_, DeliveryNode>, a: &str, b: &str) -> bool {
    match (
        checkout.resolve_tool_path(a, None),
        checkout.resolve_tool_path(b, None),
    ) {
        (Ok(Some(a)), Ok(Some(b))) => a == b,
        _ => false,
    }
}
