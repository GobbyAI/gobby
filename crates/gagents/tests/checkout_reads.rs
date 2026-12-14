use anyhow::Result;
use gobby_agents::checkout_reads::{clone_branch_owner, worktree_branch_owner};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use tokio_postgres::{Client, NoTls};
use uuid::Uuid;

const PROJECT: Uuid = Uuid::from_u128(101);
const OTHER_PROJECT: Uuid = Uuid::from_u128(102);
const MACHINE: Uuid = Uuid::from_u128(201);
const OTHER_MACHINE: Uuid = Uuid::from_u128(202);
const OWNER: Uuid = Uuid::from_u128(301);

async fn with_checkout_rows(test: impl AsyncFnOnce(&Client) -> Result<()>) -> Result<()> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let database = tokio::task::spawn_blocking(move || {
        let identity = schema_identity();
        start_migrated_run_database(
            &guard,
            identity.runner_protocol_version,
            &identity.root_hash,
            |url| {
                let mut client = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut client, "public")?.apply()?;
                Ok(())
            },
        )
    })
    .await??;
    let (client, connection) = tokio_postgres::connect(database.url(), NoTls).await?;
    let connection = tokio::spawn(connection);
    client
        .batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash) VALUES
                ('00000000-0000-0000-0000-000000000001', 'checkout-reads@example.test', 'Fixture', 'fixture');
             INSERT INTO machines (id, hostname, owner_user_id) VALUES
                ('{MACHINE}', 'checkout-home', '00000000-0000-0000-0000-000000000001'),
                ('{OTHER_MACHINE}', 'checkout-away', '00000000-0000-0000-0000-000000000001');
             INSERT INTO projects (id, name) VALUES
                ('{PROJECT}', 'checkout-home'), ('{OTHER_PROJECT}', 'checkout-away');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status) VALUES
                ('{OWNER}', 'checkout-owner', '{MACHINE}', 'codex', '{PROJECT}', 1, 'active');
             INSERT INTO worktrees (id, project_id, machine_id, branch_name, worktree_path, agent_session_id, status) VALUES
                ('00000000-0000-0000-0000-000000000401', '{PROJECT}', '{MACHINE}', 'topic', '/fixture/merged', '{OWNER}', 'merged'),
                ('00000000-0000-0000-0000-000000000402', '{PROJECT}', '{MACHINE}', 'unowned', '/fixture/unowned', NULL, 'active');
             INSERT INTO clones (id, project_id, machine_id, branch_name, clone_path, agent_session_id, status) VALUES
                ('00000000-0000-0000-0000-000000000501', '{PROJECT}', '{MACHINE}', 'topic', '/fixture/active-clone', '{OWNER}', 'active'),
                ('00000000-0000-0000-0000-000000000502', '{PROJECT}', '{MACHINE}', 'unowned', '/fixture/unowned-clone', NULL, 'active'),
                ('00000000-0000-0000-0000-000000000503', '{PROJECT}', '{MACHINE}', 'cleanup', '/fixture/cleanup-clone', '{OWNER}', 'cleanup'),
                ('00000000-0000-0000-0000-000000000504', '{PROJECT}', '{MACHINE}', 'duplicate', '/fixture/duplicate-clone-1', '{OWNER}', 'active'),
                ('00000000-0000-0000-0000-000000000505', '{PROJECT}', '{MACHINE}', 'duplicate', '/fixture/duplicate-clone-2', '{OWNER}', 'active');"
        ))
        .await?;
    let result = test(&client).await;
    drop(client);
    connection.await??;
    result
}

#[tokio::test]
async fn worktree_branch_owner_keeps_nonactive_and_unowned_rows() -> Result<()> {
    with_checkout_rows(async |client| {
        let owners = [
            worktree_branch_owner(client, PROJECT, MACHINE, "topic").await?,
            worktree_branch_owner(client, PROJECT, MACHINE, "unowned").await?,
            worktree_branch_owner(client, OTHER_PROJECT, MACHINE, "topic").await?,
            worktree_branch_owner(client, PROJECT, OTHER_MACHINE, "topic").await?,
            worktree_branch_owner(client, PROJECT, MACHINE, "unknown").await?,
        ];
        assert_eq!(owners, [Some(Some(OWNER)), Some(None), None, None, None]);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn clone_branch_owner_omits_cleanup_but_keeps_unowned_rows() -> Result<()> {
    with_checkout_rows(async |client| {
        let owners = [
            clone_branch_owner(client, PROJECT, MACHINE, "topic").await?,
            clone_branch_owner(client, PROJECT, MACHINE, "unowned").await?,
            clone_branch_owner(client, OTHER_PROJECT, MACHINE, "topic").await?,
            clone_branch_owner(client, PROJECT, OTHER_MACHINE, "topic").await?,
            clone_branch_owner(client, PROJECT, MACHINE, "cleanup").await?,
        ];
        assert_eq!(owners, [Some(Some(OWNER)), Some(None), None, None, None]);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn clone_branch_owner_returns_an_error_for_duplicate_eligible_rows() -> Result<()> {
    with_checkout_rows(async |client| {
        let owner = clone_branch_owner(client, PROJECT, MACHINE, "duplicate").await;
        assert!(
            owner.is_err(),
            "duplicate eligible clones returned {owner:?}"
        );
        Ok(())
    })
    .await
}
