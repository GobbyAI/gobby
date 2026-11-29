//! The response places the recorder's secret registry writes, and name redaction around them.
//!
//! The port of `capture_response_secrets`, `registry_places` and `redact_secrets(..., keep)` in
//! `tests/contracts/recorder_v3_redact.py` and `tests/contracts/http_corpus.py`, for the pointer
//! fields of `RESPONSE_SECRET_FIELDS` and the places of `CONFINED_FIELDS` in
//! `tests/contracts/pilot_policy.json`, which both engines read.
//!
//! A pointer field applies to a response of its route. Python registers the value at its place
//! (for a `#password` selector, the DSN's password) and the registry then writes every occurrence
//! as `@redacted:<kind>@`. `write_declared` does the same with the value it finds, so a recording,
//! which already holds the placeholder, and a live answer, which holds the value, meet in one form.
//! The kept places are then exactly Python's: a pointer field whose place is the kind's
//! placeholder, or for a component selector holds it, or is present and empty; and a confined
//! place that is exactly its placeholder. `write_confined` writes a confined place that holds a
//! value the run confines for its kind as that placeholder and refuses any other value there.
//! `redact_except` name-redacts every other `SECRET_KEYS` value, as the v2 rule does.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::OnceLock;

use gobby_test_support::corpus_v2;
use serde_json::Value;

use super::corpus::Case;

/// The pointer field selector that names a DSN's password component.
const PASSWORD_COMPONENT: &str = "password";
/// The ASCII whitespace a DSN may start with before its URI scheme (Python `DSN_LEADING_SPACE`).
const DSN_LEADING_SPACE: [char; 6] = [' ', '\t', '\n', '\r', '\x0b', '\x0c'];
/// The route of a field that applies to every response.
const ANY_ROUTE: &str = "*";

/// One declared pointer field: its route, its place, its component selector and its kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Field {
    pub route: String,
    pub pointer: String,
    pub component: Option<String>,
    /// A `query` selector names one query parameter of the place; the place itself is not
    /// written for it.
    pub query: bool,
    pub kind: String,
}

/// The declarations of one engine run: the pointer fields and the confined places.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Declarations {
    pub fields: Vec<Field>,
    /// Each confined place with its kind.
    pub confined: Vec<(String, String)>,
}

/// A confined place holding a value the run does not confine for its kind (Python
/// `ConfinedFieldMismatchError`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfinedMismatch {
    pub kind: String,
    pub place: String,
}

impl std::fmt::Display for ConfinedMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the confined {} place {} holds another value",
            self.kind, self.place
        )
    }
}

/// The text that replaces every form of a registered value of `kind` (Python `placeholder`).
pub fn placeholder(kind: &str) -> String {
    format!("@redacted:{kind}@")
}

/// The declarations of `tests/contracts/pilot_policy.json`, read once.
pub fn declarations() -> &'static Declarations {
    static TABLE: OnceLock<Declarations> = OnceLock::new();
    TABLE.get_or_init(|| {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/contracts/pilot_policy.json");
        let policy: Value = serde_json::from_slice(&std::fs::read(&path).expect("read the policy"))
            .expect("the pilot policy is JSON");
        parse_declarations(&policy)
    })
}

/// The pointer fields and confined places of a policy document; key and cookie fields have no
/// place and are skipped.
pub fn parse_declarations(policy: &Value) -> Declarations {
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let fields = policy["RESPONSE_SECRET_FIELDS"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|spec| {
            let (pointer, component) = match spec["pointer"].as_str()?.split_once('#') {
                Some((pointer, part)) => (pointer.to_owned(), Some(part.to_owned())),
                None => (spec["pointer"].as_str()?.to_owned(), None),
            };
            Some(Field {
                route: text(&spec["route"]),
                pointer,
                component,
                query: spec.get("query").is_some(),
                kind: text(&spec["kind"]),
            })
        })
        .collect();
    let confined = policy["CONFINED_FIELDS"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|spec| {
            let kind = text(&spec["kind"]);
            spec["places"]
                .as_array()
                .into_iter()
                .flatten()
                .map(move |place| (text(place), kind.clone()))
        })
        .collect();
    Declarations { fields, confined }
}

/// The route of a case's response, as Python's `_route` names it: `<METHOD> <path>`.
pub fn case_route(case: &Case) -> String {
    match &case.request {
        Some(request) => format!(
            "{} {}",
            request["method"].as_str().unwrap_or_default(),
            request["path"].as_str().unwrap_or_default()
        ),
        None => {
            let invocation = case.invocation.clone().unwrap_or(Value::Null);
            format!(
                "POST /api/mcp/{}/tools/{}",
                invocation["server"].as_str().unwrap_or_default(),
                invocation["tool"].as_str().unwrap_or_default()
            )
        }
    }
}

/// Whether a field declared for `declared` applies to a response of `route` (Python
/// `_selects_route`): the same route, every route, or a template with the route's method.
pub fn selects_route(declared: &str, route: &str) -> bool {
    if declared == ANY_ROUTE || declared == route {
        return true;
    }
    let (Some((method, template)), Some((sent, path))) =
        (declared.split_once(' '), route.split_once(' '))
    else {
        return false;
    };
    let path = path.split('?').next().unwrap_or_default();
    template.contains('{') && method == sent && template_matches(template, path)
}

