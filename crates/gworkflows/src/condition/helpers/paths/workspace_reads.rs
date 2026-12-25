//! The seat workspace read boundary: `agent_workspace_read_violation`
//! (`condition_helpers_sessions.py:431-515`) with `_workspace_read_boundary` and
//! `_placeholder_folder` (`workspace_read_targets.py:686-731`).
//!
//! Path arithmetic follows `pathlib` parts, so the variable folders stay as given.

use std::path::{Path, PathBuf};

use super::workspace::{checked_workspaces_root, workspace_contains};
use super::{Fault, FileIdentities, PathHost, variable};
use crate::condition::HelperError;
use crate::condition::helpers::assigned_task_worktree;
use crate::condition::helpers::read_path_patterns::{
    is_read_pattern, pattern_reaches_root, py_join_parts, py_parts,
};
use crate::condition::helpers::read_targets::tool_read_targets;
use crate::condition::helpers::sessions::{HelperQueries, Reads};
use crate::condition::value::Value;
use crate::normalize::pyre::py_word_char;
use crate::seams::{CheckoutReads, NodeCheckoutBackend};

use super::{WORKSPACE_DIR, WORKSPACE_EPIC_DIR};

fn path_of(parts: &[String]) -> PathBuf {
    PathBuf::from(py_join_parts(parts))
}

fn parts_of(path: &Path) -> Vec<String> {
    py_parts(&path.to_string_lossy())
}

/// `_variable_folder`: a non-empty string names a folder, as given.
fn variable_folder(variables: &Value, name: &str) -> Result<Option<Vec<String>>, HelperError> {
    Ok(match variable(variables, name)? {
        Some(Value::Str(text)) if !text.is_empty() => Some(py_parts(text)),
        _ => None,
    })
}

/// `Path.parents[1]`; a folder too shallow to have one raises, as Python's `IndexError`.
fn grandparent(parts: &[String]) -> Result<Vec<String>, HelperError> {
    let absolute = parts.first().is_some_and(|first| first.starts_with('/'));
    let available = if absolute {
        parts.len().saturating_sub(1)
    } else {
        parts.len()
    };
    if available < 2 {
        return Err(HelperError::Exception);
    }
    Ok(parts[..parts.len() - 2].to_vec())
}

/// `_placeholder_folder`: the first part below the root is a `<placeholder>` name
/// (`<[A-Za-z_][\w-]*>`), which no real folder carries.
fn placeholder_folder(canonical: &[String], root: &[String]) -> bool {
    let Some(first) = canonical.get(root.len()) else {
        return false;
    };
    let Some(inner) = first
        .strip_prefix('<')
        .and_then(|rest| rest.strip_suffix('>'))
    else {
        return false;
    };
    let mut chars = inner.chars();
    chars
        .next()
        .is_some_and(|head| head.is_ascii_alphabetic() || head == '_')
        && chars.all(|ch| ch == '-' || py_word_char(ch))
}

/// The containment judge over the delivery's checkout facts.
struct Judge<'j, 'r, B: NodeCheckoutBackend> {
    reads: &'j mut CheckoutReads<'r, B>,
    identities: &'j mut (dyn FileIdentities + Send),
}

impl<B: NodeCheckoutBackend> Judge<'_, '_, B> {
    fn contains(&mut self, path: &[String], directory: &[String]) -> Option<bool> {
        workspace_contains(
            self.reads,
            self.identities,
            &path_of(path),
            &path_of(directory),
        )
    }

    /// `_workspace_read_boundary`: the literal folder a patterned read starts from, the root
    /// itself when an expansion above the workspace can reach it, `None` outside the root.
    fn boundary(
        &mut self,
        target: &[String],
        root: &[String],
        start: usize,
    ) -> Option<Vec<String>> {
        let mut parts: Vec<(String, bool)> = Vec::new();
        for (index, part) in target.iter().enumerate() {
            if part == ".." && parts.len() > 1 {
                parts.pop();
            } else {
                parts.push((part.clone(), index >= start));
            }
        }
        let mut target: Vec<String> = parts.iter().map(|(part, _)| part.clone()).collect();
        for (index, (part, expandable)) in parts.iter().enumerate() {
            if !expandable || !is_read_pattern(part) {
                continue;
            }
            let prefix = target[..index].to_vec();
            match self.contains(&prefix, root) {
                None => return Some(root.to_vec()),
                Some(true) => {
                    target = prefix;
                    break;
                }
                Some(false) => {}
            }
            return match self.contains(root, &prefix) {
                None => Some(root.to_vec()),
                Some(true)
                    if pattern_reaches_root(
                        &target[index..],
                        root.get(index..).unwrap_or_default(),
                    ) =>
                {
                    Some(root.to_vec())
                }
                Some(_) => None,
            };
        }
        match self.contains(&target, root) {
            None => Some(root.to_vec()),
            Some(true) => Some(canonical(&target, root)),
            Some(false) => None,
        }
    }
}

