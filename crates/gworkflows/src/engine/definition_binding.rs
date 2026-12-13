//! Fail closed when a session's assigned agent definition no longer resolves.

use serde_json::Value;

use crate::condition::HelperError;
use crate::matching::selectors::binds_named_definition;

use super::driver::{DriverError, PassProject};
use super::lifecycle::{DenialRecord, EnforcementDenial, EnforcementInput};
use super::native_driver::DefinitionReads;
use super::pass::GATE_HEADER;

const UNRESOLVED_DEFINITION_RULE: &str = "unresolved-agent-definition";

/// Check tool authority for a session bound to a named definition.
pub async fn unresolved_definition(
    definitions: &DefinitionReads,
    input: EnforcementInput<'_>,
) -> Result<Option<EnforcementDenial>, DriverError> {
    let Some(name) = input
        .variables
        .get("_agent_type")
        .and_then(Value::as_str)
        .filter(|name| binds_named_definition(Some(name)))
    else {
        return Ok(None);
    };
    let project = match input.project {
        PassProject::GlobalOnly => None,
        PassProject::Project(id) => Some(id.to_string()),
    };
    let mut reader = definitions();
    match reader.named_definition(name, project.as_deref()).await {
        Ok(Some(Ok(record))) if record.enabled => Ok(None),
        Ok(Some(Err(_))) => Err(DriverError::DefinitionsUnavailable),
        Ok(_) => Ok(Some(EnforcementDenial {
            rule_name: UNRESOLVED_DEFINITION_RULE,
            reason: format!(
                "{GATE_HEADER}[{UNRESOLVED_DEFINITION_RULE}]\n\
                 This session's agent definition '{name}' is missing or disabled, so it has \
                 no tool authority. Restore or re-enable the definition from the web UI or \
                 another session, or reassign this seat. Ending the turn stays allowed."
            ),
            record: DenialRecord {
                rule: UNRESOLVED_DEFINITION_RULE,
                target: format!("definition:{name}"),
                mcp_key: None,
            },
        })),
        Err(HelperError::Deadline | HelperError::Cancelled) => Err(DriverError::DeadlineExceeded),
        Err(_) => Err(DriverError::SeamUnavailable),
    }
}
