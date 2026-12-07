//! Prompt variables as Python reads them: the pool's jsonb loader
//! (`_JsonContainerTextLoader`), then `PromptRecord.from_row`'s `json.loads`, then the
//! detail route's `_normalize_variable_spec` under Starlette's render, and the save's
//! `json.dumps`. The save body is read here too, as FastAPI's `json.loads` of the
//! request bytes reads it.
//!
//! `json.loads` accepts more than strict JSON: the `NaN`, `Infinity` and `-Infinity`
//! literals, a float literal beyond the double range (read as an infinity), a lone
//! surrogate, and integers of any width up to Python's 4,300-digit conversion limit.
//! [`PyJson`] holds all of them, with each string as Python's code points, so a value
//! reads wherever Python's does. The render refuses what Starlette's refuses: a
//! non-finite float and a lone surrogate.
//!
//! Nesting has no depth limit. A value is a flat arena of nodes that refer to their
//! children by index, and reading, sorting, writing and dropping it are loops over that
//! arena, so a value nested a million levels deep takes no more stack than a flat one.
//! Only [`PyJson::to_json`] has a limit, which is Python's own.
//! Python's detail render converts the response recursively first (`to_json_safe`), so
//! past its recursion limit, under a thousand levels, Python's detail answers 500 where
//! this render answers 200.

use std::borrow::Cow;

use gobby_core::json::{self, Json};

type Failure = Box<dyn std::error::Error + Send + Sync>;

/// `sys.int_info.default_max_str_digits`: `int()` of a longer decimal raises.
const MAX_INT_DIGITS: usize = 4300;

/// The levels `pydantic_core.to_json` writes, the outermost value's included: it raises
/// "Circular reference detected (depth exceeded)" on any value further in.
const MAX_TO_JSON_LEVELS: usize = 255;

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

/// Why FastAPI refuses a request body before the route runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BodyRefusal {
    /// `json.loads` raised something other than `JSONDecodeError`: the bytes do not
    /// decode, or an integer is past the digit limit. FastAPI answers 400.
    Unreadable,
    /// `JSONDecodeError`: FastAPI answers 422.
    Malformed,
}

/// One value in a [`PyJson`] arena. A string is its code points, since a Python `str`
/// can hold a lone surrogate; an array and an object hold the arena indices of their
/// items.
#[derive(Debug, Clone)]
enum Node {
    Null,
    Bool(bool),
    /// An integer, as its decimal digits.
    Int(String),
    Float(f64),
    Str(Vec<u32>),
    Array(Vec<usize>),
    /// Members in order, each key once: its first position and its last value.
    Object(Vec<(Vec<u32>, usize)>),
}

