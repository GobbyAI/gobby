//! Prompt variables as Python reads them: the pool's jsonb loader
//! (`_JsonContainerTextLoader`), then `PromptRecord.from_row`'s `json.loads`, then the
//! detail route's `_normalize_variable_spec` under Starlette's render, and the save's
//! `json.dumps`. The save body is read here too, as strict JSON.
//!
//! `json.loads` accepts more than strict JSON: the `NaN`, `Infinity` and `-Infinity`
//! literals, a float literal beyond the double range (read as an infinity), a lone
//! surrogate escape, and integers of any width up to Python's 4,300-digit conversion
//! limit. [`PyJson`] holds all of them, so a row reads wherever Python's does, and the
//! render fails where Python's does.
//!
//! Nesting has no depth limit. A value is a flat arena of nodes that refer to their
//! children by index, and reading, sorting, writing and dropping it are loops over that
//! arena, so a value nested a million levels deep takes no more stack than a flat one.

use gobby_core::json;

type Failure = Box<dyn std::error::Error + Send + Sync>;

/// `sys.int_info.default_max_str_digits`: `int()` of a longer decimal raises.
const MAX_INT_DIGITS: usize = 4300;

/// An integer literal longer than Python's conversion limit, which `int()` refuses
/// with a `ValueError`.
#[derive(Debug)]
pub(crate) struct DigitLimit;

impl std::fmt::Display for DigitLimit {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "an integer is longer than {MAX_INT_DIGITS} digits"
        )
    }
}

impl std::error::Error for DigitLimit {}

/// Which text [`loads`] accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Grammar {
    /// What `json.loads` accepts.
    Python,
    /// Strict JSON: no `NaN` or infinity literal, no float literal beyond the double
    /// range, and no lone surrogate escape. Integers keep every digit.
    Strict,
}

/// One value in a [`PyJson`] arena. A string is UTF-16 code units, since a Python
/// `str` decoded from JSON can hold a lone surrogate; an array and an object hold the
/// arena indices of their items.
#[derive(Debug, Clone)]
enum Node {
    Null,
    Bool(bool),
    /// An integer, as its decimal digits.
    Int(String),
    Float(f64),
    Str(Vec<u16>),
    Array(Vec<usize>),
    /// Members in order, each key once: its first position and its last value.
    Object(Vec<(Vec<u16>, usize)>),
}

impl Node {
    /// Python's truth value.
    fn truthy(&self) -> bool {
        match self {
            Node::Null => false,
            Node::Bool(flag) => *flag,
            Node::Int(digits) => digits != "0",
            Node::Float(number) => *number != 0.0,
            Node::Str(units) => !units.is_empty(),
            Node::Array(items) => !items.is_empty(),
            Node::Object(members) => !members.is_empty(),
        }
    }
}

/// A value as `json.loads` returns it: the node at `root` of its arena.
#[derive(Debug, Clone)]
pub(crate) struct PyJson {
    nodes: Vec<Node>,
    root: usize,
}

/// One member of an object, as a save reads its body.
pub(crate) enum Member {
    Absent,
    Null,
    Text(String),
    Object(PyJson),
    Other,
}

impl PyJson {
    fn node(&self, at: usize) -> &Node {
        &self.nodes[at]
    }

    /// Python's truth value.
    pub(crate) fn truthy(&self) -> bool {
        self.node(self.root).truthy()
    }

    pub(crate) fn is_object(&self) -> bool {
        matches!(self.node(self.root), Node::Object(_))
    }

    /// The index of member `name` of the object at `at`.
    fn member_at(&self, at: usize, name: &str) -> Option<usize> {
        let Node::Object(members) = self.node(at) else {
            return None;
        };
        members
            .iter()
            .find(|(key, _)| key.iter().copied().eq(name.encode_utf16()))
            .map(|(_, item)| *item)
    }

    /// Member `name` of this object.
    pub(crate) fn member(&self, name: &str) -> Member {
        let Some(at) = self.member_at(self.root, name) else {
            return Member::Absent;
        };
        match self.node(at) {
            Node::Null => Member::Null,
            Node::Str(units) => String::from_utf16(units).map_or(Member::Other, Member::Text),
            Node::Object(_) => Member::Object(PyJson {
                nodes: self.nodes.clone(),
                root: at,
            }),
            _ => Member::Other,
        }
    }

