//! `verify_parents` against a migrated run database on the isolated test hub.

use std::collections::HashSet;
use std::time::Duration;

use anyhow::Result;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
use uuid::Uuid;

use super::verify_parents;
use crate::write::WriteError;

const OWNER: Uuid = Uuid::from_u128(0x1000_0000_0000_0000_0000_0000_0000_0001);
const OTHER: Uuid = Uuid::from_u128(0x1000_0000_0000_0000_0000_0000_0000_0002);
const OWN_PARENT: Uuid = Uuid::from_u128(0x2000_0000_0000_0000_0000_0000_0000_0001);
const FOREIGN_PARENT: Uuid = Uuid::from_u128(0x2000_0000_0000_0000_0000_0000_0000_0002);
const MISSING_PARENT: Uuid = Uuid::from_u128(0x2000_0000_0000_0000_0000_0000_0000_0003);

/// Runs `verify_parents` on `parents` inside one transaction over a seeded run
/// database: one task in `OWNER`, one in `OTHER`. Skips without `DATABASE_URL`.
fn verified(parents: &[Uuid]) -> Result<Option<Result<(), WriteError>>> {
    let url = match database_url_for_tests() {
        Ok(url) => url,
        Err(DbUrlError::Unset) => {
            eprintln!("skipped: DATABASE_URL is not set");
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    };
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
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
    let parents: HashSet<Uuid> = parents.iter().copied().collect();
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-restore-parents-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?;
            let outcome = pool
                .transaction(None, async |tx| {
                    tx.execute(
                        "INSERT INTO projects (id, name) VALUES ($1, 'owner'), ($2, 'other')",
                        &[&OWNER, &OTHER],
                    )
                    .await?;
                    tx.execute(
                        "INSERT INTO tasks
                            (id, project_id, title, seq_num, path_cache, created_at, updated_at)
                         VALUES ($1, $2, 'own parent', 1, '1', now(), now()),
                                ($3, $4, 'foreign parent', 1, '1', now(), now())",
                        &[&OWN_PARENT, &OWNER, &FOREIGN_PARENT, &OTHER],
                    )
                    .await?;
                    Ok::<_, WriteError>(verify_parents(tx, OWNER, &parents).await)
                })
                .await?;
            anyhow::Ok(outcome)
        });
    database.teardown()?;
    Ok(Some(result?))
}

#[test]
fn verify_parents_admits_a_parent_in_the_owner_project() -> Result<()> {
    if let Some(outcome) = verified(&[OWN_PARENT])? {
        assert!(outcome.is_ok(), "{outcome:?}");
    }
    Ok(())
}

#[test]
fn verify_parents_refuses_a_parent_in_another_project() -> Result<()> {
    if let Some(outcome) = verified(&[OWN_PARENT, FOREIGN_PARENT])? {
        assert!(
            matches!(outcome, Err(WriteError::Restore(_))),
            "{outcome:?}"
        );
    }
    Ok(())
}

#[test]
fn verify_parents_refuses_a_missing_parent() -> Result<()> {
    if let Some(outcome) = verified(&[MISSING_PARENT])? {
        assert!(
            matches!(outcome, Err(WriteError::Restore(_))),
            "{outcome:?}"
        );
    }
    Ok(())
}
