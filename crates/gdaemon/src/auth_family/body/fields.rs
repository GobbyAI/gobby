//! pydantic's lax Python-mode validation of the field types the auth request models use,
//! with pydantic's error types, messages, inputs and contexts.

use uuid::Uuid;

use super::value::{PyStr, PyValue, render_str};

/// One pydantic error: its type, location under `body`, message, input and context.
#[derive(Clone, Debug)]
pub struct Issue {
    kind: &'static str,
    field: Option<&'static str>,
    msg: String,
    input: PyValue,
    ctx: Option<Context>,
}

#[derive(Clone, Debug)]
enum Context {
    Error(String),
    MinLength(usize),
}

impl Issue {
    fn new(kind: &'static str, msg: impl Into<String>, input: &PyValue) -> Self {
        Self {
            kind,
            field: None,
            msg: msg.into(),
            input: input.clone(),
            ctx: None,
        }
    }

    /// pydantic's `missing` error for the whole body.
    pub(super) fn missing_body() -> Self {
        Self::new("missing", "Field required", &PyValue::None)
    }

    /// pydantic's error for a body that is not a mapping, under `from_attributes`.
    pub(super) fn not_a_mapping(input: PyValue) -> Self {
        Self::new(
            "model_attributes_type",
            "Input should be a valid dictionary or object to extract fields from",
            &input,
        )
    }

    fn at(mut self, field: &'static str) -> Self {
        self.field = Some(field);
        self
    }

    /// The error as FastAPI's `jsonable_encoder` and `json.dumps` write it.
    pub(super) fn render(&self, out: &mut String) -> Result<(), super::value::Unrenderable> {
        out.push_str("{\"type\":");
        render_str(self.kind, out);
        out.push_str(",\"loc\":[\"body\"");
        if let Some(field) = self.field {
            out.push(',');
            render_str(field, out);
        }
        out.push_str("],\"msg\":");
        render_str(&self.msg, out);
        out.push_str(",\"input\":");
        self.input.render(out)?;
        match &self.ctx {
            Some(Context::Error(error)) => {
                out.push_str(",\"ctx\":{\"error\":");
                render_str(error, out);
                out.push('}');
            }
            Some(Context::MinLength(min)) => {
                out.push_str(&format!(",\"ctx\":{{\"min_length\":{min}}}"));
            }
            None => {}
        }
        out.push('}');
        Ok(())
    }
}

/// A body mapping being validated field by field, in the model's field order. Each
/// accessor records its error and answers `None`.
pub struct Fields<'a> {
    whole: &'a PyValue,
    entries: &'a [(PyStr, PyValue)],
    pub(super) issues: Vec<Issue>,
}

impl<'a> Fields<'a> {
    pub(super) fn new(whole: &'a PyValue, entries: &'a [(PyStr, PyValue)]) -> Self {
        Self {
            whole,
            entries,
            issues: Vec::new(),
        }
    }

    fn get(&self, name: &str) -> Option<&'a PyValue> {
        self.entries
            .iter()
            .find(|(key, _)| key.as_str() == Some(name))
            .map(|(_, value)| value)
    }

    fn fail(&mut self, issue: Issue, field: &'static str) {
        self.issues.push(issue.at(field));
    }

    /// The required value of `name`, or a `missing` error carrying the whole mapping.
    fn required(&mut self, name: &'static str) -> Option<&'a PyValue> {
        let value = self.get(name);
        if value.is_none() {
            let issue = Issue::new("missing", "Field required", self.whole);
            self.fail(issue, name);
        }
        value
    }

    fn text(&mut self, value: &PyValue, name: &'static str, min_length: usize) -> Option<String> {
        let PyValue::Str(text) = value else {
            self.fail(
                Issue::new("string_type", "Input should be a valid string", value),
                name,
            );
            return None;
        };
        if text.char_len() < min_length {
            let mut issue = Issue::new(
                "string_too_short",
                format!("String should have at least {min_length} character"),
                value,
            );
            issue.ctx = Some(Context::MinLength(min_length));
            self.fail(issue, name);
            return None;
        }
        let Some(text) = text.as_str() else {
            // pydantic-core cannot read a lone surrogate as text; the error's input, the
            // same string, then fails Python's render, so the answer is the server error.
            self.fail(
                Issue::new(
                    "string_unicode",
                    "Input should be a valid string, unable to parse raw data as a unicode string",
                    value,
                ),
                name,
            );
            return None;
        };
        Some(text.to_owned())
    }

    /// A required `str` field with `min_length` (0 for none).
    pub fn string(&mut self, name: &'static str, min_length: usize) -> Option<String> {
        let value = self.required(name)?;
        self.text(value, name, min_length)
    }

    /// A `str | None` field defaulting to `None`. The outer `None` is an error.
    pub fn optional_string(&mut self, name: &'static str) -> Option<Option<String>> {
        match self.get(name) {
            None | Some(PyValue::None) => Some(None),
            Some(value) => self.text(value, name, 0).map(Some),
        }
    }

    /// A `bool` field defaulting to `default`, read as pydantic's lax mode reads it.
    pub fn boolean(&mut self, name: &'static str, default: bool) -> Option<bool> {
        let Some(value) = self.get(name) else {
            return Some(default);
        };
        let parsing = || {
            Issue::new(
                "bool_parsing",
                "Input should be a valid boolean, unable to interpret input",
                value,
            )
        };
        let read = match value {
            PyValue::Bool(flag) => Ok(*flag),
            // An int pydantic reads as a machine integer is 0, 1 or unparseable; a larger
            // one is not a boolean input at all.
            PyValue::Int(text) => match text.parse::<i64>() {
                Ok(0) => Ok(false),
                Ok(1) => Ok(true),
                Ok(_) => Err(parsing()),
                Err(_) => Err(bool_type(value)),
            },
            // A float with no fraction that fits a machine integer is read as that integer.
            PyValue::Float(number)
                if number.fract() == 0.0 && (-I64_SPAN..I64_SPAN).contains(number) =>
            {
                if *number == 0.0 {
                    Ok(false)
                } else if *number == 1.0 {
                    Ok(true)
                } else {
                    Err(parsing())
                }
            }
            PyValue::Str(text) => match text.lossy().to_lowercase().as_str() {
                "0" | "off" | "f" | "false" | "n" | "no" => Ok(false),
                "1" | "on" | "t" | "true" | "y" | "yes" => Ok(true),
                _ => Err(parsing()),
            },
            _ => Err(bool_type(value)),
        };
        read.map_err(|issue| self.fail(issue, name)).ok()
    }

    /// A required `uuid.UUID` field, parsed as pydantic-core parses a `str`.
    pub fn uuid(&mut self, name: &'static str) -> Option<Uuid> {
        let value = self.required(name)?;
        let PyValue::Str(text) = value else {
            self.fail(
                Issue::new(
                    "uuid_type",
                    "UUID input should be a string, bytes or UUID object",
                    value,
                ),
                name,
            );
            return None;
        };
        match parse_uuid(text.lossy()) {
            Ok(parsed) => Some(parsed),
            Err(error) => {
                let mut issue = Issue::new(
                    "uuid_parsing",
                    format!("Input should be a valid UUID, {error}"),
                    value,
                );
                issue.ctx = Some(Context::Error(error));
                self.fail(issue, name);
                None
            }
        }
    }
}

