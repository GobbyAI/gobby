use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use num_traits::ToPrimitive;

use super::number::{self, NumericKey, integer, numeric_key};
use super::{
    Builtin, CmpOp, OpaqueKind, Result, Value, ValueErrorKind, element_eq, error, int, string,
    type_error,
};

#[derive(Clone, PartialEq, Eq, Hash)]
enum Key {
    None,
    Number(NumericKey),
    Str(Arc<str>),
    Bytes(Arc<[u8]>),
    Tuple(Vec<Key>),
    Builtin(Builtin),
    Helper(Arc<str>),
    Generator(usize),
    BoundMethod(usize),
    ValuesView(usize),
}

pub(crate) fn require_hashable(value: &Value) -> Result<()> {
    key(value).map(|_| ())
}

fn key(value: &Value) -> Result<Option<Key>> {
    Ok(match value {
        Value::None => Some(Key::None),
        Value::Int(_) | Value::Bool(_) | Value::Float(_) | Value::Complex { .. } => {
            numeric_key(value).map(Key::Number)
        }
        Value::Str(value) => Some(Key::Str(value.clone())),
        Value::Bytes(value) => Some(Key::Bytes(value.clone())),
        Value::Tuple(values) => {
            // Visit all elements even if one is a NaN. A later unhashable key still errors.
            let mut keys = Vec::with_capacity(values.len());
            let mut has_nan = false;
            for value in values {
                match key(value)? {
                    Some(key) => keys.push(key),
                    None => has_nan = true,
                }
            }
            (!has_nan).then_some(Key::Tuple(keys))
        }
        Value::Builtin(value) => Some(Key::Builtin(*value)),
        Value::Helper(name) => Some(Key::Helper(name.clone())),
        Value::Opaque(OpaqueKind::Generator(id)) => Some(Key::Generator(Arc::as_ptr(id) as usize)),
        Value::Opaque(OpaqueKind::BoundMethod(id)) => {
            Some(Key::BoundMethod(Arc::as_ptr(id) as usize))
        }
        Value::View(view) if view.kind == ViewKind::Values => {
            Some(Key::ValuesView(Arc::as_ptr(&view.dict) as usize))
        }
        Value::List(_) | Value::Dict(_) | Value::View(_) => {
            return Err(type_error("dictionary key is not hashable"));
        }
    })
}

/// An insertion-ordered dictionary with Python's cross-numeric key equivalence.
#[derive(Clone, Default)]
pub struct Dict(Arc<DictEntries>);

#[derive(Clone, Default)]
struct DictEntries {
    entries: Vec<(Value, Value)>,
    positions: HashMap<Key, usize>,
}

impl fmt::Debug for Dict {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Dict")
    }
}

impl Dict {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, name: Value, value: Value) -> Result<()> {
        let key = key(&name)?;
        let dict = Arc::make_mut(&mut self.0);
        if let Some(key) = key {
            use std::collections::hash_map::Entry;
            match dict.positions.entry(key) {
                Entry::Occupied(position) => {
                    dict.entries[*position.get()].1 = value;
                    return Ok(());
                }
                Entry::Vacant(position) => {
                    position.insert(dict.entries.len());
                }
            }
        }
        dict.entries.push((name, value));
        Ok(())
    }

    pub fn get(&self, name: &Value) -> Result<Option<&Value>> {
        Ok(match key(name)? {
            Some(key) => self
                .0
                .positions
                .get(&key)
                .map(|index| &self.0.entries[*index].1),
            None => self
                .iter()
                .find_map(|(key, value)| std::ptr::eq(key, name).then_some(value)),
        })
    }

    pub fn len(&self) -> usize {
        self.0.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.entries.is_empty()
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = (&Value, &Value)> {
        self.0.entries.iter().map(|(key, value)| (key, value))
    }

    pub(super) fn equal(&self, other: &Self) -> Result<bool> {
        if Arc::ptr_eq(&self.0, &other.0) {
            return Ok(true);
        }
        if self.len() != other.len() {
            return Ok(false);
        }
        for (key, value) in self.iter() {
            let Some(found) = other.get(key)? else {
                return Ok(false);
            };
            if !element_eq(value, found)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ViewKind {
    Keys,
    Values,
    Items,
}

impl ViewKind {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Keys => "dict_keys",
            Self::Values => "dict_values",
            Self::Items => "dict_items",
        }
    }
}

/// A read-only dictionary view over the evaluated receiver.
#[derive(Clone)]
pub struct DictView {
    kind: ViewKind,
    dict: Arc<Dict>,
}

impl fmt::Debug for DictView {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("DictView")
    }
}

