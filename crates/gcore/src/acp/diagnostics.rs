//! Credential redaction for ACP diagnostics.

use serde_json::{Map, Value};

use super::ChildEnvironment;
use super::transport::STDERR_RING;

pub(crate) const REDACTED: &str = "[REDACTED]";
const COMPACT_STDERR_TAIL: usize = 300;

/// Nonempty values of admitted environment keys whose names contain KEY, TOKEN or
/// SECRET (ASCII case-insensitive), longest first so overlapping values redact whole.
pub(crate) fn credential_values(env: &ChildEnvironment) -> Vec<String> {
    let mut values: Vec<String> = env
        .iter()
        .filter(|(key, _)| {
            let key = key.to_string_lossy().to_ascii_uppercase();
            ["KEY", "TOKEN", "SECRET"]
                .iter()
                .any(|marker| key.contains(marker))
        })
        .map(|(_, value)| value.to_string_lossy().into_owned())
        .filter(|value| !value.is_empty())
        .collect();
    values.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    values.dedup();
    values
}

pub(crate) fn redact<S: AsRef<str>>(text: &str, credentials: &[S]) -> String {
    let mut text = text.to_owned();
    for credential in credentials {
        let credential = credential.as_ref();
        if !credential.is_empty() && text.contains(credential) {
            text = text.replace(credential, REDACTED);
        }
    }
    text
}

/// Redacted text of the stderr ring. A full ring may have dropped the start of a
/// credential, and the rest no longer matches the whole value. So the longest leading
/// end of any credential is removed, until none is left: removing one can cut into
/// another credential that overlaps it.
pub(crate) fn redact_stderr<S: AsRef<str>>(mut ring: &[u8], credentials: &[S]) -> String {
    if ring.len() >= STDERR_RING {
        while let Some(clipped) = credentials
            .iter()
            .filter_map(|credential| {
                let credential = credential.as_ref().as_bytes();
                (1..credential.len())
                    .map(|start| &credential[start..])
                    .find(|end| ring.starts_with(end))
                    .map(<[u8]>::len)
            })
            .max()
        {
            ring = &ring[clipped..];
        }
    }
    redact(&String::from_utf8_lossy(ring), credentials)
}

/// Diagnostic copy of a provider value with credentials redacted from every string,
/// object keys included. Provider wire values are never passed through it.
pub(crate) fn redact_json<S: AsRef<str>>(value: &Value, credentials: &[S]) -> Value {
    match value {
        Value::String(text) => Value::String(redact(text, credentials)),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| redact_json(item, credentials))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, item)| (redact(key, credentials), redact_json(item, credentials)))
                .collect::<Map<_, _>>(),
        ),
        other => other.clone(),
    }
}

/// Python `repr()` of a provider value with credentials redacted. Each string,
/// object keys included, is redacted before repr escapes its quotes and backslashes, so an escaped
/// credential cannot survive; the text is redacted again after formatting.
pub(crate) fn redacted_repr<S: AsRef<str>>(value: &Value, credentials: &[S]) -> String {
    let shown = super::content::py_repr(&redact_json(value, credentials));
    redact(&shown, credentials)
}

/// Redact first, then keep the first or last `limit` characters.
pub(crate) fn diagnostic_excerpt<S: AsRef<str>>(
    text: &str,
    credentials: &[S],
    limit: usize,
    tail: bool,
) -> String {
    let redacted = redact(text, credentials);
    let count = redacted.chars().count();
    if count <= limit {
        return redacted;
    }
    if tail {
        redacted.chars().skip(count - limit).collect()
    } else {
        redacted.chars().take(limit).collect()
    }
}

/// Python `_compact_stderr`: stripped nonblank lines joined by spaces, keeping the
/// last 300 characters behind `...`. Redaction happens before truncation.
pub(crate) fn compact_stderr<S: AsRef<str>>(bytes: &[u8], credentials: &[S]) -> Option<String> {
    let text = redact_stderr(bytes, credentials);
    let joined = super::content::py_splitlines(&text)
        .into_iter()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if joined.is_empty() {
        return None;
    }
    let count = joined.chars().count();
    if count <= COMPACT_STDERR_TAIL {
        return Some(joined);
    }
    let tail: String = joined.chars().skip(count - COMPACT_STDERR_TAIL).collect();
    Some(format!("...{tail}"))
}

pub(crate) fn initialize_diagnostic<S: AsRef<str>>(
    provider: &str,
    display: &str,
    purpose: &str,
    reply: &Value,
    credentials: &[S],
) -> Value {
    serde_json::json!({
        "provider": provider,
        "provider_display": display,
        "purpose": purpose,
        "payload": redact_json(reply, credentials),
    })
}

#[test]
fn diagnostic_excerpt_lengths_stay_bounded_after_redaction() {
    let credential = "synthetic-prefix".repeat(6) + "synthetic-suffix";
    for limit in [80, 200, 300] {
        let visible = "é".repeat(limit - "[REDACTED]".len());
        let trim_head = "h".repeat(limit);
        let trim_tail = "t".repeat(limit);
        let head = format!("{visible}{credential}{trim_tail}");
        let tail = format!("{trim_head}{credential}{visible}");
        assert_eq!(
            diagnostic_excerpt(&head, &[&credential], limit, false),
            format!("{visible}[REDACTED]"),
        );
        assert_eq!(
            diagnostic_excerpt(&tail, &[&credential], limit, true),
            format!("[REDACTED]{visible}"),
        );
    }
}
