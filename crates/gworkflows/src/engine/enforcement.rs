//! Agent and step tool policy decisions (pair 4, green 8).
//!
//! A pure decision over the lists a session's agent definition and active step declare. It
//! reads no state, runs no tool and writes no denial record; the caller supplies canonical tool
//! names and the exemptions its registration metadata grants.

/// The step's allowlist: Python's `allowed_tools == "all"` sentinel, or the declared names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepAllowlist<'a> {
    All,
    Only(&'a [&'a str]),
}

/// One tool call checked against the agent and step lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolPolicyRequest<'a> {
    /// The canonical tool name every list is compared against.
    pub tool: &'a str,
    /// The agent definition's block list.
    pub agent_blocked: &'a [&'a str],
    /// The active step's block list.
    pub step_blocked: &'a [&'a str],
    /// The active step's allowlist.
    pub step_allowed: StepAllowlist<'a>,
    /// A capability-neutral tool, which every step admits without listing it.
    pub capability_neutral: bool,
    /// A registered internal tool marked read-only, which every step admits without listing it.
    pub read_only: bool,
}

/// Which declared policy refused the call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyDenial {
    /// The agent definition's block list.
    Agent,
    /// The active step's block list or allowlist.
    Step,
}

/// The policy outcome for one call. An admitted call is eligible for dispatch; this module
/// dispatches nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolPolicyDecision {
    Admit,
    Deny(PolicyDenial),
}

/// What the caller could establish about the path a call writes, before any write is admitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathEvidence {
    /// The caller verified the path lies inside the authorized scope.
    VerifiedInside,
    /// The path lies outside the authorized scope.
    Outside,
    /// The caller could not establish where the path lies.
    Unavailable,
}

impl PathEvidence {
    /// Only verified evidence admits a path-scoped write; unavailable evidence refuses like an
    /// outside path (`enforcement_checks.py` keeps fail-closed refusal of denied path evidence).
    pub fn admits(self) -> bool {
        matches!(self, Self::VerifiedInside)
    }
}

/// Decide one call with Python's precedence (`src/gobby/workflows/engine/enforcement_checks.py`).
///
/// Agent restrictions run before any step check (`:378-527` precede `:543`). A step's explicit
/// block wins over the capability-neutral and read-only exemptions (`:744-772` before
/// `:797-803`; on the native path the neutral exemption skips only the allowlist, `:635`, and
/// the block list at `:671` still refuses). The allowlist then refuses any other unlisted tool
/// (`:635-668`, `:805-834`). Registration grants no refusal of its own: an unregistered tool
/// only lacks the read-only exemption (`:951-956`).
pub fn decide(request: &ToolPolicyRequest<'_>) -> ToolPolicyDecision {
    let listed = |names: &[&str]| names.contains(&request.tool);
    if listed(request.agent_blocked) {
        return ToolPolicyDecision::Deny(PolicyDenial::Agent);
    }
    if listed(request.step_blocked) {
        return ToolPolicyDecision::Deny(PolicyDenial::Step);
    }
    if request.capability_neutral || request.read_only {
        return ToolPolicyDecision::Admit;
    }
    match request.step_allowed {
        StepAllowlist::All => ToolPolicyDecision::Admit,
        StepAllowlist::Only(names) if listed(names) => ToolPolicyDecision::Admit,
        StepAllowlist::Only(_) => ToolPolicyDecision::Deny(PolicyDenial::Step),
    }
}
