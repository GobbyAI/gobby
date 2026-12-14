//! Normalized records from stored open tool errors.

use chrono::{DateTime, Datelike, NaiveDate, SecondsFormat, TimeDelta, Utc, Weekday};
use gobby_core::json::python_float_repr;
use gobby_core::tool_error_text::{bounded_identity, sanitize_record_text};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use unicode_properties::{GeneralCategory, UnicodeGeneralCategory};

const MAX_OPEN_TOOL_ERRORS: usize = 10;
const MAX_TOOL_ERROR_COUNT: u32 = 999_999;

/// One normalized open tool error in the stored wire format.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OpenToolError {
    pub error_id: String,
    pub tool: String,
    pub target_key: String,
    pub error: String,
    pub first_at: String,
    pub last_at: String,
    pub count: u32,
}

impl OpenToolError {
    /// Return the record as a JSON object.
    pub fn to_json(&self) -> Value {
        json!(self)
    }
}

/// Normalize stored open tool error state for readers.
pub fn normalize_open_tool_error_records(raw: &Value) -> Vec<OpenToolError> {
    let Some(values) = raw.as_array() else {
        return Vec::new();
    };
    let mut normalized: Vec<_> = values.iter().filter_map(normalize_record).collect();
    normalized.sort_by_key(|(last, _)| *last);
    let start = normalized.len().saturating_sub(MAX_OPEN_TOOL_ERRORS);
    normalized
        .into_iter()
        .skip(start)
        .map(|(_, record)| record)
        .collect()
}

fn normalize_record(value: &Value) -> Option<(DateTime<Utc>, OpenToolError)> {
    let fields = value.as_object()?;
    let first = canonical_timestamp(fields.get("first_at")?.as_str()?)?;
    let last = canonical_timestamp(fields.get("last_at")?.as_str()?)?;
    let tool = bounded_identity(&python_str(fields.get("tool")?));
    let target_key = bounded_identity(&python_str(fields.get("target_key")?));
    let digest = Sha256::digest(format!("{tool}\0{target_key}").as_bytes());
    let error_id = format!(
        "error-{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3]
    );
    let record = OpenToolError {
        error_id,
        tool,
        target_key,
        error: sanitize_record_text(&python_str(fields.get("error")?)),
        first_at: first.to_rfc3339_opts(SecondsFormat::Secs, false),
        last_at: last.to_rfc3339_opts(SecondsFormat::Secs, false),
        count: bounded_count(fields.get("count")?),
    };
    Some((last, record))
}

pub(crate) fn python_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => python_repr(other),
    }
}

fn python_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(number) => {
            if let Some(float) = number.as_f64().filter(|_| number.is_f64()) {
                python_float_repr(float)
            } else {
                number.to_string()
            }
        }
        Value::String(text) => string_repr(text),
        Value::Array(items) => {
            let items: Vec<_> = items.iter().map(python_repr).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Object(fields) => {
            let fields: Vec<_> = fields
                .iter()
                .map(|(key, value)| format!("{}: {}", string_repr(key), python_repr(value)))
                .collect();
            format!("{{{}}}", fields.join(", "))
        }
    }
}

fn string_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut result = String::from(quote);
    for character in text.chars() {
        match character {
            '\\' => result.push_str("\\\\"),
            '\n' => result.push_str("\\n"),
            '\r' => result.push_str("\\r"),
            '\t' => result.push_str("\\t"),
            _ if character == quote => result.extend(['\\', quote]),
            _ if !python_printable(character) => {
                let code = u32::from(character);
                if code <= 0xff {
                    result.push_str(&format!("\\x{code:02x}"));
                } else if code <= 0xffff {
                    result.push_str(&format!("\\u{code:04x}"));
                } else {
                    result.push_str(&format!("\\U{code:08x}"));
                }
            }
            _ => result.push(character),
        }
    }
    result.push(quote);
    result
}

fn python_printable(character: char) -> bool {
    character == ' '
        || !matches!(
            character.general_category(),
            GeneralCategory::Control
                | GeneralCategory::Format
                | GeneralCategory::Surrogate
                | GeneralCategory::PrivateUse
                | GeneralCategory::Unassigned
                | GeneralCategory::LineSeparator
                | GeneralCategory::ParagraphSeparator
                | GeneralCategory::SpaceSeparator
        )
}

fn bounded_count(value: &Value) -> u32 {
    match value {
        Value::Number(number) => number.as_f64().map_or(1, |value| {
            value.clamp(1.0, f64::from(MAX_TOOL_ERROR_COUNT)) as u32
        }),
        Value::String(text) => parse_count(text).unwrap_or(1),
        _ => 1,
    }
}

fn parse_count(text: &str) -> Option<u32> {
    let text = text.trim();
    let (negative, digits) = if let Some(digits) = text.strip_prefix('-') {
        (true, digits)
    } else {
        (false, text.strip_prefix('+').unwrap_or(text))
    };
    let mut count = 0u32;
    let mut digit_count = 0;
    for group in digits.split('_') {
        if group.is_empty() {
            return None;
        }
        for character in group.chars() {
            let digit = decimal_digit(character)?;
            digit_count += 1;
            // Python's default integer-string conversion limit is 4300 digits.
            if digit_count > 4300 {
                return None;
            }
            count = (count * 10 + digit).min(MAX_TOOL_ERROR_COUNT);
        }
    }
    Some(if negative { 1 } else { count.max(1) })
}

