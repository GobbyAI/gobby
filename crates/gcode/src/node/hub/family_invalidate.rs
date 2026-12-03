//! Invalidation of the hub machine's code-index state.

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres::connect_readwrite_without_grant;

use crate::db::id_param;
use crate::index::indexer::invalidate_machine_selection;
use crate::index_lock::{self, IndexLockPolicy, IndexLockResult, LockDiagnostics};
use crate::schema;

/// Delete the hub selector and its dependent state under the CLI's project lock.
pub fn invalidate(
    database_url: &str,
    machine_id: &str,
    project_id: &str,
) -> Result<u64, DomainError> {
    let machine_id = id_param(machine_id).map_err(hub_error)?;
    let project_id = id_param(project_id).map_err(hub_error)?;
    let mut conn = connect_readwrite_without_grant(database_url)
        .map_err(|_| DomainError::new(DomainErrorClass::Unavailable, "connect to hub"))?;
    schema::validate_runtime_schema(&mut conn).map_err(hub_error)?;

    let indexed = conn
        .query_opt(
            "SELECT 1 FROM code_indexed_project_states WHERE machine_id = $1 AND project_id = $2",
            &[&machine_id, &project_id],
        )
        .map_err(|error| hub_error(error.into()))?
        .is_some();
    if !indexed {
        return Ok(0);
    }

    let IndexLockResult::Acquired(_lock) = index_lock::lock_project_by_id(
        database_url,
        &project_id.to_string(),
        IndexLockPolicy::maintenance_try(),
        LockDiagnostics::Silent,
    )
    .map_err(hub_error)?
    else {
        return Err(DomainError::new(
            DomainErrorClass::Internal,
            "project index is busy",
        ));
    };
    invalidate_machine_selection(&mut conn, machine_id, project_id).map_err(hub_error)
}

fn hub_error(error: anyhow::Error) -> DomainError {
    if error.chain().any(|cause| {
        cause
            .downcast_ref::<postgres::Error>()
            .is_some_and(|error| error.is_closed())
    }) {
        DomainError::new(DomainErrorClass::Unavailable, "hub connection closed")
    } else {
        DomainError::new(DomainErrorClass::Internal, "invalidate hub code index")
    }
}
