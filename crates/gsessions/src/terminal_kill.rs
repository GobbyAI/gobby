//! Expiry of one session with its terminal, ported from Python's `/{session_id}/expire`.

use gobby_core::admission::Caller;
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::model::terminal_context;
use crate::mutate::{StatusSink, update_status_in};
use crate::store::session_row;

/// Operations needed by expiry from the terminal runtime and activity trackers.
pub trait ExpiryTerminal: Send + Sync {
    fn find_tracked(&self, session_id: Uuid) -> BoxFut<'_, Result<Option<Uuid>, DomainError>>;
    /// Terminate `terminal_id` only while `session_id`, the session being expired, still
    /// holds it.
    fn terminate_tracked(
        &self,
        session_id: Uuid,
        terminal_id: Uuid,
    ) -> BoxFut<'_, Result<bool, DomainError>>;
    fn verify_and_terminate_untracked<'a>(
        &'a self,
        context: &'a Map<String, Value>,
    ) -> BoxFut<'a, bool>;
    fn clear_trackers(&self, session_id: Uuid);
}

/// Carries a refusal or a database failure out of the status transaction.
enum ExpiryError {
    Domain(DomainError),
    Storage(TransactionError),
}

impl From<TransactionError> for ExpiryError {
    fn from(error: TransactionError) -> Self {
        Self::Storage(error)
    }
}

/// Expire the session after any owned terminal handling has finished.
///
/// The terminal calls run outside any transaction. A tracked terminal that could not be
/// terminated never falls back to the recorded process: the runtime still owns it.
pub async fn expire_session(
    pool: Option<&Pool>,
    caller: &Caller,
    session_id: Uuid,
    terminal: &dyn ExpiryTerminal,
    sink: StatusSink,
) -> Result<Value, DomainError> {
    let Some(pool) = pool else {
        return Err(DomainError::new(
            DomainErrorClass::Unavailable,
            "Session manager not available",
        ));
    };
    let missing = || DomainError::new(DomainErrorClass::Missing, "Session not found");
    let row = pool
        .transaction(None, async |tx| -> Result<_, TransactionError> {
            session_row(tx, session_id).await
        })
        .await
        .map_err(DomainError::internal)?
        .filter(|row| may_expire(caller, row.project_id))
        .ok_or_else(missing)?;
    if row.status.as_deref() == Some("expired") {
        return Ok(json!({"status": "already_expired", "session_id": session_id}));
    }

    let terminal_killed = match terminal.find_tracked(session_id).await? {
        // Python logs a failed termination and expires the session anyway.
        Some(tracked) => terminal
            .terminate_tracked(session_id, tracked)
            .await
            .unwrap_or(false),
        None => match terminal_context(row.terminal_context.as_ref()) {
            Some(Value::Object(context)) if !context.is_empty() => {
                terminal.verify_and_terminate_untracked(&context).await
            }
            _ => false,
        },
    };

    pool.transaction(None, async |tx| -> Result<_, ExpiryError> {
        update_status_in(tx, session_id, "expired", None, sink.clone())
            .await
            .map_err(ExpiryError::Domain)
    })
    .await
    .map_err(|error| match error {
        ExpiryError::Domain(error) => error,
        ExpiryError::Storage(error) => DomainError::internal(error),
    })?;
    terminal.clear_trackers(session_id);
    Ok(json!({
        "status": "expired",
        "session_id": session_id,
        "terminal_killed": terminal_killed,
    }))
}

/// A confined browser reaches only its own project. Every other caller was admitted to the
/// route without a project.
fn may_expire(caller: &Caller, project_id: Uuid) -> bool {
    match caller {
        Caller::BrowserConfined(confinement) => {
            Uuid::parse_str(&confinement.project_id) == Ok(project_id)
        }
        _ => true,
    }
}
