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
use super::{DeliveryNode, DriverError, DriverStore, PassProject, checkout_git, lock};
use crate::event::HookEvent;
use crate::normalize::pyre::py_strip;
use crate::seams::{
    CheckoutReadCode, CheckoutReads, LocalCheckout, NodeCheckoutBackend, NodeReadError, NodeReply,
    NodeRequest,
};
use uuid::Uuid;

/// The path the pass reads as `project_path`, or `None` when neither the worktree `root` nor a
/// checkout row names one. A store error fails the pass, as it escapes `_evaluate_rules`
/// (hooks.py:866-868); only a missing or sentinel row falls back to the worktree root.
pub(super) async fn resolve<T: DriverStore>(
    store: &T,
    checkout: &mut CheckoutReads<'_, DeliveryNode>,
    origin: EpochScope,
    project: PassProject,
    root: Option<String>,
) -> Result<Option<String>, DriverError> {
    let project_id = match project {
        PassProject::Project(id)
            if !CHECKOUT_FREE_PROJECT_IDS.contains(&id.to_string().as_str()) =>
        {
            id
        }
        _ => return Ok(root),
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
            Ok(match row {
                Some(row) if matches(&row) => Some(row),
                _ => root,
            })
        }
        // The overlay is read only when the worktree is not the primary
        // (hook_project_path.py:102-109).
        EpochScope::Local => {
            let Some(primary) = store
                .checkout_roots(origin, project_id, None)
                .await?
                .primary
            else {
                return Ok(root);
            };
            let Some(root) = root.filter(|root| !same_resolved(checkout, root, &primary)) else {
                return Ok(Some(primary));
            };
            let overlay = store
                .checkout_roots(origin, project_id, Some(&root))
                .await?
                .overlay;
            Ok(Some(overlay.unwrap_or(root)))
        }
    }
}

/// `resolve_git_worktree_root_async(event.cwd, metadata.project_path)`: the first stripped,
/// nonblank candidate that is a directory where `git rev-parse --show-toplevel` answers.
/// Any failure skips the candidate, and Python's warning for a skipped candidate is not
/// logged. A root is answered from `roots` when it is cached for the delivering machine;
/// otherwise the `rev-parse` runs on the blocking pool, off the async worker, and its root is
/// cached within `max_entries`.
///
/// The directory test is the hub's own for every origin (git_utils.py:388), and only the
/// `rev-parse` goes to the admitted machine (daemon_git.py:460-519). So a node cwd that is no
/// directory on the hub gives no worktree root and the node's row stands
/// (hook_project_path.py:76-77), while a path present on both machines asks the node.
pub(super) async fn worktree_root(
    roots: &Mutex<RootCache>,
    max_entries: usize,
    node: &mut DeliveryNode,
    origin: EpochScope,
    event: &HookEvent,
    deadline: Instant,
) -> Option<String> {
    let metadata = event.metadata.get("project_path").and_then(Value::as_str);
    for raw in [event.cwd.as_deref(), metadata].into_iter().flatten() {
        let path = py_strip(raw);
        if path.is_empty() || !Path::new(path).is_dir() {
            continue;
        }
        let cached = lock(roots).get(origin, path);
        if cached.is_some() {
            return cached;
        }
        let cwd = event.cwd.clone().unwrap_or_default();
        if let Some(root) = read_toplevel(node, origin, cwd, path.to_owned(), deadline).await {
            lock(roots).insert(origin, path, root.clone(), max_entries);
            return Some(root);
        }
    }
    None
}

/// One `git rev-parse --show-toplevel` in `path` on the blocking pool. The delivery's node
/// reader moves to the read and back. A read that latches the delivery leaves a reader that
/// refuses with the same code, so the delivery's later node reads stay latched. A panic in
/// the read resumes here; if the read is cancelled, the reader is gone and later node reads
/// of this delivery refuse.
async fn read_toplevel(
    node: &mut DeliveryNode,
    origin: EpochScope,
    cwd: String,
    path: String,
    deadline: Instant,
) -> Option<String> {
    let backend = node.0.take();
    let read = tokio::task::spawn_blocking(move || {
        let local = LocalCheckout::default();
        let mut node = DeliveryNode(backend);
        let (latched, stdout) = {
            let mut reads = CheckoutReads::new(origin, &cwd, &local, &mut node);
            let stdout = checkout_git(
                &mut reads,
                Path::new(&path),
                ["rev-parse", "--show-toplevel"],
                deadline,
            );
            (reads.latched(), stdout)
        };
        (node.0, latched, stdout)
    });
    let (backend, latched, stdout) = match read.await {
        Ok(read) => read,
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Err(_) => return None,
    };
    node.0 = match latched {
        Some(code) => Some(Box::new(Latched(code)) as Box<dyn NodeCheckoutBackend + Send>),
        None => backend,
    };
    let stdout = stdout?;
    let root = py_strip(std::str::from_utf8(&stdout).ok()?);
    (!root.is_empty()).then(|| root.to_owned())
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
