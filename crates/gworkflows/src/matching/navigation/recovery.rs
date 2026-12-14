//! Path- and operation-scoped filesystem fallback for indexed navigation
//! (`code_navigation_recovery.py:96-152,155-624`).

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read as _};
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use gobby_core::git_child::GitExit;
use gobby_core::tool_outcomes::tool_outcome_from_data;
use regex::Regex;
use serde_json::{Map, Value, json};

use super::MAX_NARROW_SOURCE_LINES;
use crate::normalize::path_scope::{
    code_navigation_may_touch_project, current_project_root, current_tool_cwd,
    shares_git_repository,
};
use crate::normalize::pyre::{py_splitlines, py_strip};
use crate::normalize::segments::truthy;
use crate::seams::{CheckoutReadError, CheckoutReads, NodeCheckoutBackend, PathKind};

/// Gcode's fixed directory exclusions; committed `third_party/` trees count as vendored.
const INDEX_EXCLUDED_DIRS: [&str; 16] = [
    "node_modules",
    "__pycache__",
    ".git",
    ".venv",
    "venv",
    ".tox",
    ".mypy_cache",
    ".pytest_cache",
    ".ruff_cache",
    "target",
    "vendor",
    "third_party",
    ".next",
    ".nuxt",
    "coverage",
    ".cache",
];
const OUTPUT_TEXT_FIELDS: [&str; 6] = [
    "output",
    "stdout",
    "stderr",
    "output_for_prompt",
    "error",
    "message",
];
/// The bytes of a whole-file read that may be scanned to prove it short.
pub(crate) const LINE_COUNT_SCAN_LIMIT: usize = 262_144;
/// The bytes one local scan read takes.
pub(crate) const LOCAL_CHUNK_BYTES: usize = 65_536;
/// The bytes of `.gobby/gcode.json` a node read takes.
pub(crate) const INDEX_CONFIG_LIMIT: usize = 65_536;
/// How long one Git ignore probe may run.
pub(crate) const IGNORE_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

type Read<T> = Result<T, CheckoutReadError>;

/// Where one target's exclusion is decided.
enum IgnoreDecision {
    Decided(bool),
    /// Git must answer, from this checkout root.
    AskGit(PathBuf),
}

fn ignore_decision<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    path: &Path,
    root: Option<&Path>,
) -> IgnoreDecision {
    let mut root = root.map(Path::to_path_buf);
    if reads.node_origin() {
        let facts = reads.path_facts(None, &[path.to_string_lossy().into_owned()], None);
        // An unanswered lookup still lets Git decide from the project root.
        let Ok(facts) = facts else {
            return root.map_or(IgnoreDecision::Decided(false), IgnoreDecision::AskGit);
        };
        let Some(checkout_root) = facts.files.into_iter().next().and_then(|f| f.checkout_root)
        else {
            return IgnoreDecision::Decided(false);
        };
        root = Some(PathBuf::from(checkout_root));
    }
    let Some(mut root) = root else {
        return IgnoreDecision::Decided(false);
    };
    if !path.starts_with(&root) {
        if reads.node_origin() {
            return IgnoreDecision::Decided(false);
        }
        // Linked checkouts resolve their exclusions against their own root.
        match path
            .ancestors()
            .skip(1)
            .find(|parent| parent.join(".git").exists())
        {
            Some(parent) => root = parent.to_path_buf(),
            None => return IgnoreDecision::Decided(false),
        }
    }
    // A wildcard may include indexed siblings; require a literal target.
    if path.to_string_lossy().contains(['*', '?', '[', ']', '$']) {
        return IgnoreDecision::Decided(false);
    }
    let relative = pure(path.strip_prefix(&root).unwrap_or(path));
    let parts: Vec<_> = relative.components().collect();
    let excluded_dir = |part: &Component<'_>| {
        INDEX_EXCLUDED_DIRS.contains(&part.as_os_str().to_string_lossy().as_ref())
    };
    if parts
        .first()
        .is_some_and(|first| matches!(first.as_os_str().to_str(), Some("build" | "dist")))
        || parts.iter().any(excluded_dir)
    {
        return IgnoreDecision::Decided(true);
    }
    // Gcode rescues these paths even when Git ignores them. For a directory request, any
    // overlapping allowlist prefix retains enforcement.
    let mut prefixes = vec![
        PathBuf::from(".gobby/plans"),
        PathBuf::from(".github/workflows"),
    ];
    let config = index_config(reads, &root);
    if let Some(Value::Array(allowlist)) = config
        .as_ref()
        .and_then(|config| config.get("index"))
        .and_then(Value::as_object)
        .and_then(|index| index.get("hidden_allowlist"))
    {
        for pattern in allowlist.iter().filter_map(Value::as_str) {
            let literal = pattern.split(['*', '?', '[']).next().unwrap_or_default();
            let literal_path = pure(Path::new(literal));
            prefixes.push(if literal.ends_with('/') {
                literal_path
            } else {
                literal_path
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_default()
            });
        }
    }
    if prefixes
        .iter()
        .any(|prefix| relative.starts_with(prefix) || prefix.starts_with(&relative))
    {
        return IgnoreDecision::Decided(false);
    }
    IgnoreDecision::AskGit(root)
}

