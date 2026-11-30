//! Managed-role sessions for tests that must exercise row-level security: a maintenance principal
//! issued through the production issuance function, and the worktree registration that lets it
//! claim an overlay.

use crate::db;

/// A maintenance principal issued through the production issuance function for one project,
/// with or without an overlay claim. Without one it is the grant the daemon's orphan sweep
/// launches `gcode graph clear --project-id` under. Revoked on drop.
pub(crate) struct MaintenancePrincipal {
    pub(crate) database_url: String,
    owner_database_url: String,
    execution_id: uuid::Uuid,
}

impl MaintenancePrincipal {
    pub(crate) fn issue(
        owner: &mut postgres::Client,
        owner_database_url: &str,
        project_id: &str,
        overlay_claim: Option<&str>,
    ) -> anyhow::Result<Self> {
        let machine_id = db::id_param(&gobby_core::machine::read_local_machine_id()?)?;
        let project_id = db::id_param(project_id)?;
        let overlay_claim = overlay_claim.map(db::id_param).transpose()?;
        let execution_id = uuid::Uuid::new_v4();
        let password = format!("gobby-clear-mnt-{}", uuid::Uuid::new_v4().simple());
        let role_name: String = owner
            .query_one(
                "SELECT role_name::TEXT FROM gobby_agent_auth.issue_maintenance_principal(
                     $1, $2, $3, clock_timestamp() + INTERVAL '10 minutes', $4, $5)",
                &[
                    &execution_id,
                    &project_id,
                    &machine_id,
                    &password,
                    &overlay_claim,
                ],
            )?
            .get(0);
        Ok(Self {
            database_url: crate::test_env::database_url_as_role(
                owner_database_url,
                &role_name,
                &password,
            ),
            owner_database_url: owner_database_url.to_string(),
            execution_id,
        })
    }
}

impl Drop for MaintenancePrincipal {
    fn drop(&mut self) {
        match db::connect_readwrite(&self.owner_database_url) {
            Ok(mut owner) => {
                if let Err(error) = owner.query_opt(
                    "SELECT gobby_agent_auth.revoke_principal($1, 1)",
                    &[&self.execution_id],
                ) {
                    eprintln!("could not revoke the graph clear test principal: {error}");
                }
            }
            Err(error) => {
                eprintln!("could not connect to revoke the graph clear test principal: {error:#}");
            }
        }
    }
}

/// The overlay identity of a worktree path that does not exist on disk: the same derivation as
/// `gobby_agent_auth.code_index_project_id`, so a binding issued for it can claim it.
pub(crate) fn path_overlay_id(worktree_path: &str) -> String {
    uuid::Uuid::new_v5(
        &crate::models::CODE_INDEX_UUID_NAMESPACE,
        worktree_path.as_bytes(),
    )
    .to_string()
}

/// A `projects` row for `parent_id` and a worktree of it at `worktree_path` on this machine, so
/// the issuance function admits the worktree's overlay as a claim. Deleted on drop.
pub(crate) struct RegisteredWorktree {
    owner_database_url: String,
    worktree_id: uuid::Uuid,
    parent_id: uuid::Uuid,
}

impl RegisteredWorktree {
    pub(crate) fn register(
        owner: &mut postgres::Client,
        owner_database_url: &str,
        parent_id: &str,
        worktree_path: &str,
    ) -> anyhow::Result<Self> {
        let machine_id = db::id_param(&gobby_core::machine::read_local_machine_id()?)?;
        let parent_id = db::id_param(parent_id)?;
        let worktree_id = uuid::Uuid::new_v4();
        let registered = Self {
            owner_database_url: owner_database_url.to_string(),
            worktree_id,
            parent_id,
        };
        owner.execute(
            "INSERT INTO projects (id, name) VALUES ($1, $2)",
            &[&parent_id, &format!("gcode-clear-claim-{parent_id}")],
        )?;
        owner.execute(
            "INSERT INTO worktrees (id, project_id, machine_id, branch_name, worktree_path)
             VALUES ($1, $2, $3, $4, $5)",
            &[
                &worktree_id,
                &parent_id,
                &machine_id,
                &format!("gcode-clear-claim-{worktree_id}"),
                &worktree_path,
            ],
        )?;
        Ok(registered)
    }
}

impl Drop for RegisteredWorktree {
    fn drop(&mut self) {
        match db::connect_readwrite(&self.owner_database_url) {
            Ok(mut owner) => {
                for (statement, id) in [
                    ("DELETE FROM worktrees WHERE id = $1", self.worktree_id),
                    ("DELETE FROM projects WHERE id = $1", self.parent_id),
                ] {
                    if let Err(error) = owner.execute(statement, &[&id]) {
                        eprintln!("could not remove the graph clear test registration: {error}");
                    }
                }
            }
            Err(error) => {
                eprintln!(
                    "could not connect to remove the graph clear test registration: {error:#}"
                );
            }
        }
    }
}
