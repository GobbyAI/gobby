//! The offload decision, the success-result serializer and the retrieval envelopes of
//! Python's `gobby.mcp_proxy.services.result_offload`.
//!
//! A `CallToolResult` reaches these functions as its
//! `model_dump(mode="json", by_alias=True)` form; any other result is the JSON value the
//! tool returned. Python tells the two apart with `isinstance`, and a plain result may carry
//! the same keys as a dump, so the caller states which one it holds ([`ResultForm`]). Whether
//! the result failed is the caller's classification (`failed`), so this module classifies
//! nothing itself.
//!
//! Envelopes are built as [`Json::Object`] entry lists with Python's dict semantics: setting
//! a key that is present replaces its value in place, and a new key is appended.

pub mod fnmatch;

use thiserror::Error;

use crate::json::indent::dumps2;
use crate::json::{Json, Style, dumps};
use crate::tool_error_text::render_bounded_identity;
use crate::tool_results::config::OffloadConfig;
use fnmatch::fnmatch;

/// `_WRAPPER_MUTATION_RESERVE`: envelope room kept for the wrapper's own fields.
pub const WRAPPER_MUTATION_RESERVE: usize = 512;
/// `_MANDATORY_EXEMPT_TOOLS`: `server/tool` patterns that are never offloaded.
pub const MANDATORY_EXEMPT_TOOLS: [&str; 4] = [
    "gobby-skills/get_skill",
    "gobby-skills/get_skill_file",
    "gobby-agents/get_inter_session_message",
    "gobby-results/*",
];
/// `_MAX_STRUCTURE_KEYS`: object keys described in the structure summary.
pub const MAX_STRUCTURE_KEYS: usize = 20;
/// `_MAX_SCALAR_FIELDS`: outcome fields copied into the envelope.
pub const MAX_SCALAR_FIELDS: usize = 16;
/// `_MAX_SCALAR_STRING_CHARS`: the longest string an outcome field may carry.
pub const MAX_SCALAR_STRING_CHARS: usize = 256;
/// `_SCALAR_FIELD_PRIORITY`: outcome fields considered before any other key.
pub const SCALAR_FIELD_PRIORITY: [&str; 8] = [
    "success",
    "closed",
    "can_close",
    "task_id",
    "status",
    "error_code",
    "id",
    "state",
];
/// `MAX_HANDOFF_RESULT_CHARS` (`handoff_records.py`): a handoff this long stays inline.
pub const MAX_HANDOFF_RESULT_CHARS: usize = 12_000;
/// The handoff read whose bounded results are never offloaded.
const HANDOFF_IDENTITY: &str = "gobby-sessions/get_handoff";

/// `_serialized_size`'s `json.dumps(value, ensure_ascii=False)`.
const SIZE_STYLE: Style = Style {
    ensure_ascii: false,
    compact: false,
    sort_keys: false,
    allow_nan: true,
};

/// What `decide` does with one successful tool result.
#[derive(Debug, Clone, PartialEq)]
pub enum OffloadDecision {
    /// The result is returned unchanged.
    Inline,
    /// The result is stored and replaced with a retrieval envelope.
    Store(Serialized),
    /// The result is over the storage cap and replaced with the too-large envelope.
    TooLarge(Serialized),
}

/// The serialized form of a result, as Python's `_serialize_success_result` builds it.
#[derive(Debug, Clone, PartialEq)]
pub struct Serialized {
    /// The stored text.
    pub text: String,
    /// `"json"` or `"text"`.
    pub content_kind: &'static str,
    /// The payload the text was serialized from, which the summaries read.
    pub payload: Json,
}

/// Why a result could not be serialized; the result then stays inline.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SerializeError {
    /// The payload has no JSON encoding.
    #[error("the tool result payload cannot be encoded")]
    Unencodable,
}

/// One intent search hit attached to an envelope: Python's `_load_match` row.
#[derive(Debug, Clone, PartialEq)]
pub struct IntentMatch {
    /// The chunk's ordinal within its result.
    pub ordinal: usize,
    /// The chunk's first character offset.
    pub start: usize,
    /// The chunk's end character offset.
    pub end: usize,
    /// The normalized search score.
    pub score: f64,
    /// The chunk's text.
    pub text: String,
}

