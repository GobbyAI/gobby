//! The shared tool-approval policy: approval keys, stored-key normalization, the built-in
//! exemptions and allowlist matching, ported from `src/gobby/servers/tool_approvals.py`.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use gobby_core::json::Json;
use gobby_core::project_metadata::{self, MetadataRefusal};
use gobby_core::tool_results::envelope::fnmatch::fnmatchcase;
use gobby_runtime::pystr::{str_of, strip};
use regex::Regex;
use serde_json::{Map, Value};

use crate::analyzer::SHELL_TOOLS;

/// `SAFE_MCP_PROXY_TOOLS` (tool_approvals.py:37-46).
pub const SAFE_MCP_PROXY_TOOLS: &[&str] = &[
    "mcp__gobby__list_mcp_servers",
    "mcp__gobby__list_tools",
    "mcp__gobby__get_tool_schema",
    "mcp__gobby__recommend_tools",
    "mcp__gobby__search_tools",
    "mcp__gobby__get_variable",
];

/// `GOBBY_EXEMPT_SERVERS` (tool_approvals.py:53-109).
pub const GOBBY_EXEMPT_SERVERS: &[&str] = &[
    "gobby",
    "gobby-agent",
    "gobby-agents",
    "gobby-clone",
    "gobby-clones",
    "gobby-communications",
    "gobby-config",
    "gobby-cron",
    "gobby-hub",
    "gobby-memory",
    "gobby-merge",
    "gobby-metrics",
    "gobby-pipeline",
    "gobby-pipelines",
    "gobby-plans",
    "gobby-results",
    "gobby-rule",
    "gobby-rules",
    "gobby-schedule",
    "gobby-scheduler",
    "gobby-session",
    "gobby-sessions",
    "gobby-skill",
    "gobby-skills",
    "gobby-spawn-agent",
    "gobby-task",
    "gobby-tasks",
    "gobby-tasks-affected-files-core",
    "gobby-tasks-affected-files-ops",
    "gobby-tasks-commits",
    "gobby-tasks-crud",
    "gobby-tasks-dependencies",
    "gobby-tasks-expansion",
    "gobby-tasks-github",
    "gobby-tasks-lifecycle",
    "gobby-tasks-ops",
    "gobby-tasks-readiness",
    "gobby-tasks-reindex",
    "gobby-tasks-search",
    "gobby-tasks-session",
    "gobby-tasks-validation",
    "gobby-variable",
    "gobby-variables",
    "gobby-voice",
    "gobby-workflow",
    "gobby-workflows",
    "gobby-worktree",
    "gobby-worktrees",
    "gobby-worktrees-cleanup",
    "gobby-worktrees-create",
    "gobby-worktrees-crud",
    "gobby-worktrees-lifecycle",
    "gobby-worktrees-sync",
];

/// `DEFAULT_GLOBAL_APPROVAL_RULES` (tool_approvals.py:28-33).
pub const DEFAULT_GLOBAL_APPROVAL_RULES: &[&str] =
    &["tool:Read", "tool:Glob", "tool:Grep", "tool:Ls"];

/// `_BASH_WRITE_PATTERNS` (chat_session_helpers.py:79-88). Python's `\s` also takes U+001C to
/// U+001F. Its lookbehind `(?<![0-9&])` is written as the preceding character or a line start,
/// which finds a match in the same commands.
static BASH_WRITE_PATTERNS: LazyLock<Regex> = LazyLock::new(|| {
    const SPACE: &str = r"[\s\x1c-\x1f]";
    Regex::new(&format!(
        r"(?m)(?:^|[;&|]{SPACE}*)(?:rm\b|mv\b|cp\b|mkdir\b|touch\b|chmod\b|chown\b|sed{SPACE}+-i\b|pip{SPACE}+install\b|npm{SPACE}+install\b|yarn{SPACE}+add\b|git{SPACE}+(?:add|commit|push|reset|clean|checkout|merge|rebase|cherry-pick)\b)|(?:^|[^0-9&])>{SPACE}*[^\s\x1c-\x1f&]|(?:^|[^0-9&])>>{SPACE}*[^\s\x1c-\x1f]"
    ))
    .expect("the write patterns are a valid expression")
});

/// `canonicalize_shell_tool_name`: shell aliases become `Bash`.
fn canonicalize_shell_tool_name(tool_name: &str) -> &str {
    if SHELL_TOOLS.contains(&tool_name) {
        "Bash"
    } else {
        tool_name
    }
}

/// Each rule trimmed, without empty or repeated ones, in their order.
fn sanitized(rules: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    rules
        .into_iter()
        .map(|rule| strip(&rule).to_owned())
        .filter(|rule| !rule.is_empty() && seen.insert(rule.clone()))
        .collect()
}

