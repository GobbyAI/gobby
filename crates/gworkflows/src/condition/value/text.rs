use num_traits::ToPrimitive;

use super::container::bound;
use super::number::integer;
use super::unicode::{lowercase, uppercase};
use super::{Result, Value, ValueErrorKind, error, is_space, string, type_error};

fn strip(text: &str, name: &str, args: &[Value]) -> Result<Value> {
    let chars = match args {
        [] | [Value::None] => None,
        [Value::Str(chars)] => Some(chars),
        _ => return Err(type_error("strip expects at most one string argument")),
    };
    let remove =
        |character| chars.map_or_else(|| is_space(character), |chars| chars.contains(character));
    Ok(string(match name {
        "lstrip" => text.trim_start_matches(remove),
        "rstrip" => text.trim_end_matches(remove),
        _ => text.trim_matches(remove),
    }))
}

fn prefix_or_suffix(text: &str, args: &[Value], prefix: bool) -> Result<Value> {
    let [needle, bounds @ ..] = args else {
        return Err(type_error("string match requires a prefix or suffix"));
    };
    if bounds.len() > 2 {
        return Err(type_error("too many string match arguments"));
    }
    let len = text.chars().count();
    let offset = |value: Option<&Value>, default| match value {
        None | Some(Value::None) => Ok(default),
        Some(value) => bound(value, len),
    };
    let start = offset(bounds.first(), 0)?;
    let end = offset(bounds.get(1), len)?.min(len);
    let part = (start <= end).then(|| {
        let byte_at = |offset| {
            text.char_indices()
                .nth(offset)
                .map_or(text.len(), |(index, _)| index)
        };
        &text[byte_at(start)..byte_at(end)]
    });
    let candidates = match needle {
        Value::Tuple(values) => values.as_slice(),
        value => std::slice::from_ref(value),
    };
    for candidate in candidates {
        let Value::Str(needle) = candidate else {
            return Err(type_error("prefix or suffix must be a string"));
        };
        if part.is_some_and(|part| {
            if prefix {
                part.starts_with(needle.as_ref())
            } else {
                part.ends_with(needle.as_ref())
            }
        }) {
            return Ok(Value::Bool(true));
        }
    }
    Ok(Value::Bool(false))
}

fn split_space(mut text: &str, mut splits: usize) -> Vec<Value> {
    let mut parts = Vec::new();
    loop {
        text = text.trim_start_matches(is_space);
        if text.is_empty() {
            break;
        }
        if splits == 0 {
            parts.push(string(text));
            break;
        }
        let Some(end) = text.find(is_space) else {
            parts.push(string(text));
            break;
        };
        parts.push(string(&text[..end]));
        text = &text[end..];
        splits -= 1;
    }
    parts
}

fn split(text: &str, args: &[Value]) -> Result<Value> {
    if args.len() > 2 {
        return Err(type_error("too many split arguments"));
    }
    let maxsplit = match args.get(1) {
        None => -1,
        Some(value) => integer(value)
            .ok_or_else(|| type_error("split limit must be an integer"))?
            .to_isize()
            .ok_or_else(|| error(ValueErrorKind::OverflowError, "split limit is out of range"))?,
    };
    let splits = usize::try_from(maxsplit).unwrap_or(usize::MAX);
    Ok(Value::List(match args.first() {
        None | Some(Value::None) => split_space(text, splits),
        Some(Value::Str(sep)) if sep.is_empty() => {
            return Err(error(
                ValueErrorKind::ValueError,
                "split separator is empty",
            ));
        }
        Some(Value::Str(sep)) => text
            .splitn(splits.saturating_add(1), sep.as_ref())
            .map(string)
            .collect(),
        _ => return Err(type_error("split separator must be a string or None")),
    }))
}

fn partition(text: &str, args: &[Value], reverse: bool) -> Result<Value> {
    let [Value::Str(sep)] = args else {
        return Err(type_error("partition expects a string separator"));
    };
    if sep.is_empty() {
        return Err(error(
            ValueErrorKind::ValueError,
            "partition separator is empty",
        ));
    }
    let sep = sep.as_ref();
    let found = if reverse {
        text.rfind(sep)
    } else {
        text.find(sep)
    };
    let parts = match found {
        Some(index) => [&text[..index], sep, &text[index + sep.len()..]],
        None if reverse => ["", "", text],
        None => [text, "", ""],
    };
    Ok(Value::Tuple(parts.into_iter().map(string).collect()))
}

pub(super) fn call_method(text: &str, name: &str, args: &[Value]) -> Result<Value> {
    match name {
        "strip" | "lstrip" | "rstrip" => strip(text, name, args),
        "startswith" | "endswith" => prefix_or_suffix(text, args, name == "startswith"),
        "lower" if args.is_empty() => Ok(string(lowercase(text))),
        "upper" if args.is_empty() => Ok(string(uppercase(text))),
        "lower" | "upper" => Err(type_error("string case method takes no arguments")),
        "split" => split(text, args),
        "partition" | "rpartition" => partition(text, args, name == "rpartition"),
        _ => Err(error(
            ValueErrorKind::Unsupported,
            "method is not supported",
        )),
    }
}
