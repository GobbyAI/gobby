use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::condition::value::{Value as ConditionValue, truthy};
use crate::condition::{Args, ConditionError, HelperError, HelperFuture, Scope};
use crate::definitions::{EffectType, RuleTriggerEvent, ToolScope};
use crate::matching::selectors::Selection;

use super::super::compiled::{CompiledCondition, CompiledRuleSource, RevisionVector};
use super::super::selection::{effect_matches_event, selected};
use super::{PassDriver, PassError};

/// The verified project and definition selection for the final canonical operation.
pub struct ScopeInput<'a> {
    pub project_id: Uuid,
    pub selection: &'a Selection<'a>,
    pub audience: ScopeAudience<'a>,
    pub is_spawned_agent: bool,
    pub revision: RevisionVector,
    pub server: &'a str,
    pub tool: &'a str,
    pub arguments: &'a Map<String, Value>,
}

/// The audience fact from the same authority snapshot as the definition selection.
pub enum ScopeAudience<'a> {
    /// An explicit audience, or verified absence of an audience.
    Verified(Option<&'a str>),
    /// The authority snapshot could not establish the audience.
    Unresolved,
}

/// The rule classification and registry proof captured by this evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScopeDecision {
    pub scope: ToolScope,
    pub rule_id: Uuid,
    pub revision: RevisionVector,
}

impl PassDriver {
    /// Classifies one canonical tool operation without running hook effects.
    pub async fn evaluate_tool_scope<S: CompiledRuleSource>(
        &self,
        source: &S,
        input: ScopeInput<'_>,
    ) -> Result<Option<ScopeDecision>, PassError> {
        if input.selection.name.is_empty() || input.server.is_empty() || input.tool.is_empty() {
            return Err(PassError::InputUnavailable);
        }
        let trigger = RuleTriggerEvent::BeforeTool;
        let loaded = self
            .load(source, &[trigger], Some(input.project_id))
            .await?;
        if loaded.revision != input.revision || loaded.invalid != 0 {
            return Err(PassError::DefinitionsUnavailable);
        }

        let data = Map::from_iter([
            ("mcp_server".into(), input.server.into()),
            ("mcp_tool".into(), input.tool.into()),
            (
                "tool_name".into(),
                format!("mcp__{}__{}", input.server, input.tool).into(),
            ),
            ("tool_input".into(), Value::Object(input.arguments.clone())),
        ]);
        // Project only verified authority facts into the shared selector's input.
        let mut selector_facts =
            Map::from_iter([("_agent_type".into(), input.selection.name.into())]);
        if let ScopeAudience::Verified(Some(audience)) = input.audience {
            selector_facts.insert("_audience".into(), audience.into());
        }
        let mut condition_scope = OperationScope { data: &data };
        let mut decision = None;
        for rule in &*loaded.rules {
            if rule.body.event != trigger
                || rule
                    .project_id
                    .is_some_and(|project| project != input.project_id)
            {
                return Err(PassError::DefinitionsUnavailable);
            }
            {
                let mut effects = rule
                    .effects
                    .iter()
                    .filter(|effect| effect.effect.effect_type == EffectType::SetToolScope);
                if effects.clone().next().is_none() {
                    continue;
                }
                let selector_matches = |facts| {
                    selected(
                        rule,
                        &data,
                        facts,
                        input.is_spawned_agent,
                        Some(input.selection),
                    )
                };
                if !selector_matches(&selector_facts) {
                    if let ScopeAudience::Unresolved = input.audience
                        && let Some(required_audience) = rule.body.audience.as_deref()
                        && effects.any(|effect| {
                            effect.effect.command_pattern.is_some()
                                || effect.effect.command_not_pattern.is_some()
                                || effect_matches_event(effect, &data)
                        })
                    {
                        // A hypothetical match only detects missing authority. It cannot
                        // select a rule or supply facts to its conditions.
                        let mut possible_facts = selector_facts.clone();
                        possible_facts.insert("_audience".into(), required_audience.into());
                        if selector_matches(&possible_facts) {
                            return Err(PassError::InputUnavailable);
                        }
                    }
                    continue;
                }
                // This evaluator has canonical MCP facts, not hook replay or shell facts.
                if rule.body.match_.is_some()
                    || effects.clone().any(|effect| {
                        effect.effect.command_pattern.is_some()
                            || effect.effect.command_not_pattern.is_some()
                    })
                {
                    return Err(PassError::InputUnavailable);
                }
                if !effects.any(|effect| effect_matches_event(effect, &data)) {
                    continue;
                }
            }
            if !condition_scope.matches(rule.when.as_ref()).await? {
                continue;
            }
            for effect in &rule.effects {
                if effect.effect.effect_type != EffectType::SetToolScope
                    || !effect_matches_event(effect, &data)
                    || !condition_scope.matches(effect.when.as_ref()).await?
                {
                    continue;
                }
                let scope = effect
                    .effect
                    .scope
                    .ok_or(PassError::DefinitionsUnavailable)?;
                let candidate = ScopeDecision {
                    scope,
                    rule_id: rule.id,
                    revision: loaded.revision,
                };
                match (decision, scope) {
                    (None, _)
                    | (
                        Some(ScopeDecision {
                            scope: ToolScope::VisibleGlobal,
                            ..
                        }),
                        ToolScope::Restrict,
                    ) => {
                        decision = Some(candidate);
                    }
                    _ => {}
                }
            }
        }
        if source.revisions().await.ok() != Some(loaded.revision) {
            return Err(PassError::DefinitionsUnavailable);
        }
        Ok(decision)
    }
}

