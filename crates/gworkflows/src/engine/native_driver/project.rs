//! The hub read of one project and this machine's checkout root (projects.py:393-398,
//! project_checkouts.py:363-376).

use gobby_core::postgres_pool::Pool;
use gobby_tasks::git::CHECKOUT_FREE_PROJECT_IDS;
use uuid::Uuid;

use super::hub_store::statement_error;
use super::{DriverError, ProjectRecord};

/// The read by id ignores `deleted_at`, as Python's does.
const READ_PROJECT: &str = "SELECT projects.name, project_checkouts.root_path FROM projects \
     LEFT JOIN project_checkouts ON project_checkouts.project_id = projects.id \
     AND project_checkouts.machine_id = $2::text::uuid \
     WHERE projects.id = $1::text::uuid";

/// Without a machine, or for a project that has no checkout by design, Python's root lookup
/// raises before it names the project, so both read as no project.
pub(super) async fn read(
    pool: &Pool,
    machine_id: Option<Uuid>,
    project_id: Uuid,
) -> Result<Option<ProjectRecord>, DriverError> {
    let project = project_id.to_string();
    let Some(machine) = machine_id.map(|id| id.to_string()) else {
        return Ok(None);
    };
    if CHECKOUT_FREE_PROJECT_IDS.contains(&project.as_str()) {
        return Ok(None);
    }
    let client = pool.get().await.map_err(|_| DriverError::SeamUnavailable)?;
    let row = client
        .query_opt(READ_PROJECT, &[&project, &machine])
        .await
        .map_err(|error| statement_error(error.code().map(|code| code.code())))?;
    Ok(row.map(|row| ProjectRecord {
        name: row.get(0),
        root: row.get(1),
    }))
}
