//! Bind values for `query_readonly`, adapted as psycopg adapts the JSON values Python
//! receives: `%s` placeholders, and each value sent as text under the type psycopg names.

use std::collections::BTreeSet;
use std::error::Error;
use std::fmt;

use bytes::BytesMut;
use gobby_core::json::python_float_repr;
use serde_json::{Number, Value};
use tokio_postgres::types::{Format, IsNull, ToSql, Type, to_sql_checked};

use crate::readonly_query::QueryError;

/// One bind value. `UNKNOWN` leaves its type to the server, as psycopg does for text.
pub(crate) struct Param {
    pub(crate) ty: Type,
    text: Option<String>,
}

/// The driver logs its parameters with `Debug`, so the value stays out of it.
impl fmt::Debug for Param {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "Param({})", self.ty)
    }
}

impl ToSql for Param {
    fn to_sql(&self, _: &Type, out: &mut BytesMut) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
        Ok(match &self.text {
            Some(text) => {
                out.extend_from_slice(text.as_bytes());
                IsNull::No
            }
            None => IsNull::Yes,
        })
    }

    fn accepts(_: &Type) -> bool {
        true
    }

    fn encode_format(&self, _: &Type) -> Format {
        Format::Text
    }

    to_sql_checked!();
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Placeholder {
    Auto,
    Text,
    Binary,
}

/// The statement with `$n` placeholders, and its values. Without values the statement is
/// sent as it is, so a bare `%` is an operator.
pub(crate) fn bind(sql: &str, values: &[Value]) -> Result<(String, Vec<Param>), QueryError> {
    if values.is_empty() {
        return Ok((sql.to_owned(), Vec::new()));
    }
    let (sql, placeholders, named) = convert(sql)?;
    if placeholders.len() != values.len() {
        return Err(QueryError::Failed(format!(
            "the query has {} placeholders but {} parameters were passed",
            placeholders.len(),
            values.len()
        )));
    }
    if named {
        // A TypeError in Python, which its handler does not catch.
        return Err(QueryError::Escaped(
            "named placeholders require a mapping of parameters",
        ));
    }
    let params = values
        .iter()
        .zip(placeholders)
        .map(|(value, placeholder)| adapt(value, placeholder))
        .collect::<Result<_, _>>()?;
    Ok((sql, params))
}

/// psycopg's placeholder scan. `true` means the placeholders are named.
fn convert(sql: &str) -> Result<(String, Vec<Placeholder>, bool), QueryError> {
    let failed = |message: String| Err(QueryError::Failed(message));
    let mut output = String::with_capacity(sql.len());
    let mut placeholders = Vec::new();
    let mut named = None;
    let mut rest = sql;
    while let Some(at) = rest.find('%') {
        output.push_str(&rest[..at]);
        let tail = &rest[at..];
        let Some(length) = placeholder_length(tail) else {
            output.push('%');
            rest = &tail[1..];
            continue;
        };
        let token = &tail[..length];
        rest = &tail[length..];
        if token == "%%" {
            output.push('%');
            continue;
        }
        if token == "%(" {
            let word = tail.split_whitespace().next().unwrap_or(token);
            return failed(format!("incomplete placeholder: '{word}'"));
        }
        if token == "% " {
            return failed(
                "incomplete placeholder: '%'; if you want to use '%' as an operator you can \
                 double it up, i.e. use '%%'"
                    .to_owned(),
            );
        }
        let placeholder = match token.as_bytes().last() {
            Some(b's') => Placeholder::Auto,
            Some(b't') => Placeholder::Text,
            Some(b'b') => Placeholder::Binary,
            _ => {
                return failed(format!(
                    "only '%s', '%b', '%t' are allowed as placeholders, got '{token}'"
                ));
            }
        };
        let is_named = token.starts_with("%(");
        if *named.get_or_insert(is_named) != is_named {
            return failed("positional and named placeholders cannot be mixed".to_owned());
        }
        placeholders.push(placeholder);
        output.push_str(&format!("${}", placeholders.len()));
    }
    output.push_str(rest);
    Ok((output, placeholders, named.unwrap_or(false)))
}

/// The length of the placeholder that opens `text`: `%(name)` and one character, or `%`
/// and one character. A line feed is never that character.
fn placeholder_length(text: &str) -> Option<usize> {
    let follower = |at: usize| {
        let next = text[at..].chars().next().filter(|&next| next != '\n')?;
        Some(at + next.len_utf8())
    };
    let name = text.strip_prefix("%(").and_then(|name| name.find(')'));
    name.filter(|&length| length > 0)
        .and_then(|length| follower(length + 3))
        .or_else(|| follower(1))
}

