//! Pilot case shapes: credential names, the `target`, `daemon`, `group` and `tags` keys, and the
//! per-case seed kinds, checked as the Python loader checks them.

use std::collections::BTreeSet;

use serde_json::Value;

use super::corpus::CorpusError;

/// Schema 3 keys in the order the loader requires (Python `V3_KEY_ORDER`).
pub const V3_KEY_ORDER: [&str; 22] = [
    "schema_version",
    "name",
    "kind",
    "family",
    "backend",
    "credential",
    "target",
    "daemon",
    "group",
    "tags",
    "ledger_key",
    "request",
    "invocation",
    "seed",
    "response",
    "db_delta",
    "side_effects",
    "cors_headers",
    "normalizers",
    "mask",
    "waiver",
    "native_response",
];

/// The field normalizers a pointer may name (Python `FIELD_NORMALIZERS`).
pub const FIELD_NORMALIZERS: [&str; 10] = [
    "uuid_ordinal",
    "monotonic",
    "timestamp",
    "bytes",
    "none",
    "ts_rank",
    "seq_rank",
    "alias",
    "run_home",
    "seconds_text",
];

/// The normalizers that take an `after` bound (Python `AFTER_NORMALIZERS`).
pub const AFTER_NORMALIZERS: [&str; 2] = ["timestamp", "ts_rank"];

/// The credentials that name no principal.
pub const BARE_CREDENTIALS: [&str; 4] = ["none", "operator", "grant", "break_glass"];

/// The `<kind>` of a `<kind>:<label>` credential.
pub const CREDENTIAL_KINDS: [&str; 16] = [
    "cookie",
    "cookie_revoked",
    "browser",
    "api_key",
    "machine",
    "session",
    "session_unbound",
    "agent_run",
    "agent_run_unbound",
    "agent_run_expired",
    "maintenance",
    "tool",
    "managed",
    "signed",
    "grant_for",
    "issued",
];

/// The `<form>` of an `invalid:<form>` credential.
pub const INVALID_FORMS: [&str; 19] = [
    "bearer_garbage",
    "bearer_empty",
    "basic",
    "agent_bad_mac",
    "agent_expired",
    "cookie_unknown",
    "api_key_unknown",
    "front_door_forged",
    "break_glass_wrong",
    "grant_foreign",
    "signed_bad_mac",
    "signed_reused_nonce",
    "grant_tampered",
    "grant_wrong_deployment",
    "grant_wrong_schema",
    "grant_wrong_api_contract",
    "grant_stale_epoch",
    "grant_expired",
    "grant_revoked",
];

/// The per-case seed step kinds (Python `SEED_KINDS`).
pub const SEED_KINDS: [&str; 6] = ["http", "sql", "project", "principal", "git", "team"];

const TARGETS: [&str; 2] = ["front_door", "backend"];
const TAG_PREFIXES: [&str; 5] = [
    "intent_review",
    "known_bad_candidate",
    "set_recorded",
    "debt",
    "scope",
];

/// Whether `name` is a bare credential, `<kind>:<label>` with a `[a-z][a-z0-9_]*` label, or
/// `invalid:<form>`.
pub fn is_known_credential(name: &str) -> bool {
    if BARE_CREDENTIALS.contains(&name) {
        return true;
    }
    let Some((kind, rest)) = name.split_once(':') else {
        return false;
    };
    if kind == "invalid" {
        return INVALID_FORMS.contains(&rest);
    }
    CREDENTIAL_KINDS.contains(&kind) && is_label(rest)
}

