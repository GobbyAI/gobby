//! Python's stateless delivery cursors (`mcp_proxy/tools/skills/_paging.py:38-93`
//! and `_batch.py:55-115`): JSON with sorted keys and ASCII escapes, URL-safe
//! base64 without padding, and the `b.` prefix on batch tokens. Payloads are
//! written by hand so key order never depends on serde's map feature.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde_json::{Map, Value};

use crate::files::sha256_hex;

pub(super) const BATCH_PREFIX: &str = "b.";
const CURSOR_VERSION: u64 = 1;
const MAX_CURSOR_CHARS: usize = 4096;
const SINGLE_KEYS: [&str; 8] = [
    "kind",
    "view",
    "skill_id",
    "path",
    "level",
    "content_hash",
    "offset",
    "version",
];
const BATCH_KEYS: [&str; 6] = [
    "names",
    "levels",
    "index",
    "offset",
    "content_hash",
    "version",
];
const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
static NULL: Value = Value::Null;

/// A refusal: `Cursor` is Python's `CursorError` text, `Internal` the text of
/// any other exception the tool answers as `internal_error`.
#[derive(Debug)]
pub(super) enum Fail {
    Cursor(String),
    Internal(String),
}

pub(super) fn cursor_error(message: &str) -> Fail {
    Fail::Cursor(message.to_owned())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Skill,
    File,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Skill => "skill",
            Self::File => "file",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum View {
    Brief,
    Full,
}

impl View {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Brief => "brief",
            Self::Full => "full",
        }
    }
}

/// Python `CursorState`: the identity needed to continue one content stream.
#[derive(Clone, Debug)]
pub(super) struct CursorState {
    pub(super) kind: Kind,
    pub(super) view: View,
    pub(super) skill_id: String,
    pub(super) path: Option<String>,
    pub(super) level: Option<String>,
    pub(super) content_hash: String,
    pub(super) offset: usize,
}

/// Python `BatchCursor`: the identity needed to continue one batch.
#[derive(Clone, Debug)]
pub(super) struct BatchCursor {
    pub(super) names: Vec<String>,
    pub(super) levels: BTreeMap<String, String>,
    pub(super) index: usize,
    pub(super) offset: usize,
    pub(super) content_hash: String,
}

/// Python `content_hash` over `json.dumps(bodies, ensure_ascii=False)` with its
/// default `", "` separators (`_batch.py:55-56`).
pub(super) fn batch_hash(bodies: &[(String, String)]) -> String {
    let items: Vec<String> = bodies
        .iter()
        .map(|(identity, content)| format!("[{}, {}]", json_str(identity), json_str(content)))
        .collect();
    sha256_hex(&format!("[{}]", items.join(", ")))
}

/// Python `encode_cursor` (`_paging.py:42-44`).
pub(super) fn encode_cursor(state: &CursorState) -> String {
    let payload = format!(
        "{{\"content_hash\":{},\"kind\":{},\"level\":{},\"offset\":{},\"path\":{},\"skill_id\":{},\"version\":{CURSOR_VERSION},\"view\":{}}}",
        json_str(&state.content_hash),
        json_str(state.kind.as_str()),
        json_opt(state.level.as_deref()),
        state.offset,
        json_opt(state.path.as_deref()),
        json_str(&state.skill_id),
        json_str(state.view.as_str()),
    );
    encode_base64(ascii_escaped(&payload).as_bytes())
}

/// Python `encode_batch_cursor` (`_batch.py:63-71`).
pub(super) fn encode_batch_cursor(state: &BatchCursor) -> Result<String, Fail> {
    let levels: Vec<String> = state
        .levels
        .iter()
        .map(|(identity, level)| format!("{}:{}", json_str(identity), json_str(level)))
        .collect();
    let names: Vec<String> = state.names.iter().map(|name| json_str(name)).collect();
    let payload = format!(
        "{{\"content_hash\":{},\"index\":{},\"levels\":{{{}}},\"names\":[{}],\"offset\":{},\"version\":{CURSOR_VERSION}}}",
        json_str(&state.content_hash),
        state.index,
        levels.join(","),
        names.join(","),
        state.offset,
    );
    let encoded = format!(
        "{BATCH_PREFIX}{}",
        encode_base64(ascii_escaped(&payload).as_bytes())
    );
    if encoded.chars().count() > MAX_CURSOR_CHARS {
        return Err(Fail::Internal(
            "Batch is too large to continue; request fewer names".to_owned(),
        ));
    }
    Ok(encoded)
}

