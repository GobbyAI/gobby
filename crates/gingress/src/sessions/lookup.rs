//! Machine-owned lookup results and the pre-mutation terminal fence.

use std::fmt;

use gobby_core::{hook_ledger::EpochScope, route_family::BoxFut};
use gobby_workflows::event::HookEvent;
use serde_json::Value;

#[cfg(test)]
mod tests;

/// Projection of the session owner's durable row, not of the hook body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BindingRow {
    pub id: String,
    pub machine_id: Option<String>,
    pub session_type: String,
    pub terminal_context: Option<Value>,
}

/// Supplied by the lookup owner after verifying any native-child process proof.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BindingOrigin {
    Ordinary,
    NativeChild,
}

/// A row admitted for this delivery's machine, before any terminal mutations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundSession {
    row: BindingRow,
    origin: BindingOrigin,
}

impl BoundSession {
    pub fn row(&self) -> &BindingRow {
        &self.row
    }

    pub fn origin(&self) -> BindingOrigin {
        self.origin
    }
}

/// Common fence for a selected explicit, cached, database or recovered row.
pub fn bind_lookup_row(
    _event: &mut HookEvent,
    _scope: EpochScope,
    _hub_machine: &str,
    _row: Option<BindingRow>,
    _origin: BindingOrigin,
) -> Option<BoundSession> {
    None
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeRegistrationRefusal {
    pub external_id: String,
    pub owner_machine_id: String,
    pub current_machine_id: String,
}

impl NodeRegistrationRefusal {
    pub fn error_code(&self) -> &'static str {
        "session_registration_refused"
    }
}

impl fmt::Display for NodeRegistrationRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("session registration refused")
    }
}

impl std::error::Error for NodeRegistrationRefusal {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegistrationDisposition {
    Existing,
    RegisterLocal,
}

/// Called only when SessionStart has completed its precreated and compact lookup.
/// Routed spawn registration belongs to the registration owner, not hook ingress.
pub fn registration_disposition(
    _external_id: &str,
    _scope: EpochScope,
    _hub_machine: &str,
    _existing: Option<&BoundSession>,
) -> Result<RegistrationDisposition, NodeRegistrationRefusal> {
    Ok(RegistrationDisposition::RegisterLocal)
}

/// Local terminal proof against the durable row, before context backfill.
pub trait TerminalChecks: Send + Sync {
    fn recorded_process_is_alive<'a>(&'a self, row: &'a BindingRow) -> BoxFut<'a, bool>;
    fn sender_belongs_to_seat<'a>(
        &'a self,
        event: &'a HookEvent,
        row: &'a BindingRow,
    ) -> BoxFut<'a, bool>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalDisposition {
    Continue,
    SkipNativeChild,
    SkipLiveCli,
}

/// Decide whether dispatch must acknowledge a terminal hook before mutations.
pub fn terminal_disposition<'a>(
    _event: &'a HookEvent,
    _scope: EpochScope,
    _hub_machine: &'a str,
    _binding: Option<&'a BoundSession>,
    _checks: &'a dyn TerminalChecks,
) -> BoxFut<'a, TerminalDisposition> {
    Box::pin(async { TerminalDisposition::Continue })
}
