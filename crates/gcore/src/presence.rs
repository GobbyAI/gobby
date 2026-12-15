//! JSON object fields that distinguish omission, null, and a typed value.
//!
//! For an optional nullable field, use `Presence<T>` with
//! `#[serde(default, skip_serializing_if = "Presence::is_absent")]`.
//! The default supplies [`Presence::Absent`] for an omitted key, and the skip
//! predicate omits the key on serialization. A standalone `Absent` cannot be
//! serialized as a JSON value. A missing key without a field or container
//! default produces a missing-field error. Use a non-null `T` so the three
//! states stay distinct on the wire.
//!
//! For a required nullable JSON field, use `Option<T>` with
//! `#[serde(deserialize_with = "Option::deserialize")]` and no field or
//! container default. A missing key is an error, and `None` serializes as a
//! present null key. This serde adapter only defines the JSON wire behavior.

use std::borrow::Cow;

use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::de::Error as _;
use serde::ser::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

/// Whether a JSON object field was omitted, null, or carried a typed value.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub enum Presence<T> {
    /// The containing object has no key for the field.
    #[default]
    Absent,
    /// The key is present with a JSON null value.
    Null,
    /// The key is present with a typed value.
    Value(T),
}

impl<T> Presence<T> {
    /// Returns whether the key should be omitted when serializing the containing object.
    pub fn is_absent(&self) -> bool {
        matches!(self, Self::Absent)
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Presence<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Value uses deserialize_any, which makes serde reject a missing key
        // on a field without a default instead of taking Option's null path.
        let value = Value::deserialize(deserializer)?;
        match value {
            Value::Null => Ok(Self::Null),
            value => T::deserialize(value)
                .map(Self::Value)
                .map_err(D::Error::custom),
        }
    }
}

impl<T: Serialize> Serialize for Presence<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Absent => Err(S::Error::custom("an absent field has no JSON value")),
            Self::Null => serializer.serialize_none(),
            Self::Value(value) => value.serialize(serializer),
        }
    }
}

impl<T: JsonSchema> JsonSchema for Presence<T> {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> Cow<'static, str> {
        format!("Presence_{}", T::schema_name()).into()
    }

    fn schema_id() -> Cow<'static, str> {
        format!("{}::Presence<{}>", module_path!(), T::schema_id()).into()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        Option::<T>::json_schema(generator)
    }
}
