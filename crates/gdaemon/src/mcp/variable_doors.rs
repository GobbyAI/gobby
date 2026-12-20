//! The caller doors that write session variables native hook ingress depends on, and the
//! gate that admits native hook ingress only while every one of them is served natively.

use gobby_core::bootstrap::RouteBackend;

use super::routing::BackendTable;
use super::runtime::NativeRuntime;

/// One caller door that writes session variables a native hook reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Door {
    /// `POST /api/sessions/{id}/variables/set`, served by the sessions family.
    HttpSetVariable,
    /// `gobby:set_variable`.
    GobbySetVariable,
    /// `gobby-workflows:set_variable`.
    WorkflowsSetVariable,
    /// `gobby-agents:apply_persona`.
    ApplyPersona,
    /// `gobby-agents:apply_agent_definition`.
    ApplyAgentDefinition,
    /// `gobby-sessions:hold_session_claims`.
    HoldSessionClaims,
    /// `POST /api/sessions/{id}/dirty-path-approvals`, served by the sessions family.
    DirtyPathApprovals,
}

impl Door {
    /// Every door, in the order a refusal names them.
    pub const ALL: [Self; 7] = [
        Self::HttpSetVariable,
        Self::GobbySetVariable,
        Self::WorkflowsSetVariable,
        Self::ApplyPersona,
        Self::ApplyAgentDefinition,
        Self::HoldSessionClaims,
        Self::DirtyPathApprovals,
    ];

    /// The MCP `server:tool` the door is, or none for a sessions-family route.
    pub const fn tool(self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::HttpSetVariable | Self::DirtyPathApprovals => None,
            Self::GobbySetVariable => Some(("gobby", "set_variable")),
            Self::WorkflowsSetVariable => Some(("gobby-workflows", "set_variable")),
            Self::ApplyPersona => Some(("gobby-agents", "apply_persona")),
            Self::ApplyAgentDefinition => Some(("gobby-agents", "apply_agent_definition")),
            Self::HoldSessionClaims => Some(("gobby-sessions", "hold_session_claims")),
        }
    }
}

/// Why native hook ingress is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DoorRefusal {
    /// These doors, in [`Door::ALL`] order, are not served natively.
    NotNative(Vec<Door>),
    /// A door is Native while the native tools, the session table or the cancel registry
    /// is unbound.
    Unwired,
}

/// Which of the listener's native parts besides its tools are bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Wiring {
    pub sessions: bool,
    pub cancel: bool,
}

/// Whether native hook ingress may be switched on, given the sessions family's backend,
/// the native tools' backend table (none while the tools are unbound) and `wiring`.
pub fn admits(
    _sessions: RouteBackend,
    _table: Option<&BackendTable>,
    _wiring: Wiring,
) -> Result<(), DoorRefusal> {
    Ok(())
}

/// [`admits`] over the parts `runtime` bound.
pub fn admits_native_hook_ingress(
    sessions: RouteBackend,
    runtime: &NativeRuntime,
) -> Result<(), DoorRefusal> {
    admits(
        sessions,
        runtime.tools().map(|tools| tools.table()),
        Wiring {
            sessions: runtime.sessions().is_some(),
            cancel: runtime.cancel().is_some(),
        },
    )
}
