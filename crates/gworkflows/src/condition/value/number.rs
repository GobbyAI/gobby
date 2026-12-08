use std::borrow::Cow;
use std::cmp::Ordering;

use num_bigint::BigInt;
use num_integer::Integer;
use num_traits::{FromPrimitive, ToPrimitive, Zero};

use super::{Result, Value, ValueErrorKind, error, int, type_error};

pub(super) fn integer(value: &Value) -> Option<Cow<'_, BigInt>> {
    match value {
        Value::Bool(value) => Some(Cow::Owned(BigInt::from(u8::from(*value)))),
        Value::Int(value) => Some(Cow::Borrowed(value)),
        _ => None,
    }
}

pub(super) fn decimal_integer(value: &Value) -> Result<BigInt> {
    if let Some(value) = integer(value) {
        return Ok(value.into_owned());
    }
    match value {
        Value::Float(value) if value.is_nan() => Err(error(
            ValueErrorKind::ValueError,
            "cannot convert NaN to integer",
        )),
        Value::Float(value) => BigInt::from_f64(*value).ok_or_else(|| {
            error(
                ValueErrorKind::OverflowError,
                "cannot convert infinity to integer",
            )
        }),
        _ => Err(type_error("expected a real number")),
    }
}

fn int_order(a: &BigInt, b: f64) -> Option<Ordering> {
    if b.is_nan() {
        return None;
    }
    if let Some(truncated) = BigInt::from_f64(b) {
        return Some(a.cmp(&truncated).then_with(|| {
            // Equal to the truncation. The fraction is compared without converting a.
            if b.fract() > 0.0 {
                Ordering::Less
            } else if b.fract() < 0.0 {
                Ordering::Greater
            } else {
                Ordering::Equal
            }
        }));
    }
    Some(if b.is_sign_positive() {
        Ordering::Less
    } else {
        Ordering::Greater
    })
}

pub(super) fn real_order(a: &Value, b: &Value) -> Option<Option<Ordering>> {
    match (a, b) {
        (Value::Float(a), Value::Float(b)) => Some(a.partial_cmp(b)),
        (Value::Float(a), b) => Some(int_order(integer(b)?.as_ref(), *a).map(Ordering::reverse)),
        (a, Value::Float(b)) => Some(int_order(integer(a)?.as_ref(), *b)),
        (a, b) => Some(Some(integer(a)?.cmp(&integer(b)?))),
    }
}

