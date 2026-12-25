//! The seat workspace write boundary (`condition_helpers_paths.py:96-288`).

use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use super::{
    Fault, PathHost, WORKSPACE_DIR, WORKSPACE_EPIC_DIR, agent_workspace_write_dirs, casefold,
    current_project_root, current_tool_cwd, dict_field, field, nonempty, py_suffix,
    resolved_write_paths, sequence, variable,
};
use crate::condition::HelperError;
use crate::condition::helpers::read_path_patterns::{py_join_parts, py_parts};
use crate::condition::value::Value;
use crate::normalize::metadata::path_is_unresolved;
use crate::seams::{CheckoutReadError, CheckoutReads, NodeCheckoutBackend};

/// `WORKSPACE_WRITE_TOOLS`.
const WRITE_TOOLS: [&str; 4] = ["Write", "Edit", "MultiEdit", "NotebookEdit"];

/// A word that runs Git, or hands text to another shell parse (`eval`, `bash`, `sh`, `zsh`,
/// `dash`, `ksh`), with Python's `(?<![\w.-])` and `(?![\w.-])` boundaries.
static COMMIT_PARSE_WORD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|[^\w.-])(?:git|eval|bash|sh|zsh|dash|ksh)(?:$|[^\w.-])")
        .expect("commit parse word pattern compiles")
});

/// The device and inode identity behind `Path.samefile` on the hub.
pub trait FileIdentities {
    /// `os.stat(path)`'s `(st_dev, st_ino)`; `None` where Python's `stat` raises.
    fn identity(&mut self, path: &Path) -> Option<(u64, u64)>;
}

/// The hub's own filesystem.
#[derive(Clone, Copy, Debug, Default)]
pub struct LocalIdentities;

impl FileIdentities for LocalIdentities {
    #[cfg(unix)]
    fn identity(&mut self, path: &Path) -> Option<(u64, u64)> {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(path)
            .ok()
            .map(|metadata| (metadata.dev(), metadata.ino()))
    }

    #[cfg(not(unix))]
    fn identity(&mut self, _path: &Path) -> Option<(u64, u64)> {
        None
    }
}

/// Whether the Bash command may hold a Git commit that `parse_git_commit_invocations`
/// reports. The parser itself is not ported yet, so this over-approximates every
/// non-empty parse: once quotes, backslashes and line continuations are removed, a parse
/// needs a Git word, a substitution, or a nested shell text.
fn may_commit(command: &str) -> bool {
    if command.contains(['$', '`']) {
        return true;
    }
    let words: String = command
        .replace("\\\n", "")
        .chars()
        .filter(|character| !matches!(character, '\\' | '\'' | '"'))
        .collect();
    COMMIT_PARSE_WORD.is_match(&words)
}

struct Scope<'h, 'r, 'b, B: NodeCheckoutBackend> {
    reads: &'h mut CheckoutReads<'r, B>,
    identities: &'h mut dyn FileIdentities,
    root: PathBuf,
    allowed: Vec<PathBuf>,
    task_worktree: Option<&'b Path>,
}

fn parts(path: &Path) -> Vec<Component<'_>> {
    path.components().collect()
}

fn folded(component: &Component<'_>) -> String {
    casefold(&component.as_os_str().to_string_lossy())
}

/// `workspace_contains`: containment, or `None` for a case-only alias that the delivery
/// cannot verify. A node delivery has no hub inode to compare (coordinator 3c76c247).
pub(super) fn workspace_contains<B: NodeCheckoutBackend>(
    reads: &CheckoutReads<'_, B>,
    identities: &mut dyn FileIdentities,
    path: &Path,
    directory: &Path,
) -> Option<bool> {
    let path_parts = parts(path);
    let directory_parts = parts(directory);
    let prefix = &path_parts[..directory_parts.len().min(path_parts.len())];
    if prefix == directory_parts.as_slice() {
        return Some(true);
    }
    if prefix.len() != directory_parts.len()
        || prefix
            .iter()
            .map(folded)
            .ne(directory_parts.iter().map(folded))
    {
        return Some(false);
    }
    if reads.node_origin() {
        return None;
    }
    let prefix: PathBuf = prefix.iter().collect();
    let prefix = identities.identity(&prefix)?;
    let directory = identities.identity(directory)?;
    Some(prefix == directory)
}

