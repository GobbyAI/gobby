//! Pilot case shapes: credential names, the `target`, `daemon`, `group` and `tags` keys, and the
//! per-case seed kinds, checked as the Python loader checks them.

use std::collections::BTreeSet;

use base64::Engine as _;
use serde_json::Value;

use super::corpus::CorpusError;
use super::platform_http::PYTHON_BASE64;

/// Schema 3 keys in the order the loader requires (Python `V3_KEY_ORDER`).
pub const V3_KEY_ORDER: [&str; 25] = [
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
    super::post_answer_wait::WAIT_KEY,
    "cors_headers",
    "platform_http",
    "normalizers",
    "b64json_answers",
    "mask",
    "waiver",
    "native_response",
];

/// The field normalizers a pointer may name (Python `FIELD_NORMALIZERS`).
pub const FIELD_NORMALIZERS: [&str; 11] = [
    "uuid_ordinal",
    "monotonic",
    "timestamp",
    "bytes",
    "none",
    "ts_rank",
    "seq_rank",
    "alias",
    "run_home",
    super::normalize::SKILL_REFERENCE,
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
pub const INVALID_FORMS: [&str; 20] = [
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
    "grant_wrong_capability",
];

/// The per-case seed step kinds (Python `SEED_KINDS`).
pub const SEED_KINDS: [&str; 12] = [
    "http",
    "sql",
    "project",
    "principal",
    "git",
    "team",
    "file",
    "symlink",
    "wait_held",
    "files",
    "hold_qdrant",
    "restart_daemon",
];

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

/// The keys a `git` seed step may carry beside `git` (Python `corpus_v3.GIT_STEP_KEYS`).
const GIT_STEP_KEYS: [&str; 7] = [
    "git",
    "worktrees",
    "dirty",
    "staged",
    "removed",
    "origin",
    "hooks",
];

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

fn has_exact_keys(value: &Value, keys: &[&str]) -> bool {
    value
        .as_object()
        .is_some_and(|map| map.len() == keys.len() && keys.iter().all(|key| map.contains_key(*key)))
}

/// Validate Qdrant holds and owned daemon restarts with the Python recorder's seed rules.
pub fn check_catalog_seed(step: &Value, daemon: Option<&str>) -> Result<(), String> {
    if let Some(hold) = step.get("hold_qdrant") {
        return check_qdrant_hold(hold).map_err(|detail| format!("hold_qdrant {detail}"));
    }
    if let Some(restart) = step.get("restart_daemon") {
        if daemon != Some("own") {
            return Err("restart_daemon requires \"daemon\": \"own\"".to_owned());
        }
        return check_restart(restart).map_err(|detail| format!("restart_daemon {detail}"));
    }
    Ok(())
}

fn check_qdrant_hold(hold: &Value) -> Result<(), &'static str> {
    if !hold.is_object() {
        return Err("must be an object");
    }
    if !has_exact_keys(hold, &["method", "path_prefix", "nth"]) {
        return Err("needs exactly method, path_prefix and nth");
    }
    if !matches!(
        hold["method"].as_str(),
        Some("GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "HEAD" | "OPTIONS")
    ) {
        return Err("method must name a supported uppercase HTTP method");
    }
    if !hold["path_prefix"]
        .as_str()
        .is_some_and(|path| path.starts_with('/'))
    {
        return Err("path_prefix must start with '/'");
    }
    if !hold["nth"].as_u64().is_some_and(|nth| nth > 0) {
        return Err("nth must be a positive integer");
    }
    Ok(())
}

fn check_restart(restart: &Value) -> Result<(), &'static str> {
    let qdrant = has_exact_keys(restart, &["qdrant", "timeout_seconds"]);
    if !qdrant && !has_exact_keys(restart, &["fake", "count", "timeout_seconds"]) {
        return Err("needs fake, count and timeout_seconds, or qdrant and timeout_seconds");
    }
    if !restart["timeout_seconds"]
        .as_f64()
        .is_some_and(|seconds| 0.0 < seconds && seconds <= 30.0)
    {
        return Err("timeout_seconds must be greater than 0 and at most 30");
    }
    if qdrant {
        return if restart["qdrant"].as_bool() == Some(true) {
            Ok(())
        } else {
            Err("qdrant must be true")
        };
    }
    if !restart["fake"]
        .as_str()
        .is_some_and(|name| !name.is_empty())
    {
        return Err("fake must be a nonempty name");
    }
    if !restart["count"].as_u64().is_some_and(|count| count > 0) {
        return Err("count must be a positive integer");
    }
    Ok(())
}

