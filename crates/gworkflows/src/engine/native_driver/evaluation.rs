//! One rule pass of an admitted delivery: agent selection, normalization and the pass input.

use serde_json::{Map, Value};

use super::path_host::DeliveryPaths;
use super::{
    CompiledRuleSource, DriverError, DriverStore, HelperError, HelperQueries, LoopScope, PassInput,
    PassMode, PassOutcome, PassProject, RuleHelpers, RuleTriggerEvent, Runner, Selection,
    normalize_tool_fields, pass_error, tool_identity,
};

impl<S: CompiledRuleSource, T: DriverStore> Runner<'_, S, T> {
    pub(super) async fn run_pass(
        &mut self,
        triggers: &[RuleTriggerEvent],
        data: &Map<String, Value>,
        variables: &Map<String, Value>,
        facts: &Map<String, Value>,
        mode: PassMode,
    ) -> Result<PassOutcome, DriverError> {
        // The lifecycle allows an empty list before any pass (core.py:305).
        if triggers.is_empty() {
            return Err(DriverError::InputUnavailable);
        }
        let project_id = match self.project {
            PassProject::GlobalOnly => None,
            PassProject::Project(id) => Some(id),
        };
        // Keep the lifecycle's projected step for audit, including after replay.
        if mode == PassMode::Full {
            self.audit_step = variables.get("current_step").cloned();
        }
        // Resolve selection only when the lifecycle requests a pass, after its observers.
        let driver = self.driver;
        let definition = match variables.get("_agent_type").and_then(Value::as_str) {
            Some(name) if !name.is_empty() => {
                let mut reader = (driver.definitions)();
                let definition_project = project_id.map(|id| id.to_string());
                match reader
                    .named_definition(name, definition_project.as_deref())
                    .await
                {
                    Ok(Some(Ok(record))) if record.enabled => Some(record.rule_selection),
                    Ok(Some(Err(_))) => return Err(DriverError::DefinitionsUnavailable),
                    Ok(_) => None,
                    Err(HelperError::Deadline | HelperError::Cancelled) => {
                        return Err(DriverError::DeadlineExceeded);
                    }
                    Err(_) => return Err(DriverError::SeamUnavailable),
                }
            }
            _ => None,
        };
        let agent = definition.as_ref().map(|selection| Selection {
            name: &selection.name,
            explicit: selection.rules.iter().map(String::as_str).collect(),
            include: selection.include.iter().map(String::as_str).collect(),
            exclude: selection.exclude.iter().map(String::as_str).collect(),
        });
        let mut data = data.clone();
        let can_rewrite_input = self.can_rewrite_input;
        let checkout = &mut self.checkout;
        let path_host = DeliveryPaths::normalized(self.path_host.as_mut(), &mut data, |data| {
            normalize_tool_fields(checkout, data, can_rewrite_input)
        })
        .map_err(|_| DriverError::InputUnavailable)?;
        let input = PassInput {
            triggers,
            event_type: self.hook_type,
            project_id,
            project_path: None,
            data: &data,
            metadata: self.metadata,
            variables,
            is_spawned_agent: self.is_spawned_agent,
            agent: agent.as_ref(),
            tool_classes: self.classes,
            host: &RuleHelpers,
            path_host,
            can_rewrite_input,
        };
        let outcome = driver
            .pass
            .evaluate_normalized(
                &driver.source,
                &input,
                facts,
                &mut self.checkout,
                LoopScope {
                    mode,
                    aggregate_blocks: self.aggregate_blocks,
                    session_queries: self
                        .session_queries
                        .as_deref_mut()
                        .map(|queries| queries as &mut (dyn HelperQueries + Send)),
                    task_queries: None,
                },
                Some(&mut self.allow_evaluations),
            )
            .await
            .map_err(pass_error)?;
        if !outcome.gates.is_empty() {
            self.blocked_tool = tool_identity(&data);
            self.gates.extend(outcome.gates.iter().cloned());
        }
        Ok(outcome)
    }
}
