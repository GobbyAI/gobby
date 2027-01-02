//! A rule pass of an admitted delivery and its audit observations.

use std::collections::HashSet;
use std::time::Instant;

use gobby_core::postgres_pool::FenceCapture;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::engine::driver::{DriverOutcome, RuleAuditRecord, RuleResult};
use crate::engine::pass::RuleBlockMetric;
use crate::event::{HookDecision, HookEvent};

use super::path_host::DeliveryPaths;
use super::rule_helpers::DeliveryHelpers;
use super::{
    BlockAuditRow, CompiledRuleSource, DriverError, DriverStore, HelperError, HelperQueries,
    LoopScope, PassInput, PassMode, PassOutcome, PassProject, RuleTriggerEvent, Runner, Selection,
    TaskQueries, block_audit_rows, pass_error, tool_identity,
};
use crate::normalize::normalize_tool_fields;

/// Durable rule audits and measurements for one admitted hook.
pub struct RuleAuditBatch<'a> {
    pub session_id: Option<Uuid>,
    pub step: &'a str,
    pub tool: &'a str,
    pub blocks: &'a [BlockAuditRow<'a>],
    pub suppression_tool: &'a str,
    pub suppressions: &'a [SuppressionAudit],
    pub metrics: &'a [RuleBlockMetric],
    pub deadline: Instant,
}

/// The allow audit for a set of suppressed turn-end gates.
pub struct SuppressionAudit {
    pub step: String,
    pub rule_name: &'static str,
    pub reason: String,
}

/// `step`, a store step after the rules decided. A hook that decides on a tool is the one that has
/// a cutoff: its finished block goes out with its own reason although the step failed. Any other
/// outcome ends with the step's error.
pub(super) fn block_survives<R: Default>(
    outcome: &DriverOutcome,
    step: Result<R, DriverError>,
) -> Result<R, DriverError> {
    match step {
        Err(_)
            if FenceCapture::cutoff().is_some()
                && outcome.response.decision == HookDecision::Block =>
        {
            tracing::warn!("A blocked tool is answered although a step after its decision failed");
            Ok(R::default())
        }
        step => step,
    }
}

/// The variable saying that a session's variable defaults are loaded.
pub(super) const DEFAULTS_MARKER: &str = "_variable_defaults_loaded";

/// `snapshot` with the marker that its variable defaults are loaded (hooks.py:454-477). The load
/// already lays the defaults under the stored values, so the marker is all a pass adds. It is
/// written once, for `stored`, the session whose variables were read.
pub(super) async fn with_defaults_marker<T: DriverStore>(
    store: &T,
    stored: Option<Uuid>,
    mut snapshot: Map<String, Value>,
) -> Result<Map<String, Value>, DriverError> {
    if snapshot.contains_key(DEFAULTS_MARKER) {
        return Ok(snapshot);
    }
    if let Some(session_id) = stored {
        match store.mark_defaults_loaded(session_id).await {
            Err(DriverError::DeadlineExceeded) => return Err(DriverError::DeadlineExceeded),
            Err(error) => {
                tracing::warn!(%session_id, ?error, "Could not store the variable defaults marker");
            }
            Ok(()) => {}
        }
    }
    snapshot.insert(DEFAULTS_MARKER.to_owned(), Value::Bool(true));
    Ok(snapshot)
}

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
                    event: Some(self.event),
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
        snapshot: &Map<String, Value>,
        deadline: Instant,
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
        let mut suppressions = Vec::new();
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
                    .unwrap_or("-")
                    .to_owned();
                suppressions.push(SuppressionAudit {
                    step,
                    rule_name: suppression.rule_name,
                    reason,
                });
            }
            records.extend(
                suppression
                    .blocked_rules
                    .into_iter()
                    .map(|name| record(name, RuleResult::Block, latency_ms)),
            );
        }
        let blocks = if session_id.is_some() && outcome.response.decision == HookDecision::Block {
            let reason = outcome.response.reason.as_deref();
            match self.refused_rule {
                // A refusal's text can name another rule, so use the check's name.
                Some(rule_name) => vec![BlockAuditRow {
                    rule_name,
                    condition: None,
                    reason: reason.unwrap_or_default(),
                }],
                None => block_audit_rows(&self.gates, reason),
            }
        } else {
            Vec::new()
        };
        let metrics = &self.observations.blocks;
        if blocks.is_empty() && suppressions.is_empty() && metrics.is_empty() {
            return;
        }
        let step = outcome
            .eager_changes
            .get("current_step")
            .or(self.audit_step.as_ref())
            .or_else(|| snapshot.get("current_step"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|step| !step.is_empty())
            .unwrap_or("-");
        let suppression_tool = tool_identity(&event.data);
        self.driver
            .store
            .audit_rules(RuleAuditBatch {
                session_id,
                step,
                tool: nonempty_label(&self.blocked_tool),
                blocks: &blocks,
                suppression_tool: nonempty_label(&suppression_tool),
                suppressions: &suppressions,
                metrics,
                deadline,
            })
            .await;
    }
}

fn nonempty_label(value: &str) -> &str {
    if value.is_empty() { "-" } else { value }
}