/// Validate a `stub_calls` capture match (Python `stubs.stub_calls_problem`): a non-empty list
/// of distinct bare stub names and an optional `order` of `"argv"`.
pub fn check_stub_calls(matched: &Value) -> Result<(), String> {
    let Some(map) = matched.as_object() else {
        return Err("needs a match object".to_owned());
    };
    let unknown: BTreeSet<_> = map
        .keys()
        .filter(|key| !matches!(key.as_str(), "stubs" | "order"))
        .collect();
    if !unknown.is_empty() {
        return Err(format!("has unknown match keys {unknown:?}"));
    }
    let Some(stubs) = map
        .get("stubs")
        .and_then(Value::as_array)
        .filter(|stubs| !stubs.is_empty())
    else {
        return Err("needs a stubs list".to_owned());
    };
    let mut seen = BTreeSet::new();
    for stub in stubs {
        let bare = stub
            .as_str()
            .filter(|name| !name.is_empty() && !name.contains('/') && !matches!(*name, "." | ".."));
        let Some(name) = bare else {
            return Err(format!("stub {stub} is not a bare executable name"));
        };
        if !seen.insert(name) {
            return Err("lists a stub twice".to_owned());
        }
    }
    match map.get("order") {
        None => Ok(()),
        Some(order) if order.as_str() == Some("argv") => Ok(()),
        Some(order) => Err(format!("order is absent or \"argv\", not {order}")),
    }
}

/// Validate Qdrant capture matches with Python's collection-absence and graph rules.
pub fn check_qdrant_state(matched: &Value) -> Result<(), String> {
    let Some(map) = matched.as_object() else {
        return Err("needs a match object".to_owned());
    };
    let unknown: BTreeSet<_> = map
        .keys()
        .filter(|key| !matches!(key.as_str(), "wait_for_absent" | "switch_graph"))
        .collect();
    if !unknown.is_empty() {
        return Err(format!("has unknown match keys {unknown:?}"));
    }
    if let Some(state) = map.get("switch_graph") {
        if !matches!(state.as_str(), Some("staged" | "promoted")) {
            return Err("switch_graph must be staged or promoted".to_owned());
        }
        if !map.contains_key("wait_for_absent") {
            return Err("switch_graph requires wait_for_absent".to_owned());
        }
    }
    let Some(wait) = map.get("wait_for_absent") else {
        return Ok(());
    };
    if !has_exact_keys(wait, &["collection", "deadline_seconds"]) {
        return Err("wait_for_absent needs exactly collection and deadline_seconds".to_owned());
    }
    if !wait["collection"]
        .as_str()
        .is_some_and(is_qdrant_collection)
    {
        return Err("wait_for_absent needs a valid collection name".to_owned());
    }
    if !wait["deadline_seconds"]
        .as_f64()
        .is_some_and(|seconds| seconds.is_finite() && seconds > 0.0)
    {
        return Err("wait_for_absent deadline_seconds must be a finite positive number".to_owned());
    }
    Ok(())
}

fn is_qdrant_collection(name: &str) -> bool {
    let valid = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    };
    match name.split_once('@') {
        Some((base, suffix)) => valid(base) && valid(suffix),
        None => valid(name),
    }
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
    check_platform_keys(case)?;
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

/// The request key that lists multipart form parts (Python `http_corpus.MULTIPART_KEY`).
pub const MULTIPART_KEY: &str = "multipart";
const MULTIPART_FIELD_KEYS: [&str; 2] = ["name", "value"];
const MULTIPART_FILE_KEYS: [&str; 4] = ["content_base64", "content_type", "filename", "name"];
const MULTIPART_BOUNDARY: &str = "gobby-corpus-multipart";

fn shape_error(case: &str, detail: impl Into<String>) -> CorpusError {
    CorpusError::Shape {
        case: case.to_owned(),
        detail: detail.into(),
    }
}

