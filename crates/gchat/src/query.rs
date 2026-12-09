//! The history query, validated as FastAPI's `Query(ge=..., le=...)` integers are.

use serde_json::{Value, json};

const PARSING: &str = "Input should be a valid integer, unable to parse string as an integer";
const MAX_INT_LENGTH: usize = 4300;
const MAX_LIMIT: i64 = 1000;

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct HistoryQuery {
    pub(crate) after_seq: i32,
    pub(crate) limit: i64,
}

/// Reads `after_seq` (default 0, at least 0) and `limit` (default 500, 1 to 1000). The last
/// value of a repeated name wins. Errors come in declaration order, as FastAPI lists them.
pub(crate) fn read_query(query: Option<&str>) -> Result<HistoryQuery, Vec<Value>> {
    let mut after_seq = None;
    let mut limit = None;
    for (name, value) in form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
        match name.as_ref() {
            "after_seq" => after_seq = Some(value.into_owned()),
            "limit" => limit = Some(value.into_owned()),
            _ => {}
        }
    }
    let after_seq = after_seq.map_or(Ok(0), |text| bounded(&text, "after_seq", 0, None));
    let limit = limit.map_or(Ok(500), |text| bounded(&text, "limit", 1, Some(MAX_LIMIT)));
    match (after_seq, limit) {
        (Ok(after_seq), Ok(limit)) => Ok(HistoryQuery {
            // Every stored sequence fits in i32, so a larger bound selects nothing either way.
            after_seq: i32::try_from(after_seq).unwrap_or(i32::MAX),
            limit,
        }),
        (after_seq, limit) => Err([after_seq.err(), limit.err()]
            .into_iter()
            .flatten()
            .collect()),
    }
}

/// One integer at least `ge` and at most `le`. A value past i64 is past every bound but
/// the lower one, so it saturates.
fn bounded(text: &str, name: &str, ge: i64, le: Option<i64>) -> Result<i64, Value> {
    let error = |kind: &str, message: String| json!({"type": kind, "loc": ["query", name], "msg": message, "input": text});
    let unparsed = || error("int_parsing", PARSING.to_owned());
    let number = integer(text).ok_or_else(unparsed)?;
    if number.len() > MAX_INT_LENGTH {
        // Pydantic names the size only when it dropped nothing in front of or between the digits.
        return Err(if text.starts_with(&number) {
            error(
                "int_parsing_size",
                "Unable to parse input string as an integer, exceeded maximum size".to_owned(),
            )
        } else {
            unparsed()
        });
    }
    let value = match number.parse::<i64>() {
        Ok(value) => value,
        Err(_) if number.starts_with('-') => i64::MIN,
        Err(_) => i64::MAX,
    };
    if value < ge {
        let mut error = error(
            "greater_than_equal",
            format!("Input should be greater than or equal to {ge}"),
        );
        error["ctx"] = json!({ "ge": ge });
        return Err(error);
    }
    if let Some(le) = le.filter(|le| value > *le) {
        let mut error = error(
            "less_than_equal",
            format!("Input should be less than or equal to {le}"),
        );
        error["ctx"] = json!({ "le": le });
        return Err(error);
    }
    Ok(value)
}

/// Pydantic's integer grammar for a string: surrounding whitespace, one sign, digits with
/// single underscores between them, and an optional fraction of zeros. Returns the canonical
/// digits with any minus sign. Same grammar as gobby-projects' checkout files query.
fn integer(text: &str) -> Option<String> {
    let text = text.trim();
    let text = match text.strip_prefix('+') {
        Some(rest) if rest.starts_with(['+', '-']) => return None,
        Some(rest) => rest,
        None => text,
    };
    let text = match text.split_once('.') {
        Some((_, zeros)) if zeros.is_empty() || zeros.bytes().any(|byte| byte != b'0') => {
            return None;
        }
        Some((whole, _)) => whole,
        None => text,
    };
    let (sign, text) = match text.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", text),
    };
    let text = if text.starts_with('0') {
        match text.trim_start_matches(['0', '_']) {
            "" => &text[text.len() - 1..],
            rest => rest,
        }
    } else {
        text
    };
    if text.starts_with('_') || text.ends_with('_') || text.contains("__") {
        return None;
    }
    let number = format!("{sign}{}", text.replace('_', ""));
    let digits = number.strip_prefix('-').unwrap_or(&number);
    let is_number = !digits.is_empty()
        && digits.bytes().all(|byte| byte.is_ascii_digit())
        && (digits.len() == 1 || !digits.starts_with('0'));
    is_number.then_some(number)
}

#[cfg(test)]
#[path = "query/tests.rs"]
mod tests;
