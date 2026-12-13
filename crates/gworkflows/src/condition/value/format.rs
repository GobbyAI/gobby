use std::fmt::Write;
use std::iter::Peekable;
use std::str::Chars;

use gobby_core::json::python_float_repr;
use num_bigint::BigInt;
use num_traits::ToPrimitive;

use super::builtin::MAX_STRING_DIGITS;
use super::number::{decimal_integer, integer};
use super::unicode::is_printable;
use super::{OpaqueKind, Result, Value, ValueErrorKind, error, string, type_error};

pub(crate) fn str_value(value: &Value) -> Result<String> {
    match value {
        Value::Str(text) => Ok(text.to_string()),
        value => repr(value),
    }
}

pub(crate) fn repr(value: &Value) -> Result<String> {
    let mut output = String::new();
    write_repr(&mut output, value)?;
    Ok(output)
}

fn decimal_repr(value: &BigInt) -> Result<String> {
    let text = value.to_string();
    if text.trim_start_matches('-').len() > MAX_STRING_DIGITS {
        return Err(error(
            ValueErrorKind::ValueError,
            "integer digit limit exceeded",
        ));
    }
    Ok(text)
}

fn write_repr(output: &mut String, value: &Value) -> Result<()> {
    match value {
        Value::None => output.push_str("None"),
        Value::Bool(value) => output.push_str(if *value { "True" } else { "False" }),
        Value::Int(value) => output.push_str(&decimal_repr(value)?),
        Value::Float(value) => output.push_str(&python_float_repr(*value)),
        Value::Complex { re, im } => write_complex(output, *re, *im),
        Value::Str(value) => write_quoted(
            output,
            value.chars(),
            value.contains('\''),
            value.contains('"'),
            false,
        ),
        Value::Bytes(value) => {
            output.push('b');
            write_quoted(
                output,
                value.iter().copied().map(char::from),
                value.contains(&b'\''),
                value.contains(&b'"'),
                true,
            );
        }
        Value::List(values) => {
            output.push('[');
            write_values(output, values.iter())?;
            output.push(']');
        }
        Value::Tuple(values) => {
            output.push('(');
            write_values(output, values.iter())?;
            if values.len() == 1 {
                output.push(',');
            }
            output.push(')');
        }
        Value::Dict(dict) => {
            output.push('{');
            for (index, (key, value)) in dict.iter().enumerate() {
                if index > 0 {
                    output.push_str(", ");
                }
                write_repr(output, key)?;
                output.push_str(": ");
                write_repr(output, value)?;
            }
            output.push('}');
        }
        Value::View(view) => {
            output.push_str(view.kind().name());
            output.push_str("([");
            for (index, value) in view.values().enumerate() {
                if index > 0 {
                    output.push_str(", ");
                }
                write_repr(output, &value)?;
            }
            output.push_str("])");
        }
        Value::Builtin(builtin) => {
            if builtin.is_type() {
                let _ = write!(output, "<class '{}'>", builtin.name());
            } else {
                let _ = write!(output, "<built-in function {}>", builtin.name());
            }
        }
        Value::Helper(_) => output.push_str("<function>"),
        Value::Opaque(OpaqueKind::Generator(_)) => output.push_str("<generator object>"),
        Value::Opaque(OpaqueKind::BoundMethod(_)) => output.push_str("<bound method>"),
    }
    Ok(())
}

fn write_values<'a>(output: &mut String, values: impl Iterator<Item = &'a Value>) -> Result<()> {
    for (index, item) in values.enumerate() {
        if index > 0 {
            output.push_str(", ");
        }
        write_repr(output, item)?;
    }
    Ok(())
}

fn write_complex(output: &mut String, real: f64, imag: f64) {
    let imag_text = python_float_repr(imag);
    if real == 0.0 && !real.is_sign_negative() {
        output.push_str(imag_text.strip_suffix(".0").unwrap_or(&imag_text));
        output.push('j');
        return;
    }
    let real_text = python_float_repr(real);
    output.push('(');
    output.push_str(real_text.strip_suffix(".0").unwrap_or(&real_text));
    if !imag.is_sign_negative() || imag.is_nan() {
        output.push('+');
    }
    output.push_str(imag_text.strip_suffix(".0").unwrap_or(&imag_text));
    output.push_str("j)");
}

