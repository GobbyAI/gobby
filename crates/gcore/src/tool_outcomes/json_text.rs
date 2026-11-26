//! JSON text read as Python's `json.loads` reads it.
//!
//! Before `serde_json` parses bracket-leading text, a byte scanner rewrites the
//! spellings Python accepts and `serde_json` refuses or reads differently. Outside string
//! literals:
//! - bare `NaN`, `Infinity` and `-Infinity` become `null`, except as the value of an
//!   `error` key, where they become Python's repr (`"nan"`, `"inf"`, `"-inf"`) so the
//!   error stays present, as Python's float is;
//! - a float literal in value position whose value has a magnitude of at least 2^63, or
//!   lies beyond `f64` (Python's infinity), becomes a string of Python's repr of it;
//! - integer text beyond `u64` or below `i64` as the value of a `provenance` key becomes a
//!   string of its own digits, Python's `str()` of that integer;
//! - other integer text in value position beyond `f64`, which Python reads as a big int,
//!   becomes an integer of the same sign that `serde_json` reads as an integral `f64` of
//!   magnitude 10^300, so it stays a present integer beyond `i64`.
//!
//! A number in object-key position is left alone, so the text stays as invalid as Python
//! finds it. Integer text of more than 4,300 digits, which Python's `int()` refuses, makes
//! the text plain, as it is to Python, when the integer comes before the nesting passes
//! the depth Python reads to. In a raw result that is the depth at which Python's parser
//! was measured to run out of stack; integer text met only past it leaves deep text
//! refused for its depth. In an event's output text it is the event ceiling; integer text
//! met only past it leaves the text refused at the ceiling. Inside string literals a lone
//! surrogate escape becomes `�`.

use std::borrow::Cow;

use serde_json::Value;
use serde_json::value::RawValue;

use super::{I64_MAGNITUDE, python_strip};

/// What a string holds when read as JSON container text.
pub(super) enum ContainerText {
    /// A JSON object or array.
    Parsed(Value),
    /// Not container text, to Python as well.
    Plain,
    /// Bracket-leading text the port cannot read as Python reads it.
    Refused,
}

/// Whose rules refused text follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Reading {
    /// A raw result's text: text `serde_json` refuses for its nesting depth, which Python
    /// parses, is refused.
    Raw,
    /// An event's output text: text `serde_json` refuses only for its nesting depth is
    /// read past that limit, as Python reads it, up to [`EVENT_DEPTH_CEILING`].
    Event,
}

/// `serde_json`'s refusal of text nested past its depth limit, which Python parses.
const DEPTH_REFUSAL: &str = "recursion limit exceeded";
/// `serde_json`'s refusal of a number beyond `f64`. The rewrite leaves none in value
/// position, so the refusal is kept only as a fail-closed answer.
const RANGE_REFUSAL: &str = "number out of range";
/// The deepest nesting, outer container included, at which event output text is read;
/// deeper text is refused. Python's parser reads deeper text until it runs out of the
/// calling thread's stack, a depth that varies with the thread and the host, so the port
/// fails closed from a fixed depth instead.
pub(super) const EVENT_DEPTH_CEILING: usize = 10_000;
/// The nesting depth, outer container included, from which Python's parser was measured
/// to run out of stack: the shallowest depth at which Python 3.14 raised `RecursionError`
/// on an 8 MB stack. Raw result text holding integer text Python's `int()` refuses is
/// plain only when that integer comes before this depth. Python's limit follows the
/// calling thread's stack and the host, so from here the text is refused for its depth.
const PYTHON_STACK_DEPTH: usize = 74_377;
/// The most digits Python's `int()` reads from text; `json.loads` refuses longer integer
/// text with a `ValueError`.
const PYTHON_INT_DIGITS: usize = 4_300;
/// The zeros after the `1` of integer text beyond `f64` once rewritten: `serde_json` reads
/// the result as `1e300`, beyond `i64` as the original is, and never zero.
const BEYOND_F64_ZEROS: usize = 300;
/// The nesting kept when text is read past `serde_json`'s limit. The walk reads no deeper
/// than ten levels, so a container below this depth is read as `null`.
const KEPT_DEPTH: usize = 100;

