//! Typed hook input and output families with extensible JSON fields.

use std::collections::BTreeMap;

use serde::{
    Deserialize, Deserializer, Serialize,
    de::{Error, IntoDeserializer},
};
use serde_json::Value;

// Pydantic gives the wire spelling precedence and preserves a second spelling as an extra field.
macro_rules! aliased_output {
    ($name:ident { $($(#[$attrs:meta])* $field:ident: $kind:ty,)* } $($wire:literal => $native:ident),+ $(,)?) => {
        #[derive(Clone, Debug, serde::Serialize)]
        pub struct $name {
            $($(#[$attrs])* pub $field: $kind,)*
            #[serde(flatten)]
            pub base: super::HookOutput,
        }

        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                #[derive(serde::Deserialize)]
                struct Wire {
                    $($(#[$attrs])* $field: $kind,)*
                    #[serde(flatten)]
                    base: super::HookOutput,
                }

                let mut value = <serde_json::Value as serde::Deserialize>::deserialize(deserializer)?;
                let object = value.as_object_mut().ok_or_else(|| serde::de::Error::custom("expected a hook output object"))?;
                $(if !object.contains_key($wire) && let Some(field) = object.remove(stringify!($native)) {
                    object.insert($wire.to_owned(), field);
                })+
                let wire = <Wire as serde::Deserialize>::deserialize(value).map_err(serde::de::Error::custom)?;
                Ok(Self { $($field: wire.$field,)* base: wire.base })
            }
        }
    };
}

pub mod agent;
pub mod environment;
pub mod interactive;
pub mod lifecycle;
pub mod mappings;
pub mod session;
pub mod tool;

pub use mappings::{HookInputPayload, HookOutputPayload, HookType, parse_input, parse_output};

pub type JsonFields = BTreeMap<String, Value>;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct HookInput {
    #[serde(flatten)]
    pub extra: JsonFields,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct HookOutput {
    #[serde(default = "success_status")]
    pub status: String,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(flatten)]
    pub extra: JsonFields,
}

fn success_status() -> String {
    "success".to_owned()
}

impl Default for HookOutput {
    fn default() -> Self {
        Self {
            status: success_status(),
            message: None,
            extra: JsonFields::new(),
        }
    }
}

pub fn project_payload(direction: &str, hook_type: &str, payload: &Value) -> Option<Value> {
    let kind = hook_type.parse().ok()?;
    match direction {
        "input" => serde_json::to_value(parse_input(kind, payload).ok()?).ok(),
        "output" => serde_json::to_value(parse_output(kind, payload).ok()?).ok(),
        _ => None,
    }
}

fn input_string<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    String::deserialize(deserializer).map(|value| value.trim().to_owned())
}

fn optional_input_string<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    Option::<String>::deserialize(deserializer)
        .map(|value| value.map(|value| value.trim().to_owned()))
}

fn input_strings<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    Vec::<String>::deserialize(deserializer).map(|values| {
        values
            .into_iter()
            .map(|value| value.trim().to_owned())
            .collect()
    })
}

fn nonempty_input_string<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    require_nonempty(input_string(deserializer)?)
}

fn nonempty_string<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    require_nonempty(String::deserialize(deserializer)?)
}

fn require_nonempty<E: Error>(value: String) -> Result<String, E> {
    if value.is_empty() {
        Err(E::custom("expected a nonempty string"))
    } else {
        Ok(value)
    }
}

fn boolean_value<E: Error>(value: &Value) -> Result<bool, E> {
    match value {
        Value::Bool(value) => return Ok(*value),
        Value::Number(value) if value.as_f64() == Some(0.0) => return Ok(false),
        Value::Number(value) if value.as_f64() == Some(1.0) => return Ok(true),
        Value::String(value) => match value.to_ascii_lowercase().as_str() {
            "0" | "off" | "f" | "false" | "n" | "no" => return Ok(false),
            "1" | "on" | "t" | "true" | "y" | "yes" => return Ok(true),
            _ => {}
        },
        _ => {}
    }
    Err(E::custom("expected a boolean"))
}

fn boolean<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    boolean_value(&Value::deserialize(deserializer)?)
}

fn optional_boolean<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<bool>, D::Error> {
    Option::<Value>::deserialize(deserializer)?
        .as_ref()
        .map(boolean_value)
        .transpose()
}

fn integer_value<E: Error>(value: &Value) -> Result<i64, E> {
    let integer = match value {
        Value::Bool(value) => Some(i64::from(*value)),
        Value::Number(value) => value.as_i64().or_else(|| {
            let float = value.as_f64()?;
            (float.fract() == 0.0 && float >= i64::MIN as f64 && float < -(i64::MIN as f64))
                .then_some(float as i64)
        }),
        Value::String(value) => {
            let value = value.trim();
            let whole = value.split_once('.').and_then(|(whole, fraction)| {
                (!fraction.is_empty() && fraction.bytes().all(|c| c == b'0')).then_some(whole)
            });
            integer_text(whole.unwrap_or(value))
        }
        _ => None,
    };
    integer.ok_or_else(|| E::custom("expected an integer"))
}

/// Pydantic's lax int text: single underscores only between digits, never after the sign.
fn integer_text(value: &str) -> Option<i64> {
    let digits = value.strip_prefix(['+', '-']).unwrap_or(value);
    if digits.starts_with('_') || digits.ends_with('_') || digits.contains("__") {
        return None;
    }
    value.replace('_', "").parse().ok()
}

fn optional_nonnegative_integer<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<i64>, D::Error> {
    Option::<Value>::deserialize(deserializer)?
        .as_ref()
        .map(nonnegative_value)
        .transpose()
}

fn nonnegative_integer<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i64, D::Error> {
    nonnegative_value(&Value::deserialize(deserializer)?)
}

fn nonnegative_value<E: Error>(value: &Value) -> Result<i64, E> {
    let value = integer_value(value)?;
    if value < 0 {
        Err(E::custom("expected a nonnegative integer"))
    } else {
        Ok(value)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ElicitationAction {
    Accept,
    Decline,
    Cancel,
}

fn session_start_source<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<SessionStartSource, D::Error> {
    let value = String::deserialize(deserializer)?;
    match value.trim().to_ascii_lowercase().as_str() {
        "new" => Ok(SessionStartSource::Startup),
        "load" => Ok(SessionStartSource::Resume),
        _ => SessionStartSource::deserialize(value.into_deserializer()),
    }
}

fn session_end_reason<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<SessionEndReason, D::Error> {
    let value = String::deserialize(deserializer)?;
    if value.trim().eq_ignore_ascii_case("shutdown") {
        Ok(SessionEndReason::Exit)
    } else {
        SessionEndReason::deserialize(value.into_deserializer())
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStartSource {
    Startup,
    Resume,
    Clear,
    Compact,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionEndReason {
    Clear,
    Resume,
    Compact,
    Idle,
    Logout,
    PromptInputExit,
    Exit,
    Other,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactTrigger {
    Auto,
    Manual,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationSeverity {
    Info,
    Warning,
    Error,
}