pub(super) fn equal(a: &Value, b: &Value) -> Option<bool> {
    match (a, b) {
        (Value::Complex { re: ar, im: ai }, Value::Complex { re: br, im: bi }) => {
            Some(ar == br && ai == bi)
        }
        (Value::Complex { re, im }, other) | (other, Value::Complex { re, im }) => {
            let order = real_order(&Value::Float(*re), other)?;
            Some(*im == 0.0 && order == Some(Ordering::Equal))
        }
        _ => real_order(a, b).map(|order| order == Some(Ordering::Equal)),
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) enum NumericKey {
    Int(BigInt),
    Float(u64),
    Complex(u64, u64),
}

fn float_key(value: f64) -> Option<NumericKey> {
    if value.is_nan() {
        return None;
    }
    if value.fract() == 0.0
        && let Some(integer) = BigInt::from_f64(value)
    {
        return Some(NumericKey::Int(integer));
    }
    Some(NumericKey::Float(value.to_bits()))
}

pub(super) fn numeric_key(value: &Value) -> Option<NumericKey> {
    match value {
        Value::Float(value) => float_key(*value),
        Value::Complex { re, im } if *im == 0.0 => float_key(*re),
        Value::Complex { re, im } if !re.is_nan() && !im.is_nan() => {
            let real = if *re == 0.0 { 0 } else { re.to_bits() };
            Some(NumericKey::Complex(real, im.to_bits()))
        }
        _ => integer(value).map(|value| NumericKey::Int(value.into_owned())),
    }
}

fn real_to_float(value: &Value) -> Result<f64> {
    if let Value::Float(value) = value {
        return Ok(*value);
    }
    integer(value)
        .ok_or_else(|| type_error("expected a number"))?
        .to_f64()
        .filter(|value| value.is_finite())
        .ok_or_else(|| {
            error(
                ValueErrorKind::OverflowError,
                "integer is too large for a float",
            )
        })
}

fn is_real(value: &Value) -> bool {
    matches!(value, Value::Bool(_) | Value::Int(_) | Value::Float(_))
}

pub fn pos(value: &Value) -> Result<Value> {
    match value {
        Value::Bool(value) => Ok(int(u8::from(*value))),
        Value::Int(_) | Value::Float(_) | Value::Complex { .. } => Ok(value.clone()),
        _ => Err(type_error("unary plus expects a number")),
    }
}

pub fn neg(value: &Value) -> Result<Value> {
    match value {
        Value::Float(value) => Ok(Value::Float(-value)),
        Value::Complex { re, im } => Ok(Value::Complex { re: -re, im: -im }),
        other => integer(other)
            .map(|value| int(-value.into_owned()))
            .ok_or_else(|| type_error("unary minus expects a number")),
    }
}

pub fn add(a: &Value, b: &Value) -> Result<Value> {
    match (a, b) {
        (Value::Str(a), Value::Str(b)) => Ok(Value::Str(format!("{a}{b}").into())),
        (Value::Bytes(a), Value::Bytes(b)) => {
            let mut bytes = Vec::with_capacity(a.len() + b.len());
            bytes.extend_from_slice(a);
            bytes.extend_from_slice(b);
            Ok(Value::Bytes(bytes.into()))
        }
        (Value::List(a), Value::List(b)) => Ok(Value::List(a.iter().chain(b).cloned().collect())),
        (Value::Tuple(a), Value::Tuple(b)) => {
            Ok(Value::Tuple(a.iter().chain(b).cloned().collect()))
        }
        _ => sum(a, b, false),
    }
}

pub fn sub(a: &Value, b: &Value) -> Result<Value> {
    sum(a, b, true)
}

fn sum(a: &Value, b: &Value, subtract: bool) -> Result<Value> {
    if let (Some(a), Some(b)) = (integer(a), integer(b)) {
        return Ok(int(if subtract { &*a - &*b } else { &*a + &*b }));
    }
    let op: fn(f64, f64) -> f64 = if subtract { |a, b| a - b } else { |a, b| a + b };
    match (a, b) {
        (Value::Complex { re: ar, im: ai }, Value::Complex { re: br, im: bi }) => {
            Ok(Value::Complex {
                re: op(*ar, *br),
                im: op(*ai, *bi),
            })
        }
        (Value::Complex { re, im }, b) => Ok(Value::Complex {
            re: op(*re, real_to_float(b)?),
            im: *im,
        }),
        (a, Value::Complex { re, im }) => {
            let ar = real_to_float(a)?;
            Ok(Value::Complex {
                re: op(ar, *re),
                im: if subtract { -*im } else { *im },
            })
        }
        _ if is_real(a) && is_real(b) => Ok(Value::Float(op(real_to_float(a)?, real_to_float(b)?))),
        _ => Err(type_error("operands do not support arithmetic")),
    }
}

pub fn floordiv(a: &Value, b: &Value) -> Result<Value> {
    division(a, b, false)
}

pub fn modulo(a: &Value, b: &Value) -> Result<Value> {
    if let Value::Str(template) = a {
        return super::format::percent(template, b).map(super::string);
    }
    division(a, b, true)
}

fn division(a: &Value, b: &Value, remainder: bool) -> Result<Value> {
    let zero = || error(ValueErrorKind::ZeroDivisionError, "division by zero");
    if let (Some(a), Some(b)) = (integer(a), integer(b)) {
        if b.is_zero() {
            return Err(zero());
        }
        return Ok(int(if remainder {
            a.mod_floor(&b)
        } else {
            a.div_floor(&b)
        }));
    }
    if !is_real(a) || !is_real(b) {
        return Err(type_error(
            "operands do not support floor division or modulo",
        ));
    }
    let a = real_to_float(a)?;
    let b = real_to_float(b)?;
    if b == 0.0 {
        return Err(zero());
    }
    // CPython float divmod corrects the fmod remainder before rounding its quotient.
    let mut rem = a % b;
    let mut quotient = (a - rem) / b;
    if rem != 0.0 {
        if (b < 0.0) != (rem < 0.0) {
            rem += b;
            quotient -= 1.0;
        }
    } else {
        rem = 0.0_f64.copysign(b);
    }
    if remainder {
        return Ok(Value::Float(rem));
    }
    let result = if quotient == 0.0 {
        0.0_f64.copysign(a / b)
    } else {
        let floor = quotient.floor();
        if quotient - floor > 0.5 {
            floor + 1.0
        } else {
            floor
        }
    };
    Ok(Value::Float(result))
}

pub(super) fn attribute(value: &Value, name: &str) -> Option<Value> {
    match value {
        Value::Complex { re, im } => match name {
            "real" => Some(Value::Float(*re)),
            "imag" => Some(Value::Float(*im)),
            _ => None,
        },
        Value::Float(value) => match name {
            "real" => Some(Value::Float(*value)),
            "imag" => Some(Value::Float(0.0)),
            _ => None,
        },
        value => match name {
            "real" | "numerator" => integer(value).map(|number| int(number.into_owned())),
            "imag" => integer(value).map(|_| int(0)),
            "denominator" => integer(value).map(|_| int(1)),
            _ => None,
        },
    }
}
