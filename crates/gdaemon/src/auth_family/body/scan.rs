//! `json.loads` over decoded text: a port of CPython's C scanner (`Modules/_json.c`,
//! `scan_once_unicode`, `scanstring_unicode`, `_parse_object_unicode`,
//! `_parse_array_unicode`, `_match_number_unicode`) and `json.decoder.JSONDecoder.decode`,
//! with the same messages and the same positions, counted in code points.

use std::collections::HashMap;

use super::value::{PyStr, PyValue};

/// CPython's `sys.int_info.default_max_str_digits`: a longer decimal integer raises
/// `ValueError`.
const MAX_INT_DIGITS: usize = 4300;

/// Why the text is not a Python value.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ScanError {
    /// A `JSONDecodeError`: its bare message and its position.
    Decode { msg: &'static str, pos: usize },
    /// Any other exception, which FastAPI answers with 400.
    Other,
}

type Scan<T> = Result<(T, usize), ScanError>;

fn decode<T>(msg: &'static str, pos: usize) -> Result<T, ScanError> {
    Err(ScanError::Decode { msg, pos })
}

/// `JSONDecoder.decode`: whitespace, one value, whitespace, and nothing else.
pub(super) fn loads(text: &[u32]) -> Result<PyValue, ScanError> {
    let scanner = Scanner { text };
    let start = scanner.skip_ws(0);
    let (value, end) = scanner.scan_once(start)?;
    let end = scanner.skip_ws(end);
    if end != text.len() {
        return decode("Extra data", end);
    }
    Ok(value)
}

struct Scanner<'a> {
    text: &'a [u32],
}

const fn is_ws(c: u32) -> bool {
    matches!(c, 0x20 | 0x09 | 0x0a | 0x0d)
}

const fn is_digit(c: u32) -> bool {
    c >= b'0' as u32 && c <= b'9' as u32
}

