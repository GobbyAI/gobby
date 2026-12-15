//! Output redirection targets and where source reads end up (`_normalization_redirects.py`).

use super::env::strip_shell_wrappers;
use super::paths::append_unique_path;
use super::shell::{
    contains_unexpanded_shell_reference, is_shell_output_redirection_token,
    is_unquoted_shell_control_token, looks_path_target,
};
use super::{ShellDialect, ShellToken, scan_shell_command};
use regex::Regex;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

const BENIGN_REDIRECT_TARGETS: &[&str] = &[
    "/dev/null",
    "/dev/stdout",
    "/dev/stderr",
    "/dev/tty",
    "/dev/fd/1",
    "/dev/fd/2",
    "/proc/self/fd/1",
    "/proc/self/fd/2",
];
const OUTPUT_CHANNELS: &str = "_canonical_source_read_output_channels";
const NAVIGATION_ACTION: &str = "canonical_code_navigation_action";
const NAVIGATION_SEGMENTS: &str = "canonical_code_navigation_segments";
const DEFERRED_READ: &str = "_canonical_deferred_source_read";
const PENDING_READS: &str = "_canonical_pending_source_reads";

static DUPLICATE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A(\d*)[<>]&(\d+|-)\z").expect("fd duplication pattern"));
static REDIRECT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A(\d*)(>>?\|?|>&|<|<&)\z").expect("redirect pattern"));
static DESCRIPTOR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A(?:\d+|-)\z").expect("descriptor pattern"));
static DEVICE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A(?:/dev/fd/|/proc/self/fd/)(\d+)\z").expect("descriptor device pattern")
});
static DUPLICATE_OUTPUT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A\d*>&\z").expect("output duplication pattern"));

/// Whether redirecting output to `path` cannot mutate a file.
pub(crate) fn is_benign_redirect_target(path: &str) -> bool {
    BENIGN_REDIRECT_TARGETS.contains(&path)
}

/// Python `fd.lstrip("0") or "0"`.
fn descriptor_key(fd: &str) -> String {
    let stripped = fd.trim_start_matches('0');
    if stripped.is_empty() { "0" } else { stripped }.to_owned()
}

fn lookup(descriptors: &BTreeMap<String, String>, key: &str) -> String {
    descriptors
        .get(key)
        .cloned()
        .unwrap_or_else(|| "unknown".into())
}

/// Resolve inherited stdout and stderr destinations in shell redirection order.
pub(crate) fn source_output_destinations(tokens: &[ShellToken]) -> BTreeMap<String, String> {
    let mut descriptors: BTreeMap<String, String> = BTreeMap::from([
        ("1".to_owned(), "stdout".to_owned()),
        ("2".to_owned(), "stderr".to_owned()),
    ]);
    let duplicated = |descriptors: &BTreeMap<String, String>, target: &str| {
        if target == "-" {
            "closed".to_owned()
        } else {
            lookup(descriptors, &descriptor_key(target))
        }
    };
    for (index, token) in tokens.iter().enumerate() {
        if token.quoted {
            continue;
        }
        if let Some(found) = DUPLICATE.captures(&token.value) {
            let fd = match &found[1] {
                "" if token.value.starts_with('<') => "0".to_owned(),
                "" => "1".to_owned(),
                fd => descriptor_key(fd),
            };
            let destination = duplicated(&descriptors, &found[2]);
            descriptors.insert(fd, destination);
            continue;
        }
        let redirect = REDIRECT.captures(&token.value);
        let both = matches!(
            token.value.as_str(),
            "&>" | "&>>" | ">&" | "&>|" | "&>>|" | ">&|" | ">>&" | ">>&|"
        );
        if redirect.is_none() && !both {
            continue;
        }
        let number = redirect
            .as_ref()
            .map_or("", |found| found.get(1).map_or("", |m| m.as_str()));
        let operator = redirect
            .as_ref()
            .map_or("", |found| found.get(2).map_or("", |m| m.as_str()));
        let mut target = tokens.get(index + 1).map_or("", |next| next.value.as_str());
        let mut fd = if redirect.is_some() && !number.is_empty() {
            descriptor_key(number)
        } else {
            "1".to_owned()
        };
        if redirect.is_some() && operator.starts_with('<') && number.is_empty() {
            fd = "0".into();
        }
        let split_duplicate = target == "&" && index + 2 < tokens.len();
        if split_duplicate {
            target = &tokens[index + 2].value;
        }
        if redirect.is_some()
            && (matches!(operator, ">&" | "<&") || split_duplicate)
            && DESCRIPTOR.is_match(target)
        {
            let destination = duplicated(&descriptors, target);
            descriptors.insert(fd, destination);
            continue;
        }
        if redirect.is_some() && operator.starts_with('<') {
            continue;
        }
        let destination = if matches!(target, "/dev/stdout" | "/dev/fd/1" | "/proc/self/fd/1") {
            lookup(&descriptors, "1")
        } else if matches!(target, "/dev/stderr" | "/dev/fd/2" | "/proc/self/fd/2") {
            lookup(&descriptors, "2")
        } else if target == "/dev/tty" {
            "tty".into()
        } else if target == "/dev/null" {
            "null".into()
        } else if let Some(device) = DEVICE.captures(target) {
            lookup(&descriptors, &descriptor_key(&device[1]))
        } else if target.is_empty()
            || contains_unexpanded_shell_reference(target)
            || (tokens.get(index + 1).is_some_and(|next| !next.quoted)
                && target.contains(['~', '*', '?', '[', '{']))
        {
            "unknown".into()
        } else {
            "file".into()
        };
        descriptors.insert(fd, destination.clone());
        if both {
            descriptors.insert("2".into(), destination);
        }
    }
    let stdout = lookup(&descriptors, "1");
    let stderr = lookup(&descriptors, "2");
    descriptors.insert("stdout".into(), stdout);
    descriptors.insert("stderr".into(), stderr);
    descriptors
}

