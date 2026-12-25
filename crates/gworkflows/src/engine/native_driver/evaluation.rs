//! A rule pass of an admitted delivery and its audit observations.

use std::collections::HashSet;

use serde_json::{Map, Value};
use uuid::Uuid;

use crate::engine::driver::{DriverOutcome, RuleAuditRecord, RuleResult};
use crate::event::HookEvent;

use super::path_host::DeliveryPaths;
use super::rule_helpers::DeliveryHelpers;
use super::{
    CompiledRuleSource, DriverError, DriverStore, HelperError, HelperQueries, LoopScope, PassInput,
    PassMode, PassOutcome, PassProject, RuleTriggerEvent, Runner, Selection, TaskQueries,
    pass_error, tool_identity,
};
use crate::normalize::normalize_tool_fields;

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
            project_path: self.project_path.as_deref(),
            data: &data,
            metadata: self.metadata,
            variables,
            is_spawned_agent: self.is_spawned_agent,
            agent: agent.as_ref(),
            tool_classes: self.classes,
            host: &DeliveryHelpers {
                inline_mcp: self.inline_mcp.as_deref(),
                commands: self.commands.as_ref(),
            },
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
                    task_queries: self
                        .task_queries
                        .as_deref_mut()
                        .map(|queries| queries as &mut (dyn TaskQueries + Send)),
                    source: Some(self.session_source),
                },
                Some(&mut self.observations),
            )
            .await
            .map_err(pass_error)?;
        if !outcome.gates.is_empty() {
            self.blocked_tool = tool_identity(&data);
            self.gates.extend(outcome.gates.iter().cloned());
        }
        Ok(outcome)
    }

    pub(super) async fn record_rule_audits(
        &mut self,
        outcome: &mut DriverOutcome,
        event: &HookEvent,
        session_id: Option<Uuid>,
        latency_ms: f64,
    ) {
        let wire = event.event_type.as_str();
        let audit_session = session_id.map(|id| id.to_string()).unwrap_or_default();
        let record = |rule_name, result, latency_ms| RuleAuditRecord {
            rule_name,
            result,
            event: wire.to_owned(),
            session_id: audit_session.clone(),
            latency_ms,
        };
        let records = &mut outcome.audit_records;
        records.extend(self.observations.allows.drain(..).map(|evaluation| {
            record(
                evaluation.rule_name,
                RuleResult::Allow,
                evaluation.latency_ms,
            )
        }));
        records.extend(
            self.gates
                .iter()
                .map(|gate| record(gate.rule_name.clone(), RuleResult::Block, latency_ms)),
        );
        for suppression in self.observations.suppressions.drain(..) {
            records.push(record(suppression.rule_name.into(), RuleResult::Allow, 0.0));
            if let Some(session_id) = session_id {
                let mut seen = HashSet::new();
                let rules: Vec<_> = suppression
                    .blocked_rules
                    .iter()
                    .map(String::as_str)
                    .filter(|name| seen.insert(*name))
                    .collect();
                // evaluation.py:450-465 and block_audit.py:59 cap the durable reason in characters.
                let reason: String = format!(
                    "Suppressed {} turn_end stop gate(s) for {} (session {session_id}): {}",
                    suppression.gate_count,
                    suppression.cause,
                    rules.join(", ")
                )
                .chars()
                .take(4096)
                .collect();
                let step = suppression
                    .step
                    .as_deref()
                    .map(str::trim)
                    .filter(|step| !step.is_empty())
                    .unwrap_or("-");
                let tool = tool_identity(&event.data);
                let tool = if tool.is_empty() { "-" } else { tool.as_str() };
                self.driver
                    .store
                    .audit_suppression(session_id, step, tool, suppression.rule_name, &reason)
                    .await;
            }
            records.extend(
                suppression
                    .blocked_rules
                    .into_iter()
                    .map(|name| record(name, RuleResult::Block, latency_ms)),
            );
        }
    }
}
