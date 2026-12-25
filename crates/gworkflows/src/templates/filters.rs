//! The workflow filters (`src/gobby/workflows/templates.py:28-61`) and the prompt
//! delimiter with its value cleaner (`src/gobby/prompts/rendering.py:13-111`).

use std::fmt;
use std::ops::Range;
use std::sync::Arc;

pub use gobby_core::invisible_unicode::InvisibleCounts;
use gobby_core::invisible_unicode::strip_invisible_unicode;
use gobby_runtime::classifier::shlex;
use minijinja::value::{Kwargs, Rest};
use minijinja::{Environment, Error, ErrorKind, State, UndefinedBehavior, Value};
use serde_json::{Map, Value as Json};

use super::sandbox::py_str;
use crate::matching::patterns;

/// Jinja2 builtin filters minijinja lacks: two ports, and three the contrib crate ships
/// (lead ruling d2ab9d3d).
pub(super) fn register_jinja_filters(env: &mut Environment<'static>) {
    env.add_filter("tojson", tojson);
    env.add_filter("truncate", truncate);
    env.add_filter("filesizeformat", minijinja_contrib::filters::filesizeformat);
    env.add_filter("random", minijinja_contrib::filters::random);
    env.add_filter("striptags", minijinja_contrib::filters::striptags);
    env.add_filter(
        "batch",
        |state: &State, value: Value, args: Rest<Value>, kwargs: Kwargs| {
            let (count, fill_with) = counted("batch", "linecount", &args, &kwargs)?;
            minijinja::filters::batch(state, value, count, fill_with)
        },
    );
    env.add_filter(
        "slice",
        |state: &State, value: Value, args: Rest<Value>, kwargs: Kwargs| {
            let (count, fill_with) = counted("slice", "slices", &args, &kwargs)?;
            minijinja::filters::slice(state, value, count, fill_with)
        },
    );
}

/// The count and `fill_with` of Jinja2 `do_batch` or `do_slice`, which Python takes by
/// position or keyword; minijinja's filters take them by position only.
fn counted(
    filter: &str,
    count: &str,
    args: &[Value],
    kwargs: &Kwargs,
) -> Result<(usize, Option<Value>), Error> {
    let mut bound = bind(filter, &[count, "fill_with"], 1, args, kwargs)?;
    let fill_with = bound.pop().flatten();
    let count = bound
        .pop()
        .flatten()
        .map_or(Ok(0), |count| int_arg(filter, &count))?;
    let count = usize::try_from(count)
        .map_err(|_| invalid(format!("{filter}() needs a non-negative count")))?;
    Ok((count, fill_with))
}

/// Pay the render's fuel for `bytes` of work or allocation before doing it, at minijinja's own
/// rate of one fuel per 64 bytes (`UNITS_PER_FUEL` and `BYTE_COST`, minijinja 3.1.0
/// `vm/fuel.rs:36-42`). A render with no fuel, as every runtime render is, pays nothing
/// (`State::consume_fuel`, `vm/state.rs:473-482`), so only the bounded validation render is
/// limited.
pub(super) fn charge(state: &State, bytes: usize) -> Result<(), Error> {
    let fuel = u64::try_from(bytes.div_ceil(64)).unwrap_or(u64::MAX);
    state.consume_fuel(fuel.max(1))
}

fn int_arg(filter: &str, value: &Value) -> Result<i64, Error> {
    i64::try_from(value.clone())
        .map_err(|_| invalid(format!("{filter}() needs an integer argument")))
}

