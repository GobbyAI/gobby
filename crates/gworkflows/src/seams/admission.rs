//! The stored-definition model that task evidence admission consults.
//!
//! Dormant: nothing constructs it in production yet.

use gobby_tasks::admission::{AdmissionPolicy, Declaration, PolicyError};
use gobby_templates::agent_model::{AgentDefinitionBody, InputMode};
use serde_json::Value;

use crate::definitions::{RuleDefinitionBody, decode_tags};
use crate::matching::selectors::{RuleFacts, resolve_rules_for_agent};

/// The capability that exempts an author from authorship separation.
const WAIVE_REVIEW_GATES: &str = "waive_review_gates";

/// The rule events whose closure rules declare authorship.
const CLOSURE_EVENTS: [&str; 2] = ["task_close", "task_land"];

/// Judges an attestation author by its stored agent definition and the closure rules it
/// selects.
pub struct DefinitionAdmission;

fn validated(definition: &Value) -> Option<AgentDefinitionBody> {
    AgentDefinitionBody::validate(definition.clone(), InputMode::IgnoreExtras).ok()
}

impl AdmissionPolicy for DefinitionAdmission {
    fn definition_capabilities(&self, definition: &Value) -> Option<Vec<String>> {
        let body = validated(definition)?;
        let capabilities = body.normalized()["capabilities"].as_array()?;
        Some(
            capabilities
                .iter()
                .filter_map(|capability| capability.as_str().map(str::to_owned))
                .collect(),
        )
    }

    fn authorship(
        &self,
        definition: &Value,
        rules: &[Value],
    ) -> Result<(bool, Vec<Declaration>), PolicyError> {
        let body = validated(definition)
            .ok_or_else(|| PolicyError("author definition is invalid".to_owned()))?;
        if body.holds(WAIVE_REVIEW_GATES) {
            return Ok((true, Vec::new()));
        }
        // Only enabled rows are candidates; their stored tags decode as the registry reads them.
        let enabled: Vec<(&Value, Vec<String>)> = rules
            .iter()
            .filter(|rule| rule["enabled"] == Value::Bool(true))
            .map(|rule| {
                let tags = (!rule["tags"].is_null()).then(|| rule["tags"].to_string());
                (rule, decode_tags(tags))
            })
            .collect();
        let facts: Vec<RuleFacts<'_>> = enabled
            .iter()
            .map(|(rule, tags)| RuleFacts {
                name: rule["name"].as_str().unwrap_or_default(),
                source: rule["source"].as_str().unwrap_or_default(),
                tags,
                definition: &rule["definition"],
            })
            .collect();
        let selected = resolve_rules_for_agent(body.normalized(), &facts);
        // Filter before parsing, so a malformed rule the author does not select, or one on
        // another event, cannot fail the evaluation. Rows keep their effective order.
        let mut declarations = Vec::new();
        for fact in &facts {
            let closure = fact.definition["event"]
                .as_str()
                .is_some_and(|event| CLOSURE_EVENTS.contains(&event));
            if !closure || !selected.contains(fact.name) {
                continue;
            }
            let parsed = RuleDefinitionBody::parse(fact.definition)
                .map_err(|_| PolicyError(format!("{} rule body is invalid", fact.name)))?;
            if let Some(authorship) = parsed.attestation_authorship {
                declarations.push(Declaration {
                    rule: fact.name.to_owned(),
                    implementation_kind: authorship.implementation_kind,
                    maker_kinds: authorship.maker_kinds,
                });
            }
        }
        Ok((false, declarations))
    }
}