/// Python `decode_cursor` (`_paging.py:47-93`), checks in its order.
pub(super) fn decode_cursor(value: &str, expected: Kind) -> Result<CursorState, Fail> {
    if value.is_empty() || value.chars().count() > MAX_CURSOR_CHARS {
        return Err(cursor_error("Cursor is malformed"));
    }
    let map = decode_object(value, &SINGLE_KEYS)?;
    if !is_python_one(field(&map, "version")) {
        return Err(cursor_error("Cursor version is unsupported"));
    }
    let kind = match field(&map, "kind").as_str() {
        Some("skill") => Kind::Skill,
        Some("file") => Kind::File,
        _ => return Err(cursor_error("Cursor belongs to a different tool")),
    };
    if kind != expected {
        return Err(cursor_error("Cursor belongs to a different tool"));
    }
    let view = match field(&map, "view").as_str() {
        Some("brief") => View::Brief,
        Some("full") => View::Full,
        _ => return Err(cursor_error("Cursor view is invalid")),
    };
    let skill_id = match field(&map, "skill_id").as_str() {
        Some(skill_id) if !skill_id.is_empty() => skill_id.to_owned(),
        _ => return Err(cursor_error("Cursor skill identity is invalid")),
    };
    let path = field(&map, "path");
    if kind == Kind::Skill && !path.is_null() {
        return Err(cursor_error("Skill cursor cannot contain a file path"));
    }
    let path = match (kind, path.as_str()) {
        (Kind::Skill, _) => None,
        (Kind::File, Some(path)) if !path.is_empty() => Some(path.to_owned()),
        (Kind::File, _) => return Err(cursor_error("File cursor requires a path")),
    };
    let level = match field(&map, "level") {
        Value::Null => None,
        Value::String(level) => Some(level.clone()),
        _ => return Err(cursor_error("Cursor level is invalid")),
    };
    let content_hash = hash_field(&map)?;
    let offset =
        count_field(&map, "offset").ok_or_else(|| cursor_error("Cursor offset is invalid"))?;
    Ok(CursorState {
        kind,
        view,
        skill_id,
        path,
        level,
        content_hash,
        offset,
    })
}

/// Python `decode_batch_cursor` (`_batch.py:74-115`), checks in its order.
pub(super) fn decode_batch_cursor(value: &str) -> Result<BatchCursor, Fail> {
    let Some(body) = value.strip_prefix(BATCH_PREFIX) else {
        return Err(cursor_error("Cursor is malformed"));
    };
    if value.chars().count() > MAX_CURSOR_CHARS {
        return Err(cursor_error("Cursor is malformed"));
    }
    let map = decode_object(body, &BATCH_KEYS)?;
    let names = match field(&map, "names") {
        Value::Array(names) if !names.is_empty() => names
            .iter()
            .map(|name| {
                name.as_str()
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned)
            })
            .collect::<Option<Vec<_>>>(),
        _ => None,
    }
    .ok_or_else(|| cursor_error("Cursor names are invalid"))?;
    let levels = match field(&map, "levels") {
        Value::Object(levels) => levels
            .iter()
            .map(|(identity, level)| {
                level
                    .as_str()
                    .map(|level| (identity.clone(), level.to_owned()))
            })
            .collect::<Option<BTreeMap<_, _>>>(),
        _ => None,
    }
    .ok_or_else(|| cursor_error("Cursor levels are invalid"))?;
    let index =
        count_field(&map, "index").ok_or_else(|| cursor_error("Cursor index is invalid"))?;
    let offset =
        count_field(&map, "offset").ok_or_else(|| cursor_error("Cursor offset is invalid"))?;
    let version =
        count_field(&map, "version").ok_or_else(|| cursor_error("Cursor version is invalid"))?;
    if u64::try_from(version).ok() != Some(CURSOR_VERSION) {
        return Err(cursor_error("Cursor version is unsupported"));
    }
    let content_hash = hash_field(&map)?;
    Ok(BatchCursor {
        names,
        levels,
        index,
        offset,
        content_hash,
    })
}

