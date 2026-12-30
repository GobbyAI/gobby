//! A task's declared targets: the `Target:`/`Targets:` inventory of its description and its
//! affected files (`collect_declared_task_targets`,
//! `src/gobby/mcp_proxy/tools/tasks/_task_scope.py:190-204`, over
//! `collect_description_target_inventory`, `src/gobby/plans/semantic_lint.py:300-416`), and
//! their check against the session's checkout (`find_targets_not_found` and
//! `targets_not_found_for_request`, `_task_scope.py:207-247`).

use std::collections::BTreeSet;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use gobby_core::postgres_pool::{Transaction, TransactionError};
use regex::Regex;
use serde_json::{Value, json};
use tokio_postgres::Error;
use uuid::Uuid;

use crate::git::{lexical_normal, registered_overlay_in, require_root_in};

/// `_TARGET_LINE_RE`.
static TARGET_LINE: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)^\s*Targets?\s*:\s*(.*)$"));
/// `_UNCHANGED_LINE_RE`, case-sensitive as in Python.
static UNCHANGED_LINE: LazyLock<Regex> = LazyLock::new(|| pattern(r"^\s*Consumers unchanged:\s*"));
/// `_ACCEPTANCE_RE`.
static BOLD_ACCEPTANCE: LazyLock<Regex> = LazyLock::new(|| pattern(r"^\s*\*\*Acceptance:\*\*\s*$"));
/// The plain `Acceptance:` stop of `_iter_inventory_lines`.
static ACCEPTANCE: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)^\s*Acceptance\s*:"));
/// `_BULLET_RE`.
static BULLET: LazyLock<Regex> = LazyLock::new(|| pattern(r"^\s*(?:[-*+]|\d+[.)])\s+"));
/// `_BACKTICK_RE`.
static BACKTICK: LazyLock<Regex> = LazyLock::new(|| pattern(r"`([^`\n]+)`"));
/// The `:N` or `:N-M` line suffix `normalize_target_path` drops.
static LINE_SUFFIX: LazyLock<Regex> = LazyLock::new(|| pattern(r":\d+(?:-\d+)?$"));

/// `_PRIMARY_TOKEN_SEPARATOR`: an entry's explanation follows it.
const EXPLANATION: &str = " \u{2014} ";

/// `_KNOWN_FILE_SUFFIXES`: a bare suffix such as `.py` names no file.
const KNOWN_SUFFIXES: &[&str] = &[
    ".cjs", ".css", ".go", ".html", ".java", ".js", ".json", ".jsonl", ".jsx", ".md", ".mjs",
    ".php", ".py", ".rb", ".rs", ".sh", ".sql", ".toml", ".ts", ".tsx", ".txt", ".yaml", ".yml",
];

fn pattern(source: &str) -> Regex {
    Regex::new(source).expect("the target grammar patterns are valid")
}

/// The normalized repository paths `description` and `affected_files` declare. A directory
/// keeps its trailing `/`.
#[must_use]
pub fn declared_targets(
    description: Option<&str>,
    affected_files: Option<&[String]>,
) -> BTreeSet<String> {
    let mut inventory = BTreeSet::new();
    for line in inventory_lines(description.unwrap_or_default()) {
        target_paths(line, &mut inventory);
    }
    inventory
        .iter()
        .map(String::as_str)
        .chain(
            affected_files
                .unwrap_or_default()
                .iter()
                .map(String::as_str),
        )
        .filter_map(scope_entry)
        .collect()
}

/// `find_targets_not_found`: the targets absent beneath `root`, in Python's sorted order. The
/// lookup follows symbolic links as `Path.exists` does (coordinator ruling 9577fb4c), and drops
/// a trailing `/` first, as `pathlib` does, while the answer keeps the declared spelling.
#[must_use]
pub fn missing(root: &Path, targets: &BTreeSet<String>) -> Vec<String> {
    targets
        .iter()
        .filter(|target| !root.join(target.trim_end_matches('/')).exists())
        .cloned()
        .collect()
}

/// Why the checkout for a target check cannot be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckoutRefusal {
    /// One of `CHECKOUT_RESOLUTION_ERRORS`, answered as `checkout_unresolved`
    /// (`tasks/_context.py:46-56`); the text is Python's message.
    Unresolved(String),
    /// `MachineOwnershipMismatchError`: the session runs on another machine.
    MachineMismatch {
        project: String,
        owner: String,
        current: String,
    },
}

impl CheckoutRefusal {
    /// Python's answer: the `checkout_unresolved` envelope, or the ownership error's `to_dict`.
    #[must_use]
    pub fn answer(&self) -> Value {
        match self {
            Self::Unresolved(error) => {
                json!({"success": false, "error": error, "error_type": "checkout_unresolved"})
            }
            Self::MachineMismatch {
                project,
                owner,
                current,
            } => json!({
                "success": false,
                "error": self.to_string(),
                "error_code": "machine_ownership_mismatch",
                "resource_kind": "project_checkout",
                "resource_id": project,
                "owner_machine_id": owner,
                "current_machine_id": current,
            }),
        }
    }
}