/// Which kind of value a tool result is: Python's `isinstance(result, CallToolResult)`.
///
/// The caller knows it from where the result came from (the compatibility endpoint's
/// `result_type`, or the dispatch that produced it), never from the result's keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResultForm {
    /// A `CallToolResult`, given as its `model_dump(mode="json", by_alias=True)` form.
    CallToolResult,
    /// Any other value the tool returned, given as that JSON value.
    Plain,
}

type Entries = Vec<(String, Json)>;

/// The `content` items and the structured content of a `CallToolResult` dump.
struct CallToolView<'a> {
    content: &'a [Json],
    structured: Option<&'a Json>,
}

/// Reads `result` as a `CallToolResult` dump when `form` says it is one. A dump always
/// carries `content` and `structuredContent`; a missing `content` list reads as no items and
/// a missing or null `structuredContent` as none.
fn call_tool_result(result: &Json, form: ResultForm) -> Option<CallToolView<'_>> {
    if form == ResultForm::Plain {
        return None;
    }
    let entries: &[(String, Json)] = match result {
        Json::Object(entries) => entries,
        _ => &[],
    };
    let content = match get(entries, "content") {
        Some(Json::Array(content)) => content.as_slice(),
        _ => &[],
    };
    let structured = get(entries, "structuredContent").filter(|value| **value != Json::Null);
    Some(CallToolView {
        content,
        structured,
    })
}

fn item_type(item: &Json) -> Option<&str> {
    match item {
        Json::Object(entries) => match get(entries, "type") {
            Some(Json::Str(kind)) => Some(kind),
            _ => None,
        },
        _ => None,
    }
}

fn item_text(item: &Json) -> &str {
    match item {
        Json::Object(entries) => match get(entries, "text") {
            Some(Json::Str(text)) => text,
            _ => "",
        },
        _ => "",
    }
}

fn get<'a>(entries: &'a [(String, Json)], key: &str) -> Option<&'a Json> {
    entries
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value)
}

/// Python's `d[key] = value`: replace in place, or append.
fn set(entries: &mut Entries, key: &str, value: Json) {
    match entries.iter_mut().find(|(name, _)| name == key) {
        Some(slot) => slot.1 = value,
        None => entries.push((key.to_string(), value)),
    }
}

fn int(value: usize) -> Json {
    Json::Int(value.to_string())
}

fn text_value(value: &str) -> Json {
    Json::Str(value.to_string())
}

/// `_has_non_text_content`: a `CallToolResult` with any item that is not text.
fn has_non_text_content(result: &Json, form: ResultForm) -> bool {
    call_tool_result(result, form).is_some_and(|view| {
        view.content
            .iter()
            .any(|item| item_type(item) != Some("text"))
    })
}