impl<B: NodeCheckoutBackend> Scope<'_, '_, '_, B> {
    fn contains(&mut self, path: &Path, directory: &Path) -> Option<bool> {
        workspace_contains(self.reads, self.identities, path, directory)
    }

    /// `checkout_root(path)`, where an unavailable read answers `None` for the caller to
    /// refuse.
    fn checkout(&mut self, path: &Path) -> Result<Option<Option<PathBuf>>, Fault> {
        match self.reads.checkout_root(path) {
            Ok(checkout) => Ok(Some(checkout)),
            Err(CheckoutReadError::Unavailable(_)) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Whether `checkout`, a repository holding a write under `directory`, owns it: nested
    /// inside the directory, or the assigned task checkout itself.
    fn owns(&mut self, checkout: &Path, directory: &Path) -> bool {
        (parts(checkout).len() > parts(directory).len() || Some(checkout) == self.task_worktree)
            && self.contains(checkout, directory) == Some(true)
    }

    /// `_workspace_write_refused`.
    fn write_refused(&mut self, path: &Path) -> Result<bool, Fault> {
        let root = self.root.clone();
        match self.contains(path, &root) {
            Some(true) => {}
            within => return Ok(within.is_none()),
        }
        for directory in self.allowed.clone() {
            if self.contains(path, &directory) != Some(true) {
                continue;
            }
            let rest: Vec<String> = parts(path)
                .iter()
                .skip(parts(&directory).len())
                .map(folded)
                .collect();
            if rest.iter().any(|part| part == ".git") {
                return Ok(true);
            }
            let Some(index) = rest.iter().position(|part| part == ".gobby") else {
                return Ok(false);
            };
            let suffix = path
                .file_name()
                .map(|name| casefold(py_suffix(&name.to_string_lossy())))
                .unwrap_or_default();
            if rest.iter().filter(|part| *part == ".gobby").count() == 1
                && rest.get(index + 1).map(String::as_str) == Some("plans")
                && rest.len() > index + 2
                && suffix == ".md"
            {
                return Ok(false);
            }
            let Some(checkout) = self.checkout(path)? else {
                return Ok(true);
            };
            return Ok(!checkout.is_some_and(|checkout| self.owns(&checkout, &directory)));
        }
        Ok(true)
    }

    /// `_tree_workspace_write_refused` over the raw destinations and their recorded cwds.
    fn tree_refused(
        &mut self,
        raws: &[Value],
        cwds: Option<&Value>,
        base: Option<&Path>,
    ) -> Result<bool, Fault> {
        let base_text = base.map(|base| base.to_string_lossy().into_owned());
        let mut candidates = Vec::new();
        for raw in raws {
            let raw = text(raw)?;
            if !path_is_unresolved(raw, base_text.as_deref()) {
                candidates.extend(self.reads.resolve_tool_path(raw, base)?);
                continue;
            }
            let recorded = match cwds {
                None => None,
                Some(Value::Dict(cwds)) => dict_field(cwds, raw),
                Some(_) => return Err(Fault::Helper(HelperError::Exception)),
            };
            for cwd in sequence(recorded) {
                let cwd = text(cwd)?;
                if !path_is_unresolved(cwd, base_text.as_deref()) {
                    candidates.extend(self.reads.resolve_tool_path(cwd, base)?);
                }
            }
        }
        let root = self.root.clone();
        for path in candidates {
            match self.contains(&path, &root) {
                None => return Ok(true),
                Some(false) => continue,
                Some(true) => {}
            }
            let Some(checkout) = self.checkout(&path)? else {
                return Ok(true);
            };
            let Some(checkout) = checkout else {
                return Ok(true);
            };
            let mut owned = false;
            for directory in self.allowed.clone() {
                if self.contains(&path, &directory) == Some(true)
                    && self.owns(&checkout, &directory)
                {
                    owned = true;
                    break;
                }
            }
            if !owned {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

fn text(value: &Value) -> Result<&str, Fault> {
    match value {
        Value::Str(text) => Ok(text),
        _ => Err(Fault::Helper(HelperError::Exception)),
    }
}

/// `agent_workspace_write_violation`: whether the write leaves the seat's own and epic
/// folders and its assigned task checkout, or touches Git or Gobby metadata there. A Bash
/// command the unported commit parser could read answers `UnavailableReader`
/// (coordinator b908a1b7).
pub fn agent_workspace_write_violation<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    host: &PathHost,
    identities: &mut dyn FileIdentities,
    event_data: &Value,
    tool_input: &Value,
    variables: &Value,
    task_worktree: Option<&Path>,
) -> Result<bool, HelperError> {
    let tool_name = field(event_data, "tool_name");
    let is_bash = matches!(tool_name, Some(Value::Str(name)) if &**name == "Bash");
    if is_bash
        && let Some(Value::Str(command)) = field(tool_input, "command")
        && may_commit(command)
    {
        return Err(HelperError::UnavailableReader);
    }
    violation(
        reads,
        host,
        identities,
        event_data,
        tool_input,
        variables,
        task_worktree,
    )
    .map_err(HelperError::from)
}

fn violation<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    host: &PathHost,
    identities: &mut dyn FileIdentities,
    event_data: &Value,
    tool_input: &Value,
    variables: &Value,
    task_worktree: Option<&Path>,
) -> Result<bool, Fault> {
    let tool_name = field(event_data, "tool_name");
    let is_write = matches!(tool_name, Some(Value::Str(name)) if WRITE_TOOLS.contains(&&**name))
        || matches!(
            field(event_data, "canonical_tool_kind"),
            Some(Value::Str(kind)) if &**kind == "write"
        );
    let unresolved = sequence(field(event_data, "canonical_unresolved_execution_paths"));
    if !is_write && unresolved.is_empty() {
        return Ok(false);
    }
    let Some(configured) =
        checked_workspaces_root(reads, host, variables).map_err(Fault::Helper)?
    else {
        return Ok(true);
    };
    let Some(root) = reads.resolve_tool_path(&configured, None)? else {
        return Ok(reads.node_origin());
    };
    let base = match current_tool_cwd(reads, event_data)? {
        Some(cwd) => Some(cwd),
        None => current_project_root(reads, event_data)?,
    };
    let paths = if is_write {
        resolved_write_paths(reads, event_data, tool_input)?
    } else {
        Vec::new()
    };
    let mut allowed = Vec::new();
    for raw in agent_workspace_write_dirs(variables).map_err(Fault::Helper)? {
        allowed.extend(reads.resolve_tool_path(&raw, base.as_deref())?);
    }
    allowed.extend(task_worktree.map(Path::to_path_buf));
    let mut scope = Scope {
        reads,
        identities,
        root,
        allowed,
        task_worktree,
    };
    let base_text = base
        .as_ref()
        .map(|base| base.to_string_lossy().into_owned());
    for raw in unresolved {
        let raw = text(raw)?;
        if path_is_unresolved(raw, base_text.as_deref()) {
            continue;
        }
        let Some(path) = scope.reads.resolve_tool_path(raw, base.as_deref())? else {
            continue;
        };
        let root = scope.root.clone();
        if scope.contains(&path, &root) != Some(true) {
            continue;
        }
        let single = [Value::Str(path.to_string_lossy().into())];
        if scope.write_refused(&path)? || scope.tree_refused(&single, None, base.as_deref())? {
            return Ok(true);
        }
    }
    for path in &paths {
        if scope.write_refused(path)? {
            return Ok(true);
        }
    }
    scope.tree_refused(
        sequence(field(event_data, "canonical_tree_write_paths")),
        field(event_data, "canonical_tree_write_cwds"),
        base.as_deref(),
    )
}

/// The workspaces root a workspace check judges against, before it is resolved. A hub
/// delivery keeps `host.workspaces_root`. A node delivery takes the root its bound folder
/// sits under, `<root>/<name>/<definition>/<live>` or `<root>/<name>/epics/epic-<seq>`, and
/// otherwise keeps `host.workspaces_root`. `None` is a stored folder in a dialect the node
/// path checks cannot judge, which each caller refuses before any checkout read. Only the
/// daemon binding writes the folder variables, so the derived root is trusted (security W1).
pub(super) fn checked_workspaces_root<B: NodeCheckoutBackend>(
    reads: &CheckoutReads<'_, B>,
    host: &PathHost,
    variables: &Value,
) -> Result<Option<String>, HelperError> {
    let configured = host
        .workspaces_root
        .as_deref()
        .ok_or(HelperError::Seam)?
        .to_string_lossy()
        .into_owned();
    if !reads.node_origin() {
        return Ok(Some(configured));
    }
    let own = nonempty(variable(variables, WORKSPACE_DIR)?);
    let epic = nonempty(variable(variables, WORKSPACE_EPIC_DIR)?);
    if [own, epic].into_iter().flatten().any(unsupported_dialect) {
        return Ok(None);
    }
    Ok(Some(
        own.or(epic).and_then(derived_root).unwrap_or(configured),
    ))
}

/// A drive (`C:`), backslash or network (`//`) spelling, which no POSIX node path takes.
fn unsupported_dialect(folder: &str) -> bool {
    let bytes = folder.as_bytes();
    matches!(bytes, [drive, b':', ..] if drive.is_ascii_alphabetic())
        || folder.contains('\\')
        || folder.starts_with("//")
}

/// The bound folder's third ancestor, when the folder is absolute with no `.` or `..` part
/// and that ancestor is named `agents_workspaces`.
fn derived_root(folder: &str) -> Option<String> {
    if !folder.starts_with('/') || folder.split('/').any(|part| part == "." || part == "..") {
        return None;
    }
    let parts = py_parts(folder);
    let root = &parts[..parts.len().checked_sub(3)?];
    (root.len() > 1 && root.last().is_some_and(|name| name == "agents_workspaces"))
        .then(|| py_join_parts(root))
}

#[cfg(test)]
#[path = "workspace/tests.rs"]
mod tests;