impl DictView {
    pub fn len(&self) -> usize {
        self.dict.len()
    }

    pub fn is_empty(&self) -> bool {
        self.dict.is_empty()
    }

    pub(super) fn kind(&self) -> ViewKind {
        self.kind
    }

    pub(super) fn values(&self) -> impl Iterator<Item = Value> + '_ {
        self.dict.iter().map(|(key, value)| match self.kind {
            ViewKind::Keys => key.clone(),
            ViewKind::Values => value.clone(),
            ViewKind::Items => Value::Tuple(vec![key.clone(), value.clone()]),
        })
    }

    fn contains(&self, item: &Value) -> Result<bool> {
        match self.kind {
            ViewKind::Keys => Ok(self.dict.get(item)?.is_some()),
            ViewKind::Values => contains_equal(self.dict.iter().map(|(_, value)| value), item),
            ViewKind::Items => match item {
                Value::Tuple(pair) if let [key, value] = pair.as_slice() => {
                    match self.dict.get(key)? {
                        Some(found) => element_eq(found, value),
                        None => Ok(false),
                    }
                }
                _ => Ok(false),
            },
        }
    }

    fn subset(&self, other: &Self) -> Result<bool> {
        if self.kind == other.kind && Arc::ptr_eq(&self.dict.0, &other.dict.0) {
            return Ok(true);
        }
        if self.len() > other.len() {
            return Ok(false);
        }
        for value in self.values() {
            if !other.contains(&value)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(super) fn equal(&self, other: &Self) -> Result<bool> {
        if Arc::ptr_eq(&self.dict, &other.dict) && self.kind == other.kind {
            return Ok(true);
        }
        Ok(self.kind != ViewKind::Values
            && other.kind != ViewKind::Values
            && self.len() == other.len()
            && self.subset(other)?)
    }

    pub(super) fn compare(&self, op: CmpOp, other: &Self) -> Result<bool> {
        if self.kind == ViewKind::Values || other.kind == ViewKind::Values {
            return Err(type_error(
                "dictionary values views do not support ordering",
            ));
        }
        match op {
            CmpOp::Lt => Ok(self.len() < other.len() && self.subset(other)?),
            CmpOp::Le => self.subset(other),
            CmpOp::Gt => Ok(self.len() > other.len() && other.subset(self)?),
            CmpOp::Ge => other.subset(self),
        }
    }
}

pub(crate) fn contains_equal<'a>(
    values: impl Iterator<Item = &'a Value>,
    item: &Value,
) -> Result<bool> {
    for value in values {
        if element_eq(value, item)? {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn contains(item: &Value, container: &Value) -> Result<bool> {
    match container {
        Value::List(values) | Value::Tuple(values) => contains_equal(values.iter(), item),
        Value::Str(text) => match item {
            Value::Str(item) => Ok(text.contains(item.as_ref())),
            _ => Err(type_error("string membership expects a string")),
        },
        Value::Bytes(bytes) => match item {
            Value::Bytes(item) => {
                Ok(item.is_empty() || bytes.windows(item.len()).any(|part| part == item.as_ref()))
            }
            _ => {
                let value = integer(item)
                    .ok_or_else(|| type_error("byte membership expects bytes or an integer"))?;
                let value = value
                    .to_u8()
                    .ok_or_else(|| error(ValueErrorKind::ValueError, "byte must be in range"))?;
                Ok(bytes.contains(&value))
            }
        },
        Value::Dict(dict) => Ok(dict.get(item)?.is_some()),
        Value::View(view) => view.contains(item),
        _ => Err(type_error("value is not iterable")),
    }
}

pub(super) fn bound(value: &Value, len: usize) -> Result<usize> {
    let value = integer(value).ok_or_else(|| type_error("index must be an integer"))?;
    Ok(if value.sign() == num_bigint::Sign::Minus {
        len.saturating_sub((-value.into_owned()).to_usize().unwrap_or(usize::MAX))
    } else {
        value.to_usize().unwrap_or(usize::MAX)
    })
}

fn index(value: &Value, len: usize) -> Result<usize> {
    let value = integer(value).ok_or_else(|| type_error("index must be an integer"))?;
    let index = if value.sign() == num_bigint::Sign::Minus {
        (-value.into_owned())
            .to_usize()
            .and_then(|offset| len.checked_sub(offset))
    } else {
        value.to_usize()
    };
    index
        .filter(|index| *index < len)
        .ok_or_else(|| error(ValueErrorKind::IndexError, "index out of range"))
}

pub fn subscript(value: &Value, key: &Value) -> Result<Value> {
    match value {
        Value::List(values) | Value::Tuple(values) => Ok(values[index(key, values.len())?].clone()),
        Value::Bytes(values) => Ok(int(values[index(key, values.len())?])),
        Value::Str(text) => {
            let position = index(key, text.chars().count())?;
            let character = text
                .chars()
                .nth(position)
                .expect("index checked against character count");
            Ok(string(character.to_string()))
        }
        Value::Dict(dict) => dict
            .get(key)?
            .cloned()
            .ok_or_else(|| error(ValueErrorKind::KeyError, "dictionary key is absent")),
        _ => Err(type_error("value does not support subscripting")),
    }
}

pub fn attribute(value: &Value, name: &str) -> Result<Value> {
    if name.starts_with("__") {
        return Err(error(
            ValueErrorKind::Unsupported,
            "dunder attribute is not allowed",
        ));
    }
    if let Value::Dict(dict) = value {
        return dict
            .get(&string(name))?
            .cloned()
            .ok_or_else(|| error(ValueErrorKind::KeyError, "dictionary key is absent"));
    }
    number::attribute(value, name)
        .ok_or_else(|| error(ValueErrorKind::Unsupported, "attribute is not supported"))
}

fn list_method(values: &[Value], name: &str, args: Vec<Value>) -> Result<Value> {
    match (name, args.as_slice()) {
        ("count", [item]) => {
            let mut count = 0;
            for value in values {
                count += usize::from(element_eq(value, item)?);
            }
            Ok(int(count))
        }
        ("index", [item, bounds @ ..]) if bounds.len() <= 2 => {
            let start = bounds
                .first()
                .map_or(Ok(0), |value| bound(value, values.len()))?;
            let end = bounds
                .get(1)
                .map_or(Ok(values.len()), |value| bound(value, values.len()))?;
            for (index, value) in values.iter().enumerate().take(end).skip(start) {
                if element_eq(value, item)? {
                    return Ok(int(index));
                }
            }
            Err(error(ValueErrorKind::ValueError, "list item is absent"))
        }
        ("count" | "index", _) => Err(type_error("invalid list method arguments")),
        _ => Err(error(
            ValueErrorKind::Unsupported,
            "method is not supported",
        )),
    }
}

fn dict_method(dict: &Dict, name: &str, args: Vec<Value>) -> Result<Value> {
    let kind = match name {
        "get" if (1..=2).contains(&args.len()) => {
            return Ok(dict
                .get(&args[0])?
                .cloned()
                .or_else(|| args.into_iter().nth(1))
                .unwrap_or(Value::None));
        }
        "get" => return Err(type_error("invalid dictionary get arguments")),
        "keys" => ViewKind::Keys,
        "values" => ViewKind::Values,
        "items" => ViewKind::Items,
        _ => {
            return Err(error(
                ValueErrorKind::Unsupported,
                "method is not supported",
            ));
        }
    };
    if !args.is_empty() {
        return Err(type_error("dictionary view method takes no arguments"));
    }
    Ok(Value::View(DictView {
        kind,
        dict: Arc::new(dict.clone()),
    }))
}

pub fn call_method(value: &Value, name: &str, args: Vec<Value>) -> Result<Value> {
    match value {
        Value::List(values) => list_method(values, name, args),
        Value::Dict(dict) => dict_method(dict, name, args),
        Value::Str(text) => super::text::call_method(text, name, &args),
        _ => Err(error(
            ValueErrorKind::Unsupported,
            "method receiver is not supported",
        )),
    }
}

impl Value {
    pub fn into_iter_values(self) -> Result<Vec<Value>> {
        match self {
            Self::List(values) | Self::Tuple(values) => Ok(values),
            Self::Dict(dict) => match Arc::try_unwrap(dict.0) {
                Ok(dict) => Ok(dict.entries.into_iter().map(|(key, _)| key).collect()),
                Err(dict) => Ok(dict.entries.iter().map(|(key, _)| key.clone()).collect()),
            },
            Self::Str(text) => Ok(text
                .chars()
                .map(|value| string(value.to_string()))
                .collect()),
            Self::Bytes(bytes) => Ok(bytes.iter().map(|value| int(*value)).collect()),
            Self::View(view) => Ok(view.values().collect()),
            _ => Err(type_error("value is not iterable")),
        }
    }
}