/// Serializes a successful result: `_serialize_success_result`.
pub fn serialize_success_result(
    result: &Json,
    form: ResultForm,
) -> Result<Serialized, SerializeError> {
    let payload = match call_tool_result(result, form) {
        Some(CallToolView {
            structured: Some(structured),
            ..
        }) => structured.clone(),
        Some(view) => Json::Str(
            view.content
                .iter()
                .filter(|item| item_type(item) == Some("text"))
                .map(item_text)
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        None => result.clone(),
    };
    if let Json::Str(text) = &payload {
        return Ok(Serialized {
            text: text.clone(),
            content_kind: "text",
            payload,
        });
    }
    Ok(Serialized {
        text: dumps2(&payload),
        content_kind: "json",
        payload,
    })
}

/// Decides whether a result stays inline, is stored, or is too large to store:
/// `_maybe_offload_sync`'s gates, in Python's order.
pub fn decide(
    cfg: &OffloadConfig,
    server: &str,
    tool: &str,
    result: &Json,
    form: ResultForm,
    failed: bool,
) -> OffloadDecision {
    if !cfg.enabled {
        return OffloadDecision::Inline;
    }
    let identity = format!("{server}/{tool}");
    let exempt = MANDATORY_EXEMPT_TOOLS
        .iter()
        .copied()
        .chain(cfg.exempt_tools.iter().map(String::as_str))
        .any(|pattern| fnmatch(&identity, pattern));
    if exempt || failed || has_non_text_content(result, form) {
        return OffloadDecision::Inline;
    }
    let serialized = match serialize_success_result(result, form) {
        Ok(serialized) => serialized,
        Err(error) => {
            log::warn!(
                "tool result serialization failed for {server}/{tool}; preserving original \
                 result: {error}"
            );
            return OffloadDecision::Inline;
        }
    };
    let total_chars = serialized.text.chars().count();
    if identity == HANDOFF_IDENTITY && total_chars <= MAX_HANDOFF_RESULT_CHARS {
        return OffloadDecision::Inline;
    }
    if total_chars <= cfg.threshold_chars {
        return OffloadDecision::Inline;
    }
    if total_chars > cfg.max_stored_chars {
        return OffloadDecision::TooLarge(serialized);
    }
    OffloadDecision::Store(serialized)
}

/// The stored or store-failure envelope: `_build_envelope`.
#[expect(
    clippy::too_many_arguments,
    reason = "the parameters mirror the keyword arguments of Python's _build_envelope"
)]
pub fn build_envelope(
    cfg: &OffloadConfig,
    server: &str,
    tool: &str,
    s: &Serialized,
    total_chars: usize,
    stored_chars: usize,
    result_id: Option<&str>,
    matches: Option<&[IntentMatch]>,
) -> Json {
    let retrieval_available = result_id.is_some();
    let mut envelope: Entries = vec![
        ("offloaded".into(), Json::Bool(true)),
        (
            "server_name".into(),
            text_value(&render_bounded_identity(server)),
        ),
        (
            "tool_name".into(),
            text_value(&render_bounded_identity(tool)),
        ),
        ("content_kind".into(), text_value(s.content_kind)),
        ("total_chars".into(), int(total_chars)),
        ("stored_chars".into(), int(stored_chars)),
        (
            "retrieval_available".into(),
            Json::Bool(retrieval_available),
        ),
        ("guidance".into(), Json::Str(guidance(cfg, result_id))),
    ];
    if let Some(id) = result_id {
        envelope.push(("result_id".into(), text_value(id)));
    }
    if matches.is_some() {
        envelope.push(("matches".into(), Json::Array(Vec::new())));
    }

    let limit = cfg
        .max_envelope_chars
        .saturating_sub(WRAPPER_MUTATION_RESERVE);
    let scalars = summarize_scalar_fields(s);
    fit_scalar_fields(&mut envelope, &scalars, limit);
    let structure = fit_structure(&envelope, summarize_structure(s), limit);
    set(&mut envelope, "structure", structure);
    let preview: String = s.text.chars().take(cfg.preview_chars).collect();
    let preview = fit_text_to_budget(&preview, |candidate| {
        fits(&envelope, "preview", text_value(candidate), limit)
    });
    set(&mut envelope, "preview", Json::Str(preview));
    if let Some(matches) = matches {
        fit_matches(&mut envelope, matches, limit);
    }

    if serialized_size(&envelope) <= limit {
        return Json::Object(envelope);
    }
    log::warn!(
        "tool result envelope for {server}/{tool} exceeded its working budget of {limit} \
         chars; degrading envelope"
    );
    let mut degraded: Entries = vec![
        ("offloaded".into(), Json::Bool(true)),
        (
            "server_name".into(),
            text_value(&render_bounded_identity(server)),
        ),
        (
            "tool_name".into(),
            text_value(&render_bounded_identity(tool)),
        ),
        ("total_chars".into(), int(total_chars)),
        ("stored_chars".into(), int(stored_chars)),
        (
            "retrieval_available".into(),
            Json::Bool(retrieval_available),
        ),
    ];
    if let Some(id) = result_id {
        degraded.push(("result_id".into(), text_value(id)));
    }
    fit_scalar_fields(&mut degraded, &scalars, limit);
    Json::Object(degraded)
}

/// The envelope for a result over the storage cap: `_too_large_envelope`.
pub fn too_large_envelope(
    cfg: &OffloadConfig,
    server: &str,
    tool: &str,
    s: &Serialized,
    total_chars: usize,
) -> Json {
    let cap = cfg.max_stored_chars;
    Json::Object(vec![
        ("offloaded".into(), Json::Bool(false)),
        ("stored".into(), Json::Bool(false)),
        ("reason".into(), text_value("too_large")),
        (
            "server_name".into(),
            text_value(&render_bounded_identity(server)),
        ),
        (
            "tool_name".into(),
            text_value(&render_bounded_identity(tool)),
        ),
        ("content_kind".into(), text_value(s.content_kind)),
        ("total_chars".into(), int(total_chars)),
        ("stored_chars".into(), int(0)),
        ("retrieval_available".into(), Json::Bool(false)),
        (
            "guidance".into(),
            Json::Str(format!(
                "Output is {total_chars} chars, over the {cap} char storage cap. The result \
                 was not stored; the tail is not retrievable from Gobby. Re-query the tool \
                 with a narrower request."
            )),
        ),
    ])
}

