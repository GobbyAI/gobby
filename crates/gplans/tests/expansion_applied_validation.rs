//! Applied validation checks scope and sees tasks from the caller's open transaction.

use std::time::Duration;

use anyhow::Result;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_plans::expansion::validate_applied_run;
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Map, Value, json};
use uuid::Uuid;

#[test]
fn applied_validation_uses_the_open_transaction_and_confines_tasks_to_the_project() -> Result<()> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|key| std::env::var(key).ok(), None)?;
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
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-expansion-applied-validation-test".to_owned(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?;
            let primary = Uuid::from_u128(0x2739_2001);
            let other = Uuid::from_u128(0x2739_2002);
            let own_task = Uuid::from_u128(0x2739_2003);
            let other_task = Uuid::from_u128(0x2739_2004);

            pool.transaction(None, async |tx| -> Result<()> {
                tx.execute(
                    "INSERT INTO projects (id, name) VALUES ($1, 'own'), ($2, 'other')",
                    &[&primary, &other],
                )
                .await?;
                tx.execute(
                    "INSERT INTO tasks (id, project_id, title, validation_criteria) VALUES
                        ($1, $2, 'In progress', 'Verify task in this transaction'),
                        ($3, $4, 'Other project', 'Verify project scope')",
                    &[&own_task, &primary, &other_task, &other],
                )
                .await?;

                let mapping = Map::from_iter([
                    ("current".to_owned(), Value::String(own_task.to_string())),
                    ("outside".to_owned(), Value::String(other_task.to_string())),
                ]);
                let spec =
                    json!({"tasks": [{"id": "current"}, {"id": "outside"}, {"id": "missing"}]});
                assert_eq!(
                    validate_applied_run(tx, primary, &spec, &mapping).await?,
                    json!({
                        "valid": false,
                        "errors": [
                            format!("Created task {other_task} for outside no longer exists"),
                            "Missing created task mapping for missing".to_owned(),
                        ]
                    })
                );
                Ok(())
            })
            .await
        });
    database.teardown()?;
    result
}
