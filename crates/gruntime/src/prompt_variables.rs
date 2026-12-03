//! Prompt variables as Python reads them: the pool's jsonb loader
//! (`_JsonContainerTextLoader`), then `PromptRecord.from_row`'s `json.loads`, then the
//! detail route's `_normalize_variable_spec` under Starlette's render, and the
//! inheriting save's `json.dumps`.
//!
//! `json.loads` accepts more than strict JSON: the `NaN`, `Infinity` and `-Infinity`
//! literals, a float literal beyond the double range (read as an infinity), a lone
//! surrogate escape, and integers of any width up to Python's 4,300-digit conversion
//! limit. [`PyJson`] holds all of them, so a row reads wherever Python's does, and the
//! render fails where Python's does.

use std::collections::HashMap;

use gobby_core::json::{self, Json};

type Failure = Box<dyn std::error::Error + Send + Sync>;

/// `sys.int_info.default_max_str_digits`: `int()` of a longer decimal raises.
const MAX_INT_DIGITS: usize = 4300;

/// Containers nested past this depth are refused. Python's limit is its C stack; this
/// bound keeps the recursive decode, render and drop within half a runtime worker's
/// 2 MiB stack, even unoptimized.
const MAX_DEPTH: usize = 256;

/// A value as `json.loads` returns it. A string is UTF-16 code units, since a Python
/// `str` decoded from JSON can hold a lone surrogate; an object keeps its first
/// position and last value per key.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum PyJson {
    Null,
    Bool(bool),
    /// An integer, as its decimal digits.
    Int(String),
    Float(f64),
    Str(Vec<u16>),
    Array(Vec<PyJson>),
    Object(Vec<(Vec<u16>, PyJson)>),
}

impl PyJson {
    /// Python's truth value.
    pub(crate) fn truthy(&self) -> bool {
        match self {
            PyJson::Null => false,
            PyJson::Bool(flag) => *flag,
            PyJson::Int(digits) => digits != "0",
            PyJson::Float(number) => *number != 0.0,
            PyJson::Str(units) => !units.is_empty(),
            PyJson::Array(items) => !items.is_empty(),
            PyJson::Object(members) => !members.is_empty(),
        }
    }

    /// The value as `json.dumps` sees it, or `None` when a string holds a lone
    /// surrogate, which neither UTF-8 nor jsonb can carry.
    fn to_json(&self) -> Option<Json> {
        Some(match self {
            PyJson::Null => Json::Null,
            PyJson::Bool(flag) => Json::Bool(*flag),
            PyJson::Int(digits) => Json::Int(digits.clone()),
            PyJson::Float(number) => Json::Float(*number),
            PyJson::Str(units) => Json::Str(String::from_utf16(units).ok()?),
            PyJson::Array(items) => {
                Json::Array(items.iter().map(PyJson::to_json).collect::<Option<_>>()?)
            }
            PyJson::Object(members) => Json::Object(
                members
                    .iter()
                    .map(|(key, item)| Some((String::from_utf16(key).ok()?, item.to_json()?)))
                    .collect::<Option<_>>()?,
            ),
        })
    }

    /// The loader's `json.dumps(sort_keys=True)` read back: every object's members in
    /// code point order of their keys.
    fn sorted(self) -> PyJson {
        match self {
            PyJson::Array(items) => PyJson::Array(items.into_iter().map(PyJson::sorted).collect()),
            PyJson::Object(members) => {
                let mut members: Vec<_> = members
                    .into_iter()
                    .map(|(key, item)| (key, item.sorted()))
                    .collect();
                members.sort_by_cached_key(|(key, _)| code_points(key));
                PyJson::Object(members)
            }
            other => other,
        }
    }

    fn member(&self, name: &str) -> Option<&PyJson> {
        let PyJson::Object(members) = self else {
            return None;
        };
        members
            .iter()
            .find(|(key, _)| key.iter().copied().eq(name.encode_utf16()))
            .map(|(_, item)| item)
    }
}

