//! Machine-owned lookup results and the pre-mutation terminal fence.

use std::{borrow::Cow, fmt};

use gobby_core::{hook_ledger::EpochScope, route_family::BoxFut};
use gobby_workflows::{
    engine::driver::SessionBinding,
    event::{HookEvent, HookEventType},
};
use serde_json::Value;

#[cfg(test)]
mod tests;

/// Projection of the session owner's durable row, not of the hook body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BindingRow {
    pub id: String,
    pub machine_id: Option<String>,
    pub project_id: String,
    pub source: String,
    pub external_id: String,
    pub session_type: String,
    pub terminal_context: Option<Value>,
}

/// Supplied by the lookup owner after verifying any native-child process proof.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BindingOrigin {
    Ordinary,
    NativeChild,
    Compact,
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

    /// The admitted row as the proof a claim merge compares with the stored one, or `None`
    /// when one of its ids is no UUID.
    pub(super) fn session_binding(&self) -> Option<SessionBinding> {
        let row = &self.row;
        Some(SessionBinding {
            session_id: row.id.parse().ok()?,
            machine_id: row.machine_id.as_deref()?.parse().ok()?,
            project_id: row.project_id.parse().ok()?,
            source: row.source.clone(),
            external_id: row.external_id.clone(),
            // The delivery's agent is not known here.
            agent_matches: false,
        })
    }
}

/// Common fence for a selected explicit, cached, database or recovered row.
pub fn bind_lookup_row(
    event: &mut HookEvent,
    scope: EpochScope,
    hub_machine: &str,
    row: Option<BindingRow>,
    origin: BindingOrigin,
) -> Option<BoundSession> {
    event.metadata.remove("_platform_session_id");
    event.metadata.remove("_platform_session_machine");
    event.metadata.remove("_native_subagent_binding");
    let machine = admitted_machine(scope, hub_machine);
    let row = row.filter(|row| owns_row(row, &machine))?;
    event
        .metadata
        .insert("_platform_session_id".into(), Value::String(row.id.clone()));
    event.metadata.insert(
        "_platform_session_machine".into(),
        Value::String(machine.into_owned()),
    );
    if origin == BindingOrigin::NativeChild {
        event
            .metadata
            .insert("_native_subagent_binding".into(), Value::Bool(true));
    }
    Some(BoundSession { row, origin })
}

fn admitted_machine(scope: EpochScope, hub_machine: &str) -> Cow<'_, str> {
    match scope {
        EpochScope::Local => Cow::Borrowed(hub_machine),
        EpochScope::Remote(machine) => Cow::Owned(machine.to_string()),
    }
}

fn owns_row(row: &BindingRow, machine: &str) -> bool {
    !machine.is_empty() && row.machine_id.as_deref() == Some(machine)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeRegistrationRefusal {
    pub external_id: String,
    pub owner_machine_id: String,
    pub current_machine_id: String,
}

impl NodeRegistrationRefusal {
    pub fn error_code(&self) -> &'static str {
        "machine_ownership_mismatch"
    }
}

impl fmt::Display for NodeRegistrationRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Session {} belongs to machine {}, not current machine {}",
            self.external_id, self.owner_machine_id, self.current_machine_id
        )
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
    external_id: &str,
    scope: EpochScope,
    hub_machine: &str,
    existing: Option<&BoundSession>,
) -> Result<RegistrationDisposition, NodeRegistrationRefusal> {
    let machine = admitted_machine(scope, hub_machine);
    if existing.is_some_and(|binding| owns_row(binding.row(), &machine)) {
        return Ok(RegistrationDisposition::Existing);
    }
    match scope {
        EpochScope::Local => Ok(RegistrationDisposition::RegisterLocal),
        EpochScope::Remote(_) => Err(NodeRegistrationRefusal {
            external_id: external_id.to_owned(),
            owner_machine_id: machine.into_owned(),
            current_machine_id: hub_machine.to_owned(),
        }),
    }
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
    event: &'a HookEvent,
    scope: EpochScope,
    hub_machine: &'a str,
    binding: Option<&'a BoundSession>,
    checks: &'a dyn TerminalChecks,
) -> BoxFut<'a, TerminalDisposition> {
    Box::pin(async move {
        let machine = admitted_machine(scope, hub_machine);
        let Some(binding) = binding.filter(|binding| owns_row(binding.row(), &machine)) else {
            return TerminalDisposition::Continue;
        };
        if binding.origin() == BindingOrigin::NativeChild
            && matches!(
                event.event_type,
                HookEventType::Stop | HookEventType::SessionEnd
            )
        {
            return TerminalDisposition::SkipNativeChild;
        }
        let row = binding.row();
        if event.event_type == HookEventType::SessionEnd
            && event.data.get("reason").and_then(Value::as_str) != Some("compact")
            && row.session_type == "terminal"
            && matches!(scope, EpochScope::Local)
            && checks.recorded_process_is_alive(row).await
            && !checks.sender_belongs_to_seat(event, row).await
        {
            return TerminalDisposition::SkipLiveCli;
        }
        TerminalDisposition::Continue
    })
}
