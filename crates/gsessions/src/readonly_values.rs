//! Result values for `query_readonly`, converted from PostgreSQL's text output as Python
//! does it: psycopg loads the value, the hub pool normalizes it, and
//! `json.dumps(default=str)` writes what is left.

use std::iter::Peekable;
use std::net::IpAddr;
use std::str::Chars;

use gobby_core::json::{CANONICAL, Json, dumps};
use serde_json::{Number, Value};
use tokio_postgres::types::{Kind, Type};

use crate::readonly_query::QueryError;

/// Array types psycopg does not register, so their text passes through: the two vector
/// types, and the arrays of `cstring` and `pg_snapshot`.
const UNLOADED_ARRAYS: [u32; 4] = [22, 30, 1263, 5039];

/// One value as psycopg and the pool hand it on.
enum Loaded {
    /// JSON writes it as it is.
    Plain(Json),
    /// A UTC date and time, written with a space alone and with a `T` inside an array.
    Moment(String, String),
    /// A Python object JSON writes only through `default=str`, which arrays do not get.
    Object(String),
}

/// The JSON value of one column of type `ty`, from its text.
pub(crate) fn column_value(ty: &Type, text: &str) -> Result<Value, QueryError> {
    match load(ty, text)? {
        Loaded::Plain(value) => json_value(value),
        Loaded::Moment(date, time) => Ok(Value::String(format!("{date} {time}"))),
        Loaded::Object(text) => Ok(Value::String(text)),
    }
}

fn json_value(value: Json) -> Result<Value, QueryError> {
    let unwritable = QueryError::Escaped("a result number has no JSON form");
    Ok(match value {
        Json::Null => Value::Null,
        Json::Bool(flag) => Value::Bool(flag),
        Json::Int(digits) => {
            let number = digits.parse::<i64>().map(Number::from);
            let number = number.or_else(|_| digits.parse::<u64>().map(Number::from));
            Value::Number(number.map_err(|_| unwritable)?)
        }
        Json::Float(number) => Value::Number(Number::from_f64(number).ok_or(unwritable)?),
        Json::Str(text) => Value::String(text),
        Json::Array(items) => Value::Array(
            items
                .into_iter()
                .map(json_value)
                .collect::<Result<_, _>>()?,
        ),
        Json::Object(entries) => Value::Object(
            entries
                .into_iter()
                .map(|(key, value)| Ok((key, json_value(value)?)))
                .collect::<Result<_, QueryError>>()?,
        ),
    })
}

fn load(ty: &Type, text: &str) -> Result<Loaded, QueryError> {
    if let Some(element) = array_element(ty) {
        let delimiter = if *element == Type::BOX { ';' } else { ',' };
        // Arrays carry an index prefix when they do not start at 1.
        let body = match text.split_once('=') {
            Some((bounds, body)) if bounds.starts_with('[') => body,
            _ => text,
        };
        let items = load_array(&mut body.chars().peekable(), element, delimiter)?;
        return container(&items);
    }
    Ok(match *ty {
        Type::BOOL => Loaded::Plain(Json::Bool(text.starts_with('t'))),
        Type::INT2 | Type::INT4 | Type::INT8 | Type::OID => {
            Loaded::Plain(Json::Int(text.to_owned()))
        }
        Type::FLOAT4 | Type::FLOAT8 => Loaded::Plain(Json::Float(
            text.parse().map_err(|_| unreadable("float", text))?,
        )),
        Type::NUMERIC => Loaded::Object(decimal(text)),
        Type::JSON | Type::JSONB => {
            let value = Json::parse(text)
                .map_err(|_| QueryError::Escaped("a JSON value could not be decoded"))?;
            match value {
                Json::Array(_) | Json::Object(_) => container(&value)?,
                scalar => Loaded::Plain(scalar),
            }
        }
        Type::DATE => Loaded::Plain(Json::Str(date(text)?)),
        Type::TIMESTAMP | Type::TIMESTAMPTZ => {
            let (date, time) = moment(ty, text)?;
            Loaded::Moment(date, format!("{time}+00:00"))
        }
        Type::TIME => Loaded::Object(time(text)?),
        Type::TIMETZ => Loaded::Object(zoned_time(text)?),
        Type::INTERVAL => Loaded::Object(interval(text)?),
        Type::BYTEA => Loaded::Object(bytes(text)?),
        Type::INET | Type::CIDR => Loaded::Object(address(ty, text)?),
        Type::RECORD => Loaded::Plain(Json::Array(record(text))),
        _ => match builtin_range(ty) {
            Some((bound, false)) => Loaded::Object(range(&mut text.chars().peekable(), &bound)?),
            Some((bound, true)) => Loaded::Object(multirange(text, &bound)?),
            None => Loaded::Plain(Json::Str(text.to_owned())),
        },
    })
}

