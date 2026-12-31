//! pydantic-core 2.41.5's strict-JSON error messages, and `_validation_detail`'s join.

use std::fmt;

use crate::json::Json;
use crate::pystr;

/// One location segment: a field or dict key, a list index, or a union choice label.
#[derive(Debug, Clone)]
pub(crate) enum Loc {
    Key(String),
    Index(usize),
}

impl fmt::Display for Loc {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Loc::Key(key) => formatter.write_str(key),
            Loc::Index(index) => write!(formatter, "{index}"),
        }
    }
}

/// The error types the carrier's node kinds raise under strict JSON validation.
#[derive(Debug, Clone)]
pub(crate) enum ErrorKind {
    BoolType,
    IntType,
    FloatType,
    StringType,
    ListType,
    /// `dict_type`, `model_type` and `dataclass_type` share one message.
    ObjectType,
    Missing,
    ExtraForbidden,
    GreaterThanEqual(String),
    GreaterThan(String),
    LessThanEqual(String),
    StringTooShort(usize),
    PatternMismatch(String),
    /// `enum` and `literal_error`: the expected values, rendered.
    Expected(String),
    /// `value_error`: a validator function raised `ValueError` with this text.
    Value(String),
    /// A validator function this port does not run yet.
    Unported(String),
}

impl fmt::Display for ErrorKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ErrorKind::BoolType => formatter.write_str("Input should be a valid boolean"),
            ErrorKind::IntType => formatter.write_str("Input should be a valid integer"),
            ErrorKind::FloatType => formatter.write_str("Input should be a valid number"),
            ErrorKind::StringType => formatter.write_str("Input should be a valid string"),
            ErrorKind::ListType => formatter.write_str("Input should be a valid array"),
            ErrorKind::ObjectType => formatter.write_str("Input should be an object"),
            ErrorKind::Missing => formatter.write_str("Field required"),
            ErrorKind::ExtraForbidden => formatter.write_str("Extra inputs are not permitted"),
            ErrorKind::GreaterThanEqual(bound) => {
                write!(
                    formatter,
                    "Input should be greater than or equal to {bound}"
                )
            }
            ErrorKind::GreaterThan(bound) => {
                write!(formatter, "Input should be greater than {bound}")
            }
            ErrorKind::LessThanEqual(bound) => {
                write!(formatter, "Input should be less than or equal to {bound}")
            }
            ErrorKind::StringTooShort(length) => {
                let plural = if *length == 1 { "" } else { "s" };
                write!(
                    formatter,
                    "String should have at least {length} character{plural}"
                )
            }
            ErrorKind::PatternMismatch(pattern) => {
                write!(formatter, "String should match pattern '{pattern}'")
            }
            ErrorKind::Expected(expected) => write!(formatter, "Input should be {expected}"),
            ErrorKind::Value(message) => write!(formatter, "Value error, {message}"),
            ErrorKind::Unported(function) => {
                write!(formatter, "validator function {function} is not ported")
            }
        }
    }
}

/// One pydantic line error.
#[derive(Debug, Clone)]
pub(crate) struct LineError {
    pub(crate) loc: Vec<Loc>,
    pub(crate) kind: ErrorKind,
}

impl LineError {
    pub(crate) fn new(kind: ErrorKind) -> Self {
        LineError {
            loc: Vec::new(),
            kind,
        }
    }

    /// The same error one level further out.
    pub(crate) fn within(mut self, outer: Loc) -> Self {
        self.loc.insert(0, outer);
        self
    }
}

/// `ConfigMutations._validation_detail`: each error as `loc: msg` (or the bare
/// message at the root), joined by `"; "`.
pub(crate) fn detail(errors: &[LineError]) -> String {
    errors
        .iter()
        .map(|error| match location(error) {
            Some(path) => format!("{path}: {}", error.kind),
            None => error.kind.to_string(),
        })
        .collect::<Vec<_>>()
        .join("; ")
}

pub(crate) fn preview_detail(model: &str, errors: &[LineError]) -> String {
    use std::fmt::Write as _;

    let plural = if errors.len() == 1 { "" } else { "s" };
    let mut detail = format!("{} validation error{plural} for {model}", errors.len());
    for error in errors {
        if let Some(path) = location(error) {
            let _ = write!(detail, "\n{path}");
        }
        let _ = write!(detail, "\n  {}", error.kind);
    }
    detail
}

/// Each error apart: its dotted location, empty for a root error, and its message.
pub(crate) fn located(errors: &[LineError]) -> Vec<(String, String)> {
    errors
        .iter()
        .map(|error| (location(error).unwrap_or_default(), error.kind.to_string()))
        .collect()
}

/// The dotted location, or `None` for a root error. A non-root location can still print
/// empty, as a `""` dict key.
fn location(error: &LineError) -> Option<String> {
    (!error.loc.is_empty()).then(|| {
        let path: Vec<String> = error.loc.iter().map(Loc::to_string).collect();
        path.join(".")
    })
}

/// pydantic-core's expected list: each value's repr, `", "` between them and `" or "`
/// before the last.
pub(crate) fn expected(values: &[Json]) -> String {
    let rendered: Vec<String> = values.iter().map(value_repr).collect();
    match rendered.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} or {last}", rest.join(", ")),
        Some((last, _)) => last.clone(),
        None => String::new(),
    }
}

/// A bound as pydantic-core renders it: integer digits, or Rust's `f64` display.
pub(crate) fn bound(value: &Json) -> String {
    match value {
        Json::Float(number) => format!("{number}"),
        other => value_repr(other),
    }
}

/// Python's `repr` of a JSON value.
pub(crate) fn value_repr(value: &Json) -> String {
    match value {
        Json::Null => "None".to_string(),
        Json::Bool(true) => "True".to_string(),
        Json::Bool(false) => "False".to_string(),
        Json::Int(digits) => digits.clone(),
        Json::Float(number) => crate::json::float_repr(*number),
        Json::Str(text) => pystr::repr(text),
        Json::Array(items) => {
            let items: Vec<String> = items.iter().map(value_repr).collect();
            format!("[{}]", items.join(", "))
        }
        Json::Object(entries) => {
            let entries: Vec<String> = entries
                .iter()
                .map(|(key, value)| format!("{}: {}", pystr::repr(key), value_repr(value)))
                .collect();
            format!("{{{}}}", entries.join(", "))
        }
    }
}
