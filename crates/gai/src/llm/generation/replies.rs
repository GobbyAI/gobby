//! Parsing and validation of text generation replies.

use serde::de::IgnoredAny;
use serde_json::{Map, Value};

use super::{
    GenerationError, GenerationFailure, JsonExhaustionKind, JsonGenerationOutcome, JsonReplyKind,
    TextGenerationRequest,
};

/// `_PROMPT_ECHO_PREFIX_MIN_CHARS` (_text_generation_helpers.py:19).
const PROMPT_ECHO_PREFIX_MIN_CHARS: usize = 200;
/// `_OUTPUT_VALIDATION_ERROR_MAX_CHARS` (_text_generation_helpers.py:20).
const OUTPUT_VALIDATION_ERROR_MAX_CHARS: usize = 500;

fn invalid_json_object() -> GenerationError {
    GenerationError::Failed("structured generation returned an invalid JSON object".into())
}

pub(super) fn parse_json_object(text: &str) -> Result<Map<String, Value>, GenerationError> {
    serde_json::from_str(text).map_err(|_| invalid_json_object())
}

pub(super) fn parse_json_outcome(text: &str) -> Result<JsonGenerationOutcome, GenerationFailure> {
    let text = text.trim_start_matches([' ', '\t', '\n', '\r']);
    if text.starts_with('{') {
        return parse_json_object(text)
            .map(JsonGenerationOutcome::Object)
            .map_err(|error| GenerationFailure::classified(error, JsonExhaustionKind::Malformed));
    }

    // Validate without materializing the payload. The number's spelling distinguishes
    // integer and float replies even when the value exceeds machine integer range.
    if serde_json::from_str::<IgnoredAny>(text).is_err() {
        return Err(GenerationFailure::classified(
            invalid_json_object(),
            malformed_json_kind(text),
        ));
    }
    let kind = match text.as_bytes().first() {
        Some(b'[') => JsonReplyKind::Array,
        Some(b'"') => JsonReplyKind::String,
        Some(b't' | b'f') => JsonReplyKind::Boolean,
        Some(b'n') => JsonReplyKind::Null,
        Some(b'-' | b'0'..=b'9') if text.contains(['.', 'e', 'E']) => JsonReplyKind::Float,
        Some(b'-' | b'0'..=b'9') => JsonReplyKind::Integer,
        _ => {
            return Err(GenerationFailure::classified(
                invalid_json_object(),
                JsonExhaustionKind::Malformed,
            ));
        }
    };
    Ok(JsonGenerationOutcome::NonObject(kind))
}

fn malformed_json_kind(text: &str) -> JsonExhaustionKind {
    const NON_ACTIONABLE_MARKERS: &[&str] = &[
        "i'm ready to help",
        "i’m ready to help",
        "i'm ready to extract",
        "i’m ready to extract",
        "i understand",
        "not the actual content",
        "only technical instructions",
        "contains only instructions",
        "don't see any content",
        "content you'd like me to extract",
        "understand the entity types",
        "output format",
    ];
    // Inspect a bounded prefix without retaining it in the error. A broken JSON
    // array or string can contain conversational phrases as data.
    if text.starts_with(['[', '"']) {
        return JsonExhaustionKind::Malformed;
    }
    let preview: String = text
        .chars()
        .take(240)
        .flat_map(char::to_lowercase)
        .collect();
    if NON_ACTIONABLE_MARKERS
        .iter()
        .any(|marker| preview.contains(marker))
    {
        JsonExhaustionKind::NonActionable
    } else {
        JsonExhaustionKind::Malformed
    }
}

/// `_validate_text_generation_output` (_text_generation_helpers.py:95-130), without the
/// output-validator hook no route caller sets.
pub(super) fn validate_output(
    request: &TextGenerationRequest,
    text: &str,
) -> Result<(), GenerationError> {
    let normalized = normalize_text(text);
    if normalized.is_empty() {
        return Err(GenerationError::Failed(
            "text generation returned blank output".into(),
        ));
    }
    let composed = match request.system_prompt.as_deref().filter(|s| !s.is_empty()) {
        Some(system) => format!("{system}\n\n{}", request.prompt),
        None => request.prompt.clone(),
    };
    let mut targets = vec![request.prompt.as_str()];
    if composed != request.prompt {
        targets.push(composed.as_str());
    }
    for prompt in targets {
        let prompt = normalize_text(prompt);
        if prompt.is_empty() {
            continue;
        }
        if normalized == prompt {
            return Err(GenerationError::Failed(
                "text generation returned the prompt instead of generated text".into(),
            ));
        }
        if prompt.chars().count() >= PROMPT_ECHO_PREFIX_MIN_CHARS && normalized.starts_with(&prompt)
        {
            return Err(GenerationError::Failed(
                "text generation output started with the prompt instead of generated text".into(),
            ));
        }
    }
    Ok(())
}

/// `_validate_json_generation_output`'s failure, with the reason bounded as Python bounds it.
pub(super) fn schema_refusal(reason: &str) -> GenerationError {
    let mut reason = normalize_text(reason);
    if reason.is_empty() {
        reason = "output rejected by validator".into();
    }
    let reason: String = reason
        .chars()
        .take(OUTPUT_VALIDATION_ERROR_MAX_CHARS)
        .collect();
    GenerationError::Failed(format!(
        "JSON generation output failed schema validation: {reason}"
    ))
}

/// `" ".join(text.strip().split())`.
fn normalize_text(text: &str) -> String {
    text.split(gobby_runtime::pystr::isspace)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}