fn container(value: &Json) -> Result<Loaded, QueryError> {
    dumps(value, CANONICAL)
        .map(|text| Loaded::Plain(Json::Str(text)))
        .map_err(|_| QueryError::Escaped("a container could not be written as JSON"))
}

fn unreadable(kind: &str, text: &str) -> QueryError {
    QueryError::Failed(format!("can't parse {kind} '{text}'"))
}

/// The element type of an array psycopg loads. Arrays of types the database defines, and
/// of catalog rows, stay text.
fn array_element(ty: &Type) -> Option<&Type> {
    let Kind::Array(element) = ty.kind() else {
        return None;
    };
    let builtin = ty.oid() < 10_000 && !UNLOADED_ARRAYS.contains(&ty.oid());
    let loaded = matches!(
        element.kind(),
        Kind::Simple | Kind::Range(_) | Kind::Multirange(_)
    ) || *element == Type::RECORD;
    (builtin && loaded).then_some(element)
}

/// Reads one `{...}`; its elements are written without `default=str`.
fn load_array(
    text: &mut Peekable<Chars<'_>>,
    element: &Type,
    delimiter: char,
) -> Result<Json, QueryError> {
    let malformed = || QueryError::Failed("malformed array".to_owned());
    if text.next() != Some('{') {
        return Err(malformed());
    }
    let mut items = Vec::new();
    loop {
        let raw = match text.peek().copied().ok_or_else(malformed)? {
            '}' => {
                text.next();
                return Ok(Json::Array(items));
            }
            next if next == delimiter => {
                text.next();
                continue;
            }
            '{' => {
                items.push(load_array(text, element, delimiter)?);
                continue;
            }
            '"' => {
                text.next();
                let mut raw = String::new();
                loop {
                    match text.next().ok_or_else(malformed)? {
                        '"' => break,
                        '\\' => raw.push(text.next().ok_or_else(malformed)?),
                        next => raw.push(next),
                    }
                }
                raw
            }
            _ => {
                let mut raw = String::new();
                while let Some(next) = text.next_if(|&next| next != delimiter && next != '}') {
                    raw.push(next);
                }
                if raw == "NULL" {
                    items.push(Json::Null);
                    continue;
                }
                raw
            }
        };
        items.push(match load(element, &raw)? {
            Loaded::Plain(value) => value,
            Loaded::Moment(date, time) => Json::Str(format!("{date}T{time}")),
            Loaded::Object(_) => {
                // A TypeError in Python, which its handler does not catch.
                return Err(QueryError::Escaped(
                    "an array element is not JSON serializable",
                ));
            }
        });
    }
}

/// `str(Decimal(text))`: PostgreSQL's digits, or an exponent for a small enough value.
fn decimal(text: &str) -> String {
    let (sign, digits) = match text.strip_prefix('-') {
        Some(digits) => ("-", digits),
        None => ("", text),
    };
    let Some((_, fraction)) = digits.split_once('.') else {
        return text.to_owned();
    };
    let all: String = digits.chars().filter(char::is_ascii_digit).collect();
    let coefficient = match all.trim_start_matches('0') {
        "" => "0",
        coefficient => coefficient,
    };
    // The exponent the value has in scientific notation.
    let exponent = coefficient.len() as i64 - fraction.len() as i64 - 1;
    if exponent >= -6 {
        return text.to_owned();
    }
    let (first, others) = coefficient.split_at(1);
    let point = if others.is_empty() { "" } else { "." };
    format!("{sign}{first}{point}{others}E{exponent}")
}

fn is_date(text: &str) -> bool {
    text.len() == 10
        && text.bytes().enumerate().all(|(at, byte)| match at {
            4 | 7 => byte == b'-',
            _ => byte.is_ascii_digit(),
        })
}