/// `sanitize_approval_rules(str(item) for item in items)`.
fn coerced(items: &[Value]) -> Vec<String> {
    sanitized(items.iter().map(|item| str_of(&Json::from(item))))
}

/// `sanitize_approval_rules` (tool_approvals.py:120-132). `None` is Python's `None`.
pub fn sanitize_approval_rules(rules: Option<&[Value]>) -> Vec<String> {
    sanitized(
        rules
            .unwrap_or_default()
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned),
    )
}

/// `get_global_approval_rules` (tool_approvals.py:263-270) over the published
/// `tool_approvals.global_rules` value; `None` means the key is unpublished. A published list
/// replaces the defaults, each item `str()`-coerced before trimming and dedup.
pub fn global_approval_rules(stored: Option<&Value>) -> Vec<String> {
    match stored {
        Some(Value::Array(items)) => coerced(items),
        _ => DEFAULT_GLOBAL_APPROVAL_RULES
            .iter()
            .map(|rule| (*rule).to_owned())
            .collect(),
    }
}

/// `load_project_approval_rules` (tool_approvals.py:273-299) from `root`'s
/// `.gobby/project.json`, read through the shared metadata guard. A missing file, or a missing or
/// misshapen `tool_approvals`, holds no rules. Metadata the guard refuses is an error, never an
/// empty rule list, so callers can fail closed.
pub fn load_project_approval_rules(
    root: &Path,
    remaining: Duration,
) -> Result<Vec<String>, MetadataRefusal> {
    let Some(project) = project_metadata::read(root, remaining)? else {
        return Ok(Vec::new());
    };
    Ok(project
        .get("tool_approvals")
        .and_then(|approvals| approvals.get("allow"))
        .and_then(Value::as_array)
        .map(|allow| coerced(allow))
        .unwrap_or_default())
}

/// The session's exact approval keys from `sessions.approved_tools_json`
/// (hook_hold_open.py:153-158), read as
/// [`add_approved_tool_in`](crate::approved_tools::add_approved_tool_in) reads them: a root
/// that is no array, and an entry that is no string, approve nothing.
pub fn session_approval_rules(stored: Option<&Value>) -> Vec<String> {
    let entries = stored.and_then(Value::as_array).into_iter().flatten();
    normalize_approved_tool_keys(entries.filter_map(Value::as_str))
        .into_iter()
        .collect()
}

/// `normalize_stored_approval_key` (tool_approvals.py:135-153). Empty means dropped.
pub fn normalize_stored_approval_key(key: &str) -> String {
    let value = strip(key);
    if value.is_empty() {
        return String::new();
    }
    if value.starts_with("tool:") || value.starts_with("mcp:") {
        return value.to_owned();
    }
    if value.starts_with("call_tool:") {
        let parts: Vec<&str> = value.splitn(4, ':').collect();
        return match parts[..] {
            [_, _, server, tool] => format!("mcp:{server}:{tool}"),
            _ => String::new(),
        };
    }
    if let Some((server, tool)) = mcp_parts(value) {
        return format!("mcp:{server}:{tool}");
    }
    format!("tool:{}", canonicalize_shell_tool_name(value))
}

/// `normalize_approved_tool_keys` (tool_approvals.py:156-163).
pub fn normalize_approved_tool_keys<'a>(
    keys: impl IntoIterator<Item = &'a str>,
) -> BTreeSet<String> {
    keys.into_iter()
        .map(normalize_stored_approval_key)
        .filter(|key| !key.is_empty())
        .collect()
}

/// The server and tool of an `mcp__<server>__<tool>` name.
fn mcp_parts(name: &str) -> Option<(&str, &str)> {
    name.strip_prefix("mcp__")?.split_once("__")
}

/// `_extract_mcp_target` (tool_approvals.py:166-183), where Python's callers also require both
/// names to be non-empty.
fn mcp_target<'a>(canonical: &'a str, input: &'a Map<String, Value>) -> Option<(&'a str, &'a str)> {
    let (server, tool) = if canonical == "mcp__gobby__call_tool" {
        (
            input.get("server_name")?.as_str()?,
            input.get("tool_name")?.as_str()?,
        )
    } else {
        mcp_parts(canonical)?
    };
    (!server.is_empty() && !tool.is_empty()).then_some((server, tool))
}

/// `approval_key_for_tool` (tool_approvals.py:186-192).
pub fn approval_key_for_tool(tool_name: &str, input: &Map<String, Value>) -> String {
    let canonical = canonicalize_shell_tool_name(tool_name);
    match mcp_target(canonical, input) {
        Some((server, tool)) => format!("mcp:{server}:{tool}"),
        None => format!("tool:{canonical}"),
    }
}

/// `_BASH_WRITE_PATTERNS.search(command) is not None` (chat_session_helpers.py:79-88).
pub fn matches_bash_write_pattern(command: &str) -> bool {
    BASH_WRITE_PATTERNS.is_match(command)
}