/// Jinja2 `do_truncate` under the default `truncate.leeway` policy of 5.
fn truncate(value: Value, args: Rest<Value>, kwargs: Kwargs) -> Result<Value, Error> {
    let bound = bind(
        "truncate",
        &["length", "killwords", "end", "leeway"],
        0,
        &args,
        &kwargs,
    )?;
    let length = bound[0]
        .as_ref()
        .map_or(Ok(255), |length| int_arg("truncate", length))?;
    let killwords = bound[1].as_ref().is_some_and(Value::is_true);
    let end = match &bound[2] {
        None => "...".to_owned(),
        Some(end) => end
            .as_str()
            .ok_or_else(|| invalid("truncate() end must be a string"))?
            .to_owned(),
    };
    let leeway = match bound[3].as_ref().filter(|leeway| !leeway.is_none()) {
        None => 5,
        Some(leeway) => int_arg("truncate", leeway)?,
    };
    let end_length = i64::try_from(end.chars().count()).unwrap_or(i64::MAX);
    if length < end_length {
        return Err(invalid(format!(
            "expected length >= {end_length}, got {length}"
        )));
    }
    if leeway < 0 {
        return Err(invalid(format!("expected leeway >= 0, got {leeway}")));
    }
    if value.is_undefined() {
        return Ok(value);
    }
    let Some(text) = value.as_str() else {
        let size = value.len().ok_or_else(|| {
            invalid(format!(
                "object of type '{}' has no len()",
                super::sandbox::py_type_name(&value)
            ))
        })?;
        if i64::try_from(size).unwrap_or(i64::MAX) <= length.saturating_add(leeway) {
            return Ok(value);
        }
        return Err(invalid("truncate() can only shorten a string"));
    };
    let chars: Vec<char> = text.chars().collect();
    if i64::try_from(chars.len()).unwrap_or(i64::MAX) <= length.saturating_add(leeway) {
        return Ok(value);
    }
    let cut = usize::try_from(length - end_length)
        .unwrap_or(0)
        .min(chars.len());
    let head: String = chars[..cut].iter().collect();
    let kept = if killwords {
        head.as_str()
    } else {
        head.rsplit_once(' ')
            .map_or(head.as_str(), |(kept, _)| kept)
    };
    Ok(Value::from(format!("{kept}{end}")))
}

/// Jinja2 `do_tojson`: `json.dumps(value, sort_keys=True, indent=indent)` passed
/// through `htmlsafe_json_dumps`, which escapes `<`, `>`, `&` and `'`.
///
/// Every allocation is paid for before it is made ([`charge`]): the conversion per item, the
/// serialized text at its upper bound ([`json_bound`]), and the escaped text at its exact length.
fn tojson(state: &State, value: Value, args: Rest<Value>, kwargs: Kwargs) -> Result<Value, Error> {
    let bound = bind("tojson", &["indent"], 0, &args, &kwargs)?;
    let json = python_json(state, &value)?;
    let unit = match bound[0].as_ref().filter(|indent| !indent.is_none()) {
        None => None,
        Some(indent) => Some(match indent.as_str() {
            Some(unit) => unit.to_owned(),
            None => {
                // Python raises MemoryError for an indent it cannot allocate; refuse
                // one past this bound rather than abort the process.
                const MAX_INDENT: usize = 1 << 20;
                let width = usize::try_from(int_arg("tojson", indent)?).unwrap_or(0);
                if width > MAX_INDENT {
                    return Err(invalid(format!(
                        "tojson() indent {width} exceeds {MAX_INDENT}"
                    )));
                }
                charge(state, width)?;
                " ".repeat(width)
            }
        }),
    };
    charge(state, json_bound(&json, unit.as_deref(), 0))?;
    let text = json_text(&json, unit.as_deref());
    let escaped = text.len() + 5 * text.matches(['<', '>', '&', '\'']).count();
    charge(state, escaped)?;
    let mut output = String::with_capacity(escaped);
    for character in text.chars() {
        match character {
            '<' => output.push_str("\\u003c"),
            '>' => output.push_str("\\u003e"),
            '&' => output.push_str("\\u0026"),
            '\'' => output.push_str("\\u0027"),
            other => output.push(other),
        }
    }
    Ok(Value::from_safe_string(output))
}

/// An upper bound on the bytes [`json_text`] writes for `value` at `level`, counting the
/// indentation it builds as well as what it pushes. An ASCII-escaped string is at most six
/// bytes per input byte (`\u00XX` for a control byte) plus its quotes, and a float's `repr`
/// fits in 32 bytes.
fn json_bound(value: &gobby_core::json::Json, unit: Option<&str>, level: usize) -> usize {
    use gobby_core::json::Json as J;
    let text = |text: &str| text.len().saturating_mul(6).saturating_add(2);
    let indent = |depth: usize| unit.map_or(0, |unit| unit.len().saturating_mul(depth));
    let items: Vec<(Option<&str>, &J)> = match value {
        J::Null | J::Bool(_) => return 5,
        J::Int(digits) => return digits.len(),
        J::Float(_) => return 32,
        J::Str(string) => return text(string),
        J::Array(items) => items.iter().map(|item| (None, item)).collect(),
        J::Object(entries) => entries
            .iter()
            .map(|(key, item)| (Some(key.as_str()), item))
            .collect(),
    };
    let close = indent(level).saturating_mul(2).saturating_add(4);
    items.into_iter().fold(close, |total, (key, item)| {
        total
            .saturating_add(4)
            .saturating_add(indent(level + 1).saturating_mul(2))
            .saturating_add(key.map_or(0, |key| text(key).saturating_add(2)))
            .saturating_add(json_bound(item, unit, level + 1))
    })
}

