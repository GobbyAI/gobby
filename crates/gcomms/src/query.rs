//! The message list's query, validated as FastAPI validates Python's route parameters
//! (`src/gobby/servers/routes/communications.py:271-278`).

use gobby_core::pydantic_int::lax_int;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::model::Direction;
use crate::store::MessageQuery;

const MAX_LIMIT: i64 = 1000;
const UNREADABLE_INT: &str =
    "Input should be a valid integer, unable to parse string as an integer";

/// The parameters as Starlette reads them: the last value of a repeated name wins.
#[derive(Default)]
struct Raw<'a> {
    channel_id: Option<std::borrow::Cow<'a, str>>,
    session_id: Option<std::borrow::Cow<'a, str>>,
    direction: Option<std::borrow::Cow<'a, str>>,
    limit: Option<std::borrow::Cow<'a, str>>,
    offset: Option<std::borrow::Cow<'a, str>>,
}

/// The validated query, or FastAPI's 422 `detail` list in parameter order.
///
/// Python filters only on a non-empty `channel_id` or `session_id`
/// (`src/gobby/storage/communications.py:562-567`), so an empty value is no filter. Both
/// columns are `uuid`, so a non-empty value that is not a UUID fails Python's hub cast with 500;
/// Rust refuses it with 422 instead (coordinator ruling R1, recorded as
/// `comms_ext_messages_list_channel_not_uuid`, applied to `session_id` by the same ruling).
pub(crate) fn read_query(query: Option<&str>) -> Result<MessageQuery, Vec<Value>> {
    let mut raw = Raw::default();
    for (name, value) in form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
        match name.as_ref() {
            "channel_id" => raw.channel_id = Some(value),
            "session_id" => raw.session_id = Some(value),
            "direction" => raw.direction = Some(value),
            "limit" => raw.limit = Some(value),
            "offset" => raw.offset = Some(value),
            _ => {}
        }
    }
    let mut errors = Vec::new();
    let mut query = MessageQuery {
        channel_id: uuid_filter(raw.channel_id.as_deref(), "channel_id", &mut errors),
        session_id: uuid_filter(raw.session_id.as_deref(), "session_id", &mut errors),
        ..MessageQuery::default()
    };
    if let Some(text) = raw.direction.as_deref() {
        match text {
            "inbound" => query.direction = Some(Direction::Inbound),
            "outbound" => query.direction = Some(Direction::Outbound),
            _ => errors.push(json!({
                "type": "literal_error",
                "loc": ["query", "direction"],
                "msg": "Input should be 'inbound' or 'outbound'",
                "input": text,
                "ctx": {"expected": "'inbound' or 'outbound'"},
            })),
        }
    }
    if let Some(text) = raw.limit.as_deref()
        && let Some(limit) = bounded(text, "limit", 1, Some(MAX_LIMIT), &mut errors)
    {
        query.limit = limit;
    }
    if let Some(text) = raw.offset.as_deref()
        && let Some(offset) = bounded(text, "offset", 0, None, &mut errors)
    {
        query.offset = offset;
    }
    if errors.is_empty() {
        Ok(query)
    } else {
        Err(errors)
    }
}

fn uuid_filter(text: Option<&str>, name: &str, errors: &mut Vec<Value>) -> Option<Uuid> {
    let text = text.filter(|text| !text.is_empty())?;
    match Uuid::try_parse(text) {
        Ok(id) => Some(id),
        Err(_) => {
            errors.push(json!({
                "type": "uuid_parsing",
                "loc": ["query", name],
                "msg": "Input should be a valid UUID",
                "input": text,
            }));
            None
        }
    }
}

/// Pydantic's lax `int` with FastAPI's `ge` and `le` checks, in that order.
fn bounded(
    text: &str,
    name: &str,
    ge: i64,
    le: Option<i64>,
    errors: &mut Vec<Value>,
) -> Option<i64> {
    let Ok(value) = lax_int(&Value::String(text.to_owned())) else {
        errors.push(json!({
            "type": "int_parsing",
            "loc": ["query", name],
            "msg": UNREADABLE_INT,
            "input": text,
        }));
        return None;
    };
    if value < i128::from(ge) {
        errors.push(json!({
            "type": "greater_than_equal",
            "loc": ["query", name],
            "msg": format!("Input should be greater than or equal to {ge}"),
            "input": text,
            "ctx": {"ge": ge},
        }));
        return None;
    }
    if let Some(le) = le.filter(|le| value > i128::from(*le)) {
        errors.push(json!({
            "type": "less_than_equal",
            "loc": ["query", name],
            "msg": format!("Input should be less than or equal to {le}"),
            "input": text,
            "ctx": {"le": le},
        }));
        return None;
    }
    // An offset beyond i64 cannot select a row; Postgres refuses it as out of range.
    match i64::try_from(value) {
        Ok(value) => Some(value),
        Err(_) => {
            errors.push(json!({
                "type": "int_parsing",
                "loc": ["query", name],
                "msg": UNREADABLE_INT,
                "input": text,
            }));
            None
        }
    }
}