/// A `git_delta` side effect lists the repositories it snapshots, each a relative path with no
/// `..` part, so it stays under the run root (Python `corpus_v3._check_git_delta`).
pub fn check_git_delta(case: &str, effect: &Value) -> Result<(), CorpusError> {
    if effect.get("channel").and_then(Value::as_str) != Some("git_delta") {
        return Ok(());
    }
    let named = effect
        .pointer("/match/repos")
        .and_then(Value::as_array)
        .is_some_and(|repos| {
            !repos.is_empty()
                && repos
                    .iter()
                    .all(|repo| repo.as_str().is_some_and(is_run_relative))
        });
    if !named {
        return Err(shape_error(
            case,
            "a git_delta side effect needs a repos list of paths under the run root",
        ));
    }
    if let Some(paths) = effect.pointer("/match/paths")
        && !paths.as_array().is_some_and(|paths| {
            paths
                .iter()
                .all(|path| path.as_str().is_some_and(is_run_relative))
        })
    {
        return Err(shape_error(
            case,
            "a git_delta side effect's paths are relative paths in the repository",
        ));
    }
    Ok(())
}

fn is_run_relative(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.contains('\\')
        && path.split('/').all(|part| part != "..")
}

/// A `provider_loopback` side effect lists the loopback fakes it captures (Python
/// `corpus_v3._check_provider_loopback`).
pub fn check_provider_loopback(case: &str, effect: &Value) -> Result<(), CorpusError> {
    if effect.get("channel").and_then(Value::as_str) != Some("provider_loopback") {
        return Ok(());
    }
    let named = effect
        .pointer("/match/fakes")
        .and_then(Value::as_array)
        .is_some_and(|fakes| {
            !fakes.is_empty()
                && fakes
                    .iter()
                    .all(|fake| fake.as_str().is_some_and(|name| !name.is_empty()))
        });
    if !named {
        return Err(shape_error(
            case,
            "a provider_loopback side effect needs a fakes list",
        ));
    }
    if let Some(order) = effect.pointer("/match/order")
        && order.as_str() != Some("request")
    {
        return Err(shape_error(
            case,
            format!(
                "a provider_loopback side effect's order is absent or \"request\", not {order}"
            ),
        ));
    }
    Ok(())
}

/// A request's `multipart` key (Python `http_corpus.check_multipart`): no body beside it, and each
/// part exactly a field `{name, value}` or a file `{name, filename, content_type, content_base64}`
/// whose bytes are valid base64.
pub fn check_multipart(request: &Value, case: &str) -> Result<(), CorpusError> {
    let Some(parts) = request.get(MULTIPART_KEY) else {
        return Ok(());
    };
    if !request.get("body").is_none_or(Value::is_null) {
        return Err(shape_error(case, "a multipart request carries no body"));
    }
    let parts = parts
        .as_array()
        .filter(|parts| !parts.is_empty())
        .ok_or_else(|| shape_error(case, "multipart must be a non-empty list of parts"))?;
    for part in parts {
        check_multipart_part(part, case)?;
    }
    Ok(())
}

fn check_multipart_part(part: &Value, case: &str) -> Result<(), CorpusError> {
    let Some(object) = part.as_object() else {
        return Err(shape_error(case, "a multipart part must be an object"));
    };
    let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
    keys.sort_unstable();
    if keys != MULTIPART_FIELD_KEYS && keys != MULTIPART_FILE_KEYS {
        return Err(shape_error(
            case,
            "a multipart part is a field {name, value} or a file {name, filename, content_type, content_base64}",
        ));
    }
    for (key, value) in object {
        let Some(text) = value.as_str() else {
            return Err(shape_error(case, "multipart part values must be strings"));
        };
        if text.is_empty() && key != "value" {
            return Err(shape_error(
                case,
                "multipart part keys must be non-empty strings",
            ));
        }
    }
    if let Some(encoded) = object.get("content_base64").and_then(Value::as_str) {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|_| shape_error(case, "multipart content_base64 is not base64"))?;
    }
    Ok(())
}

