//! Hand ports of the config validator functions the carrier names, keyed by the
//! function's qualified name (validators.md lists every row and its file).
//!
//! A port takes what the Python function takes: a before function the raw input, an
//! after function the validated value (a model validator the model's dump). It
//! returns the value pydantic continues with, or the text of the `ValueError` the
//! function raises.

mod ai;
mod code_index;
mod features;
mod hooks;
mod misc;
mod urls;
mod validation_detection;

pub use urls::validate_endpoint_url;

use num_bigint::BigInt;

use super::interpret::as_f64;
use super::messages::LineError;
use super::schema::member;
use crate::json::Json;

/// One ported validator function.
pub(super) type Port = fn(&Json) -> Result<Json, String>;

/// An after model validator that reads `model_fields_set`: it takes the raw input and
/// the model's dump, and may re-raise another model's `ValidationError`.
pub(super) type FieldsSetPort = fn(&Json, &Json) -> Result<Json, Vec<LineError>>;

pub(super) enum Ported {
    Value(Port),
    FieldsSet(FieldsSetPort),
}

/// The port of the function named `name`, when it has landed.
pub(super) fn lookup(name: &str) -> Option<Ported> {
    if name == "gobby.config.feature_base.FeatureDefaultConfig.populate_and_validate_candidates" {
        return Some(Ported::FieldsSet(
            features::populate_and_validate_candidates,
        ));
    }
    urls::lookup(name)
        .or_else(|| ai::lookup(name))
        .or_else(|| code_index::lookup(name))
        .or_else(|| features::lookup(name))
        .or_else(|| hooks::lookup(name))
        .or_else(|| misc::lookup(name))
        .or_else(|| validation_detection::lookup(name))
        .map(Ported::Value)
}

static NULL: Json = Json::Null;

fn error<T>(message: impl Into<String>) -> Result<T, String> {
    Err(message.into())
}

/// A validated `str` field's text; empty for null.
fn str_field<'a>(object: &'a Json, name: &str) -> &'a str {
    text(field(object, name)).unwrap_or("")
}

/// A validated `float` (or `int`) field.
fn number(object: &Json, name: &str) -> f64 {
    as_f64(field(object, name)).unwrap_or(f64::NAN)
}

/// A validated `int` field; `None` for null.
fn integer(object: &Json, name: &str) -> Option<BigInt> {
    match field(object, name) {
        Json::Int(digits) => digits.parse().ok(),
        _ => None,
    }
}

/// A validated model's field; every field is present once the model validated.
fn field<'a>(object: &'a Json, name: &str) -> &'a Json {
    member(object, name).unwrap_or(&NULL)
}

/// A validated `str` field or value; `None` for null.
fn text(value: &Json) -> Option<&str> {
    match value {
        Json::Str(text) => Some(text),
        _ => None,
    }
}

/// `setattr` on a validated model's dump.
fn set(object: &mut Json, name: &str, value: Json) {
    if let Json::Object(entries) = object
        && let Some((_, slot)) = entries.iter_mut().find(|(key, _)| key == name)
    {
        *slot = value;
    }
}

/// A validated `str` field validator: `check` maps the text, `None` passes through.
fn map_text(value: &Json, check: impl Fn(&str) -> Result<String, String>) -> Result<Json, String> {
    match value {
        Json::Str(text) => check(text).map(Json::Str),
        other => Ok(other.clone()),
    }
}
