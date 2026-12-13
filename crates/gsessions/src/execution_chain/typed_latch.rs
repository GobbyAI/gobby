use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::literal_shell_calls::py_word;

#[derive(Deserialize, Serialize)]
pub(super) struct TypedLatch {
    pub(super) session_id: Option<String>,
    pub(super) outer_call_ids: Vec<String>,
}

pub(super) fn failed_typed_write(output: &Value, session: Option<&str>) -> bool {
    let Some(session) = session else { return false };
    let texts: Vec<_> = match output {
        Value::String(text) => vec![text.as_str()],
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block.get("text")?.as_str())
            .collect(),
        _ => return false,
    };
    if !texts
        .first()
        .is_some_and(|text| text.starts_with("Script failed"))
    {
        return false;
    }
    let needle = format!("Unknown process id {session}");
    let output = texts.join("\n");
    let previous = session.chars().next_back().is_some_and(py_word);
    output.match_indices(&needle).any(|(start, _)| {
        let next = output[start + needle.len()..]
            .chars()
            .next()
            .is_some_and(py_word);
        previous != next
    })
}

#[cfg(test)]
mod tests {
    use super::failed_typed_write;
    use serde_json::json;

    #[test]
    fn unknown_process_requires_matching_session_boundary() {
        assert!(failed_typed_write(
            &json!("Script failed\nUnknown process id ٣\n"),
            Some("٣")
        ));
        assert!(!failed_typed_write(
            &json!("Script failed\nUnknown process id ٣λ"),
            Some("٣")
        ));
        assert!(!failed_typed_write(
            &json!("Script completed\nUnknown process id ٣\n"),
            Some("٣")
        ));
    }
}
