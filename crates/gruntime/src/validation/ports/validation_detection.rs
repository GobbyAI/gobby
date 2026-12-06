//! `ValidationCommandWrapper` (`gobby.config.validation_detection`) and
//! `ValidationCommandMatcher` (`gobby.config.validation_matchers`) validators.

use super::{Port, field, map_text};
use crate::json::Json;
use crate::pystr::strip;

pub(super) fn lookup(name: &str) -> Option<Port> {
    let port: Port = match name {
        "gobby.config.validation_detection.ValidationCommandWrapper.validate_id" => wrapper_id,
        "gobby.config.validation_detection.ValidationCommandWrapper.validate_label" => {
            wrapper_label
        }
        "gobby.config.validation_matchers.ValidationCommandMatcher.validate_id" => matcher_id,
        "gobby.config.validation_matchers.ValidationCommandMatcher.validate_label" => matcher_label,
        "gobby.config.validation_matchers.ValidationCommandMatcher.validate_bounded_inputs" => {
            bounded_inputs
        }
        _ => return None,
    };
    Some(port)
}

/// The stripped text, or `message` when nothing is left.
fn required(value: &Json, message: &str) -> Result<Json, String> {
    map_text(value, |text| match strip(text) {
        "" => Err(message.to_string()),
        stripped => Ok(stripped.to_string()),
    })
}

fn wrapper_id(value: &Json) -> Result<Json, String> {
    required(value, "wrapper id is required")
}

fn wrapper_label(value: &Json) -> Result<Json, String> {
    required(value, "wrapper label is required")
}

fn matcher_id(value: &Json) -> Result<Json, String> {
    required(value, "matcher id is required")
}

fn matcher_label(value: &Json) -> Result<Json, String> {
    required(value, "matcher label is required")
}

/// Bounded inputs are only meaningful against the languages they bound.
fn bounded_inputs(matcher: &Json) -> Result<Json, String> {
    let bounded = matches!(field(matcher, "bounded_inputs"), Json::Bool(true));
    let no_languages =
        matches!(field(matcher, "languages"), Json::Array(languages) if languages.is_empty());
    if bounded && no_languages {
        return Err("bounded_inputs requires languages".to_string());
    }
    Ok(matcher.clone())
}