fn is_label(text: &str) -> bool {
    let mut chars = text.chars();
    chars.next().is_some_and(|first| first.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// The keys a `git` seed step may carry beside `git`.
const GIT_STEP_KEYS: [&str; 3] = ["git", "worktrees", "dirty"];

/// Whether one seed step is a single object of a known seed kind, or a `git` step with its
/// `worktrees` and `dirty` keys.
pub fn is_seed_step(step: &Value) -> bool {
    step.as_object().is_some_and(|map| {
        let single = map.len() == 1 && map.keys().all(|key| SEED_KINDS.contains(&key.as_str()));
        let git =
            map.contains_key("git") && map.keys().all(|key| GIT_STEP_KEYS.contains(&key.as_str()));
        single || git
    })
}

/// The REST tool route, the one path on which an `http` seed step may expect a tool failure.
const REST_TOOL_SEED_PREFIX: &str = "/api/mcp/";

/// Refuse an `http` seed step's `expect` unless it is `tool_failure` on the REST tool route.
pub fn check_seed_expect(step: &Value) -> Result<(), String> {
    let Some(expect) = step.get("http").and_then(|http| http.get("expect")) else {
        return Ok(());
    };
    if expect.as_str() != Some("tool_failure") {
        return Err("a seed step's expect must be 'tool_failure'".to_owned());
    }
    let path = step["http"].get("path").and_then(Value::as_str);
    if !path.is_some_and(|path| path.starts_with(REST_TOOL_SEED_PREFIX)) {
        return Err(format!(
            "a seed step's expect applies only under {REST_TOOL_SEED_PREFIX}"
        ));
    }
    Ok(())
}

/// Refuse an `http` seed step's `capture_header` unless it maps header names to distinct
/// `@placeholder@` names (Python `_check_seed_capture`). `bound` holds the placeholders the earlier
/// steps of the seed captured into: a placeholder is bound once in the whole seed, and this step's
/// placeholders are added to it.
pub fn check_seed_capture(step: &Value, bound: &mut BTreeSet<String>) -> Result<(), String> {
    let Some(capture) = step.get("http").and_then(|http| http.get("capture_header")) else {
        return Ok(());
    };
    let refused = || {
        "a seed step's capture_header maps header names to distinct @placeholder@ names".to_owned()
    };
    let map = capture
        .as_object()
        .filter(|map| !map.is_empty())
        .ok_or_else(refused)?;
    let mut seen = Vec::new();
    for (name, placeholder) in map {
        let placeholder = placeholder.as_str().ok_or_else(refused)?;
        if name.is_empty() || name.trim() != name || !is_placeholder(placeholder) {
            return Err(refused());
        }
        if seen.contains(&placeholder) {
            return Err(refused());
        }
        seen.push(placeholder);
    }
    let mut rebound: Vec<&str> = seen
        .iter()
        .copied()
        .filter(|placeholder| bound.contains(*placeholder))
        .collect();
    if !rebound.is_empty() {
        rebound.sort_unstable();
        return Err(format!(
            "a seed step's capture_header captures into {}, which an earlier seed step bound",
            rebound.join(", ")
        ));
    }
    bound.extend(seen.into_iter().map(str::to_owned));
    Ok(())
}

/// Refuse an `http` seed step's `capture_edge` unless it is exactly a non-empty `host` string and
/// a non-empty `fields` map from JSON pointers (each starting with `/`) to distinct
/// `@placeholder@` names (Python `_check_seed_capture_edge`). `bound` already holds this step's
/// `capture_header` placeholders and every earlier step's, and none may be bound again.
pub fn check_seed_capture_edge(step: &Value, bound: &mut BTreeSet<String>) -> Result<(), String> {
    let Some(capture) = step.get("http").and_then(|http| http.get("capture_edge")) else {
        return Ok(());
    };
    let refused = || {
        "a seed step's capture_edge is a non-empty host and fields mapping JSON pointers to \
         distinct @placeholder@ names"
            .to_owned()
    };
    let map = capture.as_object().ok_or_else(refused)?;
    if map.len() != 2 {
        return Err(refused());
    }
    let host = map.get("host").and_then(Value::as_str).unwrap_or_default();
    let fields = map
        .get("fields")
        .and_then(Value::as_object)
        .filter(|fields| !fields.is_empty() && !host.is_empty())
        .ok_or_else(refused)?;
    let mut seen = Vec::new();
    for (pointer, placeholder) in fields {
        let placeholder = placeholder.as_str().ok_or_else(refused)?;
        if !pointer.starts_with('/') || !is_placeholder(placeholder) || seen.contains(&placeholder)
        {
            return Err(refused());
        }
        seen.push(placeholder);
    }
    let mut rebound: Vec<&str> = seen
        .iter()
        .copied()
        .filter(|placeholder| bound.contains(*placeholder))
        .collect();
    if !rebound.is_empty() {
        rebound.sort_unstable();
        return Err(format!(
            "a seed step's capture_edge captures into {}, which another capture bound",
            rebound.join(", ")
        ));
    }
    bound.extend(seen.into_iter().map(str::to_owned));
    Ok(())
}

/// Whether `text` is `@<label>@` with a `[a-z][a-z0-9_]*` label.
fn is_placeholder(text: &str) -> bool {
    text.strip_prefix('@')
        .and_then(|rest| rest.strip_suffix('@'))
        .is_some_and(is_label)
}

/// The case's `target`, `front_door` when the key is omitted.
pub fn target_of(case: &Value) -> String {
    case.get("target")
        .and_then(Value::as_str)
        .unwrap_or("front_door")
        .to_owned()
}

fn refuse(case: &Value, detail: impl Into<String>) -> CorpusError {
    let name = case
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("<unnamed>");
    CorpusError::Shape {
        case: name.to_owned(),
        detail: detail.into(),
    }
}

/// Refuse a pilot key or seed step the format does not allow.
pub fn check_pilot_keys(case: &Value) -> Result<(), CorpusError> {
    if let Some(cors) = case.get("cors_headers")
        && (cors != &Value::Bool(true) || case.get("kind").and_then(Value::as_str) != Some("http"))
    {
        return Err(refuse(
            case,
            "cors_headers, when present, is true on an http case",
        ));
    }
    if let Some(target) = case.get("target")
        && !target
            .as_str()
            .is_some_and(|value| TARGETS.contains(&value))
    {
        return Err(refuse(case, format!("target {target} is unknown")));
    }
    if let Some(daemon) = case.get("daemon") {
        if daemon.as_str() != Some("own") {
            return Err(refuse(case, "daemon must be 'own'"));
        }
        if case.get("group").is_some() {
            return Err(refuse(case, "a case names a daemon or a group, not both"));
        }
    }
    if let Some(group) = case.get("group")
        && group.as_str().is_none_or(str::is_empty)
    {
        return Err(refuse(case, "group must name a declared group"));
    }
    if let Some(tags) = case.get("tags") {
        check_tags(case, tags)?;
    }
    Ok(())
}

fn check_tags(case: &Value, tags: &Value) -> Result<(), CorpusError> {
    let tags: Vec<&str> = tags
        .as_array()
        .and_then(|items| items.iter().map(Value::as_str).collect())
        .ok_or_else(|| refuse(case, "tags must be a list of strings"))?;
    let heads: Vec<&&str> = tags.iter().filter(|tag| tag.starts_with("head:")).collect();
    let head_ok = |tag: &str| {
        let hex = &tag["head:".len()..];
        hex.len() == 40
            && hex
                .chars()
                .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
    };
    if heads.len() != 1 || !head_ok(heads[0]) {
        return Err(refuse(case, "tags need exactly one head:<40 hex> tag"));
    }
    for tag in tags {
        if tag.starts_with("head:") || is_observed_tag(tag) {
            continue;
        }
        let known = tag
            .split_once(':')
            .is_some_and(|(prefix, rest)| TAG_PREFIXES.contains(&prefix) && !rest.is_empty());
        if !known {
            return Err(refuse(
                case,
                format!("tag {tag:?} is not in the tag vocabulary"),
            ));
        }
    }
    Ok(())
}

fn is_observed_tag(tag: &str) -> bool {
    tag.strip_prefix("observed:after_tool_raised:")
        .is_some_and(|class| {
            let mut chars = class.chars();
            chars.next().is_some_and(|first| first.is_ascii_uppercase())
                && chars.all(|c| c.is_ascii_alphanumeric())
        })
}