// Keys arrive sorted from `python_json`, so the style keeps their order.
const TOJSON_STYLE: gobby_core::json::Style = gobby_core::json::Style {
    ensure_ascii: true,
    compact: false,
    sort_keys: false,
    allow_nan: true,
};

/// `json.dumps` text: Python's default separators, or `(",", ": ")` with one
/// newline and `unit` per level when an indent is given.
fn json_text(value: &gobby_core::json::Json, unit: Option<&str>) -> String {
    use gobby_core::json::Json as J;
    let Some(unit) = unit else {
        return gobby_core::json::dumps(value, TOJSON_STYLE).unwrap_or_default();
    };
    let mut output = String::new();
    write_indented(value, unit, 0, &mut output);
    return output;

    fn write_indented(value: &J, unit: &str, level: usize, output: &mut String) {
        let (open, close, items): (char, char, Vec<(Option<&str>, &J)>) = match value {
            J::Array(items) if !items.is_empty() => {
                ('[', ']', items.iter().map(|item| (None, item)).collect())
            }
            J::Object(entries) if !entries.is_empty() => (
                '{',
                '}',
                entries
                    .iter()
                    .map(|(key, item)| (Some(key.as_str()), item))
                    .collect(),
            ),
            scalar => {
                output.push_str(&gobby_core::json::dumps(scalar, TOJSON_STYLE).unwrap_or_default());
                return;
            }
        };
        output.push(open);
        for (index, (key, item)) in items.into_iter().enumerate() {
            if index != 0 {
                output.push(',');
            }
            output.push('\n');
            output.push_str(&unit.repeat(level + 1));
            if let Some(key) = key {
                output.push_str(&gobby_core::json::quote(key, true));
                output.push_str(": ");
            }
            write_indented(item, unit, level + 1, output);
        }
        output.push('\n');
        output.push_str(&unit.repeat(level));
        output.push(close);
    }
}

/// The value as Python's `json` module encodes it, with object keys sorted as
/// `sort_keys=True` sorts the original keys. Each item, key and string is paid for
/// ([`charge`]) before it is copied, at minijinja's 32 units an item slot (`SLOT_COST`,
/// `value/ops.rs:911`).
fn python_json(state: &State, value: &Value) -> Result<gobby_core::json::Json, Error> {
    const SLOT: usize = 32;
    use gobby_core::json::Json as J;
    use minijinja::value::ValueKind;
    let unserializable = || {
        invalid(format!(
            "Object of type {} is not JSON serializable",
            super::sandbox::py_type_name(value)
        ))
    };
    Ok(match value.kind() {
        ValueKind::None => J::Null,
        ValueKind::Bool => J::Bool(value.is_true()),
        ValueKind::Number if value.is_integer() => J::Int(value.to_string()),
        ValueKind::Number => J::Float(f64::try_from(value.clone())?),
        ValueKind::String => {
            let text = value.as_str().unwrap_or_default();
            charge(state, text.len())?;
            J::Str(text.to_owned())
        }
        ValueKind::Seq => J::Array(
            value
                .try_iter()?
                .map(|item| {
                    charge(state, SLOT)?;
                    python_json(state, &item)
                })
                .collect::<Result<_, _>>()?,
        ),
        ValueKind::Map => {
            let mut keys: Vec<Value> = value
                .try_iter()?
                .map(|key| charge(state, 2 * SLOT).map(|()| key))
                .collect::<Result<_, _>>()?;
            let strings = keys.iter().all(|key| key.kind() == ValueKind::String);
            let numbers = keys
                .iter()
                .all(|key| matches!(key.kind(), ValueKind::Number | ValueKind::Bool));
            if !strings && !numbers && keys.len() > 1 {
                return Err(invalid(
                    "'<' not supported between instances of mixed key types",
                ));
            }
            // A comparison sort makes about n log2 n comparisons, each minijinja's
            // `COMPARE_COST` of 64 units (`vm/fuel.rs:48`).
            let rounds = (usize::BITS - keys.len().leading_zeros()) as usize;
            charge(state, keys.len().saturating_mul(rounds).saturating_mul(64))?;
            keys.sort();
            let mut entries = Vec::with_capacity(keys.len());
            for key in keys {
                let name = match key.kind() {
                    ValueKind::String => {
                        let text = key.as_str().unwrap_or_default();
                        charge(state, text.len())?;
                        text.to_owned()
                    }
                    ValueKind::Bool => if key.is_true() { "true" } else { "false" }.to_owned(),
                    ValueKind::None => "null".to_owned(),
                    ValueKind::Number if key.is_integer() => key.to_string(),
                    ValueKind::Number => {
                        let float = f64::try_from(key.clone())?;
                        json_text(&J::Float(float), None)
                    }
                    _ => {
                        return Err(invalid(format!(
                            "keys must be str, int, float, bool or None, not {}",
                            super::sandbox::py_type_name(&key)
                        )));
                    }
                };
                entries.push((name, python_json(state, &value.get_item(&key)?)?));
            }
            J::Object(entries)
        }
        _ => return Err(unserializable()),
    })
}

