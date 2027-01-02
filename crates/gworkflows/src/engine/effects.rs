//! Non-block effect application (`effects.py`). An eligible `mcp_call` runs through the host's
//! inline port when one is lent; other calls and `proxy_hook` are deferred to the caller, and
//! `run_command` runs through the caller's command runner port.

mod command;
mod external;
mod inline;

use gobby_core::postgres_pool::FenceCapture;
use serde_json::{Map, Value as Json};

use crate::definitions::{Delivery, EffectType, RuleEffect, ToolScope};
use crate::seams::NodeCheckoutBackend;

use super::PassError;
use super::agent_tools::is_reserved;
use super::compiled::{CompiledEffect, CompiledRule};
use super::lifecycle::is_gobby_call_tool;
use super::pass::{DeferredProxyHook, Run};
use super::selection::event_tool_input;
use super::skill_loading::single_directive;

/// `_TOOL_INPUT_FIELD_ALIASES`: provider field, canonical field.
const TOOL_INPUT_FIELD_ALIASES: [(&str, &str); 6] = [
    ("cmd", "command"),
    ("CommandLine", "command"),
    ("Cwd", "cwd"),
    ("TargetFile", "file_path"),
    ("AbsolutePath", "file_path"),
    ("DirectoryPath", "file_path"),
];

/// Whether a `set_variable` string value is an expression (`EffectsMixin.is_expression`): a
/// marker appears once whitespace outside string literals is collapsed, as YAML folding leaves
/// newlines Python's `_normalize_expr` removes. Text the normalizer refuses (Python raises
/// `IndentationError` there) counts as an expression, so evaluation reports the refusal.
pub(crate) fn is_expression(text: &str) -> bool {
    crate::condition::normalize(text).map_or(true, |normalized| {
        EXPRESSION_MARKERS
            .iter()
            .any(|mark| normalized.contains(mark))
    })
}

/// Substrings that mark a `set_variable` string value as an expression.
const EXPRESSION_MARKERS: [&str; 11] = [
    "assistant_response_matches_any(",
    "variables.",
    "event.",
    "tool_input.",
    " + ",
    " - ",
    " and ",
    " or ",
    " not ",
    ".get(",
    "len(",
];

