mod support;

use anyhow::Result;
use gobby_tasks::git::registered_workspace_source;
use tokio_postgres::Client;

use support::{FOREIGN_PROJECT, PROJECT, with_database};

const MACHINE: &str = "30000000-0000-4000-8000-000000000001";
const FOREIGN_MACHINE: &str = "30000000-0000-4000-8000-000000000002";
const PRIMARY: &str = "/node/repo";
const WORKTREE: &str = "/node/worktrees/registered";
const CLONE: &str = "/node/clones/registered";
const OTHER_PROJECT: &str = "/node/worktrees/other-project";
const OTHER_MACHINE: &str = "/node/clones/other-machine";
const MISSING: &str = "/node/unregistered";

async fn seed_checkouts(client: &Client) -> Result<()> {
    client
        .batch_execute(&format!(
            "WITH owner AS (
                INSERT INTO users (id, email, name, password_hash)
                VALUES (gen_random_uuid(), 'workspace-registration@example.invalid', 'fixture', 'unused')
                RETURNING id
             )
             INSERT INTO machines (id, hostname, owner_user_id)
             SELECT machine.id, machine.hostname, owner.id FROM owner,
                (VALUES ('{MACHINE}'::uuid, 'workspace-source'),
                        ('{FOREIGN_MACHINE}'::uuid, 'workspace-other')) AS machine(id, hostname);
             INSERT INTO project_checkouts (machine_id, project_id, root_path)
             VALUES ('{MACHINE}', '{PROJECT}', '{PRIMARY}');
             INSERT INTO worktrees (id, machine_id, project_id, worktree_path) VALUES
                ('40000000-0000-4000-8000-000000000001', '{MACHINE}', '{PROJECT}', '{WORKTREE}'),
                ('40000000-0000-4000-8000-000000000002', '{MACHINE}', '{FOREIGN_PROJECT}', '{OTHER_PROJECT}');
             INSERT INTO clones (id, machine_id, project_id, clone_path) VALUES
                ('40000000-0000-4000-8000-000000000003', '{MACHINE}', '{PROJECT}', '{CLONE}'),
                ('40000000-0000-4000-8000-000000000004', '{FOREIGN_MACHINE}', '{PROJECT}', '{OTHER_MACHINE}');"
        ))
        .await?;
    Ok(())
}

#[test]
fn workspace_source_registration_returns_each_owned_checkout_kind() -> Result<()> {
    with_database(async |client| {
        seed_checkouts(&client).await?;
        let actual = [
            registered_workspace_source(&client, MACHINE, PROJECT, PRIMARY, None).await?,
            registered_workspace_source(&client, MACHINE, PROJECT, WORKTREE, None).await?,
            registered_workspace_source(&client, MACHINE, PROJECT, CLONE, None).await?,
        ];
        assert_eq!(
            actual,
            [PRIMARY, WORKTREE, CLONE].map(|root| Some(root.to_owned()))
        );
        Ok(())
    })
}

#[test]
fn workspace_source_registration_refuses_missing_and_foreign_roots() -> Result<()> {
    with_database(async |client| {
        seed_checkouts(&client).await?;
        let actual = [
            registered_workspace_source(&client, MACHINE, PROJECT, MISSING, None).await?,
            registered_workspace_source(&client, MACHINE, PROJECT, OTHER_PROJECT, None).await?,
            registered_workspace_source(&client, MACHINE, PROJECT, OTHER_MACHINE, None).await?,
        ];
        assert_eq!(actual, [None, None, None]);
        Ok(())
    })
}

#[test]
fn workspace_source_registration_returns_only_an_admitted_stored_spelling() -> Result<()> {
    with_database(async |client| {
        seed_checkouts(&client).await?;
        let canonical = "/node/physical/checkout";
        let different_root = "/node/physical/other-checkout";

        let admitted =
            registered_workspace_source(&client, MACHINE, PROJECT, canonical, Some(WORKTREE))
                .await?;
        assert_eq!(admitted.as_deref(), Some(WORKTREE));

        let refused =
            registered_workspace_source(&client, MACHINE, PROJECT, different_root, None).await?;
        assert_eq!(refused, None);
        Ok(())
    })
}
