use gobby_core::grant::GrantError;
use postgres::error::SqlState;

use crate::cli_error::CliError;
use crate::config::Context;
use crate::db;

/// Called while the projection command holds the project write lock.
pub(super) fn require_orphan(ctx: &Context) -> anyhow::Result<()> {
    let mut conn = db::connect_readwrite(&ctx.database_url)?;
    let project_id = db::id_param(&ctx.project_id)?;
    let row = conn
        .query_one(
            "SELECT gobby_agent_auth.code_index_project_is_orphan($1)",
            &[&project_id],
        )
        .map_err(|error| {
            if error.code() == Some(&SqlState::INSUFFICIENT_PRIVILEGE) {
                anyhow::Error::from(GrantError::Unauthorized("claims_mismatch".to_string()))
            } else {
                error.into()
            }
        })?;
    if !row.get::<_, bool>(0) {
        return Err(CliError {
            code: "code_project_no_longer_orphaned",
            message: format!("code-index project {project_id} is no longer orphaned"),
            recovery: None,
            exit_status: 1,
        }
        .into());
    }
    Ok(())
}