/// `str(date)`. Python has no date before year 1 or after year 9999.
fn date(text: &str) -> Result<String, QueryError> {
    if is_date(text) {
        return Ok(text.to_owned());
    }
    let first = text.split_whitespace().next().unwrap_or_default();
    Err(QueryError::Failed(
        if text == "infinity" || first.len() > 10 {
            format!("date too large (after year 10K): '{text}'")
        } else if text == "-infinity" || text.contains("BC") {
            format!("date too small (before year 1): '{text}'")
        } else {
            format!("can't parse date '{text}'")
        },
    ))
}

/// `HH:MM:SS`, with six fraction digits when there are any.
fn clock(text: &str) -> Option<String> {
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    let shaped = whole.len() == 8
        && whole.bytes().enumerate().all(|(at, byte)| match at {
            2 | 5 => byte == b':',
            _ => byte.is_ascii_digit(),
        })
        && fraction.len() <= 6
        && fraction.bytes().all(|byte| byte.is_ascii_digit());
    shaped.then(|| {
        if fraction.bytes().all(|byte| byte == b'0') {
            whole.to_owned()
        } else {
            format!("{whole}.{fraction:0<6}")
        }
    })
}

/// The date and time of a timestamp. The pool pins every session to UTC.
fn moment(ty: &Type, text: &str) -> Result<(String, String), QueryError> {
    let local = if *ty == Type::TIMESTAMPTZ {
        text.strip_suffix("+00")
    } else {
        Some(text)
    };
    let parts = local
        .and_then(|local| local.split_once(' '))
        .filter(|(date, _)| is_date(date))
        .and_then(|(date, time)| Some((date.to_owned(), clock(time)?)));
    parts.ok_or_else(|| {
        let first = text.split_whitespace().next().unwrap_or_default();
        QueryError::Failed(if text == "-infinity" || text.ends_with("BC") {
            // psycopg's own message leaves this placeholder unfilled.
            "timestamp too small (before year 1): {s!r}".to_owned()
        } else if text == "infinity" || first.len() > 10 {
            format!("timestamp too large (after year 10K): '{text}'")
        } else {
            format!("can't parse timestamp '{text}': (unknown)")
        })
    })
}

/// `str(time)`. PostgreSQL's 24:00:00 has no Python time.
fn time(text: &str) -> Result<String, QueryError> {
    clock(text)
        .filter(|time| !time.starts_with("24"))
        .ok_or_else(|| {
            QueryError::Failed(format!(
                "can't parse time '{text}': hour must be in 0..23, not 24"
            ))
        })
}

fn zoned_time(text: &str) -> Result<String, QueryError> {
    let zone = text.rfind(['+', '-']).unwrap_or(text.len());
    let (local, zone) = text.split_at(zone);
    let local = clock(local)
        .filter(|time| !time.starts_with("24"))
        .ok_or_else(|| {
            QueryError::Failed(format!(
                "can't parse timetz '{text}': hour must be in 0..23, not 24"
            ))
        })?;
    let minutes = if zone.len() == 3 { ":00" } else { "" };
    let zone = zone
        .strip_suffix(":00")
        .filter(|zone| zone.len() == 6)
        .unwrap_or(zone);
    Ok(format!("{local}{zone}{minutes}"))
}

