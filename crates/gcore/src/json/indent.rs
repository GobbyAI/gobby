//! `json.dumps(value, indent=2)`: two-space indent, `","` between items and `": "`
//! between key and value, insertion order, every non-ASCII character escaped.

use super::{Json, float_token, write_quoted};

/// The indent unit Python writes per nesting level for `indent=2`.
const INDENT: &str = "  ";

/// Encodes `value` as `json.dumps(value, indent=2)` does.
///
/// Python's default `allow_nan=True` applies, so NaN and the infinities are written
/// as `NaN`, `Infinity` and `-Infinity` and nothing is refused.
pub fn dumps2(v: &Json) -> String {
    let mut output = String::new();
    write_value(v, 0, &mut output);
    output
}

fn write_value(value: &Json, level: usize, output: &mut String) {
    match value {
        Json::Null => output.push_str("null"),
        Json::Bool(true) => output.push_str("true"),
        Json::Bool(false) => output.push_str("false"),
        Json::Int(digits) => output.push_str(digits),
        // With `allow_nan` the parent's token never refuses, so the fallback is unreachable.
        Json::Float(number) => output.push_str(&float_token(*number, true).unwrap_or_default()),
        Json::Str(text) => write_quoted(text, true, output),
        // Python writes an empty container flat, with no newline inside it.
        Json::Array(items) if items.is_empty() => output.push_str("[]"),
        Json::Object(entries) if entries.is_empty() => output.push_str("{}"),
        Json::Array(items) => {
            output.push('[');
            for (index, item) in items.iter().enumerate() {
                open_item(index, level + 1, output);
                write_value(item, level + 1, output);
            }
            push_line(level, output);
            output.push(']');
        }
        Json::Object(entries) => {
            output.push('{');
            for (index, (key, item)) in entries.iter().enumerate() {
                open_item(index, level + 1, output);
                write_quoted(key, true, output);
                output.push_str(": ");
                write_value(item, level + 1, output);
            }
            push_line(level, output);
            output.push('}');
        }
    }
}

/// Writes what precedes one item: `","` after the first item, then a newline and the
/// item's indent.
fn open_item(index: usize, level: usize, output: &mut String) {
    if index != 0 {
        output.push(',');
    }
    push_line(level, output);
}

fn push_line(level: usize, output: &mut String) {
    output.push('\n');
    for _ in 0..level {
        output.push_str(INDENT);
    }
}
