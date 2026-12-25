//! The stored rule body (`rule_definitions.definition_json`) and its validation.
//!
//! Ports `RuleTriggerEvent` and `RuleDefinitionBody` from
//! src/gobby/workflows/definitions.py:125-168 and :545-611, with Pydantic's lax-mode input
//! coercions. `normalized` equals Python's `model_dump(mode="json")`.

use std::fmt;

use serde_json::{Map, Value};

use super::attestation::{AttestationAuthorship, AttestationShape};
use super::effects::{EffectType, RuleEffect};

/// Where and why a body was refused. Carries field paths only, never an input value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BodyValidationError {
    path: String,
    kind: ErrorKind,
}

/// The class of a body refusal.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ErrorKind {
    ExpectedObject,
    ExpectedList,
    ExpectedString,
    ExpectedBool,
    ExpectedNumber,
    NonFiniteNumber,
    UnknownField,
    Missing,
    InvalidChoice,
    TooShort,
    /// The stored JSON holds a value `serde_json` cannot represent: a number out of `f64` range
    /// or nesting past its depth limit.
    Undecodable,
    /// A model-level validator refused the body; the text names the rule, not the input.
    Invalid(&'static str),
}

impl BodyValidationError {
    pub(super) fn new(path: impl Into<String>, kind: ErrorKind) -> Self {
        Self {
            path: path.into(),
            kind,
        }
    }

    /// Dotted field path, empty for the body itself.
    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn kind(&self) -> &ErrorKind {
        &self.kind
    }
}

impl fmt::Display for BodyValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let reason = match &self.kind {
            ErrorKind::ExpectedObject => "expected an object",
            ErrorKind::ExpectedList => "expected a list",
            ErrorKind::ExpectedString => "expected a string",
            ErrorKind::ExpectedBool => "expected a boolean",
            ErrorKind::ExpectedNumber => "expected a number",
            ErrorKind::NonFiniteNumber => "expected a finite number",
            ErrorKind::UnknownField => "unknown field",
            ErrorKind::Missing => "field required",
            ErrorKind::InvalidChoice => "not an allowed value",
            ErrorKind::TooShort => "must not be empty",
            ErrorKind::Undecodable => "holds a JSON value that cannot be represented",
            ErrorKind::Invalid(message) => message,
        };
        if self.path.is_empty() {
            f.write_str(reason)
        } else {
            write!(f, "{}: {reason}", self.path)
        }
    }
}

impl std::error::Error for BodyValidationError {}

pub(super) type Result<T> = std::result::Result<T, BodyValidationError>;

/// Events that rules respond to (definitions.py:125-168).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RuleTriggerEvent {
    TurnStart,
    TurnEnd,
    SessionStart,
    SessionEnd,
    Setup,
    BeforeAgent,
    AfterAgent,
    Stop,
    UserPromptExpansion,
    BeforeTool,
    AfterTool,
    BeforeToolSelection,
    PostToolBatch,
    BeforeModel,
    AfterModel,
    PreModelSwitch,
    PostModelSwitch,
    PreCompact,
    PostCompact,
    SubagentStart,
    SubagentStop,
    PermissionRequest,
    PermissionDenied,
    Notification,
    MessageDisplay,
    DirectoryAdded,
    StopFailure,
    TaskCreated,
    TaskClose,
    TaskLand,
    TaskAttestation,
    TaskCompleted,
    TeammateIdle,
    InstructionsLoaded,
    ConfigChange,
    ConfigPatchAuthorization,
    CwdChanged,
    FileChanged,
    WorktreeCreate,
    WorktreeRemove,
    Elicitation,
    ElicitationResult,
}

