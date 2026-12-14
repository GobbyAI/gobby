use std::sync::Arc;

use gobby_core::hook_ledger::EpochScope;
use gobby_daemon::hook_rule_queries::evaluate_hook_task_pass;
use gobby_workflows::definitions::{DefinitionsUnavailable, RuleTriggerEvent, StoredRule};
use gobby_workflows::engine::RuleHelpers;
use gobby_workflows::engine::compiled::{
    CompiledRuleSource, CompiledRules, RevisionVector, rule_functions,
};
use gobby_workflows::engine::pass::{Outcome, PassDriver, PassInput};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::seams::memory::ScriptedCheckout;
use gobby_workflows::seams::{CheckoutReads, LocalCheckout};
use gobby_workflows::templates::Templates;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{AWAY, AWAY_TASK, HOME_TASK, PROJECT, SESSION, seeded};

struct FixtureRule(StoredRule);

impl CompiledRuleSource for FixtureRule {
    async fn revisions(&self) -> Result<RevisionVector, DefinitionsUnavailable> {
        Ok(RevisionVector {
            rules: 1,
            agents: 1,
            step_workflows: 1,
        })
    }

    async fn load(
        &self,
        _triggers: &[RuleTriggerEvent],
        _project_id: Option<Uuid>,
    ) -> Result<Vec<StoredRule>, DefinitionsUnavailable> {
        Ok(vec![self.0.clone()])
    }
}

#[test]
fn scoped_task_predicates_use_the_daemon_reader_in_the_dormant_pass() {
    let seed = format!(
        "INSERT INTO tasks (id, project_id, title, seq_num, task_type)
         VALUES ('{HOME_TASK}', '{PROJECT}', 'Home', 9, 'bug'),
                ('{AWAY_TASK}', '{AWAY}', 'Away', 9, 'bug');"
    );
    seeded(&seed, async |pool| {
        let project = PROJECT.parse().expect("fixture project UUID");
        let driver = PassDriver::new(CompiledRules::new(
            Arc::new(rule_functions),
            Arc::new(Templates::new()),
        ));
        let cases = [
            ("admitted_no_commits", "task_has_no_commits(variables.home)"),
            (
                "admitted_type",
                "task_type_in(variables.home, variables.kind)",
            ),
            (
                "foreign_type",
                "task_type_in(variables.away, variables.kind)",
            ),
            (
                "label_grant",
                "task_label_update_allowed(variables.caller, variables.update)",
            ),
        ];
        let effects: Vec<_> = cases
            .iter()
            .map(|(variable, expression)| {
                json!({"type": "set_variable", "variable": variable, "value": format!("False or {expression}")})
            })
            .collect();
        let rule = FixtureRule(StoredRule {
            id: Uuid::from_u128(1),
            project_id: None,
            name: "fixture-task-predicates".into(),
            priority: 1,
            definition: Some(
                json!({"event": "before_tool", "mandatory": true, "effects": effects}),
            ),
            tags: Vec::new(),
            source: "installed".into(),
        });
        let variables = Map::from_iter([
            ("home".into(), json!(HOME_TASK)),
            ("away".into(), json!(AWAY_TASK)),
            ("kind".into(), json!("bug")),
            ("caller".into(), json!(SESSION)),
            (
                "update".into(),
                json!({"task_id": HOME_TASK, "labels": ["fixture"]}),
            ),
        ]);
        let local = LocalCheckout::default();
        let mut node = ScriptedCheckout::default();
        let mut reads = CheckoutReads::new(EpochScope::Local, "", &local, &mut node);
        let input = PassInput {
            triggers: &[RuleTriggerEvent::BeforeTool],
            event_type: "before_tool",
            project_id: Some(project),
            project_path: None,
            data: &Map::new(),
            metadata: &Map::new(),
            variables: &variables,
            is_spawned_agent: false,
            agent: None,
            tool_classes: &ToolClassPolicy::default(),
            host: &RuleHelpers::new(),
            path_host: None,
            can_rewrite_input: false,
        };
        let outcome = evaluate_hook_task_pass(&pool, &driver, &rule, &input, &mut reads, None)
            .await
            .expect("task predicate pass completes");
        assert_eq!(
            cases.map(|(variable, _)| outcome.eager_changes.get(variable).cloned()),
            [true, true, false, false].map(|answer| Some(Value::Bool(answer))),
        );

        let unscoped = PassInput {
            project_id: None,
            ..input
        };
        let outcome = evaluate_hook_task_pass(&pool, &driver, &rule, &unscoped, &mut reads, None)
            .await
            .expect("unscoped task predicate pass completes");
        assert!(outcome.eager_changes.is_empty());
    });
}

#[test]
fn scoped_task_alias_resolves_in_the_dormant_selection_fence() {
    let seed = format!(
        "INSERT INTO tasks (id, project_id, title, seq_num)
         VALUES ('{HOME_TASK}', '{PROJECT}', 'Home', 9),
                ('{AWAY_TASK}', '{AWAY}', 'Away', 9);"
    );
    seeded(&seed, async |pool| {
        let project = PROJECT.parse().expect("fixture project UUID");
        let driver = PassDriver::new(CompiledRules::new(
            Arc::new(rule_functions),
            Arc::new(Templates::new()),
        ));
        let rule = FixtureRule(StoredRule {
            id: Uuid::from_u128(1),
            project_id: None,
            name: "fixture-selection-fence".into(),
            priority: 1,
            definition: Some(json!({
                "event": "before_tool",
                "mandatory": true,
                "when": "pending_selection_fence_calls(variables.requested_task)",
                "effects": [{"type": "block", "reason": "A bound tool call is pending"}],
            })),
            tags: Vec::new(),
            source: "installed".into(),
        });
        let local = LocalCheckout::default();
        let mut node = ScriptedCheckout::default();
        let mut reads = CheckoutReads::new(EpochScope::Local, "", &local, &mut node);
        let mut actual = Vec::new();
        for (project_id, requested_task) in [
            (Some(project), "#9"),
            (Some(project), "lookup-away#9"),
            (Some(project), "#99"),
            (None, "#9"),
            (Some(project), HOME_TASK),
        ] {
            let variables = Map::from_iter([
                ("requested_task".into(), json!(requested_task)),
                ("active_task_id".into(), json!(HOME_TASK)),
                (
                    "task_tool_bindings".into(),
                    json!({"fixture:pending": {
                        "pending": true,
                        "fences_switch": true,
                        "task_id": HOME_TASK,
                    }}),
                ),
            ]);
            let input = PassInput {
                triggers: &[RuleTriggerEvent::BeforeTool],
                event_type: "before_tool",
                project_id,
                project_path: None,
                data: &Map::new(),
                metadata: &Map::new(),
                variables: &variables,
                is_spawned_agent: false,
                agent: None,
                tool_classes: &ToolClassPolicy::default(),
                host: &RuleHelpers::new(),
                path_host: None,
                can_rewrite_input: false,
            };
            let outcome = evaluate_hook_task_pass(&pool, &driver, &rule, &input, &mut reads, None)
                .await
                .expect("selection-fence pass completes");
            actual.push(outcome.outcome);
        }
        assert_eq!(
            actual,
            [
                Outcome::ZeroMatch,
                Outcome::Block,
                Outcome::Block,
                Outcome::Block,
                Outcome::ZeroMatch,
            ],
        );
    });
}