/// `_guidance`.
fn guidance(cfg: &OffloadConfig, result_id: Option<&str>) -> String {
    let threshold = cfg.threshold_chars;
    let Some(result_id) = result_id else {
        return format!(
            "Output exceeded {threshold} chars. Storage failed, so retrieval is unavailable; \
             the omitted tail cannot be retrieved from Gobby. The source system still holds \
             the original."
        );
    };
    let retention = cfg.retention_days;
    format!(
        "Output exceeded {threshold} chars and is retrievable for {retention} days. Search \
         it: call_tool('gobby-results','search_tool_result',{{'result_id':'{result_id}',\
         'query':'...'}}). Page raw content: get_tool_result. Tip: pass intent='<what you \
         need>' on call_tool to get matched sections directly."
    )
}

/// `_summarize_scalar_fields`; a text result has none.
fn summarize_scalar_fields(s: &Serialized) -> Entries {
    let Json::Object(payload) = &s.payload else {
        return Vec::new();
    };
    let priority = SCALAR_FIELD_PRIORITY
        .iter()
        .copied()
        .filter(|field| get(payload, field).is_some());
    let rest = payload
        .iter()
        .map(|(key, _)| key.as_str())
        .filter(|key| !SCALAR_FIELD_PRIORITY.contains(key));
    let mut summary: Entries = Vec::new();
    for field in priority.chain(rest) {
        if summary.len() >= MAX_SCALAR_FIELDS || get(&summary, field).is_some() {
            continue;
        }
        let Some(value) = get(payload, field) else {
            continue;
        };
        if is_bounded_scalar(value) {
            summary.push((field.to_string(), value.clone()));
        } else if let Json::Object(items) = value
            && field == "state"
            && items.iter().all(|(_, item)| is_bounded_scalar(item))
        {
            // Task cards nest their lifecycle outcome (is_closed, is_claimed) in a flat
            // `state` mapping that step handlers read after a reviewed close.
            summary.push((field.to_string(), value.clone()));
        }
    }
    summary
}

/// `_is_bounded_scalar`.
fn is_bounded_scalar(value: &Json) -> bool {
    match value {
        Json::Null | Json::Bool(_) | Json::Int(_) | Json::Float(_) => true,
        Json::Str(text) => text.chars().count() <= MAX_SCALAR_STRING_CHARS,
        Json::Array(_) | Json::Object(_) => false,
    }
}

/// `_summarize_structure`; a text result is `{"type": "text"}`.
fn summarize_structure(s: &Serialized) -> Json {
    let kind = |name: &str| Json::Object(vec![("type".into(), text_value(name))]);
    if s.content_kind == "text" {
        return kind("text");
    }
    match &s.payload {
        Json::Object(entries) => {
            let mut keys: Entries = Vec::new();
            for (key, value) in entries.iter().take(MAX_STRUCTURE_KEYS) {
                set(
                    &mut keys,
                    &render_bounded_identity(key),
                    text_value(&describe_value(value)),
                );
            }
            if entries.len() > MAX_STRUCTURE_KEYS {
                let more = entries.len() - MAX_STRUCTURE_KEYS;
                set(&mut keys, "…", Json::Str(format!("{more} more keys")));
            }
            Json::Object(vec![
                ("type".into(), text_value("object")),
                ("keys".into(), Json::Object(keys)),
            ])
        }
        Json::Array(items) => Json::Object(vec![
            ("type".into(), text_value("list")),
            ("length".into(), int(items.len())),
        ]),
        // Python's `type(payload).__name__` for the remaining JSON values.
        Json::Int(_) => kind("int"),
        Json::Float(_) => kind("float"),
        Json::Bool(_) => kind("bool"),
        Json::Null => kind("NoneType"),
        Json::Str(_) => kind("str"),
    }
}

/// `_describe_value`.
fn describe_value(value: &Json) -> String {
    match value {
        Json::Object(_) => "object".into(),
        Json::Array(items) => format!("list[{}]", items.len()),
        Json::Null => "null".into(),
        Json::Bool(_) => "boolean".into(),
        Json::Int(_) | Json::Float(_) => "number".into(),
        Json::Str(_) => "string".into(),
    }
}