/// A pure path's components, as Python's `PurePath` keeps them (no `.` entries).
fn pure(path: &Path) -> PathBuf {
    path.components()
        .filter(|part| *part != Component::CurDir)
        .collect()
}

/// `.gobby/gcode.json` as a JSON object; anything unreadable, truncated or malformed is empty.
fn index_config<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    root: &Path,
) -> Option<Map<String, Value>> {
    let path = root.join(".gobby/gcode.json");
    let data = if reads.node_origin() {
        let facts = reads
            .path_facts(
                None,
                &[path.to_string_lossy().into_owned()],
                Some(INDEX_CONFIG_LIMIT),
            )
            .ok()?;
        let fact = facts.files.into_iter().next()?;
        if fact.kind != PathKind::File || fact.truncated {
            return None;
        }
        fact.data?
    } else {
        std::fs::read(&path).ok()?
    };
    match serde_json::from_slice(&data).ok()? {
        Value::Object(config) => Some(config),
        _ => None,
    }
}

/// Git's own exclusion matcher handles generated trees and negation rules.
fn git_ignored<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    root: &Path,
    paths: &[PathBuf],
) -> BTreeSet<PathBuf> {
    let mut stdin = Vec::new();
    for path in paths {
        stdin.extend_from_slice(path.as_os_str().as_encoded_bytes());
        stdin.push(0);
    }
    let args: Vec<OsString> = ["check-ignore", "--stdin", "-z"].map(OsString::from).into();
    let Ok(Ok(output)) = reads.run_git(root, &args, Some(&stdin), IGNORE_PROBE_TIMEOUT) else {
        return BTreeSet::new();
    };
    if output.status == GitExit::Code(128) && paths.len() > 1 {
        // One path Git cannot answer fails the whole batch; ask for each alone.
        return paths
            .iter()
            .flat_map(|path| git_ignored(reads, root, std::slice::from_ref(path)))
            .collect();
    }
    let echoed: BTreeSet<PathBuf> = output
        .stdout
        .split(|&byte| byte == 0)
        .filter(|entry| !entry.is_empty())
        .map(|entry| pure(Path::new(&String::from_utf8_lossy(entry).into_owned())))
        .collect();
    paths
        .iter()
        .filter(|path| echoed.contains(&pure(path)))
        .cloned()
        .collect()
}

/// A `symbol-at` operand's trailing `:line` or `:line:column`, before an optional
/// final newline as Python's `$` allows.
static SYMBOL_AT_POSITION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r":\d+(?::\d+)?(\n?)\z").expect("symbol-at position pattern"));

/// Whether a recovery fixed pattern accepts `subject`; `None` for another id.
#[cfg(feature = "test-support")]
pub(crate) fn fixed_regex(id: &str, subject: &str) -> Option<bool> {
    match id {
        "navigation_line_suffix" => Some(SYMBOL_AT_POSITION.is_match(subject)),
        // The glob metacharacters an allowlist pattern's literal prefix stops at.
        "navigation_glob" => Some(subject.contains(['*', '?', '['])),
        _ => None,
    }
}