const TRIGGER_EVENTS: [(RuleTriggerEvent, &str); 42] = {
    use RuleTriggerEvent::*;
    [
        (TurnStart, "turn_start"),
        (TurnEnd, "turn_end"),
        (SessionStart, "session_start"),
        (SessionEnd, "session_end"),
        (Setup, "setup"),
        (BeforeAgent, "before_agent"),
        (AfterAgent, "after_agent"),
        (Stop, "stop"),
        (UserPromptExpansion, "user_prompt_expansion"),
        (BeforeTool, "before_tool"),
        (AfterTool, "after_tool"),
        (BeforeToolSelection, "before_tool_selection"),
        (PostToolBatch, "post_tool_batch"),
        (BeforeModel, "before_model"),
        (AfterModel, "after_model"),
        (PreModelSwitch, "pre_model_switch"),
        (PostModelSwitch, "post_model_switch"),
        (PreCompact, "pre_compact"),
        (PostCompact, "post_compact"),
        (SubagentStart, "subagent_start"),
        (SubagentStop, "subagent_stop"),
        (PermissionRequest, "permission_request"),
        (PermissionDenied, "permission_denied"),
        (Notification, "notification"),
        (MessageDisplay, "message_display"),
        (DirectoryAdded, "directory_added"),
        (StopFailure, "stop_failure"),
        (TaskCreated, "task_created"),
        (TaskClose, "task_close"),
        (TaskLand, "task_land"),
        (TaskAttestation, "task_attestation"),
        (TaskCompleted, "task_completed"),
        (TeammateIdle, "teammate_idle"),
        (InstructionsLoaded, "instructions_loaded"),
        (ConfigChange, "config_change"),
        (ConfigPatchAuthorization, "config_patch_authorization"),
        (CwdChanged, "cwd_changed"),
        (FileChanged, "file_changed"),
        (WorktreeCreate, "worktree_create"),
        (WorktreeRemove, "worktree_remove"),
        (Elicitation, "elicitation"),
        (ElicitationResult, "elicitation_result"),
    ]
};

impl RuleTriggerEvent {
    /// The stored wire value.
    pub fn as_str(self) -> &'static str {
        TRIGGER_EVENTS
            .iter()
            .find(|(event, _)| *event == self)
            .map(|(_, name)| *name)
            .unwrap_or_default()
    }

    /// Parse an exact wire value; case and whitespace variants are refused as in Python.
    pub fn from_wire(value: &str) -> Option<Self> {
        TRIGGER_EVENTS
            .iter()
            .find(|(_, name)| *name == value)
            .map(|(event, _)| *event)
    }

    /// task_close and task_land: the closure events.
    pub fn is_closure(self) -> bool {
        matches!(self, Self::TaskClose | Self::TaskLand)
    }
}

