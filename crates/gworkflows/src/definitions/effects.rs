//! Rule effects: what happens when a rule fires.
//!
//! Ports `RuleEffect` from src/gobby/workflows/definitions.py:171-477, including the
//! per-type required fields, the proxy_hook and run_command constraints and the
//! `validate_skill_script_path` traversal guard (:68-77). Irrelevant-field warnings
//! (`model_post_init`, :393-477) are advisory in Python and change no outcome, so they are not
//! ported. The recovery_when and scope field refusals are.

use serde_json::{Map, Value};

use super::body::fields::{self, Obj};
use super::body::{BodyValidationError, ErrorKind, Result};

/// The effect `type` literal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EffectType {
    Block,
    SetVariable,
    InjectContext,
    SetDisplayContent,
    McpCall,
    Observe,
    RewriteInput,
    SetPermissionResponse,
    SetRetry,
    SetWatchPaths,
    SetWorktreePath,
    SetElicitation,
    LoadSkill,
    RunCommand,
    ProxyHook,
    SetToolScope,
}

const EFFECT_TYPES: [(EffectType, &str); 16] = {
    use EffectType::*;
    [
        (Block, "block"),
        (SetVariable, "set_variable"),
        (InjectContext, "inject_context"),
        (SetDisplayContent, "set_display_content"),
        (McpCall, "mcp_call"),
        (Observe, "observe"),
        (RewriteInput, "rewrite_input"),
        (SetPermissionResponse, "set_permission_response"),
        (SetRetry, "set_retry"),
        (SetWatchPaths, "set_watch_paths"),
        (SetWorktreePath, "set_worktree_path"),
        (SetElicitation, "set_elicitation"),
        (LoadSkill, "load_skill"),
        (RunCommand, "run_command"),
        (ProxyHook, "proxy_hook"),
        (SetToolScope, "set_tool_scope"),
    ]
};

impl EffectType {
    pub fn as_str(self) -> &'static str {
        literal_name(&EFFECT_TYPES, self)
    }
}

/// `delivery`: `on_receipt` stages with the payload it suppresses; `eager` persists now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Delivery {
    Eager,
    OnReceipt,
}