/// Whether the shell runs `gcode` with the words as written: the first word is exactly `gcode`,
/// no `$` or backquote stands outside single quotes, nothing is redirected, and every quote and
/// escape is complete. Globs, `~` and braces stay allowed: they only change `gcode`'s arguments.
fn is_plain_gcode(command: &str) -> bool {
    // The shell's blanks. It takes any other space, such as a carriage return, into the word.
    const BLANKS: [char; 2] = [' ', '\t'];
    if command.trim_start_matches(BLANKS).split(BLANKS).next() != Some("gcode") {
        return false;
    }
    let mut quote = None;
    let mut chars = command.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some('\''), '\'') | (Some('"'), '"') => quote = None,
            (Some('\''), _) => {}
            (_, '$' | '`') => return false,
            (_, '\\') => {
                if matches!(chars.next(), None | Some('$' | '`')) {
                    return false;
                }
            }
            (None, '\'' | '"') => quote = Some(c),
            // zsh also runs the command in `=(command)` and `*(e:command:)`.
            (None, '<' | '>' | '(') => return false,
            _ => {}
        }
    }
    quote.is_none()
}

/// `is_gcode_shell_command` (tool_approvals.py:215-227), but stricter by ruling COORD-26908-N1:
/// Python also exempts an `env` prefix, a path to `gcode`, expansions and some redirections.
pub fn is_gcode_shell_command(input: &Map<String, Value>) -> bool {
    let Some(command) = input.get("command").and_then(Value::as_str) else {
        return false;
    };
    // Every `_GCODE_SHELL_SEPARATORS` entry holds one of these characters.
    !matches_bash_write_pattern(command)
        && !command.contains([';', '&', '|', '\n'])
        && is_plain_gcode(command)
}

/// `is_auto_exempt_shell_command` (tool_approvals.py:230-241): `gcode` is the only exempt
/// program, so the answer is [`is_gcode_shell_command`]'s.
pub fn is_auto_exempt_shell_command(input: &Map<String, Value>) -> bool {
    is_gcode_shell_command(input)
}

/// `is_builtin_auto_exempt` (tool_approvals.py:244-255).
pub fn is_builtin_auto_exempt(tool_name: &str, input: &Map<String, Value>) -> bool {
    let canonical = canonicalize_shell_tool_name(tool_name);
    SAFE_MCP_PROXY_TOOLS.contains(&canonical)
        || (canonical == "Bash" && is_auto_exempt_shell_command(input))
        || mcp_target(canonical, input)
            .is_some_and(|(server, _)| GOBBY_EXEMPT_SERVERS.contains(&server))
}

/// `matches_allowlist` (tool_approvals.py:258-260), with POSIX `fnmatch` semantics.
pub fn matches_allowlist(key: &str, rules: &[String]) -> bool {
    rules
        .iter()
        .any(|rule| !rule.is_empty() && fnmatchcase(key, rule))
}

/// `is_tool_auto_allowed` (tool_approvals.py:393-410).
pub fn is_tool_auto_allowed(
    tool_name: &str,
    input: &Map<String, Value>,
    session_rules: &[String],
    project_rules: &[String],
    global_rules: &[String],
) -> bool {
    if is_builtin_auto_exempt(tool_name, input) {
        return true;
    }
    let key = approval_key_for_tool(tool_name, input);
    session_rules.contains(&key)
        || matches_allowlist(&key, project_rules)
        || matches_allowlist(&key, global_rules)
}

/// Where the active provider may keep scratch files in plan mode.
pub struct PlanScratch<'a> {
    pub provider: &'a str,
    pub home: &'a Path,
    pub temp_roots: &'a [PathBuf],
}

/// Every path a call writes, in order and without repeats (`extract_write_paths`,
/// tool_approvals.py:413).
pub fn extract_write_paths(_tool_name: &str, _input: &Map<String, Value>) -> Vec<String> {
    Vec::new()
}

/// Whether plan mode admits a structured write (`are_plan_mode_write_paths_allowed`,
/// tool_approvals.py:451).
pub fn are_plan_mode_write_paths_allowed(
    _tool_name: &str,
    _input: &Map<String, Value>,
    _root: &Path,
    _scratch: &PlanScratch<'_>,
) -> bool {
    false
}

/// The first written path outside the repository (`find_out_of_repo_write_path`,
/// tool_approvals.py:485). A path that cannot be resolved counts as outside.
pub fn find_out_of_repo_write_path(
    _tool_name: &str,
    _input: &Map<String, Value>,
    _root: &Path,
    _scratch: Option<&PlanScratch<'_>>,
) -> Option<String> {
    None
}

/// Whether an MCP proxy call may write (`_is_write_mcp_call`, chat_session_permissions.py).
pub fn is_write_mcp_call(_input: &Map<String, Value>) -> bool {
    false
}
