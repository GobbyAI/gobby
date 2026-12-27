use std::fmt;

use gobby_core::json::Json;

/// Populate common provider correlation fields from normalized event data.
pub fn correlate_hook_lifecycle(event: &mut super::HookEvent) {
    let data = &event.data;
    let first_text = |keys: &[&str]| {
        keys.iter()
            .filter_map(|&key| data.get(key).and_then(serde_json::Value::as_str))
            .find(|value| !value.is_empty())
            .map(str::to_owned)
    };
    let lifecycle = &mut event.lifecycle;
    if lifecycle
        .provider_turn_key
        .as_deref()
        .is_none_or(str::is_empty)
    {
        lifecycle.provider_turn_key = first_text(&["turn_id", "turnId", "prompt_id", "promptId"]);
    }
    if lifecycle.request_id.as_deref().is_none_or(str::is_empty) {
        lifecycle.request_id = first_text(&[
            "request_id",
            "requestId",
            "interaction_id",
            "interactionId",
            "elicitation_id",
            "elicitationId",
            "item_id",
            "itemId",
            "tool_call_id",
            "toolCallId",
            "tool_use_id",
            "toolUseId",
        ]);
    }
    if lifecycle.wait_token.as_deref().is_none_or(str::is_empty) {
        lifecycle.wait_token.clone_from(&lifecycle.request_id);
    }
    if lifecycle.protocol_cursor.is_none() {
        // A present transcript cursor masks the fallback even when invalid.
        lifecycle.protocol_cursor = data
            .get("transcript_cursor")
            .or_else(|| data.get("protocol_cursor"))
            .and_then(|cursor| ProtocolCursor::try_from(&Json::from(cursor)).ok());
    }
}

/// The normalized reason for a turn ending, when known.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum TurnDisposition {
    Completed,
    EndedNonUser,
    UserInterrupted,
    #[default]
    Unknown,
}

impl TurnDisposition {
    fn from_wire(value: &str) -> Option<Self> {
        [
            Self::Completed,
            Self::EndedNonUser,
            Self::UserInterrupted,
            Self::Unknown,
        ]
        .into_iter()
        .find(|variant| variant.as_str() == value)
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::EndedNonUser => "ended_non_user",
            Self::UserInterrupted => "user_interrupted",
            Self::Unknown => "unknown",
        }
    }
}

/// The interaction currently blocking the turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitKind {
    Input,
    Approval,
    Handoff,
}

impl WaitKind {
    pub fn from_wire(value: &str) -> Option<Self> {
        [Self::Input, Self::Approval, Self::Handoff]
            .into_iter()
            .find(|variant| variant.as_str() == value)
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Input => "input",
            Self::Approval => "approval",
            Self::Handoff => "handoff",
        }
    }
}

/// The outcome of ending a turn wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitResolution {
    Resumed,
    Abandoned,
    Ambiguous,
}

impl WaitResolution {
    pub fn from_wire(value: &str) -> Option<Self> {
        [Self::Resumed, Self::Abandoned, Self::Ambiguous]
            .into_iter()
            .find(|variant| variant.as_str() == value)
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Resumed => "resumed",
            Self::Abandoned => "abandoned",
            Self::Ambiguous => "ambiguous",
        }
    }
}

/// A present provider cursor. Integer cursors retain their exact decimal digits.
#[derive(Debug, Clone, PartialEq)]
pub struct ProtocolCursor(Json);

impl TryFrom<&Json> for ProtocolCursor {
    type Error = LifecycleFieldError;

    fn try_from(value: &Json) -> Result<Self, Self::Error> {
        match value {
            Json::Bool(_) | Json::Int(_) | Json::Str(_) => Ok(Self(value.clone())),
            _ => Err(LifecycleFieldError {
                field: "protocol_cursor",
            }),
        }
    }
}

impl AsRef<Json> for ProtocolCursor {
    fn as_ref(&self) -> &Json {
        &self.0
    }
}