/// A JSON object or array held in a string, read as Python reads it.
pub(super) fn parse_json_container(value: &Value, reading: Reading) -> ContainerText {
    let Some(stripped) = value.as_str().map(python_strip) else {
        return ContainerText::Plain;
    };
    if !stripped.starts_with(['[', '{']) {
        return ContainerText::Plain;
    }
    let spelled = python_json_spellings(stripped);
    if spelled
        .refused_integer_depth
        .is_some_and(|depth| python_reaches(reading, depth))
    {
        return ContainerText::Plain;
    }
    match serde_json::from_str::<Value>(&spelled.text) {
        Ok(parsed) => container(parsed),
        Err(error) => {
            let reason = error.to_string();
            if reason.starts_with(DEPTH_REFUSAL) && reading == Reading::Event {
                read_past_depth(&spelled)
            } else if reason.starts_with(DEPTH_REFUSAL) || reason.starts_with(RANGE_REFUSAL) {
                ContainerText::Refused
            } else {
                ContainerText::Plain
            }
        }
    }
}

/// Whether Python's `json.loads`, as `reading` follows it, reaches integer text met once
/// the nesting has reached `depth` levels, so that its `int()` refuses the text.
fn python_reaches(reading: Reading, depth: usize) -> bool {
    match reading {
        Reading::Raw => depth < PYTHON_STACK_DEPTH,
        Reading::Event => depth <= EVENT_DEPTH_CEILING,
    }
}

fn container(parsed: Value) -> ContainerText {
    if parsed.is_object() || parsed.is_array() {
        ContainerText::Parsed(parsed)
    } else {
        ContainerText::Plain
    }
}

/// Text `serde_json` refused for its depth: refused past [`EVENT_DEPTH_CEILING`] levels,
/// plain when it is not JSON, otherwise its value with every container below
/// [`KEPT_DEPTH`] read as `null`.
fn read_past_depth(spelled: &Spelled<'_>) -> ContainerText {
    if spelled.max_depth > EVENT_DEPTH_CEILING {
        return ContainerText::Refused;
    }
    // A raw value is checked for its syntax without a depth limit.
    if serde_json::from_str::<&RawValue>(&spelled.text).is_err() {
        return ContainerText::Plain;
    }
    match serde_json::from_str::<Value>(&elide_below(&spelled.text, KEPT_DEPTH)) {
        Ok(parsed) => container(parsed),
        // The rewrite leaves no integer text beyond `f64` in value position.
        Err(error) if error.to_string().starts_with(RANGE_REFUSAL) => ContainerText::Refused,
        Err(_) => ContainerText::Plain,
    }
}

/// The index just past the string literal whose opening quote is at `at`.
fn string_end(bytes: &[u8], at: usize) -> usize {
    let mut at = at + 1;
    while at < bytes.len() {
        match bytes[at] {
            b'\\' => at += 2,
            b'"' => return at + 1,
            _ => at += 1,
        }
    }
    bytes.len()
}

/// Valid JSON text with every container that opens below `kept` levels replaced by
/// `null`.
fn elide_below(text: &str, kept: usize) -> String {
    let bytes = text.as_bytes();
    let mut elided = String::new();
    let mut copied = 0;
    let mut depth = 0usize;
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'"' => {
                at = string_end(bytes, at);
                continue;
            }
            b'[' | b'{' => {
                depth += 1;
                if depth == kept + 1 {
                    elided.push_str(&text[copied..at]);
                    elided.push_str("null");
                }
            }
            b']' | b'}' => {
                if depth == kept + 1 {
                    copied = at + 1;
                }
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
        at += 1;
    }
    elided.push_str(&text[copied..]);
    elided
}

/// The UTF-16 unit of a `\uXXXX` escape starting at `at`.
fn unicode_escape(bytes: &[u8], at: usize) -> Option<u16> {
    let [b'\\', b'u', hex @ ..] = bytes.get(at..at + 6)? else {
        return None;
    };
    hex.iter().try_fold(0u16, |unit, digit| {
        let nibble = (*digit as char).to_digit(16)?;
        Some(unit << 4 | nibble as u16)
    })
}