fn write_quoted(
    output: &mut String,
    characters: impl Iterator<Item = char>,
    single_quote: bool,
    double_quote: bool,
    bytes: bool,
) {
    let quote = if single_quote && !double_quote {
        '"'
    } else {
        '\''
    };
    output.push(quote);
    for character in characters {
        match character {
            '\\' => output.push_str("\\\\"),
            '\t' => output.push_str("\\t"),
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            character if character == quote => {
                output.push('\\');
                output.push(character);
            }
            character
                if (!bytes && is_printable(character)) || (' '..='~').contains(&character) =>
            {
                output.push(character);
            }
            character => {
                let _ = match u32::from(character) {
                    code @ 0..=0xff => write!(output, "\\x{code:02x}"),
                    code @ 0x100..=0xffff => write!(output, "\\u{code:04x}"),
                    code => write!(output, "\\U{code:08x}"),
                };
            }
        }
    }
    output.push(quote);
}

struct FormatArgs<'a> {
    value: &'a Value,
    positional: &'a [Value],
    index: usize,
}

impl<'a> FormatArgs<'a> {
    fn new(value: &'a Value) -> Self {
        let positional = match value {
            Value::Tuple(values) => values.as_slice(),
            value => std::slice::from_ref(value),
        };
        Self {
            value,
            positional,
            index: 0,
        }
    }

    fn next(&mut self) -> Result<&'a Value> {
        let value = self
            .positional
            .get(self.index)
            .ok_or_else(|| type_error("not enough format arguments"))?;
        self.index += 1;
        Ok(value)
    }

    fn mapping_value(&mut self, key: String) -> Result<&'a Value> {
        let Value::Dict(dict) = self.value else {
            return Err(type_error("format requires a mapping"));
        };
        self.index = self.positional.len();
        dict.get(&string(key))?
            .ok_or_else(|| error(ValueErrorKind::KeyError, "format key is absent"))
    }
}

#[derive(Default)]
struct Flags {
    left: bool,
    plus: bool,
    space: bool,
    zero: bool,
}

fn flags(chars: &mut Peekable<Chars<'_>>) -> Flags {
    let mut flags = Flags::default();
    loop {
        match chars.peek() {
            Some('-') => flags.left = true,
            Some('+') => flags.plus = true,
            Some(' ') => flags.space = true,
            Some('0') => flags.zero = true,
            Some('#') => {}
            _ => break,
        }
        chars.next();
    }
    flags
}

fn mapping_key(chars: &mut Peekable<Chars<'_>>) -> Result<Option<String>> {
    if chars.next_if_eq(&'(').is_none() {
        return Ok(None);
    }
    let mut depth = 1_usize;
    let mut key = String::new();
    for character in chars {
        match character {
            '(' => depth += 1,
            ')' => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            return Ok(Some(key));
        }
        key.push(character);
    }
    Err(error(ValueErrorKind::ValueError, "incomplete format key"))
}

fn field_width(
    chars: &mut Peekable<Chars<'_>>,
    args: &mut FormatArgs<'_>,
    keyed: bool,
    precision: bool,
) -> Result<isize> {
    if chars.next_if_eq(&'*').is_some() {
        if keyed {
            return Err(type_error(
                "mapping format does not have positional width or precision",
            ));
        }
        return integer(args.next()?)
            .ok_or_else(|| type_error("format width expects an integer"))?
            .to_isize()
            .filter(|&value| !precision || i32::try_from(value).is_ok())
            .ok_or_else(|| {
                error(
                    ValueErrorKind::OverflowError,
                    "format argument is out of range",
                )
            });
    }
    let mut width = 0_isize;
    while let Some(digit) = chars.next_if(char::is_ascii_digit) {
        width = width
            .checked_mul(10)
            .and_then(|width| width.checked_add((digit as u8 - b'0') as isize))
            .filter(|&value| !precision || value <= i32::MAX as isize)
            .ok_or_else(|| error(ValueErrorKind::ValueError, "format field is out of range"))?;
    }
    Ok(width)
}

