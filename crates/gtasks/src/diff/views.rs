//! Page assembly for the diff pager: lossless content encoding, Python's serialized size
//! and the budget fit (`tasks/diff_paging.py:284-302,393-420,578-716`,
//! `tasks/diff_manifest.py:55-65`).

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::DiffError;

/// `{"encoding": "utf-8", "text"}` for valid UTF-8, else `{"encoding": "base64", "data"}`
/// (`encode_bytes`).
pub(super) fn encode_bytes(value: &[u8]) -> Value {
    match std::str::from_utf8(value) {
        Ok(text) => json!({"encoding": "utf-8", "text": text}),
        Err(_) => json!({"encoding": "base64", "data": STANDARD.encode(value)}),
    }
}

/// `_encode_window`: a window that ends inside a UTF-8 sequence serves the complete prefix.
/// Returns the encoded content and the number of raw bytes it serves.
fn encode_window(value: &[u8]) -> (Value, usize) {
    if value.is_empty() {
        return (json!({"encoding": "utf-8", "text": ""}), 0);
    }
    match std::str::from_utf8(value) {
        Ok(text) => (json!({"encoding": "utf-8", "text": text}), value.len()),
        // Python's "unexpected end of data" at the end of a window with a nonempty prefix.
        Err(error) if error.error_len().is_none() && error.valid_up_to() > 0 => {
            let prefix = &value[..error.valid_up_to()];
            (encode_bytes(prefix), prefix.len())
        }
        Err(_) => (encode_bytes(value), value.len()),
    }
}

/// `_path_selector`: URL-safe unpadded base64 of SHA-256 over `commit NUL path`.
pub(super) fn path_selector(commit: &str, path: &[u8]) -> String {
    let mut digest = Sha256::new();
    digest.update(commit.as_bytes());
    digest.update([0u8]);
    digest.update(path);
    URL_SAFE_NO_PAD.encode(digest.finalize())
}

pub(super) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

/// `_snapshot_hasher`: the digest uncommitted bytes are folded into before `hexdigest`.
pub(super) fn snapshot_hasher(commits: &[String], include_uncommitted: bool) -> Sha256 {
    let mut digest = Sha256::new();
    digest.update(b"gobby-diff-snapshot-v1\0");
    for commit in commits {
        let length = u16::try_from(commit.len()).unwrap_or(u16::MAX);
        digest.update(length.to_be_bytes());
        digest.update(commit.as_bytes());
    }
    digest.update([u8::from(include_uncommitted)]);
    digest
}

/// `_view_hash`: SHA-256 of the sorted-key, compact, ASCII-escaped view description.
pub(super) fn view_hash(
    snapshot_hash: &str,
    view_kind: &str,
    commit: Option<&str>,
    path_selector: Option<&str>,
    include_uncommitted: bool,
) -> String {
    let mut canonical = String::from("{\"commit\":");
    python_json(&json!(commit), &mut canonical);
    canonical.push_str(",\"include_uncommitted\":");
    canonical.push_str(if include_uncommitted { "true" } else { "false" });
    canonical.push_str(",\"path_selector\":");
    python_json(&json!(path_selector), &mut canonical);
    canonical.push_str(",\"rendering\":\"git-no-ext-diff-no-textconv-v1\",\"snapshot_hash\":");
    python_json(&json!(snapshot_hash), &mut canonical);
    canonical.push_str(",\"view_kind\":");
    python_json(&json!(view_kind), &mut canonical);
    canonical.push('}');
    hex(&Sha256::digest(canonical.as_bytes()))
}

/// `json.dumps(value, ensure_ascii=True, separators=(",", ":"))` in the value's key order.
/// Pages hold only strings, integers, booleans and nulls, which Python and serde print alike.
fn python_json(value: &Value, out: &mut String) {
    match value {
        Value::String(text) => python_string(text, out),
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                python_json(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (index, (key, item)) in map.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                python_string(key, out);
                out.push(':');
                python_json(item, out);
            }
            out.push('}');
        }
        other => out.push_str(&other.to_string()),
    }
}

/// Python's ASCII string escaping: printable ASCII stays, the rest become `\uXXXX` (UTF-16).
fn python_string(text: &str, out: &mut String) {
    use std::fmt::Write as _;
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            ' '..='~' => out.push(c),
            _ => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    let _ = write!(out, "\\u{unit:04x}");
                }
            }
        }
    }
    out.push('"');
}

