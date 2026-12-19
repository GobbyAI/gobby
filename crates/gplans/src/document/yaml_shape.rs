//! YAML values that keep their shape for diagnostics.

use std::{fmt, marker::PhantomData};

use serde::{
    Deserialize, Deserializer,
    de::{
        Error, IgnoredAny, MapAccess, SeqAccess, Visitor,
        value::{MapAccessDeserializer, SeqAccessDeserializer},
    },
};

/// A scalar is expected. A collection keeps only whether it is empty.
pub(super) type Scalar = YamlShape<SkippedMapping, Vec<IgnoredAny>>;

pub(super) struct SkippedMapping {
    pub(super) is_empty: bool,
}

impl<'de> Deserialize<'de> for SkippedMapping {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(SkippedMappingVisitor)
    }
}

struct SkippedMappingVisitor;

impl<'de> Visitor<'de> for SkippedMappingVisitor {
    type Value = SkippedMapping;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a mapping")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut is_empty = true;
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {
            is_empty = false;
        }
        Ok(SkippedMapping { is_empty })
    }
}

/// Retain the input shape for diagnostics. Only expected collections get a typed payload.
pub(super) enum YamlShape<M, S> {
    Mapping(M),
    Sequence(S),
    Text(String),
    Boolean(bool),
    OtherScalar(Option<String>),
}

impl<'de, M: Deserialize<'de>, S: Deserialize<'de>> Deserialize<'de> for YamlShape<M, S> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(ShapeVisitor(PhantomData))
    }
}

struct ShapeVisitor<M, S>(PhantomData<(M, S)>);

impl<'de, M: Deserialize<'de>, S: Deserialize<'de>> Visitor<'de> for ShapeVisitor<M, S> {
    type Value = YamlShape<M, S>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a YAML value")
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
        M::deserialize(MapAccessDeserializer::new(map)).map(YamlShape::Mapping)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
        S::deserialize(SeqAccessDeserializer::new(seq)).map(YamlShape::Sequence)
    }

    fn visit_str<E: Error>(self, value: &str) -> Result<Self::Value, E> {
        Ok(YamlShape::Text(value.to_owned()))
    }

    fn visit_bool<E: Error>(self, value: bool) -> Result<Self::Value, E> {
        Ok(YamlShape::Boolean(value))
    }

    fn visit_i64<E: Error>(self, value: i64) -> Result<Self::Value, E> {
        Ok(YamlShape::OtherScalar(
            (value != 0).then(|| value.to_string()),
        ))
    }

    fn visit_u64<E: Error>(self, value: u64) -> Result<Self::Value, E> {
        Ok(YamlShape::OtherScalar(
            (value != 0).then(|| value.to_string()),
        ))
    }

    fn visit_f64<E: Error>(self, value: f64) -> Result<Self::Value, E> {
        Ok(YamlShape::OtherScalar(
            (value != 0.0).then(|| value.to_string()),
        ))
    }

    fn visit_unit<E: Error>(self) -> Result<Self::Value, E> {
        Ok(YamlShape::OtherScalar(None))
    }
}