/// Channels `tee` copies to, recognizing terminal, stderr and equivalent descriptors.
pub(crate) fn tee_output_channels(paths: &[String], tokens: &[ShellToken]) -> BTreeSet<String> {
    let destinations = source_output_destinations(tokens);
    let mut channels = BTreeSet::new();
    for path in paths {
        match path.as_str() {
            "/dev/tty" => {
                channels.insert("tty".to_owned());
            }
            "/dev/stderr" => {
                channels.insert(lookup(&destinations, "stderr"));
            }
            "/dev/stdout" => {
                channels.insert(lookup(&destinations, "stdout"));
            }
            other => {
                if let Some(device) = DEVICE.captures(other) {
                    channels.insert(lookup(&destinations, &descriptor_key(&device[1])));
                }
            }
        }
    }
    for pair in tokens.windows(2) {
        let (token, following) = (&pair[0], &pair[1]);
        if token.quoted
            || token.value != ">"
            || following.quoted
            || !following.value.starts_with('(')
        {
            continue;
        }
        let inner: Vec<char> = following.value.chars().collect();
        let inner: String = inner[1..inner.len().saturating_sub(1).max(1)]
            .iter()
            .collect();
        let Ok(scan) = scan_shell_command(&inner, ShellDialect::Bash) else {
            channels.insert("unknown".into());
            continue;
        };
        let body = scan.tokens;
        let values: Vec<String> = body.iter().map(|part| part.value.clone()).collect();
        let words = strip_shell_wrappers(&values);
        // A single cat forwards stdin to its resolved stdout. Compound consumers and
        // other programs may expose it by another route.
        let opaque = words
            .first()
            .is_none_or(|word| word.rsplit('/').next() != Some("cat"))
            || body.iter().any(|part| {
                !part.quoted && matches!(part.value.as_str(), ";" | "&&" | "||" | "|" | "&" | "\n")
            });
        let channel = if opaque {
            "unknown".to_owned()
        } else {
            lookup(&source_output_destinations(&body), "stdout")
        };
        channels.insert(destinations.get(&channel).cloned().unwrap_or(channel));
    }
    for sink in ["stdout", "file", "closed", "null"] {
        channels.remove(sink);
    }
    channels
}

fn scope_channels(scope: &Map<String, Value>) -> Vec<String> {
    match scope.get(OUTPUT_CHANNELS) {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| item.as_str().map(str::to_owned))
            .collect(),
        _ => vec!["stdout".to_owned()],
    }
}

fn channel_list(channels: BTreeSet<String>) -> Value {
    Value::Array(channels.into_iter().map(Value::String).collect())
}

fn is_read(scope: &Map<String, Value>) -> bool {
    scope.get(NAVIGATION_ACTION).and_then(Value::as_str) == Some("read")
}

/// Keep a read scope only when its output can reach the caller.
fn redirected(
    scope: &Map<String, Value>,
    destinations: &BTreeMap<String, String>,
) -> Option<Map<String, Value>> {
    if !is_read(scope) {
        return Some(scope.clone());
    }
    let channels: BTreeSet<String> = scope_channels(scope)
        .into_iter()
        .map(|channel| destinations.get(&channel).cloned().unwrap_or(channel))
        .filter(|channel| !matches!(channel.as_str(), "file" | "closed" | "null"))
        .collect();
    if channels.is_empty() {
        return None;
    }
    let mut scope = scope.clone();
    scope.insert(OUTPUT_CHANNELS.into(), channel_list(channels));
    Some(scope)
}

fn redirected_value(scope: &Value, destinations: &BTreeMap<String, String>) -> Option<Value> {
    match scope {
        Value::Object(scope) => redirected(scope, destinations).map(Value::Object),
        other => Some(other.clone()),
    }
}