/// `str(timedelta)`, with psycopg's 365-day years and 30-day months.
fn interval(text: &str) -> Result<String, QueryError> {
    const DAY: i128 = 86_400_000_000;
    let failed = || unreadable("interval", text);
    let mut micros: i128 = 0;
    let mut words = text.split_whitespace();
    while let Some(word) = words.next() {
        if let Some((hours, rest)) = word.split_once(':') {
            let (minutes, seconds) = rest.split_once(':').ok_or_else(failed)?;
            let (seconds, fraction) = seconds.split_once('.').unwrap_or((seconds, ""));
            let number = |text: &str| text.parse::<i128>().map_err(|_| failed());
            let hours_only = hours.trim_start_matches(['+', '-']);
            let total = ((number(hours_only)? * 60 + number(minutes)?) * 60 + number(seconds)?)
                * 1_000_000
                + number(&format!("{fraction:0<6}"))?;
            micros += if hours.starts_with('-') {
                -total
            } else {
                total
            };
            continue;
        }
        // An infinite interval has no fields, so psycopg reads it as zero.
        if matches!(word, "infinity" | "-infinity") {
            break;
        }
        let count = word.parse::<i128>().map_err(|_| failed())?;
        let days = match words.next().map(|unit| unit.trim_end_matches('s')) {
            Some("year") => 365,
            Some("mon") => 30,
            Some("day") => 1,
            _ => return Err(failed()),
        };
        micros += count * days * DAY;
    }
    let days = micros.div_euclid(DAY);
    if days.abs() > 999_999_999 {
        return Err(QueryError::Failed(format!(
            "can't parse interval '{text}': days={days}; must have magnitude <= 999999999"
        )));
    }
    let rest = micros.rem_euclid(DAY);
    let (seconds, fraction) = (rest / 1_000_000, rest % 1_000_000);
    let mut output = match days {
        0 => String::new(),
        1 | -1 => format!("{days} day, "),
        _ => format!("{days} days, "),
    };
    output.push_str(&format!(
        "{}:{:02}:{:02}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    ));
    if fraction != 0 {
        output.push_str(&format!(".{fraction:06}"));
    }
    Ok(output)
}

/// `str(bytes)`, from PostgreSQL's hex output.
fn bytes(text: &str) -> Result<String, QueryError> {
    let failed = || QueryError::Failed("can't parse bytea".to_owned());
    let hex = text.strip_prefix("\\x").ok_or_else(failed)?;
    let bytes = hex
        .as_bytes()
        .chunks(2)
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
        .collect::<Option<Vec<u8>>>()
        .ok_or_else(failed)?;
    let quote = if bytes.contains(&b'\'') && !bytes.contains(&b'"') {
        '"'
    } else {
        '\''
    };
    let mut output = format!("b{quote}");
    for byte in bytes {
        match byte {
            b'\\' => output.push_str("\\\\"),
            b'\t' => output.push_str("\\t"),
            b'\n' => output.push_str("\\n"),
            b'\r' => output.push_str("\\r"),
            b' '..=b'~' => {
                if char::from(byte) == quote {
                    output.push('\\');
                }
                output.push(char::from(byte));
            }
            _ => output.push_str(&format!("\\x{byte:02x}")),
        }
    }
    output.push(quote);
    Ok(output)
}

/// `str` of Python's address, interface or network. The text cast always writes the
/// prefix; plain `inet` output leaves a full one out.
fn address(ty: &Type, text: &str) -> Result<String, QueryError> {
    let (host, prefix) = text.split_once('/').unwrap_or((text, ""));
    let host: IpAddr = host.parse().map_err(|_| unreadable("address", text))?;
    let full = if host.is_ipv4() { "32" } else { "128" };
    Ok(
        if *ty == Type::INET && (prefix.is_empty() || prefix == full) {
            host.to_string()
        } else {
            format!("{host}/{prefix}")
        },
    )
}

/// A record's fields, which psycopg reads as text because they carry no types.
fn record(text: &str) -> Vec<Json> {
    let inner = text
        .strip_prefix('(')
        .and_then(|text| text.strip_suffix(')'))
        .unwrap_or(text);
    if inner.is_empty() {
        return Vec::new();
    }
    let mut chars = inner.chars().peekable();
    let mut fields = Vec::new();
    loop {
        let field = field(&mut chars, &[',']);
        fields.push(field.map_or(Json::Null, Json::Str));
        if chars.next().is_none() {
            return fields;
        }
    }
}

/// One record field or range bound, up to one of `ends`. An unquoted empty one is absent.
fn field(text: &mut Peekable<Chars<'_>>, ends: &[char]) -> Option<String> {
    if text.next_if_eq(&'"').is_none() {
        let mut value = String::new();
        while let Some(next) = text.next_if(|next| !ends.contains(next)) {
            value.push(next);
        }
        return (!value.is_empty()).then_some(value);
    }
    let mut value = String::new();
    while let Some(next) = text.next() {
        match next {
            '"' if text.next_if_eq(&'"').is_none() => break,
            '\\' => {
                text.next_if_eq(&'\\');
                value.push('\\');
            }
            next => value.push(next),
        }
    }
    Some(value)
}

/// The bound type of a built-in range, and whether `ty` is its multirange.
fn builtin_range(ty: &Type) -> Option<(Type, bool)> {
    Some(match *ty {
        Type::INT4_RANGE | Type::INT8_RANGE => (Type::INT8, false),
        Type::NUM_RANGE => (Type::NUMERIC, false),
        Type::DATE_RANGE => (Type::DATE, false),
        Type::TS_RANGE => (Type::TIMESTAMP, false),
        Type::TSTZ_RANGE => (Type::TIMESTAMPTZ, false),
        Type::INT4MULTI_RANGE | Type::INT8MULTI_RANGE => (Type::INT8, true),
        Type::NUMMULTI_RANGE => (Type::NUMERIC, true),
        Type::DATEMULTI_RANGE => (Type::DATE, true),
        Type::TSMULTI_RANGE => (Type::TIMESTAMP, true),
        Type::TSTZMULTI_RANGE => (Type::TIMESTAMPTZ, true),
        _ => return None,
    })
}

/// `str(Range)`, for example `[1, 5)`, with `None` for an absent bound.
fn range(text: &mut Peekable<Chars<'_>>, bound: &Type) -> Result<String, QueryError> {
    let malformed = || QueryError::Failed("failed to parse range".to_owned());
    let open = text.next().ok_or_else(malformed)?;
    if open == 'e' {
        return Ok("empty".to_owned());
    }
    let lower = field(text, &[',']);
    if text.next() != Some(',') {
        return Err(malformed());
    }
    let upper = field(text, &[')', ']']);
    let close = text.next().ok_or_else(malformed)?;
    let shown = |value: Option<String>| match value {
        None => Ok("None".to_owned()),
        // Range bounds skip the pool's UTC step, so a naive one stays naive.
        Some(value) if *bound == Type::TIMESTAMP => {
            moment(bound, &value).map(|(date, time)| format!("{date} {time}"))
        }
        Some(value) => Ok(match load(bound, &value)? {
            Loaded::Moment(date, time) => format!("{date} {time}"),
            Loaded::Object(text) | Loaded::Plain(Json::Str(text) | Json::Int(text)) => text,
            Loaded::Plain(_) => return Err(malformed()),
        }),
    };
    Ok(format!("{open}{}, {}{close}", shown(lower)?, shown(upper)?))
}

fn multirange(text: &str, bound: &Type) -> Result<String, QueryError> {
    let mut chars = text.chars().peekable();
    let mut ranges = Vec::new();
    chars.next_if_eq(&'{');
    while chars.peek().is_some_and(|&next| next != '}') {
        ranges.push(range(&mut chars, bound)?);
        chars.next_if_eq(&',');
    }
    Ok(format!("{{{}}}", ranges.join(", ")))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn values_read_as_python_writes_them() {
        for (ty, text, expected) in [
            (Type::BOOL, "true", json!(true)),
            (Type::INT8, "-9223372036854775808", json!(i64::MIN)),
            (Type::FLOAT8, "1e+20", json!(1e20)),
            (Type::NUMERIC, "1.50", json!("1.50")),
            (Type::NUMERIC, "0.000001", json!("0.000001")),
            (Type::NUMERIC, "-0.00000012", json!("-1.2E-7")),
            (Type::NUMERIC, "0.00000000", json!("0E-8")),
            (Type::NUMERIC, "NaN", json!("NaN")),
            (
                Type::JSONB,
                r#"{"b": [1, "é"], "a": null}"#,
                json!(r#"{"a":null,"b":[1,"\u00e9"]}"#),
            ),
            (Type::JSONB, r#""text""#, json!("text")),
            (Type::JSONB, "null", json!(null)),
            (Type::DATE, "2024-02-29", json!("2024-02-29")),
            (
                Type::TIMESTAMP,
                "2024-01-01 00:00:00.12",
                json!("2024-01-01 00:00:00.120000+00:00"),
            ),
            (
                Type::TIMESTAMPTZ,
                "2024-01-01 00:00:00+00",
                json!("2024-01-01 00:00:00+00:00"),
            ),
            (Type::TIME, "12:34:56.7", json!("12:34:56.700000")),
            (Type::TIMETZ, "12:34:56+05:30", json!("12:34:56+05:30")),
            (Type::TIMETZ, "12:34:56-08", json!("12:34:56-08:00")),
            (Type::INTERVAL, "00:00:00", json!("0:00:00")),
            (
                Type::INTERVAL,
                "1 year 2 mons -3 days +04:05:06.5",
                json!("422 days, 4:05:06.500000"),
            ),
            (Type::INTERVAL, "-00:00:01", json!("-1 day, 23:59:59")),
            (Type::INTERVAL, "infinity", json!("0:00:00")),
            (
                Type::BYTEA,
                r"\x0041275c0aff",
                json!(r#"b"\x00A'\\\n\xff""#),
            ),
            (Type::INET, "10.0.0.1/32", json!("10.0.0.1")),
            (Type::INET, "10.0.0.1/24", json!("10.0.0.1/24")),
            (Type::CIDR, "10.0.0.1/32", json!("10.0.0.1/32")),
            (
                Type::RECORD,
                r#"(1,,"a ""b"" \\c",)"#,
                json!(["1", null, r#"a "b" \c"#, null]),
            ),
            (Type::RECORD, "()", json!([])),
            (Type::INT4_RANGE, "[1,5)", json!("[1, 5)")),
            (Type::INT4_RANGE, "(,5)", json!("(None, 5)")),
            (Type::INT4_RANGE, "empty", json!("empty")),
            (
                Type::TS_RANGE,
                r#"["2024-01-01 00:00:00",)"#,
                json!("[2024-01-01 00:00:00, None)"),
            ),
            (
                Type::TSTZ_RANGE,
                r#"["2024-01-01 00:00:00+00",)"#,
                json!("[2024-01-01 00:00:00+00:00, None)"),
            ),
            (
                Type::INT4MULTI_RANGE,
                "{[1,3),[5,7)}",
                json!("{[1, 3), [5, 7)}"),
            ),
            (Type::INT4MULTI_RANGE, "{}", json!("{}")),
            (Type::INT2_VECTOR, "1 2", json!("1 2")),
            (Type::POINT, "(1,2)", json!("(1,2)")),
        ] {
            let value = column_value(&ty, text).unwrap_or_else(|error| panic!("{text}: {error:?}"));
            assert_eq!(value, expected, "{ty} {text}");
        }
    }

    #[test]
    fn arrays_become_compact_json_text() {
        for (ty, text, expected) in [
            (Type::INT4_ARRAY, "{{1,NULL},{3,4}}", "[[1,null],[3,4]]"),
            (Type::INT4_ARRAY, "[0:1]={7,8}", "[7,8]"),
            (
                Type::TEXT_ARRAY,
                r#"{a,"b \"c\" \\","NULL",""}"#,
                r#"["a","b \"c\" \\","NULL",""]"#,
            ),
            (Type::BOOL_ARRAY, "{t,f}", "[true,false]"),
            (Type::FLOAT8_ARRAY, "{1,0.5}", "[1.0,0.5]"),
            (
                Type::TIMESTAMPTZ_ARRAY,
                r#"{"2024-01-01 00:00:00+00"}"#,
                r#"["2024-01-01T00:00:00+00:00"]"#,
            ),
            (
                Type::JSONB_ARRAY,
                r#"{"{\"a\": 1}",2}"#,
                r#"["{\"a\":1}",2]"#,
            ),
            (
                Type::BOX_ARRAY,
                "{(1,1),(0,0);(2,2),(1,1)}",
                r#"["(1,1),(0,0)","(2,2),(1,1)"]"#,
            ),
            (Type::NUMERIC_ARRAY, "{}", "[]"),
        ] {
            let value = column_value(&ty, text).unwrap_or_else(|error| panic!("{text}: {error:?}"));
            assert_eq!(value, json!(expected), "{ty} {text}");
        }
        assert!(matches!(
            column_value(&Type::NUMERIC_ARRAY, "{1.5}"),
            Err(QueryError::Escaped(_))
        ));
    }

    #[test]
    fn values_without_a_python_form_fail_the_query() {
        for (ty, text, expected) in [
            (
                Type::DATE,
                "infinity",
                "date too large (after year 10K): 'infinity'",
            ),
            (
                Type::DATE,
                "0044-03-15 BC",
                "date too small (before year 1): '0044-03-15 BC'",
            ),
            (
                Type::TIMESTAMP,
                "10000-01-01 00:00:00",
                "timestamp too large (after year 10K): '10000-01-01 00:00:00'",
            ),
            (
                Type::TIMESTAMPTZ,
                "-infinity",
                "timestamp too small (before year 1): {s!r}",
            ),
            (
                Type::TIME,
                "24:00:00",
                "can't parse time '24:00:00': hour must be in 0..23, not 24",
            ),
        ] {
            let error = column_value(&ty, text).expect_err(text);
            assert!(
                matches!(&error, QueryError::Failed(message) if message == expected),
                "{error:?}"
            );
        }
        assert!(matches!(
            column_value(&Type::FLOAT8, "NaN"),
            Err(QueryError::Escaped(_))
        ));
    }
}
