//! Test-owned, in-memory policy subject. No tool or external resource is invoked.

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
    NotDeclared,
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
    AllowAllEnforcement
}

struct AllowAllEnforcement;

impl EnforcementSubject for AllowAllEnforcement {
    fn evaluate(&self, _request: &Request<'_>) -> Decision {
        Decision {
            denial: None,
            dispatch_eligible: true,
        }
    }
}
