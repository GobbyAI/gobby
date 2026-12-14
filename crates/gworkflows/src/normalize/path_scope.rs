//! Current-project scope of write and navigation targets (`_path_scope.py`).
//!
//! Node deliveries answer every path question through the checkout facade; a node read
//! that goes unanswered never falls back to the hub's disk. Each caller turns an
//! unanswered read into its own conservative outcome.

use std::path::{Component, Path, PathBuf};

use serde_json::{Map, Value};

use super::pyre::py_strip;
use super::segments::truthy;
use crate::seams::{CheckoutReadError, CheckoutReads, NodeCheckoutBackend, PathKind};

pub(crate) const READ_OPERAND_PATHS: &str = "_canonical_read_operand_paths";
const SCRATCHPAD_MARKERS: [&str; 6] = [
    "agent-scratchpad",
    "agent-scratchpads",
    "gobby-agent-scratchpad",
    "gobby-agent-scratchpads",
    "scratchpad",
    "scratchpads",
];
const SCRATCHPAD_PREFIXES: [&str; 4] = [
    "agent-scratchpad",
    "codex-scratchpad",
    "gobby-agent-scratchpad",
    "gobby-scratchpad",
];
/// `_EXTRA_TEMP_ROOTS`: the temp roots `_temp_scratchpad_roots()` adds to
/// `tempfile.gettempdir()`.
pub const EXTRA_TEMP_ROOTS: [&str; 2] = ["/tmp", "/private/tmp"];
/// Each provider's name and `user_directory`, in `provider_metadata()` order
/// (`providers/registry.py`).
pub const PROVIDER_USER_DIRECTORIES: [(&str, &str); 5] = [
    ("claude", ".claude"),
    ("codex", ".codex"),
    ("droid", ".factory"),
    ("grok", ".grok"),
    ("agy", ".gemini"),
];
/// Each provider's `user_directory`, read from [`PROVIDER_USER_DIRECTORIES`].
pub(crate) const AGENT_STATE_HOME_DIRS: [&str; PROVIDER_USER_DIRECTORIES.len()] = {
    let mut directories = [""; PROVIDER_USER_DIRECTORIES.len()];
    let mut index = 0;
    while index < directories.len() {
        directories[index] = PROVIDER_USER_DIRECTORIES[index].1;
        index += 1;
    }
    directories
};

type Read<T> = Result<T, CheckoutReadError>;

/// Annotate canonical metadata with current-project path scope.
///
/// Only writes and code navigation read the project root or cwd. An unanswered checkout
/// read leaves a write's scope unknown (an in-project mutation) and keeps navigation
/// in repository scope, so enforcement still applies.
pub(crate) fn apply_path_scope_metadata<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    event: &Map<String, Value>,
    metadata: &mut Map<String, Value>,
    paths: &[String],
) {
    let write = metadata.get("canonical_tool_kind").and_then(Value::as_str) == Some("write");
    let navigation = metadata
        .get("canonical_code_navigation_action")
        .is_some_and(truthy);
    if !write && !navigation {
        return;
    }
    let project_root = current_project_root(reads, event);
    let cwd = current_tool_cwd(reads, event);

    if write {
        metadata.remove("_canonical_sed_bsd_program");
        let read_operands = metadata.remove(READ_OPERAND_PATHS);
        let read_operands = read_operands.as_ref().and_then(Value::as_array);
        let targets: Vec<String> = paths
            .iter()
            .filter(|path| {
                !read_operands.is_some_and(|operands| {
                    operands
                        .iter()
                        .any(|operand| operand.as_str() == Some(path.as_str()))
                })
            })
            .cloned()
            .collect();
        let by_loop_binding = pop_flag(
            metadata,
            "_canonical_repo_mutation_scope_resolved_by_loop_binding",
        );
        // Untrusted code could redirect a literal target, so it is attributable only where
        // the write is a repository mutation either way.
        let unverified = pop_flag(metadata, "_canonical_repo_mutation_scope_unverified");
        let flagged = pop_flag(metadata, "_canonical_repo_mutation_scope_unknown");
        let structured = metadata.get("canonical_structured_mutation") == Some(&Value::Bool(true));
        let scope = (|| -> Read<(bool, bool)> {
            let root = project_root.clone()?;
            let cwd = cwd.clone()?;
            let unknown = (flagged && !by_loop_binding)
                || (!structured && targets.is_empty())
                || any_unresolved_home(reads, &targets, cwd.as_deref())?
                || (unverified && !all_managed(reads, &targets, cwd.as_deref(), root.as_deref())?);
            let touches = unknown
                || paths_may_touch_project(reads, &targets, cwd.as_deref(), root.as_deref())?;
            Ok((unknown, touches))
        })();
        let (unknown, touches) = scope.unwrap_or((true, true));
        if unknown {
            metadata.insert(
                "canonical_repo_mutation_scope_unknown".to_owned(),
                Value::Bool(true),
            );
        }
        metadata.insert("canonical_repo_mutation".to_owned(), Value::Bool(touches));
    }

    if navigation {
        let unknown = pop_flag(metadata, "_canonical_code_navigation_scope_unknown");
        let scope_paths = metadata
            .remove("_canonical_code_navigation_scope_paths")
            .and_then(|value| match value {
                Value::Array(items) => Some(items),
                _ => None,
            })
            .unwrap_or_default();
        let repo_scope = !unknown && {
            let mut targets = paths.to_vec();
            // A non-string scope path resolves to nothing, which keeps repository scope.
            targets.extend(
                scope_paths
                    .iter()
                    .map(|path| path.as_str().unwrap_or_default().to_owned()),
            );
            project_root
                .clone()
                .and_then(|root| {
                    let cwd = cwd.clone()?;
                    code_navigation_may_touch_project(
                        reads,
                        &targets,
                        cwd.as_deref(),
                        root.as_deref(),
                    )
                })
                .unwrap_or(true)
        };
        metadata.insert(
            "canonical_code_navigation_repo_scope".to_owned(),
            Value::Bool(repo_scope),
        );
    }
}

