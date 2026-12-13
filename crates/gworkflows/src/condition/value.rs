//! Python values and operations admitted by the condition language.

mod builtin;
mod container;
mod format;
mod json;
mod number;
mod text;
mod unicode;

use std::cmp::Ordering;
use std::fmt;
use std::sync::Arc;

use num_bigint::BigInt;

pub use builtin::call_builtin;
pub use container::{Dict, DictView, attribute, call_method, contains, subscript};
pub(crate) use container::{contains_equal, require_hashable};
pub(crate) use format::{repr, str_value};
pub use number::{add, floordiv, modulo, neg, pos, sub};
pub(crate) use unicode::{decimal, is_space};

#[derive(Clone)]
pub enum Value {
    None,
    Bool(bool),
    Int(BigInt),
    Float(f64),
    Complex { re: f64, im: f64 },
    Str(Arc<str>),
    Bytes(Arc<[u8]>),
    List(Vec<Value>),
    Tuple(Vec<Value>),
    Dict(Dict),
    View(DictView),
    Builtin(Builtin),
    Helper(Arc<str>),
    Opaque(OpaqueKind),
}

impl fmt::Debug for Value {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.kind_name())
    }
}

impl Value {
    fn kind_name(&self) -> &'static str {
        match self {
            Self::None => "None",
            Self::Bool(_) => "Bool",
            Self::Int(_) => "Int",
            Self::Float(_) => "Float",
            Self::Complex { .. } => "Complex",
            Self::Str(_) => "Str",
            Self::Bytes(_) => "Bytes",
            Self::List(_) => "List",
            Self::Tuple(_) => "Tuple",
            Self::Dict(_) => "Dict",
            Self::View(_) => "View",
            Self::Builtin(_) => "Builtin",
            Self::Helper(_) => "Helper",
            Self::Opaque(_) => "Opaque",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Builtin {
    Len,
    Bool,
    Str,
    Int,
    List,
    Dict,
    Any,
    All,
    Isinstance,
}

/// Identity markers survive a clone without exposing evaluator state.
#[derive(Clone, Debug)]
pub enum OpaqueKind {
    Generator(Arc<()>),
    BoundMethod(Arc<()>),
}

impl OpaqueKind {
    pub fn generator() -> Self {
        Self::Generator(Arc::new(()))
    }

    pub fn bound_method() -> Self {
        Self::BoundMethod(Arc::new(()))
    }

    fn same_identity(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Generator(a), Self::Generator(b))
            | (Self::BoundMethod(a), Self::BoundMethod(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValueErrorKind {
    TypeError,
    KeyError,
    IndexError,
    ValueError,
    ZeroDivisionError,
    OverflowError,
    Unsupported,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ValueError {
    pub kind: ValueErrorKind,
    pub reason: &'static str,
}

impl fmt::Display for ValueError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.reason)
    }
}

impl std::error::Error for ValueError {}

type Result<T> = std::result::Result<T, ValueError>;

pub(super) fn error(kind: ValueErrorKind, reason: &'static str) -> ValueError {
    ValueError { kind, reason }
}

fn type_error(reason: &'static str) -> ValueError {
    error(ValueErrorKind::TypeError, reason)
}

fn int(value: impl Into<BigInt>) -> Value {
    Value::Int(value.into())
}

fn string(value: impl Into<Arc<str>>) -> Value {
    Value::Str(value.into())
}

pub fn truthy(value: &Value) -> bool {
    match value {
        Value::None => false,
        Value::Bool(value) => *value,
        Value::Int(value) => value.sign() != num_bigint::Sign::NoSign,
        Value::Float(value) => *value != 0.0,
        Value::Complex { re, im } => *re != 0.0 || *im != 0.0,
        Value::Str(value) => !value.is_empty(),
        Value::Bytes(value) => !value.is_empty(),
        Value::List(value) | Value::Tuple(value) => !value.is_empty(),
        Value::Dict(value) => !value.is_empty(),
        Value::View(value) => !value.is_empty(),
        Value::Builtin(_) | Value::Helper(_) | Value::Opaque(_) => true,
    }
}

pub fn r#not(value: &Value) -> Value {
    Value::Bool(!truthy(value))
}

pub fn py_eq(a: &Value, b: &Value) -> Result<bool> {
    if let Some(equal) = number::equal(a, b) {
        return Ok(equal);
    }
    Ok(match (a, b) {
        (Value::None, Value::None) => true,
        (Value::Str(a), Value::Str(b)) => a == b,
        (Value::Bytes(a), Value::Bytes(b)) => a == b,
        (Value::List(a), Value::List(b)) | (Value::Tuple(a), Value::Tuple(b)) => {
            if a.len() != b.len() {
                return Ok(false);
            }
            for (a, b) in a.iter().zip(b) {
                if !element_eq(a, b)? {
                    return Ok(false);
                }
            }
            true
        }
        (Value::Dict(a), Value::Dict(b)) => return a.equal(b),
        (Value::View(a), Value::View(b)) => return a.equal(b),
        (Value::Builtin(a), Value::Builtin(b)) => a == b,
        (Value::Helper(a), Value::Helper(b)) => a == b,
        (Value::Opaque(a), Value::Opaque(b)) => a.same_identity(b),
        _ => false,
    })
}

fn element_eq(a: &Value, b: &Value) -> Result<bool> {
    if std::ptr::eq(a, b) {
        Ok(true)
    } else {
        py_eq(a, b)
    }
}

/// Approximation: only the singleton values and the CPython small-int cache.
pub fn is_identical(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::None, Value::None) => true,
        (Value::Bool(a), Value::Bool(b)) => a == b,
        (Value::Int(a), Value::Int(b)) => {
            use num_traits::ToPrimitive;
            a == b && a.to_i32().is_some_and(|a| (-5..=256).contains(&a))
        }
        _ => false,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CmpOp {
    Lt,
    Le,
    Gt,
    Ge,
}

impl CmpOp {
    fn accepts(self, result: Ordering) -> bool {
        match self {
            Self::Lt => result.is_lt(),
            Self::Le => result.is_le(),
            Self::Gt => result.is_gt(),
            Self::Ge => result.is_ge(),
        }
    }
}

pub fn compare(op: CmpOp, a: &Value, b: &Value) -> Result<bool> {
    if let Some(order) = number::real_order(a, b) {
        return Ok(order.is_some_and(|order| op.accepts(order)));
    }
    match (a, b) {
        (Value::Str(a), Value::Str(b)) => Ok(op.accepts(a.cmp(b))),
        (Value::Bytes(a), Value::Bytes(b)) => Ok(op.accepts(a.cmp(b))),
        (Value::List(a), Value::List(b)) | (Value::Tuple(a), Value::Tuple(b)) => {
            for (a, b) in a.iter().zip(b) {
                if !element_eq(a, b)? {
                    return compare(op, a, b);
                }
            }
            Ok(op.accepts(a.len().cmp(&b.len())))
        }
        (Value::View(a), Value::View(b)) => a.compare(op, b),
        _ => Err(type_error("values do not support ordering")),
    }
}

#[cfg(test)]
#[path = "value/tests.rs"]
mod tests;
