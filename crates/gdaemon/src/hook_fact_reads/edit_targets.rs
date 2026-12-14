//! Scoped target resolution and Git backing for hook edit ownership.

use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::path::Path;
use std::time::Instant;

use gobby_workflows::engine::OwnershipReadError;
use gobby_workflows::seams::{CheckoutReads, NodeCheckoutBackend, PathKind};
use uuid::Uuid;

use super::{is_checkout_relative, ownership_unavailable, resolve_ownership_path};

const PROJECT_MARKER: &str = ".gobby/project.json";
const PROJECT_MARKER_LIMIT: usize = 64 * 1024;

pub(super) fn local_edit_target<B: NodeCheckoutBackend>(
    checkout: &mut CheckoutReads<'_, B>,
    raw: &str,
    cwd: Option<&Path>,
    project: Uuid,
) -> Result<Option<(String, String)>, OwnershipReadError> {
    let target = resolve_ownership_path(checkout, raw, cwd)?;
    let start = match target.metadata() {
        Ok(metadata) if metadata.is_dir() => Some(target.as_path()),
        Ok(_) => target.parent(),
        Err(error) if error.kind() == ErrorKind::NotFound => target.parent(),
        Err(error) => return Err(ownership_unavailable(error.to_string())),
    };
    let Some(start) = start else { return Ok(None) };
    for root in start.ancestors() {
        let marker = root.join(PROJECT_MARKER);
        match marker.symlink_metadata() {
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(ownership_unavailable(error.to_string())),
            Ok(metadata) if metadata.is_file() => {}
            Ok(_) => {
                return Err(ownership_unavailable(
                    "project marker is not a regular file",
                ));
            }
        }
        if resolve_ownership_path(checkout, PROJECT_MARKER, Some(root))? != marker {
            return Err(ownership_unavailable(
                "project marker resolves to another path",
            ));
        }
        let Some((_, bytes)) = checkout
            .read_prefix(PROJECT_MARKER, Some(root), PROJECT_MARKER_LIMIT + 1)
            .map_err(|error| ownership_unavailable(format!("project marker: {error:?}")))?
        else {
            return Err(ownership_unavailable("project marker could not be read"));
        };
        let marker_project = (bytes.len() <= PROJECT_MARKER_LIMIT)
            .then(|| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .flatten()
            .and_then(|value| Uuid::parse_str(value.get("id")?.as_str()?).ok());
        if marker_project != Some(project) {
            return Err(ownership_unavailable(
                "project marker is invalid or belongs to another project",
            ));
        }
        let nested = checkout
            .checkout_root(&target)
            .map_err(|error| ownership_unavailable(format!("checkout root: {error:?}")))?;
        let root = nested
            .as_deref()
            .filter(|nested| nested.starts_with(root))
            .unwrap_or(root);
        return edit_pair(root, &target).map(Some);
    }
    Ok(None)
}

pub(super) fn node_edit_target<B: NodeCheckoutBackend>(
    checkout: &mut CheckoutReads<'_, B>,
    origin: &str,
    operand: String,
    project: Uuid,
) -> Result<Option<(String, String)>, OwnershipReadError> {
    let facts = checkout
        .path_facts(Some(origin), &[operand], None)
        .map_err(|error| ownership_unavailable(format!("node edit inspection: {error:?}")))?;
    if facts.project_id.parse::<Uuid>() != Ok(project) {
        return Err(ownership_unavailable("node returned another project"));
    }
    let Some(fact) = facts.files.into_iter().next() else {
        return Err(ownership_unavailable("node returned no edit target"));
    };
    if fact.kind == PathKind::Outside {
        return Ok(None);
    }
    let Some(root) = fact.project_root.as_deref() else {
        return Err(ownership_unavailable(
            "node edit target has no project root proof",
        ));
    };
    if fact
        .project_id
        .as_deref()
        .and_then(|id| id.parse::<Uuid>().ok())
        != Some(project)
    {
        return Err(ownership_unavailable(
            "node edit target has no matching project proof",
        ));
    }
    edit_pair(Path::new(root), Path::new(&fact.resolved)).map(Some)
}

fn edit_pair(root: &Path, target: &Path) -> Result<(String, String), OwnershipReadError> {
    if !root.is_absolute() || !target.is_absolute() {
        return Err(ownership_unavailable(
            "edit resolution returned a non-absolute path",
        ));
    }
    let relative = target
        .strip_prefix(root)
        .map_err(|_| ownership_unavailable("edit target is outside its project root"))?;
    let Some(root) = root.to_str() else {
        return Err(ownership_unavailable("project path is not UTF-8"));
    };
    if relative.as_os_str().is_empty() {
        return Ok((root.to_owned(), ".".to_owned()));
    }
    if !relative.to_str().is_some_and(is_checkout_relative) {
        return Err(ownership_unavailable(
            "edit target did not yield a checkout-relative path",
        ));
    }
    let components: Option<Vec<_>> = relative.iter().map(|part| part.to_str()).collect();
    let components = components.ok_or_else(|| ownership_unavailable("edit target is not UTF-8"))?;
    Ok((root.to_owned(), components.join("/")))
}

pub(super) fn local_git_targets<B: NodeCheckoutBackend>(
    checkout: &mut CheckoutReads<'_, B>,
    root: &str,
    mut paths: BTreeSet<String>,
    deadline: Instant,
) -> BTreeSet<String> {
    let Ok(root) = resolve_ownership_path(checkout, root, None) else {
        return paths;
    };
    paths.retain(|path| {
        let Ok(target) = resolve_ownership_path(checkout, path, Some(&root)) else {
            return true;
        };
        !target.starts_with(&root) || may_hold_git(&target, deadline)
    });
    paths
}

fn may_hold_git(target: &Path, deadline: Instant) -> bool {
    let (directory, start) = match target.metadata() {
        Ok(metadata) if metadata.is_dir() => (true, Some(target)),
        Ok(_) => (false, target.parent()),
        Err(error) if error.kind() == ErrorKind::NotFound => (false, target.parent()),
        Err(_) => return true,
    };
    if let Some(start) = start {
        for ancestor in start.ancestors() {
            match ancestor.join(".git").symlink_metadata() {
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                _ => return true,
            }
        }
    }
    if !directory {
        return false;
    }
    let mut pending = vec![target.to_owned()];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = directory.read_dir() else {
            return true;
        };
        for entry in entries {
            if Instant::now() >= deadline {
                return true;
            }
            let Ok(entry) = entry else { return true };
            if entry.file_name() == ".git" {
                return true;
            }
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => pending.push(entry.path()),
                Ok(_) => {}
                Err(_) => return true,
            }
        }
    }
    false
}

pub(super) fn node_git_targets<B: NodeCheckoutBackend>(
    checkout: &mut CheckoutReads<'_, B>,
    root: &str,
    mut paths: BTreeSet<String>,
    project: Uuid,
) -> BTreeSet<String> {
    let operands = paths.iter().cloned().collect::<Vec<_>>();
    let Ok(facts) = checkout.path_facts(Some(root), &operands, None) else {
        return paths;
    };
    if facts.project_id.parse::<Uuid>() != Ok(project) {
        return paths;
    }
    for fact in facts.files {
        // A node can classify a leaf and its checkout. It cannot exclude undiscovered nested
        // repositories under directories, and a path without project proof remains ambiguous.
        if matches!(fact.kind, PathKind::File | PathKind::Missing)
            && fact.checkout_root.is_none()
            && fact
                .project_id
                .as_deref()
                .and_then(|id| id.parse::<Uuid>().ok())
                == Some(project)
            && Path::new(&fact.resolved) == Path::new(root).join(&fact.path)
        {
            paths.remove(&fact.path);
        }
    }
    paths
}
