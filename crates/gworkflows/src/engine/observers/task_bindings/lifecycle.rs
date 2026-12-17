//! Dormant start and completion for native task-tool bindings.

use std::collections::BTreeSet;

use gobby_core::postgres_pool::Pool;
use gobby_core::session_variables::{SessionVariableError, mutate_in};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::{BINDINGS, HookEvent};

/// Decision returned to the before-tool owner after attempting to bind a call.
#[derive(Debug, PartialEq, Eq)]
pub enum BindingStart {
    Accepted,
    StaleNativeAgents(Vec<String>),
    MissingSelectedTask(String),
}

#[derive(Default)]
pub(super) struct CheckoutFacts {
    pub(super) roots: Map<String, Value>,
    pub(super) selected_lineage: BTreeSet<String>,
}

/// Start a binding for the admitted session.
pub async fn start(
    pool: &Pool,
    session_id: Uuid,
    event: &HookEvent,
) -> Result<BindingStart, SessionVariableError> {
    pool.transaction(None, async |txn| {
        mutate_in(
            txn,
            session_id,
            &[BINDINGS, "claimed_tasks"],
            false,
            |variables| start_in(variables, event, &CheckoutFacts::default()),
        )
        .await
    })
    .await
}

/// Complete a binding for the admitted session, including a before-tool refusal.
pub async fn complete(
    pool: &Pool,
    session_id: Uuid,
    event: &HookEvent,
) -> Result<(), SessionVariableError> {
    pool.transaction(None, async |txn| {
        mutate_in(txn, session_id, &[BINDINGS], false, |variables| {
            ((), complete_in(variables, event))
        })
        .await
    })
    .await
}

pub(super) fn start_in(
    _variables: &mut Map<String, Value>,
    _event: &HookEvent,
    facts: &CheckoutFacts,
) -> (BindingStart, bool) {
    let _ = (&facts.roots, &facts.selected_lineage);
    (BindingStart::Accepted, false)
}

pub(super) fn complete_in(_variables: &mut Map<String, Value>, _event: &HookEvent) -> bool {
    false
}
