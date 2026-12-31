//! Checkout registration: the hub learns each project root this node serves before it routes work there.
use crate::{node_commands::CONTRACT_VERSION, nodes::hooks::drain, state::NodeServices};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

const CHECKOUTS: &str = "/api/nodes/checkouts";
const PROJECT_MARKER: &str = ".gobby/project.json";
const REGISTER_DEADLINE: Duration = Duration::from_secs(10);

/// Registers the checkout that owns a hook's `cwd`. The hook never waits for the registration.
pub fn observe_hook_cwd(node: Arc<NodeServices>, cwd: PathBuf) {
    tokio::spawn(async move {
        if let Err(error) = register(&node, &cwd).await {
            tracing::warn!(
                target: "gobby.nodes.agents",
                "warning: checkout registration: {error:#}"
            );
        }
    });
}

/// Registers an unregistered checkout with at most one POST in flight per root. A hook that
/// arrives during the POST asks for one retry if that POST fails.
async fn register(node: &NodeServices, cwd: &Path) -> Result<()> {
    let agents = &node.agents;
    let (home, cwd) = (agents.home.clone(), cwd.to_owned());
    let Some((root, project_id)) =
        tokio::task::spawn_blocking(move || checkout_at(&home, &cwd)).await?
    else {
        return Ok(());
    };
    let project = uuid::Uuid::parse_str(&project_id)?;
    {
        // Lock order: attempts, then registered. A success updates both under the attempts lock.
        let mut attempts = agents.checkout_attempts.lock().await;
        if agents.registered.lock().await.contains_key(&root) {
            return Ok(());
        }
        if let Some(retry) = attempts.get_mut(&root) {
            *retry = true;
            return Ok(());
        }
        attempts.insert(root.clone(), false);
    }
    loop {
        let outcome = post(node, &root, &project_id).await;
        let mut attempts = agents.checkout_attempts.lock().await;
        if outcome.is_err() && attempts.get(&root) == Some(&true) {
            attempts.insert(root.clone(), false);
            continue;
        }
        attempts.remove(&root);
        if outcome.is_ok() {
            agents.registered.lock().await.insert(root, project);
        }
        return outcome;
    }
}

/// Posts one registration. Only a 2xx answer counts.
async fn post(node: &NodeServices, root: &Path, project_id: &str) -> Result<()> {
    let payload = json!({"v": CONTRACT_VERSION, "project_id": project_id, "root_path": root});
    let request = drain::request(node, CHECKOUTS, &payload, None).await?;
    let response = tokio::time::timeout(REGISTER_DEADLINE, node.relay.forward(request))
        .await
        .context("checkout registration timed out")?;
    if !response.status().is_success() {
        bail!("checkout registration hub returned {}", response.status());
    }
    Ok(())
}

/// The checkout that owns `cwd`: its root and the project id its marker names. Node workspaces
/// under the gobby home carry a copied marker but are not checkouts.
pub(crate) fn checkout_at(home: &Path, cwd: &Path) -> Option<(PathBuf, String)> {
    let cwd = fs::canonicalize(cwd).ok()?;
    let root = cwd
        .ancestors()
        .find(|dir| dir.join(PROJECT_MARKER).is_file())?;
    if managed_workspace(home, root) {
        return None;
    }
    let bytes = fs::read(root.join(PROJECT_MARKER)).ok()?;
    Some((root.to_owned(), marker_project(&bytes)?))
}

fn managed_workspace(home: &Path, root: &Path) -> bool {
    ["worktrees", "clones"]
        .iter()
        .any(|kind| fs::canonicalize(home.join(kind)).is_ok_and(|dir| root.starts_with(dir)))
}

fn marker_project(bytes: &[u8]) -> Option<String> {
    let id = serde_json::from_slice::<Value>(bytes).ok()?["id"]
        .as_str()
        .filter(|id| !id.is_empty())?
        .to_owned();
    Some(id)
}

/// Hold and verify the exact admitted checkout, without walking to a parent marker.
#[cfg(unix)]
pub(crate) fn hold_registered_root(
    home: &Path,
    root: &Path,
    project: uuid::Uuid,
    marker_limit: std::num::NonZeroU32,
) -> Option<std::os::fd::OwnedFd> {
    use gobby_core::checkout_paths::Target;

    if !root.is_absolute() || managed_workspace(home, root) {
        return None;
    }
    let held = Target::hold_root(root).ok()?;
    let marked = held_marker_project(&held, Path::new(PROJECT_MARKER), marker_limit).ok()??;
    (marked.parse::<uuid::Uuid>().ok()? == project).then_some(held)
}

#[cfg(unix)]
pub(crate) fn held_marker_project(
    held: &std::os::fd::OwnedFd,
    marker: &Path,
    marker_limit: std::num::NonZeroU32,
) -> Result<Option<String>, gobby_core::checkout_paths::PathError> {
    use gobby_core::checkout_paths::{PathError, Target};
    use std::io::Read as _;

    let marker_limit = u64::from(marker_limit.get());
    let file = match Target::below(held, marker)?.open_file() {
        Ok(file) => file,
        Err(PathError::Missing) => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut bytes = Vec::new();
    file.take(marker_limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| PathError::Unopened(rustix::io::Errno::IO))?;
    if bytes.len() as u64 > marker_limit {
        return Err(PathError::Outside);
    }
    marker_project(&bytes).map(Some).ok_or(PathError::Outside)
}