fn decimal_digit(character: char) -> Option<u32> {
    if character.general_category() != GeneralCategory::DecimalNumber {
        return None;
    }
    // Unicode Nd digits form consecutive sets of ten, occasionally adjacent.
    let point = u32::from(character);
    let mut first = point;
    while let Some(previous) = first.checked_sub(1).and_then(char::from_u32) {
        if previous.general_category() != GeneralCategory::DecimalNumber {
            break;
        }
        first -= 1;
    }
    Some((point - first) % 10)
}

fn canonical_timestamp(text: &str) -> Option<DateTime<Utc>> {
    let (date, suffix) = iso_date(text)?;
    // Python accepts any single Unicode code point as the date/time separator.
    let time = suffix.get(suffix.chars().next()?.len_utf8()..)?;
    let zone_start = time.find(['+', '-', 'Z'])?;
    let (clock, zone) = time.split_at(zone_start);
    let [hour, minute, second, micros] = iso_clock(clock)?;
    let local = date.and_hms_micro_opt(hour, minute, second, micros)?;
    let utc = local.checked_sub_signed(iso_offset(zone)?)?.and_utc();
    (1..=9999).contains(&utc.year()).then_some(utc)
}

/// The offset `fromisoformat` reads from a `Z` or `±HH[[:]MM[[:]SS[{.,}ffffff]]]` suffix.
pub(crate) fn iso_offset(zone: &str) -> Option<TimeDelta> {
    if zone == "Z" {
        return Some(TimeDelta::zero());
    }
    let sign = match zone.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let [hour, minute, second, micros] = iso_clock(zone.get(1..)?)?;
    let seconds = hour * 3600 + minute * 60 + second;
    if seconds >= 86400 {
        return None;
    }
    // fromisoformat treats a zero whole-second offset as UTC, even with a fraction.
    let micros = if seconds == 0 { 0 } else { micros };
    Some(TimeDelta::microseconds(
        sign * (i64::from(seconds) * 1_000_000 + i64::from(micros)),
    ))
}

/// The date `fromisoformat` reads from the start of `text`, and the rest of `text`.
pub(crate) fn iso_date(text: &str) -> Option<(NaiveDate, &str)> {
    let year = i32::try_from(digits(text.get(..4)?)?).ok()?;
    if year == 0 {
        return None;
    }
    let tail = text.get(4..)?;
    let (date, width) = if let Some(week) = tail.strip_prefix("-W") {
        iso_week_date(year, week, true)?
    } else if let Some(week) = tail.strip_prefix('W') {
        iso_week_date(year, week, false)?
    } else if tail.starts_with('-') {
        if text.as_bytes().get(7) != Some(&b'-') {
            return None;
        }
        (
            NaiveDate::from_ymd_opt(year, digits(text.get(5..7)?)?, digits(text.get(8..10)?)?)?,
            10,
        )
    } else {
        (
            NaiveDate::from_ymd_opt(year, digits(text.get(4..6)?)?, digits(text.get(6..8)?)?)?,
            8,
        )
    };
    let suffix = text.get(width..)?;
    (1..=9999).contains(&date.year()).then_some((date, suffix))
}

fn iso_week_date(year: i32, week: &str, extended: bool) -> Option<(NaiveDate, usize)> {
    let number = digits(week.get(..2)?)?;
    let suffix = week.get(2..)?;
    let day = if extended {
        suffix.strip_prefix('-')
    } else {
        Some(suffix)
    }
    .and_then(|suffix| suffix.as_bytes().first())
    .copied()
    .filter(u8::is_ascii_digit);
    let weekday = match day.unwrap_or(b'1') {
        b'1' => Weekday::Mon,
        b'2' => Weekday::Tue,
        b'3' => Weekday::Wed,
        b'4' => Weekday::Thu,
        b'5' => Weekday::Fri,
        b'6' => Weekday::Sat,
        b'7' => Weekday::Sun,
        _ => return None,
    };
    let width = match (extended, day.is_some()) {
        (true, true) => 10,
        (true, false) | (false, true) => 8,
        (false, false) => 7,
    };
    Some((NaiveDate::from_isoywd_opt(year, number, weekday)?, width))
}

/// The hour, minute, second and microsecond of a `fromisoformat` time.
pub(crate) fn iso_clock(text: &str) -> Option<[u32; 4]> {
    let (clock, micros) = match text.split_once(['.', ',']) {
        Some((clock, fraction)) => {
            if fraction.is_empty() || !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            let width = fraction.len().min(6);
            let micros = digits(fraction.get(..width)?)? * 10_u32.pow((6 - width) as u32);
            (clock, micros)
        }
        None => (text, 0),
    };
    let hour = digits(clock.get(..2)?)?;
    let pair = |start| digits(clock.get(start..start + 2)?);
    let (minute, second) = match clock.as_bytes() {
        [_, _] => (0, 0),
        [_, _, _, _] => (pair(2)?, 0),
        [_, _, b':', _, _] => (pair(3)?, 0),
        [_, _, _, _, _, _] => (pair(2)?, pair(4)?),
        [_, _, b':', _, _, b':', _, _] => (pair(3)?, pair(6)?),
        _ => return None,
    };
    Some([hour, minute, second, micros])
}

fn digits(text: &str) -> Option<u32> {
    if text.bytes().all(|byte| byte.is_ascii_digit()) {
        text.parse().ok()
    } else {
        None
    }
}