impl Node {
    /// Python's truth value.
    fn truthy(&self) -> bool {
        match self {
            Node::Null => false,
            Node::Bool(flag) => *flag,
            Node::Int(digits) => digits != "0",
            Node::Float(number) => *number != 0.0,
            Node::Str(points) => !points.is_empty(),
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
    /// A string holding a lone surrogate, which UTF-8 cannot encode, so storing it
    /// fails. The text has U+FFFD in place of each lone surrogate.
    UnencodableText(String),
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
            .find(|(key, _)| key.iter().copied().eq(name.chars().map(u32::from)))
            .map(|(_, item)| *item)
    }

    /// Member `name` of this object.
    pub(crate) fn member(&self, name: &str) -> Member {
        let Some(at) = self.member_at(self.root, name) else {
            return Member::Absent;
        };
        match self.node(at) {
            Node::Null => Member::Null,
            Node::Str(points) => match text(points) {
                Some(text) => Member::Text(text),
                None => Member::UnencodableText(
                    points
                        .iter()
                        .map(|&point| char::from_u32(point).unwrap_or(char::REPLACEMENT_CHARACTER))
                        .collect(),
                ),
            },
            Node::Object(_) => Member::Object(PyJson {
                nodes: self.nodes.clone(),
                root: at,
            }),
            _ => Member::Other,
        }
    }

    /// Whether Starlette's render takes this value: no non-finite float and no lone
    /// surrogate anywhere in it.
    pub(crate) fn renders(&self) -> bool {
        self.renders_at(self.root)
    }

    /// Whether Starlette's render takes member `name`, when present.
    pub(crate) fn member_renders(&self, name: &str) -> bool {
        self.member_at(self.root, name)
            .is_none_or(|at| self.renders_at(at))
    }

    fn renders_at(&self, at: usize) -> bool {
        write(self, at, Style::Http, &mut String::new()).is_ok()
    }

    /// Whether every number and string in this value, object keys included, has a jsonb
    /// form: no non-finite float, no lone surrogate and no U+0000.
    pub(crate) fn storable(&self) -> bool {
        let takes = |points: &[u32]| {
            points
                .iter()
                .all(|&point| point != 0 && char::from_u32(point).is_some())
        };
        let mut pending = vec![self.root];
        while let Some(at) = pending.pop() {
            let taken = match self.node(at) {
                Node::Null | Node::Bool(_) | Node::Int(_) => true,
                Node::Float(number) => number.is_finite(),
                Node::Str(points) => takes(points),
                Node::Array(items) => {
                    pending.extend(items);
                    true
                }
                Node::Object(members) => {
                    pending.extend(members.iter().map(|(_, item)| *item));
                    members.iter().all(|(key, _)| takes(key))
                }
            };
            if !taken {
                return false;
            }
        }
        true
    }

    /// This value as `pydantic_core.to_json` writes it, read back. It fails where Python's
    /// raises: on a lone surrogate in a string or key, and on a value nested too deep. So
    /// the result is shallow enough for code that recurses over a [`Json`].
    pub(crate) fn to_json(&self) -> Result<Json, Failure> {
        self.to_json_at(self.root, 1)
    }

    fn to_json_at(&self, at: usize, level: usize) -> Result<Json, Failure> {
        if level > MAX_TO_JSON_LEVELS {
            return Err(format!("a value is nested past {MAX_TO_JSON_LEVELS} levels").into());
        }
        let encoded = |points: &[u32]| text(points).ok_or("a lone surrogate has no UTF-8 form");
        Ok(match self.node(at) {
            Node::Null => Json::Null,
            Node::Bool(flag) => Json::Bool(*flag),
            Node::Int(digits) => Json::Int(digits.clone()),
            Node::Float(number) => Json::Float(*number),
            Node::Str(points) => Json::Str(encoded(points)?),
            // Loops, so that a level is one stack frame.
            Node::Array(items) => {
                let mut values = Vec::with_capacity(items.len());
                for item in items {
                    values.push(self.to_json_at(*item, level + 1)?);
                }
                Json::Array(values)
            }
            Node::Object(members) => {
                let mut entries = Vec::with_capacity(members.len());
                for (key, item) in members {
                    entries.push((encoded(key)?, self.to_json_at(*item, level + 1)?));
                }
                Json::Object(entries)
            }
        })
    }

    /// The loader's `json.dumps(sort_keys=True)` read back: every object's members in
    /// code point order of their keys.
    fn sort_objects(&mut self) {
        for node in &mut self.nodes {
            if let Node::Object(members) = node {
                members.sort_by(|left, right| left.0.cmp(&right.0));
            }
        }
    }
}

/// The code points as a `String`, unless one is a lone surrogate.
fn text(points: &[u32]) -> Option<String> {
    points.iter().map(|&point| char::from_u32(point)).collect()
}

/// `json.loads(text)` over text in UTF-8 that may also hold the three-byte form of a
/// lone surrogate. An integer past Python's digit limit fails with [`DigitLimit`].
fn loads(text: &[u8]) -> Result<PyJson, Failure> {
    Parser {
        text,
        at: 0,
        nodes: Vec::new(),
    }
    .document()
}

/// FastAPI's read of a JSON request body: `json.loads` of the bytes, which decodes them
/// in the encoding `json.detect_encoding` names, with `surrogatepass`, then parses.
pub(crate) fn loads_body(body: &[u8]) -> Result<PyJson, BodyRefusal> {
    let text = decode_body(body).ok_or(BodyRefusal::Unreadable)?;
    loads(&text).map_err(|error| {
        if error.is::<DigitLimit>() {
            BodyRefusal::Unreadable
        } else {
            BodyRefusal::Malformed
        }
    })
}

/// `bytes.decode(json.detect_encoding(body), "surrogatepass")`, as UTF-8 that may hold
/// the three-byte form of a lone surrogate. `None` where Python's decode raises.
fn decode_body(body: &[u8]) -> Option<Cow<'_, [u8]>> {
    const UTF32_BOMS: [&[u8]; 2] = [b"\x00\x00\xfe\xff", b"\xff\xfe\x00\x00"];
    let points = if let Some(bom) = UTF32_BOMS.iter().find(|bom| body.starts_with(bom)) {
        utf32_points(&body[4..], bom[0] == 0)?
    } else if body.starts_with(b"\xfe\xff") || body.starts_with(b"\xff\xfe") {
        utf16_points(&body[2..], body[0] == 0xfe)?
    } else if let Some(rest) = body.strip_prefix(b"\xef\xbb\xbf") {
        utf8_points(rest)?;
        return Some(Cow::Borrowed(rest));
    } else {
        match body {
            [0, second, ..] if body.len() >= 4 && *second != 0 => utf16_points(body, true)?,
            [0, ..] if body.len() >= 4 => utf32_points(body, true)?,
            [_, 0, third, fourth, ..] if *third != 0 || *fourth != 0 => utf16_points(body, false)?,
            [_, 0, _, _, ..] => utf32_points(body, false)?,
            [0, _] => utf16_points(body, true)?,
            [_, 0] => utf16_points(body, false)?,
            _ => {
                utf8_points(body)?;
                return Some(Cow::Borrowed(body));
            }
        }
    };
    Some(Cow::Owned(encode_points(&points)))
}

