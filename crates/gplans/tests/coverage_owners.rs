use std::time::Duration;

use anyhow::Result;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_plans::coverage_owners::{OwnerRecord, coverage_owners};
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use tokio_postgres::NoTls;
use uuid::{Uuid, uuid};

const PRIMARY: Uuid = uuid!("10000000-0000-0000-0000-000000000001");
const OTHER: Uuid = uuid!("10000000-0000-0000-0000-000000000002");
const FIRST: &str = "covers:7:A1:A1.1";
const SECOND: &str = "covers:7:A1:A1.2";

/// Owners and non-owners of FIRST and SECOND. `day` sets `created_at`; ties fall to
/// priority, then to the task ID.
const SEED: &str = "
    INSERT INTO projects (id, name) VALUES
      ('10000000-0000-0000-0000-000000000001', 'sample-one'),
      ('10000000-0000-0000-0000-000000000002', 'sample-two');
    INSERT INTO tasks (id, project_id, title, validation_criteria, task_type, labels, priority,
                       closed_at, closed_reason, created_at)
    SELECT task_key::uuid, project_key::uuid, 'Owner ' || task_key, 'Criteria', kind,
           labels::jsonb, priority,
           CASE WHEN reason IS NOT NULL THEN TIMESTAMPTZ '2026-02-01 00:00:00Z' END, reason,
           TIMESTAMPTZ '2026-01-01 00:00:00Z' + day * INTERVAL '1 day'
      FROM (VALUES
        ('30000000-0000-0000-0000-000000000001', '10000000-0000-0000-0000-000000000001',
         'task', '[\"covers:7:A1:A1.1\"]', 2, NULL, 1),
        ('30000000-0000-0000-0000-000000000002', '10000000-0000-0000-0000-000000000001',
         'epic', '[\"covers:7:A1:A1.2\", \"other-label\"]', 2, 'done', 2),
        ('30000000-0000-0000-0000-000000000003', '10000000-0000-0000-0000-000000000001',
         'task', '[\"covers:7:A1:A1.1\"]', 2, 'wont_do', 0),
        ('30000000-0000-0000-0000-000000000004', '10000000-0000-0000-0000-000000000002',
         'task', '[\"covers:7:A1:A1.1\"]', 2, NULL, 1),
        ('30000000-0000-0000-0000-000000000005', '10000000-0000-0000-0000-000000000001',
         'task', '[\"covers:7:A1:A1.1-extra\"]', 2, NULL, 1),
        ('30000000-0000-0000-0000-000000000006', '10000000-0000-0000-0000-000000000001',
         'task', '[\"covers:7:A1\"]', 2, NULL, 1),
        ('30000000-0000-0000-0000-000000000007', '10000000-0000-0000-0000-000000000001',
         'task', NULL, 2, NULL, 1),
        ('30000000-0000-0000-0000-000000000009', '10000000-0000-0000-0000-000000000001',
         'task', '[\"covers:7:A1:A1.2\"]', 3, NULL, 3),
        ('30000000-0000-0000-0000-000000000008', '10000000-0000-0000-0000-000000000001',
         'task', '[\"covers:7:A1:A1.2\"]', 1, NULL, 3),
        ('30000000-0000-0000-0000-00000000000b', '10000000-0000-0000-0000-000000000001',
         'task', '[\"covers:7:A1:A1.1\"]', 2, NULL, 4),
        ('30000000-0000-0000-0000-00000000000a', '10000000-0000-0000-0000-000000000001',
         'task', '[\"covers:7:A1:A1.1\"]', 2, NULL, 4)
      ) AS seed(task_key, project_key, kind, labels, priority, reason, day);";

fn with_tasks(extra: &str, test: impl AsyncFnOnce(Pool) -> Result<()>) -> Result<()> {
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
            let seeded = client.batch_execute(&format!("{SEED}{extra}")).await;
            drop(client);
            connection.await??;
            seeded?;
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-plans-coverage-owner-tests".to_owned(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?;
            test(pool).await
        });
    database.teardown()?;
    result
}

fn task(last: u128) -> Uuid {
    Uuid::from_u128(0x3000_0000_0000_0000_0000_0000_0000_0000 | last)
}

fn owner(last: u128, labels: &[&str], is_epic: bool, closed_reason: Option<&str>) -> OwnerRecord {
    OwnerRecord {
        task_id: task(last),
        project_id: PRIMARY,
        labels: labels.iter().map(|&label| label.to_owned()).collect(),
        is_epic,
        is_closed: closed_reason.is_some(),
        closed_reason: closed_reason.map(str::to_owned),
        commits: Vec::new(),
        seq_num: None,
    }
}

