//! Read-only authorization for the native public config patch.

use std::sync::Arc;

use serde_json::{Map, Value as Json, json};
use uuid::Uuid;

use crate::condition::helpers::{
    self,
    sessions::{HelperQueries, Reads},
};
use crate::condition::rule_queries::SessionRole;
use crate::condition::value::{Value, truthy};
use crate::condition::{Args, HelperError, HelperFuture, Scope};
use crate::definitions::{
    EffectType, PermissionDecision, RuleDefinitionBody, RuleEffect, RuleTriggerEvent,
};
use crate::matching::selectors::{Selection, binds_named_definition};
use crate::templates::Templates;

use super::super::compiled::{CompiledCondition, CompiledRuleSource, CompiledRules};
use super::super::selection::selected;
use super::PassDriver;

const EVENT: RuleTriggerEvent = RuleTriggerEvent::ConfigPatchAuthorization;
const TOOL: &str = "gobby-config:patch_config_values";
const CAPABILITY_HELPER: &str = "session_has_capability";

/// Identity verified by native admission before asking installed policy.
pub struct ConfigPatchAuthorization {
    pub project_id: Uuid,
    pub session_id: Uuid,
}

pub enum ConfigPatchVerdict {
    Allow,
    Deny(Option<String>),
}

/// Policy could not be read or evaluated as a pure authorization decision.
#[derive(Debug)]
pub struct ConfigPolicyUnavailable;

impl PassDriver {
    /// Compile authorization conditions against the read-only helper vocabulary.
    pub fn for_config_patch() -> Self {
        Self::new(CompiledRules::new(
            Arc::new(|name: &str| name == CAPABILITY_HELPER),
            Arc::new(Templates::new()),
        ))
    }

    pub async fn authorize_config_patch(
        &self,
        source: &impl CompiledRuleSource,
        actor: &ConfigPatchAuthorization,
        queries: &mut (impl HelperQueries + Send),
    ) -> Result<ConfigPatchVerdict, ConfigPolicyUnavailable> {
        let load = self
            .load(source, &[EVENT], Some(actor.project_id))
            .await
            .map_err(|_| ConfigPolicyUnavailable)?;
        if load.invalid != 0 {
            return Err(ConfigPolicyUnavailable);
        }

        let session_id = actor.session_id.to_string();
        let project_id = actor.project_id.to_string();
        let mut reads = Reads::new(queries);
        let session = reads
            .session(&session_id, Some(&project_id))
            .await
            .map_err(|_| ConfigPolicyUnavailable)?
            .ok_or(ConfigPolicyUnavailable)?;
        let role = reads
            .role(&session_id)
            .await
            .map_err(|_| ConfigPolicyUnavailable)?;
        let definition = match role {
            SessionRole::Admitted(Some(Json::String(name))) => {
                match reads
                    .named_definition(&name, Some(&project_id))
                    .await
                    .map_err(|_| ConfigPolicyUnavailable)?
                {
                    Some(Ok(record)) if record.enabled => Some(record),
                    None if !binds_named_definition(Some(&name)) => None,
                    _ => return Err(ConfigPolicyUnavailable),
                }
            }
            SessionRole::Admitted(None) => None,
            _ => return Err(ConfigPolicyUnavailable),
        };
        let agent = definition.as_ref().map(|record| {
            let selection = &record.rule_selection;
            Selection {
                name: &selection.name,
                explicit: selection.rules.iter().map(String::as_str).collect(),
                include: selection.include.iter().map(String::as_str).collect(),
                exclude: selection.exclude.iter().map(String::as_str).collect(),
            }
        });
        let variables = Map::from_iter(
            definition
                .as_ref()
                .map(|record| ("_agent_type".into(), json!(record.name))),
        );
        let data = Map::from_iter([("tool_name".into(), json!(TOOL))]);
        let event = json!({
            "event_type": EVENT.as_str(),
            "data": data,
            "metadata": {"_platform_session_id": session_id, "_platform_project_id": project_id},
            "source": null,
        });
        let mut scope = AuthorizationScope {
            event,
            session_id: &session_id,
            reads,
        };
        let rules = load.rules.iter().filter(|rule| {
            selected(
                rule,
                &data,
                &variables,
                session.agent_run_id.is_some(),
                agent.as_ref(),
            )
        });
        for rule in rules.clone() {
            if rule.when.as_ref().is_some_and(Result::is_err) {
                return Err(ConfigPolicyUnavailable);
            }
            for effect in &rule.effects {
                validate_effect(&effect.effect)?;
                if effect.when.as_ref().is_some_and(Result::is_err) {
                    return Err(ConfigPolicyUnavailable);
                }
            }
        }

        let mut allowed = false;
        let mut denied = false;
        let mut reason = None;
        for rule in rules {
            if !matches_condition(rule.when.as_ref(), &mut scope).await? {
                continue;
            }
            for effect in &rule.effects {
                if !matches_condition(effect.when.as_ref(), &mut scope).await? {
                    continue;
                }
                match (effect.effect.effect_type, effect.effect.permission_decision) {
                    (EffectType::Block, _) => {
                        denied = true;
                        if reason.is_none() {
                            reason.clone_from(&effect.effect.reason);
                        }
                    }
                    (_, Some(PermissionDecision::Allow)) => allowed = true,
                    (_, Some(PermissionDecision::Deny)) => denied = true,
                    _ => return Err(ConfigPolicyUnavailable),
                }
            }
        }
        // A rule/definition revision change during the read invalidates this request's
        // verdict. The caller also binds it to one config write with its revision CAS.
        if source
            .revisions()
            .await
            .map_err(|_| ConfigPolicyUnavailable)?
            != load.revision
        {
            return Err(ConfigPolicyUnavailable);
        }
        Ok(if allowed && !denied {
            ConfigPatchVerdict::Allow
        } else {
            ConfigPatchVerdict::Deny(reason)
        })
    }
}

