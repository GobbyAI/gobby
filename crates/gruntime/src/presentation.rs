//! Whether a presented grant's credential generation is revoked in the hub.

use std::path::Path;

use axum::body::Body;
use axum::http::Response;
use gobby_core::grant::{GrantBundle, PrincipalKind};
use gobby_core::machine::read_machine_id_from_home;
use gobby_core::postgres_pool::{Pool, quote_identifier};
use gobby_core::schema::auth_schema_for;
use uuid::Uuid;

use crate::grant::{grant_unavailable, hub_failed, internal, malformed_grant};

/// The grant's revocation status could not be determined.
#[derive(Debug, thiserror::Error)]
#[error("grant revocation lookup failed")]
pub struct GrantRevocationLookupError;

/// Read revocation for a grant whose signature and deployment have been verified.
pub async fn grant_principal_revoked(
    home: &Path,
    pool: &Pool,
    grant: &GrantBundle,
) -> Result<bool, GrantRevocationLookupError> {
    principal_revoked(home, pool, grant)
        .await
        .map_err(|_| GrantRevocationLookupError)
}

/// Python's `_grant_principal_revoked` (runner_init/servers.py:577-595). A grant with no
/// credential generation, and a managed grant with no execution, is not revoked. A generation
/// the hub does not know is. An id that is no UUID makes the grant malformed, and an unreadable
/// machine id makes the grant service unavailable.
///
/// Python also keeps revoked executions in memory, and adds one only after the hub has marked
/// its binding, so this read covers them.
pub(crate) async fn principal_revoked(
    home: &Path,
    pool: &Pool,
    grant: &GrantBundle,
) -> Result<bool, Box<Response<Body>>> {
    let Some(generation) = grant.credential_generation() else {
        return Ok(false);
    };
    let principal = &grant.principal;
    let parse = |id: &str| Uuid::parse_str(id).map_err(|_| Box::new(malformed_grant()));
    let subject = match principal.kind {
        PrincipalKind::Interactive => Subject::Interactive {
            machine: local_machine(home)?,
            project: parse(&principal.project_id)?,
        },
        PrincipalKind::AgentRun | PrincipalKind::ToolChat | PrincipalKind::Maintenance => {
            match principal.execution_id.as_deref() {
                None | Some("") => return Ok(false),
                Some(execution) => Subject::Managed(parse(execution)?),
            }
        }
    };
    let generation = i32::try_from(generation).map_err(|_| {
        Box::new(internal(format!(
            "credential generation {generation} is outside i32"
        )))
    })?;

    let client = pool.get().await.map_err(hub_failed)?;
    let schema: String = client
        .query_one("SELECT current_schema()::text", &[])
        .await
        .and_then(|row| row.try_get(0))
        .map_err(hub_failed)?;
    let auth = quote_identifier(&auth_schema_for(&schema)).map_err(internal)?;
    let row = match subject {
        Subject::Interactive { machine, project } => {
            client
                .query_opt(
                    &format!(
                        "SELECT revoked_at IS NOT NULL \
                         FROM {auth}.lookup_interactive_principal($1, $2, $3, $4)"
                    ),
                    &[&grant.deployment.token, &machine, &project, &generation],
                )
                .await
        }
        Subject::Managed(execution) => {
            client
                .query_opt(
                    &format!("SELECT {auth}.managed_principal_revoked($1, $2)"),
                    &[&execution, &generation],
                )
                .await
        }
    }
    .map_err(hub_failed)?;
    match row {
        None => Ok(true),
        Some(row) => row.try_get(0).map_err(|error| Box::new(internal(error))),
    }
}

/// Whose credential generation is looked up.
enum Subject {
    Interactive { machine: Uuid, project: Uuid },
    Managed(Uuid),
}

fn local_machine(home: &Path) -> Result<Uuid, Box<Response<Body>>> {
    let machine = read_machine_id_from_home(home).map_err(|error| {
        tracing::error!(target: "gobby.runtime", "gdaemon runtime: machine id unreadable: {error}");
        Box::new(grant_unavailable())
    })?;
    Uuid::parse_str(machine.trim()).map_err(|_| Box::new(grant_unavailable()))
}