/// Keep each source read only when its output can reach the caller.
pub(crate) fn redirect_source_read_metadata(
    extra: Option<&Map<String, Value>>,
    tokens: &[ShellToken],
) -> Option<Map<String, Value>> {
    let extra = extra.filter(|extra| !extra.is_empty())?;
    let mut result = extra.clone();
    let destinations = source_output_destinations(tokens);
    if let Some(Value::Array(segments)) = result.get(NAVIGATION_SEGMENTS) {
        let segments = segments
            .iter()
            .filter_map(|segment| redirected_value(segment, &destinations))
            .collect();
        result.insert(NAVIGATION_SEGMENTS.into(), Value::Array(segments));
    }
    if let Some(deferred) = result.get(DEFERRED_READ) {
        match redirected_value(deferred, &destinations) {
            Some(mapped) => {
                result.insert(DEFERRED_READ.into(), mapped);
            }
            None => {
                result.remove(DEFERRED_READ);
            }
        }
    }
    if let Some(Value::Array(records)) = result.get(PENDING_READS) {
        let records = records
            .iter()
            .filter_map(|record| {
                let mut record = record.as_object()?.clone();
                let scope = record.get("scope").cloned().unwrap_or(Value::Null);
                let mapped = redirected_value(&scope, &destinations)?;
                record.insert("scope".into(), mapped);
                Some(Value::Object(record))
            })
            .collect();
        result.insert(PENDING_READS.into(), Value::Array(records));
    }
    if !is_read(&result) {
        return Some(result);
    }
    let mut child_scopes: Vec<Map<String, Value>> = Vec::new();
    if let Some(Value::Array(segments)) = result.get(NAVIGATION_SEGMENTS) {
        child_scopes.extend(
            segments
                .iter()
                .filter_map(|scope| scope.as_object().cloned()),
        );
    }
    if let Some(Value::Array(records)) = result.get(PENDING_READS) {
        child_scopes.extend(
            records
                .iter()
                .filter_map(|record| record.get("scope")?.as_object().cloned()),
        );
    }
    if let Some(Value::Object(deferred)) = result.get(DEFERRED_READ)
        && !deferred.is_empty()
    {
        child_scopes.push(deferred.clone());
    }
    let read_scopes: Vec<&Map<String, Value>> =
        child_scopes.iter().filter(|scope| is_read(scope)).collect();
    let has_children = [NAVIGATION_SEGMENTS, PENDING_READS, DEFERRED_READ]
        .iter()
        .any(|key| extra.contains_key(*key));
    let mapped = if !has_children {
        redirected(&result, &destinations)
    } else if !read_scopes.is_empty() {
        let channels: BTreeSet<String> = read_scopes
            .iter()
            .flat_map(|scope| scope_channels(scope))
            .collect();
        let mut mapped = result.clone();
        mapped.insert(OUTPUT_CHANNELS.into(), channel_list(channels));
        Some(mapped)
    } else {
        None
    };
    match mapped {
        Some(mapped) => result.extend(mapped),
        None => {
            result.retain(|key, _| {
                key == NAVIGATION_SEGMENTS
                    || ![
                        "canonical_code_navigation_",
                        "canonical_source_",
                        "canonical_narrow_",
                    ]
                    .iter()
                    .any(|prefix| key.starts_with(prefix))
            });
            // A discarded read must not be reconstructed by the read-kind fallback.
            result.insert("canonical_code_navigation_broad".into(), Value::Bool(false));
        }
    }
    Some(result)
}

fn duplicates_descriptor(token: &str, candidate: &str) -> bool {
    DUPLICATE_OUTPUT.is_match(token) && DESCRIPTOR.is_match(candidate)
}

/// Whether any output redirection may write somewhere other than a benign sink.
/// A missing or undeterminable target counts as mutating.
pub(crate) fn has_mutating_output_redirection(tokens: &[ShellToken]) -> bool {
    for (index, token) in tokens.iter().enumerate() {
        if !is_shell_output_redirection_token(token) {
            continue;
        }
        let Some(candidate) = tokens.get(index + 1) else {
            return true;
        };
        if duplicates_descriptor(&token.value, &candidate.value) {
            continue;
        }
        if is_unquoted_shell_control_token(candidate)
            || !is_benign_redirect_target(&candidate.value)
        {
            return true;
        }
    }
    false
}

/// Explicit output redirection targets from quote-aware shell tokens.
pub(crate) fn extract_redirection_paths(tokens: &[ShellToken]) -> Vec<String> {
    let mut paths = Vec::new();
    for pair in tokens.windows(2) {
        let (token, candidate) = (&pair[0], &pair[1]);
        if !is_shell_output_redirection_token(token)
            || duplicates_descriptor(&token.value, &candidate.value)
            || is_unquoted_shell_control_token(candidate)
            || is_benign_redirect_target(&candidate.value)
        {
            continue;
        }
        if looks_path_target(&candidate.value) {
            append_unique_path(&mut paths, &candidate.value);
        }
    }
    paths
}

/// Explicit output redirection targets from plain shell words.
pub(crate) fn extract_redirection_paths_from_words(parts: &[String]) -> Vec<String> {
    let mut paths = Vec::new();
    for pair in parts.windows(2) {
        let operator = ShellToken {
            value: pair[0].clone(),
            quoted: false,
        };
        if !is_shell_output_redirection_token(&operator) || is_benign_redirect_target(&pair[1]) {
            continue;
        }
        if looks_path_target(&pair[1]) {
            append_unique_path(&mut paths, &pair[1]);
        }
    }
    paths
}
