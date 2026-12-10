//! Shared block YAML serialization for JSON-shaped documents.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::sync::LazyLock;

use regex::RegexSet;

use crate::json::{Json, python_float_repr};

const INDENT: usize = 2;
const WIDTH: usize = 80;
// PyYAML counts the prepared !!str tag even when it omits it from the output.
const SIMPLE_KEY_LIMIT: usize = 128 - "!!str".len();

/// Mapping order requested by the exporting document family.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KeyOrder {
    Insertion,
    Sorted,
}

/// Emit the bytes of PyYAML 6.0.3's block-style safe dump.
///
/// Quote plain strings that would resolve differently in the native reader.
pub fn safe_dump(value: &Json, order: KeyOrder) -> String {
    let mut emitter = Emitter {
        output: String::new(),
        column: 0,
        whitespace: true,
        indention: true,
        order,
    };
    emitter.node(value, None, false);
    emitter.indent(0);
    emitter.output
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Style {
    Plain,
    Single,
    Double,
}

struct Emitter {
    output: String,
    column: usize,
    // The last indicator controls whether the next token can begin at this column.
    whitespace: bool,
    indention: bool,
    order: KeyOrder,
}

impl Emitter {
    fn node(&mut self, value: &Json, parent_indent: Option<usize>, indentless_sequence: bool) {
        let (text, style) = match value {
            Json::Null => (Cow::Borrowed("null"), Style::Plain),
            Json::Bool(true) => (Cow::Borrowed("true"), Style::Plain),
            Json::Bool(false) => (Cow::Borrowed("false"), Style::Plain),
            Json::Int(text) => (Cow::Borrowed(text.as_str()), Style::Plain),
            Json::Float(value) => (yaml_float(*value), Style::Plain),
            Json::Str(text) => (Cow::Borrowed(text.as_str()), string_style(text)),
            Json::Array(values) if values.is_empty() => return self.indicator("[]", true, false),
            Json::Object(entries) if entries.is_empty() => {
                return self.indicator("{}", true, false);
            }
            Json::Array(values) => {
                let indent = match parent_indent {
                    Some(indent) if indentless_sequence => indent,
                    Some(indent) => indent + INDENT,
                    None => 0,
                };
                return self.sequence(values, indent);
            }
            Json::Object(entries) => {
                return self.mapping(entries, parent_indent.map_or(0, |indent| indent + INDENT));
            }
        };
        self.scalar(&text, style, parent_indent.unwrap_or(0) + INDENT, true);
        if parent_indent.is_none() && style == Style::Plain {
            self.indent(0);
            self.indicator("...", true, false);
        }
    }

    fn sequence(&mut self, values: &[Json], indent: usize) {
        for value in values {
            self.indent(indent);
            self.indicator("-", true, true);
            self.node(value, Some(indent), false);
        }
    }

    fn mapping(&mut self, entries: &[(String, Json)], indent: usize) {
        let mut ordered: Vec<_> = entries.iter().collect();
        if self.order == KeyOrder::Sorted {
            ordered.sort_by(|(left, _), (right, _)| left.cmp(right));
        }
        for (key, value) in ordered {
            self.indent(indent);
            let simple = simple_key(key);
            if !simple {
                self.indicator("?", true, true);
            }
            self.scalar(key, string_style(key), indent + INDENT, !simple);
            if !simple {
                self.indent(indent);
            }
            self.indicator(":", !simple, !simple);
            self.node(value, Some(indent), simple);
        }
    }

    fn indicator(&mut self, text: &str, needs_space: bool, keeps_indention: bool) {
        if needs_space && !self.whitespace {
            self.push(" ");
        }
        self.push(text);
        self.whitespace = false;
        self.indention &= keeps_indention;
    }

    fn indent(&mut self, indent: usize) {
        if !self.indention || self.column > indent || (self.column == indent && !self.whitespace) {
            self.line_break();
        }
        if self.column < indent {
            self.output
                .extend(std::iter::repeat_n(' ', indent - self.column));
            self.column = indent;
            self.whitespace = true;
        }
    }

    fn line_break(&mut self) {
        self.output.push('\n');
        self.column = 0;
        self.whitespace = true;
        self.indention = true;
    }

    // All directly written text is ASCII with allow_unicode disabled.
    fn push(&mut self, text: &str) {
        self.output.push_str(text);
        self.column += text.len();
    }

    fn scalar(&mut self, text: &str, style: Style, indent: usize, split: bool) {
        match style {
            Style::Plain => {
                self.indicator("", true, false);
                self.plain_or_single(text, indent, split, false);
            }
            Style::Single => {
                self.indicator("'", true, false);
                self.plain_or_single(text, indent, split, true);
                self.indicator("'", false, false);
            }
            Style::Double => {
                self.indicator("\"", true, false);
                self.double_quoted(text, indent, split);
                self.indicator("\"", false, false);
            }
        }
    }

    fn plain_or_single(&mut self, text: &str, indent: usize, split: bool, quoted: bool) {
        let mut rest = text;
        while let Some(&first) = rest.as_bytes().first() {
            let run = match first {
                b' ' => {
                    let count = rest.len() - rest.trim_start_matches(' ').len();
                    let interior = rest.len() != text.len() && rest.len() != count;
                    if count == 1 && split && self.column > WIDTH && (!quoted || interior) {
                        self.indent(indent);
                        if !quoted {
                            self.whitespace = false;
                            self.indention = false;
                        }
                    } else {
                        self.push(&rest[..count]);
                    }
                    count
                }
                b'\n' => {
                    let count = rest.len() - rest.trim_start_matches('\n').len();
                    // Folding consumes one line break, so emit one more than the input.
                    for _ in 0..=count {
                        self.line_break();
                    }
                    self.indent(indent);
                    count
                }
                b'\'' if quoted => {
                    self.push("''");
                    1
                }
                _ => {
                    let count = rest
                        .find(|ch| ch == ' ' || ch == '\n' || (quoted && ch == '\''))
                        .unwrap_or(rest.len());
                    self.push(&rest[..count]);
                    count
                }
            };
            rest = &rest[run..];
        }
    }

    fn double_quoted(&mut self, text: &str, indent: usize, split: bool) {
        let mut start = 0;
        for (offset, ch) in text.char_indices() {
            let next = offset + ch.len_utf8();
            let escaped = !matches!(ch, ' '..='~') || matches!(ch, '"' | '\\');
            if escaped {
                self.push(&text[start..offset]);
                self.escape(ch);
                start = next;
            }
            // PyYAML's width expression discounts one column immediately after an escape.
            // Otherwise the pending range contains only printable ASCII.
            let column = if escaped {
                self.column - 1
            } else {
                self.column + offset - start
            };
            if split
                && offset > 0
                && next < text.len()
                && (ch == ' ' || start >= offset)
                && column > WIDTH
            {
                if start < offset {
                    self.push(&text[start..offset]);
                    start = offset;
                }
                self.push("\\");
                self.indent(indent);
                self.whitespace = false;
                self.indention = false;
                if text.as_bytes().get(start) == Some(&b' ') {
                    self.push("\\");
                }
            }
        }
        self.push(&text[start..]);
    }

    fn escape(&mut self, ch: char) {
        let short = match ch {
            '\0' => "\\0",
            '\x07' => "\\a",
            '\x08' => "\\b",
            '\t' => "\\t",
            '\n' => "\\n",
            '\x0B' => "\\v",
            '\x0C' => "\\f",
            '\r' => "\\r",
            '\x1B' => "\\e",
            '"' => "\\\"",
            '\\' => "\\\\",
            '\u{85}' => "\\N",
            '\u{A0}' => "\\_",
            '\u{2028}' => "\\L",
            '\u{2029}' => "\\P",
            _ => {
                let code = u32::from(ch);
                let before = self.output.len();
                match code {
                    0..=0xFF => write!(self.output, "\\x{code:02X}"),
                    0x100..=0xFFFF => write!(self.output, "\\u{code:04X}"),
                    _ => write!(self.output, "\\U{code:08X}"),
                }
                .expect("writing to String is infallible");
                self.column += self.output.len() - before;
                return;
            }
        };
        self.push(short);
    }
}

fn simple_key(text: &str) -> bool {
    !text.is_empty()
        && !text.contains(['\n', '\u{85}', '\u{2028}', '\u{2029}'])
        && text.chars().take(SIMPLE_KEY_LIMIT).count() < SIMPLE_KEY_LIMIT
}

fn string_style(text: &str) -> Style {
    if text
        .bytes()
        .any(|byte| !matches!(byte, b'\n' | b' '..=b'~'))
        || text.contains(" \n")
        || text.contains("\n ")
    {
        return Style::Double;
    }
    if plain_syntax(text)
        && !python_resolves(text)
        && matches!(serde_yaml::from_str::<serde_yaml::Value>(text), Ok(serde_yaml::Value::String(read_back)) if read_back == text)
    {
        return Style::Plain;
    }
    Style::Single
}

fn plain_syntax(text: &str) -> bool {
    let bytes = text.as_bytes();
    let Some(&first) = bytes.first() else {
        return false;
    };
    // Only ASCII printable, LF, and spaces can reach this check.
    !text.contains('\n')
        && first != b' '
        && !text.ends_with([' ', ':'])
        && !text.starts_with("---")
        && !text.starts_with("...")
        && !b"#,[]{}&*!|>'\"%@\x60".contains(&first)
        && !(matches!(first, b'?' | b':' | b'-') && matches!(bytes.get(1), None | Some(b' ')))
        && !text.contains(": ")
        && !text.contains(" #")
}

// PyYAML 6.0.3's implicit float, int and timestamp patterns. The emitter only
// needs to distinguish a string from any other tag.
static PYTHON_RESOLVERS: LazyLock<RegexSet> = LazyLock::new(|| {
    RegexSet::new([
        r"\A(?:[-+]?[0-9][0-9_]*\.[0-9_]*(?:[eE][-+][0-9]+)?|\.[0-9][0-9_]*(?:[eE][-+][0-9]+)?|[-+]?[0-9][0-9_]*(?::[0-5]?[0-9])+\.[0-9_]*|[-+]?\.(?:inf|Inf|INF)|\.(?:nan|NaN|NAN))\z",
        r"\A[-+]?(?:0b[01_]+|0[0-7_]+|0|[1-9][0-9_]*|0x[0-9a-fA-F_]+|[1-9][0-9_]*(?::[0-5]?[0-9])+)\z",
        r"\A(?:[0-9]{4}-[0-9]{2}-[0-9]{2}|[0-9]{4}-[0-9]{1,2}-[0-9]{1,2}(?:[Tt]|[ \t]+)[0-9]{1,2}:[0-9]{2}:[0-9]{2}(?:\.[0-9]*)?(?:[ \t]*(?:Z|[-+][0-9]{1,2}(?::[0-9]{2})?))?)\z",
    ])
    .expect("literal PyYAML resolver patterns")
});

fn python_resolves(text: &str) -> bool {
    matches!(
        text,
        "yes"
            | "Yes"
            | "YES"
            | "no"
            | "No"
            | "NO"
            | "true"
            | "True"
            | "TRUE"
            | "false"
            | "False"
            | "FALSE"
            | "on"
            | "On"
            | "ON"
            | "off"
            | "Off"
            | "OFF"
            | "null"
            | "Null"
            | "NULL"
            | "~"
            | "="
            | "<<"
    ) || (text.starts_with(|ch: char| ch.is_ascii_digit() || matches!(ch, '-' | '+' | '.'))
        && PYTHON_RESOLVERS.is_match(text))
}

fn yaml_float(number: f64) -> Cow<'static, str> {
    if number.is_nan() {
        return Cow::Borrowed(".nan");
    }
    if number.is_infinite() {
        return Cow::Borrowed(if number.is_sign_negative() {
            "-.inf"
        } else {
            ".inf"
        });
    }
    let mut text = python_float_repr(number);
    if !text.contains('.')
        && let Some(exp) = text.find('e')
    {
        text.insert_str(exp, ".0");
    }
    Cow::Owned(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_yaml_preserves_document_order_and_scalar_types() {
        let value = Json::parse(r#"{"zeta":{"word":"yes","number":"0123","empty":null},"alpha":["Café","second line\nthird line"]}"#).unwrap();
        let insertion = safe_dump(&value, KeyOrder::Insertion);
        assert_eq!(
            insertion,
            "zeta:\n  word: 'yes'\n  number: '0123'\n  empty: null\nalpha:\n- \"Caf\\xE9\"\n- 'second line\n\n  third line'\n"
        );
        let sorted = safe_dump(&value, KeyOrder::Sorted);
        assert_eq!(
            sorted,
            "alpha:\n- \"Caf\\xE9\"\n- 'second line\n\n  third line'\nzeta:\n  empty: null\n  number: '0123'\n  word: 'yes'\n"
        );
        let parsed: serde_json::Value = serde_yaml::from_str(&insertion).unwrap();
        assert_eq!(parsed["zeta"]["word"], "yes");
        assert_eq!(parsed["zeta"]["number"], "0123");
        assert_eq!(parsed["alpha"][0], "Café");
    }
}