#[test]
fn owners_are_project_tasks_with_an_exact_label_in_python_order() -> Result<()> {
    with_tasks("", async |pool| {
        assert_eq!(
            coverage_owners(&pool, PRIMARY, &[FIRST, SECOND]).await?,
            [
                owner(0x3, &[FIRST], false, Some("wont_do")),
                owner(0x1, &[FIRST], false, None),
                owner(0x2, &[SECOND, "other-label"], true, Some("done")),
                owner(0x8, &[SECOND], false, None),
                owner(0x9, &[SECOND], false, None),
                owner(0xa, &[FIRST], false, None),
                owner(0xb, &[FIRST], false, None),
            ]
        );
        assert_eq!(
            coverage_owners(&pool, PRIMARY, &[SECOND])
                .await?
                .iter()
                .map(|owner| owner.task_id)
                .collect::<Vec<_>>(),
            [task(0x2), task(0x8), task(0x9)]
        );
        assert_eq!(
            coverage_owners(&pool, OTHER, &[FIRST])
                .await?
                .iter()
                .map(|owner| owner.task_id)
                .collect::<Vec<_>>(),
            [task(0x4)]
        );
        Ok(())
    })
}

#[test]
fn every_owner_past_one_python_page_is_returned() -> Result<()> {
    // 120 later owners of FIRST, so Python's 50-row pages would need three reads.
    let extra = "
        INSERT INTO tasks (id, project_id, title, validation_criteria, labels, created_at)
        SELECT ('40000000-0000-0000-0000-' || lpad(n::text, 12, '0'))::uuid,
               '10000000-0000-0000-0000-000000000001', 'Bulk owner', 'Criteria',
               '[\"covers:7:A1:A1.1\"]', TIMESTAMPTZ '2026-01-10 00:00:00Z' + n * INTERVAL '1 second'
          FROM generate_series(1, 120) AS n;";
    with_tasks(extra, async |pool| {
        let owners = coverage_owners(&pool, PRIMARY, &[FIRST]).await?;
        let bulk: Vec<_> = (1..=120)
            .map(|n| Uuid::parse_str(&format!("40000000-0000-0000-0000-{n:012}")))
            .collect::<Result<_, _>>()?;
        let expected: Vec<_> = [task(0x3), task(0x1), task(0xa), task(0xb)]
            .into_iter()
            .chain(bulk)
            .collect();
        assert_eq!(
            owners.iter().map(|owner| owner.task_id).collect::<Vec<_>>(),
            expected
        );
        Ok(())
    })
}

#[test]
fn owners_carry_recorded_commits_and_sequence_number() -> Result<()> {
    let extra = "
        INSERT INTO tasks (id, project_id, title, validation_criteria, labels, commits, seq_num,
                           created_at)
        VALUES ('50000000-0000-0000-0000-000000000001', '10000000-0000-0000-0000-000000000001',
                'Recorded owner', 'Criteria', '[\"covers:7:A9:A9.1\"]',
                '[\"abc1234\", \"def5678\"]', 41, TIMESTAMPTZ '2026-03-01 00:00:00Z'),
               ('50000000-0000-0000-0000-000000000002', '10000000-0000-0000-0000-000000000001',
                'Empty owner', 'Criteria', '[\"covers:7:A9:A9.1\"]', '[]', NULL,
                TIMESTAMPTZ '2026-03-02 00:00:00Z');";
    with_tasks(extra, async |pool| {
        let recorded = |last: u128, commits: &[&str], seq_num: Option<i64>| OwnerRecord {
            task_id: Uuid::from_u128(0x5000_0000_0000_0000_0000_0000_0000_0000 | last),
            project_id: PRIMARY,
            labels: vec!["covers:7:A9:A9.1".to_owned()],
            is_epic: false,
            is_closed: false,
            closed_reason: None,
            commits: commits.iter().map(|&oid| oid.to_owned()).collect(),
            seq_num,
        };
        assert_eq!(
            coverage_owners(&pool, PRIMARY, &["covers:7:A9:A9.1"]).await?,
            [
                recorded(0x1, &["abc1234", "def5678"], Some(41)),
                recorded(0x2, &[], None),
            ]
        );
        Ok(())
    })
}

#[test]
fn a_failed_lookup_is_an_error_and_empty_labels_read_nothing() -> Result<()> {
    with_tasks("ALTER TABLE tasks RENAME TO hidden_tasks;", async |pool| {
        assert!(
            coverage_owners(&pool, PRIMARY, &[]).await?.is_empty(),
            "empty labels read nothing"
        );
        assert!(
            coverage_owners(&pool, PRIMARY, &[FIRST]).await.is_err(),
            "failed owner lookup"
        );
        Ok(())
    })
}