/// `serialized_page_size`.
fn serialized_size(page: &Value) -> usize {
    let mut out = String::new();
    python_json(page, &mut out);
    out.len()
}

/// The inputs of one page before the budget fit.
pub(super) struct PageParts<'a> {
    pub raw_content: &'a [u8],
    pub byte_start: i64,
    pub total_bytes: i64,
    pub commit_candidates: &'a [String],
    pub commits_offset: i64,
    pub commits_limit: i64,
    pub commits_total: usize,
    pub manifest_candidates: &'a [Map<String, Value>],
    pub manifest_offset: i64,
    pub manifest_limit: i64,
    pub manifest_total: i64,
    pub snapshot_hash: &'a str,
    pub view_hash: &'a str,
}

fn count(value: usize) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

impl PageParts<'_> {
    /// `_make_page`.
    fn build(&self, raw_length: usize, commit_count: usize, manifest_count: usize) -> Value {
        let (content, served) = encode_window(&self.raw_content[..raw_length]);
        let byte_end = self.byte_start.saturating_add(count(served));
        let commits_end = self.commits_offset.saturating_add(count(commit_count));
        let manifest_end = self.manifest_offset.saturating_add(count(manifest_count));
        let commits_total = count(self.commits_total);
        json!({
            "content": content,
            "byte_start": self.byte_start,
            "byte_end": byte_end,
            "total_bytes": self.total_bytes,
            "complete": byte_end >= self.total_bytes,
            "commits": {
                "items": &self.commit_candidates[..commit_count],
                "cursor_offset": self.commits_offset,
                "cursor_limit": self.commits_limit,
                "cursor_end": commits_end,
                "total": commits_total,
                "complete": commits_end >= commits_total,
            },
            "manifest": {
                "items": &self.manifest_candidates[..manifest_count],
                "cursor_offset": self.manifest_offset,
                "cursor_limit": self.manifest_limit,
                "cursor_end": manifest_end,
                "total": self.manifest_total,
                "complete": manifest_end >= self.manifest_total,
            },
            "snapshot_hash": self.snapshot_hash,
            "view_hash": self.view_hash,
        })
    }

    /// `_fit_page`: the largest content prefix, then the most commits, then the most
    /// manifest items that keep the serialized page within `max_payload_bytes`.
    pub(super) fn fit(&self, max_payload_bytes: usize) -> Result<Value, DiffError> {
        let raw = self.raw_content;
        let mut minimum_raw = 0;
        if !raw.is_empty() {
            minimum_raw = (1..=raw.len().min(4))
                .find(|candidate| encode_window(&raw[..*candidate]).1 > 0)
                .unwrap_or_else(|| raw.len().min(4));
        }
        let minimum_commits = usize::from(!self.commit_candidates.is_empty());
        let minimum_manifest = usize::from(!self.manifest_candidates.is_empty());
        let minimum_size =
            serialized_size(&self.build(minimum_raw, minimum_commits, minimum_manifest));
        if minimum_size > max_payload_bytes {
            return Err(DiffError::new(
                "result_budget_too_small",
                "serialized page budget cannot fit the minimum advancing page",
                Some(json!({
                    "minimum_bytes": minimum_size,
                    "max_payload_bytes": max_payload_bytes,
                })),
            ));
        }
        let fits = |raw_length, commits, manifest| {
            serialized_size(&self.build(raw_length, commits, manifest)) <= max_payload_bytes
        };
        let (mut low, mut high) = (minimum_raw, raw.len());
        while low < high {
            let middle = (low + high).div_ceil(2);
            if fits(middle, minimum_commits, minimum_manifest) {
                low = middle;
            } else {
                high = middle - 1;
            }
        }
        let mut commit_count = minimum_commits;
        while commit_count < self.commit_candidates.len()
            && fits(low, commit_count + 1, minimum_manifest)
        {
            commit_count += 1;
        }
        let mut manifest_count = minimum_manifest;
        while manifest_count < self.manifest_candidates.len()
            && fits(low, commit_count, manifest_count + 1)
        {
            manifest_count += 1;
        }
        Ok(self.build(low, commit_count, manifest_count))
    }
}
