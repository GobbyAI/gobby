//! The hook's project path (hooks.py:489-497): the first candidate inside a git worktree
//! (git_utils.py:373-420), then the admitted machine's checkout rows
//! (hook_project_path.py:41-111).

use std::path::Path;
use std::time::Instant;

use gobby_core::hook_ledger::EpochScope;
use gobby_tasks::git::{CHECKOUT_FREE_PROJECT_IDS, lexical_normal};
use serde_json::Value;

use super::{DeliveryNode, DriverError, DriverStore, PassProject, checkout_git};
use crate::event::HookEvent;
use crate::normalize::pyre::py_strip;
use crate::seams::CheckoutReads;

/// The path the pass reads as `project_path`, or `None` when neither a worktree nor a checkout
/// row names one. A store error fails the pass, as it escapes `_evaluate_rules`
/// (hooks.py:866-868); only a missing or sentinel row falls back to the worktree root.
pub(super) async fn resolve<T: DriverStore>(
    store: &T,
    checkout: &mut CheckoutReads<'_, DeliveryNode>,
    origin: EpochScope,
    project: PassProject,
    event: &HookEvent,
    deadline: Instant,
) -> Result<Option<String>, DriverError> {
    let root = worktree_root(checkout, event, deadline);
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
/// Any failure skips the candidate. Python caches each root; this reads it on every event.
///
/// The directory test is the hub's own for every origin (git_utils.py:388), and only the
/// `rev-parse` goes to the admitted machine (daemon_git.py:460-519). So a node cwd that is no
/// directory on the hub gives no worktree root and the node's row stands
/// (hook_project_path.py:76-77), while a path present on both machines asks the node.
fn worktree_root(
    checkout: &mut CheckoutReads<'_, DeliveryNode>,
    event: &HookEvent,
    deadline: Instant,
) -> Option<String> {
    let metadata = event.metadata.get("project_path").and_then(Value::as_str);
    [event.cwd.as_deref(), metadata]
        .into_iter()
        .flatten()
        .find_map(|raw| {
            let path = Path::new(py_strip(raw));
            if path.as_os_str().is_empty() || !path.is_dir() {
                return None;
            }
            let stdout = checkout_git(checkout, path, ["rev-parse", "--show-toplevel"], deadline)?;
            let root = py_strip(std::str::from_utf8(&stdout).ok()?);
            (!root.is_empty()).then(|| root.to_owned())
        })
}

/// `Path(a).resolve() == Path(b).resolve()` on the hub (hook_project_path.py:102). A path
/// that does not resolve compares unequal.
fn same_resolved(checkout: &mut CheckoutReads<'_, DeliveryNode>, a: &str, b: &str) -> bool {
    match (
        checkout.resolve_tool_path(a, None),
        checkout.resolve_tool_path(b, None),
    ) {
        (Ok(Some(a)), Ok(Some(b))) => a == b,
        _ => false,
    }
}