pub(super) fn register_rule_filters(env: &mut Environment<'static>) {
    env.add_filter("regex_search", regex_search);
    env.add_filter("regex_replace", regex_replace);
    env.add_filter("shlex_quote", shlex_quote);
}

pub(super) fn register_prompt_filters(env: &mut Environment<'static>) {
    // Prompt mode is strict, and Python's `str(value)` raises on a StrictUndefined.
    env.add_filter("untrusted", |value: Value| {
        if value.is_undefined() {
            return Err(Error::new(ErrorKind::UndefinedError, "undefined value"));
        }
        Ok(delimit_untrusted_content(&value))
    });
}

fn invalid(detail: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidOperation, detail.into())
}

// Bind positional and keyword arguments as a Python signature does.
fn bind(
    filter: &str,
    params: &[&str],
    required: usize,
    args: &[Value],
    kwargs: &Kwargs,
) -> Result<Vec<Option<Value>>, Error> {
    if args.len() > params.len() {
        return Err(invalid(format!(
            "{filter}() takes too many positional arguments"
        )));
    }
    let mut bound: Vec<Option<Value>> = args.iter().cloned().map(Some).collect();
    bound.resize(params.len(), None);
    for (slot, name) in bound.iter_mut().zip(params) {
        if kwargs.has(name) {
            if slot.is_some() {
                return Err(invalid(format!(
                    "{filter}() got multiple values for '{name}'"
                )));
            }
            *slot = Some(kwargs.get::<Value>(name)?);
        }
    }
    kwargs.assert_all_used()?;
    if bound.iter().take(required).any(Option::is_none) {
        return Err(invalid(format!(
            "{filter}() is missing a required argument"
        )));
    }
    Ok(bound)
}

fn string_arg(filter: &str, value: Option<Value>) -> Result<String, Error> {
    match value {
        Some(value) if value.as_str().is_some() => Ok(value.as_str().unwrap_or_default().into()),
        _ => Err(invalid(format!("{filter}() needs a string pattern"))),
    }
}

/// How a regex filter gets its compiled pattern and pays for a search: the runtime renders
/// compile each call and pay as the matcher works; the bounded validation render
/// (`super::bounded`) compiles within a size limit, caches, and pays for both up front.
pub(super) trait PatternSource {
    fn compile(
        &self,
        state: &State,
        pattern: &str,
    ) -> Result<Arc<patterns::CompiledPattern>, Error>;
    /// Paid before a search of `subject` bytes runs.
    fn before_search(&self, state: &State, subject: usize) -> Result<(), Error>;
}

struct Unbounded;

impl PatternSource for Unbounded {
    fn compile(&self, _: &State, pattern: &str) -> Result<Arc<patterns::CompiledPattern>, Error> {
        patterns::compile(pattern)
            .map(Arc::new)
            .map_err(|error| invalid(error.to_string()))
    }

    fn before_search(&self, _: &State, _: usize) -> Result<(), Error> {
        Ok(())
    }
}

fn regex_search(
    state: &State,
    value: Value,
    args: Rest<Value>,
    kwargs: Kwargs,
) -> Result<Value, Error> {
    regex_search_with(&Unbounded, state, value, args, kwargs)
}

