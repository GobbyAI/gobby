use std::sync::Arc;

use num_bigint::BigInt;
use num_traits::ToPrimitive;

use super::number::{decimal_integer, integer};
use super::unicode::{decimal, is_space};
use super::{Builtin, Dict, Result, Value, ValueErrorKind, error, int, string, truthy, type_error};

// CPython's default decimal conversion limit (non-power-of-two bases).
pub(super) const MAX_STRING_DIGITS: usize = 4_300;

impl Builtin {
    pub fn name(self) -> &'static str {
        match self {
            Self::Len => "len",
            Self::Bool => "bool",
            Self::Str => "str",
            Self::Int => "int",
            Self::List => "list",
            Self::Dict => "dict",
            Self::Any => "any",
            Self::All => "all",
            Self::Isinstance => "isinstance",
        }
    }

    pub(super) fn is_type(self) -> bool {
        matches!(
            self,
            Self::Bool | Self::Str | Self::Int | Self::List | Self::Dict
        )
    }
}

pub fn call_builtin(
    builtin: Builtin,
    args: Vec<Value>,
    keywords: Vec<(Arc<str>, Value)>,
) -> Result<Value> {
    match builtin {
        Builtin::Int => return int_builtin(args, keywords),
        Builtin::Dict => return dict_builtin(args, keywords),
        Builtin::Str => return str_builtin(args, keywords),
        Builtin::Any | Builtin::All => {
            return Err(error(
                ValueErrorKind::Unsupported,
                "builtin is handled by the evaluator",
            ));
        }
        _ if !keywords.is_empty() => return Err(type_error("builtin does not accept keywords")),
        _ => {}
    }
    match (builtin, args.as_slice()) {
        (Builtin::Len, [value]) => length(value).map(int),
        (Builtin::Bool, []) => Ok(Value::Bool(false)),
        (Builtin::Bool, [value]) => Ok(Value::Bool(truthy(value))),
        (Builtin::List, []) => Ok(Value::List(Vec::new())),
        (Builtin::List, [_]) => args
            .into_iter()
            .next()
            .expect("one argument")
            .into_iter_values()
            .map(Value::List),
        (Builtin::Isinstance, [value, class]) => isinstance(value, class).map(Value::Bool),
        _ => Err(type_error("invalid builtin arguments")),
    }
}

fn length(value: &Value) -> Result<usize> {
    match value {
        Value::Str(value) => Ok(value.chars().count()),
        Value::Bytes(value) => Ok(value.len()),
        Value::List(value) | Value::Tuple(value) => Ok(value.len()),
        Value::Dict(value) => Ok(value.len()),
        Value::View(value) => Ok(value.len()),
        _ => Err(type_error("value has no length")),
    }
}

fn isinstance(value: &Value, class: &Value) -> Result<bool> {
    if let Value::Tuple(classes) = class {
        for class in classes {
            if isinstance(value, class)? {
                return Ok(true);
            }
        }
        return Ok(false);
    }
    let Value::Builtin(class) = class else {
        return Err(type_error("isinstance expects a type or tuple of types"));
    };
    if !class.is_type() {
        return Err(type_error("isinstance expects a type or tuple of types"));
    }
    Ok(matches!(
        (value, class),
        (Value::Bool(_), Builtin::Bool | Builtin::Int)
            | (Value::Int(_), Builtin::Int)
            | (Value::Str(_), Builtin::Str)
            | (Value::List(_), Builtin::List)
            | (Value::Dict(_), Builtin::Dict)
    ))
}

fn dict_builtin(args: Vec<Value>, keywords: Vec<(Arc<str>, Value)>) -> Result<Value> {
    if args.len() > 1 {
        return Err(type_error("dict expects at most one positional argument"));
    }
    let mut dict = match args.into_iter().next() {
        Some(Value::Dict(dict)) => dict,
        Some(source) => {
            let mut dict = Dict::new();
            for pair in source.into_iter_values()? {
                let pair = pair.into_iter_values()?;
                let [key, value] = <[Value; 2]>::try_from(pair).map_err(|_| {
                    error(
                        ValueErrorKind::ValueError,
                        "dictionary entry must have two items",
                    )
                })?;
                dict.insert(key, value)?;
            }
            dict
        }
        None => Dict::new(),
    };
    for (key, value) in keywords {
        dict.insert(Value::Str(key), value)?;
    }
    Ok(Value::Dict(dict))
}

