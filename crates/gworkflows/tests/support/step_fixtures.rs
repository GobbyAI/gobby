//! Test-owned, in-memory policy subject. No tool or external resource is invoked.

use gobby_workflows::engine::driver::DriverError;
use gobby_workflows::engine::lifecycle::{EnforcementDenial, EnforcementInput};
use gobby_workflows::engine::native_driver::DefinitionReads;
use gobby_workflows::engine::{agent_tools, definition_binding};

use crate::stored_seat::StoredSeat;

/// Exercise the native definition check through the test's scripted reader.
pub async fn unresolved_definition(
    definitions: &DefinitionReads,
    input: EnforcementInput<'_>,
) -> Result<Option<EnforcementDenial>, DriverError> {
    definition_binding::unresolved_definition(definitions, input).await
}

/// Exercise the native agent-level checks without binding a driver. It blocks on them, so a
/// failed row is reported at the calling test's line.
pub fn agent_tools(
    stored: &mut StoredSeat,
    input: EnforcementInput<'_>,
    base_merge_write: bool,
) -> Result<Option<EnforcementDenial>, DriverError> {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("test runtime")
        .block_on(agent_tools::check(stored, input, base_merge_write))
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