fn validate_effect(effect: &RuleEffect) -> Result<(), ConfigPolicyUnavailable> {
    let bare = match (effect.effect_type, effect.permission_decision) {
        (EffectType::Block, None)
            if effect
                .reason
                .as_ref()
                .is_some_and(|reason| !reason.trim().is_empty()) =>
        {
            json!({"type": "block", "reason": effect.reason, "when": effect.when})
        }
        (EffectType::SetPermissionResponse, Some(PermissionDecision::Allow)) => {
            json!({"type": "set_permission_response", "permission_decision": "allow", "when": effect.when})
        }
        (EffectType::SetPermissionResponse, Some(PermissionDecision::Deny)) => {
            json!({"type": "set_permission_response", "permission_decision": "deny", "when": effect.when})
        }
        _ => return Err(ConfigPolicyUnavailable),
    };
    let canonical = RuleDefinitionBody::parse(&json!({"event": EVENT.as_str(), "effects": [bare]}))
        .map_err(|_| ConfigPolicyUnavailable)?;
    if canonical.effects.as_slice() != std::slice::from_ref(effect) {
        return Err(ConfigPolicyUnavailable);
    }
    Ok(())
}

async fn matches_condition(
    condition: Option<&CompiledCondition>,
    scope: &mut (dyn Scope + Send),
) -> Result<bool, ConfigPolicyUnavailable> {
    let Some(condition) = condition else {
        return Ok(true);
    };
    condition
        .as_ref()
        .map_err(|_| ConfigPolicyUnavailable)?
        .evaluate(scope)
        .await
        .map(|value| truthy(&value))
        .map_err(|_| ConfigPolicyUnavailable)
}

struct AuthorizationScope<'a, Q: HelperQueries + Send> {
    event: Json,
    session_id: &'a str,
    reads: Reads<'a, Q>,
}

impl<Q: HelperQueries + Send> Scope for AuthorizationScope<'_, Q> {
    fn variable(&self, name: &str) -> Option<Value> {
        if name == "event" {
            Value::from_json(&self.event).ok()
        } else {
            None
        }
    }

    fn has_function(&self, name: &str) -> bool {
        name == CAPABILITY_HELPER
    }

    fn call<'a>(&'a mut self, name: &'a str, args: Args) -> HelperFuture<'a> {
        Box::pin(async move {
            let caller = args.positional.first().or_else(|| {
                args.keywords
                    .iter()
                    .find(|(key, _)| key.as_ref() == "caller_id")
                    .map(|(_, value)| value)
            });
            if name != CAPABILITY_HELPER
                || !matches!(caller, Some(Value::Str(id)) if id.as_ref() == self.session_id)
            {
                return Err(HelperError::Exception);
            }
            helpers::call_session_helper(&mut self.reads, name, &args)
                .await
                .unwrap_or(Err(HelperError::Exception))
        })
    }
}