/// UTF-8 decoded with `surrogatepass`: UTF-8, plus the three-byte form of a surrogate,
/// each surrogate its own code point.
fn utf8_points(bytes: &[u8]) -> Option<Vec<u32>> {
    let mut points = Vec::with_capacity(bytes.len());
    let mut rest = bytes;
    loop {
        let (valid, tail) = match std::str::from_utf8(rest) {
            Ok(valid) => (valid, &[][..]),
            Err(error) => {
                let (valid, tail) = rest.split_at(error.valid_up_to());
                (std::str::from_utf8(valid).ok()?, tail)
            }
        };
        points.extend(valid.chars().map(u32::from));
        match tail {
            [] => return Some(points),
            [0xed, second @ 0xa0..=0xbf, third @ 0x80..=0xbf, after @ ..] => {
                points.push(0xd000 | (u32::from(second & 0x3f) << 6) | u32::from(third & 0x3f));
                rest = after;
            }
            _ => return None,
        }
    }
}

/// UTF-16 decoded with `surrogatepass`: a high surrogate followed by a low one is one
/// code point, any other surrogate stands alone, and an odd byte count fails.
fn utf16_points(bytes: &[u8], big_endian: bool) -> Option<Vec<u32>> {
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            let pair = [pair[0], pair[1]];
            if big_endian {
                u16::from_be_bytes(pair)
            } else {
                u16::from_le_bytes(pair)
            }
        })
        .collect();
    Some(
        char::decode_utf16(units)
            .map(|decoded| {
                decoded.map_or_else(|lone| u32::from(lone.unpaired_surrogate()), u32::from)
            })
            .collect(),
    )
}

/// UTF-32 decoded with `surrogatepass`: a surrogate is its own code point, a value past
/// U+10FFFF and a byte count that is not a multiple of four fail.
fn utf32_points(bytes: &[u8], big_endian: bool) -> Option<Vec<u32>> {
    if !bytes.len().is_multiple_of(4) {
        return None;
    }
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|quad| {
            let quad = [quad[0], quad[1], quad[2], quad[3]];
            let point = if big_endian {
                u32::from_be_bytes(quad)
            } else {
                u32::from_le_bytes(quad)
            };
            (point <= 0x10ffff).then_some(point)
        })
        .collect()
}