fn str_builtin(args: Vec<Value>, keywords: Vec<(Arc<str>, Value)>) -> Result<Value> {
    let invalid = || type_error("invalid string conversion arguments");
    if args.len() > 3 {
        return Err(invalid());
    }
    let mut bound = [None, None, None];
    for (slot, value) in bound.iter_mut().zip(args) {
        *slot = Some(value);
    }
    for (key, value) in keywords {
        let slot = match key.as_ref() {
            "object" => &mut bound[0],
            "encoding" => &mut bound[1],
            "errors" => &mut bound[2],
            _ => return Err(invalid()),
        };
        if slot.replace(value).is_some() {
            return Err(invalid());
        }
    }
    let [object, encoding, errors] = bound;
    if [&encoding, &errors].into_iter().any(|value| {
        value
            .as_ref()
            .is_some_and(|value| !matches!(value, Value::Str(_)))
    }) {
        return Err(invalid());
    }
    match object {
        None => Ok(string("")),
        Some(Value::Bytes(_)) if encoding.is_some() || errors.is_some() => Err(error(
            ValueErrorKind::Unsupported,
            "string codec conversion is not supported",
        )),
        Some(_) if encoding.is_some() || errors.is_some() => Err(invalid()),
        Some(value) => super::format::str_value(&value).map(string),
    }
}

fn int_builtin(args: Vec<Value>, keywords: Vec<(Arc<str>, Value)>) -> Result<Value> {
    let (value, base) = match (args.as_slice(), keywords.as_slice()) {
        ([], []) => return Ok(int(0)),
        ([value], []) => (value, None),
        ([value, base], []) => (value, Some(base)),
        ([value], [(name, base)]) if name.as_ref() == "base" => (value, Some(base)),
        _ => return Err(type_error("invalid integer conversion arguments")),
    };
    let radix = base
        .map(|value| {
            integer(value)
                .ok_or_else(|| type_error("integer base must be an integer"))?
                .to_u32()
                .filter(|value| *value == 0 || (2..=36).contains(value))
                .ok_or_else(|| {
                    error(
                        ValueErrorKind::ValueError,
                        "integer base must be zero or between 2 and 36",
                    )
                })
        })
        .transpose()?
        .unwrap_or(10);
    match value {
        Value::Str(value) => parse_integer(value, radix).map(int),
        Value::Bytes(bytes) if bytes.is_ascii() => parse_integer(
            std::str::from_utf8(bytes).expect("ASCII bytes are valid UTF-8"),
            radix,
        )
        .map(int),
        Value::Bytes(_) => Err(error(ValueErrorKind::ValueError, "invalid integer literal")),
        value if base.is_none() => decimal_integer(value).map(int),
        _ => Err(type_error("explicit integer base requires text or bytes")),
    }
}

fn parse_integer(text: &str, base: u32) -> Result<BigInt> {
    let invalid = || error(ValueErrorKind::ValueError, "invalid integer literal");
    let text = text.trim_matches(|character| {
        is_space(character) && !('\u{1c}'..='\u{1f}').contains(&character)
    });
    let negative = text.starts_with('-');
    let mut text = text.strip_prefix(['+', '-']).unwrap_or(text);
    let zero_bytes = text
        .chars()
        .next()
        .filter(|&value| decimal(value) == Some(0))
        .map(char::len_utf8);
    let prefix_base = match zero_bytes.and_then(|offset| text.as_bytes().get(offset)) {
        Some(b'b' | b'B') => Some(2),
        Some(b'o' | b'O') => Some(8),
        Some(b'x' | b'X') => Some(16),
        _ => None,
    };
    let prefixed_base = prefix_base.filter(|&prefix| base == 0 || base == prefix);
    if prefixed_base.is_some()
        && let Some(zero_bytes) = zero_bytes
    {
        text = &text[zero_bytes + 1..];
        text = text.strip_prefix('_').unwrap_or(text);
    }
    let radix = prefixed_base.unwrap_or(if base == 0 { 10 } else { base });
    let mut digits = Vec::with_capacity(text.len());
    let mut previous_digit = false;
    for character in text.chars() {
        if character == '_' && previous_digit {
            previous_digit = false;
            continue;
        }
        let digit = character
            .to_digit(36)
            .or_else(|| decimal(character))
            .filter(|&digit| digit < radix)
            .ok_or_else(invalid)?;
        digits.push(digit as u8);
        previous_digit = true;
    }
    if !previous_digit
        || (base == 0
            && prefixed_base.is_none()
            && digits[0] == 0
            && digits.iter().any(|&digit| digit != 0))
    {
        return Err(invalid());
    }
    if !radix.is_power_of_two() && digits.len() > MAX_STRING_DIGITS {
        return Err(error(
            ValueErrorKind::ValueError,
            "integer digit limit exceeded",
        ));
    }
    let value =
        BigInt::from_radix_be(num_bigint::Sign::Plus, &digits, radix).ok_or_else(invalid)?;
    Ok(if negative { -value } else { value })
}