fn code_points(units: &[u16]) -> Vec<u32> {
    char::decode_utf16(units.iter().copied())
        .map(|decoded| decoded.map_or_else(|lone| u32::from(lone.unpaired_surrogate()), u32::from))
        .collect()
}

/// `json.loads(text)`.
pub(crate) fn loads(text: &str) -> Result<PyJson, Failure> {
    let mut parser = Parser {
        text: text.as_bytes(),
        at: 0,
    };
    parser.skip_space();
    let value = parser.value(0)?;
    parser.skip_space();
    if parser.at != parser.text.len() {
        return Err(format!("extra data at byte {}", parser.at).into());
    }
    Ok(value)
}

/// `PromptRecord.from_row`'s variables, from the column's jsonb text as the pool loader
/// hands it on: a container as its sorted dump, which `from_row` decodes back, and a
/// scalar decoded. So a container reads with sorted keys; a falsy scalar is no
/// variables; a non-empty string is decoded again, to whatever `json.loads` makes of
/// it; and a truthy number or `true` fails, as `json.loads` of a non-string raises.
pub(crate) fn decode(text: Option<&str>) -> Result<Option<PyJson>, Failure> {
    let Some(text) = text else {
        return Ok(None);
    };
    match loads(text)? {
        container @ (PyJson::Array(_) | PyJson::Object(_)) => Ok(Some(container.sorted())),
        scalar if !scalar.truthy() => Ok(None),
        PyJson::Str(units) => Ok(Some(loads(&String::from_utf16(&units)?)?)),
        _ => Err("prompt variables hold a non-string scalar".into()),
    }
}

/// The detail route's `variables` member: `(record.variables or {}).items()`, each spec
/// through `_normalize_variable_spec`, where a member's absence, not its null, takes
/// the default. A truthy non-object has no `items()` and fails, as does a lone
/// surrogate that reaches the body; a non-finite float fails at the render.
pub(crate) fn detail_member(variables: Option<&PyJson>) -> Result<Json, Failure> {
    let members = match variables {
        Some(PyJson::Object(members)) => members.as_slice(),
        Some(other) if other.truthy() => return Err("prompt variables are not an object".into()),
        _ => &[],
    };
    let spec = |kind: PyJson, required: PyJson, default: PyJson| {
        PyJson::Object(vec![
            ("type".encode_utf16().collect(), kind),
            ("required".encode_utf16().collect(), required),
            ("default".encode_utf16().collect(), default),
        ])
    };
    let str_kind = || PyJson::Str("str".encode_utf16().collect());
    let normalized = members
        .iter()
        .map(|(name, item)| {
            let normalized = match item {
                PyJson::Null => spec(str_kind(), PyJson::Bool(false), PyJson::Null),
                PyJson::Object(_) => spec(
                    item.member("type").cloned().unwrap_or_else(str_kind),
                    item.member("required")
                        .cloned()
                        .unwrap_or(PyJson::Bool(false)),
                    item.member("default").cloned().unwrap_or(PyJson::Null),
                ),
                other => spec(str_kind(), PyJson::Bool(false), other.clone()),
            };
            (name.clone(), normalized)
        })
        .collect();
    PyJson::Object(normalized)
        .to_json()
        .ok_or_else(|| "prompt variables hold a lone surrogate".into())
}

/// The inheriting save's `json.dumps(variables) if variables else None`, refused where
/// PostgreSQL's jsonb refuses Python's text: a non-finite float or a lone surrogate.
pub(crate) fn stored(variables: Option<&PyJson>) -> Result<Option<String>, Failure> {
    let Some(variables) = variables.filter(|variables| variables.truthy()) else {
        return Ok(None);
    };
    let value = variables
        .to_json()
        .ok_or("prompt variables hold a lone surrogate")?;
    json::dumps(&value, json::HTTP)
        .map(Some)
        .map_err(|error| format!("prompt variables have no jsonb form: {error:?}").into())
}

/// Python's `json` scanner (`Modules/_json.c`) over UTF-8 text, strict mode.
struct Parser<'a> {
    text: &'a [u8],
    at: usize,
}