/// `gcode_targets`: a gcode command's path operands, never a search query or an
/// option value.
pub(crate) fn gcode_targets(parts: &[String], command: &str) -> Vec<String> {
    const VALUE_OPTIONS: [&str; 14] = [
        "--project",
        "--format",
        "--limit",
        "--offset",
        "--token-budget",
        "--language",
        "--kind",
        "-m",
        "--max-count",
        "-g",
        "--glob",
        "-A",
        "-B",
        "-C",
    ];
    let subcommand = command.strip_prefix("gcode ").unwrap_or(command);
    let searches = matches!(
        subcommand,
        "grep" | "search" | "search-symbol" | "search-text" | "search-content"
    );
    if !searches && !matches!(subcommand, "outline" | "symbol-at" | "tree") {
        return Vec::new();
    }
    let mut start = 1;
    while let Some(part) = parts.get(start) {
        if matches!(part.as_str(), "--project" | "--format") {
            start += 2;
        } else if part.starts_with('-') {
            start += 1;
        } else {
            break;
        }
    }
    let mut operands: Vec<String> = Vec::new();
    let mut index = start + 1;
    while let Some(token) = parts.get(index) {
        if token == "--" {
            operands.extend(parts[index + 1..].iter().cloned());
            break;
        }
        if VALUE_OPTIONS.contains(&token.as_str()) {
            index += 2;
            continue;
        }
        if !token.starts_with('-') {
            operands.push(token.clone());
        }
        index += 1;
    }
    if searches {
        return match operands.get(1..) {
            Some(paths) if !paths.is_empty() => paths.to_vec(),
            _ => vec![".".to_owned()],
        };
    }
    if subcommand == "symbol-at" {
        return operands
            .iter()
            .map(|operand| SYMBOL_AT_POSITION.replace(operand, "${1}").into_owned())
            .collect();
    }
    if operands.is_empty() && subcommand == "tree" {
        return vec![".".to_owned()];
    }
    operands
}

/// The excluded paths, asking Git once per repository per call. Nothing carries across
/// calls, so a `.gitignore` edit applies to the next one.
pub(crate) fn ignored_targets<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    root: Option<&Path>,
    paths: &[PathBuf],
) -> BTreeSet<PathBuf> {
    let mut ignored = BTreeSet::new();
    let mut pending: Vec<(PathBuf, Vec<PathBuf>)> = Vec::new();
    for path in paths {
        match ignore_decision(reads, path, root) {
            IgnoreDecision::Decided(true) => {
                ignored.insert(path.clone());
            }
            IgnoreDecision::Decided(false) => {}
            IgnoreDecision::AskGit(git_root) => {
                match pending.iter_mut().find(|(known, _)| *known == git_root) {
                    Some((_, batch)) => batch.push(path.clone()),
                    None => pending.push((git_root, vec![path.clone()])),
                }
            }
        }
    }
    for (git_root, batch) in pending {
        ignored.extend(git_ignored(reads, &git_root, &batch));
    }
    ignored
}

/// The total line count when every operand is a readable, bounded file of narrow length.
pub(crate) fn verified_source_line_count<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    paths: &[Option<PathBuf>],
) -> Option<u64> {
    let paths: Vec<&PathBuf> = paths.iter().map(Option::as_ref).collect::<Option<_>>()?;
    let mut total = 0u64;
    if reads.node_origin() {
        let names: Vec<String> = paths
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect();
        let facts = reads
            .path_facts(None, &names, Some(LINE_COUNT_SCAN_LIMIT + 1))
            .ok()?;
        for fact in facts.files {
            let data = fact
                .data
                .filter(|data| data.len() <= LINE_COUNT_SCAN_LIMIT)?;
            if fact.kind != PathKind::File || fact.truncated {
                return None;
            }
            total += newlines(&data) + u64::from(data.last().is_some_and(|&last| last != b'\n'));
        }
    } else {
        for path in paths {
            if !path.is_file() {
                return None;
            }
            let mut file = File::open(path).ok()?;
            total += local_line_count(|limit| {
                let mut chunk = Vec::with_capacity(limit);
                (&mut file).take(limit as u64).read_to_end(&mut chunk)?;
                Ok(chunk)
            })?;
        }
    }
    (total <= MAX_NARROW_SOURCE_LINES).then_some(total)
}