    /// The loader's `json.dumps(sort_keys=True)` read back: every object's members in
    /// code point order of their keys.
    fn sort_objects(&mut self) {
        for node in &mut self.nodes {
            if let Node::Object(members) = node {
                members.sort_by_cached_key(|(key, _)| code_points(key));
            }
        }
    }
}

fn code_points(units: &[u16]) -> Vec<u32> {
    char::decode_utf16(units.iter().copied())
        .map(|decoded| decoded.map_or_else(|lone| u32::from(lone.unpaired_surrogate()), u32::from))
        .collect()
}

/// `json.loads(text)` under `grammar`. An integer past Python's digit limit fails with
/// [`DigitLimit`].
pub(crate) fn loads(text: &str, grammar: Grammar) -> Result<PyJson, Failure> {
    Parser {
        text: text.as_bytes(),
        at: 0,
        grammar,
        nodes: Vec::new(),
    }
    .document()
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
    let mut value = loads(text, Grammar::Python)?;
    let root = value.node(value.root);
    if matches!(root, Node::Array(_) | Node::Object(_)) {
        value.sort_objects();
        return Ok(Some(value));
    }
    match root {
        scalar if !scalar.truthy() => Ok(None),
        Node::Str(units) => Ok(Some(loads(&String::from_utf16(units)?, Grammar::Python)?)),
        _ => Err("prompt variables hold a non-string scalar".into()),
    }
}