fn pop_flag(metadata: &mut Map<String, Value>, key: &str) -> bool {
    metadata.remove(key).is_some_and(|value| truthy(&value))
}

fn any_unresolved_home<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    targets: &[String],
    cwd: Option<&Path>,
) -> Read<bool> {
    for raw in targets {
        if raw.starts_with('~') && reads.resolve_tool_path(raw, cwd)?.is_none() {
            return Ok(true);
        }
    }
    Ok(false)
}

fn all_managed<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    targets: &[String],
    cwd: Option<&Path>,
    root: Option<&Path>,
) -> Read<bool> {
    for raw in targets {
        match reads.resolve_tool_path(raw, cwd)? {
            Some(path) if is_project_managed_path(reads, &path, root)? => {}
            _ => return Ok(false),
        }
    }
    Ok(true)
}

/// The directory relative tool paths are interpreted from (`current_tool_cwd`).
pub fn current_tool_cwd<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    event: &Map<String, Value>,
) -> Read<Option<PathBuf>> {
    let base = resolve_base_dir(reads, event.get("cwd"), None)?;
    if let Some(Value::Object(tool_input)) = event.get("tool_input") {
        for key in ["workdir", "cwd"] {
            if let Some(Value::String(value)) = tool_input.get(key)
                && !py_strip(value).is_empty()
            {
                return resolve_base_dir(reads, tool_input.get(key), base.as_deref());
            }
        }
    }
    Ok(base)
}

/// The current project root from hook metadata or cwd (`current_project_root`).
pub(crate) fn current_project_root<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    event: &Map<String, Value>,
) -> Read<Option<PathBuf>> {
    if let Some(root) = resolve_base_dir(reads, event.get("project_path"), None)? {
        return Ok(Some(root));
    }
    let Some(cwd) = current_tool_cwd(reads, event)? else {
        return Ok(None);
    };
    if reads.node_origin() {
        let cwd = cwd.to_string_lossy();
        return Ok(Some(PathBuf::from(
            reads.path_facts(Some(&cwd), &[], None)?.root,
        )));
    }
    // `find_project_root`: the nearest resolved ancestor holding `.gobby/project.json`.
    let start = reads.checkout_probe(&cwd.to_string_lossy())?;
    Ok(start
        .ancestors()
        .find(|directory| directory.join(".gobby/project.json").exists())
        .map(Path::to_path_buf))
}

/// Whether write paths may mutate the current project (`paths_may_touch_project`).
pub(crate) fn paths_may_touch_project<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    paths: &[String],
    cwd: Option<&Path>,
    project_root: Option<&Path>,
) -> Read<bool> {
    if paths.is_empty() {
        return Ok(true);
    }
    any_managed(reads, paths, cwd, project_root)
}

