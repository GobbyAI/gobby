use std::sync::LazyLock;

use gobby_core::admission::py_strip;
use regex::Regex;
use serde_json::{Map, Value};

use super::shell_call_evidence::session_id;

static DIRECT_DONE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\AChunk ID: [^\r\n]+\r?\nWall time: [^\r\n]+\r?\n",
        r"Process exited with code (?P<exit_code>-?\d+)\r?\n",
        r"(?:Original token count: [0-9]+\r?\n)?(?:Output|Final output):\r?\n",
    ))
    .expect("valid native completion header")
});
static DIRECT_RUNNING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\AChunk ID: [^\r\n]+\r?\nWall time: [^\r\n]+\r?\n",
        r"Process running with session ID (?P<session_id>\d+)\r?\n",
    ))
    .expect("valid native running header")
});
static CELL_TERMINAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\AScript (?P<status>completed|failed)\r?\nWall time \d+(?:\.\d+)? seconds\r?\nOutput:\r?\n\z")
        .expect("valid cell terminal header")
});
static YIELDED_CELL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\AScript running with cell ID ([A-Za-z0-9._:-]+)[\s\x1c-\x1f]*\z")
        .expect("valid yielded cell header")
});

const WRAPPER_KEYS: [&str; 3] = ["content", "contentItems", "output"];
const EXIT_KEYS: [&str; 3] = ["exit_code", "exitCode", "returncode"];
const BOOLEAN_KEYS: [&str; 3] = ["success", "isError", "is_error"];

pub(super) fn output_texts(value: &Value) -> Vec<&str> {
    if let Some(text) = value.as_str() {
        return vec![text];
    }
    if let Some(items) = value.as_array() {
        return items
            .iter()
            .flat_map(|item| {
                item.get("text")
                    .and_then(Value::as_str)
                    .map_or_else(|| output_texts(item), |text| vec![text])
            })
            .collect();
    }
    WRAPPER_KEYS
        .into_iter()
        .filter_map(|key| value.get(key))
        .flat_map(output_texts)
        .collect()
}

pub(super) fn direct_terminal(value: &Value) -> Option<Map<String, Value>> {
    let mut matches = output_texts(value)
        .into_iter()
        .filter_map(|text| Some((text, DIRECT_DONE.captures(text)?)));
    let (text, capture) = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    let code = crate::transcripts::parser::parse_decimal(capture.name("exit_code")?.as_str())?;
    Some(Map::from_iter([
        ("exit_code".into(), code.into()),
        ("output".into(), text[capture.get(0)?.end()..].into()),
    ]))
}

pub(super) fn direct_running(value: &Value) -> Option<String> {
    let mut matches = output_texts(value)
        .into_iter()
        .filter_map(|text| DIRECT_RUNNING.captures(text)?.name("session_id"));
    let matched = matches.next()?;
    matches.next().is_none().then(|| matched.as_str().into())
}

pub(super) fn yielded_cell(value: &Value) -> Option<String> {
    let texts = output_texts(value);
    let header = py_strip(texts.first()?);
    let first = header
        .split([
            '\n', '\r', '\x0b', '\x0c', '\x1c', '\x1d', '\x1e', '\u{85}', '\u{2028}', '\u{2029}',
        ])
        .next()?;
    Some(YIELDED_CELL.captures(first)?.get(1)?.as_str().into())
}

pub(super) fn cell_terminal(value: &Value) -> Option<(bool, Vec<&str>)> {
    let texts: Vec<_> = value
        .as_array()?
        .iter()
        .map(|item| item.get("text")?.as_str())
        .collect::<Option<_>>()?;
    let captures = CELL_TERMINAL.captures(texts.first()?)?;
    let successful = captures.name("status")?.as_str() == "completed";
    Some((successful, texts))
}

pub(super) fn decoded_results(value: &Value, serialized: bool) -> Vec<Map<String, Value>> {
    if let Some((successful, texts)) = cell_terminal(value) {
        if serialized {
            let results = texts[1..]
                .iter()
                .filter_map(|text| serde_json::from_str::<Map<String, Value>>(text).ok())
                .filter(|result| {
                    result_session_id(result).is_some() || definitive_exit_code(result).is_some()
                })
                .collect::<Vec<_>>();
            return if results.len() == 1 {
                results
            } else {
                Vec::new()
            };
        }
        return vec![Map::from_iter([
            (
                "success".into(),
                if successful {
                    Value::Null
                } else {
                    false.into()
                },
            ),
            ("output".into(), texts[1..].concat().into()),
            (
                "outcome_provenance".into(),
                "codex.functions_exec.wrapper".into(),
            ),
        ])];
    }
    let decoded;
    let value = if let Some(raw) = value.as_str() {
        let Ok(value) = serde_json::from_str::<Value>(raw) else {
            return Vec::new();
        };
        decoded = value;
        &decoded
    } else {
        value
    };
    if let Some(items) = value.as_array() {
        return items
            .iter()
            .flat_map(|item| {
                let content = item
                    .get("text")
                    .filter(|value| value.is_string())
                    .unwrap_or(item);
                decoded_results(content, false)
            })
            .collect();
    }
    result_objects(value, |nested| decoded_results(nested, false))
}