/// Code points as UTF-8, a lone surrogate in its three-byte form.
fn encode_points(points: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(points.len());
    for &point in points {
        match char::from_u32(point) {
            Some(c) => out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
            None => out.extend_from_slice(&[
                0xed,
                0x80 | ((point >> 6) & 0x3f) as u8,
                0x80 | (point & 0x3f) as u8,
            ]),
        }
    }
    out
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
    let mut value = loads(text.as_bytes())?;
    let root = value.node(value.root);
    if matches!(root, Node::Array(_) | Node::Object(_)) {
        value.sort_objects();
        return Ok(Some(value));
    }
    match root {
        scalar if !scalar.truthy() => Ok(None),
        Node::Str(points) => Ok(Some(loads(&encode_points(points))?)),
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
/// text of a stored row's variables keeps what jsonb refuses (a non-finite float, a lone
/// surrogate or U+0000 escape), so a save that inherits them fails in PostgreSQL. A
/// body's variables are checked with [`PyJson::storable`] before they get here.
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
        Key(&'a [u32]),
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

/// A string with its quotes. `json.dumps` escapes `"`, `\` and every code point
/// outside printable ASCII, a lone surrogate included and one past U+FFFF as its
/// surrogate pair; the render writes UTF-8, which a lone surrogate cannot be.
fn write_string(points: &[u32], style: Style, out: &mut String) -> Result<(), Failure> {
    if style == Style::Http {
        let Some(text) = text(points) else {
            return Err("a lone surrogate does not render".into());
        };
        out.push_str(&json::quote(&text, false));
        return Ok(());
    }
    out.push('"');
    for &unit in points {
        match unit {
            0x22 => out.push_str("\\\""),
            0x5c => out.push_str("\\\\"),
            0x0a => out.push_str("\\n"),
            0x0d => out.push_str("\\r"),
            0x09 => out.push_str("\\t"),
            0x08 => out.push_str("\\b"),
            0x0c => out.push_str("\\f"),
            0x20..=0x7e => out.push(char::from(unit as u8)),
            0x10000.. => {
                let offset = unit - 0x10000;
                let high = 0xd800 | (offset >> 10);
                let low = 0xdc00 | (offset & 0x3ff);
                out.push_str(&format!("\\u{high:04x}\\u{low:04x}"));
            }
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
        members: Vec<(Vec<u32>, usize)>,
        key: Vec<u32>,
    },
}

/// Python's `json` scanner (`Modules/_json.c`), strict mode, with its open containers
/// on a heap stack, over UTF-8 text that may also hold the three-byte form of a lone
/// surrogate.
struct Parser<'a> {
    text: &'a [u8],
    at: usize,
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
    fn key(&mut self) -> Result<Vec<u32>, Failure> {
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
            return Ok(Node::Float(token.parse()?));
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
    fn string(&mut self) -> Result<Vec<u32>, Failure> {
        let mut points = Vec::new();
        loop {
            let start = self.at;
            while self
                .peek_at(0)
                .is_some_and(|byte| byte != b'"' && byte != b'\\' && byte >= 0x20)
            {
                self.at += 1;
            }
            let Some(run) = utf8_points(&self.text[start..self.at]) else {
                return self.fail("invalid text");
            };
            points.extend(run);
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
            let point = match escaped {
                Some(b'"') => u32::from(b'"'),
                Some(b'\\') => u32::from(b'\\'),
                Some(b'/') => u32::from(b'/'),
                Some(b'b') => 0x08,
                Some(b'f') => 0x0c,
                Some(b'n') => u32::from(b'\n'),
                Some(b'r') => u32::from(b'\r'),
                Some(b't') => u32::from(b'\t'),
                Some(b'u') => self.unicode_escape()?,
                _ => return self.fail("invalid escape"),
            };
            points.push(point);
        }
        Ok(points)
    }

    /// The code point of a `\uXXXX` escape after its `\u`. A high surrogate directly
    /// followed by a low surrogate escape joins it into one code point; any other
    /// surrogate stays alone.
    fn unicode_escape(&mut self) -> Result<u32, Failure> {
        let unit = self.hex_unit()?;
        if !(0xd800..0xdc00).contains(&unit) || !self.text[self.at..].starts_with(b"\\u") {
            return Ok(u32::from(unit));
        }
        let resume = self.at;
        self.at += 2;
        let low = self.hex_unit()?;
        if (0xdc00..0xe000).contains(&low) {
            return Ok(0x10000 + ((u32::from(unit) - 0xd800) << 10) + (u32::from(low) - 0xdc00));
        }
        self.at = resume;
        Ok(u32::from(unit))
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
fn last_value_per_key(members: Vec<(Vec<u32>, usize)>) -> Vec<(Vec<u32>, usize)> {
    if members.len() < 2 {
        return members;
    }
    let mut kept: Vec<(Vec<u32>, usize)> = Vec::with_capacity(members.len());
    let mut positions: std::collections::HashMap<Vec<u32>, usize> = Default::default();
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