/// The `multipart/form-data` encoding of a loaded request's parts, in the listed order: the
/// content type header value and the body bytes. The boundary is a fixed text, lengthened until
/// no part holds it.
pub fn multipart_body(parts: &[Value]) -> (String, Vec<u8>) {
    use base64::Engine as _;
    let text = |part: &Value, key: &str| part.get(key).and_then(Value::as_str).map(str::to_owned);
    let contents: Vec<Vec<u8>> = parts
        .iter()
        .map(|part| match text(part, "content_base64") {
            Some(encoded) => base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .expect("loaded multipart bytes are base64"),
            None => text(part, "value").unwrap_or_default().into_bytes(),
        })
        .collect();
    let mut boundary = MULTIPART_BOUNDARY.to_owned();
    while contents.iter().any(|content| {
        content
            .windows(boundary.len())
            .any(|window| window == boundary.as_bytes())
    }) {
        boundary.push('-');
    }
    let mut body = Vec::new();
    for (part, content) in parts.iter().zip(&contents) {
        let name = text(part, "name").unwrap_or_default();
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        let mut disposition = format!("Content-Disposition: form-data; name=\"{name}\"");
        if let Some(filename) = text(part, "filename") {
            disposition.push_str(&format!("; filename=\"{filename}\""));
        }
        body.extend_from_slice(format!("{disposition}\r\n").as_bytes());
        if let Some(content_type) = text(part, "content_type") {
            body.extend_from_slice(format!("Content-Type: {content_type}\r\n").as_bytes());
        }
        body.extend_from_slice(b"\r\n");
        body.extend_from_slice(content);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

/// The non-JSON request body forms a platform case may declare (Python `platform_http.BODY_FORMS`).
const BODY_FORMS: [&str; 2] = ["multipart", "content"];

/// The platform keys (Python `platform_http.case_key_refusal`): `platform_http` is true on an
/// http case, a `multipart` or `content` request body comes with a null `body`, and
/// `expected_status` is an HTTP status on a REST tool invocation.
fn check_platform_keys(case: &Value) -> Result<(), CorpusError> {
    let kind = case.get("kind").and_then(Value::as_str);
    if let Some(flag) = case.get("platform_http")
        && (flag != &Value::Bool(true) || kind != Some("http"))
    {
        return Err(refuse(
            case,
            "platform_http, when present, is true on an http case",
        ));
    }
    if let Some(request) = case.get("request") {
        check_platform_request(request).map_err(|detail| refuse(case, detail))?;
    }
    if let Some(status) = case
        .get("invocation")
        .and_then(|invocation| invocation.get("expected_status"))
    {
        let rest = case
            .get("invocation")
            .and_then(|invocation| invocation.get("transport"))
            .and_then(Value::as_str)
            == Some("rest");
        if kind != Some("mcp") || !rest {
            return Err(refuse(
                case,
                "expected_status is only for a REST tool invocation",
            ));
        }
        if !status
            .as_u64()
            .is_some_and(|code| (100..=599).contains(&code))
        {
            return Err(refuse(case, "expected_status is an HTTP status integer"));
        }
    }
    Ok(())
}

fn check_platform_request(request: &Value) -> Result<(), &'static str> {
    let forms: Vec<&str> = BODY_FORMS
        .into_iter()
        .filter(|form| request.get(form).is_some())
        .collect();
    let Some(form) = forms.first() else {
        return Ok(());
    };
    if forms.len() > 1 {
        return Err("a request declares multipart or content, not both");
    }
    if request.get("body").is_some_and(|body| !body.is_null()) {
        return Err("a request with multipart or content has a null body");
    }
    if *form == MULTIPART_KEY {
        // The parts are checked by `check_multipart`, which the loader runs on every request.
        return Ok(());
    }
    let content = request
        .get("content")
        .and_then(Value::as_object)
        .ok_or("content is an object of a content_type and a base64 string")?;
    let shaped = content.len() == 2
        && ["content_type", "base64"]
            .iter()
            .all(|key| content.get(*key).is_some_and(Value::is_string));
    if !shaped {
        return Err("content is an object of a content_type and a base64 string");
    }
    if !is_base64(&content["base64"]) {
        return Err("content's base64 is not valid base64");
    }
    Ok(())
}

/// Whether a declared base64 string decodes as the Python send path decodes it.
fn is_base64(text: &Value) -> bool {
    text.as_str()
        .is_some_and(|text| PYTHON_BASE64.decode(text).is_ok())
}