const DELIVERIES: [(Delivery, &str); 2] = [
    (Delivery::Eager, "eager"),
    (Delivery::OnReceipt, "on_receipt"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PermissionDecision {
    Allow,
    Deny,
}

const PERMISSION_DECISIONS: [(PermissionDecision, &str); 2] = [
    (PermissionDecision::Allow, "allow"),
    (PermissionDecision::Deny, "deny"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ElicitationAction {
    Accept,
    Decline,
    Cancel,
}

const ELICITATION_ACTIONS: [(ElicitationAction, &str); 3] = [
    (ElicitationAction::Accept, "accept"),
    (ElicitationAction::Decline, "decline"),
    (ElicitationAction::Cancel, "cancel"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolScope {
    Restrict,
    VisibleGlobal,
}

const TOOL_SCOPES: [(ToolScope, &str); 2] = [
    (ToolScope::Restrict, "restrict"),
    (ToolScope::VisibleGlobal, "visible_global"),
];

fn literal_name<T: Copy + PartialEq>(table: &[(T, &'static str)], item: T) -> &'static str {
    table
        .iter()
        .find(|(candidate, _)| *candidate == item)
        .map(|(_, name)| *name)
        .unwrap_or_default()
}

/// One validated effect. Field meanings follow definitions.py:171-275.
#[derive(Debug, Clone, PartialEq)]
pub struct RuleEffect {
    pub effect_type: EffectType,
    pub when: Option<String>,
    pub delivery: Delivery,
    pub reason: Option<String>,
    pub recovery_when: Option<String>,
    pub acknowledge_variable: Option<String>,
    pub tools: Option<Vec<String>>,
    pub mcp_tools: Option<Vec<String>>,
    pub command_pattern: Option<String>,
    pub command_not_pattern: Option<String>,
    pub mask_quoted: bool,
    pub resolve_uv_run: bool,
    pub variable: Option<String>,
    pub value: Value,
    pub template: Option<String>,
    pub server: Option<String>,
    pub tool: Option<String>,
    pub arguments: Option<Map<String, Value>>,
    pub background: bool,
    pub inject_result: bool,
    pub block_on_failure: bool,
    pub block_on_success: bool,
    pub success_variable: Option<String>,
    pub category: Option<String>,
    pub message: Option<String>,
    pub input_updates: Option<Map<String, Value>>,
    pub auto_approve: bool,
    pub permission_decision: Option<PermissionDecision>,
    pub updated_permissions: Option<Vec<Map<String, Value>>>,
    pub retry: bool,
    pub watch_paths: Option<Vec<String>>,
    pub worktree_path: Option<String>,
    pub elicitation_action: Option<ElicitationAction>,
    pub elicitation_content: Option<Map<String, Value>>,
    pub elicitation_error: Option<String>,
    pub skill: Option<String>,
    pub command: Option<Vec<String>>,
    pub script: Option<String>,
    pub timeout_seconds: Option<f64>,
    pub handler: Option<String>,
    pub scope: Option<ToolScope>,
}

const EFFECT_FIELDS: &[&str] = &[
    "type",
    "when",
    "delivery",
    "reason",
    "recovery_when",
    "acknowledge_variable",
    "tools",
    "mcp_tools",
    "command_pattern",
    "command_not_pattern",
    "mask_quoted",
    "resolve_uv_run",
    "variable",
    "value",
    "template",
    "server",
    "tool",
    "arguments",
    "background",
    "inject_result",
    "block_on_failure",
    "block_on_success",
    "success_variable",
    "category",
    "message",
    "input_updates",
    "auto_approve",
    "permission_decision",
    "updated_permissions",
    "retry",
    "watch_paths",
    "worktree_path",
    "elicitation_action",
    "elicitation_content",
    "elicitation_error",
    "skill",
    "command",
    "script",
    "timeout_seconds",
    "handler",
    "scope",
];

/// The fields an effect of each type writes a session variable through
/// (`json_schema_extra={"variable_writer_for": ...}`, definitions.py:189-218).
const VARIABLE_WRITERS: [(&str, &str); 3] = [
    ("block", "acknowledge_variable"),
    ("set_variable", "variable"),
    ("mcp_call", "success_variable"),
];

/// `RuleEffect.variable_write_targets` (definitions.py:277-293): the variable names a raw,
/// possibly invalid effect mapping writes, so mutation admission also covers stored rows that
/// no longer validate.
pub fn variable_write_targets(effect: &Map<String, Value>) -> Vec<String> {
    let effect_type = effect.get("type").and_then(Value::as_str);
    VARIABLE_WRITERS
        .iter()
        .filter(|(writer_type, _)| Some(*writer_type) == effect_type)
        .filter_map(|(_, field)| {
            effect
                .get(*field)
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect()
}

impl RuleEffect {
    pub(super) fn parse(value: &Value, path: &str) -> Result<Self> {
        let obj = fields::object(value, path)?;
        fields::deny_unknown(obj, EFFECT_FIELDS, path)?;
        let effect_type = match obj.get("type") {
            None => {
                return Err(BodyValidationError::new(
                    fields::join(path, "type"),
                    ErrorKind::Missing,
                ));
            }
            Some(value) => fields::choice(value, &EFFECT_TYPES).ok_or_else(|| {
                BodyValidationError::new(fields::join(path, "type"), ErrorKind::InvalidChoice)
            })?,
        };
        let delivery = match obj.get("delivery") {
            None => Delivery::Eager,
            Some(value) => fields::choice(value, &DELIVERIES).ok_or_else(|| {
                BodyValidationError::new(fields::join(path, "delivery"), ErrorKind::InvalidChoice)
            })?,
        };
        let s = |key| fields::opt_str(obj, key, path);
        let list = |key| fields::opt_str_list(obj, key, path);
        let dict = |key| fields::opt_dict(obj, key, path);
        let flag = |key, default| fields::bool_or(obj, key, default, path);
        let effect = Self {
            effect_type,
            when: s("when")?,
            delivery,
            reason: s("reason")?,
            recovery_when: s("recovery_when")?,
            acknowledge_variable: s("acknowledge_variable")?,
            tools: list("tools")?,
            mcp_tools: list("mcp_tools")?,
            command_pattern: s("command_pattern")?,
            command_not_pattern: s("command_not_pattern")?,
            mask_quoted: flag("mask_quoted", false)?,
            resolve_uv_run: flag("resolve_uv_run", true)?,
            variable: s("variable")?,
            value: obj.get("value").cloned().unwrap_or(Value::Null),
            template: s("template")?,
            server: s("server")?,
            tool: s("tool")?,
            arguments: dict("arguments")?,
            background: flag("background", false)?,
            inject_result: flag("inject_result", false)?,
            block_on_failure: flag("block_on_failure", false)?,
            block_on_success: flag("block_on_success", false)?,
            success_variable: s("success_variable")?,
            category: s("category")?,
            message: s("message")?,
            input_updates: dict("input_updates")?,
            auto_approve: flag("auto_approve", false)?,
            permission_decision: fields::opt_choice(
                obj,
                "permission_decision",
                &PERMISSION_DECISIONS,
                path,
            )?,
            updated_permissions: fields::opt_dict_list(obj, "updated_permissions", path)?,
            retry: flag("retry", false)?,
            watch_paths: list("watch_paths")?,
            worktree_path: s("worktree_path")?,
            elicitation_action: fields::opt_choice(
                obj,
                "elicitation_action",
                &ELICITATION_ACTIONS,
                path,
            )?,
            elicitation_content: dict("elicitation_content")?,
            elicitation_error: s("elicitation_error")?,
            skill: s("skill")?,
            command: list("command")?,
            script: s("script")?,
            timeout_seconds: fields::opt_float(obj, "timeout_seconds", path)?,
            handler: s("handler")?,
            scope: fields::opt_choice(obj, "scope", &TOOL_SCOPES, path)?,
        };
        effect.validate(obj, path)?;
        Ok(effect)
    }

    /// `model_post_init`'s refusal (:398-399), then `_validate_required_fields` (:295-391).
    fn validate(&self, obj: &Obj, path: &str) -> Result<()> {
        let invalid = |message| Err(BodyValidationError::new(path, ErrorKind::Invalid(message)));
        let ty = self.effect_type;
        if ty != EffectType::SetToolScope && obj.contains_key("scope") {
            return invalid("scope is only valid on set_tool_scope effects");
        }

        if self.recovery_when.is_some() && ty != EffectType::Block {
            return invalid("recovery_when is only valid on block effects");
        }

        let required: &[&str] = match ty {
            EffectType::Block => &["reason"],
            EffectType::SetVariable => &["variable"],
            EffectType::InjectContext | EffectType::SetDisplayContent => &["template"],
            EffectType::McpCall => &["server", "tool"],
            EffectType::RewriteInput => &["input_updates"],
            EffectType::SetWatchPaths => &["watch_paths"],
            EffectType::SetWorktreePath => &["worktree_path"],
            EffectType::LoadSkill => &["skill"],
            EffectType::RunCommand => &["command"],
            EffectType::ProxyHook => &["handler"],
            EffectType::SetToolScope => &["scope"],
            _ => &[],
        };
        if let Some(missing) = required
            .iter()
            .find(|key| fields::present(obj, key).is_none())
        {
            return Err(BodyValidationError::new(
                fields::join(path, missing),
                ErrorKind::Missing,
            ));
        }

        let timeout_not_positive = self.timeout_seconds.is_some_and(|seconds| seconds <= 0.0);
        if matches!(ty, EffectType::McpCall | EffectType::RunCommand) && timeout_not_positive {
            return invalid("timeout_seconds must be > 0");
        }

        if ty == EffectType::RunCommand {
            if self.command.as_ref().is_none_or(Vec::is_empty) {
                return invalid("run_command requires a non-empty command");
            }
            if self.skill.is_none() != self.script.is_none() {
                return invalid("run_command skill and script must be provided together");
            }
            if self
                .skill
                .as_deref()
                .is_some_and(|skill| skill.trim_matches(fields::is_python_space).is_empty())
            {
                return invalid("run_command skill must be non-empty");
            }
            if let Some(Err(message)) = self.script.as_deref().map(validate_skill_script_path) {
                return invalid(message);
            }
        }

        if ty == EffectType::ProxyHook {
            if timeout_not_positive {
                return invalid("timeout_seconds must be > 0");
            }
            let configured = self.background
                || self.command.as_ref().is_some_and(|items| !items.is_empty())
                || self.script.as_ref().is_some_and(|text| !text.is_empty())
                || self.skill.as_ref().is_some_and(|text| !text.is_empty())
                || self.template.as_ref().is_some_and(|text| !text.is_empty())
                || self.server.as_ref().is_some_and(|text| !text.is_empty())
                || self.tool.as_ref().is_some_and(|text| !text.is_empty())
                || self.arguments.as_ref().is_some_and(|map| !map.is_empty())
                || self.inject_result
                || self.permission_decision.is_some()
                || self
                    .input_updates
                    .as_ref()
                    .is_some_and(|map| !map.is_empty())
                || self.auto_approve
                || self
                    .updated_permissions
                    .as_ref()
                    .is_some_and(|items| !items.is_empty());
            if configured {
                return invalid("proxy_hook forbids a configured execution or permission field");
            }
        }

        if self.success_variable.is_some() && (!self.inject_result || self.background) {
            return invalid("mcp_call success_variable requires inline result injection");
        }

        if ty == EffectType::SetPermissionResponse
            && self.permission_decision.is_none()
            && self.input_updates.is_none()
            && self.updated_permissions.is_none()
        {
            return invalid(
                "set_permission_response requires permission_decision, input_updates or updated_permissions",
            );
        }

        if ty == EffectType::SetElicitation
            && self.elicitation_action.is_none()
            && self.elicitation_content.is_none()
            && self.elicitation_error.is_none()
        {
            return invalid(
                "set_elicitation requires elicitation_action, elicitation_content or elicitation_error",
            );
        }
        Ok(())
    }

    /// A closure-rule effect: a block whose fields other than type, reason and when all hold
    /// their defaults (`model_dump(exclude_defaults=True)`, definitions.py:597-605).
    pub(super) fn is_closure_block(&self) -> bool {
        if self.effect_type != EffectType::Block {
            return false;
        }
        let Value::Object(dump) = self.to_value() else {
            return false;
        };
        dump.iter()
            .filter(|(key, _)| !matches!(key.as_str(), "type" | "reason" | "when"))
            .all(|(key, value)| *value == field_default(key))
    }

    /// `model_dump(mode="json")`.
    pub fn to_value(&self) -> Value {
        let s = fields::opt_string_value;
        let list = fields::opt_list_value;
        let dict =
            |map: &Option<Map<String, Value>>| map.clone().map_or(Value::Null, Value::Object);
        let mut out = Map::new();
        let mut put = |key: &str, value: Value| {
            out.insert(key.to_owned(), value);
        };
        put("type", Value::from(self.effect_type.as_str()));
        put("when", s(&self.when));
        put(
            "delivery",
            Value::from(literal_name(&DELIVERIES, self.delivery)),
        );
        put("reason", s(&self.reason));
        put("recovery_when", s(&self.recovery_when));
        put("acknowledge_variable", s(&self.acknowledge_variable));
        put("tools", list(&self.tools));
        put("mcp_tools", list(&self.mcp_tools));
        put("command_pattern", s(&self.command_pattern));
        put("command_not_pattern", s(&self.command_not_pattern));
        put("mask_quoted", Value::Bool(self.mask_quoted));
        put("resolve_uv_run", Value::Bool(self.resolve_uv_run));
        put("variable", s(&self.variable));
        put("value", self.value.clone());
        put("template", s(&self.template));
        put("server", s(&self.server));
        put("tool", s(&self.tool));
        put("arguments", dict(&self.arguments));
        put("background", Value::Bool(self.background));
        put("inject_result", Value::Bool(self.inject_result));
        put("block_on_failure", Value::Bool(self.block_on_failure));
        put("block_on_success", Value::Bool(self.block_on_success));
        put("success_variable", s(&self.success_variable));
        put("category", s(&self.category));
        put("message", s(&self.message));
        put("input_updates", dict(&self.input_updates));
        put("auto_approve", Value::Bool(self.auto_approve));
        put(
            "permission_decision",
            self.permission_decision.map_or(Value::Null, |item| {
                Value::from(literal_name(&PERMISSION_DECISIONS, item))
            }),
        );
        put(
            "updated_permissions",
            self.updated_permissions
                .as_ref()
                .map_or(Value::Null, |items| {
                    Value::Array(items.iter().cloned().map(Value::Object).collect())
                }),
        );
        put("retry", Value::Bool(self.retry));
        put("watch_paths", list(&self.watch_paths));
        put("worktree_path", s(&self.worktree_path));
        put(
            "elicitation_action",
            self.elicitation_action.map_or(Value::Null, |item| {
                Value::from(literal_name(&ELICITATION_ACTIONS, item))
            }),
        );
        put("elicitation_content", dict(&self.elicitation_content));
        put("elicitation_error", s(&self.elicitation_error));
        put("skill", s(&self.skill));
        put("command", list(&self.command));
        put("script", s(&self.script));
        put(
            "timeout_seconds",
            self.timeout_seconds.map_or(Value::Null, Value::from),
        );
        put("handler", s(&self.handler));
        if let Some(scope) = self.scope {
            put("scope", Value::from(literal_name(&TOOL_SCOPES, scope)));
        }
        Value::Object(out)
    }
}

/// Each field's declared default, as dumped.
fn field_default(key: &str) -> Value {
    match key {
        "delivery" => Value::from("eager"),
        "resolve_uv_run" => Value::Bool(true),
        "mask_quoted" | "background" | "inject_result" | "block_on_failure"
        | "block_on_success" | "auto_approve" | "retry" => Value::Bool(false),
        _ => Value::Null,
    }
}

/// `validate_skill_script_path` (definitions.py:68-77): nonempty after Python whitespace
/// stripping, relative under both POSIX and Windows rules, and free of `..` components.
fn validate_skill_script_path(script: &str) -> std::result::Result<(), &'static str> {
    if script.trim_matches(fields::is_python_space).is_empty() {
        return Err("Skill script path must be non-empty");
    }
    let is_separator = |c: char| c == '/' || c == '\\';
    let mut chars = script.chars();
    let first = chars.next();
    let second = chars.next();
    // POSIX root; Windows UNC/device prefix (two leading separators); Windows drive (any code
    // point followed by ':', as ntpath.splitroot reads it).
    let posix_absolute = first == Some('/');
    let windows_unc = first.is_some_and(is_separator) && second.is_some_and(is_separator);
    let windows_drive = second == Some(':');
    if posix_absolute || windows_unc || windows_drive {
        return Err("Skill script path must be relative");
    }
    if script.split(is_separator).any(|part| part == "..") {
        return Err("Skill script path cannot traverse its scripts directory");
    }
    Ok(())
}

#[cfg(test)]
mod script_path_tests {
    use super::validate_skill_script_path;

    /// Observed from Python's validate_skill_script_path on this checkout.
    #[test]
    fn matches_python_script_path_verdicts() {
        let accepted = [
            "\\x", "a/b.py", "./a", "a/./b", "..a", "a..", "~/x", "a\\b", "a", ":", "\\",
            "\u{200b}", "a\u{85}", "\u{1c}a", "..\0",
        ];
        let refused = [
            "C:x",
            "C:\\x",
            "//h/s/x",
            "\\\\h\\s",
            "a\\..\\b",
            "a/../b",
            " ",
            "",
            "/x",
            "a:b",
            "\\\\?\\c:\\x",
            "..",
            "a/..",
            "x/..\\y",
            "1:x",
            "\\\\",
            "//",
            "/\\x",
            "\\/x",
            "\u{e4}:x",
            "x:",
            ".\\..\\a",
            "a/\\..",
            "\u{1c}",
            "\u{a0}",
            "a//..//b",
        ];
        for script in accepted {
            assert!(validate_skill_script_path(script).is_ok(), "{script:?}");
        }
        for script in refused {
            assert!(validate_skill_script_path(script).is_err(), "{script:?}");
        }
    }
}