/// Whether `path` matches a ledger template: `{name}` takes one segment and `{name:path}` takes
/// one or more remaining segments.
fn template_matches(template: &str, path: &str) -> bool {
    let parts: Vec<&str> = template.trim_matches('/').split('/').collect();
    let segments: Vec<&str> = path.trim_matches('/').split('/').collect();
    for (index, part) in parts.iter().enumerate() {
        if part.starts_with('{') && part.ends_with(":path}") {
            return index + 1 == parts.len()
                && segments.len() > index
                && segments[index..].iter().all(|segment| !segment.is_empty());
        }
        let Some(segment) = segments.get(index) else {
            return false;
        };
        let parameter = part.starts_with('{') && part.ends_with('}');
        if segment.is_empty() || (!parameter && part != segment) {
            return false;
        }
    }
    parts.len() == segments.len()
}

/// The password of a DSN in URL or libpq keyword form (Python `dsn_password`), percent-decoded
/// for the URL form and unquoted and unescaped for the keyword form.
pub fn dsn_password(dsn: &str) -> Option<String> {
    dsn_password_span(dsn).map(|(_, password)| password)
}

/// What follows the `scheme://` a DSN starts with after leading space, or None (Python
/// `_dsn_uri_rest`). Any RFC 3986 scheme in any case counts, whether libpq would accept it or
/// not, so a recorded case that writes an invalid DSN still has its password captured and every
/// echo redacted. A keyword conninfo string starts with `key=`, so `://` inside a keyword value
/// never reads as a URI.
fn dsn_uri_rest(dsn: &str) -> Option<&str> {
    let (scheme, rest) = dsn
        .trim_start_matches(DSN_LEADING_SPACE)
        .split_once("://")?;
    let mut chars = scheme.chars();
    let valid = chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'));
    valid.then_some(rest)
}

/// The text of a DSN's password as it is written in the DSN, with the password it reads as. The
/// written text is the URL userinfo password, or the keyword value without its quotes.
fn dsn_password_span(dsn: &str) -> Option<(String, String)> {
    if let Some(rest) = dsn_uri_rest(dsn) {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        let (userinfo, _) = authority.rsplit_once('@')?;
        let (_, password) = userinfo.split_once(':')?;
        let decoded = percent_decode(password);
        return (!decoded.is_empty()).then(|| (password.to_owned(), decoded));
    }
    let (written, password) = conninfo_values(dsn)?
        .into_iter()
        .rfind(|(keyword, _, _)| keyword == PASSWORD_COMPONENT)
        .map(|(_, written, password)| (written, password))?;
    (!password.is_empty()).then_some((written, password))
}

