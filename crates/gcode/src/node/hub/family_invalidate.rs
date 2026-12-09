//! Invalidation of the hub machine's code-index state.

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres::connect_readwrite_without_grant;

use crate::db::id_param;
use crate::index_lock::project_lock_key;
use crate::schema;

/// The hub selector an invalidation deletes, with the advisory key of the CLI's
/// project lock, which the delete must hold.
pub struct Selection {
    pub machine_id: uuid::Uuid,
    pub project_id: uuid::Uuid,
    pub lock_key: i64,
}

/// The machine's selector for the project, or `None` when the project is not
/// indexed on this machine.
pub fn selection(
    database_url: &str,
    machine_id: &str,
    project_id: &str,
) -> Result<Option<Selection>, DomainError> {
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
    Ok(indexed.then(|| Selection {
        machine_id,
        project_id,
        lock_key: project_lock_key(&project_id.to_string()),
    }))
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