/// One local file's line count, read in `LOCAL_CHUNK_BYTES` chunks until end of file;
/// `None` past the narrow line count, past the scan limit or on a read error.
pub(crate) fn local_line_count(
    mut read_chunk: impl FnMut(usize) -> io::Result<Vec<u8>>,
) -> Option<u64> {
    let (mut lines, mut offset, mut tail) = (0u64, 0usize, None);
    loop {
        let chunk = read_chunk(LOCAL_CHUNK_BYTES).ok()?;
        let Some(&last) = chunk.last() else {
            break;
        };
        lines += newlines(&chunk);
        offset += chunk.len();
        tail = Some(last);
        if lines > MAX_NARROW_SOURCE_LINES || offset > LINE_COUNT_SCAN_LIMIT {
            return None;
        }
    }
    Some(lines + u64::from(tail.is_some_and(|last| last != b'\n')))
}

fn newlines(data: &[u8]) -> u64 {
    data.iter().filter(|&&byte| byte == b'\n').count() as u64
}

/// Record gcode attempts, verified results, and the scopes that fail open.
///
/// An attempted scope stays open until verified gcode output arrives, and a reported
/// failure opens its scope for the turn. Typed outages and a successful navigation that
/// shows no covering symbol open scope only for output that only gcode printed, which
/// needs `parse_shell_command`; until its port lands no output qualifies (coordinator
/// ruling 81e0482e, recorded in `docs/port/record.md`).
pub(crate) fn annotate_navigation_outcome(data: &mut Map<String, Value>) {
    for field in [
        "canonical_code_index_attempts",
        "canonical_code_index_verified",
        "canonical_code_index_recovery",
    ] {
        data.remove(field);
    }
    let attempts: Vec<Value> = match data.get("canonical_code_navigation_segments") {
        Some(Value::Array(segments)) => segments
            .iter()
            .filter(|segment| {
                segment
                    .get("canonical_code_index_navigation")
                    .is_some_and(truthy)
                    && segment.get("canonical_file_paths").is_some_and(truthy)
            })
            .map(scope)
            .collect(),
        _ => Vec::new(),
    };
    if attempts.is_empty() {
        return;
    }
    let text = output_text(data);
    let codes = gcode_error_codes(&text);
    let failed = !codes.is_empty()
        || tool_outcome_from_data(&Value::Object(data.clone())).succeeded() == Some(false);
    let recovery = if failed { attempts.clone() } else { Vec::new() };
    let verified = if failed || py_strip(&text).is_empty() {
        Vec::new()
    } else {
        attempts.clone()
    };
    data.insert(
        "canonical_code_index_attempts".into(),
        Value::Array(attempts),
    );
    data.insert(
        "canonical_code_index_verified".into(),
        Value::Array(verified),
    );
    data.insert(
        "canonical_code_index_recovery".into(),
        Value::Array(recovery),
    );
}

fn scope(segment: &Value) -> Value {
    let action = if segment.get("canonical_code_index_command") == Some(&json!("gcode tree")) {
        json!("enumerate")
    } else {
        segment
            .get("canonical_code_navigation_action")
            .cloned()
            .unwrap_or(Value::Null)
    };
    let paths = segment
        .get("canonical_file_paths")
        .cloned()
        .unwrap_or_else(|| json!([]));
    json!({"action": action, "paths": paths})
}

/// Shell output from every provider carrier, joined into gcode's line contract.
fn output_text(data: &Map<String, Value>) -> String {
    let mut texts = Vec::new();
    for field in ["tool_output", "error", "error_details"] {
        match data.get(field) {
            Some(Value::String(text)) => texts.push(text.clone()),
            Some(value) if is_gcode_error(value) => texts.push(value.to_string()),
            Some(Value::Object(fields)) => texts.extend(
                OUTPUT_TEXT_FIELDS
                    .iter()
                    .filter_map(|name| fields.get(*name)?.as_str().map(str::to_owned)),
            ),
            _ => {}
        }
    }
    texts.join("\n")
}

fn is_gcode_error(payload: &Value) -> bool {
    payload.get("error").is_some_and(Value::is_string)
        && payload.get("message").is_some_and(Value::is_string)
}