impl Parser<'_> {
    fn peek_at(&self, offset: usize) -> Option<u8> {
        self.text.get(self.at + offset).copied()
    }

    fn eat(&mut self, byte: u8) -> bool {
        let found = self.peek_at(0) == Some(byte);
        self.at += usize::from(found);
        found
    }

    fn skip_space(&mut self) {
        while matches!(self.peek_at(0), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
    }

    fn skip_digits(&mut self) {
        while self.peek_at(0).is_some_and(|byte| byte.is_ascii_digit()) {
            self.at += 1;
        }
    }

    fn fail<T>(&self, what: &str) -> Result<T, Failure> {
        Err(format!("{what} at byte {}", self.at).into())
    }

    fn value(&mut self, depth: usize) -> Result<PyJson, Failure> {
        match self.peek_at(0) {
            Some(b'"') => {
                self.at += 1;
                return self.string().map(PyJson::Str);
            }
            Some(b'{') => return self.object(depth + 1),
            Some(b'[') => return self.array(depth + 1),
            _ => {}
        }
        self.literal().map_or_else(|| self.number(), Ok)
    }

    fn literal(&mut self) -> Option<PyJson> {
        const LITERALS: [(&str, PyJson); 6] = [
            ("null", PyJson::Null),
            ("true", PyJson::Bool(true)),
            ("false", PyJson::Bool(false)),
            ("NaN", PyJson::Float(f64::NAN)),
            ("Infinity", PyJson::Float(f64::INFINITY)),
            ("-Infinity", PyJson::Float(f64::NEG_INFINITY)),
        ];
        let rest = &self.text[self.at..];
        let (word, value) = LITERALS
            .into_iter()
            .find(|(word, _)| rest.starts_with(word.as_bytes()))?;
        self.at += word.len();
        Some(value)
    }

    /// `-?(0|[1-9][0-9]*)`, then `.[0-9]+` and `[eE][-+]?[0-9]+` when complete; either
    /// makes a float.
    fn number(&mut self) -> Result<PyJson, Failure> {
        let start = self.at;
        self.eat(b'-');
        match self.peek_at(0) {
            Some(b'0') => self.at += 1,
            Some(b'1'..=b'9') => self.skip_digits(),
            _ => {
                self.at = start;
                return self.fail("expecting value");
            }
        }
        let mut float = false;
        if self.peek_at(0) == Some(b'.') && self.peek_at(1).is_some_and(|b| b.is_ascii_digit()) {
            self.at += 1;
            self.skip_digits();
            float = true;
        }
        if matches!(self.peek_at(0), Some(b'e' | b'E')) {
            let sign = usize::from(matches!(self.peek_at(1), Some(b'+' | b'-')));
            if self.peek_at(1 + sign).is_some_and(|b| b.is_ascii_digit()) {
                self.at += 1 + sign;
                self.skip_digits();
                float = true;
            }
        }
        let token = std::str::from_utf8(&self.text[start..self.at])?;
        if float {
            // Rust rounds correctly and, as `float()` does, overflows to an infinity.
            return Ok(PyJson::Float(token.parse()?));
        }
        let digits = token.trim_start_matches('-');
        if digits.len() > MAX_INT_DIGITS {
            return self.fail("integer past the digit limit");
        }
        Ok(PyJson::Int(
            if digits == "0" { digits } else { token }.to_owned(),
        ))
    }

    /// The rest of a string after its opening quote.
    fn string(&mut self) -> Result<Vec<u16>, Failure> {
        let mut units = Vec::new();
        loop {
            let start = self.at;
            while self
                .peek_at(0)
                .is_some_and(|byte| byte != b'"' && byte != b'\\' && byte >= 0x20)
            {
                self.at += 1;
            }
            units.extend(std::str::from_utf8(&self.text[start..self.at])?.encode_utf16());
            let Some(byte) = self.peek_at(0) else {
                return self.fail("unterminated string");
            };
            self.at += 1;
            match byte {
                b'"' => return Ok(units),
                b'\\' => {}
                _ => return self.fail("invalid control character"),
            }
            let escaped = self.peek_at(0);
            self.at += 1;
            let unit = match escaped {
                Some(b'"') => u16::from(b'"'),
                Some(b'\\') => u16::from(b'\\'),
                Some(b'/') => u16::from(b'/'),
                Some(b'b') => 0x08,
                Some(b'f') => 0x0c,
                Some(b'n') => u16::from(b'\n'),
                Some(b'r') => u16::from(b'\r'),
                Some(b't') => u16::from(b'\t'),
                // A high surrogate escape directly followed by a low one makes a pair,
                // which adjacent UTF-16 units already are.
                Some(b'u') => self.hex_unit()?,
                _ => return self.fail("invalid escape"),
            };
            units.push(unit);
        }
    }

    fn hex_unit(&mut self) -> Result<u16, Failure> {
        let Some(hex) = self
            .text
            .get(self.at..self.at + 4)
            .filter(|hex| hex.iter().all(u8::is_ascii_hexdigit))
        else {
            return self.fail("invalid \\uXXXX escape");
        };
        self.at += 4;
        Ok(u16::from_str_radix(std::str::from_utf8(hex)?, 16)?)
    }

    fn object(&mut self, depth: usize) -> Result<PyJson, Failure> {
        if depth > MAX_DEPTH {
            return self.fail("nesting too deep");
        }
        self.at += 1;
        self.skip_space();
        let mut members: Vec<(Vec<u16>, PyJson)> = Vec::new();
        let mut positions: HashMap<Vec<u16>, usize> = HashMap::new();
        if self.eat(b'}') {
            return Ok(PyJson::Object(members));
        }
        loop {
            if !self.eat(b'"') {
                return self.fail("expecting property name enclosed in double quotes");
            }
            let key = self.string()?;
            self.skip_space();
            if !self.eat(b':') {
                return self.fail("expecting ':' delimiter");
            }
            self.skip_space();
            let value = self.value(depth)?;
            match positions.get(&key) {
                Some(&position) => members[position].1 = value,
                None => {
                    positions.insert(key.clone(), members.len());
                    members.push((key, value));
                }
            }
            self.skip_space();
            if self.eat(b'}') {
                return Ok(PyJson::Object(members));
            }
            if !self.eat(b',') {
                return self.fail("expecting ',' delimiter");
            }
            self.skip_space();
        }
    }

    fn array(&mut self, depth: usize) -> Result<PyJson, Failure> {
        if depth > MAX_DEPTH {
            return self.fail("nesting too deep");
        }
        self.at += 1;
        self.skip_space();
        let mut items = Vec::new();
        if self.eat(b']') {
            return Ok(PyJson::Array(items));
        }
        loop {
            items.push(self.value(depth)?);
            self.skip_space();
            if self.eat(b']') {
                return Ok(PyJson::Array(items));
            }
            if !self.eat(b',') {
                return self.fail("expecting ',' delimiter");
            }
            self.skip_space();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{PyJson, decode, detail_member, loads, stored};

    fn shape(text: &str) -> String {
        match loads(text) {
            Ok(value) => format!("{value:?}"),
            Err(_) => "refused".to_owned(),
        }
    }

    /// Each answer is `json.loads`'s on Python 3.14: what it accepts, and what it
    /// refuses.
    #[test]
    fn loads_accepts_what_python_accepts() {
        let cases = [
            (" NaN ", "Float(NaN)"),
            ("-Infinity", "Float(-inf)"),
            ("1.0e400", "Float(inf)"),
            ("1e-400", "Float(0.0)"),
            ("-0", "Int(\"0\")"),
            ("-0.0", "Float(-0.0)"),
            ("[NaN]", "Array([Float(NaN)])"),
            (r#""\ud800""#, "Str([55296])"),
            // An escaped pair, a raw astral character and a low surrogate left alone.
            (
                "\"\\ud83d\\ude00\u{1f600}\\udc00\u{e9}\"",
                "Str([55357, 56832, 55357, 56832, 56320, 233])",
            ),
            (
                r#"{"a": 1, "b": 2, "a": 3}"#,
                "Object([([97], Int(\"3\")), ([98], Int(\"2\"))])",
            ),
            ("nan", "refused"),
            ("-NaN", "refused"),
            ("+1", "refused"),
            ("01", "refused"),
            ("1.", "refused"),
            ("1e", "refused"),
            ("Infinityx", "refused"),
            ("[1,]", "refused"),
            (r#"{"a": 1,}"#, "refused"),
            ("\u{feff}{}", "refused"),
            ("\"\u{1}\"", "refused"),
            (r#""\x""#, "refused"),
            (r#""\u12g4""#, "refused"),
            ("\"open", "refused"),
            ("\u{a0}1", "refused"),
        ];
        let answers: Vec<_> = cases.iter().map(|(text, _)| (*text, shape(text))).collect();
        let expected: Vec<_> = cases
            .iter()
            .map(|(text, answer)| (*text, (*answer).to_owned()))
            .collect();
        assert_eq!(answers, expected);
    }

    #[test]
    fn integers_stop_at_python_digit_limit() {
        let at_limit = format!("-1{}", "0".repeat(4299));
        assert_eq!(loads(&at_limit).ok(), Some(PyJson::Int(at_limit.clone())));
        assert!(loads(&format!("1{}", "0".repeat(4300))).is_err());
        // A float literal has no digit limit.
        assert_eq!(
            loads(&format!("1{}.0", "0".repeat(5000))).ok(),
            Some(PyJson::Float(f64::INFINITY))
        );
    }

    /// The deepest accepted value decodes, sorts, renders and drops on a 1 MiB stack,
    /// half a runtime worker's.
    #[test]
    fn nesting_is_bounded() -> std::thread::Result<()> {
        std::thread::Builder::new()
            .stack_size(1 << 20)
            .spawn(|| {
                let nested = |depth: usize| format!("{}{}", "[".repeat(depth), "]".repeat(depth));
                assert!(loads(&nested(257)).is_err());
                let deep = decode(Some(&nested(256))).ok().flatten();
                assert_eq!(
                    stored(deep.as_ref()).ok().flatten().map(|text| text.len()),
                    Some(512)
                );
                assert!(detail_member(deep.as_ref()).is_err());
                // As a variable's default, the deepest value reaches the detail render.
                let spec = format!(r#"{{"v": {{"default": {}}}}}"#, nested(254));
                let rendered = decode(Some(&spec))
                    .ok()
                    .flatten()
                    .and_then(|variables| detail_member(Some(&variables)).ok())
                    .and_then(|member| {
                        gobby_core::json::dumps(&member, gobby_core::json::HTTP).ok()
                    });
                assert_eq!(
                    rendered,
                    Some(format!(
                        r#"{{"v":{{"type":"str","required":false,"default":{}}}}}"#,
                        nested(254)
                    ))
                );
            })
            .expect("a test thread starts")
            .join()
    }

    #[test]
    fn containers_read_sorted_and_strings_read_as_written() {
        let container = decode(Some(r#"{"é": 1, "z": 2, "a": {"y": 3, "b": 4}}"#))
            .ok()
            .flatten();
        let keys = |value: &PyJson| match value {
            PyJson::Object(members) => members
                .iter()
                .map(|(key, _)| String::from_utf16_lossy(key))
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        };
        let container = container.expect("a container decodes");
        assert_eq!(keys(&container), ["a", "z", "é"]);
        assert_eq!(
            container.member("a").map(keys),
            Some(vec!["b".to_owned(), "y".to_owned()])
        );
        let held = decode(Some(r#""{\"z\": 1, \"a\": 2}""#)).ok().flatten();
        assert_eq!(
            held.as_ref().map(keys),
            Some(vec!["z".to_owned(), "a".to_owned()])
        );
        assert_eq!(decode(Some("\"\"")).ok(), Some(None));
        assert_eq!(decode(Some("0")).ok(), Some(None));
        assert!(decode(Some("5")).is_err());
        assert!(decode(Some("true")).is_err());
    }
}