/// Whether navigation may inspect an indexed checkout of this repository.
///
/// The active checkout and Git-linked checkouts sharing its common directory count as
/// repository navigation. Session scratchpads stay external even when a CLI
/// temporarily registers one as a Git worktree.
pub(crate) fn code_navigation_may_touch_project<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    paths: &[String],
    cwd: Option<&Path>,
    project_root: Option<&Path>,
) -> Read<bool> {
    if paths.is_empty() {
        return match cwd {
            None => Ok(true),
            Some(cwd) => is_project_managed_path(reads, cwd, project_root),
        };
    }
    any_managed(reads, paths, cwd, project_root)
}

fn any_managed<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    paths: &[String],
    cwd: Option<&Path>,
    project_root: Option<&Path>,
) -> Read<bool> {
    for raw in paths {
        let Some(path) = reads.resolve_tool_path(raw, cwd)? else {
            return Ok(true);
        };
        if is_project_managed_path(reads, &path, project_root)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Classify one canonical path against the active project and its worktrees.
pub(crate) fn is_project_managed_path<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    path: &Path,
    project_root: Option<&Path>,
) -> Read<bool> {
    if reads.node_origin() {
        let path = path.to_string_lossy().into_owned();
        let facts = reads.path_facts(None, &[path], None)?;
        return Ok(facts
            .files
            .first()
            .is_none_or(|fact| fact.kind != PathKind::Outside));
    }
    if project_root.is_some_and(|root| path.starts_with(root)) {
        return Ok(true);
    }
    if is_temp_agent_scratchpad_path(reads, path) {
        return Ok(false);
    }
    if let Some(root) = project_root
        && shares_git_repository(reads, path, root)?
    {
        return Ok(true);
    }
    if is_known_external_path(reads, path) {
        return Ok(false);
    }
    Ok(project_root.is_none())
}

/// Whether two checkout paths resolve to the same Git common directory.
pub(crate) fn shares_git_repository<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    path: &Path,
    project_root: &Path,
) -> Read<bool> {
    let candidate = reads.git_common_dir(path)?;
    let project = reads.git_common_dir(project_root)?;
    Ok(candidate.is_some() && candidate == project)
}

/// `_resolve_base_dir`: a node's paths stay on the node, so only a hub path expands `~`
/// and resolves links. A hub-local link that loops or cannot be read refuses.
fn resolve_base_dir<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    path: Option<&Value>,
    base: Option<&Path>,
) -> Read<Option<PathBuf>> {
    let Some(path) = path
        .and_then(Value::as_str)
        .filter(|path| !py_strip(path).is_empty())
    else {
        return Ok(None);
    };
    if !reads.node_origin() {
        return reads.resolve_tool_path(path, base);
    }
    let value = PathBuf::from(path);
    Ok(if value.is_absolute() {
        Some(value)
    } else {
        base.map(|base| base.join(value))
    })
}

fn is_known_external_path<B: NodeCheckoutBackend>(
    reads: &CheckoutReads<'_, B>,
    path: &Path,
) -> bool {
    // A home that refuses its probe names no external root, so the path stays in scope.
    let gobby_home = gobby_core::gobby_home()
        .ok()
        .and_then(|home| reads.checkout_probe(&home.to_string_lossy()).ok());
    let agent_home = std::env::home_dir().is_some_and(|home| {
        let Ok(home) = reads.checkout_probe(&home.to_string_lossy()) else {
            return false;
        };
        AGENT_STATE_HOME_DIRS
            .iter()
            .any(|name| path.starts_with(home.join(name)))
    });
    gobby_home.is_some_and(|home| path.starts_with(home)) || agent_home || is_temp_path(reads, path)
}

fn is_temp_path<B: NodeCheckoutBackend>(reads: &CheckoutReads<'_, B>, path: &Path) -> bool {
    let temp = std::env::temp_dir();
    std::iter::once(temp.to_string_lossy().into_owned())
        .chain(EXTRA_TEMP_ROOTS.map(str::to_owned))
        .filter_map(|root| reads.checkout_probe(&root).ok())
        .any(|root| path.starts_with(root))
}

fn is_temp_agent_scratchpad_path<B: NodeCheckoutBackend>(
    reads: &CheckoutReads<'_, B>,
    path: &Path,
) -> bool {
    is_temp_path(reads, path)
        && path.components().any(|part| {
            let Component::Normal(part) = part else {
                return false;
            };
            let marker = part.to_string_lossy().to_lowercase();
            SCRATCHPAD_MARKERS.contains(&marker.as_str())
                || SCRATCHPAD_PREFIXES
                    .iter()
                    .any(|prefix| marker.starts_with(prefix))
        })
}