fn adapt(value: &Value, placeholder: Placeholder) -> Result<Param, QueryError> {
    let (ty, text) = match value {
        Value::Null => {
            return Ok(Param {
                ty: Type::UNKNOWN,
                text: None,
            });
        }
        Value::Array(items) => (array_type(items, placeholder)?, {
            let mut text = String::new();
            write_array(items, placeholder, &mut text)?;
            text
        }),
        Value::Bool(_) => (Type::BOOL, scalar(value, placeholder)?),
        Value::Number(number) => {
            let ty = integer(number).map_or(Type::FLOAT8, |value| integer_type(value).0);
            (ty, scalar(value, placeholder)?)
        }
        Value::String(_) if placeholder == Placeholder::Binary => {
            (Type::TEXT, scalar(value, placeholder)?)
        }
        Value::String(_) | Value::Object(_) => (Type::UNKNOWN, scalar(value, placeholder)?),
    };
    Ok(Param {
        ty,
        text: Some(text),
    })
}

fn integer(number: &Number) -> Option<i128> {
    number
        .as_i64()
        .map(i128::from)
        .or_else(|| number.as_u64().map(i128::from))
}

/// The smallest integer type that holds `value`, and its array type.
fn integer_type(value: i128) -> (Type, Type) {
    if i16::try_from(value).is_ok() {
        (Type::INT2, Type::INT2_ARRAY)
    } else if i32::try_from(value).is_ok() {
        (Type::INT4, Type::INT4_ARRAY)
    } else if i64::try_from(value).is_ok() {
        (Type::INT8, Type::INT8_ARRAY)
    } else {
        (Type::NUMERIC, Type::NUMERIC_ARRAY)
    }
}

/// One non-null, non-array value as text.
fn scalar(value: &Value, placeholder: Placeholder) -> Result<String, QueryError> {
    match value {
        Value::Bool(true) => Ok("t".to_owned()),
        Value::Bool(false) => Ok("f".to_owned()),
        Value::Number(number) => Ok(match integer(number) {
            Some(value) => value.to_string(),
            None => python_float_repr(number.as_f64().unwrap_or(f64::NAN)),
        }),
        // psycopg's binary text leaves a NUL for the server to refuse.
        Value::String(text) if placeholder != Placeholder::Binary && text.contains('\0') => Err(
            QueryError::Failed("PostgreSQL text fields cannot contain NUL (0x00) bytes".to_owned()),
        ),
        Value::String(text) => Ok(text.clone()),
        _ => Err(unadaptable(placeholder)),
    }
}

fn unadaptable(placeholder: Placeholder) -> QueryError {
    let (letter, format) = match placeholder {
        Placeholder::Auto => ('s', "AUTO"),
        Placeholder::Text => ('t', "TEXT"),
        Placeholder::Binary => ('b', "BINARY"),
    };
    QueryError::Failed(format!(
        "cannot adapt type 'dict' using placeholder '%{letter}' (format: {format})"
    ))
}

/// The type psycopg gives a list: the array of its one element type. A list of text, or
/// one without values, is left to the server.
fn array_type(items: &[Value], placeholder: Placeholder) -> Result<Type, QueryError> {
    let mut leaves = Vec::new();
    flatten(items, &mut leaves);
    if leaves.iter().any(|leaf| leaf.is_object()) {
        return Err(unadaptable(placeholder));
    }
    let names: BTreeSet<&str> = leaves
        .iter()
        .map(|leaf| match leaf {
            Value::Bool(_) => "bool",
            Value::Number(number) if integer(number).is_some() => "int",
            Value::Number(_) => "float",
            _ => "str",
        })
        .collect();
    if names.len() > 1 {
        let names: Vec<&str> = names.into_iter().collect();
        return Err(QueryError::Failed(format!(
            "cannot dump lists of mixed types; got: {}",
            names.join(", ")
        )));
    }
    Ok(match names.first() {
        Some(&"bool") => Type::BOOL_ARRAY,
        Some(&"float") => Type::FLOAT8_ARRAY,
        Some(&"int") => {
            // A negative bound reaches one further than a positive one.
            let widest = leaves
                .iter()
                .filter_map(|leaf| integer(leaf.as_number()?))
                .map(|value| if value < 0 { -value - 1 } else { value })
                .max();
            integer_type(widest.unwrap_or(0)).1
        }
        Some(_) if placeholder == Placeholder::Binary => Type::TEXT_ARRAY,
        _ => Type::UNKNOWN,
    })
}

fn flatten<'a>(items: &'a [Value], leaves: &mut Vec<&'a Value>) {
    for item in items {
        match item {
            Value::Null => {}
            Value::Array(items) => flatten(items, leaves),
            leaf => leaves.push(leaf),
        }
    }
}