/// A validated rule body. `normalized` is the canonical stored form.
#[derive(Debug, Clone, PartialEq)]
pub struct RuleDefinitionBody {
    pub event: RuleTriggerEvent,
    pub when: Option<String>,
    pub match_: Option<Map<String, Value>>,
    pub tools: Option<Vec<String>>,
    pub effects: Vec<RuleEffect>,
    pub group: Option<String>,
    pub audience: Option<String>,
    pub agent_scope: Option<Vec<String>>,
    pub mandatory: bool,
    pub retry_limit: bool,
    pub attestation_shape: Option<AttestationShape>,
    pub attestation_authorship: Option<AttestationAuthorship>,
    pub claim_handoff: Option<ClaimHandoff>,
    pub normalized: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimHandoff {
    pub kind: String,
    pub result: String,
    pub recipient_agent: String,
}

impl ClaimHandoff {
    fn parse(value: &Value) -> Result<Self> {
        let path = "claim_handoff";
        let obj = fields::object(value, path)?;
        fields::deny_unknown(obj, &["kind", "result", "recipient_agent"], path)?;
        Ok(Self {
            kind: fields::req_nonempty_str(obj, "kind", path)?,
            result: fields::req_nonempty_str(obj, "result", path)?,
            recipient_agent: fields::req_nonempty_str(obj, "recipient_agent", path)?,
        })
    }
}

const BODY_FIELDS: &[&str] = &[
    "event",
    "when",
    "match",
    "tools",
    "effects",
    "group",
    "audience",
    "agent_scope",
    "mandatory",
    "retry_limit",
    "attestation_shape",
    "attestation_authorship",
    "claim_handoff",
];

impl RuleDefinitionBody {
    /// Validate a persisted body and preserve its normalized JSON representation.
    pub fn parse(value: &Value) -> Result<Self> {
        let obj = fields::object(value, "")?;
        fields::deny_unknown(obj, BODY_FIELDS, "")?;

        let event = match obj.get("event") {
            None => return Err(BodyValidationError::new("event", ErrorKind::Missing)),
            Some(value) => fields::choice(value, &TRIGGER_EVENTS)
                .ok_or_else(|| BodyValidationError::new("event", ErrorKind::InvalidChoice))?,
        };
        let when = fields::opt_str(obj, "when", "")?;
        let match_ = fields::opt_dict(obj, "match", "")?;
        let tools = fields::opt_str_list(obj, "tools", "")?;
        let effects = match fields::present(obj, "effects") {
            None => None,
            Some(Value::Array(items)) => Some(
                items
                    .iter()
                    .enumerate()
                    .map(|(index, item)| RuleEffect::parse(item, &format!("effects.{index}")))
                    .collect::<Result<Vec<_>>>()?,
            ),
            Some(_) => return Err(BodyValidationError::new("effects", ErrorKind::ExpectedList)),
        };
        let group = fields::opt_str(obj, "group", "")?;
        let audience = fields::opt_str(obj, "audience", "")?;
        let agent_scope = fields::opt_str_list(obj, "agent_scope", "")?;
        let mandatory = fields::bool_or(obj, "mandatory", false, "")?;
        let retry_limit = fields::bool_or(obj, "retry_limit", false, "")?;
        let attestation_shape = fields::present(obj, "attestation_shape")
            .map(|value| AttestationShape::parse(value, "attestation_shape"))
            .transpose()?;
        let attestation_authorship = fields::present(obj, "attestation_authorship")
            .map(|value| AttestationAuthorship::parse(value, "attestation_authorship"))
            .transpose()?;
        let claim_handoff = fields::present(obj, "claim_handoff")
            .map(ClaimHandoff::parse)
            .transpose()?;

        // RuleDefinitionBody._validate_effects (definitions.py:567-606), in Python's order.
        let effects = match (event, effects.unwrap_or_default()) {
            (RuleTriggerEvent::TaskAttestation, effects) if effects.is_empty() => effects,
            (RuleTriggerEvent::TaskAttestation, _) => {
                return Err(invalid("task_attestation rules do not accept effects"));
            }
            (_, effects) if !effects.is_empty() => effects,
            _ => return Err(invalid("'effects' is required and must be non-empty")),
        };
        if event == RuleTriggerEvent::TaskAttestation {
            if claim_handoff.is_none() {
                return Err(BodyValidationError::new(
                    "claim_handoff",
                    ErrorKind::Missing,
                ));
            }
            if match_.is_some() || tools.is_some() || agent_scope.is_some() || audience.is_some() {
                return Err(invalid(
                    "task_attestation rules declare applicability in snapshot expressions",
                ));
            }
        } else if claim_handoff.is_some() {
            return Err(invalid(
                "claim_handoff is restricted to task_attestation rules",
            ));
        }
        if attestation_shape.is_some() && !event.is_closure() {
            return Err(invalid(
                "attestation_shape is restricted to task_close and task_land rules",
            ));
        }
        if attestation_authorship.is_some() && !event.is_closure() {
            return Err(invalid(
                "attestation_authorship is restricted to task_close and task_land rules",
            ));
        }
        if retry_limit && event != RuleTriggerEvent::BeforeTool {
            return Err(invalid("retry_limit is restricted to before_tool rules"));
        }
        if effects
            .iter()
            .filter(|effect| effect.effect_type == EffectType::Block)
            .count()
            > 1
        {
            return Err(invalid("At most one 'block' effect is allowed per rule"));
        }
        let before_tool = event == RuleTriggerEvent::BeforeTool;
        if !before_tool
            && effects
                .iter()
                .any(|effect| effect.effect_type == EffectType::ProxyHook)
        {
            return Err(invalid(
                "proxy_hook effects are restricted to before_tool rules",
            ));
        }
        if !before_tool && effects.iter().any(|effect| effect.recovery_when.is_some()) {
            return Err(invalid("recovery_when is restricted to before_tool rules"));
        }
        if event.is_closure() {
            if match_.is_some() || tools.is_some() || agent_scope.is_some() || audience.is_some() {
                return Err(invalid(
                    "closure rules declare applicability in snapshot expressions",
                ));
            }
            if !effects.iter().all(RuleEffect::is_closure_block) {
                return Err(invalid(
                    "closure rule effects allow only block, reason and when",
                ));
            }
        }

        let mut normalized = Map::new();
        normalized.insert("event".into(), Value::from(event.as_str()));
        normalized.insert("when".into(), fields::opt_string_value(&when));
        normalized.insert(
            "match".into(),
            match_.clone().map_or(Value::Null, Value::Object),
        );
        normalized.insert("tools".into(), fields::opt_list_value(&tools));
        normalized.insert(
            "effects".into(),
            Value::Array(effects.iter().map(RuleEffect::to_value).collect()),
        );
        normalized.insert("group".into(), fields::opt_string_value(&group));
        normalized.insert("audience".into(), fields::opt_string_value(&audience));
        normalized.insert("agent_scope".into(), fields::opt_list_value(&agent_scope));
        normalized.insert("mandatory".into(), Value::Bool(mandatory));
        normalized.insert("retry_limit".into(), Value::Bool(retry_limit));
        normalized.insert(
            "attestation_shape".into(),
            attestation_shape
                .as_ref()
                .map_or(Value::Null, AttestationShape::to_value),
        );
        normalized.insert(
            "attestation_authorship".into(),
            attestation_authorship
                .as_ref()
                .map_or(Value::Null, AttestationAuthorship::to_value),
        );
        if let Some(handoff) = &claim_handoff {
            normalized.insert(
                "claim_handoff".into(),
                serde_json::json!({
                    "kind": handoff.kind,
                    "result": handoff.result,
                    "recipient_agent": handoff.recipient_agent,
                }),
            );
        }

        Ok(Self {
            event,
            when,
            match_,
            tools,
            effects,
            group,
            audience,
            agent_scope,
            mandatory,
            retry_limit,
            attestation_shape,
            attestation_authorship,
            claim_handoff,
            normalized: Value::Object(normalized),
        })
    }
}

fn invalid(message: &'static str) -> BodyValidationError {
    BodyValidationError::new("", ErrorKind::Invalid(message))
}

/// Pydantic lax-mode field readers over a JSON object. Absent and `null` both read as `None`
/// for optional fields; a non-optional field with a default refuses `null`.
pub(super) mod fields {
    use serde_json::{Map, Number, Value};