pub(super) fn structured_results(value: &Value) -> Vec<Map<String, Value>> {
    if let Some(items) = value.as_array() {
        return items.iter().flat_map(structured_results).collect();
    }
    result_objects(value, structured_results)
}

fn result_objects(
    value: &Value,
    visit: impl Fn(&Value) -> Vec<Map<String, Value>>,
) -> Vec<Map<String, Value>> {
    let Some(result) = value.as_object() else {
        return Vec::new();
    };
    if EXIT_KEYS
        .into_iter()
        .any(|key| result.get(key).and_then(Value::as_i64).is_some())
        || BOOLEAN_KEYS
            .into_iter()
            .any(|key| result.get(key).and_then(Value::as_bool).is_some())
        || result_session_id(result).is_some()
    {
        return vec![result.clone()];
    }
    WRAPPER_KEYS
        .into_iter()
        .filter_map(|key| result.get(key))
        .map(visit)
        .find(|nested| !nested.is_empty())
        .unwrap_or_default()
}

pub(super) fn result_session_id(result: &Map<String, Value>) -> Option<String> {
    session_id(
        result
            .get("session_id")
            .or_else(|| result.get("sessionId"))?,
    )
}

pub fn definitive_exit_code(result: &Map<String, Value>) -> Option<i64> {
    same_field(result, &EXIT_KEYS, Value::as_i64)
}

pub(super) fn terminal_result(result: &Map<String, Value>) -> bool {
    if definitive_exit_code(result).is_some() {
        return true;
    }
    let mut flags = BOOLEAN_KEYS
        .into_iter()
        .filter_map(|key| result.get(key))
        .peekable();
    flags.peek().is_some() && flags.all(Value::is_boolean)
        || result.get("outcome_provenance").and_then(Value::as_str)
            == Some("codex.functions_exec.wrapper")
}

pub(crate) fn explicit_result_command(result: &Map<String, Value>) -> Option<&str> {
    same_field(result, &["cmd", "command"], |value| {
        value.as_str().filter(|command| !command.is_empty())
    })
}

fn same_field<'a, T: PartialEq>(
    result: &'a Map<String, Value>,
    keys: &[&str],
    normalize: impl Fn(&'a Value) -> Option<T>,
) -> Option<T> {
    let mut values = keys.iter().filter_map(|key| result.get(*key));
    let first = normalize(values.next()?)?;
    values
        .all(|value| normalize(value).as_ref() == Some(&first))
        .then_some(first)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn native_completion_requires_anchored_header() {
        let header = "Chunk ID: λ\r\nWall time: 1.0 seconds\r\nProcess exited with code -٣\r\nFinal output:\r\n";
        assert_eq!(
            direct_terminal(&json!(format!("{header}output")))
                .map(|result| result["exit_code"].clone()),
            Some(json!(-3))
        );
        assert!(direct_terminal(&json!(format!("stdout\n{header}"))).is_none());
    }

    #[test]
    fn native_running_requires_anchored_header() {
        let header = "Chunk ID: λ\nWall time: 1.0 seconds\nProcess running with session ID ٣\n";
        assert_eq!(direct_running(&json!(header)).as_deref(), Some("٣"));
        assert!(direct_running(&json!(format!("stdout\n{header}"))).is_none());
    }

    #[test]
    fn cell_terminal_requires_full_match() {
        let header = "Script completed\r\nWall time ٢.٣ seconds\r\nOutput:\r\n";
        assert!(cell_terminal(&json!([{"text": header}])).is_some());
        assert!(cell_terminal(&json!([{"text": format!("{header}\n")}])).is_none());
    }

    #[test]
    fn yielded_cell_requires_the_first_nonblank_line() {
        assert_eq!(
            yielded_cell(&json!("\n\u{85}\nScript running with cell ID a:1\noutput")).as_deref(),
            Some("a:1")
        );
        assert!(yielded_cell(&json!("output\nScript running with cell ID a:1")).is_none());
        assert!(yielded_cell(&json!("Script running with cell ID λ\n")).is_none());
    }
}
