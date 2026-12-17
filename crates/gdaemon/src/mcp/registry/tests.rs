use std::time::Duration;

use anyhow::{Context, Result};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::project::GLOBAL_PROJECT_ID;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::json;
use uuid::Uuid;

use super::{get_by_id, list_runtime, resolve};

const PROJECT: Uuid = Uuid::from_u128(101);
const FOREIGN: Uuid = Uuid::from_u128(102);
const PROJECT_SHARED: Uuid = Uuid::from_u128(201);
const GLOBAL_SHARED: Uuid = Uuid::from_u128(202);
const GLOBAL_ONLY: Uuid = Uuid::from_u128(203);
const PROJECT_ONLY: Uuid = Uuid::from_u128(204);
const FOREIGN_ONLY: Uuid = Uuid::from_u128(205);

pub(super) async fn registry_database() -> Result<(RunDatabase, Pool)> {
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
    let pool = Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-mcp-registry-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?;
    Ok((database, pool))
}

#[tokio::test]
async fn reads_rows_with_project_shadowing_and_global_fallback() -> Result<()> {
    let (_database, pool) = registry_database().await?;
    let global: Uuid = GLOBAL_PROJECT_ID.parse()?;
    let env = json!({"TOKEN": "$secret:fixture_token"});
    {
        let connection = pool.get().await?;
        connection
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1, 'registry-global'),\n\
                 ($2, 'registry-project'), ($3, 'registry-foreign') ON CONFLICT (id) DO NOTHING",
                &[&global, &PROJECT, &FOREIGN],
            )
            .await?;
        for (id, project, name, enabled) in [
            (PROJECT_SHARED, PROJECT, "shared", false),
            (GLOBAL_SHARED, global, "shared", true),
            (GLOBAL_ONLY, global, "alpha", true),
            (PROJECT_ONLY, PROJECT, "zeta", true),
            (FOREIGN_ONLY, FOREIGN, "foreign", true),
        ] {
            connection
                .execute(
                    "INSERT INTO mcp_servers (id, project_id, name, transport, command, env, enabled)\n\
                     VALUES ($1, $2, $3, 'stdio', 'fixture-command', $4, $5)",
                    &[&id, &project, &name, &env, &enabled],
                )
                .await?;
        }
    }

    let stored = get_by_id(&pool, PROJECT, PROJECT_SHARED).await?;
    assert!(
        stored.is_some(),
        "native registry must read the seeded row by UUID"
    );
    let stored = stored.context("read the seeded row by UUID")?;
    assert_eq!(stored.id, PROJECT_SHARED);
    assert_eq!(stored.env, Some(env));
    assert!(!stored.enabled);
    assert!(get_by_id(&pool, PROJECT, FOREIGN_ONLY).await?.is_none());

    assert_eq!(
        resolve(&pool, PROJECT, "ShArEd").await?.map(|row| row.id),
        Some(PROJECT_SHARED)
    );
    assert_eq!(
        resolve(&pool, PROJECT, "AlPhA").await?.map(|row| row.id),
        Some(GLOBAL_ONLY)
    );
    assert_eq!(
        resolve(&pool, global, "SHARED").await?.map(|row| row.id),
        Some(GLOBAL_SHARED)
    );
    assert!(resolve(&pool, PROJECT, "foreign").await?.is_none());

    let active = list_runtime(&pool, PROJECT, true).await?;
    assert_eq!(
        active
            .iter()
            .map(|row| row.name.as_str())
            .collect::<Vec<_>>(),
        ["alpha", "zeta"]
    );
    let all = list_runtime(&pool, PROJECT, false).await?;
    assert_eq!(
        all.iter().map(|row| row.id).collect::<Vec<_>>(),
        [GLOBAL_ONLY, PROJECT_SHARED, PROJECT_ONLY]
    );
    Ok(())
}