/// `_serialized_size`: the character length of `json.dumps(value, ensure_ascii=False)`.
fn serialized_size(entries: &[(String, Json)]) -> usize {
    let value = Json::Object(entries.to_vec());
    // `allow_nan` is set, so the encoder refuses nothing; a refusal could only mean the
    // value does not fit.
    dumps(&value, SIZE_STYLE).map_or(usize::MAX, |text| text.chars().count())
}

/// Character length of a result response with the offload wrapper's JSON formatting.
pub fn response_size(value: &serde_json::Value) -> usize {
    dumps(&Json::from(value), SIZE_STYLE).map_or(usize::MAX, |text| text.chars().count())
}

/// `_fits`: whether `envelope` with `key` set to `value` stays within `limit`.
fn fits(envelope: &[(String, Json)], key: &str, value: Json, limit: usize) -> bool {
    let mut candidate = envelope.to_vec();
    set(&mut candidate, key, value);
    serialized_size(&candidate) <= limit
}

/// The longest character prefix of `text` that `fits` accepts.
pub fn fit_text_to_budget(text: &str, fits: impl Fn(&str) -> bool) -> String {
    if fits(text) {
        return text.to_string();
    }
    let ends: Vec<usize> = text
        .char_indices()
        .map(|(index, _)| index)
        .chain(std::iter::once(text.len()))
        .collect();
    let prefix = |chars: usize| &text[..ends[chars]];
    let (mut low, mut high) = (0, ends.len() - 1);
    while low < high {
        let midpoint = (low + high).div_ceil(2);
        if fits(prefix(midpoint)) {
            low = midpoint;
        } else {
            high = midpoint - 1;
        }
    }
    prefix(low).to_string()
}

/// `_fit_scalar_fields`: copy each outcome field that fits, never replacing metadata.
fn fit_scalar_fields(envelope: &mut Entries, scalars: &[(String, Json)], limit: usize) {
    for (key, value) in scalars {
        if get(envelope, key).is_some() {
            continue;
        }
        if fits(envelope, key, value.clone(), limit) {
            envelope.push((key.clone(), value.clone()));
        }
    }
}

/// `_fit_structure`: the whole summary, its type alone, or the object keys that fit.
fn fit_structure(envelope: &[(String, Json)], structure: Json, limit: usize) -> Json {
    if fits(envelope, "structure", structure.clone(), limit) {
        return structure;
    }
    let Json::Object(summary) = &structure else {
        return structure;
    };
    let kind = get(summary, "type");
    if kind != Some(&Json::Str("object".into())) {
        let kind = kind.cloned().unwrap_or_else(|| text_value("unknown"));
        return Json::Object(vec![("type".into(), kind)]);
    }
    let object = |keys: Entries| {
        Json::Object(vec![
            ("type".into(), text_value("object")),
            ("keys".into(), Json::Object(keys)),
        ])
    };
    let Some(Json::Object(source_keys)) = get(summary, "keys") else {
        return object(Vec::new());
    };
    let mut fitted: Entries = Vec::new();
    for (key, value) in source_keys {
        let mut candidate = fitted.clone();
        set(&mut candidate, key, value.clone());
        if !fits(envelope, "structure", object(candidate.clone()), limit) {
            break;
        }
        fitted = candidate;
    }
    object(fitted)
}

/// One match as Python's `_load_match` dict, with `content` in place of the chunk text.
fn match_value(found: &IntentMatch, content: &str) -> Json {
    Json::Object(vec![
        ("ordinal".into(), int(found.ordinal)),
        ("start_offset".into(), int(found.start)),
        ("end_offset".into(), int(found.end)),
        ("score".into(), Json::Float(found.score)),
        ("content".into(), text_value(content)),
    ])
}

/// `_fit_matches`: append each match whose metadata fits, with its content trimmed to fit,
/// and stop at the first that does not.
fn fit_matches(envelope: &mut Entries, matches: &[IntentMatch], limit: usize) {
    for found in matches {
        let Some(Json::Array(fitted)) = get(envelope, "matches") else {
            return;
        };
        let with = |content: &str| {
            let mut candidate = fitted.clone();
            candidate.push(match_value(found, content));
            Json::Array(candidate)
        };
        if !fits(envelope, "matches", with(""), limit) {
            break;
        }
        let content = fit_text_to_budget(&found.text, |candidate| {
            fits(envelope, "matches", with(candidate), limit)
        });
        let updated = with(&content);
        set(envelope, "matches", updated);
    }
}