fn regex_replace(
    state: &State,
    value: Value,
    args: Rest<Value>,
    kwargs: Kwargs,
) -> Result<Value, Error> {
    regex_replace_with(&Unbounded, state, value, args, kwargs)
}

/// `re.search(pattern, str(value))`, returning `group` (default 1), group 0 when
/// that group does not exist, None for a group that did not participate, and an
/// empty string when nothing matches.
pub(super) fn regex_search_with(
    patterns: &impl PatternSource,
    state: &State,
    value: Value,
    args: Rest<Value>,
    kwargs: Kwargs,
) -> Result<Value, Error> {
    let mut bound = bind("regex_search", &["pattern", "group"], 1, &args, &kwargs)?;
    strict_subject(state, &value)?;
    let pattern = string_arg("regex_search", bound[0].take())?;
    let compiled = patterns.compile(state, &pattern)?;
    let subject = py_str(&value);
    charge(state, subject.len())?;
    patterns.before_search(state, subject.len())?;
    let Some(found) = engine::first(&compiled, &subject, |bytes| charge(state, bytes))? else {
        return Ok(Value::from(""));
    };
    // `match.group` takes an int (bool included) or a name; any other value raises
    // IndexError, and the filter then returns group 0.
    let index = match bound[1].take() {
        None => Some(1),
        Some(group) => match group.as_str() {
            Some(name) => engine::group_index(&compiled, name),
            None if group.is_integer() || group.kind() == minijinja::value::ValueKind::Bool => {
                i64::try_from(group)
                    .ok()
                    .and_then(|index| usize::try_from(index).ok())
            }
            None => None,
        },
    };
    let index = index.filter(|index| *index < found.len()).unwrap_or(0);
    Ok(match &found[index] {
        Some(span) => Value::from(&subject[span.clone()]),
        None => Value::from(()),
    })
}

/// `re.sub(pattern, replacement, str(value))` with Python's replacement syntax.
pub(super) fn regex_replace_with(
    patterns: &impl PatternSource,
    state: &State,
    value: Value,
    args: Rest<Value>,
    kwargs: Kwargs,
) -> Result<Value, Error> {
    let mut bound = bind(
        "regex_replace",
        &["pattern", "replacement"],
        2,
        &args,
        &kwargs,
    )?;
    strict_subject(state, &value)?;
    let pattern = string_arg("regex_replace", bound[0].take())?;
    let replacement = string_arg("regex_replace", bound[1].take())?;
    let compiled = patterns.compile(state, &pattern)?;
    let template = parse_replacement(&replacement, |name| engine::group_index(&compiled, name))?;
    let groups = engine::group_count(&compiled);
    if let Some(index) = template.iter().find_map(|piece| match piece {
        Piece::Group(index) if *index > groups => Some(*index),
        _ => None,
    }) {
        return Err(invalid(format!("invalid group reference {index}")));
    }
    let subject = py_str(&value);
    charge(state, subject.len())?;
    patterns.before_search(state, subject.len())?;
    let mut output = String::with_capacity(subject.len());
    // Every appended piece is paid for before it is copied.
    let push = |output: &mut String, text: &str| -> Result<(), Error> {
        charge(state, text.len())?;
        output.push_str(text);
        Ok(())
    };
    let mut last = 0;
    for found in engine::all(&compiled, &subject, |bytes| charge(state, bytes))? {
        let whole = found[0].clone().unwrap_or(last..last);
        push(&mut output, &subject[last..whole.start])?;
        for piece in &template {
            match piece {
                Piece::Text(text) => push(&mut output, text)?,
                Piece::Group(index) => {
                    if let Some(Some(span)) = found.get(*index) {
                        push(&mut output, &subject[span.clone()])?;
                    }
                }
            }
        }
        last = whole.end;
    }
    push(&mut output, &subject[last..])?;
    Ok(Value::from(output))
}

#[derive(Debug, PartialEq, Eq)]
enum Piece {
    Text(String),
    Group(usize),
}