/// Error codes from gcode's one-line JSON failure contract.
fn gcode_error_codes(text: &str) -> Vec<String> {
    py_splitlines(text)
        .into_iter()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(is_gcode_error)
        .filter_map(|payload| payload["error"].as_str().map(str::to_owned))
        .collect()
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct NavigationConditionError;

/// Whether some enforced navigation segment qualifies for neither an exemption nor a
/// recovered scope.
pub(crate) fn navigation_requires_index<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    data: &Map<String, Value>,
    variables: &Map<String, Value>,
    action: Option<&Value>,
    broad_only: bool,
) -> Result<bool, NavigationConditionError> {
    let own = [Value::Object(data.clone())];
    let segments: &[Value] = match data.get("canonical_code_navigation_segments") {
        Some(Value::Array(segments)) if !segments.is_empty() => segments,
        _ => &own,
    };
    // A cwd whose link refuses gives no base, so a relative written path stays raw and
    // exempts nothing it would not exempt without a cwd.
    let cwd = current_tool_cwd(reads, data).ok().flatten();
    let mut written = BTreeSet::new();
    if let Some(paths) = variables.get("turn_written_paths") {
        for path in paths.as_array().ok_or(NavigationConditionError)? {
            let raw = path.as_str().ok_or(NavigationConditionError)?;
            let resolved = reads.resolve_tool_path(raw, cwd.as_deref()).ok().flatten();
            written.insert(resolved.map_or_else(|| raw.to_owned(), |p| p.to_string_lossy().into()));
        }
    }
    let opened = opened_scopes(variables)?;
    let mut ignored = None;
    for segment in segments {
        let segment = segment.as_object().ok_or(NavigationConditionError)?;
        let flag = |key: &str| segment.get(key).is_some_and(truthy);
        let Some(operation) = segment.get("canonical_code_navigation_action") else {
            continue;
        };
        // A text filter can exclude a nontext operation, and a text operation
        // cannot match a nontext filter. Two nontext values still reach the error.
        if action.is_some_and(|action| {
            (action.is_string() || operation.is_string()) && action != operation
        }) {
            continue;
        }
        let operation = operation.as_str().ok_or(NavigationConditionError)?;
        if operation.is_empty() || (broad_only && !flag("canonical_code_navigation_broad")) {
            continue;
        }
        if flag("canonical_code_index_navigation")
            || flag("canonical_code_navigation_script_execution")
            || segment.get("canonical_code_navigation_repo_scope") == Some(&Value::Bool(false))
            || segment.get("canonical_code_navigation_checkout_scope") == Some(&Value::Bool(false))
            || flag("canonical_search_revision_scoped")
        {
            continue;
        }
        if operation == "enumerate" && !flag("canonical_code_navigation_gcode_supported") {
            continue;
        }
        if !broad_only
            && operation == "read"
            && segment.get("canonical_source_read_scope") == Some(&json!("line_range"))
            && variables
                .get("code_index_navigation_used_this_turn")
                .is_some_and(truthy)
        {
            continue;
        }
        let paths = condition_items(segment.get("canonical_file_paths"))?
            .iter()
            .map(|path| path.as_str().ok_or(NavigationConditionError))
            .collect::<Result<Vec<_>, _>>()?;
        if !paths.is_empty() && paths.iter().all(|path| written.contains(*path)) {
            continue;
        }
        if !paths.is_empty() {
            let mut all_open = true;
            for path in paths {
                let mut opened_path = false;
                for record in &opened {
                    if opens(record, operation, path)? {
                        opened_path = true;
                        break;
                    }
                }
                if !opened_path {
                    all_open = false;
                    break;
                }
            }
            if all_open {
                continue;
            }
        }
        if let Some(Value::Array(candidates)) =
            segment.get("canonical_code_navigation_ignore_candidates")
        {
            let ignored = ignored
                .get_or_insert_with(|| {
                    let mut paths = BTreeSet::new();
                    for other in segments {
                        let other = other.as_object().ok_or(NavigationConditionError)?;
                        for path in condition_items(
                            other.get("canonical_code_navigation_ignore_candidates"),
                        )? {
                            paths.insert(PathBuf::from(
                                path.as_str().ok_or(NavigationConditionError)?,
                            ));
                        }
                    }
                    let paths: Vec<_> = paths.into_iter().collect();
                    Ok::<_, NavigationConditionError>(match current_project_root(reads, data) {
                        Ok(root) => ignored_targets(reads, root.as_deref(), &paths),
                        Err(_) => BTreeSet::new(),
                    })
                })
                .as_ref()
                .map_err(|_| NavigationConditionError)?;
            if candidates.iter().all(|path| {
                path.as_str()
                    .is_some_and(|path| ignored.contains(Path::new(path)))
            }) {
                continue;
            }
        }
        return Ok(true);
    }
    Ok(false)
}

