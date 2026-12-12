//! Test-owned, in-memory policy subject. No tool or external resource is invoked.

use gobby_workflows::engine::definition_binding;
use gobby_workflows::engine::driver::DriverError;
use gobby_workflows::engine::lifecycle::{EnforcementDenial, EnforcementInput};
use gobby_workflows::engine::native_driver::DefinitionReads;

/// Exercise the native definition check through the test's scripted reader.
pub async fn unresolved_definition(
    definitions: &DefinitionReads,
    input: EnforcementInput<'_>,
) -> Result<Option<EnforcementDenial>, DriverError> {
    definition_binding::unresolved_definition(definitions, input).await
}

/// The agent-level tool checks (`enforcement_checks.py:378-527`). Unbound: it admits every call.
pub fn agent_tools(
    _input: EnforcementInput<'_>,
    _base_merge_write: bool,
) -> Result<Option<EnforcementDenial>, DriverError> {
    Ok(None)
}

#[derive(Debug, Clone, Copy)]
pub struct Request<'a> {
    pub tool: &'a str,
    pub registered: bool,
    pub read_only: bool,
    pub neutral: bool,
    pub agent_denied: &'a [&'a str],
    pub step_denied: &'a [&'a str],
    pub step_allowed: &'a [&'a str],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Denial {
    AgentPolicy,
    StepPolicy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Decision {
    pub denial: Option<Denial>,
    /// Eligibility only; these tests perform no dispatch.
    pub dispatch_eligible: bool,
}

pub trait EnforcementSubject {
    fn evaluate(&self, request: &Request<'_>) -> Decision;
}

pub fn subject() -> impl EnforcementSubject {
    EngineEnforcement
}

/// The engine's policy decision over the test-owned request.
struct EngineEnforcement;

impl EnforcementSubject for EngineEnforcement {
    fn evaluate(&self, request: &Request<'_>) -> Decision {
        use gobby_workflows::engine::enforcement::{
            PolicyDenial, StepAllowlist, ToolPolicyDecision, ToolPolicyRequest, decide,
        };

        let production = ToolPolicyRequest {
            tool: request.tool,
            agent_blocked: request.agent_denied,
            step_blocked: request.step_denied,
            step_allowed: StepAllowlist::Only(request.step_allowed),
            capability_neutral: request.neutral,
            // Read-only is registration metadata; an unregistered tool has none.
            read_only: request.registered && request.read_only,
        };
        let denial = match decide(&production) {
            ToolPolicyDecision::Admit => None,
            ToolPolicyDecision::Deny(PolicyDenial::Agent) => Some(Denial::AgentPolicy),
            ToolPolicyDecision::Deny(PolicyDenial::Step) => Some(Denial::StepPolicy),
        };
        Decision {
            denial,
            dispatch_eligible: denial.is_none(),
        }
    }
}
