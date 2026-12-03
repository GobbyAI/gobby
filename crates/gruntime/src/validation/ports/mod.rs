//! Hand ports of the config validator functions the carrier names, keyed by the
//! function's qualified name (validators.md lists every row and its file).
//!
//! A port takes what the Python function takes: a before function the raw input, an
//! after function the validated value (a model validator the model's dump). It
//! returns the value pydantic continues with, or the text of the `ValueError` the
//! function raises.

mod ai;
mod urls;
mod validation_detection;

use super::schema::member;
use crate::json::Json;

/// One ported validator function.
pub(super) type Port = fn(&Json) -> Result<Json, String>;

/// The port of the function named `name`, when it has landed.
pub(super) fn lookup(name: &str) -> Option<Port> {
    urls::lookup(name)
        .or_else(|| ai::lookup(name))
        .or_else(|| validation_detection::lookup(name))
}

static NULL: Json = Json::Null;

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