/// Identifies a malformed field in a normalized event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LifecycleFieldError {
    pub field: &'static str,
}

impl fmt::Display for LifecycleFieldError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid hook lifecycle field {}", self.field)
    }
}

impl std::error::Error for LifecycleFieldError {}

/// Resolved lifecycle values emitted at the top level of a normalized hook event.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct HookLifecycle {
    pub turn_disposition: TurnDisposition,
    pub wait_kind: Option<WaitKind>,
    pub wait_token: Option<String>,
    pub wait_resolution: Option<WaitResolution>,
    pub provider_turn_key: Option<String>,
    pub request_id: Option<String>,
    pub protocol_cursor: Option<ProtocolCursor>,
}

impl HookLifecycle {
    /// Read the lifecycle fields from a normalized event object.
    pub fn from_wire(fields: &[(String, Json)]) -> Result<Self, LifecycleFieldError> {
        let mut lifecycle = Self::default();
        for (name, value) in fields {
            match name.as_str() {
                "turn_disposition" => {
                    lifecycle.turn_disposition =
                        token(value, "turn_disposition", TurnDisposition::from_wire)?.ok_or(
                            LifecycleFieldError {
                                field: "turn_disposition",
                            },
                        )?;
                }
                "wait_kind" => {
                    lifecycle.wait_kind = token(value, "wait_kind", WaitKind::from_wire)?;
                }
                "wait_token" => {
                    lifecycle.wait_token = text(value, "wait_token")?.map(str::to_owned);
                }
                "wait_resolution" => {
                    lifecycle.wait_resolution =
                        token(value, "wait_resolution", WaitResolution::from_wire)?;
                }
                "provider_turn_key" => {
                    lifecycle.provider_turn_key =
                        text(value, "provider_turn_key")?.map(str::to_owned);
                }
                "request_id" => {
                    lifecycle.request_id = text(value, "request_id")?.map(str::to_owned);
                }
                "protocol_cursor" => {
                    lifecycle.protocol_cursor = match value {
                        Json::Null => None,
                        _ => Some(ProtocolCursor::try_from(value)?),
                    };
                }
                _ => {}
            }
        }
        Ok(lifecycle)
    }

    /// Return every lifecycle field, including defaults and nulls, in wire order.
    pub fn wire_fields(&self) -> Vec<(String, Json)> {
        vec![
            (
                "turn_disposition".into(),
                Json::Str(self.turn_disposition.as_str().into()),
            ),
            (
                "wait_kind".into(),
                wire_text(self.wait_kind.map(WaitKind::as_str)),
            ),
            ("wait_token".into(), wire_text(self.wait_token.as_deref())),
            (
                "wait_resolution".into(),
                wire_text(self.wait_resolution.map(WaitResolution::as_str)),
            ),
            (
                "provider_turn_key".into(),
                wire_text(self.provider_turn_key.as_deref()),
            ),
            ("request_id".into(), wire_text(self.request_id.as_deref())),
            (
                "protocol_cursor".into(),
                self.protocol_cursor
                    .as_ref()
                    .map_or(Json::Null, |cursor| cursor.as_ref().clone()),
            ),
        ]
    }
}

fn text<'a>(value: &'a Json, field: &'static str) -> Result<Option<&'a str>, LifecycleFieldError> {
    match value {
        Json::Str(text) => Ok(Some(text)),
        Json::Null => Ok(None),
        _ => Err(LifecycleFieldError { field }),
    }
}

fn token<T>(
    value: &Json,
    field: &'static str,
    parse: fn(&str) -> Option<T>,
) -> Result<Option<T>, LifecycleFieldError> {
    text(value, field)?
        .map(|value| parse(value).ok_or(LifecycleFieldError { field }))
        .transpose()
}

fn wire_text(text: Option<&str>) -> Json {
    text.map_or(Json::Null, |text| Json::Str(text.to_owned()))
}
