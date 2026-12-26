use anyhow::Result;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};

use super::*;
use crate::store;

async fn fixture() -> Result<Option<(RunDatabase, Pool)>> {
    let url = match database_url_for_tests() {
        Ok(url) => url,
        Err(DbUrlError::Unset) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let database = tokio::task::spawn_blocking(move || -> Result<_> {
        let identity = schema_identity();
        let database = start_migrated_run_database(
            &guard,
            identity.runner_protocol_version,
            &identity.root_hash,
            |url| {
                let mut client = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut client, "public")?.apply()?;
                Ok(())
            },
        )?;
        let mut client = connect_readwrite_without_grant(database.url())?;
        client.batch_execute(
            "INSERT INTO users (id, email, name, password_hash)
                 VALUES ('75f991be-ef1f-4bf8-a21e-087ecce97683', 'storage@example.test', 'Storage test', 'fixture');
             INSERT INTO machines (id, hostname, owner_user_id)
                 VALUES ('fa891f34-4c7d-40e9-9257-ba4a0f340dea', 'fixture', '75f991be-ef1f-4bf8-a21e-087ecce97683');",
        )?;
        let project = Uuid::parse_str(PROJECT)?;
        client.execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'fixture-project')",
            &[&project],
        )?;
        client.execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status, session_type)
             VALUES ($1, 'storage-fixture', 'fa891f34-4c7d-40e9-9257-ba4a0f340dea', 'claude', $2, 1, 'active', 'web_chat')",
            &[&Uuid::parse_str(SESSION)?, &project],
        )?;
        Ok(database)
    })
    .await??;
    let pool = Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-chat-owner-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?;
    Ok(Some((database, pool)))
}

#[tokio::test]
async fn storage_refuses_the_replaced_host_instance_for_an_equal_identity() -> Result<()> {
    let Some((_db, pool)) = fixture().await? else {
        return Ok(());
    };
    let rig = Rig::new();
    rig.hosts.prepare(&request("claude")).await.unwrap();
    let first = rig.hosts.session(&target()).unwrap();
    let old = first.begin_storage();
    rig.hosts.end(&target(), TurnEnd::Reset).await.unwrap();
    rig.hosts.prepare(&request("claude")).await.unwrap();
    let second = rig.hosts.session(&target()).unwrap();
    assert_eq!(first.target, second.target);
    assert!(!Arc::ptr_eq(&first, &second));
    let current = second.begin_storage();

    let stale = pool
        .transaction(None, async |tx| old.append_in(tx, "retired instance").await)
        .await?;
    assert!(stale.is_none());
    let written = pool
        .transaction(None, async |tx| {
            current.append_in(tx, "current instance").await
        })
        .await?;
    assert!(
        written.is_some(),
        "the replacement instance owns the append"
    );
    assert_history(&pool, "current instance").await
}

#[tokio::test]
async fn storage_refuses_an_earlier_generation_of_the_same_host_instance() -> Result<()> {
    let Some((_db, pool)) = fixture().await? else {
        return Ok(());
    };
    let rig = Rig::new();
    rig.hosts.prepare(&request("claude")).await.unwrap();
    let session = rig.hosts.session(&target()).unwrap();
    let old = session.begin_storage();
    let current = session.begin_storage();

    let stale = pool
        .transaction(None, async |tx| old.append_in(tx, "retired turn").await)
        .await?;
    assert!(stale.is_none());
    let written = pool
        .transaction(None, async |tx| current.append_in(tx, "current turn").await)
        .await?;
    assert!(written.is_some(), "only the new generation owns the append");
    assert_history(&pool, "current turn").await
}

async fn assert_history(pool: &Pool, text: &str) -> Result<()> {
    let history = store::history(pool, SESSION, 0, 10).await?;
    assert_eq!(history.max_seq, 1);
    assert_eq!(history.messages.len(), 1);
    assert_eq!(history.messages[0].content, text);
    Ok(())
}