/// Every `keyword = value` pair of a libpq keyword conninfo string, as `PQconninfoParse` reads
/// it (psycopg `conninfo_to_dict`): whitespace may surround `=`; a value is a single-quoted
/// string or a run of non-whitespace, and a backslash takes the next character literally. Each
/// pair carries its keyword, the value's text inside any quotes, and the value it reads as. A
/// string with a keyword without `=` or an unterminated quote has none. Unlike libpq, an unknown
/// keyword is not refused, so its password is still read and written.
fn conninfo_values(dsn: &str) -> Option<Vec<(String, String, String)>> {
    let chars: Vec<char> = dsn.chars().collect();
    let skip_space = |mut at: usize| {
        while chars.get(at).is_some_and(|c| c.is_whitespace()) {
            at += 1;
        }
        at
    };
    let mut pairs = Vec::new();
    let mut at = skip_space(0);
    while at < chars.len() {
        let start = at;
        while chars
            .get(at)
            .is_some_and(|c| *c != '=' && !c.is_whitespace())
        {
            at += 1;
        }
        let keyword: String = chars[start..at].iter().collect();
        at = skip_space(at);
        if chars.get(at) != Some(&'=') {
            return None;
        }
        at = skip_space(at + 1);
        let quoted = chars.get(at) == Some(&'\'');
        if quoted {
            at += 1;
        }
        let begin = at;
        let mut value = String::new();
        loop {
            match chars.get(at) {
                None if quoted => return None,
                None => break,
                Some('\'') if quoted => break,
                Some(c) if !quoted && c.is_whitespace() => break,
                Some('\\') => {
                    at += 1;
                    if let Some(next) = chars.get(at) {
                        value.push(*next);
                        at += 1;
                    }
                }
                Some(c) => {
                    value.push(*c);
                    at += 1;
                }
            }
        }
        let written: String = chars[begin..at].iter().collect();
        if quoted {
            at += 1;
        }
        pairs.push((keyword, written, value));
        at = skip_space(at);
    }
    Some(pairs)
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let hex = bytes
            .get(index + 1..index + 3)
            .and_then(|pair| std::str::from_utf8(pair).ok())
            .and_then(|pair| u8::from_str_radix(pair, 16).ok());
        match (bytes[index], hex) {
            (b'%', Some(byte)) => {
                out.push(byte);
                index += 3;
            }
            (byte, _) => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The forms of the value a field registers from `response`: the whole string at its place, or
/// for a component selector the component as the place writes it and the value it reads as,
/// written form first. A query field and an empty, absent or non-string place register none.
fn registered_forms(response: &Value, field: &Field) -> Option<Vec<String>> {
    if field.query {
        return None;
    }
    let value = response.pointer(&field.pointer)?.as_str()?;
    let (written, found) = match field.component.as_deref() {
        None => Some((value.to_owned(), value.to_owned())),
        Some(PASSWORD_COMPONENT) => dsn_password_span(value),
        Some(_) => None,
    }?;
    if found.is_empty() || found == placeholder(&field.kind) {
        return None;
    }
    let mut forms = vec![written];
    if forms[0] != found {
        forms.push(found);
    }
    Some(forms)
}

/// Write every occurrence of `value` in the strings of `document` as `written`.
fn replace_everywhere(document: &mut Value, value: &str, written: &str) {
    match document {
        Value::String(text) if text.contains(value) => *text = text.replace(value, written),
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| replace_everywhere(item, value, written)),
        Value::Object(object) => object
            .values_mut()
            .for_each(|item| replace_everywhere(item, value, written)),
        _ => {}
    }
}

/// `response` with each value a field of `route` declares written as its placeholder, and the
/// pointers of the places the registry wrote (Python `capture_response_secrets`, the registry's
/// redaction of those values, then `registry_places`).
pub fn write_declared(
    response: &Value,
    route: &str,
    declarations: &Declarations,
) -> (Value, BTreeSet<String>) {
    let fields: Vec<&Field> = declarations
        .fields
        .iter()
        .filter(|field| selects_route(&field.route, route))
        .collect();
    let mut written = response.clone();
    for field in &fields {
        for value in registered_forms(&written, field).into_iter().flatten() {
            if !value.is_empty() {
                replace_everywhere(&mut written, &value, &placeholder(&field.kind));
            }
        }
    }
    let mut kept = BTreeSet::new();
    for field in &fields {
        let Some(value) = written.pointer(&field.pointer) else {
            continue;
        };
        let target = placeholder(&field.kind);
        let held = value.as_str().is_some_and(|text| {
            text.is_empty()
                || text == target
                || (field.component.is_some() && text.contains(&target))
        });
        if held {
            kept.insert(field.pointer.clone());
        }
    }
    for (place, kind) in &declarations.confined {
        if written.pointer(place).and_then(Value::as_str) == Some(placeholder(kind).as_str()) {
            kept.insert(place.clone());
        }
    }
    (written, kept)
}

/// `response` with each confined place that holds a value `held` confines for the place's kind
/// written as the kind's placeholder (Python `redact_confined`). `held` is the run's confined
/// values as `(kind, value)` pairs. An absent, null or empty place is left as it is; a place
/// holding any other value is refused.
pub fn write_confined(
    response: &Value,
    declarations: &Declarations,
    held: &[(String, String)],
) -> Result<Value, ConfinedMismatch> {
    let mut written = response.clone();
    for (place, kind) in &declarations.confined {
        let Some(value) = written.pointer_mut(place) else {
            continue;
        };
        if value.is_null() || value.as_str() == Some("") {
            continue;
        }
        let confined = value.as_str().is_some_and(|text| {
            held.iter()
                .any(|(held_kind, held_value)| held_kind == kind && held_value == text)
        });
        if !confined {
            return Err(ConfinedMismatch {
                kind: kind.clone(),
                place: place.clone(),
            });
        }
        *value = Value::String(placeholder(kind));
    }
    Ok(written)
}

/// `write_declared` for one case's response under the shared declarations.
pub fn written_response(case: &Case, response: &Value) -> (Value, BTreeSet<String>) {
    write_declared(response, &case_route(case), declarations())
}

/// Replace the value of every `SECRET_KEYS` key of `document` at any depth with `SECRET`, except
/// at a pointer of `kept`, which stays as it is (Python `redact_secrets(value, keep)`).
pub fn redact_except(document: &Value, kept: &BTreeSet<String>) -> Value {
    redact_at(document, kept, "")
}

fn redact_at(value: &Value, kept: &BTreeSet<String>, at: &str) -> Value {
    match value {
        Value::Object(object) => Value::Object(
            object
                .iter()
                .map(|(key, item)| {
                    let pointer = format!("{at}/{}", key.replace('~', "~0").replace('/', "~1"));
                    let redacted = if kept.contains(&pointer) {
                        item.clone()
                    } else if corpus_v2::SECRET_KEYS.contains(&key.as_str()) {
                        Value::String(corpus_v2::SECRET.to_owned())
                    } else {
                        redact_at(item, kept, &pointer)
                    };
                    (key.clone(), redacted)
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .enumerate()
                .map(|(index, item)| redact_at(item, kept, &format!("{at}/{index}")))
                .collect(),
        ),
        other => other.clone(),
    }
}