/// 2^63: the floats in `[-2^63, 2^63)` are the ones that fit an `i64`.
const I64_SPAN: f64 = 9_223_372_036_854_775_808.0;

fn bool_type(value: &PyValue) -> Issue {
    Issue::new("bool_type", "Input should be a valid boolean", value)
}

/// The `uuid` crate's parse as the release pydantic-core links reads a string: the
/// simple, hyphenated, braced and URN forms, and on failure that release's error text,
/// whose character positions count from 1.
fn parse_uuid(text: &str) -> Result<Uuid, String> {
    let bytes = text.as_bytes();
    let hyphenated = match bytes {
        _ if bytes.len() == 32 => Some(text),
        _ if bytes.len() == 36 => Some(text),
        [b'{', .., b'}'] if bytes.len() == 38 => Some(&text[1..37]),
        _ if bytes.len() == 45 && text.starts_with("urn:uuid:") => Some(&text[9..]),
        _ => None,
    };
    if let Some(candidate) = hyphenated
        && let Some(parsed) = strict_form(candidate)
    {
        return Ok(parsed);
    }
    Err(uuid_error(text))
}

/// 32 hex digits, or 36 characters with hyphens at 8, 13, 18 and 23 and hex elsewhere.
fn strict_form(candidate: &str) -> Option<Uuid> {
    let bytes = candidate.as_bytes();
    let hex_at = |index: usize| bytes[index].is_ascii_hexdigit();
    let valid = match bytes.len() {
        32 => (0..32).all(hex_at),
        36 => (0..36).all(|index| {
            if matches!(index, 8 | 13 | 18 | 23) {
                bytes[index] == b'-'
            } else {
                hex_at(index)
            }
        }),
        _ => false,
    };
    valid.then(|| Uuid::parse_str(candidate).ok()).flatten()
}

/// The error the `uuid` release pydantic-core links reports for `text` it did not parse.
fn uuid_error(text: &str) -> String {
    let (body, offset, simple) = if text.len() >= 2 && text.starts_with('{') && text.ends_with('}')
    {
        (&text[1..text.len() - 1], 1, false)
    } else if let Some(rest) = text.strip_prefix("urn:uuid:") {
        (rest, "urn:uuid:".len(), false)
    } else {
        (text, 0, true)
    };
    let mut hyphens = 0usize;
    let mut group_bounds = [0usize; 4];
    for (index, character) in body.char_indices() {
        if character == '-' {
            if hyphens < 4 {
                group_bounds[hyphens] = index;
            }
            hyphens += 1;
        } else if !character.is_ascii_hexdigit() {
            return format!(
                "invalid character: expected an optional prefix of `urn:uuid:` followed by \
                 [0-9a-fA-F-], found `{character}` at {}",
                index + offset + 1
            );
        }
    }
    if hyphens == 0 && simple {
        return format!(
            "invalid length: expected length 32 for simple format, found {}",
            text.len()
        );
    }
    if hyphens != 4 {
        return format!("invalid group count: expected 5, found {}", hyphens + 1);
    }
    const BLOCK_STARTS: [usize; 5] = [0, 9, 14, 19, 24];
    const EXPECTED: [usize; 5] = [8, 4, 4, 4, 12];
    for group in 0..4 {
        if group_bounds[group] != BLOCK_STARTS[group + 1] - 1 {
            return format!(
                "invalid group length in group {group}: expected {}, found {}",
                EXPECTED[group],
                group_bounds[group].wrapping_sub(BLOCK_STARTS[group])
            );
        }
    }
    format!(
        "invalid group length in group 4: expected 12, found {}",
        text.len().wrapping_sub(BLOCK_STARTS[4])
    )
}