// Python's `re._parser.parse_template`: `\g<name>`, `\g<n>`, `\n` and `\nn`
// group references, octal escapes, the ASCII letter escapes, and a backslash
// kept before any other non-letter character.
fn parse_replacement(
    replacement: &str,
    group_index: impl Fn(&str) -> Option<usize>,
) -> Result<Vec<Piece>, Error> {
    let mut pieces = Vec::new();
    let mut text = String::new();
    let mut chars = replacement.chars().peekable();
    let flush = |text: &mut String, pieces: &mut Vec<Piece>| {
        if !text.is_empty() {
            pieces.push(Piece::Text(std::mem::take(text)));
        }
    };
    while let Some(c) = chars.next() {
        if c != '\\' {
            text.push(c);
            continue;
        }
        let Some(escape) = chars.next() else {
            return Err(invalid("bad escape (end of pattern)"));
        };
        match escape {
            'g' => {
                if chars.next() != Some('<') {
                    return Err(invalid("missing <"));
                }
                let mut name = String::new();
                loop {
                    match chars.next() {
                        Some('>') => break,
                        Some(c) => name.push(c),
                        None => return Err(invalid("missing >, unterminated name")),
                    }
                }
                let index = if !name.is_empty() && name.chars().all(|c| c.is_ascii_digit()) {
                    name.parse::<usize>()
                        .map_err(|_| invalid(format!("invalid group reference {name}")))?
                } else if is_identifier(&name) {
                    group_index(&name)
                        .ok_or_else(|| invalid(format!("unknown group name '{name}'")))?
                } else {
                    return Err(invalid(format!("bad character in group name '{name}'")));
                };
                flush(&mut text, &mut pieces);
                pieces.push(Piece::Group(index));
            }
            '0' => {
                let mut value = 0u32;
                for _ in 0..2 {
                    match chars.peek().and_then(|c| c.to_digit(8)) {
                        Some(digit) => {
                            value = value * 8 + digit;
                            chars.next();
                        }
                        None => break,
                    }
                }
                text.push(char::from_u32(value).unwrap_or('\0'));
            }
            '1'..='9' => {
                let first = escape.to_digit(10).unwrap_or(0);
                let next = chars.peek().copied().filter(char::is_ascii_digit);
                let Some(second_char) = next else {
                    flush(&mut text, &mut pieces);
                    pieces.push(Piece::Group(first as usize));
                    continue;
                };
                chars.next();
                let second = second_char.to_digit(10).unwrap_or(0);
                let third = chars.peek().and_then(|c| c.to_digit(8));
                if first < 8 && second < 8 && third.is_some() {
                    chars.next();
                    let value = first * 64 + second * 8 + third.unwrap_or(0);
                    if value > 0o377 {
                        return Err(invalid(format!(
                            "octal escape value \\{escape}{second_char}{} outside of range 0-0o377",
                            third.unwrap_or(0)
                        )));
                    }
                    text.push(char::from_u32(value).unwrap_or('\0'));
                } else {
                    flush(&mut text, &mut pieces);
                    pieces.push(Piece::Group((first * 10 + second) as usize));
                }
            }
            'a' => text.push('\x07'),
            'b' => text.push('\x08'),
            'f' => text.push('\x0c'),
            'n' => text.push('\n'),
            'r' => text.push('\r'),
            't' => text.push('\t'),
            'v' => text.push('\x0b'),
            '\\' => text.push('\\'),
            other if other.is_ascii_alphabetic() => {
                return Err(invalid(format!("bad escape \\{other}")));
            }
            other => {
                text.push('\\');
                text.push(other);
            }
        }
    }
    flush(&mut text, &mut pieces);
    Ok(pieces)
}

fn is_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first == '_' || first.is_alphabetic())
        && chars.all(|c| c == '_' || c.is_alphanumeric())
}

/// `shlex.quote(str(value))`.
fn shlex_quote(state: &State, value: Value) -> Result<String, Error> {
    strict_subject(state, &value)?;
    Ok(shlex::quote(&py_str(&value)))
}

/// Python's `str(value)` raises on a `StrictUndefined` and yields `""` for a lenient one.
fn strict_subject(state: &State, value: &Value) -> Result<(), Error> {
    if value.is_undefined() && state.undefined_behavior() == UndefinedBehavior::Strict {
        return Err(Error::new(ErrorKind::UndefinedError, "undefined value"));
    }
    Ok(())
}

/// An untrusted mapping key carries invisible Unicode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UntrustedKeyError;

impl fmt::Display for UntrustedKeyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Untrusted dictionary key contains invisible Unicode")
    }
}

impl std::error::Error for UntrustedKeyError {}