/// `root.joinpath(*target.parts[len(root.parts):])`.
fn canonical(target: &[String], root: &[String]) -> Vec<String> {
    root.iter()
        .chain(target.iter().skip(root.len()))
        .cloned()
        .collect()
}

/// The caller's own folder, epic folder and their project anchor.
struct Folders {
    own: Option<Vec<String>>,
    epic: Option<Vec<String>>,
    anchor: Option<Vec<String>>,
}

/// `agent_workspace_read_violation`: whether a tool reads a workspace folder the caller may
/// not see. Only paths under the workspaces root are judged; an unknown read is a violation.
/// `bound` holds the registry lambda's `event_data`, `tool_input`, `variables`, `caller_id`.
pub async fn agent_workspace_read_violation<B: NodeCheckoutBackend>(
    queries: &mut Reads<'_, impl HelperQueries + ?Sized>,
    checkout: &mut CheckoutReads<'_, B>,
    host: &PathHost,
    identities: &mut (dyn FileIdentities + Send),
    bound: &[Value; 4],
) -> Result<bool, HelperError> {
    let [event_data, tool_input, variables, caller] = bound;
    let Some(configured) = checked_workspaces_root(checkout, host, variables)? else {
        return Ok(true);
    };
    let Some(root) = checkout
        .resolve_tool_path(&configured, None)
        .map_err(|error| HelperError::from(Fault::from(error)))?
    else {
        return Ok(checkout.node_origin());
    };
    let root = parts_of(&root);
    let own = variable_folder(variables, WORKSPACE_DIR)?;
    let epic = variable_folder(variables, WORKSPACE_EPIC_DIR)?;
    let anchor = match own.as_ref().or(epic.as_ref()) {
        Some(bound) => Some(grandparent(bound)?),
        None => None,
    };
    let folders = Folders { own, epic, anchor };
    let worktree = assigned_task_worktree(queries, host, caller)
        .await?
        .map(|worktree| parts_of(&worktree));
    let Some(targets) = tool_read_targets(checkout, host, event_data, tool_input, false)? else {
        return Ok(true);
    };
    let caller = match caller {
        Value::Str(caller) if !caller.is_empty() => Some(&**caller),
        _ => None,
    };
    let mut judge = Judge {
        reads: checkout,
        identities,
    };
    for (raw, start) in targets {
        let raw = parts_of(&raw);
        let boundary = match start {
            Some(start) => judge.boundary(&raw, &root, start),
            None => Some(raw),
        };
        let Some(boundary) = boundary else {
            continue;
        };
        let readable = match judge.contains(&boundary, &root) {
            Some(true) => {
                let canonical = canonical(&boundary, &root);
                if worktree
                    .as_ref()
                    .is_some_and(|worktree| judge.contains(&canonical, worktree) == Some(true))
                    || placeholder_folder(&canonical, &root)
                {
                    true
                } else {
                    path_readable(queries, &mut judge, &canonical, caller, &folders).await?
                }
            }
            within => within == Some(false),
        };
        if !readable {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `_workspace_path_readable`: the caller's own and epic folders, the project README, and a
/// predecessor folder of the same definition when the stored lineage permits it.
async fn path_readable<B: NodeCheckoutBackend>(
    queries: &mut Reads<'_, impl HelperQueries + ?Sized>,
    judge: &mut Judge<'_, '_, B>,
    target: &[String],
    caller: Option<&str>,
    folders: &Folders,
) -> Result<bool, HelperError> {
    for folder in [&folders.own, &folders.epic].into_iter().flatten() {
        if judge.contains(target, folder) == Some(true) {
            return Ok(true);
        }
    }
    let Some(anchor) = &folders.anchor else {
        return Ok(false);
    };
    if judge.contains(target, anchor) != Some(true) {
        return Ok(false);
    }
    let relative = target.get(anchor.len()..).unwrap_or_default();
    if relative.len() == 1 {
        let readme: Vec<String> = anchor.iter().cloned().chain(["README.md".into()]).collect();
        if judge.contains(target, &readme) == Some(true) {
            return Ok(true);
        }
    }
    let (Some(caller), [first, second, ..]) = (caller, relative) else {
        return Ok(false);
    };
    let mut folder: Vec<String> = anchor.iter().chain([first, second]).cloned().collect();
    if let Some(own) = &folders.own {
        let mut canonical = own[..own.len() - 1].to_vec();
        canonical.push(super::casefold(second));
        if judge.contains(&folder, &canonical) == Some(true) {
            folder = canonical;
        }
    }
    queries
        .queries()
        .predecessor_folder_readable(caller, &py_join_parts(&folder))
        .await
}

#[cfg(test)]
#[path = "workspace_reads/tests.rs"]
mod tests;