    use super::{BodyValidationError, ErrorKind, Result};

    pub(in super::super) type Obj = Map<String, Value>;

    pub(in super::super) fn join(path: &str, key: &str) -> String {
        if path.is_empty() {
            key.to_owned()
        } else {
            format!("{path}.{key}")
        }
    }

    fn error(path: &str, key: &str, kind: ErrorKind) -> BodyValidationError {
        BodyValidationError::new(join(path, key), kind)
    }

    pub(in super::super) fn object<'a>(value: &'a Value, path: &str) -> Result<&'a Obj> {
        value
            .as_object()
            .ok_or_else(|| BodyValidationError::new(path, ErrorKind::ExpectedObject))
    }

    /// `extra="forbid"`.
    pub(in super::super) fn deny_unknown(obj: &Obj, allowed: &[&str], path: &str) -> Result<()> {
        match obj.keys().find(|key| !allowed.contains(&key.as_str())) {
            Some(key) => Err(error(path, key, ErrorKind::UnknownField)),
            None => Ok(()),
        }
    }

    /// The value when present and not `null`.
    pub(in super::super) fn present<'a>(obj: &'a Obj, key: &str) -> Option<&'a Value> {
        obj.get(key).filter(|value| !value.is_null())
    }

    pub(in super::super) fn opt_str(obj: &Obj, key: &str, path: &str) -> Result<Option<String>> {
        match present(obj, key) {
            None => Ok(None),
            Some(Value::String(text)) => Ok(Some(text.clone())),
            Some(_) => Err(error(path, key, ErrorKind::ExpectedString)),
        }
    }

    /// `str | None = Field(default=None, min_length=1)`.
    pub(in super::super) fn opt_nonempty_str(
        obj: &Obj,
        key: &str,
        path: &str,
    ) -> Result<Option<String>> {
        let text = opt_str(obj, key, path)?;
        if text.as_deref() == Some("") {
            return Err(error(path, key, ErrorKind::TooShort));
        }
        Ok(text)
    }

    /// A required `str = Field(min_length=1)`.
    pub(in super::super) fn req_nonempty_str(obj: &Obj, key: &str, path: &str) -> Result<String> {
        match obj.get(key) {
            None => Err(error(path, key, ErrorKind::Missing)),
            Some(Value::String(text)) if text.is_empty() => {
                Err(error(path, key, ErrorKind::TooShort))
            }
            Some(Value::String(text)) => Ok(text.clone()),
            Some(_) => Err(error(path, key, ErrorKind::ExpectedString)),
        }
    }

    fn str_list(value: &Value, path: &str, key: &str) -> Result<Vec<String>> {
        let Value::Array(items) = value else {
            return Err(error(path, key, ErrorKind::ExpectedList));
        };
        items
            .iter()
            .enumerate()
            .map(|(index, item)| match item {
                Value::String(text) => Ok(text.clone()),
                _ => Err(error(
                    &join(path, key),
                    &index.to_string(),
                    ErrorKind::ExpectedString,
                )),
            })
            .collect()
    }

    pub(in super::super) fn opt_str_list(
        obj: &Obj,
        key: &str,
        path: &str,
    ) -> Result<Option<Vec<String>>> {
        present(obj, key)
            .map(|value| str_list(value, path, key))
            .transpose()
    }

    /// A required `list[str] = Field(min_length=1)`.
    pub(in super::super) fn req_nonempty_str_list(
        obj: &Obj,
        key: &str,
        path: &str,
    ) -> Result<Vec<String>> {
        let value = obj
            .get(key)
            .ok_or_else(|| error(path, key, ErrorKind::Missing))?;
        let items = str_list(value, path, key)?;
        if items.is_empty() {
            return Err(error(path, key, ErrorKind::TooShort));
        }
        Ok(items)
    }

    pub(in super::super) fn opt_dict(obj: &Obj, key: &str, path: &str) -> Result<Option<Obj>> {
        match present(obj, key) {
            None => Ok(None),
            Some(Value::Object(map)) => Ok(Some(map.clone())),
            Some(_) => Err(error(path, key, ErrorKind::ExpectedObject)),
        }
    }

    pub(in super::super) fn opt_dict_list(
        obj: &Obj,
        key: &str,
        path: &str,
    ) -> Result<Option<Vec<Obj>>> {
        let Some(value) = present(obj, key) else {
            return Ok(None);
        };
        let Value::Array(items) = value else {
            return Err(error(path, key, ErrorKind::ExpectedList));
        };
        items
            .iter()
            .enumerate()
            .map(|(index, item)| match item {
                Value::Object(map) => Ok(map.clone()),
                _ => Err(error(
                    &join(path, key),
                    &index.to_string(),
                    ErrorKind::ExpectedObject,
                )),
            })
            .collect::<Result<Vec<_>>>()
            .map(Some)
    }

    /// `bool = <default>` in lax mode: bool, integer 0/1, float 0.0/1.0, or one of Pydantic's
    /// case-insensitive words. `null` is refused.
    pub(in super::super) fn bool_or(
        obj: &Obj,
        key: &str,
        default: bool,
        path: &str,
    ) -> Result<bool> {
        let Some(value) = obj.get(key) else {
            return Ok(default);
        };
        let parsed = match value {
            Value::Bool(flag) => Some(*flag),
            Value::Number(number) => number_as_bool(number),
            Value::String(text) => match text.to_lowercase().as_str() {
                "1" | "on" | "t" | "true" | "y" | "yes" => Some(true),
                "0" | "off" | "f" | "false" | "n" | "no" => Some(false),
                _ => None,
            },
            _ => None,
        };
        parsed.ok_or_else(|| error(path, key, ErrorKind::ExpectedBool))
    }

    fn number_as_bool(number: &Number) -> Option<bool> {
        if let Some(int) = number.as_i64() {
            return match int {
                0 => Some(false),
                1 => Some(true),
                _ => None,
            };
        }
        if number.is_u64() {
            return None;
        }
        match number.as_f64() {
            // Float patterns compare by value, so -0.0 reads as false, as in Pydantic.
            Some(0.0) => Some(false),
            Some(1.0) => Some(true),
            _ => None,
        }
    }

    /// `float | None` in lax mode: number, bool, or a Python float literal string. A
    /// non-finite result is refused: `Value` cannot hold it and no stored row can carry it.
    pub(in super::super) fn opt_float(obj: &Obj, key: &str, path: &str) -> Result<Option<f64>> {
        let parsed = match present(obj, key) {
            None => return Ok(None),
            Some(Value::Bool(flag)) => Some(if *flag { 1.0 } else { 0.0 }),
            Some(Value::Number(number)) => number.as_f64(),
            Some(Value::String(text)) => parse_python_float(text),
            Some(_) => None,
        };
        match parsed {
            Some(float) if float.is_finite() => Ok(Some(float)),
            Some(_) => Err(error(path, key, ErrorKind::NonFiniteNumber)),
            None => Err(error(path, key, ErrorKind::ExpectedNumber)),
        }
    }

    /// Pydantic's float string parse (observed on this checkout): surrounding Unicode
    /// White_Space trimmed (U+001C..U+001F are not, unlike Python's `float`); `_` may not lead,
    /// trail or repeat and is otherwise dropped; ASCII digits only.
    fn parse_python_float(text: &str) -> Option<f64> {
        let trimmed = text.trim();
        if trimmed.starts_with('_') || trimmed.ends_with('_') || trimmed.contains("__") {
            return None;
        }
        trimmed.replace('_', "").parse::<f64>().ok()
    }

    /// Python `str.isspace`: Unicode White_Space plus the separators U+001C..U+001F.
    pub(in super::super) fn is_python_space(c: char) -> bool {
        c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
    }

    /// A `Literal[...]` field with no default (`None` when absent or `null`).
    pub(in super::super) fn opt_choice<T: Copy>(
        obj: &Obj,
        key: &str,
        table: &[(T, &str)],
        path: &str,
    ) -> Result<Option<T>> {
        match present(obj, key) {
            None => Ok(None),
            Some(value) => choice(value, table)
                .map(Some)
                .ok_or_else(|| error(path, key, ErrorKind::InvalidChoice)),
        }
    }

    /// An exact match against a literal table.
    pub(in super::super) fn choice<T: Copy>(value: &Value, table: &[(T, &str)]) -> Option<T> {
        let text = value.as_str()?;
        table
            .iter()
            .find(|(_, name)| *name == text)
            .map(|(item, _)| *item)
    }

    pub(in super::super) fn opt_string_value(value: &Option<String>) -> Value {
        value.as_deref().map_or(Value::Null, Value::from)
    }

    pub(in super::super) fn opt_list_value(value: &Option<Vec<String>>) -> Value {
        value
            .as_ref()
            .map_or(Value::Null, |items| Value::from(items.clone()))
    }
}