fn log_invisible_counts(counts: InvisibleCounts, source: &str) {
    if counts.total() > 0 {
        tracing::warn!(
            target: "gobby.workflows.templates",
            source,
            tags = counts.tags,
            zero_width = counts.zero_width,
            bidi = counts.bidi,
            controls = counts.controls,
            "removed invisible Unicode from untrusted text"
        );
    }
}

// `\x1b\[[0-?]*[ -/]*[@-~]`, removed only when the whole sequence is present.
fn strip_ansi_csi(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut output = String::with_capacity(text.len());
    let mut start = 0;
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == 0x1b && bytes.get(index + 1) == Some(&b'[') {
            let mut end = index + 2;
            while bytes.get(end).is_some_and(|b| (0x30..=0x3f).contains(b)) {
                end += 1;
            }
            while bytes.get(end).is_some_and(|b| (0x20..=0x2f).contains(b)) {
                end += 1;
            }
            if bytes.get(end).is_some_and(|b| (0x40..=0x7e).contains(b)) {
                output.push_str(&text[start..index]);
                index = end + 1;
                start = index;
                continue;
            }
        }
        index += 1;
    }
    output.push_str(&text[start..]);
    output
}

/// Clean text leaves of untrusted data and refuse hidden keys without renaming
/// or merging them (`rendering.py:61-97`).
pub fn clean_untrusted_value(
    value: &Json,
    ignore_leading_bom: bool,
    ignore_ansi: bool,
    reject_invisible_keys: bool,
) -> Result<(Json, InvisibleCounts), UntrustedKeyError> {
    match value {
        Json::String(text) => {
            let mut text = text.as_str();
            if ignore_leading_bom {
                text = text.strip_prefix('\u{feff}').unwrap_or(text);
            }
            let stripped;
            if ignore_ansi {
                stripped = strip_ansi_csi(text);
                text = &stripped;
            }
            let (cleaned, counts) = strip_invisible_unicode(text);
            Ok((Json::String(cleaned), counts))
        }
        Json::Array(items) => {
            let mut counts = InvisibleCounts::default();
            let mut cleaned = Vec::with_capacity(items.len());
            for item in items {
                let (item, item_counts) = clean_untrusted_value(
                    item,
                    ignore_leading_bom,
                    ignore_ansi,
                    reject_invisible_keys,
                )?;
                counts.add(item_counts);
                cleaned.push(item);
            }
            Ok((Json::Array(cleaned), counts))
        }
        Json::Object(fields) => {
            let mut counts = InvisibleCounts::default();
            let mut cleaned = Map::new();
            for (key, item) in fields {
                let (_, key_counts) = strip_invisible_unicode(key);
                counts.add(key_counts);
                if key_counts.total() > 0 && reject_invisible_keys {
                    log_invisible_counts(key_counts, "untrusted dictionary key");
                    return Err(UntrustedKeyError);
                }
                let (item, item_counts) = clean_untrusted_value(
                    item,
                    ignore_leading_bom,
                    ignore_ansi,
                    reject_invisible_keys,
                )?;
                counts.add(item_counts);
                cleaned.insert(key.clone(), item);
            }
            Ok((Json::Object(cleaned), counts))
        }
        other => Ok((other.clone(), InvisibleCounts::default())),
    }
}

/// Wrap prompt data in delimiters the payload cannot close (`rendering.py:106-111`).
fn delimit_untrusted_content(value: &Value) -> String {
    let text = if value.is_none() {
        String::new()
    } else {
        py_str(value)
    };
    let (cleaned, counts) = strip_invisible_unicode(&text);
    log_invisible_counts(counts, "prompt");
    let mut escaped = String::with_capacity(cleaned.len());
    for c in cleaned.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            other => escaped.push(other),
        }
    }
    format!("<untrusted_content>\n{escaped}\n</untrusted_content>")
}

mod engine;

#[cfg(test)]
mod tests {
    use crate::templates::{TemplateMode, Templates};

    // RULE-N2 evidence row captures-zero-width-empty-alternative: Python re.sub
    // gives '---'; coordinator ruling 64616a35 accepts '-a-'.
    #[test]
    fn empty_alternative_advances_one_character_after_an_empty_match() {
        let rendered = Templates::new().render(
            TemplateMode::Rule,
            "{{ 'a' | regex_replace('|a', '-') }}",
            &serde_json::Map::new(),
        );
        assert_eq!(rendered.as_deref().ok(), Some("-a-"));
    }

