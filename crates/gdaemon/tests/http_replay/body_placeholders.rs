//! The one pair every replay leg sends and observes a case through.
//!
//! A case holds its base64url-JSON values (`b64_json.rs`) and its large texts (`large_body.rs`) as
//! placeholders. Every leg that puts a case on a wire, the self-replay and both differential legs
//! over either transport, expands them with [`expand_body_placeholders`] before it sends and
//! contracts its observed answer with [`contract_body_placeholders`], so no leg can skip one of
//! the transformations or apply them in another order. The soak, which sends a case as held and
//! observes no answer, excludes every case [`holds_body_placeholders`] finds. The ws and cli
//! legs send a case as held too, so the corpus loader refuses every ws or cli case holding one.

use std::collections::BTreeSet;

use serde_json::Value;

use super::b64_json::{self, PlaceholderError};
use super::large_body;

/// A case's request and the recording its stub answers with every placeholder expanded, and the
/// large-body sizes its observed answer is contracted with. Base64url-JSON placeholders expand
/// first, then large bodies. A leg that serves no recording passes `Value::Null`.
pub(crate) fn expand_body_placeholders(
    request: &Value,
    recording: Value,
) -> Result<(Value, Value, BTreeSet<usize>), PlaceholderError> {
    let (request, recording) = b64_json::expanded_exchange(request, recording)?;
    Ok(large_body::expanded_exchange(&request, recording))
}

/// Whether [`expand_body_placeholders`] would change `request` or `recording`, or refuse them. A
/// leg that sends a case as held, outside the pair, never runs such a case.
pub(super) fn holds_body_placeholders(request: &Value, recording: &Value) -> bool {
    match expand_body_placeholders(request, recording.clone()) {
        Ok((sent, served, _)) => sent != *request || served != *recording,
        Err(_) => true,
    }
}

/// An observed `response` with each generated text of `lengths` made its placeholder again, then
/// the base64url-JSON answers at `answers` contracted outermost: the reverse of
/// [`expand_body_placeholders`].
pub(crate) fn contract_body_placeholders(
    response: Value,
    lengths: &BTreeSet<usize>,
    answers: &[String],
) -> Value {
    b64_json::contracted_response(large_body::contract(response, lengths), answers)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::holds_body_placeholders;
    use super::large_body::placeholder;

    #[test]
    fn a_large_body_placeholder_held_by_the_recording_alone_is_found() {
        let request = json!({"method": "GET", "path": "/synthetic"});
        let recording = json!({"status": 200, "body": placeholder(64)});
        assert!(holds_body_placeholders(&request, &recording));
    }

    #[test]
    fn a_case_with_no_placeholder_is_not_held() {
        let request = json!({"method": "GET", "path": "/synthetic"});
        let recording = json!({"status": 200, "body": "synthetic answer"});
        assert!(!holds_body_placeholders(&request, &recording));
    }
}
