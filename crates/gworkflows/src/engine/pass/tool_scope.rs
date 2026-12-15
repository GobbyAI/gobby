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
    pub is_spawned_agent: bool,
    pub revision: RevisionVector,
    pub server: &'a str,
    pub tool: &'a str,
    pub arguments: &'a Map<String, Value>,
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

    struct Source;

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
            Ok(vec![StoredRule {
                id: RULE,
                project_id,
                name: "fixture-tool-scope".into(),
                priority: 10,
                definition: Some(json!({
                    "event": "before_tool",
                    "effects": [{"type": "set_tool_scope", "scope": "restrict"}]
                })),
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
                &Source,
                ScopeInput {
                    project_id: PROJECT,
                    selection: &selection,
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
}