    // Expected values are Jinja2's own output for the same template and value.
    #[test]
    fn truncate_and_tojson_match_jinja2() {
        let templates = Templates::new();
        let render = |source: &str, value: serde_json::Value| {
            let mut context = serde_json::Map::new();
            context.insert("v".into(), value);
            templates
                .render(TemplateMode::Prompt, source, &context)
                .map_err(|error| error.to_string())
        };
        let long = "word ".repeat(50);
        let cut = format!("{}word...", "word ".repeat(38));
        for (source, value, expected) in [
            (
                "{{ v | truncate(200) }}",
                long.as_str().into(),
                cut.as_str(),
            ),
            (
                "{{ v | truncate(10) }}",
                "hello world again".into(),
                "hello...",
            ),
            (
                "{{ v | truncate(10, True) }}",
                "hello world again".into(),
                "hello w...",
            ),
            (
                "{{ v | truncate(10, end='!') }}",
                "hello world again".into(),
                "hello!",
            ),
            (
                "{{ v | truncate(10) }}",
                "hello worl12345".into(),
                "hello worl12345",
            ),
            (
                "{{ v | truncate(10) }}",
                "abcdefghijklmnopq".into(),
                "abcdefg...",
            ),
            (
                "{{ v | truncate(10, leeway=0) }}",
                "hello worldX".into(),
                "hello...",
            ),
            (
                "{{ v | truncate(5) }}",
                "h\u{e9}llo w\u{f6}rld".into(),
                "h\u{e9}...",
            ),
            (
                "{{ v | tojson }}",
                serde_json::json!({"b": [1, 2.5, null, true], "a": "<&'\u{e9}\">"}),
                r#"{"a": "\u003c\u0026\u0027\u00e9\"\u003e", "b": [1, 2.5, null, true]}"#,
            ),
            (
                "{{ v | tojson(2) }}",
                serde_json::json!({"b": [1, {}], "a": []}),
                "{\n  \"a\": [],\n  \"b\": [\n    1,\n    {}\n  ]\n}",
            ),
            (
                "{{ v | tojson(indent='--') }}",
                serde_json::json!([1, [2]]),
                "[\n--1,\n--[\n----2\n--]\n]",
            ),
            (
                "{{ {2: 1, 10: 2} | tojson }}",
                serde_json::Value::Null,
                r#"{"2": 1, "10": 2}"#,
            ),
            ("{{ 1e-07 | tojson }}", serde_json::Value::Null, "1e-07"),
        ] {
            assert_eq!(render(source, value).as_deref(), Ok(expected), "{source}");
        }
        for source in [
            "{{ 'abc' | truncate(1) }}",
            "{{ 'abc' | truncate(5, leeway=-1) }}",
            "{{ 5 | truncate }}",
            "{{ {1: 1, 'a': 2} | tojson }}",
            "{{ 1 | tojson(1000000000000000) }}",
        ] {
            assert!(render(source, serde_json::Value::Null).is_err(), "{source}");
        }
    }

    // Python's filter on 'ba' with 'b(a)': an int or bool picks the group, and any
    // other group value falls back to group 0.
    #[test]
    fn regex_search_group_falls_back_like_python() {
        let templates = Templates::new();
        let context = serde_json::Map::new();
        for (group, expected) in [
            ("1", "a"),
            ("true", "a"),
            ("1.0", "ba"),
            ("none", "ba"),
            ("[1]", "ba"),
            ("'x'", "ba"),
            ("-1", "ba"),
            ("5", "ba"),
        ] {
            let source = format!("{{{{ 'ba' | regex_search('b(a)', {group}) }}}}");
            let rendered = templates.render(TemplateMode::Rule, &source, &context);
            assert_eq!(rendered.as_deref().ok(), Some(expected), "{source}");
        }
    }

    // Python: `str(StrictUndefined)` raises, and Jinja2 has no `int` test, so a rule
    // using one fails to render and returns its source.
    #[test]
    fn untrusted_refuses_undefined_and_int_test_is_unknown() {
        let templates = Templates::new();
        let context = serde_json::Map::new();
        let untrusted =
            templates.render(TemplateMode::Prompt, "{{ missing | untrusted }}", &context);
        assert!(untrusted.is_err(), "{untrusted:?}");
        let source = "{% if 1 is int %}A{% endif %}";
        let rendered = templates.render(TemplateMode::Rule, source, &context);
        assert_eq!(rendered.as_deref().ok(), Some(source));
    }
}
