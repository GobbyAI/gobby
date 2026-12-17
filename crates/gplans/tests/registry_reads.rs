use std::time::Duration;

use anyhow::{Result, ensure};
use chrono::{TimeZone, Utc};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_plans::registry::{PlanReadError, PlanRecord, get_plan, list_plans};
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use tokio_postgres::NoTls;
use uuid::{Uuid, uuid};

const PRIMARY: Uuid = uuid!("10000000-0000-0000-0000-000000000001");
const OTHER: Uuid = uuid!("10000000-0000-0000-0000-000000000002");
const ALPHA: Uuid = uuid!("20000000-0000-0000-0000-000000000001");

fn with_plans(test: impl AsyncFnOnce(Pool) -> Result<()>) -> Result<()> {
    let url = database_url_for_tests()?;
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
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let (client, connection) = tokio_postgres::connect(database.url(), NoTls).await?;
            let connection = tokio::spawn(connection);
            let seeded = client
                .batch_execute(
                    "INSERT INTO projects (id, name) VALUES
                       ('10000000-0000-0000-0000-000000000001', 'sample-one'),
                       ('10000000-0000-0000-0000-000000000002', 'sample-two');
                     INSERT INTO plans (id, project_id, plan_id, plan_path, plan_hash, plan_kind,
                                        state, root_task_ref, created_at, updated_at, archived_at)
                     SELECT plan_key::uuid, project_key::uuid, slug, '.gobby/plans/' || slug || '.md',
                            hash, kind, state, task_ref, TIMESTAMPTZ '2026-01-01 00:00:00Z',
                            TIMESTAMPTZ '2026-01-01 00:00:00Z' + age * INTERVAL '1 day',
                            CASE WHEN state = 'archived' THEN TIMESTAMPTZ '2026-01-02 00:00:00Z' END
                       FROM (VALUES
                        ('20000000-0000-0000-0000-000000000001', '10000000-0000-0000-0000-000000000001',
                         'alpha', 'content-hash', 'implementation', 'active', '#41', 1),
                        ('20000000-0000-0000-0000-000000000002', '10000000-0000-0000-0000-000000000001',
                         'zeta', NULL, 'strategy', 'active', '73', 1),
                        ('20000000-0000-0000-0000-000000000003', '10000000-0000-0000-0000-000000000001',
                         'old', NULL, 'implementation', 'archived', '64', 0),
                        ('20000000-0000-0000-0000-000000000004', '10000000-0000-0000-0000-000000000002',
                         'alpha', NULL, 'implementation', 'active', '41', 2)
                       ) AS seed(plan_key, project_key, slug, hash, kind, state, task_ref, age)",
                )
                .await;
            drop(client);
            connection.await??;
            seeded?;
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-plans-registry-tests".to_owned(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?;
            test(pool).await
        });
    database.teardown()?;
    result
}

#[test]
fn lookup_matches_python_selectors_and_preserves_the_row() -> Result<()> {
    with_plans(async |pool| {
        pool.read_snapshot(async |tx| {
            let expected = PlanRecord {
                id: ALPHA,
                project_id: PRIMARY,
                plan_id: "alpha".to_owned(),
                plan_path: ".gobby/plans/alpha.md".to_owned(),
                plan_hash: Some("content-hash".to_owned()),
                plan_kind: "implementation".to_owned(),
                state: "active".to_owned(),
                root_task_ref: "#41".to_owned(),
                created_at: Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap(),
                updated_at: Utc.with_ymd_and_hms(2026, 1, 2, 0, 0, 0).unwrap(),
                archived_at: None,
            };
            for selector in ["alpha", "41", " #41 "] {
                assert_eq!(
                    get_plan(tx, selector, Some(PRIMARY)).await?.as_ref(),
                    Some(&expected)
                );
            }
            assert_eq!(
                get_plan(tx, "alpha", None).await?.map(|row| row.project_id),
                Some(OTHER)
            );
            assert!(get_plan(tx, "missing", Some(PRIMARY)).await?.is_none());
            assert!(matches!(
                get_plan(tx, "  ", None).await,
                Err(PlanReadError::BlankRef)
            ));
            Ok(())
        })
        .await
    })
}

#[test]
fn listing_matches_python_filters_and_order() -> Result<()> {
    with_plans(async |pool| {
        pool.read_snapshot(async |tx| {
            let rows = list_plans(tx, None, None, None).await?;
            assert_eq!(
                rows.iter()
                    .map(|row| (row.project_id, row.plan_id.as_str()))
                    .collect::<Vec<_>>(),
                [
                    (OTHER, "alpha"),
                    (PRIMARY, "alpha"),
                    (PRIMARY, "zeta"),
                    (PRIMARY, "old")
                ]
            );
            let active = list_plans(tx, Some("active"), None, Some(PRIMARY)).await?;
            assert_eq!(
                active
                    .iter()
                    .map(|row| row.plan_id.as_str())
                    .collect::<Vec<_>>(),
                ["alpha", "zeta"]
            );
            let archive =
                list_plans(tx, Some("archived"), Some("implementation"), Some(PRIMARY)).await?;
            ensure!(
                archive.len() == 1,
                "expected exactly one archived implementation plan"
            );
            assert_eq!(archive[0].plan_id, "old");
            assert_eq!(archive[0].plan_hash, None);
            assert_eq!(
                archive[0].archived_at,
                Utc.with_ymd_and_hms(2026, 1, 2, 0, 0, 0).single()
            );
            assert!(
                list_plans(tx, Some("unknown"), None, None)
                    .await?
                    .is_empty()
            );
            assert!(
                list_plans(tx, None, Some("unknown"), None)
                    .await?
                    .is_empty()
            );
            Ok(())
        })
        .await
    })
}