/// Pad, decode strictly, parse, then require exactly `keys`.
fn decode_object(body: &str, keys: &[&str]) -> Result<Map<String, Value>, Fail> {
    if !body.is_ascii() {
        // `base64.b64decode` raises a plain ValueError, which the tool
        // answers as an internal error.
        return Err(Fail::Internal(
            "string argument should contain only ASCII characters".to_owned(),
        ));
    }
    let payload = decode_base64(body)
        .and_then(|raw| String::from_utf8(raw).ok())
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .ok_or_else(|| cursor_error("Cursor is malformed"))?;
    match payload {
        Value::Object(map)
            if map.len() == keys.len() && keys.iter().all(|key| map.contains_key(*key)) =>
        {
            Ok(map)
        }
        _ => Err(cursor_error("Cursor has an invalid shape")),
    }
}

fn field<'a>(map: &'a Map<String, Value>, key: &str) -> &'a Value {
    map.get(key).unwrap_or(&NULL)
}

/// Python's `isinstance(n, int) and not isinstance(n, bool) and n >= 0`.
fn count_field(map: &Map<String, Value>, key: &str) -> Option<usize> {
    field(map, key)
        .as_u64()
        .and_then(|count| usize::try_from(count).ok())
}

fn hash_field(map: &Map<String, Value>) -> Result<String, Fail> {
    match field(map, "content_hash").as_str() {
        Some(hash)
            if hash.len() == 64
                && hash
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)) =>
        {
            Ok(hash.to_owned())
        }
        _ => Err(cursor_error("Cursor content hash is invalid")),
    }
}

/// Python's `version != 1` is false for `1`, `1.0` and `True`.
fn is_python_one(value: &Value) -> bool {
    match value {
        Value::Bool(flag) => *flag,
        Value::Number(number) => {
            number.as_u64() == Some(1)
                || number
                    .as_f64()
                    .is_some_and(|float| float.to_bits() == 1.0_f64.to_bits())
        }
        _ => false,
    }
}

/// One JSON string as serde writes it, which matches Python's
/// `ensure_ascii=False` escapes.
pub(super) fn json_str(value: &str) -> String {
    Value::from(value).to_string()
}

fn json_opt(value: Option<&str>) -> String {
    value.map_or_else(|| "null".to_owned(), json_str)
}

/// Python's `ensure_ascii=True`: every character past `~` becomes `\uXXXX`
/// (UTF-16 units). Serde already writes Python's control escapes.
fn ascii_escaped(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    for character in json.chars() {
        if character <= '~' {
            out.push(character);
            continue;
        }
        let mut units = [0_u16; 2];
        for unit in character.encode_utf16(&mut units).iter() {
            // Writing into a String cannot fail.
            let _ = write!(out, "\\u{unit:04x}");
        }
    }
    out
}

/// `base64.urlsafe_b64encode(raw).rstrip("=")`.
fn encode_base64(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let mut block = [0_u8; 3];
        for (slot, byte) in block.iter_mut().zip(chunk) {
            *slot = *byte;
        }
        let bits = (u32::from(block[0]) << 16) | (u32::from(block[1]) << 8) | u32::from(block[2]);
        for position in 0..=chunk.len() {
            let shift = 18 - 6 * position;
            let index = usize::try_from((bits >> shift) & 0x3f).unwrap_or_default();
            if let Some(symbol) = BASE64.get(index) {
                out.push(char::from(*symbol));
            }
        }
    }
    out
}

/// `base64.b64decode(value + padding, altchars=b"-_", validate=True)`: both
/// alphabets decode, `=` only as at most two trailing pads in total.
fn decode_base64(value: &str) -> Option<Vec<u8>> {
    let data = value.trim_end_matches('=');
    let own_padding = value.len() - data.len();
    let added_padding = (4 - value.len() % 4) % 4;
    if own_padding + added_padding > 2 || data.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(data.len() * 3 / 4);
    let mut bits: u32 = 0;
    let mut held: u32 = 0;
    for byte in data.bytes() {
        let sextet = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return None,
        };
        bits = ((bits << 6) | u32::from(sextet)) & 0xffff;
        held += 6;
        if held >= 8 {
            held -= 8;
            out.push(u8::try_from((bits >> held) & 0xff).ok()?);
        }
    }
    Some(out)
}