struct OperationScope<'a> {
    data: &'a Map<String, Value>,
}

impl OperationScope<'_> {
    async fn matches(&mut self, condition: Option<&CompiledCondition>) -> Result<bool, PassError> {
        let Some(condition) = condition else {
            return Ok(true);
        };
        let condition = condition
            .as_ref()
            .map_err(|_| PassError::InputUnavailable)?;
        match condition.evaluate(self).await {
            Ok(value) => Ok(truthy(&value)),
            Err(ConditionError::Deadline | ConditionError::Cancelled) => {
                Err(PassError::DeadlineExceeded)
            }
            Err(ConditionError::Deterministic(_)) => Err(PassError::InputUnavailable),
        }
    }
}

impl Scope for OperationScope<'_> {
    fn variable(&self, name: &str) -> Option<ConditionValue> {
        let value = match name {
            "event" => json!({"event_type": "before_tool", "data": self.data}),
            "tool_input" => self.data.get("tool_input")?.clone(),
            _ => return None,
        };
        ConditionValue::from_json(&value).ok()
    }

    fn has_function(&self, _name: &str) -> bool {
        false
    }

    fn call<'a>(&'a mut self, _name: &'a str, _args: Args) -> HelperFuture<'a> {
        Box::pin(async { Err(HelperError::UnavailableReader) })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use serde_json::json;

    use crate::definitions::{DefinitionsUnavailable, StoredRule};
    use crate::engine::compiled::{CompiledRules, rule_functions};
    use crate::templates::Templates;

    use super::*;

    const REVISION: RevisionVector = RevisionVector {
        rules: 11,
        agents: 22,
        step_workflows: 33,
    };
    const PROJECT: Uuid = Uuid::from_u128(1);
    const RULE: Uuid = Uuid::from_u128(2);

    struct Source(Option<&'static str>);

    impl CompiledRuleSource for Source {
        async fn revisions(&self) -> Result<RevisionVector, DefinitionsUnavailable> {
            Ok(REVISION)
        }

        async fn load(
            &self,
            triggers: &[RuleTriggerEvent],
            project_id: Option<Uuid>,
        ) -> Result<Vec<StoredRule>, DefinitionsUnavailable> {
            assert_eq!(triggers, [RuleTriggerEvent::BeforeTool]);
            assert_eq!(project_id, Some(PROJECT));
            let mut definition = json!({
                "event": "before_tool",
                "effects": [{"type": "set_tool_scope", "scope": "restrict"}]
            });
            if let Some(audience) = self.0 {
                definition["audience"] = json!(audience);
            }
            Ok(vec![StoredRule {
                id: RULE,
                project_id,
                name: "fixture-tool-scope".into(),
                priority: 10,
                definition: Some(definition),
                tags: Vec::new(),
                source: "project".into(),
            }])
        }
    }

    #[tokio::test]
    async fn installed_scope_decision_identifies_the_selected_rule_and_revision() {
        let driver = PassDriver::new(CompiledRules::new(
            Arc::new(rule_functions),
            Arc::new(Templates::new()),
        ));
        let selection = Selection {
            name: "fixture-agent",
            explicit: vec!["fixture-tool-scope"],
            ..Selection::default()
        };
        let decision = driver
            .evaluate_tool_scope(
                &Source(None),
                ScopeInput {
                    project_id: PROJECT,
                    selection: &selection,
                    audience: ScopeAudience::Verified(None),
                    is_spawned_agent: true,
                    revision: REVISION,
                    server: "fixture-server",
                    tool: "fixture-echo",
                    arguments: &Map::new(),
                },
            )
            .await
            .expect("the revision and installed rule are available");
        assert_eq!(
            decision,
            Some(ScopeDecision {
                scope: ToolScope::Restrict,
                rule_id: RULE,
                revision: REVISION,
            })
        );
    }

    #[tokio::test]
    async fn installed_scope_decision_honors_verified_audience() {
        assert_eq!(
            audience_qualified_decision(ScopeAudience::Verified(Some("fixture-audience"))).await,
            Ok(Some(ScopeDecision {
                scope: ToolScope::Restrict,
                rule_id: RULE,
                revision: REVISION,
            }))
        );
    }

    #[tokio::test]
    async fn installed_scope_decision_refuses_unresolved_audience() {
        assert_eq!(
            audience_qualified_decision(ScopeAudience::Unresolved).await,
            Err(PassError::InputUnavailable)
        );
    }

    #[tokio::test]
    async fn installed_scope_decision_skips_verified_audience_mismatch() {
        assert_eq!(
            audience_qualified_decision(ScopeAudience::Verified(Some("different-audience"))).await,
            Ok(None)
        );
    }

    async fn audience_qualified_decision(
        audience: ScopeAudience<'_>,
    ) -> Result<Option<ScopeDecision>, PassError> {
        let driver = PassDriver::new(CompiledRules::new(
            Arc::new(rule_functions),
            Arc::new(Templates::new()),
        ));
        let selection = Selection {
            name: "fixture-agent",
            explicit: vec!["fixture-tool-scope"],
            ..Selection::default()
        };
        driver
            .evaluate_tool_scope(
                &Source(Some("fixture-audience")),
                ScopeInput {
                    project_id: PROJECT,
                    selection: &selection,
                    audience,
                    is_spawned_agent: true,
                    revision: REVISION,
                    server: "fixture-server",
                    tool: "fixture-echo",
                    arguments: &Map::new(),
                },
            )
            .await
    }

    struct ScopedRules {
        change_revision: bool,
        loaded: AtomicBool,
    }

    impl CompiledRuleSource for ScopedRules {
        async fn revisions(&self) -> Result<RevisionVector, DefinitionsUnavailable> {
            Ok(
                if self.change_revision && self.loaded.load(Ordering::Relaxed) {
                    RevisionVector {
                        agents: REVISION.agents + 1,
                        ..REVISION
                    }
                } else {
                    REVISION
                },
            )
        }

        async fn load(
            &self,
            triggers: &[RuleTriggerEvent],
            project_id: Option<Uuid>,
        ) -> Result<Vec<StoredRule>, DefinitionsUnavailable> {
            self.loaded.store(true, Ordering::Relaxed);
            let mut rows = Source(None).load(triggers, project_id).await?;
            let restriction = &mut rows[0];
            restriction.definition = Some(json!({
                "event": "before_tool",
                "effects": [{
                    "type": "set_tool_scope",
                    "scope": "restrict",
                    "mcp_tools": ["fixture-server:fixture-echo"],
                    "when": "tool_input.get('intent') == 'fixture'"
                }]
            }));
            rows.insert(
                0,
                StoredRule {
                    id: Uuid::from_u128(3),
                    project_id,
                    name: "fixture-global".into(),
                    priority: 20,
                    definition: Some(json!({
                        "event": "before_tool",
                        "effects": [{"type": "set_tool_scope", "scope": "visible_global"}]
                    })),
                    tags: Vec::new(),
                    source: "project".into(),
                },
            );
            Ok(rows)
        }
    }

    #[tokio::test]
    async fn a_matching_restriction_takes_precedence_over_a_grant() {
        assert_eq!(
            classify_fixture(false).await.unwrap().unwrap().rule_id,
            RULE
        );
    }

    #[tokio::test]
    async fn a_revision_change_during_evaluation_invalidates_the_decision() {
        assert_eq!(
            classify_fixture(true).await,
            Err(PassError::DefinitionsUnavailable),
        );
    }

    async fn classify_fixture(change_revision: bool) -> Result<Option<ScopeDecision>, PassError> {
        let driver = PassDriver::new(CompiledRules::new(
            Arc::new(rule_functions),
            Arc::new(Templates::new()),
        ));
        let selection = Selection {
            name: "fixture-agent",
            explicit: vec!["fixture-global", "fixture-tool-scope"],
            ..Selection::default()
        };
        driver
            .evaluate_tool_scope(
                &ScopedRules {
                    change_revision,
                    loaded: AtomicBool::new(false),
                },
                ScopeInput {
                    project_id: PROJECT,
                    selection: &selection,
                    audience: ScopeAudience::Verified(None),
                    is_spawned_agent: true,
                    revision: REVISION,
                    server: "fixture-server",
                    tool: "fixture-echo",
                    arguments: &Map::from_iter([("intent".into(), "fixture".into())]),
                },
            )
            .await
    }
}