/// Python's `repr` of a float: the shortest round-trip digits, positional with at least
/// one fractional digit for a decimal exponent from -4 to 15, otherwise scientific with
/// a signed exponent of at least two digits.
pub(super) fn python_float_repr(float: f64) -> String {
    if !float.is_finite() {
        return match (float.is_nan(), float.is_sign_negative()) {
            (true, _) => "nan".into(),
            (false, true) => "-inf".into(),
            (false, false) => "inf".into(),
        };
    }
    let scientific = format!("{float:e}");
    let (mantissa, exponent) = scientific
        .split_once('e')
        .expect("a finite float formats with an exponent");
    let exponent: i32 = exponent.parse().expect("the exponent is decimal");
    if (-4..16).contains(&exponent) {
        let positional = float.to_string();
        return if positional.contains('.') {
            positional
        } else {
            format!("{positional}.0")
        };
    }
    let sign = if exponent < 0 { '-' } else { '+' };
    format!("{mantissa}e{sign}{:02}", exponent.unsigned_abs())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NumberToken {
    Integer,
    Float,
}

/// The kind of a token of JSON number grammar (`-?(0|[1-9][0-9]*)(\.[0-9]+)?([eE][+-]?[0-9]+)?`),
/// or `None` for any other token.
fn json_number(token: &[u8]) -> Option<NumberToken> {
    let digits = |from: usize| {
        token[from..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count()
    };
    let mut at = usize::from(token.first() == Some(&b'-'));
    match token.get(at) {
        Some(b'0') => at += 1,
        Some(b'1'..=b'9') => at += digits(at),
        _ => return None,
    }
    let mut kind = NumberToken::Integer;
    if token.get(at) == Some(&b'.') {
        let fraction = digits(at + 1);
        if fraction == 0 {
            return None;
        }
        at += 1 + fraction;
        kind = NumberToken::Float;
    }
    if matches!(token.get(at), Some(b'e' | b'E')) {
        at += 1;
        if matches!(token.get(at), Some(b'+' | b'-')) {
            at += 1;
        }
        let exponent = digits(at);
        if exponent == 0 {
            return None;
        }
        at += exponent;
        kind = NumberToken::Float;
    }
    (at == token.len()).then_some(kind)
}

/// The rewrite of a number token in value position, if any: a JSON string of Python's
/// repr of a float literal of magnitude at least 2^63 (infinity beyond `f64`), a JSON
/// string of the digits of integer text beyond `u64` or below `i64` held by a
/// `provenance` key, or, for other integer text beyond `f64`, an integer of the same sign
/// that `serde_json` reads.
fn number_spelling(token: &str, key: impl FnOnce() -> Option<String>) -> Option<String> {
    match json_number(token.as_bytes())? {
        NumberToken::Float => {
            let float: f64 = token.parse().ok()?;
            (float.abs() >= I64_MAGNITUDE).then(|| format!("\"{}\"", python_float_repr(float)))
        }
        NumberToken::Integer => {
            if token.parse::<i64>().is_ok() || token.parse::<u64>().is_ok() {
                return None;
            }
            if key().as_deref() == Some("provenance") {
                return Some(format!("\"{token}\""));
            }
            let beyond_f64 = token.parse::<f64>().is_ok_and(f64::is_infinite);
            beyond_f64.then(|| {
                let sign = if token.starts_with('-') { "-" } else { "" };
                format!("{sign}1{}", "0".repeat(BEYOND_F64_ZEROS))
            })
        }
    }
}

/// Whether `token` is integer text with more digits than Python's `int()` reads.
fn python_refuses_integer(token: &str) -> bool {
    json_number(token.as_bytes()) == Some(NumberToken::Integer)
        && token.trim_start_matches('-').len() > PYTHON_INT_DIGITS
}

/// The decoded name of the key string spanning `span`, when it decodes.
fn key_name(text: &str, span: Option<(usize, usize)>) -> Option<String> {
    let (start, end) = span?;
    serde_json::from_str::<String>(&text[start..end]).ok()
}

/// Text after the rewrite, with the deepest nesting the scanner saw.
struct Spelled<'a> {
    text: Cow<'a, str>,
    max_depth: usize,
    /// The deepest nesting seen before the first integer text Python's `int()` refuses,
    /// if the text holds any.
    refused_integer_depth: Option<usize>,
}

/// Rewrites the spellings Python's `json.loads` accepts and `serde_json` refuses or reads
/// differently, as the module documentation lists them. Everything else is copied
/// unchanged, and text with nothing to rewrite is borrowed.
fn python_json_spellings(text: &str) -> Spelled<'_> {
    const NON_FINITE: [(&[u8], &str); 3] = [
        (b"-Infinity", "\"-inf\""),
        (b"Infinity", "\"inf\""),
        (b"NaN", "\"nan\""),
    ];
    let bytes = text.as_bytes();
    let mut rewritten = String::new();
    let mut copied = 0;
    let mut replace = |start: usize, end: usize, with: &str| {
        rewritten.push_str(&text[copied..start]);
        rewritten.push_str(with);
        copied = end;
    };
    // Whether each open container is an object, innermost last.
    let mut objects: Vec<bool> = Vec::new();
    let mut max_depth = 0;
    let mut refused_integer_depth = None;
    // An object key belongs at the next token.
    let mut expect_key = false;
    // The span of the last key string, and of the key whose value comes next.
    let mut last_key = None;
    let mut value_key = None;
    let mut in_string = false;
    let mut string_is_key = false;
    let mut string_start = 0;
    let mut at = 0;
    while at < bytes.len() {
        if in_string {
            match bytes[at] {
                b'"' => {
                    in_string = false;
                    at += 1;
                    if string_is_key {
                        last_key = Some((string_start, at));
                        expect_key = false;
                    } else {
                        value_key = None;
                    }
                }
                b'\\' => match unicode_escape(bytes, at) {
                    Some(0xD800..=0xDBFF)
                        if unicode_escape(bytes, at + 6)
                            .is_some_and(|low| (0xDC00..=0xDFFF).contains(&low)) =>
                    {
                        at += 12;
                    }
                    Some(0xD800..=0xDFFF) => {
                        replace(at, at + 6, "\\ufffd");
                        at += 6;
                    }
                    Some(_) => at += 6,
                    None => at += 2,
                },
                _ => at += 1,
            }
            continue;
        }
        if let Some(&(token, repr)) = NON_FINITE
            .iter()
            .find(|(token, _)| bytes[at..].starts_with(token))
        {
            let as_error = key_name(text, value_key).as_deref() == Some("error");
            replace(at, at + token.len(), if as_error { repr } else { "null" });
            value_key = None;
            at += token.len();
            continue;
        }
        match bytes[at] {
            b'-' | b'0'..=b'9' => {
                let end = bytes[at..]
                    .iter()
                    .position(|byte| {
                        !matches!(byte, b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E')
                    })
                    .map_or(bytes.len(), |length| at + length);
                let token = &text[at..end];
                if refused_integer_depth.is_none() && python_refuses_integer(token) {
                    refused_integer_depth = Some(max_depth);
                }
                if !expect_key
                    && let Some(spelling) = number_spelling(token, || key_name(text, value_key))
                {
                    replace(at, end, &spelling);
                }
                value_key = None;
                at = end;
                continue;
            }
            b'"' => {
                in_string = true;
                string_is_key = expect_key;
                string_start = at;
            }
            open @ (b'{' | b'[') => {
                objects.push(open == b'{');
                max_depth = max_depth.max(objects.len());
                expect_key = open == b'{';
                value_key = None;
            }
            b'}' | b']' => {
                objects.pop();
                expect_key = false;
                value_key = None;
            }
            b',' => {
                expect_key = objects.last() == Some(&true);
                value_key = None;
            }
            b':' => {
                value_key = last_key.take();
                expect_key = false;
            }
            _ => {}
        }
        at += 1;
    }
    // A replacement always ends past byte 0, so `copied` is 0 only when none was made.
    let text = if copied == 0 {
        Cow::Borrowed(text)
    } else {
        rewritten.push_str(&text[copied..]);
        Cow::Owned(rewritten)
    };
    Spelled {
        text,
        max_depth,
        refused_integer_depth,
    }
}