fn condition_items(value: Option<&Value>) -> Result<&[Value], NavigationConditionError> {
    match value {
        Some(Value::Array(items)) => Ok(items),
        Some(value) if truthy(value) => Err(NavigationConditionError),
        _ => Ok(&[]),
    }
}

/// Recovered scopes plus gcode attempts that never produced verified output.
fn opened_scopes(
    variables: &Map<String, Value>,
) -> Result<Vec<&Map<String, Value>>, NavigationConditionError> {
    let attempts = condition_items(variables.get("code_index_attempts"))?;
    let verified = if attempts.is_empty() {
        &[]
    } else {
        condition_items(variables.get("code_index_verified"))?
    };
    let count = |records: &[Value], record: &Value| records.iter().filter(|r| *r == record).count();
    let unverified = attempts
        .iter()
        .filter(|record| count(attempts, record) > count(verified, record));
    Ok(condition_items(variables.get("code_index_recoveries"))?
        .iter()
        .chain(unverified)
        .filter_map(Value::as_object)
        .collect())
}

fn opens(
    record: &Map<String, Value>,
    operation: &str,
    path: &str,
) -> Result<bool, NavigationConditionError> {
    let action = record.get("action").and_then(Value::as_str);
    let outage = action == Some("outage");
    if !outage && action != Some(operation) {
        return Ok(false);
    }
    for target in condition_items(record.get("paths"))? {
        if !outage && target.as_str() == Some(path) {
            return Ok(true);
        }
        if outage || operation != "read" {
            let target = target.as_str().ok_or(NavigationConditionError)?;
            // A relative scope such as `.` never contains an absolute path.
            let (path, target) = (pure(Path::new(path)), pure(Path::new(target)));
            if path.has_root() == target.has_root() && path.starts_with(target) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}
/// Resolve each navigation segment's paths and scope before rules see the aggregate.
pub(crate) fn annotate_navigation<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    data: &Map<String, Value>,
    metadata: &mut Map<String, Value>,
) -> Read<()> {
    let mut segments = match metadata.get("canonical_code_navigation_segments") {
        Some(Value::Array(segments)) => segments.clone(),
        _ if metadata
            .get("canonical_code_navigation_action")
            .is_some_and(truthy) =>
        {
            vec![Value::Object(metadata.clone())]
        }
        _ => Vec::new(),
    };
    if segments.is_empty() {
        // Non-navigation events read no root, cwd, or checkout.
        metadata.insert("canonical_code_navigation_segments".into(), json!([]));
        return Ok(());
    }
    let root = current_project_root(reads, data)?;
    let cwd = current_tool_cwd(reads, data)?;
    // Tool workdir overrides resolve targets, but do not change the session's overlay.
    let session_base = match data.get("cwd").and_then(Value::as_str) {
        Some(raw) => reads.resolve_tool_path(raw, None)?,
        None => None,
    }
    .or_else(|| root.clone());
    let session_root = match &session_base {
        Some(base) => reads.checkout_root(base)?,
        None => None,
    };
    let mut segment_paths: Vec<Vec<Option<PathBuf>>> = Vec::new();
    for segment in &mut segments {
        let Value::Object(segment) = segment else {
            segment_paths.push(Vec::new());
            continue;
        };
        let paths = segment
            .get("canonical_file_paths")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut base = cwd.clone();
        if segment
            .get("canonical_code_index_navigation")
            .is_some_and(truthy)
        {
            base = match segment
                .get("canonical_code_index_project")
                .filter(|project| truthy(project))
            {
                Some(project) => {
                    let project = project.as_str().unwrap_or_default();
                    reads.resolve_tool_path(project, cwd.as_deref())?
                }
                None => root.clone().or_else(|| cwd.clone()),
            };
        }
        let mut resolved = Vec::new();
        for path in &paths {
            resolved.push(match path.as_str() {
                Some(raw) => reads.resolve_tool_path(raw, base.as_deref())?,
                None => None,
            });
        }
        let rewritten = paths
            .iter()
            .zip(&resolved)
            .map(|(raw, path)| match path {
                Some(path) => json!(path.to_string_lossy()),
                None => raw.clone(),
            })
            .collect();
        segment.insert("canonical_file_paths".into(), Value::Array(rewritten));
        let raw: Vec<String> = paths
            .iter()
            .map(|path| path.as_str().unwrap_or_default().to_owned())
            .collect();
        let repo_scope =
            code_navigation_may_touch_project(reads, &raw, cwd.as_deref(), root.as_deref())?;
        segment.insert(
            "canonical_code_navigation_repo_scope".into(),
            json!(repo_scope),
        );
        let mut target_roots = Vec::new();
        for path in &resolved {
            target_roots.push(match path {
                Some(path) => reads.checkout_root(path)?,
                None => None,
            });
        }
        let checkout_scope = match &session_root {
            Some(session_root) if !target_roots.is_empty() => {
                !foreign_checkouts(reads, &target_roots, session_root)?
            }
            _ => true,
        };
        segment.insert(
            "canonical_code_navigation_checkout_scope".into(),
            json!(checkout_scope),
        );
        segment_paths.push(resolved);
    }
    let mut in_project = BTreeSet::new();
    for path in segment_paths.iter().flatten().flatten() {
        let raw = [path.to_string_lossy().into_owned()];
        if code_navigation_may_touch_project(reads, &raw, cwd.as_deref(), root.as_deref())? {
            in_project.insert(path.clone());
        }
    }
    for (segment, resolved) in segments.iter_mut().zip(&segment_paths) {
        let Value::Object(segment) = segment else {
            continue;
        };
        // A segment is excluded when each in-project target is Git-ignored; only
        // navigation_requires_index asks Git.
        let candidates = if !resolved.is_empty() && resolved.iter().all(Option::is_some) {
            resolved
                .iter()
                .flatten()
                .filter(|path| in_project.contains(*path))
                .map(|path| json!(path.to_string_lossy()))
                .collect()
        } else {
            Value::Null
        };
        segment.insert(
            "canonical_code_navigation_ignore_candidates".into(),
            candidates,
        );
        let whole_file_read = segment.get("canonical_code_navigation_action")
            == Some(&json!("read"))
            && !resolved.is_empty()
            && segment.get("canonical_source_read_scope") == Some(&json!("full_file"))
            && !segment.contains_key("canonical_source_line_count")
            && !segment.contains_key("canonical_source_byte_count");
        // A whole-file read of a provably short file is bounded by the file itself.
        if whole_file_read && let Some(count) = verified_source_line_count(reads, resolved) {
            segment.insert("canonical_code_navigation_broad".into(), json!(false));
            segment.insert("canonical_narrow_source_context".into(), json!(true));
            segment.insert("canonical_source_line_count".into(), json!(count));
        }
    }
    // A read of the primary checkout from a linked worktree needs --project.
    let mut read_roots = BTreeSet::new();
    for (segment, resolved) in segments.iter().zip(&segment_paths) {
        if segment.get("canonical_code_navigation_action") != Some(&json!("read")) {
            continue;
        }
        for path in resolved.iter().flatten() {
            if in_project.contains(path) {
                read_roots.insert(reads.checkout_root(path)?);
            }
        }
    }
    metadata.insert(
        "canonical_code_navigation_segments".into(),
        Value::Array(segments),
    );
    let own_root = match cwd.or(root) {
        Some(base) => reads.checkout_root(&base)?,
        None => None,
    };
    if read_roots.len() == 1
        && let Some(Some(read_root)) = read_roots.first()
        && own_root.as_ref() != Some(read_root)
    {
        metadata.insert(
            "canonical_gcode_project_hint".into(),
            json!(read_root.to_string_lossy()),
        );
    }
    Ok(())
}

/// Whether every target root is another checkout that is not a linked worktree of the
/// session's repository. Unlike Python, the `.git` directory probe of a node target asks
/// the node, never the hub's disk.
fn foreign_checkouts<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    target_roots: &[Option<PathBuf>],
    session_root: &Path,
) -> Read<bool> {
    for target in target_roots {
        let Some(target) = target else {
            return Ok(false);
        };
        if target == session_root
            || (reads.is_dir(&target.join(".git"))?
                && shares_git_repository(reads, target, session_root)?)
        {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_scope_never_opens_an_absolute_path() {
        let record = |action: &str| {
            let Value::Object(record) = json!({"action": action, "paths": ["."]}) else {
                unreachable!("literal object");
            };
            record
        };
        for action in ["outage", "search"] {
            assert!(
                !opens(&record(action), "search", "/repo/src/x.rs").expect("valid scope record"),
                "{action}"
            );
            assert!(
                opens(&record(action), "search", "src/x.rs").expect("valid scope record"),
                "{action}"
            );
        }
    }
}