/// PostgreSQL's array input text.
fn write_array(
    items: &[Value],
    placeholder: Placeholder,
    output: &mut String,
) -> Result<(), QueryError> {
    output.push('{');
    for (index, item) in items.iter().enumerate() {
        if index > 0 {
            output.push(',');
        }
        match item {
            Value::Null => output.push_str("NULL"),
            Value::Array(items) => write_array(items, placeholder, output)?,
            item => {
                let text = scalar(item, placeholder)?;
                let quoted = text.is_empty()
                    || text.eq_ignore_ascii_case("null")
                    || text.contains(['"', '{', '}', ',', '\\'])
                    || text.contains([' ', '\t', '\n', '\r', '\x0b', '\x0c']);
                if quoted {
                    let text = text.replace('\\', "\\\\").replace('"', "\\\"");
                    output.push_str(&format!("\"{text}\""));
                } else {
                    output.push_str(&text);
                }
            }
        }
    }
    output.push('}');
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn bound(sql: &str, values: &[Value]) -> (String, Vec<(Type, Option<String>)>) {
        let (sql, params) = bind(sql, values).unwrap_or_else(|error| panic!("{sql}: {error:?}"));
        let params = params.into_iter().map(|param| (param.ty, param.text));
        (sql, params.collect())
    }

    fn failure(sql: &str, values: &[Value]) -> String {
        match bind(sql, values) {
            Err(QueryError::Failed(message)) => message,
            other => panic!("{sql} must fail: {other:?}"),
        }
    }

    #[test]
    fn placeholders_are_read_only_when_values_are_bound() {
        assert_eq!(bound("SELECT 5 % 2, '%s'", &[]).0, "SELECT 5 % 2, '%s'");
        assert_eq!(
            bound("SELECT 5 %% %s, %t %\n%b", &[json!(1), json!(2), json!(3)]).0,
            "SELECT 5 % $1, $2 %\n$3"
        );
        let one = [json!(1)];
        for (sql, message) in [
            (
                "SELECT 1",
                "the query has 0 placeholders but 1 parameters were passed",
            ),
            (
                "SELECT %s, %s",
                "the query has 2 placeholders but 1 parameters were passed",
            ),
            (
                "SELECT %d",
                "only '%s', '%b', '%t' are allowed as placeholders, got '%d'",
            ),
            ("SELECT %(a b", "incomplete placeholder: '%(a'"),
            (
                "SELECT 5 % 2",
                "incomplete placeholder: '%'; if you want to use '%' as an operator you can \
                 double it up, i.e. use '%%'",
            ),
            (
                "SELECT %s, %(a)s",
                "positional and named placeholders cannot be mixed",
            ),
        ] {
            assert_eq!(failure(sql, &one), message, "{sql}");
        }
        assert!(matches!(
            bind("SELECT %(a)s", &one),
            Err(QueryError::Escaped(_))
        ));
    }

    #[test]
    fn values_take_the_types_psycopg_names() {
        for (value, ty, text) in [
            (json!(null), Type::UNKNOWN, None),
            (json!(true), Type::BOOL, Some("t")),
            (json!(-32768), Type::INT2, Some("-32768")),
            (json!(32768), Type::INT4, Some("32768")),
            (json!(2147483648_i64), Type::INT8, Some("2147483648")),
            (json!(u64::MAX), Type::NUMERIC, Some("18446744073709551615")),
            (json!(1.0), Type::FLOAT8, Some("1.0")),
            (json!("é"), Type::UNKNOWN, Some("é")),
            (json!([]), Type::UNKNOWN, Some("{}")),
            (json!([null]), Type::UNKNOWN, Some("{NULL}")),
            (json!([false, true]), Type::BOOL_ARRAY, Some("{f,t}")),
            (
                json!([1, null, -32768]),
                Type::INT2_ARRAY,
                Some("{1,NULL,-32768}"),
            ),
            (
                json!([[1], [32768]]),
                Type::INT4_ARRAY,
                Some("{{1},{32768}}"),
            ),
            (json!([0.5]), Type::FLOAT8_ARRAY, Some("{0.5}")),
            (
                json!(["a", "", "nUll", "b c", "q\"\\"]),
                Type::UNKNOWN,
                Some(r#"{a,"","nUll","b c","q\"\\"}"#),
            ),
        ] {
            let (_, params) = bound("%s", std::slice::from_ref(&value));
            assert_eq!(params, [(ty, text.map(str::to_owned))], "{value}");
        }
        assert_eq!(bound("%b", &[json!("x")]).1[0].0, Type::TEXT);
        assert_eq!(bound("%b", &[json!(["x"])]).1[0].0, Type::TEXT_ARRAY);
    }

    #[test]
    fn values_psycopg_cannot_send_fail_the_query() {
        for (sql, value, message) in [
            (
                "%s",
                json!({"a": 1}),
                "cannot adapt type 'dict' using placeholder '%s' (format: AUTO)",
            ),
            (
                "%t",
                json!([1, {}]),
                "cannot adapt type 'dict' using placeholder '%t' (format: TEXT)",
            ),
            (
                "%s",
                json!([1, "a", 0.5, true]),
                "cannot dump lists of mixed types; got: bool, float, int, str",
            ),
            (
                "%s",
                json!("a\0"),
                "PostgreSQL text fields cannot contain NUL (0x00) bytes",
            ),
        ] {
            assert_eq!(failure(sql, &[value]), message);
        }
    }

    #[test]
    fn a_logged_parameter_shows_its_type_and_not_its_value() {
        let (_, params) = bind("%s", &[json!("private")]).expect("bound text");
        assert_eq!(format!("{params:?}"), "[Param(unknown)]");
    }
}
