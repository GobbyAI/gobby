//! External effects the pass produces but never executes (workflows/engine/effects.py:127-254).

use chrono::{SecondsFormat, Utc};
use serde_json::{Map, Value as Json, json};

use crate::definitions::RuleEffect;
use crate::seams::NodeCheckoutBackend;

use super::super::PassError;
use super::super::compiled::CompiledRule;
use super::super::pass::Run;

const OBSERVATIONS: &str = "_observations";
/// effects.py:30-32: the log lives in the session variables, so it keeps the newest entries.
const MAX_OBSERVATIONS: usize = 20;

impl<B: NodeCheckoutBackend + Send> Run<'_, '_, '_, '_, '_, B> {
    /// Append the rendered observation to the session's bounded log. A stored value that is
    /// not a list starts a fresh log.
    pub(super) async fn observe(
        &mut self,
        rule: &CompiledRule,
        effect: &RuleEffect,
    ) -> Result<bool, PassError> {
        let message = self.render(effect.message.as_deref().unwrap_or("")).await?;
        let mut log = match self.variables.get(OBSERVATIONS) {
            Some(Json::Array(entries)) => entries.clone(),
            _ => Vec::new(),
        };
        log.push(json!({
            "category": effect.category.as_deref().filter(|category| !category.is_empty()).unwrap_or("general"),
            "message": message,
            "timestamp": Utc::now().to_rfc3339_opts(SecondsFormat::Micros, false),
            "rule": rule.name,
        }));
        let log = Json::Array(log.split_off(log.len().saturating_sub(MAX_OBSERVATIONS)));
        self.variables.insert(OBSERVATIONS.into(), log.clone());
        self.eager_changes.insert(OBSERVATIONS.into(), log);
        Ok(true)
    }

    /// Render the call's arguments once for whichever path runs it. Only top-level strings
    /// render.
    pub(super) async fn mcp_arguments(
        &mut self,
        effect: &RuleEffect,
    ) -> Result<Map<String, Json>, PassError> {
        let mut arguments = Map::new();
        for (key, value) in effect.arguments.iter().flatten() {
            let value = match value {
                Json::String(text) => Json::String(self.render(text).await?),
                other => other.clone(),
            };
            arguments.insert(key.clone(), value);
        }
        Ok(arguments)
    }

    /// Queue the call in `metadata.mcp_calls` for the caller to dispatch after the pass, as
    /// Python does without an inline dispatcher.
    pub(super) fn defer_mcp_call(&mut self, effect: &RuleEffect, arguments: Map<String, Json>) {
        let mut call = json!({
            "server": effect.server,
            "tool": effect.tool,
            "arguments": arguments,
            "background": effect.background,
            "inject_result": effect.inject_result,
            "block_on_failure": effect.block_on_failure,
            "block_on_success": effect.block_on_success,
        });
        if let Some(timeout) = effect.timeout_seconds {
            call["timeout_seconds"] = json!(timeout);
        }
        match self
            .response
            .metadata
            .entry("mcp_calls")
            .or_insert_with(|| Json::Array(Vec::new()))
        {
            Json::Array(calls) => calls.push(call),
            other => *other = Json::Array(vec![call]),
        }
    }
}
