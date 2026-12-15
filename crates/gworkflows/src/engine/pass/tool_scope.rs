use serde_json::{Map, Value};
use uuid::Uuid;

use crate::definitions::ToolScope;
use crate::matching::selectors::Selection;

use super::super::compiled::{CompiledRuleSource, RevisionVector};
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
        _source: &S,
        _input: ScopeInput<'_>,
    ) -> Result<Option<ScopeDecision>, PassError> {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;

    use crate::definitions::{DefinitionsUnavailable, RuleTriggerEvent, StoredRule};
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
}