impl<B: NodeCheckoutBackend + Send> Run<'_, '_, '_, '_, '_, B> {
    /// Apply one selected non-block effect; true when it took effect.
    pub(super) async fn apply(
        &mut self,
        rule: &CompiledRule,
        compiled: &CompiledEffect,
    ) -> Result<bool, PassError> {
        let effect = &compiled.effect;
        match effect.effect_type {
            EffectType::SetVariable => self.set_variable(rule, effect).await,
            EffectType::InjectContext => {
                let Some(template) = &effect.template else {
                    return Ok(false);
                };
                let text = self.render(template).await?;
                if text.trim().is_empty() {
                    return Ok(false);
                }
                self.context.push((format!("rule:{}", rule.name), text));
                Ok(true)
            }
            EffectType::LoadSkill => {
                let Some(skill) = effect.skill.as_deref().filter(|skill| !skill.is_empty()) else {
                    return Ok(false);
                };
                self.context
                    .push((format!("skill:{skill}"), single_directive(skill)));
                Ok(true)
            }
            EffectType::SetDisplayContent => {
                let Some(template) = &effect.template else {
                    return Ok(false);
                };
                self.response.display_content = Some(self.render(template).await?);
                Ok(true)
            }
            EffectType::RewriteInput => {
                if let Some(updates) = effect.input_updates.as_ref().filter(|map| !map.is_empty()) {
                    let updates = self.render_map(updates).await?;
                    let updates = call_tool_updates(self.data(), updates);
                    self.rewrite_input(updates);
                }
                self.response.auto_approve |= effect.auto_approve;
                Ok(true)
            }
            EffectType::SetPermissionResponse => {
                if effect.permission_decision.is_some() {
                    self.response.permission_decision = effect.permission_decision;
                }
                if let Some(updates) = &effect.input_updates {
                    let updates = self.render_map(updates).await?;
                    self.rewrite_input(updates);
                }
                if let Some(permissions) = &effect.updated_permissions {
                    let mut rendered = Vec::with_capacity(permissions.len());
                    for permission in permissions {
                        rendered.push(self.render_map(permission).await?);
                    }
                    self.response.updated_permissions = Some(rendered);
                }
                Ok(true)
            }
            EffectType::SetRetry => {
                self.response.retry = effect.retry;
                Ok(true)
            }
            EffectType::SetWatchPaths => {
                let mut paths = Vec::new();
                for path in effect.watch_paths.iter().flatten() {
                    paths.push(self.render(path).await?);
                }
                self.response.watch_paths = Some(paths);
                Ok(true)
            }
            EffectType::SetWorktreePath => {
                let Some(path) = &effect.worktree_path else {
                    return Ok(false);
                };
                self.response.worktree_path = Some(self.render(path).await?);
                Ok(true)
            }
            EffectType::SetElicitation => {
                self.response.elicitation_action = effect.elicitation_action;
                if let Some(content) = &effect.elicitation_content {
                    self.response.elicitation_content = Some(self.render_map(content).await?);
                }
                if let Some(error) = &effect.elicitation_error {
                    self.response.elicitation_error = Some(self.render(error).await?);
                }
                Ok(true)
            }
            EffectType::ProxyHook => {
                self.proxy_hooks.push(DeferredProxyHook {
                    rule_id: rule.id,
                    rule_name: rule.name.clone(),
                    effect: effect.clone(),
                });
                Ok(true)
            }
            EffectType::SetToolScope => {
                let Some(scope) = effect.scope else {
                    return Ok(false);
                };
                if self.tool_scope != Some(ToolScope::Restrict) {
                    self.tool_scope = Some(scope);
                }
                Ok(true)
            }
            EffectType::Observe => self.observe(rule, effect).await,
            // A hook whose write fence refused it starts nothing more: the fence cannot stop a
            // call or a process, and a replay runs the hook again.
            EffectType::McpCall | EffectType::RunCommand if FenceCapture::current_refused() => {
                Ok(false)
            }
            EffectType::McpCall => {
                let arguments = self.mcp_arguments(effect).await?;
                if let Some(arguments) = self.inline_mcp_call(rule, effect, arguments).await {
                    self.defer_mcp_call(effect, arguments);
                }
                Ok(true)
            }
            EffectType::RunCommand => self.run_command(rule, effect).await,
            // Blocks become gates in the pass.
            EffectType::Block => Ok(false),
        }
    }

    async fn set_variable(
        &mut self,
        rule: &CompiledRule,
        effect: &RuleEffect,
    ) -> Result<bool, PassError> {
        let Some(name) = &effect.variable else {
            return Ok(false);
        };
        let installs_policy = name == "project_policy" && rule.source == "installed";
        if is_reserved(name) && !installs_policy && !rule.is_internal() {
            return Ok(false);
        }
        let value = match &effect.value {
            Json::String(text) if text.contains("{{") => coerce(self.render(text).await?),
            Json::String(text) if is_expression(text) => match self.expression(text).await? {
                Some(value) => value,
                None => return Ok(false),
            },
            literal => literal.clone(),
        };
        self.variables.insert(name.clone(), value.clone());
        if effect.delivery == Delivery::OnReceipt {
            self.receipt_variables.insert(name.clone(), value.clone());
        }
        self.eager_changes.insert(name.clone(), value);
        Ok(true)
    }

    /// `modified_input = {**base, **provider_native_input_updates(raw, updates)}`, where the
    /// base is the input an earlier effect already rewrote, else the event's own tool input
    /// (`_raw_tool_input`, else `tool_input`). With neither an object, the updates stand alone
    /// (evaluation.py:202-206); `arguments` is never a base.
    fn rewrite_input(&mut self, updates: Map<String, Json>) {
        let data = self.data();
        let raw = data
            .get("_raw_tool_input")
            .and_then(Json::as_object)
            .or_else(|| event_tool_input(data))
            .cloned();
        let (native, base) = match raw {
            Some(raw) => (provider_native_input_updates(&raw, updates), raw),
            None => (updates, Map::new()),
        };
        let mut modified = self.response.modified_input.take().unwrap_or(base);
        modified.extend(native);
        self.response.modified_input = Some(modified);
    }

    async fn render_map(
        &mut self,
        map: &Map<String, Json>,
    ) -> Result<Map<String, Json>, PassError> {
        let mut rendered = Map::with_capacity(map.len());
        for (key, value) in map {
            rendered.insert(key.clone(), self.render_value(value).await?);
        }
        Ok(rendered)
    }

    async fn render_value(&mut self, value: &Json) -> Result<Json, PassError> {
        Ok(match value {
            Json::String(text) => Json::String(self.render(text).await?),
            Json::Array(items) => {
                let mut rendered = Vec::with_capacity(items.len());
                for item in items {
                    rendered.push(Box::pin(self.render_value(item)).await?);
                }
                Json::Array(rendered)
            }
            Json::Object(map) => Json::Object(Box::pin(self.render_map(map)).await?),
            other => other.clone(),
        })
    }
}

/// A rendered `set_variable` value: booleans and numbers keep their type.
fn coerce(text: String) -> Json {
    if text.eq_ignore_ascii_case("true") {
        return Json::Bool(true);
    }
    if text.eq_ignore_ascii_case("false") {
        return Json::Bool(false);
    }
    if let Ok(number) = text.parse::<i64>() {
        return Json::from(number);
    }
    if let Some(number) = text
        .parse::<f64>()
        .ok()
        .and_then(serde_json::Number::from_f64)
    {
        return Json::Number(number);
    }
    Json::String(text)
}

/// What a `rewrite_input` effect changes: for the proxy's `call_tool` the updates apply to the
/// call's own `arguments`, where JSON text is decoded and anything but an object counts as empty
/// (effects.py:264-283). Every other tool takes the updates as they are.
fn call_tool_updates(data: &Map<String, Json>, updates: Map<String, Json>) -> Map<String, Json> {
    let name = data.get("tool_name").and_then(Json::as_str);
    if !name.is_some_and(is_gobby_call_tool) {
        return updates;
    }
    let mut arguments = match event_tool_input(data).and_then(|input| input.get("arguments")) {
        Some(Json::Object(arguments)) => arguments.clone(),
        Some(Json::String(text)) => serde_json::from_str(text).unwrap_or_default(),
        _ => Map::new(),
    };
    arguments.extend(updates);
    Map::from_iter([("arguments".to_owned(), Json::Object(arguments))])
}

/// Canonical updates moved onto the field names the CLI sent; an update that already names
/// the provider field wins.
pub(super) fn provider_native_input_updates(
    raw: &Map<String, Json>,
    mut updates: Map<String, Json>,
) -> Map<String, Json> {
    for (provider, canonical) in TOOL_INPUT_FIELD_ALIASES {
        if updates.contains_key(canonical)
            && raw.contains_key(provider)
            && !raw.contains_key(canonical)
            && let Some(value) = updates.remove(canonical)
        {
            updates.entry(provider).or_insert(value);
        }
    }
    updates
}