impl fmt::Display for CheckoutRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unresolved(error) => f.write_str(error),
            Self::MachineMismatch {
                project,
                owner,
                current,
            } => write!(
                f,
                "Project_checkout {project} belongs to machine {owner}, not current machine \
                 {current}"
            ),
        }
    }
}

/// An MCP update's declared targets, judged inside its transaction after the task's own checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetCheck {
    pub targets: BTreeSet<String>,
    /// This daemon's machine: a session must run on it, and a sessionless call is judged in its
    /// checkout.
    pub current_machine: Uuid,
}

/// `require_root` for a call (`tasks/_context.py:127-162`): the primary checkout of `project` on
/// the session's machine, which must be this one, or on this machine with no session.
pub(crate) async fn primary_root(
    tx: &Transaction<'_>,
    project: &str,
    session: Option<&str>,
    current_machine: Uuid,
) -> Result<Result<PathBuf, CheckoutRefusal>, TransactionError> {
    let current = current_machine.to_string();
    if let Some(session) = session {
        let owner: Option<String> = tx
            .query_opt(
                "SELECT machine_id::text FROM sessions WHERE id = $1::text::uuid",
                &[&session],
            )
            .await?
            .map(|row| row.try_get(0))
            .transpose()?;
        let Some(owner) = owner else {
            return Ok(Err(CheckoutRefusal::Unresolved(format!(
                "session {session} has no machine_id for project checkout"
            ))));
        };
        if owner != current {
            return Ok(Err(CheckoutRefusal::MachineMismatch {
                project: project.to_owned(),
                owner,
                current,
            }));
        }
    }
    Ok(match require_root_in(tx, project, &current).await? {
        Ok(root) => Ok(PathBuf::from(root)),
        Err(error) => Err(CheckoutRefusal::Unresolved(
            error.message(project, &current),
        )),
    })
}

/// The checkout a task's targets are judged in, read in `tx` (`targets_not_found_for_request`,
/// `_task_scope.py:221-245`). `session` is the task's claim holder, else the caller, else none.
/// The session's machine must be this one (`checkout_machine_id`, `tasks/_context.py:138-163`);
/// then its registered overlay when its workspace in this project is not the primary checkout,
/// else the primary checkout.
pub async fn checkout(
    tx: &Transaction<'_>,
    project: &str,
    session: Option<&str>,
    current_machine: Uuid,
) -> Result<Result<PathBuf, CheckoutRefusal>, TransactionError> {
    let current = current_machine.to_string();
    let (machine, workspace) = match session {
        None => (current, None),
        Some(session) => {
            let row = tx
                .query_opt(
                    "SELECT machine_id::text, project_id::text, workspace_path FROM sessions
                     WHERE id = $1::text::uuid",
                    &[&session],
                )
                .await?;
            let row = row
                .map(|row| {
                    let machine: Option<String> = row.try_get(0)?;
                    let own: Option<String> = row.try_get(1)?;
                    let workspace: Option<String> = row.try_get(2)?;
                    Ok::<_, Error>((machine, own, workspace))
                })
                .transpose()?;
            let Some((Some(machine), own, workspace)) = row else {
                return Ok(Err(CheckoutRefusal::Unresolved(format!(
                    "session {session} has no machine_id for project checkout"
                ))));
            };
            if machine != current {
                return Ok(Err(CheckoutRefusal::MachineMismatch {
                    project: project.to_owned(),
                    owner: machine,
                    current,
                }));
            }
            // The caller's overlay belongs to its own project (`_task_scope.py:230-236`).
            let workspace =
                workspace.filter(|path| !path.is_empty() && own.as_deref() == Some(project));
            (machine, workspace)
        }
    };
    let root = match require_root_in(tx, project, &machine).await? {
        Ok(root) => root,
        Err(error) => {
            return Ok(Err(CheckoutRefusal::Unresolved(
                error.message(project, &machine),
            )));
        }
    };
    let Some(workspace) = workspace.filter(|path| realpath(path) != realpath(&root)) else {
        return Ok(Ok(PathBuf::from(root)));
    };
    // `resolve_operation_root` with an overlay (`project_checkouts.py:399-427`).
    Ok(
        match registered_overlay_in(tx, &machine, project, &workspace).await? {
            Some(overlay) => Ok(PathBuf::from(overlay)),
            None => Err(CheckoutRefusal::Unresolved(format!(
                "overlay {workspace} is not a registered worktree or clone for machine {machine} \
                 project {project}"
            ))),
        },
    )
}

/// `os.path.realpath`, which keeps the normalized spelling of a path that does not resolve.
pub(crate) fn realpath(path: &str) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| lexical_normal(Path::new(path)))
}