fn reserve(output: &mut String, padding: usize, text: usize) -> Result<()> {
    let overflow = || {
        error(
            ValueErrorKind::OverflowError,
            "formatted result is too large",
        )
    };
    let size = padding.checked_add(text).ok_or_else(overflow)?;
    output.try_reserve(size).map_err(|_| overflow())
}

fn emit(
    output: &mut String,
    conversion: char,
    value: &Value,
    flags: Flags,
    width: isize,
    precision: Option<usize>,
) -> Result<()> {
    let left = flags.left || width < 0;
    let width = width.unsigned_abs();
    if matches!(conversion, 's' | 'r') {
        let mut text = if conversion == 's' {
            str_value(value)?
        } else {
            repr(value)?
        };
        if let Some(precision) = precision
            && let Some((end, _)) = text.char_indices().nth(precision)
        {
            text.truncate(end);
        }
        let pad = width.saturating_sub(text.chars().count());
        reserve(output, pad, text.len())?;
        if !left {
            output.extend(std::iter::repeat_n(' ', pad));
        }
        output.push_str(&text);
        if left {
            output.extend(std::iter::repeat_n(' ', pad));
        }
        return Ok(());
    }

    let text = decimal_repr(&decimal_integer(value)?)?;
    let (sign, digits) = match text.strip_prefix('-') {
        Some(digits) => ("-", digits),
        None if flags.plus => ("+", text.as_str()),
        None if flags.space => (" ", text.as_str()),
        None => ("", text.as_str()),
    };
    let zeros = precision.unwrap_or(0).saturating_sub(digits.len());
    let padding = width.saturating_sub(sign.len() + digits.len() + zeros);
    reserve(output, padding + zeros, sign.len() + digits.len())?;
    if !left && !flags.zero {
        output.extend(std::iter::repeat_n(' ', padding));
    }
    output.push_str(sign);
    output.extend(std::iter::repeat_n(
        '0',
        zeros + if !left && flags.zero { padding } else { 0 },
    ));
    output.push_str(digits);
    if left {
        output.extend(std::iter::repeat_n(' ', padding));
    }
    Ok(())
}

pub(super) fn percent(template: &str, value: &Value) -> Result<String> {
    let mut output = String::with_capacity(template.len());
    let mut chars = template.chars().peekable();
    let mut args = FormatArgs::new(value);
    while let Some(character) = chars.next() {
        if character != '%' || chars.next_if_eq(&'%').is_some() {
            output.push(character);
            continue;
        }
        let key = mapping_key(&mut chars)?;
        let keyed = key.is_some();
        let mapped = key.map(|key| args.mapping_value(key)).transpose()?;
        let flags = flags(&mut chars);
        let width = field_width(&mut chars, &mut args, keyed, false)?;
        let precision = if chars.next_if_eq(&'.').is_some() {
            Some(field_width(&mut chars, &mut args, keyed, true)?.max(0) as usize)
        } else {
            None
        };
        chars.next_if(|character| matches!(character, 'h' | 'l' | 'L'));
        let conversion = chars
            .next()
            .ok_or_else(|| error(ValueErrorKind::ValueError, "incomplete format"))?;
        if !matches!(conversion, 's' | 'r' | 'd' | 'i') {
            return Err(error(
                ValueErrorKind::Unsupported,
                "format conversion is not supported",
            ));
        }
        let value = match mapped {
            Some(value) => value,
            None => args.next()?,
        };
        emit(&mut output, conversion, value, flags, width, precision)?;
    }
    if args.index != args.positional.len()
        && !matches!(value, Value::Dict(_) | Value::List(_) | Value::Bytes(_))
    {
        return Err(type_error("unused format arguments"));
    }
    Ok(output)
}
