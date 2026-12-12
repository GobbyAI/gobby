//! Hook-facing bridge over the shared rule driver and its captured effects.

use std::collections::HashSet;

use gobby_workflows::event::{ContextPart, HookDecision, HookResponse};
use serde_json::Value;

use super::{DispatchError, json_truthy};

#[derive(Clone, Debug, PartialEq)]
pub struct CapturedResult {
    pub server: String,
    pub tool: String,
    pub result: Value,
    pub success: bool,
    pub inject_result: bool,
    pub block_on_failure: bool,
    pub block_on_success: bool,
}

pub trait DiscoveryResults {
    fn format(&self, result: &CapturedResult) -> Result<String, DispatchError>;
    fn suggested_names(&self, session_id: &str) -> Result<HashSet<String>, DispatchError>;
    fn stage_suggested_names(
        &self,
        session_id: &str,
        names: &[String],
    ) -> Result<(), DispatchError>;
}

pub fn process_dispatch_results(
    session_id: Option<&str>,
    results: &mut [CapturedResult],
    context: &mut Vec<ContextPart>,
    discovery: &dyn DiscoveryResults,
) -> Result<Option<HookResponse>, DispatchError> {
    for result in results {
        if result.inject_result && json_truthy(&result.result) {
            if result.tool == "search_skills"
                && let Some(session) = session_id.filter(|session| !session.is_empty())
                && let Err(error) = dedup(&mut result.result, session, discovery)
            {
                if error == DispatchError::SeamUnavailable {
                    return Err(error);
                }
                tracing::debug!("skill suggestion dedup failed");
            }
            context.push((
                format!("mcp:{}/{}", result.server, result.tool),
                discovery.format(result)?,
            ));
        }
        let reason = if result.block_on_failure && !result.success {
            let error = if !json_truthy(&result.result) {
                "unknown".into()
            } else if let Some(object) = result.result.as_object() {
                object
                    .get("error")
                    .map_or_else(|| "unknown".into(), display_value)
            } else {
                display_value(&result.result)
            };
            Some(format!(
                "Auto-heal prerequisite failed: {}/{}: {error}",
                result.server, result.tool
            ))
        } else if result.block_on_success && result.success {
            Some(format!(
                "Intercepted by {}/{} — see context below.",
                result.server, result.tool
            ))
        } else {
            None
        };
        if let Some(reason) = reason {
            let mut response = HookResponse {
                decision: HookDecision::Block,
                reason: Some(reason),
                ..Default::default()
            };
            response.add_context(context.iter().cloned(), false);
            return Ok(Some(response));
        }
    }
    Ok(None)
}

fn display_value(value: &Value) -> String {
    value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_owned)
}

fn dedup(
    result: &mut Value,
    session: &str,
    discovery: &dyn DiscoveryResults,
) -> Result<(), DispatchError> {
    let Some(rows) = result
        .get("results")
        .and_then(Value::as_array)
        .filter(|rows| !rows.is_empty())
    else {
        return Ok(());
    };
    let mut relevant = Vec::new();
    for row in rows {
        let score = match row.get("score") {
            None => 0.0,
            Some(Value::Bool(value)) => {
                if *value {
                    1.0
                } else {
                    0.0
                }
            }
            Some(value) => match value.as_f64() {
                Some(score) => score,
                None => return Ok(()),
            },
        };
        if score >= 0.65 {
            relevant.push(row);
        }
    }
    let already = discovery.suggested_names(session)?;
    let names: Vec<_> = relevant
        .iter()
        .filter_map(|row| row.get("skill_name").and_then(Value::as_str))
        .filter(|name| !name.is_empty() && !already.contains(*name))
        .map(str::to_owned)
        .collect();
    let filtered: Vec<_> = relevant
        .into_iter()
        .filter(|row| {
            row.get("skill_name")
                .and_then(Value::as_str)
                .is_none_or(|name| name.is_empty() || !already.contains(name))
        })
        .cloned()
        .collect();
    discovery.stage_suggested_names(session, &names)?;
    let count = filtered.len();
    if let Some(object) = result.as_object_mut() {
        object.insert("results".into(), Value::Array(filtered));
        object.insert("count".into(), serde_json::json!(count));
    }
    Ok(())
}

/// Dormant driver binding. Missing native services never become an allow pass.
pub struct UnboundRuleDriver;

impl gobby_workflows::engine::driver::RuleDriver for UnboundRuleDriver {
    fn evaluate<'a>(
        &'a self,
        _input: gobby_workflows::engine::driver::DriverInput<'a>,
    ) -> gobby_core::route_family::BoxFut<
        'a,
        Result<
            gobby_workflows::engine::driver::DriverOutcome,
            gobby_workflows::engine::driver::DriverError,
        >,
    > {
        Box::pin(async { Err(gobby_workflows::engine::driver::DriverError::SeamUnavailable) })
    }

    fn outcome_snapshot(&self) -> gobby_workflows::engine::driver::OutcomeSnapshot {
        Default::default()
    }
}