/// `str.isspace`, which also counts the separators Unicode's whitespace does not.
fn is_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// `str.strip()`: trims [`is_space`] characters from both ends.
pub(crate) fn strip(text: &str) -> &str {
    text.trim_matches(is_space)
}

/// `str.splitlines`.
fn splitlines(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((index, c)) = chars.next() {
        if !matches!(
            c,
            '\n' | '\r' | '\u{b}' | '\u{c}' | '\u{1c}'
                ..='\u{1e}' | '\u{85}' | '\u{2028}' | '\u{2029}'
        ) {
            continue;
        }
        lines.push(&text[start..index]);
        start = index + c.len_utf8();
        if c == '\r' && chars.peek().is_some_and(|&(_, next)| next == '\n') {
            chars.next();
            start += 1;
        }
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

/// `_iter_inventory_lines` with the `Targets:` header: each header's inline rest, then its
/// continuation lines up to the first stop. A stop line is read again as a possible header.
fn inventory_lines(description: &str) -> Vec<&str> {
    let lines = splitlines(description);
    let mut found = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        let Some(header) = TARGET_LINE.captures(lines[index]) else {
            index += 1;
            continue;
        };
        let rest = strip(header.get(1).map_or("", |rest| rest.as_str()));
        if !rest.is_empty() {
            found.push(rest);
        }
        index += 1;
        while let Some(&candidate) = lines.get(index) {
            let stripped = strip(candidate);
            if stripped.is_empty()
                || TARGET_LINE.is_match(candidate)
                || UNCHANGED_LINE.is_match(candidate)
                || BOLD_ACCEPTANCE.is_match(candidate)
                || ACCEPTANCE.is_match(candidate)
                || stripped.starts_with('#')
                || stripped.starts_with("`kind:")
                || !(BULLET.is_match(candidate)
                    || candidate.contains('`')
                    || candidate.contains('/'))
            {
                break;
            }
            found.push(candidate);
            index += 1;
        }
    }
    found
}

/// `find_target_paths_in_text`: backticked spans and comma-separated entries before the
/// explanation separator.
fn target_paths(text: &str, into: &mut BTreeSet<String>) {
    let entry = text
        .split_once(EXPLANATION)
        .map_or(text, |(entry, _)| entry);
    let ticked = BACKTICK
        .captures_iter(entry)
        .filter_map(|span| span.get(1))
        .map(|span| span.as_str().to_owned());
    let parts = entry
        .split(',')
        .map(|part| BULLET.replace(part, "").into_owned());
    into.extend(
        ticked
            .chain(parts)
            .filter_map(|candidate| target_path(&candidate)),
    );
}

/// `PurePosixPath(...).parts` of a relative path: empty and `.` segments dropped.
fn posix_parts(path: &str) -> Vec<&str> {
    path.split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect()
}

fn posix(parts: &[&str]) -> String {
    if parts.is_empty() {
        ".".to_owned()
    } else {
        parts.join("/")
    }
}

/// `_suffix`: from the last `.`, lowercased.
fn suffix(name: &str) -> String {
    name.rfind('.')
        .map_or_else(String::new, |index| name[index..].to_lowercase())
}

/// `normalize_target_path`.
fn target_path(value: &str) -> Option<String> {
    let candidate = strip(value)
        .trim_matches(['`', '\'', '"'])
        .trim_end_matches(['.', ',', ';', ':', ')'])
        .replace('\\', "/");
    let candidate = LINE_SUFFIX.replace(&candidate, "");
    let candidate = candidate
        .split_once("::")
        .map_or(&*candidate, |(head, _)| head);
    if candidate.is_empty()
        || candidate.contains(':')
        || candidate.chars().any(is_space)
        || candidate.starts_with('/')
    {
        return None;
    }
    let parts = posix_parts(candidate);
    let name = parts.last().copied().unwrap_or_default();
    let name_suffix = suffix(name);
    if parts.contains(&"..")
        || name.is_empty()
        || (name == name_suffix && KNOWN_SUFFIXES.contains(&name_suffix.as_str()))
    {
        return None;
    }
    let path = posix(&parts);
    Some(if candidate.ends_with('/') {
        format!("{path}/")
    } else {
        path
    })
}

/// `_normalize_scope_entry` over `_normalize_repo_path`.
fn scope_entry(value: &str) -> Option<String> {
    let candidate = strip(value)
        .trim_matches(['`', '\'', '"'])
        .replace('\\', "/");
    let candidate = candidate
        .split_once("::")
        .map_or(candidate.as_str(), |(head, _)| head);
    let keep_slash = candidate.ends_with('/');
    let mut path = strip(candidate);
    while let Some(rest) = path.strip_prefix("./") {
        path = rest;
    }
    let path = path.trim_end_matches('/');
    if path.is_empty() || path.starts_with('/') {
        return None;
    }
    let parts = posix_parts(path);
    if parts.contains(&"..") {
        return None;
    }
    let path = posix(&parts);
    Some(if keep_slash { format!("{path}/") } else { path })
}