impl Scanner<'_> {
    fn at(&self, index: usize) -> Option<u32> {
        self.text.get(index).copied()
    }

    fn is(&self, index: usize, c: u8) -> bool {
        self.at(index) == Some(u32::from(c))
    }

    fn skip_ws(&self, mut index: usize) -> usize {
        while self.at(index).is_some_and(is_ws) {
            index += 1;
        }
        index
    }

    /// Whether `word` follows `index` and something follows `word`'s first character's
    /// last needed index, as the C scanner's `idx + n < length` checks read.
    fn word(&self, index: usize, word: &str) -> bool {
        index + word.len() - 1 < self.text.len()
            && word
                .bytes()
                .enumerate()
                .all(|(offset, c)| self.is(index + offset, c))
    }

    /// `scan_once_unicode` with `_parse_object_unicode` and `_parse_array_unicode`: one
    /// value at `index`. The C scanner recurses into containers, and stops at a depth its
    /// stack decides; this one keeps the open containers on a heap stack, so the text's
    /// length is the only bound on nesting, and checks the same characters in the same order.
    fn scan_once(&self, mut index: usize) -> Scan<PyValue> {
        let mut open: Vec<Open> = Vec::new();
        'value: loop {
            let (mut value, mut next) = match self.at(index).and_then(char::from_u32) {
                Some(bracket @ ('{' | '[')) => {
                    index = self.skip_ws(index + 1);
                    if bracket == '{' {
                        if self.is(index, b'}') {
                            (PyValue::Dict(Vec::new()), index + 1)
                        } else {
                            let (key, value_at) = self.object_key(index)?;
                            open.push(Open::Object(Box::new(OpenObject {
                                entries: Vec::new(),
                                places: HashMap::new(),
                                key,
                            })));
                            index = value_at;
                            continue 'value;
                        }
                    } else if self.is(index, b']') {
                        (PyValue::List(Vec::new()), index + 1)
                    } else {
                        open.push(Open::Array(Vec::new()));
                        continue 'value;
                    }
                }
                _ => self.scan_scalar(index)?,
            };
            // Hand the finished value to the innermost open container, closing every
            // container it completes.
            loop {
                let Some(container) = open.last_mut() else {
                    return Ok((value, next));
                };
                let (close, name) = match container {
                    Open::Array(items) => {
                        push_member(items, value);
                        (b']', "array")
                    }
                    Open::Object(object) => {
                        let key =
                            std::mem::replace(&mut object.key, PyStr::from_text(String::new()));
                        // A repeated key keeps its first place and takes the last value,
                        // as `dict` does.
                        match object.places.get(&key) {
                            Some(&place) => object.entries[place].1 = value,
                            None => {
                                object.places.insert(key.clone(), object.entries.len());
                                push_member(&mut object.entries, (key, value));
                            }
                        }
                        (b'}', "object")
                    }
                };
                index = self.skip_ws(next);
                if self.is(index, close) {
                    value = match open.pop() {
                        Some(Open::Array(items)) => PyValue::List(items),
                        Some(Open::Object(object)) => PyValue::Dict(object.entries),
                        None => unreachable!("a container was open"),
                    };
                    next = index + 1;
                    continue;
                }
                if !self.is(index, b',') {
                    return decode("Expecting ',' delimiter", index);
                }
                let comma = index;
                index = self.skip_ws(index + 1);
                if self.is(index, close) {
                    return decode(
                        if name == "array" {
                            "Illegal trailing comma before end of array"
                        } else {
                            "Illegal trailing comma before end of object"
                        },
                        comma,
                    );
                }
                if let Some(Open::Object(object)) = open.last_mut() {
                    let (next_key, value_at) = self.object_key(index)?;
                    object.key = next_key;
                    index = value_at;
                }
                continue 'value;
            }
        }
    }

    /// The key of an object member at `index` and where its value starts, past the `:`
    /// and the whitespace around it.
    fn object_key(&self, index: usize) -> Scan<PyStr> {
        if !self.is(index, b'"') {
            return decode("Expecting property name enclosed in double quotes", index);
        }
        let (key, next) = self.scan_string(index + 1)?;
        let index = self.skip_ws(next);
        if !self.is(index, b':') {
            return decode("Expecting ':' delimiter", index);
        }
        Ok((key, self.skip_ws(index + 1)))
    }

    /// A value that is not a container: a string, a named constant or a number, or
    /// StopIteration, which `raw_decode` reports as "Expecting value" at `index`.
    fn scan_scalar(&self, index: usize) -> Scan<PyValue> {
        let Some(c) = self.at(index) else {
            return decode("Expecting value", index);
        };
        match char::from_u32(c) {
            Some('"') => {
                let (text, next) = self.scan_string(index + 1)?;
                return Ok((PyValue::Str(text), next));
            }
            Some('n') if self.word(index, "null") => return Ok((PyValue::None, index + 4)),
            Some('t') if self.word(index, "true") => {
                return Ok((PyValue::Bool(true), index + 4));
            }
            Some('f') if self.word(index, "false") => {
                return Ok((PyValue::Bool(false), index + 5));
            }
            Some('N') if self.word(index, "NaN") => {
                return Ok((PyValue::Float(f64::NAN), index + 3));
            }
            Some('I') if self.word(index, "Infinity") => {
                return Ok((PyValue::Float(f64::INFINITY), index + 8));
            }
            Some('-') if self.word(index, "-Infinity") => {
                return Ok((PyValue::Float(f64::NEG_INFINITY), index + 9));
            }
            _ => {}
        }
        self.match_number(index)
    }

    /// `_match_number_unicode`: an integer or a float, backtracking from a bare `.` or an
    /// exponent with no digits.
    fn match_number(&self, start: usize) -> Scan<PyValue> {
        let len = self.text.len();
        let digit_at = |at: usize| self.at(at).is_some_and(is_digit);
        let mut index = start;
        if self.is(index, b'-') {
            index += 1;
            if index >= len {
                return decode("Expecting value", start);
            }
        }
        match self.at(index) {
            Some(c) if (u32::from(b'1')..=u32::from(b'9')).contains(&c) => {
                index += 1;
                while digit_at(index) {
                    index += 1;
                }
            }
            Some(c) if c == u32::from(b'0') => index += 1,
            _ => return decode("Expecting value", start),
        }
        let mut is_float = false;
        if index + 1 < len && self.is(index, b'.') && digit_at(index + 1) {
            is_float = true;
            index += 2;
            while digit_at(index) {
                index += 1;
            }
        }
        if index + 1 < len && (self.is(index, b'e') || self.is(index, b'E')) {
            let exponent_start = index;
            index += 1;
            if index + 1 < len && (self.is(index, b'-') || self.is(index, b'+')) {
                index += 1;
            }
            while digit_at(index) {
                index += 1;
            }
            if digit_at(index - 1) {
                is_float = true;
            } else {
                index = exponent_start;
            }
        }
        // Every character matched is ASCII.
        let literal: String = self.text[start..index]
            .iter()
            .filter_map(|&c| char::from_u32(c))
            .collect();
        if is_float {
            let value = literal.parse::<f64>().map_err(|_| ScanError::Other)?;
            return Ok((PyValue::Float(value), index));
        }
        let digits = literal.strip_prefix('-').unwrap_or(&literal);
        if digits.len() > MAX_INT_DIGITS {
            return Err(ScanError::Other);
        }
        let canonical = if digits == "0" { digits } else { &literal };
        Ok((PyValue::Int(canonical.to_owned()), index))
    }

    /// `scanstring_unicode` with `strict=True`, from just after the opening quote.
    fn scan_string(&self, mut end: usize) -> Scan<PyStr> {
        let len = self.text.len();
        let begin = end - 1;
        let mut out: Vec<u32> = Vec::new();
        loop {
            let mut next = end;
            let mut terminator = None;
            while let Some(c) = self.at(next) {
                if c == u32::from(b'"') || c == u32::from(b'\\') {
                    terminator = Some(c);
                    break;
                }
                if c <= 0x1f {
                    return decode("Invalid control character at", next);
                }
                next += 1;
            }
            let Some(terminator) = terminator else {
                return decode("Unterminated string starting at", begin);
            };
            out.extend_from_slice(&self.text[end..next]);
            next += 1;
            if terminator == u32::from(b'"') {
                end = next;
                break;
            }
            let Some(escape) = self.at(next) else {
                return decode("Unterminated string starting at", begin);
            };
            if escape != u32::from(b'u') {
                end = next + 1;
                let decoded = match char::from_u32(escape) {
                    Some(c @ ('"' | '\\' | '/')) => c,
                    Some('b') => '\u{8}',
                    Some('f') => '\u{c}',
                    Some('n') => '\n',
                    Some('r') => '\r',
                    Some('t') => '\t',
                    _ => return decode("Invalid \\escape", end - 2),
                };
                out.push(u32::from(decoded));
                continue;
            }
            next += 1;
            end = next + 4;
            if end >= len {
                return decode("Invalid \\uXXXX escape", next - 1);
            }
            let Some(mut code) = self.hex4(next) else {
                return decode("Invalid \\uXXXX escape", end - 5);
            };
            if (0xd800..=0xdbff).contains(&code)
                && end + 6 < len
                && self.is(end, b'\\')
                && self.is(end + 1, b'u')
            {
                let Some(low) = self.hex4(end + 2) else {
                    return decode("Invalid \\uXXXX escape", end + 1);
                };
                if (0xdc00..=0xdfff).contains(&low) {
                    code = 0x10000 + ((code - 0xd800) << 10) + (low - 0xdc00);
                    end += 6;
                }
            }
            out.push(code);
        }
        Ok((PyStr::from_code_points(out), end))
    }

    /// Four hex digits at `index`.
    fn hex4(&self, index: usize) -> Option<u32> {
        (index..index + 4).try_fold(0u32, |acc, at| {
            let digit = char::from_u32(self.at(at)?)?.to_digit(16)?;
            Some((acc << 4) | digit)
        })
    }
}

/// Append `member` to a container, with room for just one when it is the first: in a body of
/// nested one-member containers, `Vec`'s first growth would hold four times the space used.
fn push_member<T>(members: &mut Vec<T>, member: T) {
    if members.is_empty() {
        members.reserve_exact(1);
    }
    members.push(member);
}

/// A container `scan_once` has opened and not yet closed. A body can open one per byte, so the
/// object's larger state is boxed.
enum Open {
    Array(Vec<PyValue>),
    Object(Box<OpenObject>),
}

/// An open object, its keys' places, and the key of the member whose value is being read.
struct OpenObject {
    entries: Vec<(PyStr, PyValue)>,
    places: HashMap<PyStr, usize>,
    key: PyStr,
}