/// The detail route's `variables` member as Starlette renders it:
/// `(record.variables or {}).items()`, each spec through `_normalize_variable_spec`,
/// where a member's absence, not its null, takes the default. A truthy non-object has
/// no `items()` and fails, as does a lone surrogate or a non-finite float that reaches
/// the render.
pub(crate) fn detail_member(variables: Option<&PyJson>) -> Result<String, Failure> {
    let mut out = String::from("{");
    let Some(tree) = variables else {
        out.push('}');
        return Ok(out);
    };
    let members = match tree.node(tree.root) {
        Node::Object(members) => members.as_slice(),
        other if other.truthy() => return Err("prompt variables are not an object".into()),
        _ => &[],
    };
    for (index, (name, item)) in members.iter().enumerate() {
        if index != 0 {
            out.push(',');
        }
        write_string(name, Style::Http, &mut out)?;
        let (kind, required, default) = match tree.node(*item) {
            Node::Null => (None, None, None),
            Node::Object(_) => (
                tree.member_at(*item, "type"),
                tree.member_at(*item, "required"),
                tree.member_at(*item, "default"),
            ),
            _ => (None, None, Some(*item)),
        };
        for (label, member, absent) in [
            (r#":{"type":"#, kind, r#""str""#),
            (r#","required":"#, required, "false"),
            (r#","default":"#, default, "null"),
        ] {
            out.push_str(label);
            match member {
                Some(at) => write(tree, at, Style::Http, &mut out)?,
                None => out.push_str(absent),
            }
        }
        out.push('}');
    }
    out.push('}');
    Ok(out)
}

/// A save's `json.dumps(variables) if variables else None`, as Python writes it. The
/// text keeps what jsonb refuses, a non-finite float or a lone surrogate escape, so
/// the save fails in PostgreSQL where Python's does.
pub(crate) fn stored(variables: Option<&PyJson>) -> Result<Option<String>, Failure> {
    let Some(variables) = variables.filter(|variables| variables.truthy()) else {
        return Ok(None);
    };
    let mut out = String::new();
    write(variables, variables.root, Style::Python, &mut out)?;
    Ok(Some(out))
}

/// How a value is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Style {
    /// `json.dumps(value)`: ASCII with `\uXXXX` escapes, `", "` and `": "`, and the
    /// non-finite floats as `NaN`, `Infinity` and `-Infinity`.
    Python,
    /// Starlette's render: UTF-8, `","` and `":"`, and a non-finite float or a lone
    /// surrogate refused.
    Http,
}

/// Writes the node at `at` and everything under it, in member order.
fn write(tree: &PyJson, at: usize, style: Style, out: &mut String) -> Result<(), Failure> {
    enum Step<'a> {
        Value(usize),
        Text(&'static str),
        Key(&'a [u16]),
    }
    let (item_separator, key_separator) = match style {
        Style::Python => (", ", ": "),
        Style::Http => (",", ":"),
    };
    let mut steps = vec![Step::Value(at)];
    while let Some(step) = steps.pop() {
        let at = match step {
            Step::Text(text) => {
                out.push_str(text);
                continue;
            }
            Step::Key(units) => {
                write_string(units, style, out)?;
                continue;
            }
            Step::Value(at) => at,
        };
        match tree.node(at) {
            Node::Null => out.push_str("null"),
            Node::Bool(flag) => out.push_str(if *flag { "true" } else { "false" }),
            Node::Int(digits) => out.push_str(digits),
            Node::Float(number) => write_float(*number, style, out)?,
            Node::Str(units) => write_string(units, style, out)?,
            Node::Array(items) => {
                out.push('[');
                steps.push(Step::Text("]"));
                for (index, item) in items.iter().enumerate().rev() {
                    steps.push(Step::Value(*item));
                    if index != 0 {
                        steps.push(Step::Text(item_separator));
                    }
                }
            }
            Node::Object(members) => {
                out.push('{');
                steps.push(Step::Text("}"));
                for (index, (key, item)) in members.iter().enumerate().rev() {
                    steps.push(Step::Value(*item));
                    steps.push(Step::Text(key_separator));
                    steps.push(Step::Key(key));
                    if index != 0 {
                        steps.push(Step::Text(item_separator));
                    }
                }
            }
        }
    }
    Ok(())
}

fn write_float(number: f64, style: Style, out: &mut String) -> Result<(), Failure> {
    if number.is_finite() {
        out.push_str(&json::python_float_repr(number));
        return Ok(());
    }
    if style == Style::Http {
        return Err("a non-finite float does not render".into());
    }
    out.push_str(if number.is_nan() {
        "NaN"
    } else if number > 0.0 {
        "Infinity"
    } else {
        "-Infinity"
    });
    Ok(())
}

/// A string with its quotes. `json.dumps` escapes `"`, `\` and every unit outside
/// printable ASCII, a lone surrogate included; the render writes UTF-8, which a lone
/// surrogate cannot be.
fn write_string(units: &[u16], style: Style, out: &mut String) -> Result<(), Failure> {
    if style == Style::Http {
        out.push_str(&json::quote(&String::from_utf16(units)?, false));
        return Ok(());
    }
    out.push('"');
    for &unit in units {
        match unit {
            0x22 => out.push_str("\\\""),
            0x5c => out.push_str("\\\\"),
            0x0a => out.push_str("\\n"),
            0x0d => out.push_str("\\r"),
            0x09 => out.push_str("\\t"),
            0x08 => out.push_str("\\b"),
            0x0c => out.push_str("\\f"),
            0x20..=0x7e => out.push(char::from(unit as u8)),
            _ => out.push_str(&format!("\\u{unit:04x}")),
        }
    }
    out.push('"');
    Ok(())
}

/// An open container while its members are read.
enum Frame {
    Array {
        at: usize,
        items: Vec<usize>,
    },
    Object {
        at: usize,
        members: Vec<(Vec<u16>, usize)>,
        key: Vec<u16>,
    },
}

/// Python's `json` scanner (`Modules/_json.c`) over UTF-8 text, strict mode, with its
/// open containers on a heap stack.
struct Parser<'a> {
    text: &'a [u8],
    at: usize,
    grammar: Grammar,
    nodes: Vec<Node>,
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

    /// The whole text as one value, with only whitespace around it.
    fn document(mut self) -> Result<PyJson, Failure> {
        let mut frames: Vec<Frame> = Vec::new();
        self.skip_space();
        loop {
            // A value starts here: a scalar, or a container whose first item follows.
            let at = self.nodes.len();
            match self.peek_at(0) {
                Some(b'[') => {
                    self.at += 1;
                    self.skip_space();
                    self.nodes.push(Node::Array(Vec::new()));
                    if !self.eat(b']') {
                        let items = Vec::new();
                        frames.push(Frame::Array { at, items });
                        continue;
                    }
                }
                Some(b'{') => {
                    self.at += 1;
                    self.skip_space();
                    self.nodes.push(Node::Object(Vec::new()));
                    if !self.eat(b'}') {
                        let key = self.key()?;
                        let members = Vec::new();
                        frames.push(Frame::Object { at, members, key });
                        continue;
                    }
                }
                _ => {
                    let scalar = self.scalar()?;
                    self.nodes.push(scalar);
                }
            }
            // The value is complete: hand it to its container, closing each container
            // it completes, until one expects another item.
            let mut value = at;
            loop {
                let Some(frame) = frames.last_mut() else {
                    self.skip_space();
                    if self.at != self.text.len() {
                        return self.fail("extra data");
                    }
                    return Ok(PyJson {
                        nodes: self.nodes,
                        root: value,
                    });
                };
                let close = match frame {
                    Frame::Array { items, .. } => {
                        items.push(value);
                        b']'
                    }
                    Frame::Object { members, key, .. } => {
                        members.push((std::mem::take(key), value));
                        b'}'
                    }
                };
                self.skip_space();
                if self.eat(close) {
                    value = match frames.pop() {
                        Some(Frame::Array { at, items }) => {
                            self.nodes[at] = Node::Array(items);
                            at
                        }
                        Some(Frame::Object { at, members, .. }) => {
                            self.nodes[at] = Node::Object(last_value_per_key(members));
                            at
                        }
                        None => return self.fail("no open container"),
                    };
                    continue;
                }
                if !self.eat(b',') {
                    return self.fail("expecting ',' delimiter");
                }
                self.skip_space();
                if let Frame::Object { key, .. } = frame {
                    *key = self.key()?;
                }
                break;
            }
        }
    }

    /// A member's key and its `:`, with the whitespace after it.
    fn key(&mut self) -> Result<Vec<u16>, Failure> {
        if !self.eat(b'"') {
            return self.fail("expecting property name enclosed in double quotes");
        }
        let key = self.string()?;
        self.skip_space();
        if !self.eat(b':') {
            return self.fail("expecting ':' delimiter");
        }
        self.skip_space();
        Ok(key)
    }

    fn scalar(&mut self) -> Result<Node, Failure> {
        if self.eat(b'"') {
            return self.string().map(Node::Str);
        }
        match self.literal() {
            Some(node) => Ok(node),
            None => self.number(),
        }
    }

    fn literal(&mut self) -> Option<Node> {
        const LITERALS: [(&str, Node); 6] = [
            ("null", Node::Null),
            ("true", Node::Bool(true)),
            ("false", Node::Bool(false)),
            ("NaN", Node::Float(f64::NAN)),
            ("Infinity", Node::Float(f64::INFINITY)),
            ("-Infinity", Node::Float(f64::NEG_INFINITY)),
        ];
        let rest = &self.text[self.at..];
        let (word, node) = LITERALS
            .into_iter()
            .find(|(word, _)| rest.starts_with(word.as_bytes()))?;
        if self.grammar == Grammar::Strict && matches!(node, Node::Float(_)) {
            return None;
        }
        self.at += word.len();
        Some(node)
    }

    /// `-?(0|[1-9][0-9]*)`, then `.[0-9]+` and `[eE][-+]?[0-9]+` when complete; either
    /// makes a float.
    fn number(&mut self) -> Result<Node, Failure> {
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
            let number: f64 = token.parse()?;
            if self.grammar == Grammar::Strict && !number.is_finite() {
                return self.fail("number out of range");
            }
            return Ok(Node::Float(number));
        }
        let digits = token.trim_start_matches('-');
        if digits.len() > MAX_INT_DIGITS {
            return Err(Box::new(DigitLimit));
        }
        Ok(Node::Int(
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
                b'"' => break,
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
        if self.grammar == Grammar::Strict
            && char::decode_utf16(units.iter().copied()).any(|decoded| decoded.is_err())
        {
            return self.fail("lone surrogate");
        }
        Ok(units)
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
}

/// An object's members as a `dict` keeps them: each key at its first position, with
/// its last value.
fn last_value_per_key(members: Vec<(Vec<u16>, usize)>) -> Vec<(Vec<u16>, usize)> {
    if members.len() < 2 {
        return members;
    }
    let mut kept: Vec<(Vec<u16>, usize)> = Vec::with_capacity(members.len());
    let mut positions: std::collections::HashMap<Vec<u16>, usize> = Default::default();
    for (key, value) in members {
        match positions.get(&key) {
            Some(&position) => kept[position].1 = value,
            None => {
                positions.insert(key.clone(), kept.len());
                kept.push((key, value));
            }
        }
    }
    kept
}

#[cfg(test)]
#[path = "prompt_variables/tests.rs"]
mod tests;
