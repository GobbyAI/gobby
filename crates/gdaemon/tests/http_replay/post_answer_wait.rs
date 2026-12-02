//! A case's `post_answer_wait` declaration, checked as the Python loader checks it (Python
//! `tests/contracts/catalog/post_answer_wait.py`, `wait_problem`), with the same refusal text.
//!
//! The declaration names a row or file condition and a deadline that the Python recorder and
//! full-daemon replay poll after the answer and before the after snapshots. The proxy self-replay
//! rebuilds a case's deltas from its recording, so it only loads the declaration and never polls
//! it. The module names no table, column or path: the case declares them.

use serde_json::{Map, Value};

/// The case key that holds the declaration (Python `WAIT_KEY`).
pub(super) const WAIT_KEY: &str = "post_answer_wait";
const DEADLINE_KEY: &str = "deadline_seconds";
const WAIT_KEYS: [&str; 3] = ["row", "file", DEADLINE_KEY];
const ROW_KEYS: [&str; 4] = ["table", "where", "column", "in"];
const FILE_KEYS: [&str; 2] = ["path", "contains"];

fn unknown<'a>(declared: &'a Map<String, Value>, known: &[&str]) -> Option<&'a str> {
    declared
        .keys()
        .map(String::as_str)
        .find(|key| !known.contains(key))
}

/// A column name (Python `_NAME`): a lowercase letter or underscore, then those and digits.
fn is_name(text: &str) -> bool {
    let mut chars = text.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_lowercase() || first == '_')
        && chars.all(|item| item.is_ascii_lowercase() || item.is_ascii_digit() || item == '_')
}

/// A table name that may carry its schema (Python `_TABLE`).
fn is_table(text: &str) -> bool {
    match text.split_once('.') {
        Some((schema, name)) => is_name(schema) && is_name(name),
        None => is_name(text),
    }
}

fn is_scalar(value: &Value) -> bool {
    !matches!(value, Value::Array(_) | Value::Object(_))
}

fn row_problem(row: &Value) -> Option<String> {
    let Some(row) = row.as_object() else {
        return Some("post_answer_wait row must be an object".to_owned());
    };
    if let Some(key) = unknown(row, &ROW_KEYS) {
        return Some(format!("post_answer_wait row has unknown key '{key}'"));
    }
    if let Some(missing) = ROW_KEYS.iter().find(|key| !row.contains_key(**key)) {
        return Some(format!("post_answer_wait row needs {missing}"));
    }
    if !row["table"].as_str().is_some_and(is_table) {
        return Some("post_answer_wait row table must be a lowercase SQL name".to_owned());
    }
    if !row["column"].as_str().is_some_and(is_name) {
        return Some("post_answer_wait row column must be a lowercase SQL name".to_owned());
    }
    let where_ok = row["where"].as_object().is_some_and(|pairs| {
        !pairs.is_empty()
            && pairs
                .iter()
                .all(|(key, item)| is_name(key) && is_scalar(item))
    });
    if !where_ok {
        return Some(
            "post_answer_wait row where must be a non-empty object of column values".to_owned(),
        );
    }
    let in_ok = row["in"]
        .as_array()
        .is_some_and(|values| !values.is_empty() && values.iter().all(is_scalar));
    if !in_ok {
        return Some("post_answer_wait row in must be a non-empty list of values".to_owned());
    }
    None
}

fn file_problem(condition: &Value) -> Option<String> {
    let Some(condition) = condition.as_object() else {
        return Some("post_answer_wait file must be an object".to_owned());
    };
    if let Some(key) = unknown(condition, &FILE_KEYS) {
        return Some(format!("post_answer_wait file has unknown key '{key}'"));
    }
    let Some(path) = condition.get("path") else {
        return Some("post_answer_wait file needs path".to_owned());
    };
    let relative = path.as_str().is_some_and(|path| {
        !path.is_empty() && !path.starts_with('/') && !path.split('/').any(|part| part == "..")
    });
    if !relative {
        return Some(
            "post_answer_wait file path must be relative to the run root with no '..' segment"
                .to_owned(),
        );
    }
    if condition
        .get("contains")
        .is_some_and(|text| !text.is_string())
    {
        return Some("post_answer_wait file contains must be a string".to_owned());
    }
    None
}

/// Why `declaration` is not a well-formed post-answer wait, or `None` when it is. The checks run
/// in the Python order: an object, no unknown key, a deadline, a positive deadline, exactly one
/// condition, then that condition's shape.
pub(super) fn wait_problem(declaration: &Value) -> Option<String> {
    let Some(object) = declaration.as_object() else {
        return Some(format!("{WAIT_KEY} must be an object"));
    };
    if let Some(key) = unknown(object, &WAIT_KEYS) {
        return Some(format!("{WAIT_KEY} has unknown key '{key}'"));
    }
    let Some(deadline) = object.get(DEADLINE_KEY) else {
        return Some(format!("{WAIT_KEY} needs {DEADLINE_KEY}"));
    };
    // A JSON bool or string is no number; serde_json numbers are always finite.
    if !deadline.as_f64().is_some_and(|seconds| seconds > 0.0) {
        return Some(format!(
            "{WAIT_KEY} {DEADLINE_KEY} must be a positive number"
        ));
    }
    match (object.get("row"), object.get("file")) {
        (Some(row), None) => row_problem(row),
        (None, Some(file)) => file_problem(file),
        _ => Some(format!("{WAIT_KEY} needs exactly one of row or file")),
    }
}
