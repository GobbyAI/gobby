//! The JSON values the config ports compare and store, as Python's `json` module and
//! `==` see them. [`Json`] and its encoder are gcore's; this module adds the byte-level
//! entry points the ports call and Python's equality.

pub use gobby_core::json::Json;
use gobby_core::json::{PYTHON, python_float_repr};

/// Why a document is not JSON this port accepts.
#[derive(Debug, thiserror::Error)]
pub enum ParseError {
    #[error("JSON text is not UTF-8: {0}")]
    Utf8(#[from] std::str::Utf8Error),
    #[error("{0}")]
    Syntax(#[from] serde_json::Error),
}

/// `json.loads` of `bytes`, refusing `NaN`, the infinities and lone surrogates.
pub fn parse(bytes: &[u8]) -> Result<Json, ParseError> {
    Ok(Json::parse(std::str::from_utf8(bytes)?)?)
}

/// `json.dumps(value)` with its defaults.
pub fn dumps(value: &Json) -> String {
    gobby_core::json::dumps(value, PYTHON).expect("json.dumps defaults write non-finite floats")
}

/// Python's `repr` of a float.
pub fn float_repr(value: f64) -> String {
    python_float_repr(value)
}

/// Python's `==` between two decoded JSON values: `True == 1`, an integer equals a
/// float of exactly its value, and objects compare without regard to key order.
pub fn py_eq(left: &Json, right: &Json) -> bool {
    match (left, right) {
        (Json::Null, Json::Null) => true,
        (Json::Str(left), Json::Str(right)) => left == right,
        (Json::Array(left), Json::Array(right)) => {
            left.len() == right.len() && left.iter().zip(right).all(|(a, b)| py_eq(a, b))
        }
        (Json::Object(left), Json::Object(right)) => {
            left.len() == right.len()
                && left.iter().all(|(key, value)| {
                    right
                        .iter()
                        .find(|(other, _)| other == key)
                        .is_some_and(|(_, other)| py_eq(value, other))
                })
        }
        _ => match (Number::of(left), Number::of(right)) {
            (Some(left), Some(right)) => left.equals(&right),
            _ => false,
        },
    }
}

/// A Python number: `bool` is an `int` subclass.
enum Number<'a> {
    Int(&'a str),
    Float(f64),
}

impl<'a> Number<'a> {
    fn of(value: &'a Json) -> Option<Self> {
        match value {
            Json::Bool(true) => Some(Number::Int("1")),
            Json::Bool(false) => Some(Number::Int("0")),
            Json::Int(digits) => Some(Number::Int(digits)),
            Json::Float(number) => Some(Number::Float(*number)),
            _ => None,
        }
    }

    fn equals(&self, other: &Number<'_>) -> bool {
        match (self, other) {
            (Number::Int(left), Number::Int(right)) => left == right,
            (Number::Float(left), Number::Float(right)) => left == right,
            (Number::Int(digits), Number::Float(number))
            | (Number::Float(number), Number::Int(digits)) => {
                integral_digits(*number).is_some_and(|exact| exact == *digits)
            }
        }
    }
}

/// The decimal digits of an integral finite float, exactly; `-0.0` is `0`.
fn integral_digits(number: f64) -> Option<String> {
    if !number.is_finite() || number.fract() != 0.0 {
        return None;
    }
    let digits = format!("{number:.0}");
    Some(if digits == "-0" {
        "0".to_string()
    } else {
        digits
    })
}
