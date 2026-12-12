//! The Python objects `json.loads` builds, and their rendering as Starlette's `JSONResponse`
//! renders them: `json.dumps(..., ensure_ascii=False, allow_nan=False,
//! separators=(",", ":"))`, then UTF-8.

use std::fmt::Write as _;

/// A Python object `json.loads` can build. Only the body limit bounds how deep one nests, so
/// it derives no `Clone`, `Debug` or `PartialEq`, which would recurse, and is dropped without
/// recursion.
pub enum PyValue {
    None,
    Bool(bool),
    /// An `int`, in canonical decimal.
    Int(String),
    Float(f64),
    Str(PyStr),
    List(Vec<PyValue>),
    /// A `dict` in insertion order with unique keys.
    Dict(Vec<(PyStr, PyValue)>),
}

/// A Python `str`. A lone surrogate, which Rust text cannot hold, is U+FFFD in `text`, and
/// `surrogates` keeps the exact code points so that such strings stay distinct.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PyStr {
    text: String,
    surrogates: Option<Vec<u32>>,
}

/// A value Python fails to render: a non-finite float (`allow_nan=False`), a lone surrogate
/// (the UTF-8 encode) or nesting past the recursion limit.
#[derive(Debug)]
pub(super) struct Unrenderable;

/// Python's `UnicodeEncodeError`: a string encoded as UTF-8 held a lone surrogate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnicodeEncodeError;

impl std::fmt::Display for UnicodeEncodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a string with a lone surrogate has no UTF-8 encoding")
    }
}

impl std::error::Error for UnicodeEncodeError {}

impl PyStr {
    /// The string of `code_points`, which may hold lone surrogates.
    pub(super) fn from_code_points(code_points: Vec<u32>) -> Self {
        let mut text = String::with_capacity(code_points.len());
        let mut lone = false;
        for &code in &code_points {
            match char::from_u32(code) {
                Some(c) => text.push(c),
                None => {
                    lone = true;
                    text.push(char::REPLACEMENT_CHARACTER);
                }
            }
        }
        Self {
            text,
            surrogates: lone.then_some(code_points),
        }
    }

    /// A string with no lone surrogate.
    pub(crate) fn from_text(text: String) -> Self {
        Self {
            text,
            surrogates: None,
        }
    }

    /// The text, when the string holds no lone surrogate.
    pub fn as_str(&self) -> Option<&str> {
        self.surrogates.is_none().then_some(self.text.as_str())
    }

    /// Python's `str.encode("utf-8")`.
    ///
    /// # Errors
    ///
    /// The string holds a lone surrogate.
    pub fn encode(&self) -> Result<&str, UnicodeEncodeError> {
        self.as_str().ok_or(UnicodeEncodeError)
    }

    /// The text with any lone surrogate as U+FFFD.
    pub fn lossy(&self) -> &str {
        &self.text
    }
}

impl Drop for PyValue {
    /// Every nested container moves to one list and is dropped from there, so the deepest
    /// value costs no call stack.
    fn drop(&mut self) {
        let mut pending = Vec::new();
        self.take_containers(&mut pending);
        while let Some(mut container) = pending.pop() {
            container.take_containers(&mut pending);
        }
    }
}

impl PyValue {
    /// Move the containers directly inside this one to `pending` and drop its other members.
    fn take_containers(&mut self, pending: &mut Vec<Self>) {
        let is_container = |value: &Self| matches!(value, Self::List(_) | Self::Dict(_));
        match self {
            Self::List(items) => pending.extend(items.drain(..).filter(is_container)),
            Self::Dict(entries) => {
                let values = entries.drain(..).map(|(_, value)| value);
                pending.extend(values.filter(is_container));
            }
            _ => {}
        }
    }

    /// The value as JSON text, as Starlette's `JSONResponse` renders it, when it nests at
    /// most `levels` containers deep. The render recurses once per level.
    ///
    /// # Errors
    ///
    /// [`Unrenderable`] where Python's render raises.
    pub(super) fn render(&self, out: &mut String, levels: usize) -> Result<(), Unrenderable> {
        match self {
            Self::None => out.push_str("null"),
            Self::Bool(true) => out.push_str("true"),
            Self::Bool(false) => out.push_str("false"),
            Self::Int(text) => out.push_str(text),
            Self::Float(value) => out.push_str(&py_float_repr(*value).ok_or(Unrenderable)?),
            Self::Str(text) => render_str(text.as_str().ok_or(Unrenderable)?, out),
            Self::List(items) => {
                let levels = levels.checked_sub(1).ok_or(Unrenderable)?;
                out.push('[');
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    item.render(out, levels)?;
                }
                out.push(']');
            }
            Self::Dict(entries) => {
                let levels = levels.checked_sub(1).ok_or(Unrenderable)?;
                out.push('{');
                for (index, (key, value)) in entries.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    render_str(key.as_str().ok_or(Unrenderable)?, out);
                    out.push(':');
                    value.render(out, levels)?;
                }
                out.push('}');
            }
        }
        Ok(())
    }
}

/// `json.dumps` of a `str` with `ensure_ascii=False`: quote, backslash and the control
/// characters below U+0020 are escaped, the short forms where JSON has one, and every
/// other character is written as is.
pub fn render_str(text: &str, out: &mut String) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if u32::from(c) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Python's `repr` of a finite float: the shortest digits that round-trip, written in
/// positional form when the decimal point falls in `(-4, 16]` and in exponent form with a
/// signed exponent of at least two digits otherwise. `None` for a non-finite value.
pub fn py_float_repr(value: f64) -> Option<String> {
    if !value.is_finite() {
        return None;
    }
    // Rust's `{:e}` prints the same shortest round-trip digits Python's repr chooses.
    let scientific = format!("{value:e}");
    let (negative, unsigned) = match scientific.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, scientific.as_str()),
    };
    let (mantissa, exponent) = unsigned.split_once('e')?;
    let exponent: i32 = exponent.parse().ok()?;
    let digits: String = mantissa.chars().filter(|&c| c != '.').collect();
    let point = exponent + 1;
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    if point > -4 && point <= 16 {
        if point <= 0 {
            out.push_str("0.");
            out.push_str(&"0".repeat(point.unsigned_abs() as usize));
            out.push_str(&digits);
        } else {
            let point = point as usize;
            if point >= digits.len() {
                out.push_str(&digits);
                out.push_str(&"0".repeat(point - digits.len()));
                out.push_str(".0");
            } else {
                out.push_str(&digits[..point]);
                out.push('.');
                out.push_str(&digits[point..]);
            }
        }
    } else {
        out.push_str(&digits[..1]);
        if digits.len() > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        let sign = if exponent < 0 { '-' } else { '+' };
        let _ = write!(out, "e{sign}{:02}", exponent.unsigned_abs());
    }
    Some(out)
}
